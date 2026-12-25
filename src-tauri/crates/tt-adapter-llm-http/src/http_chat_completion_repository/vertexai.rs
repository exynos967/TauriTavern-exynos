use std::borrow::Cow;

use serde_json::{Value, json};

use tt_domain::errors::DomainError;
use tt_domain::models::claude_model::thinking_binding_beta;
use tt_ports::generation_stream::{GenerationCancelReceiver, GenerationStreamSender};
use tt_ports::repositories::chat_completion_repository::{
    ChatCompletionApiConfig, ChatCompletionRepositoryGenerateResponse, ChatCompletionStreamDelta,
};

use super::claude;
use super::gemini;
use super::vertexai_auth;
use super::{GenerationRequest, HttpChatCompletionRepository, response_format};
use crate::provider_request::ProviderRequest;
use crate::provider_response::read_upstream_json_body;

const PROVIDER_NAME: &str = "Google Vertex AI";
const CLAUDE_PROVIDER_NAME: &str = "Google Vertex AI Claude";

pub(super) async fn list_models(
    _repository: &HttpChatCompletionRepository,
    _config: &ChatCompletionApiConfig,
) -> Result<Value, DomainError> {
    Ok(json!({ "bypass": true, "data": [] }))
}

pub(super) async fn generate(
    repository: &HttpChatCompletionRepository,
    config: &ChatCompletionApiConfig,
    endpoint_path: &str,
    payload: &Value,
) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
    if is_anthropic_raw_predict_endpoint(endpoint_path) {
        let (model, response) =
            send_claude_request(repository, config, endpoint_path, payload, false).await?;
        let body = read_upstream_json_body(CLAUDE_PROVIDER_NAME, "generate", response).await?;
        return Ok(claude::finish_response(
            CLAUDE_PROVIDER_NAME,
            payload,
            Some(model),
            body,
        ));
    }

    let response = send(
        repository,
        config,
        endpoint_path,
        payload,
        false,
        PROVIDER_NAME,
    )
    .await?;
    gemini::finish_non_stream(PROVIDER_NAME, response).await
}

pub(super) async fn generate_stream(
    repository: &HttpChatCompletionRepository,
    config: &ChatCompletionApiConfig,
    endpoint_path: &str,
    payload: &Value,
    sender: GenerationStreamSender,
    cancel: GenerationCancelReceiver,
) -> Result<(), DomainError> {
    if is_anthropic_raw_predict_endpoint(endpoint_path) {
        let (model, response) =
            send_claude_request(repository, config, endpoint_path, payload, true).await?;
        return HttpChatCompletionRepository::stream_sse_maybe_cache_logged(
            CLAUDE_PROVIDER_NAME,
            payload,
            Some(model),
            response,
            sender,
            cancel,
        )
        .await;
    }

    let response = send(
        repository,
        config,
        endpoint_path,
        payload,
        true,
        PROVIDER_NAME,
    )
    .await?;
    gemini::stream_generate_content_with_native(PROVIDER_NAME, response, sender, cancel).await
}

pub(super) async fn generate_with_deltas(
    repository: &HttpChatCompletionRepository,
    config: &ChatCompletionApiConfig,
    endpoint_path: &str,
    payload: &Value,
    on_delta: &mut (dyn FnMut(ChatCompletionStreamDelta) + Send),
) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
    if is_anthropic_raw_predict_endpoint(endpoint_path) {
        let (model, response) =
            send_claude_request(repository, config, endpoint_path, payload, true).await?;
        let body = claude::consume_message_stream(CLAUDE_PROVIDER_NAME, response, on_delta).await?;
        return Ok(claude::finish_response(
            CLAUDE_PROVIDER_NAME,
            payload,
            Some(model),
            body,
        ));
    }

    let response = send(
        repository,
        config,
        endpoint_path,
        payload,
        true,
        PROVIDER_NAME,
    )
    .await?;
    gemini::finish_with_deltas(PROVIDER_NAME, response, on_delta).await
}

