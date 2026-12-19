use std::collections::BTreeSet;

use async_trait::async_trait;
use tt_domain::errors::DomainError;
use tt_domain::models::chat_state::ChatStateVersion;

#[derive(Debug, Clone)]
pub struct ChatStateBinding {
    pub chat_ref: tt_domain::models::agent::AgentChatRef,
    pub message_index: usize,
    pub swipe_id: usize,
    pub message_variables: Option<serde_json::Map<String, serde_json::Value>>,
}

/// Atomic commit request for AI output template/macro side effects.
///
/// Registers the unique `(workspace_key, idempotency_key)` guard, commits the
/// branch `ChatStateVersion`, and optionally updates user settings global
/// variables inside a single SQLite write transaction. Any failure rolls back
/// all three writes together.
#[derive(Debug, Clone)]
pub struct AtomicOutputSideEffectCommit {
    pub workspace_key: String,
    pub idempotency_key: String,
    pub binding: Option<ChatStateBinding>,
    pub version: ChatStateVersion,
    pub global_variables_update: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Debug, Clone)]
pub enum AtomicOutputSideEffectOutcome {
    Applied(ChatStateVersion),
    AlreadyApplied {
        existing_state: Option<ChatStateVersion>,
    },
}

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
    ) -> Result<ChatStateVersion, DomainError> {
        self.commit_state_and_globals(Some(version), None, None)
            .await?
            .ok_or_else(|| {
                DomainError::InternalError("commit_state expected committed version".to_string())
            })
    }

    /// Atomically commits an optional branch `ChatStateVersion` and/or an optional
    /// user settings global-variable update inside a single write transaction.
    /// Covers global-only, branch-only, and combined commits through one transactional path.
    async fn commit_state_and_globals(
        &self,
        version: Option<ChatStateVersion>,
        binding: Option<ChatStateBinding>,
        global_variables_update: Option<serde_json::Map<String, serde_json::Value>>,
    ) -> Result<Option<ChatStateVersion>, DomainError>;

    /// Looks up whether `idempotency_key` has already been committed in `workspace_key`,
    /// returning the associated `ChatStateVersion` if found.
    async fn get_output_side_effect_state(
        &self,
        workspace_key: &str,
        idempotency_key: &str,
    ) -> Result<Option<ChatStateVersion>, DomainError>;

    /// Atomically checks and records `(workspace_key, idempotency_key)`, commits `version`,
    /// and optionally writes global variables to user settings within one transaction.
    async fn commit_output_side_effect_atomic(
        &self,
        commit: AtomicOutputSideEffectCommit,
    ) -> Result<AtomicOutputSideEffectOutcome, DomainError>;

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
