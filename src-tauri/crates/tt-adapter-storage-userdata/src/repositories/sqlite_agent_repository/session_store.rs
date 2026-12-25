use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use async_trait::async_trait;
use chrono::Utc;
use tokio::fs;

use tt_adapter_storage_core::sqlite::rusqlite::{Connection, params};
use tt_adapter_storage_core::sqlite::{
    exec, map_sqlite_error, now_epoch_ms, query_optional, query_vec,
};
use tt_domain::errors::DomainError;
use tt_domain::models::agent::profile::{AgentProfileDefinition, deserialize_profile_definition};
use tt_domain::models::agent::session::{
    AgentSession, AgentSessionMessage, NewAgentSessionMessage,
};
use tt_domain::models::agent::{
    AgentModelContentPart, AgentModelMessage, AgentModelRole, WorkspacePath,
};
use tt_ports::repositories::agent_run_repository::AgentRunRepository;
use tt_ports::repositories::agent_session_repository::{
    AgentSessionForkSource, AgentSessionMessageReadQuery, AgentSessionPage, AgentSessionRepository,
};

use super::SqliteAgentRepository;
use super::fs_tree::{copy_directory_contents, remove_optional_dir_with_io};
use super::validate_segment;
use super::workspace_fs::{
    FileWorkspaceFs, SESSION_RESULT_DIRECTORIES, SESSION_WORK_DIRECTORIES,
    session_workspace_directories,
};

fn parse_session_json(session_id: &str, raw: &str) -> Result<AgentSession, DomainError> {
    let session: AgentSession = serde_json::from_str(raw).map_err(|error| {
        DomainError::InvalidData(format!("Invalid agent session {session_id}: {error}"))
    })?;
    if session.id != session_id {
        return Err(DomainError::InvalidData(format!(
            "Agent session identity mismatch: {session_id}"
        )));
    }
    Ok(session)
}

fn query_session_last_seq(
    conn: &Connection,
    session_id: &str,
    context: &str,
) -> Result<u64, DomainError> {
    let last_seq: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM agent_session_messages WHERE session_id = ?1",
            [session_id],
            |r| r.get(0),
        )
        .map_err(|e| map_sqlite_error(context, e))?;
    Ok(last_seq.max(0) as u64)
}

fn load_session_from_conn(
    conn: &Connection,
    session_id: &str,
) -> Result<AgentSession, DomainError> {
    let raw: Option<String> = query_optional(
        conn,
        "SELECT raw_json FROM agent_sessions WHERE session_id = ?1",
        [session_id],
        |r| r.get(0),
        "Load agent_session",
    )?;
    let Some(raw) = raw else {
        return Err(DomainError::NotFound(format!(
            "Agent session not found: {session_id}"
        )));
    };
    parse_session_json(session_id, &raw)
}

fn read_session_page_from_conn(
    conn: &Connection,
    session_id: &str,
    query: &AgentSessionMessageReadQuery,
) -> Result<(Vec<AgentSessionMessage>, u64), DomainError> {
    if query.limit == 0 {
        return Err(DomainError::InvalidData(
            "Session history limit must be positive".into(),
        ));
    }
    let last_seq = query_session_last_seq(conn, session_id, "Query agent_session last_seq")?;

    let limit_i64 = i64::try_from(query.limit).unwrap_or(i64::MAX);
    let raw_rows: Vec<String> = if let Some(before_seq) = query.before_seq {
        let before_seq_i64 = i64::try_from(before_seq).unwrap_or(i64::MAX);
        query_vec(
            conn,
            "SELECT raw_json FROM agent_session_messages
             WHERE session_id = ?1 AND seq < ?2
             ORDER BY seq DESC
             LIMIT ?3",
            params![session_id, before_seq_i64, limit_i64],
            |r| r.get::<_, String>(0),
            [
                "Prepare agent_session_messages before_seq",
                "Query agent_session_messages before_seq",
                "Read agent_session_messages row",
            ],
        )?
    } else {
        query_vec(
            conn,
            "SELECT raw_json FROM agent_session_messages
             WHERE session_id = ?1
             ORDER BY seq DESC
             LIMIT ?2",
            params![session_id, limit_i64],
            |r| r.get::<_, String>(0),
            [
                "Prepare agent_session_messages tail",
                "Query agent_session_messages tail",
                "Read agent_session_messages row",
            ],
        )?
    };

    let mut page = Vec::with_capacity(raw_rows.len());
    for raw in raw_rows.into_iter().rev() {
        let entry: AgentSessionMessage = serde_json::from_str(&raw).map_err(|error| {
            DomainError::InvalidData(format!("Invalid session history in {session_id}: {error}"))
        })?;
        page.push(entry);
    }

    Ok((page, last_seq))
}

