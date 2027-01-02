use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;
use url::Url;

use crate::dto::vector_dto::VectorRouteRequestDto;
use crate::errors::ApplicationError;
use crate::services::openrouter;
use tt_domain::ios_policy::{
    AllowlistMode, AllowlistSetting, IosPolicyActivationReport, IosPolicyScope,
};
use tt_domain::models::chat_completion_source::ChatCompletionSource;
use tt_domain::models::endpoint_url::HostLabel;
use tt_domain::models::secret::SecretKeys;
use tt_domain::models::settings::WorldCompilerApi;
use tt_domain::models::siliconflow::SiliconFlowEndpoint;
use tt_domain::models::vertex_ai::VertexAiSettings;
use tt_domain::models::workers_ai::WorkersAiAccount;
use tt_ports::repositories::secret_repository::SecretRepository;
use tt_ports::repositories::vector_repository::{
    LocalEmbeddingModel, LocalEmbeddingRepository, LocalEmbeddingRequest, RemoteEmbeddingCatalog,
    RemoteEmbeddingProtocol, RemoteEmbeddingRepository, RemoteEmbeddingRequest, VectorScope,
};

const EMBEDDING_BATCH_SIZE: usize = 10;

pub(crate) const KOBOLDCPP_EMBEDDING_RETIRED_ERROR: &str = "Legacy KoboldCpp embedding backend has been retired; use Ollama, llama.cpp, vLLM, OpenAI-compatible, or local embeddings.";

pub(crate) fn koboldcpp_embedding_retired_error() -> ApplicationError {
    ApplicationError::ValidationError(KOBOLDCPP_EMBEDDING_RETIRED_ERROR.to_string())
}

/// Shared multi-source embedding service used by both ST Vector Storage (`VectorService`)
/// and the Rust WorldInfo Hybrid Engine (`WorldInfoEngineService`).
///
/// Holds a single `LocalEmbeddingRepository` singleton (preventing duplicate Candle model
/// weights in RAM), performs multi-source routing, batching, iOS allowlist checks, and L2
/// normalization so dot-product similarity in redb equals exact cosine similarity.
pub struct EmbeddingService {
    remote_embedding_repository: Arc<dyn RemoteEmbeddingRepository>,
    local_embedding_repository: Arc<dyn LocalEmbeddingRepository>,
    secret_repository: Arc<dyn SecretRepository>,
    ios_policy: IosPolicyActivationReport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorSource {
    Transformers,
    Mistral,
    OpenAi,
    Extras,
    Palm,
    TogetherAi,
    NomicAi,
    Cohere,
    Ollama,
    LlamaCpp,
    Vllm,
    WebLlm,
    KoboldCpp,
    VertexAi,
    ElectronHub,
    OpenRouter,
    Chutes,
    NanoGpt,
    SiliconFlow,
    WorkersAi,
}

impl VectorSource {
    pub fn parse(value: &str) -> Result<Self, ApplicationError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "transformers" => Ok(Self::Transformers),
            "mistral" => Ok(Self::Mistral),
            "openai" => Ok(Self::OpenAi),
            "extras" => Ok(Self::Extras),
            "palm" => Ok(Self::Palm),
            "togetherai" => Ok(Self::TogetherAi),
            "nomicai" => Ok(Self::NomicAi),
            "cohere" => Ok(Self::Cohere),
            "ollama" => Ok(Self::Ollama),
            "llamacpp" => Ok(Self::LlamaCpp),
            "vllm" => Ok(Self::Vllm),
            "webllm" => Ok(Self::WebLlm),
            "koboldcpp" => Ok(Self::KoboldCpp),
            "vertexai" => Ok(Self::VertexAi),
            "electronhub" => Ok(Self::ElectronHub),
            "openrouter" => Ok(Self::OpenRouter),
            "chutes" => Ok(Self::Chutes),
            "nanogpt" => Ok(Self::NanoGpt),
            "siliconflow" => Ok(Self::SiliconFlow),
            "workers_ai" => Ok(Self::WorkersAi),
            other => Err(ApplicationError::ValidationError(format!(
                "Unknown vector source: {other}"
            ))),
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Transformers => "transformers",
            Self::Mistral => "mistral",
            Self::OpenAi => "openai",
            Self::Extras => "extras",
            Self::Palm => "palm",
            Self::TogetherAi => "togetherai",
            Self::NomicAi => "nomicai",
            Self::Cohere => "cohere",
            Self::Ollama => "ollama",
            Self::LlamaCpp => "llamacpp",
            Self::Vllm => "vllm",
            Self::WebLlm => "webllm",
            Self::KoboldCpp => "koboldcpp",
            Self::VertexAi => "vertexai",
            Self::ElectronHub => "electronhub",
            Self::OpenRouter => "openrouter",
            Self::Chutes => "chutes",
            Self::NanoGpt => "nanogpt",
            Self::SiliconFlow => "siliconflow",
            Self::WorkersAi => "workers_ai",
        }
    }

    pub const fn policy_source(self) -> Option<ChatCompletionSource> {
        match self {
            Self::OpenAi => Some(ChatCompletionSource::OpenAi),
            Self::Palm => Some(ChatCompletionSource::Makersuite),
            Self::VertexAi => Some(ChatCompletionSource::VertexAi),
            Self::Cohere => Some(ChatCompletionSource::Cohere),
            Self::OpenRouter => Some(ChatCompletionSource::OpenRouter),
            Self::Chutes => Some(ChatCompletionSource::Chutes),
            Self::NanoGpt => Some(ChatCompletionSource::NanoGpt),
            Self::SiliconFlow => Some(ChatCompletionSource::SiliconFlow),
            Self::WorkersAi => Some(ChatCompletionSource::WorkersAi),
            Self::ElectronHub => Some(ChatCompletionSource::ElectronHub),
            Self::Mistral => Some(ChatCompletionSource::MistralAi),
            Self::Extras | Self::Ollama | Self::LlamaCpp | Self::Vllm | Self::KoboldCpp => {
                Some(ChatCompletionSource::Custom)
            }
            Self::Transformers | Self::TogetherAi | Self::NomicAi | Self::WebLlm => None,
        }
    }

    pub const fn uses_custom_endpoint(self) -> bool {
        matches!(
            self,
            Self::Extras | Self::Ollama | Self::LlamaCpp | Self::Vllm | Self::KoboldCpp
        )
    }
}

