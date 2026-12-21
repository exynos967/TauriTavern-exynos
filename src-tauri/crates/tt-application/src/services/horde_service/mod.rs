//! Retired application service stub for legacy AI Horde integration.
//!
//! All Horde polling, caching, and HTTP orchestration have been pruned; this stub keeps
//! `tauritavern` compiling cleanly until Stage 2.2 removes the dead commands and wiring.

use std::sync::Arc;

use serde_json::Value;

use tt_domain::ios_policy::IosPolicyActivationReport;
use tt_ports::repositories::horde_repository::HordeRepository;
use tt_ports::repositories::secret_repository::SecretRepository;

use crate::dto::horde_dto::{HordeTextGenerationRequestDto, HordeUserInfoDto};
use crate::errors::ApplicationError;
use crate::services::generation_runtime::GenerationRuntime;

pub const HORDE_RETIRED_MESSAGE: &str = "AI Horde backend has been retired.";

pub struct HordeService;

impl HordeService {
    pub fn new(
        _repository: Arc<dyn HordeRepository>,
        _secret_repository: Arc<dyn SecretRepository>,
        _generation_runtime: Arc<GenerationRuntime>,
        _ios_policy: IosPolicyActivationReport,
    ) -> Self {
        Self
    }

    fn retired() -> ApplicationError {
        ApplicationError::ValidationError(HORDE_RETIRED_MESSAGE.to_string())
    }

    pub async fn check_status(&self) -> Result<(), ApplicationError> {
        Err(Self::retired())
    }

    pub async fn text_workers(&self, _force: bool) -> Result<Value, ApplicationError> {
        Err(Self::retired())
    }

    pub async fn text_models(&self, _force: bool) -> Result<Value, ApplicationError> {
        Err(Self::retired())
    }

    pub async fn user_info(&self) -> Result<HordeUserInfoDto, ApplicationError> {
        Err(Self::retired())
    }

    pub async fn start_text_stream(
        &self,
        _stream_id: String,
        _dto: HordeTextGenerationRequestDto,
    ) -> Result<(), ApplicationError> {
        Err(Self::retired())
    }
}

#[cfg(test)]
mod tests;
