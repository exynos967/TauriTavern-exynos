use std::collections::BTreeSet;

use async_trait::async_trait;
use serde_json::{Map, Value};
use tokio::fs;

use tt_adapter_storage_core::sqlite::rusqlite::{self, OptionalExtension, Row, params};
use tt_adapter_storage_core::sqlite::{
    exec, map_sqlite_error, now_epoch_ms, query_optional, query_vec,
};
use tt_domain::errors::DomainError;
use tt_domain::models::chat_state::{ChatStateVersion, SceneWorkingSet, compute_chat_state_digest};
use tt_ports::repositories::chat_state_repository::{
    AtomicOutputSideEffectCommit, AtomicOutputSideEffectOutcome, ChatStateRepository,
};

use super::SqliteAgentRepository;
use super::fs_tree::{copy_directory_contents, inspect_optional_dir, remove_optional_dir};
use super::validate_segment;

fn decode_chat_state_row(row: &Row<'_>) -> rusqlite::Result<ChatStateVersion> {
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

const SELECT_CHAT_STATE_COLUMNS: &str = "
    workspace_key, state_id, parent_state_id, run_id,
    variables_json, scene_working_set_json, persist_manifest_json,
    content_digest, created_at_ms
";

#[async_trait]
impl ChatStateRepository for SqliteAgentRepository {
    async fn get_state(
        &self,
        workspace_key: &str,
        state_id: &str,
    ) -> Result<Option<ChatStateVersion>, DomainError> {
        validate_segment(workspace_key, "workspace_key")?;
        validate_segment(state_id, "state_id")?;
        let ws = workspace_key.to_owned();
        let sid = state_id.to_owned();
        self.library
            .read_async(move |conn| {
                let sql = format!(
                    "SELECT {SELECT_CHAT_STATE_COLUMNS} FROM chat_state_versions
                     WHERE workspace_key = ?1 AND state_id = ?2"
                );
                query_optional(
                    conn,
                    &sql,
                    params![ws, sid],
                    decode_chat_state_row,
                    "Load chat_state_version",
                )
            })
            .await
    }

    async fn list_states(&self, workspace_key: &str) -> Result<Vec<ChatStateVersion>, DomainError> {
        validate_segment(workspace_key, "workspace_key")?;
        let ws = workspace_key.to_owned();
        self.library
            .read_async(move |conn| {
                let sql = format!(
                    "SELECT {SELECT_CHAT_STATE_COLUMNS} FROM chat_state_versions
                     WHERE workspace_key = ?1
                     ORDER BY created_at_ms ASC, state_id ASC"
                );
                query_vec(
                    conn,
                    &sql,
                    [ws],
                    decode_chat_state_row,
                    [
                        "Prepare list chat_state_versions",
                        "Query list chat_state_versions",
                        "Decode chat_state_version row",
                    ],
                )
            })
            .await
    }

    async fn commit_state(
        &self,
        mut version: ChatStateVersion,
    ) -> Result<ChatStateVersion, DomainError> {
        validate_segment(&version.workspace_key, "workspace_key")?;
        validate_segment(&version.state_id, "state_id")?;
        if let Some(parent) = &version.parent_state_id {
            validate_segment(parent, "parent_state_id")?;
        }

        let variables_json = serde_json::to_string(&version.variables).map_err(|e| {
            DomainError::InvalidData(format!("Serialize chat_state variables_json: {e}"))
        })?;
        let scene_working_set_json =
            serde_json::to_string(&version.scene_working_set).map_err(|e| {
                DomainError::InvalidData(format!(
                    "Serialize chat_state scene_working_set_json: {e}"
                ))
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

        self.library
            .tx_async(move |tx| {
                // Idempotent reuse: when parent exists with identical content_digest, return parent.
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

                tx.execute(
                    "INSERT OR REPLACE INTO chat_state_versions (
                        workspace_key, state_id, parent_state_id, run_id,
                        variables_json, scene_working_set_json, persist_manifest_json,
                        content_digest, created_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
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
            })
            .await
    }

    async fn get_output_side_effect_state(
        &self,
        workspace_key: &str,
        idempotency_key: &str,
    ) -> Result<Option<ChatStateVersion>, DomainError> {
        validate_segment(workspace_key, "workspace_key")?;
        let ws = workspace_key.to_owned();
        let key = idempotency_key.to_owned();
        self.library
            .read_async(move |conn| {
                let state_id: Option<String> = conn
                    .query_row(
                        "SELECT state_id FROM chat_output_side_effects
                         WHERE workspace_key = ?1 AND idempotency_key = ?2",
                        params![&ws, &key],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Lookup chat_output_side_effects", e))?;
                let Some(state_id) = state_id else {
                    return Ok(None);
                };
                let sql = format!(
                    "SELECT {SELECT_CHAT_STATE_COLUMNS} FROM chat_state_versions
                     WHERE workspace_key = ?1 AND state_id = ?2"
                );
                query_optional(
                    conn,
                    &sql,
                    params![&ws, &state_id],
                    decode_chat_state_row,
                    "Load state for chat_output_side_effect",
                )
            })
            .await
    }

    async fn commit_output_side_effect_atomic(
        &self,
        commit: AtomicOutputSideEffectCommit,
    ) -> Result<AtomicOutputSideEffectOutcome, DomainError> {
        validate_segment(&commit.workspace_key, "workspace_key")?;
        if commit.idempotency_key.trim().is_empty() {
            return Err(DomainError::InvalidData(
                "idempotency_key cannot be empty".to_string(),
            ));
        }
        let mut version = commit.version;
        if version.workspace_key != commit.workspace_key {
            return Err(DomainError::InvalidData(
                "commit workspace_key does not match version.workspace_key".to_string(),
            ));
        }
        validate_segment(&version.state_id, "state_id")?;
        if let Some(parent) = &version.parent_state_id {
            validate_segment(parent, "parent_state_id")?;
        }

        let variables_json = serde_json::to_string(&version.variables).map_err(|e| {
            DomainError::InvalidData(format!("Serialize chat_state variables_json: {e}"))
        })?;
        let scene_working_set_json =
            serde_json::to_string(&version.scene_working_set).map_err(|e| {
                DomainError::InvalidData(format!(
                    "Serialize chat_state scene_working_set_json: {e}"
                ))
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
        let workspace_key = commit.workspace_key;
        let idempotency_key = commit.idempotency_key;
        let global_variables_update = commit.global_variables_update;

        self.library
            .tx_async(move |tx| {
                // 1. Authoritative idempotency check inside the exclusive write transaction.
                let existing_state_id: Option<String> = tx
                    .query_row(
                        "SELECT state_id FROM chat_output_side_effects
                         WHERE workspace_key = ?1 AND idempotency_key = ?2",
                        params![&workspace_key, &idempotency_key],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check chat_output_side_effects", e))?;
                if let Some(existing_id) = existing_state_id {
                    let sql = format!(
                        "SELECT {SELECT_CHAT_STATE_COLUMNS} FROM chat_state_versions
                         WHERE workspace_key = ?1 AND state_id = ?2"
                    );
                    let existing_state = tx
                        .query_row(
                            &sql,
                            params![&workspace_key, &existing_id],
                            decode_chat_state_row,
                        )
                        .optional()
                        .map_err(|e| {
                            map_sqlite_error("Load existing output side effect state", e)
                        })?;
                    return Ok(AtomicOutputSideEffectOutcome::AlreadyApplied { existing_state });
                }

                // 2. Write global variables inside the SAME transaction so any subsequent failure
                //    rolls back both `native_settings` and branch state together.
                if let Some((native_key, raw_json)) = global_variables_update {
                    tx.execute(
                        "INSERT OR REPLACE INTO native_settings (key, raw_json, updated_at_ms)
                         VALUES (?1, ?2, ?3)",
                        params![&native_key, &raw_json, version.created_at_ms],
                    )
                    .map_err(|e| map_sqlite_error("Update native_settings global vars in tx", e))?;
                }

                // 3. Commit (or idempotently reuse unchanged parent) `ChatStateVersion`.
                //    Use strict `INSERT INTO` so an unexpected state_id collision fails and rolls back.
                let mut committed = version;
                let mut reused_parent = None;
                if let Some(parent_id) = committed.parent_state_id.as_deref() {
                    let parent_sql = format!(
                        "SELECT {SELECT_CHAT_STATE_COLUMNS} FROM chat_state_versions
                         WHERE workspace_key = ?1 AND state_id = ?2"
                    );
                    let parent: Option<ChatStateVersion> = tx
                        .query_row(
                            &parent_sql,
                            params![&workspace_key, parent_id],
                            decode_chat_state_row,
                        )
                        .optional()
                        .map_err(|e| map_sqlite_error("Check parent chat_state_version", e))?;
                    if let Some(parent_row) = parent
                        && parent_row.content_digest == digest
                    {
                        reused_parent = Some(parent_row);
                    }
                }

                if let Some(parent_row) = reused_parent {
                    committed = parent_row;
                } else {
                    tx.execute(
                        "INSERT INTO chat_state_versions (
                            workspace_key, state_id, parent_state_id, run_id,
                            variables_json, scene_working_set_json, persist_manifest_json,
                            content_digest, created_at_ms
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                        params![
                            &committed.workspace_key,
                            &committed.state_id,
                            &committed.parent_state_id,
                            &committed.run_id,
                            &variables_json,
                            &scene_working_set_json,
                            &committed.persist_manifest_json,
                            &committed.content_digest,
                            committed.created_at_ms,
                        ],
                    )
                    .map_err(|e| {
                        map_sqlite_error("Insert chat_state_version in atomic commit", e)
                    })?;
                }

                // 4. Register the unique `(workspace_key, idempotency_key)` guard in the same tx.
                tx.execute(
                    "INSERT INTO chat_output_side_effects (
                        workspace_key, idempotency_key, state_id, created_at_ms
                     ) VALUES (?1, ?2, ?3, ?4)",
                    params![
                        &workspace_key,
                        &idempotency_key,
                        &committed.state_id,
                        committed.created_at_ms,
                    ],
                )
                .map_err(|e| map_sqlite_error("Register chat_output_side_effects key", e))?;

                Ok(AtomicOutputSideEffectOutcome::Applied(committed))
            })
            .await
    }

    async fn copy_states(
        &self,
        source_workspace_key: &str,
        target_workspace_key: &str,
        only_state_ids: Option<&BTreeSet<String>>,
    ) -> Result<usize, DomainError> {
        validate_segment(source_workspace_key, "source_workspace_key")?;
        validate_segment(target_workspace_key, "target_workspace_key")?;
        let _guard = self.persist_lock.lock().await;

        let source_states = self.list_states(source_workspace_key).await?;
        let states_to_copy: Vec<ChatStateVersion> = match only_state_ids {
            Some(filter) => {
                // Include transitive parent chain for every retained state ID.
                let by_id: std::collections::HashMap<&str, &ChatStateVersion> = source_states
                    .iter()
                    .map(|s| (s.state_id.as_str(), s))
                    .collect();
                let mut needed = BTreeSet::<String>::new();
                for sid in filter {
                    let mut cursor = Some(sid.as_str());
                    while let Some(id) = cursor {
                        if !needed.insert(id.to_owned()) {
                            break;
                        }
                        cursor = by_id.get(id).and_then(|s| s.parent_state_id.as_deref());
                    }
                }
                source_states
                    .into_iter()
                    .filter(|s| needed.contains(&s.state_id))
                    .collect()
            }
            None => source_states,
        };

        // Collect all on-disk persistent-state directories referenced by the copied states.
        let mut disk_ids = BTreeSet::<String>::new();
        for state in &states_to_copy {
            if let Some(disk_id) = state.persist_disk_state_id() {
                disk_ids.insert(disk_id);
            }
            disk_ids.insert(state.state_id.clone());
        }

        let src_states_dir = self
            .chat_dir(source_workspace_key)?
            .join("persistent-states");
        let dst_states_dir = self
            .chat_dir(target_workspace_key)?
            .join("persistent-states");
        if inspect_optional_dir(&src_states_dir, "Source persistent-states").await? {
            for disk_id in &disk_ids {
                let src_one = src_states_dir.join(disk_id);
                if inspect_optional_dir(&src_one, "Source persistent-state dir").await? {
                    let dst_one = dst_states_dir.join(disk_id);
                    copy_directory_contents(&src_one, &dst_one).await?;
                }
            }
        }

        let src_key = source_workspace_key.to_owned();
        let dst_key = target_workspace_key.to_owned();
        let now = now_epoch_ms();
        let copied_count = states_to_copy.len();
        let copied_state_ids: BTreeSet<String> =
            states_to_copy.iter().map(|s| s.state_id.clone()).collect();
        self.library
            .tx_async(move |tx| {
                for state in states_to_copy {
                    let vars_json =
                        serde_json::to_string(&state.variables).unwrap_or_else(|_| "{}".into());
                    let scene_json = serde_json::to_string(&state.scene_working_set)
                        .unwrap_or_else(|_| "{}".into());
                    tx.execute(
                        "INSERT OR REPLACE INTO chat_state_versions (
                            workspace_key, state_id, parent_state_id, run_id,
                            variables_json, scene_working_set_json, persist_manifest_json,
                            content_digest, created_at_ms
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                        params![
                            &dst_key,
                            &state.state_id,
                            &state.parent_state_id,
                            &state.run_id,
                            &vars_json,
                            &scene_json,
                            &state.persist_manifest_json,
                            &state.content_digest,
                            now,
                        ],
                    )
                    .map_err(|e| map_sqlite_error("Copy chat_state_version", e))?;
                }
                for sid in &copied_state_ids {
                    tx.execute(
                        "INSERT OR IGNORE INTO chat_output_side_effects (
                            workspace_key, idempotency_key, state_id, created_at_ms
                         )
                         SELECT ?1, idempotency_key, state_id, ?2
                         FROM chat_output_side_effects
                         WHERE workspace_key = ?3 AND state_id = ?4",
                        params![&dst_key, now, &src_key, sid],
                    )
                    .map_err(|e| map_sqlite_error("Copy chat_output_side_effects", e))?;
                }
                Ok(())
            })
            .await?;

        Ok(copied_count)
    }

    async fn prune_unreachable_states(
        &self,
        workspace_key: &str,
        retained_state_ids: &BTreeSet<String>,
    ) -> Result<Vec<String>, DomainError> {
        validate_segment(workspace_key, "workspace_key")?;
        for id in retained_state_ids {
            validate_segment(id, "retained_state_id")?;
        }
        let _guard = self.persist_lock.lock().await;

        let all_states = self.list_states(workspace_key).await?;
        // Walk parent_state_id transitively (matching copy_states reachability semantics) so
        // ancestors of retained states remain unbroken in the branch state tree.
        let by_id: std::collections::HashMap<&str, &ChatStateVersion> = all_states
            .iter()
            .map(|s| (s.state_id.as_str(), s))
            .collect();
        let mut reachable = BTreeSet::<String>::new();
        for sid in retained_state_ids {
            let mut cursor = Some(sid.as_str());
            while let Some(id) = cursor {
                if !reachable.insert(id.to_owned()) {
                    break;
                }
                cursor = by_id.get(id).and_then(|s| s.parent_state_id.as_deref());
            }
        }

        let mut removed_ids = Vec::<String>::new();
        let mut retained_disk_dirs = BTreeSet::<String>::new();

        for state in &all_states {
            if reachable.contains(&state.state_id) {
                retained_disk_dirs.insert(state.state_id.clone());
                if let Some(disk_id) = state.persist_disk_state_id() {
                    retained_disk_dirs.insert(disk_id);
                }
            } else {
                removed_ids.push(state.state_id.clone());
            }
        }

        if !removed_ids.is_empty() {
            let ws = workspace_key.to_owned();
            let to_delete = removed_ids.clone();
            self.library
                .tx_async(move |tx| {
                    for sid in &to_delete {
                        exec(
                            tx,
                            "DELETE FROM chat_state_versions WHERE workspace_key = ?1 AND state_id = ?2",
                            params![&ws, sid],
                            "Prune unreachable chat_state_version",
                        )?;
                        exec(
                            tx,
                            "DELETE FROM chat_output_side_effects WHERE workspace_key = ?1 AND state_id = ?2",
                            params![&ws, sid],
                            "Prune unreachable chat_output_side_effects",
                        )?;
                    }
                    Ok(())
                })
                .await?;
        }

        // Sweep unreferenced physical `persistent-states/<id>/` directories on disk.
        let states_dir = self.chat_dir(workspace_key)?.join("persistent-states");
        if inspect_optional_dir(&states_dir, "Persistent states directory").await? {
            let mut entries = fs::read_dir(&states_dir)
                .await
                .map_err(|e| DomainError::file_io("read persistent-states", workspace_key, e))?;
            while let Some(entry) = entries
                .next_entry()
                .await
                .map_err(|e| DomainError::file_io("iterate persistent-states", workspace_key, e))?
            {
                let Some(name) = entry.file_name().to_str().map(ToOwned::to_owned) else {
                    continue;
                };
                if name.starts_with('.') || retained_disk_dirs.contains(&name) {
                    continue;
                }
                let path = entry.path();
                if remove_optional_dir(&path, "Pruned persistent state directory").await?
                    && !removed_ids.contains(&name)
                {
                    removed_ids.push(name);
                }
            }
        }

        removed_ids.sort();
        Ok(removed_ids)
    }

    async fn delete_workspace_states(&self, workspace_key: &str) -> Result<usize, DomainError> {
        validate_segment(workspace_key, "workspace_key")?;
        let _guard = self.persist_lock.lock().await;
        let ws = workspace_key.to_owned();
        let deleted = self
            .library
            .tx_async(move |tx| {
                exec(
                    tx,
                    "DELETE FROM chat_output_side_effects WHERE workspace_key = ?1",
                    [&ws],
                    "Delete workspace chat_output_side_effects",
                )?;
                exec(
                    tx,
                    "DELETE FROM chat_state_versions WHERE workspace_key = ?1",
                    [&ws],
                    "Delete workspace chat_state_versions",
                )
            })
            .await?;
        let states_dir = self.chat_dir(workspace_key)?.join("persistent-states");
        let _ = remove_optional_dir(&states_dir, "Workspace persistent-states").await?;
        Ok(deleted)
    }
}
