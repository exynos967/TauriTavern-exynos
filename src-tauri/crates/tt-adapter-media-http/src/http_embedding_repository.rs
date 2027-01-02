use std::sync::Arc;

use async_trait::async_trait;
use reqwest::header::{ACCEPT, AUTHORIZATION};
use reqwest::{Client, RequestBuilder, StatusCode, Url};
use serde_json::{Map, Value, json};

use tt_adapter_http::{HttpClientPool, HttpClientProfile};
use tt_domain::errors::DomainError;
use tt_domain::models::vertex_ai::{VertexAiConnection, VertexAiCredential};
use tt_domain::models::workers_ai::WorkersAiAccount;
use tt_ports::repositories::vector_repository::{
    RemoteEmbeddingBatch, RemoteEmbeddingCatalog, RemoteEmbeddingProtocol,
    RemoteEmbeddingRepository, RemoteEmbeddingRequest,
};
use tt_ports::vertex_ai_auth::VertexAiAccessTokenProvider;

use crate::http_response;

const NOMIC_EMBEDDING_URL: &str = "https://api-atlas.nomic.ai/v1/embedding/text";
const GOOGLE_AI_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";
const OPENROUTER_EMBEDDING_MODELS_URL: &str =
    "https://openrouter.ai/api/v1/models?output_modalities=embeddings";
const NANOGPT_EMBEDDING_MODELS_URL: &str = "https://nano-gpt.com/api/v1/embedding-models";
const CHUTES_EMBEDDING_MODELS_URL: &str =
    "https://api.chutes.ai/chutes/?template=embedding&include_public=true&limit=999";

pub struct HttpEmbeddingRepository {
    http_clients: Arc<HttpClientPool>,
    vertex_ai_token_provider: Option<Arc<dyn VertexAiAccessTokenProvider>>,
}

impl HttpEmbeddingRepository {
    pub fn new(http_clients: Arc<HttpClientPool>) -> Self {
        Self {
            http_clients,
            vertex_ai_token_provider: None,
        }
    }

    pub fn with_vertex_ai_token_provider(
        mut self,
        vertex_ai_token_provider: Arc<dyn VertexAiAccessTokenProvider>,
    ) -> Self {
        self.vertex_ai_token_provider = Some(vertex_ai_token_provider);
        self
    }

    fn client(&self) -> Result<Client, DomainError> {
        self.http_clients.client(HttpClientProfile::Default)
    }

    fn user_endpoint_client(&self, base_url: &str) -> Result<Client, DomainError> {
        self.http_clients
            .user_endpoint_client(HttpClientProfile::Default, base_url)
    }

    async fn send_json(
        &self,
        request: RequestBuilder,
        provider: &str,
    ) -> Result<Value, DomainError> {
        let invalid_json_prefix = format!("{provider} embedding response is not valid JSON");
        http_response::send_json_with(request, &invalid_json_prefix, |status, body| {
            map_error_response(provider, status, body)
        })
        .await
    }

    async fn embed_vertex(
        &self,
        model: String,
        connection: VertexAiConnection,
        texts: Vec<String>,
    ) -> Result<Vec<Vec<f32>>, DomainError> {
        let url = joined_url(
            &connection.base_url,
            &format!("publishers/google/models/{model}:predict"),
        )?;
        let request = self.client()?.post(url);
        let request = match connection.credential {
            VertexAiCredential::ApiKey(api_key) => request.header("x-goog-api-key", api_key),
            VertexAiCredential::ServiceAccount(service_account_json) => {
                let token_provider = self.vertex_ai_token_provider.as_ref().ok_or_else(|| {
                    DomainError::InternalError(
                        "Vertex AI service account token provider is not configured".to_string(),
                    )
                })?;
                let token = token_provider
                    .get_service_account_access_token(&service_account_json)
                    .await?;
                request.header(AUTHORIZATION, format!("Bearer {token}"))
            }
        };
        let instances = texts
            .into_iter()
            .map(|content| json!({ "content": content }))
            .collect::<Vec<_>>();
        let request = request.json(&json!({ "instances": instances }));

        let body = self.send_json(request, "Google Vertex AI").await?;
        let predictions = required_array(&body, "predictions", "Google Vertex AI")?;
        predictions
            .iter()
            .map(|prediction| {
                parse_embedding(
                    prediction
                        .get("embeddings")
                        .and_then(|value| value.get("values"))
                        .ok_or_else(|| {
                            invalid_response("Google Vertex AI", "missing embeddings.values")
                        })?,
                    "Google Vertex AI",
                )
            })
            .collect()
    }
}

