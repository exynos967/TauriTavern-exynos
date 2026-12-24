use std::collections::BTreeSet;

use rusqlite::{Transaction, params};
use serde_json::{Map, Value};
use tt_contracts::chat::{
    AppendChatMessageRequest, ChatCommitResult, DeleteChatMessagesRequest, SwitchChatSwipeRequest,
    UpdateChatMessageRequest, UpdateChatMetadataRequest,
};
use tt_domain::errors::DomainError;
use tt_domain::models::chat_state::extract_message_state_id;

use super::commit_and_swipes::restore_cold_record_from_existing;
use super::{SqliteChatRepository, require_chat_row};
use crate::sqlite::migration::truncate_preview;
use crate::sqlite::{map_sqlite_error, now_epoch_ms};

struct ParsedSingleMessage {
    role: &'static str,
    name: String,
    send_date: String,
    mes: String,
    raw_json: String,
    state_id: Option<String>,
}

fn classify_message_role(role: Option<&str>, is_user: bool, is_system: bool) -> &'static str {
    if role == Some("tool") {
        "tool"
    } else if is_user {
        "user"
    } else if is_system {
        "system"
    } else {
        "assistant"
    }
}

fn raw_mentions_state_pointer(raw: &str) -> bool {
    raw.contains("stateId") || raw.contains("persistStateId")
}

fn extract_state_id_from_raw(raw: &str) -> Result<Option<String>, DomainError> {
    if !raw_mentions_state_pointer(raw) {
        return Ok(None);
    }
    let val: Value = serde_json::from_str(raw)
        .map_err(|e| DomainError::InvalidData(format!("Invalid persisted chat message: {e}")))?;
    Ok(extract_message_state_id(&val))
}

fn normalize_single_line_object(raw_json: &str) -> Result<(String, Value), DomainError> {
    let trimmed = raw_json.trim();
    let value: Value = serde_json::from_str(trimmed)
        .map_err(|e| DomainError::InvalidData(format!("Invalid chat message JSON: {e}")))?;
    if !value.is_object() {
        return Err(DomainError::InvalidData(
            "Chat message JSON must be an object".to_string(),
        ));
    }
    let single_line = if trimmed.contains('\n') || trimmed.contains('\r') {
        serde_json::to_string(&value)
            .map_err(|e| DomainError::InternalError(format!("Compact chat message JSON: {e}")))?
    } else {
        trimmed.to_owned()
    };
    Ok((single_line, value))
}

fn parse_single_message(raw_json: &str) -> Result<ParsedSingleMessage, DomainError> {
    let (single_line, value) = normalize_single_line_object(raw_json)?;
    let obj = value.as_object().expect("validated object");
    let is_user = obj.get("is_user").and_then(Value::as_bool).unwrap_or(false);
    let is_system = obj
        .get("is_system")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let role_str = obj.get("role").and_then(Value::as_str);
    let role = classify_message_role(role_str, is_user, is_system);
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let send_date = obj
        .get("send_date")
        .map(|v| match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        })
        .unwrap_or_default();
    let mes = obj
        .get("mes")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let state_id = if raw_mentions_state_pointer(&single_line) {
        extract_message_state_id(&value)
    } else {
        None
    };

    Ok(ParsedSingleMessage {
        role,
        name,
        send_date,
        mes,
        raw_json: single_line,
        state_id,
    })
}

fn validate_required_expected_revision(expected_revision: i64) -> Result<(), DomainError> {
    if expected_revision < 1 {
        return Err(DomainError::InvalidData(format!(
            "expectedRevision must be >= 1, got {expected_revision}"
        )));
    }
    Ok(())
}

fn validate_optional_metadata_json(
    metadata_json: Option<String>,
) -> Result<Option<Vec<u8>>, DomainError> {
    let Some(raw) = metadata_json else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    let value: Value = serde_json::from_str(trimmed)
        .map_err(|e| DomainError::InvalidData(format!("Invalid chat metadata JSON: {e}")))?;
    if !value.is_object() {
        return Err(DomainError::InvalidData(
            "Chat metadata JSON must be an object".to_string(),
        ));
    }
    Ok(Some(trimmed.as_bytes().to_vec()))
}

fn check_expected_revision(
    kind: &str,
    owner_key: &str,
    stem: &str,
    expected_revision: i64,
    current_revision: i64,
) -> Result<(), DomainError> {
    validate_required_expected_revision(expected_revision)?;
    if expected_revision != current_revision {
        return Err(DomainError::Conflict(format!(
            "Chat revision conflict for {kind}/{owner_key}/{stem}: expected revision {expected_revision}, current revision {current_revision}"
        )));
    }
    Ok(())
}

fn read_authoritative_revision(
    tx: &Transaction<'_>,
    kind: &str,
    owner_key: &str,
    stem: &str,
) -> Result<i64, DomainError> {
    require_chat_row(
        tx,
        kind,
        owner_key,
        stem,
        "revision",
        |r| r.get(0),
        "Read committed chat revision",
    )
}

