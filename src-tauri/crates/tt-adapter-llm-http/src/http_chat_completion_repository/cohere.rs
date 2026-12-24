use serde_json::{Value, json};

use tt_domain::errors::DomainError;
use tt_ports::generation_stream::{GenerationCancelReceiver, GenerationStreamSender};
use tt_ports::repositories::chat_completion_repository::ChatCompletionApiConfig;

use std::borrow::Cow;

use super::{GenerationRequest, HttpChatCompletionRepository, response_format};
use crate::provider_request::ProviderRequest;
use crate::provider_response::{self, read_upstream_json_body};

pub(super) async fn list_models(
    repository: &HttpChatCompletionRepository,
    config: &ChatCompletionApiConfig,
) -> Result<Value, DomainError> {
    let url = HttpChatCompletionRepository::build_url(&config.base_url, "/models")?;
    let mut request = ProviderRequest::get_json(url);
    apply_headers(&mut request, config)?;

    let body = repository
        .get_metadata_json(
            config,
            request,
            "Cohere",
            "list_models",
            "Failed to list models",
        )
        .await?;

    Ok(json!({ "data": normalize_models(&body) }))
}

pub(super) fn generation_request<'a>(
    config: &ChatCompletionApiConfig,
    endpoint_path: &str,
    payload: &'a Value,
    stream: bool,
) -> Result<GenerationRequest<'a>, DomainError> {
    let url = HttpChatCompletionRepository::build_url(
        &config.base_url,
        normalize_endpoint_path(endpoint_path),
    )?;
    let mut request = ProviderRequest::post_json(url, response_format(stream));
    apply_headers(&mut request, config)?;
    Ok(GenerationRequest::http(request, Cow::Borrowed(payload)))
}

fn apply_headers(
    request: &mut ProviderRequest,
    config: &ChatCompletionApiConfig,
) -> Result<(), DomainError> {
    HttpChatCompletionRepository::apply_bearer_auth(request, &config.api_key)?;
    HttpChatCompletionRepository::apply_extra_headers(request, &config.extra_headers)?;
    HttpChatCompletionRepository::apply_additional_headers(request, config)
}

pub(super) async fn generate(
    repository: &HttpChatCompletionRepository,
    config: &ChatCompletionApiConfig,
    endpoint_path: &str,
    payload: &Value,
) -> Result<Value, DomainError> {
    let request = generation_request(config, endpoint_path, payload, false)?;
    let response = repository
        .send_generation(config, request, false, "Cohere")
        .await?;

    read_upstream_json_body("Cohere", "generate", response).await
}

pub(super) async fn generate_stream(
    repository: &HttpChatCompletionRepository,
    config: &ChatCompletionApiConfig,
    endpoint_path: &str,
    payload: &Value,
    sender: GenerationStreamSender,
    cancel: GenerationCancelReceiver,
) -> Result<(), DomainError> {
    let response = repository
        .send_stream_generation(config, endpoint_path, payload, "Cohere", generation_request)
        .await?;

    provider_response::stream_sse_response("Cohere", response, sender, cancel).await
}

fn normalize_endpoint_path(endpoint_path: &str) -> &str {
    let endpoint_path = endpoint_path.trim();
    if endpoint_path.is_empty() {
        "/chat"
    } else {
        endpoint_path
    }
}

fn normalize_models(body: &Value) -> Vec<Value> {
    let Some(entries) = body
        .get("models")
        .and_then(Value::as_array)
        .or_else(|| body.get("data").and_then(Value::as_array))
    else {
        return Vec::new();
    };

    entries.iter().filter_map(normalize_model_entry).collect()
}

fn normalize_model_entry(entry: &Value) -> Option<Value> {
    match entry {
        Value::String(value) => {
            let value = value.trim();
            if value.is_empty() {
                None
            } else {
                Some(json!({ "id": value }))
            }
        }
        Value::Object(object) => {
            if object
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|value| !value.is_empty())
            {
                return Some(Value::Object(object.clone()));
            }

            let name = object
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())?;

            let mut model = object.clone();
            model.insert("id".to_string(), Value::String(name.to_string()));
            Some(Value::Object(model))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use serde_json::json;
    use tt_adapter_http::HttpClientPool;
    use tt_ports::repositories::chat_completion_repository::{
        AnthropicBetaHeaderMode, ChatCompletionApiConfig,
    };

    use super::{list_models, normalize_models};
    use crate::http_chat_completion_repository::HttpChatCompletionRepository;
    use crate::http_chat_completion_repository::test_upstream::upstream;

    #[test]
    fn normalize_models_prefers_models_over_data_and_normalizes_strings_and_objects() {
        let body = json!({
            "models": [
                "  command-a-03-2025  ",
                "   ",
                { "id": "explicit-id", "name": "ignored-name", "context_length": 128000 },
                { "id": "   ", "name": "  command-r-plus  ", "endpoints": ["chat"] },
                { "name": "command-r", "finetuned": false },
                { "id": "", "name": "   " },
                42,
                null,
                ["nested"]
            ],
            "data": [
                { "id": "fallback-ignored" }
            ]
        });

        assert_eq!(
            normalize_models(&body),
            vec![
                json!({ "id": "command-a-03-2025" }),
                json!({ "id": "explicit-id", "name": "ignored-name", "context_length": 128000 }),
                json!({ "id": "command-r-plus", "name": "  command-r-plus  ", "endpoints": ["chat"] }),
                json!({ "id": "command-r", "name": "command-r", "finetuned": false }),
            ]
        );
    }

    #[test]
    fn normalize_models_falls_back_to_data_array_and_returns_empty_for_missing_arrays() {
        let data_body = json!({
            "data": [
                "command-light",
                { "name": "command-nightly" }
            ]
        });
        assert_eq!(
            normalize_models(&data_body),
            vec![
                json!({ "id": "command-light" }),
                json!({ "id": "command-nightly", "name": "command-nightly" }),
            ]
        );

        assert!(normalize_models(&json!({})).is_empty());
        assert!(normalize_models(&json!({ "models": "not-an-array" })).is_empty());
    }

    #[tokio::test]
    async fn list_models_fetches_models_endpoint_and_wraps_normalized_entries() {
        let (base, server) = upstream(vec![
            json!({
                "models": [
                    { "name": "command-a-03-2025", "endpoints": ["chat"] },
                    "  command-r7b  "
                ]
            })
            .to_string(),
        ])
        .await;
        let repository =
            HttpChatCompletionRepository::new(Arc::new(HttpClientPool::new("TauriTavern/test")));
        let config = ChatCompletionApiConfig {
            base_url: format!("{base}/v2"),
            user_configured_endpoint: false,
            api_key: "cohere-secret".to_string(),
            authorization_header: None,
            vertexai_service_account_json: None,
            extra_headers: HashMap::new(),
            additional_headers: HashMap::new(),
            anthropic_beta_header_mode: AnthropicBetaHeaderMode::None,
            aws_bedrock_custom_response_path: None,
            aws_bedrock_custom_stream_path: None,
            provenance: None,
            fetch_rewrite: None,
        };

        let catalog = list_models(&repository, &config).await.unwrap();
        let requests = server.await.unwrap();

        assert!(requests[0].starts_with("GET /v2/models HTTP/1.1\r\n"));
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains("authorization: bearer cohere-secret\r\n")
        );
        assert_eq!(
            catalog,
            json!({
                "data": [
                    { "id": "command-a-03-2025", "name": "command-a-03-2025", "endpoints": ["chat"] },
                    { "id": "command-r7b" }
                ]
            })
        );
    }
}
