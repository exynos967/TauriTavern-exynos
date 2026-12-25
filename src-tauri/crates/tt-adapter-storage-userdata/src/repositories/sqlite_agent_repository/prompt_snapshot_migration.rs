use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use tt_adapter_storage_core::file_system::persist_bytes_file_blocking;
use tt_adapter_storage_core::sqlite::rusqlite::{Connection, OpenFlags, Transaction, params};
use tt_adapter_storage_core::sqlite::{
    SqliteLibrary, exec, map_sqlite_error, query_optional, query_vec, set_meta_in_tx,
};
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;

const SNAPSHOT: &str = "prompt_snapshot.json";
const MIGRATED: &str = "prompt-snapshots-migrated";

/// `schema_meta` key gating the one-shot SQLite `agent_runs.input_prompt_json` strip pass.
pub const META_AGENT_PROMPT_SNAPSHOTS_STRIPPED_V1: &str = "agent_prompt_snapshots_stripped_v1";

/// Past versions stored the prompt messages of every Run in its snapshot.
/// Runs once per `agent-workspaces/` directory, gated by `prompt-snapshots-migrated`.
pub fn migrate_agent_prompt_snapshots(agent_workspaces_dir: &Path) -> Result<(), DomainError> {
    let migrated = agent_workspaces_dir.join(MIGRATED);
    if !agent_workspaces_dir.exists() || migrated.exists() {
        return Ok(());
    }
    strip_agent_prompt_snapshots_in_dir(agent_workspaces_dir)?;
    fs::write(&migrated, []).map_err(|error| io_error("write", &migrated, error))
}

/// Strips stored prompt messages from every `prompt_snapshot.json` file under
/// `agent_workspaces_dir` (`chats/` and `sessions/`, both root and per-invocation).
/// Unreadable or malformed snapshot files are warned and left intact.
pub fn strip_agent_prompt_snapshots_in_dir(agent_workspaces_dir: &Path) -> Result<(), DomainError> {
    if !agent_workspaces_dir.exists() {
        return Ok(());
    }
    for owners in ["chats", "sessions"] {
        for owner in subdirectories(&agent_workspaces_dir.join(owners))? {
            for run in subdirectories(&owner.join("runs"))? {
                let input = run.join("input");
                remove_messages(&input.join(SNAPSHOT))?;
                for invocation in subdirectories(&input.join("invocations"))? {
                    remove_messages(&invocation.join(SNAPSHOT))?;
                }
            }
        }
    }
    Ok(())
}

/// Runs an idempotent one-shot pass gated by `schema_meta[agent_prompt_snapshots_stripped_v1]`
/// that removes `messages` and `chatCompletionPayload.messages` from non-`NULL`
/// `agent_runs.input_prompt_json` rows in SQLite `library.db`.
pub fn strip_sqlite_agent_run_prompt_snapshots(library: &SqliteLibrary) -> Result<(), DomainError> {
    if library
        .get_meta(META_AGENT_PROMPT_SNAPSHOTS_STRIPPED_V1)?
        .as_deref()
        == Some("1")
    {
        return Ok(());
    }

    library.with_tx(strip_sqlite_agent_run_prompt_snapshots_in_tx)
}

