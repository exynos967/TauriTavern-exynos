use async_trait::async_trait;
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::HashMap;

use tt_contracts::llm_ir::CanonicalMessage;
use tt_contracts::observability::{
    FetchRewriteTraceDto, PromptProvenanceDto, RequestDescriptionDto,
};
use tt_domain::errors::DomainError;
use tt_domain::models::bedrock_model::{BedrockModelFamily, BedrockModelSpec};
use tt_domain::models::claude_model::is_vertex_ai_claude_model_id;

use crate::generation_stream::{GenerationCancelReceiver, GenerationStreamSender};
pub use tt_domain::models::chat_completion_source::ChatCompletionSource;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AnthropicBetaHeaderMode {
    #[default]
    None,
    PromptCachingOnly,
    ClaudeDefaults,
}

#[derive(Debug, Clone)]
pub struct ChatCompletionApiConfig {
    pub base_url: String,
    /// The endpoint came from custom_url or reverse_proxy and must use the
    /// user-endpoint HTTP policy.
    pub user_configured_endpoint: bool,
    pub api_key: String,
    pub authorization_header: Option<String>,
    pub vertexai_service_account_json: Option<String>,
    pub extra_headers: HashMap<String, String>,
    pub additional_headers: HashMap<String, String>,
    pub anthropic_beta_header_mode: AnthropicBetaHeaderMode,
    /// Optional dotted JSON path (e.g. `output.message.content.0.text`) used by
    /// the AWS Bedrock custom-template escape hatch to lift the assistant text
    /// out of an arbitrary non-stream response body. When set, the
    /// infrastructure layer bypasses provider-specific normalizers and
    /// extracts text from this path instead.
    pub aws_bedrock_custom_response_path: Option<String>,
    /// Same as [`aws_bedrock_custom_response_path`] but applied to each
    /// streaming chunk JSON. Empty / missing chunks are silently dropped so
    /// terminal sentinel events don't surface as blank deltas.
    pub aws_bedrock_custom_stream_path: Option<String>,
    /// Native Rust context compilation provenance persisted alongside LLM API logs;
    /// never transmitted to upstream model providers.
    pub provenance: Option<PromptProvenanceDto>,
    pub fetch_rewrite: Option<FetchRewriteTraceDto>,
}

pub const CHAT_COMPLETION_PROVIDER_STATE_FIELD: &str = "_tauritavern_provider_state";
pub const OPENAI_RESPONSES_WEBSOCKET_TRANSPORT: &str = "responses_websocket";
pub const STABLE_CHAT_ID_FIELD: &str = "_tauritavern_stable_chat_id";
pub const CACHE_SCOPE_FIELD: &str = "_tauritavern_cache_scope";
pub const CACHE_STATIC_PREFIX_END_FIELD: &str = "_tauritavern_cache_static_prefix_end";
pub const CACHE_HISTORY_END_FIELD: &str = "_tauritavern_cache_history_end";
pub const PROVENANCE_FIELD: &str = "_tauritavern_provenance";
pub const FETCH_REWRITE_FIELD: &str = "_tauritavern_fetch_rewrite";

pub const NATIVE_CLAUDE: &str = "claude";
pub const NATIVE_GEMINI: &str = "gemini";
pub const NATIVE_GEMINI_INTERACTIONS: &str = "gemini_interactions";
pub const NATIVE_OPENAI_RESPONSES: &str = "openai_responses";

const OPENCODE_ZEN_API_BASE: &str = "https://opencode.ai/inference/v1";
const OPENCODE_GO_API_BASE: &str = "https://opencode.ai/inference/go/v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CustomApiFormat {
    #[default]
    OpenAiCompat,
    OpenAiResponses,
    ClaudeMessages,
    GeminiInteractions,
    GeminiGenerateContent,
}

