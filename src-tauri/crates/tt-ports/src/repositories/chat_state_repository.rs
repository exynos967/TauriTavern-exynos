use std::collections::BTreeSet;

use async_trait::async_trait;
use tt_domain::errors::DomainError;
use tt_domain::models::chat_state::ChatStateVersion;

/// Unified branch/swipe-aware state version store (`chat_state_versions` + `persistent-states/`).
#[async_trait]
pub trait ChatStateRepository: Send + Sync {
    async fn get_state(
        &self,
        workspace_key: &str,
        state_id: &str,
    ) -> Result<Option<ChatStateVersion>, DomainError>;

    async fn list_states(&self, workspace_key: &str) -> Result<Vec<ChatStateVersion>, DomainError>;

    /// Commits a state version. When `version.parent_state_id` exists and has an identical
    /// `content_digest`, implementations idempotently return the parent version without
    /// writing a duplicate row.
    async fn commit_state(
        &self,
        version: ChatStateVersion,
    ) -> Result<ChatStateVersion, DomainError>;

    /// Copies reachable state versions (and any referenced `persistent-states/<id>/` directories)
    /// from `source_workspace_key` into `target_workspace_key` when forking a chat branch.
    async fn copy_states(
        &self,
        source_workspace_key: &str,
        target_workspace_key: &str,
        only_state_ids: Option<&BTreeSet<String>>,
    ) -> Result<usize, DomainError>;

    /// Deletes every state version in `workspace_key` not present in `retained_state_ids`
    /// along with any unreferenced on-disk `persistent-states/<id>/` directories.
    async fn prune_unreachable_states(
        &self,
        workspace_key: &str,
        retained_state_ids: &BTreeSet<String>,
    ) -> Result<Vec<String>, DomainError>;

    async fn delete_workspace_states(&self, workspace_key: &str) -> Result<usize, DomainError>;
}
