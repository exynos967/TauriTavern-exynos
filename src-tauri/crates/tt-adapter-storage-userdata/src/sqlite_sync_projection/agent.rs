use tt_adapter_storage_core::sqlite::rusqlite::{Connection, Transaction, params};
use tt_adapter_storage_core::sqlite::{exec, map_sqlite_error, query_optional};
use tt_domain::errors::DomainError;
use tt_domain::models::chat_state::compute_chat_state_digest;
use tt_ports::sync::{SyncProjectedEntry, SyncProjectedFile};

use super::envelope::{
    AgentRunEventRecord, AgentRunInvocationRecord, AgentRunTaskRecord, LumenRecordPayload,
    RECORD_SCHEMA_VERSION, encode_record, validate_json_str,
};
use super::key_codec::encode_record_path;
use super::meta_cache::{DOMAIN_CHAT_STATE, ProjectionScanCache};
use super::non_negative_ms;
use super::targets::{
    PREFIX_AGENT_PERSISTENT_STATES, PREFIX_AGENT_RUNS_CHECKPOINTS, PREFIX_AGENT_RUNS_CONTEXT,
    PREFIX_AGENT_RUNS_JOURNAL, PREFIX_AGENT_RUNS_TASKS,
};

const DETACHED_STUB_STATUS: &str = "detached_stub";
const PROJECTABLE_RUN_STATUS_SQL: &str =
    "('completed', 'partial_success', 'cancelled', 'failed', 'detached_stub')";

// =========================================================================
// Agent Persistent States (`chat_state_versions`)
// =========================================================================

struct ChatStateRow {
    workspace_key: String,
    state_id: String,
    parent_state_id: Option<String>,
    run_id: Option<String>,
    variables_json: String,
    scene_working_set_json: String,
    persist_manifest_json: Option<String>,
    content_digest: String,
    created_at_ms: i64,
}

fn load_chat_state_row(
    conn: &Connection,
    workspace_key: &str,
    state_id: &str,
) -> Result<Option<ChatStateRow>, DomainError> {
    query_optional(
        conn,
        "SELECT workspace_key, state_id, parent_state_id, run_id,
                variables_json, scene_working_set_json, persist_manifest_json,
                content_digest, created_at_ms
         FROM chat_state_versions
         WHERE workspace_key = ?1 AND state_id = ?2",
        params![workspace_key, state_id],
        |r| {
            Ok(ChatStateRow {
                workspace_key: r.get(0)?,
                state_id: r.get(1)?,
                parent_state_id: r.get(2)?,
                run_id: r.get(3)?,
                variables_json: r.get(4)?,
                scene_working_set_json: r.get(5)?,
                persist_manifest_json: r.get(6)?,
                content_digest: r.get(7)?,
                created_at_ms: r.get(8)?,
            })
        },
        "Read chat_state_versions row for LREC projection",
    )
}

fn encode_chat_state_row(row: ChatStateRow) -> Result<(Vec<u8>, u64), DomainError> {
    let modified_ms = non_negative_ms(row.created_at_ms);
    let payload = LumenRecordPayload::AgentPersistentState {
        schema_version: RECORD_SCHEMA_VERSION,
        workspace_key: row.workspace_key,
        state_id: row.state_id,
        parent_state_id: row.parent_state_id,
        run_id: row.run_id,
        variables_json: row.variables_json,
        scene_working_set_json: row.scene_working_set_json,
        persist_manifest_json: row.persist_manifest_json,
        content_digest: row.content_digest,
        created_at_ms: row.created_at_ms,
    };
    let bytes = encode_record(&payload)?;
    Ok((bytes, modified_ms))
}

pub(super) fn project_agent_persistent_states(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT workspace_key, state_id
             FROM chat_state_versions
             ORDER BY workspace_key ASC, state_id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project chat_state_versions keys", e))?;
    let keys: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|e| map_sqlite_error("Query project chat_state_versions keys", e))?
        .collect::<Result<_, _>>()
        .map_err(|e| map_sqlite_error("Read project chat_state_version key", e))?;

    for (workspace_key, state_id) in keys {
        if workspace_key.is_empty() || state_id.is_empty() {
            continue;
        }
        let rel_path =
            encode_record_path(PREFIX_AGENT_PERSISTENT_STATES, &[&workspace_key, &state_id]);
        if !include_path(&rel_path) {
            continue;
        }
        let Some(row) = load_chat_state_row(conn, &workspace_key, &state_id)? else {
            continue;
        };
        let (bytes, modified_ms) = encode_chat_state_row(row)?;
        files.push(SyncProjectedFile {
            relative_path: rel_path,
            bytes,
            modified_ms,
        });
    }
    Ok(())
}

