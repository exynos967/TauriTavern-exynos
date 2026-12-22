//! Canonical LLM request/response IR shared across application, HTTP provider adapters,
//! and readable request/response inspection logs.
//!
//! Having one canonical representation eliminates ad-hoc OpenAI-shape JSON assembly
//! across `agent_model_gateway`, `chat_completion_service`, `tt-adapter-llm-http`,
//! and `llm_api_logs::readable`.

use std::collections::BTreeSet;

use serde_json::{Map, Number, Value, json};
use tt_domain::models::agent::AgentModelRole;
use tt_domain::models::tool::ToolArguments;

use crate::observability::UsageViewDto;

/// Canonical message role independent of wire dialect naming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanonicalRole {
    System,
    Developer,
    User,
    Assistant,
    Tool,
}

impl CanonicalRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Developer => "developer",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }

    pub fn parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "system" => Some(Self::System),
            "developer" => Some(Self::Developer),
            "user" => Some(Self::User),
            "assistant" => Some(Self::Assistant),
            "tool" | "function" => Some(Self::Tool),
            _ => None,
        }
    }
}

impl From<AgentModelRole> for CanonicalRole {
    fn from(role: AgentModelRole) -> Self {
        match role {
            AgentModelRole::System => Self::System,
            AgentModelRole::Developer => Self::Developer,
            AgentModelRole::User => Self::User,
            AgentModelRole::Assistant => Self::Assistant,
            AgentModelRole::Tool => Self::Tool,
        }
    }
}

/// Canonical content part inside a message.
///
/// `Raw` preserves non-text parts (images, audio, video) as well as text objects
/// that carry extra metadata such as `cache_control`.
#[derive(Debug, Clone, PartialEq)]
pub enum CanonicalContentPart {
    Text(String),
    Raw(Value),
}

impl CanonicalContentPart {
    /// Decode one OpenAI-format content array item losslessly.
    pub fn from_openai_value(item: Value) -> Self {
        if let Value::Object(object) = &item
            && object.len() == 2
            && object.get("type").and_then(Value::as_str) == Some("text")
            && let Some(Value::String(text)) = object.get("text")
        {
            return Self::Text(text.clone());
        }
        Self::Raw(item)
    }

    pub fn into_openai_value(self) -> Value {
        match self {
            Self::Text(text) => json!({ "type": "text", "text": text }),
            Self::Raw(value) => value,
        }
    }

    /// Encode canonical content parts into OpenAI-compatible `content` value.
    pub fn encode_openai_content(parts: Vec<Self>) -> Value {
        let mut iter = parts.into_iter();
        let Some(first) = iter.next() else {
            return Value::Null;
        };
        if iter.len() == 0
            && let Self::Text(text) = first
        {
            return Value::String(text);
        }
        let mut array = Vec::with_capacity(iter.len() + 1);
        array.push(first.into_openai_value());
        array.extend(iter.map(Self::into_openai_value));
        Value::Array(array)
    }

    /// Decode OpenAI-compatible `content` value into canonical content parts.
    pub fn decode_openai_content(content: Option<Value>) -> Result<Vec<Self>, &'static str> {
        match content {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::String(text)) => Ok(vec![Self::Text(text)]),
            Some(Value::Array(items)) => {
                Ok(items.into_iter().map(Self::from_openai_value).collect())
            }
            Some(_) => Err("content must be text or an array of content parts"),
        }
    }
}

/// Canonical function tool call shared by request encoders, payload builders, and readers.
#[derive(Debug, Clone, PartialEq)]
pub struct CanonicalToolCall {
    pub id: String,
    pub name: String,
    pub arguments: ToolArguments,
    pub signature: Option<String>,
    pub extra: Map<String, Value>,
}

impl CanonicalToolCall {
    /// Return a trimmed non-empty signature slice if present.
    pub fn trimmed_signature(&self) -> Option<&str> {
        self.signature
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    /// Promote a valid non-empty string `signature` out of `extra` into the strongly-typed
    /// `signature` field so callers never retain duplicate/shadow signature keys in `extra`.
    pub fn promote_signature_from_extra(&mut self) {
        let Some(raw_sig) = self.extra.get("signature") else {
            return;
        };
        match raw_sig {
            Value::String(text) if !text.trim().is_empty() => {
                let Some(Value::String(owned)) = self.extra.remove("signature") else {
                    return;
                };
                if self.signature.is_none() {
                    self.signature = Some(owned);
                }
            }
            Value::Null if self.signature.is_some() => {
                self.extra.remove("signature");
            }
            _ => {}
        }
    }

    /// Encode into an OpenAI-format `tool_calls` entry, preserving extra metadata fields.
    pub fn into_openai_value(self) -> Value {
        let mut object = Map::new();
        object.insert("id".to_string(), Value::String(self.id));
        object.insert("type".to_string(), Value::String("function".to_string()));
        object.insert(
            "function".to_string(),
            json!({
                "name": self.name,
                "arguments": self.arguments.encode_for_replay(),
            }),
        );
        if let Some(signature) = self.signature {
            object.insert("signature".to_string(), Value::String(signature));
        }
        object.extend(self.extra);
        Value::Object(object)
    }

    /// Strictly decode one OpenAI-format tool call, splitting structural keys from passthrough fields.
    pub fn from_openai_value_strict(item: Value, structure_keys: &[&str]) -> Result<Self, String> {
        let Value::Object(mut object) = item else {
            return Err("a tool call must be an object".to_string());
        };
        let mut structure: Map<String, Value> = structure_keys
            .iter()
            .filter_map(|key| object.remove(*key).map(|value| ((*key).to_string(), value)))
            .collect();

        let id = match structure.remove("id") {
            Some(Value::String(call_id)) if !call_id.is_empty() => call_id,
            _ => return Err("a tool call needs a string id".to_string()),
        };
        match structure.remove("type") {
            None => {}
            Some(Value::String(kind)) if kind == "function" => {}
            Some(_) => return Err("only function tool calls are supported".to_string()),
        }
        let Some(Value::Object(mut function)) = structure.remove("function") else {
            return Err("a tool call needs a function object".to_string());
        };
        let Some(Value::String(name)) = function.remove("name") else {
            return Err("a tool call needs a function name".to_string());
        };
        let arguments = ToolArguments::decode(function.remove("arguments").as_ref());
        if let Some(key) = function.keys().next() {
            return Err(format!(
                "a tool call function holds only name and arguments, not `{key}`"
            ));
        }
        let mut call = Self {
            id,
            name,
            arguments,
            signature: None,
            extra: object,
        };
        call.promote_signature_from_extra();
        Ok(call)
    }
}

/// Tolerant extractor for OpenAI-shape `tool_calls` (array or single object).
pub fn extract_openai_tool_calls(value: Option<&Value>) -> Vec<CanonicalToolCall> {
    let Some(value) = value else {
        return Vec::new();
    };

    let entries: Vec<&Value> = match value {
        Value::Array(items) => items.iter().collect(),
        Value::Object(_) => vec![value],
        _ => Vec::new(),
    };

    entries
        .into_iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let object = entry.as_object()?;
            let function = object.get("function").and_then(Value::as_object)?;
            let name = non_empty_str(function.get("name"))?.to_string();
            let id = non_empty_str(object.get("id"))
                .map(str::to_string)
                .unwrap_or_else(|| format!("tool_call_{index}"));
            let arguments =
                ToolArguments::decode(function.get("arguments").or_else(|| function.get("args")));
            let signature = non_empty_str(object.get("signature")).map(str::to_string);

            Some(CanonicalToolCall {
                id,
                name,
                arguments,
                signature,
                extra: Map::new(),
            })
        })
        .collect()
}

