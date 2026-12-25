use std::collections::HashMap;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Map, Value};

use crate::errors::DomainError;
use crate::json_document::JsonDocument;

/// Represents different types of presets based on API source
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PresetType {
    /// OpenAI presets
    OpenAI,
    /// Reasoning templates
    Reasoning,
}

impl PresetType {
    pub const ALL: &'static [Self] = &[Self::OpenAI, Self::Reasoning];

    /// Get the file extension for this preset type
    pub fn extension(&self) -> &'static str {
        ".json"
    }

    /// Get the directory name for this preset type
    pub fn directory_name(&self) -> &'static str {
        match self {
            PresetType::OpenAI => "OpenAI Settings",
            PresetType::Reasoning => "reasoning",
        }
    }

    /// Convert from API ID string to PresetType
    pub fn from_api_id(api_id: &str) -> Option<Self> {
        match api_id {
            "openai" => Some(PresetType::OpenAI),
            "reasoning" => Some(PresetType::Reasoning),
            _ => None,
        }
    }

    /// Convert to API ID string
    pub fn to_api_id(&self) -> &'static str {
        match self {
            PresetType::OpenAI => "openai",
            PresetType::Reasoning => "reasoning",
        }
    }
}

impl fmt::Display for PresetType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_api_id())
    }
}

/// Strongly typed projection of a SillyTavern OpenAI Chat Completion preset.
/// Used read-only by `ContextCompilerService`; preset writes continue through `JsonDocument`
/// so all unknown keys and formatting remain lossless.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PresetDocument {
    #[serde(default, deserialize_with = "deserialize_string_or_default")]
    pub name: String,
    #[serde(default)]
    pub chat_completion_source: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_f64")]
    pub temperature: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_opt_f64")]
    pub top_p: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_opt_i64")]
    pub top_k: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_opt_f64")]
    pub frequency_penalty: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_opt_f64")]
    pub presence_penalty: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_opt_f64")]
    pub repetition_penalty: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_opt_f64")]
    pub min_p: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_opt_f64")]
    pub top_a: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_opt_positive_usize")]
    pub openai_max_context: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_opt_positive_usize")]
    pub openai_max_tokens: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_opt_i64")]
    pub seed: Option<i64>,
    #[serde(default)]
    pub stream_openai: Option<bool>,
    #[serde(default)]
    pub custom_prompt_post_processing: Option<String>,
    #[serde(default)]
    pub wi_format: Option<String>,
    #[serde(default)]
    pub scenario_format: Option<String>,
    #[serde(default)]
    pub personality_format: Option<String>,
    #[serde(default)]
    pub impersonation_prompt: Option<String>,
    #[serde(default)]
    pub new_chat_prompt: Option<String>,
    #[serde(default)]
    pub new_group_chat_prompt: Option<String>,
    #[serde(default)]
    pub continue_nudge_prompt: Option<String>,
    #[serde(default)]
    pub group_nudge_prompt: Option<String>,
    #[serde(default)]
    pub assistant_prefill: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_i32")]
    pub names_behavior: Option<i32>,
    #[serde(default)]
    pub wrap_in_quotes: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_vec_skip_nulls")]
    pub prompts: Vec<PresetPromptEntry>,
    #[serde(default, deserialize_with = "deserialize_vec_skip_nulls")]
    pub prompt_order: Vec<PresetPromptOrderGroup>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PresetPromptEntry {
    #[serde(default, deserialize_with = "deserialize_string_or_default")]
    pub identifier: String,
    #[serde(default, deserialize_with = "deserialize_string_or_default")]
    pub name: String,
    #[serde(
        default = "default_system_role",
        deserialize_with = "deserialize_system_role"
    )]
    pub role: String,
    #[serde(default, deserialize_with = "deserialize_string_or_default")]
    pub content: String,
    #[serde(default, deserialize_with = "deserialize_bool_or_false")]
    pub system_prompt: bool,
    #[serde(default, deserialize_with = "deserialize_bool_or_false")]
    pub marker: bool,
    #[serde(default, deserialize_with = "deserialize_i32_or_zero")]
    pub injection_position: i32,
    #[serde(
        default = "default_injection_depth",
        deserialize_with = "deserialize_injection_depth"
    )]
    pub injection_depth: i32,
    #[serde(
        default = "default_injection_order",
        deserialize_with = "deserialize_injection_order"
    )]
    pub injection_order: i32,
    #[serde(default, deserialize_with = "deserialize_bool_or_false")]
    pub forbid_overrides: bool,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_vec_skip_nulls")]
    pub injection_trigger: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<Value>,
}