pub(super) fn scan_agent_persistent_states_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    cache: &mut ProjectionScanCache,
    entries_out: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT workspace_key, state_id, parent_state_id, run_id, content_digest,
                    created_at_ms,
                    LENGTH(CAST(variables_json AS BLOB)),
                    LENGTH(CAST(scene_working_set_json AS BLOB)),
                    LENGTH(CAST(persist_manifest_json AS BLOB))
             FROM chat_state_versions
             ORDER BY workspace_key ASC, state_id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare scan chat_state_versions metadata", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, Option<i64>>(8)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query scan chat_state_versions metadata", e))?;

    for row in rows {
        let (
            workspace_key,
            state_id,
            parent_state_id,
            run_id,
            content_digest,
            created_at_ms,
            vars_len,
            scene_len,
            manifest_len,
        ) = row.map_err(|e| map_sqlite_error("Read scan chat_state_version metadata", e))?;
        if workspace_key.is_empty() || state_id.is_empty() {
            continue;
        }
        let rel_path =
            encode_record_path(PREFIX_AGENT_PERSISTENT_STATES, &[&workspace_key, &state_id]);
        if !include_path(&rel_path) {
            continue;
        }
        let fingerprint = format!(
            "lrec:v1:cs:{}:{}:{content_digest}:{created_at_ms}:{vars_len}:{scene_len}:{}",
            parent_state_id.as_deref().unwrap_or(""),
            run_id.as_deref().unwrap_or(""),
            manifest_len.unwrap_or(-1),
        );
        let modified_ms = non_negative_ms(created_at_ms);
        let size_bytes = if let Some(hit) = cache.lookup(&rel_path, &fingerprint) {
            hit.projected_size
        } else {
            let Some(full_row) = load_chat_state_row(conn, &workspace_key, &state_id)? else {
                continue;
            };
            let (bytes, computed_ms) = encode_chat_state_row(full_row)?;
            let len = bytes.len() as u64;
            let scope_key = format!("{workspace_key}/{state_id}");
            cache.record_computed_with_handoff(
                rel_path.clone(),
                DOMAIN_CHAT_STATE,
                scope_key,
                fingerprint,
                bytes,
                computed_ms,
            );
            len
        };
        entries_out.push(SyncProjectedEntry {
            relative_path: rel_path,
            size_bytes,
            modified_ms,
        });
    }
    Ok(())
}

pub(super) fn read_agent_persistent_state_file(
    conn: &Connection,
    workspace_key: &str,
    state_id: &str,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    if workspace_key.is_empty() || state_id.is_empty() {
        return Ok(None);
    }
    let Some(row) = load_chat_state_row(conn, workspace_key, state_id)? else {
        return Ok(None);
    };
    let (bytes, modified_ms) = encode_chat_state_row(row)?;
    Ok(Some(SyncProjectedFile {
        relative_path: encode_record_path(
            PREFIX_AGENT_PERSISTENT_STATES,
            &[workspace_key, state_id],
        ),
        bytes,
        modified_ms,
    }))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_agent_persistent_state_upsert_in_tx(
    tx: &Transaction<'_>,
    target_workspace_key: &str,
    target_state_id: &str,
    workspace_key: String,
    state_id: String,
    parent_state_id: Option<String>,
    run_id: Option<String>,
    variables_json: String,
    scene_working_set_json: String,
    persist_manifest_json: Option<String>,
    content_digest: String,
    payload_created_at_ms: i64,
    mtime_ms: i64,
) -> Result<(), DomainError> {
    if workspace_key != target_workspace_key || state_id != target_state_id {
        return Err(DomainError::InvalidData(format!(
            "AgentPersistentState sync payload key mismatch: path expects '{target_workspace_key}/{target_state_id}', payload has '{workspace_key}/{state_id}'"
        )));
    }
    validate_json_str("chat_state_versions.variables_json", &variables_json)?;
    validate_json_str(
        "chat_state_versions.scene_working_set_json",
        &scene_working_set_json,
    )?;
    if let Some(ref manifest) = persist_manifest_json {
        validate_json_str("chat_state_versions.persist_manifest_json", manifest)?;
    }

    let created_at_ms = if payload_created_at_ms > 0 {
        payload_created_at_ms
    } else {
        mtime_ms
    };
    let digest = if content_digest.is_empty() {
        compute_chat_state_digest(
            &variables_json,
            &scene_working_set_json,
            persist_manifest_json.as_deref(),
        )
    } else {
        content_digest
    };

    exec(
        tx,
        "INSERT OR REPLACE INTO chat_state_versions (
            workspace_key, state_id, parent_state_id, run_id,
            variables_json, scene_working_set_json, persist_manifest_json,
            content_digest, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            workspace_key,
            state_id,
            parent_state_id,
            run_id,
            variables_json,
            scene_working_set_json,
            persist_manifest_json,
            digest,
            created_at_ms,
        ],
        "Apply LREC sync chat_state_version",
    )?;
    Ok(())
}

pub(super) fn apply_agent_persistent_state_delete_in_tx(
    tx: &Transaction<'_>,
    workspace_key: &str,
    state_id: &str,
) -> Result<(), DomainError> {
    exec(
        tx,
        "DELETE FROM chat_state_versions WHERE workspace_key = ?1 AND state_id = ?2",
        params![workspace_key, state_id],
        "Delete LREC sync chat_state_version",
    )?;
    Ok(())
}

// =========================================================================
// Chat-scoped Terminal Agent Runs (journal, context, tasks, checkpoints)
// =========================================================================

struct TerminalRunHeader {
    run_id: String,
    workspace_key: String,
    status: String,
    created_at_ms: i64,
    updated_at_ms: i64,
    raw_json: String,
    summary_json: Option<String>,
    checkpoint_json: Option<String>,
    manifest_json: Option<String>,
    input_prompt_json: Option<String>,
    input_profile_json: Option<String>,
    input_persist_json: Option<String>,
}

