//! Custom model catalog mappers for OpenAI-compatible providers whose model list
//! endpoints differ from standard OpenAI `/models`.

use serde_json::{Map, Value, json};

use tt_domain::errors::DomainError;
use tt_ports::repositories::chat_completion_repository::ChatCompletionApiConfig;

use super::{HttpChatCompletionRepository, openai};
use crate::workers_ai_models::{parse_workers_ai_models, with_workers_ai_model_id};

pub(super) async fn list_workers_ai_models(
    repository: &HttpChatCompletionRepository,
    config: &ChatCompletionApiConfig,
) -> Result<Value, DomainError> {
    let body = openai::list_models_with_path(
        repository,
        config,
        "Cloudflare Workers AI",
        "/models/search?task=Text%20Generation&per_page=1000",
    )
    .await?;

    let data = parse_workers_ai_models(body)?
        .into_iter()
        .map(with_workers_ai_model_id)
        .collect::<Result<Vec<_>, _>>()?;

    Ok(json!({ "data": data }))
}

/// `/models` also lists the image and video generation models, so the chat
/// catalog comes from `/language-models`, which additionally reports the
/// modalities the vision gate needs.
pub(super) async fn list_xai_models(
    repository: &HttpChatCompletionRepository,
    config: &ChatCompletionApiConfig,
) -> Result<Value, DomainError> {
    let body = openai::list_models_with_path(repository, config, "xAI", "/language-models").await?;

    let models = body
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            DomainError::InternalError(
                "Invalid xAI models response: models is not an array".to_string(),
            )
        })?;

    Ok(json!({ "data": models }))
}

pub(super) async fn list_pollinations_models(
    repository: &HttpChatCompletionRepository,
    config: &ChatCompletionApiConfig,
) -> Result<Value, DomainError> {
    let body = openai::list_models(repository, config, "Pollinations").await?;

    let models = body.as_array().ok_or_else(|| {
        DomainError::InternalError(
            "Invalid Pollinations models response: body is not an array".to_string(),
        )
    })?;

    let data = models
        .iter()
        .map(|model| {
            let object = model.as_object().ok_or_else(|| {
                DomainError::InternalError(
                    "Invalid Pollinations models response: model is not an object".to_string(),
                )
            })?;
            let name = object
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    DomainError::InternalError(
                        "Invalid Pollinations models response: model name is missing".to_string(),
                    )
                })?;
            let mut object = object.clone();
            object.insert("id".to_string(), Value::String(name.to_string()));
            Ok(Value::Object(object))
        })
        .collect::<Result<Vec<_>, DomainError>>()?;

    Ok(json!({ "data": data }))
}

const FIREWORKS_SERVERLESS_MODELS_PATH: &str =
    "/accounts/fireworks/models?filter=supports_serverless%3Dtrue&pageSize=200";

// Fireworks omits fast routers from its model catalog.
const FIREWORKS_FAST_ROUTERS: [(&str, &str); 4] = [
    (
        "accounts/fireworks/models/glm-5p2",
        "accounts/fireworks/routers/glm-5p2-fast",
    ),
    (
        "accounts/fireworks/models/kimi-k2p6",
        "accounts/fireworks/routers/kimi-k2p6-fast",
    ),
    (
        "accounts/fireworks/models/kimi-k2p7-code",
        "accounts/fireworks/routers/kimi-k2p7-code-fast",
    ),
    (
        "accounts/fireworks/models/kimi-k3",
        "accounts/fireworks/routers/kimi-k3-fast",
    ),
];

// `/models` omits most serverless models.
pub(super) async fn list_fireworks_models(
    repository: &HttpChatCompletionRepository,
    config: &ChatCompletionApiConfig,
) -> Result<Value, DomainError> {
    let body = openai::list_models_with_path(
        repository,
        config,
        "Fireworks AI",
        FIREWORKS_SERVERLESS_MODELS_PATH,
    )
    .await?;

    Ok(json!({ "data": fireworks_chat_models(&body)? }))
}

fn fireworks_chat_models(body: &Value) -> Result<Vec<Value>, DomainError> {
    let models = body
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| fireworks_invalid_response("models is not an array"))?;

    let mut catalog = Vec::with_capacity(models.len());
    for model in models {
        let context_length = model.get("contextLength").and_then(Value::as_u64);
        let is_embedding = model.get("kind").and_then(Value::as_str) == Some("EMBEDDING_MODEL");
        if context_length.is_none_or(|length| length == 0) || is_embedding {
            continue;
        }

        let id = model
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| fireworks_invalid_response("model name is missing"))?;
        let mut entry = Map::new();
        entry.insert("id".to_string(), Value::String(id.to_string()));
        for (field, key) in [
            ("displayName", "name"),
            ("contextLength", "context_length"),
            ("supportsTools", "supports_tools"),
            ("supportsImageInput", "supports_image_input"),
        ] {
            if let Some(value) = model.get(field) {
                entry.insert(key.to_string(), value.clone());
            }
        }
        catalog.push(entry);
    }

    for (model_id, router_id) in FIREWORKS_FAST_ROUTERS {
        let Some(model) = catalog.iter().find(|entry| entry["id"] == model_id) else {
            continue;
        };
        let mut router = model.clone();
        router.insert("id".to_string(), Value::String(router_id.to_string()));
        if let Some(name) = model.get("name").and_then(Value::as_str) {
            router.insert("name".to_string(), Value::String(format!("{name} (fast)")));
        }
        catalog.push(router);
    }

    Ok(catalog.into_iter().map(Value::Object).collect())
}