#[async_trait]
impl RemoteEmbeddingRepository for HttpEmbeddingRepository {
    async fn embed(
        &self,
        request: RemoteEmbeddingRequest,
    ) -> Result<RemoteEmbeddingBatch, DomainError> {
        let RemoteEmbeddingRequest {
            protocol,
            texts,
            is_query,
        } = request;
        if texts.is_empty() {
            return Ok(RemoteEmbeddingBatch {
                embeddings: Vec::new(),
                reported_model: None,
            });
        }
        let expected_count = texts.len();

        let embeddings = match protocol {
            RemoteEmbeddingProtocol::OpenAi {
                provider,
                user_configured_endpoint,
                base_url,
                api_key,
                model,
                omit_model,
                headers,
            } => {
                let url = joined_url(&base_url, "embeddings")?;
                let mut body = json!({ "input": texts, "model": model });
                if omit_model {
                    body["model"] = Value::Null;
                }

                let client = if user_configured_endpoint {
                    self.user_endpoint_client(&base_url)?
                } else {
                    self.client()?
                };
                let mut request = client
                    .post(url)
                    .header(AUTHORIZATION, format!("Bearer {api_key}"))
                    .json(&body);
                for (name, value) in headers {
                    request = request.header(name, value);
                }
                let body = self.send_json(request, &provider).await?;
                parse_indexed_embeddings(&body, "data", &provider)
            }
            RemoteEmbeddingProtocol::Cohere { api_key, model } => {
                let request = self
                    .client()?
                    .post("https://api.cohere.ai/v2/embed")
                    .header(AUTHORIZATION, format!("Bearer {api_key}"))
                    .json(&json!({
                        "texts": texts,
                        "model": model,
                        "embedding_types": ["float"],
                        "input_type": if is_query { "search_query" } else { "search_document" },
                        "truncate": "END",
                    }));
                let body = self.send_json(request, "Cohere").await?;
                parse_embedding_array(
                    body.get("embeddings")
                        .and_then(|value| value.get("float"))
                        .ok_or_else(|| invalid_response("Cohere", "missing embeddings.float"))?,
                    "Cohere",
                )
            }
            RemoteEmbeddingProtocol::Nomic { api_key } => {
                let request = self
                    .client()?
                    .post(NOMIC_EMBEDDING_URL)
                    .header(AUTHORIZATION, format!("Bearer {api_key}"))
                    .json(&json!({
                        "texts": texts,
                        "model": "nomic-embed-text-v1.5",
                    }));
                let body = self.send_json(request, "Nomic AI").await?;
                parse_embedding_array(
                    body.get("embeddings")
                        .ok_or_else(|| invalid_response("Nomic AI", "missing embeddings"))?,
                    "Nomic AI",
                )
            }
            RemoteEmbeddingProtocol::Extras { .. } => {
                return Err(DomainError::InvalidData(
                    "ST Extras embedding protocol has been retired; use OpenAI, Cohere, Google, Ollama, SiliconFlow, VertexAI, or local Candle embeddings instead."
                        .to_string(),
                ));
            }
            RemoteEmbeddingProtocol::GoogleAiStudio { api_key, model } => {
                let url = Url::parse(&format!(
                    "{GOOGLE_AI_BASE}/models/{model}:batchEmbedContents"
                ))
                .map_err(invalid_url("Google AI Studio"))?;
                let requests = texts
                    .into_iter()
                    .map(|text| {
                        json!({
                            "model": format!("models/{model}"),
                            "content": { "parts": [{ "text": text }] },
                        })
                    })
                    .collect::<Vec<_>>();
                let request = self
                    .client()?
                    .post(url)
                    .header("x-goog-api-key", api_key)
                    .json(&json!({ "requests": requests }));
                let body = self.send_json(request, "Google AI Studio").await?;
                required_array(&body, "embeddings", "Google AI Studio")?
                    .iter()
                    .map(|entry| {
                        parse_embedding(
                            entry.get("values").ok_or_else(|| {
                                invalid_response("Google AI Studio", "missing embeddings.values")
                            })?,
                            "Google AI Studio",
                        )
                    })
                    .collect()
            }
            RemoteEmbeddingProtocol::VertexAi { model, connection } => {
                self.embed_vertex(model, connection, texts).await
            }
            RemoteEmbeddingProtocol::Ollama {
                base_url,
                model,
                keep,
            } => {
                let url = root_path_url(&base_url, "/api/embed", "Ollama")?;
                let mut body = Map::from_iter([
                    ("input".to_string(), json!(texts)),
                    ("model".to_string(), json!(model)),
                    ("truncate".to_string(), Value::Bool(true)),
                ]);
                if keep {
                    body.insert("keep_alive".to_string(), json!(-1));
                }
                let request = self.user_endpoint_client(&base_url)?.post(url).json(&body);
                let body = self.send_json(request, "Ollama").await?;
                parse_embedding_array(
                    body.get("embeddings")
                        .ok_or_else(|| invalid_response("Ollama", "missing embeddings"))?,
                    "Ollama",
                )
            }
            RemoteEmbeddingProtocol::LlamaCpp { base_url, api_key } => {
                let url = v1_embeddings_url(&base_url, "Llama.cpp")?;
                let request = optional_bearer(
                    self.user_endpoint_client(&base_url)?
                        .post(url)
                        .json(&json!({ "input": texts })),
                    api_key,
                );
                let body = self.send_json(request, "Llama.cpp").await?;
                parse_indexed_embeddings(&body, "data", "Llama.cpp")
            }
            RemoteEmbeddingProtocol::Vllm {
                base_url,
                api_key,
                model,
            } => {
                let url = v1_embeddings_url(&base_url, "vLLM")?;
                let request = optional_bearer(
                    self.user_endpoint_client(&base_url)?
                        .post(url)
                        .json(&json!({ "input": texts, "model": model })),
                    api_key,
                );
                let body = self.send_json(request, "vLLM").await?;
                parse_indexed_embeddings(&body, "data", "vLLM")
            }
        }?;
        validate_embedding_count(&embeddings, expected_count)?;
        Ok(RemoteEmbeddingBatch {
            embeddings,
            reported_model: None,
        })
    }