fn load_projectable_run_headers(conn: &Connection) -> Result<Vec<TerminalRunHeader>, DomainError> {
    let sql = format!(
        "SELECT run_id, scope_id, status, created_at_ms, updated_at_ms,
                raw_json, summary_json, checkpoint_json, manifest_json,
                input_prompt_json, input_profile_json, input_persist_json
         FROM agent_runs
         WHERE scope_kind = 'chat'
           AND status IN {PROJECTABLE_RUN_STATUS_SQL}
         ORDER BY scope_id ASC, run_id ASC"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| map_sqlite_error("Prepare load projectable agent_runs", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok(TerminalRunHeader {
                run_id: r.get(0)?,
                workspace_key: r.get(1)?,
                status: r.get(2)?,
                created_at_ms: r.get(3)?,
                updated_at_ms: r.get(4)?,
                raw_json: r.get(5)?,
                summary_json: r.get(6)?,
                checkpoint_json: r.get(7)?,
                manifest_json: r.get(8)?,
                input_prompt_json: r.get(9)?,
                input_profile_json: r.get(10)?,
                input_persist_json: r.get(11)?,
            })
        })
        .map_err(|e| map_sqlite_error("Query load projectable agent_runs", e))?;
    rows.collect::<Result<_, _>>()
        .map_err(|e| map_sqlite_error("Read projectable agent_run row", e))
}

fn load_single_projectable_run_header(
    conn: &Connection,
    workspace_key: &str,
    run_id: &str,
) -> Result<Option<TerminalRunHeader>, DomainError> {
    let sql = format!(
        "SELECT run_id, scope_id, status, created_at_ms, updated_at_ms,
                raw_json, summary_json, checkpoint_json, manifest_json,
                input_prompt_json, input_profile_json, input_persist_json
         FROM agent_runs
         WHERE run_id = ?1
           AND scope_kind = 'chat'
           AND scope_id = ?2
           AND status IN {PROJECTABLE_RUN_STATUS_SQL}"
    );
    query_optional(
        conn,
        &sql,
        params![run_id, workspace_key],
        |r| {
            Ok(TerminalRunHeader {
                run_id: r.get(0)?,
                workspace_key: r.get(1)?,
                status: r.get(2)?,
                created_at_ms: r.get(3)?,
                updated_at_ms: r.get(4)?,
                raw_json: r.get(5)?,
                summary_json: r.get(6)?,
                checkpoint_json: r.get(7)?,
                manifest_json: r.get(8)?,
                input_prompt_json: r.get(9)?,
                input_profile_json: r.get(10)?,
                input_persist_json: r.get(11)?,
            })
        },
        "Read single projectable agent_run header",
    )
}

fn load_run_events(
    conn: &Connection,
    run_id: &str,
) -> Result<Vec<AgentRunEventRecord>, DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT seq, invocation_id, raw_json
             FROM agent_run_events
             WHERE run_id = ?1
             ORDER BY seq ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare load agent_run_events", e))?;
    let rows = stmt
        .query_map([run_id], |r| {
            Ok(AgentRunEventRecord {
                seq: r.get(0)?,
                invocation_id: r.get(1)?,
                raw_json: r.get(2)?,
            })
        })
        .map_err(|e| map_sqlite_error("Query load agent_run_events", e))?;
    rows.collect::<Result<_, _>>()
        .map_err(|e| map_sqlite_error("Read agent_run_event row", e))
}

fn load_run_invocations(
    conn: &Connection,
    run_id: &str,
) -> Result<Vec<AgentRunInvocationRecord>, DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT invocation_id, raw_json
             FROM agent_run_invocations
             WHERE run_id = ?1
             ORDER BY invocation_id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare load agent_run_invocations", e))?;
    let rows = stmt
        .query_map([run_id], |r| {
            Ok(AgentRunInvocationRecord {
                invocation_id: r.get(0)?,
                raw_json: r.get(1)?,
            })
        })
        .map_err(|e| map_sqlite_error("Query load agent_run_invocations", e))?;
    rows.collect::<Result<_, _>>()
        .map_err(|e| map_sqlite_error("Read agent_run_invocation row", e))
}

fn load_run_tasks(conn: &Connection, run_id: &str) -> Result<Vec<AgentRunTaskRecord>, DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT task_id, raw_json
             FROM agent_run_tasks
             WHERE run_id = ?1
             ORDER BY task_id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare load agent_run_tasks", e))?;
    let rows = stmt
        .query_map([run_id], |r| {
            Ok(AgentRunTaskRecord {
                task_id: r.get(0)?,
                raw_json: r.get(1)?,
            })
        })
        .map_err(|e| map_sqlite_error("Query load agent_run_tasks", e))?;
    rows.collect::<Result<_, _>>()
        .map_err(|e| map_sqlite_error("Read agent_run_task row", e))
}

