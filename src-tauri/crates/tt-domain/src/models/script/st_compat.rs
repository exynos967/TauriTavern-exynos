use serde_json::{Map, Value, json};

use crate::models::script::{
    ScriptButton, ScriptExportPolicy, ScriptRecord, ScriptScopeKind, compute_script_sha256,
    normalize_script_owner,
};
use crate::models::tavern_helper::extract_tavern_helper_section;

/// Extracts TavernHelper script trees from a character card or preset `extensions` object.
///
/// Supports:
/// - `extensions.tavern_helper` object (`{ scripts: [...] }`)
/// - `extensions.tavern_helper` community tuple array (`[['scripts', [...]]]`)
/// - Legacy `extensions.TavernHelper_scripts` array
///
/// All imported scripts strictly start with `approved_sha256: None` so external code
/// can never auto-execute without explicit user SHA-256 confirmation.
pub fn extract_scripts_from_extensions(
    extensions: &Map<String, Value>,
    scope_kind: ScriptScopeKind,
    owner_id: &str,
    now_ms: i64,
) -> Vec<ScriptRecord> {
    let raw_scripts = extract_tavern_helper_section(extensions)
        .and_then(|section| section.get("scripts").cloned())
        .or_else(|| extensions.get("TavernHelper_scripts").cloned());
    let Some(Value::Array(items)) = raw_scripts else {
        return Vec::new();
    };
    let owner = normalize_script_owner(scope_kind, owner_id);
    let mut out = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();
    let mut order_counter = 0i64;
    collect_script_nodes(
        &items,
        scope_kind,
        &owner,
        None,
        now_ms,
        &mut order_counter,
        &mut seen_ids,
        &mut out,
    );
    crate::models::script::populate_effective_enabled(&mut out);
    out
}

#[allow(clippy::too_many_arguments)]
fn collect_script_nodes(
    items: &[Value],
    scope_kind: ScriptScopeKind,
    owner_id: &str,
    parent_id: Option<&str>,
    now_ms: i64,
    order_counter: &mut i64,
    seen_ids: &mut std::collections::HashSet<String>,
    out: &mut Vec<ScriptRecord>,
) {
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let node_type = obj
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("script")
            .to_ascii_lowercase();
        let display_order = *order_counter;
        *order_counter += 1;

        let base_id = obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                format!(
                    "{}:{}:{}",
                    scope_kind.as_db_str(),
                    if owner_id.is_empty() {
                        "global"
                    } else {
                        owner_id
                    },
                    display_order
                )
            });
        // Guarantee uniqueness within the same `(scope_kind, owner_id)` even for messy community cards.
        let mut unique_id = base_id.clone();
        let mut suffix = 1usize;
        while !seen_ids.insert(unique_id.clone()) {
            unique_id = format!("{base_id}__{suffix}");
            suffix += 1;
        }

        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        if node_type == "folder" {
            let folder_enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            out.push(ScriptRecord {
                id: unique_id.clone(),
                scope_kind,
                owner_id: owner_id.to_string(),
                parent_id: parent_id.map(ToOwned::to_owned),
                is_folder: true,
                name,
                enabled: folder_enabled,
                effective_enabled: folder_enabled,
                content: String::new(),
                content_sha256: compute_script_sha256(""),
                approved_sha256: None,
                info: obj
                    .get("info")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                button_enabled: false,
                buttons: Vec::new(),
                data: Map::new(),
                export_with: ScriptExportPolicy::default(),
                display_order,
                updated_at_ms: now_ms,
            });
            if let Some(children) = obj
                .get("scripts")
                .or_else(|| obj.get("value"))
                .and_then(Value::as_array)
            {
                collect_script_nodes(
                    children,
                    scope_kind,
                    owner_id,
                    Some(&unique_id),
                    now_ms,
                    order_counter,
                    seen_ids,
                    out,
                );
            }
            continue;
        }

        let content = obj
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let content_sha256 = compute_script_sha256(&content);
        let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let info = obj
            .get("info")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        let (button_enabled, buttons) = parse_button_config(obj.get("button"));
        let data = obj
            .get("data")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let export_with =
            parse_export_policy(obj.get("export_with").or_else(|| obj.get("exportWith")));

        out.push(ScriptRecord {
            id: unique_id,
            scope_kind,
            owner_id: owner_id.to_string(),
            parent_id: parent_id.map(ToOwned::to_owned),
            is_folder: false,
            name,
            enabled,
            effective_enabled: enabled,
            content,
            content_sha256,
            approved_sha256: None, // Imported external scripts MUST await explicit user approval.
            info,
            button_enabled,
            buttons,
            data,
            export_with,
            display_order,
            updated_at_ms: now_ms,
        });
    }
}

