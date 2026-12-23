use std::collections::BTreeSet;

use async_trait::async_trait;
use tt_domain::errors::DomainError;
use tt_domain::models::chat_state::ChatStateVersion;
use tt_domain::models::settings::revision::{GlobalVariablesUpdate, SettingsRevisionTransition};

#[derive(Debug, Clone)]
pub struct ChatStateBinding {
    pub chat_ref: tt_domain::models::agent::AgentChatRef,
    pub message_index: usize,
    pub swipe_id: usize,
    pub message_variables: Option<serde_json::Map<String, serde_json::Value>>,
    /// When true (only real generation output commits), allows binding `swipe_id == valid_swipes`
    /// for the newly generated swipe; otherwise strictly requires an existing swipe slot.
    pub allow_append_next_swipe: bool,
    /// When false (e.g. quiet/swipe/impersonate message-only commit), updates `message_variables`
    /// without mutating the chat's branch `stateId` pointer or `chat_metadata` projection.
    pub bind_chat_state_pointer: bool,
}

/// Outcome of an atomic branch-state and/or global-variables commit.
#[derive(Debug, Clone, Default)]
pub struct ChatStateCommitOutcome {
    pub state: Option<ChatStateVersion>,
    pub settings_revision_transition: Option<SettingsRevisionTransition>,
    pub global_variables: Option<serde_json::Map<String, serde_json::Value>>,
    /// Authoritative SQLite `chats.revision` when this commit updated the chat's persisted
    /// metadata projection, so frontend optimistic-locking state stays synchronized.
    pub chat_revision: Option<i64>,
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
    pub global_variables_update: Option<GlobalVariablesUpdate>,
    /// Optional serialized outbox of auxiliary post-SQLite writes (character/preset vars)
    /// persisted in the same SQLite transaction so retries can recover partial failures without
    /// re-evaluating the template (P1-R3-10).
    pub pending_aux_json: Option<String>,
}

/// Persisted output side-effect idempotency record plus optional pending auxiliary outbox.
#[derive(Debug, Clone)]
pub struct OutputSideEffectRecord {
    pub state: Option<ChatStateVersion>,
    pub pending_aux_json: Option<String>,
}

#[derive(Debug, Clone)]
pub enum AtomicOutputSideEffectOutcome {
    Applied {
        state: ChatStateVersion,
        settings_revision_transition: Option<SettingsRevisionTransition>,
        global_variables: Option<serde_json::Map<String, serde_json::Value>>,
        /// Authoritative SQLite `chats.revision` when this commit updated the chat's persisted
        /// metadata projection.
        chat_revision: Option<i64>,
        /// Exact `pending_aux_json` persisted inside the SQLite transaction (including any
        /// embedded `settingsRevisionTransition` and `globalVariables`, P1-R5-06).
        pending_aux_json: Option<String>,
    },
    AlreadyApplied {
        existing_state: Option<ChatStateVersion>,
        pending_aux_json: Option<String>,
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
            .state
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
        global_variables_update: Option<GlobalVariablesUpdate>,
    ) -> Result<ChatStateCommitOutcome, DomainError>;

    /// Looks up whether `idempotency_key` has already been committed in `workspace_key`,
    /// returning the associated `ChatStateVersion` and any pending auxiliary outbox JSON.
    async fn get_output_side_effect_record(
        &self,
        workspace_key: &str,
        idempotency_key: &str,
    ) -> Result<Option<OutputSideEffectRecord>, DomainError>;

    /// Updates or clears the `pending_aux_json` outbox payload for an already-committed
    /// `(workspace_key, idempotency_key)` guard row.
    async fn update_output_side_effect_pending_aux(
        &self,
        workspace_key: &str,
        idempotency_key: &str,
        pending_aux_json: Option<String>,
    ) -> Result<(), DomainError>;

    /// Lists every `idempotency_key` that still has an unfinished auxiliary outbox
    /// (`pending_aux_json IS NOT NULL`) so per-asset idempotency logs NEVER evict active
    /// retry keys before their outbox drains (P1-R8-06).
    async fn list_pending_output_side_effect_keys(&self) -> Result<BTreeSet<String>, DomainError> {
        Ok(BTreeSet::new())
    }

    /// Looks up whether `idempotency_key` has already been committed in `workspace_key`,
    /// returning the associated `ChatStateVersion` if found.
    async fn get_output_side_effect_state(
        &self,
        workspace_key: &str,
        idempotency_key: &str,
    ) -> Result<Option<ChatStateVersion>, DomainError> {
        Ok(self
            .get_output_side_effect_record(workspace_key, idempotency_key)
            .await?
            .and_then(|record| record.state))
    }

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

    /// Atomically verifies `chat_ref`'s persisted `stable_chat_id`, computes the authoritative
    /// reachable state set from SQLite messages inside one transaction, and prunes unreachable
    /// state versions and on-disk `persistent-states/<id>/` directories.
    async fn prune_unreachable_states_for_chat(
        &self,
        chat_ref: &tt_domain::models::agent::AgentChatRef,
        stable_chat_id: &str,
    ) -> Result<Vec<String>, DomainError>;

    async fn delete_workspace_states(&self, workspace_key: &str) -> Result<usize, DomainError>;
}