fn read_all_session_messages_before_conn(
    conn: &Connection,
    session_id: &str,
    before_seq: Option<u64>,
) -> Result<Vec<AgentSessionMessage>, DomainError> {
    let _ = load_session_from_conn(conn, session_id)?;
    let raw_rows: Vec<String> = match before_seq {
        Some(before_seq) => {
            let before_seq_i64 = i64::try_from(before_seq).unwrap_or(i64::MAX);
            query_vec(
                conn,
                "SELECT raw_json FROM agent_session_messages
                 WHERE session_id = ?1 AND seq < ?2
                 ORDER BY seq ASC",
                params![session_id, before_seq_i64],
                |r| r.get::<_, String>(0),
                [
                    "Prepare fork agent_session_messages before_seq",
                    "Query fork agent_session_messages before_seq",
                    "Read fork agent_session_messages row",
                ],
            )?
        }
        None => query_vec(
            conn,
            "SELECT raw_json FROM agent_session_messages
             WHERE session_id = ?1
             ORDER BY seq ASC",
            [session_id],
            |r| r.get::<_, String>(0),
            [
                "Prepare fork agent_session_messages",
                "Query fork agent_session_messages",
                "Read fork agent_session_messages row",
            ],
        )?,
    };

    let mut messages = Vec::with_capacity(raw_rows.len());
    for raw in raw_rows {
        let mut entry: AgentSessionMessage = serde_json::from_str(&raw).map_err(|error| {
            DomainError::InvalidData(format!("Invalid session history in {session_id}: {error}"))
        })?;
        entry.forked = true;
        messages.push(entry);
    }
    Ok(messages)
}

#[async_trait]
impl AgentSessionRepository for SqliteAgentRepository {
    async fn load_session_profile(&self) -> Result<Option<AgentProfileDefinition>, DomainError> {
        self.library
            .read_async(|conn| {
                let raw: Option<String> = query_optional(
                    conn,
                    "SELECT raw_json FROM agent_session_meta WHERE key = 'profile'",
                    [],
                    |r| r.get(0),
                    "Load agent_session profile",
                )?;
                let Some(raw) = raw else {
                    return Ok(None);
                };
                let value: serde_json::Value = serde_json::from_str(&raw).map_err(|error| {
                    DomainError::InvalidData(format!("Invalid Agent session profile JSON: {error}"))
                })?;
                deserialize_profile_definition(value)
                    .map(Some)
                    .map_err(|error| {
                        DomainError::InvalidData(format!("Invalid Agent session profile: {error}"))
                    })
            })
            .await
    }

    async fn save_session_profile(
        &self,
        profile: &AgentProfileDefinition,
    ) -> Result<(), DomainError> {
        let raw_json = serde_json::to_string_pretty(profile).map_err(|error| {
            DomainError::InvalidData(format!(
                "Failed to serialize Agent session profile: {error}"
            ))
        })?;
        let now = now_epoch_ms();
        self.library
            .write_async(move |conn| {
                exec(
                    conn,
                    "INSERT OR REPLACE INTO agent_session_meta (key, raw_json, updated_at_ms)
                     VALUES ('profile', ?1, ?2)",
                    params![raw_json, now],
                    "Save agent_session profile",
                )?;
                Ok(())
            })
            .await
    }

