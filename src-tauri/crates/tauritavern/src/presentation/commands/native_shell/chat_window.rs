use std::collections::HashMap;
use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;
use tauri::State;

use crate::app::AppState;
use crate::presentation::commands::helpers::{log_command, map_command_error};
use crate::presentation::errors::CommandError;
use tt_application::dto::chat_history_dto::ChatHistoryLocator;
use tt_application::errors::ApplicationError;
use tt_domain::models::chat_state::{
    chat_workspace_key, extract_message_state_id_for_swipe, resolve_effective_state_id,
};

const DEFAULT_TAIL_LIMIT: usize = 200;
const MAX_TAIL_LIMIT: usize = 2_000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeChatFloorDto {
    pub id: String,
    pub message_id: usize,
    pub role: String,
    pub name: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    pub swipes: Vec<String>,
    pub swipe_id: usize,
    pub swipe_state_ids: Vec<Option<String>>,
    pub swipe_reasonings: Vec<Option<String>>,
    pub send_date: String,
    pub is_system: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeChatWindowDto {
    pub file_name: String,
    pub stable_chat_id: String,
    pub workspace_key: String,
    pub chat_revision: i64,
    pub total_messages: usize,
    pub start_index: usize,
    pub has_more_before: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_state_id: Option<String>,
    pub messages: Vec<NativeChatFloorDto>,
}

fn fnv1a_feed(mut state: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        state = (state ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    state
}

fn floor_content_fingerprint(
    role: &str,
    name: &str,
    send_date: &str,
    content: &str,
    swipes: &[String],
) -> String {
    let mut h = (0xcbf2_9ce4_8422_2325_u64, 0xaf63_dc4c_8601_ec8c_u64);
    let mut feed = |b: &[u8]| {
        let len = (b.len() as u64).to_le_bytes();
        h.0 = fnv1a_feed(fnv1a_feed(h.0, &len), b);
        h.1 = fnv1a_feed(fnv1a_feed(h.1, b), &len);
    };
    for part in [role, name, send_date, content] {
        feed(part.as_bytes());
    }
    feed(&(swipes.len() as u64).to_le_bytes());
    for swipe in swipes {
        feed(swipe.as_bytes());
    }
    format!("{:016x}{:016x}", h.0, h.1)
}

fn trimmed_field(r: &Value, key: &str) -> Option<String> {
    r.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn str_field<'a>(r: &'a Value, key: &str) -> &'a str {
    r.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn bool_field(r: &Value, key: &str) -> bool {
    r.get(key).and_then(Value::as_bool).unwrap_or(false)
}

pub(crate) fn extract_stable_chat_id(header: &Value, fallback: &str) -> String {
    header
        .pointer("/chat_metadata/integrity")
        .and_then(Value::as_str)
        .or_else(|| header.get("chat_id").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| fallback.to_string())
}

pub(crate) fn extract_swipe_reasoning(
    record: &Value,
    swipe_id: usize,
    active_swipe: usize,
) -> Option<String> {
    if let Some(slot_reasoning) = record
        .get("swipe_info")
        .and_then(Value::as_array)
        .and_then(|arr| arr.get(swipe_id))
        .and_then(|slot| {
            slot.pointer("/extra/reasoning")
                .or_else(|| slot.get("reasoning"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(slot_reasoning.to_owned());
    }
    if swipe_id == active_swipe {
        return record
            .pointer("/extra/reasoning")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn project_tail_window_slice(
    kind: &str,
    file_name: &str,
    fallback_chat_id: &str,
    header: &Value,
    tail_records: &[Value],
    start_index: usize,
    has_more_before: bool,
    chat_revision: i64,
) -> NativeChatWindowDto {
    let stable_chat_id = extract_stable_chat_id(header, fallback_chat_id);
    let workspace_key = chat_workspace_key(kind, &stable_chat_id);
    let total_messages = start_index.saturating_add(tail_records.len());
    let active_state_id = resolve_effective_state_id(tail_records, None);
    let mut occ_counts: HashMap<String, usize> = HashMap::new();

    let messages = tail_records
        .iter()
        .enumerate()
        .map(|(offset, record)| {
            let message_id = start_index + offset;
            let content = str_field(record, "mes").to_string();
            let raw_swipes: Vec<String> = record
                .get("swipes")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let swipes = if raw_swipes.is_empty() {
                vec![content.clone()]
            } else {
                raw_swipes
            };
            let swipe_id = record
                .get("swipe_id")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(0)
                .min(swipes.len().saturating_sub(1));
            let is_system = bool_field(record, "is_system");
            let is_user = bool_field(record, "is_user");
            let role = trimmed_field(record, "role").unwrap_or_else(|| {
                if is_system {
                    "system"
                } else if is_user {
                    "user"
                } else {
                    "assistant"
                }
                .to_string()
            });
            let name = record
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(if role == "user" { "User" } else { "Assistant" })
                .to_string();
            let send_date = str_field(record, "send_date").to_string();
            let state_id = extract_message_state_id_for_swipe(record, Some(swipe_id));
            let reasoning = extract_swipe_reasoning(record, swipe_id, swipe_id);
            let swipe_state_ids = (0..swipes.len())
                .map(|slot| extract_message_state_id_for_swipe(record, Some(slot)))
                .collect();
            let swipe_reasonings = (0..swipes.len())
                .map(|slot| extract_swipe_reasoning(record, slot, swipe_id))
                .collect();
            let id = trimmed_field(record, "id").unwrap_or_else(|| {
                let hash_hex =
                    floor_content_fingerprint(&role, &name, &send_date, &content, &swipes);
                let occ = occ_counts.entry(hash_hex.clone()).or_insert(0);
                let current_occ = *occ;
                *occ += 1;
                format!("{stable_chat_id}:fp-{hash_hex}-{current_occ}")
            });

            NativeChatFloorDto {
                id,
                message_id,
                role,
                name,
                content,
                reasoning,
                swipes,
                swipe_id,
                swipe_state_ids,
                swipe_reasonings,
                send_date,
                is_system,
                state_id,
            }
        })
        .collect();

    NativeChatWindowDto {
        file_name: file_name.to_string(),
        stable_chat_id,
        workspace_key,
        chat_revision,
        total_messages,
        start_index,
        has_more_before,
        active_state_id,
        messages,
    }
}

fn empty_window(kind: &str, file_name: &str, fallback_id: &str) -> NativeChatWindowDto {
    project_tail_window_slice(kind, file_name, fallback_id, &Value::Null, &[], 0, false, 0)
}

fn parse_tail_payload(
    kind: &str,
    file_name: &str,
    fallback_id: &str,
    tail: tt_ports::repositories::chat_repository::ChatPayloadTail,
) -> Result<NativeChatWindowDto, CommandError> {
    let header: Value = if tail.header.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&tail.header).map_err(|e| {
            CommandError::InternalServerError(format!("Invalid chat header JSON: {e}"))
        })?
    };
    let mut records = Vec::with_capacity(tail.lines.len());
    for line in &tail.lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        records.push(serde_json::from_str(trimmed).map_err(|e| {
            CommandError::InternalServerError(format!("Invalid chat floor JSON: {e}"))
        })?);
    }
    Ok(project_tail_window_slice(
        kind,
        file_name,
        fallback_id,
        &header,
        &records,
        tail.cursor.offset as usize,
        tail.has_more_before,
        tail.cursor.modified_millis,
    ))
}

/// True O(limit) authoritative tail-window loader backed directly by SQLite's indexed
/// `get_chat_payload_tail_lines` (`ORDER BY msg_idx DESC LIMIT ?`) where `cursor.offset`
/// supplies the exact 0-based absolute `startIndex` without scanning full chat history.
#[tauri::command]
pub async fn read_chat_tail_window(
    target: ChatHistoryLocator,
    max_lines: Option<usize>,
    allow_not_found: Option<bool>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<NativeChatWindowDto, CommandError> {
    log_command(format!("read_chat_tail_window {target}"));
    let limit = max_lines
        .unwrap_or(DEFAULT_TAIL_LIMIT)
        .clamp(1, MAX_TAIL_LIMIT);
    let allow_not_found = allow_not_found.unwrap_or(false);
    let lib = &app_state.services.library;

    match &target {
        ChatHistoryLocator::Character {
            character_id,
            file_name,
        } => {
            let fallback_id = format!("{character_id}/{file_name}");
            match lib
                .chat_service
                .get_chat_payload_tail_lines(character_id, file_name, limit)
                .await
            {
                Ok(tail) => parse_tail_payload("character", file_name, &fallback_id, tail),
                Err(ApplicationError::NotFound(_)) if allow_not_found => {
                    Ok(empty_window("character", file_name, &fallback_id))
                }
                Err(err) => Err(map_command_error("Failed to read chat tail window")(err)),
            }
        }
        ChatHistoryLocator::Group { chat_id } => {
            match lib
                .group_chat_service
                .get_group_chat_payload_tail_lines(chat_id, limit)
                .await
            {
                Ok(tail) => parse_tail_payload("group", chat_id, chat_id, tail),
                Err(ApplicationError::NotFound(_)) if allow_not_found => {
                    Ok(empty_window("group", chat_id, chat_id))
                }
                Err(err) => Err(map_command_error("Failed to read group chat tail window")(
                    err,
                )),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn proj(
        header: &Value,
        records: &[Value],
        start: usize,
        more: bool,
        rev: i64,
    ) -> NativeChatWindowDto {
        project_tail_window_slice(
            "character",
            "c.jsonl",
            "fb",
            header,
            records,
            start,
            more,
            rev,
        )
    }

    #[test]
    fn tail_window_projects_absolute_indices_from_sqlite_offset_in_o_limit() {
        let header = json!({
            "user_name": "Investigator", "character_name": "Lin",
            "chat_metadata": { "integrity": "chat-1000-uuid" }
        });
        let tail_records: Vec<Value> = (800..1000usize)
            .map(|i| {
                json!({
                    "name": if i % 2 == 0 { "Lin" } else { "Investigator" },
                    "is_user": i % 2 == 1, "is_system": false,
                    "mes": format!("floor {i}"), "swipes": [format!("floor {i}"), format!("alt {i}")],
                    "swipe_id": 0,
                    "swipe_info": [
                        { "extra": { "tauritavern": { "stateId": format!("st_{i}_a") }, "reasoning": format!("reason {i}a") } },
                        { "extra": { "tauritavern": { "stateId": format!("st_{i}_b") }, "reasoning": format!("reason {i}b") } }
                    ],
                    "extra": { "tauritavern": {
                        "stateId": format!("st_{i}_a"),
                        "agent": { "persistStateId": "legacy_ignored", "persistStateStatus": "not_committed" }
                    } }
                })
            })
            .collect();

        let win = proj(&header, &tail_records, 800, true, 42);
        assert_eq!(win.stable_chat_id, "chat-1000-uuid");
        assert_eq!(win.chat_revision, 42);
        assert_eq!(
            win.workspace_key,
            chat_workspace_key("character", "chat-1000-uuid")
        );
        assert_eq!(
            (win.total_messages, win.start_index, win.messages.len()),
            (1000, 800, 200)
        );
        assert!(win.has_more_before);
        assert_eq!(win.messages[0].message_id, 800);
        assert_eq!(win.messages[0].state_id.as_deref(), Some("st_800_a"));
        assert_eq!(
            win.messages[0].swipe_state_ids,
            vec![Some("st_800_a".into()), Some("st_800_b".into())]
        );
        assert_eq!(
            win.messages[0].swipe_reasonings,
            vec![Some("reason 800a".into()), Some("reason 800b".into())]
        );
        assert_eq!(win.messages[199].message_id, 999);
        assert_eq!(win.active_state_id.as_deref(), Some("st_999_a"));
    }

    #[test]
    fn tail_window_respects_not_committed_agent_state_pointer() {
        let header = json!({ "chat_metadata": { "integrity": "chat-agent-ptr" } });
        let records = vec![
            json!({
                "name": "Lin", "is_user": false, "mes": "uncommitted",
                "extra": { "tauritavern": { "agent": { "persistStateId": "st_uncommitted", "persistStateStatus": "not_committed" } } }
            }),
            json!({
                "name": "Lin", "is_user": false, "mes": "committed",
                "extra": { "tauritavern": { "agent": { "persistStateId": "st_committed", "persistStateStatus": "committed" } } }
            }),
        ];
        let win = proj(&header, &records, 0, false, 7);
        assert_eq!(win.chat_revision, 7);
        assert_eq!(win.messages[0].state_id, None);
        assert_eq!(win.messages[1].state_id.as_deref(), Some("st_committed"));
        assert_eq!(win.active_state_id.as_deref(), Some("st_committed"));
    }

    #[test]
    fn deleting_floor_zero_preserves_content_fingerprint_ids_for_remaining_floors() {
        let header = json!({ "chat_metadata": { "integrity": "chat-fp-test" } });
        let records = vec![
            json!({ "name": "Lin", "is_user": false, "mes": "Floor zero", "send_date": "2026-12-20 01:00" }),
            json!({ "name": "User", "is_user": true, "mes": "Floor one", "send_date": "2026-12-20 01:01" }),
            json!({ "name": "Lin", "is_user": false, "mes": "Floor two", "send_date": "2026-12-20 01:02" }),
            json!({ "name": "Lin", "is_user": false, "mes": "Floor two", "send_date": "2026-12-20 01:02" }),
        ];
        let before = proj(&header, &records, 0, false, 10);
        let after = proj(&header, &records[1..], 0, false, 11);
        assert_eq!(
            (before.messages[1].message_id, before.messages[2].message_id),
            (1, 2)
        );
        assert_eq!(
            (after.messages[0].message_id, after.messages[1].message_id),
            (0, 1)
        );
        assert_eq!(after.messages[0].id, before.messages[1].id);
        assert_eq!(after.messages[1].id, before.messages[2].id);
        assert_eq!(after.messages[2].id, before.messages[3].id);
        assert_ne!(after.messages[1].id, after.messages[2].id);
        assert!(after.messages[0].id.starts_with("chat-fp-test:fp-"));
    }
}
