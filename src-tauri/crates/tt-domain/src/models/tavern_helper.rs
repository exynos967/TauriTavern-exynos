use serde_json::{Map, Value};

/// Extracts the normalized `tavern_helper` section from an extensions object.
///
/// Supports both the modern object shape (`{ scripts, variables, ... }`) and the
/// community JS-Slash-Runner tuple-array shape (`[['scripts', ...], ['variables', ...]]`).
pub fn extract_tavern_helper_section(
    extensions: &Map<String, Value>,
) -> Option<Map<String, Value>> {
    let raw = extensions.get("tavern_helper")?;
    tavern_helper_value_to_map(raw)
}

pub fn tavern_helper_value_to_map(raw: &Value) -> Option<Map<String, Value>> {
    match raw {
        Value::Object(map) => Some(map.clone()),
        Value::Array(entries) => {
            let mut out = Map::new();
            for entry in entries {
                let Some(pair) = entry.as_array() else {
                    continue;
                };
                let Some(key) = pair.first().and_then(Value::as_str) else {
                    continue;
                };
                if let Some(val) = pair.get(1) {
                    out.insert(key.to_string(), val.clone());
                }
            }
            Some(out)
        }
        _ => None,
    }
}

/// Extracts character-scoped TavernHelper variables from `character.data.extensions`.
///
/// Checks `extensions.tavern_helper.variables` (object or tuple-array form),
/// historical typo `variales`, and legacy `TavernHelper_characterScriptVariables`.
pub fn extract_character_tavern_variables(extensions: &Map<String, Value>) -> Map<String, Value> {
    if let Some(section) = extract_tavern_helper_section(extensions)
        && let Some(vars) = section
            .get("variables")
            .or_else(|| section.get("variales"))
            .and_then(Value::as_object)
    {
        return vars.clone();
    }
    extensions
        .get("TavernHelper_characterScriptVariables")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// Writes character-scoped TavernHelper variables into a raw character card JSON value,
/// preserving existing `tavern_helper` fields (including `scripts`) while normalizing
/// tuple-array containers into the canonical object format.
pub fn write_character_tavern_variables(card_json: &mut Value, variables: Map<String, Value>) {
    let Some(root) = card_json.as_object_mut() else {
        return;
    };
    let data_entry = root
        .entry("data".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !data_entry.is_object() {
        *data_entry = Value::Object(Map::new());
    }
    let data_obj = data_entry.as_object_mut().expect("data object");
    let ext_entry = data_obj
        .entry("extensions".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !ext_entry.is_object() {
        *ext_entry = Value::Object(Map::new());
    }
    let ext_obj = ext_entry.as_object_mut().expect("extensions object");
    let mut section = extract_tavern_helper_section(ext_obj).unwrap_or_default();
    section.remove("variales");
    section.insert("variables".to_string(), Value::Object(variables));
    ext_obj.insert("tavern_helper".to_string(), Value::Object(section));
}

/// Extracts preset-scoped TavernHelper variables from a raw preset JSON map/value
/// (checks `extensions.tavern_helper.variables` and legacy typo `extensions.tavern_helper.variales`).
pub fn extract_preset_tavern_variables(preset_raw: &Map<String, Value>) -> Map<String, Value> {
    let Some(extensions) = preset_raw.get("extensions").and_then(Value::as_object) else {
        return Map::new();
    };
    let Some(section) = extract_tavern_helper_section(extensions) else {
        return Map::new();
    };
    section
        .get("variables")
        .or_else(|| section.get("variales"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// Writes preset-scoped TavernHelper variables into a raw preset JSON value,
/// preserving existing `extensions.tavern_helper` fields (such as `scripts`) and
/// normalizing the legacy `variales` typo into `variables`.
pub fn write_preset_tavern_variables(preset_raw: &mut Value, variables: Map<String, Value>) {
    let Some(root) = preset_raw.as_object_mut() else {
        return;
    };
    let ext_entry = root
        .entry("extensions".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !ext_entry.is_object() {
        *ext_entry = Value::Object(Map::new());
    }
    let ext_obj = ext_entry.as_object_mut().expect("extensions object");
    let mut section = extract_tavern_helper_section(ext_obj).unwrap_or_default();
    section.remove("variales");
    section.insert("variables".to_string(), Value::Object(variables));
    ext_obj.insert("tavern_helper".to_string(), Value::Object(section));
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn extracts_character_variables_from_object_tuple_and_legacy_shapes() {
        let obj_ext: Map<String, Value> = serde_json::from_value(json!({
            "tavern_helper": {
                "scripts": [],
                "variables": { "hp": 100, "mood": "calm" }
            }
        }))
        .unwrap();
        assert_eq!(
            extract_character_tavern_variables(&obj_ext).get("hp"),
            Some(&json!(100))
        );

        let tuple_ext: Map<String, Value> = serde_json::from_value(json!({
            "tavern_helper": [
                ["scripts", [{"name": "init"}]],
                ["variables", {"affection": 50}]
            ]
        }))
        .unwrap();
        assert_eq!(
            extract_character_tavern_variables(&tuple_ext).get("affection"),
            Some(&json!(50))
        );

        let legacy_ext: Map<String, Value> = serde_json::from_value(json!({
            "TavernHelper_characterScriptVariables": { "gold": 99 }
        }))
        .unwrap();
        assert_eq!(
            extract_character_tavern_variables(&legacy_ext).get("gold"),
            Some(&json!(99))
        );
    }

    #[test]
    fn extracts_and_writes_preset_variables_handling_legacy_variales_typo() {
        let mut preset = json!({
            "name": "RP Preset",
            "extensions": {
                "tavern_helper": {
                    "scripts": [{"id": "s1"}],
                    "variales": { "difficulty": "hard" }
                }
            }
        });
        assert_eq!(
            extract_preset_tavern_variables(preset.as_object().unwrap()).get("difficulty"),
            Some(&json!("hard"))
        );

        let next: Map<String, Value> =
            serde_json::from_value(json!({ "difficulty": "nightmare" })).unwrap();
        write_preset_tavern_variables(&mut preset, next);
        assert_eq!(
            preset.pointer("/extensions/tavern_helper/variables/difficulty"),
            Some(&json!("nightmare"))
        );
        assert!(
            preset
                .pointer("/extensions/tavern_helper/variales")
                .is_none()
        );
        assert_eq!(
            preset.pointer("/extensions/tavern_helper/scripts/0/id"),
            Some(&json!("s1"))
        );
    }

    #[test]
    fn write_character_variables_preserves_scripts_from_tuple_shape() {
        let mut card = json!({
            "name": "Alice",
            "data": {
                "extensions": {
                    "tavern_helper": [
                        ["scripts", [{"name": "hud"}]],
                        ["variables", {"old": 1}]
                    ]
                }
            }
        });
        let next: Map<String, Value> = serde_json::from_value(json!({ "updated": true })).unwrap();
        write_character_tavern_variables(&mut card, next);
        assert_eq!(
            card.pointer("/data/extensions/tavern_helper/variables/updated"),
            Some(&json!(true))
        );
        assert_eq!(
            card.pointer("/data/extensions/tavern_helper/scripts/0/name"),
            Some(&json!("hud"))
        );
    }
}