fn build_journal_bytes(
    conn: &Connection,
    run: &TerminalRunHeader,
) -> Result<Option<Vec<u8>>, DomainError> {
    if run.status == DETACHED_STUB_STATUS {
        return Ok(None);
    }
    let events = load_run_events(conn, &run.run_id)?;
    if run.raw_json == "{}" && events.is_empty() {
        return Ok(None);
    }
    let payload = LumenRecordPayload::AgentRunJournal {
        schema_version: RECORD_SCHEMA_VERSION,
        workspace_key: run.workspace_key.clone(),
        run_id: run.run_id.clone(),
        status: run.status.clone(),
        created_at_ms: run.created_at_ms,
        updated_at_ms: run.updated_at_ms,
        raw_json: run.raw_json.clone(),
        summary_json: run.summary_json.clone(),
        events,
    };
    Ok(Some(encode_record(&payload)?))
}

fn build_context_bytes(
    conn: &Connection,
    run: &TerminalRunHeader,
) -> Result<Option<Vec<u8>>, DomainError> {
    let invocations = load_run_invocations(conn, &run.run_id)?;
    let has_context = run.manifest_json.is_some()
        || run.input_prompt_json.is_some()
        || run.input_profile_json.is_some()
        || run.input_persist_json.is_some()
        || !invocations.is_empty();
    if !has_context {
        return Ok(None);
    }
    let payload = LumenRecordPayload::AgentRunContext {
        schema_version: RECORD_SCHEMA_VERSION,
        workspace_key: run.workspace_key.clone(),
        run_id: run.run_id.clone(),
        manifest_json: run.manifest_json.clone(),
        input_prompt_json: run.input_prompt_json.clone(),
        input_profile_json: run.input_profile_json.clone(),
        input_persist_json: run.input_persist_json.clone(),
        invocations,
    };
    Ok(Some(encode_record(&payload)?))
}

fn build_tasks_bytes(
    conn: &Connection,
    run: &TerminalRunHeader,
) -> Result<Option<Vec<u8>>, DomainError> {
    let tasks = load_run_tasks(conn, &run.run_id)?;
    if tasks.is_empty() {
        return Ok(None);
    }
    let payload = LumenRecordPayload::AgentRunTasks {
        schema_version: RECORD_SCHEMA_VERSION,
        workspace_key: run.workspace_key.clone(),
        run_id: run.run_id.clone(),
        tasks,
    };
    Ok(Some(encode_record(&payload)?))
}

fn build_checkpoint_bytes(run: &TerminalRunHeader) -> Result<Option<Vec<u8>>, DomainError> {
    let Some(ref checkpoint_json) = run.checkpoint_json else {
        return Ok(None);
    };
    let payload = LumenRecordPayload::AgentRunCheckpoint {
        schema_version: RECORD_SCHEMA_VERSION,
        workspace_key: run.workspace_key.clone(),
        run_id: run.run_id.clone(),
        checkpoint_json: checkpoint_json.clone(),
    };
    Ok(Some(encode_record(&payload)?))
}

pub(super) fn project_chat_agent_runs(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    for run in load_projectable_run_headers(conn)? {
        if run.workspace_key.is_empty() || run.run_id.is_empty() {
            continue;
        }
        let modified_ms = non_negative_ms(run.updated_at_ms);

        let journal_path = encode_record_path(
            PREFIX_AGENT_RUNS_JOURNAL,
            &[&run.workspace_key, &run.run_id],
        );
        if include_path(&journal_path)
            && let Some(bytes) = build_journal_bytes(conn, &run)?
        {
            files.push(SyncProjectedFile {
                relative_path: journal_path,
                bytes,
                modified_ms,
            });
        }

        let context_path = encode_record_path(
            PREFIX_AGENT_RUNS_CONTEXT,
            &[&run.workspace_key, &run.run_id],
        );
        if include_path(&context_path)
            && let Some(bytes) = build_context_bytes(conn, &run)?
        {
            files.push(SyncProjectedFile {
                relative_path: context_path,
                bytes,
                modified_ms,
            });
        }

        let tasks_path =
            encode_record_path(PREFIX_AGENT_RUNS_TASKS, &[&run.workspace_key, &run.run_id]);
        if include_path(&tasks_path)
            && let Some(bytes) = build_tasks_bytes(conn, &run)?
        {
            files.push(SyncProjectedFile {
                relative_path: tasks_path,
                bytes,
                modified_ms,
            });
        }

        let checkpoint_path = encode_record_path(
            PREFIX_AGENT_RUNS_CHECKPOINTS,
            &[&run.workspace_key, &run.run_id],
        );
        if include_path(&checkpoint_path)
            && let Some(bytes) = build_checkpoint_bytes(&run)?
        {
            files.push(SyncProjectedFile {
                relative_path: checkpoint_path,
                bytes,
                modified_ms,
            });
        }
    }
    Ok(())
}