impl CustomApiFormat {
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        match raw.trim() {
            "" | "openai_compat" => Ok(Self::OpenAiCompat),
            "openai_responses" => Ok(Self::OpenAiResponses),
            "claude_messages" => Ok(Self::ClaudeMessages),
            "gemini_interactions" => Ok(Self::GeminiInteractions),
            "gemini_generate_content" => Ok(Self::GeminiGenerateContent),
            other => Err(DomainError::InvalidData(format!(
                "Unsupported custom_api_format: {other}"
            ))),
        }
    }

    pub const fn model_list_source(self) -> ChatCompletionSource {
        match self {
            Self::OpenAiCompat | Self::OpenAiResponses => ChatCompletionSource::Custom,
            Self::ClaudeMessages => ChatCompletionSource::Claude,
            Self::GeminiInteractions | Self::GeminiGenerateContent => {
                ChatCompletionSource::Makersuite
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenCodeApiFormat {
    OpenAiCompat,
    OpenAiResponses,
    ClaudeMessages,
    Gemini,
}

impl OpenCodeApiFormat {
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        match raw.trim() {
            "" | "openai_compat" => Ok(Self::OpenAiCompat),
            "openai_responses" => Ok(Self::OpenAiResponses),
            "claude_messages" => Ok(Self::ClaudeMessages),
            "gemini" => Ok(Self::Gemini),
            other => Err(DomainError::InvalidData(format!(
                "Unsupported opencode_api_format: {other}"
            ))),
        }
    }

    pub fn base_url(endpoint: &str) -> Result<&'static str, DomainError> {
        match endpoint.trim() {
            "" | "zen" => Ok(OPENCODE_ZEN_API_BASE),
            "go" => Ok(OPENCODE_GO_API_BASE),
            other => Err(DomainError::InvalidData(format!(
                "Unsupported OpenCode endpoint: {other}"
            ))),
        }
    }

    pub fn resolve_format(endpoint: &str, api_format: &str) -> Result<Self, DomainError> {
        Self::base_url(endpoint)?;
        Self::parse(api_format)
    }

    pub fn from_payload(payload: &Map<String, Value>) -> Result<Self, DomainError> {
        Self::resolve_format(
            payload
                .get("opencode_endpoint")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            payload
                .get("opencode_api_format")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
    }
}

/// Canonical wire dialect selected for a chat completion request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatCompletionWireFormat {
    OpenAiCompatible,
    OpenAiResponses,
    ClaudeMessages,
    Gemini,
    GeminiInteractions,
}

impl ChatCompletionWireFormat {
    pub fn from_payload(
        source: ChatCompletionSource,
        payload: &Map<String, Value>,
    ) -> Result<Self, DomainError> {
        if source == ChatCompletionSource::Custom {
            let format = CustomApiFormat::parse(
                payload
                    .get("custom_api_format")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            )?;
            return Ok(match format {
                CustomApiFormat::OpenAiCompat => Self::OpenAiCompatible,
                CustomApiFormat::OpenAiResponses => Self::OpenAiResponses,
                CustomApiFormat::ClaudeMessages => Self::ClaudeMessages,
                CustomApiFormat::GeminiInteractions => Self::GeminiInteractions,
                CustomApiFormat::GeminiGenerateContent => Self::Gemini,
            });
        }

        if source == ChatCompletionSource::OpenCode {
            return Ok(match OpenCodeApiFormat::from_payload(payload)? {
                OpenCodeApiFormat::OpenAiCompat => Self::OpenAiCompatible,
                OpenCodeApiFormat::OpenAiResponses => Self::OpenAiResponses,
                OpenCodeApiFormat::ClaudeMessages => Self::ClaudeMessages,
                OpenCodeApiFormat::Gemini => Self::Gemini,
            });
        }

        Ok(match source {
            ChatCompletionSource::OpenAi
                if payload
                    .get("model")
                    .and_then(Value::as_str)
                    .is_some_and(|model| {
                        model.starts_with("gpt-6-") || model.starts_with("gpt-6.")
                    }) =>
            {
                Self::OpenAiResponses
            }
            ChatCompletionSource::Claude => Self::ClaudeMessages,
            ChatCompletionSource::AwsBedrock if is_bedrock_claude_payload(payload) => {
                Self::ClaudeMessages
            }
            ChatCompletionSource::VertexAi if is_vertexai_claude_payload(payload) => {
                Self::ClaudeMessages
            }
            ChatCompletionSource::Makersuite | ChatCompletionSource::VertexAi => Self::Gemini,
            _ => Self::OpenAiCompatible,
        })
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "openai_compatible",
            Self::OpenAiResponses => "openai_responses",
            Self::ClaudeMessages => "claude_messages",
            Self::Gemini => "gemini",
            Self::GeminiInteractions => "gemini_interactions",
        }
    }

    pub const fn native_key(self) -> Option<&'static str> {
        match self {
            Self::OpenAiCompatible => None,
            Self::OpenAiResponses => Some(NATIVE_OPENAI_RESPONSES),
            Self::ClaudeMessages => Some(NATIVE_CLAUDE),
            Self::Gemini => Some(NATIVE_GEMINI),
            Self::GeminiInteractions => Some(NATIVE_GEMINI_INTERACTIONS),
        }
    }
}

