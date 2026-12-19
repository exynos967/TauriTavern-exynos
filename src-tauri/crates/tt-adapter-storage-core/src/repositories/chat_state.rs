use crate::sqlite::{map_sqlite_error, now_epoch_ms};
use rusqlite::{OptionalExtension, Row, params};
use serde_json::{Map, Value};
use tt_domain::errors::DomainError;
use tt_domain::models::chat_state::{ChatStateVersion, SceneWorkingSet, compute_chat_state_digest};

pub fn decode_chat_state_row(row: &Row<'_>) -> rusqlite::Result<ChatStateVersion> {
    let vars_raw: String = row.get(4)?;
    let scene_raw: String = row.get(5)?;
    let variables: Map<String, Value> = serde_json::from_str(&vars_raw).unwrap_or_default();
    let scene_working_set: SceneWorkingSet = serde_json::from_str(&scene_raw).unwrap_or_default();
    Ok(ChatStateVersion {
        workspace_key: row.get(0)?,
        state_id: row.get(1)?,
        parent_state_id: row.get(2)?,
        run_id: row.get(3)?,
        variables,
        scene_working_set,
        persist_manifest_json: row.get(6)?,
        content_digest: row.get(7)?,
        created_at_ms: row.get(8)?,
    })
}

pub const SELECT_CHAT_STATE_COLUMNS: &str = "
    workspace_key, state_id, parent_state_id, run_id,
    variables_json, scene_working_set_json, persist_manifest_json,
    content_digest, created_at_ms
";

pub struct PreparedVersionCommit {
    pub version: ChatStateVersion,
    variables_json: String,
    scene_working_set_json: String,
    digest: String,
}

pub fn prepare_version_for_commit(
    mut version: ChatStateVersion,
) -> Result<PreparedVersionCommit, DomainError> {
    let variables_json = serde_json::to_string(&version.variables).map_err(|e| {
        DomainError::InvalidData(format!("Serialize chat_state variables_json: {e}"))
    })?;
    let scene_working_set_json =
        serde_json::to_string(&version.scene_working_set).map_err(|e| {
            DomainError::InvalidData(format!("Serialize chat_state scene_working_set_json: {e}"))
        })?;
    let digest = compute_chat_state_digest(
        &variables_json,
        &scene_working_set_json,
        version.persist_manifest_json.as_deref(),
    );
    version.content_digest = digest.clone();
    if version.created_at_ms <= 0 {
        version.created_at_ms = now_epoch_ms();
    }

    Ok(PreparedVersionCommit {
        version,
        variables_json,
        scene_working_set_json,
        digest,
    })
}

pub fn commit_version_in_tx(
    tx: &rusqlite::Transaction<'_>,
    prepared: PreparedVersionCommit,
    strict_insert: bool,
) -> Result<ChatStateVersion, DomainError> {
    let PreparedVersionCommit {
        version,
        variables_json,
        scene_working_set_json,
        digest,
    } = prepared;

    if let Some(parent_id) = version.parent_state_id.as_deref() {
        let parent_sql = format!(
            "SELECT {SELECT_CHAT_STATE_COLUMNS} FROM chat_state_versions
             WHERE workspace_key = ?1 AND state_id = ?2"
        );
        let parent: Option<ChatStateVersion> = tx
            .query_row(
                &parent_sql,
                params![&version.workspace_key, parent_id],
                decode_chat_state_row,
            )
            .optional()
            .map_err(|e| map_sqlite_error("Check parent chat_state_version", e))?;
        if let Some(parent_row) = parent
            && parent_row.content_digest == digest
        {
            return Ok(parent_row);
        }
    }

    let insert_sql = if strict_insert {
        "INSERT INTO chat_state_versions (
            workspace_key, state_id, parent_state_id, run_id,
            variables_json, scene_working_set_json, persist_manifest_json,
            content_digest, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"
    } else {
        "INSERT OR REPLACE INTO chat_state_versions (
            workspace_key, state_id, parent_state_id, run_id,
            variables_json, scene_working_set_json, persist_manifest_json,
            content_digest, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"
    };
    tx.execute(
        insert_sql,
        params![
            &version.workspace_key,
            &version.state_id,
            &version.parent_state_id,
            &version.run_id,
            &variables_json,
            &scene_working_set_json,
            &version.persist_manifest_json,
            &version.content_digest,
            version.created_at_ms,
        ],
    )
    .map_err(|e| map_sqlite_error("Insert chat_state_version", e))?;

    Ok(version)
}
