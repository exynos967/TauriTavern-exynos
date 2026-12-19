use std::collections::BTreeSet;

use async_trait::async_trait;

use tt_adapter_storage_core::sqlite::rusqlite::params;
use tt_adapter_storage_core::sqlite::{exec, now_epoch_ms, query_vec};
use tt_domain::errors::DomainError;
use tt_ports::repositories::agent_workspace_lifecycle_repository::{
    AgentChatWorkspaceDeletion, AgentPersistentStatePrune, AgentPersistentStatePruneRequest,
    AgentWorkspaceLifecycleRepository,
};
use tt_ports::repositories::chat_state_repository::ChatStateRepository;

use super::SqliteAgentRepository;
use super::fs_tree::{copy_directory_contents, inspect_optional_dir, remove_optional_dir};
use super::validate_segment;

#[async_trait]
impl AgentWorkspaceLifecycleRepository for SqliteAgentRepository {
    async fn copy_persistent_states(
        &self,
        source_workspace_id: &str,
        target_workspace_id: &str,
    ) -> Result<(), DomainError> {
        let _guard = self.persist_lock.lock().await;
        let src_dir = self
            .chat_dir(source_workspace_id)?
            .join("persistent-states");
        let dst_dir = self
            .chat_dir(target_workspace_id)?
            .join("persistent-states");
        copy_directory_contents(&src_dir, &dst_dir).await?;

        let src_key = source_workspace_id.to_owned();
        let dst_key = target_workspace_id.to_owned();
        let now = now_epoch_ms();
        self.library
            .tx_async(move |tx| {
                exec(
                    tx,
                    "INSERT OR REPLACE INTO chat_state_versions
                        (workspace_key, state_id, parent_state_id, run_id,
                         variables_json, scene_working_set_json, persist_manifest_json,
                         content_digest, created_at_ms)
                     SELECT ?1, state_id, parent_state_id, run_id,
                            variables_json, scene_working_set_json, persist_manifest_json,
                            content_digest, ?2
                     FROM chat_state_versions
                     WHERE workspace_key = ?3",
                    params![dst_key, now, src_key],
                    "Copy chat_state_versions",
                )?;
                Ok(())
            })
            .await
    }

    async fn delete_chat_workspace(
        &self,
        workspace_id: &str,
    ) -> Result<AgentChatWorkspaceDeletion, DomainError> {
        validate_segment(workspace_id, "workspace_id")?;
        let chat_dir = self.chat_dir(workspace_id)?;

        let wid = workspace_id.to_owned();
        let (run_ids, db_removed) = self
            .library
            .tx_async(move |tx| {
                let run_ids = query_vec(
                    tx,
                    "SELECT run_id FROM agent_runs
                     WHERE scope_kind = 'chat' AND scope_id = ?1
                     ORDER BY run_id ASC",
                    [&wid],
                    |r| r.get::<_, String>(0),
                    [
                        "List chat workspace run_ids",
                        "Query chat workspace run_ids",
                        "Read chat workspace run_id",
                    ],
                )?;

                let deleted_runs = exec(
                    tx,
                    "DELETE FROM agent_runs WHERE scope_kind = 'chat' AND scope_id = ?1",
                    [&wid],
                    "Delete chat workspace agent_runs",
                )?;
                let deleted_states = exec(
                    tx,
                    "DELETE FROM chat_state_versions WHERE workspace_key = ?1",
                    [&wid],
                    "Delete chat workspace chat_state_versions",
                )?;

                Ok((run_ids, deleted_runs > 0 || deleted_states > 0))
            })
            .await?;

        let disk_removed = remove_optional_dir(&chat_dir, "Agent chat workspace").await?;

        Ok(AgentChatWorkspaceDeletion {
            workspace_id: workspace_id.to_owned(),
            removed: db_removed || disk_removed,
            run_ids,
        })
    }

    async fn prune_persistent_states(
        &self,
        workspace_id: &str,
        request: AgentPersistentStatePruneRequest,
    ) -> Result<AgentPersistentStatePrune, DomainError> {
        validate_segment(workspace_id, "workspace_id")?;
        let mut retained = BTreeSet::new();
        for state_id in &request.retained_state_ids {
            validate_segment(state_id, "persist_state_id")?;
            retained.insert(state_id.as_str());
        }
        let mut candidates = BTreeSet::new();
        for state_id in &request.candidate_state_ids {
            validate_segment(state_id, "persist_state_id")?;
            candidates.insert(state_id.as_str());
        }
        if candidates.is_empty() {
            return Ok(AgentPersistentStatePrune {
                workspace_id: workspace_id.to_owned(),
                removed_state_ids: Vec::new(),
            });
        }

        // Compute physical disk directories still referenced by any retained chat state version.
        let retained_disk_dirs: BTreeSet<String> = self
            .list_states(workspace_id)
            .await?
            .into_iter()
            .filter(|s| retained.contains(s.state_id.as_str()))
            .filter_map(|s| s.persist_disk_state_id())
            .collect();

        let states_dir = self.chat_dir(workspace_id)?.join("persistent-states");
        let states_dir_exists =
            inspect_optional_dir(&states_dir, "Persistent states directory").await?;

        let mut removed_state_ids = Vec::new();
        for state_id in candidates {
            if retained.contains(state_id) {
                continue;
            }
            let removed_any = if states_dir_exists && !retained_disk_dirs.contains(state_id) {
                let state_dir = self.persistent_state_dir(workspace_id, state_id)?;
                remove_optional_dir(&state_dir, "Persistent state").await?
            } else {
                false
            };

            let wid = workspace_id.to_owned();
            let sid = state_id.to_owned();
            let db_deleted: usize = self
                .library
                .write_async(move |conn| {
                    exec(
                        conn,
                        "DELETE FROM chat_state_versions
                         WHERE workspace_key = ?1 AND state_id = ?2",
                        params![wid, sid],
                        "Delete pruned chat_state_version",
                    )
                })
                .await?;
            if removed_any || db_deleted > 0 {
                removed_state_ids.push(state_id.to_owned());
            }
        }

        Ok(AgentPersistentStatePrune {
            workspace_id: workspace_id.to_owned(),
            removed_state_ids,
        })
    }
}
