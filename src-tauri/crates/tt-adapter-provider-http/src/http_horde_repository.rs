//! Retired stub for the legacy AI Horde HTTP client.
//!
//! Kept minimal so `tauritavern` compiles cleanly until Stage 2.2 removes the dead
//! Horde commands and repository wiring.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use tt_adapter_http::HttpClientPool;
use tt_domain::errors::DomainError;
use tt_ports::repositories::horde_repository::HordeRepository;

pub const HORDE_RETIRED_MESSAGE: &str = "AI Horde backend has been retired.";

pub struct HttpHordeRepository;

impl HttpHordeRepository {
    pub fn new(_http_clients: Arc<HttpClientPool>, _client_agent: impl Into<String>) -> Self {
        Self
    }

    fn retired() -> DomainError {
        DomainError::InvalidData(HORDE_RETIRED_MESSAGE.to_string())
    }
}

#[async_trait]
impl HordeRepository for HttpHordeRepository {
    async fn heartbeat(&self) -> Result<(), DomainError> {
        Err(Self::retired())
    }

    async fn text_workers(&self) -> Result<Value, DomainError> {
        Err(Self::retired())
    }

    async fn text_models(&self) -> Result<Value, DomainError> {
        Err(Self::retired())
    }

    async fn text_model_reference(&self) -> Result<Value, DomainError> {
        Err(Self::retired())
    }

    async fn find_user(&self, _api_key: &str) -> Result<Value, DomainError> {
        Err(Self::retired())
    }

    async fn shared_key(&self, _api_key: &str) -> Result<Option<Value>, DomainError> {
        Err(Self::retired())
    }

    async fn submit_text_generation(
        &self,
        _body: &Value,
        _api_key: &str,
    ) -> Result<Value, DomainError> {
        Err(Self::retired())
    }

    async fn text_generation_status(&self, _task_id: &str) -> Result<Value, DomainError> {
        Err(Self::retired())
    }

    async fn cancel_text_generation(&self, _task_id: &str) -> Result<(), DomainError> {
        Err(Self::retired())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::{HORDE_RETIRED_MESSAGE, HttpHordeRepository};
    use tt_adapter_http::HttpClientPool;
    use tt_domain::errors::DomainError;
    use tt_ports::repositories::horde_repository::HordeRepository;

    #[tokio::test]
    async fn horde_repository_is_retired() {
        let repository = HttpHordeRepository::new(
            Arc::new(HttpClientPool::new("TauriTavern/test")),
            "TauriTavern:test",
        );

        let err = repository.heartbeat().await.unwrap_err();
        assert!(matches!(err, DomainError::InvalidData(msg) if msg == HORDE_RETIRED_MESSAGE));

        let err = repository
            .submit_text_generation(&json!({"prompt": "hi"}), "0000000000")
            .await
            .unwrap_err();
        assert!(matches!(err, DomainError::InvalidData(msg) if msg == HORDE_RETIRED_MESSAGE));
    }
}