    async fn list_models(
        &self,
        catalog: RemoteEmbeddingCatalog,
    ) -> Result<Vec<Value>, DomainError> {
        let client = self
            .http_clients
            .client(HttpClientProfile::ProviderMetadata)?;
        match catalog {
            RemoteEmbeddingCatalog::OpenRouter => {
                let request = client.get(OPENROUTER_EMBEDDING_MODELS_URL);
                let body = self.send_json(request, "OpenRouter").await?;
                let mut models = required_array(&body, "data", "OpenRouter")?
                    .iter()
                    .filter(|model| accepts_text(model))
                    .map(|model| json!({ "id": &model["id"], "name": &model["name"] }))
                    .collect::<Vec<_>>();
                models.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
                Ok(models)
            }
            RemoteEmbeddingCatalog::NanoGpt { api_key } => {
                let request = client
                    .get(NANOGPT_EMBEDDING_MODELS_URL)
                    .header(AUTHORIZATION, format!("Bearer {api_key}"));
                let body = self.send_json(request, "NanoGPT").await?;
                into_array(body, "data", "NanoGPT")
            }
            RemoteEmbeddingCatalog::Chutes { api_key } => {
                let request = client
                    .get(CHUTES_EMBEDDING_MODELS_URL)
                    .header(AUTHORIZATION, format!("Bearer {api_key}"));
                let body = self.send_json(request, "Chutes").await?;
                into_array(body, "items", "Chutes")
            }
            RemoteEmbeddingCatalog::SiliconFlow { api_key, endpoint } => {
                let request = client
                    .get(format!(
                        "{}/models?type=text&sub_type=embedding",
                        endpoint.base_url()
                    ))
                    .header(AUTHORIZATION, format!("Bearer {api_key}"));
                let body = self.send_json(request, "SiliconFlow").await?;
                into_array(body, "data", "SiliconFlow")
            }
            RemoteEmbeddingCatalog::WorkersAi { api_key, account } => {
                fetch_workers_ai_models(&client, &api_key, &account, "Text Embeddings", 100)
                    .await?
                    .into_iter()
                    .map(with_workers_ai_model_id)
                    .collect()
            }
        }
    }
}