pub const PROMPT_ROLE_TOOL_DEFINITION: &str = "tool_definition";
pub const INJECTION_POSITION_RELATIVE: i32 = 0;
pub const INJECTION_POSITION_IN_CHAT: i32 = 1;
pub const INJECTION_POSITION_ATTACH_EXISTING: i32 = 2;

/// Partitioned enabled preset prompt entries preserving SillyTavern ordering and injection semantics.
#[derive(Debug, Default)]
pub struct PresetPromptPartitions<'a> {
    /// Enabled `role == "tool_definition"` entries (compiled to tool declarations, never messages).
    pub tool_definitions: Vec<&'a PresetPromptEntry>,
    /// Relative entries (`injection_position == 0`) ordered before `chatHistory`.
    pub static_prefix: Vec<&'a PresetPromptEntry>,
    /// In-chat entries (`injection_position == 1`) injected at `injection_depth`.
    pub in_chat: Vec<&'a PresetPromptEntry>,
    /// Relative entries (`injection_position == 0`) ordered after `chatHistory`.
    pub ephemeral_tail: Vec<&'a PresetPromptEntry>,
    /// Attach-existing entries (`injection_position == 2`), validated against forbidden `fields`.
    pub attach_existing: Vec<&'a PresetPromptEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PresetPromptOrderGroup {
    #[serde(default, deserialize_with = "deserialize_i64_or_default")]
    pub character_id: i64,
    #[serde(default, deserialize_with = "deserialize_vec_skip_nulls")]
    pub order: Vec<PresetPromptOrderEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PresetPromptOrderEntry {
    #[serde(default, deserialize_with = "deserialize_string_or_default")]
    pub identifier: String,
    #[serde(
        default = "default_true",
        deserialize_with = "deserialize_bool_or_true"
    )]
    pub enabled: bool,
}

fn default_system_role() -> String {
    "system".to_string()
}

fn default_injection_depth() -> i32 {
    4
}

fn default_injection_order() -> i32 {
    100
}

fn default_true() -> bool {
    true
}

fn deserialize_string_or_default<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

fn deserialize_system_role<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_else(default_system_role))
}

fn deserialize_bool_or_false<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(false))
}

fn deserialize_bool_or_true<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(true))
}

fn parse_integral_i64(value: &Value) -> Result<Option<i64>, String> {
    let min_i64_f64 = i64::MIN as f64;
    let max_i64_exclusive_f64 = -min_i64_f64;

    let parse_integral_f64 = |f: f64| -> Result<i64, String> {
        if f.is_finite() && f.fract() == 0.0 && (min_i64_f64..max_i64_exclusive_f64).contains(&f) {
            Ok(f as i64)
        } else {
            Err(format!("expected integral number in i64 range, got {f}"))
        }
    };

    match value {
        Value::Null => Ok(None),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Some(i))
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u)
                    .map(Some)
                    .map_err(|_| format!("integer out of i64 range: {u}"))
            } else if let Some(f) = n.as_f64() {
                parse_integral_f64(f).map(Some)
            } else {
                Err(format!("invalid numeric value: {n}"))
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if let Ok(i) = trimmed.parse::<i64>() {
                return Ok(Some(i));
            }
            if let Ok(f) = trimmed.parse::<f64>() {
                return parse_integral_f64(f).map(Some);
            }
            Err(format!("expected integer or numeric string, got {s:?}"))
        }
        other => Err(format!("expected integer, got {other}")),
    }
}

fn deserialize_opt_positive_usize<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    match parse_integral_i64(&value).map_err(de::Error::custom)? {
        Some(i) if i > 0 => usize::try_from(i)
            .map(Some)
            .map_err(|_| de::Error::custom(format!("integer out of usize range: {i}"))),
        _ => Ok(None),
    }
}

