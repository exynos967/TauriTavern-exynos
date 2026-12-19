use std::collections::HashMap;

use serde::de::IgnoredAny;
use serde_json::value::RawValue;
use tt_domain::errors::DomainError;

/// Extracts `(name, raw_data_bytes)` from a chunked world-info replacement commit payload
/// (`{ "name": "...", "data": { "entries": ... } }`).
pub(crate) fn replacement_world_info_document(
    bytes: &[u8],
) -> Result<(String, &[u8]), DomainError> {
    // JSON object semantics: the last occurrence of each field wins, even if an
    // earlier name or data value had the wrong type. Opaque values stay borrowed.
    let fields: HashMap<String, &RawValue> = serde_json::from_slice(bytes).map_err(json_error)?;
    let name = fields
        .get("name")
        .and_then(|value| serde_json::from_str::<String>(value.get()).ok())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| DomainError::InvalidData("World file must have a name".into()))?;
    let data = fields.get("data").ok_or_else(invalid_document)?;
    let data_bytes = data.get().as_bytes();
    let text = std::str::from_utf8(data_bytes)
        .map_err(|error| DomainError::InvalidData(format!("Invalid world info UTF-8: {error}")))?;
    let doc_fields: HashMap<String, IgnoredAny> = serde_json::from_str(text).map_err(json_error)?;
    if !doc_fields.contains_key("entries") {
        return Err(invalid_document());
    }
    Ok((name, data_bytes))
}

fn invalid_document() -> DomainError {
    DomainError::InvalidData("World info must be an object containing entries".into())
}

fn json_error(error: serde_json::Error) -> DomainError {
    DomainError::InvalidData(format!("Invalid world info JSON: {error}"))
}
