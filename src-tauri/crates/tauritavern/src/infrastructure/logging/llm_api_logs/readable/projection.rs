//! Canonical LLM IR → readable request/response inspection projection.
//!
//! Projects wire payloads (OpenAI, Claude, Gemini, Responses, Interactions, Cohere)
//! through shared `tt_contracts::llm_ir` extractors while preserving exact RFC 6901
//! JSON Pointer paths, cache breakpoints, and native-state byte counts for the
//! Request Inspector UI.

use serde_json::{Map, Value};
use tt_contracts::llm_ir::{
    extract_usage_view, extract_visible_reasoning_texts, extract_visible_reasoning_value,
    parse_tool_arguments_lossless,
};
use tt_contracts::observability::{
    MessageViewDto, ParameterViewDto, PartViewDto, RequestKindDto, RequestViewDto, ResponseViewDto,
    ToolViewDto,
};
use tt_ports::repositories::chat_completion_repository::{
    NATIVE_CLAUDE, NATIVE_GEMINI, NATIVE_GEMINI_INTERACTIONS, NATIVE_OPENAI_RESPONSES,
};

use super::text_completion::{project_text_candidates, project_text_request};
use super::wire::{data_url_media, parse_media_marker};

const SYSTEM_FIELD_CANDIDATES: [&str; 4] = [
    "system",
    "systemInstruction",
    "system_instruction",
    "instructions",
];
const TOOL_CHOICE_FIELD_CANDIDATES: [&str; 3] = ["tool_choice", "toolChoice", "toolConfig"];
const RESPONSE_ROLE: &str = "assistant";

pub fn project_request_view(kind: RequestKindDto, payload: &Value) -> RequestViewDto {
    if kind == RequestKindDto::Text {
        return project_text_request(payload);
    }

    let Some(root) = payload.as_object() else {
        return RequestViewDto {
            kind: RequestKindDto::Chat,
            http: None,
            system_field: None,
            system_path: None,
            system: Vec::new(),
            messages: Vec::new(),
            tools: Vec::new(),
            tool_choice: None,
            parameters: Vec::new(),
            prompt: None,
        };
    };

    let container_key = ["contents", "input", "messages"]
        .into_iter()
        .find(|key| root.contains_key(*key));

    let (system_field, system_path, system) = SYSTEM_FIELD_CANDIDATES
        .into_iter()
        .find_map(|key| {
            let value = root.get(key).filter(|value| !value.is_null())?;
            let path = pointer_push("", key);
            let parts = project_system_value(value, &path);
            Some((Some(key.to_string()), Some(path), parts))
        })
        .unwrap_or((None, None, Vec::new()));

    let has_tools_array = root.get("tools").is_some_and(Value::is_array);
    let tools = root
        .get("tools")
        .and_then(Value::as_array)
        .map(|items| project_tools(items, "/tools"))
        .unwrap_or_default();

    let tool_choice_key = TOOL_CHOICE_FIELD_CANDIDATES
        .into_iter()
        .find(|key| root.get(*key).is_some_and(|value| !value.is_null()));
    let tool_choice = tool_choice_key.and_then(|key| root.get(key).cloned());

    let messages = match container_key {
        Some("contents") => project_gemini_contents(root.get("contents"), "/contents"),
        Some("input") => project_input_items(root.get("input"), "/input"),
        Some("messages") => project_messages_array(root.get("messages"), "/messages"),
        _ => Vec::new(),
    };

    let parameters = root
        .iter()
        .filter(|(key, _)| {
            container_key != Some(key.as_str())
                && system_field.as_deref() != Some(key.as_str())
                && !(has_tools_array && key.as_str() == "tools")
                && tool_choice_key != Some(key.as_str())
        })
        .map(|(key, value)| ParameterViewDto {
            key: key.clone(),
            path: pointer_push("", key),
            value: value.clone(),
        })
        .collect();

    RequestViewDto {
        kind: RequestKindDto::Chat,
        http: None,
        system_field,
        system_path,
        system,
        messages,
        tools,
        tool_choice,
        parameters,
        prompt: None,
    }
}

pub fn project_response_view(
    kind: RequestKindDto,
    document: &Value,
    base_path: Option<&str>,
) -> ResponseViewDto {
    let (candidates, finish_reason) = match kind {
        RequestKindDto::Chat => project_chat_candidates(document, base_path),
        RequestKindDto::Text => project_text_candidates(document, base_path),
    };
    ResponseViewDto {
        candidates,
        finish_reason,
        usage: extract_usage_view(document),
        error: extract_response_error(document),
    }
}

