use std::collections::BTreeSet;

use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::Value;
use tt_contracts::chat::{ChatTarget, ChatVariableProjection};
use tt_domain::errors::DomainError;
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::chat_state::{
    ChatStateVersion, chat_variables_edited, chat_workspace_key, collect_reachable_state_ids,
    extract_message_state_id, extract_timed_world_info_from_chat_metadata, is_system_message,
    project_chat_variables, seed_state_from_chat_metadata_with_chat_len, set_message_state_id,
    try_set_swipe_message_vars, try_set_swipe_state_id, validate_message_swipe_index,
};
use tt_ports::repositories::chat_state_repository::ChatStateBinding;
use uuid::Uuid;

use super::{SqliteChatRepository, require_chat_row};
use crate::repositories::chat_state::{
    SELECT_CHAT_STATE_COLUMNS, commit_version_in_tx, decode_chat_state_row,
    prepare_version_for_commit,
};
use crate::sqlite::{map_sqlite_error, now_epoch_ms, query_optional};

fn parse(raw: &str) -> Result<Value, DomainError> {
    serde_json::from_str(raw)
        .map_err(|e| DomainError::InvalidData(format!("Invalid chat record: {e}")))
}

#[derive(Clone, Copy)]
struct PointerTarget {
    message_index: usize,
    swipe_id: usize,
    allow_append_next: bool,
    bind_chat_state_pointer: bool,
}

fn write_pointer(
    tx: &Transaction<'_>,
    id: i64,
    raw: &str,
    message: &mut Value,
    target: PointerTarget,
    state: &ChatStateVersion,
) -> Result<(), DomainError> {
    validate_message_swipe_index(message, target.swipe_id, target.allow_append_next)?;
    if target.bind_chat_state_pointer {
        if message["swipe_id"].as_u64().unwrap_or(0) as usize == target.swipe_id {
            set_message_state_id(message, &state.state_id);
        }
        try_set_swipe_state_id(
            message,
            target.swipe_id,
            &state.state_id,
            target.allow_append_next,
        )?;
    }
    let next = message.to_string();
    tx.execute(
        "UPDATE chat_messages SET raw_json = ?1 WHERE chat_id = ?2 AND msg_idx = ?3",
        params![next, id, target.message_index as i64],
    )
    .map_err(|e| map_sqlite_error("Bind chat state", e))?;
    tx.execute(
        "UPDATE chats SET byte_size = byte_size + ?1 WHERE id = ?2",
        params![next.len() as i64 - raw.len() as i64, id],
    )
    .map_err(|e| map_sqlite_error("Update chat size", e))?;
    Ok(())
}

impl SqliteChatRepository {
    fn write_projection(
        tx: &Transaction<'_>,
        kind: &str,
        owner: &str,
        stem: &str,
        meta: &mut Value,
        state: &ChatStateVersion,
    ) -> Result<(), DomainError> {
        if !meta.is_object()
            || ["extensions", "extensions/tauritavern"].iter().any(|key| {
                meta.pointer(&format!("/{key}"))
                    .is_some_and(|v| !v.is_object() && !v.is_null())
            })
        {
            return Err(DomainError::InvalidData(
                "Invalid chat metadata extensions".into(),
            ));
        }
        project_chat_variables(state, meta);
        if let Some(obj) = meta.as_object_mut() {
            obj.remove("timedWorldInfo");
            if state.scene_working_set.timed_world_info.sticky.is_empty()
                && state.scene_working_set.timed_world_info.cooldown.is_empty()
            {
                obj.remove("timed_world_info");
            } else {
                obj.insert(
                    "timed_world_info".to_string(),
                    serde_json::json!({
                        "sticky": state.scene_working_set.timed_world_info.sticky,
                        "cooldown": state.scene_working_set.timed_world_info.cooldown,
                    }),
                );
            }
        }
        Self::update_chat_metadata_in_tx(
            tx,
            kind,
            owner,
            stem,
            meta.to_string().as_bytes(),
            None,
            None,
        )?;
        Ok(())
    }

