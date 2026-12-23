use std::collections::HashMap;

use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

use crate::errors::DomainError;
use crate::json_document::JsonDocument;

use super::distill::refresh_entry_derived_fields;
use super::{
    MATCH_SOURCE_CHAR_DEPTH_PROMPT, MATCH_SOURCE_CHAR_DESC, MATCH_SOURCE_CHAR_PERSONALITY,
    MATCH_SOURCE_CREATOR_NOTES, MATCH_SOURCE_PERSONA_DESC, MATCH_SOURCE_SCENARIO, SelectiveLogic,
    WorldBookMeta, WorldEntry, WorldEntryCharacterFilter, WorldEntryL1Source,
};

const DEFAULT_DEPTH: i32 = 4;
const DEFAULT_ROLE: i32 = 0;
const DEFAULT_SELECTIVE_LOGIC: i32 = 0;

#[derive(Debug, Clone)]
pub struct ParsedWorldBook {
    pub meta: WorldBookMeta,
    pub entries: Vec<WorldEntry>,
}

/// Parses a SillyTavern WorldInfo JSON document into `WorldBookMeta` + structured `Vec<WorldEntry>`
/// while preserving all unknown top-level keys, `extensions`, `originalData`, entry key order,
/// and per-entry raw JSON (`extra_raw_json`) for lossless roundtrip export.
pub fn parse_world_book_json(
    book_name: &str,
    raw_bytes: &[u8],
    updated_at_ms: i64,
) -> Result<ParsedWorldBook, DomainError> {
    let mut root = JsonDocument::parse(raw_bytes)
        .map_err(|error| DomainError::InvalidData(format!("Invalid world info JSON: {error}")))?;

    let entries_raw = root.get_raw("entries").ok_or_else(|| {
        DomainError::InvalidData("World info JSON must contain an 'entries' field".to_string())
    })?;

    let display_name = root
        .get::<Value>(&["name"])
        .ok()
        .flatten()
        .and_then(|v| v.as_str().map(ToOwned::to_owned))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| book_name.to_owned());

    // Replace ONLY the raw byte span of the `entries` value with `null` so top-level key order,
    // whitespace, formatting, large integers, and lone surrogates roundtrip byte-for-byte.
    let book_meta_raw = if let Ok(raw_str) = std::str::from_utf8(raw_bytes)
        && let Some((val_start, val_end)) = find_top_level_field_value_span(raw_str, "entries")
    {
        let mut out = String::with_capacity(raw_str.len().saturating_sub(val_end - val_start) + 4);
        out.push_str(&raw_str[..val_start]);
        out.push_str("null");
        out.push_str(&raw_str[val_end..]);
        out
    } else {
        root.set("entries", &Value::Null);
        root.to_string()
    };

    let raw_trimmed = entries_raw.get().trim_start();
    let raw_pairs: Vec<(String, Box<RawValue>)> = if raw_trimmed.starts_with('{') {
        let entries_doc = JsonDocument::parse(entries_raw.get().as_bytes()).map_err(|error| {
            DomainError::InvalidData(format!(
                "World info 'entries' object is invalid JSON: {error}"
            ))
        })?;
        entries_doc.into_raw_entries()
    } else if raw_trimmed.starts_with('[') {
        let items: Vec<Box<RawValue>> =
            serde_json::from_str(entries_raw.get()).map_err(|error| {
                DomainError::InvalidData(format!(
                    "World info 'entries' array is invalid JSON: {error}"
                ))
            })?;
        items
            .into_iter()
            .enumerate()
            .map(|(idx, raw)| (idx.to_string(), raw))
            .collect()
    } else {
        // Non-container `entries` (matches legacy streaming parser behavior: 0 entries).
        Vec::new()
    };

    let mut entry_key_order = Vec::with_capacity(raw_pairs.len());
    let mut entries = Vec::with_capacity(raw_pairs.len());

    for (index, (entry_key, raw_entry)) in raw_pairs.into_iter().enumerate() {
        let parsed = parse_single_world_entry(
            book_name,
            &entry_key,
            index as i64,
            raw_entry.get(),
            updated_at_ms,
        )?;
        entry_key_order.push(entry_key);
        entries.push(parsed);
    }

    let constant_tokens = entries
        .iter()
        .filter(|e| !e.disabled && e.constant)
        .map(|e| e.token_count)
        .sum();

    let meta = WorldBookMeta {
        name: book_name.to_owned(),
        display_name,
        book_meta_raw,
        entry_key_order,
        entry_count: entries.len(),
        constant_tokens,
        revision: 1,
        updated_at_ms,
    };

    Ok(ParsedWorldBook { meta, entries })
}

