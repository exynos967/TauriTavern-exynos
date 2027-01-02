use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tt_contracts::llm_ir::CanonicalMessage;
use tt_contracts::observability::RequestDescriptionDto;
use tt_ports::repositories::chat_completion_repository::ChatCompletionSource;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ChatCompletionStatusRequestDto {
    #[serde(default)]
    pub chat_completion_source: String,
    #[serde(default)]
    pub custom_api_format: String,
    #[serde(default)]
    pub opencode_endpoint: String,
    #[serde(default)]
    pub opencode_api_format: String,
    #[serde(default)]
    pub reverse_proxy: String,
    #[serde(default)]
    pub proxy_password: String,
    #[serde(default)]
    pub custom_url: String,
    #[serde(default)]
    pub custom_include_headers: Value,
    #[serde(default)]
    pub siliconflow_endpoint: String,
    #[serde(default)]
    pub minimax_endpoint: String,
    #[serde(default)]
    pub moonshot_endpoint: String,
    #[serde(default)]
    pub pollinations_endpoint: String,
    #[serde(default)]
    pub workers_ai_account_id: String,
    #[serde(default)]
    pub aws_bedrock_region: String,
    #[serde(default)]
    pub secret_id: Option<String>,
    #[serde(default)]
    pub bypass_status_check: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ChatCompletionGenerateRequestDto {
    /// Host-only credential scope, never accepted from the WebView or sent upstream.
    #[serde(skip)]
    pub(crate) custom_secret_slot: Option<String>,
    #[serde(flatten)]
    pub payload: Map<String, Value>,
    #[serde(skip)]
    pub canonical_messages: Option<Vec<CanonicalMessage>>,
}

impl ChatCompletionGenerateRequestDto {
    pub fn from_payload(payload: Map<String, Value>) -> Self {
        Self {
            payload,
            custom_secret_slot: None,
            canonical_messages: None,
        }
    }

    pub fn with_canonical_messages(mut self, canonical_messages: Vec<CanonicalMessage>) -> Self {
        self.canonical_messages = Some(canonical_messages);
        self
    }

    pub fn get_string(&self, key: &str) -> Option<&str> {
        self.payload.get(key).and_then(Value::as_str)
    }
}

#[derive(Debug)]
pub struct ChatCompletionWireRequestDto {
    pub source: ChatCompletionSource,
    pub base_url: String,
    pub endpoint_path: String,
    /// Retains the model even when the wire body moves it into the URL.
    pub payload: Value,
    pub body: Value,
    pub http: RequestDescriptionDto,
}
