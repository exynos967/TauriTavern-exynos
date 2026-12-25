use std::borrow::Cow;
use std::fmt;
use std::path::Path;
use std::time::UNIX_EPOCH;

use chrono::{SecondsFormat, Utc};
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::value::RawValue;
use serde_json::{Map, Number, Value, json};

use tt_contracts::client_asset_paths::validate_path_segment;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::character::{Character, PROJECTED_EXTENSIONS};
use tt_domain::models::chat::{
    humanized_date as humanized_chat_date,
    normalize_chat_file_stem as normalize_domain_chat_file_stem, truncate_chat_file_stem_prefix,
};
use tt_domain::models::filename::sanitize_filename;

/// 1x1 transparent RGBA PNG used when the configured default avatar file is missing.
pub(crate) const PLACEHOLDER_AVATAR_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0b, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0x60, 0x00, 0x02, 0x00,
    0x00, 0x05, 0x00, 0x01, 0xe9, 0xfa, 0xdc, 0xd8, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44,
    0xae, 0x42, 0x60, 0x82,
];

pub(crate) struct ImportedCharacterCard {
    pub(crate) character: Character,
    pub(crate) card: JsonDocument,
}

#[derive(Clone, Copy)]
pub(crate) enum CharacterImportMode<'a> {
    New {
        preserve_file_name: Option<&'a str>,
    },
    Replace {
        file_stem: &'a str,
        primary_lorebook: &'a str,
    },
}

pub(crate) fn file_ctime_millis(metadata: &std::fs::Metadata) -> Option<i64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(metadata.ctime() * 1000 + metadata.ctime_nsec() / 1_000_000)
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const WINDOWS_TICKS_TO_UNIX_EPOCH: u64 = 116444736000000000;
        let unix_ticks = metadata
            .creation_time()
            .checked_sub(WINDOWS_TICKS_TO_UNIX_EPOCH)?;
        Some((unix_ticks / 10_000) as i64)
    }

    #[cfg(not(any(unix, windows)))]
    {
        metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis() as i64)
    }
}

