//! Retired application service stub for legacy built-in Stable Diffusion routes.
//!
//! Kept minimal so `tauritavern` compiles cleanly until Stage 2.2 removes the dead
//! Tauri commands and service wiring.

use std::sync::Arc;

use serde_json::Value;
use url::Url;

use crate::dto::stable_diffusion_dto::SdRouteResponseDto;
use crate::errors::ApplicationError;
use tt_ports::repositories::secret_repository::SecretRepository;
use tt_ports::repositories::stable_diffusion_repository::StableDiffusionRepository;

const STABLE_DIFFUSION_RETIRED_MESSAGE: &str = "Built-in Stable Diffusion backend has been retired; connect ComfyUI or image generation externally via MCP servers or UserEndpointAccess scripts.";

pub struct StableDiffusionService;

impl StableDiffusionService {
    pub fn new(
        _repository: Arc<dyn StableDiffusionRepository>,
        _secret_repository: Arc<dyn SecretRepository>,
    ) -> Self {
        Self
    }

    pub fn resolve_user_endpoint(
        &self,
        _path: &str,
        _body: &Value,
    ) -> Result<Option<Url>, ApplicationError> {
        Ok(None)
    }

    pub async fn handle_request(
        &self,
        _request_id: &str,
        _path: String,
        _body: Value,
    ) -> Result<SdRouteResponseDto, ApplicationError> {
        Err(ApplicationError::ValidationError(
            STABLE_DIFFUSION_RETIRED_MESSAGE.to_string(),
        ))
    }

    pub fn cancel_request(&self, _request_id: &str) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use serde_json::json;
    use tokio::sync::watch;

    use super::{STABLE_DIFFUSION_RETIRED_MESSAGE, StableDiffusionService};
    use crate::errors::ApplicationError;
    use tt_domain::errors::DomainError;
    use tt_ports::repositories::stable_diffusion_repository::{
        SdRouteRequest, SdRouteResponse, StableDiffusionRepository,
    };

    struct UnusedSdRepository;

    #[async_trait]
    impl StableDiffusionRepository for UnusedSdRepository {
        async fn handle(
            &self,
            _request: SdRouteRequest,
            _cancel: watch::Receiver<bool>,
        ) -> Result<SdRouteResponse, DomainError> {
            unreachable!("retired service must reject before touching repository")
        }
    }

    #[tokio::test]
    async fn handle_request_returns_retired_validation_error() {
        let service = StableDiffusionService::new(
            Arc::new(UnusedSdRepository),
            Arc::new(crate::test_support::TestSecretRepository::empty()),
        );
        assert_eq!(
            service
                .resolve_user_endpoint("comfy/generate", &json!({}))
                .unwrap(),
            None
        );
        assert!(!service.cancel_request("req-1"));

        let err = service
            .handle_request("req-1", "generate".to_string(), json!({}))
            .await
            .expect_err("retired SD service must fail");
        assert!(matches!(
            err,
            ApplicationError::ValidationError(msg) if msg == STABLE_DIFFUSION_RETIRED_MESSAGE
        ));
    }
}
