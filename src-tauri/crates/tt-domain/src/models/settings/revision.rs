use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::errors::DomainError;

/// Safety limits for variable path traversal and mutation to prevent host OOM / stack DoS.
pub const MAX_VARIABLE_PATH_DEPTH: usize = 32;
pub const MAX_VARIABLE_ARRAY_INDEX: usize = 4_096;
pub const MAX_VARIABLE_ARRAY_GROWTH: usize = 256;
pub const MAX_VARIABLE_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;

/// Validates that a serialized variable map stays within the host memory budget.
pub fn validate_variable_payload_size(map: &Map<String, Value>) -> Result<(), DomainError> {
    let bytes = serde_json::to_vec(map).map_err(|err| {
        DomainError::InvalidData(format!("Failed to serialize variable payload: {err}"))
    })?;
    if bytes.len() > MAX_VARIABLE_PAYLOAD_BYTES {
        return Err(DomainError::InvalidData(format!(
            "Variable payload size {} exceeds host limit of {} bytes",
            bytes.len(),
            MAX_VARIABLE_PAYLOAD_BYTES
        )));
    }
    Ok(())
}

/// Identifies the stored user settings for save conflicts. The settings store derives it from what it
/// stores; everyone else only compares it and hands it back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserSettingsRevision {
    pub hash_algorithm: String,
    pub settings_hash: String,
}

/// Captures a single atomic settings revision transition produced by an in-process store write
/// (such as native global-variable persistence) so callers can compare-and-swap their cached
/// revision without masking unrelated external conflicts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsRevisionTransition {
    pub previous: UserSettingsRevision,
    pub current: UserSettingsRevision,
}

/// Single key/dot-path mutation applied to the persisted global variable map inside a settings tx.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum GlobalVariableOp {
    Set { key: String, value: Value },
    Delete { key: String },
}

/// Atomic global-variable update applied inside the SQLite settings write transaction.
/// - `Patch` replays dot/bracket-path operations against the latest persisted map (for native
///   template/macro writes) so concurrent updates to disjoint keys are never clobbered.
/// - `PatchTopLevel` replays literal top-level key mutations (`insert` / `remove` without
///   dot/bracket path splitting) for frontend ST global variable synchronization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GlobalVariablesUpdate {
    ReplaceAll(Map<String, Value>),
    Patch(Vec<GlobalVariableOp>),
    PatchTopLevel {
        set: Map<String, Value>,
        delete: Vec<String>,
    },
}

/// Authoritative outcome of writing global variables inside the SQLite settings transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalVariablesWriteResult {
    pub transition: SettingsRevisionTransition,
    pub merged_globals: Map<String, Value>,
}

/// Parses a lodash-compatible variable path supporting dot notation (`a.b.0.c`),
/// numeric/string bracket notation (`a.b[0].c`, `a['foo.bar'][0]`, `a["foo.bar"][0]`),
/// and Unicode keys (e.g. `stat_data.络络.熟络度[0]`).
pub fn parse_variable_path_segments(path: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut chars = path.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '.' => {
                if !current.is_empty() {
                    segments.push(std::mem::take(&mut current));
                }
            }
            '[' => {
                if !current.is_empty() {
                    segments.push(std::mem::take(&mut current));
                }
                let mut bracket = String::new();
                if let Some(&quote @ ('\'' | '"')) = chars.peek() {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\\' {
                            if let Some(escaped) = chars.next() {
                                bracket.push(escaped);
                            }
                        } else if c == quote {
                            break;
                        } else {
                            bracket.push(c);
                        }
                    }
                    // Consume until matching `]`
                    for c in chars.by_ref() {
                        if c == ']' {
                            break;
                        }
                    }
                } else {
                    for c in chars.by_ref() {
                        if c == ']' {
                            break;
                        }
                        bracket.push(c);
                    }
                    bracket = bracket.trim().to_string();
                }
                if !bracket.is_empty() {
                    segments.push(bracket);
                }
            }
            other => current.push(other),
        }
    }
    if !current.is_empty() {
        segments.push(current);
    }
    segments
}

