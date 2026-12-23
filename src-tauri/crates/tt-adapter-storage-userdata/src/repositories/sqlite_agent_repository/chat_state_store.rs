use std::collections::BTreeSet;

use async_trait::async_trait;
use tokio::fs;

use tt_adapter_storage_core::sqlite::rusqlite::{OptionalExtension, params};
use tt_adapter_storage_core::sqlite::{
    exec, map_sqlite_error, now_epoch_ms, query_optional, query_vec,
};
use tt_adapter_storage_core::{SqliteChatRepository, SqliteSettingsRepository};
use tt_domain::errors::DomainError;
use tt_domain::models::agent::AgentRunStatus;
use tt_domain::models::chat_state::ChatStateVersion;
use tt_domain::models::settings::revision::GlobalVariablesUpdate;
use tt_ports::repositories::chat_state_repository::{
    AtomicOutputSideEffectCommit, AtomicOutputSideEffectOutcome, ChatStateCommitOutcome,
    ChatStateRepository, OutputSideEffectRecord,
};

use super::SqliteAgentRepository;
use super::fs_tree::{copy_directory_contents, inspect_optional_dir, remove_optional_dir};
use super::validate_segment;

use tt_adapter_storage_core::repositories::chat_state::{
    PreparedVersionCommit, SELECT_CHAT_STATE_COLUMNS, commit_version_in_tx, decode_chat_state_row,
    prepare_version_for_commit,
};

