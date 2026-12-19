use rusqlite::{Transaction, params};
use serde_json::Value;
use tt_contracts::chat::{ChatTarget, ChatVariableProjection};
use tt_domain::errors::DomainError;
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::chat_state::{
    ChatStateVersion, chat_variables_edited, chat_workspace_key, extract_message_state_id,
    project_chat_variables, seed_state_from_chat_metadata, set_message_state_id,
    set_swipe_message_vars, set_swipe_state_id,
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

fn write_pointer(
    tx: &Transaction<'_>,
    id: i64,
    index: usize,
    raw: &str,
    message: &mut Value,
    swipe: usize,
    state: &ChatStateVersion,
) -> Result<(), DomainError> {
    if message["swipe_id"].as_u64().unwrap_or(0) as usize == swipe {
        set_message_state_id(message, &state.state_id);
    }
    set_swipe_state_id(message, swipe, &state.state_id);
    let next = message.to_string();
    tx.execute(
        "UPDATE chat_messages SET raw_json = ?1 WHERE chat_id = ?2 AND msg_idx = ?3",
        params![next, id, index as i64],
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
        Self::update_chat_metadata_in_tx(tx, kind, owner, stem, meta.to_string().as_bytes(), None)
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
        if let Some(vars) = binding.message_variables {
            set_swipe_message_vars(&mut message, binding.swipe_id, vars);
        }
        write_pointer(
            tx,
            id,
            binding.message_index,
            &raw,
            &mut message,
            binding.swipe_id,
            state,
        )?;
        if binding.message_index + 1 == count as usize
            && message["swipe_id"].as_u64().unwrap_or(0) as usize == binding.swipe_id
        {
            let mut meta = parse(metadata.as_deref().unwrap_or("{}"))?;
            Self::write_projection(tx, kind, &owner, &stem, &mut meta, state)?;
        }
        Ok(())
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
        if pointer.is_none() {
            for row in rows {
                let (_, record) = row.map_err(|e| map_sqlite_error("Read chat branch", e))?;
                if record.contains("stateId")
                    && let Some(sid) = extract_message_state_id(&parse(&record)?)
                {
                    pointer = Some(sid);
                    break;
                }
            }
        }
        let effective = pointer.as_deref().map(load).transpose()?.flatten();
        let projected = watermark
            .filter(|id| Some(*id) != pointer.as_deref())
            .map(load)
            .transpose()?
            .flatten();
        let vars = meta.get("variables").and_then(Value::as_object);
        let edited = chat_variables_edited(vars, projected.as_ref(), effective.as_ref());
        let state = if edited {
            let mut next = effective.unwrap_or_else(|| {
                let mut root = ChatStateVersion::empty_root(&workspace, now_epoch_ms());
                root.scene_working_set = seed_state_from_chat_metadata(&meta).1;
                root
            });
            next.parent_state_id = (!next.state_id.is_empty()).then_some(next.state_id);
            next.state_id = Uuid::new_v4().to_string();
            next.run_id = None;
            next.created_at_ms = now_epoch_ms();
            next.variables = vars.cloned().unwrap_or_default();
            let committed = commit_version_in_tx(tx, prepare_version_for_commit(next)?, true)?;
            write_pointer(tx, id, index, &raw, &mut last, swipe, &committed)?;
            committed
        } else if let Some(state) = effective {
            state
        } else {
            return Ok(None);
        };
        if watermark != Some(&state.state_id) || vars != Some(&state.variables) {
            Self::write_projection(tx, kind, owner, stem, &mut meta, &state)?;
        }
        Ok(Some(ChatVariableProjection {
            state_id: state.state_id,
            variables: state.variables,
            message_index: index,
            swipe_id: swipe,
        }))
    }
}