fn project_chat_candidates(
    document: &Value,
    base_path: Option<&str>,
) -> (Vec<MessageViewDto>, Option<String>) {
    if let Some(choices) = document.get("choices").and_then(Value::as_array) {
        let choices_path = base_path.map(|base| pointer_push(base, "choices"));
        let candidates = choices
            .iter()
            .enumerate()
            .map(|(index, choice)| {
                let choice_path = choices_path
                    .as_deref()
                    .map(|base| pointer_index(base, index));
                if let Some(message) = choice.get("message").and_then(Value::as_object) {
                    let message_path = choice_path
                        .as_deref()
                        .map(|base| pointer_push(base, "message"));
                    project_response_message(message, message_path.as_deref())
                } else {
                    simple_message(
                        RESPONSE_ROLE,
                        choice_path.clone(),
                        vec![other_part("choice", choice, choice_path)],
                    )
                }
            })
            .collect();
        let finish_reason = choices
            .iter()
            .find_map(|choice| non_empty_str_val(choice.get("finish_reason")));
        return (candidates, finish_reason);
    }

    // Cohere's own non-streamed response keeps the message at the top level.
    if let Some(message) = document.get("message").and_then(Value::as_object) {
        let message_path = base_path.map(|base| pointer_push(base, "message"));
        let finish_reason = non_empty_str_val(document.get("finish_reason"));
        return (
            vec![project_response_message(message, message_path.as_deref())],
            finish_reason,
        );
    }

    let path = base_path.map(str::to_string);
    (
        vec![simple_message(
            RESPONSE_ROLE,
            path.clone(),
            vec![other_part("response", document, path)],
        )],
        None,
    )
}

/// A normalized response keeps the provider's own content under `native`; the OpenAI-shaped
/// fields beside it are a lossy projection of the same content, so exactly one of the two
/// is shown.
fn project_response_message(
    message: &Map<String, Value>,
    base_path: Option<&str>,
) -> MessageViewDto {
    let Some(native) = message.get("native").and_then(Value::as_object) else {
        return project_message_object(message, base_path, RESPONSE_ROLE);
    };

    let mut role = message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or(RESPONSE_ROLE)
        .to_string();
    let mut parts = Vec::new();
    for (provider, value) in native {
        let provider_path =
            base_path.map(|base| pointer_push(&pointer_push(base, "native"), provider));
        match provider.as_str() {
            NATIVE_CLAUDE => {
                let content_path = provider_path
                    .as_deref()
                    .map(|base| pointer_push(base, "content"));
                parts.extend(project_content_value(
                    value.get("content"),
                    content_path.as_deref(),
                ));
            }
            NATIVE_GEMINI => {
                if let Some(content) = value.get("content").and_then(Value::as_object) {
                    if let Some(content_role) = content.get("role").and_then(Value::as_str) {
                        role = content_role.to_string();
                    }
                    if let Some(gemini_parts) = content.get("parts").and_then(Value::as_array) {
                        let parts_path = provider_path
                            .as_deref()
                            .map(|base| pointer_push(&pointer_push(base, "content"), "parts"));
                        parts.extend(project_gemini_parts(gemini_parts, parts_path.as_deref()));
                    }
                }
            }
            NATIVE_OPENAI_RESPONSES => {
                parts.extend(native_item_parts(value, "output", provider_path.as_deref()));
            }
            NATIVE_GEMINI_INTERACTIONS => {
                parts.extend(native_item_parts(value, "steps", provider_path.as_deref()));
            }
            _ => parts.push(other_part(provider, value, provider_path)),
        }
    }
    MessageViewDto {
        role,
        name: None,
        path: base_path.map(str::to_string),
        parts,
    }
}

fn native_item_parts(native: &Value, key: &str, provider_path: Option<&str>) -> Vec<PartViewDto> {
    let Some(items) = native.get(key).and_then(Value::as_array) else {
        return Vec::new();
    };
    let items_path = provider_path.map(|base| pointer_push(base, key));
    project_responses_output_items(items, items_path.as_deref())
        .into_iter()
        .flat_map(|item| item.parts)
        .collect()
}

pub(super) fn pointer_push(base: &str, segment: &str) -> String {
    let mut out = String::with_capacity(base.len() + 1 + segment.len());
    out.push_str(base);
    out.push('/');
    for ch in segment.chars() {
        match ch {
            '~' => out.push_str("~0"),
            '/' => out.push_str("~1"),
            _ => out.push(ch),
        }
    }
    out
}