pub(crate) fn file_modified_millis(metadata: &std::fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

pub(crate) fn calculate_data_size(data: &Value) -> u64 {
    fn js_string_len(value: &Value) -> u64 {
        match value {
            Value::Null => 4,
            Value::Bool(value) => {
                if *value {
                    4
                } else {
                    5
                }
            }
            Value::Number(value) => {
                if let Some(n) = value.as_u64() {
                    if n == 0 { 1 } else { u64::from(n.ilog10()) + 1 }
                } else if let Some(n) = value.as_i64() {
                    1 + u64::from(n.unsigned_abs().ilog10()) + 1
                } else {
                    value.to_string().len() as u64
                }
            }
            Value::String(value) => {
                if value.is_ascii() {
                    value.len() as u64
                } else {
                    value.encode_utf16().count() as u64
                }
            }
            Value::Array(values) => {
                values
                    .iter()
                    .map(|value| {
                        if value.is_null() {
                            0
                        } else {
                            js_string_len(value)
                        }
                    })
                    .sum::<u64>()
                    + values.len().saturating_sub(1) as u64
            }
            Value::Object(_) => "[object Object]".len() as u64,
        }
    }

    data.as_object()
        .into_iter()
        .flat_map(|data| data.values())
        .map(js_string_len)
        .sum()
}

pub(crate) fn calculate_character_data_size(card_value: &Value, character: &Character) -> u64 {
    if let Some(data) = card_value.get("data") {
        return calculate_data_size(data);
    }

    let data = serde_json::to_value(&character.to_v2().data)
        .expect("CharacterData serialization should not fail");
    calculate_data_size(&data)
}

pub(crate) fn normalize_character_file_stem(name: &str) -> Result<String, DomainError> {
    let normalized = sanitize_filename(name)
        .trim()
        .trim_end_matches(['.', ' '])
        .to_string();

    if normalized.is_empty() {
        return Err(DomainError::InvalidData(
            "Character name is invalid".to_string(),
        ));
    }

    Ok(normalized)
}

pub(crate) fn decode_character(json_data: &str) -> Result<Character, DomainError> {
    let (raw_value, raw_character_book) = parse_card_keeping_raw_book(json_data)?;
    let mut character = Character::from_card_value(&raw_value).ok_or_else(|| {
        DomainError::InvalidData("Character payload must be a JSON object".to_string())
    })?;
    if let Some(book) = raw_character_book {
        character.data.character_book = Some(book);
    }
    sync_canonical_data_fields(&mut character, &raw_value);
    normalize_imported_character(&mut character)?;
    character.data_size = calculate_character_data_size(&raw_value, &character);

    Ok(character)
}

fn parse_card_keeping_raw_book(
    json_data: &str,
) -> Result<(Value, Option<Box<RawValue>>), DomainError> {
    struct ExtensionsFieldSeed;

    impl<'de> DeserializeSeed<'de> for ExtensionsFieldSeed {
        type Value = Value;

        fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: Deserializer<'de>,
        {
            deserializer.deserialize_any(ExtensionsFieldVisitor)
        }
    }

    struct ExtensionsFieldVisitor;

    impl<'de> Visitor<'de> for ExtensionsFieldVisitor {
        type Value = Value;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("any valid JSON value for character data.extensions")
        }

        fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
            Ok(Value::Bool(value))
        }

        fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
            Ok(Value::Number(value.into()))
        }

        fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
            Ok(Value::Number(value.into()))
        }

        fn visit_f64<E>(self, value: f64) -> Result<Value, E>
        where
            E: de::Error,
        {
            Number::from_f64(value)
                .map(Value::Number)
                .ok_or_else(|| de::Error::custom("invalid JSON float"))
        }

        fn visit_str<E>(self, value: &str) -> Result<Value, E> {
            Ok(Value::String(value.to_owned()))
        }

        fn visit_string<E>(self, value: String) -> Result<Value, E> {
            Ok(Value::String(value))
        }

        fn visit_unit<E>(self) -> Result<Value, E> {
            Ok(Value::Null)
        }

        fn visit_none<E>(self) -> Result<Value, E> {
            Ok(Value::Null)
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut vec = Vec::with_capacity(seq.size_hint().unwrap_or(0));
            while let Some(elem) = seq.next_element::<Value>()? {
                vec.push(elem);
            }
            Ok(Value::Array(vec))
        }

        fn visit_map<A>(self, mut map: A) -> Result<Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut ext_map = Map::new();
            while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                if PROJECTED_EXTENSIONS.contains(&key.as_ref()) {
                    let value = map.next_value::<Value>()?;
                    ext_map.insert(key.into_owned(), value);
                } else {
                    // Skip unprojected third-party extension blobs zero-copy; `&'de RawValue`
                    // scans tokens without unescaping strings so lone UTF-16 surrogates inside
                    // unprojected extensions pass through cleanly with zero allocation.
                    let _raw: &'de RawValue = map.next_value()?;
                }
            }
            Ok(Value::Object(ext_map))
        }
    }

    struct CardDataFieldSeed<'a> {
        raw_book: &'a mut Option<Box<RawValue>>,
    }

    impl<'de> DeserializeSeed<'de> for CardDataFieldSeed<'_> {
        type Value = Value;

        fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: Deserializer<'de>,
        {
            deserializer.deserialize_any(CardDataFieldVisitor {
                raw_book: self.raw_book,
            })
        }
    }

    struct CardDataFieldVisitor<'a> {
        raw_book: &'a mut Option<Box<RawValue>>,
    }

    impl<'de> Visitor<'de> for CardDataFieldVisitor<'_> {
        type Value = Value;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("any valid JSON value for character data")
        }

        fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
            *self.raw_book = None;
            Ok(Value::Bool(value))
        }

        fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
            *self.raw_book = None;
            Ok(Value::Number(value.into()))
        }

        fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
            *self.raw_book = None;
            Ok(Value::Number(value.into()))
        }

        fn visit_f64<E>(self, value: f64) -> Result<Value, E>
        where
            E: de::Error,
        {
            *self.raw_book = None;
            Number::from_f64(value)
                .map(Value::Number)
                .ok_or_else(|| de::Error::custom("invalid JSON float"))
        }

        fn visit_str<E>(self, value: &str) -> Result<Value, E> {
            *self.raw_book = None;
            Ok(Value::String(value.to_owned()))
        }

        fn visit_string<E>(self, value: String) -> Result<Value, E> {
            *self.raw_book = None;
            Ok(Value::String(value))
        }

        fn visit_unit<E>(self) -> Result<Value, E> {
            *self.raw_book = None;
            Ok(Value::Null)
        }

        fn visit_none<E>(self) -> Result<Value, E> {
            *self.raw_book = None;
            Ok(Value::Null)
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            *self.raw_book = None;
            let mut vec = Vec::with_capacity(seq.size_hint().unwrap_or(0));
            while let Some(elem) = seq.next_element::<Value>()? {
                vec.push(elem);
            }
            Ok(Value::Array(vec))
        }

        fn visit_map<A>(self, mut map: A) -> Result<Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            *self.raw_book = None;
            let mut data_map = Map::new();
            while let Some(data_key) = map.next_key::<String>()? {
                if data_key == "character_book" {
                    let data_raw: &'de RawValue = map.next_value()?;
                    let text = data_raw.get();
                    if text == "null" {
                        *self.raw_book = None;
                        data_map.insert(data_key, Value::Null);
                    } else if text.starts_with('{') {
                        *self.raw_book = Some(data_raw.to_owned());
                        data_map.insert(data_key, Value::Object(Map::new()));
                    } else {
                        let parsed: Value =
                            serde_json::from_str(text).map_err(de::Error::custom)?;
                        *self.raw_book = Some(data_raw.to_owned());
                        data_map.insert(data_key, parsed);
                    }
                } else if data_key == "extensions" {
                    let parsed = map.next_value_seed(ExtensionsFieldSeed)?;
                    data_map.insert(data_key, parsed);
                } else {
                    let parsed = map.next_value::<Value>()?;
                    data_map.insert(data_key, parsed);
                }
            }
            Ok(Value::Object(data_map))
        }
    }

    struct CardRootSeed<'a> {
        raw_book: &'a mut Option<Box<RawValue>>,
    }

    impl<'de> DeserializeSeed<'de> for CardRootSeed<'_> {
        type Value = Value;

        fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: Deserializer<'de>,
        {
            deserializer.deserialize_map(CardRootVisitor {
                raw_book: self.raw_book,
            })
        }
    }

    struct CardRootVisitor<'a> {
        raw_book: &'a mut Option<Box<RawValue>>,
    }

    impl<'de> Visitor<'de> for CardRootVisitor<'_> {
        type Value = Value;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a JSON object for character card")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut root_map = Map::new();
            while let Some(key) = map.next_key::<String>()? {
                if key == "data" {
                    let value = map.next_value_seed(CardDataFieldSeed {
                        raw_book: self.raw_book,
                    })?;
                    root_map.insert(key, value);
                } else {
                    let value = map.next_value::<Value>()?;
                    root_map.insert(key, value);
                }
            }
            Ok(Value::Object(root_map))
        }
    }

    let mut raw_book: Option<Box<RawValue>> = None;
    let mut deserializer = serde_json::Deserializer::from_str(json_data);
    let root = CardRootSeed {
        raw_book: &mut raw_book,
    }
    .deserialize(&mut deserializer)
    .and_then(|value| {
        deserializer.end()?;
        Ok(value)
    })
    .map_err(|e| DomainError::InvalidData(format!("Failed to parse character data: {}", e)))?;

    Ok((root, raw_book))
}

