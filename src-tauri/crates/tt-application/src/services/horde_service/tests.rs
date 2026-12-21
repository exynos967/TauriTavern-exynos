use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Map, Value};

use tt_domain::errors::DomainError;
use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
use tt_ports::repositories::horde_repository::HordeRepository;

use super::{HORDE_RETIRED_MESSAGE, HordeService};
use crate::dto::horde_dto::HordeTextGenerationRequestDto;
use crate::errors::ApplicationError;
use crate::services::generation_runtime::GenerationRuntime;

struct UnusedHordeRepository;

#[async_trait]
impl HordeRepository for UnusedHordeRepository {
    async fn heartbeat(&self) -> Result<(), DomainError> {
        unreachable!("retired HordeService must not touch repository")
    }

    async fn text_workers(&self) -> Result<Value, DomainError> {
        unreachable!()
    }

    async fn text_models(&self) -> Result<Value, DomainError> {
        unreachable!()
    }

    async fn text_model_reference(&self) -> Result<Value, DomainError> {
        unreachable!()
    }

    async fn find_user(&self, _api_key: &str) -> Result<Value, DomainError> {
        unreachable!()
    }

    async fn shared_key(&self, _api_key: &str) -> Result<Option<Value>, DomainError> {
        unreachable!()
    }

    async fn submit_text_generation(
        &self,
        _body: &Value,
        _api_key: &str,
    ) -> Result<Value, DomainError> {
        unreachable!()
    }

    async fn text_generation_status(&self, _task_id: &str) -> Result<Value, DomainError> {
        unreachable!()
    }

    async fn cancel_text_generation(&self, _task_id: &str) -> Result<(), DomainError> {
        unreachable!()
    }
}

#[tokio::test]
async fn all_horde_service_operations_return_retired_validation_error() {
    let policy = resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap();
    let service = HordeService::new(
        Arc::new(UnusedHordeRepository),
        Arc::new(crate::test_support::TestSecretRepository::empty()),
        Arc::new(GenerationRuntime::new(None, false)),
        policy,
    );

    for err in [
        service.check_status().await.unwrap_err(),
        service.text_workers(false).await.unwrap_err(),
        service.text_models(true).await.unwrap_err(),
        service.user_info().await.unwrap_err(),
        service
            .start_text_stream(
                "stream-1".to_string(),
                HordeTextGenerationRequestDto {
                    payload: Map::new(),
                },
            )
            .await
            .unwrap_err(),
    ] {
        assert!(matches!(
            err,
            ApplicationError::ValidationError(msg) if msg == HORDE_RETIRED_MESSAGE
        ));
    }
}
