use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tokio::fs;

use tt_adapter_storage_core::sqlite::map_sqlite_error;
use tt_adapter_storage_core::sqlite::rusqlite::{OptionalExtension, params};
use tt_domain::errors::DomainError;
use tt_domain::models::agent::profile::ResolvedAgentProfile;
use tt_domain::models::agent::{
    AgentInvocation, AgentRun, AgentTaskRecord, WorkspaceManifest, WorkspacePath,
    WorkspacePersistentChangeSet,
};
use tt_ports::repositories::workspace_repository::WorkspaceRepository;
use tt_ports::workspace_fs::WorkspaceFs;

use super::{SqliteAgentRepository, validate_segment, validate_workspace_root_path};

#[async_trait]
impl WorkspaceRepository for SqliteAgentRepository {
    async fn validate_persistent_state(
        &self,
        workspace_id: &str,
        state_id: &str,
    ) -> Result<(), DomainError> {
        let state_dir = self.persistent_state_dir(workspace_id, state_id)?;
        self.read_persistent_state_manifest(workspace_id, &state_dir, state_id)
            .await?;
        Ok(())
    }

    async fn initialize_run(
        &self,
        run: &AgentRun,
        manifest: &WorkspaceManifest,
        prompt_snapshot: &Value,
        resolved_profile: &ResolvedAgentProfile,
    ) -> Result<(), DomainError> {
        let run_dir = self.run_dir(run)?;
        let files = self.open_run_files(&run.id).await?;
        let input_dir = run_dir.join("input");
        fs::create_dir_all(&input_dir).await.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to create agent run input directory {}: {}",
                input_dir.display(),
                error
            ))
        })?;

        for root in &manifest.roots {
            let root_path = validate_workspace_root_path(&root.path)?;
            let target = files.resolve(&WorkspacePath::parse(&root_path)?).await?;
            fs::create_dir_all(&target).await.map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to create agent workspace root {}: {}",
                    target.display(),
                    error
                ))
            })?;
        }

        let persistent_snapshot = if run.target.session_id().is_none() {
            Some(
                self.initialize_projected_roots(run, manifest, &run_dir)
                    .await?,
            )
        } else {
            None
        };

        // `input/prompt_snapshot.json` and `input/resolved_profile.json` are part of the
        // run's physical `WorkspaceFs` contract (read by resume, delegation, and tools).
        tt_adapter_storage_core::file_system::persist_json_file(
            &input_dir.join("prompt_snapshot.json"),
            prompt_snapshot,
        )
        .await?;
        tt_adapter_storage_core::file_system::persist_json_file(
            &input_dir.join("resolved_profile.json"),
            resolved_profile,
        )
        .await?;

        let manifest_json = serde_json::to_string(manifest).map_err(|e| {
            DomainError::InvalidData(format!("Failed to serialize workspace manifest: {e}"))
        })?;
        let persist_json = persistent_snapshot
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| {
                DomainError::InvalidData(format!("Failed to serialize persist snapshot: {e}"))
            })?;
        let rid = run.id.clone();

        self.library
            .write_async(move |conn| {
                let updated = conn
                    .execute(
                        "UPDATE agent_runs
                         SET manifest_json = ?1,
                             input_persist_json = ?2
                         WHERE run_id = ?3",
                        params![manifest_json, persist_json, rid],
                    )
                    .map_err(|e| map_sqlite_error("Initialize agent_run metadata", e))?;
                if updated == 0 {
                    return Err(DomainError::NotFound(format!(
                        "Agent run not found: {rid}"
                    )));
                }
                Ok(())
            })
            .await
    }

    async fn read_manifest(&self, run_id: &str) -> Result<WorkspaceManifest, DomainError> {
        validate_segment(run_id, "run_id")?;
        let rid = run_id.to_owned();
        self.library
            .read_async(move |conn| {
                let raw: Option<Option<String>> = conn
                    .query_row(
                        "SELECT manifest_json FROM agent_runs WHERE run_id = ?1",
                        [&rid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Load agent_run manifest", e))?;
                let Some(Some(raw)) = raw else {
                    return Err(DomainError::NotFound(format!(
                        "Workspace manifest not found for run {rid}"
                    )));
                };
                serde_json::from_str(&raw).map_err(|error| {
                    DomainError::InvalidData(format!(
                        "Invalid workspace manifest for run {rid}: {error}"
                    ))
                })
            })
            .await
    }

    async fn open_filesystem(&self, run_id: &str) -> Result<Arc<dyn WorkspaceFs>, DomainError> {
        Ok(Arc::new(self.open_run_files(run_id).await?))
    }

    async fn commit_persistent_changes(
        &self,
        run_id: &str,
        previous_state_id: Option<&str>,
    ) -> Result<WorkspacePersistentChangeSet, DomainError> {
        let _guard = self.persist_lock.lock().await;
        let lock = self.workspace_lock(run_id).await;
        let _files = lock.read().await;
        self.publish_persistent_state(run_id, previous_state_id)
            .await
    }

    async fn save_invocation(&self, invocation: &AgentInvocation) -> Result<(), DomainError> {
        validate_segment(&invocation.run_id, "run_id")?;
        validate_segment(&invocation.id, "invocation_id")?;
        let rid = invocation.run_id.clone();
        let inv_id = invocation.id.clone();
        let raw_json = serde_json::to_string(invocation).map_err(|e| {
            DomainError::InvalidData(format!("Failed to serialize agent invocation: {e}"))
        })?;
        self.library
            .write_async(move |conn| {
                let exists: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM agent_runs WHERE run_id = ?1",
                        [&rid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check agent_run exists", e))?;
                if exists.is_none() {
                    return Err(DomainError::NotFound(format!(
                        "Agent run not found: {rid}"
                    )));
                }
                conn.execute(
                    "INSERT OR REPLACE INTO agent_run_invocations (run_id, invocation_id, raw_json)
                     VALUES (?1, ?2, ?3)",
                    params![rid, inv_id, raw_json],
                )
                .map_err(|e| map_sqlite_error("Save agent_run_invocation", e))?;
                Ok(())
            })
            .await
    }

    async fn load_invocation(
        &self,
        run_id: &str,
        invocation_id: &str,
    ) -> Result<AgentInvocation, DomainError> {
        self.try_load_invocation(run_id, invocation_id)
            .await?
            .ok_or_else(|| {
                DomainError::NotFound(format!(
                    "Agent invocation not found: {run_id}/{invocation_id}"
                ))
            })
    }

    async fn try_load_invocation(
        &self,
        run_id: &str,
        invocation_id: &str,
    ) -> Result<Option<AgentInvocation>, DomainError> {
        validate_segment(run_id, "run_id")?;
        validate_segment(invocation_id, "invocation_id")?;
        let rid = run_id.to_owned();
        let inv_id = invocation_id.to_owned();
        self.library
            .read_async(move |conn| {
                let exists: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM agent_runs WHERE run_id = ?1",
                        [&rid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check agent_run exists", e))?;
                if exists.is_none() {
                    return Err(DomainError::NotFound(format!(
                        "Agent run not found: {rid}"
                    )));
                }
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT raw_json FROM agent_run_invocations
                         WHERE run_id = ?1 AND invocation_id = ?2",
                        params![rid, inv_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Load agent_run_invocation", e))?;
                raw.map(|json| {
                    serde_json::from_str(&json).map_err(|error| {
                        DomainError::InvalidData(format!(
                            "Invalid agent invocation {rid}/{inv_id}: {error}"
                        ))
                    })
                })
                .transpose()
            })
            .await
    }

    async fn list_invocations(&self, run_id: &str) -> Result<Vec<AgentInvocation>, DomainError> {
        validate_segment(run_id, "run_id")?;
        let rid = run_id.to_owned();
        self.library
            .read_async(move |conn| {
                let exists: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM agent_runs WHERE run_id = ?1",
                        [&rid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check agent_run exists", e))?;
                if exists.is_none() {
                    return Err(DomainError::NotFound(format!(
                        "Agent run not found: {rid}"
                    )));
                }
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT raw_json FROM agent_run_invocations WHERE run_id = ?1",
                    )
                    .map_err(|e| map_sqlite_error("Prepare list agent_run_invocations", e))?;
                let rows = stmt
                    .query_map([&rid], |r| r.get::<_, String>(0))
                    .map_err(|e| map_sqlite_error("Query list agent_run_invocations", e))?;
                let mut invocations = Vec::new();
                for row in rows {
                    let raw = row.map_err(|e| map_sqlite_error("Read invocation row", e))?;
                    let inv: AgentInvocation = serde_json::from_str(&raw).map_err(|error| {
                        DomainError::InvalidData(format!(
                            "Invalid agent invocation in {rid}: {error}"
                        ))
                    })?;
                    invocations.push(inv);
                }
                invocations.sort_by(|left, right| {
                    left.created_at
                        .cmp(&right.created_at)
                        .then_with(|| left.id.cmp(&right.id))
                });
                Ok(invocations)
            })
            .await
    }

    async fn save_task(&self, task: &AgentTaskRecord) -> Result<(), DomainError> {
        validate_segment(&task.run_id, "run_id")?;
        validate_segment(&task.id, "task_id")?;
        let rid = task.run_id.clone();
        let tid = task.id.clone();
        let raw_json = serde_json::to_string(task).map_err(|e| {
            DomainError::InvalidData(format!("Failed to serialize agent task: {e}"))
        })?;
        self.library
            .write_async(move |conn| {
                let exists: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM agent_runs WHERE run_id = ?1",
                        [&rid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check agent_run exists", e))?;
                if exists.is_none() {
                    return Err(DomainError::NotFound(format!(
                        "Agent run not found: {rid}"
                    )));
                }
                conn.execute(
                    "INSERT OR REPLACE INTO agent_run_tasks (run_id, task_id, raw_json)
                     VALUES (?1, ?2, ?3)",
                    params![rid, tid, raw_json],
                )
                .map_err(|e| map_sqlite_error("Save agent_run_task", e))?;
                Ok(())
            })
            .await
    }

    async fn load_task(&self, run_id: &str, task_id: &str) -> Result<AgentTaskRecord, DomainError> {
        validate_segment(run_id, "run_id")?;
        validate_segment(task_id, "task_id")?;
        let rid = run_id.to_owned();
        let tid = task_id.to_owned();
        self.library
            .read_async(move |conn| {
                let exists: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM agent_runs WHERE run_id = ?1",
                        [&rid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check agent_run exists", e))?;
                if exists.is_none() {
                    return Err(DomainError::NotFound(format!(
                        "Agent run not found: {rid}"
                    )));
                }
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT raw_json FROM agent_run_tasks
                         WHERE run_id = ?1 AND task_id = ?2",
                        params![rid, tid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Load agent_run_task", e))?;
                let Some(raw) = raw else {
                    return Err(DomainError::NotFound(format!(
                        "Agent task not found: {rid}/{tid}"
                    )));
                };
                serde_json::from_str(&raw).map_err(|error| {
                    DomainError::InvalidData(format!("Invalid agent task {rid}/{tid}: {error}"))
                })
            })
            .await
    }

    async fn list_tasks(&self, run_id: &str) -> Result<Vec<AgentTaskRecord>, DomainError> {
        validate_segment(run_id, "run_id")?;
        let rid = run_id.to_owned();
        self.library
            .read_async(move |conn| {
                let exists: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM agent_runs WHERE run_id = ?1",
                        [&rid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check agent_run exists", e))?;
                if exists.is_none() {
                    return Err(DomainError::NotFound(format!(
                        "Agent run not found: {rid}"
                    )));
                }
                let mut stmt = conn
                    .prepare_cached("SELECT raw_json FROM agent_run_tasks WHERE run_id = ?1")
                    .map_err(|e| map_sqlite_error("Prepare list agent_run_tasks", e))?;
                let rows = stmt
                    .query_map([&rid], |r| r.get::<_, String>(0))
                    .map_err(|e| map_sqlite_error("Query list agent_run_tasks", e))?;
                let mut tasks = Vec::new();
                for row in rows {
                    let raw = row.map_err(|e| map_sqlite_error("Read task row", e))?;
                    let task: AgentTaskRecord = serde_json::from_str(&raw).map_err(|error| {
                        DomainError::InvalidData(format!("Invalid agent task in {rid}: {error}"))
                    })?;
                    tasks.push(task);
                }
                tasks.sort_by(|left, right| {
                    left.created_at
                        .cmp(&right.created_at)
                        .then_with(|| left.id.cmp(&right.id))
                });
                Ok(tasks)
            })
            .await
    }
}