pub(super) fn scan_chat_agent_runs_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    cache: &mut ProjectionScanCache,
    entries_out: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    for run in load_projectable_run_headers(conn)? {
        if run.workspace_key.is_empty() || run.run_id.is_empty() {
            continue;
        }
        let modified_ms = non_negative_ms(run.updated_at_ms);

        let journal_path = encode_record_path(
            PREFIX_AGENT_RUNS_JOURNAL,
            &[&run.workspace_key, &run.run_id],
        );
        if include_path(&journal_path)
            && let Some(bytes) = build_journal_bytes(conn, &run)?
        {
            let size_bytes = bytes.len() as u64;
            cache.record_handoff_only(journal_path.clone(), bytes, modified_ms);
            entries_out.push(SyncProjectedEntry {
                relative_path: journal_path,
                size_bytes,
                modified_ms,
            });
        }

        let context_path = encode_record_path(
            PREFIX_AGENT_RUNS_CONTEXT,
            &[&run.workspace_key, &run.run_id],
        );
        if include_path(&context_path)
            && let Some(bytes) = build_context_bytes(conn, &run)?
        {
            let size_bytes = bytes.len() as u64;
            cache.record_handoff_only(context_path.clone(), bytes, modified_ms);
            entries_out.push(SyncProjectedEntry {
                relative_path: context_path,
                size_bytes,
                modified_ms,
            });
        }

        let tasks_path =
            encode_record_path(PREFIX_AGENT_RUNS_TASKS, &[&run.workspace_key, &run.run_id]);
        if include_path(&tasks_path)
            && let Some(bytes) = build_tasks_bytes(conn, &run)?
        {
            let size_bytes = bytes.len() as u64;
            cache.record_handoff_only(tasks_path.clone(), bytes, modified_ms);
            entries_out.push(SyncProjectedEntry {
                relative_path: tasks_path,
                size_bytes,
                modified_ms,
            });
        }

        let checkpoint_path = encode_record_path(
            PREFIX_AGENT_RUNS_CHECKPOINTS,
            &[&run.workspace_key, &run.run_id],
        );
        if include_path(&checkpoint_path)
            && let Some(bytes) = build_checkpoint_bytes(&run)?
        {
            let size_bytes = bytes.len() as u64;
            cache.record_handoff_only(checkpoint_path.clone(), bytes, modified_ms);
            entries_out.push(SyncProjectedEntry {
                relative_path: checkpoint_path,
                size_bytes,
                modified_ms,
            });
        }
    }
    Ok(())
}

pub(super) fn read_agent_run_journal_file(
    conn: &Connection,
    workspace_key: &str,
    run_id: &str,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    let Some(run) = load_single_projectable_run_header(conn, workspace_key, run_id)? else {
        return Ok(None);
    };
    let Some(bytes) = build_journal_bytes(conn, &run)? else {
        return Ok(None);
    };
    Ok(Some(SyncProjectedFile {
        relative_path: encode_record_path(PREFIX_AGENT_RUNS_JOURNAL, &[workspace_key, run_id]),
        bytes,
        modified_ms: non_negative_ms(run.updated_at_ms),
    }))
}

pub(super) fn read_agent_run_context_file(
    conn: &Connection,
    workspace_key: &str,
    run_id: &str,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    let Some(run) = load_single_projectable_run_header(conn, workspace_key, run_id)? else {
        return Ok(None);
    };
    let Some(bytes) = build_context_bytes(conn, &run)? else {
        return Ok(None);
    };
    Ok(Some(SyncProjectedFile {
        relative_path: encode_record_path(PREFIX_AGENT_RUNS_CONTEXT, &[workspace_key, run_id]),
        bytes,
        modified_ms: non_negative_ms(run.updated_at_ms),
    }))
}

pub(super) fn read_agent_run_tasks_file(
    conn: &Connection,
    workspace_key: &str,
    run_id: &str,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    let Some(run) = load_single_projectable_run_header(conn, workspace_key, run_id)? else {
        return Ok(None);
    };
    let Some(bytes) = build_tasks_bytes(conn, &run)? else {
        return Ok(None);
    };
    Ok(Some(SyncProjectedFile {
        relative_path: encode_record_path(PREFIX_AGENT_RUNS_TASKS, &[workspace_key, run_id]),
        bytes,
        modified_ms: non_negative_ms(run.updated_at_ms),
    }))
}

pub(super) fn read_agent_run_checkpoint_file(
    conn: &Connection,
    workspace_key: &str,
    run_id: &str,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    let Some(run) = load_single_projectable_run_header(conn, workspace_key, run_id)? else {
        return Ok(None);
    };
    let Some(bytes) = build_checkpoint_bytes(&run)? else {
        return Ok(None);
    };
    Ok(Some(SyncProjectedFile {
        relative_path: encode_record_path(PREFIX_AGENT_RUNS_CHECKPOINTS, &[workspace_key, run_id]),
        bytes,
        modified_ms: non_negative_ms(run.updated_at_ms),
    }))
}