/// Shared hard bounds for `role == "tool"` canonical metadata across OpenAI and Claude wires.
pub const MAX_TOOL_RESULT_ERROR_CODE_BYTES: usize = 256;
pub const MAX_TOOL_RESULT_STRUCTURED_BYTES: usize = 64 * 1024;
pub const MAX_TOOL_RESULT_RESOURCE_REFS: usize = 64;
pub const MAX_TOOL_RESULT_RESOURCE_REF_BYTES: usize = 512;
pub const MAX_TOOL_RESULT_RESOURCE_REFS_TOTAL_BYTES: usize = 8 * 1024;

/// Validates and deduplicates `resource_refs` into a deterministic canonical sorted order,
/// enforcing shared count and UTF-8 byte bounds across all provider wire formats.
pub fn normalize_tool_result_resource_refs(refs: Vec<String>) -> Result<Vec<String>, String> {
    let mut deduped = BTreeSet::new();
    for (idx, raw) in refs.into_iter().enumerate() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(format!("`resource_refs[{idx}]` must be a non-empty string"));
        }
        if trimmed.len() > MAX_TOOL_RESULT_RESOURCE_REF_BYTES {
            return Err(format!(
                "`resource_refs[{idx}]` exceeds maximum length of {MAX_TOOL_RESULT_RESOURCE_REF_BYTES} bytes (got {} bytes)",
                trimmed.len()
            ));
        }
        deduped.insert(trimmed.to_owned());
    }
    if deduped.len() > MAX_TOOL_RESULT_RESOURCE_REFS {
        return Err(format!(
            "`resource_refs` exceeds maximum count of {MAX_TOOL_RESULT_RESOURCE_REFS} unique entries (got {})",
            deduped.len()
        ));
    }
    let total_bytes: usize = deduped.iter().map(String::len).sum();
    if total_bytes > MAX_TOOL_RESULT_RESOURCE_REFS_TOTAL_BYTES {
        return Err(format!(
            "`resource_refs` exceeds maximum total size of {MAX_TOOL_RESULT_RESOURCE_REFS_TOTAL_BYTES} bytes (got {total_bytes} bytes)"
        ));
    }
    Ok(deduped.into_iter().collect())
}

/// Structured error & audit metadata carried on a canonical `role == "tool"` message.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CanonicalToolResultMeta {
    pub is_error: bool,
    pub error_code: Option<String>,
    pub structured: Option<Value>,
    pub resource_refs: Vec<String>,
}

impl CanonicalToolResultMeta {
    pub fn is_empty(&self) -> bool {
        !self.is_error
            && self
                .error_code
                .as_deref()
                .is_none_or(|code| code.trim().is_empty())
            && self.structured.as_ref().is_none_or(Value::is_null)
            && self.resource_refs.is_empty()
    }

    /// Normalizes and validates tool result metadata against shared wire size/count bounds.
    pub fn normalize_and_validate(self) -> Result<Self, String> {
        let error_code = match self.error_code {
            None => None,
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    None
                } else if trimmed.len() > MAX_TOOL_RESULT_ERROR_CODE_BYTES {
                    return Err(format!(
                        "`error_code` exceeds maximum length of {MAX_TOOL_RESULT_ERROR_CODE_BYTES} bytes (got {} bytes)",
                        trimmed.len()
                    ));
                } else {
                    Some(trimmed.to_owned())
                }
            }
        };

        let structured = match self.structured {
            None | Some(Value::Null) => None,
            Some(val) => {
                let serialized = serde_json::to_string(&val)
                    .map_err(|err| format!("failed to serialize `structured`: {err}"))?;
                if serialized.len() > MAX_TOOL_RESULT_STRUCTURED_BYTES {
                    return Err(format!(
                        "`structured` exceeds maximum serialized size of {MAX_TOOL_RESULT_STRUCTURED_BYTES} bytes (got {} bytes)",
                        serialized.len()
                    ));
                }
                Some(val)
            }
        };

        let resource_refs = normalize_tool_result_resource_refs(self.resource_refs)?;

        Ok(Self {
            is_error: self.is_error,
            error_code,
            structured,
            resource_refs,
        })
    }
}

/// Canonical request message convertible losslessly to OpenAI wire shape.
#[derive(Debug, Clone, PartialEq)]
pub struct CanonicalMessage {
    pub role: CanonicalRole,
    pub name: Option<String>,
    pub parts: Vec<CanonicalContentPart>,
    /// Explicit wire `content` override (e.g., empty string on tool results, explicit `null`,
    /// empty `[]`, single plain-text array `[{"type":"text","text":"..."}]`, or text+media array).
    pub explicit_content: Option<Value>,
    /// True when decoded from an OpenAI JSON object that omitted the `"content"` key entirely
    /// (distinguishing absent `"content"` from explicit `"content": null` for lossless round-trip).
    pub content_omitted: bool,
    pub reasoning_content: Option<String>,
    pub tool_calls: Vec<CanonicalToolCall>,
    pub tool_call_id: Option<String>,
    pub tool_result: Option<CanonicalToolResultMeta>,
    pub native: Map<String, Value>,
    pub extra: Map<String, Value>,
}

