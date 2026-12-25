use std::cmp::Ordering;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::fs;

use tt_adapter_storage_core::sqlite::rusqlite::params;
use tt_adapter_storage_core::sqlite::{exec, exec_or_not_found, query_optional, query_vec};
use tt_domain::errors::DomainError;
use tt_domain::models::agent::profile::ResolvedAgentProfile;
use tt_domain::models::agent::{
    AgentInvocation, AgentRun, AgentTaskRecord, WorkspaceManifest, WorkspacePath,
    WorkspacePersistentChangeSet,
};
use tt_ports::repositories::workspace_repository::WorkspaceRepository;
use tt_ports::workspace_fs::WorkspaceFs;

use super::{
    SqliteAgentRepository, ensure_run_exists, read_run_json_column, validate_segment,
    validate_workspace_root_path,
};

struct RunChildTable {
    table: &'static str,
    id_col: &'static str,
    label: &'static str,
}

const INVOCATION_TABLE: RunChildTable = RunChildTable {
    table: "agent_run_invocations",
    id_col: "invocation_id",
    label: "agent invocation",
};

const TASK_TABLE: RunChildTable = RunChildTable {
    table: "agent_run_tasks",
    id_col: "task_id",
    label: "agent task",
};

impl SqliteAgentRepository {
    async fn save_run_child<T: Serialize>(
        &self,
        spec: &'static RunChildTable,
        run_id: &str,
        child_id: &str,
        value: &T,
    ) -> Result<(), DomainError> {
        validate_segment(run_id, "run_id")?;
        validate_segment(child_id, spec.id_col)?;
        let rid = run_id.to_owned();
        let cid = child_id.to_owned();
        let raw_json = serde_json::to_string(value).map_err(|e| {
            DomainError::InvalidData(format!("Failed to serialize {}: {e}", spec.label))
        })?;
        self.library
            .write_async(move |conn| {
                ensure_run_exists(conn, &rid)?;
                let sql = format!(
                    "INSERT OR REPLACE INTO {} (run_id, {}, raw_json) VALUES (?1, ?2, ?3)",
                    spec.table, spec.id_col
                );
                exec(
                    conn,
                    &sql,
                    params![rid, cid, raw_json],
                    &format!("Save {}", spec.table),
                )?;
                Ok(())
            })
            .await
    }

    async fn try_load_run_child<T: DeserializeOwned + Send + 'static>(
        &self,
        spec: &'static RunChildTable,
        run_id: &str,
        child_id: &str,
    ) -> Result<Option<T>, DomainError> {
        validate_segment(run_id, "run_id")?;
        validate_segment(child_id, spec.id_col)?;
        let rid = run_id.to_owned();
        let cid = child_id.to_owned();
        self.library
            .read_async(move |conn| {
                ensure_run_exists(conn, &rid)?;
                let sql = format!(
                    "SELECT raw_json FROM {} WHERE run_id = ?1 AND {} = ?2",
                    spec.table, spec.id_col
                );
                let raw: Option<String> = query_optional(
                    conn,
                    &sql,
                    params![&rid, &cid],
                    |r| r.get(0),
                    &format!("Load {}", spec.table),
                )?;
                raw.map(|json| {
                    serde_json::from_str(&json).map_err(|error| {
                        DomainError::InvalidData(format!(
                            "Invalid {} {rid}/{cid}: {error}",
                            spec.label
                        ))
                    })
                })
                .transpose()
            })
            .await
    }

    async fn list_run_children<T: DeserializeOwned + Send + 'static>(
        &self,
        spec: &'static RunChildTable,
        run_id: &str,
        cmp: fn(&T, &T) -> Ordering,
    ) -> Result<Vec<T>, DomainError> {
        validate_segment(run_id, "run_id")?;
        let rid = run_id.to_owned();
        self.library
            .read_async(move |conn| {
                ensure_run_exists(conn, &rid)?;
                let sql = format!("SELECT raw_json FROM {} WHERE run_id = ?1", spec.table);
                let prepare_ctx = format!("Prepare list {}", spec.table);
                let query_ctx = format!("Query list {}", spec.table);
                let read_ctx = format!("Read {} row", spec.label);
                let rows = query_vec(
                    conn,
                    &sql,
                    [&rid],
                    |r| r.get::<_, String>(0),
                    [&prepare_ctx, &query_ctx, &read_ctx],
                )?;
                let mut items = rows
                    .into_iter()
                    .map(|raw| {
                        serde_json::from_str(&raw).map_err(|error| {
                            DomainError::InvalidData(format!(
                                "Invalid {} in {rid}: {error}",
                                spec.label
                            ))
                        })
                    })
                    .collect::<Result<Vec<T>, DomainError>>()?;
                items.sort_by(cmp);
                Ok(items)
            })
            .await
    }
}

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
                exec_or_not_found(
                    conn,
                    "UPDATE agent_runs
                     SET manifest_json = ?1,
                         input_persist_json = ?2
                     WHERE run_id = ?3",
                    params![manifest_json, persist_json, &rid],
                    "Initialize agent_run metadata",
                    || format!("Agent run not found: {rid}"),
                )
            })
            .await
    }

    async fn read_manifest(&self, run_id: &str) -> Result<WorkspaceManifest, DomainError> {
        validate_segment(run_id, "run_id")?;
        let rid = run_id.to_owned();
        self.library
            .read_async(move |conn| {
                read_run_json_column(conn, "manifest_json", &rid, "workspace manifest")?.ok_or_else(
                    || DomainError::NotFound(format!("Workspace manifest not found for run {rid}")),
                )
            })
            .await
    }

    async fn open_filesystem(&self, run_id: &str) -> Result<Arc<dyn WorkspaceFs>, DomainError> {
        Ok(Arc::new(self.open_run_files(run_id).await?))
    }

    async fn open_session_filesystem(
        &self,
        session_id: &str,
    ) -> Result<Arc<dyn WorkspaceFs>, DomainError> {
        Ok(Arc::new(self.open_session_files(session_id).await?))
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
        self.save_run_child(
            &INVOCATION_TABLE,
            &invocation.run_id,
            &invocation.id,
            invocation,
        )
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
        self.try_load_run_child(&INVOCATION_TABLE, run_id, invocation_id)
            .await
    }

    async fn list_invocations(&self, run_id: &str) -> Result<Vec<AgentInvocation>, DomainError> {
        self.list_run_children(
            &INVOCATION_TABLE,
            run_id,
            |left: &AgentInvocation, right: &AgentInvocation| {
                left.created_at
                    .cmp(&right.created_at)
                    .then_with(|| left.id.cmp(&right.id))
            },
        )
        .await
    }

    async fn save_task(&self, task: &AgentTaskRecord) -> Result<(), DomainError> {
        self.save_run_child(&TASK_TABLE, &task.run_id, &task.id, task)
            .await
    }

    async fn load_task(&self, run_id: &str, task_id: &str) -> Result<AgentTaskRecord, DomainError> {
        self.try_load_run_child(&TASK_TABLE, run_id, task_id)
            .await?
            .ok_or_else(|| {
                DomainError::NotFound(format!("Agent task not found: {run_id}/{task_id}"))
            })
    }

    async fn list_tasks(&self, run_id: &str) -> Result<Vec<AgentTaskRecord>, DomainError> {
        self.list_run_children(
            &TASK_TABLE,
            run_id,
            |left: &AgentTaskRecord, right: &AgentTaskRecord| {
                left.created_at
                    .cmp(&right.created_at)
                    .then_with(|| left.id.cmp(&right.id))
            },
        )
        .await
    }
}
