use crate::workspace_fs::WorkspaceFs;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;

use tt_domain::errors::DomainError;
use tt_domain::models::agent::profile::ResolvedAgentProfile;
use tt_domain::models::agent::{
    AgentInvocation, AgentRun, AgentTaskRecord, WorkspaceManifest, WorkspacePersistentChangeSet,
};

#[async_trait]
pub trait WorkspaceRepository: Send + Sync {
    /// Check the inherited version before creating a run or its workspace.
    async fn validate_persistent_state(
        &self,
        workspace_id: &str,
        state_id: &str,
    ) -> Result<(), DomainError>;

    async fn initialize_run(
        &self,
        run: &AgentRun,
        manifest: &WorkspaceManifest,
        prompt_snapshot: &Value,
        resolved_profile: &ResolvedAgentProfile,
    ) -> Result<(), DomainError>;

    async fn read_manifest(&self, run_id: &str) -> Result<WorkspaceManifest, DomainError>;

    async fn open_filesystem(&self, run_id: &str) -> Result<Arc<dyn WorkspaceFs>, DomainError>;

    async fn open_session_filesystem(
        &self,
        session_id: &str,
    ) -> Result<Arc<dyn WorkspaceFs>, DomainError>;

    async fn commit_persistent_changes(
        &self,
        run_id: &str,
        previous_state_id: Option<&str>,
    ) -> Result<WorkspacePersistentChangeSet, DomainError>;

    async fn save_invocation(&self, invocation: &AgentInvocation) -> Result<(), DomainError>;

    /// Load an invocation that must already exist.
    async fn load_invocation(
        &self,
        run_id: &str,
        invocation_id: &str,
    ) -> Result<AgentInvocation, DomainError>;

    /// Load an invocation when absence is an expected control-flow branch.
    async fn try_load_invocation(
        &self,
        run_id: &str,
        invocation_id: &str,
    ) -> Result<Option<AgentInvocation>, DomainError>;

    async fn list_invocations(&self, run_id: &str) -> Result<Vec<AgentInvocation>, DomainError>;

    async fn save_task(&self, task: &AgentTaskRecord) -> Result<(), DomainError>;

    async fn load_task(&self, run_id: &str, task_id: &str) -> Result<AgentTaskRecord, DomainError>;

    async fn list_tasks(&self, run_id: &str) -> Result<Vec<AgentTaskRecord>, DomainError>;
}