fn deserialize_opt_i64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    parse_integral_i64(&value).map_err(de::Error::custom)
}

fn deserialize_opt_i32<'de, D>(deserializer: D) -> Result<Option<i32>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    match parse_integral_i64(&value).map_err(de::Error::custom)? {
        Some(i) => i32::try_from(i)
            .map(Some)
            .map_err(|_| de::Error::custom(format!("integer out of i32 range: {i}"))),
        None => Ok(None),
    }
}

fn deserialize_i32_or<'de, D>(deserializer: D, default: i32) -> Result<i32, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    match parse_integral_i64(&value).map_err(de::Error::custom)? {
        Some(i) => i32::try_from(i)
            .map_err(|_| de::Error::custom(format!("integer out of i32 range: {i}"))),
        None => Ok(default),
    }
}

fn deserialize_i32_or_zero<'de, D>(deserializer: D) -> Result<i32, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_i32_or(deserializer, 0)
}

fn deserialize_injection_depth<'de, D>(deserializer: D) -> Result<i32, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_i32_or(deserializer, default_injection_depth())
}

fn deserialize_injection_order<'de, D>(deserializer: D) -> Result<i32, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_i32_or(deserializer, default_injection_order())
}

fn deserialize_i64_or_default<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(parse_integral_i64(&value)
        .map_err(de::Error::custom)?
        .unwrap_or_default())
}

fn deserialize_opt_f64<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::Null => Ok(None),
        Value::Number(n) => {
            let Some(f) = n.as_f64() else {
                return Err(de::Error::custom(format!("invalid float value: {n}")));
            };
            if f.is_finite() {
                Ok(Some(f))
            } else {
                Err(de::Error::custom(format!("non-finite float value: {f}")))
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            match trimmed.parse::<f64>() {
                Ok(f) if f.is_finite() => Ok(Some(f)),
                _ => Err(de::Error::custom(format!(
                    "expected finite number or numeric string, got {s:?}"
                ))),
            }
        }
        other => Err(de::Error::custom(format!("expected number, got {other}"))),
    }
}

fn deserialize_vec_skip_nulls<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    let items = Option::<Vec<Option<T>>>::deserialize(deserializer)?;
    Ok(items.unwrap_or_default().into_iter().flatten().collect())
}

/// Built-in ST markers that are placed dynamically rather than emitted as raw static text.
const BUILTIN_DYNAMIC_MARKERS: &[&str] = &[
    "chatHistory",
    "worldInfoBefore",
    "worldInfoAfter",
    "dialogueExamples",
    "charDescription",
    "charPersonality",
    "scenario",
    "personaDescription",
];

impl PresetDocument {
    pub fn from_json_document(doc: &JsonDocument) -> Result<Self, DomainError> {
        let value: Value = serde_json::from_slice(&doc.to_vec()).map_err(|error| {
            DomainError::InvalidData(format!("Preset JSON could not be projected: {error}"))
        })?;
        Self::from_value(&value)
    }

    pub fn from_value(value: &Value) -> Result<Self, DomainError> {
        if !value.is_object() {
            return Err(DomainError::InvalidData(
                "Preset document must be a JSON object".into(),
            ));
        }
        serde_json::from_value(value.clone()).map_err(|error| {
            DomainError::InvalidData(format!("Invalid OpenAI preset structure: {error}"))
        })
    }

    /// Resolves the enabled prompt entries in the canonical ST order (preferring
    /// global dummy character `100001`, falling back to the last order group or raw `prompts`).
    pub fn ordered_enabled_prompts(&self) -> Vec<&PresetPromptEntry> {
        let by_id: HashMap<&str, &PresetPromptEntry> = self
            .prompts
            .iter()
            .map(|p| (p.identifier.as_str(), p))
            .collect();

        let active_order = self
            .prompt_order
            .iter()
            .find(|group| group.character_id == 100001)
            .or_else(|| self.prompt_order.last());

        if let Some(group) = active_order {
            let mut result = Vec::with_capacity(group.order.len());
            for item in &group.order {
                if !item.enabled {
                    continue;
                }
                if let Some(entry) = by_id.get(item.identifier.as_str()) {
                    result.push(*entry);
                }
            }
            return result;
        }

        self.prompts
            .iter()
            .filter(|entry| entry.enabled.unwrap_or(true))
            .collect()
    }

