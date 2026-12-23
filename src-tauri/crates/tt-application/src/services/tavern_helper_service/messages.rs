use serde_json::{Value, json};
use tt_contracts::tavern_helper::{
    TavernChatContextDto, TavernChatMessageDto, TavernChatMessagePatchDto,
    TavernChatMessagesOptionsDto, TavernCreateChatMessageDto,
};
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::chat_state::MAX_SWIPE_INDEX;
use tt_ports::repositories::chat_commit_repository::ChatCommitOperation;
use uuid::Uuid;

use crate::dto::chat_history_dto::{ChatHistoryLocator, CurrentCommitReason};
use crate::errors::ApplicationError;
use crate::services::prompt_template_service::chat_scope_lock_key;

use super::{TavernHelperService, require_chat_ref};

impl TavernHelperService {
    // =========================================================================
    // 3. Chat Messages CRUD (Direct SQLite via ChatCommitService)
    // =========================================================================

    pub async fn get_chat_messages(
        &self,
        ctx: &TavernChatContextDto,
        range: &str,
        options: &TavernChatMessagesOptionsDto,
    ) -> Result<Vec<TavernChatMessageDto>, ApplicationError> {
        let (_header, messages) = self.load_raw_chat_records(ctx).await?;
        let indices = parse_message_range(range, messages.len())?;
        let mut out = Vec::with_capacity(indices.len());
        for idx in indices {
            let dto = raw_record_to_tavern_message(idx, &messages[idx], options.include_swipes);
            if let Some(role) = options.role.as_deref()
                && role != "all"
                && !dto.role.eq_ignore_ascii_case(role)
            {
                continue;
            }
            if let Some(hide_state) = options.hide_state.as_deref() {
                match hide_state {
                    "hidden" if !dto.is_hidden => continue,
                    "unhidden" if dto.is_hidden => continue,
                    _ => {}
                }
            }
            out.push(dto);
        }
        Ok(out)
    }