fn is_bedrock_claude_payload(payload: &Map<String, Value>) -> bool {
    payload
        .get("aws_bedrock_use_custom_template")
        .and_then(Value::as_bool)
        != Some(true)
        && payload
            .get("model")
            .and_then(Value::as_str)
            .is_some_and(|model| {
                BedrockModelSpec::classify(model).family() == BedrockModelFamily::AnthropicClaude
            })
}

fn is_vertexai_claude_payload(payload: &Map<String, Value>) -> bool {
    payload
        .get("model")
        .and_then(Value::as_str)
        .is_some_and(is_vertex_ai_claude_model_id)
}

/// Canonical request handed by `tt-application` across the port boundary to the
/// provider wire-format adapter (`tt-adapter-llm-http`).
#[derive(Debug, Clone)]
pub struct ChatCompletionWirePayloadRequest {
    pub source: ChatCompletionSource,
    pub format: ChatCompletionWireFormat,
    /// Optional canonical IR messages prepared by the application layer. When `Some`,
    /// the wire codec serializes these canonical messages instead of raw `payload["messages"]`.
    pub canonical_messages: Option<Vec<CanonicalMessage>>,
    /// Provider parameters and fallback raw payload fields.
    pub payload: Map<String, Value>,
}

impl ChatCompletionWirePayloadRequest {
    pub fn from_payload(
        source: ChatCompletionSource,
        format: ChatCompletionWireFormat,
        payload: Map<String, Value>,
    ) -> Self {
        Self {
            source,
            format,
            canonical_messages: None,
            payload,
        }
    }

    pub fn with_canonical_messages(mut self, messages: Vec<CanonicalMessage>) -> Self {
        self.canonical_messages = Some(messages);
        self
    }
}

/// Provider wire-ready endpoint path and JSON body produced by [`ChatCompletionWireCodec`].
#[derive(Debug, Clone, PartialEq)]
pub struct EncodedWirePayload {
    pub endpoint_path: String,
    pub body: Value,
}

/// Pure wire-format encoder port separating `tt-application` orchestration from
/// provider-specific request payload dialects in `tt-adapter-llm-http`.
pub trait ChatCompletionWireCodec: Send + Sync {
    fn encode_request(
        &self,
        request: ChatCompletionWirePayloadRequest,
    ) -> Result<EncodedWirePayload, DomainError>;

    /// Validates whether the requested prompt cache TTL is supported by the provider wire
    /// target (for example, Vertex AI Claude models that reject 1h cache TTL).
    fn validate_prompt_cache_ttl(
        &self,
        _source: ChatCompletionSource,
        _endpoint_path: &str,
        _ttl: &str,
    ) -> Result<(), DomainError> {
        Ok(())
    }

    /// Applies provider-specific wire headers required by prompt caching (for example,
    /// global Vertex AI session affinity headers).
    fn decorate_prompt_cache_wire_headers(
        &self,
        _source: ChatCompletionSource,
        _cache_scope_key: &str,
        _config: &mut ChatCompletionApiConfig,
    ) {
    }

    /// Applies stateless provider-specific prompt-cache payload controls that do not rely
    /// on persisted prompt digest breakpoints. Returns `true` when the payload was modified.
    fn apply_stateless_prompt_cache(
        &self,
        _source: ChatCompletionSource,
        _ttl: &str,
        _upstream_payload: &mut Value,
    ) -> bool {
        false
    }
}

#[derive(Debug, Clone, Default)]
pub struct ChatCompletionNormalizationReport {
    pub synthetic_tool_call_ids: Vec<String>,
}

impl ChatCompletionNormalizationReport {
    pub fn synthetic_tool_call_ids(&self) -> &[String] {
        &self.synthetic_tool_call_ids
    }

    pub fn record_synthetic_tool_call_id(&mut self, id: impl Into<String>) {
        self.synthetic_tool_call_ids.push(id.into());
    }
}