async fn send_claude_request<'a>(
    repository: &HttpChatCompletionRepository,
    config: &ChatCompletionApiConfig,
    endpoint_path: &'a str,
    payload: &Value,
    stream: bool,
) -> Result<(&'a str, reqwest::Response), DomainError> {
    let model = extract_anthropic_model_id(endpoint_path).ok_or_else(|| {
        DomainError::InvalidData(format!(
            "Vertex AI Claude endpoint path is missing model id: {endpoint_path}"
        ))
    })?;
    let response = send(
        repository,
        config,
        endpoint_path,
        payload,
        stream,
        CLAUDE_PROVIDER_NAME,
    )
    .await?;

    Ok((model, response))
}

/// Uses a placeholder token; only sending may exchange service-account credentials.
pub(super) fn unsigned_generation_request<'a>(
    config: &ChatCompletionApiConfig,
    endpoint_path: &str,
    payload: &'a Value,
    stream: bool,
) -> Result<GenerationRequest<'a>, DomainError> {
    let access_token = service_account(config).map(|_| "access-token");
    generation_request(config, endpoint_path, payload, stream, access_token)
}

/// `access_token` must belong to `service_account(config)`.
fn generation_request<'a>(
    config: &ChatCompletionApiConfig,
    endpoint_path: &str,
    payload: &'a Value,
    stream: bool,
    access_token: Option<&str>,
) -> Result<GenerationRequest<'a>, DomainError> {
    let claude = is_anthropic_raw_predict_endpoint(endpoint_path);
    let (path, body) = if claude {
        if !payload.is_object() {
            return Err(DomainError::InvalidData(
                "Vertex AI payload must be a JSON object".to_string(),
            ));
        }
        (
            anthropic_endpoint_path(endpoint_path, stream)?,
            Cow::Borrowed(payload),
        )
    } else {
        let (model, body) = gemini::model_and_body(payload, "Vertex AI")?;
        let method = gemini::generation_method(endpoint_path, stream);
        (
            format!("/publishers/google/models/{model}:{method}"),
            Cow::Owned(body),
        )
    };
    let url = HttpChatCompletionRepository::build_url(&config.base_url, &path)?;

    let mut request = ProviderRequest::post_json(url, response_format(stream));
    if let Some(access_token) = access_token {
        request.header("Authorization", &format!("Bearer {access_token}"))?;
    } else if let Some(authorization_header) = config.authorization_header.as_deref() {
        HttpChatCompletionRepository::apply_header_if_present(
            &mut request,
            "Authorization",
            authorization_header,
        )?;
    } else {
        request.query("key", &config.api_key);
    }
    if stream && !claude {
        request.query("alt", "sse");
    }
    HttpChatCompletionRepository::apply_extra_headers(&mut request, &config.extra_headers)?;
    HttpChatCompletionRepository::apply_additional_headers(&mut request, config)?;
    if let Some(beta) = thinking_binding_beta(payload) {
        let mut merged: Vec<String> = request
            .header_value("anthropic-beta")
            .into_iter()
            .flat_map(|raw| raw.split(','))
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        if !merged.iter().any(|existing| existing == beta) {
            merged.push(beta.to_string());
        }
        request.header("anthropic-beta", &merged.join(","))?;
    }
    Ok(GenerationRequest::http(request, body))
}

fn service_account(config: &ChatCompletionApiConfig) -> Option<&str> {
    if config.authorization_header.is_some() {
        return None;
    }
    config.vertexai_service_account_json.as_deref()
}

async fn send(
    repository: &HttpChatCompletionRepository,
    config: &ChatCompletionApiConfig,
    endpoint_path: &str,
    payload: &Value,
    stream: bool,
    provider_name: &str,
) -> Result<reqwest::Response, DomainError> {
    let access_token = match service_account(config) {
        Some(service_account_json) => Some(
            vertexai_auth::get_service_account_access_token(
                &repository.http_clients,
                service_account_json,
            )
            .await?,
        ),
        None => None,
    };
    let request = generation_request(
        config,
        endpoint_path,
        payload,
        stream,
        access_token.as_deref(),
    )?;
    repository
        .send_generation(config, request, stream, provider_name)
        .await
}

fn is_anthropic_raw_predict_endpoint(endpoint_path: &str) -> bool {
    extract_anthropic_model_id(endpoint_path).is_some()
}