fn parse_hex_escape(digits: &[u8]) -> Option<u16> {
    if digits.len() != 4 {
        return None;
    }

    let mut value = 0u16;
    for digit in digits {
        let nibble = match digit {
            b'0'..=b'9' => digit - b'0',
            b'a'..=b'f' => digit - b'a' + 10,
            b'A'..=b'F' => digit - b'A' + 10,
            _ => return None,
        };
        value = (value << 4) | nibble as u16;
    }

    Some(value)
}

fn is_unescaped_backslash(bytes: &[u8], index: usize) -> bool {
    let mut preceding = 0usize;
    let mut cursor = index;

    while cursor > 0 {
        cursor -= 1;
        if bytes[cursor] != b'\\' {
            break;
        }
        preceding += 1;
    }

    preceding.is_multiple_of(2)
}

pub(crate) fn normalize_json_surrogate_escapes(json_data: &str) -> Cow<'_, str> {
    let bytes = json_data.as_bytes();
    let mut output: Option<String> = None;
    let mut copy_start = 0usize;
    let mut index = 0usize;

    while index < bytes.len() {
        if index + 6 <= bytes.len()
            && bytes[index] == b'\\'
            && bytes[index + 1] == b'u'
            && is_unescaped_backslash(bytes, index)
            && let Some(code) = parse_hex_escape(&bytes[index + 2..index + 6])
        {
            let is_high_surrogate = (0xD800..=0xDBFF).contains(&code);
            let is_low_surrogate = (0xDC00..=0xDFFF).contains(&code);

            if is_high_surrogate {
                let has_valid_low_pair = if index + 12 <= bytes.len()
                    && bytes[index + 6] == b'\\'
                    && bytes[index + 7] == b'u'
                {
                    match parse_hex_escape(&bytes[index + 8..index + 12]) {
                        Some(next) => (0xDC00..=0xDFFF).contains(&next),
                        None => false,
                    }
                } else {
                    false
                };

                if has_valid_low_pair {
                    index += 12;
                    continue;
                }

                let out = output.get_or_insert_with(|| String::with_capacity(json_data.len()));
                out.push_str(&json_data[copy_start..index]);
                out.push_str("\\uFFFD");
                index += 6;
                copy_start = index;
                continue;
            }

            if is_low_surrogate {
                let out = output.get_or_insert_with(|| String::with_capacity(json_data.len()));
                out.push_str(&json_data[copy_start..index]);
                out.push_str("\\uFFFD");
                index += 6;
                copy_start = index;
                continue;
            }
        }

        index += 1;
    }

    if let Some(mut out) = output {
        out.push_str(&json_data[copy_start..]);
        Cow::Owned(out)
    } else {
        Cow::Borrowed(json_data)
    }
}

fn has_canonical_data_payload(raw_value: &Value) -> bool {
    matches!(
        raw_value.get("spec").and_then(Value::as_str),
        Some("chara_card_v2" | "chara_card_v3")
    ) && raw_value.get("data").is_some_and(Value::is_object)
}

pub(crate) fn sync_canonical_data_fields(character: &mut Character, raw_value: &Value) {
    if !has_canonical_data_payload(raw_value) {
        return;
    }

    if raw_value
        .pointer("/data/name")
        .and_then(Value::as_str)
        .is_some_and(|name| !name.trim().is_empty())
    {
        character.name = character.data.name.clone();
    }
    if raw_value
        .pointer("/data/description")
        .is_some_and(Value::is_string)
    {
        character.description = character.data.description.clone();
    }
    if raw_value
        .pointer("/data/personality")
        .is_some_and(Value::is_string)
    {
        character.personality = character.data.personality.clone();
    }
    if raw_value
        .pointer("/data/scenario")
        .is_some_and(Value::is_string)
    {
        character.scenario = character.data.scenario.clone();
    }
    if raw_value
        .pointer("/data/first_mes")
        .is_some_and(Value::is_string)
    {
        character.first_mes = character.data.first_mes.clone();
    }
    if raw_value
        .pointer("/data/mes_example")
        .is_some_and(Value::is_string)
    {
        character.mes_example = character.data.mes_example.clone();
    }
    if raw_value
        .pointer("/data/tags")
        .is_some_and(|value| value.is_array() || value.is_string())
    {
        character.tags = character.data.tags.clone();
    }

    character.talkativeness = raw_value
        .pointer("/data/extensions/talkativeness")
        .map(|_| character.data.extensions.talkativeness())
        .unwrap_or(0.5);

    character.fav = raw_value
        .pointer("/data/extensions/fav")
        .map(|_| character.data.extensions.fav())
        .unwrap_or(false);

    if raw_value
        .pointer("/data/creator")
        .is_some_and(Value::is_string)
    {
        character.creator = character.data.creator.clone();
    }

    if raw_value
        .pointer("/data/creator_notes")
        .is_some_and(Value::is_string)
    {
        character.creator_notes = character.data.creator_notes.clone();
    }

    if raw_value
        .pointer("/data/character_version")
        .is_some_and(Value::is_string)
    {
        character.character_version = character.data.character_version.clone();
    }
}