pub(super) fn pointer_index(base: &str, index: usize) -> String {
    format!("{base}/{index}")
}

fn project_system_value(value: &Value, base_path: &str) -> Vec<PartViewDto> {
    if let Some(parts) = value
        .as_object()
        .and_then(|obj| obj.get("parts"))
        .and_then(Value::as_array)
    {
        let parts_path = pointer_push(base_path, "parts");
        return project_gemini_parts(parts, Some(&parts_path));
    }
    project_content_value(Some(value), Some(base_path))
}

fn project_tools(tools: &[Value], base_path: &str) -> Vec<ToolViewDto> {
    let mut out = Vec::new();
    for (index, tool) in tools.iter().enumerate() {
        let tool_path = pointer_index(base_path, index);
        let Some(object) = tool.as_object() else {
            out.push(tool_view(
                "<invalid tool>",
                None,
                Some(tool.clone()),
                tool_path,
            ));
            continue;
        };

        if let Some(function) = object.get("function").and_then(Value::as_object) {
            out.push(tool_view_from_decl(
                function,
                &["parameters", "input_schema"],
                tool_path,
            ));
            continue;
        }

        if let Some((key, declarations)) = ["functionDeclarations", "function_declarations"]
            .into_iter()
            .find_map(|key| Some((key, object.get(key)?.as_array()?)))
        {
            let decls_base = pointer_push(&tool_path, key);
            for (decl_index, declaration) in declarations.iter().enumerate() {
                let decl_path = pointer_index(&decls_base, decl_index);
                match declaration.as_object() {
                    Some(decl_obj) => out.push(tool_view_from_decl(
                        decl_obj,
                        &["parameters", "parametersJsonSchema"],
                        decl_path,
                    )),
                    None => out.push(tool_view(
                        "<invalid declaration>",
                        None,
                        Some(declaration.clone()),
                        decl_path,
                    )),
                }
            }
            continue;
        }

        if object.get("name").and_then(Value::as_str).is_some() {
            out.push(tool_view_from_decl(
                object,
                &["parameters", "input_schema"],
                tool_path,
            ));
            continue;
        }

        if let Some(kind) = object.get("type").and_then(Value::as_str) {
            let mut rest = object.clone();
            rest.remove("type");
            out.push(tool_view(
                kind,
                None,
                (!rest.is_empty()).then_some(Value::Object(rest)),
                tool_path,
            ));
            continue;
        }

        if object.len() == 1
            && let Some((key, value)) = object.iter().next()
        {
            let parameters = match value {
                Value::Null => None,
                Value::Object(map) if map.is_empty() => None,
                other => Some(other.clone()),
            };
            out.push(tool_view(key, None, parameters, tool_path));
            continue;
        }

        out.push(tool_view(
            "<unknown tool>",
            None,
            Some(tool.clone()),
            tool_path,
        ));
    }
    out
}

fn tool_view_from_decl(
    object: &Map<String, Value>,
    param_keys: &[&str],
    path: String,
) -> ToolViewDto {
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("<missing name>");
    let description = non_empty_string_field(object, "description");
    let parameters = param_keys.iter().find_map(|key| object.get(*key)).cloned();
    tool_view(name, description, parameters, path)
}

fn tool_view(
    name: &str,
    description: Option<String>,
    parameters: Option<Value>,
    path: String,
) -> ToolViewDto {
    ToolViewDto {
        name: name.to_string(),
        description,
        parameters,
        path,
    }
}

fn project_messages_array(messages: Option<&Value>, base_path: &str) -> Vec<MessageViewDto> {
    let Some(items) = messages.and_then(Value::as_array) else {
        return Vec::new();
    };

    items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let item_path = pointer_index(base_path, index);
            match item.as_object() {
                Some(object) => project_message_object(object, Some(&item_path), "unknown"),
                None => simple_message(
                    "unknown",
                    Some(item_path.clone()),
                    vec![other_part("invalid_message", item, Some(item_path))],
                ),
            }
        })
        .collect()
}

