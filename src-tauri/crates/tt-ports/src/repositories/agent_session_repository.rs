use async_trait::async_trait;

use tt_domain::errors::DomainError;
use tt_domain::models::agent::profile::AgentProfileDefinition;
use tt_domain::models::agent::session::{
    AgentSession, AgentSessionMessage, NewAgentSessionMessage,
};

/// The latest `limit` messages before `before_seq`, or before the end of the history.
#[derive(Debug, Clone)]
pub struct AgentSessionMessageReadQuery {
    pub before_seq: Option<u64>,
    /// Positive result limit. Public API bounds are applied by the application.
    pub limit: usize,
}

#[derive(Debug, Clone)]
pub struct AgentSessionForkSource {
    pub session_id: String,
    pub before_seq: Option<u64>,
}

/// Combined result of loading a session, one history page, and its latest sequence number.
#[derive(Debug, Clone)]
pub struct AgentSessionPage {
    pub session: AgentSession,
    pub messages: Vec<AgentSessionMessage>,
    pub last_seq: u64,
}

#[async_trait]
pub trait AgentSessionRepository: Send + Sync {
    async fn load_session_profile(&self) -> Result<Option<AgentProfileDefinition>, DomainError>;

    async fn save_session_profile(
        &self,
        profile: &AgentProfileDefinition,
    ) -> Result<(), DomainError>;

    async fn create_session(
        &self,
        session: &AgentSession,
        source: Option<&AgentSessionForkSource>,
    ) -> Result<(), DomainError>;

    async fn load_session(&self, session_id: &str) -> Result<AgentSession, DomainError>;

    async fn list_sessions(&self) -> Result<Vec<AgentSession>, DomainError>;

    async fn rename_session(
        &self,
        session_id: &str,
        title: &str,
    ) -> Result<AgentSession, DomainError>;

    async fn delete_session(&self, session_id: &str) -> Result<(), DomainError>;

    /// With `before_seq`, the entry takes the place of the messages from there on; their Runs and results are deleted.
    async fn append_session_message(
        &self,
        session_id: &str,
        before_seq: Option<u64>,
        entry: NewAgentSessionMessage,
    ) -> Result<AgentSessionMessage, DomainError>;

    async fn read_session_messages(
        &self,
        session_id: &str,
        query: AgentSessionMessageReadQuery,
    ) -> Result<Vec<AgentSessionMessage>, DomainError>;

    async fn session_last_seq(&self, session_id: &str) -> Result<u64, DomainError>;

    /// Loads session metadata, one page of messages, and `last_seq` in a single read lock.
    async fn read_session_page(
        &self,
        session_id: &str,
        query: AgentSessionMessageReadQuery,
    ) -> Result<AgentSessionPage, DomainError> {
        let session = self.load_session(session_id).await?;
        let messages = self.read_session_messages(session_id, query).await?;
        let last_seq = self.session_last_seq(session_id).await?;
        Ok(AgentSessionPage {
            session,
            messages,
            last_seq,
        })
    }
}
