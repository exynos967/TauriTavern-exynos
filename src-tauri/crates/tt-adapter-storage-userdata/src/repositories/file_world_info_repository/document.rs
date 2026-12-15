use std::collections::HashMap;

use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::value::RawValue;
use tt_contracts::world_info::WorldInfoListItem;
use tt_domain::errors::DomainError;

/// A validated document borrowing its original representation.
pub(super) struct Document<'a> {
    bytes: &'a [u8],
}

impl<'a> Document<'a> {
    pub(super) fn parse(bytes: &'a [u8]) -> Result<Self, DomainError> {
        let text = std::str::from_utf8(bytes).map_err(|error| {
            DomainError::InvalidData(format!("Invalid world info UTF-8: {error}"))
        })?;
        let fields: HashMap<String, IgnoredAny> = serde_json::from_str(text).map_err(json_error)?;
        if !fields.contains_key("entries") {
            return Err(invalid_document());
        }
        Ok(Self { bytes })
    }

    pub(super) fn bytes(&self) -> &'a [u8] {
        self.bytes
    }
}

pub(crate) fn replacement_world_info_document(bytes: &[u8]) -> Result<(String, &[u8]), DomainError> {
    let (name, doc) = replacement(bytes)?;
    Ok((name, doc.bytes()))
}

pub(super) fn replacement(bytes: &[u8]) -> Result<(String, Document<'_>), DomainError> {
    // JSON object semantics: the last occurrence of each field wins, even if an
    // earlier name or data value had the wrong type. Opaque values stay borrowed.
    let fields: HashMap<String, &RawValue> = serde_json::from_slice(bytes).map_err(json_error)?;
    let name = fields
        .get("name")
        .and_then(|value| serde_json::from_str::<String>(value.get()).ok())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| DomainError::InvalidData("World file must have a name".into()))?;
    let data = fields.get("data").ok_or_else(invalid_document)?;
    Ok((name, Document::parse(data.get().as_bytes())?))
}

pub(super) fn list_item(file_id: &str, bytes: &[u8]) -> WorldInfoListItem {
    // Capturing only these fields leaves the others, entries included, undecoded.
    #[derive(Default, Deserialize)]
    struct Fields<'a> {
        #[serde(borrow)]
        name: Option<&'a RawValue>,
        #[serde(borrow)]
        extensions: Option<&'a RawValue>,
    }
    let fields: Fields = serde_json::from_slice(bytes).unwrap_or_default();
    let name = fields
        .name
        .and_then(|value| serde_json::from_str::<String>(value.get()).ok())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| file_id.to_owned());
    let extensions = fields
        .extensions
        .filter(|value| value.get().starts_with(['{', '[']))
        .map_or_else(
            || RawValue::from_string("{}".to_owned()).expect("`{}` is JSON"),
            RawValue::to_owned,
        );
    WorldInfoListItem {
        file_id: file_id.to_owned(),
        name,
        extensions,
    }
}

fn invalid_document() -> DomainError {
    DomainError::InvalidData("World info must be an object containing entries".into())
}

fn json_error(error: serde_json::Error) -> DomainError {
    DomainError::InvalidData(format!("Invalid world info JSON: {error}"))
}

#[derive(Clone, Debug)]
pub struct ParsedWorldInfoEntry {
    pub uid: String,
    pub comment: String,
    pub keys_text: String,
    pub secondary_keys_text: String,
    pub content: String,
    pub entry_raw_json: String,
    pub entry_order: i64,
}

#[derive(Clone, Debug)]
pub struct ParsedWorldInfoForSqlite {
    pub display_name: String,
    pub extensions_raw: String,
    pub raw_json: String,
    pub entries: Vec<ParsedWorldInfoEntry>,
}

/// Validates and indexes a world info JSON document while preserving the exact
/// original UTF-8 bytes in `raw_json` (key order, unknown fields, big integers,
/// and lone-surrogate escapes remain untouched).
pub fn parse_world_info_for_sqlite(
    file_id: &str,
    bytes: &[u8],
) -> Result<ParsedWorldInfoForSqlite, DomainError> {
    let doc = Document::parse(bytes)?;
    let raw_json = std::str::from_utf8(doc.bytes())
        .map_err(|e| DomainError::InvalidData(format!("Invalid world info UTF-8: {e}")))?
        .to_owned();
    let item = list_item(file_id, doc.bytes());

    let mut entries = Vec::new();
    let parsed_root = serde_json::from_slice::<serde_json::Value>(doc.bytes()).or_else(|_| {
        let normalized =
            crate::repositories::character_card_codec::normalize_json_surrogate_escapes(&raw_json);
        serde_json::from_str::<serde_json::Value>(&normalized)
    });
    if let Ok(root) = parsed_root
        && let Some(entries_val) = root.get("entries")
    {
        match entries_val {
            serde_json::Value::Object(map) => {
                for (idx, (key, entry_val)) in map.iter().enumerate() {
                    entries.push(extract_entry(key, idx as i64, entry_val));
                }
            }
            serde_json::Value::Array(arr) => {
                for (idx, entry_val) in arr.iter().enumerate() {
                    let uid = entry_val
                        .get("uid")
                        .map(value_to_uid_string)
                        .unwrap_or_else(|| idx.to_string());
                    entries.push(extract_entry(&uid, idx as i64, entry_val));
                }
            }
            _ => {}
        }
    }

    Ok(ParsedWorldInfoForSqlite {
        display_name: item.name,
        extensions_raw: item.extensions.get().to_owned(),
        raw_json,
        entries,
    })
}

fn value_to_uid_string(val: &serde_json::Value) -> String {
    match val {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn join_string_array(val: Option<&serde_json::Value>) -> String {
    match val {
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        Some(serde_json::Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

pub(crate) fn extract_world_info_entry(
    fallback_uid: &str,
    default_order: i64,
    entry_val: &serde_json::Value,
) -> ParsedWorldInfoEntry {
    extract_entry(fallback_uid, default_order, entry_val)
}

fn extract_entry(
    fallback_uid: &str,
    default_order: i64,
    entry_val: &serde_json::Value,
) -> ParsedWorldInfoEntry {
    let uid = entry_val
        .get("uid")
        .map(value_to_uid_string)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_uid.to_owned());
    let comment = entry_val
        .get("comment")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    let keys_text = join_string_array(entry_val.get("key"));
    let secondary_keys_text = join_string_array(entry_val.get("keysecondary"));
    let content = entry_val
        .get("content")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    let entry_order = entry_val
        .get("order")
        .and_then(|v| v.as_i64())
        .unwrap_or(default_order);
    let entry_raw_json = serde_json::to_string(entry_val).unwrap_or_else(|_| "{}".to_owned());

    ParsedWorldInfoEntry {
        uid,
        comment,
        keys_text,
        secondary_keys_text,
        content,
        entry_raw_json,
        entry_order,
    }
}