impl CanonicalMessage {
    pub fn new(role: CanonicalRole) -> Self {
        Self {
            role,
            name: None,
            parts: Vec::new(),
            explicit_content: None,
            content_omitted: false,
            reasoning_content: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_result: None,
            native: Map::new(),
            extra: Map::new(),
        }
    }

    /// Promote canonical semantic fields (`name`, tool-result metadata on `Tool` messages,
    /// and tool-call `signature`s) out of passthrough `extra` maps into their strongly-typed
    /// IR fields, leaving malformed-type values in `extra` for downstream validation/passthrough.
    pub fn promote_extra_fields(&mut self) {
        match self.extra.get("name") {
            Some(Value::String(_)) => {
                if let Some(Value::String(name)) = self.extra.remove("name")
                    && self.name.is_none()
                {
                    self.name = Some(name);
                }
            }
            Some(Value::Null) => {
                self.extra.remove("name");
            }
            _ => {}
        }

        if self.role == CanonicalRole::Tool {
            let is_error = match self.extra.remove("is_error") {
                Some(Value::Bool(flag)) => flag,
                None | Some(Value::Null) => false,
                Some(other) => {
                    self.extra.insert("is_error".to_string(), other);
                    false
                }
            };
            let error_code = match self.extra.remove("error_code") {
                Some(Value::String(code)) => Some(code),
                None | Some(Value::Null) => None,
                Some(other) => {
                    self.extra.insert("error_code".to_string(), other);
                    None
                }
            };
            let structured = match self.extra.remove("structured") {
                None | Some(Value::Null) => None,
                Some(other) => Some(other),
            };
            let mut has_resource_refs = false;
            let resource_refs = match self.extra.remove("resource_refs") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(items)) if items.iter().all(Value::is_string) => {
                    has_resource_refs = !items.is_empty();
                    items
                        .into_iter()
                        .filter_map(|item| match item {
                            Value::String(text) => Some(text),
                            _ => None,
                        })
                        .collect()
                }
                Some(other) => {
                    self.extra.insert("resource_refs".to_string(), other);
                    Vec::new()
                }
            };