fn project_message_object(
    message: &Map<String, Value>,
    base_path: Option<&str>,
    missing_role: &str,
) -> MessageViewDto {
    let role = message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or(missing_role)
        .to_string();
    let name = non_empty_string_field(message, "name");
    let path = base_path.map(str::to_string);

    if role == "tool" {
        let mut parts = Vec::new();
        push_tool_result(
            &mut parts,
            first_str(message, &["tool_call_id", "tool_use_id"]),
            name,
            message.get("is_error").and_then(Value::as_bool),
            project_content_value(
                message.get("content"),
                base_path
                    .map(|base| pointer_push(base, "content"))
                    .as_deref(),
            ),
            path.clone(),
        );
        return MessageViewDto {
            role,
            name: None,
            path,
            parts,
        };
    }

    let mut parts = Vec::new();
    append_message_reasoning(&mut parts, message, base_path);

    if let Some(tool_plan) = non_empty_string_field(message, "tool_plan") {
        parts.push(PartViewDto::Reasoning {
            text: tool_plan,
            path: base_path.map(|base| pointer_push(base, "tool_plan")),
        });
    }

    parts.extend(collect_native_state_parts(message, base_path));

    let content_path = base_path.map(|base| pointer_push(base, "content"));
    parts.extend(project_content_value(
        message.get("content"),
        content_path.as_deref(),
    ));

    if let Some(tool_calls) = message.get("tool_calls") {
        let calls_path = base_path.map(|base| pointer_push(base, "tool_calls"));
        append_openai_tool_calls(&mut parts, tool_calls, calls_path.as_deref());
    }

    MessageViewDto {
        role,
        name,
        path,
        parts,
    }
}

/// The visible reasoning of an OpenAI-shaped message comes from one source. The adapter's
/// `normalize_message_reasoning` (tt-adapter-provider-http `openai.rs`) copies it into
/// `reasoning_content` and keeps the original fields, so reading more than one repeats it.
fn append_message_reasoning(
    parts: &mut Vec<PartViewDto>,
    message: &Map<String, Value>,
    base_path: Option<&str>,
) {
    let details = message
        .get("reasoning_details")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let details_path = base_path.map(|base| pointer_push(base, "reasoning_details"));

    let reasoning = ["reasoning_content", "reasoning"]
        .into_iter()
        .find_map(|key| {
            Some((
                non_empty_string_field(message, key)?,
                base_path.map(|base| pointer_push(base, key)),
            ))
        })
        .or_else(|| {
            let text: String = details
                .iter()
                .filter_map(|detail| match detail.get("type").and_then(Value::as_str) {
                    Some("reasoning.text") => detail.get("text").and_then(Value::as_str),
                    Some("reasoning.summary") => detail.get("summary").and_then(Value::as_str),
                    _ => None,
                })
                .collect();
            (!text.is_empty()).then(|| (text, details_path.clone()))
        });
    if let Some((text, path)) = reasoning {
        parts.push(PartViewDto::Reasoning { text, path });
    }

    for (index, detail) in details.iter().enumerate() {
        if detail.get("type").and_then(Value::as_str) != Some("reasoning.encrypted") {
            continue;
        }
        let length = detail
            .get("data")
            .map(value_encoded_len)
            .unwrap_or_default();
        if length > 0 {
            parts.push(PartViewDto::NativeState {
                kind: "reasoning.encrypted".to_string(),
                length,
                path: details_path
                    .as_deref()
                    .map(|base| pointer_index(base, index)),
            });
        }
    }
}

/// Empty text is no part unless it carries a cache breakpoint; whitespace is text.
fn text_part(text: &str, cache_breakpoint: bool, path: Option<String>) -> Option<PartViewDto> {
    (!text.is_empty() || cache_breakpoint).then(|| PartViewDto::Text {
        text: text.to_string(),
        cache_breakpoint,
        path,
    })
}

fn project_content_value(content: Option<&Value>, base_path: Option<&str>) -> Vec<PartViewDto> {
    let Some(content) = content else {
        return Vec::new();
    };
    match content {
        Value::Null => Vec::new(),
        Value::String(text) => text_part(text, false, base_path.map(str::to_string))
            .into_iter()
            .collect(),
        Value::Array(items) => {
            let mut out = Vec::new();
            for (index, item) in items.iter().enumerate() {
                let item_path = base_path.map(|base| pointer_index(base, index));
                project_content_item(&mut out, item, item_path.as_deref());
            }
            out
        }
        other => text_part(&other.to_string(), false, base_path.map(str::to_string))
            .into_iter()
            .collect(),
    }
}

