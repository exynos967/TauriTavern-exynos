use async_trait::async_trait;
use chrono::Utc;
use tokio::fs;

use tt_adapter_storage_core::sqlite::rusqlite::{OptionalExtension, params};
use tt_adapter_storage_core::sqlite::{map_sqlite_error, now_epoch_ms};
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
use super::validate_segment;
use super::workspace_fs::SESSION_WORKSPACE_DIRECTORIES;

fn load_session_from_conn(
    conn: &tt_adapter_storage_core::sqlite::rusqlite::Connection,
    session_id: &str,
) -> Result<AgentSession, DomainError> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT raw_json FROM agent_sessions WHERE session_id = ?1",
            [session_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| map_sqlite_error("Load agent_session", e))?;
    let Some(raw) = raw else {
        return Err(DomainError::NotFound(format!(
            "Agent session not found: {session_id}"
        )));
    };
    let session: AgentSession = serde_json::from_str(&raw).map_err(|error| {
        DomainError::InvalidData(format!("Invalid agent session {session_id}: {error}"))
    })?;
    if session.id != session_id {
        return Err(DomainError::InvalidData(format!(
            "Agent session identity mismatch: {session_id}"
        )));
    }
    Ok(session)
}

fn read_session_page_from_conn(
    conn: &tt_adapter_storage_core::sqlite::rusqlite::Connection,
    session_id: &str,
    query: &AgentSessionMessageReadQuery,
) -> Result<(Vec<AgentSessionMessage>, u64), DomainError> {
    if query.limit == 0 {
        return Err(DomainError::InvalidData(
            "Session history limit must be positive".into(),
        ));
    }
    let last_seq: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM agent_session_messages WHERE session_id = ?1",
            [session_id],
            |r| r.get(0),
        )
        .map_err(|e| map_sqlite_error("Query agent_session last_seq", e))?;

    let limit_i64 = query.limit as i64;
    let raw_rows: Vec<String> = if let Some(before_seq) = query.before_seq {
        let mut stmt = conn
            .prepare_cached(
                "SELECT raw_json FROM agent_session_messages
                 WHERE session_id = ?1 AND seq < ?2
                 ORDER BY seq DESC
                 LIMIT ?3",
            )
            .map_err(|e| map_sqlite_error("Prepare agent_session_messages before_seq", e))?;
        let rows = stmt
            .query_map(params![session_id, before_seq as i64, limit_i64], |r| {
                r.get::<_, String>(0)
            })
            .map_err(|e| map_sqlite_error("Query agent_session_messages before_seq", e))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| map_sqlite_error("Read agent_session_messages row", e))?
    } else {
        let mut stmt = conn
            .prepare_cached(
                "SELECT raw_json FROM agent_session_messages
                 WHERE session_id = ?1
                 ORDER BY seq DESC
                 LIMIT ?2",
            )
            .map_err(|e| map_sqlite_error("Prepare agent_session_messages tail", e))?;
        let rows = stmt
            .query_map(params![session_id, limit_i64], |r| r.get::<_, String>(0))
            .map_err(|e| map_sqlite_error("Query agent_session_messages tail", e))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| map_sqlite_error("Read agent_session_messages row", e))?
    };

    let mut page = Vec::with_capacity(raw_rows.len());
    for raw in raw_rows.into_iter().rev() {
        let entry: AgentSessionMessage = serde_json::from_str(&raw).map_err(|error| {
            DomainError::InvalidData(format!("Invalid session history in {session_id}: {error}"))
        })?;
        page.push(entry);
    }

    Ok((page, last_seq.max(0) as u64))
}