    /// Partitions enabled non-marker prompt entries into tool definitions, static prefix,
    /// in-chat depth injections, ephemeral tail, and attach-existing entries without dropping
    /// empty-content entries that carry custom `fields`, tool roles, or override targets.
    pub fn partition_prompt_entries(&self) -> PresetPromptPartitions<'_> {
        let ordered = self.ordered_enabled_prompts();
        let mut seen_chat_history = false;
        let mut partitions = PresetPromptPartitions::default();

        for entry in ordered {
            if entry.identifier == "chatHistory" {
                seen_chat_history = true;
                continue;
            }
            if entry.marker || BUILTIN_DYNAMIC_MARKERS.contains(&entry.identifier.as_str()) {
                continue;
            }
            if entry.role.eq_ignore_ascii_case(PROMPT_ROLE_TOOL_DEFINITION) {
                partitions.tool_definitions.push(entry);
                continue;
            }
            match entry.injection_position {
                INJECTION_POSITION_IN_CHAT => partitions.in_chat.push(entry),
                INJECTION_POSITION_ATTACH_EXISTING => partitions.attach_existing.push(entry),
                _ if seen_chat_history => partitions.ephemeral_tail.push(entry),
                _ => partitions.static_prefix.push(entry),
            }
        }
        partitions
    }

    /// Splits enabled non-marker prompt entries into:
    /// - `static_prefix`: entries ordered before `chatHistory` (frozen in Segment 1 for KV Cache)
    /// - `ephemeral_tail`: entries ordered after `chatHistory` or marked `injection_position == 1` (Segment 3)
    pub fn split_prompt_segments(&self) -> (Vec<&PresetPromptEntry>, Vec<&PresetPromptEntry>) {
        let ordered = self.ordered_enabled_prompts();
        let mut seen_chat_history = false;
        let mut static_prefix = Vec::new();
        let mut ephemeral_tail = Vec::new();

        for entry in ordered {
            if entry.identifier == "chatHistory" {
                seen_chat_history = true;
                continue;
            }
            if entry.marker || BUILTIN_DYNAMIC_MARKERS.contains(&entry.identifier.as_str()) {
                continue;
            }
            if entry.role.eq_ignore_ascii_case(PROMPT_ROLE_TOOL_DEFINITION) {
                continue;
            }
            if entry.content.trim().is_empty() && entry.fields.as_ref().is_none_or(Value::is_null) {
                continue;
            }
            if seen_chat_history || entry.injection_position == INJECTION_POSITION_IN_CHAT {
                ephemeral_tail.push(entry);
            } else {
                static_prefix.push(entry);
            }
        }
        (static_prefix, ephemeral_tail)
    }

    /// Projects standard Chat Completion generation parameters into a flat JSON map.
    pub fn generation_parameters_map(&self) -> Map<String, Value> {
        let mut map = Map::new();
        if let Some(source) = &self.chat_completion_source {
            map.insert(
                "chat_completion_source".into(),
                Value::String(source.clone()),
            );
        }
        if let Some(model) = &self.model {
            map.insert("model".into(), Value::String(model.clone()));
        }
        if let Some(v) = self.temperature {
            map.insert("temperature".into(), Value::from(v));
        }
        if let Some(v) = self.top_p {
            map.insert("top_p".into(), Value::from(v));
        }
        if let Some(v) = self.top_k {
            map.insert("top_k".into(), Value::from(v));
        }
        if let Some(v) = self.frequency_penalty {
            map.insert("frequency_penalty".into(), Value::from(v));
        }
        if let Some(v) = self.presence_penalty {
            map.insert("presence_penalty".into(), Value::from(v));
        }
        if let Some(v) = self.repetition_penalty {
            map.insert("repetition_penalty".into(), Value::from(v));
        }
        if let Some(v) = self.min_p {
            map.insert("min_p".into(), Value::from(v));
        }
        if let Some(v) = self.top_a {
            map.insert("top_a".into(), Value::from(v));
        }
        if let Some(v) = self.openai_max_tokens {
            map.insert("max_tokens".into(), Value::from(v as u64));
        }
        if let Some(v) = self.seed
            && v >= 0
        {
            map.insert("seed".into(), Value::from(v));
        }
        if let Some(v) = &self.custom_prompt_post_processing {
            map.insert(
                "custom_prompt_post_processing".into(),
                Value::String(v.clone()),
            );
        }
        map
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{PresetDocument, PresetType};

    #[test]
    fn preset_type_supports_only_openai_and_reasoning() {
        assert_eq!(
            PresetType::ALL,
            [PresetType::OpenAI, PresetType::Reasoning].as_slice()
        );
        assert_eq!(PresetType::from_api_id("openai"), Some(PresetType::OpenAI));
        assert_eq!(
            PresetType::from_api_id("reasoning"),
            Some(PresetType::Reasoning)
        );
        assert_eq!(PresetType::OpenAI.to_api_id(), "openai");
        assert_eq!(PresetType::Reasoning.to_api_id(), "reasoning");
        assert_eq!(PresetType::OpenAI.directory_name(), "OpenAI Settings");
        assert_eq!(PresetType::Reasoning.directory_name(), "reasoning");

        for legacy in [
            "kobold",
            "koboldhorde",
            "novel",
            "textgenerationwebui",
            "instruct",
            "context",
            "sysprompt",
        ] {
            assert_eq!(PresetType::from_api_id(legacy), None, "{legacy}");
        }
    }

    #[test]
    fn preset_document_tolerates_real_world_sillytavern_quirks() {
        let raw: serde_json::Value = serde_json::from_str(
            r#"{
                "name": null,
                "chat_completion_source": null,
                "model": null,
                "temperature": "1.0",
                "top_p": "",
                "top_k": 40.0,
                "frequency_penalty": 0.0,
                "presence_penalty": null,
                "repetition_penalty": "1.15",
                "min_p": "0.05",
                "top_a": "",
                "openai_max_context": 128000.0,
                "openai_max_tokens": "4096",
                "seed": "-1",
                "stream_openai": null,
                "custom_prompt_post_processing": null,
                "wi_format": null,
                "scenario_format": null,
                "personality_format": null,
                "impersonation_prompt": null,
                "new_chat_prompt": null,
                "new_group_chat_prompt": null,
                "continue_nudge_prompt": null,
                "group_nudge_prompt": null,
                "assistant_prefill": null,
                "names_behavior": "2",
                "wrap_in_quotes": null,
                "prompts": [
                    null,
                    {
                        "identifier": "main",
                        "name": null,
                        "role": null,
                        "content": null,
                        "system_prompt": null,
                        "marker": null,
                        "injection_position": null,
                        "injection_depth": null,
                        "injection_order": null,
                        "forbid_overrides": null,
                        "enabled": null,
                        "injection_trigger": [null, "normal", null, "continue"]
                    },
                    {
                        "identifier": null,
                        "name": "Numeric Coercion",
                        "role": "user",
                        "content": "hello",
                        "injection_position": "1",
                        "injection_depth": 6.0,
                        "injection_order": "50.0",
                        "injection_trigger": null
                    }
                ],
                "prompt_order": [
                    null,
                    {
                        "character_id": "100001",
                        "order": [
                            null,
                            { "identifier": "main", "enabled": null },
                            { "identifier": null, "enabled": false }
                        ]
                    },
                    {
                        "character_id": 100000.0,
                        "order": null
                    }
                ],
                "unknown_passthrough": { "kept": true }
            }"#,
        )
        .expect("valid JSON test fixture");

        let doc = PresetDocument::from_value(&raw).expect("real-world ST preset must deserialize");
        assert_eq!(doc.name, "");
        assert_eq!(doc.chat_completion_source, None);
        assert_eq!(doc.model, None);
        assert_eq!(doc.temperature, Some(1.0));
        assert_eq!(doc.top_p, None);
        assert_eq!(doc.top_k, Some(40));
        assert_eq!(doc.frequency_penalty, Some(0.0));
        assert_eq!(doc.presence_penalty, None);
        assert_eq!(doc.repetition_penalty, Some(1.15));
        assert_eq!(doc.min_p, Some(0.05));
        assert_eq!(doc.top_a, None);
        assert_eq!(doc.openai_max_context, Some(128_000));
        assert_eq!(doc.openai_max_tokens, Some(4_096));
        assert_eq!(doc.seed, Some(-1));
        assert_eq!(doc.stream_openai, None);
        assert_eq!(doc.names_behavior, Some(2));
        assert_eq!(doc.wrap_in_quotes, None);
        assert_eq!(
            doc.extra.get("unknown_passthrough"),
            Some(&json!({ "kept": true }))
        );

        assert_eq!(doc.prompts.len(), 2);
        let first = &doc.prompts[0];
        assert_eq!(first.identifier, "main");
        assert_eq!(first.name, "");
        assert_eq!(first.role, "system");
        assert_eq!(first.content, "");
        assert!(!first.system_prompt);
        assert!(!first.marker);
        assert_eq!(first.injection_position, 0);
        assert_eq!(first.injection_depth, 4);
        assert_eq!(first.injection_order, 100);
        assert!(!first.forbid_overrides);
        assert_eq!(first.enabled, None);
        assert_eq!(first.injection_trigger, vec!["normal", "continue"]);

        let second = &doc.prompts[1];
        assert_eq!(second.identifier, "");
        assert_eq!(second.injection_position, 1);
        assert_eq!(second.injection_depth, 6);
        assert_eq!(second.injection_order, 50);
        assert!(second.injection_trigger.is_empty());

        assert_eq!(doc.prompt_order.len(), 2);
        assert_eq!(doc.prompt_order[0].character_id, 100001);
        assert_eq!(doc.prompt_order[0].order.len(), 2);
        assert_eq!(doc.prompt_order[0].order[0].identifier, "main");
        assert!(doc.prompt_order[0].order[0].enabled);
        assert_eq!(doc.prompt_order[0].order[1].identifier, "");
        assert!(!doc.prompt_order[0].order[1].enabled);
        assert_eq!(doc.prompt_order[1].character_id, 100000);
        assert!(doc.prompt_order[1].order.is_empty());
    }

    #[test]
    fn preset_document_treats_non_positive_or_empty_limits_and_null_collections_as_none_or_empty() {
        for (ctx, tok) in [
            (json!(-1), json!(-50)),
            (json!(0), json!(0.0)),
            (json!("-1"), json!("0")),
            (json!(""), json!(null)),
            (json!(null), json!("   ")),
        ] {
            let doc = PresetDocument::from_value(&json!({
                "openai_max_context": ctx,
                "openai_max_tokens": tok,
                "top_k": "",
                "seed": null,
                "names_behavior": "",
                "prompts": null,
                "prompt_order": null
            }))
            .expect("non-positive/empty limits and null collections must deserialize");
            assert_eq!(doc.openai_max_context, None);
            assert_eq!(doc.openai_max_tokens, None);
            assert_eq!(doc.top_k, None);
            assert_eq!(doc.seed, None);
            assert_eq!(doc.names_behavior, None);
            assert!(doc.prompts.is_empty());
            assert!(doc.prompt_order.is_empty());
        }
    }

    #[test]
    fn preset_document_rejects_non_object_roots_and_corrupt_structures() {
        for root in [
            json!(null),
            json!([]),
            json!("preset"),
            json!(42),
            json!(true),
        ] {
            let err =
                PresetDocument::from_value(&root).expect_err("non-object root must be rejected");
            assert!(err.to_string().contains("JSON object"), "{err}");
        }

        for malformed in [
            json!({ "prompts": "not-an-array" }),
            json!({ "prompt_order": "not-an-array" }),
            json!({ "temperature": "NaN" }),
            json!({ "temperature": "not-a-number" }),
            json!({ "openai_max_context": "invalid" }),
            json!({ "openai_max_context": 12.5 }),
            json!({ "prompt_order": [{ "character_id": "not-a-number", "order": [] }] }),
            json!({ "prompt_order": [{ "character_id": 100001.5, "order": [] }] }),
        ] {
            assert!(
                PresetDocument::from_value(&malformed).is_err(),
                "expected malformed preset to fail: {malformed}"
            );
        }
    }
}
