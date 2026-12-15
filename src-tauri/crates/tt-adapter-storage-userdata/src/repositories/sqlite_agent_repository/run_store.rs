use std::path::{Path, PathBuf};

use async_trait::async_trait;
use chrono::Utc;
use serde_json::Value;
use tokio::fs;
use uuid::Uuid;

use tt_adapter_storage_core::sqlite::map_sqlite_error;
use tt_adapter_storage_core::sqlite::rusqlite::{OptionalExtension, params, types::ValueRef};
use tt_contracts::agent_run_record::canonicalize_agent_run_record;
use tt_domain::errors::DomainError;
use tt_domain::models::agent::storage::AgentRunStorageClass;
use tt_domain::models::agent::{
    AgentRun, AgentRunEvent, AgentRunEventLevel, AgentRunSummaryProjection,
};
use tt_ports::repositories::agent_run_repository::{
    AgentRunEventReadQuery, AgentRunListCursor, AgentRunListQuery, AgentRunRepository,
    AgentRunStorageEntryStats, AgentRunStorageStats, event_belongs_to_invocation,
};

use super::{SqliteAgentRepository, validate_segment};

fn parse_run_json(run_id: &str, raw_json: &str) -> Result<AgentRun, DomainError> {
    let mut value: Value = serde_json::from_str(raw_json).map_err(|error| {
        DomainError::InvalidData(format!("Invalid agent run record {run_id}: {error}"))
    })?;
    canonicalize_agent_run_record(&mut value).map_err(|error| {
        DomainError::InvalidData(format!("Invalid agent run record {run_id}: {error}"))
    })?;
    serde_json::from_value(value).map_err(|error| {
        DomainError::InvalidData(format!("Invalid agent run record {run_id}: {error}"))
    })
}

fn run_scope_fields(run: &AgentRun) -> (&'static str, String, Option<String>) {
    match run.target.session_id() {
        Some(session_id) => (
            "session",
            session_id.to_owned(),
            Some(session_id.to_owned()),
        ),
        None => ("chat", run.workspace_id.clone(), None),
    }
}

fn run_status_str(run: &AgentRun) -> String {
    serde_json::to_value(run.status)
        .ok()
        .and_then(|v| v.as_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| format!("{:?}", run.status).to_lowercase())
}

