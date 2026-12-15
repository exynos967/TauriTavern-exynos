use async_trait::async_trait;
use serde_json::Value;
use tokio::fs;
use tt_ports::workspace_fs::WorkspaceFs;

use super::FileAgentRepository;
use super::paths::{validate_segment, validate_workspace_root_path};
use tt_domain::errors::DomainError;
use tt_domain::models::agent::profile::ResolvedAgentProfile;
use tt_domain::models::agent::{
    AgentInvocation, AgentRun, AgentTaskRecord, WorkspaceManifest, WorkspacePersistentChangeSet,
};
use tt_ports::repositories::workspace_repository::WorkspaceRepository;

#[async_trait]
impl WorkspaceRepository for FileAgentRepository {
    async fn validate_persistent_state(
        &self,
        workspace_id: &str,
        state_id: &str,
    ) -> Result<(), DomainError> {
        let state_dir = self.persistent_state_dir(workspace_id, state_id)?;
        self.read_persistent_state_manifest(&state_dir, state_id)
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
        fs::create_dir_all(run_dir.join("input"))
            .await
            .map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to create agent run input directory {}: {}",
                    run_dir.join("input").display(),
                    error
                ))
            })?;

        for root in &manifest.roots {
            let root_path = validate_workspace_root_path(&root.path)?;
            let target = files
                .resolve(&tt_domain::models::agent::WorkspacePath::parse(&root_path)?)
                .await?;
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
        self.records
            .write(&run_dir.join("manifest.json"), manifest)
            .await?;
        self.records
            .write(
                &run_dir.join("input").join("prompt_snapshot.json"),
                prompt_snapshot,
            )
            .await?;
        self.records
            .write(
                &run_dir.join("input").join("resolved_profile.json"),
                resolved_profile,
            )
            .await?;
        if let Some(persistent_snapshot) = persistent_snapshot {
            self.records
                .write(
                    &run_dir.join("input").join("persist_snapshot.json"),
                    &persistent_snapshot,
                )
                .await?;
        }
        Ok(())
    }

    async fn read_manifest(&self, run_id: &str) -> Result<WorkspaceManifest, DomainError> {
        self.records
            .read(&self.load_run_dir(run_id).await?.join("manifest.json"))
            .await
    }

    async fn open_filesystem(
        &self,
        run_id: &str,
    ) -> Result<std::sync::Arc<dyn WorkspaceFs>, DomainError> {
        Ok(std::sync::Arc::new(self.open_run_files(run_id).await?))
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
        let directory = self
            .load_run_dir(&invocation.run_id)
            .await?
            .join("invocations");
        fs::create_dir_all(&directory).await.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to create agent invocation directory {}: {}",
                directory.display(),
                error
            ))
        })?;
        self.records
            .write(
                &directory.join(format!("{}.json", invocation.id)),
                invocation,
            )
            .await
    }

    async fn load_invocation(
        &self,
        run_id: &str,
        invocation_id: &str,
    ) -> Result<AgentInvocation, DomainError> {
        validate_segment(run_id, "run_id")?;
        validate_segment(invocation_id, "invocation_id")?;
        let path = self
            .load_run_dir(run_id)
            .await?
            .join("invocations")
            .join(format!("{invocation_id}.json"));
        self.records.read(&path).await
    }

    async fn try_load_invocation(
        &self,
        run_id: &str,
        invocation_id: &str,
    ) -> Result<Option<AgentInvocation>, DomainError> {
        validate_segment(run_id, "run_id")?;
        validate_segment(invocation_id, "invocation_id")?;
        let path = self
            .load_run_dir(run_id)
            .await?
            .join("invocations")
            .join(format!("{invocation_id}.json"));
        self.records.try_read(&path).await
    }

    async fn list_invocations(&self, run_id: &str) -> Result<Vec<AgentInvocation>, DomainError> {
        validate_segment(run_id, "run_id")?;
        let directory = self.load_run_dir(run_id).await?.join("invocations");
        let mut invocations: Vec<AgentInvocation> = self
            .records
            .read_all(&directory)
            .await?
            .into_iter()
            .map(|(_, invocation)| invocation)
            .collect();
        invocations.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(invocations)
    }

    async fn save_task(&self, task: &AgentTaskRecord) -> Result<(), DomainError> {
        validate_segment(&task.run_id, "run_id")?;
        validate_segment(&task.id, "task_id")?;
        let directory = self.load_run_dir(&task.run_id).await?.join("tasks");
        fs::create_dir_all(&directory).await.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to create agent task directory {}: {}",
                directory.display(),
                error
            ))
        })?;
        self.records
            .write(&directory.join(format!("{}.json", task.id)), task)
            .await
    }

    async fn load_task(&self, run_id: &str, task_id: &str) -> Result<AgentTaskRecord, DomainError> {
        validate_segment(run_id, "run_id")?;
        validate_segment(task_id, "task_id")?;
        let path = self
            .load_run_dir(run_id)
            .await?
            .join("tasks")
            .join(format!("{task_id}.json"));
        self.records.read(&path).await
    }

    async fn list_tasks(&self, run_id: &str) -> Result<Vec<AgentTaskRecord>, DomainError> {
        validate_segment(run_id, "run_id")?;
        let directory = self.load_run_dir(run_id).await?.join("tasks");
        let mut tasks: Vec<AgentTaskRecord> = self
            .records
            .read_all(&directory)
            .await?
            .into_iter()
            .map(|(_, task)| task)
            .collect();
        tasks.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(tasks)
    }
}