fn project_content_item(out: &mut Vec<PartViewDto>, item: &Value, item_path: Option<&str>) {
    if let Some(text) = item.as_str() {
        out.extend(text_part(text, false, item_path.map(str::to_string)));
        return;
    }

    let Some(object) = item.as_object() else {
        out.push(other_part("content", item, item_path.map(str::to_string)));
        return;
    };

    let item_type = object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("content");

    match item_type {
        "text" | "input_text" | "output_text" => {
            if let Some(text) = object.get("text").and_then(Value::as_str) {
                out.extend(text_part(
                    text,
                    has_cache_control(object),
                    item_path.map(str::to_string),
                ));
            } else {
                out.push(other_part(item_type, item, item_path.map(str::to_string)));
            }
        }
        "reasoning" | "thinking" | "thought" => {
            append_reasoning_object_parts(out, object, item_path);
        }
        "redacted_thinking" => {
            let length = object
                .get("data")
                .map(value_encoded_len)
                .unwrap_or_default();
            out.push(PartViewDto::NativeState {
                kind: "redacted_thinking".to_string(),
                length,
                path: item_path.map(str::to_string),
            });
        }
        "tool_use" => {
            push_tool_call(
                out,
                first_str(object, &["id"]),
                object.get("name").and_then(Value::as_str),
                object.get("input"),
                object,
                item_path,
            );
        }
        "tool_result" => {
            let content_path = item_path.map(|base| pointer_push(base, "content"));
            push_tool_result(
                out,
                first_str(object, &["tool_use_id", "call_id", "id"]),
                non_empty_string_field(object, "name"),
                object.get("is_error").and_then(Value::as_bool),
                project_content_value(object.get("content"), content_path.as_deref()),
                item_path.map(str::to_string),
            );
        }
        "function_call" => append_function_call_parts(out, object, item_path),
        "function_result" | "function_call_output" => {
            append_function_result_part(out, object, item_path);
        }
        "image_url" | "input_image" | "audio_url" | "input_audio" | "video_url" | "image"
        | "audio" | "video" | "document" | "file" | "input_file" => {
            if let Some(media) = project_media_object(item_type, object, item_path) {
                out.push(media);
            } else {
                out.push(other_part(item_type, item, item_path.map(str::to_string)));
            }
        }
        _ => out.push(other_part(item_type, item, item_path.map(str::to_string))),
    }
}

fn append_reasoning_object_parts(
    out: &mut Vec<PartViewDto>,
    object: &Map<String, Value>,
    base_path: Option<&str>,
) {
    let texts = extract_visible_reasoning_texts(object);
    if !texts.is_empty() {
        out.push(PartViewDto::Reasoning {
            text: texts.join("\n\n"),
            path: base_path.map(str::to_string),
        });
    }
    out.extend(collect_native_state_parts(object, base_path));
}

fn push_tool_call(
    out: &mut Vec<PartViewDto>,
    id: &str,
    name: Option<&str>,
    raw_args: Option<&Value>,
    native_owner: &Map<String, Value>,
    base_path: Option<&str>,
) {
    let (arguments, arguments_text) = parse_tool_arguments_lossless(raw_args);
    out.push(PartViewDto::ToolCall {
        id: id.to_string(),
        name: name.unwrap_or("<missing name>").to_string(),
        arguments,
        arguments_text,
        path: base_path.map(str::to_string),
    });
    out.extend(collect_native_state_parts(native_owner, base_path));
}

fn push_tool_result(
    out: &mut Vec<PartViewDto>,
    call_id: &str,
    name: Option<String>,
    is_error: Option<bool>,
    parts: Vec<PartViewDto>,
    path: Option<String>,
) {
    out.push(PartViewDto::ToolResult {
        call_id: call_id.to_string(),
        name,
        is_error,
        parts,
        path,
    });
}

fn append_function_call_parts(
    out: &mut Vec<PartViewDto>,
    object: &Map<String, Value>,
    base_path: Option<&str>,
) {
    let raw_args = object
        .get("arguments")
        .or_else(|| object.get("args"))
        .or_else(|| object.get("input"));
    push_tool_call(
        out,
        first_str(object, &["call_id", "id"]),
        object.get("name").and_then(Value::as_str),
        raw_args,
        object,
        base_path,
    );
}

fn append_function_result_part(
    out: &mut Vec<PartViewDto>,
    object: &Map<String, Value>,
    base_path: Option<&str>,
) {
    let (field_name, raw_result) = ["result", "output", "response"]
        .into_iter()
        .find_map(|key| object.get(key).map(|value| (key, Some(value))))
        .unwrap_or(("output", None));
    let result_path = base_path.map(|base| pointer_push(base, field_name));
    push_tool_result(
        out,
        first_str(object, &["call_id", "id"]),
        non_empty_string_field(object, "name"),
        object.get("is_error").and_then(Value::as_bool),
        project_content_value(raw_result, result_path.as_deref()),
        base_path.map(str::to_string),
    );
}