fn load_existing_run_scope_in_tx(
    tx: &Transaction<'_>,
    run_id: &str,
) -> Result<Option<(String, String, String)>, DomainError> {
    query_optional(
        tx,
        "SELECT scope_kind, scope_id, status FROM agent_runs WHERE run_id = ?1",
        [run_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        "Read existing agent_run scope for LREC sync",
    )
}

fn ensure_agent_run_placeholder_in_tx(
    tx: &Transaction<'_>,
    workspace_key: &str,
    run_id: &str,
    mtime_ms: i64,
) -> Result<(), DomainError> {
    if let Some((existing_scope_kind, existing_scope_id, existing_status)) =
        load_existing_run_scope_in_tx(tx, run_id)?
    {
        if existing_scope_kind != "chat" || existing_scope_id != workspace_key {
            return Err(DomainError::InvalidData(format!(
                "Agent run '{run_id}' belongs to scope '{existing_scope_kind}/{existing_scope_id}', refusing mutation for chat workspace '{workspace_key}'"
            )));
        }
        if existing_status == DETACHED_STUB_STATUS && mtime_ms > 0 {
            exec(
                tx,
                "UPDATE agent_runs
                 SET updated_at_ms = MAX(updated_at_ms, ?1)
                 WHERE run_id = ?2 AND scope_kind = 'chat' AND scope_id = ?3",
                params![mtime_ms, run_id, workspace_key],
                "Touch detached_stub agent_run updated_at_ms",
            )?;
        }
        return Ok(());
    }

    exec(
        tx,
        "INSERT INTO agent_runs (
            run_id, scope_kind, scope_id, session_id, status,
            created_at_ms, updated_at_ms, raw_json
         ) VALUES (?1, 'chat', ?2, NULL, ?3, ?4, ?4, '{}')",
        params![run_id, workspace_key, DETACHED_STUB_STATUS, mtime_ms],
        "Insert detached_stub agent_run placeholder",
    )?;
    Ok(())
}

fn run_has_preserved_subdataset_data_in_tx(
    tx: &Transaction<'_>,
    run_id: &str,
) -> Result<bool, DomainError> {
    let has_data: i64 = tx
        .query_row(
            "SELECT CASE WHEN
                EXISTS (
                    SELECT 1 FROM agent_runs
                    WHERE run_id = ?1
                      AND (
                          manifest_json IS NOT NULL
                          OR input_prompt_json IS NOT NULL
                          OR input_profile_json IS NOT NULL
                          OR input_persist_json IS NOT NULL
                          OR checkpoint_json IS NOT NULL
                      )
                )
                OR EXISTS (SELECT 1 FROM agent_run_invocations WHERE run_id = ?1)
                OR EXISTS (SELECT 1 FROM agent_run_tasks WHERE run_id = ?1)
             THEN 1 ELSE 0 END",
            [run_id],
            |r| r.get(0),
        )
        .map_err(|e| map_sqlite_error("Check agent_run preserved sub-dataset data", e))?;
    Ok(has_data != 0)
}

