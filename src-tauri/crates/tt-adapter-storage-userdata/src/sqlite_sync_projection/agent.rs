use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use tt_adapter_storage_core::sqlite::rusqlite::{Connection, Transaction, params};
use tt_adapter_storage_core::sqlite::{exec, map_sqlite_error, query_optional};
use tt_domain::errors::DomainError;
use tt_domain::models::chat_state::{SceneWorkingSet, compute_chat_state_digest};
use tt_ports::sync::{SyncProjectedEntry, SyncProjectedFile};

use crate::sqlite_migration::{insert_agent_run_events_jsonl_in_tx, parse_agent_run_header_meta};

use super::meta_cache::{DOMAIN_CHAT_STATE, ProjectionScanCache};
use super::project::push_if_included;
use super::targets::AgentRunFileKind;
use super::{non_negative_ms, validate_utf8_json};

const TERMINAL_RUN_STATUS_SQL: &str = "('completed', 'partial_success', 'cancelled', 'failed')";

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncChatStateVersionDoc {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_state_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
    #[serde(default)]
    variables: serde_json::Map<String, serde_json::Value>,
    #[serde(default)]
    scene_working_set: SceneWorkingSet,
    #[serde(default)]
    created_at_ms: i64,
}

fn has_non_empty_chat_state_payload(vars_json: &str, scene_json: &str) -> bool {
    let vars_non_empty =
        serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(vars_json)
            .map(|m| !m.is_empty())
            .unwrap_or_else(|_| vars_json.trim() != "{}");
    if vars_non_empty {
        return true;
    }
    serde_json::from_str::<SceneWorkingSet>(scene_json)
        .map(|s| s != SceneWorkingSet::default())
        .unwrap_or_else(|_| scene_json.trim() != "{}")
}

#[allow(clippy::too_many_arguments)]
fn build_chat_state_version_bytes(
    workspace_key: &str,
    state_id: &str,
    parent_state_id: Option<String>,
    run_id: Option<String>,
    variables_json: &str,
    scene_working_set_json: &str,
    has_persist_manifest: bool,
    created_at_ms: i64,
) -> Result<Option<Vec<u8>>, DomainError> {
    let variables: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(variables_json).map_err(|e| {
            DomainError::InvalidData(format!(
                "Invalid variables_json in chat_state_versions ({workspace_key}/{state_id}): {e}"
            ))
        })?;
    let scene_working_set: SceneWorkingSet =
        serde_json::from_str(scene_working_set_json).map_err(|e| {
            DomainError::InvalidData(format!(
                "Invalid scene_working_set_json in chat_state_versions ({workspace_key}/{state_id}): {e}"
            ))
        })?;
    if has_persist_manifest
        && variables.is_empty()
        && scene_working_set == SceneWorkingSet::default()
    {
        return Ok(None);
    }
    let doc = SyncChatStateVersionDoc {
        parent_state_id,
        run_id,
        variables,
        scene_working_set,
        created_at_ms,
    };
    let bytes = serde_json::to_vec(&doc).map_err(|e| {
        DomainError::InternalError(format!(
            "Serialize chat_state_version {workspace_key}/{state_id}: {e}"
        ))
    })?;
    Ok(Some(bytes))
}