#[derive(Debug, Clone)]
pub struct EmbeddingSourceContext {
    pub source: VectorSource,
    pub model: String,
    pub profile: String,
    pub local_model: Option<LocalEmbeddingModel>,
}

impl EmbeddingSourceContext {
    pub fn local_default(model: LocalEmbeddingModel) -> Self {
        Self {
            source: VectorSource::Transformers,
            model: model.id().to_string(),
            profile: format!("model={}\nendpoint=", model.profile()),
            local_model: Some(model),
        }
    }

    pub fn from_request(request: &VectorRouteRequestDto) -> Result<Self, ApplicationError> {
        let source = VectorSource::parse(&request.source)?;
        if source == VectorSource::KoboldCpp {
            return Err(koboldcpp_embedding_retired_error());
        }
        let local_model = if source == VectorSource::Transformers {
            let requested = request.model.trim();
            Some(if requested.is_empty() {
                LocalEmbeddingModel::default()
            } else {
                LocalEmbeddingModel::from_id(requested).ok_or_else(|| {
                    let supported = LocalEmbeddingModel::SUPPORTED
                        .map(LocalEmbeddingModel::id)
                        .join(", ");
                    ApplicationError::ValidationError(format!(
                        "Unsupported local embedding model: {requested}. Supported models: {supported}"
                    ))
                })?
            })
        } else {
            None
        };
        let model = local_model
            .map(|model| model.id().to_string())
            .unwrap_or_else(|| source_model(source, &request.model));
        let endpoint = if source.uses_custom_endpoint() {
            custom_endpoint(source, request)?
                .trim()
                .trim_end_matches('/')
        } else {
            ""
        };
        let embedding_profile = local_model
            .map(LocalEmbeddingModel::profile)
            .unwrap_or(&model);
        let profile = format!("model={embedding_profile}\nendpoint={endpoint}");
        Ok(Self {
            source,
            model,
            profile,
            local_model,
        })
    }

    pub fn scope(&self, collection_id: &str) -> VectorScope {
        VectorScope {
            collection_id: collection_id.to_string(),
            source: self.source.key().to_string(),
            profile: self.profile.clone(),
        }
    }
}

impl EmbeddingService {
    pub fn new(
        remote_embedding_repository: Arc<dyn RemoteEmbeddingRepository>,
        local_embedding_repository: Arc<dyn LocalEmbeddingRepository>,
        secret_repository: Arc<dyn SecretRepository>,
        ios_policy: IosPolicyActivationReport,
    ) -> Self {
        Self {
            remote_embedding_repository,
            local_embedding_repository,
            secret_repository,
            ios_policy,
        }
    }

    pub fn resolve_user_endpoint(
        &self,
        source: VectorSource,
        request: &VectorRouteRequestDto,
    ) -> Result<Option<Url>, ApplicationError> {
        if source == VectorSource::KoboldCpp {
            return Err(koboldcpp_embedding_retired_error());
        }
        if !source.uses_custom_endpoint() {
            return Ok(None);
        }
        self.ensure_remote_source_allowed(source)?;
        let endpoint = custom_endpoint(source, request)?;
        Url::parse(endpoint).map(Some).map_err(|error| {
            ApplicationError::ValidationError(format!("Invalid server URL {endpoint:?}: {error}"))
        })
    }