    pub async fn set_chat_messages(
        &self,
        ctx: &TavernChatContextDto,
        patches: Vec<TavernChatMessagePatchDto>,
    ) -> Result<Vec<TavernChatMessageDto>, ApplicationError> {
        let chat_ref = require_chat_ref(ctx)?;
        let chat_key = self.resolve_authoritative_chat_key(ctx).await?;
        let _guard = self
            .host_scope_coordinator
            .lock_scope(&chat_scope_lock_key(&chat_key))
            .await;
        let (header, mut messages) = self.load_raw_chat_records(ctx).await?;
        let mut touched = Vec::with_capacity(patches.len());

        for patch in patches {
            let idx = patch.message_id;
            let Some(record) = messages.get_mut(idx) else {
                return Err(ApplicationError::NotFound(format!(
                    "Chat message index {idx} out of bounds (len={})",
                    messages.len()
                )));
            };
            let Some(obj) = record.as_object_mut() else {
                return Err(ApplicationError::InternalError(format!(
                    "Chat message {idx} is not a JSON object"
                )));
            };

            if let Some(mes) = patch.message {
                obj.insert("mes".to_string(), Value::String(mes.clone()));
                if let Some(swipe_id) = obj.get("swipe_id").and_then(Value::as_u64)
                    && let Some(swipes) = obj.get_mut("swipes").and_then(Value::as_array_mut)
                    && (swipe_id as usize) < swipes.len()
                {
                    swipes[swipe_id as usize] = Value::String(mes);
                }
            }
            if let Some(name) = patch.name {
                obj.insert("name".to_string(), Value::String(name));
            }
            if let Some(role) = patch.role {
                match role.to_ascii_lowercase().as_str() {
                    "user" => {
                        obj.insert("is_user".to_string(), Value::Bool(true));
                        obj.insert("is_system".to_string(), Value::Bool(false));
                        obj.insert("role".to_string(), Value::String("user".to_string()));
                    }
                    "system" => {
                        obj.insert("is_user".to_string(), Value::Bool(false));
                        obj.insert("is_system".to_string(), Value::Bool(true));
                        obj.insert("role".to_string(), Value::String("system".to_string()));
                    }
                    _ => {
                        obj.insert("is_user".to_string(), Value::Bool(false));
                        obj.insert("is_system".to_string(), Value::Bool(false));
                        obj.insert("role".to_string(), Value::String("assistant".to_string()));
                    }
                }
            }
            if let Some(hidden) = patch.is_hidden {
                obj.insert("is_system".to_string(), Value::Bool(hidden));
            }
            let replaced_swipes = patch.swipes.is_some();
            if let Some(swipes) = patch.swipes {
                if swipes.len() > MAX_SWIPE_INDEX {
                    return Err(ApplicationError::ValidationError(format!(
                        "Message {idx} swipes count {} exceeds host limit {}",
                        swipes.len(),
                        MAX_SWIPE_INDEX
                    )));
                }
                obj.insert(
                    "swipes".to_string(),
                    Value::Array(swipes.into_iter().map(Value::String).collect()),
                );
            }
            if let Some(swipe_id) = patch.swipe_id {
                let swipes_len = obj
                    .get("swipes")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .filter(|n| *n > 0)
                    .unwrap_or(1);
                if swipe_id >= MAX_SWIPE_INDEX || swipe_id >= swipes_len {
                    return Err(ApplicationError::ValidationError(format!(
                        "Message {idx} patch swipe_id {swipe_id} is out of bounds (swipes len: {swipes_len}, max: {MAX_SWIPE_INDEX})"
                    )));
                }
                obj.insert("swipe_id".to_string(), Value::from(swipe_id as u64));
                if let Some(swipe_text) = obj
                    .get("swipes")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.get(swipe_id))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                {
                    obj.insert("mes".to_string(), Value::String(swipe_text));
                }
            } else if replaced_swipes {
                // Re-validate active swipe_id when swipes array is replaced/shrunk without explicit swipe_id (P1-R3-06).
                let swipes_len = obj
                    .get("swipes")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .filter(|n| *n > 0)
                    .unwrap_or(1);
                let active_swipe =
                    obj.get("swipe_id").and_then(Value::as_u64).unwrap_or(0) as usize;
                if active_swipe >= swipes_len {
                    return Err(ApplicationError::ValidationError(format!(
                        "Message {idx} existing swipe_id {active_swipe} is out of bounds after shrinking swipes to len {swipes_len}"
                    )));
                }
            }
            if let Some(extra) = patch.extra {
                obj.insert("extra".to_string(), extra);
            }
            touched.push(idx);
        }