pub(super) fn project_chat_agent_runs(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let sql = format!(
        "SELECT run_id, scope_id, updated_at_ms, raw_json,
                checkpoint_json, manifest_json, input_prompt_json,
                input_profile_json, input_persist_json
         FROM agent_runs
         WHERE scope_kind = 'chat'
           AND status IN {TERMINAL_RUN_STATUS_SQL}
         ORDER BY scope_id ASC, run_id ASC"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| map_sqlite_error("Prepare project agent_runs", e))?;
    let mut events_stmt = conn
        .prepare("SELECT raw_json FROM agent_run_events WHERE run_id = ?1 ORDER BY seq ASC")
        .map_err(|e| map_sqlite_error("Prepare project agent_run_events", e))?;
    let mut inv_stmt = conn
        .prepare(
            "SELECT invocation_id, raw_json FROM agent_run_invocations WHERE run_id = ?1 ORDER BY invocation_id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project agent_run_invocations", e))?;
    let mut task_stmt = conn
        .prepare(
            "SELECT task_id, raw_json FROM agent_run_tasks WHERE run_id = ?1 ORDER BY task_id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project agent_run_tasks", e))?;

    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query project agent_runs", e))?;

    for row in rows {
        let (
            run_id,
            ws,
            updated_at_ms,
            raw_json,
            checkpoint_json,
            manifest_json,
            input_prompt_json,
            input_profile_json,
            input_persist_json,
        ) = row.map_err(|e| map_sqlite_error("Read project agent_run", e))?;
        let mtime = non_negative_ms(updated_at_ms);
        let run_prefix = format!("_tauritavern/agent-workspaces/chats/{ws}/runs/{run_id}");
        let run_path = format!("{run_prefix}/run.json");
        let index_path = format!("_tauritavern/agent-workspaces/index/runs/{run_id}.json");
        // Skip synthetic child-only placeholder rows (`{}`); otherwise project the canonical
        // `AgentRun` JSON to both `run.json` and `index/runs/{run_id}.json` (not `summary_json`).
        let (run_opt, index_opt) = if raw_json == "{}" {
            (None, None)
        } else {
            match (include_path(&run_path), include_path(&index_path)) {
                (true, true) => (Some(raw_json.clone()), Some(raw_json)),
                (true, false) => (Some(raw_json), None),
                (false, true) => (None, Some(raw_json)),
                (false, false) => (None, None),
            }
        };

        for (rel_path, opt_raw) in [
            (run_path, run_opt),
            (index_path, index_opt),
            (
                format!("{run_prefix}/checkpoints/latest.json"),
                checkpoint_json,
            ),
            (format!("{run_prefix}/manifest.json"), manifest_json),
            (
                format!("{run_prefix}/input/prompt_snapshot.json"),
                input_prompt_json,
            ),
            (
                format!("{run_prefix}/input/resolved_profile.json"),
                input_profile_json,
            ),
            (
                format!("{run_prefix}/input/persist_snapshot.json"),
                input_persist_json,
            ),
        ] {
            if let Some(raw) = opt_raw {
                push_if_included(
                    files,
                    include_path,
                    rel_path,
                    raw.into_bytes(),
                    updated_at_ms,
                );
            }
        }

        let events_path = format!("{run_prefix}/events.jsonl");
        if include_path(&events_path) {
            let mut out = String::new();
            let ev_rows = events_stmt
                .query_map([&run_id], |r| r.get::<_, String>(0))
                .map_err(|e| map_sqlite_error("Query project agent_run_events", e))?;
            for ev in ev_rows {
                let line = ev.map_err(|e| map_sqlite_error("Read project agent_run_event", e))?;
                out.push_str(&line);
                out.push('\n');
            }
            if !out.is_empty() {
                files.push(SyncProjectedFile {
                    relative_path: events_path,
                    bytes: out.into_bytes(),
                    modified_ms: mtime,
                });
            }
        }

        for (sub_dir, child_stmt, label) in [
            ("invocations", &mut inv_stmt, "agent_run_invocation"),
            ("tasks", &mut task_stmt, "agent_run_task"),
        ] {
            if !include_path(&format!("{run_prefix}/{sub_dir}/_probe.json")) {
                continue;
            }
            let child_rows = child_stmt
                .query_map([&run_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(|e| map_sqlite_error(&format!("Query project {label}s"), e))?;
            for child in child_rows {
                let (child_id, raw) =
                    child.map_err(|e| map_sqlite_error(&format!("Read project {label}"), e))?;
                push_if_included(
                    files,
                    include_path,
                    format!("{run_prefix}/{sub_dir}/{child_id}.json"),
                    raw.into_bytes(),
                    updated_at_ms,
                );
            }
        }
    }
    Ok(())
}

pub(super) fn project_agent_persistent_state_manifests(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT workspace_key, state_id, persist_manifest_json, created_at_ms
             FROM chat_state_versions
             WHERE persist_manifest_json IS NOT NULL
             ORDER BY workspace_key ASC, state_id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project chat_state_versions manifests", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query project chat_state_versions manifests", e))?;
    for row in rows {
        let (workspace_key, state_id, raw_json, created_at_ms) =
            row.map_err(|e| map_sqlite_error("Read project chat_state_version manifest", e))?;
        push_if_included(
            files,
            include_path,
            format!(
                "_tauritavern/agent-workspaces/chats/{workspace_key}/persistent-states/{state_id}/manifest.json"
            ),
            raw_json.into_bytes(),
            created_at_ms,
        );
    }
    Ok(())
}

pub(super) fn project_chat_state_versions(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT workspace_key, state_id, parent_state_id, run_id,
                    variables_json, scene_working_set_json, persist_manifest_json, created_at_ms
             FROM chat_state_versions
             ORDER BY workspace_key ASC, state_id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project chat_state_versions state", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, i64>(7)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query project chat_state_versions state", e))?;
    for row in rows {
        let (
            workspace_key,
            state_id,
            parent_state_id,
            run_id,
            variables_json,
            scene_working_set_json,
            persist_manifest_json,
            created_at_ms,
        ) = row.map_err(|e| map_sqlite_error("Read project chat_state_version state", e))?;
        let rel_path = format!(
            "_tauritavern/agent-workspaces/chats/{workspace_key}/persistent-states/{state_id}/state.json"
        );
        if !include_path(&rel_path) {
            continue;
        }
        if let Some(bytes) = build_chat_state_version_bytes(
            &workspace_key,
            &state_id,
            parent_state_id,
            run_id,
            &variables_json,
            &scene_working_set_json,
            persist_manifest_json.is_some(),
            created_at_ms,
        )? {
            files.push(SyncProjectedFile {
                relative_path: rel_path,
                bytes,
                modified_ms: non_negative_ms(created_at_ms),
            });
        }
    }
    Ok(())
}