pub(crate) fn parse_imported_character_json(
    json_data: &str,
) -> Result<ImportedCharacterCard, DomainError> {
    let normalized_json = normalize_json_surrogate_escapes(json_data);
    let invalid_json = |error: serde_json::Error| {
        DomainError::InvalidData(format!(
            "Failed to parse imported character JSON: {}",
            error
        ))
    };

    let (raw_value, raw_character_book) =
        parse_card_keeping_raw_book(&normalized_json).map_err(|error| match error {
            DomainError::InvalidData(message) => DomainError::InvalidData(message.replace(
                "Failed to parse character data:",
                "Failed to parse imported character JSON:",
            )),
            other => other,
        })?;
    let has_talkativeness = raw_value.get("talkativeness").is_some()
        || raw_value
            .pointer("/data/extensions/talkativeness")
            .is_some();

    let mut character = Character::from_card_value(&raw_value).ok_or_else(|| {
        DomainError::InvalidData("Imported character payload must be a JSON object".to_string())
    })?;
    if let Some(book) = raw_character_book {
        character.data.character_book = Some(book);
    }

    apply_legacy_aliases(&mut character, &raw_value);
    sync_canonical_data_fields(&mut character, &raw_value);
    normalize_imported_character(&mut character)?;
    if !has_talkativeness
        && character.talkativeness == 0.0
        && character.data.extensions.talkativeness() == 0.0
    {
        character.talkativeness = 0.5;
        character.data.extensions.set_talkativeness(0.5);
    }

    Ok(ImportedCharacterCard {
        character,
        card: JsonDocument::parse(normalized_json.as_bytes()).map_err(invalid_json)?,
    })
}

fn apply_legacy_aliases(character: &mut Character, raw_value: &Value) {
    if character.creator_notes.trim().is_empty()
        && let Some(value) = raw_value.get("creatorcomment").and_then(Value::as_str)
    {
        character.creator_notes = value.to_string();
    }
    if character.name.trim().is_empty()
        && let Some(value) = raw_value.get("char_name").and_then(Value::as_str)
    {
        character.name = value.to_string();
    }
    if character.description.trim().is_empty()
        && let Some(value) = raw_value.get("char_persona").and_then(Value::as_str)
    {
        character.description = value.to_string();
    }
    if character.first_mes.trim().is_empty()
        && let Some(value) = raw_value.get("char_greeting").and_then(Value::as_str)
    {
        character.first_mes = value.to_string();
    }
    if character.mes_example.trim().is_empty()
        && let Some(value) = raw_value.get("example_dialogue").and_then(Value::as_str)
    {
        character.mes_example = value.to_string();
    }
    if character.scenario.trim().is_empty()
        && let Some(value) = raw_value.get("world_scenario").and_then(Value::as_str)
    {
        character.scenario = value.to_string();
    }
}

fn sync_string_field(primary: &mut String, secondary: &mut String) {
    if primary.trim().is_empty() && !secondary.trim().is_empty() {
        *primary = secondary.clone();
    } else if secondary.trim().is_empty() && !primary.trim().is_empty() {
        *secondary = primary.clone();
    }
}

pub(crate) fn normalize_imported_character(character: &mut Character) -> Result<(), DomainError> {
    sync_string_field(&mut character.name, &mut character.data.name);
    sync_string_field(&mut character.description, &mut character.data.description);
    sync_string_field(&mut character.personality, &mut character.data.personality);
    sync_string_field(&mut character.scenario, &mut character.data.scenario);
    sync_string_field(&mut character.first_mes, &mut character.data.first_mes);
    sync_string_field(&mut character.mes_example, &mut character.data.mes_example);
    sync_string_field(&mut character.creator, &mut character.data.creator);
    sync_string_field(
        &mut character.creator_notes,
        &mut character.data.creator_notes,
    );
    sync_string_field(
        &mut character.character_version,
        &mut character.data.character_version,
    );
    character.name = character.name.trim().to_string();
    if character.name.is_empty() {
        return Err(DomainError::InvalidData(
            "Character name is missing".to_string(),
        ));
    }
    character.data.name = character.name.clone();

    if character.tags.is_empty() && !character.data.tags.is_empty() {
        character.tags = character.data.tags.clone();
    } else if character.data.tags.is_empty() && !character.tags.is_empty() {
        character.data.tags = character.tags.clone();
    }

    let top_talkativeness = character.talkativeness;
    let data_talkativeness = character.data.extensions.talkativeness();
    if top_talkativeness == 0.0 && data_talkativeness != 0.0 {
        character.talkativeness = data_talkativeness;
    } else if character.data.extensions.get("talkativeness").is_none() {
        character
            .data
            .extensions
            .set_talkativeness(top_talkativeness);
    }

    let fav = character.fav || character.data.extensions.fav();
    character.fav = fav;
    if character.data.extensions.get("fav").is_none() {
        character.data.extensions.set_fav(fav);
    }

    if character.spec.trim().is_empty() {
        character.spec = "chara_card_v2".to_string();
    }
    if character.spec_version.trim().is_empty() {
        character.spec_version = "2.0".to_string();
    }

    character.chat = normalize_chat_file_stem(&character.chat, &character.name);
    Ok(())
}

pub(crate) fn normalize_preserved_file_stem(raw_name: &str) -> Result<String, DomainError> {
    let Some(stem) = raw_name.strip_suffix(".png") else {
        return Err(DomainError::InvalidData(
            "Preserved file name is invalid".to_string(),
        ));
    };
    // Reject leading/trailing whitespace so preserved character stems always match the
    // canonical trimmed `ScriptScopeKind::Character` owner identity (P1-R10-08 / G).
    if stem.is_empty() || stem.trim() != stem || !validate_path_segment(raw_name) {
        return Err(DomainError::InvalidData(
            "Preserved file name is invalid".to_string(),
        ));
    }
    Ok(stem.to_string())
}

pub(crate) fn resolve_import_base_stem(
    character: &Character,
    source_path: &Path,
) -> Result<String, DomainError> {
    let mut base = sanitize_filename(&character.name);
    if base.is_empty() {
        base = source_path
            .file_stem()
            .and_then(|value| value.to_str())
            .map(sanitize_filename)
            .unwrap_or_default();
    }
    if base.is_empty() {
        return Err(DomainError::InvalidData(
            "Unable to determine character file name".to_string(),
        ));
    }
    Ok(base)
}