fn accepts_text(model: &Value) -> bool {
    model
        .pointer("/architecture/input_modalities")
        .and_then(Value::as_array)
        .is_some_and(|modalities| modalities.iter().any(|modality| modality == "text"))
}

fn joined_url(base_url: &str, path: &str) -> Result<Url, DomainError> {
    Url::parse(&format!(
        "{}/{}",
        base_url.trim().trim_end_matches('/'),
        path.trim_start_matches('/')
    ))
    .map_err(invalid_url("embedding provider"))
}

fn root_path_url(base_url: &str, path: &str, provider: &'static str) -> Result<Url, DomainError> {
    let mut url = Url::parse(base_url.trim()).map_err(invalid_url(provider))?;
    url.set_path(path);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

fn v1_embeddings_url(base_url: &str, provider: &'static str) -> Result<Url, DomainError> {
    let base = base_url.trim().trim_end_matches('/');
    let base = base.strip_suffix("/v1").unwrap_or(base);
    Url::parse(&format!("{base}/v1/embeddings")).map_err(invalid_url(provider))
}

fn optional_bearer(request: RequestBuilder, api_key: Option<String>) -> RequestBuilder {
    match api_key
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        Some(api_key) => request.header(AUTHORIZATION, format!("Bearer {api_key}")),
        None => request,
    }
}

fn parse_indexed_embeddings(
    body: &Value,
    field: &str,
    provider: &str,
) -> Result<Vec<Vec<f32>>, DomainError> {
    let entries = required_array(body, field, provider)?;
    let mut embeddings = entries
        .iter()
        .enumerate()
        .map(|(position, entry)| {
            let index = parse_embedding_index(entry, position, provider)?;
            let embedding = parse_embedding(
                entry
                    .get("embedding")
                    .ok_or_else(|| invalid_response(provider, "missing embedding"))?,
                provider,
            )?;
            Ok((index, embedding))
        })
        .collect::<Result<Vec<_>, DomainError>>()?;
    embeddings.sort_by_key(|(index, _)| *index);
    validate_embedding_indices(&embeddings, provider)?;
    Ok(embeddings
        .into_iter()
        .map(|(_, embedding)| embedding)
        .collect())
}

async fn fetch_workers_ai_models(
    client: &Client,
    api_key: &str,
    account: &WorkersAiAccount,
    task: &str,
    per_page: u16,
) -> Result<Vec<Value>, DomainError> {
    let mut url = account.ai_url("models/search")?;
    url.query_pairs_mut()
        .append_pair("task", task)
        .append_pair("per_page", &per_page.to_string());

    let request = client
        .get(url)
        .header(ACCEPT, "application/json")
        .header(AUTHORIZATION, format!("Bearer {api_key}"));
    let body = http_response::send_json_with(
        request,
        "Cloudflare Workers AI models JSON is invalid",
        map_workers_ai_models_error,
    )
    .await?;

    parse_workers_ai_models(body)
}

fn parse_workers_ai_models(mut body: Value) -> Result<Vec<Value>, DomainError> {
    if body.get("success").and_then(Value::as_bool) != Some(true) {
        return Err(DomainError::InternalError(
            "Cloudflare Workers AI returned unsuccessful models response.".to_string(),
        ));
    }

    match body.get_mut("result").map(Value::take) {
        Some(Value::Array(models)) => Ok(models),
        _ => Err(DomainError::InternalError(
            "Cloudflare Workers AI models result is not an array.".to_string(),
        )),
    }
}

fn with_workers_ai_model_id(mut model: Value) -> Result<Value, DomainError> {
    let name = model
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            DomainError::InternalError(
                "Cloudflare Workers AI model response contains a model without name.".to_string(),
            )
        })?
        .to_string();
    model["id"] = Value::String(name);
    Ok(model)
}

fn map_workers_ai_models_error(status: StatusCode, body: &str) -> DomainError {
    let detail = body.trim();
    let message = if detail.is_empty() {
        format!(
            "Cloudflare Workers AI models request failed with status {}",
            status.as_u16()
        )
    } else {
        format!(
            "Cloudflare Workers AI models request failed with status {}: {detail}",
            status.as_u16()
        )
    };

    http_response::classify_http_status(
        status,
        message,
        status.is_server_error(),
        std::convert::identity,
    )
}