    /// Embeds texts using the local Candle embedding model and applies L2 normalization.
    pub async fn embed_local(
        &self,
        model: LocalEmbeddingModel,
        texts: Vec<String>,
        is_query: bool,
    ) -> Result<Vec<Vec<f32>>, ApplicationError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let expected_count = texts.len();
        let raw = self
            .local_embedding_repository
            .embed(LocalEmbeddingRequest {
                model,
                texts,
                is_query,
            })
            .await?;
        normalize_embeddings(raw, expected_count)
    }

    /// Embeds texts for any configured vector source (local, precomputed, or remote) with
    /// batching and L2 normalization.
    pub async fn embed_for_request(
        &self,
        context: &EmbeddingSourceContext,
        request: &VectorRouteRequestDto,
        texts: Vec<String>,
        is_query: bool,
    ) -> Result<Vec<Vec<f32>>, ApplicationError> {
        let expected_count = texts.len();
        let embeddings = match context.source {
            VectorSource::Transformers => {
                self.local_embedding_repository
                    .embed(LocalEmbeddingRequest {
                        model: context
                            .local_model
                            .expect("transformers source has a local embedding model"),
                        texts,
                        is_query,
                    })
                    .await?
            }
            VectorSource::WebLlm => precomputed_embeddings(&request.embeddings, &texts)?,
            VectorSource::KoboldCpp => {
                return Err(koboldcpp_embedding_retired_error());
            }
            _ => {
                self.ensure_remote_source_allowed(context.source)?;
                let protocol = self.remote_protocol(context, request).await?;
                self.embed_batches(protocol, &texts, is_query).await?
            }
        };

        normalize_embeddings(embeddings, expected_count)
    }

    async fn embed_batches(
        &self,
        protocol: RemoteEmbeddingProtocol,
        texts: &[String],
        is_query: bool,
    ) -> Result<Vec<Vec<f32>>, ApplicationError> {
        let mut embeddings = Vec::with_capacity(texts.len());
        for batch in texts.chunks(EMBEDDING_BATCH_SIZE) {
            let result = self
                .remote_embedding_repository
                .embed(RemoteEmbeddingRequest {
                    protocol: protocol.clone(),
                    texts: batch.to_vec(),
                    is_query,
                })
                .await?;
            embeddings.extend(result.embeddings);
        }
        Ok(embeddings)
    }

    pub(crate) async fn embed_for_compiler(
        &self,
        api: Option<&WorldCompilerApi>,
        local: LocalEmbeddingModel,
        texts: Vec<String>,
        is_query: bool,
    ) -> Result<Vec<Vec<f32>>, ApplicationError> {
        let Some((api, model)) = api.and_then(|a| a.embedding_model.as_ref().map(|m| (a, m)))
        else {
            return self.embed_local(local, texts, is_query).await;
        };
        self.ensure_allowed(Some(ChatCompletionSource::Custom), "world compiler")?;
        let key = crate::services::selected_secret::read_selected_secret(
            self.secret_repository.as_ref(),
            &api.secret_slot(),
            Some(&api.secret_id),
        )
        .await?
        .ok_or_else(|| {
            ApplicationError::ValidationError("World compiler API key missing".into())
        })?;
        let protocol = RemoteEmbeddingProtocol::OpenAi {
            provider: "World Compiler".into(),
            user_configured_endpoint: true,
            base_url: api.base_url.clone(),
            api_key: key,
            model: model.clone(),
            omit_model: false,
            headers: HashMap::new(),
        };
        let embeddings = self.embed_batches(protocol, &texts, is_query).await?;
        normalize_embeddings(embeddings, texts.len())
    }

    pub async fn list_remote_models(
        &self,
        request: &VectorRouteRequestDto,
    ) -> Result<Vec<Value>, ApplicationError> {
        let source = VectorSource::parse(&request.source)?;
        if source == VectorSource::KoboldCpp {
            return Err(koboldcpp_embedding_retired_error());
        }
        self.ensure_remote_source_allowed(source)?;
        let catalog = match source {
            VectorSource::OpenRouter => RemoteEmbeddingCatalog::OpenRouter,
            VectorSource::NanoGpt => RemoteEmbeddingCatalog::NanoGpt {
                api_key: self.required_secret(SecretKeys::NANOGPT, "NanoGPT").await?,
            },
            VectorSource::Chutes => RemoteEmbeddingCatalog::Chutes {
                api_key: self.required_secret(SecretKeys::CHUTES, "Chutes").await?,
            },
            VectorSource::SiliconFlow => RemoteEmbeddingCatalog::SiliconFlow {
                api_key: self
                    .required_secret(SecretKeys::SILICONFLOW, "SiliconFlow")
                    .await?,
                endpoint: SiliconFlowEndpoint::parse(&request.siliconflow_endpoint)?,
            },
            VectorSource::WorkersAi => RemoteEmbeddingCatalog::WorkersAi {
                api_key: self
                    .required_secret(SecretKeys::WORKERS_AI, "Cloudflare Workers AI")
                    .await?,
                account: WorkersAiAccount::parse(&request.workers_ai_account_id)?,
            },
            other => {
                return Err(ApplicationError::ValidationError(format!(
                    "Vector source {} does not list embedding models",
                    other.key()
                )));
            }
        };
        Ok(self
            .remote_embedding_repository
            .list_models(catalog)
            .await?)
    }

    async fn remote_protocol(
        &self,
        context: &EmbeddingSourceContext,
        request: &VectorRouteRequestDto,
    ) -> Result<RemoteEmbeddingProtocol, ApplicationError> {
        let protocol = match context.source {
            VectorSource::TogetherAi => openai_protocol(
                "Together AI",
                "https://api.together.xyz/v1",
                self.required_secret(SecretKeys::TOGETHERAI, "Together AI")
                    .await?,
                &context.model,
            ),
            VectorSource::Mistral => openai_protocol(
                "Mistral AI",
                "https://api.mistral.ai/v1",
                self.required_secret(SecretKeys::MISTRALAI, "Mistral AI")
                    .await?,
                &context.model,
            ),
            VectorSource::OpenAi => openai_protocol(
                "OpenAI",
                "https://api.openai.com/v1",
                self.required_secret(SecretKeys::OPENAI, "OpenAI").await?,
                &context.model,
            ),
            VectorSource::ElectronHub => openai_protocol(
                "ElectronHub",
                "https://api.electronhub.ai/v1",
                self.required_secret(SecretKeys::ELECTRONHUB, "ElectronHub")
                    .await?,
                &context.model,
            ),
            VectorSource::OpenRouter => RemoteEmbeddingProtocol::OpenAi {
                user_configured_endpoint: false,
                provider: "OpenRouter".to_string(),
                base_url: "https://openrouter.ai/api/v1".to_string(),
                api_key: self
                    .required_secret(SecretKeys::OPENROUTER, "OpenRouter")
                    .await?,
                model: context.model.clone(),
                omit_model: false,
                headers: openrouter::attribution_headers(),
            },
            VectorSource::Chutes => RemoteEmbeddingProtocol::OpenAi {
                user_configured_endpoint: false,
                provider: "Chutes".to_string(),
                base_url: format!(
                    "https://{}.chutes.ai/v1",
                    HostLabel::parse("Chutes model", &context.model)?
                ),
                api_key: self.required_secret(SecretKeys::CHUTES, "Chutes").await?,
                model: context.model.clone(),
                omit_model: true,
                headers: HashMap::new(),
            },
            VectorSource::NanoGpt => openai_protocol(
                "NanoGPT",
                "https://nano-gpt.com/api/v1",
                self.required_secret(SecretKeys::NANOGPT, "NanoGPT").await?,
                &context.model,
            ),
            VectorSource::SiliconFlow => openai_protocol(
                "SiliconFlow",
                SiliconFlowEndpoint::parse(&request.siliconflow_endpoint)?.base_url(),
                self.required_secret(SecretKeys::SILICONFLOW, "SiliconFlow")
                    .await?,
                &context.model,
            ),
            VectorSource::WorkersAi => openai_protocol(
                "Cloudflare Workers AI",
                WorkersAiAccount::parse(&request.workers_ai_account_id)?
                    .openai_base_url()?
                    .as_str(),
                self.required_secret(SecretKeys::WORKERS_AI, "Cloudflare Workers AI")
                    .await?,
                &context.model,
            ),
            VectorSource::NomicAi => RemoteEmbeddingProtocol::Nomic {
                api_key: self
                    .required_secret(SecretKeys::NOMICAI, "Nomic AI")
                    .await?,
            },
            VectorSource::Cohere => RemoteEmbeddingProtocol::Cohere {
                api_key: self.required_secret(SecretKeys::COHERE, "Cohere").await?,
                model: context.model.clone(),
            },
            VectorSource::Extras => RemoteEmbeddingProtocol::Extras {
                base_url: custom_endpoint(context.source, request)?.to_string(),
                api_key: non_empty(&request.extras_key),
            },
            VectorSource::Palm => RemoteEmbeddingProtocol::GoogleAiStudio {
                api_key: self
                    .required_secret(SecretKeys::MAKERSUITE, "Google AI Studio")
                    .await?,
                model: context.model.clone(),
            },
            VectorSource::VertexAi => {
                let settings = VertexAiSettings::parse(
                    &request.vertexai_auth_mode,
                    &request.vertexai_region,
                    &request.vertexai_express_project_id,
                )?;
                let credential = self
                    .required_secret(settings.auth_mode().secret_key(), "Google Vertex AI")
                    .await?;
                RemoteEmbeddingProtocol::VertexAi {
                    model: context.model.clone(),
                    connection: settings.connect(credential)?,
                }
            }
            VectorSource::Ollama => RemoteEmbeddingProtocol::Ollama {
                base_url: custom_endpoint(context.source, request)?.to_string(),
                model: required_value(&context.model, "model")?.to_string(),
                keep: request.keep,
            },
            VectorSource::LlamaCpp => RemoteEmbeddingProtocol::LlamaCpp {
                base_url: custom_endpoint(context.source, request)?.to_string(),
                api_key: self.optional_secret(SecretKeys::LLAMACPP).await?,
            },
            VectorSource::Vllm => RemoteEmbeddingProtocol::Vllm {
                base_url: custom_endpoint(context.source, request)?.to_string(),
                api_key: self.optional_secret(SecretKeys::VLLM).await?,
                model: required_value(&context.model, "model")?.to_string(),
            },
            VectorSource::KoboldCpp => {
                return Err(koboldcpp_embedding_retired_error());
            }
            VectorSource::Transformers | VectorSource::WebLlm => {
                return Err(ApplicationError::InternalError(
                    "Local embedding source reached remote transport".to_string(),
                ));
            }
        };
        Ok(protocol)
    }

    pub fn ensure_remote_source_allowed(
        &self,
        source: VectorSource,
    ) -> Result<(), ApplicationError> {
        self.ensure_allowed(source.policy_source(), source.key())
    }

    fn ensure_allowed(
        &self,
        policy: Option<ChatCompletionSource>,
        name: &str,
    ) -> Result<(), ApplicationError> {
        if self.ios_policy.scope != IosPolicyScope::Ios {
            return Ok(());
        }

        let llm = &self.ios_policy.capabilities.llm;
        let allowed = match policy {
            Some(chat_source) => llm.allows_chat_completion_source(chat_source),
            None => matches!(
                llm.chat_completion_sources.allowlist,
                AllowlistSetting::Mode(AllowlistMode::All)
            ),
        };
        if allowed {
            return Ok(());
        }

        Err(ApplicationError::PermissionDenied(format!(
            "iOS policy disabled vector source: {name}"
        )))
    }

    async fn required_secret(&self, key: &str, provider: &str) -> Result<String, ApplicationError> {
        self.optional_secret(key).await?.ok_or_else(|| {
            ApplicationError::ValidationError(format!(
                "{provider} API key is missing. Please configure {key}."
            ))
        })
    }

    async fn optional_secret(&self, key: &str) -> Result<Option<String>, ApplicationError> {
        Ok(self
            .secret_repository
            .read_secret(key, None)
            .await?
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty()))
    }
}