            if is_error || error_code.is_some() || structured.is_some() || has_resource_refs {
                match self.tool_result.as_mut() {
                    Some(existing) => {
                        existing.is_error |= is_error;
                        if existing.error_code.is_none() {
                            existing.error_code = error_code;
                        }
                        if existing.structured.is_none() {
                            existing.structured = structured;
                        }
                        if existing.resource_refs.is_empty() && has_resource_refs {
                            existing.resource_refs = resource_refs;
                        }
                    }
                    None => {
                        self.tool_result = Some(CanonicalToolResultMeta {
                            is_error,
                            error_code,
                            structured,
                            resource_refs,
                        });
                    }
                }
            }
        }

        for call in &mut self.tool_calls {
            call.promote_signature_from_extra();
        }
    }

    /// Losslessly decode one OpenAI-shape JSON message object into a [`CanonicalMessage`].
    ///
    /// Tolerates legacy/passthrough OpenAI shapes (defaulting missing/unrecognized roles
    /// to [`CanonicalRole::User`] and preserving any unrecognized or non-standard fields
    /// in `extra` / `explicit_content` so no metadata is silently lost).
    pub fn from_openai_value(value: Value) -> Result<Self, String> {
        let Value::Object(mut object) = value else {
            return Err("message must be an object".to_string());
        };

        let role = object
            .remove("role")
            .and_then(|raw| match raw {
                Value::String(role) => CanonicalRole::parse_str(&role),
                _ => None,
            })
            .unwrap_or(CanonicalRole::User);

        let tool_call_id = match object.remove("tool_call_id") {
            Some(Value::String(value)) => Some(value),
            None | Some(Value::Null) => None,
            Some(other) => {
                object.insert("tool_call_id".to_string(), other);
                None
            }
        };

        let reasoning_content = match object.remove("reasoning_content") {
            Some(Value::String(value)) => Some(value),
            None => None,
            Some(other) => {
                object.insert("reasoning_content".to_string(), other);
                None
            }
        };

        let (parts, explicit_content, content_omitted) = match object.remove("content") {
            None => (Vec::new(), None, true),
            Some(Value::Null) => (Vec::new(), Some(Value::Null), false),
            Some(Value::String(text)) => (vec![CanonicalContentPart::Text(text)], None, false),
            Some(Value::Array(items)) => {
                let decoded: Vec<CanonicalContentPart> = items
                    .iter()
                    .cloned()
                    .map(CanonicalContentPart::from_openai_value)
                    .collect();
                // Preserve explicit array wire shape whenever `encode_openai_content(decoded)`
                // would collapse it (`[]` -> `null`, or `[{"type":"text","text":"..."}]` -> `"..."`).
                let would_collapse = decoded.is_empty()
                    || matches!(decoded.as_slice(), [CanonicalContentPart::Text(_)]);
                let explicit = would_collapse.then_some(Value::Array(items));
                (decoded, explicit, false)
            }
            Some(other) => (Vec::new(), Some(other), false),
        };

        let tool_calls = match object.remove("tool_calls") {
            None | Some(Value::Null) => Vec::new(),
            Some(raw_calls) => {
                let calls = decode_openai_tool_calls_preserving_extra(&raw_calls);
                if calls.is_empty()
                    && !matches!(&raw_calls, Value::Array(items) if items.is_empty())
                {
                    object.insert("tool_calls".to_string(), raw_calls);
                }
                calls
            }
        };

        let native = match object.remove("native") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(map)) => map,
            Some(other) => {
                object.insert("native".to_string(), other);
                Map::new()
            }
        };

        let mut message = Self {
            role,
            name: None,
            parts,
            explicit_content,
            content_omitted,
            reasoning_content,
            tool_calls,
            tool_call_id,
            tool_result: None,
            native,
            extra: object,
        };
        message.promote_extra_fields();
        Ok(message)
    }

    pub fn trimmed_name(&self) -> Option<&str> {
        self.name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    pub fn trimmed_tool_call_id(&self) -> Option<&str> {
        self.tool_call_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    pub fn signature(&self) -> Option<&str> {
        non_empty_str(self.extra.get("signature"))
    }

    pub fn has_content(&self) -> bool {
        self.explicit_content.is_some() || !self.parts.is_empty() || !self.content_omitted
    }

    pub fn has_array_content(&self) -> bool {
        match &self.explicit_content {
            Some(Value::Array(_)) => true,
            Some(_) => false,
            None => {
                self.parts.len() > 1
                    || matches!(self.parts.first(), Some(CanonicalContentPart::Raw(_)))
            }
        }
    }

    pub fn is_empty_text_or_absent(&self) -> bool {
        match &self.explicit_content {
            Some(Value::Null) => true,
            Some(Value::String(text)) => text.is_empty(),
            Some(_) => false,
            None => match self.parts.as_slice() {
                [] => true,
                [CanonicalContentPart::Text(text)] => text.is_empty(),
                _ => false,
            },
        }
    }

    pub fn effective_content_value(&self) -> Value {
        self.explicit_content
            .clone()
            .unwrap_or_else(|| CanonicalContentPart::encode_openai_content(self.parts.clone()))
    }

    pub fn text_content(&self) -> String {
        if let Some(explicit) = &self.explicit_content {
            return match explicit {
                Value::String(text) => text.clone(),
                Value::Null => String::new(),
                Value::Array(items) => items
                    .iter()
                    .filter_map(|item| match item {
                        Value::String(text) => Some(text.as_str()),
                        Value::Object(obj) => obj
                            .get("text")
                            .or_else(|| obj.get("content"))
                            .and_then(Value::as_str),
                        _ => None,
                    })
                    .collect(),
                other => other.to_string(),
            };
        }

        let mut text = String::new();
        for part in &self.parts {
            match part {
                CanonicalContentPart::Text(fragment) => text.push_str(fragment),
                CanonicalContentPart::Raw(value) => match value {
                    Value::String(fragment) => text.push_str(fragment),
                    Value::Object(obj) => {
                        if let Some(fragment) = obj
                            .get("text")
                            .or_else(|| obj.get("content"))
                            .and_then(Value::as_str)
                        {
                            text.push_str(fragment);
                        }
                    }
                    _ => {}
                },
            }
        }
        text
    }

    pub fn into_openai_value(self) -> Value {
        let mut object = Map::new();
        object.insert(
            "role".to_string(),
            Value::String(self.role.as_str().to_string()),
        );
        if let Some(tool_call_id) = self.tool_call_id {
            object.insert("tool_call_id".to_string(), Value::String(tool_call_id));
        }
        if let Some(name) = self.name {
            object.insert("name".to_string(), Value::String(name));
        }
        if let Some(content) = self.explicit_content {
            object.insert("content".to_string(), content);
        } else if !self.parts.is_empty() || !self.content_omitted {
            object.insert(
                "content".to_string(),
                CanonicalContentPart::encode_openai_content(self.parts),
            );
        }

        if let Some(meta) = self.tool_result {
            if meta.is_error {
                object.insert("is_error".to_string(), Value::Bool(true));
            }
            if let Some(code) = meta
                .error_code
                .map(|c| c.trim().to_string())
                .filter(|c| !c.is_empty())
            {
                object.insert("error_code".to_string(), Value::String(code));
            }
            if let Some(structured) = meta.structured.filter(|value| !value.is_null()) {
                object.insert("structured".to_string(), structured);
            }
            if !meta.resource_refs.is_empty() {
                object.insert(
                    "resource_refs".to_string(),
                    Value::Array(meta.resource_refs.into_iter().map(Value::String).collect()),
                );
            }
        }

        if !self.tool_calls.is_empty() {
            object.insert(
                "tool_calls".to_string(),
                Value::Array(
                    self.tool_calls
                        .into_iter()
                        .map(CanonicalToolCall::into_openai_value)
                        .collect(),
                ),
            );
        }
        if !self.native.is_empty() {
            object.insert("native".to_string(), Value::Object(self.native));
        }
        if let Some(reasoning) = self.reasoning_content {
            object.insert("reasoning_content".to_string(), Value::String(reasoning));
        }
        object.extend(self.extra);
        Value::Object(object)
    }
}

/// Canonical function tool declaration.
#[derive(Debug, Clone, PartialEq)]
pub struct CanonicalToolDef {
    pub name: String,
    pub description: Option<String>,
    pub parameters: Option<Value>,
    pub extra: Map<String, Value>,
}

impl CanonicalToolDef {
    pub fn into_openai_value(self) -> Value {
        let mut function = Map::new();
        function.insert("name".to_string(), Value::String(self.name));
        if let Some(description) = self.description {
            function.insert("description".to_string(), Value::String(description));
        }
        if let Some(parameters) = self.parameters.filter(|value| !value.is_null()) {
            function.insert("parameters".to_string(), parameters);
        }
        function.extend(self.extra);
        json!({ "type": "function", "function": function })
    }
}

/// Canonical tool choice directive.
#[derive(Debug, Clone, PartialEq)]
pub enum CanonicalToolChoice {
    None,
    Auto,
    Required,
    Specific(String),
    Raw(Value),
}

impl CanonicalToolChoice {
    pub fn into_openai_value(self) -> Value {
        match self {
            Self::None => Value::String("none".to_string()),
            Self::Auto => Value::String("auto".to_string()),
            Self::Required => Value::String("required".to_string()),
            Self::Specific(name) => json!({
                "type": "function",
                "function": { "name": name },
            }),
            Self::Raw(value) => value,
        }
    }
}

fn decode_openai_tool_calls_preserving_extra(value: &Value) -> Vec<CanonicalToolCall> {
    let entries: Vec<&Value> = match value {
        Value::Array(items) => items.iter().collect(),
        Value::Object(_) => vec![value],
        _ => Vec::new(),
    };

    entries
        .into_iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let object = entry.as_object()?;
            let function = object.get("function").and_then(Value::as_object)?;
            let name = non_empty_str(function.get("name"))?.to_string();
            let id = non_empty_str(object.get("id"))
                .map(str::to_string)
                .unwrap_or_else(|| format!("tool_call_{index}"));
            let arguments =
                ToolArguments::decode(function.get("arguments").or_else(|| function.get("args")));
            let signature = non_empty_str(object.get("signature")).map(str::to_string);
            let mut extra = Map::new();
            for (key, val) in object {
                if !matches!(key.as_str(), "id" | "type" | "function" | "signature") {
                    extra.insert(key.clone(), val.clone());
                }
            }

            Some(CanonicalToolCall {
                id,
                name,
                arguments,
                signature,
                extra,
            })
        })
        .collect()
}