pub(super) fn scan_chat_agent_runs_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    entries_out: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    let sql = format!(
        "SELECT run_id, scope_id, updated_at_ms,
                CASE WHEN raw_json = '{{}}' THEN NULL ELSE LENGTH(CAST(raw_json AS BLOB)) END,
                LENGTH(CAST(checkpoint_json AS BLOB)),
                LENGTH(CAST(manifest_json AS BLOB)),
                LENGTH(CAST(input_prompt_json AS BLOB)),
                LENGTH(CAST(input_profile_json AS BLOB)),
                LENGTH(CAST(input_persist_json AS BLOB))
         FROM agent_runs
         WHERE scope_kind = 'chat'
           AND status IN {TERMINAL_RUN_STATUS_SQL}
         ORDER BY scope_id ASC, run_id ASC"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| map_sqlite_error("Prepare scan agent_runs metadata", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, Option<i64>>(6)?,
                r.get::<_, Option<i64>>(7)?,
                r.get::<_, Option<i64>>(8)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query scan agent_runs metadata", e))?;

    let mut terminal_runs = HashMap::<String, (String, u64)>::new();
    let mut push_meta = |rel_path: String, size_opt: Option<i64>, mtime: u64| {
        if let Some(size) = size_opt
            && include_path(&rel_path)
        {
            entries_out.push(SyncProjectedEntry {
                relative_path: rel_path,
                size_bytes: size.max(0) as u64,
                modified_ms: mtime,
            });
        }
    };

    for row in rows {
        let (
            run_id,
            ws,
            updated_at_ms,
            raw_len,
            checkpoint_len,
            manifest_len,
            prompt_len,
            profile_len,
            persist_len,
        ) = row.map_err(|e| map_sqlite_error("Read scan agent_run metadata", e))?;
        let mtime = non_negative_ms(updated_at_ms);
        let run_prefix = format!("_tauritavern/agent-workspaces/chats/{ws}/runs/{run_id}");
        push_meta(format!("{run_prefix}/run.json"), raw_len, mtime);
        push_meta(
            format!("_tauritavern/agent-workspaces/index/runs/{run_id}.json"),
            raw_len,
            mtime,
        );
        push_meta(
            format!("{run_prefix}/checkpoints/latest.json"),
            checkpoint_len,
            mtime,
        );
        push_meta(format!("{run_prefix}/manifest.json"), manifest_len, mtime);
        push_meta(
            format!("{run_prefix}/input/prompt_snapshot.json"),
            prompt_len,
            mtime,
        );
        push_meta(
            format!("{run_prefix}/input/resolved_profile.json"),
            profile_len,
            mtime,
        );
        push_meta(
            format!("{run_prefix}/input/persist_snapshot.json"),
            persist_len,
            mtime,
        );
        terminal_runs.insert(run_id, (run_prefix, mtime));
    }

    if terminal_runs.is_empty() {
        return Ok(());
    }

    if include_path("_tauritavern/agent-workspaces/chats/_w/runs/_r/events.jsonl") {
        let mut ev_stmt = conn
            .prepare(
                "SELECT run_id, SUM(LENGTH(CAST(raw_json AS BLOB)) + 1)
                 FROM agent_run_events
                 GROUP BY run_id",
            )
            .map_err(|e| map_sqlite_error("Prepare scan agent_run_events metadata", e))?;
        let ev_rows = ev_stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .map_err(|e| map_sqlite_error("Query scan agent_run_events metadata", e))?;
        for row in ev_rows {
            let (run_id, total_bytes) =
                row.map_err(|e| map_sqlite_error("Read scan agent_run_events metadata", e))?;
            if total_bytes > 0
                && let Some((run_prefix, mtime)) = terminal_runs.get(&run_id)
            {
                let rel_path = format!("{run_prefix}/events.jsonl");
                if include_path(&rel_path) {
                    entries_out.push(SyncProjectedEntry {
                        relative_path: rel_path,
                        size_bytes: total_bytes as u64,
                        modified_ms: *mtime,
                    });
                }
            }
        }
    }

    for (sub_dir, table, id_col) in [
        ("invocations", "agent_run_invocations", "invocation_id"),
        ("tasks", "agent_run_tasks", "task_id"),
    ] {
        if !include_path(&format!(
            "_tauritavern/agent-workspaces/chats/_w/runs/_r/{sub_dir}/_id.json"
        )) {
            continue;
        }
        let child_sql = format!(
            "SELECT run_id, {id_col}, LENGTH(CAST(raw_json AS BLOB))
             FROM {table}
             ORDER BY run_id ASC, {id_col} ASC"
        );
        let mut child_stmt = conn
            .prepare(&child_sql)
            .map_err(|e| map_sqlite_error(&format!("Prepare scan {table} metadata"), e))?;
        let child_rows = child_stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })
            .map_err(|e| map_sqlite_error(&format!("Query scan {table} metadata"), e))?;
        for row in child_rows {
            let (run_id, child_id, size_bytes) =
                row.map_err(|e| map_sqlite_error(&format!("Read scan {table} metadata"), e))?;
            if let Some((run_prefix, mtime)) = terminal_runs.get(&run_id) {
                let rel_path = format!("{run_prefix}/{sub_dir}/{child_id}.json");
                if include_path(&rel_path) {
                    entries_out.push(SyncProjectedEntry {
                        relative_path: rel_path,
                        size_bytes: size_bytes.max(0) as u64,
                        modified_ms: *mtime,
                    });
                }
            }
        }
    }

    Ok(())
}

