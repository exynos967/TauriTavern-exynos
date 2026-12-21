use serde_json::{Map, Value};

use crate::errors::ApplicationError;
pub(crate) use tt_ports::repositories::chat_completion_repository::ChatCompletionWireFormat as ChatCompletionProviderFormat;
use tt_ports::repositories::chat_completion_repository::{
    ChatCompletionNormalizationReport, ChatCompletionSource,
};

#[derive(Debug, Clone)]
pub(crate) struct NormalizedChatCompletionResponse {
    raw: Value,
    assistant_message: Map<String, Value>,
}

impl NormalizedChatCompletionResponse {
    pub(crate) fn from_value(raw: Value) -> Result<Self, ApplicationError> {
        let assistant_message = raw
            .pointer("/choices/0/message")
            .or_else(|| raw.pointer("/message"))
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| {
                ApplicationError::ValidationError(
                    "chat_completion.invalid_response: response is missing assistant message"
                        .to_string(),
                )
            })?;

        Ok(Self {
            raw,
            assistant_message,
        })
    }

    pub(crate) fn raw(&self) -> &Value {
        &self.raw
    }

    pub(crate) fn assistant_message(&self) -> &Map<String, Value> {
        &self.assistant_message
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ChatCompletionExchange {
    pub source: ChatCompletionSource,
    pub provider_format: ChatCompletionProviderFormat,
    pub normalized_response: NormalizedChatCompletionResponse,
    pub normalization_report: ChatCompletionNormalizationReport,
}
