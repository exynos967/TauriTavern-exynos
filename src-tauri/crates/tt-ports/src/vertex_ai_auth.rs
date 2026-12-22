use async_trait::async_trait;

use tt_domain::errors::DomainError;

/// Exchanges a Google Cloud Vertex AI service-account JSON credential for a short-lived
/// OAuth2 bearer access token.
///
/// Exposed as a port so HTTP adapters such as `tt-adapter-media-http` can authenticate
/// Vertex AI embedding requests without depending on JWT signing crates or `tt-adapter-llm-http`.
#[async_trait]
pub trait VertexAiAccessTokenProvider: Send + Sync {
    async fn get_service_account_access_token(
        &self,
        service_account_json: &str,
    ) -> Result<String, DomainError>;
}