    async fn create_session(
        &self,
        session: &AgentSession,
        source: Option<&AgentSessionForkSource>,
    ) -> Result<(), DomainError> {
        let directory = self.session_dir(&session.id)?;
        let forked_messages = if let Some(source) = source {
            validate_segment(&source.session_id, "session_id")?;
            let source_sid = source.session_id.clone();
            let before_seq = source.before_seq;
            self.library
                .read_async(move |conn| {
                    read_all_session_messages_before_conn(conn, &source_sid, before_seq)
                })
                .await?
        } else {
            Vec::new()
        };

        let raw_json = serde_json::to_string(session).map_err(|error| {
            DomainError::InvalidData(format!("Failed to serialize Agent session: {error}"))
        })?;
        let message_rows = forked_messages
            .iter()
            .map(|entry| {
                let seq = i64::try_from(entry.seq).map_err(|_| {
                    DomainError::InvalidData("Session message sequence exhausted".into())
                })?;
                let json = serde_json::to_string(entry).map_err(|error| {
                    DomainError::InvalidData(format!("Invalid session message: {error}"))
                })?;
                Ok((seq, json))
            })
            .collect::<Result<Vec<_>, DomainError>>()?;

        fs::create_dir_all(self.root.join("sessions"))
            .await
            .map_err(|error| DomainError::file_io("create sessions", &session.id, error))?;
        fs::create_dir(&directory)
            .await
            .map_err(|error| DomainError::file_io("create session", &session.id, error))?;

        let result = async {
            let workspace = directory.join("workspace");
            for root in session_workspace_directories() {
                fs::create_dir_all(workspace.join(root))
                    .await
                    .map_err(|error| {
                        DomainError::file_io("create session workspace", &session.id, error)
                    })?;
            }
            if let Some(source) = source {
                // Read after the messages: a running Session stores a result before the message that uses it.
                let files = self.open_session_files(&source.session_id).await?;
                let _guard = files.lock.read().await;
                for root in SESSION_WORK_DIRECTORIES {
                    copy_directory_contents(&files.root.join(root), &workspace.join(root)).await?;
                }
                let results: BTreeSet<&str> = forked_messages
                    .iter()
                    .flat_map(|entry| stored_results(&entry.message))
                    .collect();
                for path in results {
                    copy_result(&files, path, &workspace).await?;
                }
            }

            let session_id = session.id.clone();
            let now = now_epoch_ms();
            self.library
                .tx_async(move |tx| {
                    exec(
                        tx,
                        "INSERT INTO agent_sessions (session_id, raw_json, updated_at_ms)
                         VALUES (?1, ?2, ?3)",
                        params![session_id, raw_json, now],
                        "Insert agent_session",
                    )?;
                    if !message_rows.is_empty() {
                        let mut stmt = tx
                            .prepare_cached(
                                "INSERT INTO agent_session_messages (session_id, seq, raw_json)
                                 VALUES (?1, ?2, ?3)",
                            )
                            .map_err(|e| {
                                map_sqlite_error("Prepare insert forked session messages", e)
                            })?;
                        for (seq, msg_json) in message_rows {
                            stmt.execute(params![session_id, seq, msg_json])
                                .map_err(|e| {
                                    map_sqlite_error("Insert forked agent_session_message", e)
                                })?;
                        }
                    }
                    Ok(())
                })
                .await
        }
        .await;

        if result.is_err() {
            let _ = fs::remove_dir_all(&directory).await;
        }
        result
    }

    async fn load_session(&self, session_id: &str) -> Result<AgentSession, DomainError> {
        validate_segment(session_id, "session_id")?;
        let sid = session_id.to_owned();
        self.library
            .read_async(move |conn| load_session_from_conn(conn, &sid))
            .await
    }

