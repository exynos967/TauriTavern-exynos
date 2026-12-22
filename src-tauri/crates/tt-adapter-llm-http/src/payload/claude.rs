use serde_json::{Map, Value};

use tt_domain::errors::DomainError;

use super::canonical_input::CanonicalPromptInput;
#[cfg(test)]
use super::canonical_input::{LegacyDecodeMode, decode_legacy_openai_messages};

mod builder;
mod contract;
mod messages;
mod params;
mod tools;

pub(super) fn build_canonical(
    payload: Map<String, Value>,
    messages: CanonicalPromptInput<'_>,
) -> Result<(String, Value), DomainError> {
    let request = Value::Object(builder::build_claude_payload_canonical(&payload, messages)?);

    Ok(("/messages".to_string(), request))
}

pub(super) fn build_passthrough_canonical(
    payload: Map<String, Value>,
    messages: CanonicalPromptInput<'_>,
) -> Result<(String, Value), DomainError> {
    let request = Value::Object(builder::build_claude_payload_passthrough_canonical(
        &payload, messages,
    )?);

    Ok(("/messages".to_string(), request))
}

#[cfg(test)]
pub(super) fn build(payload: Map<String, Value>) -> Result<(String, Value), DomainError> {
    let input = decode_legacy_openai_messages(payload.get("messages"), LegacyDecodeMode::Tolerant)?;
    build_canonical(payload, input.as_ref())
}

#[cfg(test)]
mod tests;
