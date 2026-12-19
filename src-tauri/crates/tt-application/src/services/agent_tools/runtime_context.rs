use serde_json::{Map, Value, json};

use crate::errors::ApplicationError;

/// Projects host-captured run facts into an engine-agnostic JSON context for workspace shell JS.
pub(crate) fn build_script_context_json(
    prompt_snapshot: &Value,
) -> Result<Value, ApplicationError> {
    let entries = prompt_snapshot
        .get("worldInfoActivation")
        .and_then(|batch| batch.get("entries"))
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_script_context("worldInfoActivation.entries must be an array"))?;
    let world_info_entries = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| normalize_world_info_entry(index, entry))
        .collect::<Result<Vec<_>, ApplicationError>>()?;

    let frozen = prompt_snapshot
        .get("frozenRunInputSnapshot")
        .map(|value| {
            value
                .as_object()
                .ok_or_else(|| invalid_script_context("frozenRunInputSnapshot must be an object"))
        })
        .transpose()?;
    let variables = frozen
        .and_then(|frozen| frozen.get("variables"))
        .map(|variables| {
            let variables = variables
                .as_object()
                .ok_or_else(|| invalid_script_context("variables must be an object"))?;
            let local = variables
                .get("local")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid_script_context("variables.local must be an object"))?;
            let global = variables
                .get("global")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid_script_context("variables.global must be an object"))?;
            Ok::<Value, ApplicationError>(json!({ "local": local, "global": global }))
        })
        .transpose()?
        .unwrap_or_else(|| json!({ "local": {}, "global": {} }));

    let empty_macro_context = Map::new();
    let macro_context = frozen
        .and_then(|frozen| frozen.get("macroContext"))
        .map(|value| {
            value
                .as_object()
                .ok_or_else(|| invalid_script_context("macroContext must be an object"))
        })
        .transpose()?
        .unwrap_or(&empty_macro_context);

    Ok(json!({
        "worldInfo": { "entries": world_info_entries },
        "variables": variables,
        "macro": macro_context,
    }))
}

fn normalize_world_info_entry(index: usize, entry: &Value) -> Result<Value, ApplicationError> {
    let obj = entry.as_object().ok_or_else(|| {
        invalid_script_context(&format!(
            "worldInfoActivation.entries[{index}] must be an object"
        ))
    })?;
    let world = obj.get("world").and_then(Value::as_str).unwrap_or("");
    let uid = match obj.get("uid") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    let ref_id = if world.is_empty() || uid.is_empty() {
        format!("worldinfo:activated#{index}")
    } else {
        format!("worldinfo:{world}#{uid}")
    };
    let content = obj.get("content").and_then(Value::as_str).ok_or_else(|| {
        invalid_script_context(&format!(
            "worldInfoActivation.entries[{index}].content must be a string"
        ))
    })?;
    Ok(json!({
        "uid": uid,
        "ref": ref_id,
        "content": content,
        "constant": obj.get("constant").and_then(Value::as_bool).unwrap_or(false),
        "world": world,
        "position": obj.get("position").and_then(Value::as_str),
        "displayName": obj.get("displayName").and_then(Value::as_str),
    }))
}

fn invalid_script_context(message: &str) -> ApplicationError {
    ApplicationError::ValidationError(format!("agent.invalid_script_context: {message}"))
}