#[async_trait]
impl AgentSessionRepository for SqliteAgentRepository {
    async fn load_session_profile(&self) -> Result<Option<AgentProfileDefinition>, DomainError> {
        self.library
            .read_async(|conn| {
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT raw_json FROM agent_session_meta WHERE key = 'profile'",
                        [],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Load agent_session profile", e))?;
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
                conn.execute(
                    "INSERT OR REPLACE INTO agent_session_meta (key, raw_json, updated_at_ms)
                     VALUES ('profile', ?1, ?2)",
                    params![raw_json, now],
                )
                .map_err(|e| map_sqlite_error("Save agent_session profile", e))?;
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
                conn.execute(
                    "INSERT INTO agent_sessions (session_id, raw_json, updated_at_ms)
                     VALUES (?1, ?2, ?3)",
                    params![session_id, raw_json, now],
                )
                .map_err(|e| map_sqlite_error("Insert agent_session", e))?;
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
                let mut stmt = conn
                    .prepare_cached("SELECT session_id, raw_json FROM agent_sessions")
                    .map_err(|e| map_sqlite_error("Prepare list agent_sessions", e))?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .map_err(|e| map_sqlite_error("Query list agent_sessions", e))?;
                let mut sessions = Vec::new();
                for row in rows {
                    let (session_id, raw) =
                        row.map_err(|e| map_sqlite_error("Read agent_session row", e))?;
                    let session: AgentSession = serde_json::from_str(&raw).map_err(|error| {
                        DomainError::InvalidData(format!(
                            "Invalid agent session {session_id}: {error}"
                        ))
                    })?;
                    if session.id != session_id {
                        return Err(DomainError::InvalidData(format!(
                            "Agent session identity mismatch: {session_id}"
                        )));
                    }
                    sessions.push(session);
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
                tx.execute(
                    "UPDATE agent_sessions SET raw_json = ?1, updated_at_ms = ?2 WHERE session_id = ?3",
                    params![raw_json, now, sid],
                )
                .map_err(|e| map_sqlite_error("Rename agent_session", e))?;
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
                tx.execute(
                    "DELETE FROM agent_runs WHERE scope_kind = 'session' AND scope_id = ?1",
                    [&sid],
                )
                .map_err(|e| map_sqlite_error("Delete session agent_runs", e))?;
                tx.execute("DELETE FROM agent_sessions WHERE session_id = ?1", [&sid])
                    .map_err(|e| map_sqlite_error("Delete agent_session", e))?;
                Ok(())
            })
            .await?;

        match fs::symlink_metadata(&directory).await {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(DomainError::InvalidData(format!(
                    "Session path is not a directory: {}",
                    directory.display()
                )));
            }
            Ok(_) => match fs::remove_dir_all(&directory).await {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(DomainError::file_io("delete session", session_id, error)),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(DomainError::file_io("inspect session", session_id, error)),
        }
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
                let last_seq: i64 = tx
                    .query_row(
                        "SELECT COALESCE(MAX(seq), 0) FROM agent_session_messages WHERE session_id = ?1",
                        [&sid],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("Query next session message seq", e))?;
                let seq = (last_seq.max(0) as u64)
                    .checked_add(1)
                    .ok_or_else(|| {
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
                tx.execute(
                    "INSERT INTO agent_session_messages (session_id, seq, raw_json)
                     VALUES (?1, ?2, ?3)",
                    params![sid, seq as i64, raw_json],
                )
                .map_err(|e| map_sqlite_error("Insert agent_session_message", e))?;

                if created.message.role == AgentModelRole::User && created.origin.is_none() {
                    session.record_user_message(&created.message, created.created_at);
                    let session_json = serde_json::to_string(&session).map_err(|error| {
                        DomainError::InvalidData(format!(
                            "Failed to serialize Agent session: {error}"
                        ))
                    })?;
                    tx.execute(
                        "UPDATE agent_sessions SET raw_json = ?1, updated_at_ms = ?2 WHERE session_id = ?3",
                        params![session_json, now_ms, sid],
                    )
                    .map_err(|e| map_sqlite_error("Update agent_session after user message", e))?;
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
                let last_seq: i64 = conn
                    .query_row(
                        "SELECT COALESCE(MAX(seq), 0) FROM agent_session_messages WHERE session_id = ?1",
                        [&sid],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("Query session last_seq", e))?;
                Ok(last_seq.max(0) as u64)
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