pub(super) fn read_agent_run_index_file(
    conn: &Connection,
    run_id: &str,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    let sql = format!(
        "SELECT raw_json, updated_at_ms
         FROM agent_runs
         WHERE run_id = ?1
           AND scope_kind = 'chat'
           AND status IN {TERMINAL_RUN_STATUS_SQL}
           AND raw_json != '{{}}'"
    );
    Ok(query_optional(
        conn,
        &sql,
        [run_id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        "Read projected agent_run index",
    )?
    .map(|(raw, mtime)| SyncProjectedFile {
        relative_path: format!("_tauritavern/agent-workspaces/index/runs/{run_id}.json"),
        bytes: raw.into_bytes(),
        modified_ms: non_negative_ms(mtime),
    }))
}

pub(super) fn read_agent_run_file(
    conn: &Connection,
    relative_path: &str,
    workspace_key: &str,
    run_id: &str,
    kind: &AgentRunFileKind<'_>,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    let exists_sql = format!(
        "SELECT updated_at_ms, raw_json
         FROM agent_runs
         WHERE run_id = ?1
           AND scope_kind = 'chat'
           AND scope_id = ?2
           AND status IN {TERMINAL_RUN_STATUS_SQL}"
    );
    let Some((updated_at_ms, raw_json)) = query_optional(
        conn,
        &exists_sql,
        params![run_id, workspace_key],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        "Read projected agent_run parent",
    )?
    else {
        return Ok(None);
    };
    let modified_ms = non_negative_ms(updated_at_ms);

    match kind {
        AgentRunFileKind::RunJson => {
            if raw_json == "{}" {
                return Ok(None);
            }
            Ok(Some(SyncProjectedFile {
                relative_path: relative_path.to_owned(),
                bytes: raw_json.into_bytes(),
                modified_ms,
            }))
        }
        AgentRunFileKind::EventsJsonl => {
            let mut stmt = conn
                .prepare("SELECT raw_json FROM agent_run_events WHERE run_id = ?1 ORDER BY seq ASC")
                .map_err(|e| map_sqlite_error("Prepare read projected agent_run_events", e))?;
            let rows = stmt
                .query_map([run_id], |r| r.get::<_, String>(0))
                .map_err(|e| map_sqlite_error("Query read projected agent_run_events", e))?;
            let mut out = String::new();
            for row in rows {
                let line =
                    row.map_err(|e| map_sqlite_error("Read projected agent_run_event", e))?;
                out.push_str(&line);
                out.push('\n');
            }
            if out.is_empty() {
                return Ok(None);
            }
            Ok(Some(SyncProjectedFile {
                relative_path: relative_path.to_owned(),
                bytes: out.into_bytes(),
                modified_ms,
            }))
        }
        _ => {
            if let Some((col, label)) = kind.column() {
                let sql = format!("SELECT {col} FROM agent_runs WHERE run_id = ?1");
                let raw: Option<String> = query_optional(
                    conn,
                    &sql,
                    [run_id],
                    |r| r.get::<_, Option<String>>(0),
                    &format!("Read projected agent_run {label}"),
                )?
                .flatten();
                return Ok(raw.map(|text| SyncProjectedFile {
                    relative_path: relative_path.to_owned(),
                    bytes: text.into_bytes(),
                    modified_ms,
                }));
            }
            if let Some((table, id_col, child_id, label)) = kind.child_table() {
                let sql =
                    format!("SELECT raw_json FROM {table} WHERE run_id = ?1 AND {id_col} = ?2");
                let raw = query_optional(
                    conn,
                    &sql,
                    params![run_id, child_id],
                    |r| r.get::<_, String>(0),
                    &format!("Read projected {label}"),
                )?;
                return Ok(raw.map(|text| SyncProjectedFile {
                    relative_path: relative_path.to_owned(),
                    bytes: text.into_bytes(),
                    modified_ms,
                }));
            }
            Ok(None)
        }
    }
}