fn chat_file_stem(name: &str, suffix: &str) -> String {
    let sanitized_name = sanitize_filename(name);
    let suffix = format!(" - {suffix}");
    let prefix = truncate_chat_file_stem_prefix(&sanitized_name, &suffix);
    let stem = format!("{prefix}{suffix}");
    normalize_domain_chat_file_stem(&stem).unwrap_or_else(|| "chat".to_string())
}

pub(crate) fn normalize_chat_file_stem(chat_name: &str, character_name: &str) -> String {
    if !chat_name.trim().is_empty()
        && let Some(normalized) = normalize_domain_chat_file_stem(chat_name)
    {
        return normalized;
    }
    chat_file_stem(character_name, "chat")
}

pub(crate) fn prepare_imported_character_for_storage(character: &mut Character, file_stem: &str) {
    let now = Utc::now();
    character.create_date = now.to_rfc3339_opts(SecondsFormat::Millis, true);
    character.file_name = Some(file_stem.to_string());
    character.avatar = format!("{}.png", file_stem);
    character.chat = chat_file_stem(&character.name, &humanized_chat_date(now));
    character.fav = false;
}

fn apply_spec_card_import_state(
    card: &mut JsonDocument,
    character: &Character,
    primary_lorebook: Option<&str>,
) -> serde_json::Result<()> {
    let name = Value::from(character.name.as_str());
    card.set("name", &name);
    card.set("chat", &Value::from(character.chat.as_str()));
    card.set("create_date", &Value::from(character.create_date.as_str()));
    card.set("fav", &Value::Bool(false));

    let Some(data) = card.object_mut(&["data"])? else {
        return Ok(());
    };
    data.set("name", &name);

    match data.object_mut(&["extensions"])? {
        Some(extensions) => {
            extensions.set("fav", &Value::Bool(false));
            if let Some(primary_lorebook) = primary_lorebook {
                extensions.set("world", &Value::from(primary_lorebook));
            }
        }
        None => {
            if let Some(primary_lorebook) = primary_lorebook {
                data.set(
                    "extensions",
                    &json!({ "fav": false, "world": primary_lorebook }),
                );
            }
        }
    }

    for (field, path) in [
        ("description", &["data", "description"][..]),
        ("personality", &["data", "personality"]),
        ("scenario", &["data", "scenario"]),
        ("first_mes", &["data", "first_mes"]),
        ("mes_example", &["data", "mes_example"]),
        ("tags", &["data", "tags"]),
        ("talkativeness", &["data", "extensions", "talkativeness"]),
    ] {
        if let Some(text) = card.get::<Box<RawValue>>(path)? {
            card.set(field, text);
        }
    }

    Ok(())
}

fn convert_legacy_card(
    card: &mut JsonDocument,
    character: &Character,
    primary_lorebook: Option<&str>,
) -> serde_json::Result<()> {
    let mut projection = JsonDocument::from_serialize(&character.to_v2())?;
    let data = projection.object_entry(&["data"])?;
    data.remove("extensions");
    data.remove("character_book");
    card.merge(projection)?;

    let extensions = card.object_entry(&["data", "extensions"])?;
    extensions.set("talkativeness", &json!(character.talkativeness));
    extensions.set("fav", &Value::Bool(false));
    if let Some(primary_lorebook) = primary_lorebook {
        extensions.set("world", &Value::from(primary_lorebook));
    }

    Ok(())
}