    pub fn bind_chat_state(
        tx: &Transaction<'_>,
        binding: ChatStateBinding,
        state: &ChatStateVersion,
    ) -> Result<(), DomainError> {
        let target = match binding.chat_ref {
            AgentChatRef::Character {
                character_id,
                file_name,
            } => ChatTarget::Character {
                character_id,
                file_name,
            },
            AgentChatRef::Group { chat_id } => ChatTarget::Group { chat_id },
        };
        let (kind, owner, stem) = Self::target_keys(&target)?;
        let (id, metadata, count): (i64, Option<String>, i64) = require_chat_row(
            tx,
            kind,
            &owner,
            &stem,
            "id, chat_metadata_raw, message_count",
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            "Load state target",
        )?;
        let raw: String = tx
            .query_row(
                "SELECT raw_json FROM chat_messages WHERE chat_id = ?1 AND msg_idx = ?2",
                params![id, binding.message_index as i64],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("Load target message", e))?;
        let mut message = parse(&raw)?;
        validate_message_swipe_index(&message, binding.swipe_id, binding.allow_append_next_swipe)?;
        if let Some(vars) = binding.message_variables.as_ref() {
            try_set_swipe_message_vars(
                &mut message,
                binding.swipe_id,
                vars.clone(),
                binding.allow_append_next_swipe,
            )?;
        }
        write_pointer(
            tx,
            id,
            &raw,
            &mut message,
            PointerTarget {
                message_index: binding.message_index,
                swipe_id: binding.swipe_id,
                allow_append_next: binding.allow_append_next_swipe,
                bind_chat_state_pointer: binding.bind_chat_state_pointer,
            },
            state,
        )?;
        if binding.bind_chat_state_pointer
            && binding.message_index + 1 == count as usize
            && message["swipe_id"].as_u64().unwrap_or(0) as usize == binding.swipe_id
        {
            let mut meta = parse(metadata.as_deref().unwrap_or("{}"))?;
            Self::write_projection(tx, kind, &owner, &stem, &mut meta, state)?;
        }
        Ok(())
    }

    /// Atomically updates only a single message swipe's `variables` slot inside the caller's
    /// SQLite write transaction without rewriting unrelated chat messages or forcing a full snapshot.
    pub fn write_message_variables_only(
        tx: &Transaction<'_>,
        binding: ChatStateBinding,
    ) -> Result<(), DomainError> {
        let Some(vars) = binding.message_variables else {
            return Ok(());
        };
        let target = match binding.chat_ref {
            AgentChatRef::Character {
                character_id,
                file_name,
            } => ChatTarget::Character {
                character_id,
                file_name,
            },
            AgentChatRef::Group { chat_id } => ChatTarget::Group { chat_id },
        };
        let (kind, owner, stem) = Self::target_keys(&target)?;
        let id: i64 = require_chat_row(
            tx,
            kind,
            &owner,
            &stem,
            "id",
            |r| r.get(0),
            "Load message variable target chat",
        )?;
        let raw: String = tx
            .query_row(
                "SELECT raw_json FROM chat_messages WHERE chat_id = ?1 AND msg_idx = ?2",
                params![id, binding.message_index as i64],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("Load target message for variables", e))?;
        let mut message = parse(&raw)?;
        try_set_swipe_message_vars(
            &mut message,
            binding.swipe_id,
            vars,
            binding.allow_append_next_swipe,
        )?;
        let next = message.to_string();
        tx.execute(
            "UPDATE chat_messages SET raw_json = ?1 WHERE chat_id = ?2 AND msg_idx = ?3",
            params![next, id, binding.message_index as i64],
        )
        .map_err(|e| map_sqlite_error("Update message variables", e))?;
        tx.execute(
            "UPDATE chats SET byte_size = byte_size + ?1, updated_at_ms = ?2 WHERE id = ?3",
            params![next.len() as i64 - raw.len() as i64, now_epoch_ms(), id],
        )
        .map_err(|e| map_sqlite_error("Update chat size after message variables", e))?;
        Ok(())
    }