/// Parses one raw JSON object slice into a `WorldEntry`, storing the exact raw slice in
/// `extra_raw_json` so unedited entries roundtrip without losing unknown keys or formatting.
pub fn parse_single_world_entry(
    book_name: &str,
    entry_key: &str,
    fallback_uid: i64,
    raw_entry_json: &str,
    updated_at_ms: i64,
) -> Result<WorldEntry, DomainError> {
    // Allow non-strict lone surrogate escapes in unopened unknown fields by parsing via
    // JsonDocument when serde_json::Value fails, falling back cleanly for known fields.
    let parsed_value: Option<Value> = serde_json::from_str(raw_entry_json).ok();
    let doc = JsonDocument::parse(raw_entry_json.as_bytes()).map_err(|error| {
        DomainError::InvalidData(format!(
            "World info entry '{entry_key}' must be a JSON object: {error}"
        ))
    })?;

    let get_val = |key: &str| -> Option<Value> {
        if let Some(obj) = parsed_value.as_ref().and_then(Value::as_object) {
            obj.get(key).cloned()
        } else {
            doc.get::<Value>(&[key]).ok().flatten()
        }
    };

    let uid = get_val("uid")
        .and_then(|v| v.as_i64())
        .or_else(|| entry_key.parse::<i64>().ok())
        .unwrap_or(fallback_uid);

    let display_order = get_val("order").and_then(|v| v.as_i64()).unwrap_or(100);

    let comment = get_val("comment")
        .and_then(|v| v.as_str().map(ToOwned::to_owned))
        .unwrap_or_default();

    let content = get_val("content")
        .and_then(|v| v.as_str().map(ToOwned::to_owned))
        .unwrap_or_default();

    let disabled = get_val("disable")
        .and_then(|v| v.as_bool())
        .or_else(|| get_val("disabled").and_then(|v| v.as_bool()))
        .unwrap_or(false);

    let constant = get_val("constant")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let vectorized = get_val("vectorized")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let selective = get_val("selective")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let selective_logic = SelectiveLogic::from_i32(
        get_val("selectiveLogic")
            .and_then(|v| v.as_i64())
            .unwrap_or(DEFAULT_SELECTIVE_LOGIC as i64) as i32,
    );

    let keys_val = get_val("key").or_else(|| get_val("keys"));
    let keys = parse_string_list(keys_val.as_ref());
    let secondary_keys_val = get_val("keysecondary").or_else(|| get_val("secondary_keys"));
    let secondary_keys = parse_string_list(secondary_keys_val.as_ref());

    let position = get_val("position")
        .and_then(|v| {
            v.as_i64().map(|n| n as i32).or_else(|| match v.as_str() {
                Some("before_char") => Some(0),
                Some("after_char") => Some(1),
                _ => None,
            })
        })
        .unwrap_or(0);

    let depth = get_val("depth")
        .and_then(|v| v.as_i64())
        .map(|n| n as i32)
        .unwrap_or(DEFAULT_DEPTH);

    let role = get_val("role")
        .and_then(|v| v.as_i64())
        .map(|n| n as i32)
        .unwrap_or(DEFAULT_ROLE);

    let outlet_name = get_val("outletName")
        .and_then(|v| v.as_str().map(ToOwned::to_owned))
        .unwrap_or_default();

    let probability = get_val("probability")
        .and_then(|v| v.as_i64())
        .map(|n| n as i32)
        .unwrap_or(100);

    let use_probability = get_val("useProbability")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let ignore_budget = get_val("ignoreBudget")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let scan_depth = get_val("scanDepth")
        .and_then(|v| v.as_i64())
        .map(|n| n as i32);
    let case_sensitive = get_val("caseSensitive").and_then(|v| v.as_bool());
    let match_whole_words = get_val("matchWholeWords").and_then(|v| v.as_bool());

    let exclude_recursion = get_val("excludeRecursion")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let prevent_recursion = get_val("preventRecursion")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let delay_until_recursion = match get_val("delayUntilRecursion") {
        Some(Value::Bool(true)) => 1,
        Some(Value::Bool(false)) | Some(Value::Null) | None => 0,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0).max(0) as i32,
        _ => 0,
    };

    let sticky = get_val("sticky").and_then(|v| v.as_i64()).map(|n| n as i32);
    let cooldown = get_val("cooldown")
        .and_then(|v| v.as_i64())
        .map(|n| n as i32);
    let delay = get_val("delay").and_then(|v| v.as_i64()).map(|n| n as i32);

    let inclusion_group = get_val("group")
        .and_then(|v| v.as_str().map(ToOwned::to_owned))
        .unwrap_or_default();
    let group_override = get_val("groupOverride")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let group_weight = get_val("groupWeight")
        .and_then(|v| v.as_i64())
        .map(|n| n as i32)
        .unwrap_or(100);
    let use_group_scoring = get_val("useGroupScoring").and_then(|v| v.as_bool());

    let triggers = parse_string_list(get_val("triggers").as_ref());
    let character_filter = get_val("characterFilter")
        .and_then(|v| serde_json::from_value::<WorldEntryCharacterFilter>(v).ok());

    let mut decorators = parse_string_list(get_val("decorators").as_ref());
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(dec) = trimmed.strip_prefix("@@") {
            let token = dec.split_whitespace().next().unwrap_or_default();
            if !token.is_empty() {
                let canonical = format!("@@{token}");
                if !decorators
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case(&canonical))
                {
                    decorators.push(canonical);
                }
            }
        } else if !trimmed.is_empty() {
            break;
        }
    }

    let mut match_sources_mask = 0u32;
    if get_val("matchPersonaDescription")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        match_sources_mask |= MATCH_SOURCE_PERSONA_DESC;
    }
    if get_val("matchCharacterDescription")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        match_sources_mask |= MATCH_SOURCE_CHAR_DESC;
    }
    if get_val("matchCharacterPersonality")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        match_sources_mask |= MATCH_SOURCE_CHAR_PERSONALITY;
    }
    if get_val("matchCharacterDepthPrompt")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        match_sources_mask |= MATCH_SOURCE_CHAR_DEPTH_PROMPT;
    }
    if get_val("matchScenario")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        match_sources_mask |= MATCH_SOURCE_SCENARIO;
    }
    if get_val("matchCreatorNotes")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        match_sources_mask |= MATCH_SOURCE_CREATOR_NOTES;
    }

    let mut entry = WorldEntry {
        id: None,
        book_name: book_name.to_owned(),
        entry_key: entry_key.to_owned(),
        uid,
        display_order,
        comment,
        content,
        content_sha256: String::new(),
        token_count: 0,
        l0_line: String::new(),
        l1_card: String::new(),
        l1_source: WorldEntryL1Source::Auto,
        l1_content_sha256: String::new(),
        disabled,
        constant,
        vectorized,
        selective,
        selective_logic,
        keys,
        keys_text: String::new(),
        secondary_keys,
        position,
        depth,
        role,
        outlet_name,
        probability,
        use_probability,
        ignore_budget,
        scan_depth,
        case_sensitive,
        match_whole_words,
        exclude_recursion,
        prevent_recursion,
        delay_until_recursion,
        sticky,
        cooldown,
        delay,
        inclusion_group,
        group_override,
        group_weight,
        use_group_scoring,
        triggers,
        character_filter,
        decorators,
        match_sources_mask,
        extra_raw_json: raw_entry_json.to_owned(),
        updated_at_ms,
    };
    refresh_entry_derived_fields(&mut entry, false);
    Ok(entry)
}

