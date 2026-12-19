//! Canonical LLM request/response IR shared across application, HTTP provider adapters,
//! and readable request/response inspection logs.
//!
//! Having one canonical representation eliminates ad-hoc OpenAI-shape JSON assembly
//! across `agent_model_gateway`, `chat_completion_service`, `tt-adapter-provider-http`,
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
        let signature = non_empty_str(object.get("signature")).map(str::to_string);

        Ok(Self {
            id,
            name,
            arguments,
            signature,
            extra: object,
        })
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
    /// Explicit wire `content` override (e.g., empty string on tool results or explicit text+media array).
    pub explicit_content: Option<Value>,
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
            reasoning_content: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_result: None,
            native: Map::new(),
            extra: Map::new(),
        }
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
        let content = self
            .explicit_content
            .unwrap_or_else(|| CanonicalContentPart::encode_openai_content(self.parts));
        object.insert("content".to_string(), content);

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
        CanonicalChatResponse, CanonicalChatUsage, CanonicalContentPart, CanonicalToolCallOutput,
        filter_openai_messages_extensions,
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