    /// Loads the authoritative reachable `stateId` set directly from persisted SQLite messages
    /// inside the caller's transaction, verifying `expected_stable_chat_id` so cross-chat GC is impossible.
    /// Returns `Ok(None)` if the chat no longer exists or its stable identity does not match.
    pub fn load_persisted_reachable_state_ids_in_tx(
        tx: &Transaction<'_>,
        chat_ref: &AgentChatRef,
        expected_stable_chat_id: &str,
    ) -> Result<Option<(String, BTreeSet<String>)>, DomainError> {
        let expected = expected_stable_chat_id.trim();
        if expected.is_empty() {
            return Err(DomainError::InvalidData(
                "stable_chat_id must not be empty".into(),
            ));
        }
        let target = match chat_ref {
            AgentChatRef::Character {
                character_id,
                file_name,
            } => ChatTarget::Character {
                character_id: character_id.clone(),
                file_name: file_name.clone(),
            },
            AgentChatRef::Group { chat_id } => ChatTarget::Group {
                chat_id: chat_id.clone(),
            },
        };
        let (kind, owner, stem) = Self::target_keys(&target)?;
        let row: Option<Option<String>> = tx
            .query_row(
                "SELECT integrity FROM chats WHERE kind = ?1 AND owner_key = ?2 AND file_name = ?3",
                params![kind, &owner, &stem],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| map_sqlite_error("Load chat identity for state pruning", e))?;
        let Some(integrity) = row else {
            return Ok(None);
        };
        let actual_stable_id = if kind == "group" {
            stem.as_str()
        } else {
            integrity.as_deref().unwrap_or("")
        };
        if actual_stable_id != expected {
            return Ok(None);
        }
        let workspace_key = chat_workspace_key(kind, actual_stable_id);
        // Multiple characters may legitimately share the same `integrity` (and therefore the
        // same `workspace_key`). Scan persisted messages across EVERY chat sharing this workspace
        // so pruning from one chat can never delete states still referenced by another chat.
        let mut sibling_stmt = if kind == "group" {
            tx.prepare_cached("SELECT id FROM chats WHERE kind = 'group' AND file_name = ?1")
        } else {
            tx.prepare_cached("SELECT id FROM chats WHERE kind = 'character' AND integrity = ?1")
        }
        .map_err(|e| map_sqlite_error("Prepare workspace chat lookup for pruning", e))?;
        let chat_ids: Vec<i64> = sibling_stmt
            .query_map([actual_stable_id], |row| row.get::<_, i64>(0))
            .map_err(|e| map_sqlite_error("Query workspace chats for pruning", e))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| map_sqlite_error("Read workspace chat ids for pruning", e))?;