        self.commit_chat_records(&chat_ref, header, &messages)
            .await?;
        let _ = self.advance_scope_revision(&format!("chat:{chat_key}"));
        Ok(touched
            .into_iter()
            .map(|idx| raw_record_to_tavern_message(idx, &messages[idx], true))
            .collect())
    }

    pub async fn create_chat_messages(
        &self,
        ctx: &TavernChatContextDto,
        new_messages: Vec<TavernCreateChatMessageDto>,
    ) -> Result<Vec<TavernChatMessageDto>, ApplicationError> {
        let chat_ref = require_chat_ref(ctx)?;
        let chat_key = self.resolve_authoritative_chat_key(ctx).await?;
        let _guard = self
            .host_scope_coordinator
            .lock_scope(&chat_scope_lock_key(&chat_key))
            .await;
        let (header, mut messages) = self.load_raw_chat_records(ctx).await?;
        let default_user = ctx
            .user_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "User".to_string());
        let default_char = ctx
            .character_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Assistant".to_string());

        let mut inserted_indices = Vec::with_capacity(new_messages.len());
        for item in new_messages {
            let role_lower = item.role.to_ascii_lowercase();
            let is_user = role_lower == "user";
            let is_system = item.is_hidden || role_lower == "system";
            let name = item.name.unwrap_or_else(|| {
                if is_user {
                    default_user.clone()
                } else if role_lower == "system" {
                    "System".to_string()
                } else {
                    default_char.clone()
                }
            });
            let record = json!({
                "name": name,
                "is_user": is_user,
                "is_system": is_system,
                "role": if is_user { "user" } else if role_lower == "system" { "system" } else { "assistant" },
                "send_date": chrono::Utc::now().to_rfc3339(),
                "mes": item.message,
                "swipes": [item.message],
                "swipe_id": 0,
                "extra": item.extra.unwrap_or_else(|| json!({})),
            });
            let pos = match item.insert_at {
                Some(idx) if idx <= messages.len() => {
                    messages.insert(idx, record);
                    idx
                }
                _ => {
                    messages.push(record);
                    messages.len() - 1
                }
            };
            inserted_indices.push(pos);
        }

        self.commit_chat_records(&chat_ref, header, &messages)
            .await?;
        let _ = self.advance_scope_revision(&format!("chat:{chat_key}"));
        Ok(inserted_indices
            .into_iter()
            .map(|idx| raw_record_to_tavern_message(idx, &messages[idx], true))
            .collect())
    }

    pub async fn delete_chat_messages(
        &self,
        ctx: &TavernChatContextDto,
        mut ids: Vec<usize>,
    ) -> Result<usize, ApplicationError> {
        let chat_ref = require_chat_ref(ctx)?;
        let chat_key = self.resolve_authoritative_chat_key(ctx).await?;
        let _guard = self
            .host_scope_coordinator
            .lock_scope(&chat_scope_lock_key(&chat_key))
            .await;
        let (header, mut messages) = self.load_raw_chat_records(ctx).await?;
        ids.sort_unstable();
        ids.dedup();
        let mut removed = 0usize;
        for idx in ids.into_iter().rev() {
            if idx < messages.len() {
                messages.remove(idx);
                removed += 1;
            }
        }
        if removed > 0 {
            self.commit_chat_records(&chat_ref, header, &messages)
                .await?;
            let _ = self.advance_scope_revision(&format!("chat:{chat_key}"));
        }
        Ok(removed)
    }

    pub async fn get_last_message_id(
        &self,
        ctx: &TavernChatContextDto,
    ) -> Result<i64, ApplicationError> {
        let (_header, messages) = self.load_raw_chat_records(ctx).await?;
        Ok(messages.len() as i64 - 1)
    }

    async fn commit_chat_records(
        &self,
        chat_ref: &AgentChatRef,
        header: Option<Value>,
        messages: &[Value],
    ) -> Result<(), ApplicationError> {
        let header_value = header.unwrap_or_else(|| {
            let char_name = match chat_ref {
                AgentChatRef::Character { character_id, .. } => character_id.as_str(),
                AgentChatRef::Group { .. } => "Group",
            };
            json!({
                "user_name": "User",
                "character_name": char_name,
                "chat_metadata": {
                    "integrity": Uuid::new_v4().to_string(),
                }
            })
        });

        let mut jsonl = Vec::new();
        serde_json::to_writer(&mut jsonl, &header_value).map_err(|err| {
            ApplicationError::InternalError(format!("Failed to serialize chat header: {err}"))
        })?;
        for msg in messages {
            jsonl.push(b'\n');
            serde_json::to_writer(&mut jsonl, msg).map_err(|err| {
                ApplicationError::InternalError(format!("Failed to serialize chat message: {err}"))
            })?;
        }

        let locator = match chat_ref {
            AgentChatRef::Character {
                character_id,
                file_name,
            } => ChatHistoryLocator::Character {
                character_id: character_id.clone(),
                file_name: file_name.clone(),
            },
            AgentChatRef::Group { chat_id } => ChatHistoryLocator::Group {
                chat_id: chat_id.clone(),
            },
        };

        let begin = self
            .chat_commit_service
            .begin(
                locator,
                ChatCommitOperation::Payload {
                    force: false,
                    cold_source: None,
                },
            )
            .await?;
        let total = jsonl.len() as u64;
        self.chat_commit_service
            .append(&begin.session_id, 0, &jsonl)
            .await?;
        self.chat_commit_service
            .finish(&begin.session_id, total, CurrentCommitReason::Mutation)
            .await?;
        Ok(())
    }

    pub(super) async fn commit_chat_metadata_only(
        &self,
        chat_ref: &AgentChatRef,
        metadata: &Value,
    ) -> Result<i64, ApplicationError> {
        let bytes = serde_json::to_vec(metadata).map_err(|err| {
            ApplicationError::InternalError(format!("Failed to serialize chat metadata: {err}"))
        })?;
        let locator = match chat_ref {
            AgentChatRef::Character {
                character_id,
                file_name,
            } => ChatHistoryLocator::Character {
                character_id: character_id.clone(),
                file_name: file_name.clone(),
            },
            AgentChatRef::Group { chat_id } => ChatHistoryLocator::Group {
                chat_id: chat_id.clone(),
            },
        };
        let begin = self
            .chat_commit_service
            .begin(locator, ChatCommitOperation::Metadata)
            .await?;
        let total = bytes.len() as u64;
        self.chat_commit_service
            .append(&begin.session_id, 0, &bytes)
            .await?;
        let committed = self
            .chat_commit_service
            .finish_with_revision(&begin.session_id, total, CurrentCommitReason::Mutation)
            .await?;
        Ok(committed.revision)
    }
}