    async fn list_sessions(&self) -> Result<Vec<AgentSession>, DomainError> {
        self.library
            .read_async(|conn| {
                let rows = query_vec(
                    conn,
                    "SELECT session_id, raw_json FROM agent_sessions",
                    [],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    [
                        "Prepare list agent_sessions",
                        "Query list agent_sessions",
                        "Read agent_session row",
                    ],
                )?;
                let mut sessions = Vec::with_capacity(rows.len());
                for (session_id, raw) in rows {
                    sessions.push(parse_session_json(&session_id, &raw)?);
                }
                sessions.sort_by(|left, right| {
                    right
                        .last_used_at
                        .unwrap_or(right.created_at)
                        .cmp(&left.last_used_at.unwrap_or(left.created_at))
                        .then_with(|| right.id.cmp(&left.id))
                });
                Ok(sessions)
            })
            .await
    }

    async fn rename_session(
        &self,
        session_id: &str,
        title: &str,
    ) -> Result<AgentSession, DomainError> {
        validate_segment(session_id, "session_id")?;
        let sid = session_id.to_owned();
        let new_title = title.to_owned();
        let now = now_epoch_ms();
        self.library
            .tx_async(move |tx| {
                let mut session = load_session_from_conn(tx, &sid)?;
                session.title = Some(new_title);
                let raw_json = serde_json::to_string(&session).map_err(|error| {
                    DomainError::InvalidData(format!("Failed to serialize Agent session: {error}"))
                })?;
                exec(
                    tx,
                    "UPDATE agent_sessions SET raw_json = ?1, updated_at_ms = ?2 WHERE session_id = ?3",
                    params![raw_json, now, sid],
                    "Rename agent_session",
                )?;
                Ok(session)
            })
            .await
    }

    async fn delete_session(&self, session_id: &str) -> Result<(), DomainError> {
        let directory = self.session_dir(session_id)?;
        let lock = self
            .workspace_lock(&format!("session-history:{session_id}"))
            .await;
        let _guard = lock.write().await;

        let sid = session_id.to_owned();
        self.library
            .tx_async(move |tx| {
                exec(
                    tx,
                    "DELETE FROM agent_runs WHERE scope_kind = 'session' AND scope_id = ?1",
                    [&sid],
                    "Delete session agent_runs",
                )?;
                exec(
                    tx,
                    "DELETE FROM agent_sessions WHERE session_id = ?1",
                    [&sid],
                    "Delete agent_session",
                )?;
                Ok(())
            })
            .await?;

        remove_optional_dir_with_io(&directory, "Session path", |op, error| {
            DomainError::file_io(
                if op == "inspect" {
                    "inspect session"
                } else {
                    "delete session"
                },
                session_id,
                error,
            )
        })
        .await?;
        Ok(())
    }