fn prepare_validated_version(
    version: ChatStateVersion,
) -> Result<PreparedVersionCommit, DomainError> {
    validate_segment(&version.workspace_key, "workspace_key")?;
    validate_segment(&version.state_id, "state_id")?;
    if let Some(parent) = &version.parent_state_id {
        validate_segment(parent, "parent_state_id")?;
    }
    prepare_version_for_commit(version)
}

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

    async fn commit_state_and_globals(
        &self,
        version: Option<ChatStateVersion>,
        binding: Option<tt_ports::repositories::chat_state_repository::ChatStateBinding>,
        global_variables_update: Option<GlobalVariablesUpdate>,
    ) -> Result<ChatStateCommitOutcome, DomainError> {
        let prepared = match version {
            Some(v) => Some(prepare_validated_version(v)?),
            None => None,
        };
        let has_message_binding = binding
            .as_ref()
            .is_some_and(|b| b.message_variables.is_some());
        if prepared.is_none() && global_variables_update.is_none() && !has_message_binding {
            return Ok(ChatStateCommitOutcome::default());
        }
        self.library
            .tx_async(move |tx| {
                let ts = prepared
                    .as_ref()
                    .map(|p| p.version.created_at_ms)
                    .unwrap_or_else(now_epoch_ms);
                let (settings_revision_transition, global_variables) = match global_variables_update
                {
                    Some(update) => {
                        let written =
                            SqliteSettingsRepository::write_global_variables_in_tx(tx, update, ts)?;
                        (Some(written.transition), Some(written.merged_globals))
                    }
                    None => (None, None),
                };
                let (state, chat_revision) = match prepared {
                    Some(prepared) => {
                        let state = commit_version_in_tx(tx, prepared, false)?;
                        let chat_revision = if let Some(binding) = binding {
                            tt_adapter_storage_core::SqliteChatRepository::bind_chat_state(
                                tx, binding, &state,
                            )?
                        } else {
                            None
                        };
                        (Some(state), chat_revision)
                    }
                    None => {
                        if let Some(binding) = binding {
                            tt_adapter_storage_core::SqliteChatRepository::write_message_variables_only(
                                tx, binding,
                            )?;
                        }
                        (None, None)
                    }
                };
                Ok(ChatStateCommitOutcome {
                    state,
                    settings_revision_transition,
                    global_variables,
                    chat_revision,
                })
            })
            .await
    }

    async fn get_output_side_effect_record(
        &self,
        workspace_key: &str,
        idempotency_key: &str,
    ) -> Result<Option<OutputSideEffectRecord>, DomainError> {
        validate_segment(workspace_key, "workspace_key")?;
        let ws = workspace_key.to_owned();
        let key = idempotency_key.to_owned();
        self.library
            .read_async(move |conn| {
                let row: Option<(String, Option<String>)> = conn
                    .query_row(
                        "SELECT state_id, pending_aux_json FROM chat_output_side_effects
                         WHERE workspace_key = ?1 AND idempotency_key = ?2",
                        params![&ws, &key],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Lookup chat_output_side_effects", e))?;
                let Some((state_id, pending_aux_json)) = row else {
                    return Ok(None);
                };
                let sql = format!(
                    "SELECT {SELECT_CHAT_STATE_COLUMNS} FROM chat_state_versions
                     WHERE workspace_key = ?1 AND state_id = ?2"
                );
                let state = query_optional(
                    conn,
                    &sql,
                    params![&ws, &state_id],
                    decode_chat_state_row,
                    "Load state for chat_output_side_effect",
                )?;
                Ok(Some(OutputSideEffectRecord {
                    state,
                    pending_aux_json,
                }))
            })
            .await
    }

    async fn update_output_side_effect_pending_aux(
        &self,
        workspace_key: &str,
        idempotency_key: &str,
        pending_aux_json: Option<String>,
    ) -> Result<(), DomainError> {
        validate_segment(workspace_key, "workspace_key")?;
        let ws = workspace_key.to_owned();
        let key = idempotency_key.to_owned();
        self.library
            .tx_async(move |tx| {
                tx.execute(
                    "UPDATE chat_output_side_effects SET pending_aux_json = ?1
                     WHERE workspace_key = ?2 AND idempotency_key = ?3",
                    params![pending_aux_json, &ws, &key],
                )
                .map_err(|e| {
                    map_sqlite_error("Update chat_output_side_effects pending_aux_json", e)
                })?;
                Ok(())
            })
            .await
    }

    async fn list_pending_output_side_effect_keys(&self) -> Result<BTreeSet<String>, DomainError> {
        self.library
            .read_async(|conn| {
                let keys = query_vec(
                    conn,
                    "SELECT DISTINCT idempotency_key FROM chat_output_side_effects
                     WHERE pending_aux_json IS NOT NULL",
                    [],
                    |r| r.get::<_, String>(0),
                    [
                        "Prepare list pending output side effect keys",
                        "Query pending output side effect keys",
                        "Read pending output side effect key",
                    ],
                )?;
                Ok(keys.into_iter().collect())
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
        if commit.version.workspace_key != commit.workspace_key {
            return Err(DomainError::InvalidData(
                "commit workspace_key does not match version.workspace_key".to_string(),
            ));
        }
        let prepared = prepare_validated_version(commit.version)?;
        let workspace_key = commit.workspace_key;
        let idempotency_key = commit.idempotency_key;
        let global_variables_update = commit.global_variables_update;
        let pending_aux_json = commit.pending_aux_json;

        self.library
            .tx_async(move |tx| {
                // 1. Authoritative idempotency check inside the exclusive write transaction.
                let existing_row: Option<(String, Option<String>)> = tx
                    .query_row(
                        "SELECT state_id, pending_aux_json FROM chat_output_side_effects
                         WHERE workspace_key = ?1 AND idempotency_key = ?2",
                        params![&workspace_key, &idempotency_key],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check chat_output_side_effects", e))?;
                if let Some((existing_id, existing_pending_aux)) = existing_row {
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
                    return Ok(AtomicOutputSideEffectOutcome::AlreadyApplied {
                        existing_state,
                        pending_aux_json: existing_pending_aux,
                    });
                }

                // 2-3. Write global vars (if any) and branch state version atomically with strict INSERT.
                let (settings_revision_transition, global_variables) = match global_variables_update
                {
                    Some(update) => {
                        let written = SqliteSettingsRepository::write_global_variables_in_tx(
                            tx,
                            update,
                            prepared.version.created_at_ms,
                        )?;
                        (Some(written.transition), Some(written.merged_globals))
                    }
                    None => (None, None),
                };
                let committed = commit_version_in_tx(tx, prepared, true)?;

                let chat_revision = if let Some(binding) = commit.binding {
                    tt_adapter_storage_core::SqliteChatRepository::bind_chat_state(
                        tx, binding, &committed,
                    )?
                } else {
                    None
                };

                // 4. Register the unique `(workspace_key, idempotency_key)` guard + optional
                // recoverable auxiliary outbox payload (embedding any committed global transition
                // so retries recover the full settings revision chain without re-evaluating EJS).
                let stored_pending_aux = match pending_aux_json {
                    Some(raw) => {
                        let mut val: serde_json::Value =
                            serde_json::from_str(&raw).map_err(|e| {
                                DomainError::InvalidData(format!("Invalid pending_aux_json: {e}"))
                            })?;
                        if let Some(obj) = val.as_object_mut() {
                            if let Some(ref tr) = settings_revision_transition {
                                obj.insert(
                                    "settingsRevisionTransition".to_string(),
                                    serde_json::to_value(tr).map_err(|e| {
                                        DomainError::InvalidData(format!(
                                            "Serialize outbox settingsRevisionTransition: {e}"
                                        ))
                                    })?,
                                );
                            }
                            if let Some(ref globals) = global_variables {
                                obj.insert(
                                    "globalVariables".to_string(),
                                    serde_json::Value::Object(globals.clone()),
                                );
                            }
                            if let Some(rev) = chat_revision {
                                obj.insert(
                                    "chatRevision".to_string(),
                                    serde_json::Value::from(rev),
                                );
                            }
                        }
                        Some(val.to_string())
                    }
                    None => None,
                };
                tx.execute(
                    "INSERT INTO chat_output_side_effects (
                        workspace_key, idempotency_key, state_id, created_at_ms, pending_aux_json
                     ) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        &workspace_key,
                        &idempotency_key,
                        &committed.state_id,
                        committed.created_at_ms,
                        &stored_pending_aux,
                    ],
                )
                .map_err(|e| map_sqlite_error("Register chat_output_side_effects key", e))?;

                Ok(AtomicOutputSideEffectOutcome::Applied {
                    state: committed,
                    settings_revision_transition,
                    global_variables,
                    chat_revision,
                    pending_aux_json: stored_pending_aux,
                })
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

    async fn prune_unreachable_states_for_chat(
        &self,
        chat_ref: &tt_domain::models::agent::AgentChatRef,
        stable_chat_id: &str,
    ) -> Result<Vec<String>, DomainError> {
        let _guard = self.persist_lock.lock().await;
        let chat_ref_owned = chat_ref.clone();
        let stable_owned = stable_chat_id.to_owned();

        let tx_outcome = self
            .library
            .tx_async(move |tx| {
                let Some((workspace_key, retained_state_ids)) =
                    SqliteChatRepository::load_persisted_reachable_state_ids_in_tx(
                        tx,
                        &chat_ref_owned,
                        &stable_owned,
                    )?
                else {
                    return Ok(None);
                };
                validate_segment(&workspace_key, "workspace_key")?;
                for id in &retained_state_ids {
                    validate_segment(id, "retained_state_id")?;
                }

                // Refuse pruning while any Agent run is still non-terminal in this workspace,
                // using `AgentRunStatus::is_terminal` as the single source of truth so terminal
                // states like `partial_success` never wedge GC and unknown states fail closed.
                let mut run_status_stmt = tx
                    .prepare_cached(
                        "SELECT status FROM agent_runs
                         WHERE scope_kind = 'chat'
                           AND scope_id = ?1",
                    )
                    .map_err(|e| {
                        map_sqlite_error("Prepare active agent run check before state prune", e)
                    })?;
                let statuses = run_status_stmt
                    .query_map(params![&workspace_key], |row| row.get::<_, String>(0))
                    .map_err(|e| map_sqlite_error("Query active agent runs before state prune", e))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| map_sqlite_error("Read active agent runs before state prune", e))?;
                let active_runs = statuses
                    .iter()
                    .filter(|raw| {
                        !AgentRunStatus::parse_db_str(raw.as_str())
                            .is_some_and(AgentRunStatus::is_terminal)
                    })
                    .count();
                if active_runs > 0 {
                    return Err(DomainError::InvalidData(format!(
                        "agent.workspace_in_use: workspace `{workspace_key}` has {active_runs} active agent run(s)"
                    )));
                }

                let sql = format!(
                    "SELECT {SELECT_CHAT_STATE_COLUMNS} FROM chat_state_versions
                     WHERE workspace_key = ?1
                     ORDER BY created_at_ms ASC, state_id ASC"
                );
                let all_states = query_vec(
                    tx,
                    &sql,
                    [&workspace_key],
                    decode_chat_state_row,
                    [
                        "Prepare list chat_state_versions for atomic prune",
                        "Query list chat_state_versions for atomic prune",
                        "Decode chat_state_version row for atomic prune",
                    ],
                )?;

                let by_id: std::collections::HashMap<&str, &ChatStateVersion> = all_states
                    .iter()
                    .map(|s| (s.state_id.as_str(), s))
                    .collect();
                let mut reachable = BTreeSet::<String>::new();
                for sid in &retained_state_ids {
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

                for sid in &removed_ids {
                    exec(
                        tx,
                        "DELETE FROM chat_state_versions WHERE workspace_key = ?1 AND state_id = ?2",
                        params![&workspace_key, sid],
                        "Prune unreachable chat_state_version",
                    )?;
                    exec(
                        tx,
                        "DELETE FROM chat_output_side_effects WHERE workspace_key = ?1 AND state_id = ?2",
                        params![&workspace_key, sid],
                        "Prune unreachable chat_output_side_effects",
                    )?;
                }

                Ok(Some((workspace_key, removed_ids, retained_disk_dirs)))
            })
            .await?;

        let Some((workspace_key, mut removed_ids, retained_disk_dirs)) = tx_outcome else {
            return Ok(Vec::new());
        };

        let states_dir = self.chat_dir(&workspace_key)?.join("persistent-states");
        if inspect_optional_dir(&states_dir, "Persistent states directory").await? {
            let mut entries = fs::read_dir(&states_dir)
                .await
                .map_err(|e| DomainError::file_io("read persistent-states", &workspace_key, e))?;
            while let Some(entry) = entries
                .next_entry()
                .await
                .map_err(|e| DomainError::file_io("iterate persistent-states", &workspace_key, e))?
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