fn extract_anthropic_model_id(endpoint_path: &str) -> Option<&str> {
    let endpoint = endpoint_path.trim().trim_matches('/');
    let rest = endpoint.strip_prefix("publishers/anthropic/models/")?;
    let (model, method) = rest.rsplit_once(':')?;
    let method = method.to_ascii_lowercase();
    if model.is_empty() || (method != "rawpredict" && method != "streamrawpredict") {
        return None;
    }

    Some(model)
}

fn anthropic_endpoint_path(endpoint_path: &str, stream: bool) -> Result<String, DomainError> {
    let endpoint_path = endpoint_path.trim();
    let (base, _) = endpoint_path.rsplit_once(':').ok_or_else(|| {
        DomainError::InvalidData(format!(
            "Vertex AI Claude endpoint path is missing rawPredict method: {endpoint_path}"
        ))
    })?;

    let method = if stream {
        "streamRawPredict"
    } else {
        "rawPredict"
    };

    Ok(format!("{base}:{method}"))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::json;
    use tt_ports::repositories::chat_completion_repository::{
        AnthropicBetaHeaderMode, ChatCompletionApiConfig,
    };

    use super::{
        anthropic_endpoint_path, extract_anthropic_model_id, is_anthropic_raw_predict_endpoint,
        service_account, unsigned_generation_request,
    };

    fn test_config(
        authorization_header: Option<&str>,
        vertexai_service_account_json: Option<&str>,
        api_key: &str,
    ) -> ChatCompletionApiConfig {
        ChatCompletionApiConfig {
            base_url: "https://us-central1-aiplatform.googleapis.com/v1/projects/demo/locations/us-central1".to_string(),
            user_configured_endpoint: false,
            api_key: api_key.to_string(),
            authorization_header: authorization_header.map(str::to_string),
            vertexai_service_account_json: vertexai_service_account_json.map(str::to_string),
            extra_headers: HashMap::new(),
            additional_headers: HashMap::new(),
            anthropic_beta_header_mode: AnthropicBetaHeaderMode::None,
            aws_bedrock_custom_response_path: None,
            aws_bedrock_custom_stream_path: None,
            provenance: None,
            fetch_rewrite: None,
        }
    }

    #[test]
    fn raw_predict_endpoint_selects_anthropic_vertex_transport() {
        let endpoint = "/publishers/anthropic/models/claude-sonnet-4-5@20250929:rawPredict";
        assert!(is_anthropic_raw_predict_endpoint(endpoint));
        assert_eq!(
            extract_anthropic_model_id(endpoint),
            Some("claude-sonnet-4-5@20250929")
        );
        assert!(!is_anthropic_raw_predict_endpoint("/generateContent"));
    }

    #[test]
    fn stream_requests_upgrade_raw_predict_to_stream_raw_predict() {
        let endpoint = "/publishers/anthropic/models/claude-sonnet-4-5@20250929:rawPredict";
        assert_eq!(
            anthropic_endpoint_path(endpoint, false).unwrap(),
            "/publishers/anthropic/models/claude-sonnet-4-5@20250929:rawPredict"
        );
        assert_eq!(
            anthropic_endpoint_path(endpoint, true).unwrap(),
            "/publishers/anthropic/models/claude-sonnet-4-5@20250929:streamRawPredict"
        );
    }

    #[test]
    fn auth_precedence_prefers_authorization_header_over_service_account_and_express_key() {
        let payload = json!({ "model": "gemini-2.5-pro", "contents": [] });
        let sa_json = r#"{"client_email":"sa@example.test","private_key":"unused"}"#;

        let proxy_cfg = test_config(Some("Bearer proxy-override"), Some(sa_json), "express-key");
        assert_eq!(service_account(&proxy_cfg), None);
        let proxy_req =
            unsigned_generation_request(&proxy_cfg, "/generateContent", &payload, false).unwrap();
        assert_eq!(
            proxy_req.head.header_value("authorization"),
            Some("Bearer proxy-override")
        );
        assert!(
            !proxy_req
                .head
                .url()
                .query_pairs()
                .any(|(name, _)| name == "key"),
            "reverse-proxy auth must not append Express ?key="
        );

        let sa_cfg = test_config(None, Some(sa_json), "express-key");
        assert_eq!(service_account(&sa_cfg), Some(sa_json));
        let sa_req =
            unsigned_generation_request(&sa_cfg, "/generateContent", &payload, false).unwrap();
        assert_eq!(
            sa_req.head.header_value("authorization"),
            Some("Bearer access-token")
        );
        assert!(
            !sa_req
                .head
                .url()
                .query_pairs()
                .any(|(name, _)| name == "key"),
            "service-account Bearer auth must not append Express ?key="
        );

        let express_cfg = test_config(None, None, "express-key");
        assert_eq!(service_account(&express_cfg), None);
        let express_req =
            unsigned_generation_request(&express_cfg, "/generateContent", &payload, false).unwrap();
        assert_eq!(express_req.head.header_value("authorization"), None);
        let key_param = express_req
            .head
            .url()
            .query_pairs()
            .find_map(|(name, value)| (name == "key").then(|| value.into_owned()));
        assert_eq!(key_param.as_deref(), Some("express-key"));
    }

    #[test]
    fn anthropic_raw_predict_omits_alt_sse_while_gemini_stream_appends_alt_sse() {
        let cfg = test_config(None, None, "express-key");

        let anthropic_payload = json!({
            "anthropic_version": "vertex-2023-10-16",
            "messages": [{ "role": "user", "content": "hi" }],
            "max_tokens": 64
        });
        let anthropic_endpoint =
            "/publishers/anthropic/models/claude-sonnet-4-5@20250929:rawPredict";

        let anthropic_stream =
            unsigned_generation_request(&cfg, anthropic_endpoint, &anthropic_payload, true)
                .unwrap();
        assert!(
            anthropic_stream.head.url().path().ends_with(
                "/publishers/anthropic/models/claude-sonnet-4-5@20250929:streamRawPredict"
            )
        );
        assert_eq!(
            anthropic_stream.head.header_value("accept"),
            Some("text/event-stream")
        );
        assert!(
            !anthropic_stream
                .head
                .url()
                .query_pairs()
                .any(|(name, _)| name == "alt"),
            "Anthropic streamRawPredict must omit ?alt=sse"
        );
        assert_eq!(*anthropic_stream.body, anthropic_payload);

        let anthropic_non_stream =
            unsigned_generation_request(&cfg, anthropic_endpoint, &anthropic_payload, false)
                .unwrap();
        assert!(
            anthropic_non_stream
                .head
                .url()
                .path()
                .ends_with("/publishers/anthropic/models/claude-sonnet-4-5@20250929:rawPredict")
        );
        assert!(
            !anthropic_non_stream
                .head
                .url()
                .query_pairs()
                .any(|(name, _)| name == "alt")
        );

        let gemini_payload = json!({ "model": "gemini-2.5-pro", "contents": [] });
        let gemini_stream =
            unsigned_generation_request(&cfg, "/streamGenerateContent", &gemini_payload, true)
                .unwrap();
        assert!(
            gemini_stream
                .head
                .url()
                .path()
                .ends_with("/publishers/google/models/gemini-2.5-pro:streamGenerateContent")
        );
        assert_eq!(
            gemini_stream.head.header_value("accept"),
            Some("text/event-stream")
        );
        let gemini_stream_query: Vec<(String, String)> = gemini_stream
            .head
            .url()
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert!(gemini_stream_query.contains(&("alt".to_string(), "sse".to_string())));
        assert!(gemini_stream_query.contains(&("key".to_string(), "express-key".to_string())));
        assert!(gemini_stream.body.get("model").is_none());

        let gemini_non_stream =
            unsigned_generation_request(&cfg, "/generateContent", &gemini_payload, false).unwrap();
        assert!(
            gemini_non_stream
                .head
                .url()
                .path()
                .ends_with("/publishers/google/models/gemini-2.5-pro:generateContent")
        );
        assert!(
            !gemini_non_stream
                .head
                .url()
                .query_pairs()
                .any(|(name, _)| name == "alt")
        );
    }
}