/// Nested dot/bracket-path reader supporting object keys and numeric array indices
/// (e.g. `hero.stats.hp`, `stat_data.络络.熟络度[0]`, `商品.1.内容`).
pub fn get_dot_path_value<'a>(root: &'a Map<String, Value>, path: &str) -> Option<&'a Value> {
    if let Some(exact) = root.get(path) {
        return Some(exact);
    }
    let segments = parse_variable_path_segments(path);
    let mut iter = segments.iter();
    let first = iter.next()?;
    let mut current = root.get(first.as_str())?;
    for seg in iter {
        match current {
            Value::Object(map) => current = map.get(seg.as_str())?,
            Value::Array(arr) => {
                let idx = seg.parse::<usize>().ok()?;
                current = arr.get(idx)?;
            }
            _ => return None,
        }
    }
    Some(current)
}

/// Bounded nested dot/bracket-path writer traversing existing arrays by numeric index and
/// creating intermediate JSON objects as needed. Rejects excessive depth, out-of-range array
/// indices, or unbounded array growth to protect host memory.
pub fn try_set_dot_path_value(
    root: &mut Map<String, Value>,
    path: &str,
    value: Value,
) -> Result<(), DomainError> {
    let parts = parse_variable_path_segments(path);
    if parts.len() > MAX_VARIABLE_PATH_DEPTH {
        return Err(DomainError::InvalidData(format!(
            "Variable path `{path}` depth {} exceeds maximum {}",
            parts.len(),
            MAX_VARIABLE_PATH_DEPTH
        )));
    }
    if parts.is_empty() {
        root.insert(path.to_string(), value);
        return Ok(());
    }
    if parts.len() == 1 && !path.contains('[') && !path.contains('.') {
        root.insert(path.to_string(), value);
        return Ok(());
    }
    let first = &parts[0];
    let mut current = root
        .entry(first.clone())
        .or_insert_with(|| Value::Object(Map::new()));
    for seg in &parts[1..parts.len() - 1] {
        if let Ok(idx) = seg.parse::<usize>()
            && current.is_array()
        {
            let arr = current.as_array_mut().expect("array container");
            ensure_bounded_array_index(arr.len(), idx, path)?;
            if idx >= arr.len() {
                let target_len = idx
                    .checked_add(1)
                    .ok_or_else(|| DomainError::InvalidData("Array index overflow".to_string()))?;
                arr.resize_with(target_len, || Value::Object(Map::new()));
            }
            current = &mut arr[idx];
            continue;
        }
        if !current.is_object() {
            *current = Value::Object(Map::new());
        }
        let map = current.as_object_mut().expect("object container");
        current = map
            .entry(seg.clone())
            .or_insert_with(|| Value::Object(Map::new()));
    }
    let last = &parts[parts.len() - 1];
    if let Ok(idx) = last.parse::<usize>()
        && current.is_array()
    {
        let arr = current.as_array_mut().expect("array container");
        ensure_bounded_array_index(arr.len(), idx, path)?;
        if idx >= arr.len() {
            let target_len = idx
                .checked_add(1)
                .ok_or_else(|| DomainError::InvalidData("Array index overflow".to_string()))?;
            arr.resize(target_len, Value::Null);
        }
        arr[idx] = value;
        return Ok(());
    }
    if !current.is_object() {
        *current = Value::Object(Map::new());
    }
    current
        .as_object_mut()
        .expect("object container")
        .insert(last.clone(), value);
    Ok(())
}

fn ensure_bounded_array_index(
    current_len: usize,
    idx: usize,
    path: &str,
) -> Result<(), DomainError> {
    if idx >= MAX_VARIABLE_ARRAY_INDEX {
        return Err(DomainError::InvalidData(format!(
            "Variable path `{path}` array index {idx} exceeds maximum {}",
            MAX_VARIABLE_ARRAY_INDEX
        )));
    }
    let growth = idx.saturating_add(1).saturating_sub(current_len);
    if growth > MAX_VARIABLE_ARRAY_GROWTH {
        return Err(DomainError::InvalidData(format!(
            "Variable path `{path}` array growth {growth} exceeds maximum {}",
            MAX_VARIABLE_ARRAY_GROWTH
        )));
    }
    Ok(())
}

/// Best-effort bounded dot/bracket-path writer; ignores paths violating host safety limits
/// (prefer `try_set_dot_path_value` at untrusted input boundaries).
pub fn set_dot_path_value(root: &mut Map<String, Value>, path: &str, value: Value) {
    let _ = try_set_dot_path_value(root, path, value);
}