pub(super) fn scan_agent_persistent_state_manifests_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    entries_out: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT workspace_key, state_id, LENGTH(CAST(persist_manifest_json AS BLOB)), created_at_ms
             FROM chat_state_versions
             WHERE persist_manifest_json IS NOT NULL
             ORDER BY workspace_key ASC, state_id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare scan chat_state_versions manifests metadata", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query scan chat_state_versions manifests metadata", e))?;
    for row in rows {
        let (workspace_key, state_id, size_bytes, created_at_ms) =
            row.map_err(|e| map_sqlite_error("Read scan chat_state_version manifest metadata", e))?;
        let rel_path = format!(
            "_tauritavern/agent-workspaces/chats/{workspace_key}/persistent-states/{state_id}/manifest.json"
        );
        if include_path(&rel_path) {
            entries_out.push(SyncProjectedEntry {
                relative_path: rel_path,
                size_bytes: size_bytes.max(0) as u64,
                modified_ms: non_negative_ms(created_at_ms),
            });
        }
    }
    Ok(())
}

pub(super) fn read_agent_persistent_state_manifest_file(
    conn: &Connection,
    workspace_key: &str,
    state_id: &str,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    Ok(query_optional(
        conn,
        "SELECT persist_manifest_json, created_at_ms
         FROM chat_state_versions
         WHERE workspace_key = ?1 AND state_id = ?2 AND persist_manifest_json IS NOT NULL",
        params![workspace_key, state_id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        "Read projected chat_state_version manifest",
    )?
    .map(|(raw, created_at_ms)| SyncProjectedFile {
        relative_path: format!(
            "_tauritavern/agent-workspaces/chats/{workspace_key}/persistent-states/{state_id}/manifest.json"
        ),
        bytes: raw.into_bytes(),
        modified_ms: non_negative_ms(created_at_ms),
    }))
}

pub(super) fn scan_chat_state_versions_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    cache: &mut ProjectionScanCache,
    entries_out: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT workspace_key, state_id, parent_state_id, run_id,
                    content_digest, persist_manifest_json IS NOT NULL, created_at_ms,
                    LENGTH(CAST(variables_json AS BLOB)),
                    LENGTH(CAST(scene_working_set_json AS BLOB))
             FROM chat_state_versions
             ORDER BY workspace_key ASC, state_id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare scan chat_state_versions state metadata", e))?;
    let mut payload_stmt = conn
        .prepare(
            "SELECT variables_json, scene_working_set_json
             FROM chat_state_versions
             WHERE workspace_key = ?1 AND state_id = ?2",
        )
        .map_err(|e| map_sqlite_error("Prepare scan chat_state_versions payload fallback", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, bool>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, i64>(8)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query scan chat_state_versions state metadata", e))?;
    for row in rows {
        let (
            workspace_key,
            state_id,
            parent_state_id,
            run_id,
            content_digest,
            has_persist_manifest,
            created_at_ms,
            vars_len,
            scene_len,
        ) = row.map_err(|e| map_sqlite_error("Read scan chat_state_version state metadata", e))?;
        let rel_path = format!(
            "_tauritavern/agent-workspaces/chats/{workspace_key}/persistent-states/{state_id}/state.json"
        );
        if !include_path(&rel_path) {
            continue;
        }
        let fingerprint = format!(
            "cs:v1:{}:{}:{content_digest}:{}:{created_at_ms}:{vars_len}:{scene_len}",
            parent_state_id.as_deref().unwrap_or(""),
            run_id.as_deref().unwrap_or(""),
            u8::from(has_persist_manifest),
        );
        if let Some(hit) = cache.lookup(&rel_path, &fingerprint) {
            if !hit.is_omitted {
                entries_out.push(SyncProjectedEntry {
                    relative_path: rel_path,
                    size_bytes: hit.projected_size,
                    modified_ms: non_negative_ms(created_at_ms),
                });
            }
            continue;
        }
        let (variables_json, scene_working_set_json): (String, String) = payload_stmt
            .query_row(params![&workspace_key, &state_id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .map_err(|e| map_sqlite_error("Read chat_state_version payload on cache miss", e))?;
        let scope_key = format!("{workspace_key}/{state_id}");
        if let Some(bytes) = build_chat_state_version_bytes(
            &workspace_key,
            &state_id,
            parent_state_id,
            run_id,
            &variables_json,
            &scene_working_set_json,
            has_persist_manifest,
            created_at_ms,
        )? {
            let size_bytes = bytes.len() as u64;
            cache.record_computed(
                rel_path.clone(),
                DOMAIN_CHAT_STATE,
                scope_key,
                fingerprint,
                &bytes,
            );
            entries_out.push(SyncProjectedEntry {
                relative_path: rel_path,
                size_bytes,
                modified_ms: non_negative_ms(created_at_ms),
            });
        } else {
            cache.record_omitted(rel_path, DOMAIN_CHAT_STATE, scope_key, fingerprint);
        }
    }
    Ok(())
}

pub(super) fn read_chat_state_version_file(
    conn: &Connection,
    workspace_key: &str,
    state_id: &str,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    let Some((
        parent_state_id,
        run_id,
        variables_json,
        scene_working_set_json,
        has_persist_manifest,
        created_at_ms,
    )) = query_optional(
        conn,
        "SELECT parent_state_id, run_id, variables_json, scene_working_set_json,
                persist_manifest_json IS NOT NULL, created_at_ms
         FROM chat_state_versions
         WHERE workspace_key = ?1 AND state_id = ?2",
        params![workspace_key, state_id],
        |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, bool>(4)?,
                r.get::<_, i64>(5)?,
            ))
        },
        "Read projected chat_state_version state",
    )?
    else {
        return Ok(None);
    };
    let Some(bytes) = build_chat_state_version_bytes(
        workspace_key,
        state_id,
        parent_state_id,
        run_id,
        &variables_json,
        &scene_working_set_json,
        has_persist_manifest,
        created_at_ms,
    )?
    else {
        return Ok(None);
    };
    Ok(Some(SyncProjectedFile {
        relative_path: format!(
            "_tauritavern/agent-workspaces/chats/{workspace_key}/persistent-states/{state_id}/state.json"
        ),
        bytes,
        modified_ms: non_negative_ms(created_at_ms),
    }))
}

fn ensure_agent_run_placeholder_in_tx(
    tx: &Transaction<'_>,
    workspace_key: &str,
    run_id: &str,
    mtime_ms: i64,
) -> Result<(), DomainError> {
    tx.execute(
        "INSERT OR IGNORE INTO agent_runs (
            run_id, scope_kind, scope_id, session_id, status,
            created_at_ms, updated_at_ms, raw_json
         ) VALUES (?1, 'chat', ?2, NULL, 'unknown', ?3, ?3, '{}')",
        params![run_id, workspace_key, mtime_ms],
    )
    .map_err(|e| map_sqlite_error("Ensure agent_run placeholder", e))?;
    Ok(())
}

