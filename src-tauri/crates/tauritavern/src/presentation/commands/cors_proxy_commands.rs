use std::future::Future;
use std::sync::Arc;

use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use tauri::http::StatusCode;
use tauri::{Manager, ResourceId, State, WebviewWindow};
use tokio::sync::watch;

use super::byte_reader_commands::ByteResource;
use super::chunk_body::chunk_bytes_from_request;
use crate::app::AppState;
use crate::presentation::commands::helpers::{log_command, map_command_error};
use crate::presentation::commands::user_endpoint_access::ensure_user_endpoint_access;
use crate::presentation::errors::CommandError;
use tt_application::dto::cors_proxy_dto::CorsProxyRequestDto;

const REQUEST_HEADER: &str = "cors-proxy-request";
const READ_CHUNK_BYTES: usize = 64 * 1024;

/// Header values on both sides are WebIDL ByteStrings: one character per byte.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestMetadata {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    locale: String,
    #[serde(default)]
    request_id: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CorsProxyResponseDto {
    status: u16,
    status_text: &'static str,
    headers: Vec<(String, String)>,
    rid: Option<ResourceId>,
}

#[tauri::command]
pub async fn send_cors_proxy_request(
    request: tauri::ipc::Request<'_>,
    window: WebviewWindow,
    app_state: State<'_, Arc<AppState>>,
) -> Result<CorsProxyResponseDto, CommandError> {
    log_command("send_cors_proxy_request");

    let metadata = request_metadata(&request)?;
    let headers = metadata
        .headers
        .into_iter()
        .map(|(name, value)| {
            let value = byte_string_bytes(&value).ok_or_else(|| {
                CommandError::BadRequest(format!("Header {name} is not a ByteString"))
            })?;
            Ok((name, value))
        })
        .collect::<Result<_, CommandError>>()?;
    let dto = CorsProxyRequestDto {
        method: metadata.method,
        url: metadata.url,
        headers,
        body: chunk_bytes_from_request(&request)?.into_owned(),
    };

    let service = &app_state.services.providers.cors_proxy_service;
    let proxy_request = service
        .prepare_request(dto)
        .map_err(map_command_error("CORS proxy request is invalid"))?;
    let registered = metadata
        .request_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| {
            service
                .register_request(id)
                .map_err(map_command_error("CORS proxy request registration failed"))
        })
        .transpose()?;
    let mut cancel_rx = registered.as_ref().map(|req| req.receiver());

    run_cancellable(
        cancel_rx.as_mut(),
        ensure_user_endpoint_access(
            Some(&proxy_request.url),
            &metadata.locale,
            &window,
            &app_state.services.platform.user_endpoint_access_service,
        ),
    )
    .await?;
    let response = run_cancellable(cancel_rx.as_mut(), async {
        service
            .send(proxy_request)
            .await
            .map_err(map_command_error("CORS proxy request failed"))
    })
    .await?;

    if registered.as_ref().is_some_and(|req| req.is_cancelled()) {
        return Err(cancelled_error());
    }

    Ok(CorsProxyResponseDto {
        status: response.status,
        status_text: StatusCode::from_u16(response.status)
            .ok()
            .and_then(|status| status.canonical_reason())
            .unwrap_or_default(),
        headers: response
            .headers
            .into_iter()
            .map(|(name, value)| (name, byte_string(&value)))
            .collect(),
        rid: response.body.map(|body| {
            window
                .resources_table()
                .add(ByteResource::new(body, READ_CHUNK_BYTES))
        }),
    })
}

#[tauri::command]
pub async fn cancel_cors_proxy_request(
    request_id: String,
    app_state: State<'_, Arc<AppState>>,
) -> Result<bool, CommandError> {
    log_command("cancel_cors_proxy_request");
    let trimmed = request_id.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }
    Ok(app_state
        .services
        .providers
        .cors_proxy_service
        .cancel_request(trimmed))
}

fn cancelled_error() -> CommandError {
    CommandError::Cancelled("CORS proxy request cancelled".to_string())
}