/// Opens a detached/staged `library.db` file directly (before archive swap) and runs
/// the same idempotent `agent_runs.input_prompt_json` strip pass so imported SQLite
/// archives never carry bloated prompt messages into the swapped DB.
pub fn strip_sqlite_agent_run_prompt_snapshots_on_file(db_path: &Path) -> Result<(), DomainError> {
    if !db_path.exists() {
        return Ok(());
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let mut conn = Connection::open_with_flags(db_path, flags).map_err(|error| {
        map_sqlite_error(
            &format!("Failed to open staged SQLite file {}", db_path.display()),
            error,
        )
    })?;
    let has_agent_runs: Option<String> = query_optional(
        &conn,
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'agent_runs'",
        [],
        |r| r.get(0),
        "Check staged agent_runs table",
    )?;
    if has_agent_runs.is_none() {
        return Ok(());
    }
    let tx = conn.transaction().map_err(|error| {
        map_sqlite_error(
            &format!(
                "Begin staged agent prompt snapshot strip transaction on {}",
                db_path.display()
            ),
            error,
        )
    })?;
    strip_sqlite_agent_run_prompt_snapshots_in_tx(&tx)?;
    tx.commit().map_err(|error| {
        map_sqlite_error(
            &format!(
                "Commit staged agent prompt snapshot strip transaction on {}",
                db_path.display()
            ),
            error,
        )
    })
}

fn strip_sqlite_agent_run_prompt_snapshots_in_tx(tx: &Transaction<'_>) -> Result<(), DomainError> {
    let already_done: Option<String> = query_optional(
        tx,
        "SELECT value FROM schema_meta WHERE key = ?1",
        [META_AGENT_PROMPT_SNAPSHOTS_STRIPPED_V1],
        |r| r.get(0),
        "Check agent_prompt_snapshots_stripped_v1 meta",
    )?;
    if already_done.as_deref() == Some("1") {
        return Ok(());
    }

    let run_ids: Vec<String> = query_vec(
        tx,
        "SELECT run_id FROM agent_runs WHERE input_prompt_json IS NOT NULL",
        [],
        |r| r.get::<_, String>(0),
        [
            "Prepare list agent_runs with input_prompt_json",
            "Query list agent_runs with input_prompt_json",
            "Read agent_runs run_id row",
        ],
    )?;

    for run_id in run_ids {
        let raw_json: Option<String> = query_optional(
            tx,
            "SELECT input_prompt_json FROM agent_runs WHERE run_id = ?1",
            [&run_id],
            |r| r.get(0),
            "Read agent_runs.input_prompt_json",
        )?;
        let Some(raw_json) = raw_json else {
            continue;
        };
        match strip_messages_from_json_str(&raw_json) {
            Ok(Some(stripped)) => {
                exec(
                    tx,
                    "UPDATE agent_runs SET input_prompt_json = ?1 WHERE run_id = ?2",
                    params![stripped, run_id],
                    "Strip messages from agent_runs.input_prompt_json",
                )?;
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    %error,
                    run_id = %run_id,
                    "Kept unreadable SQLite agent_runs.input_prompt_json"
                );
            }
        }
    }

    set_meta_in_tx(
        tx,
        META_AGENT_PROMPT_SNAPSHOTS_STRIPPED_V1,
        "1",
        "Mark SQLite agent_runs prompt snapshots stripped",
    )?;
    Ok(())
}

/// Best-effort helper used when importing legacy flat `input/prompt_snapshot.json` into SQLite.
pub(crate) fn strip_prompt_snapshot_json_best_effort(raw: &str, label: &str) -> String {
    match strip_messages_from_json_str(raw) {
        Ok(Some(stripped)) => stripped,
        Ok(None) => raw.to_owned(),
        Err(error) => {
            tracing::warn!(%error, "Kept unreadable prompt snapshot {}", label);
            raw.to_owned()
        }
    }
}

fn remove_messages(path: &Path) -> Result<(), DomainError> {
    let stored = match fs::read(path) {
        Ok(stored) => stored,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(io_error("read", path, error)),
    };
    match strip_messages_from_bytes(&stored) {
        Ok(Some(snapshot)) => persist_bytes_file_blocking(path, &snapshot),
        Ok(None) => Ok(()),
        // A Run that needs this snapshot reports the damage itself.
        Err(error) => {
            tracing::warn!(%error, "Kept unreadable prompt snapshot {}", path.display());
            Ok(())
        }
    }
}

fn strip_messages_from_json_str(stored: &str) -> serde_json::Result<Option<String>> {
    strip_messages_from_bytes(stored.as_bytes()).map(|maybe| {
        maybe.map(|bytes| String::from_utf8(bytes).expect("JsonDocument serializes valid UTF-8"))
    })
}

fn strip_messages_from_bytes(stored: &[u8]) -> serde_json::Result<Option<Vec<u8>>> {
    let mut snapshot = JsonDocument::parse(stored)?;
    let mut changed = snapshot.remove("messages").is_some();
    if let Some(payload) = snapshot.object_mut(&["chatCompletionPayload"])?
        && payload.remove("messages").is_some()
    {
        changed = true;
    }
    Ok(changed.then(|| snapshot.to_vec()))
}

fn subdirectories(directory: &Path) -> Result<Vec<PathBuf>, DomainError> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io_error("read", directory, error)),
    };
    let mut directories = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| io_error("read", directory, error))?;
        let file_type = entry
            .file_type()
            .map_err(|error| io_error("inspect", &entry.path(), error))?;
        if file_type.is_dir() {
            directories.push(entry.path());
        }
    }
    Ok(directories)
}

fn io_error(operation: &'static str, path: &Path, error: std::io::Error) -> DomainError {
    DomainError::file_io(operation, path.display().to_string(), error)
}
