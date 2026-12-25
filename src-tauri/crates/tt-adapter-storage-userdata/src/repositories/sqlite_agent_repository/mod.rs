mod chat_state_store;
mod fs_tree;
mod lifecycle_store;
mod persistent_store;
pub mod prompt_snapshot_migration;
mod run_store;
mod session_store;
mod workspace_fs;
mod workspace_store;

#[cfg(test)]
mod tests;

#[allow(unused_imports)]
// Re-exported for crate-root wiring in `repositories/mod.rs` & `lib.rs`.
pub use prompt_snapshot_migration::{
    migrate_agent_prompt_snapshots, strip_agent_prompt_snapshots_in_dir,
    strip_sqlite_agent_run_prompt_snapshots,
};

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use serde::de::DeserializeOwned;
use tokio::sync::{Mutex, RwLock};

use tt_adapter_storage_core::sqlite::rusqlite::Connection;
use tt_adapter_storage_core::sqlite::{SqliteLibrary, query_optional};
use tt_domain::errors::DomainError;
use tt_domain::models::agent::{AgentRun, WorkspacePath};

/// SQLite-backed Agent session, run, event, and workspace metadata repository.
///
/// Structured records (sessions, history messages, runs, summaries, checkpoints,
/// events, invocations, tasks, persistent state manifests) live in `SqliteLibrary`,
/// while physical workspace file trees (`sessions/<sid>/workspace/`,
/// `chats/<wid>/runs/<rid>/`, `chats/<wid>/persistent-states/<state_id>/`)
/// remain on disk for `FileWorkspaceFs` and shell tools.
pub struct SqliteAgentRepository {
    pub(super) library: Arc<SqliteLibrary>,
    pub(super) root: PathBuf,
    pub(super) persist_lock: Mutex<()>,
    pub(super) workspace_locks: Mutex<HashMap<String, Weak<RwLock<()>>>>,
}

impl SqliteAgentRepository {
    pub fn new(library: Arc<SqliteLibrary>, root: PathBuf) -> Self {
        Self {
            library,
            root,
            persist_lock: Mutex::new(()),
            workspace_locks: Mutex::new(HashMap::new()),
        }
    }

    pub fn migrate_prompt_snapshots(agent_workspaces_dir: &Path) -> Result<(), DomainError> {
        prompt_snapshot_migration::migrate_agent_prompt_snapshots(agent_workspaces_dir)
    }

    pub fn strip_prompt_snapshots_in_dir(agent_workspaces_dir: &Path) -> Result<(), DomainError> {
        prompt_snapshot_migration::strip_agent_prompt_snapshots_in_dir(agent_workspaces_dir)
    }

    pub fn strip_sqlite_run_prompt_snapshots(library: &SqliteLibrary) -> Result<(), DomainError> {
        prompt_snapshot_migration::strip_sqlite_agent_run_prompt_snapshots(library)
    }

    pub fn strip_sqlite_run_prompt_snapshots_on_file(db_path: &Path) -> Result<(), DomainError> {
        prompt_snapshot_migration::strip_sqlite_agent_run_prompt_snapshots_on_file(db_path)
    }

    pub(crate) fn strip_prompt_snapshot_json_best_effort(raw: &str, label: &str) -> String {
        prompt_snapshot_migration::strip_prompt_snapshot_json_best_effort(raw, label)
    }

    pub(super) fn run_dir(&self, run: &AgentRun) -> Result<PathBuf, DomainError> {
        validate_segment(&run.workspace_id, "workspace_id")?;
        validate_segment(&run.id, "run_id")?;
        let owner = match run.target.session_id() {
            Some(session_id) => self.session_dir(session_id)?,
            None => self.chat_dir(&run.workspace_id)?,
        };
        Ok(owner.join("runs").join(&run.id))
    }

    pub(super) fn session_dir(&self, session_id: &str) -> Result<PathBuf, DomainError> {
        validate_segment(session_id, "session_id")?;
        Ok(self.root.join("sessions").join(session_id))
    }

    pub(super) fn chat_dir(&self, workspace_id: &str) -> Result<PathBuf, DomainError> {
        validate_segment(workspace_id, "workspace_id")?;
        Ok(self.root.join("chats").join(workspace_id))
    }

    pub(super) fn persistent_state_dir(
        &self,
        workspace_id: &str,
        state_id: &str,
    ) -> Result<PathBuf, DomainError> {
        validate_segment(workspace_id, "workspace_id")?;
        validate_segment(state_id, "persist_state_id")?;
        Ok(self
            .root
            .join("chats")
            .join(workspace_id)
            .join("persistent-states")
            .join(state_id))
    }

    pub(super) async fn workspace_lock(&self, key: &str) -> Arc<RwLock<()>> {
        let mut locks = self.workspace_locks.lock().await;
        if locks.len() > 4096 {
            locks.retain(|_, lock| lock.strong_count() > 0);
        }
        if let Some(lock) = locks.get(key).and_then(|lock| lock.upgrade()) {
            return lock;
        }
        let lock = Arc::new(RwLock::new(()));
        locks.insert(key.to_owned(), Arc::downgrade(&lock));
        lock
    }
}

pub(super) fn validate_workspace_root_path(value: &str) -> Result<String, DomainError> {
    let path = WorkspacePath::parse(value)?;
    if path.as_str().contains('/') {
        return Err(DomainError::InvalidData(format!(
            "Workspace root must be a single path segment: {}",
            path.as_str()
        )));
    }
    if matches!(
        path.as_str(),
        "runs"
            | "input"
            | "model-responses"
            | "tool-args"
            | "events.jsonl"
            | "manifest.json"
            | "run.json"
    ) {
        return Err(DomainError::InvalidData(format!(
            "Workspace root uses a reserved agent storage name: {}",
            path.as_str()
        )));
    }
    Ok(path.as_str().to_string())
}

pub(super) fn validate_segment(value: &str, label: &str) -> Result<(), DomainError> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err(DomainError::InvalidData(format!(
            "Invalid agent storage segment {label}: {value}"
        )));
    }
    Ok(())
}

pub(super) fn ensure_run_exists(conn: &Connection, run_id: &str) -> Result<(), DomainError> {
    if query_optional(
        conn,
        "SELECT 1 FROM agent_runs WHERE run_id = ?1",
        [run_id],
        |r| r.get::<_, i64>(0),
        "Check agent_run exists",
    )?
    .is_none()
    {
        return Err(DomainError::NotFound(format!(
            "Agent run not found: {run_id}"
        )));
    }
    Ok(())
}

/// `col` must be a static column identifier on `agent_runs`.
pub(super) fn read_run_json_column<T: DeserializeOwned>(
    conn: &Connection,
    col: &str,
    run_id: &str,
    label: &str,
) -> Result<Option<T>, DomainError> {
    let sql = format!("SELECT {col} FROM agent_runs WHERE run_id = ?1");
    let raw: Option<Option<String>> = query_optional(
        conn,
        &sql,
        [run_id],
        |r| r.get(0),
        &format!("Load agent_run {col}"),
    )?;
    let Some(Some(raw)) = raw else {
        return Ok(None);
    };
    serde_json::from_str(&raw).map(Some).map_err(|error| {
        DomainError::InvalidData(format!("Invalid {label} for run {run_id}: {error}"))
    })
}