pub(super) fn apply_agent_run_upsert_in_tx(
    tx: &Transaction<'_>,
    relative_path: &str,
    workspace_key: &str,
    run_id: &str,
    kind: AgentRunFileKind<'_>,
    bytes: &[u8],
    mtime_ms: i64,
) -> Result<(), DomainError> {
    match kind {
        AgentRunFileKind::RunJson => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            let (status, created_at_ms, updated_at_ms) =
                parse_agent_run_header_meta(&raw, mtime_ms, relative_path)?;
            exec(
                tx,
                "INSERT INTO agent_runs (
                    run_id, scope_kind, scope_id, session_id, status,
                    created_at_ms, updated_at_ms, raw_json
                 ) VALUES (?1, 'chat', ?2, NULL, ?3, ?4, ?5, ?6)
                 ON CONFLICT(run_id) DO UPDATE SET
                    scope_kind = 'chat',
                    scope_id = excluded.scope_id,
                    status = excluded.status,
                    created_at_ms = CASE
                        WHEN agent_runs.raw_json = '{}' THEN excluded.created_at_ms
                        ELSE agent_runs.created_at_ms
                    END,
                    updated_at_ms = excluded.updated_at_ms,
                    raw_json = excluded.raw_json,
                    summary_json = NULL",
                params![
                    run_id,
                    workspace_key,
                    status,
                    created_at_ms,
                    updated_at_ms,
                    raw
                ],
                "Apply sync agent_run",
            )?;
        }
        AgentRunFileKind::EventsJsonl => {
            ensure_agent_run_placeholder_in_tx(tx, workspace_key, run_id, mtime_ms)?;
            let text = std::str::from_utf8(bytes).map_err(|e| {
                DomainError::InvalidData(format!("Sync events {relative_path} not UTF-8: {e}"))
            })?;
            exec(
                tx,
                "DELETE FROM agent_run_events WHERE run_id = ?1",
                [run_id],
                "Clear agent_run_events",
            )?;
            let _ = insert_agent_run_events_jsonl_in_tx(tx, run_id, text, relative_path)?;
            exec(
                tx,
                "UPDATE agent_runs SET summary_json = NULL WHERE run_id = ?1",
                [run_id],
                "Clear stale agent_run summary_json",
            )?;
        }
        other @ (AgentRunFileKind::ManifestJson
        | AgentRunFileKind::CheckpointLatest
        | AgentRunFileKind::InputPrompt
        | AgentRunFileKind::InputProfile
        | AgentRunFileKind::InputPersist
        | AgentRunFileKind::Invocation(_)
        | AgentRunFileKind::Task(_)) => {
            ensure_agent_run_placeholder_in_tx(tx, workspace_key, run_id, mtime_ms)?;
            let raw = validate_utf8_json(relative_path, bytes)?;
            if let Some((col, label)) = other.column() {
                exec(
                    tx,
                    &format!("UPDATE agent_runs SET {col} = ?1 WHERE run_id = ?2"),
                    params![raw, run_id],
                    &format!("Apply sync agent_run {label}"),
                )?;
            } else if let Some((table, id_col, child_id, label)) = other.child_table() {
                exec(
                    tx,
                    &format!(
                        "INSERT OR REPLACE INTO {table} (run_id, {id_col}, raw_json) VALUES (?1, ?2, ?3)"
                    ),
                    params![run_id, child_id, raw],
                    &format!("Apply sync {label}"),
                )?;
            }
        }
    }
    Ok(())
}