/// Nested dot/bracket-path deleter returning the removed value if present.
pub fn delete_dot_path_value(root: &mut Map<String, Value>, path: &str) -> Option<Value> {
    if let Some(removed) = root.remove(path) {
        return Some(removed);
    }
    let parts = parse_variable_path_segments(path);
    if parts.is_empty() {
        return None;
    }
    if parts.len() == 1 {
        return root.remove(parts[0].as_str());
    }
    let mut current = root.get_mut(parts[0].as_str())?;
    for seg in &parts[1..parts.len() - 1] {
        match current {
            Value::Object(map) => current = map.get_mut(seg.as_str())?,
            Value::Array(arr) => {
                let idx = seg.parse::<usize>().ok()?;
                current = arr.get_mut(idx)?;
            }
            _ => return None,
        }
    }
    let last = parts[parts.len() - 1].as_str();
    match current {
        Value::Object(map) => map.remove(last),
        Value::Array(arr) => {
            let idx = last.parse::<usize>().ok()?;
            if idx < arr.len() {
                Some(arr.remove(idx))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Replays ordered variable patch operations onto a live variable map (best-effort; see
/// [`try_apply_global_variable_ops`] for strict fallible replay).
pub fn apply_global_variable_ops(root: &mut Map<String, Value>, ops: &[GlobalVariableOp]) {
    for op in ops {
        match op {
            GlobalVariableOp::Set { key, value } => {
                set_dot_path_value(root, key, value.clone());
            }
            GlobalVariableOp::Delete { key } => {
                delete_dot_path_value(root, key);
            }
        }
    }
}

/// Strictly replays ordered variable patch operations onto a live variable map, returning an
/// error on any depth, array index, or array growth limit violation instead of silently dropping
/// the mutation (P1-R7-09).
pub fn try_apply_global_variable_ops(
    root: &mut Map<String, Value>,
    ops: &[GlobalVariableOp],
) -> Result<(), DomainError> {
    for op in ops {
        match op {
            GlobalVariableOp::Set { key, value } => {
                try_set_dot_path_value(root, key, value.clone())?;
            }
            GlobalVariableOp::Delete { key } => {
                delete_dot_path_value(root, key);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn apply_global_variable_ops_preserves_disjoint_concurrent_keys() {
        let mut live: Map<String, Value> =
            serde_json::from_value(json!({ "a": 0, "b": 1, "nested": { "keep": true, "old": 1 } }))
                .expect("map");
        apply_global_variable_ops(
            &mut live,
            &[
                GlobalVariableOp::Set {
                    key: "a".to_string(),
                    value: json!(2),
                },
                GlobalVariableOp::Set {
                    key: "nested.added".to_string(),
                    value: json!("ok"),
                },
                GlobalVariableOp::Delete {
                    key: "nested.old".to_string(),
                },
            ],
        );
        assert_eq!(
            Value::Object(live),
            json!({ "a": 2, "b": 1, "nested": { "keep": true, "added": "ok" } })
        );

        let mut arr_root: Map<String, Value> =
            serde_json::from_value(json!({ "items": [{ "hp": 10 }, { "hp": 20 }] })).unwrap();
        set_dot_path_value(&mut arr_root, "items[1].hp", json!(99));
        assert_eq!(
            get_dot_path_value(&arr_root, "items[0].hp"),
            Some(&json!(10))
        );
        assert_eq!(
            get_dot_path_value(&arr_root, "items[1].hp"),
            Some(&json!(99))
        );
        assert_eq!(
            delete_dot_path_value(&mut arr_root, "items[0].hp"),
            Some(json!(10))
        );
        assert_eq!(get_dot_path_value(&arr_root, "items[0].hp"), None);
    }

    #[test]
    fn rejects_excessive_path_depth_and_unbounded_array_index() {
        let mut root: Map<String, Value> = serde_json::from_value(json!({ "items": [1] })).unwrap();
        assert!(try_set_dot_path_value(&mut root, "items[999999999]", json!(1)).is_err());
        assert!(try_set_dot_path_value(&mut root, "items[500]", json!(1)).is_err());
        assert_eq!(root["items"].as_array().unwrap().len(), 1);

        let deep_path = (0..40)
            .map(|i| format!("k{i}"))
            .collect::<Vec<_>>()
            .join(".");
        assert!(try_set_dot_path_value(&mut root, &deep_path, json!(true)).is_err());

        // Safe in-bounds array growth still succeeds.
        assert!(try_set_dot_path_value(&mut root, "items[2]", json!(9)).is_ok());
        assert_eq!(root["items"], json!([1, null, 9]));
    }
}