fn append_openai_tool_calls(
    out: &mut Vec<PartViewDto>,
    tool_calls: &Value,
    base_path: Option<&str>,
) {
    let Some(calls) = tool_calls.as_array() else {
        out.push(other_part(
            "invalid_tool_calls",
            tool_calls,
            base_path.map(str::to_string),
        ));
        return;
    };

    for (index, call) in calls.iter().enumerate() {
        let call_path = base_path.map(|base| pointer_index(base, index));
        let Some(object) = call.as_object() else {
            out.push(other_part("invalid_tool_call", call, call_path));
            continue;
        };
        let function = object.get("function").and_then(Value::as_object);
        push_tool_call(
            out,
            first_str(object, &["id"]),
            function
                .and_then(|fn_obj| fn_obj.get("name"))
                .and_then(Value::as_str),
            function.and_then(|fn_obj| fn_obj.get("arguments")),
            object,
            call_path.as_deref(),
        );
    }
}

fn project_input_items(input: Option<&Value>, base_path: &str) -> Vec<MessageViewDto> {
    let Some(input) = input else {
        return Vec::new();
    };
    match input {
        Value::String(text) => vec![simple_message(
            "user",
            Some(base_path.to_string()),
            text_part(text, false, Some(base_path.to_string()))
                .into_iter()
                .collect(),
        )],
        Value::Array(items) => project_responses_output_items(items, Some(base_path)),
        other => vec![simple_message(
            "user",
            Some(base_path.to_string()),
            vec![other_part("input", other, Some(base_path.to_string()))],
        )],
    }
}

fn project_responses_output_items(items: &[Value], base_path: Option<&str>) -> Vec<MessageViewDto> {
    let mut messages = Vec::new();

    for (index, item) in items.iter().enumerate() {
        let item_path = base_path.map(|base| pointer_index(base, index));
        let Some(object) = item.as_object() else {
            messages.push(simple_message(
                "unknown",
                item_path.clone(),
                vec![other_part("invalid_item", item, item_path)],
            ));
            continue;
        };

        if object.get("role").and_then(Value::as_str).is_some() {
            messages.push(project_message_object(
                object,
                item_path.as_deref(),
                "unknown",
            ));
            continue;
        }

        let item_type = object
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let (role, parts) = match item_type {
            "user_input" | "model_output" => {
                let role = if item_type == "user_input" {
                    "user"
                } else {
                    "model"
                };
                let content_path = item_path
                    .as_deref()
                    .map(|base| pointer_push(base, "content"));
                let mut parts =
                    project_content_value(object.get("content"), content_path.as_deref());
                parts.extend(collect_native_state_parts(object, item_path.as_deref()));
                (role, parts)
            }
            "message" => {
                let mut parts = Vec::new();
                if let Some(reasoning) = object.get("reasoning_content") {
                    let r_path = item_path
                        .as_deref()
                        .map(|base| pointer_push(base, "reasoning_content"));
                    for text in extract_visible_reasoning_value(reasoning) {
                        parts.push(PartViewDto::Reasoning {
                            text,
                            path: r_path.clone(),
                        });
                    }
                }
                let content_path = item_path
                    .as_deref()
                    .map(|base| pointer_push(base, "content"));
                parts.extend(project_content_value(
                    object.get("content"),
                    content_path.as_deref(),
                ));
                ("assistant", parts)
            }
            "function_call" => {
                let mut parts = Vec::new();
                append_function_call_parts(&mut parts, object, item_path.as_deref());
                ("assistant", parts)
            }
            "function_call_output" | "function_result" => {
                let mut parts = Vec::new();
                append_function_result_part(&mut parts, object, item_path.as_deref());
                ("tool", parts)
            }
            "reasoning" | "thinking" | "thought" => {
                let mut parts = Vec::new();
                append_reasoning_object_parts(&mut parts, object, item_path.as_deref());
                ("assistant", parts)
            }
            _ => {
                let mut parts = collect_native_state_parts(object, item_path.as_deref());
                if parts.is_empty() {
                    parts.push(other_part(item_type, item, item_path.clone()));
                }
                ("assistant", parts)
            }
        };
        messages.push(simple_message(role, item_path, parts));
    }

    messages
}

fn project_gemini_contents(contents: Option<&Value>, base_path: &str) -> Vec<MessageViewDto> {
    let Some(items) = contents.and_then(Value::as_array) else {
        return Vec::new();
    };

    items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let content_path = pointer_index(base_path, index);
            let Some(object) = item.as_object() else {
                return simple_message(
                    "unknown",
                    Some(content_path.clone()),
                    vec![other_part("invalid_content", item, Some(content_path))],
                );
            };
            let role = object
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let parts = object
                .get("parts")
                .and_then(Value::as_array)
                .map(|parts_arr| {
                    let parts_path = pointer_push(&content_path, "parts");
                    project_gemini_parts(parts_arr, Some(&parts_path))
                })
                .unwrap_or_default();
            simple_message(role, Some(content_path), parts)
        })
        .collect()
}

