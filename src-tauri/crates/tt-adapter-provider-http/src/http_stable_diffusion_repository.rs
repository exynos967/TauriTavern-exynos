//! Retired stub for the legacy built-in Stable Diffusion HTTP adapter.
//!
//! Image generation and ComfyUI workflows connect externally via MCP servers or
//! `UserEndpointAccess` scripts. This minimal stub keeps `tauritavern` compiling until
//! Stage 2.2 removes the dead command and repository wiring.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::watch;

use tt_adapter_http::HttpClientPool;
use tt_domain::errors::DomainError;
use tt_ports::repositories::stable_diffusion_repository::{
    SdRouteRequest, SdRouteResponse, StableDiffusionRepository,
};

pub const STABLE_DIFFUSION_RETIRED_MESSAGE: &str = "Built-in Stable Diffusion backend has been retired; connect ComfyUI or image generation externally via MCP servers or UserEndpointAccess scripts.";

pub struct HttpStableDiffusionRepository;

impl HttpStableDiffusionRepository {
    pub fn new(_http_clients: Arc<HttpClientPool>, _comfy_workflows_dir: PathBuf) -> Self {
        Self
    }
}

#[async_trait]
impl StableDiffusionRepository for HttpStableDiffusionRepository {
    async fn handle(
        &self,
        _request: SdRouteRequest,
        _cancel: watch::Receiver<bool>,
    ) -> Result<SdRouteResponse, DomainError> {
        Err(DomainError::InvalidData(
            STABLE_DIFFUSION_RETIRED_MESSAGE.to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use serde_json::json;
    use tokio::sync::watch;

    use super::{HttpStableDiffusionRepository, STABLE_DIFFUSION_RETIRED_MESSAGE};
    use tt_adapter_http::HttpClientPool;
    use tt_domain::errors::DomainError;
    use tt_ports::repositories::stable_diffusion_repository::{
        SdRouteCredentials, SdRouteRequest, StableDiffusionRepository,
    };

    #[tokio::test]
    async fn builtin_stable_diffusion_repository_is_retired() {
        let repository = HttpStableDiffusionRepository::new(
            Arc::new(HttpClientPool::new("TauriTavern/test")),
            PathBuf::from("/tmp/unused"),
        );
        let (_tx, rx) = watch::channel(false);
        let err = repository
            .handle(
                SdRouteRequest {
                    path: "comfy/generate".to_string(),
                    body: json!({}),
                    credentials: SdRouteCredentials::None,
                },
                rx,
            )
            .await
            .expect_err("retired SD backend must fail fast");

        assert!(
            matches!(err, DomainError::InvalidData(msg) if msg == STABLE_DIFFUSION_RETIRED_MESSAGE)
        );
    }
}