pub fn normalize_embeddings(
    mut embeddings: Vec<Vec<f32>>,
    expected_count: usize,
) -> Result<Vec<Vec<f32>>, ApplicationError> {
    if embeddings.len() != expected_count {
        return Err(ApplicationError::InternalError(format!(
            "Embedding provider returned {} vectors for {expected_count} inputs",
            embeddings.len()
        )));
    }

    let mut dimension = None;
    for embedding in &mut embeddings {
        if embedding.is_empty() {
            return Err(ApplicationError::ValidationError(
                "Embedding must not be empty".to_string(),
            ));
        }
        if embedding.iter().any(|value| !value.is_finite()) {
            return Err(ApplicationError::ValidationError(
                "Embedding contains a non-finite value".to_string(),
            ));
        }
        if let Some(dimension) = dimension {
            if embedding.len() != dimension {
                return Err(ApplicationError::ValidationError(
                    "Embedding batch contains mixed dimensions".to_string(),
                ));
            }
        } else {
            dimension = Some(embedding.len());
        }

        let norm = embedding
            .iter()
            .map(|value| f64::from(*value).powi(2))
            .sum::<f64>()
            .sqrt();
        if norm <= f64::EPSILON {
            return Err(ApplicationError::ValidationError(
                "Embedding must not be a zero vector".to_string(),
            ));
        }
        for value in embedding {
            *value = (f64::from(*value) / norm) as f32;
        }
    }
    Ok(embeddings)
}

