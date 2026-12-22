//! Strongly-typed prompt input wrapper passed into all non-OpenAI provider payload builders.
//!
//! When `ProviderWirePayloadBuilder::encode_request` receives `canonical_messages: Some(...)`,
//! those [`CanonicalMessage`] structs flow straight into every non-OpenAI builder with zero
//! JSON re-encoding. Legacy callers (and unit tests that only supply `payload["messages"]`)
//! decode once at the builder boundary into the exact same [`CanonicalPromptInput`] type.

use serde_json::{Map, Value};

use tt_contracts::llm_ir::{CanonicalMessage, CanonicalRole, non_empty_str};
use tt_domain::errors::DomainError;
use tt_ports::repositories::chat_completion_repository::NATIVE_OPENAI_RESPONSES;

/// Owned strongly-typed prompt input backing a [`CanonicalPromptInput`] borrow.
#[derive(Debug, Clone)]
pub(super) enum OwnedCanonicalPromptInput {
    Messages(Vec<CanonicalMessage>),
    PromptString(String),
    Empty,
}

/// Borrowed strongly-typed prompt input consumed by non-OpenAI wire payload builders.
#[derive(Debug, Clone, Copy)]
pub(super) enum CanonicalPromptInput<'a> {
    Messages(&'a [CanonicalMessage]),
    PromptString(&'a str),
    Empty,
}

impl OwnedCanonicalPromptInput {
    pub(super) fn as_ref(&self) -> CanonicalPromptInput<'_> {
        match self {
            Self::Messages(messages) => CanonicalPromptInput::Messages(messages),
            Self::PromptString(prompt) => CanonicalPromptInput::PromptString(prompt),
            Self::Empty => CanonicalPromptInput::Empty,
        }
    }
}

/// Validation strictness when decoding legacy JSON `payload["messages"]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LegacyDecodeMode {
    Tolerant,
    StrictOpenAiResponses,
    StrictGeminiInteractions,
}

/// Prefer strongly-typed `canonical_messages` when present; otherwise decode legacy
/// `payload["messages"]` once at the dispatch boundary.
pub(super) fn resolve_canonical_input(
    payload: &Map<String, Value>,
    canonical_messages: Option<Vec<CanonicalMessage>>,
    mode: LegacyDecodeMode,
) -> Result<OwnedCanonicalPromptInput, DomainError> {
    if let Some(messages) = canonical_messages {
        return Ok(OwnedCanonicalPromptInput::Messages(messages));
    }

    decode_legacy_openai_messages(payload.get("messages"), mode)
}

/// Decode a legacy OpenAI-shape `messages` JSON value into [`OwnedCanonicalPromptInput`].
pub(super) fn decode_legacy_openai_messages(
    messages: Option<&Value>,
    mode: LegacyDecodeMode,
) -> Result<OwnedCanonicalPromptInput, DomainError> {
    let Some(messages) = messages else {
        return Ok(OwnedCanonicalPromptInput::Empty);
    };

    if let Some(prompt) = messages.as_str() {
        return Ok(OwnedCanonicalPromptInput::PromptString(prompt.to_string()));
    }

    let Some(entries) = messages.as_array() else {
        return match mode {
            LegacyDecodeMode::Tolerant => Ok(OwnedCanonicalPromptInput::Empty),
            LegacyDecodeMode::StrictOpenAiResponses => Err(DomainError::InvalidData(
                "OpenAI Responses messages must be a string or an array".to_string(),
            )),
            LegacyDecodeMode::StrictGeminiInteractions => Err(DomainError::InvalidData(
                "Gemini Interactions messages must be a string or an array".to_string(),
            )),
        };
    };

    let mut decoded = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        match mode {
            LegacyDecodeMode::Tolerant => {
                if !entry.is_object() {
                    continue;
                }
            }
            LegacyDecodeMode::StrictOpenAiResponses => {
                validate_openai_responses_entry(entry)?;
            }
            LegacyDecodeMode::StrictGeminiInteractions => {
                validate_gemini_interactions_entry(index, entry)?;
            }
        }

        decoded.push(
            CanonicalMessage::from_openai_value(entry.clone()).map_err(DomainError::InvalidData)?,
        );
    }

    Ok(OwnedCanonicalPromptInput::Messages(decoded))
}

fn validate_openai_responses_entry(entry: &Value) -> Result<(), DomainError> {
    let message = entry.as_object().ok_or_else(|| {
        DomainError::InvalidData("OpenAI Responses message entry must be an object".to_string())
    })?;

    let role = non_empty_str(message.get("role"))
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| {
            DomainError::InvalidData("OpenAI Responses message entry is missing role".to_string())
        })?;

    if CanonicalRole::parse_str(&role).is_none() {
        return Err(DomainError::InvalidData(format!(
            "OpenAI Responses message role is unsupported: {role}"
        )));
    }

    if role == "assistant"
        && message
            .get("native")
            .and_then(|native| native.get(NATIVE_OPENAI_RESPONSES))
            .is_none()
        && let Some(raw_calls) = message.get("tool_calls")
    {
        let calls = raw_calls.as_array().ok_or_else(|| {
            DomainError::InvalidData(
                "Assistant tool_calls must be an array for OpenAI Responses".to_string(),
            )
        })?;
        for call in calls {
            let object = call.as_object().ok_or_else(|| {
                DomainError::InvalidData("Assistant tool_call entry must be an object".to_string())
            })?;
            let function = object
                .get("function")
                .and_then(Value::as_object)
                .ok_or_else(|| {
                    DomainError::InvalidData(
                        "Assistant tool_call entry is missing function".to_string(),
                    )
                })?;
            if non_empty_str(object.get("id")).is_none() {
                return Err(DomainError::InvalidData(
                    "Assistant tool_call entry is missing id".to_string(),
                ));
            }
            if non_empty_str(function.get("name")).is_none() {
                return Err(DomainError::InvalidData(
                    "Assistant tool_call function is missing name".to_string(),
                ));
            }
        }
    }

    Ok(())
}

fn validate_gemini_interactions_entry(index: usize, entry: &Value) -> Result<(), DomainError> {
    let message = entry.as_object().ok_or_else(|| {
        DomainError::InvalidData(format!(
            "Gemini Interactions message {index} must be an object"
        ))
    })?;

    let role = non_empty_str(message.get("role"))
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| {
            DomainError::InvalidData(format!(
                "Gemini Interactions message {index} is missing role"
            ))
        })?;

    if CanonicalRole::parse_str(&role).is_none() {
        return Err(DomainError::InvalidData(format!(
            "Gemini Interactions message role is unsupported: {role}"
        )));
    }

    Ok(())
}