pub(crate) fn prepare_imported_card(
    card: &mut JsonDocument,
    character: &Character,
    mode: CharacterImportMode<'_>,
) -> Result<(), DomainError> {
    let primary_lorebook = match mode {
        CharacterImportMode::Replace {
            primary_lorebook, ..
        } => Some(primary_lorebook),
        CharacterImportMode::New { .. } => None,
    };

    card.remove("json_data");
    card.get::<IgnoredAny>(&["spec"])
        .and_then(|spec| match spec {
            Some(_) => apply_spec_card_import_state(card, character, primary_lorebook),
            None => convert_legacy_card(card, character, primary_lorebook),
        })
        .map_err(|error| {
            DomainError::InvalidData(format!(
                "Failed to prepare imported character card: {}",
                error
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_json_surrogate_escapes_handles_pairs_lone_surrogates_and_backslash_parity() {
        // Valid emoji surrogate pairs (uppercase & lowercase) are preserved without reallocation.
        let valid_emoji = r#"{"text":"hi \uD83D\uDE00 and \ud83d\ude00"}"#;
        let normalized = normalize_json_surrogate_escapes(valid_emoji);
        assert!(matches!(normalized, Cow::Borrowed(_)));
        assert_eq!(normalized.as_ref(), valid_emoji);

        // Lone high surrogates (isolated, before non-surrogate, trailing, and before valid pair).
        assert_eq!(
            normalize_json_surrogate_escapes(r#""\uD800""#).as_ref(),
            r#""\uFFFD""#
        );
        assert_eq!(
            normalize_json_surrogate_escapes(r#""\uDBFF\u0041""#).as_ref(),
            r#""\uFFFD\u0041""#
        );
        assert_eq!(
            normalize_json_surrogate_escapes(r#"\uD83D"#).as_ref(),
            r#"\uFFFD"#
        );
        assert_eq!(
            normalize_json_surrogate_escapes(r#""\uD83D\uD83D\uDE00""#).as_ref(),
            r#""\uFFFD\uD83D\uDE00""#
        );

        // Lone low surrogates & reversed pair.
        assert_eq!(
            normalize_json_surrogate_escapes(r#""\uDC00""#).as_ref(),
            r#""\uFFFD""#
        );
        assert_eq!(
            normalize_json_surrogate_escapes(r#""\uDFFF""#).as_ref(),
            r#""\uFFFD""#
        );
        assert_eq!(
            normalize_json_surrogate_escapes(r#""\uDE00\uD83D""#).as_ref(),
            r#""\uFFFD\uFFFD""#
        );

        // Backslash parity: even count means literal `\uD800` text (preserved); odd count means
        // escaped backslashes followed by a real unicode escape (normalized).
        let even_two = r#""\\uD800""#;
        let res_two = normalize_json_surrogate_escapes(even_two);
        assert!(matches!(res_two, Cow::Borrowed(_)));
        assert_eq!(res_two.as_ref(), even_two);

        let even_four = r#""\\\\uDC00""#;
        let res_four = normalize_json_surrogate_escapes(even_four);
        assert!(matches!(res_four, Cow::Borrowed(_)));
        assert_eq!(res_four.as_ref(), even_four);

        assert_eq!(
            normalize_json_surrogate_escapes(r#""\\\uD800""#).as_ref(),
            r#""\\\uFFFD""#
        );
        assert_eq!(
            normalize_json_surrogate_escapes(r#""\\\\\uDC00""#).as_ref(),
            r#""\\\\\uFFFD""#
        );

        // End-to-end JSON import succeeds on lone surrogates while keeping valid emoji intact.
        let imported = parse_imported_character_json(
            r#"{"name":"Emoji\uD83D\uDE00","description":"lone \uD800 and \\\uDC00 literal \\uD800"}"#,
        )
        .expect("normalized card JSON should parse");
        assert_eq!(imported.character.name, "Emoji😀");
        assert_eq!(
            imported.character.description,
            "lone \u{FFFD} and \\\u{FFFD} literal \\uD800"
        );
    }

    #[test]
    fn legacy_aliases_talkativeness_defaults_and_convert_legacy_card_preserve_unknown_fields() {
        // 1. Legacy V1 card using all legacy aliases, missing talkativeness, and unknown fields.
        let legacy_json = serde_json::json!({
            "char_name": "Lyra",
            "char_persona": "A wandering bard.",
            "char_greeting": "Care for a song?",
            "example_dialogue": "<START>\nLyra: *strums lute*",
            "world_scenario": "A moonlit tavern.",
            "creatorcomment": "Imported from legacy format.",
            "custom_meta": { "origin": "v1", "stars": 5 },
            "x_extra": "preserve-me",
            "json_data": "should-be-stripped"
        })
        .to_string();

        let mut imported = parse_imported_character_json(&legacy_json).expect("parse legacy card");
        assert_eq!(imported.character.name, "Lyra");
        assert_eq!(imported.character.description, "A wandering bard.");
        assert_eq!(imported.character.first_mes, "Care for a song?");
        assert_eq!(
            imported.character.mes_example,
            "<START>\nLyra: *strums lute*"
        );
        assert_eq!(imported.character.scenario, "A moonlit tavern.");
        assert_eq!(
            imported.character.creator_notes,
            "Imported from legacy format."
        );
        assert_eq!(imported.character.talkativeness, 0.5);
        assert_eq!(imported.character.data.extensions.talkativeness(), 0.5);

        prepare_imported_card(
            &mut imported.card,
            &imported.character,
            CharacterImportMode::New {
                preserve_file_name: None,
            },
        )
        .expect("prepare legacy card in New mode");
        let prepared: Value = serde_json::from_slice(&imported.card.to_vec()).unwrap();
        assert_eq!(prepared["spec"], "chara_card_v2");
        assert_eq!(prepared["data"]["name"], "Lyra");
        assert_eq!(prepared["data"]["description"], "A wandering bard.");
        assert_eq!(prepared["data"]["extensions"]["talkativeness"], 0.5);
        assert_eq!(prepared["data"]["extensions"]["fav"], false);
        assert!(prepared.pointer("/data/extensions/world").is_none());
        assert!(prepared.get("json_data").is_none());
        assert_eq!(prepared["custom_meta"]["origin"], "v1");
        assert_eq!(prepared["custom_meta"]["stars"], 5);
        assert_eq!(prepared["x_extra"], "preserve-me");

        // 2. Legacy aliases must NOT overwrite non-empty primary fields.
        let primary_wins = parse_imported_character_json(
            &serde_json::json!({
                "name": "PrimaryName",
                "char_name": "AliasName",
                "description": "PrimaryDesc",
                "char_persona": "AliasDesc",
                "first_mes": "PrimaryGreet",
                "char_greeting": "AliasGreet",
                "scenario": "PrimaryScene",
                "world_scenario": "AliasScene",
                "mes_example": "PrimaryEx",
                "example_dialogue": "AliasEx",
                "creator_notes": "PrimaryNote",
                "creatorcomment": "AliasNote"
            })
            .to_string(),
        )
        .expect("parse primary+alias card");
        assert_eq!(primary_wins.character.name, "PrimaryName");
        assert_eq!(primary_wins.character.description, "PrimaryDesc");
        assert_eq!(primary_wins.character.first_mes, "PrimaryGreet");
        assert_eq!(primary_wins.character.scenario, "PrimaryScene");
        assert_eq!(primary_wins.character.mes_example, "PrimaryEx");
        assert_eq!(primary_wins.character.creator_notes, "PrimaryNote");

        // 3. Explicit talkativeness = 0.0 is preserved on both legacy and V2 cards.
        let legacy_zero =
            parse_imported_character_json(r#"{"name":"QuietV1","talkativeness":0.0}"#)
                .expect("parse quiet legacy card");
        assert_eq!(legacy_zero.character.talkativeness, 0.0);
        assert_eq!(legacy_zero.character.data.extensions.talkativeness(), 0.0);

        let v2_zero = parse_imported_character_json(
            &serde_json::json!({
                "spec": "chara_card_v2",
                "spec_version": "2.0",
                "name": "QuietV2",
                "data": {
                    "name": "QuietV2",
                    "extensions": { "talkativeness": 0.0 }
                }
            })
            .to_string(),
        )
        .expect("parse quiet v2 card");
        assert_eq!(v2_zero.character.talkativeness, 0.0);
        assert_eq!(v2_zero.character.data.extensions.talkativeness(), 0.0);

        // 4. Replace mode binds `data.extensions.world` while preserving unknown fields & extensions
        //    on both legacy cards (`convert_legacy_card`) and V2 spec cards (`apply_spec_card_import_state`).
        let mut legacy_replace = parse_imported_character_json(
            &serde_json::json!({
                "char_name": "Lyra",
                "talkativeness": 0.0,
                "custom_top": 42,
                "data": {
                    "extensions": { "existing_ext": "keep" }
                }
            })
            .to_string(),
        )
        .expect("parse legacy replace card");
        prepare_imported_card(
            &mut legacy_replace.card,
            &legacy_replace.character,
            CharacterImportMode::Replace {
                file_stem: "Lyra",
                primary_lorebook: "LyraWorld",
            },
        )
        .expect("prepare legacy replace");
        let legacy_rep_val: Value = serde_json::from_slice(&legacy_replace.card.to_vec()).unwrap();
        assert_eq!(legacy_rep_val["data"]["extensions"]["world"], "LyraWorld");
        assert_eq!(legacy_rep_val["data"]["extensions"]["existing_ext"], "keep");
        assert_eq!(legacy_rep_val["data"]["extensions"]["talkativeness"], 0.0);
        assert_eq!(legacy_rep_val["custom_top"], 42);

        let mut v2_no_ext = parse_imported_character_json(
            &serde_json::json!({
                "spec": "chara_card_v2",
                "spec_version": "2.0",
                "name": "Aria",
                "custom_v2": true,
                "data": {
                    "name": "Aria",
                    "description": "Heroine"
                }
            })
            .to_string(),
        )
        .expect("parse v2 without extensions");
        prepare_imported_card(
            &mut v2_no_ext.card,
            &v2_no_ext.character,
            CharacterImportMode::Replace {
                file_stem: "Aria",
                primary_lorebook: "AriaLore",
            },
        )
        .expect("prepare v2 replace");
        let v2_rep_val: Value = serde_json::from_slice(&v2_no_ext.card.to_vec()).unwrap();
        assert_eq!(v2_rep_val["data"]["extensions"]["world"], "AriaLore");
        assert_eq!(v2_rep_val["data"]["extensions"]["fav"], false);
        assert_eq!(v2_rep_val["custom_v2"], true);
    }

    #[test]
    fn calculate_data_size_uses_utf16_code_units_and_js_string_semantics() {
        // Empty array contributes 0.
        assert_eq!(
            calculate_data_size(&serde_json::json!({ "empty_arr": [] })),
            0
        );

        // Non-BMP emoji `😀` (U+1F600) is 4 UTF-8 bytes, 1 Unicode scalar, and 2 UTF-16 code units.
        let data = serde_json::json!({
            "ascii": "abc",                    // 3
            "cjk": "中文",                     // 2
            "emoji": "😀",                     // 2 (surrogate pair in UTF-16)
            "mixed": "a中😀",                  // 1 + 1 + 2 = 4
            "null_val": null,                  // 4 ("null")
            "bool_t": true,                    // 4 ("true")
            "bool_f": false,                   // 5 ("false")
            "num": 1234,                       // 4 ("1234")
            "arr": [null, "ab", "😀", true],   // 0 + 2 + 2 + 4 + 3 commas = 11
            "obj": { "ignored": "value" }      // 15 ("[object Object]")
        });
        assert_eq!(
            calculate_data_size(&data),
            3 + 2 + 2 + 4 + 4 + 4 + 5 + 4 + 11 + 15
        );

        // `calculate_character_data_size` prefers `card_value["data"]` and falls back to `to_v2().data`.
        let imported =
            parse_imported_character_json(r#"{"name":"A😀","description":"中文"}"#).unwrap();
        let with_data = serde_json::json!({ "data": { "name": "A😀" } });
        assert_eq!(
            calculate_character_data_size(&with_data, &imported.character),
            3
        );

        let without_data = serde_json::json!({ "name": "A😀" });
        let expected_v2_size =
            calculate_data_size(&serde_json::to_value(&imported.character.to_v2().data).unwrap());
        assert_eq!(
            calculate_character_data_size(&without_data, &imported.character),
            expected_v2_size
        );
        assert!(expected_v2_size > 0);
    }

    #[test]
    fn parse_card_keeping_raw_book_single_pass_preserves_all_shapes_and_errors() {
        let (val, book) = parse_card_keeping_raw_book(
            r#"{"spec":"chara_card_v2","data":{"name":"Atlas","character_book":{"name":"Lore","entries":[{"id":1}]}}}"#,
        )
        .expect("parse object book");
        assert_eq!(val["data"]["name"], "Atlas");
        assert_eq!(val["data"]["character_book"], serde_json::json!({}));
        assert_eq!(
            book.expect("raw book").get(),
            r#"{"name":"Lore","entries":[{"id":1}]}"#
        );

        let (val_null, book_null) = parse_card_keeping_raw_book(
            r#"{"spec":"chara_card_v2","data":{"name":"Atlas","character_book":null}}"#,
        )
        .expect("parse null book");
        assert_eq!(val_null["data"]["character_book"], Value::Null);
        assert!(book_null.is_none());

        let (val_arr, book_arr) = parse_card_keeping_raw_book(
            r#"{"spec":"chara_card_v2","data":{"name":"Atlas","character_book":[1,"x"]}}"#,
        )
        .expect("parse non-object book");
        assert_eq!(
            val_arr["data"]["character_book"],
            serde_json::json!([1, "x"])
        );
        assert_eq!(book_arr.expect("raw array book").get(), r#"[1,"x"]"#);

        let (val_non_obj_data, book_non_obj_data) =
            parse_card_keeping_raw_book(r#"{"name":"V1","data":[1,true,null,-42,3.5,"ok"]}"#)
                .expect("parse non-object data");
        assert_eq!(
            val_non_obj_data["data"],
            serde_json::json!([1, true, null, -42, 3.5, "ok"])
        );
        assert!(book_non_obj_data.is_none());

        assert!(parse_card_keeping_raw_book(r#"[1,2,3]"#).is_err());
        assert!(parse_card_keeping_raw_book(r#"{"name":"ok"} trailing"#).is_err());
    }

    #[test]
    fn single_pass_codec_projects_whitelisted_extensions_skips_surrogates_and_keeps_raw_book() {
        let card = concat!(
            r#"{"spec":"chara_card_v3","spec_version":"3.0","name":"Alice","data":{"name":"Alice","#,
            r#""character_book":{"name":"RawLore","entries":[{"id":1,"content":"unchanged"}]},"#,
            r#""extensions":{"#,
            r#""talkativeness":0.75,"#,
            r#""fav":true,"#,
            r#""world":"MainWorld","#,
            r#""tauritavern":{"skills":{"version":1,"items":[]}},"#,
            r#""depth_prompt":{"prompt":"stay in character","depth":4,"role":"system"},"#,
            r#""regex_scripts":[{"id":"r1","scriptName":"clean"}],"#,
            r#""tavern_helper":{"variables":{"hp":100}},"#,
            r#""TavernHelper_characterScriptVariables":{"gold":50},"#,
            r#""extra_books":["AuxWorld"],"#,
            r#""initial_variables":{"a":1},"#,
            r#""initvar":{"b":2},"#,
            r#""init_vars":{"c":3},"#,
            r#""unprojected_blob":{"nested":["\ud83d",{"lone":"\udc00"}],"huge":"skip-me"},"#,
            r#""third_party_lone_surrogate":"\ud83d""#,
            r#"}}}"#
        );

        let decoded = decode_character(card).expect("decode card with projected extensions");
        for key in PROJECTED_EXTENSIONS {
            assert!(
                decoded.data.extensions.get(key).is_some(),
                "projected extension key `{key}` must be preserved"
            );
        }
        assert_eq!(decoded.data.extensions.talkativeness(), 0.75);
        assert!(decoded.data.extensions.fav());
        assert_eq!(decoded.data.extensions.world(), "MainWorld");
        assert_eq!(
            decoded.data.extensions.get("depth_prompt").unwrap()["depth"],
            4
        );
        assert_eq!(
            decoded.data.extensions.get("regex_scripts").unwrap()[0]["id"],
            "r1"
        );
        assert_eq!(
            decoded.data.extensions.get("tavern_helper").unwrap()["variables"]["hp"],
            100
        );
        assert_eq!(
            decoded
                .data
                .extensions
                .get("TavernHelper_characterScriptVariables")
                .unwrap()["gold"],
            50
        );
        assert_eq!(
            decoded.data.extensions.get("extra_books").unwrap()[0],
            "AuxWorld"
        );
        assert!(decoded.data.extensions.get("unprojected_blob").is_none());
        assert!(
            decoded
                .data
                .extensions
                .get("third_party_lone_surrogate")
                .is_none()
        );
        assert_eq!(
            decoded
                .data
                .character_book
                .as_ref()
                .expect("raw character_book")
                .get(),
            r#"{"name":"RawLore","entries":[{"id":1,"content":"unchanged"}]}"#
        );

        // Non-object `data.extensions` preserves the raw Value shape and decodes cleanly.
        for (non_obj, expected_ext) in [
            (
                r#"{"spec":"chara_card_v3","name":"Alice","data":{"name":"Alice","extensions":null}}"#,
                Value::Null,
            ),
            (
                r#"{"spec":"chara_card_v3","name":"Alice","data":{"name":"Alice","extensions":["raw",1]}}"#,
                serde_json::json!(["raw", 1]),
            ),
            (
                r#"{"spec":"chara_card_v3","name":"Alice","data":{"name":"Alice","extensions":"opaque"}}"#,
                serde_json::json!("opaque"),
            ),
        ] {
            let (parsed, _) =
                parse_card_keeping_raw_book(non_obj).expect("non-object extensions parse");
            assert_eq!(parsed["data"]["extensions"], expected_ext);
            let fallback = decode_character(non_obj).expect("non-object extensions fallback");
            assert_eq!(fallback.name, "Alice");
            assert_eq!(fallback.data.extensions.talkativeness(), 0.5);
            assert!(!fallback.data.extensions.fav());
            assert_eq!(fallback.data.extensions.world(), "");
        }

        // A lone surrogate outside unprojected extensions must still fail decode_character.
        let invalid = r#"{"name":"Alice","data":{"name":"Alice","creator":"\ud83d"}}"#;
        assert!(decode_character(invalid).is_err());

        // `parse_imported_character_json` also preserves raw character_book and projected extensions.
        let imported = parse_imported_character_json(card).expect("import single-pass");
        assert_eq!(imported.character.data.extensions.world(), "MainWorld");
        assert!(
            imported
                .character
                .data
                .extensions
                .get("unprojected_blob")
                .is_none()
        );
        assert!(imported.character.data.character_book.is_some());
    }
}
