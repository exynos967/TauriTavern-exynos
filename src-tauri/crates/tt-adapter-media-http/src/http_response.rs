//! Shared HTTP response status/JSON helpers for media & auxiliary HTTP adapters
//! (TTS, Embeddings).

use reqwest::{RequestBuilder, StatusCode};
use serde_json::Value;

use tt_adapter_http::upstream;
use tt_domain::errors::DomainError;

pub(crate) async fn send_json_with(
    request: RequestBuilder,
    invalid_json_prefix: &str,
    map_error: impl FnOnce(StatusCode, &str) -> DomainError,
) -> Result<Value, DomainError> {
    let response = request.send().await.map_err(upstream::request_failure)?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(map_error(status, &body));
    }

    let body = upstream::read_body(response).await?;
    serde_json::from_slice(&body)
        .map_err(|error| DomainError::InternalError(format!("{invalid_json_prefix}: {error}")))
}

pub(crate) fn classify_http_status(
    status: StatusCode,
    message: String,
    is_transient: bool,
    format_error: impl FnOnce(String) -> String,
) -> DomainError {
    match status {
        StatusCode::BAD_REQUEST => DomainError::InvalidData(message),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            DomainError::AuthenticationError(message)
        }
        StatusCode::TOO_MANY_REQUESTS => DomainError::rate_limited(format_error(message)),
        _ if is_transient => DomainError::transient(format_error(message)),
        _ => DomainError::InternalError(format_error(message)),
    }
}

pub(crate) fn extract_json_error_message(value: &Value, pointers: &[&str]) -> Option<String> {
    pointers.iter().find_map(|pointer| {
        value
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|message| !message.is_empty())
            .map(str::to_string)
    })
}

pub(crate) fn is_retryable_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 425 | 429 | 500 | 502 | 503 | 504)
}