/// Synchronizes all structured columns of `entry` back into `entry.extra_raw_json` using
/// `JsonDocument`, modifying known ST fields in-place while preserving unknown keys,
/// `extensions`, number spellings, and key order.
pub fn sync_entry_fields_into_extra_raw(entry: &mut WorldEntry) -> Result<(), DomainError> {
    let raw = if entry.extra_raw_json.trim().is_empty() {
        "{}"
    } else {
        entry.extra_raw_json.as_str()
    };
    let mut doc = JsonDocument::parse(raw.as_bytes()).map_err(|error| {
        DomainError::InvalidData(format!(
            "Entry '{}' extra_raw_json is not a valid JSON object: {error}",
            entry.entry_key
        ))
    })?;
    let is_fresh = doc.is_empty();

    set_if_changed_or_fresh(&mut doc, is_fresh, "uid", json!(entry.uid));
    set_if_changed_or_fresh(&mut doc, is_fresh, "key", json!(entry.keys));
    set_if_changed_or_fresh(
        &mut doc,
        is_fresh,
        "keysecondary",
        json!(entry.secondary_keys),
    );
    set_if_changed_or_fresh(&mut doc, is_fresh, "comment", json!(entry.comment));
    set_if_changed_or_fresh(&mut doc, is_fresh, "content", json!(entry.content));
    set_if_changed_or_fresh(&mut doc, is_fresh, "constant", json!(entry.constant));
    set_if_changed_or_fresh(&mut doc, is_fresh, "vectorized", json!(entry.vectorized));
    set_if_changed_or_fresh(&mut doc, is_fresh, "selective", json!(entry.selective));
    set_if_changed_or_fresh(
        &mut doc,
        is_fresh,
        "selectiveLogic",
        json!(entry.selective_logic.as_i32()),
    );
    set_if_changed_or_fresh(&mut doc, is_fresh, "order", json!(entry.display_order));
    set_if_changed_or_fresh(&mut doc, is_fresh, "position", json!(entry.position));
    set_if_changed_or_fresh(&mut doc, is_fresh, "disable", json!(entry.disabled));
    set_if_changed_or_fresh(
        &mut doc,
        is_fresh,
        "ignoreBudget",
        json!(entry.ignore_budget),
    );
    set_if_changed_or_fresh(
        &mut doc,
        is_fresh,
        "excludeRecursion",
        json!(entry.exclude_recursion),
    );
    set_if_changed_or_fresh(
        &mut doc,
        is_fresh,
        "preventRecursion",
        json!(entry.prevent_recursion),
    );

    let delay_rec_val = match doc.get::<Value>(&["delayUntilRecursion"]).ok().flatten() {
        Some(Value::Bool(_)) if entry.delay_until_recursion <= 1 => {
            Value::Bool(entry.delay_until_recursion > 0)
        }
        _ if is_fresh && entry.delay_until_recursion == 0 => Value::Bool(false),
        _ => json!(entry.delay_until_recursion),
    };
    set_if_changed_or_fresh(&mut doc, is_fresh, "delayUntilRecursion", delay_rec_val);

    set_if_changed_or_fresh(&mut doc, is_fresh, "probability", json!(entry.probability));
    set_if_changed_or_fresh(
        &mut doc,
        is_fresh,
        "useProbability",
        json!(entry.use_probability),
    );
    set_if_changed_or_fresh(&mut doc, is_fresh, "depth", json!(entry.depth));
    set_if_changed_or_fresh(&mut doc, is_fresh, "group", json!(entry.inclusion_group));
    set_if_changed_or_fresh(
        &mut doc,
        is_fresh,
        "groupOverride",
        json!(entry.group_override),
    );
    set_if_changed_or_fresh(&mut doc, is_fresh, "groupWeight", json!(entry.group_weight));
    set_opt_if_changed_or_fresh(
        &mut doc,
        is_fresh,
        "scanDepth",
        entry.scan_depth.map(|v| json!(v)),
    );
    set_opt_if_changed_or_fresh(
        &mut doc,
        is_fresh,
        "caseSensitive",
        entry.case_sensitive.map(|v| json!(v)),
    );
    set_opt_if_changed_or_fresh(
        &mut doc,
        is_fresh,
        "matchWholeWords",
        entry.match_whole_words.map(|v| json!(v)),
    );
    set_opt_if_changed_or_fresh(
        &mut doc,
        is_fresh,
        "useGroupScoring",
        entry.use_group_scoring.map(|v| json!(v)),
    );
    set_if_changed_or_fresh(&mut doc, is_fresh, "role", json!(entry.role));
    set_opt_if_changed_or_fresh(&mut doc, is_fresh, "sticky", entry.sticky.map(|v| json!(v)));
    set_opt_if_changed_or_fresh(
        &mut doc,
        is_fresh,
        "cooldown",
        entry.cooldown.map(|v| json!(v)),
    );
    set_opt_if_changed_or_fresh(&mut doc, is_fresh, "delay", entry.delay.map(|v| json!(v)));
    set_if_changed_or_fresh(&mut doc, is_fresh, "triggers", json!(entry.triggers));
    if let Some(filter) = &entry.character_filter {
        let val = serde_json::to_value(filter).unwrap_or(Value::Null);
        set_if_changed_or_fresh(&mut doc, is_fresh, "characterFilter", val);
    } else if doc.get_raw("characterFilter").is_some() {
        doc.set("characterFilter", &Value::Null);
    }
    set_if_changed_or_fresh(&mut doc, is_fresh, "outletName", json!(entry.outlet_name));

    set_bool_mask_field(
        &mut doc,
        is_fresh,
        "matchPersonaDescription",
        entry.match_sources_mask & MATCH_SOURCE_PERSONA_DESC != 0,
    );
    set_bool_mask_field(
        &mut doc,
        is_fresh,
        "matchCharacterDescription",
        entry.match_sources_mask & MATCH_SOURCE_CHAR_DESC != 0,
    );
    set_bool_mask_field(
        &mut doc,
        is_fresh,
        "matchCharacterPersonality",
        entry.match_sources_mask & MATCH_SOURCE_CHAR_PERSONALITY != 0,
    );
    set_bool_mask_field(
        &mut doc,
        is_fresh,
        "matchCharacterDepthPrompt",
        entry.match_sources_mask & MATCH_SOURCE_CHAR_DEPTH_PROMPT != 0,
    );
    set_bool_mask_field(
        &mut doc,
        is_fresh,
        "matchScenario",
        entry.match_sources_mask & MATCH_SOURCE_SCENARIO != 0,
    );
    set_bool_mask_field(
        &mut doc,
        is_fresh,
        "matchCreatorNotes",
        entry.match_sources_mask & MATCH_SOURCE_CREATOR_NOTES != 0,
    );

    entry.extra_raw_json = doc.to_string();
    Ok(())
}

