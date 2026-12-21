use async_trait::async_trait;

use tt_domain::errors::DomainError;
use tt_domain::models::llm_connection::{
    LlmConnectionDefinition, LlmConnectionId, LlmConnectionSummary,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmConnectionSecretWrite {
    pub key: String,
    pub value: String,
    pub label: String,
}

#[async_trait]
pub trait LlmConnectionRepository: Send + Sync {
    async fn list_connections(&self) -> Result<Vec<LlmConnectionSummary>, DomainError>;

    async fn load_connection(
        &self,
        id: &LlmConnectionId,
    ) -> Result<Option<LlmConnectionDefinition>, DomainError>;

    async fn save_connection(
        &self,
        connection: &LlmConnectionDefinition,
    ) -> Result<(), DomainError>;

    async fn create_connection(
        &self,
        connection: &LlmConnectionDefinition,
    ) -> Result<(), DomainError> {
        if self.load_connection(&connection.id).await?.is_some() {
            return Err(DomainError::Conflict(format!(
                "LLM connection `{}` already exists",
                connection.id.as_str()
            )));
        }
        self.save_connection(connection).await
    }

    async fn save_connection_with_secret(
        &self,
        connection: &LlmConnectionDefinition,
        create_only: bool,
        secret: Option<&LlmConnectionSecretWrite>,
    ) -> Result<LlmConnectionDefinition, DomainError> {
        if secret.is_some() {
            return Err(DomainError::InternalError(
                "Atomic secret write is not supported by this repository".to_string(),
            ));
        }
        if create_only {
            self.create_connection(connection).await?;
        } else {
            self.save_connection(connection).await?;
        }
        Ok(connection.clone())
    }

    async fn delete_connection(&self, id: &LlmConnectionId) -> Result<(), DomainError>;
}
