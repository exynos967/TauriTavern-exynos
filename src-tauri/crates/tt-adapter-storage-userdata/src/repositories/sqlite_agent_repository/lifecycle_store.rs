use std::collections::BTreeSet;

use async_trait::async_trait;
use tokio::fs;

use tt_adapter_storage_core::sqlite::rusqlite::params;
use tt_adapter_storage_core::sqlite::{map_sqlite_error, now_epoch_ms};
use tt_domain::errors::DomainError;
use tt_ports::repositories::agent_workspace_lifecycle_repository::{
    AgentChatWorkspaceDeletion, AgentPersistentStatePrune, AgentPersistentStatePruneRequest,
    AgentWorkspaceLifecycleRepository,
};

use super::SqliteAgentRepository;
use super::fs_tree::copy_directory_contents;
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
                tx.execute(
                    "INSERT OR REPLACE INTO agent_persistent_state_manifests
                        (workspace_key, state_id, raw_json, updated_at_ms)
                     SELECT ?1, state_id, raw_json, ?2
                     FROM agent_persistent_state_manifests
                     WHERE workspace_key = ?3",
                    params![dst_key, now, src_key],
                )
                .map_err(|e| map_sqlite_error("Copy agent_persistent_state_manifests", e))?;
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
                let mut stmt = tx
                    .prepare(
                        "SELECT run_id FROM agent_runs
                         WHERE scope_kind = 'chat' AND scope_id = ?1
                         ORDER BY run_id ASC",
                    )
                    .map_err(|e| map_sqlite_error("List chat workspace run_ids", e))?;
                let run_ids = stmt
                    .query_map([&wid], |r| r.get::<_, String>(0))
                    .map_err(|e| map_sqlite_error("Query chat workspace run_ids", e))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| map_sqlite_error("Read chat workspace run_id", e))?;
                drop(stmt);

                let deleted_runs = tx
                    .execute(
                        "DELETE FROM agent_runs WHERE scope_kind = 'chat' AND scope_id = ?1",
                        [&wid],
                    )
                    .map_err(|e| map_sqlite_error("Delete chat workspace agent_runs", e))?;
                let deleted_manifests = tx
                    .execute(
                        "DELETE FROM agent_persistent_state_manifests WHERE workspace_key = ?1",
                        [&wid],
                    )
                    .map_err(|e| {
                        map_sqlite_error("Delete chat workspace persistent manifests", e)
                    })?;

                Ok((run_ids, deleted_runs > 0 || deleted_manifests > 0))
            })
            .await?;

        let disk_removed = match fs::symlink_metadata(&chat_dir).await {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(DomainError::InvalidData(format!(
                    "Agent chat workspace is not a directory: {}",
                    chat_dir.display()
                )));
            }
            Ok(_) => {
                fs::remove_dir_all(&chat_dir).await.map_err(|error| {
                    DomainError::InternalError(format!(
                        "Failed to delete agent chat workspace {}: {}",
                        chat_dir.display(),
                        error
                    ))
                })?;
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => {
                return Err(DomainError::InternalError(format!(
                    "Failed to inspect agent chat workspace {}: {}",
                    chat_dir.display(),
                    error
                )));
            }
        };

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

        let states_dir = self.chat_dir(workspace_id)?.join("persistent-states");
        let states_dir_exists = match fs::symlink_metadata(&states_dir).await {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(DomainError::InvalidData(format!(
                    "Persistent states path is not a directory: {}",
                    states_dir.display()
                )));
            }
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => {
                return Err(DomainError::InternalError(format!(
                    "Failed to inspect persistent states directory {}: {}",
                    states_dir.display(),
                    error
                )));
            }
        };

        let mut removed_state_ids = Vec::new();
        for state_id in candidates {
            if retained.contains(state_id) {
                continue;
            }
            let mut removed_any = false;
            if states_dir_exists {
                let state_dir = self.persistent_state_dir(workspace_id, state_id)?;
                match fs::symlink_metadata(&state_dir).await {
                    Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                        return Err(DomainError::InvalidData(format!(
                            "Persistent state path is not a directory: {}",
                            state_dir.display()
                        )));
                    }
                    Ok(_) => {
                        fs::remove_dir_all(&state_dir).await.map_err(|error| {
                            DomainError::InternalError(format!(
                                "Failed to delete persistent state {}: {}",
                                state_dir.display(),
                                error
                            ))
                        })?;
                        removed_any = true;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(DomainError::InternalError(format!(
                            "Failed to inspect persistent state {}: {}",
                            state_dir.display(),
                            error
                        )));
                    }
                }
            }

            let wid = workspace_id.to_owned();
            let sid = state_id.to_owned();
            let db_deleted: usize = self
                .library
                .write_async(move |conn| {
                    conn.execute(
                        "DELETE FROM agent_persistent_state_manifests
                         WHERE workspace_key = ?1 AND state_id = ?2",
                        params![wid, sid],
                    )
                    .map_err(|e| map_sqlite_error("Delete pruned persistent state manifest", e))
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