    async fn append_session_message(
        &self,
        session_id: &str,
        before_seq: Option<u64>,
        entry: NewAgentSessionMessage,
    ) -> Result<AgentSessionMessage, DomainError> {
        validate_segment(session_id, "session_id")?;
        let NewAgentSessionMessage {
            run_id,
            message,
            origin,
            compaction,
        } = entry;
        let run = self.load_run(&run_id).await?;
        if run.target.session_id() != Some(session_id) {
            return Err(DomainError::InvalidData(format!(
                "Agent run {run_id} does not belong to session {session_id}"
            )));
        }

        let lock = self
            .workspace_lock(&format!("session-history:{session_id}"))
            .await;
        let _guard = lock.write().await;

        let sid = session_id.to_owned();
        let now_dt = Utc::now();
        let now_ms = now_epoch_ms();
        let (created, dropped) = self
            .library
            .tx_async(move |tx| {
                let mut session = load_session_from_conn(tx, &sid)?;
                let mut dropped: BTreeMap<String, bool> = BTreeMap::new();
                if let Some(cut_seq) = before_seq {
                    let cut_seq_i64 = i64::try_from(cut_seq).unwrap_or(i64::MAX);
                    let dropped_rows: Vec<String> = query_vec(
                        tx,
                        "SELECT raw_json FROM agent_session_messages
                         WHERE session_id = ?1 AND seq >= ?2
                         ORDER BY seq ASC",
                        params![&sid, cut_seq_i64],
                        |r| r.get::<_, String>(0),
                        [
                            "Prepare dropped agent_session_messages",
                            "Query dropped agent_session_messages",
                            "Read dropped agent_session_message row",
                        ],
                    )?;
                    for raw in dropped_rows {
                        let entry: AgentSessionMessage =
                            serde_json::from_str(&raw).map_err(|error| {
                                DomainError::InvalidData(format!(
                                    "Invalid session history in {sid}: {error}"
                                ))
                            })?;
                        validate_segment(&entry.run_id, "run_id")?;
                        dropped
                            .entry(entry.run_id)
                            .and_modify(|forked| *forked = *forked || entry.forked)
                            .or_insert(entry.forked);
                    }
                    if !dropped.is_empty() {
                        let retained_run_ids: Vec<String> = query_vec(
                            tx,
                            "SELECT DISTINCT json_extract(raw_json, '$.runId')
                             FROM agent_session_messages
                             WHERE session_id = ?1 AND seq < ?2
                               AND json_extract(raw_json, '$.runId') IS NOT NULL",
                            params![&sid, cut_seq_i64],
                            |r| r.get::<_, String>(0),
                            [
                                "Prepare retained session run_ids",
                                "Query retained session run_ids",
                                "Read retained session run_id row",
                            ],
                        )?;
                        for retained in retained_run_ids {
                            dropped.remove(&retained);
                        }
                    }
                    exec(
                        tx,
                        "DELETE FROM agent_session_messages WHERE session_id = ?1 AND seq >= ?2",
                        params![&sid, cut_seq_i64],
                        "Truncate agent_session_messages",
                    )?;
                    for (dropped_run_id, forked) in &dropped {
                        // A forked Run belongs to another Session; never delete it.
                        if !forked {
                            exec(
                                tx,
                                "DELETE FROM agent_runs
                                 WHERE run_id = ?1 AND scope_kind = 'session' AND scope_id = ?2",
                                params![dropped_run_id, &sid],
                                "Delete replaced session agent_run",
                            )?;
                        }
                    }
                }

                let last_seq =
                    query_session_last_seq(tx, &sid, "Query next session message seq")?;
                let seq = last_seq.checked_add(1).ok_or_else(|| {
                    DomainError::InvalidData("Session message sequence exhausted".into())
                })?;
                let created = AgentSessionMessage {
                    seq,
                    run_id,
                    created_at: now_dt,
                    message,
                    origin,
                    compaction,
                    forked: false,
                };
                let raw_json = serde_json::to_string(&created).map_err(|error| {
                    DomainError::InvalidData(format!("Invalid session message: {error}"))
                })?;
                exec(
                    tx,
                    "INSERT INTO agent_session_messages (session_id, seq, raw_json)
                     VALUES (?1, ?2, ?3)",
                    params![sid, seq as i64, raw_json],
                    "Insert agent_session_message",
                )?;

                if created.message.role == AgentModelRole::User && created.origin.is_none() {
                    session.record_user_message(&created.message, created.created_at);
                    let session_json = serde_json::to_string(&session).map_err(|error| {
                        DomainError::InvalidData(format!(
                            "Failed to serialize Agent session: {error}"
                        ))
                    })?;
                    exec(
                        tx,
                        "UPDATE agent_sessions SET raw_json = ?1, updated_at_ms = ?2 WHERE session_id = ?3",
                        params![session_json, now_ms, sid],
                        "Update agent_session after user message",
                    )?;
                }
                Ok((created, dropped))
            })
            .await?;

        self.delete_dropped_runs_files(session_id, &dropped).await?;
        Ok(created)
    }