pub(super) fn parse_message_range(range: &str, len: usize) -> Result<Vec<usize>, ApplicationError> {
    let trimmed = range.trim();
    if len == 0 {
        return Ok(Vec::new());
    }
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
        return Ok((0..len).collect());
    }
    if trimmed.eq_ignore_ascii_case("last") || trimmed == "-1" {
        return Ok(vec![len - 1]);
    }
    // Single negative or non-negative integer
    if let Ok(single) = trimmed.parse::<i64>() {
        let resolved = if single < 0 {
            len as i64 + single
        } else {
            single
        };
        if resolved < 0 || resolved as usize >= len {
            return Ok(Vec::new());
        }
        return Ok(vec![resolved as usize]);
    }
    // Range `start-end` (supports negative endpoints like `0--1` or `-3--1`)
    let split_pos = trimmed
        .char_indices()
        .skip(1)
        .find(|(_, ch)| *ch == '-')
        .map(|(i, _)| i);
    if let Some(pos) = split_pos {
        let start_str = trimmed[..pos].trim();
        let end_str = trimmed[pos + 1..].trim();
        let start_raw = start_str.parse::<i64>().map_err(|_| {
            ApplicationError::ValidationError(format!("Invalid message range `{range}`"))
        })?;
        let end_raw = end_str.parse::<i64>().map_err(|_| {
            ApplicationError::ValidationError(format!("Invalid message range `{range}`"))
        })?;
        let start = if start_raw < 0 {
            (len as i64 + start_raw).max(0) as usize
        } else {
            start_raw as usize
        };
        let end = if end_raw < 0 {
            (len as i64 + end_raw).max(0) as usize
        } else {
            (end_raw as usize).min(len - 1)
        };
        if start > end || start >= len {
            return Ok(Vec::new());
        }
        return Ok((start..=end).collect());
    }
    Err(ApplicationError::ValidationError(format!(
        "Invalid message range `{range}`"
    )))
}

pub(super) fn raw_record_to_tavern_message(
    index: usize,
    record: &Value,
    include_swipes: bool,
) -> TavernChatMessageDto {
    let is_user = record
        .get("is_user")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_system = record
        .get("is_system")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let role = record
        .get("role")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            if is_user {
                "user".to_string()
            } else if is_system {
                "system".to_string()
            } else {
                "assistant".to_string()
            }
        });
    let message = record
        .get("mes")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let swipe_id = record
        .get("swipe_id")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let swipes = if include_swipes {
        record.get("swipes").and_then(Value::as_array).map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
    } else {
        None
    };

    TavernChatMessageDto {
        message_id: index,
        name: record
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        role,
        is_user,
        is_system,
        is_hidden: is_system,
        message,
        swipe_id,
        swipes,
        extra: record.get("extra").cloned(),
    }
}