fn set_if_changed_or_fresh(doc: &mut JsonDocument, is_fresh: bool, key: &str, value: Value) {
    if is_fresh {
        doc.set(key, &value);
        return;
    }
    match doc.get::<Value>(&[key]) {
        Ok(Some(existing)) if existing == value => {}
        Ok(None) if is_default_omissible(key, &value) => {}
        _ => doc.set(key, &value),
    }
}

fn set_opt_if_changed_or_fresh(
    doc: &mut JsonDocument,
    is_fresh: bool,
    key: &str,
    value: Option<Value>,
) {
    let target = value.unwrap_or(Value::Null);
    if is_fresh {
        doc.set(key, &target);
        return;
    }
    match doc.get::<Value>(&[key]) {
        Ok(Some(existing)) if existing == target => {}
        Ok(None) if target.is_null() => {}
        _ => doc.set(key, &target),
    }
}

fn set_bool_mask_field(doc: &mut JsonDocument, is_fresh: bool, key: &str, flag: bool) {
    if is_fresh {
        if flag {
            doc.set(key, &Value::Bool(true));
        }
        return;
    }
    match doc.get::<Value>(&[key]) {
        Ok(Some(Value::Bool(existing))) if existing == flag => {}
        Ok(None) if !flag => {}
        _ => doc.set(key, &Value::Bool(flag)),
    }
}

fn is_default_omissible(key: &str, value: &Value) -> bool {
    match key {
        "vectorized" | "ignoreBudget" | "excludeRecursion" | "preventRecursion"
        | "groupOverride" | "constant" | "disable" => value == &Value::Bool(false),
        "selective" | "useProbability" => value == &Value::Bool(true),
        "selectiveLogic" | "position" | "role" => value == &json!(0),
        "order" | "probability" | "groupWeight" => value == &json!(100),
        "depth" => value == &json!(4),
        "outletName" | "group" | "comment" => value == &json!(""),
        "triggers" | "keysecondary" => value == &json!([]),
        "delayUntilRecursion" => value == &Value::Bool(false) || value == &json!(0),
        _ => false,
    }
}

/// Losslessly reconstructs a full SillyTavern WorldInfo JSON document directly from raw
/// `book_meta_raw`, `entry_key_order`, and `(entry_key, extra_raw_json)` pairs without decoding
/// structured entry columns or building intermediate `JsonDocument` maps when the top-level
/// `"entries"` value span can be spliced directly. Output is byte-for-byte identical to
/// `serialize_world_book_json`.
pub fn serialize_world_book_raw_json<S1: AsRef<str>, S2: AsRef<str>>(
    book_name: &str,
    book_meta_raw: &str,
    entry_key_order: &[String],
    entries: &[(S1, S2)],
) -> Result<Vec<u8>, DomainError> {
    let base_raw = if book_meta_raw.trim().is_empty() {
        "{}"
    } else {
        book_meta_raw
    };

    let by_key: HashMap<&str, &str> = entries
        .iter()
        .map(|(k, raw)| (k.as_ref(), raw.as_ref()))
        .collect();

    if let Some((val_start, val_end)) = find_top_level_field_value_span(base_raw, "entries") {
        // Still validate base_raw as a JSON object just like `JsonDocument::parse`.
        let _ = JsonDocument::parse(base_raw.as_bytes()).map_err(|error| {
            DomainError::InvalidData(format!(
                "World book '{}' metadata is invalid JSON: {error}",
                book_name
            ))
        })?;

        let raw_entries_bytes: usize = entries
            .iter()
            .map(|(k, raw)| k.as_ref().len() + raw.as_ref().len() + 6)
            .sum();
        let mut out = Vec::with_capacity(
            base_raw.len().saturating_sub(val_end - val_start) + raw_entries_bytes + 2,
        );
        out.extend_from_slice(&base_raw.as_bytes()[..val_start]);
        out.push(b'{');

        let mut emitted = std::collections::HashSet::<&str>::with_capacity(entries.len());
        let mut first = true;
        let mut write_pair = |key: &str, raw_json: &str| -> Result<(), DomainError> {
            let raw: &RawValue = serde_json::from_str(raw_json).map_err(|error| {
                DomainError::InvalidData(format!(
                    "World entry '{}' raw JSON is invalid: {error}",
                    key
                ))
            })?;
            if !first {
                out.push(b',');
            }
            first = false;
            serde_json::to_writer(&mut out, key).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to encode world entry key '{key}': {error}"
                ))
            })?;
            out.push(b':');
            out.extend_from_slice(raw.get().as_bytes());
            Ok(())
        };

        for key in entry_key_order {
            if let Some(&raw_json) = by_key.get(key.as_str())
                && emitted.insert(key.as_str())
            {
                write_pair(key.as_str(), raw_json)?;
            }
        }
        for (key, raw_json) in entries {
            let key = key.as_ref();
            if emitted.insert(key) {
                write_pair(key, raw_json.as_ref())?;
            }
        }

        out.push(b'}');
        out.extend_from_slice(&base_raw.as_bytes()[val_end..]);
        return Ok(out);
    }

    let mut root = JsonDocument::parse(base_raw.as_bytes()).map_err(|error| {
        DomainError::InvalidData(format!(
            "World book '{}' metadata is invalid JSON: {error}",
            book_name
        ))
    })?;

    let mut entries_doc = JsonDocument::default();
    let mut emitted = std::collections::HashSet::<&str>::with_capacity(entries.len());

    for key in entry_key_order {
        if let Some(&raw_json) = by_key.get(key.as_str()) {
            let raw = RawValue::from_string(raw_json.to_owned()).map_err(|error| {
                DomainError::InvalidData(format!(
                    "World entry '{}' raw JSON is invalid: {error}",
                    key
                ))
            })?;
            entries_doc.set(key, raw);
            emitted.insert(key.as_str());
        }
    }

    for (key, raw_json) in entries {
        let key = key.as_ref();
        if emitted.insert(key) {
            let raw = RawValue::from_string(raw_json.as_ref().to_owned()).map_err(|error| {
                DomainError::InvalidData(format!(
                    "World entry '{}' raw JSON is invalid: {error}",
                    key
                ))
            })?;
            entries_doc.set(key, raw);
        }
    }

    root.set("entries", entries_doc);
    Ok(root.to_vec())
}