/// Isolate TT extension fields (`native` and `signature`) on strongly-typed
/// [`CanonicalMessage`] slices so provider formats never receive another format's
/// native state or unsupported signatures.
pub fn filter_canonical_messages_extensions(
    messages: &mut [CanonicalMessage],
    native_key: Option<&str>,
    keep_signatures: bool,
) -> Result<(), String> {
    for message in messages.iter_mut() {
        if let Some(extra_native) = message.extra.remove("native") {
            match extra_native {
                Value::Null => {}
                Value::Object(extra_map) => {
                    for (key, value) in extra_map {
                        message.native.entry(key).or_insert(value);
                    }
                }
                _ => {
                    return Err(
                        "chat_completion.invalid_native: message `native` must be an object keyed by API format"
                            .to_string(),
                    );
                }
            }
        }
        message
            .native
            .retain(|key, _| Some(key.as_str()) == native_key);

        if !keep_signatures {
            message.extra.remove("signature");
            for call in &mut message.tool_calls {
                call.signature = None;
                call.extra.remove("signature");
            }
        }
    }
    Ok(())
}

/// Isolate TT extension fields (`native` and `signature`) on an OpenAI-shape `messages`
/// array so provider formats never receive another format's native state or unsupported signatures.
pub fn filter_openai_messages_extensions(
    messages: &mut [Value],
    native_key: Option<&str>,
    keep_signatures: bool,
) -> Result<(), String> {
    for message in messages.iter_mut().filter_map(Value::as_object_mut) {
        let mut native = match message.remove("native") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(native)) => native,
            Some(_) => {
                return Err(
                    "chat_completion.invalid_native: message `native` must be an object keyed by API format"
                        .to_string(),
                );
            }
        };
        native.retain(|key, _| Some(key.as_str()) == native_key);
        if !native.is_empty() {
            message.insert("native".to_string(), Value::Object(native));
        }

        if !keep_signatures {
            message.remove("signature");
            if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
                for call in calls.iter_mut().filter_map(Value::as_object_mut) {
                    call.remove("signature");
                }
            }
        }
    }
    Ok(())
}

/// Canonical tool call emitted by a model response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalToolCallOutput {
    pub id: String,
    pub name: String,
    pub arguments: String,
    pub signature: Option<String>,
}

impl CanonicalToolCallOutput {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: impl Into<String>,
        signature: Option<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
            signature,
        }
    }

    pub fn into_openai_value(self) -> Value {
        let mut tool_call = json!({
            "id": self.id,
            "type": "function",
            "function": {
                "name": self.name,
                "arguments": self.arguments,
            }
        });
        if let Some(signature) = self.signature
            && let Some(object) = tool_call.as_object_mut()
        {
            object.insert("signature".to_string(), Value::String(signature));
        }
        tool_call
    }
}

/// Canonical token usage normalized across providers.
#[derive(Debug, Clone, PartialEq)]
pub struct CanonicalChatUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub cached_prompt_tokens: Option<Value>,
}

impl CanonicalChatUsage {
    pub fn new(
        prompt_tokens: u64,
        completion_tokens: u64,
        total_tokens: Option<u64>,
        cached_prompt_tokens: Option<Value>,
    ) -> Self {
        Self {
            prompt_tokens,
            completion_tokens,
            total_tokens: total_tokens.unwrap_or(prompt_tokens + completion_tokens),
            cached_prompt_tokens,
        }
    }

    pub fn into_openai_value(self) -> Value {
        let mut usage = json!({
            "prompt_tokens": self.prompt_tokens,
            "completion_tokens": self.completion_tokens,
            "total_tokens": self.total_tokens,
        });
        if let Some(cached) = self.cached_prompt_tokens {
            usage["prompt_tokens_details"] = json!({ "cached_tokens": cached });
        }
        usage
    }
}

/// Canonical non-streaming chat completion response convertible once into OpenAI wire shape.
#[derive(Debug, Clone, PartialEq)]
pub struct CanonicalChatResponse {
    pub id: Value,
    pub model: Value,
    pub content: String,
    pub reasoning_parts: Vec<String>,
    pub tool_calls: Vec<CanonicalToolCallOutput>,
    pub finish_reason: Value,
    pub usage: Option<Value>,
    pub native: Option<Value>,
    pub extra_root_fields: Map<String, Value>,
}

impl CanonicalChatResponse {
    pub fn into_openai_chat_json(self, created_unix: u64) -> Map<String, Value> {
        let mut message = Map::new();
        message.insert("role".to_string(), Value::String("assistant".to_string()));
        message.insert("content".to_string(), Value::String(self.content));
        if !self.reasoning_parts.is_empty() {
            message.insert(
                "reasoning_content".to_string(),
                Value::String(self.reasoning_parts.join("\n\n")),
            );
        }
        if !self.tool_calls.is_empty() {
            message.insert(
                "tool_calls".to_string(),
                Value::Array(
                    self.tool_calls
                        .into_iter()
                        .map(CanonicalToolCallOutput::into_openai_value)
                        .collect(),
                ),
            );
        }
        if let Some(native) = self.native {
            message.insert("native".to_string(), native);
        }

        let mut choice = Map::new();
        choice.insert("index".to_string(), Value::Number(Number::from(0)));
        choice.insert("message".to_string(), Value::Object(message));
        choice.insert("finish_reason".to_string(), self.finish_reason);

        let mut normalized = Map::new();
        normalized.insert("id".to_string(), self.id);
        normalized.insert(
            "object".to_string(),
            Value::String("chat.completion".to_string()),
        );
        normalized.insert(
            "created".to_string(),
            Value::Number(Number::from(created_unix)),
        );
        normalized.insert("model".to_string(), self.model);
        normalized.insert(
            "choices".to_string(),
            Value::Array(vec![Value::Object(choice)]),
        );
        if let Some(usage) = self.usage {
            normalized.insert("usage".to_string(), usage);
        }
        normalized.extend(self.extra_root_fields);
        normalized
    }
}

/// Return a trimmed non-empty string slice from an optional JSON value.
pub fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Convert raw tool arguments (string or JSON object/value) to OpenAI's string representation.
pub fn to_openai_arguments_string(value: Value) -> String {
    match value {
        Value::String(text) => text,
        other => other.to_string(),
    }
}