fn openai_protocol(
    provider: &str,
    base_url: &str,
    api_key: String,
    model: &str,
) -> RemoteEmbeddingProtocol {
    RemoteEmbeddingProtocol::OpenAi {
        provider: provider.to_string(),
        user_configured_endpoint: false,
        base_url: base_url.to_string(),
        api_key,
        model: model.to_string(),
        omit_model: false,
        headers: HashMap::new(),
    }
}

fn source_model(source: VectorSource, requested: &str) -> String {
    match source {
        VectorSource::Mistral => return "mistral-embed".to_string(),
        VectorSource::NomicAi => return "nomic-embed-text-v1.5".to_string(),
        _ => {}
    }
    let requested = requested.trim();
    if !requested.is_empty() {
        return requested.to_string();
    }
    match source {
        VectorSource::OpenAi => "text-embedding-ada-002",
        VectorSource::Palm | VectorSource::VertexAi => "text-embedding-005",
        VectorSource::TogetherAi => "togethercomputer/m2-bert-80M-32k-retrieval",
        VectorSource::Cohere => "embed-english-v3.0",
        VectorSource::Ollama => "mxbai-embed-large",
        VectorSource::ElectronHub => "text-embedding-3-small",
        VectorSource::OpenRouter => "openai/text-embedding-3-large",
        VectorSource::Chutes => "chutes-qwen-qwen3-embedding-8b",
        VectorSource::NanoGpt => "text-embedding-3-small",
        VectorSource::SiliconFlow => "Qwen/Qwen3-Embedding-0.6B",
        VectorSource::WorkersAi => "@cf/baai/bge-m3",
        VectorSource::Extras
        | VectorSource::KoboldCpp
        | VectorSource::Transformers
        | VectorSource::Mistral
        | VectorSource::NomicAi
        | VectorSource::LlamaCpp
        | VectorSource::Vllm
        | VectorSource::WebLlm => "",
    }
    .to_string()
}