/// Losslessly reconstructs a full SillyTavern WorldInfo JSON document from `WorldBookMeta`
/// and `WorldEntry` rows, preserving top-level unknown keys, `extensions`, `originalData`,
/// entry key order, and per-entry raw JSON.
pub fn serialize_world_book_json(
    meta: &WorldBookMeta,
    entries: &[WorldEntry],
) -> Result<Vec<u8>, DomainError> {
    let raw_pairs: Vec<(&str, &str)> = entries
        .iter()
        .map(|e| (e.entry_key.as_str(), e.extra_raw_json.as_str()))
        .collect();
    serialize_world_book_raw_json(
        &meta.name,
        &meta.book_meta_raw,
        &meta.entry_key_order,
        &raw_pairs,
    )
}

/// Finds the exact `(start, end)` UTF-8 byte span of the JSON value belonging to a top-level
/// object key `target_key`, preserving surrounding whitespace and key order without reformatting.
fn find_top_level_field_value_span(json_str: &str, target_key: &str) -> Option<(usize, usize)> {
    let bytes = json_str.as_bytes();
    let len = bytes.len();
    let skip_ws = |mut i: usize| -> usize {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        i
    };
    let skip_string = |mut i: usize| -> Option<usize> {
        if i >= len || bytes[i] != b'"' {
            return None;
        }
        i += 1;
        while i < len {
            match bytes[i] {
                b'\\' => i += 2,
                b'"' => return Some(i + 1),
                _ => i += 1,
            }
        }
        None
    };
    let skip_value = |start: usize| -> Option<usize> {
        let mut i = skip_ws(start);
        if i >= len {
            return None;
        }
        match bytes[i] {
            b'"' => skip_string(i),
            b'{' | b'[' => {
                let mut depth = 0usize;
                while i < len {
                    match bytes[i] {
                        b'"' => i = skip_string(i)?,
                        b'{' | b'[' => {
                            depth += 1;
                            i += 1;
                        }
                        b'}' | b']' => {
                            depth = depth.checked_sub(1)?;
                            i += 1;
                            if depth == 0 {
                                return Some(i);
                            }
                        }
                        _ => i += 1,
                    }
                }
                None
            }
            _ => {
                while i < len
                    && !matches!(bytes[i], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n')
                {
                    i += 1;
                }
                Some(i)
            }
        }
    };

    let mut i = skip_ws(0);
    if i >= len || bytes[i] != b'{' {
        return None;
    }
    i = skip_ws(i + 1);
    let mut found: Option<(usize, usize)> = None;
    while i < len {
        if bytes[i] == b'}' {
            return found;
        }
        let key_start = i;
        let key_end = skip_string(i)?;
        let raw_key = &json_str[key_start..key_end];
        let decoded_key: String = serde_json::from_str(raw_key).ok()?;
        i = skip_ws(key_end);
        if i >= len || bytes[i] != b':' {
            return None;
        }
        let val_start = skip_ws(i + 1);
        let val_end = skip_value(val_start)?;
        if decoded_key == target_key {
            if found.is_some() {
                // Duplicate top-level key: fall back to `JsonDocument` deduplication.
                return None;
            }
            found = Some((val_start, val_end));
        }
        i = skip_ws(val_end);
        if i < len && bytes[i] == b',' {
            i = skip_ws(i + 1);
        } else if i < len && bytes[i] == b'}' {
            return found;
        } else {
            return None;
        }
    }
    None
}

/// Extracts the raw `extensions` member JSON from `book_meta_raw` (defaults to `"{}"`).
pub fn extract_extensions_raw(book_meta_raw: &str) -> String {
    JsonDocument::parse(book_meta_raw.as_bytes())
        .ok()
        .and_then(|doc| doc.get_raw("extensions"))
        .map(|raw| raw.get().to_owned())
        .filter(|s| s.starts_with('{') || s.starts_with('['))
        .unwrap_or_else(|| "{}".to_owned())
}

/// Converts a Character Card embedded `character_book` JSON value into SillyTavern WorldInfo
/// JSON while preserving `originalData` and all unknown/extension fields.
pub fn character_book_to_world_info(character_book: &Value) -> Result<Value, DomainError> {
    if let Some(entries_object) = character_book.get("entries").and_then(Value::as_object) {
        return Ok(json!({
            "entries": entries_object,
            "originalData": character_book,
        }));
    }

    let entries = character_book
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            DomainError::InvalidData("Embedded character book has invalid entries".to_string())
        })?;

    let mut converted_entries = Map::new();
    for (index, entry) in entries.iter().enumerate() {
        let converted_entry = convert_character_book_entry(entry, index);
        let uid = converted_entry
            .get("uid")
            .and_then(Value::as_i64)
            .unwrap_or(index as i64);
        converted_entries.insert(uid.to_string(), converted_entry);
    }

    Ok(json!({
        "entries": converted_entries,
        "originalData": character_book,
    }))
}