fn parse_button_config(raw: Option<&Value>) -> (bool, Vec<ScriptButton>) {
    let Some(obj) = raw.and_then(Value::as_object) else {
        return (true, Vec::new());
    };
    let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let buttons = obj
        .get("buttons")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let b = item.as_object()?;
                    let name = b.get("name").and_then(Value::as_str)?.trim();
                    if name.is_empty() {
                        return None;
                    }
                    let visible = b.get("visible").and_then(Value::as_bool).unwrap_or(true);
                    Some(ScriptButton {
                        name: name.to_string(),
                        visible,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    (enabled, buttons)
}

fn parse_export_policy(raw: Option<&Value>) -> ScriptExportPolicy {
    let Some(obj) = raw.and_then(Value::as_object) else {
        return ScriptExportPolicy::default();
    };
    ScriptExportPolicy {
        data: obj.get("data").and_then(Value::as_bool).unwrap_or(true),
        button: obj.get("button").and_then(Value::as_bool).unwrap_or(true),
    }
}

/// Serializes persisted scripts into the canonical JS-Slash-Runner `scripts` tree format,
/// strictly honoring each script's `export_with: { data, button }` privacy policy.
pub fn export_scripts_to_tavern_helper_value(records: &[ScriptRecord]) -> Value {
    fn build_level(records: &[ScriptRecord], parent: Option<&str>) -> Vec<Value> {
        let mut children: Vec<&ScriptRecord> = records
            .iter()
            .filter(|r| r.parent_id.as_deref() == parent)
            .collect();
        children.sort_by_key(|r| r.display_order);

        children
            .into_iter()
            .map(|rec| {
                if rec.is_folder {
                    json!({
                        "type": "folder",
                        "id": rec.id,
                        "name": rec.name,
                        "enabled": rec.enabled,
                        "info": rec.info,
                        "scripts": build_level(records, Some(&rec.id)),
                    })
                } else {
                    let exported_data = if rec.export_with.data {
                        Value::Object(rec.data.clone())
                    } else {
                        Value::Object(Map::new())
                    };
                    let exported_button = if rec.export_with.button {
                        json!({
                            "enabled": rec.button_enabled,
                            "buttons": rec.buttons,
                        })
                    } else {
                        json!({
                            "enabled": false,
                            "buttons": [],
                        })
                    };
                    json!({
                        "type": "script",
                        "id": rec.id,
                        "name": rec.name,
                        "enabled": rec.enabled,
                        "content": rec.content,
                        "info": rec.info,
                        "button": exported_button,
                        "data": exported_data,
                        "export_with": {
                            "data": rec.export_with.data,
                            "button": rec.export_with.button,
                        }
                    })
                }
            })
            .collect()
    }

    Value::Array(build_level(records, None))
}

/// Sanitizes an asset's `extensions` object for export by stripping legacy/tuple script duplicates
/// and embedding the authoritative privacy-filtered `scripts` tree into `extensions.tavern_helper`.
pub fn apply_exported_scripts_to_extensions(
    extensions: &mut Map<String, Value>,
    exported_scripts: &Value,
) {
    extensions.remove("TavernHelper_scripts");
    let mut section = extensions
        .get("tavern_helper")
        .and_then(crate::models::tavern_helper::tavern_helper_value_to_map)
        .unwrap_or_default();
    let has_scripts = exported_scripts
        .as_array()
        .is_some_and(|arr| !arr.is_empty());
    if has_scripts {
        section.insert("scripts".to_string(), exported_scripts.clone());
    } else {
        section.remove("scripts");
    }
    if section.is_empty() {
        extensions.remove("tavern_helper");
    } else {
        extensions.insert("tavern_helper".to_string(), Value::Object(section));
    }
}