fn extract_event_invocation_id(payload: &Value) -> Option<String> {
    payload
        .pointer("/eventScope/invocationId")
        .or_else(|| payload.get("invocationId"))
        .or_else(|| payload.get("invocation_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

#[async_trait]
impl AgentRunRepository for SqliteAgentRepository {
    async fn create_run(&self, run: &AgentRun) -> Result<(), DomainError> {
        let run_dir = self.run_dir(run)?;
        fs::create_dir_all(&run_dir).await.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to create agent run directory {}: {}",
                run_dir.display(),
                error
            ))
        })?;

        let (scope_kind, scope_id, session_id) = run_scope_fields(run);
        let status = run_status_str(run);
        let created_at_ms = run.created_at.timestamp_millis();
        let updated_at_ms = run.updated_at.timestamp_millis();
        let raw_json = serde_json::to_string(run).map_err(|error| {
            DomainError::InvalidData(format!("Failed to serialize agent run: {error}"))
        })?;
        let run_id = run.id.clone();

        self.library
            .write_async(move |conn| {
                conn.execute(
                    "INSERT INTO agent_runs (
                        run_id, scope_kind, scope_id, session_id, status,
                        created_at_ms, updated_at_ms, raw_json
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(run_id) DO UPDATE SET
                        scope_kind = excluded.scope_kind,
                        scope_id = excluded.scope_id,
                        session_id = excluded.session_id,
                        status = excluded.status,
                        created_at_ms = excluded.created_at_ms,
                        updated_at_ms = excluded.updated_at_ms,
                        raw_json = excluded.raw_json",
                    params![
                        run_id,
                        scope_kind,
                        scope_id,
                        session_id,
                        status,
                        created_at_ms,
                        updated_at_ms,
                        raw_json,
                    ],
                )
                .map_err(|e| map_sqlite_error("Create agent_run", e))?;
                Ok(())
            })
            .await
    }

    async fn load_run(&self, run_id: &str) -> Result<AgentRun, DomainError> {
        validate_segment(run_id, "run_id")?;
        let rid = run_id.to_owned();
        self.library
            .read_async(move |conn| {
                let row: Option<(String, String)> = conn
                    .query_row(
                        "SELECT scope_kind, raw_json FROM agent_runs WHERE run_id = ?1",
                        [&rid],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Load agent_run", e))?;
                let Some((scope_kind, raw_json)) = row else {
                    return Err(DomainError::NotFound(format!(
                        "Agent run not found: {rid}"
                    )));
                };
                let run = parse_run_json(&rid, &raw_json)?;
                let is_session = scope_kind == "session";
                if run.id != rid || run.target.session_id().is_some() != is_session {
                    return Err(DomainError::InvalidData(format!(
                        "Agent run index identity or target mismatch: {rid}"
                    )));
                }
                Ok(run)
            })
            .await
    }

    async fn list_runs(&self, query: AgentRunListQuery) -> Result<Vec<AgentRun>, DomainError> {
        let mut runs = self.list_all_runs().await?;
        runs.retain(|run| run_matches_list_query(run, &query));
        sort_runs_newest_first(&mut runs);
        runs.truncate(query.limit);
        Ok(runs)
    }

    async fn list_all_runs(&self) -> Result<Vec<AgentRun>, DomainError> {
        self.library
            .read_async(|conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT run_id, raw_json FROM agent_runs
                         WHERE scope_kind = 'chat'
                         ORDER BY created_at_ms DESC, run_id DESC",
                    )
                    .map_err(|e| map_sqlite_error("Prepare list agent_runs", e))?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .map_err(|e| map_sqlite_error("Query list agent_runs", e))?;
                let mut runs = Vec::new();
                for row in rows {
                    let (run_id, raw_json) =
                        row.map_err(|e| map_sqlite_error("Read agent_run row", e))?;
                    validate_segment(&run_id, "run_id")?;
                    let run = parse_run_json(&run_id, &raw_json)?;
                    if run.id != run_id || run.target.session_id().is_some() {
                        return Err(DomainError::InvalidData(format!(
                            "Agent run index id mismatch: expected {run_id}, found {}",
                            run.id
                        )));
                    }
                    runs.push(run);
                }
                sort_runs_newest_first(&mut runs);
                Ok(runs)
            })
            .await
    }

    async fn inspect_run_storage(
        &self,
        run: &AgentRun,
    ) -> Result<AgentRunStorageStats, DomainError> {
        let run_dir = self.run_dir(run)?;
        let rid = run.id.clone();

        let mut stats = self
            .library
            .read_async(move |conn| inspect_run_sqlite_stats(conn, &rid))
            .await?;

        if let Some(scan) = scan_run_storage_if_exists(&run_dir).await? {
            for file in scan.files {
                add_entry_stats(&mut stats.total, file.bytes)?;
                if file.storage_class.is_slim_artifact() {
                    add_entry_stats(&mut stats.heavy_artifacts, file.bytes)?;
                }
            }
        }

        Ok(stats)
    }

    async fn slim_run_heavy_artifacts(
        &self,
        run: &AgentRun,
    ) -> Result<AgentRunStorageEntryStats, DomainError> {
        let run_dir = self.run_dir(run)?;
        let mut removed = AgentRunStorageEntryStats::default();

        if let Some(scan) = scan_run_storage_if_exists(&run_dir).await? {
            for file in scan.files {
                if !file.storage_class.is_slim_artifact() {
                    continue;
                }
                fs::remove_file(&file.path).await.map_err(|error| {
                    DomainError::InternalError(format!(
                        "Failed to delete agent run artifact {}: {}",
                        file.path.display(),
                        error
                    ))
                })?;
                add_entry_stats(&mut removed, file.bytes)?;
            }
            remove_empty_run_dirs(&run_dir, scan.dirs).await?;
        }

        let rid = run.id.clone();
        let db_removed = self
            .library
            .tx_async(move |tx| {
                let db_stats = inspect_run_sqlite_stats(tx, &rid)?;
                tx.execute(
                    "UPDATE agent_runs
                     SET manifest_json = NULL,
                         checkpoint_json = NULL,
                         input_prompt_json = NULL,
                         input_profile_json = NULL,
                         input_persist_json = NULL
                     WHERE run_id = ?1",
                    [&rid],
                )
                .map_err(|e| map_sqlite_error("Slim agent_run heavy columns", e))?;
                tx.execute("DELETE FROM agent_run_invocations WHERE run_id = ?1", [&rid])
                    .map_err(|e| map_sqlite_error("Slim agent_run_invocations", e))?;
                tx.execute("DELETE FROM agent_run_tasks WHERE run_id = ?1", [&rid])
                    .map_err(|e| map_sqlite_error("Slim agent_run_tasks", e))?;
                Ok(db_stats.heavy_artifacts)
            })
            .await?;

        removed.file_count = removed.file_count.saturating_add(db_removed.file_count);
        removed.byte_count = removed.byte_count.saturating_add(db_removed.byte_count);
        Ok(removed)
    }

    async fn delete_run(&self, run: &AgentRun) -> Result<AgentRunStorageEntryStats, DomainError> {
        let stats = self.inspect_run_storage(run).await?.total;
        let run_dir = self.run_dir(run)?;
        let rid = run.id.clone();

        self.library
            .write_async(move |conn| {
                conn.execute("DELETE FROM agent_runs WHERE run_id = ?1", [&rid])
                    .map_err(|e| map_sqlite_error("Delete agent_run", e))?;
                Ok(())
            })
            .await?;

        match fs::remove_dir_all(&run_dir).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(DomainError::InternalError(format!(
                    "Failed to delete agent run workspace {}: {}",
                    run_dir.display(),
                    error
                )));
            }
        }

        Ok(stats)
    }

    async fn load_run_summary_projection(
        &self,
        run_id: &str,
    ) -> Result<Option<AgentRunSummaryProjection>, DomainError> {
        validate_segment(run_id, "run_id")?;
        let rid = run_id.to_owned();
        self.library
            .read_async(move |conn| {
                let raw: Option<Option<String>> = conn
                    .query_row(
                        "SELECT summary_json FROM agent_runs WHERE run_id = ?1",
                        [&rid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Load agent_run summary_json", e))?;
                let Some(Some(raw)) = raw else {
                    return Ok(None);
                };
                let projection: AgentRunSummaryProjection =
                    serde_json::from_str(&raw).map_err(|error| {
                        DomainError::InvalidData(format!(
                            "Invalid agent run summary for {rid}: {error}"
                        ))
                    })?;
                if projection.run_id != rid {
                    return Err(DomainError::InvalidData(format!(
                        "Agent run summary id mismatch for {rid}: found {}",
                        projection.run_id
                    )));
                }
                Ok(Some(projection))
            })
            .await
    }

    async fn save_run_summary_projection(
        &self,
        projection: &AgentRunSummaryProjection,
    ) -> Result<(), DomainError> {
        validate_segment(&projection.run_id, "run_id")?;
        let rid = projection.run_id.clone();
        let raw_json = serde_json::to_string(projection).map_err(|error| {
            DomainError::InvalidData(format!("Failed to serialize agent run summary: {error}"))
        })?;
        self.library
            .write_async(move |conn| {
                let updated = conn
                    .execute(
                        "UPDATE agent_runs SET summary_json = ?1 WHERE run_id = ?2",
                        params![raw_json, rid],
                    )
                    .map_err(|e| map_sqlite_error("Save agent_run summary_json", e))?;
                if updated == 0 {
                    return Err(DomainError::NotFound(format!(
                        "Agent run not found: {rid}"
                    )));
                }
                Ok(())
            })
            .await
    }

    async fn save_run(&self, run: &AgentRun) -> Result<(), DomainError> {
        validate_segment(&run.id, "run_id")?;
        let (scope_kind, scope_id, session_id) = run_scope_fields(run);
        let status = run_status_str(run);
        let created_at_ms = run.created_at.timestamp_millis();
        let updated_at_ms = run.updated_at.timestamp_millis();
        let raw_json = serde_json::to_string(run).map_err(|error| {
            DomainError::InvalidData(format!("Failed to serialize agent run: {error}"))
        })?;
        let rid = run.id.clone();

        self.library
            .write_async(move |conn| {
                conn.execute(
                    "INSERT INTO agent_runs (
                        run_id, scope_kind, scope_id, session_id, status,
                        created_at_ms, updated_at_ms, raw_json
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(run_id) DO UPDATE SET
                        scope_kind = excluded.scope_kind,
                        scope_id = excluded.scope_id,
                        session_id = excluded.session_id,
                        status = excluded.status,
                        created_at_ms = excluded.created_at_ms,
                        updated_at_ms = excluded.updated_at_ms,
                        raw_json = excluded.raw_json",
                    params![
                        rid,
                        scope_kind,
                        scope_id,
                        session_id,
                        status,
                        created_at_ms,
                        updated_at_ms,
                        raw_json,
                    ],
                )
                .map_err(|e| map_sqlite_error("Save agent_run", e))?;
                Ok(())
            })
            .await
    }

    async fn save_run_checkpoint(&self, run_id: &str, data: &[u8]) -> Result<(), DomainError> {
        validate_segment(run_id, "run_id")?;
        let rid = run_id.to_owned();
        let payload = data.to_vec();
        self.library
            .write_async(move |conn| {
                let updated = match std::str::from_utf8(&payload) {
                    Ok(text) => conn
                        .execute(
                            "UPDATE agent_runs SET checkpoint_json = ?1 WHERE run_id = ?2",
                            params![text, rid],
                        )
                        .map_err(|e| map_sqlite_error("Save agent_run checkpoint", e))?,
                    Err(_) => conn
                        .execute(
                            "UPDATE agent_runs SET checkpoint_json = ?1 WHERE run_id = ?2",
                            params![payload.as_slice(), rid],
                        )
                        .map_err(|e| map_sqlite_error("Save agent_run checkpoint blob", e))?,
                };
                if updated == 0 {
                    return Err(DomainError::NotFound(format!(
                        "Agent run not found: {rid}"
                    )));
                }
                Ok(())
            })
            .await
    }

    async fn load_run_checkpoint(&self, run_id: &str) -> Result<Option<Vec<u8>>, DomainError> {
        validate_segment(run_id, "run_id")?;
        let rid = run_id.to_owned();
        self.library
            .read_async(move |conn| {
                let result: Option<Option<Vec<u8>>> = conn
                    .query_row(
                        "SELECT checkpoint_json FROM agent_runs WHERE run_id = ?1",
                        [&rid],
                        |row| match row.get_ref(0)? {
                            ValueRef::Null => Ok(None),
                            ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
                                Ok(Some(bytes.to_vec()))
                            }
                            _ => Ok(None),
                        },
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Load agent_run checkpoint", e))?;
                match result {
                    None => Err(DomainError::NotFound(format!(
                        "Agent run not found: {rid}"
                    ))),
                    Some(opt) => Ok(opt),
                }
            })
            .await
    }

    async fn reset_event_sequence(&self, run_id: &str) -> Result<(), DomainError> {
        let _ = self.load_run(run_id).await?;
        Ok(())
    }

    async fn append_event(
        &self,
        run_id: &str,
        level: AgentRunEventLevel,
        event_type: &str,
        payload: Value,
    ) -> Result<AgentRunEvent, DomainError> {
        validate_segment(run_id, "run_id")?;
        let rid = run_id.to_owned();
        let event_type_owned = event_type.to_owned();
        let invocation_id = extract_event_invocation_id(&payload);
        let now = Utc::now();

        self.library
            .tx_async(move |tx| {
                let exists: Option<i64> = tx
                    .query_row(
                        "SELECT 1 FROM agent_runs WHERE run_id = ?1",
                        [&rid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check agent_run exists", e))?;
                if exists.is_none() {
                    return Err(DomainError::NotFound(format!(
                        "Agent run not found: {rid}"
                    )));
                }

                let last_seq: i64 = tx
                    .query_row(
                        "SELECT COALESCE(MAX(seq), 0) FROM agent_run_events WHERE run_id = ?1",
                        [&rid],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("Query next agent_run_event seq", e))?;
                let seq = (last_seq.max(0) as u64) + 1;

                let event = AgentRunEvent {
                    seq,
                    id: format!("evt_{}", Uuid::new_v4().simple()),
                    run_id: rid.clone(),
                    timestamp: now,
                    level,
                    event_type: event_type_owned,
                    payload,
                };
                let raw_json = serde_json::to_string(&event).map_err(|error| {
                    DomainError::InvalidData(format!("Failed to serialize agent event: {error}"))
                })?;

                tx.execute(
                    "INSERT INTO agent_run_events (run_id, seq, invocation_id, raw_json)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![rid, seq as i64, invocation_id, raw_json],
                )
                .map_err(|e| map_sqlite_error("Insert agent_run_event", e))?;

                Ok(event)
            })
            .await
    }

    async fn read_events(
        &self,
        run_id: &str,
        query: AgentRunEventReadQuery,
    ) -> Result<Vec<AgentRunEvent>, DomainError> {
        validate_segment(run_id, "run_id")?;
        let rid = run_id.to_owned();
        let limit = query.limit.clamp(1, 500);
        let before_seq = query.before_seq;
        let after_seq = query.after_seq.unwrap_or(0);
        let invocation_id = query.invocation_id;

        self.library
            .read_async(move |conn| {
                let exists: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM agent_runs WHERE run_id = ?1",
                        [&rid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Verify agent_run exists", e))?;
                if exists.is_none() {
                    return Err(DomainError::NotFound(format!(
                        "Agent run not found: {rid}"
                    )));
                }

                let mut events = Vec::with_capacity(limit);
                if let Some(before) = before_seq {
                    if invocation_id.is_none() {
                        let mut stmt = conn
                            .prepare_cached(
                                "SELECT raw_json FROM agent_run_events
                                 WHERE run_id = ?1 AND seq < ?2
                                 ORDER BY seq DESC
                                 LIMIT ?3",
                            )
                            .map_err(|e| map_sqlite_error("Prepare read_events before", e))?;
                        let rows = stmt
                            .query_map(params![rid, before as i64, limit as i64], |r| {
                                r.get::<_, String>(0)
                            })
                            .map_err(|e| map_sqlite_error("Query read_events before", e))?;
                        for row in rows {
                            let raw =
                                row.map_err(|e| map_sqlite_error("Read event row", e))?;
                            events.push(parse_event(&rid, &raw)?);
                        }
                    } else {
                        let inv_filter = invocation_id.as_deref().unwrap_or("");
                        let mut stmt = conn
                            .prepare_cached(
                                "SELECT raw_json FROM agent_run_events
                                 WHERE run_id = ?1 AND seq < ?2
                                 ORDER BY seq DESC",
                            )
                            .map_err(|e| {
                                map_sqlite_error("Prepare read_events before filtered", e)
                            })?;
                        let rows = stmt
                            .query_map(params![rid, before as i64], |r| r.get::<_, String>(0))
                            .map_err(|e| {
                                map_sqlite_error("Query read_events before filtered", e)
                            })?;
                        for row in rows {
                            let raw =
                                row.map_err(|e| map_sqlite_error("Read event row", e))?;
                            let event = parse_event(&rid, &raw)?;
                            if event_belongs_to_invocation(&event, inv_filter) {
                                events.push(event);
                                if events.len() == limit {
                                    break;
                                }
                            }
                        }
                    }
                    events.reverse();
                } else if invocation_id.is_none() {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT raw_json FROM agent_run_events
                             WHERE run_id = ?1 AND seq > ?2
                             ORDER BY seq ASC
                             LIMIT ?3",
                        )
                        .map_err(|e| map_sqlite_error("Prepare read_events after", e))?;
                    let rows = stmt
                        .query_map(params![rid, after_seq as i64, limit as i64], |r| {
                            r.get::<_, String>(0)
                        })
                        .map_err(|e| map_sqlite_error("Query read_events after", e))?;
                    for row in rows {
                        let raw = row.map_err(|e| map_sqlite_error("Read event row", e))?;
                        events.push(parse_event(&rid, &raw)?);
                    }
                } else {
                    let inv_filter = invocation_id.as_deref().unwrap_or("");
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT raw_json FROM agent_run_events
                             WHERE run_id = ?1 AND seq > ?2
                             ORDER BY seq ASC",
                        )
                        .map_err(|e| map_sqlite_error("Prepare read_events after filtered", e))?;
                    let rows = stmt
                        .query_map(params![rid, after_seq as i64], |r| r.get::<_, String>(0))
                        .map_err(|e| map_sqlite_error("Query read_events after filtered", e))?;
                    for row in rows {
                        let raw = row.map_err(|e| map_sqlite_error("Read event row", e))?;
                        let event = parse_event(&rid, &raw)?;
                        if event_belongs_to_invocation(&event, inv_filter) {
                            events.push(event);
                            if events.len() == limit {
                                break;
                            }
                        }
                    }
                }
                Ok(events)
            })
            .await
    }

    async fn read_all_events(&self, run_id: &str) -> Result<Vec<AgentRunEvent>, DomainError> {
        validate_segment(run_id, "run_id")?;
        let rid = run_id.to_owned();
        self.library
            .read_async(move |conn| {
                let exists: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM agent_runs WHERE run_id = ?1",
                        [&rid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Verify agent_run exists", e))?;
                if exists.is_none() {
                    return Err(DomainError::NotFound(format!(
                        "Agent run not found: {rid}"
                    )));
                }
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT raw_json FROM agent_run_events WHERE run_id = ?1 ORDER BY seq ASC",
                    )
                    .map_err(|e| map_sqlite_error("Prepare read_all_events", e))?;
                let rows = stmt
                    .query_map([&rid], |r| r.get::<_, String>(0))
                    .map_err(|e| map_sqlite_error("Query read_all_events", e))?;
                let mut events = Vec::new();
                for row in rows {
                    let raw = row.map_err(|e| map_sqlite_error("Read event row", e))?;
                    events.push(parse_event(&rid, &raw)?);
                }
                Ok(events)
            })
            .await
    }
}

fn parse_event(run_id: &str, raw: &str) -> Result<AgentRunEvent, DomainError> {
    serde_json::from_str(raw).map_err(|error| {
        DomainError::InvalidData(format!("Invalid agent event in run {run_id}: {error}"))
    })
}

fn inspect_run_sqlite_stats(
    conn: &tt_adapter_storage_core::sqlite::rusqlite::Connection,
    run_id: &str,
) -> Result<AgentRunStorageStats, DomainError> {
    struct RunByteLengths {
        raw_len: i64,
        sum_len: Option<i64>,
        ckpt_len: Option<i64>,
        man_len: Option<i64>,
        prompt_len: Option<i64>,
        prof_len: Option<i64>,
        persist_len: Option<i64>,
    }
    let row: Option<RunByteLengths> = conn
        .query_row(
            "SELECT
                LENGTH(CAST(raw_json AS BLOB)),
                LENGTH(CAST(summary_json AS BLOB)),
                LENGTH(CAST(checkpoint_json AS BLOB)),
                LENGTH(CAST(manifest_json AS BLOB)),
                LENGTH(CAST(input_prompt_json AS BLOB)),
                LENGTH(CAST(input_profile_json AS BLOB)),
                LENGTH(CAST(input_persist_json AS BLOB))
             FROM agent_runs
             WHERE run_id = ?1",
            [run_id],
            |r| {
                Ok(RunByteLengths {
                    raw_len: r.get(0)?,
                    sum_len: r.get(1)?,
                    ckpt_len: r.get(2)?,
                    man_len: r.get(3)?,
                    prompt_len: r.get(4)?,
                    prof_len: r.get(5)?,
                    persist_len: r.get(6)?,
                })
            },
        )
        .optional()
        .map_err(|e| map_sqlite_error("Inspect agent_run SQLite stats", e))?;

    let Some(RunByteLengths {
        raw_len,
        sum_len,
        ckpt_len,
        man_len,
        prompt_len,
        prof_len,
        persist_len,
    }) = row
    else {
        return Err(DomainError::InvalidData(format!(
            "Agent run index record is missing: {run_id}"
        )));
    };

    let mut stats = AgentRunStorageStats::default();
    // Core history: run record + summary projection + events journal
    add_entry_stats(&mut stats.total, raw_len.max(0) as u64)?;
    if let Some(len) = sum_len {
        add_entry_stats(&mut stats.total, len.max(0) as u64)?;
    }

    let (evt_count, evt_bytes): (i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(raw_json AS BLOB))), 0)
             FROM agent_run_events WHERE run_id = ?1",
            [run_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| map_sqlite_error("Inspect agent_run_events stats", e))?;
    if evt_count > 0 {
        add_entry_stats(&mut stats.total, evt_bytes.max(0) as u64)?;
    }

    // Heavy structured artifacts: checkpoint, manifest, inputs, invocations, tasks
    for opt_len in [ckpt_len, man_len, prompt_len, prof_len, persist_len]
        .into_iter()
        .flatten()
    {
        add_entry_stats(&mut stats.total, opt_len.max(0) as u64)?;
        add_entry_stats(&mut stats.heavy_artifacts, opt_len.max(0) as u64)?;
    }

    for table in ["agent_run_invocations", "agent_run_tasks"] {
        let sql = format!(
            "SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(raw_json AS BLOB))), 0)
             FROM {table} WHERE run_id = ?1"
        );
        let (cnt, bytes): (i64, i64) = conn
            .query_row(&sql, [run_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| map_sqlite_error("Inspect agent run heavy table stats", e))?;
        if cnt > 0 {
            stats.total.file_count = stats.total.file_count.saturating_add(cnt as usize);
            stats.total.byte_count = stats.total.byte_count.saturating_add(bytes.max(0) as u64);
            stats.heavy_artifacts.file_count =
                stats.heavy_artifacts.file_count.saturating_add(cnt as usize);
            stats.heavy_artifacts.byte_count = stats
                .heavy_artifacts
                .byte_count
                .saturating_add(bytes.max(0) as u64);
        }
    }

    Ok(stats)
}

struct RunStorageScan {
    files: Vec<RunStorageFile>,
    dirs: Vec<PathBuf>,
}

struct RunStorageFile {
    path: PathBuf,
    storage_class: AgentRunStorageClass,
    bytes: u64,
}

async fn scan_run_storage_if_exists(run_dir: &Path) -> Result<Option<RunStorageScan>, DomainError> {
    let metadata = match fs::symlink_metadata(run_dir).await {
        Ok(m) => m,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(DomainError::InternalError(format!(
                "Failed to inspect agent run workspace {}: {}",
                run_dir.display(),
                error
            )));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(DomainError::InvalidData(format!(
            "Agent run workspace is not a directory: {}",
            run_dir.display()
        )));
    }

    let mut files = Vec::new();
    let mut dirs = Vec::new();
    let mut pending = vec![(run_dir.to_path_buf(), String::new())];
    while let Some((dir, relative_dir)) = pending.pop() {
        let mut entries = fs::read_dir(&dir).await.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read agent run storage directory {}: {}",
                dir.display(),
                error
            ))
        })?;
        while let Some(entry) = entries.next_entry().await.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read agent run storage entry {}: {}",
                dir.display(),
                error
            ))
        })? {
            let path = entry.path();
            let name = entry.file_name().into_string().map_err(|_| {
                DomainError::InvalidData(format!(
                    "Agent run storage entry is not UTF-8: {}",
                    path.display()
                ))
            })?;
            let relative_path = if relative_dir.is_empty() {
                name
            } else {
                format!("{relative_dir}/{name}")
            };
            let metadata = fs::symlink_metadata(&path).await.map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to inspect agent run storage entry {}: {}",
                    path.display(),
                    error
                ))
            })?;
            if metadata.file_type().is_symlink() {
                return Err(DomainError::InvalidData(format!(
                    "Agent run storage entry is a symlink: {}",
                    path.display()
                )));
            }
            if metadata.is_dir() {
                pending.push((path, relative_path));
                continue;
            }
            if !metadata.is_file() {
                return Err(DomainError::InvalidData(format!(
                    "Agent run storage entry is not a file or directory: {}",
                    path.display()
                )));
            }
            files.push(RunStorageFile {
                path,
                storage_class: AgentRunStorageClass::from_run_relative_path(&relative_path),
                bytes: metadata.len(),
            });
        }
        if dir != run_dir {
            dirs.push(dir);
        }
    }

    Ok(Some(RunStorageScan { files, dirs }))
}