/// Converts a SillyTavern WorldInfo JSON value back into an embedded `character_book` object,
/// merging `originalData` and preserving unknown entry fields and extensions.
pub fn world_info_to_character_book(
    world_name: &str,
    world_info: &Value,
) -> Result<Value, DomainError> {
    let entries = world_info
        .get("entries")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            DomainError::InvalidData("World info file has invalid entries".to_string())
        })?;

    let converted_entries = entries
        .values()
        .enumerate()
        .map(|(index, entry)| convert_world_info_entry(entry, index))
        .collect::<Vec<_>>();

    if let Some(original_data) = world_info.get("originalData") {
        let mut character_book = original_data.as_object().cloned().ok_or_else(|| {
            DomainError::InvalidData(
                "World info originalData must be a character book object".to_string(),
            )
        })?;
        character_book.insert("name".to_string(), json!(world_name));
        character_book.insert("entries".to_string(), Value::Array(converted_entries));
        return Ok(Value::Object(character_book));
    }

    Ok(json!({
        "name": world_name,
        "extensions": {},
        "entries": converted_entries,
    }))
}

fn convert_character_book_entry(entry: &Value, index: usize) -> Value {
    let id = entry
        .get("id")
        .and_then(Value::as_i64)
        .unwrap_or(index as i64);
    let comment = entry
        .get("comment")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let position = entry
        .pointer("/extensions/position")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| {
            if entry.get("position").and_then(Value::as_str) == Some("before_char") {
                0
            } else {
                1
            }
        });
    let enabled = entry
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let extensions = entry
        .get("extensions")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut result = Map::new();
    result.insert("uid".to_string(), json!(id));
    result.insert(
        "key".to_string(),
        json!(parse_string_list(entry.get("keys"))),
    );
    result.insert(
        "keysecondary".to_string(),
        json!(parse_string_list(entry.get("secondary_keys"))),
    );
    result.insert("comment".to_string(), json!(comment.clone()));
    result.insert(
        "content".to_string(),
        json!(entry.get("content").and_then(Value::as_str).unwrap_or("")),
    );
    result.insert(
        "constant".to_string(),
        json!(
            entry
                .get("constant")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    result.insert(
        "selective".to_string(),
        json!(
            entry
                .get("selective")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    result.insert(
        "order".to_string(),
        json!(
            entry
                .get("insertion_order")
                .and_then(Value::as_i64)
                .unwrap_or(100)
        ),
    );
    result.insert("position".to_string(), json!(position));
    result.insert("disable".to_string(), json!(!enabled));
    result.insert("addMemo".to_string(), json!(!comment.is_empty()));
    result.insert(
        "excludeRecursion".to_string(),
        json!(
            entry
                .pointer("/extensions/exclude_recursion")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    result.insert(
        "preventRecursion".to_string(),
        json!(
            entry
                .pointer("/extensions/prevent_recursion")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    result.insert(
        "delayUntilRecursion".to_string(),
        entry
            .pointer("/extensions/delay_until_recursion")
            .cloned()
            .unwrap_or(json!(false)),
    );
    result.insert(
        "displayIndex".to_string(),
        json!(
            entry
                .pointer("/extensions/display_index")
                .and_then(Value::as_i64)
                .unwrap_or(index as i64)
        ),
    );
    result.insert(
        "probability".to_string(),
        entry
            .pointer("/extensions/probability")
            .cloned()
            .unwrap_or(json!(100)),
    );
    result.insert(
        "useProbability".to_string(),
        json!(
            entry
                .pointer("/extensions/useProbability")
                .and_then(Value::as_bool)
                .unwrap_or(true)
        ),
    );
    result.insert(
        "depth".to_string(),
        json!(
            entry
                .pointer("/extensions/depth")
                .and_then(Value::as_i64)
                .unwrap_or(DEFAULT_DEPTH as i64)
        ),
    );
    result.insert(
        "selectiveLogic".to_string(),
        json!(
            entry
                .pointer("/extensions/selectiveLogic")
                .and_then(Value::as_i64)
                .unwrap_or(DEFAULT_SELECTIVE_LOGIC as i64)
        ),
    );
    result.insert(
        "outletName".to_string(),
        json!(
            entry
                .pointer("/extensions/outlet_name")
                .and_then(Value::as_str)
                .unwrap_or("")
        ),
    );
    result.insert(
        "group".to_string(),
        json!(
            entry
                .pointer("/extensions/group")
                .and_then(Value::as_str)
                .unwrap_or("")
        ),
    );
    result.insert(
        "groupOverride".to_string(),
        json!(
            entry
                .pointer("/extensions/group_override")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    result.insert(
        "groupWeight".to_string(),
        entry
            .pointer("/extensions/group_weight")
            .cloned()
            .unwrap_or(Value::Null),
    );
    result.insert(
        "scanDepth".to_string(),
        entry
            .pointer("/extensions/scan_depth")
            .cloned()
            .unwrap_or(Value::Null),
    );
    result.insert(
        "caseSensitive".to_string(),
        entry
            .pointer("/extensions/case_sensitive")
            .cloned()
            .unwrap_or(Value::Null),
    );
    result.insert(
        "matchWholeWords".to_string(),
        entry
            .pointer("/extensions/match_whole_words")
            .cloned()
            .unwrap_or(Value::Null),
    );
    result.insert(
        "useGroupScoring".to_string(),
        entry
            .pointer("/extensions/use_group_scoring")
            .cloned()
            .unwrap_or(Value::Null),
    );
    result.insert(
        "automationId".to_string(),
        json!(
            entry
                .pointer("/extensions/automation_id")
                .and_then(Value::as_str)
                .unwrap_or("")
        ),
    );
    result.insert(
        "role".to_string(),
        json!(
            entry
                .pointer("/extensions/role")
                .and_then(Value::as_i64)
                .unwrap_or(DEFAULT_ROLE as i64)
        ),
    );
    result.insert(
        "vectorized".to_string(),
        json!(
            entry
                .pointer("/extensions/vectorized")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    result.insert(
        "sticky".to_string(),
        entry
            .pointer("/extensions/sticky")
            .cloned()
            .unwrap_or(Value::Null),
    );
    result.insert(
        "cooldown".to_string(),
        entry
            .pointer("/extensions/cooldown")
            .cloned()
            .unwrap_or(Value::Null),
    );
    result.insert(
        "delay".to_string(),
        entry
            .pointer("/extensions/delay")
            .cloned()
            .unwrap_or(Value::Null),
    );
    result.insert(
        "matchPersonaDescription".to_string(),
        json!(
            entry
                .pointer("/extensions/match_persona_description")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    result.insert(
        "matchCharacterDescription".to_string(),
        json!(
            entry
                .pointer("/extensions/match_character_description")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    result.insert(
        "matchCharacterPersonality".to_string(),
        json!(
            entry
                .pointer("/extensions/match_character_personality")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    result.insert(
        "matchCharacterDepthPrompt".to_string(),
        json!(
            entry
                .pointer("/extensions/match_character_depth_prompt")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    result.insert(
        "matchScenario".to_string(),
        json!(
            entry
                .pointer("/extensions/match_scenario")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    result.insert(
        "matchCreatorNotes".to_string(),
        json!(
            entry
                .pointer("/extensions/match_creator_notes")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    result.insert("extensions".to_string(), Value::Object(extensions));
    result.insert(
        "triggers".to_string(),
        json!(parse_string_list(entry.pointer("/extensions/triggers"))),
    );
    result.insert(
        "ignoreBudget".to_string(),
        json!(
            entry
                .pointer("/extensions/ignore_budget")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    if let Some(filter) = entry
        .pointer("/extensions/character_filter")
        .or_else(|| entry.get("characterFilter"))
    {
        result.insert("characterFilter".to_string(), filter.clone());
    }

    Value::Object(result)
}

fn convert_world_info_entry(entry: &Value, index: usize) -> Value {
    let id = entry
        .get("uid")
        .and_then(Value::as_i64)
        .unwrap_or(index as i64);
    let position = entry.get("position").and_then(Value::as_i64).unwrap_or(1);
    let mut extensions = entry
        .get("extensions")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    extensions.insert("position".to_string(), json!(position));
    extensions.insert(
        "exclude_recursion".to_string(),
        json!(
            entry
                .get("excludeRecursion")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    extensions.insert(
        "display_index".to_string(),
        json!(
            entry
                .get("displayIndex")
                .and_then(Value::as_i64)
                .unwrap_or(index as i64)
        ),
    );
    extensions.insert(
        "probability".to_string(),
        entry.get("probability").cloned().unwrap_or(Value::Null),
    );
    extensions.insert(
        "useProbability".to_string(),
        json!(
            entry
                .get("useProbability")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    extensions.insert(
        "depth".to_string(),
        json!(
            entry
                .get("depth")
                .and_then(Value::as_i64)
                .unwrap_or(DEFAULT_DEPTH as i64)
        ),
    );
    extensions.insert(
        "selectiveLogic".to_string(),
        json!(
            entry
                .get("selectiveLogic")
                .and_then(Value::as_i64)
                .unwrap_or(DEFAULT_SELECTIVE_LOGIC as i64)
        ),
    );
    extensions.insert(
        "outlet_name".to_string(),
        json!(
            entry
                .get("outletName")
                .and_then(Value::as_str)
                .unwrap_or("")
        ),
    );
    extensions.insert(
        "group".to_string(),
        json!(entry.get("group").and_then(Value::as_str).unwrap_or("")),
    );
    extensions.insert(
        "group_override".to_string(),
        json!(
            entry
                .get("groupOverride")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    extensions.insert(
        "group_weight".to_string(),
        entry.get("groupWeight").cloned().unwrap_or(Value::Null),
    );
    extensions.insert(
        "prevent_recursion".to_string(),
        json!(
            entry
                .get("preventRecursion")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    extensions.insert(
        "delay_until_recursion".to_string(),
        entry
            .get("delayUntilRecursion")
            .cloned()
            .unwrap_or(json!(false)),
    );
    extensions.insert(
        "scan_depth".to_string(),
        entry.get("scanDepth").cloned().unwrap_or(Value::Null),
    );
    extensions.insert(
        "match_whole_words".to_string(),
        entry.get("matchWholeWords").cloned().unwrap_or(Value::Null),
    );
    extensions.insert(
        "use_group_scoring".to_string(),
        json!(
            entry
                .get("useGroupScoring")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    extensions.insert(
        "case_sensitive".to_string(),
        entry.get("caseSensitive").cloned().unwrap_or(Value::Null),
    );
    extensions.insert(
        "automation_id".to_string(),
        json!(
            entry
                .get("automationId")
                .and_then(Value::as_str)
                .unwrap_or("")
        ),
    );
    extensions.insert(
        "role".to_string(),
        json!(
            entry
                .get("role")
                .and_then(Value::as_i64)
                .unwrap_or(DEFAULT_ROLE as i64)
        ),
    );
    extensions.insert(
        "vectorized".to_string(),
        json!(
            entry
                .get("vectorized")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    extensions.insert(
        "sticky".to_string(),
        entry.get("sticky").cloned().unwrap_or(Value::Null),
    );
    extensions.insert(
        "cooldown".to_string(),
        entry.get("cooldown").cloned().unwrap_or(Value::Null),
    );
    extensions.insert(
        "delay".to_string(),
        entry.get("delay").cloned().unwrap_or(Value::Null),
    );
    extensions.insert(
        "match_persona_description".to_string(),
        json!(
            entry
                .get("matchPersonaDescription")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    extensions.insert(
        "match_character_description".to_string(),
        json!(
            entry
                .get("matchCharacterDescription")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    extensions.insert(
        "match_character_personality".to_string(),
        json!(
            entry
                .get("matchCharacterPersonality")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    extensions.insert(
        "match_character_depth_prompt".to_string(),
        json!(
            entry
                .get("matchCharacterDepthPrompt")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    extensions.insert(
        "match_scenario".to_string(),
        json!(
            entry
                .get("matchScenario")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    extensions.insert(
        "match_creator_notes".to_string(),
        json!(
            entry
                .get("matchCreatorNotes")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    extensions.insert(
        "triggers".to_string(),
        json!(parse_string_list(entry.get("triggers"))),
    );
    extensions.insert(
        "ignore_budget".to_string(),
        json!(
            entry
                .get("ignoreBudget")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );

    json!({
        "id": id,
        "keys": parse_string_list(entry.get("key")),
        "secondary_keys": parse_string_list(entry.get("keysecondary")),
        "comment": entry.get("comment").and_then(Value::as_str).unwrap_or(""),
        "content": entry.get("content").and_then(Value::as_str).unwrap_or(""),
        "constant": entry.get("constant").and_then(Value::as_bool).unwrap_or(false),
        "selective": entry.get("selective").and_then(Value::as_bool).unwrap_or(false),
        "insertion_order": entry.get("order").and_then(Value::as_i64).unwrap_or(100),
        "enabled": !entry.get("disable").and_then(Value::as_bool).unwrap_or(false),
        "position": if position == 0 { "before_char" } else { "after_char" },
        "use_regex": true,
        "extensions": extensions,
    })
}

fn parse_string_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(values)) => values
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(ToString::to_string)
            .collect(),
        Some(Value::String(text)) => text
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(ToString::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lossless_roundtrip_preserves_unknown_keys_order_extensions_and_single_entry_edit() {
        let raw = r#"{"name":"Grand Lore","customTop":{"b":2,"a":1},"extensions":{"vendorFlag":true},"entries":{"custom_z":{"uid":9,"customUnknown":1234567890123456789,"key":["dragon"],"comment":"Dragon","content":"Ancient wyrm.","order":50,"disable":false,"extensions":{"nested":"keep"}},"0":{"uid":0,"key":["sword"],"comment":"Sword","content":"Forged steel.","order":100,"disable":false}}}"#;

        let mut parsed = parse_world_book_json("Grand Lore", raw.as_bytes(), 1000).unwrap();
        assert_eq!(parsed.meta.entry_key_order, vec!["custom_z", "0"]);
        assert_eq!(parsed.entries.len(), 2);

        // Single-entry edit on entry 0 must preserve entry custom_z verbatim and unknown keys.
        parsed.entries[1].content = "Reforged mithril blade.".to_string();
        sync_entry_fields_into_extra_raw(&mut parsed.entries[1]).unwrap();

        let reserialized = serialize_world_book_json(&parsed.meta, &parsed.entries).unwrap();
        let text = String::from_utf8(reserialized).unwrap();
        assert!(text.contains(r#""customTop":{"b":2,"a":1}"#));
        assert!(text.contains(r#""customUnknown":1234567890123456789"#));
        assert!(text.contains(r#""nested":"keep""#));
        assert!(text.contains(r#""content":"Reforged mithril blade.""#));
        // Entry key order preserved: custom_z precedes "0".
        assert!(text.find(r#""custom_z""#).unwrap() < text.find(r#""0":{"#).unwrap());
    }

    #[test]
    fn serialize_world_book_raw_json_trims_entry_ws_and_handles_duplicate_entries_keys() {
        let entries = vec![("0", "  {\"uid\":0,\"content\":\"hi\"} \n")];

        // 1. Fast splice path trims surrounding entry whitespace identically to RawValue::from_string.
        let fast = serialize_world_book_raw_json(
            "TrimBook",
            r#"{"name":"TrimBook","entries":null}"#,
            &["0".to_string()],
            &entries,
        )
        .expect("fast path");
        assert_eq!(
            String::from_utf8(fast).unwrap(),
            r#"{"name":"TrimBook","entries":{"0":{"uid":0,"content":"hi"}}}"#
        );

        // 2. Duplicate top-level "entries" keys fall back to JsonDocument deduplication so no stale
        // trailing "entries" member survives to shadow the updated entries object.
        let dup_meta = r#"{"entries":{"stale":1},"name":"DupBook","entries":null}"#;
        assert_eq!(find_top_level_field_value_span(dup_meta, "entries"), None);
        let deduped =
            serialize_world_book_raw_json("DupBook", dup_meta, &["0".to_string()], &entries)
                .expect("duplicate entries fallback");
        let parsed: Value = serde_json::from_slice(&deduped).expect("valid deduplicated JSON");
        assert_eq!(parsed["entries"]["0"]["content"], "hi");
        assert!(parsed["entries"].get("stale").is_none());
    }
}