fn parse_embedding_index(
    entry: &Value,
    position: usize,
    provider: &str,
) -> Result<u64, DomainError> {
    match entry.get("index") {
        Some(index) => index.as_u64().ok_or_else(|| {
            invalid_response(provider, "embedding index is not an unsigned integer")
        }),
        None => Ok(position as u64),
    }
}

fn validate_embedding_indices(
    embeddings: &[(u64, Vec<f32>)],
    provider: &str,
) -> Result<(), DomainError> {
    if embeddings
        .iter()
        .enumerate()
        .any(|(expected, (actual, _))| *actual != expected as u64)
    {
        return Err(invalid_response(
            provider,
            "embedding indices are missing or duplicated",
        ));
    }
    Ok(())
}

fn validate_embedding_count(
    embeddings: &[Vec<f32>],
    expected_count: usize,
) -> Result<(), DomainError> {
    if embeddings.len() != expected_count {
        return Err(invalid_response(
            "Embedding provider",
            &format!(
                "returned {} vectors for {expected_count} inputs",
                embeddings.len()
            ),
        ));
    }
    Ok(())
}

fn parse_embedding_array(value: &Value, provider: &str) -> Result<Vec<Vec<f32>>, DomainError> {
    value
        .as_array()
        .ok_or_else(|| invalid_response(provider, "embeddings is not an array"))?
        .iter()
        .map(|embedding| parse_embedding(embedding, provider))
        .collect()
}

fn parse_embedding(value: &Value, provider: &str) -> Result<Vec<f32>, DomainError> {
    let values = value
        .as_array()
        .ok_or_else(|| invalid_response(provider, "embedding is not an array"))?;
    if values.is_empty() {
        return Err(invalid_response(provider, "embedding is empty"));
    }

    values
        .iter()
        .map(|value| {
            let value = value
                .as_f64()
                .ok_or_else(|| invalid_response(provider, "embedding contains a non-number"))?;
            let value = value as f32;
            if !value.is_finite() {
                return Err(invalid_response(
                    provider,
                    "embedding contains a non-finite number",
                ));
            }
            Ok(value)
        })
        .collect()
}

fn required_array<'a>(
    body: &'a Value,
    field: &str,
    provider: &str,
) -> Result<&'a Vec<Value>, DomainError> {
    body.get(field)
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_response(provider, &format!("missing {field} array")))
}

fn into_array(mut body: Value, field: &str, provider: &str) -> Result<Vec<Value>, DomainError> {
    match body.get_mut(field).map(Value::take) {
        Some(Value::Array(entries)) => Ok(entries),
        _ => Err(invalid_response(
            provider,
            &format!("missing {field} array"),
        )),
    }
}

fn invalid_url(provider: &'static str) -> impl FnOnce(url::ParseError) -> DomainError {
    move |error| DomainError::InvalidData(format!("Invalid {provider} embedding URL: {error}"))
}

fn invalid_response(provider: &str, detail: &str) -> DomainError {
    DomainError::InternalError(format!(
        "{provider} embedding response is invalid: {detail}"
    ))
}

fn map_error_response(provider: &str, status: StatusCode, body: &str) -> DomainError {
    let message = response_error_message(body);
    http_response::classify_http_status(status, message, status.is_server_error(), |message| {
        if status == StatusCode::TOO_MANY_REQUESTS {
            format!("{provider} embedding request was rate limited: {message}")
        } else {
            format!(
                "{provider} embedding request failed with status {}: {message}",
                status.as_u16()
            )
        }
    })
}