async fn remove_empty_run_dirs(run_dir: &Path, mut dirs: Vec<PathBuf>) -> Result<(), DomainError> {
    dirs.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for dir in dirs {
        if dir == run_dir {
            continue;
        }
        match fs::remove_dir(&dir).await {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                ) => {}
            Err(error) => {
                return Err(DomainError::InternalError(format!(
                    "Failed to remove empty agent run artifact directory {}: {}",
                    dir.display(),
                    error
                )));
            }
        }
    }
    Ok(())
}

fn add_entry_stats(stats: &mut AgentRunStorageEntryStats, bytes: u64) -> Result<(), DomainError> {
    stats.file_count = stats
        .file_count
        .checked_add(1)
        .ok_or_else(|| DomainError::InternalError("Agent run storage count overflow".into()))?;
    stats.byte_count = stats
        .byte_count
        .checked_add(bytes)
        .ok_or_else(|| DomainError::InternalError("Agent run storage byte overflow".into()))?;
    Ok(())
}

fn run_matches_list_query(run: &AgentRun, query: &AgentRunListQuery) -> bool {
    let Ok(chat) = run.chat_target() else {
        return false;
    };
    if query
        .chat_ref
        .as_ref()
        .is_some_and(|chat_ref| &chat.chat_ref != chat_ref)
    {
        return false;
    }
    if query
        .stable_chat_id
        .as_ref()
        .is_some_and(|stable_chat_id| &chat.stable_chat_id != stable_chat_id)
    {
        return false;
    }
    if query
        .statuses
        .as_ref()
        .is_some_and(|statuses| !statuses.contains(&run.status))
    {
        return false;
    }
    if query
        .before
        .as_ref()
        .is_some_and(|cursor| !run_is_before_cursor(run, cursor))
    {
        return false;
    }
    true
}

fn sort_runs_newest_first(runs: &mut [AgentRun]) {
    runs.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| right.id.cmp(&left.id))
    });
}

fn run_is_before_cursor(run: &AgentRun, cursor: &AgentRunListCursor) -> bool {
    run.created_at < cursor.created_at
        || (run.created_at == cursor.created_at && run.id.as_str() < cursor.run_id.as_str())
}