    async fn read_session_messages(
        &self,
        session_id: &str,
        query: AgentSessionMessageReadQuery,
    ) -> Result<Vec<AgentSessionMessage>, DomainError> {
        let page = self.read_session_page(session_id, query).await?;
        Ok(page.messages)
    }

    async fn session_last_seq(&self, session_id: &str) -> Result<u64, DomainError> {
        validate_segment(session_id, "session_id")?;
        let sid = session_id.to_owned();
        self.library
            .read_async(move |conn| {
                let _ = load_session_from_conn(conn, &sid)?;
                query_session_last_seq(conn, &sid, "Query session last_seq")
            })
            .await
    }

    async fn read_session_page(
        &self,
        session_id: &str,
        query: AgentSessionMessageReadQuery,
    ) -> Result<AgentSessionPage, DomainError> {
        validate_segment(session_id, "session_id")?;
        let sid = session_id.to_owned();
        self.library
            .read_async(move |conn| {
                let session = load_session_from_conn(conn, &sid)?;
                let (messages, last_seq) = read_session_page_from_conn(conn, &sid, &query)?;
                Ok(AgentSessionPage {
                    session,
                    messages,
                    last_seq,
                })
            })
            .await
    }
}

impl SqliteAgentRepository {
    async fn delete_dropped_runs_files(
        &self,
        session_id: &str,
        dropped: &BTreeMap<String, bool>,
    ) -> Result<(), DomainError> {
        if dropped.is_empty() {
            return Ok(());
        }
        let delete_error = |op, error| {
            DomainError::file_io(
                if op == "inspect" {
                    "inspect replaced session runs"
                } else {
                    "delete replaced session runs"
                },
                session_id,
                error,
            )
        };
        let runs = self.session_dir(session_id)?.join("runs");
        let files = self.open_session_files(session_id).await?;
        let _guard = files.lock.write().await;
        for (run_id, forked) in dropped {
            validate_segment(run_id, "run_id")?;
            for root in SESSION_RESULT_DIRECTORIES {
                remove_optional_dir_with_io(
                    &files.root.join(root).join(run_id),
                    "Session result path",
                    delete_error,
                )
                .await?;
            }
            // A forked Run belongs to another Session.
            if !forked {
                remove_optional_dir_with_io(&runs.join(run_id), "Session run path", delete_error)
                    .await?;
            }
        }
        Ok(())
    }
}

fn stored_results(message: &AgentModelMessage) -> impl Iterator<Item = &str> {
    message
        .parts
        .iter()
        .filter_map(|part| match part {
            AgentModelContentPart::ToolResult { result } => Some(result),
            _ => None,
        })
        .flat_map(|result| {
            let images = result.images.iter().map(|image| image.path.as_str());
            images.chain(result.resource_refs.iter().map(String::as_str))
        })
        .filter(|path| {
            path.split_once('/')
                .is_some_and(|(root, _)| SESSION_RESULT_DIRECTORIES.contains(&root))
        })
}

/// A message can also name a directory, or a file that is gone.
async fn copy_result(
    files: &FileWorkspaceFs,
    path: &str,
    workspace: &Path,
) -> Result<(), DomainError> {
    let copy_error = |error| DomainError::file_io("copy session result", path, error);
    let workspace_path = WorkspacePath::parse(path)?;
    let stored = files.resolve(&workspace_path).await?;
    let is_file = match fs::symlink_metadata(&stored).await {
        Ok(metadata) => metadata.is_file(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(copy_error(error)),
    };
    if is_file {
        let copy = workspace.join(workspace_path.as_str());
        fs::create_dir_all(copy.parent().expect("a result has a directory"))
            .await
            .map_err(copy_error)?;
        fs::copy(&stored, &copy).await.map_err(copy_error)?;
    }
    Ok(())
}