pub(super) fn apply_agent_run_delete_in_tx(
    tx: &Transaction<'_>,
    run_id: &str,
    kind: AgentRunFileKind<'_>,
) -> Result<(), DomainError> {
    match kind {
        AgentRunFileKind::RunJson => {
            tx.execute("DELETE FROM agent_runs WHERE run_id = ?1", [run_id])
                .map_err(|e| map_sqlite_error("Delete sync agent_run", e))?;
        }
        AgentRunFileKind::EventsJsonl => {
            tx.execute("DELETE FROM agent_run_events WHERE run_id = ?1", [run_id])
                .map_err(|e| map_sqlite_error("Delete sync agent_run_events", e))?;
            exec(
                tx,
                "UPDATE agent_runs SET summary_json = NULL WHERE run_id = ?1",
                [run_id],
                "Clear stale agent_run summary_json",
            )?;
        }
        other @ (AgentRunFileKind::ManifestJson
        | AgentRunFileKind::CheckpointLatest
        | AgentRunFileKind::InputPrompt
        | AgentRunFileKind::InputProfile
        | AgentRunFileKind::InputPersist
        | AgentRunFileKind::Invocation(_)
        | AgentRunFileKind::Task(_)) => {
            if let Some((col, label)) = other.column() {
                exec(
                    tx,
                    &format!("UPDATE agent_runs SET {col} = NULL WHERE run_id = ?1"),
                    [run_id],
                    &format!("Delete sync agent_run {label}"),
                )?;
            } else if let Some((table, id_col, child_id, label)) = other.child_table() {
                exec(
                    tx,
                    &format!("DELETE FROM {table} WHERE run_id = ?1 AND {id_col} = ?2"),
                    params![run_id, child_id],
                    &format!("Delete sync {label}"),
                )?;
            }
        }
    }
    Ok(())
}

pub(super) fn apply_agent_persistent_state_manifest_upsert_in_tx(
    tx: &Transaction<'_>,
    relative_path: &str,
    workspace_key: &str,
    state_id: &str,
    bytes: &[u8],
    mtime_ms: i64,
) -> Result<(), DomainError> {
    let raw = validate_utf8_json(relative_path, bytes)?;
    let parsed: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| DomainError::InvalidData(format!("Invalid sync persistent manifest: {e}")))?;
    let manifest_parent = parsed
        .get("baseStateId")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let manifest_run_id = parsed
        .get("runId")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    struct ExistingChatStateRow {
        parent_state_id: Option<String>,
        run_id: Option<String>,
        variables_json: String,
        scene_working_set_json: String,
        created_at_ms: i64,
    }
    let existing = query_optional(
        tx,
        "SELECT parent_state_id, run_id, variables_json, scene_working_set_json, created_at_ms
         FROM chat_state_versions
         WHERE workspace_key = ?1 AND state_id = ?2",
        params![workspace_key, state_id],
        |r| {
            Ok(ExistingChatStateRow {
                parent_state_id: r.get(0)?,
                run_id: r.get(1)?,
                variables_json: r.get(2)?,
                scene_working_set_json: r.get(3)?,
                created_at_ms: r.get(4)?,
            })
        },
        "Read existing chat_state_version during sync",
    )?;
    let (existing_parent, existing_run, vars_json, scene_json, created_at_ms) = match existing {
        Some(row) => (
            row.parent_state_id,
            row.run_id,
            row.variables_json,
            row.scene_working_set_json,
            row.created_at_ms,
        ),
        None => (None, None, "{}".to_string(), "{}".to_string(), mtime_ms),
    };
    let parent_state_id = manifest_parent.or(existing_parent);
    let run_id = manifest_run_id.or(existing_run);
    let digest = compute_chat_state_digest(&vars_json, &scene_json, Some(&raw));
    exec(
        tx,
        "INSERT OR REPLACE INTO chat_state_versions
            (workspace_key, state_id, parent_state_id, run_id,
             variables_json, scene_working_set_json, persist_manifest_json,
             content_digest, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            workspace_key,
            state_id,
            parent_state_id,
            run_id,
            vars_json,
            scene_json,
            raw,
            digest,
            created_at_ms
        ],
        "Apply sync chat_state_version manifest",
    )?;
    Ok(())
}