fn cleanup_empty_detached_stub_in_tx(
    tx: &Transaction<'_>,
    workspace_key: &str,
    run_id: &str,
) -> Result<(), DomainError> {
    let Some((scope_kind, scope_id, status)) = load_existing_run_scope_in_tx(tx, run_id)? else {
        return Ok(());
    };
    if scope_kind == "chat"
        && scope_id == workspace_key
        && status == DETACHED_STUB_STATUS
        && !run_has_preserved_subdataset_data_in_tx(tx, run_id)?
    {
        exec(
            tx,
            "DELETE FROM agent_runs WHERE run_id = ?1 AND scope_kind = 'chat' AND scope_id = ?2",
            params![run_id, workspace_key],
            "Cleanup empty detached_stub agent_run",
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_agent_run_journal_upsert_in_tx(
    tx: &Transaction<'_>,
    target_workspace_key: &str,
    target_run_id: &str,
    workspace_key: String,
    run_id: String,
    status: String,
    created_at_ms: i64,
    updated_at_ms: i64,
    raw_json: String,
    summary_json: Option<String>,
    events: Vec<AgentRunEventRecord>,
    mtime_ms: i64,
) -> Result<(), DomainError> {
    if workspace_key != target_workspace_key || run_id != target_run_id {
        return Err(DomainError::InvalidData(format!(
            "AgentRunJournal sync payload key mismatch: path expects '{target_workspace_key}/{target_run_id}', payload has '{workspace_key}/{run_id}'"
        )));
    }
    if status == DETACHED_STUB_STATUS {
        return Err(DomainError::InvalidData(format!(
            "AgentRunJournal sync payload for '{workspace_key}/{run_id}' cannot declare internal status '{DETACHED_STUB_STATUS}'"
        )));
    }
    validate_json_str("agent_runs.raw_json", &raw_json)?;
    if let Some(ref s) = summary_json {
        validate_json_str("agent_runs.summary_json", s)?;
    }
    for ev in &events {
        validate_json_str("agent_run_events.raw_json", &ev.raw_json)?;
    }

    if let Some((existing_scope_kind, existing_scope_id, _)) =
        load_existing_run_scope_in_tx(tx, &run_id)?
        && (existing_scope_kind != "chat" || existing_scope_id != workspace_key)
    {
        return Err(DomainError::InvalidData(format!(
            "Agent run '{run_id}' belongs to scope '{existing_scope_kind}/{existing_scope_id}', refusing journal mutation for chat workspace '{workspace_key}'"
        )));
    }

    let effective_updated = if updated_at_ms > 0 {
        updated_at_ms
    } else {
        mtime_ms
    };
    let effective_created = if created_at_ms > 0 {
        created_at_ms
    } else {
        effective_updated
    };

    exec(
        tx,
        "INSERT INTO agent_runs (
            run_id, scope_kind, scope_id, session_id, status,
            created_at_ms, updated_at_ms, raw_json, summary_json
         ) VALUES (?1, 'chat', ?2, NULL, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(run_id) DO UPDATE SET
            scope_kind = 'chat',
            scope_id = excluded.scope_id,
            status = excluded.status,
            created_at_ms = excluded.created_at_ms,
            updated_at_ms = excluded.updated_at_ms,
            raw_json = excluded.raw_json,
            summary_json = excluded.summary_json",
        params![
            run_id,
            workspace_key,
            status,
            effective_created,
            effective_updated,
            raw_json,
            summary_json,
        ],
        "Apply LREC sync agent_runs journal",
    )?;

    exec(
        tx,
        "DELETE FROM agent_run_events WHERE run_id = ?1",
        [&run_id],
        "Clear agent_run_events before LREC sync replace",
    )?;
    if !events.is_empty() {
        let mut stmt = tx
            .prepare_cached(
                "INSERT INTO agent_run_events (run_id, seq, invocation_id, raw_json)
                 VALUES (?1, ?2, ?3, ?4)",
            )
            .map_err(|e| map_sqlite_error("Prepare insert LREC sync agent_run_events", e))?;
        for ev in events {
            stmt.execute(params![run_id, ev.seq, ev.invocation_id, ev.raw_json])
                .map_err(|e| map_sqlite_error("Insert LREC sync agent_run_event", e))?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_agent_run_context_upsert_in_tx(
    tx: &Transaction<'_>,
    target_workspace_key: &str,
    target_run_id: &str,
    workspace_key: String,
    run_id: String,
    manifest_json: Option<String>,
    input_prompt_json: Option<String>,
    input_profile_json: Option<String>,
    input_persist_json: Option<String>,
    invocations: Vec<AgentRunInvocationRecord>,
    mtime_ms: i64,
) -> Result<(), DomainError> {
    if workspace_key != target_workspace_key || run_id != target_run_id {
        return Err(DomainError::InvalidData(format!(
            "AgentRunContext sync payload key mismatch: path expects '{target_workspace_key}/{target_run_id}', payload has '{workspace_key}/{run_id}'"
        )));
    }
    if let Some(ref s) = manifest_json {
        validate_json_str("agent_runs.manifest_json", s)?;
    }
    if let Some(ref s) = input_prompt_json {
        validate_json_str("agent_runs.input_prompt_json", s)?;
    }
    if let Some(ref s) = input_profile_json {
        validate_json_str("agent_runs.input_profile_json", s)?;
    }
    if let Some(ref s) = input_persist_json {
        validate_json_str("agent_runs.input_persist_json", s)?;
    }
    for inv in &invocations {
        validate_json_str("agent_run_invocations.raw_json", &inv.raw_json)?;
    }

    ensure_agent_run_placeholder_in_tx(tx, &workspace_key, &run_id, mtime_ms)?;
    exec(
        tx,
        "UPDATE agent_runs
         SET manifest_json = ?1,
             input_prompt_json = ?2,
             input_profile_json = ?3,
             input_persist_json = ?4
         WHERE run_id = ?5",
        params![
            manifest_json,
            input_prompt_json,
            input_profile_json,
            input_persist_json,
            run_id,
        ],
        "Apply LREC sync agent_runs context",
    )?;

    exec(
        tx,
        "DELETE FROM agent_run_invocations WHERE run_id = ?1",
        [&run_id],
        "Clear agent_run_invocations before LREC sync replace",
    )?;
    if !invocations.is_empty() {
        let mut stmt = tx
            .prepare_cached(
                "INSERT INTO agent_run_invocations (run_id, invocation_id, raw_json)
                 VALUES (?1, ?2, ?3)",
            )
            .map_err(|e| map_sqlite_error("Prepare insert LREC sync agent_run_invocations", e))?;
        for inv in invocations {
            stmt.execute(params![run_id, inv.invocation_id, inv.raw_json])
                .map_err(|e| map_sqlite_error("Insert LREC sync agent_run_invocation", e))?;
        }
    }
    Ok(())
}

pub(super) fn apply_agent_run_tasks_upsert_in_tx(
    tx: &Transaction<'_>,
    target_workspace_key: &str,
    target_run_id: &str,
    workspace_key: String,
    run_id: String,
    tasks: Vec<AgentRunTaskRecord>,
    mtime_ms: i64,
) -> Result<(), DomainError> {
    if workspace_key != target_workspace_key || run_id != target_run_id {
        return Err(DomainError::InvalidData(format!(
            "AgentRunTasks sync payload key mismatch: path expects '{target_workspace_key}/{target_run_id}', payload has '{workspace_key}/{run_id}'"
        )));
    }
    for task in &tasks {
        validate_json_str("agent_run_tasks.raw_json", &task.raw_json)?;
    }
    ensure_agent_run_placeholder_in_tx(tx, &workspace_key, &run_id, mtime_ms)?;
    exec(
        tx,
        "DELETE FROM agent_run_tasks WHERE run_id = ?1",
        [&run_id],
        "Clear agent_run_tasks before LREC sync replace",
    )?;
    if !tasks.is_empty() {
        let mut stmt = tx
            .prepare_cached(
                "INSERT INTO agent_run_tasks (run_id, task_id, raw_json)
                 VALUES (?1, ?2, ?3)",
            )
            .map_err(|e| map_sqlite_error("Prepare insert LREC sync agent_run_tasks", e))?;
        for task in tasks {
            stmt.execute(params![run_id, task.task_id, task.raw_json])
                .map_err(|e| map_sqlite_error("Insert LREC sync agent_run_task", e))?;
        }
    }
    Ok(())
}

pub(super) fn apply_agent_run_checkpoint_upsert_in_tx(
    tx: &Transaction<'_>,
    target_workspace_key: &str,
    target_run_id: &str,
    workspace_key: String,
    run_id: String,
    checkpoint_json: String,
    mtime_ms: i64,
) -> Result<(), DomainError> {
    if workspace_key != target_workspace_key || run_id != target_run_id {
        return Err(DomainError::InvalidData(format!(
            "AgentRunCheckpoint sync payload key mismatch: path expects '{target_workspace_key}/{target_run_id}', payload has '{workspace_key}/{run_id}'"
        )));
    }
    validate_json_str("agent_runs.checkpoint_json", &checkpoint_json)?;
    ensure_agent_run_placeholder_in_tx(tx, &workspace_key, &run_id, mtime_ms)?;
    exec(
        tx,
        "UPDATE agent_runs SET checkpoint_json = ?1 WHERE run_id = ?2",
        params![checkpoint_json, run_id],
        "Apply LREC sync agent_runs checkpoint",
    )?;
    Ok(())
}

pub(super) fn apply_agent_run_journal_delete_in_tx(
    tx: &Transaction<'_>,
    workspace_key: &str,
    run_id: &str,
) -> Result<(), DomainError> {
    let Some((scope_kind, scope_id, _)) = load_existing_run_scope_in_tx(tx, run_id)? else {
        return Ok(());
    };
    if scope_kind != "chat" || scope_id != workspace_key {
        return Ok(());
    }

    exec(
        tx,
        "DELETE FROM agent_run_events WHERE run_id = ?1",
        [run_id],
        "Delete LREC sync agent_run_events on journal delete",
    )?;

    if run_has_preserved_subdataset_data_in_tx(tx, run_id)? {
        exec(
            tx,
            "UPDATE agent_runs
             SET status = ?1,
                 raw_json = '{}',
                 summary_json = NULL
             WHERE run_id = ?2 AND scope_kind = 'chat' AND scope_id = ?3",
            params![DETACHED_STUB_STATUS, run_id, workspace_key],
            "Demote agent_run to detached_stub on journal delete",
        )?;
    } else {
        exec(
            tx,
            "DELETE FROM agent_runs WHERE run_id = ?1 AND scope_kind = 'chat' AND scope_id = ?2",
            params![run_id, workspace_key],
            "Delete LREC sync agent_run journal",
        )?;
    }
    Ok(())
}

pub(super) fn apply_agent_run_context_delete_in_tx(
    tx: &Transaction<'_>,
    workspace_key: &str,
    run_id: &str,
) -> Result<(), DomainError> {
    let Some((scope_kind, scope_id, _)) = load_existing_run_scope_in_tx(tx, run_id)? else {
        return Ok(());
    };
    if scope_kind != "chat" || scope_id != workspace_key {
        return Ok(());
    }

    exec(
        tx,
        "UPDATE agent_runs
         SET manifest_json = NULL,
             input_prompt_json = NULL,
             input_profile_json = NULL,
             input_persist_json = NULL
         WHERE run_id = ?1 AND scope_kind = 'chat' AND scope_id = ?2",
        params![run_id, workspace_key],
        "Delete LREC sync agent_run context columns",
    )?;
    exec(
        tx,
        "DELETE FROM agent_run_invocations WHERE run_id = ?1",
        [run_id],
        "Delete LREC sync agent_run_invocations",
    )?;
    cleanup_empty_detached_stub_in_tx(tx, workspace_key, run_id)?;
    Ok(())
}

pub(super) fn apply_agent_run_tasks_delete_in_tx(
    tx: &Transaction<'_>,
    workspace_key: &str,
    run_id: &str,
) -> Result<(), DomainError> {
    let Some((scope_kind, scope_id, _)) = load_existing_run_scope_in_tx(tx, run_id)? else {
        return Ok(());
    };
    if scope_kind != "chat" || scope_id != workspace_key {
        return Ok(());
    }

    exec(
        tx,
        "DELETE FROM agent_run_tasks WHERE run_id = ?1",
        [run_id],
        "Delete LREC sync agent_run_tasks",
    )?;
    cleanup_empty_detached_stub_in_tx(tx, workspace_key, run_id)?;
    Ok(())
}

pub(super) fn apply_agent_run_checkpoint_delete_in_tx(
    tx: &Transaction<'_>,
    workspace_key: &str,
    run_id: &str,
) -> Result<(), DomainError> {
    let Some((scope_kind, scope_id, _)) = load_existing_run_scope_in_tx(tx, run_id)? else {
        return Ok(());
    };
    if scope_kind != "chat" || scope_id != workspace_key {
        return Ok(());
    }

    exec(
        tx,
        "UPDATE agent_runs
         SET checkpoint_json = NULL
         WHERE run_id = ?1 AND scope_kind = 'chat' AND scope_id = ?2",
        params![run_id, workspace_key],
        "Delete LREC sync agent_run checkpoint",
    )?;
    cleanup_empty_detached_stub_in_tx(tx, workspace_key, run_id)?;
    Ok(())
}