/// Decode tool arguments into `(parsed_json, raw_fallback_text)` for inspection views.
pub fn parse_tool_arguments_lossless(raw: Option<&Value>) -> (Value, Option<String>) {
    let Some(raw) = raw else {
        return (Value::Object(Map::new()), None);
    };
    match raw {
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(parsed) => (parsed, None),
            Err(_) => (Value::Null, Some(text.clone())),
        },
        other => (other.clone(), None),
    }
}

/// Extract canonical token usage summary from OpenAI, Anthropic, Cohere, or Gemini responses.
pub fn extract_usage_view(response: &Value) -> Option<UsageViewDto> {
    if let Some(usage) = response.get("usage").and_then(Value::as_object) {
        let count = |key: &str| usage.get(key).and_then(Value::as_u64);
        let detail = |object: &str, key: &str| {
            usage
                .get(object)
                .and_then(|details| details.get(key))
                .and_then(Value::as_u64)
        };
        let cohere = |key: &str| detail("tokens", key).or_else(|| detail("billed_units", key));
        let anthropic_input = [
            "input_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
        ]
        .into_iter()
        .filter_map(count)
        .reduce(|sum, tokens| sum + tokens);

        let parsed = UsageViewDto {
            input: count("prompt_tokens")
                .or(anthropic_input)
                .or_else(|| cohere("input_tokens")),
            cache_read: detail("prompt_tokens_details", "cached_tokens")
                .or_else(|| count("cache_read_input_tokens"))
                .or_else(|| count("cached_tokens")),
            output: count("completion_tokens")
                .or_else(|| count("output_tokens"))
                .or_else(|| cohere("output_tokens")),
            reasoning: detail("completion_tokens_details", "reasoning_tokens"),
        };
        if !parsed.is_empty() {
            return Some(parsed);
        }
    }
    if let Some(usage) = response.get("usageMetadata").and_then(Value::as_object) {
        let parsed = UsageViewDto {
            input: usage.get("promptTokenCount").and_then(Value::as_u64),
            cache_read: usage.get("cachedContentTokenCount").and_then(Value::as_u64),
            output: usage.get("candidatesTokenCount").and_then(Value::as_u64),
            reasoning: usage.get("thoughtsTokenCount").and_then(Value::as_u64),
        };
        if !parsed.is_empty() {
            return Some(parsed);
        }
    }
    None
}

/// Extract trimmed non-empty reasoning texts from provider-specific thinking/reasoning objects.
pub fn extract_reasoning_texts(object: &Map<String, Value>) -> Vec<String> {
    let mut texts = Vec::new();
    for key in ["text", "thinking", "summary_text", "content", "summary"] {
        if let Some(value) = object.get(key) {
            push_reasoning_texts(&mut texts, value, true, false);
        }
    }
    texts
}

/// Extract non-blank reasoning texts preserving original whitespace for inspection views.
pub fn extract_visible_reasoning_texts(object: &Map<String, Value>) -> Vec<String> {
    let mut texts = Vec::new();
    for key in [
        "reasoning_content",
        "text",
        "thinking",
        "summary_text",
        "content",
        "summary",
    ] {
        if let Some(value) = object.get(key) {
            push_reasoning_texts(&mut texts, value, false, true);
        }
    }
    texts
}

/// Extract non-blank reasoning texts from an arbitrary JSON value preserving original whitespace.
pub fn extract_visible_reasoning_value(value: &Value) -> Vec<String> {
    let mut texts = Vec::new();
    push_reasoning_texts(&mut texts, value, false, true);
    texts
}

