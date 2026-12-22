use std::collections::HashMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::errors::DomainError;
use crate::json_document::JsonDocument;

/// Represents different types of presets based on API source
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PresetType {
    /// Kobold AI presets (includes KoboldHorde)
    Kobold,
    /// Novel AI presets
    Novel,
    /// OpenAI presets
    OpenAI,
    /// Text Generation WebUI presets
    TextGen,
    /// Instruct templates
    Instruct,
    /// Context templates
    Context,
    /// System prompt templates
    SysPrompt,
    /// Reasoning templates
    Reasoning,
}

impl PresetType {
    /// Get the file extension for this preset type
    pub fn extension(&self) -> &'static str {
        ".json"
    }

    /// Get the directory name for this preset type
    pub fn directory_name(&self) -> &'static str {
        match self {
            PresetType::Kobold => "KoboldAI Settings",
            PresetType::Novel => "NovelAI Settings",
            PresetType::OpenAI => "OpenAI Settings",
            PresetType::TextGen => "TextGen Settings",
            PresetType::Instruct => "instruct",
            PresetType::Context => "context",
            PresetType::SysPrompt => "sysprompt",
            PresetType::Reasoning => "reasoning",
        }
    }

    /// Convert from API ID string to PresetType
    pub fn from_api_id(api_id: &str) -> Option<Self> {
        match api_id {
            "kobold" | "koboldhorde" => Some(PresetType::Kobold),
            "novel" => Some(PresetType::Novel),
            "openai" => Some(PresetType::OpenAI),
            "textgenerationwebui" => Some(PresetType::TextGen),
            "instruct" => Some(PresetType::Instruct),
            "context" => Some(PresetType::Context),
            "sysprompt" => Some(PresetType::SysPrompt),
            "reasoning" => Some(PresetType::Reasoning),
            _ => None,
        }
    }

    /// Convert to API ID string
    pub fn to_api_id(&self) -> &'static str {
        match self {
            PresetType::Kobold => "kobold",
            PresetType::Novel => "novel",
            PresetType::OpenAI => "openai",
            PresetType::TextGen => "textgenerationwebui",
            PresetType::Instruct => "instruct",
            PresetType::Context => "context",
            PresetType::SysPrompt => "sysprompt",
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
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub chat_completion_source: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub top_p: Option<f64>,
    #[serde(default)]
    pub top_k: Option<i64>,
    #[serde(default)]
    pub frequency_penalty: Option<f64>,
    #[serde(default)]
    pub presence_penalty: Option<f64>,
    #[serde(default)]
    pub repetition_penalty: Option<f64>,
    #[serde(default)]
    pub min_p: Option<f64>,
    #[serde(default)]
    pub top_a: Option<f64>,
    #[serde(default)]
    pub openai_max_context: Option<usize>,
    #[serde(default)]
    pub openai_max_tokens: Option<usize>,
    #[serde(default)]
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
    #[serde(default)]
    pub names_behavior: Option<i32>,
    #[serde(default)]
    pub wrap_in_quotes: Option<bool>,
    #[serde(default)]
    pub prompts: Vec<PresetPromptEntry>,
    #[serde(default)]
    pub prompt_order: Vec<PresetPromptOrderGroup>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PresetPromptEntry {
    pub identifier: String,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_system_role")]
    pub role: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub system_prompt: bool,
    #[serde(default)]
    pub marker: bool,
    #[serde(default)]
    pub injection_position: i32,
    #[serde(default = "default_injection_depth")]
    pub injection_depth: i32,
    #[serde(default = "default_injection_order")]
    pub injection_order: i32,
    #[serde(default)]
    pub forbid_overrides: bool,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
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
    pub character_id: i64,
    #[serde(default)]
    pub order: Vec<PresetPromptOrderEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PresetPromptOrderEntry {
    pub identifier: String,
    #[serde(default = "default_true")]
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