async fn wait_for_cancel(cancel_rx: Option<&mut watch::Receiver<bool>>) {
    match cancel_rx {
        Some(rx) => {
            let _ = rx.wait_for(|cancelled| *cancelled).await;
        }
        None => std::future::pending::<()>().await,
    }
}

async fn run_cancellable<T>(
    cancel_rx: Option<&mut watch::Receiver<bool>>,
    fut: impl Future<Output = Result<T, CommandError>>,
) -> Result<T, CommandError> {
    tokio::select! {
        biased;
        _ = wait_for_cancel(cancel_rx) => Err(cancelled_error()),
        result = fut => result,
    }
}

fn request_metadata(request: &tauri::ipc::Request<'_>) -> Result<RequestMetadata, CommandError> {
    let invalid = || CommandError::BadRequest(format!("Invalid {REQUEST_HEADER} header"));
    let encoded = request
        .headers()
        .get(REQUEST_HEADER)
        .ok_or_else(|| CommandError::BadRequest(format!("Missing {REQUEST_HEADER} header")))?
        .to_str()
        .map_err(|_| invalid())?;
    let json = percent_decode_str(encoded)
        .decode_utf8()
        .map_err(|_| invalid())?;
    serde_json::from_str(&json).map_err(|_| invalid())
}

fn byte_string_bytes(value: &str) -> Option<Vec<u8>> {
    value
        .chars()
        .map(|character| u8::try_from(character).ok())
        .collect()
}

fn byte_string(bytes: &[u8]) -> String {
    bytes.iter().copied().map(char::from).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_metadata_deserializes_optional_camel_case_request_id() {
        let with_id: RequestMetadata = serde_json::from_str(
            r#"{"method":"GET","url":"https://example.com","headers":[],"locale":"en","requestId":"req-42"}"#,
        )
        .unwrap();
        assert_eq!(with_id.request_id.as_deref(), Some("req-42"));

        let without_id: RequestMetadata = serde_json::from_str(
            r#"{"method":"GET","url":"https://example.com","headers":[],"locale":"en"}"#,
        )
        .unwrap();
        assert_eq!(without_id.request_id, None);
    }

    #[tokio::test]
    async fn run_cancellable_aborts_pending_stage_when_cancelled() {
        let (tx, mut rx) = watch::channel(false);
        let cancel_task = tokio::spawn(async move {
            tokio::task::yield_now().await;
            let _ = tx.send(true);
        });

        let result: Result<(), CommandError> =
            run_cancellable(Some(&mut rx), std::future::pending()).await;
        cancel_task.await.unwrap();
        assert!(matches!(result, Err(CommandError::Cancelled(_))));
    }

    #[test]
    fn byte_string_round_trips_every_byte_from_0x00_through_0xff() {
        assert_eq!(byte_string(&[]), "");
        assert_eq!(byte_string_bytes(""), Some(Vec::new()));

        let all_bytes: Vec<u8> = (0u8..=u8::MAX).collect();
        let encoded = byte_string(&all_bytes);
        let chars: Vec<char> = encoded.chars().collect();
        assert_eq!(chars.len(), 256);
        assert_eq!(chars[0x00], '\u{0000}');
        assert_eq!(chars[0x7F], '\u{007F}');
        assert_eq!(chars[0x80], '\u{0080}');
        assert_eq!(chars[0xFF], '\u{00FF}');

        let decoded = byte_string_bytes(&encoded).expect("every byte 0x00..=0xFF must round-trip");
        assert_eq!(decoded, all_bytes);
    }

    #[test]
    fn byte_string_bytes_rejects_code_points_above_u00ff() {
        for invalid in [
            "\u{0100}",
            "header-\u{0100}-value",
            "你好",
            "prefix-你好",
            "🦀",
            "token-🦀",
        ] {
            assert_eq!(
                byte_string_bytes(invalid),
                None,
                "non-ByteString `{invalid:?}` must be rejected"
            );
        }
    }
}