fn project_gemini_parts(parts: &[Value], base_path: Option<&str>) -> Vec<PartViewDto> {
    let mut out = Vec::new();

    for (index, part) in parts.iter().enumerate() {
        let part_path = base_path.map(|base| pointer_index(base, index));
        let Some(object) = part.as_object() else {
            out.push(other_part("part", part, part_path));
            continue;
        };

        if object
            .get("thought")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            if let Some(text) = object.get("text").and_then(Value::as_str) {
                if !text.is_empty() {
                    out.push(PartViewDto::Reasoning {
                        text: text.to_string(),
                        path: part_path.clone(),
                    });
                }
                out.extend(collect_native_state_parts(object, part_path.as_deref()));
            } else {
                append_reasoning_object_parts(&mut out, object, part_path.as_deref());
            }
            continue;
        }

        if let Some(text) = object.get("text").and_then(Value::as_str) {
            out.extend(text_part(
                text,
                has_cache_control(object),
                part_path.clone(),
            ));
            out.extend(collect_native_state_parts(object, part_path.as_deref()));
            continue;
        }

        if let Some(function_call) = object.get("functionCall").and_then(Value::as_object) {
            push_tool_call(
                &mut out,
                first_str(function_call, &["id"]),
                function_call.get("name").and_then(Value::as_str),
                function_call.get("args"),
                object,
                part_path.as_deref(),
            );
            continue;
        }

        if let Some(function_response) = object.get("functionResponse").and_then(Value::as_object) {
            let response_path = part_path
                .as_deref()
                .map(|base| format!("{base}/functionResponse/response"));
            push_tool_result(
                &mut out,
                first_str(function_response, &["id"]),
                non_empty_string_field(function_response, "name"),
                None,
                project_gemini_response_payload(
                    function_response.get("response"),
                    response_path.as_deref(),
                ),
                part_path,
            );
            continue;
        }

        if let Some(media_obj) = ["inlineData", "inline_data", "fileData", "file_data"]
            .into_iter()
            .find_map(|key| object.get(key).and_then(Value::as_object))
            && let Some(media) =
                media_from_data_object(media_obj, "application/octet-stream", part_path.clone())
        {
            out.push(media);
            continue;
        }

        let native_states = collect_native_state_parts(object, part_path.as_deref());
        if !native_states.is_empty() {
            out.extend(native_states);
            continue;
        }

        out.push(other_part("part", part, part_path));
    }

    out
}

fn project_gemini_response_payload(
    response: Option<&Value>,
    base_path: Option<&str>,
) -> Vec<PartViewDto> {
    let Some(response) = response else {
        return Vec::new();
    };
    if let Some(obj) = response.as_object()
        && obj.len() == 1
        && let Some(Value::String(content)) = obj.get("content")
    {
        return text_part(
            content,
            false,
            base_path.map(|base| pointer_push(base, "content")),
        )
        .into_iter()
        .collect();
    }
    project_content_value(Some(response), base_path)
}

fn project_media_object(
    item_type: &str,
    object: &Map<String, Value>,
    base_path: Option<&str>,
) -> Option<PartViewDto> {
    let path = base_path.map(str::to_string);
    let fallback_mime = fallback_mime_for_type(item_type);

    for url_field in ["image_url", "audio_url", "video_url"] {
        if let Some(target) = object.get(url_field) {
            if let Some(url) = target.as_str() {
                return Some(media_from_url(url, fallback_mime, path));
            }
            if let Some(nested) = target.as_object() {
                return media_from_data_object(nested, fallback_mime, path);
            }
        }
    }
    if let Some(audio) = object.get("input_audio").and_then(Value::as_object) {
        return media_from_data_object(audio, "audio/*", path);
    }
    if let Some(source) = object.get("source").and_then(Value::as_object) {
        return media_from_data_object(source, fallback_mime, path);
    }

    media_from_data_object(object, fallback_mime, path)
}

