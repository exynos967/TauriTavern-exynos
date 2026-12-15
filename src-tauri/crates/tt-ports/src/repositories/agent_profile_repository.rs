use async_trait::async_trait;
pub use tt_contracts::agent_profile_storage::{
    AgentProfileStorageIssue, AgentProfileStorageIssueKind, AgentProfileStorageRepairAction,
    AgentProfileStorageScan,
};

use tt_domain::errors::DomainError;
use tt_domain::models::agent::profile::{AgentProfileDefinition, AgentProfileId};

#[async_trait]
pub trait AgentProfileRepository: Send + Sync {
    async fn load_profile(
        &self,
        id: &AgentProfileId,
    ) -> Result<Option<AgentProfileDefinition>, DomainError>;

    async fn save_profile(&self, profile: &AgentProfileDefinition) -> Result<(), DomainError>;

    async fn delete_profile(&self, id: &AgentProfileId) -> Result<(), DomainError>;

    async fn scan_profiles(&self) -> Result<AgentProfileStorageScan, DomainError>;

    async fn normalize_profile_file_identity(&self, id: &AgentProfileId)
    -> Result<(), DomainError>;
}