        let mut msg_stmt = tx
            .prepare_cached(
                "SELECT raw_json FROM chat_messages WHERE chat_id = ?1 ORDER BY msg_idx ASC",
            )
            .map_err(|e| map_sqlite_error("Prepare persisted chat messages for pruning", e))?;
        let mut retained = BTreeSet::new();
        for cid in chat_ids {
            let rows = msg_stmt
                .query_map([cid], |row| row.get::<_, String>(0))
                .map_err(|e| map_sqlite_error("Query persisted chat messages for pruning", e))?;
            let mut messages = Vec::new();
            for row in rows {
                let raw = row
                    .map_err(|e| map_sqlite_error("Read persisted chat message for pruning", e))?;
                messages.push(parse(&raw)?);
            }
            retained.extend(collect_reachable_state_ids(&messages));
        }
        Ok(Some((workspace_key, retained)))
    }

    pub(super) fn reconcile_chat_variables(
        tx: &Transaction<'_>,
        kind: &str,
        owner: &str,
        stem: &str,
    ) -> Result<Option<ChatVariableProjection>, DomainError> {
        let (id, metadata, integrity): (i64, Option<String>, Option<String>) = require_chat_row(
            tx,
            kind,
            owner,
            stem,
            "id, chat_metadata_raw, integrity",
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            "Read chat projection",
        )?;
        let Some(stable_id) = (if kind == "group" {
            Some(stem)
        } else {
            integrity.as_deref()
        })
        .filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        let mut meta = parse(metadata.as_deref().unwrap_or("{}"))?;
        let workspace = chat_workspace_key(kind, stable_id);
        let load = |sid: &str| {
            query_optional(
                tx,
                &format!(
                    "SELECT {SELECT_CHAT_STATE_COLUMNS} FROM chat_state_versions WHERE workspace_key = ?1 AND state_id = ?2"
                ),
                params![workspace, sid],
                decode_chat_state_row,
                "Load projected chat state",
            )
        };
        let watermark = meta
            .pointer("/extensions/tauritavern/projectedStateId")
            .and_then(Value::as_str);
        let mut stmt = tx.prepare_cached("SELECT msg_idx, raw_json FROM chat_messages WHERE chat_id = ?1 ORDER BY msg_idx DESC")
            .map_err(|e| map_sqlite_error("Prepare active chat branch", e))?;
        let mut rows = stmt
            .query_map([id], |row| {
                Ok((row.get::<_, i64>(0)? as usize, row.get::<_, String>(1)?))
            })
            .map_err(|e| map_sqlite_error("Load active chat branch", e))?;
        let Some((index, raw)) = rows
            .next()
            .transpose()
            .map_err(|e| map_sqlite_error("Read chat tail", e))?
        else {
            return Ok(None);
        };
        let mut last = parse(&raw)?;
        let swipe = last["swipe_id"].as_u64().unwrap_or(0) as usize;
        let mut pointer = extract_message_state_id(&last);
        // Count non-system messages to match ST `WorldInfoTimedEffects` `coreChat.length`.
        let mut scan_message_count: usize = usize::from(!is_system_message(&last));
        for row in rows {
            let (_, record) = row.map_err(|e| map_sqlite_error("Read chat branch", e))?;
            let parsed = parse(&record)?;
            if !is_system_message(&parsed) {
                scan_message_count += 1;
            }
            if pointer.is_none()
                && record.contains("stateId")
                && let Some(sid) = extract_message_state_id(&parsed)
            {
                pointer = Some(sid);
            }
        }
        let effective = pointer.as_deref().map(load).transpose()?.flatten();
        let projected = watermark
            .filter(|id| Some(*id) != pointer.as_deref())
            .map(load)
            .transpose()?
            .flatten();
        let vars = meta.get("variables").and_then(Value::as_object);
        let vars_edited = chat_variables_edited(vars, projected.as_ref(), effective.as_ref());
        let scan_len = Some(scan_message_count);
        let incoming_timed = extract_timed_world_info_from_chat_metadata(&meta, scan_len);
        let timed_edited = incoming_timed.as_ref().is_some_and(|timed| {
            let base = projected.as_ref().or(effective.as_ref());
            match base {
                Some(state) => {
                    *timed != state.scene_working_set.timed_world_info
                        && effective
                            .as_ref()
                            .is_none_or(|eff| *timed != eff.scene_working_set.timed_world_info)
                }
                None => !timed.sticky.is_empty() || !timed.cooldown.is_empty(),
            }
        });
        let pointer_written = vars_edited || timed_edited;
        let state = if pointer_written {
            let mut next = effective.unwrap_or_else(|| {
                let mut root = ChatStateVersion::empty_root(&workspace, now_epoch_ms());
                root.scene_working_set =
                    seed_state_from_chat_metadata_with_chat_len(&meta, scan_len).1;
                root
            });
            next.parent_state_id = (!next.state_id.is_empty()).then_some(next.state_id);
            next.state_id = Uuid::new_v4().to_string();
            next.run_id = None;
            next.created_at_ms = now_epoch_ms();
            if vars_edited {
                next.variables = vars.cloned().unwrap_or_default();
            }
            if let Some(timed) = incoming_timed
                && timed_edited
            {
                next.scene_working_set.timed_world_info = timed;
            }
            let committed = commit_version_in_tx(tx, prepare_version_for_commit(next)?, true)?;
            write_pointer(
                tx,
                id,
                &raw,
                &mut last,
                PointerTarget {
                    message_index: index,
                    swipe_id: swipe,
                    allow_append_next: false,
                    bind_chat_state_pointer: true,
                },
                &committed,
            )?;
            committed
        } else if let Some(state) = effective {
            state
        } else {
            return Ok(None);
        };
        let has_stale_camel_timed = meta.get("timedWorldInfo").is_some();
        let projected_timed =
            extract_timed_world_info_from_chat_metadata(&meta, scan_len).unwrap_or_default();
        if watermark != Some(&state.state_id)
            || vars != Some(&state.variables)
            || has_stale_camel_timed
            || projected_timed != state.scene_working_set.timed_world_info
        {
            Self::write_projection(tx, kind, owner, stem, &mut meta, &state)?;
        }
        let timed_projection = if state.scene_working_set.timed_world_info.sticky.is_empty()
            && state.scene_working_set.timed_world_info.cooldown.is_empty()
        {
            None
        } else {
            Some(serde_json::json!({
                "sticky": state.scene_working_set.timed_world_info.sticky,
                "cooldown": state.scene_working_set.timed_world_info.cooldown,
            }))
        };
        Ok(Some(ChatVariableProjection {
            state_id: state.state_id,
            variables: state.variables,
            timed_world_info: timed_projection,
            message_index: index,
            swipe_id: swipe,
            pointer_written,
        }))
    }
}