fn media_from_data_object(
    object: &Map<String, Value>,
    fallback_mime: &str,
    path: Option<String>,
) -> Option<PartViewDto> {
    let explicit_mime = ["media_type", "mime_type", "mimeType"]
        .iter()
        .find_map(|key| non_empty_string_field(object, key))
        .or_else(|| {
            non_empty_string_field(object, "format").map(|fmt| {
                if fmt.contains('/') {
                    fmt
                } else {
                    format!("audio/{fmt}")
                }
            })
        });

    if let Some(data) = object.get("data").and_then(Value::as_str)
        && !data.is_empty()
    {
        if let Some((marker_mime, encoded_len)) = parse_media_marker(data) {
            return Some(PartViewDto::Media {
                mime: marker_mime.to_string(),
                encoded_length: Some(encoded_len),
                url: None,
                path,
            });
        }
        return Some(PartViewDto::Media {
            mime: explicit_mime.unwrap_or_else(|| fallback_mime.to_string()),
            encoded_length: Some(data.len()),
            url: None,
            path,
        });
    }

    for url_key in ["url", "uri", "file_uri", "fileUri"] {
        if let Some(url) = non_empty_string_field(object, url_key) {
            let mut media = media_from_url(&url, fallback_mime, path);
            if let (Some(mime), PartViewDto::Media { mime: current, .. }) =
                (explicit_mime, &mut media)
                && current == fallback_mime
            {
                *current = mime;
            }
            return Some(media);
        }
    }

    None
}

fn media_from_url(url: &str, fallback_mime: &str, path: Option<String>) -> PartViewDto {
    if let Some((mime, len)) = parse_media_marker(url).or_else(|| data_url_media(url)) {
        return PartViewDto::Media {
            mime: mime.to_string(),
            encoded_length: Some(len),
            url: None,
            path,
        };
    }
    PartViewDto::Media {
        mime: fallback_mime.to_string(),
        encoded_length: None,
        url: Some(url.to_string()),
        path,
    }
}

fn fallback_mime_for_type(item_type: &str) -> &'static str {
    match item_type {
        "image" | "image_url" | "input_image" => "image/*",
        "audio" | "audio_url" | "input_audio" => "audio/*",
        "video" | "video_url" => "video/*",
        "document" => "application/pdf",
        _ => "application/octet-stream",
    }
}

fn collect_native_state_parts(
    object: &Map<String, Value>,
    base_path: Option<&str>,
) -> Vec<PartViewDto> {
    let mut parts = Vec::new();
    for key in ["signature", "encrypted_content", "thoughtSignature"] {
        let Some(value) = object.get(key) else {
            continue;
        };
        let length = value_encoded_len(value);
        if length > 0 {
            parts.push(PartViewDto::NativeState {
                kind: key.to_string(),
                length,
                path: base_path.map(|base| pointer_push(base, key)),
            });
        }
    }
    if let Some(sig) = object
        .get("extra_content")
        .and_then(|extra| extra.get("google"))
        .and_then(|google| google.get("thought_signature"))
    {
        let length = value_encoded_len(sig);
        if length > 0 {
            parts.push(PartViewDto::NativeState {
                kind: "thought_signature".to_string(),
                length,
                path: base_path
                    .map(|base| format!("{base}/extra_content/google/thought_signature")),
            });
        }
    }
    parts
}

fn value_encoded_len(value: &Value) -> usize {
    match value {
        Value::Null => 0,
        Value::String(text) => text.len(),
        other => other.to_string().len(),
    }
}

fn simple_message(role: &str, path: Option<String>, parts: Vec<PartViewDto>) -> MessageViewDto {
    MessageViewDto {
        role: role.to_string(),
        name: None,
        path,
        parts,
    }
}

fn other_part(label: &str, value: &Value, path: Option<String>) -> PartViewDto {
    PartViewDto::Other {
        label: label.to_string(),
        value: value.clone(),
        path,
    }
}

fn has_cache_control(object: &Map<String, Value>) -> bool {
    object
        .get("cache_control")
        .is_some_and(|value| !value.is_null())
}

fn first_str<'a>(object: &'a Map<String, Value>, keys: &[&str]) -> &'a str {
    keys.iter()
        .find_map(|key| object.get(*key).and_then(Value::as_str))
        .unwrap_or_default()
}

fn non_empty_string_field(object: &Map<String, Value>, key: &str) -> Option<String> {
    non_empty_str_val(object.get(key))
}

fn non_empty_str_val(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn extract_response_error(response: &Value) -> Option<String> {
    let error = response.get("error")?;
    if error.is_null() {
        return None;
    }
    if let Some(text) = error.as_str() {
        return (!text.is_empty()).then(|| text.to_string());
    }
    if let Some(message) = error.get("message").and_then(Value::as_str)
        && !message.is_empty()
    {
        return Some(message.to_string());
    }
    Some(error.to_string())
}
