use async_trait::async_trait;
use serde_json::{Map, Value};
use tt_domain::errors::DomainError;
use tt_domain::models::script::{ScriptButton, ScriptKey, ScriptRecord, ScriptScopeKind};

/// Atomic read-modify-write callback executed inside a SQLite `Immediate` transaction
/// for `scripts.data_json`.
pub type ScriptDataMutator =
    Box<dyn FnOnce(Map<String, Value>) -> Result<Map<String, Value>, DomainError> + Send>;

/// Exact persisted snapshot of a script scope (including approvals, private `data`, and seed flag)
/// used for fail-closed transactional rollback when an asset replacement fails (P1-R5-07).
#[derive(Debug, Clone, Default)]
pub struct ScriptScopeSnapshot {
    pub scripts: Vec<ScriptRecord>,
    pub was_seeded: bool,
}

/// Repository interface for SQLite-backed TavernHelper background scripts (`scripts` table).
///
/// Every single-script operation addresses the composite key `(scope_kind, owner_id, id)`
/// so scripts with identical external IDs across different characters or presets can NEVER
/// collide, overwrite one another, or inherit approvals across owners.
#[async_trait]
pub trait ScriptRepository: Send + Sync {
    async fn list_by_scope(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
    ) -> Result<Vec<ScriptRecord>, DomainError>;

    async fn get(&self, key: &ScriptKey) -> Result<Option<ScriptRecord>, DomainError>;

    /// Upserts one script strictly within `(script.scope_kind, script.owner_id, script.id)`.
    /// Validates folder parent invariants, recomputes `content_sha256`, NEVER grants new approval
    /// (preserving prior approval only when `(scope_kind, owner_id, id)` and `content_sha256` match),
    /// and marks the scope seeded in the same transaction.
    async fn upsert(&self, script: ScriptRecord) -> Result<ScriptRecord, DomainError>;

    /// Atomically replaces all scripts in `(scope, owner_id)`, validating the full folder tree,
    /// preserving `approved_sha256` ONLY for rows in the SAME `(scope, owner_id)` whose `id`
    /// and `content_sha256` are unchanged, and marking the scope seeded in the same transaction.
    async fn replace_scope(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
        scripts: Vec<ScriptRecord>,
    ) -> Result<Vec<ScriptRecord>, DomainError> {
        self.replace_scope_with_data_guard(scope, owner_id, scripts, None)
            .await
    }

    /// Atomically replaces all scripts in `(scope, owner_id)` with an optional foreign-data guard:
    /// when `preserve_foreign_data_except_script_id` is `Some(caller_id)`, any existing script row
    /// whose `id != caller_id` keeps its persisted `data_json` verbatim inside the SAME write
    /// transaction (preventing sanitized UI/sandbox trees from wiping sibling script private data,
    /// P1-R5-03). New foreign scripts start with empty `{}` data.
    async fn replace_scope_with_data_guard(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
        scripts: Vec<ScriptRecord>,
        preserve_foreign_data_except_script_id: Option<&str>,
    ) -> Result<Vec<ScriptRecord>, DomainError>;

    /// Atomically snapshots all scripts (with approvals and private data) plus seed state for
    /// `(scope, owner_id)` so failed asset replacements can restore them without data loss.
    async fn snapshot_scope(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
    ) -> Result<ScriptScopeSnapshot, DomainError>;

    /// Atomically restores an exact prior [`ScriptScopeSnapshot`] (including `approved_sha256`,
    /// `data_json`, and seed state) for `(scope, owner_id)`.
    async fn restore_scope_snapshot(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
        snapshot: ScriptScopeSnapshot,
    ) -> Result<(), DomainError>;

    /// Atomically seeds embedded scripts for `(scope, owner_id)` inside one transaction ONLY if
    /// the scope has not already been seeded and has no existing scripts.
    /// When `scripts` is empty, does NOT poison seed state.
    async fn seed_scope_once(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
        scripts: Vec<ScriptRecord>,
    ) -> Result<Vec<ScriptRecord>, DomainError>;

    /// Returns whether `(scope, owner_id)` has already been seeded or manually edited.
    async fn is_scope_seeded(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
    ) -> Result<bool, DomainError>;

    /// Clears the seed marker for `(scope, owner_id)` (e.g., when re-importing a card/preset).
    async fn clear_scope_seed_state(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
    ) -> Result<(), DomainError>;

    /// Atomically removes ALL scripts, approvals, and seed markers belonging to `(scope, owner_id)`
    /// inside a single transaction (used on asset delete or full asset replace so new assets
    /// can never inherit stale scripts or old approvals).
    async fn delete_scope(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
    ) -> Result<usize, DomainError>;

    /// Atomically migrates ALL scripts and seed state from `(scope, old_owner_id)` to
    /// `(scope, new_owner_id)` inside a single transaction (used when renaming a character/preset).
    async fn rename_scope_owner(
        &self,
        scope: ScriptScopeKind,
        old_owner_id: &str,
        new_owner_id: &str,
    ) -> Result<usize, DomainError>;

    /// Deletes the target script/folder AND any descendant scripts/folders in `(scope, owner_id)`,
    /// marking the scope seeded atomically so deleted embedded scripts are never resurrected.
    /// Returns the number of deleted rows.
    async fn delete(&self, key: &ScriptKey) -> Result<usize, DomainError>;

    /// Approves a script strictly if `(scope_kind, owner_id, id)` exists and its current
    /// stored `content_sha256` equals `expected_sha256`.
    async fn approve(
        &self,
        key: &ScriptKey,
        expected_sha256: &str,
    ) -> Result<ScriptRecord, DomainError>;

    async fn revoke_approval(&self, key: &ScriptKey) -> Result<ScriptRecord, DomainError>;

    async fn update_buttons(
        &self,
        key: &ScriptKey,
        buttons: Vec<ScriptButton>,
    ) -> Result<ScriptRecord, DomainError>;

    async fn get_data(&self, key: &ScriptKey) -> Result<Option<Map<String, Value>>, DomainError>;

    /// Atomically reads, mutates, and persists `scripts.data_json` inside one SQLite `Immediate` tx.
    /// Returns `Ok(None)` if the script does not exist.
    async fn mutate_data(
        &self,
        key: &ScriptKey,
        mutator: ScriptDataMutator,
    ) -> Result<Option<Map<String, Value>>, DomainError>;
}