#[derive(Debug, Clone)]
pub struct ChatCompletionRepositoryGenerateResponse {
    pub body: Value,
    pub normalization_report: ChatCompletionNormalizationReport,
}

impl ChatCompletionRepositoryGenerateResponse {
    pub fn new(body: Value, normalization_report: ChatCompletionNormalizationReport) -> Self {
        Self {
            body,
            normalization_report,
        }
    }

    pub fn from_body(body: Value) -> Self {
        Self::new(body, ChatCompletionNormalizationReport::default())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ChatCompletionStreamDelta {
    Text {
        text: String,
    },
    ToolCall {
        tool_call_index: usize,
        name: String,
        /// May be empty when the provider first announces the tool name.
        arguments_fragment: String,
    },
    /// Provider-exposed reasoning text only; never signatures or encrypted state.
    Reasoning {
        text: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenerationCall {
    Generate,
    GenerateStream,
    GenerateWithDeltas,
}

impl GenerationCall {
    pub fn is_stream(self) -> bool {
        self != Self::Generate
    }
}

#[derive(Debug)]
pub struct WireRequest<'a> {
    pub http: RequestDescriptionDto,
    pub body: Cow<'a, Value>,
}

#[async_trait]
pub trait ChatCompletionRepository: Send + Sync {
    async fn list_models(
        &self,
        source: ChatCompletionSource,
        config: &ChatCompletionApiConfig,
    ) -> Result<Value, DomainError>;

    async fn generate(
        &self,
        source: ChatCompletionSource,
        config: &ChatCompletionApiConfig,
        endpoint_path: &str,
        payload: &Value,
    ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError>;

    async fn generate_stream(
        &self,
        source: ChatCompletionSource,
        config: &ChatCompletionApiConfig,
        endpoint_path: &str,
        payload: &Value,
        sender: GenerationStreamSender,
        cancel: GenerationCancelReceiver,
    ) -> Result<(), DomainError>;

    async fn generate_with_deltas(
        &self,
        source: ChatCompletionSource,
        config: &ChatCompletionApiConfig,
        endpoint_path: &str,
        payload: &Value,
        on_delta: &mut (dyn FnMut(ChatCompletionStreamDelta) + Send),
    ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError>;

    async fn close_provider_session(&self, session_id: &str);

    /// Builds the same request as `call` without I/O or credential exchange; does not guarantee a send.
    /// Borrows unchanged bodies without serializing them.
    fn describe_request<'a>(
        &self,
        source: ChatCompletionSource,
        config: &ChatCompletionApiConfig,
        endpoint_path: &str,
        payload: &'a Value,
        call: GenerationCall,
    ) -> Result<WireRequest<'a>, DomainError>;
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        ChatCompletionSource, ChatCompletionWireFormat, CustomApiFormat, OpenCodeApiFormat,
    };

    #[test]
    fn custom_api_format_rejects_invalid_value() {
        let error = CustomApiFormat::parse("invalid").expect_err("format should fail");
        assert!(
            error
                .to_string()
                .contains("Unsupported custom_api_format: invalid")
        );
    }

    #[test]
    fn opencode_format_validates_endpoint_and_format() {
        assert_eq!(
            OpenCodeApiFormat::resolve_format("zen", "claude_messages").unwrap(),
            OpenCodeApiFormat::ClaudeMessages
        );
        assert!(OpenCodeApiFormat::resolve_format("unknown", "gemini").is_err());
        assert!(OpenCodeApiFormat::resolve_format("go", "invalid").is_err());
    }

    #[test]
    fn wire_format_classifies_gpt6_bedrock_and_vertex_claude() {
        let gpt6 = json!({ "model": "gpt-6-astra" })
            .as_object()
            .cloned()
            .unwrap();
        assert_eq!(
            ChatCompletionWireFormat::from_payload(ChatCompletionSource::OpenAi, &gpt6).unwrap(),
            ChatCompletionWireFormat::OpenAiResponses
        );

        let vertex_claude = json!({ "model": "claude-sonnet-4-5@20250929" })
            .as_object()
            .cloned()
            .unwrap();
        assert_eq!(
            ChatCompletionWireFormat::from_payload(ChatCompletionSource::VertexAi, &vertex_claude)
                .unwrap(),
            ChatCompletionWireFormat::ClaudeMessages
        );
    }
}