impl SqliteChatRepository {
    pub(super) async fn append_chat_message_internal(
        &self,
        request: AppendChatMessageRequest,
    ) -> Result<ChatCommitResult, DomainError> {
        let (kind, owner_key, stem) = Self::target_keys(&request.target)?;
        validate_required_expected_revision(request.expected_revision)?;
        let parsed = parse_single_message(&request.message_json)?;
        if parsed.raw_json.contains("\"tt_swipe_cold\"") {
            return Err(DomainError::InvalidData(
                "Appended chat message cannot contain unloaded tt_swipe_cold placeholders"
                    .to_string(),
            ));
        }
        let metadata_bytes = validate_optional_metadata_json(request.metadata_json)?;
        let expected_revision = request.expected_revision;

        self.library
            .tx_async(move |tx| {
                let (chat_id, message_count, current_revision): (i64, i64, i64) = require_chat_row(
                    tx,
                    kind,
                    &owner_key,
                    &stem,
                    "id, message_count, revision",
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    "Load chat for append_chat_message",
                )?;
                check_expected_revision(
                    kind,
                    &owner_key,
                    &stem,
                    expected_revision,
                    current_revision,
                )?;

                if let Some(ref bytes) = metadata_bytes {
                    Self::update_chat_metadata_in_tx(
                        tx,
                        kind,
                        &owner_key,
                        &stem,
                        bytes,
                        None,
                        Some(current_revision),
                    )?;
                }

                let new_idx = message_count.max(0);
                tx.execute(
                    "INSERT INTO chat_messages (chat_id, msg_idx, role, name, send_date, mes, raw_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        chat_id,
                        new_idx,
                        parsed.role,
                        parsed.name,
                        parsed.send_date,
                        parsed.mes,
                        parsed.raw_json,
                    ],
                )
                .map_err(|e| map_sqlite_error("Insert appended chat_message row", e))?;

                let now = now_epoch_ms();
                let next_revision = current_revision + 1;
                let preview = truncate_preview(&parsed.mes, 400);
                let byte_delta = parsed.raw_json.len() as i64 + 1;
                tx.execute(
                    "UPDATE chats
                     SET message_count = ?1,
                         last_message_preview = ?2,
                         last_message_full = ?3,
                         last_message_date = ?4,
                         last_message_epoch_ms = ?5,
                         byte_size = MAX(0, byte_size + ?6),
                         revision = ?7,
                         updated_at_ms = ?8
                     WHERE id = ?9",
                    params![
                        new_idx + 1,
                        preview,
                        parsed.mes,
                        parsed.send_date,
                        now,
                        byte_delta,
                        next_revision,
                        now,
                        chat_id,
                    ],
                )
                .map_err(|e| map_sqlite_error("Update chat summary after append", e))?;

                let (projection, revision) = if parsed.state_id.is_some() || metadata_bytes.is_some() {
                    let projection = Self::reconcile_chat_variables(tx, kind, &owner_key, &stem)?;
                    let rev = read_authoritative_revision(tx, kind, &owner_key, &stem)?;
                    (projection, rev)
                } else {
                    (None, next_revision)
                };

                Ok(ChatCommitResult {
                    revision,
                    projection,
                })
            })
            .await
    }

    pub(super) async fn update_chat_message_internal(
        &self,
        request: UpdateChatMessageRequest,
    ) -> Result<ChatCommitResult, DomainError> {
        let (kind, owner_key, stem) = Self::target_keys(&request.target)?;
        validate_required_expected_revision(request.expected_revision)?;
        let msg_idx = i64::try_from(request.msg_idx).map_err(|_| {
            DomainError::InvalidData(format!(
                "Message index {} exceeds SQLite range",
                request.msg_idx
            ))
        })?;
        let (normalized_incoming, _) = normalize_single_line_object(&request.message_json)?;
        let metadata_bytes = validate_optional_metadata_json(request.metadata_json)?;
        let expected_revision = request.expected_revision;

        self.library
            .tx_async(move |tx| {
                let (chat_id, message_count, current_revision): (i64, i64, i64) = require_chat_row(
                    tx,
                    kind,
                    &owner_key,
                    &stem,
                    "id, message_count, revision",
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    "Load chat for update_chat_message",
                )?;
                check_expected_revision(
                    kind,
                    &owner_key,
                    &stem,
                    expected_revision,
                    current_revision,
                )?;
                if msg_idx >= message_count {
                    return Err(DomainError::InvalidData(format!(
                        "Message index {msg_idx} out of bounds for chat with {message_count} messages"
                    )));
                }

                let existing_raw: String = tx
                    .query_row(
                        "SELECT raw_json FROM chat_messages WHERE chat_id = ?1 AND msg_idx = ?2",
                        params![chat_id, msg_idx],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("Load existing chat_message for update", e))?;

                let existing_state_id = extract_state_id_from_raw(&existing_raw)?;
                let restored_raw =
                    restore_cold_record_from_existing(&normalized_incoming, &existing_raw)?;
                let parsed = parse_single_message(&restored_raw)?;

                if let Some(ref bytes) = metadata_bytes {
                    Self::update_chat_metadata_in_tx(
                        tx,
                        kind,
                        &owner_key,
                        &stem,
                        bytes,
                        None,
                        Some(current_revision),
                    )?;
                }

                tx.execute(
                    "UPDATE chat_messages
                     SET role = ?1, name = ?2, send_date = ?3, mes = ?4, raw_json = ?5
                     WHERE chat_id = ?6 AND msg_idx = ?7",
                    params![
                        parsed.role,
                        parsed.name,
                        parsed.send_date,
                        parsed.mes,
                        parsed.raw_json,
                        chat_id,
                        msg_idx,
                    ],
                )
                .map_err(|e| map_sqlite_error("Update single chat_message row", e))?;

                let now = now_epoch_ms();
                let next_revision = current_revision + 1;
                let byte_delta = parsed.raw_json.len() as i64 - existing_raw.len() as i64;
                let is_tail = msg_idx + 1 == message_count;
                if is_tail {
                    let preview = truncate_preview(&parsed.mes, 400);
                    tx.execute(
                        "UPDATE chats
                         SET last_message_preview = ?1,
                             last_message_full = ?2,
                             last_message_date = ?3,
                             last_message_epoch_ms = ?4,
                             byte_size = MAX(0, byte_size + ?5),
                             revision = ?6,
                             updated_at_ms = ?7
                         WHERE id = ?8",
                        params![
                            preview,
                            parsed.mes,
                            parsed.send_date,
                            now,
                            byte_delta,
                            next_revision,
                            now,
                            chat_id,
                        ],
                    )
                    .map_err(|e| map_sqlite_error("Update tail chat summary after edit", e))?;
                } else {
                    tx.execute(
                        "UPDATE chats
                         SET byte_size = MAX(0, byte_size + ?1),
                             revision = ?2,
                             updated_at_ms = ?3
                         WHERE id = ?4",
                        params![byte_delta, next_revision, now, chat_id],
                    )
                    .map_err(|e| map_sqlite_error("Update chat summary after non-tail edit", e))?;
                }

                let (projection, revision) =
                    if existing_state_id != parsed.state_id || metadata_bytes.is_some() {
                        let projection =
                            Self::reconcile_chat_variables(tx, kind, &owner_key, &stem)?;
                        let rev = read_authoritative_revision(tx, kind, &owner_key, &stem)?;
                        (projection, rev)
                    } else {
                        (None, next_revision)
                    };

                Ok(ChatCommitResult {
                    revision,
                    projection,
                })
            })
            .await
    }

    pub(super) async fn delete_chat_messages_internal(
        &self,
        request: DeleteChatMessagesRequest,
    ) -> Result<ChatCommitResult, DomainError> {
        let (kind, owner_key, stem) = Self::target_keys(&request.target)?;
        validate_required_expected_revision(request.expected_revision)?;
        if request.msg_indices.is_empty() {
            return Err(DomainError::InvalidData(
                "msgIndices must not be empty".to_string(),
            ));
        }
        let mut sorted_indices = BTreeSet::new();
        for idx in request.msg_indices {
            let idx_i64 = i64::try_from(idx).map_err(|_| {
                DomainError::InvalidData(format!("Message index {idx} exceeds SQLite range"))
            })?;
            sorted_indices.insert(idx_i64);
        }
        let metadata_bytes = validate_optional_metadata_json(request.metadata_json)?;
        let expected_revision = request.expected_revision;

        self.library
            .tx_async(move |tx| {
                let (chat_id, message_count, current_revision): (i64, i64, i64) = require_chat_row(
                    tx,
                    kind,
                    &owner_key,
                    &stem,
                    "id, message_count, revision",
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    "Load chat for delete_chat_messages",
                )?;
                check_expected_revision(
                    kind,
                    &owner_key,
                    &stem,
                    expected_revision,
                    current_revision,
                )?;

                for &idx in &sorted_indices {
                    if idx >= message_count {
                        return Err(DomainError::InvalidData(format!(
                            "Message index {idx} out of bounds for chat with {message_count} messages"
                        )));
                    }
                }

                if let Some(ref bytes) = metadata_bytes {
                    Self::update_chat_metadata_in_tx(
                        tx,
                        kind,
                        &owner_key,
                        &stem,
                        bytes,
                        None,
                        Some(current_revision),
                    )?;
                }

                let mut deleted_bytes: i64 = 0;
                let mut any_deleted_had_state_id = false;
                {
                    let mut read_stmt = tx
                        .prepare_cached(
                            "SELECT raw_json FROM chat_messages WHERE chat_id = ?1 AND msg_idx = ?2",
                        )
                        .map_err(|e| map_sqlite_error("Prepare read deleted chat_messages", e))?;
                    for &idx in &sorted_indices {
                        let raw: String = read_stmt
                            .query_row(params![chat_id, idx], |r| r.get(0))
                            .map_err(|e| {
                                map_sqlite_error("Read target chat_message before delete", e)
                            })?;
                        deleted_bytes += raw.len() as i64 + 1;
                        if !any_deleted_had_state_id && extract_state_id_from_raw(&raw)?.is_some() {
                            any_deleted_had_state_id = true;
                        }
                    }
                }

                {
                    let mut del_stmt = tx
                        .prepare_cached(
                            "DELETE FROM chat_messages WHERE chat_id = ?1 AND msg_idx = ?2",
                        )
                        .map_err(|e| map_sqlite_error("Prepare delete chat_messages", e))?;
                    for &idx in &sorted_indices {
                        del_stmt
                            .execute(params![chat_id, idx])
                            .map_err(|e| map_sqlite_error("Delete chat_message row", e))?;
                    }
                }

                // Compact surviving rows strictly after `min_deleted`. Because every surviving row
                // moves strictly downward (`new_idx < old_idx`) and we process in ascending `msg_idx`
                // order, each target `new_idx` is guaranteed vacant (zero UNIQUE collisions and zero
                // FTS5 trigger churn since `mes`/`name` are untouched).
                let min_deleted = *sorted_indices.first().expect("non-empty set");
                let deleted_count = sorted_indices.len() as i64;
                if min_deleted + deleted_count < message_count {
                    let surviving_ids: Vec<i64> = {
                        let mut stmt = tx
                            .prepare_cached(
                                "SELECT id FROM chat_messages
                                 WHERE chat_id = ?1 AND msg_idx > ?2
                                 ORDER BY msg_idx ASC",
                            )
                            .map_err(|e| {
                                map_sqlite_error("Prepare surviving chat_messages scan", e)
                            })?;
                        let rows = stmt
                            .query_map(params![chat_id, min_deleted], |r| r.get::<_, i64>(0))
                            .map_err(|e| {
                                map_sqlite_error("Query surviving chat_messages for compaction", e)
                            })?;
                        rows.collect::<Result<Vec<_>, _>>().map_err(|e| {
                            map_sqlite_error("Collect surviving chat_messages for compaction", e)
                        })?
                    };
                    let mut renumber_stmt = tx
                        .prepare_cached("UPDATE chat_messages SET msg_idx = ?1 WHERE id = ?2")
                        .map_err(|e| map_sqlite_error("Prepare chat_messages compaction", e))?;
                    for (offset, row_id) in surviving_ids.into_iter().enumerate() {
                        let new_idx = min_deleted + offset as i64;
                        renumber_stmt
                            .execute(params![new_idx, row_id])
                            .map_err(|e| map_sqlite_error("Compact chat_message msg_idx", e))?;
                    }
                }

                let new_message_count = (message_count - deleted_count).max(0);
                let (last_preview, last_full, last_date) = if new_message_count == 0 {
                    (String::new(), String::new(), String::new())
                } else {
                    let (mes, send_date): (String, String) = tx
                        .query_row(
                            "SELECT mes, send_date FROM chat_messages
                             WHERE chat_id = ?1 AND msg_idx = ?2",
                            params![chat_id, new_message_count - 1],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .map_err(|e| map_sqlite_error("Load new tail chat_message after delete", e))?;
                    (truncate_preview(&mes, 400), mes, send_date)
                };

                let now = now_epoch_ms();
                let next_revision = current_revision + 1;
                tx.execute(
                    "UPDATE chats
                     SET message_count = ?1,
                         last_message_preview = ?2,
                         last_message_full = ?3,
                         last_message_date = ?4,
                         last_message_epoch_ms = ?5,
                         byte_size = MAX(0, byte_size - ?6),
                         revision = ?7,
                         updated_at_ms = ?8
                     WHERE id = ?9",
                    params![
                        new_message_count,
                        last_preview,
                        last_full,
                        last_date,
                        now,
                        deleted_bytes,
                        next_revision,
                        now,
                        chat_id,
                    ],
                )
                .map_err(|e| map_sqlite_error("Update chat summary after delete", e))?;

                let (projection, revision) =
                    if (any_deleted_had_state_id || metadata_bytes.is_some())
                        && new_message_count > 0
                    {
                        let projection =
                            Self::reconcile_chat_variables(tx, kind, &owner_key, &stem)?;
                        let rev = read_authoritative_revision(tx, kind, &owner_key, &stem)?;
                        (projection, rev)
                    } else {
                        (None, next_revision)
                    };

                Ok(ChatCommitResult {
                    revision,
                    projection,
                })
            })
            .await
    }

    pub(super) async fn switch_chat_swipe_internal(
        &self,
        request: SwitchChatSwipeRequest,
    ) -> Result<ChatCommitResult, DomainError> {
        let (kind, owner_key, stem) = Self::target_keys(&request.target)?;
        validate_required_expected_revision(request.expected_revision)?;
        let msg_idx = i64::try_from(request.msg_idx).map_err(|_| {
            DomainError::InvalidData(format!(
                "Message index {} exceeds SQLite range",
                request.msg_idx
            ))
        })?;
        let swipe_id = request.swipe_id;
        let metadata_bytes = validate_optional_metadata_json(request.metadata_json)?;
        let expected_revision = request.expected_revision;

        self.library
            .tx_async(move |tx| {
                let (chat_id, message_count, current_revision): (i64, i64, i64) = require_chat_row(
                    tx,
                    kind,
                    &owner_key,
                    &stem,
                    "id, message_count, revision",
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    "Load chat for switch_chat_swipe",
                )?;
                check_expected_revision(
                    kind,
                    &owner_key,
                    &stem,
                    expected_revision,
                    current_revision,
                )?;
                if msg_idx >= message_count {
                    return Err(DomainError::InvalidData(format!(
                        "Message index {msg_idx} out of bounds for chat with {message_count} messages"
                    )));
                }

                let existing_raw: String = tx
                    .query_row(
                        "SELECT raw_json FROM chat_messages WHERE chat_id = ?1 AND msg_idx = ?2",
                        params![chat_id, msg_idx],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("Load chat_message for switch_chat_swipe", e))?;

                let mut message: Value = serde_json::from_str(&existing_raw).map_err(|e| {
                    DomainError::InvalidData(format!("Invalid stored chat message: {e}"))
                })?;
                if !message.is_object() {
                    return Err(DomainError::InvalidData(
                        "Stored chat message must be a JSON object".to_string(),
                    ));
                }

                let old_state_id = extract_message_state_id(&message);

                let target_mes = message
                    .get("swipes")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.get(swipe_id))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .ok_or_else(|| {
                        DomainError::InvalidData(format!(
                            "Swipe index {swipe_id} is unavailable on message {msg_idx}"
                        ))
                    })?;

                let target_info = message
                    .get("swipe_info")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.get(swipe_id))
                    .and_then(Value::as_object)
                    .cloned();

                let obj = message.as_object_mut().expect("validated object");
                obj.insert("swipe_id".to_string(), Value::from(swipe_id));
                obj.insert("mes".to_string(), Value::String(target_mes.clone()));

                if let Some(info) = target_info {
                    match info.get("send_date").filter(|v| !v.is_null()) {
                        Some(v) => {
                            obj.insert("send_date".to_string(), v.clone());
                        }
                        None => {
                            obj.remove("send_date");
                        }
                    }
                    match info.get("gen_started").filter(|v| !v.is_null()) {
                        Some(v) => {
                            obj.insert("gen_started".to_string(), v.clone());
                        }
                        None => {
                            obj.remove("gen_started");
                        }
                    }
                    match info.get("gen_finished").filter(|v| !v.is_null()) {
                        Some(v) => {
                            obj.insert("gen_finished".to_string(), v.clone());
                        }
                        None => {
                            obj.remove("gen_finished");
                        }
                    }
                    match info.get("extra").filter(|v| v.is_object()) {
                        Some(v) => {
                            obj.insert("extra".to_string(), v.clone());
                        }
                        None => {
                            obj.insert("extra".to_string(), Value::Object(Map::new()));
                        }
                    }
                } else {
                    obj.remove("send_date");
                    obj.remove("gen_started");
                    obj.remove("gen_finished");
                    obj.insert("extra".to_string(), Value::Object(Map::new()));
                }

                if let Some(ref bytes) = metadata_bytes {
                    Self::update_chat_metadata_in_tx(
                        tx,
                        kind,
                        &owner_key,
                        &stem,
                        bytes,
                        None,
                        Some(current_revision),
                    )?;
                }

                let new_state_id = extract_message_state_id(&message);
                let next_send_date = message
                    .get("send_date")
                    .map(|v| match v {
                        Value::String(s) => s.clone(),
                        Value::Number(n) => n.to_string(),
                        _ => String::new(),
                    })
                    .unwrap_or_default();
                let next_raw = serde_json::to_string(&message).map_err(|e| {
                    DomainError::InternalError(format!("Serialize switched swipe message: {e}"))
                })?;

                tx.execute(
                    "UPDATE chat_messages
                     SET send_date = ?1, mes = ?2, raw_json = ?3
                     WHERE chat_id = ?4 AND msg_idx = ?5",
                    params![next_send_date, target_mes, next_raw, chat_id, msg_idx],
                )
                .map_err(|e| map_sqlite_error("Update chat_message after swipe switch", e))?;

                let now = now_epoch_ms();
                let next_revision = current_revision + 1;
                let byte_delta = next_raw.len() as i64 - existing_raw.len() as i64;
                if msg_idx + 1 == message_count {
                    let preview = truncate_preview(&target_mes, 400);
                    tx.execute(
                        "UPDATE chats
                         SET last_message_preview = ?1,
                             last_message_full = ?2,
                             last_message_date = ?3,
                             last_message_epoch_ms = ?4,
                             byte_size = MAX(0, byte_size + ?5),
                             revision = ?6,
                             updated_at_ms = ?7
                         WHERE id = ?8",
                        params![
                            preview,
                            target_mes,
                            next_send_date,
                            now,
                            byte_delta,
                            next_revision,
                            now,
                            chat_id,
                        ],
                    )
                    .map_err(|e| map_sqlite_error("Update tail chat summary after swipe switch", e))?;
                } else {
                    tx.execute(
                        "UPDATE chats
                         SET byte_size = MAX(0, byte_size + ?1),
                             revision = ?2,
                             updated_at_ms = ?3
                         WHERE id = ?4",
                        params![byte_delta, next_revision, now, chat_id],
                    )
                    .map_err(|e| {
                        map_sqlite_error("Update non-tail chat summary after swipe switch", e)
                    })?;
                }

                let (projection, revision) =
                    if old_state_id != new_state_id || metadata_bytes.is_some() {
                        let projection =
                            Self::reconcile_chat_variables(tx, kind, &owner_key, &stem)?;
                        let rev = read_authoritative_revision(tx, kind, &owner_key, &stem)?;
                        (projection, rev)
                    } else {
                        (None, next_revision)
                    };

                Ok(ChatCommitResult {
                    revision,
                    projection,
                })
            })
            .await
    }

    pub(super) async fn update_chat_metadata_direct_internal(
        &self,
        request: UpdateChatMetadataRequest,
    ) -> Result<ChatCommitResult, DomainError> {
        let (kind, owner_key, stem) = Self::target_keys(&request.target)?;
        validate_required_expected_revision(request.expected_revision)?;
        let metadata_bytes = request.metadata_json.into_bytes();
        let namespace = request.namespace;
        let expected_revision = request.expected_revision;

        self.library
            .tx_async(move |tx| {
                if let Some(ns) = namespace.as_deref() {
                    let revision = Self::update_chat_metadata_in_tx(
                        tx,
                        kind,
                        &owner_key,
                        &stem,
                        &metadata_bytes,
                        Some(ns),
                        Some(expected_revision),
                    )?;
                    return Ok(ChatCommitResult {
                        revision,
                        projection: None,
                    });
                }

                Self::update_chat_metadata_in_tx(
                    tx,
                    kind,
                    &owner_key,
                    &stem,
                    &metadata_bytes,
                    None,
                    Some(expected_revision),
                )?;
                let projection = Self::reconcile_chat_variables(tx, kind, &owner_key, &stem)?;
                let revision = read_authoritative_revision(tx, kind, &owner_key, &stem)?;
                Ok(ChatCommitResult {
                    revision,
                    projection,
                })
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{Map, Value, json};
    use tt_contracts::chat::{
        AppendChatMessageRequest, ChatTarget, DeleteChatMessagesRequest, SwitchChatSwipeRequest,
        UpdateChatMessageRequest, UpdateChatMetadataRequest,
    };
    use tt_domain::errors::DomainError;
    use tt_domain::models::chat_state::{ChatStateVersion, chat_workspace_key};
    use tt_domain::models::settings::ChatBackupSettings;
    use tt_ports::repositories::chat_commit_repository::{
        ChatCommitOperation, ChatCommitRepository, ColdSwipeCommitSource,
    };
    use tt_ports::repositories::chat_repository::ChatRepository;

    use super::*;
    use crate::repositories::chat_state::{commit_version_in_tx, prepare_version_for_commit};
    use crate::sqlite::SqliteLibrary;

    fn test_repo(temp: &tempfile::TempDir) -> (Arc<SqliteLibrary>, SqliteChatRepository) {
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo = SqliteChatRepository::new(
            Arc::clone(&lib),
            ChatBackupSettings::default(),
            Arc::default(),
            4 * 1024 * 1024,
        );
        (lib, repo)
    }

    async fn seed_chat(repo: &SqliteChatRepository, target: ChatTarget, payload: &str) -> i64 {
        let begin = repo
            .begin_with_expected_revision(
                target,
                ChatCommitOperation::Payload {
                    force: false,
                    cold_source: None,
                },
                None,
            )
            .await
            .expect("begin seed");
        repo.append(&begin.session_id, 0, payload.as_bytes())
            .await
            .expect("append seed");
        let (_, _, rev) = repo
            .finish_with_revision(&begin.session_id, payload.len() as u64)
            .await
            .expect("finish seed");
        rev
    }

    async fn seed_state_version(
        lib: &Arc<SqliteLibrary>,
        kind: &str,
        stable_id: &str,
        state_id: &str,
        vars: &[(&str, Value)],
    ) {
        let workspace = chat_workspace_key(kind, stable_id);
        let mut map = Map::new();
        for (k, v) in vars {
            map.insert((*k).to_string(), v.clone());
        }
        let version = ChatStateVersion {
            workspace_key: workspace,
            state_id: state_id.to_string(),
            variables: map,
            ..ChatStateVersion::empty_root("", 100)
        };
        lib.tx_async(move |tx| {
            commit_version_in_tx(tx, prepare_version_for_commit(version)?, true)?;
            Ok(())
        })
        .await
        .expect("commit state version");
    }

    #[tokio::test]
    async fn granular_chat_ops_append_update_cold_delete_compact_swipe_and_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let (lib, repo) = test_repo(&temp);
        let target = ChatTarget::Character {
            character_id: "Alice".to_string(),
            file_name: "granular".to_string(),
        };

        let initial = concat!(
            r#"{"user_name":"You","character_name":"Alice","chat_metadata":{"integrity":"gran-1"}}"#,
            "\n",
            r#"{"name":"You","is_user":true,"mes":"Initial greeting alpha","send_date":"2026-01-01"}"#,
            "\n",
            r#"{"name":"Alice","is_user":false,"mes":"Swipe zero nebula","send_date":"2026-01-02","swipe_id":0,"swipes":["Swipe zero nebula","Swipe one aurora","Swipe two pulsar"],"swipe_info":[{"send_date":"2026-01-02","gen_started":"t0s","gen_finished":"t0f","extra":{"token_count":10}},{"send_date":"2026-01-03","gen_started":"t1s","gen_finished":"t1f","extra":{"token_count":20,"tauritavern":{"stateId":"state-swipe-1"}}},{"send_date":"2026-01-04","extra":{"token_count":30}}]}"#,
            "\n"
        );
        let rev = seed_chat(&repo, target.clone(), initial).await;
        assert_eq!(rev, 1);

        seed_state_version(
            &lib,
            "character",
            "gran-1",
            "state-swipe-1",
            &[("mood", json!("aurora"))],
        )
        .await;
        seed_state_version(
            &lib,
            "character",
            "gran-1",
            "state-tail-2",
            &[("mood", json!("comet"))],
        )
        .await;

        // 1. append_chat_message (plain message, no stateId -> skips reconcile, updates FTS5 & summary)
        let r_append = repo
            .append_chat_message(AppendChatMessageRequest {
                target: target.clone(),
                message_json: r#"{"name":"You","is_user":true,"mes":"Appended quasar message","send_date":"2026-01-05"}"#.to_string(),
                metadata_json: None,
                expected_revision: rev,
            })
            .await
            .unwrap();
        assert_eq!(r_append.revision, 2);
        assert!(r_append.projection.is_none());

        let summary = repo
            .get_character_chat_summary("Alice", "granular", false)
            .await
            .unwrap();
        assert_eq!(summary.message_count, 3);
        assert_eq!(summary.preview, "Appended quasar message");
        assert_eq!(summary.revision, Some(2));
        assert_eq!(
            repo.search_chats("quasar", Some("Alice"))
                .await
                .unwrap()
                .len(),
            1
        );

        // 2. update_chat_message on non-tail message WITH tt_swipe_cold preserves unloaded swipes in-memory
        let cold_update_json = serde_json::to_string(&json!({
            "name": "Alice",
            "is_user": false,
            "mes": "Edited swipe zero nebula",
            "send_date": "2026-01-02",
            "swipe_id": 0,
            "swipes": ["Edited swipe zero nebula", null, null],
            "swipe_info": [
                {"send_date": "2026-01-02", "gen_started": "t0s", "gen_finished": "t0f", "extra": {"token_count": 11}},
                null,
                null
            ],
            "tt_swipe_cold": {"sourceId": 42, "record": 2}
        }))
        .unwrap();
        let r_update = repo
            .update_chat_message(UpdateChatMessageRequest {
                target: target.clone(),
                msg_idx: 1,
                message_json: cold_update_json,
                metadata_json: None,
                expected_revision: 2,
            })
            .await
            .unwrap();
        assert_eq!(r_update.revision, 3);
        assert!(r_update.projection.is_none());

        let msg1 = repo
            .get_character_chat_raw_message("Alice", "granular", 1)
            .await
            .unwrap()
            .unwrap();
        assert!(msg1.get("tt_swipe_cold").is_none());
        assert_eq!(msg1["mes"], "Edited swipe zero nebula");
        assert_eq!(msg1["swipes"][0], "Edited swipe zero nebula");
        assert_eq!(msg1["swipes"][1], "Swipe one aurora");
        assert_eq!(msg1["swipes"][2], "Swipe two pulsar");
        assert_eq!(
            msg1["swipe_info"][1]["extra"]["tauritavern"]["stateId"],
            "state-swipe-1"
        );
        // Tail summary untouched by non-tail edit.
        let summary_after_mid_edit = repo
            .get_character_chat_summary("Alice", "granular", false)
            .await
            .unwrap();
        assert_eq!(summary_after_mid_edit.preview, "Appended quasar message");

        // 3. switch_chat_swipe on msg 1 from swipe 0 -> swipe 1 (different stateId triggers projection!)
        let r_swipe = repo
            .switch_chat_swipe(SwitchChatSwipeRequest {
                target: target.clone(),
                msg_idx: 1,
                swipe_id: 1,
                metadata_json: None,
                expected_revision: 3,
            })
            .await
            .unwrap();
        assert!(r_swipe.revision >= 4);
        let proj = r_swipe.projection.expect("swipe stateId projection");
        assert_eq!(proj.state_id, "state-swipe-1");
        assert_eq!(proj.variables.get("mood"), Some(&json!("aurora")));

        let msg1_swiped = repo
            .get_character_chat_raw_message("Alice", "granular", 1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(msg1_swiped["swipe_id"], 1);
        assert_eq!(msg1_swiped["mes"], "Swipe one aurora");
        assert_eq!(msg1_swiped["send_date"], "2026-01-03");
        assert_eq!(msg1_swiped["gen_started"], "t1s");
        assert_eq!(msg1_swiped["gen_finished"], "t1f");
        assert_eq!(msg1_swiped["extra"]["token_count"], 20);
        // All swipes remain intact in SQLite.
        assert_eq!(msg1_swiped["swipes"].as_array().unwrap().len(), 3);
        assert_eq!(
            repo.search_chats("aurora", Some("Alice"))
                .await
                .unwrap()
                .len(),
            1
        );

        // Switching to swipe 2 (no gen_started/gen_finished, no stateId) clears old gen timestamps & extra!
        let r_swipe2 = repo
            .switch_chat_swipe(SwitchChatSwipeRequest {
                target: target.clone(),
                msg_idx: 1,
                swipe_id: 2,
                metadata_json: None,
                expected_revision: r_swipe.revision,
            })
            .await
            .unwrap();
        let msg1_swiped2 = repo
            .get_character_chat_raw_message("Alice", "granular", 1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(msg1_swiped2["mes"], "Swipe two pulsar");
        assert!(msg1_swiped2.get("gen_started").is_none());
        assert!(msg1_swiped2.get("gen_finished").is_none());
        assert_eq!(msg1_swiped2["extra"]["token_count"], 30);
        assert!(msg1_swiped2["extra"].get("tauritavern").is_none());

        // 4. Append another tail message with stateId, then delete middle message + verify compaction & FTS5
        let r_append2 = repo
            .append_chat_message(AppendChatMessageRequest {
                target: target.clone(),
                message_json: r#"{"name":"Alice","is_user":false,"mes":"Tail comet beacon","send_date":"2026-01-06","extra":{"tauritavern":{"stateId":"state-tail-2"}}}"#.to_string(),
                metadata_json: None,
                expected_revision: r_swipe2.revision,
            })
            .await
            .unwrap();
        assert_eq!(
            r_append2.projection.as_ref().map(|p| p.state_id.as_str()),
            Some("state-tail-2")
        );

        // Current messages: [0: Initial greeting alpha, 1: Swipe two pulsar, 2: Appended quasar, 3: Tail comet beacon]
        // Delete indices [2, 0] (unsorted!) -> remaining should compact to [0: Swipe two pulsar, 1: Tail comet beacon].
        let r_del = repo
            .delete_chat_messages(DeleteChatMessagesRequest {
                target: target.clone(),
                msg_indices: vec![2, 0, 2],
                metadata_json: None,
                expected_revision: r_append2.revision,
            })
            .await
            .unwrap();
        assert_eq!(r_del.revision, r_append2.revision + 1);
        let summary_del = repo
            .get_character_chat_summary("Alice", "granular", false)
            .await
            .unwrap();
        assert_eq!(summary_del.message_count, 2);
        assert_eq!(summary_del.preview, "Tail comet beacon");

        let read_all = repo
            .read_character_chat_messages("Alice", "granular", &[0, 1])
            .await
            .unwrap();
        assert_eq!(read_all.total_messages, 2);
        assert_eq!(read_all.messages[0].text, "Swipe two pulsar");
        assert_eq!(read_all.messages[1].text, "Tail comet beacon");

        // FTS5 reflects deletions and preserves surviving compacted rows.
        assert!(
            repo.search_chats("quasar", Some("Alice"))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            repo.search_chats("greeting", Some("Alice"))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            repo.search_chats("pulsar", Some("Alice"))
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            repo.search_chats("beacon", Some("Alice"))
                .await
                .unwrap()
                .len(),
            1
        );

        // 5. update_chat_metadata direct O(1): full metadata + namespace extension
        let r_meta = repo
            .update_chat_metadata(UpdateChatMetadataRequest {
                target: target.clone(),
                metadata_json: r#"{"integrity":"gran-1","variables":{"mood":"edited_direct"},"note":"direct-o1"}"#.to_string(),
                namespace: None,
                expected_revision: r_del.revision,
            })
            .await
            .unwrap();
        assert!(r_meta.revision > r_del.revision);
        let meta_proj = r_meta.projection.expect("direct metadata projection");
        assert!(meta_proj.pointer_written);
        assert_eq!(
            meta_proj.variables.get("mood"),
            Some(&json!("edited_direct"))
        );

        let r_ext = repo
            .update_chat_metadata(UpdateChatMetadataRequest {
                target: target.clone(),
                metadata_json: r#"{"flag":true}"#.to_string(),
                namespace: Some("myExt".to_string()),
                expected_revision: r_meta.revision,
            })
            .await
            .unwrap();
        assert_eq!(r_ext.revision, r_meta.revision + 1);
        assert!(r_ext.projection.is_none());
        let raw_meta = repo
            .get_character_chat_metadata("Alice", "granular")
            .await
            .unwrap();
        assert!(raw_meta.get().contains("\"myExt\":{\"flag\":true}"));
        assert!(raw_meta.get().contains("\"note\":\"direct-o1\""));

        // Deleting all remaining messages empties the chat cleanly.
        let r_del_all = repo
            .delete_chat_messages(DeleteChatMessagesRequest {
                target,
                msg_indices: vec![0, 1],
                metadata_json: None,
                expected_revision: r_ext.revision,
            })
            .await
            .unwrap();
        assert_eq!(r_del_all.revision, r_ext.revision + 1);
        let empty_summary = repo
            .get_character_chat_summary("Alice", "granular", false)
            .await
            .unwrap();
        assert_eq!(empty_summary.message_count, 0);
        assert_eq!(empty_summary.preview, "");
    }

    #[tokio::test]
    async fn granular_chat_ops_reject_stale_revision_with_zero_mutation() {
        let temp = tempfile::tempdir().unwrap();
        let (_, repo) = test_repo(&temp);
        let target = ChatTarget::Character {
            character_id: "Alice".to_string(),
            file_name: "occ-granular".to_string(),
        };
        let initial = concat!(
            r#"{"user_name":"You","character_name":"Alice","chat_metadata":{"integrity":"occ-g1","note":"orig"}}"#,
            "\n",
            r#"{"name":"Alice","is_user":false,"mes":"v1","swipe_id":0,"swipes":["v1","v2"],"swipe_info":[{},{}]}"#,
            "\n"
        );
        let rev = seed_chat(&repo, target.clone(), initial).await;
        assert_eq!(rev, 1);
        let stale = 999;

        assert!(matches!(
            repo.append_chat_message(AppendChatMessageRequest {
                target: target.clone(),
                message_json: r#"{"name":"You","is_user":true,"mes":"clobber"}"#.to_string(),
                metadata_json: None,
                expected_revision: stale,
            })
            .await,
            Err(DomainError::Conflict(_))
        ));
        assert!(matches!(
            repo.update_chat_message(UpdateChatMessageRequest {
                target: target.clone(),
                msg_idx: 0,
                message_json: r#"{"name":"Alice","is_user":false,"mes":"clobber"}"#.to_string(),
                metadata_json: None,
                expected_revision: stale,
            })
            .await,
            Err(DomainError::Conflict(_))
        ));
        assert!(matches!(
            repo.delete_chat_messages(DeleteChatMessagesRequest {
                target: target.clone(),
                msg_indices: vec![0],
                metadata_json: None,
                expected_revision: stale,
            })
            .await,
            Err(DomainError::Conflict(_))
        ));
        assert!(matches!(
            repo.switch_chat_swipe(SwitchChatSwipeRequest {
                target: target.clone(),
                msg_idx: 0,
                swipe_id: 1,
                metadata_json: None,
                expected_revision: stale,
            })
            .await,
            Err(DomainError::Conflict(_))
        ));
        assert!(matches!(
            repo.update_chat_metadata(UpdateChatMetadataRequest {
                target: target.clone(),
                metadata_json: r#"{"integrity":"occ-g1","note":"clobber"}"#.to_string(),
                namespace: None,
                expected_revision: stale,
            })
            .await,
            Err(DomainError::Conflict(_))
        ));

        // Verify zero mutation occurred across all 5 conflicts.
        assert_eq!(
            repo.get_chat_revision("Alice", "occ-granular")
                .await
                .unwrap(),
            Some(1)
        );
        let raw_bytes = String::from_utf8(
            repo.get_chat_payload_bytes("Alice", "occ-granular")
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(raw_bytes.contains("\"note\":\"orig\""));
        assert!(raw_bytes.contains("\"mes\":\"v1\""));
        assert!(!raw_bytes.contains("clobber"));
    }

    #[tokio::test]
    async fn restore_payload_bytes_matches_disk_restore_payload_byte_for_byte() {
        let temp = tempfile::tempdir().unwrap();
        let (_, repo) = test_repo(&temp);
        let target = ChatTarget::Character {
            character_id: "Alice".to_string(),
            file_name: "cold-parity".to_string(),
        };
        let payload = concat!(
            r#"{"user_name":"You","character_name":"Alice","chat_metadata":{"integrity":"cold-p1"}}"#,
            "\n",
            r#"{"name":"Alice","is_user":false,"mes":"active-0","swipe_id":0,"swipes":["active-0","hidden-secret-1","hidden-secret-2"],"swipe_info":[{"k":0},{"k":1},{"k":2}]}"#,
            "\n",
            r#"{"name":"You","is_user":true,"mes":"tail"}"#,
            "\n"
        );
        seed_chat(&repo, target.clone(), payload).await;

        let swipe_src = repo.open_swipe_source(target.clone()).await.unwrap();
        let mut reader = Arc::clone(&swipe_src).projection(11);
        let mut projected = Vec::new();
        loop {
            let chunk = reader.read_chunk(4096).await.unwrap();
            if chunk.is_empty() {
                break;
            }
            projected.extend_from_slice(&chunk);
        }
        assert!(String::from_utf8_lossy(&projected).contains("tt_swipe_cold"));

        // Compare in-memory restore_payload_bytes against legacy disk restore_payload.
        let in_mem = Arc::clone(&swipe_src)
            .restore_payload_bytes(11, projected.clone())
            .await
            .unwrap();

        let disk_in = temp.path().join("in.jsonl");
        let disk_out = temp.path().join("out.jsonl");
        std::fs::write(&disk_in, &projected).unwrap();
        let disk_meta = Arc::clone(&swipe_src)
            .restore_payload(11, &disk_in, &disk_out, true)
            .await
            .unwrap();
        let disk_bytes = std::fs::read(&disk_out).unwrap();

        assert_eq!(in_mem, disk_bytes);
        assert_eq!(in_mem.len() as u64, disk_meta.size);
        let text = String::from_utf8(in_mem).unwrap();
        assert!(text.contains("hidden-secret-1"));
        assert!(text.contains("hidden-secret-2"));
        assert!(!text.contains("tt_swipe_cold"));

        // Also confirm full commit path uses in-memory restore without errors.
        let begin = repo
            .begin(
                target,
                ChatCommitOperation::Payload {
                    force: false,
                    cold_source: Some(ColdSwipeCommitSource {
                        id: 11,
                        source: swipe_src,
                    }),
                },
            )
            .await
            .unwrap();
        repo.append(&begin.session_id, 0, &projected).await.unwrap();
        repo.finish_with_revision(&begin.session_id, projected.len() as u64)
            .await
            .unwrap();
        let persisted = String::from_utf8(
            repo.get_chat_payload_bytes("Alice", "cold-parity")
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(persisted.contains("hidden-secret-2"));
        assert!(!persisted.contains("tt_swipe_cold"));
    }

    #[tokio::test]
    async fn reconcile_chat_variables_o1_parity_system_filter_and_backward_state_id() {
        let temp = tempfile::tempdir().unwrap();
        let (lib, repo) = test_repo(&temp);
        let target = ChatTarget::Character {
            character_id: "Alice".to_string(),
            file_name: "reconcile-o1".to_string(),
        };

        seed_state_version(
            &lib,
            "character",
            "rec-1",
            "state-true",
            &[("hp", json!(88))],
        )
        .await;
        seed_state_version(
            &lib,
            "character",
            "rec-1",
            "state-inactive",
            &[("hp", json!(1))],
        )
        .await;

        // Build chat with:
        // msg 0: normal user message with true active stateId = "state-true" (non-system #1)
        // msg 1: system message (is_user=false, is_system=true -> role='system', excluded from scan_len!)
        // msg 2: hidden user message (is_user=true, is_system=true -> role='user', ALSO excluded from scan_len!)
        // msg 3: assistant message whose text mentions `"stateId"` AND `"is_system":true`, plus inactive swipe 1
        //        has state-inactive while active swipe 0 has NO stateId (non-system #2)
        // msg 4: tail user message with no stateId (non-system #3)
        // => Total non-system scan_message_count MUST be 3, and resolved pointer MUST be "state-true"!
        // With timedWorldInfo sticky { start: 1, end: 5, protected: false } at scan_len = 3 -> remaining = 2!
        let payload = concat!(
            r#"{"user_name":"You","character_name":"Alice","chat_metadata":{"integrity":"rec-1","timedWorldInfo":{"sticky":{"Lore.7":{"start":1,"end":5,"protected":false}}}}}"#,
            "\n",
            r#"{"name":"You","is_user":true,"is_system":false,"mes":"m0","extra":{"tauritavern":{"stateId":"state-true"}}}"#,
            "\n",
            r#"{"name":"System","is_user":false,"is_system":true,"mes":"sys hidden"}"#,
            "\n",
            r#"{"name":"You","is_user":true,"is_system":true,"mes":"user hidden"}"#,
            "\n",
            r#"{"name":"Alice","is_user":false,"mes":"Literal stateId and \"is_system\":true inside text","swipe_id":0,"swipes":["Literal stateId and \"is_system\":true inside text","alt"],"swipe_info":[{},{"extra":{"tauritavern":{"stateId":"state-inactive"}}}]}"#,
            "\n",
            r#"{"name":"You","is_user":true,"mes":"tail plain"}"#,
            "\n"
        );

        let begin = repo
            .begin(
                target,
                ChatCommitOperation::Payload {
                    force: false,
                    cold_source: None,
                },
            )
            .await
            .unwrap();
        repo.append(&begin.session_id, 0, payload.as_bytes())
            .await
            .unwrap();
        let (_, projection, _) = repo
            .finish_with_revision(&begin.session_id, payload.len() as u64)
            .await
            .unwrap();

        let proj = projection.expect("reconciled projection");
        // Backward scan skipped msg 3 (false positive text + inactive swipe) and resolved msg 0's state-true,
        // then forked a new version because timedWorldInfo was edited on commit.
        assert!(proj.pointer_written);
        assert_eq!(proj.variables.get("hp"), Some(&json!(88)));
        assert_eq!(proj.message_index, 4);
        assert_eq!(
            proj.timed_world_info,
            Some(json!({
                "sticky": { "Lore#7": 2 },
                "cooldown": {}
            }))
        );
    }

    #[tokio::test]
    async fn reconcile_chat_variables_skips_state_scan_without_versions_and_still_creates_first_version()
     {
        let temp = tempfile::tempdir().unwrap();
        let (_, repo) = test_repo(&temp);
        let target = ChatTarget::Character {
            character_id: "Alice".to_string(),
            file_name: "reconcile-no-versions".to_string(),
        };
        let initial = concat!(
            r#"{"user_name":"You","character_name":"Alice","chat_metadata":{"integrity":"no-ver-1"}}"#,
            "\n",
            r#"{"name":"Alice","is_user":false,"mes":"Mentions literal stateId and persistStateId in prose"}"#,
            "\n"
        );
        let rev1 = seed_chat(&repo, target.clone(), initial).await;

        // 1. Append with metadata (no variable edits) and no state versions in workspace:
        //    reconcile_chat_variables runs, skips INSTR scan in O(1), and returns no projection.
        let r1 = repo
            .append_chat_message(AppendChatMessageRequest {
                target: target.clone(),
                message_json: r#"{"name":"You","is_user":true,"mes":"plain user turn"}"#
                    .to_string(),
                metadata_json: Some(r#"{"integrity":"no-ver-1"}"#.to_string()),
                expected_revision: rev1,
            })
            .await
            .unwrap();
        assert!(r1.projection.is_none());

        // 2. First variable edit still commits a root state version and binds the pointer.
        let r2 = repo
            .append_chat_message(AppendChatMessageRequest {
                target: target.clone(),
                message_json: r#"{"name":"Alice","is_user":false,"mes":"var updated"}"#.to_string(),
                metadata_json: Some(
                    r#"{"integrity":"no-ver-1","variables":{"gold":42}}"#.to_string(),
                ),
                expected_revision: r1.revision,
            })
            .await
            .unwrap();
        let proj2 = r2.projection.expect("first variable edit commits version");
        assert!(proj2.pointer_written);
        assert_eq!(proj2.variables.get("gold"), Some(&json!(42)));

        // 3. Subsequent append with unchanged metadata now sees workspace has versions, resolves
        //    backward pointer, and preserves gold=42 without forking a new version.
        let r3 = repo
            .append_chat_message(AppendChatMessageRequest {
                target,
                message_json: r#"{"name":"You","is_user":true,"mes":"follow-up"}"#.to_string(),
                metadata_json: Some(
                    r#"{"integrity":"no-ver-1","variables":{"gold":42}}"#.to_string(),
                ),
                expected_revision: r2.revision,
            })
            .await
            .unwrap();
        let proj3 = r3.projection.expect("inherits committed state version");
        assert!(!proj3.pointer_written);
        assert_eq!(proj3.state_id, proj2.state_id);
        assert_eq!(proj3.variables.get("gold"), Some(&json!(42)));
    }

    #[tokio::test]
    async fn c2_r1_02_granular_chat_ops_reject_invalid_non_positive_expected_revision_with_zero_mutation()
     {
        let temp = tempfile::tempdir().unwrap();
        let (_, repo) = test_repo(&temp);
        let target = ChatTarget::Character {
            character_id: "Alice".to_string(),
            file_name: "cas-required".to_string(),
        };
        let initial = concat!(
            r#"{"user_name":"You","character_name":"Alice","chat_metadata":{"integrity":"cas-1","note":"untouched"}}"#,
            "\n",
            r#"{"name":"Alice","is_user":false,"mes":"orig","swipe_id":0,"swipes":["orig","alt"],"swipe_info":[{},{}]}"#,
            "\n"
        );
        let rev = seed_chat(&repo, target.clone(), initial).await;
        assert_eq!(rev, 1);

        for invalid_rev in [0, -1, -42] {
            assert!(matches!(
                repo.append_chat_message(AppendChatMessageRequest {
                    target: target.clone(),
                    message_json: r#"{"name":"You","is_user":true,"mes":"clobber"}"#.to_string(),
                    metadata_json: None,
                    expected_revision: invalid_rev,
                })
                .await,
                Err(DomainError::InvalidData(_))
            ));
            assert!(matches!(
                repo.update_chat_message(UpdateChatMessageRequest {
                    target: target.clone(),
                    msg_idx: 0,
                    message_json: r#"{"name":"Alice","is_user":false,"mes":"clobber"}"#.to_string(),
                    metadata_json: None,
                    expected_revision: invalid_rev,
                })
                .await,
                Err(DomainError::InvalidData(_))
            ));
            assert!(matches!(
                repo.delete_chat_messages(DeleteChatMessagesRequest {
                    target: target.clone(),
                    msg_indices: vec![0],
                    metadata_json: None,
                    expected_revision: invalid_rev,
                })
                .await,
                Err(DomainError::InvalidData(_))
            ));
            assert!(matches!(
                repo.switch_chat_swipe(SwitchChatSwipeRequest {
                    target: target.clone(),
                    msg_idx: 0,
                    swipe_id: 1,
                    metadata_json: None,
                    expected_revision: invalid_rev,
                })
                .await,
                Err(DomainError::InvalidData(_))
            ));
            assert!(matches!(
                repo.update_chat_metadata(UpdateChatMetadataRequest {
                    target: target.clone(),
                    metadata_json: r#"{"integrity":"cas-1","note":"clobber"}"#.to_string(),
                    namespace: None,
                    expected_revision: invalid_rev,
                })
                .await,
                Err(DomainError::InvalidData(_))
            ));
        }

        // Verify SQLite remained 100% untouched.
        assert_eq!(
            repo.get_chat_revision("Alice", "cas-required")
                .await
                .unwrap(),
            Some(1)
        );
        let summary = repo
            .get_character_chat_summary("Alice", "cas-required", true)
            .await
            .unwrap();
        assert_eq!(summary.message_count, 1);
        assert_eq!(summary.preview, "orig");
        let meta = repo
            .get_character_chat_metadata("Alice", "cas-required")
            .await
            .unwrap();
        assert!(meta.get().contains("\"note\":\"untouched\""));
        assert!(!meta.get().contains("clobber"));
    }

    #[tokio::test]
    async fn c2_r1_03_granular_message_ops_persist_optional_metadata_atomically_and_reconcile() {
        let temp = tempfile::tempdir().unwrap();
        let (_, repo) = test_repo(&temp);
        let target = ChatTarget::Character {
            character_id: "Alice".to_string(),
            file_name: "atomic-meta".to_string(),
        };
        let initial = concat!(
            r#"{"user_name":"You","character_name":"Alice","chat_metadata":{"integrity":"atom-1"}}"#,
            "\n",
            r#"{"name":"Alice","is_user":false,"mes":"m0","swipe_id":0,"swipes":["m0","m0-s1"],"swipe_info":[{},{}]}"#,
            "\n"
        );
        let mut rev = seed_chat(&repo, target.clone(), initial).await;
        assert_eq!(rev, 1);

        // Invalid metadata JSON or mismatched integrity must roll back the entire transaction.
        assert!(matches!(
            repo.update_chat_message(UpdateChatMessageRequest {
                target: target.clone(),
                msg_idx: 0,
                message_json: r#"{"name":"Alice","is_user":false,"mes":"should-rollback"}"#
                    .to_string(),
                metadata_json: Some("{broken-json".to_string()),
                expected_revision: rev,
            })
            .await,
            Err(DomainError::InvalidData(_))
        ));
        assert!(matches!(
            repo.update_chat_message(UpdateChatMessageRequest {
                target: target.clone(),
                msg_idx: 0,
                message_json: r#"{"name":"Alice","is_user":false,"mes":"should-rollback"}"#.to_string(),
                metadata_json: Some(r#"{"integrity":"wrong-id","tainted":true}"#.to_string()),
                expected_revision: rev,
            })
            .await,
            Err(DomainError::InvalidData(msg)) if msg == "integrity"
        ));
        assert_eq!(
            repo.get_character_chat_raw_message("Alice", "atomic-meta", 0)
                .await
                .unwrap()
                .unwrap()["mes"],
            "m0"
        );
        assert_eq!(
            repo.get_chat_revision("Alice", "atomic-meta")
                .await
                .unwrap(),
            Some(1)
        );

        // 1. update_chat_message with metadataJson (`tainted: true` + variables) atomically updates both & reconciles.
        let r1 = repo
            .update_chat_message(UpdateChatMessageRequest {
                target: target.clone(),
                msg_idx: 0,
                message_json: r#"{"name":"Alice","is_user":false,"mes":"m0-edited","swipe_id":0,"swipes":["m0-edited","m0-s1"],"swipe_info":[{},{}]}"#.to_string(),
                metadata_json: Some(
                    r#"{"integrity":"atom-1","tainted":true,"variables":{"step":"edited"}}"#
                        .to_string(),
                ),
                expected_revision: rev,
            })
            .await
            .unwrap();
        rev = r1.revision;
        let proj1 = r1.projection.expect("metadata variables must reconcile");
        assert!(proj1.pointer_written);
        assert_eq!(proj1.variables.get("step"), Some(&json!("edited")));
        let meta1: Value = serde_json::from_str(
            repo.get_character_chat_metadata("Alice", "atomic-meta")
                .await
                .unwrap()
                .get(),
        )
        .unwrap();
        assert_eq!(meta1["tainted"], json!(true));
        assert_eq!(meta1["variables"]["step"], json!("edited"));

        // 2. append_chat_message with metadataJson atomically persists new message + metadata.
        let r2 = repo
            .append_chat_message(AppendChatMessageRequest {
                target: target.clone(),
                message_json: r#"{"name":"You","is_user":true,"mes":"m1-appended"}"#.to_string(),
                metadata_json: Some(
                    r#"{"integrity":"atom-1","tainted":true,"note":"after-append","variables":{"step":"appended"}}"#
                        .to_string(),
                ),
                expected_revision: rev,
            })
            .await
            .unwrap();
        rev = r2.revision;
        assert_eq!(
            r2.projection.as_ref().and_then(|p| p.variables.get("step")),
            Some(&json!("appended"))
        );

        // 3. switch_chat_swipe with metadataJson atomically persists swipe + metadata.
        let r3 = repo
            .switch_chat_swipe(SwitchChatSwipeRequest {
                target: target.clone(),
                msg_idx: 0,
                swipe_id: 1,
                metadata_json: Some(
                    r#"{"integrity":"atom-1","tainted":true,"note":"after-swipe","variables":{"step":"swiped"}}"#
                        .to_string(),
                ),
                expected_revision: rev,
            })
            .await
            .unwrap();
        rev = r3.revision;
        assert_eq!(
            r3.projection.as_ref().and_then(|p| p.variables.get("step")),
            Some(&json!("swiped"))
        );

        // 4. delete_chat_messages with metadataJson atomically persists deletion + metadata.
        let r4 = repo
            .delete_chat_messages(DeleteChatMessagesRequest {
                target,
                msg_indices: vec![1],
                metadata_json: Some(
                    r#"{"integrity":"atom-1","tainted":true,"note":"after-delete","variables":{"step":"deleted"}}"#
                        .to_string(),
                ),
                expected_revision: rev,
            })
            .await
            .unwrap();
        assert_eq!(
            r4.projection.as_ref().and_then(|p| p.variables.get("step")),
            Some(&json!("deleted"))
        );
        let meta4: Value = serde_json::from_str(
            repo.get_character_chat_metadata("Alice", "atomic-meta")
                .await
                .unwrap()
                .get(),
        )
        .unwrap();
        assert_eq!(meta4["tainted"], json!(true));
        assert_eq!(meta4["note"], json!("after-delete"));
        assert_eq!(meta4["variables"]["step"], json!("deleted"));
    }

    #[tokio::test]
    async fn c2_r1_10_reconcile_timed_scan_len_aligns_hidden_tool_chain_legacy_invocations_and_long_pointerless_chat()
     {
        let temp = tempfile::tempdir().unwrap();
        let (_, repo) = test_repo(&temp);
        let target = ChatTarget::Character {
            character_id: "Alice".to_string(),
            file_name: "tool-scan-align".to_string(),
        };

        // Construct a chat exercising EVERY tool-filtering rule in `coreChat`:
        // 0. Normal user message -> COUNTED (1)
        // 1. Hidden assistant with tool_calls [call_hidden] (`is_system: true`) -> EXCLUDED
        // 2. Tool result for `call_hidden` (`role: "tool"`) -> EXCLUDED (owner hidden)
        // 3. Visible assistant with tool_calls [call_vis] (`is_system: false`) -> COUNTED (2)
        // 4. Tool result for `call_vis` (`role: "tool"`) -> COUNTED (3)
        // 5. Legacy system floor with non-empty `extra.tool_invocations` (`is_system: true`) -> COUNTED (4)
        // 6. System floor with EMPTY `extra.tool_invocations: []` (`is_system: true`) -> EXCLUDED
        // 7. Ordinary system message (`is_system: true`) -> EXCLUDED
        // 8. Normal tail assistant message -> COUNTED (5)
        // => Effective coreChat.length MUST be 5!
        // With timedWorldInfo sticky { start: 1, end: 9, protected: false } at scan_len = 5 -> remaining = 4!
        let payload = concat!(
            r#"{"user_name":"You","character_name":"Alice","chat_metadata":{"integrity":"tool-1","timedWorldInfo":{"sticky":{"Lore.9":{"start":1,"end":9,"protected":false}}}}}"#,
            "\n",
            r#"{"name":"You","is_user":true,"is_system":false,"mes":"u0"}"#,
            "\n",
            r#"{"name":"Alice","is_user":false,"is_system":true,"mes":"","tool_calls":[{"id":"call_hidden","type":"function","function":{"name":"lookup","arguments":"{}"}}]}"#,
            "\n",
            r#"{"role":"tool","name":"lookup","is_user":false,"is_system":false,"tool_call_id":"call_hidden","mes":"secret result"}"#,
            "\n",
            r#"{"name":"Alice","is_user":false,"is_system":false,"mes":"","tool_calls":[{"id":"call_vis","type":"function","function":{"name":"search","arguments":"{}"}}]}"#,
            "\n",
            r#"{"role":"tool","name":"search","is_user":false,"is_system":false,"tool_call_id":"call_vis","mes":"visible result"}"#,
            "\n",
            r#"{"name":"System","is_user":false,"is_system":true,"mes":"","extra":{"tool_invocations":[{"id":"leg_1","name":"roll","parameters":{},"result":"6"}]}}"#,
            "\n",
            r#"{"name":"System","is_user":false,"is_system":true,"mes":"","extra":{"tool_invocations":[]}}"#,
            "\n",
            r#"{"name":"System","is_user":false,"is_system":true,"mes":"plain hidden"}"#,
            "\n",
            r#"{"name":"Alice","is_user":false,"is_system":false,"mes":"final"}"#,
            "\n"
        );

        let begin = repo
            .begin(
                target,
                ChatCommitOperation::Payload {
                    force: false,
                    cold_source: None,
                },
            )
            .await
            .unwrap();
        repo.append(&begin.session_id, 0, payload.as_bytes())
            .await
            .unwrap();
        let (_, projection, _) = repo
            .finish_with_revision(&begin.session_id, payload.len() as u64)
            .await
            .unwrap();

        let proj = projection.expect("reconciled projection for tool chat");
        assert!(proj.pointer_written);
        assert_eq!(
            proj.timed_world_info,
            Some(json!({
                "sticky": { "Lore#9": 4 },
                "cooldown": {}
            }))
        );

        // Long chat with NO valid state pointers (only false-positive "stateId" strings in message body):
        // - Without timedWorldInfo or variables, reconcile returns Ok(None) safely.
        // - With timedWorldInfo, scan_len accurately counts visible rows across all 120 messages.
        let long_target = ChatTarget::Character {
            character_id: "Alice".to_string(),
            file_name: "long-pointerless".to_string(),
        };
        let mut long_payload = String::from(
            r#"{"user_name":"You","character_name":"Alice","chat_metadata":{"integrity":"long-1"}}"#,
        );
        long_payload.push('\n');
        for i in 0..120 {
            if i % 6 == 0 {
                long_payload.push_str(&format!(
                    r#"{{"name":"System","is_user":false,"is_system":true,"mes":"hidden stateId {i}"}}"#
                ));
            } else {
                long_payload.push_str(&format!(
                    r#"{{"name":"You","is_user":true,"is_system":false,"mes":"literal stateId {i}"}}"#
                ));
            }
            long_payload.push('\n');
        }
        let begin_long = repo
            .begin(
                long_target.clone(),
                ChatCommitOperation::Payload {
                    force: false,
                    cold_source: None,
                },
            )
            .await
            .unwrap();
        repo.append(&begin_long.session_id, 0, long_payload.as_bytes())
            .await
            .unwrap();
        let (_, proj_none, rev_long) = repo
            .finish_with_revision(&begin_long.session_id, long_payload.len() as u64)
            .await
            .unwrap();
        assert!(proj_none.is_none());

        // 120 rows total, 20 hidden (`i % 6 == 0`) => 100 visible messages.
        // Sticky `start: 90, end: 105` at scan_len = 100 => remaining = 5.
        let meta_res = repo
            .update_chat_metadata(UpdateChatMetadataRequest {
                target: long_target,
                metadata_json: r#"{"integrity":"long-1","timedWorldInfo":{"sticky":{"Long.1":{"start":90,"end":105,"protected":false}}}}"#.to_string(),
                namespace: None,
                expected_revision: rev_long,
            })
            .await
            .unwrap();
        let long_proj = meta_res.projection.expect("seeded timed projection");
        assert!(long_proj.pointer_written);
        assert_eq!(long_proj.message_index, 119);
        assert_eq!(
            long_proj.timed_world_info,
            Some(json!({
                "sticky": { "Long#1": 5 },
                "cooldown": {}
            }))
        );
    }

    #[tokio::test]
    async fn c2_r1_12_switch_chat_swipe_clears_send_date_when_missing_or_null() {
        let temp = tempfile::tempdir().unwrap();
        let (lib, repo) = test_repo(&temp);
        let target = ChatTarget::Character {
            character_id: "Alice".to_string(),
            file_name: "swipe-send-date".to_string(),
        };

        // msg 0: NO `swipe_info` field at all (swipes 0 -> 1 must drop `send_date`)
        // msg 1: `swipe_info` has:
        //   swipe 0: valid `send_date` + `gen_started` + `gen_finished`
        //   swipe 1: `swipe_info` object WITHOUT `send_date`
        //   swipe 2: `swipe_info` object WITH `send_date: null`
        //   swipe 3: `swipe_info` object WITH valid `send_date: "2026-02-04"`
        let payload = concat!(
            r#"{"user_name":"You","character_name":"Alice","chat_metadata":{"integrity":"ssd-1"}}"#,
            "\n",
            r#"{"name":"Alice","is_user":false,"mes":"no-info-0","send_date":"2026-01-01","gen_started":"g0","gen_finished":"g1","swipe_id":0,"swipes":["no-info-0","no-info-1"]}"#,
            "\n",
            r#"{"name":"Alice","is_user":false,"mes":"s0","send_date":"2026-02-01","gen_started":"t0s","gen_finished":"t0f","swipe_id":0,"swipes":["s0","s1-missing-date","s2-null-date","s3-valid-date"],"swipe_info":[{"send_date":"2026-02-01","gen_started":"t0s","gen_finished":"t0f","extra":{"k":0}},{"extra":{"k":1}},{"send_date":null,"gen_started":null,"gen_finished":null,"extra":{"k":2}},{"send_date":"2026-02-04","extra":{"k":3}}]}"#,
            "\n"
        );
        let mut rev = seed_chat(&repo, target.clone(), payload).await;

        // Case 1: Message with NO `swipe_info` at all.
        let r0 = repo
            .switch_chat_swipe(SwitchChatSwipeRequest {
                target: target.clone(),
                msg_idx: 0,
                swipe_id: 1,
                metadata_json: None,
                expected_revision: rev,
            })
            .await
            .unwrap();
        rev = r0.revision;
        let m0 = repo
            .get_character_chat_raw_message("Alice", "swipe-send-date", 0)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(m0["mes"], "no-info-1");
        assert!(m0.get("send_date").is_none());
        assert!(m0.get("gen_started").is_none());
        assert!(m0.get("gen_finished").is_none());
        assert_eq!(m0["extra"], json!({}));
        let m0_read = repo
            .read_character_chat_messages("Alice", "swipe-send-date", &[0])
            .await
            .unwrap();
        assert_eq!(m0_read.messages[0].send_date, None);

        // Case 2: Tail message switching to swipe 1 (swipe_info present, `send_date` omitted).
        let r1 = repo
            .switch_chat_swipe(SwitchChatSwipeRequest {
                target: target.clone(),
                msg_idx: 1,
                swipe_id: 1,
                metadata_json: None,
                expected_revision: rev,
            })
            .await
            .unwrap();
        rev = r1.revision;
        let m1_s1 = repo
            .get_character_chat_raw_message("Alice", "swipe-send-date", 1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(m1_s1["mes"], "s1-missing-date");
        assert!(m1_s1.get("send_date").is_none());
        assert!(m1_s1.get("gen_started").is_none());
        assert!(m1_s1.get("gen_finished").is_none());
        assert_eq!(m1_s1["extra"]["k"], 1);
        let m1_s1_read = repo
            .read_character_chat_messages("Alice", "swipe-send-date", &[1])
            .await
            .unwrap();
        assert_eq!(m1_s1_read.messages[0].send_date, None);
        let (col_send_date, last_date): (String, String) = lib
            .read_async(|conn| {
                let row_date: String = conn
                    .query_row(
                        "SELECT cm.send_date FROM chat_messages cm JOIN chats c ON c.id = cm.chat_id
                         WHERE c.file_name = 'swipe-send-date' AND cm.msg_idx = 1",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                let chat_date: String = conn
                    .query_row(
                        "SELECT last_message_date FROM chats WHERE file_name = 'swipe-send-date'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                Ok((row_date, chat_date))
            })
            .await
            .unwrap();
        assert_eq!(col_send_date, "");
        assert_eq!(last_date, "");

        // Case 3: Switch to swipe 3 (valid `send_date`), then switch to swipe 2 (`send_date: null`).
        let r3 = repo
            .switch_chat_swipe(SwitchChatSwipeRequest {
                target: target.clone(),
                msg_idx: 1,
                swipe_id: 3,
                metadata_json: None,
                expected_revision: rev,
            })
            .await
            .unwrap();
        rev = r3.revision;
        let m1_s3 = repo
            .get_character_chat_raw_message("Alice", "swipe-send-date", 1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(m1_s3["send_date"], "2026-02-04");

        let r2 = repo
            .switch_chat_swipe(SwitchChatSwipeRequest {
                target,
                msg_idx: 1,
                swipe_id: 2,
                metadata_json: None,
                expected_revision: rev,
            })
            .await
            .unwrap();
        assert_eq!(r2.revision, rev + 1);
        let m1_s2 = repo
            .get_character_chat_raw_message("Alice", "swipe-send-date", 1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(m1_s2["mes"], "s2-null-date");
        assert!(m1_s2.get("send_date").is_none());
        assert!(m1_s2.get("gen_started").is_none());
        assert!(m1_s2.get("gen_finished").is_none());
        let m1_s2_read = repo
            .read_character_chat_messages("Alice", "swipe-send-date", &[1])
            .await
            .unwrap();
        assert_eq!(m1_s2_read.messages[0].send_date, None);
    }
}