fn push_reasoning_texts(
    texts: &mut Vec<String>,
    value: &Value,
    trim_output: bool,
    include_extended_keys: bool,
) {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                texts.push(if trim_output {
                    trimmed.to_string()
                } else {
                    text.clone()
                });
            }
        }
        Value::Array(items) => {
            for item in items {
                push_reasoning_texts(texts, item, trim_output, include_extended_keys);
            }
        }
        Value::Object(object) => {
            let keys: &[&str] = if include_extended_keys {
                &[
                    "reasoning_content",
                    "text",
                    "thinking",
                    "summary_text",
                    "content",
                    "summary",
                ]
            } else {
                &["text", "thinking", "summary_text", "content"]
            };
            for key in keys {
                if let Some(value) = object.get(*key) {
                    push_reasoning_texts(texts, value, trim_output, include_extended_keys);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, Value, json};

    use super::{
        CanonicalChatResponse, CanonicalChatUsage, CanonicalContentPart, CanonicalMessage,
        CanonicalRole, CanonicalToolCallOutput, CanonicalToolResultMeta,
        filter_canonical_messages_extensions, filter_openai_messages_extensions,
    };

    #[test]
    fn content_part_preserves_extra_fields_on_text_objects() {
        let plain = CanonicalContentPart::from_openai_value(json!({
            "type": "text",
            "text": "hello"
        }));
        assert_eq!(plain, CanonicalContentPart::Text("hello".to_string()));
        assert_eq!(
            CanonicalContentPart::encode_openai_content(vec![plain]),
            json!("hello")
        );

        let cached = json!({
            "type": "text",
            "text": "hello",
            "cache_control": { "type": "ephemeral" }
        });
        let decoded = CanonicalContentPart::from_openai_value(cached.clone());
        assert_eq!(decoded, CanonicalContentPart::Raw(cached.clone()));
        assert_eq!(
            CanonicalContentPart::encode_openai_content(vec![decoded]),
            json!([cached])
        );
    }

    #[test]
    fn filter_extensions_isolates_native_key_and_signatures() {
        let mut messages = vec![json!({
            "role": "assistant",
            "signature": "msg-sig",
            "native": {
                "claude": { "content": [] },
                "gemini": { "content": {} }
            },
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "signature": "call-sig",
                "function": { "name": "weather", "arguments": "{}" }
            }]
        })];

        filter_openai_messages_extensions(&mut messages, Some("claude"), false).unwrap();
        assert_eq!(
            messages[0]["native"],
            json!({ "claude": { "content": [] } })
        );
        assert!(messages[0].get("signature").is_none());
        assert!(messages[0]["tool_calls"][0].get("signature").is_none());

        let mut invalid = vec![json!({ "role": "assistant", "native": "bad" })];
        let error = filter_openai_messages_extensions(&mut invalid, Some("claude"), false)
            .expect_err("non-object native must fail");
        assert!(error.contains("chat_completion.invalid_native"));
    }

    #[test]
    fn canonical_message_from_openai_value_roundtrips_all_fields() {
        let assistant_json = json!({
            "role": "assistant",
            "name": "narrator",
            "content": [
                { "type": "text", "text": "Checking weather" },
                { "type": "text", "text": "Cached", "cache_control": { "type": "ephemeral" } },
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } }
            ],
            "reasoning_content": "Thinking step",
            "signature": "msg-sig",
            "custom_flag": true,
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": { "name": "weather", "arguments": "{\"city\":\"Paris\"}" },
                "signature": "call-sig",
                "extra_content": { "google": { "thought_signature": "ts" } }
            }],
            "native": {
                "claude": { "content": [{ "type": "text", "text": "native" }] }
            }
        });

        let decoded = CanonicalMessage::from_openai_value(assistant_json.clone()).unwrap();
        assert_eq!(decoded.role, CanonicalRole::Assistant);
        assert_eq!(decoded.trimmed_name(), Some("narrator"));
        assert_eq!(decoded.reasoning_content.as_deref(), Some("Thinking step"));
        assert_eq!(decoded.signature(), Some("msg-sig"));
        assert_eq!(decoded.extra.get("custom_flag"), Some(&json!(true)));
        assert_eq!(decoded.tool_calls.len(), 1);
        assert_eq!(decoded.tool_calls[0].id, "call_1");
        assert_eq!(decoded.tool_calls[0].name, "weather");
        assert_eq!(decoded.tool_calls[0].signature.as_deref(), Some("call-sig"));
        assert_eq!(
            decoded.tool_calls[0].extra.get("extra_content"),
            Some(&json!({ "google": { "thought_signature": "ts" } }))
        );
        assert!(decoded.native.contains_key("claude"));
        assert!(decoded.has_array_content());
        assert_eq!(decoded.text_content(), "Checking weatherCached");
        assert_eq!(decoded.into_openai_value(), assistant_json);

        let tool_json = json!({
            "role": "tool",
            "tool_call_id": "call_1",
            "name": "weather",
            "content": "Timed out",
            "is_error": true,
            "error_code": "tool.timeout",
            "structured": { "retryable": true },
            "resource_refs": ["doc:1", "log:2"]
        });
        let tool_decoded = CanonicalMessage::from_openai_value(tool_json.clone()).unwrap();
        assert_eq!(tool_decoded.role, CanonicalRole::Tool);
        assert_eq!(tool_decoded.trimmed_tool_call_id(), Some("call_1"));
        assert_eq!(
            tool_decoded.tool_result,
            Some(CanonicalToolResultMeta {
                is_error: true,
                error_code: Some("tool.timeout".to_string()),
                structured: Some(json!({ "retryable": true })),
                resource_refs: vec!["doc:1".to_string(), "log:2".to_string()],
            })
        );
        assert_eq!(tool_decoded.into_openai_value(), tool_json);

        let explicit_obj = json!({
            "role": "user",
            "content": { "type": "audio_url", "audio_url": { "url": "data:audio/wav;base64,AA==" } }
        });
        let explicit_decoded = CanonicalMessage::from_openai_value(explicit_obj.clone()).unwrap();
        assert_eq!(
            explicit_decoded.explicit_content,
            Some(explicit_obj["content"].clone())
        );
        assert_eq!(explicit_decoded.into_openai_value(), explicit_obj);

        assert!(CanonicalMessage::from_openai_value(json!("not-an-object")).is_err());
    }

    #[test]
    fn canonical_message_from_openai_value_preserves_explicit_content_shapes_losslessly() {
        let empty_array = json!({
            "role": "tool",
            "tool_call_id": "call_empty_arr",
            "content": []
        });
        let decoded_empty_array = CanonicalMessage::from_openai_value(empty_array.clone()).unwrap();
        assert!(decoded_empty_array.has_content());
        assert!(decoded_empty_array.has_array_content());
        assert!(!decoded_empty_array.is_empty_text_or_absent());
        assert_eq!(decoded_empty_array.into_openai_value(), empty_array);

        let single_text_array = json!({
            "role": "tool",
            "tool_call_id": "call_single_text",
            "content": [{ "type": "text", "text": "abc" }]
        });
        let decoded_single_text =
            CanonicalMessage::from_openai_value(single_text_array.clone()).unwrap();
        assert!(decoded_single_text.has_content());
        assert!(decoded_single_text.has_array_content());
        assert!(!decoded_single_text.is_empty_text_or_absent());
        assert_eq!(decoded_single_text.text_content(), "abc");
        assert_eq!(decoded_single_text.into_openai_value(), single_text_array);

        let explicit_null = json!({
            "role": "assistant",
            "content": null
        });
        let decoded_null = CanonicalMessage::from_openai_value(explicit_null.clone()).unwrap();
        assert!(decoded_null.has_content());
        assert!(!decoded_null.has_array_content());
        assert!(decoded_null.is_empty_text_or_absent());
        assert!(!decoded_null.content_omitted);
        assert_eq!(decoded_null.into_openai_value(), explicit_null);

        let omitted_content = json!({
            "role": "assistant"
        });
        let decoded_omitted = CanonicalMessage::from_openai_value(omitted_content.clone()).unwrap();
        assert!(!decoded_omitted.has_content());
        assert!(!decoded_omitted.has_array_content());
        assert!(decoded_omitted.is_empty_text_or_absent());
        assert!(decoded_omitted.content_omitted);
        assert_eq!(decoded_omitted.into_openai_value(), omitted_content);

        // Default-constructed empty IR emits `"content": null` on JSON materialization,
        // so its `has_content()` and `is_empty_text_or_absent()` match the re-decoded value.
        let default_empty = CanonicalMessage::new(CanonicalRole::Assistant);
        assert!(default_empty.has_content());
        assert!(!default_empty.has_array_content());
        assert!(default_empty.is_empty_text_or_absent());
        let materialized = default_empty.clone().into_openai_value();
        assert_eq!(materialized, explicit_null);
        let redecoded = CanonicalMessage::from_openai_value(materialized).unwrap();
        assert_eq!(default_empty.has_content(), redecoded.has_content());
        assert_eq!(
            default_empty.is_empty_text_or_absent(),
            redecoded.is_empty_text_or_absent()
        );
    }

    #[test]
    fn canonical_message_promote_extra_fields_unifies_name_tool_result_and_tool_call_signature() {
        let mut assistant = CanonicalMessage::new(CanonicalRole::Assistant);
        assistant
            .extra
            .insert("name".to_string(), json!("Narrator"));
        assistant.extra.insert("custom".to_string(), json!(42));
        let mut call_extra = Map::new();
        call_extra.insert("signature".to_string(), json!("sig-from-extra"));
        call_extra.insert("extra_content".to_string(), json!({ "google": {} }));
        assistant.tool_calls.push(crate::llm_ir::CanonicalToolCall {
            id: "call_1".to_string(),
            name: "weather".to_string(),
            arguments: tt_domain::models::tool::ToolArguments::empty(),
            signature: None,
            extra: call_extra,
        });
        assistant.promote_extra_fields();
        assert_eq!(assistant.trimmed_name(), Some("Narrator"));
        assert!(!assistant.extra.contains_key("name"));
        assert_eq!(assistant.extra.get("custom"), Some(&json!(42)));
        assert_eq!(
            assistant.tool_calls[0].trimmed_signature(),
            Some("sig-from-extra")
        );
        assert!(!assistant.tool_calls[0].extra.contains_key("signature"));
        assert!(assistant.tool_calls[0].extra.contains_key("extra_content"));

        let mut tool = CanonicalMessage::new(CanonicalRole::Tool);
        tool.tool_call_id = Some("call_1".to_string());
        tool.extra.insert("is_error".to_string(), json!(true));
        tool.extra
            .insert("error_code".to_string(), json!("TIMEOUT"));
        tool.extra
            .insert("structured".to_string(), json!({ "retry": true }));
        tool.extra
            .insert("resource_refs".to_string(), json!(["resource:1"]));
        tool.promote_extra_fields();
        assert_eq!(
            tool.tool_result,
            Some(CanonicalToolResultMeta {
                is_error: true,
                error_code: Some("TIMEOUT".to_string()),
                structured: Some(json!({ "retry": true })),
                resource_refs: vec!["resource:1".to_string()],
            })
        );
        assert!(tool.extra.is_empty());

        // Malformed types remain in `extra` so downstream validators reject them cleanly.
        let mut invalid_tool = CanonicalMessage::new(CanonicalRole::Tool);
        invalid_tool
            .extra
            .insert("error_code".to_string(), json!(123));
        invalid_tool
            .extra
            .insert("resource_refs".to_string(), json!(["ok", 456]));
        invalid_tool.promote_extra_fields();
        assert!(invalid_tool.tool_result.is_none());
        assert_eq!(invalid_tool.extra.get("error_code"), Some(&json!(123)));
        assert_eq!(
            invalid_tool.extra.get("resource_refs"),
            Some(&json!(["ok", 456]))
        );
    }

    #[test]
    fn filter_canonical_messages_extensions_matches_openai_filter_parity() {
        let base_json = vec![json!({
            "role": "assistant",
            "content": "Checking",
            "signature": "msg-sig",
            "custom_field": "kept",
            "native": {
                "claude": { "content": [{ "type": "text", "text": "c" }] },
                "gemini": { "content": { "role": "model", "parts": [] } }
            },
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "signature": "call-sig",
                "function": { "name": "weather", "arguments": "{}" }
            }]
        })];

        for (native_key, keep_signatures) in [
            (Some("claude"), false),
            (Some("gemini"), true),
            (None, false),
            (None, true),
        ] {
            let mut openai_msgs = base_json.clone();
            filter_openai_messages_extensions(&mut openai_msgs, native_key, keep_signatures)
                .unwrap();

            let mut canonical_msgs: Vec<CanonicalMessage> = base_json
                .iter()
                .cloned()
                .map(CanonicalMessage::from_openai_value)
                .collect::<Result<_, _>>()
                .unwrap();
            filter_canonical_messages_extensions(&mut canonical_msgs, native_key, keep_signatures)
                .unwrap();

            let reencoded: Vec<Value> = canonical_msgs
                .into_iter()
                .map(CanonicalMessage::into_openai_value)
                .collect();
            assert_eq!(
                reencoded, openai_msgs,
                "native_key={native_key:?} keep_signatures={keep_signatures}"
            );
        }

        // Non-object `native` preserved in `extra` fails with the exact same error code.
        let mut invalid = vec![
            CanonicalMessage::from_openai_value(json!({ "role": "assistant", "native": "bad" }))
                .unwrap(),
        ];
        let error = filter_canonical_messages_extensions(&mut invalid, Some("claude"), false)
            .expect_err("non-object native must fail");
        assert!(error.contains("chat_completion.invalid_native"));
    }

    #[test]
    fn canonical_chat_response_assembles_openai_envelope_with_usage_and_extra_root_fields() {
        let mut extra_root = Map::new();
        extra_root.insert("stop_reason".to_string(), json!("tool_use"));

        let response = CanonicalChatResponse {
            id: json!("resp_1"),
            model: json!("claude-sonnet-4-5"),
            content: "Checking".to_string(),
            reasoning_parts: vec!["Step 1".to_string(), "Step 2".to_string()],
            tool_calls: vec![CanonicalToolCallOutput::new(
                "call_1",
                "weather",
                "{\"city\":\"Tokyo\"}",
                Some("sig_1".to_string()),
            )],
            finish_reason: json!("tool_calls"),
            usage: Some(
                CanonicalChatUsage::new(100, 25, None, Some(json!(40))).into_openai_value(),
            ),
            native: Some(json!({ "claude": { "content": [] } })),
            extra_root_fields: extra_root,
        };

        let envelope = Value::Object(response.into_openai_chat_json(1_700_000_000));
        assert_eq!(envelope["object"], "chat.completion");
        assert_eq!(envelope["created"], 1_700_000_000);
        assert_eq!(envelope["stop_reason"], "tool_use");
        assert_eq!(envelope["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(
            envelope["choices"][0]["message"]["reasoning_content"],
            "Step 1\n\nStep 2"
        );
        assert_eq!(
            envelope["choices"][0]["message"]["tool_calls"][0]["signature"],
            "sig_1"
        );
        assert_eq!(
            envelope["usage"]["prompt_tokens_details"]["cached_tokens"],
            40
        );
        assert_eq!(envelope["usage"]["total_tokens"], 125);
    }
}
