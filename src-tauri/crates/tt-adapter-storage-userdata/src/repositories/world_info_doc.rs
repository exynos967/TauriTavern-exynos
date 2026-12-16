use std::collections::HashMap;
use std::fmt;

use serde::de::{self, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use tt_domain::errors::DomainError;

/// A validated world info document borrowing its original UTF-8 representation.
struct Document<'a> {
    bytes: &'a [u8],
}

impl<'a> Document<'a> {
    fn parse(bytes: &'a [u8]) -> Result<Self, DomainError> {
        let text = std::str::from_utf8(bytes).map_err(|error| {
            DomainError::InvalidData(format!("Invalid world info UTF-8: {error}"))
        })?;
        let fields: HashMap<String, IgnoredAny> = serde_json::from_str(text).map_err(json_error)?;
        if !fields.contains_key("entries") {
            return Err(invalid_document());
        }
        Ok(Self { bytes })
    }

    fn bytes(&self) -> &'a [u8] {
        self.bytes
    }
}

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
    let doc = Document::parse(data.get().as_bytes())?;
    Ok((name, doc.bytes()))
}

fn invalid_document() -> DomainError {
    DomainError::InvalidData("World info must be an object containing entries".into())
}

fn json_error(error: serde_json::Error) -> DomainError {
    DomainError::InvalidData(format!("Invalid world info JSON: {error}"))
}

#[derive(Clone, Debug)]
pub struct ParsedWorldInfoForSqlite {
    pub display_name: String,
    pub extensions_raw: String,
    pub raw_json: String,
    pub entry_count: usize,
}

struct EntryCounter(usize);

impl<'de> Deserialize<'de> for EntryCounter {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CountVisitor;
        impl<'de> Visitor<'de> for CountVisitor {
            type Value = usize;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a world info entries object or array")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<usize, A::Error> {
                let mut count = 0usize;
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {
                    count += 1;
                }
                Ok(count)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<usize, A::Error> {
                let mut count = 0usize;
                while seq.next_element::<IgnoredAny>()?.is_some() {
                    count += 1;
                }
                Ok(count)
            }

            fn visit_unit<E: de::Error>(self) -> Result<usize, E> {
                Ok(0)
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<usize, E> {
                Ok(0)
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<usize, E> {
                Ok(0)
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<usize, E> {
                Ok(0)
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<usize, E> {
                Ok(0)
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<usize, E> {
                Ok(0)
            }
        }
        deserializer.deserialize_any(CountVisitor).map(Self)
    }
}

/// Validates a world info JSON document in a single streaming pass while preserving the
/// exact original UTF-8 bytes in `raw_json` (key order, unknown fields, big integers,
/// and lone-surrogate escapes remain untouched).
pub fn parse_world_info_for_sqlite(
    file_id: &str,
    bytes: &[u8],
) -> Result<ParsedWorldInfoForSqlite, DomainError> {
    let raw_text = std::str::from_utf8(bytes)
        .map_err(|error| DomainError::InvalidData(format!("Invalid world info UTF-8: {error}")))?;
    let mut name_raw: Option<&RawValue> = None;
    let mut extensions_raw: Option<&RawValue> = None;
    let mut entry_count: Option<usize> = None;

    struct RootVisitor<'a, 'de> {
        name_raw: &'a mut Option<&'de RawValue>,
        extensions_raw: &'a mut Option<&'de RawValue>,
        entry_count: &'a mut Option<usize>,
    }

    impl<'de> Visitor<'de> for RootVisitor<'_, 'de> {
        type Value = ();

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a world info JSON object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                match key.as_ref() {
                    "name" => *self.name_raw = Some(map.next_value::<&'de RawValue>()?),
                    "extensions" => *self.extensions_raw = Some(map.next_value::<&'de RawValue>()?),
                    "entries" => *self.entry_count = Some(map.next_value::<EntryCounter>()?.0),
                    _ => {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
            }
            Ok(())
        }
    }

    let mut deserializer = serde_json::Deserializer::from_str(raw_text);
    deserializer
        .deserialize_map(RootVisitor {
            name_raw: &mut name_raw,
            extensions_raw: &mut extensions_raw,
            entry_count: &mut entry_count,
        })
        .map_err(json_error)?;
    deserializer.end().map_err(json_error)?;

    let Some(entry_count) = entry_count else {
        return Err(invalid_document());
    };

    let display_name = name_raw
        .and_then(|value| serde_json::from_str::<String>(value.get()).ok())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| file_id.to_owned());
    let extensions = extensions_raw
        .filter(|value| value.get().starts_with(['{', '[']))
        .map_or_else(|| "{}".to_owned(), |value| value.get().to_owned());

    Ok(ParsedWorldInfoForSqlite {
        display_name,
        extensions_raw: extensions,
        raw_json: raw_text.to_owned(),
        entry_count,
    })
}