fn response_error_message(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .pointer("/error/message")
                .or_else(|| value.get("message"))
                .or_else(|| value.get("detail"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|message| !message.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| {
            let body = body.trim();
            if body.is_empty() {
                "Upstream embedding request failed".to_string()
            } else {
                body.chars().take(1_000).collect()
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn servers_the_page_names_need_approval() {
        let repository =
            HttpEmbeddingRepository::new(Arc::new(HttpClientPool::new("TauriTavern/test")));
        let base_url = || "http://127.0.0.1:9".to_string();
        for protocol in [
            RemoteEmbeddingProtocol::Ollama {
                base_url: base_url(),
                model: "test".into(),
                keep: false,
            },
            RemoteEmbeddingProtocol::LlamaCpp {
                base_url: base_url(),
                api_key: Some("key".into()),
            },
            RemoteEmbeddingProtocol::Vllm {
                base_url: base_url(),
                api_key: Some("key".into()),
                model: "test".into(),
            },
        ] {
            let request = RemoteEmbeddingRequest {
                protocol,
                texts: vec!["hello".into()],
                is_query: false,
            };
            let Err(error) = repository.embed(request).await else {
                panic!("an unapproved server was reached");
            };
            assert!(error.to_string().contains("requires approval"), "{error}");
        }
    }

    #[tokio::test]
    async fn st_extras_embedding_protocol_is_retired() {
        let repository =
            HttpEmbeddingRepository::new(Arc::new(HttpClientPool::new("TauriTavern/test")));
        let error = repository
            .embed(RemoteEmbeddingRequest {
                protocol: RemoteEmbeddingProtocol::Extras {
                    base_url: "http://127.0.0.1:5100".to_string(),
                    api_key: None,
                },
                texts: vec!["hello".into()],
                is_query: false,
            })
            .await
            .err()
            .expect("retired ST Extras embedding must fail");
        assert!(
            matches!(error, DomainError::InvalidData(msg) if msg.contains("ST Extras embedding protocol has been retired"))
        );
    }

    #[test]
    fn openai_embeddings_are_sorted_by_index() {
        let body = json!({
            "data": [
                { "index": 1, "embedding": [0.0, 1.0] },
                { "index": 0, "embedding": [1.0, 0.0] }
            ]
        });

        assert_eq!(
            parse_indexed_embeddings(&body, "data", "test").unwrap(),
            vec![vec![1.0, 0.0], vec![0.0, 1.0]]
        );
    }

    #[test]
    fn malformed_explicit_embedding_index_is_rejected() {
        let body = json!({ "data": [{ "index": "0", "embedding": [1.0] }] });
        assert!(parse_indexed_embeddings(&body, "data", "test").is_err());
    }

    #[test]
    fn malformed_embeddings_fail_instead_of_becoming_zero_vectors() {
        let body = json!({ "embeddings": [[0.0, "bad"]] });
        assert!(parse_embedding_array(&body["embeddings"], "test").is_err());
    }

    #[test]
    fn local_v1_urls_keep_exactly_one_v1_segment() {
        assert_eq!(
            v1_embeddings_url("http://localhost:8080/v1", "test")
                .unwrap()
                .as_str(),
            "http://localhost:8080/v1/embeddings"
        );
    }

    #[test]
    fn response_count_must_match_the_requested_batch() {
        assert!(validate_embedding_count(&[vec![1.0]], 2).is_err());
    }

    #[tokio::test]
    async fn vertex_ai_service_account_uses_injected_token_provider() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        struct StubTokenProvider;

        #[async_trait]
        impl VertexAiAccessTokenProvider for StubTokenProvider {
            async fn get_service_account_access_token(
                &self,
                service_account_json: &str,
            ) -> Result<String, DomainError> {
                assert!(service_account_json.contains("vertex-project"));
                Ok("stub-oauth-token".to_string())
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let read = stream.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..read]).to_string();
            let body = r#"{"predictions":[{"embeddings":{"values":[0.25,0.75]}}]}"#;
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            req
        });

        let repository =
            HttpEmbeddingRepository::new(Arc::new(HttpClientPool::new("TauriTavern/test")))
                .with_vertex_ai_token_provider(Arc::new(StubTokenProvider));

        let batch = repository
            .embed(RemoteEmbeddingRequest {
                protocol: RemoteEmbeddingProtocol::VertexAi {
                    model: "text-embedding-005".to_string(),
                    connection: VertexAiConnection {
                        base_url,
                        credential: VertexAiCredential::ServiceAccount(
                            r#"{"project_id":"vertex-project"}"#.to_string(),
                        ),
                    },
                },
                texts: vec!["hello".to_string()],
                is_query: false,
            })
            .await
            .unwrap();

        let request = server.await.unwrap();
        assert!(request.contains("authorization: Bearer stub-oauth-token"));
        assert_eq!(batch.embeddings, vec![vec![0.25, 0.75]]);
    }
}