fn precomputed_embeddings(
    embeddings: &HashMap<String, Vec<f32>>,
    texts: &[String],
) -> Result<Vec<Vec<f32>>, ApplicationError> {
    texts
        .iter()
        .map(|text| {
            embeddings.get(text).cloned().ok_or_else(|| {
                ApplicationError::ValidationError(
                    "Precomputed embedding is missing for a requested text".to_string(),
                )
            })
        })
        .collect()
}

fn custom_endpoint(
    source: VectorSource,
    request: &VectorRouteRequestDto,
) -> Result<&str, ApplicationError> {
    match source {
        VectorSource::Extras => required_value(&request.extras_url, "extrasUrl"),
        _ => required_value(&request.api_url, "apiUrl"),
    }
}

fn required_value<'a>(value: &'a str, field: &str) -> Result<&'a str, ApplicationError> {
    if value.trim().is_empty() {
        Err(ApplicationError::ValidationError(format!(
            "{field} is required"
        )))
    } else {
        Ok(value)
    }
}

fn non_empty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use serde_json::Value;
    use tt_domain::errors::DomainError;
    use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingRepository, LocalEmbeddingRequest, RemoteEmbeddingBatch,
        RemoteEmbeddingCatalog, RemoteEmbeddingProtocol, RemoteEmbeddingRepository,
        RemoteEmbeddingRequest,
    };

    use super::{
        EmbeddingService, EmbeddingSourceContext, KOBOLDCPP_EMBEDDING_RETIRED_ERROR, VectorSource,
    };
    use crate::dto::vector_dto::VectorRouteRequestDto;
    use crate::errors::ApplicationError;

    struct PanicRemoteEmbeddingRepo;

    #[async_trait]
    impl RemoteEmbeddingRepository for PanicRemoteEmbeddingRepo {
        async fn embed(
            &self,
            _request: RemoteEmbeddingRequest,
        ) -> Result<RemoteEmbeddingBatch, DomainError> {
            unreachable!("retired KoboldCpp must fail before remote transport")
        }

        async fn list_models(
            &self,
            _catalog: RemoteEmbeddingCatalog,
        ) -> Result<Vec<Value>, DomainError> {
            unreachable!("retired KoboldCpp must fail before remote transport")
        }
    }

    struct PanicLocalEmbeddingRepo;

    #[async_trait]
    impl LocalEmbeddingRepository for PanicLocalEmbeddingRepo {
        async fn embed(
            &self,
            _request: LocalEmbeddingRequest,
        ) -> Result<Vec<Vec<f32>>, DomainError> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn koboldcpp_embedding_backend_is_retired_across_entry_points() {
        let service = EmbeddingService::new(
            Arc::new(PanicRemoteEmbeddingRepo),
            Arc::new(PanicLocalEmbeddingRepo),
            Arc::new(crate::test_support::TestSecretRepository::with_entries(&[])),
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap(),
        );
        let request = VectorRouteRequestDto {
            source: "koboldcpp".to_string(),
            model: "embed.gguf".to_string(),
            api_url: "http://localhost:5001".to_string(),
            ..Default::default()
        };

        let ctx_err = EmbeddingSourceContext::from_request(&request)
            .expect_err("KoboldCpp source context must be rejected");
        assert!(
            matches!(ctx_err, ApplicationError::ValidationError(ref msg) if msg == KOBOLDCPP_EMBEDDING_RETIRED_ERROR)
        );

        let endpoint_err = service
            .resolve_user_endpoint(VectorSource::KoboldCpp, &request)
            .expect_err("KoboldCpp endpoint resolution must be rejected");
        assert!(
            matches!(endpoint_err, ApplicationError::ValidationError(ref msg) if msg == KOBOLDCPP_EMBEDDING_RETIRED_ERROR)
        );

        let direct_context = EmbeddingSourceContext {
            source: VectorSource::KoboldCpp,
            model: "embed.gguf".to_string(),
            profile: "model=embed.gguf\nendpoint=http://localhost:5001".to_string(),
            local_model: None,
        };
        let embed_err = service
            .embed_for_request(&direct_context, &request, vec!["hello".to_string()], false)
            .await
            .expect_err("KoboldCpp embedding must be rejected");
        assert!(
            matches!(embed_err, ApplicationError::ValidationError(ref msg) if msg == KOBOLDCPP_EMBEDDING_RETIRED_ERROR)
        );

        let models_err = service
            .list_remote_models(&request)
            .await
            .expect_err("KoboldCpp model listing must be rejected");
        assert!(
            matches!(models_err, ApplicationError::ValidationError(ref msg) if msg == KOBOLDCPP_EMBEDDING_RETIRED_ERROR)
        );
    }

    #[test]
    fn normalize_embeddings_rejects_count_mismatch_empty_non_finite_and_mixed_dimensions() {
        use super::normalize_embeddings;

        // Count mismatch -> InternalError
        let err =
            normalize_embeddings(vec![vec![1.0, 0.0]], 2).expect_err("count mismatch must fail");
        assert!(matches!(
            err,
            ApplicationError::InternalError(ref msg) if msg.contains("returned 1 vectors for 2 inputs")
        ));

        // Empty vector -> ValidationError
        let err = normalize_embeddings(vec![vec![]], 1).expect_err("empty vector must fail");
        assert!(matches!(
            err,
            ApplicationError::ValidationError(ref msg) if msg.contains("must not be empty")
        ));

        // Non-finite values -> ValidationError
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let err = normalize_embeddings(vec![vec![1.0, bad]], 1)
                .expect_err(&format!("non-finite {bad:?} must fail"));
            assert!(matches!(
                err,
                ApplicationError::ValidationError(ref msg) if msg.contains("non-finite")
            ));
        }

        // Mismatched dimensions -> ValidationError
        let err = normalize_embeddings(vec![vec![1.0, 0.0], vec![1.0, 0.0, 0.0]], 2)
            .expect_err("mixed dimensions must fail");
        assert!(matches!(
            err,
            ApplicationError::ValidationError(ref msg) if msg.contains("mixed dimensions")
        ));

        // Zero vector -> ValidationError
        let err = normalize_embeddings(vec![vec![0.0, 0.0]], 1).expect_err("zero vector must fail");
        assert!(matches!(
            err,
            ApplicationError::ValidationError(ref msg) if msg.contains("zero vector")
        ));
    }

    #[derive(Default)]
    struct BatchRecordingRemoteRepo {
        batches: std::sync::Mutex<Vec<(RemoteEmbeddingProtocol, Vec<String>)>>,
    }

    #[async_trait]
    impl RemoteEmbeddingRepository for BatchRecordingRemoteRepo {
        async fn embed(
            &self,
            request: RemoteEmbeddingRequest,
        ) -> Result<RemoteEmbeddingBatch, DomainError> {
            let embeddings = request
                .texts
                .iter()
                .enumerate()
                .map(|(idx, _)| vec![(idx + 1) as f32, 0.0])
                .collect();
            self.batches
                .lock()
                .unwrap()
                .push((request.protocol, request.texts));
            Ok(RemoteEmbeddingBatch {
                embeddings,
                reported_model: None,
            })
        }

        async fn list_models(
            &self,
            _catalog: RemoteEmbeddingCatalog,
        ) -> Result<Vec<Value>, DomainError> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn remote_providers_batch_by_ten_items() {
        let remote = Arc::new(BatchRecordingRemoteRepo::default());
        let service = EmbeddingService::new(
            remote.clone(),
            Arc::new(PanicLocalEmbeddingRepo),
            Arc::new(crate::test_support::TestSecretRepository::active(
                tt_domain::models::secret::SecretKeys::OPENAI,
                "oa-key",
            )),
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap(),
        );
        let request = VectorRouteRequestDto {
            source: "openai".to_string(),
            ..Default::default()
        };
        let context = EmbeddingSourceContext::from_request(&request).unwrap();
        let texts = (0..25).map(|i| format!("text-{i}")).collect::<Vec<_>>();

        let result = service
            .embed_for_request(&context, &request, texts, false)
            .await
            .unwrap();
        assert_eq!(result.len(), 25);

        let batches = remote.batches.lock().unwrap();
        let sizes = batches.iter().map(|(_, t)| t.len()).collect::<Vec<_>>();
        assert_eq!(sizes, vec![10, 10, 5]);
        assert_eq!(batches[0].1[0], "text-0");
        assert_eq!(batches[1].1[0], "text-10");
        assert_eq!(batches[2].1[4], "text-24");
    }

    #[tokio::test]
    async fn webllm_returns_normalized_precomputed_vectors_and_errors_when_missing() {
        let service = EmbeddingService::new(
            Arc::new(PanicRemoteEmbeddingRepo),
            Arc::new(PanicLocalEmbeddingRepo),
            Arc::new(crate::test_support::TestSecretRepository::with_entries(&[])),
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap(),
        );
        let request = VectorRouteRequestDto {
            source: "webllm".to_string(),
            embeddings: std::collections::HashMap::from([("hello".to_string(), vec![3.0, 4.0])]),
            ..Default::default()
        };
        let context = EmbeddingSourceContext::from_request(&request).unwrap();

        let ok = service
            .embed_for_request(&context, &request, vec!["hello".to_string()], false)
            .await
            .unwrap();
        assert!((ok[0][0] - 0.6).abs() < 1e-6);
        assert!((ok[0][1] - 0.8).abs() < 1e-6);

        let err = service
            .embed_for_request(
                &context,
                &request,
                vec!["hello".to_string(), "missing".to_string()],
                false,
            )
            .await
            .expect_err("missing precomputed vector must fail");
        assert!(matches!(
            err,
            ApplicationError::ValidationError(ref msg)
                if msg.contains("Precomputed embedding is missing")
        ));
    }

    #[tokio::test]
    async fn ios_allowlist_blocks_unapproved_remote_sources_and_chutes_rejects_bad_host_labels() {
        use tt_domain::ios_policy::IosPolicyProfile;
        use tt_domain::models::secret::SecretKeys;

        // 1. iOS External Beta profile has allowlist List(["openai", "claude", "makersuite"])
        // and endpoint_overrides = false.
        let ios_restricted = resolve_ios_policy_activation_report(
            IosPolicyScope::Ios,
            None,
            Some(IosPolicyProfile::IosExternalBeta),
        )
        .unwrap();
        let restricted_service = EmbeddingService::new(
            Arc::new(PanicRemoteEmbeddingRepo),
            Arc::new(PanicLocalEmbeddingRepo),
            Arc::new(crate::test_support::TestSecretRepository::with_entries(&[])),
            ios_restricted,
        );

        assert!(
            restricted_service
                .ensure_remote_source_allowed(VectorSource::OpenAi)
                .is_ok()
        );
        assert!(
            restricted_service
                .ensure_remote_source_allowed(VectorSource::Palm)
                .is_ok()
        );
        for blocked in [
            VectorSource::OpenRouter,
            VectorSource::Chutes,
            VectorSource::TogetherAi, // policy_source() == None -> requires AllowlistMode::All
            VectorSource::NomicAi,    // policy_source() == None -> requires AllowlistMode::All
            VectorSource::Ollama,     // Custom requires allowlist + endpoint_overrides
        ] {
            let err = restricted_service
                .ensure_remote_source_allowed(blocked)
                .expect_err(&format!("iOS allowlist must block {blocked:?}"));
            assert!(matches!(err, ApplicationError::PermissionDenied(_)));
        }

        // Also verified through embed_for_request and resolve_user_endpoint before remote transport.
        let blocked_req = VectorRouteRequestDto {
            source: "ollama".to_string(),
            api_url: "http://127.0.0.1:11434".to_string(),
            ..Default::default()
        };
        let blocked_ctx = EmbeddingSourceContext::from_request(&blocked_req).unwrap();
        assert!(matches!(
            restricted_service.resolve_user_endpoint(VectorSource::Ollama, &blocked_req),
            Err(ApplicationError::PermissionDenied(_))
        ));
        assert!(matches!(
            restricted_service
                .embed_for_request(&blocked_ctx, &blocked_req, vec!["hi".to_string()], false)
                .await,
            Err(ApplicationError::PermissionDenied(_))
        ));

        // iOS Full profile uses AllowlistMode::All -> unmapped sources like TogetherAi are allowed.
        let ios_all = resolve_ios_policy_activation_report(
            IosPolicyScope::Ios,
            None,
            Some(IosPolicyProfile::Full),
        )
        .unwrap();
        let full_ios_service = EmbeddingService::new(
            Arc::new(PanicRemoteEmbeddingRepo),
            Arc::new(PanicLocalEmbeddingRepo),
            Arc::new(crate::test_support::TestSecretRepository::with_entries(&[])),
            ios_all,
        );
        assert!(
            full_ios_service
                .ensure_remote_source_allowed(VectorSource::TogetherAi)
                .is_ok()
        );

        // 2. Chutes HostLabel injection guard rejects host-escaping model labels before transport.
        let remote = Arc::new(BatchRecordingRemoteRepo::default());
        let chutes_service = EmbeddingService::new(
            remote.clone(),
            Arc::new(PanicLocalEmbeddingRepo),
            Arc::new(crate::test_support::TestSecretRepository::active(
                SecretKeys::CHUTES,
                "chutes-key",
            )),
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap(),
        );

        for bad_model in [
            "evil.example/x?",
            "a.b",
            "evil.example#",
            "user@evil",
            "-leading",
            "trailing-",
        ] {
            let req = VectorRouteRequestDto {
                source: "chutes".to_string(),
                model: bad_model.to_string(),
                ..Default::default()
            };
            let ctx = EmbeddingSourceContext::from_request(&req).unwrap();
            let err = chutes_service
                .embed_for_request(&ctx, &req, vec!["hi".to_string()], false)
                .await
                .expect_err(&format!("bad Chutes HostLabel {bad_model:?} must fail"));
            assert!(
                matches!(err, ApplicationError::ValidationError(_)),
                "expected ValidationError for {bad_model:?}, got {err:?}"
            );
        }
        assert!(remote.batches.lock().unwrap().is_empty());

        // Valid HostLabel builds expected https://<label>.chutes.ai/v1 base URL.
        let ok_req = VectorRouteRequestDto {
            source: "chutes".to_string(),
            model: "chutes-qwen-qwen3-embedding-8b".to_string(),
            ..Default::default()
        };
        let ok_ctx = EmbeddingSourceContext::from_request(&ok_req).unwrap();
        chutes_service
            .embed_for_request(&ok_ctx, &ok_req, vec!["hi".to_string()], false)
            .await
            .unwrap();
        let batches = remote.batches.lock().unwrap();
        assert!(matches!(
            &batches[0].0,
            RemoteEmbeddingProtocol::OpenAi {
                base_url,
                omit_model: true,
                ..
            } if base_url == "https://chutes-qwen-qwen3-embedding-8b.chutes.ai/v1"
        ));
    }
}