pub(super) fn apply_agent_chat_state_version_upsert_in_tx(
    tx: &Transaction<'_>,
    relative_path: &str,
    workspace_key: &str,
    state_id: &str,
    bytes: &[u8],
    mtime_ms: i64,
) -> Result<(), DomainError> {
    let raw = validate_utf8_json(relative_path, bytes)?;
    let doc: SyncChatStateVersionDoc = serde_json::from_str(&raw)
        .map_err(|e| DomainError::InvalidData(format!("Invalid sync chat state version: {e}")))?;
    let vars_json = serde_json::to_string(&doc.variables).map_err(|e| {
        DomainError::InternalError(format!("Serialize sync chat state variables: {e}"))
    })?;
    let scene_json = serde_json::to_string(&doc.scene_working_set).map_err(|e| {
        DomainError::InternalError(format!("Serialize sync scene working set: {e}"))
    })?;
    let existing: Option<(Option<String>, Option<String>, Option<String>)> = query_optional(
        tx,
        "SELECT parent_state_id, run_id, persist_manifest_json
         FROM chat_state_versions
         WHERE workspace_key = ?1 AND state_id = ?2",
        params![workspace_key, state_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        "Read existing chat_state_version manifest during state sync",
    )?;
    let (existing_parent, existing_run, existing_manifest) = existing.unwrap_or((None, None, None));
    let parent_state_id = doc
        .parent_state_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or(existing_parent);
    let run_id = doc
        .run_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or(existing_run);
    let created_at_ms = if doc.created_at_ms > 0 {
        doc.created_at_ms
    } else {
        mtime_ms
    };
    let digest = compute_chat_state_digest(&vars_json, &scene_json, existing_manifest.as_deref());
    exec(
        tx,
        "INSERT OR REPLACE INTO chat_state_versions
            (workspace_key, state_id, parent_state_id, run_id,
             variables_json, scene_working_set_json, persist_manifest_json,
             content_digest, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            workspace_key,
            state_id,
            parent_state_id,
            run_id,
            vars_json,
            scene_json,
            existing_manifest,
            digest,
            created_at_ms
        ],
        "Apply sync chat_state_version state",
    )?;
    Ok(())
}

pub(super) fn apply_agent_persistent_state_manifest_delete_in_tx(
    tx: &Transaction<'_>,
    workspace_key: &str,
    state_id: &str,
) -> Result<(), DomainError> {
    let existing: Option<(String, String)> = query_optional(
        tx,
        "SELECT variables_json, scene_working_set_json
         FROM chat_state_versions
         WHERE workspace_key = ?1 AND state_id = ?2",
        params![workspace_key, state_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
        "Read chat_state_version before deleting manifest",
    )?;
    if let Some((vars_json, scene_json)) = existing {
        if has_non_empty_chat_state_payload(&vars_json, &scene_json) {
            let digest = compute_chat_state_digest(&vars_json, &scene_json, None);
            exec(
                tx,
                "UPDATE chat_state_versions
                 SET persist_manifest_json = NULL, content_digest = ?3
                 WHERE workspace_key = ?1 AND state_id = ?2",
                params![workspace_key, state_id, digest],
                "Clear sync chat_state_version manifest",
            )?;
        } else {
            exec(
                tx,
                "DELETE FROM chat_state_versions
                 WHERE workspace_key = ?1 AND state_id = ?2",
                params![workspace_key, state_id],
                "Delete sync chat_state_version",
            )?;
        }
    }
    Ok(())
}

pub(super) fn apply_agent_chat_state_version_delete_in_tx(
    tx: &Transaction<'_>,
    workspace_key: &str,
    state_id: &str,
) -> Result<(), DomainError> {
    let existing_manifest: Option<Option<String>> = query_optional(
        tx,
        "SELECT persist_manifest_json
         FROM chat_state_versions
         WHERE workspace_key = ?1 AND state_id = ?2",
        params![workspace_key, state_id],
        |r| r.get(0),
        "Read chat_state_version before deleting state",
    )?;
    if let Some(Some(manifest)) = existing_manifest {
        let digest = compute_chat_state_digest("{}", "{}", Some(&manifest));
        exec(
            tx,
            "UPDATE chat_state_versions
             SET variables_json = '{}', scene_working_set_json = '{}', content_digest = ?3
             WHERE workspace_key = ?1 AND state_id = ?2",
            params![workspace_key, state_id, digest],
            "Clear sync chat_state_version state payload",
        )?;
    } else {
        exec(
            tx,
            "DELETE FROM chat_state_versions
             WHERE workspace_key = ?1 AND state_id = ?2",
            params![workspace_key, state_id],
            "Delete sync chat_state_version",
        )?;
    }
    Ok(())
}
