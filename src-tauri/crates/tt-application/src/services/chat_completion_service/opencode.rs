use crate::errors::ApplicationError;
pub(in crate::services) use tt_ports::repositories::chat_completion_repository::OpenCodeApiFormat;

pub(in crate::services) fn resolve_format(
    endpoint: &str,
    api_format: &str,
) -> Result<OpenCodeApiFormat, ApplicationError> {
    OpenCodeApiFormat::resolve_format(endpoint, api_format).map_err(ApplicationError::from)
}

pub(super) fn base_url(endpoint: &str) -> Result<&'static str, ApplicationError> {
    OpenCodeApiFormat::base_url(endpoint).map_err(ApplicationError::from)
}