fn fireworks_invalid_response(reason: &str) -> DomainError {
    DomainError::InternalError(format!("Invalid Fireworks AI models response: {reason}"))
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

    use super::{fireworks_chat_models, list_pollinations_models, list_workers_ai_models};
    use crate::http_chat_completion_repository::HttpChatCompletionRepository;
    use crate::http_chat_completion_repository::test_upstream::upstream;

    fn test_config(base_url: String) -> ChatCompletionApiConfig {
        ChatCompletionApiConfig {
            base_url,
            user_configured_endpoint: false,
            api_key: "test-key".to_string(),
            authorization_header: None,
            vertexai_service_account_json: None,
            extra_headers: HashMap::new(),
            additional_headers: HashMap::new(),
            anthropic_beta_header_mode: AnthropicBetaHeaderMode::None,
            aws_bedrock_custom_response_path: None,
            aws_bedrock_custom_stream_path: None,
            provenance: None,
            fetch_rewrite: None,
        }
    }

    fn repository() -> HttpChatCompletionRepository {
        HttpChatCompletionRepository::new(Arc::new(HttpClientPool::new("TauriTavern/test")))
    }

    #[test]
    fn serverless_chat_models_and_their_fast_routers_are_listed() {
        let body = json!({
            "models": [
                {
                    "name": "accounts/fireworks/models/glm-5p2",
                    "displayName": "GLM 5.2",
                    "kind": "HF_BASE_MODEL",
                    "contextLength": 202752,
                    "supportsTools": true,
                    "supportsImageInput": false
                },
                {
                    "name": "accounts/fireworks/models/qwen3-embedding-8b",
                    "kind": "EMBEDDING_MODEL",
                    "contextLength": 40960
                },
                { "name": "accounts/fireworks/models/flux-1-schnell-fp8", "contextLength": 0 },
                { "name": "accounts/fireworks/models/whisper-v3" }
            ]
        });

        let glm = json!({
            "id": "accounts/fireworks/models/glm-5p2",
            "name": "GLM 5.2",
            "context_length": 202752,
            "supports_tools": true,
            "supports_image_input": false
        });
        let mut glm_fast = glm.clone();
        glm_fast["id"] = json!("accounts/fireworks/routers/glm-5p2-fast");
        glm_fast["name"] = json!("GLM 5.2 (fast)");
        assert_eq!(fireworks_chat_models(&body).unwrap(), [glm, glm_fast]);
    }

    #[tokio::test]
    async fn list_pollinations_models_sets_trimmed_id_and_preserves_metadata() {
        let (base, server) = upstream(vec![
            json!([
                { "name": "  openai-large  ", "description": "Large model", "vision": true },
                { "name": "mistral", "tier": "seed" }
            ])
            .to_string(),
        ])
        .await;

        let catalog = list_pollinations_models(&repository(), &test_config(base))
            .await
            .unwrap();
        let requests = server.await.unwrap();

        assert!(requests[0].starts_with("GET /models HTTP/1.1\r\n"));
        assert_eq!(
            catalog,
            json!({
                "data": [
                    {
                        "id": "openai-large",
                        "name": "  openai-large  ",
                        "description": "Large model",
                        "vision": true
                    },
                    {
                        "id": "mistral",
                        "name": "mistral",
                        "tier": "seed"
                    }
                ]
            })
        );
    }

    #[tokio::test]
    async fn list_pollinations_models_rejects_malformed_shapes() {
        for (body, expected_error) in [
            (json!({ "data": [] }).to_string(), "body is not an array"),
            (json!(["openai"]).to_string(), "model is not an object"),
            (
                json!([{ "description": "no name" }]).to_string(),
                "model name is missing",
            ),
            (
                json!([{ "name": "   " }]).to_string(),
                "model name is missing",
            ),
        ] {
            let (base, server) = upstream(vec![body]).await;
            let error = list_pollinations_models(&repository(), &test_config(base))
                .await
                .unwrap_err();
            server.await.unwrap();

            assert!(
                error.to_string().contains(expected_error),
                "expected `{expected_error}` in `{error}`"
            );
        }
    }

    #[tokio::test]
    async fn list_workers_ai_models_populates_id_from_name_on_search_endpoint() {
        let (base, server) = upstream(vec![
            json!({
                "success": true,
                "result": [
                    { "name": "  @cf/meta/llama-3.3-70b-instruct-fp8-fast  ", "properties": [] }
                ]
            })
            .to_string(),
        ])
        .await;

        let catalog = list_workers_ai_models(&repository(), &test_config(base))
            .await
            .unwrap();
        let requests = server.await.unwrap();

        assert!(
            requests[0].starts_with(
                "GET /models/search?task=Text%20Generation&per_page=1000 HTTP/1.1\r\n"
            )
        );
        assert_eq!(
            catalog,
            json!({
                "data": [{
                    "id": "@cf/meta/llama-3.3-70b-instruct-fp8-fast",
                    "name": "  @cf/meta/llama-3.3-70b-instruct-fp8-fast  ",
                    "properties": []
                }]
            })
        );
    }
}
