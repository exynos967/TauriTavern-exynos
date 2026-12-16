use async_trait::async_trait;
use chrono::Utc;
use tokio::fs;

use tt_adapter_storage_core::sqlite::rusqlite::{Connection, params};
use tt_adapter_storage_core::sqlite::{
    exec, map_sqlite_error, now_epoch_ms, query_optional, query_vec,
};
use tt_domain::errors::DomainError;
use tt_domain::models::agent::AgentModelRole;
use tt_domain::models::agent::profile::{AgentProfileDefinition, deserialize_profile_definition};
use tt_domain::models::agent::session::{
    AgentSession, AgentSessionMessage, NewAgentSessionMessage,
};
use tt_ports::repositories::agent_run_repository::AgentRunRepository;
use tt_ports::repositories::agent_session_repository::{
    AgentSessionMessageReadQuery, AgentSessionPage, AgentSessionRepository,
};

use super::SqliteAgentRepository;
use super::fs_tree::remove_optional_dir_with_io;
use super::validate_segment;
use super::workspace_fs::SESSION_WORKSPACE_DIRECTORIES;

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

    let limit_i64 = query.limit as i64;
    let raw_rows: Vec<String> = if let Some(before_seq) = query.before_seq {
        query_vec(
            conn,
            "SELECT raw_json FROM agent_session_messages
             WHERE session_id = ?1 AND seq < ?2
             ORDER BY seq DESC
             LIMIT ?3",
            params![session_id, before_seq as i64, limit_i64],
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

    async fn create_session(&self, session: &AgentSession) -> Result<(), DomainError> {
        let directory = self.session_dir(&session.id)?;
        fs::create_dir_all(self.root.join("sessions"))
            .await
            .map_err(|error| DomainError::file_io("create sessions", &session.id, error))?;
        fs::create_dir(&directory)
            .await
            .map_err(|error| DomainError::file_io("create session", &session.id, error))?;
        for root in SESSION_WORKSPACE_DIRECTORIES {
            fs::create_dir_all(directory.join("workspace").join(root))
                .await
                .map_err(|error| {
                    DomainError::file_io("create session workspace", &session.id, error)
                })?;
        }

        let session_id = session.id.clone();
        let raw_json = serde_json::to_string(session).map_err(|error| {
            DomainError::InvalidData(format!("Failed to serialize Agent session: {error}"))
        })?;
        let now = now_epoch_ms();

        let write_res = self
            .library
            .write_async(move |conn| {
                exec(
                    conn,
                    "INSERT INTO agent_sessions (session_id, raw_json, updated_at_ms)
                     VALUES (?1, ?2, ?3)",
                    params![session_id, raw_json, now],
                    "Insert agent_session",
                )?;
                Ok(())
            })
            .await;

        if write_res.is_err() {
            let _ = fs::remove_dir_all(&directory).await;
        }
        write_res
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

        let sid = session_id.to_owned();
        let now_dt = Utc::now();
        let now_ms = now_epoch_ms();
        self.library
            .tx_async(move |tx| {
                let mut session = load_session_from_conn(tx, &sid)?;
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
                Ok(created)
            })
            .await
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
