use std::collections::BTreeSet;

use serde_json::{Value, json};
use url::Url;

use tt_contracts::llm_ir::{CanonicalMessage, CanonicalRole};
use tt_domain::errors::DomainError;
use tt_ports::repositories::chat_completion_repository::NATIVE_CLAUDE;

use super::super::canonical_input::CanonicalPromptInput;
use super::super::content_parts::{
    InputPart, MediaPart, MediaSource, canonical_message_content_to_lossy_text,
    parse_canonical_message_content, reject_media_for_text_only_canonical_message,
};
use super::tools::convert_openai_tool_calls_to_claude_blocks;

const CLAUDE_EMPTY_TEXT_PLACEHOLDER: &str = "\u{200b}";

pub(super) fn convert_messages(
    input: CanonicalPromptInput<'_>,
    use_system_prompt: bool,
) -> Result<(Vec<Value>, Vec<Value>), DomainError> {
    let mut converted = Vec::new();
    let mut system_parts: Vec<Value> = Vec::new();

    let entries = match input {
        CanonicalPromptInput::Empty => return Ok((converted, system_parts)),
        CanonicalPromptInput::PromptString(prompt) => {
            converted.push(json!({
                "role": "user",
                "content": [{ "type": "text", "text": prompt }],
            }));
            return Ok((converted, system_parts));
        }
        CanonicalPromptInput::Messages(entries) => entries,
    };

    let mut start_index = 0_usize;
    if use_system_prompt {
        while start_index < entries.len() {
            let message = &entries[start_index];
            if message.role != CanonicalRole::System {
                break;
            }

            reject_media_for_text_only_canonical_message("Claude Messages system prompt", message)?;
            let content_text = canonical_message_content_to_lossy_text(message);
            if !content_text.is_empty() {
                system_parts.push(json!({
                    "type": "text",
                    "text": content_text,
                }));
            }

            start_index += 1;
        }
    }

    for (index, message) in entries.iter().enumerate().skip(start_index) {
        let name = message.trimmed_name();

        match message.role {
            CanonicalRole::Assistant => {
                let tool_calls = &message.tool_calls;
                let content_blocks = if let Some(native_content) =
                    message_native_claude_content(message)?
                {
                    let duplicate_split_turn = if tool_calls.is_empty() || index == 0 {
                        false
                    } else {
                        let previous = Some(&entries[index - 1]).filter(|previous| {
                            previous.role == CanonicalRole::Assistant
                                && previous.tool_calls.is_empty()
                        });

                        match previous.map(message_native_claude_content).transpose()? {
                            Some(Some(previous_content)) if previous_content == native_content => {
                                true
                            }
                            Some(Some(_)) => {
                                return Err(DomainError::InvalidData(
                                    "Claude Messages split assistant turn has mismatched native content"
                                        .to_string(),
                                ));
                            }
                            None | Some(None) => false,
                        }
                    };

                    if duplicate_split_turn {
                        continue;
                    }
                    native_content
                } else if !tool_calls.is_empty() {
                    // The calls keep the turn non-empty, so text before them is sent only when written.
                    let mut blocks = if message.is_empty_text_or_absent() {
                        Vec::new()
                    } else {
                        convert_canonical_message_content_to_claude_blocks(message, name)?
                    };
                    blocks.extend(convert_openai_tool_calls_to_claude_blocks(tool_calls));
                    blocks
                } else {
                    convert_canonical_message_content_to_claude_blocks(message, name)?
                };

                if !content_blocks.is_empty() {
                    converted.push(json!({
                        "role": "assistant",
                        "content": content_blocks,
                    }));
                }
            }
            CanonicalRole::Tool => {
                if let Some(tool_use_id) = message.trimmed_tool_call_id() {
                    let mut tool_result = serde_json::Map::new();
                    tool_result
                        .insert("type".to_string(), Value::String("tool_result".to_string()));
                    tool_result.insert(
                        "tool_use_id".to_string(),
                        Value::String(tool_use_id.to_string()),
                    );
                    let content = if message.has_array_content() {
                        let mut blocks =
                            convert_canonical_message_content_to_claude_blocks(message, None)?;
                        let existing_text = blocks
                            .iter()
                            .filter(|block| {
                                block.get("type").and_then(Value::as_str) == Some("text")
                            })
                            .filter_map(|block| block.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n");
                        if let Some(metadata_block) =
                            format_tool_result_metadata_suffix(message, &existing_text)?
                        {
                            blocks.push(normalize_claude_text_block(&metadata_block));
                        }
                        Value::Array(blocks)
                    } else {
                        let base_text = canonical_message_content_to_lossy_text(message);
                        let merged = match format_tool_result_metadata_suffix(message, &base_text)?
                        {
                            Some(metadata_block) if base_text.trim().is_empty() => metadata_block,
                            Some(metadata_block) => {
                                format!("{base_text}\n\n{metadata_block}")
                            }
                            None => base_text,
                        };
                        Value::String(merged)
                    };
                    tool_result.insert("content".to_string(), content);
                    if message
                        .tool_result
                        .as_ref()
                        .is_some_and(|meta| meta.is_error)
                    {
                        tool_result.insert("is_error".to_string(), Value::Bool(true));
                    }
                    converted.push(json!({
                        "role": "user",
                        "content": [Value::Object(tool_result)],
                    }));
                } else {
                    let blocks = convert_canonical_message_content_to_claude_blocks(message, None)?;
                    let blocks = if blocks.is_empty() {
                        vec![normalize_claude_text_block("")]
                    } else {
                        blocks
                    };

                    converted.push(json!({
                        "role": "user",
                        "content": blocks,
                    }));
                }
            }
            CanonicalRole::User | CanonicalRole::System | CanonicalRole::Developer => {
                let blocks = convert_canonical_message_content_to_claude_blocks(message, name)?;
                let blocks = if blocks.is_empty() {
                    vec![normalize_claude_text_block("")]
                } else {
                    blocks
                };

                converted.push(json!({
                    "role": "user",
                    "content": blocks,
                }));
            }
        }
    }

    Ok((converted, system_parts))
}

fn message_native_claude_content(
    message: &CanonicalMessage,
) -> Result<Option<Vec<Value>>, DomainError> {
    let Some(blocks) = message
        .native
        .get(NATIVE_CLAUDE)
        .and_then(|claude| claude.get("content"))
        .and_then(Value::as_array)
    else {
        return Ok(None);
    };

    for block in blocks {
        validate_native_claude_image_block(block)?;
    }

    Ok(Some(blocks.clone()))
}

fn prefix_name(text: &str, name: Option<&str>) -> String {
    let Some(name) = name else {
        return text.to_string();
    };

    let name = name.trim();
    if name.is_empty() {
        return text.to_string();
    }

    let prefix = format!("{name}: ");
    if text.starts_with(&prefix) {
        text.to_string()
    } else {
        format!("{prefix}{text}")
    }
}

fn normalize_claude_text_block(text: &str) -> Value {
    let normalized = if text.is_empty() {
        CLAUDE_EMPTY_TEXT_PLACEHOLDER.to_string()
    } else {
        text.to_string()
    };

    json!({
        "type": "text",
        "text": normalized,
    })
}

fn convert_canonical_message_content_to_claude_blocks(
    message: &CanonicalMessage,
    name: Option<&str>,
) -> Result<Vec<Value>, DomainError> {
    if let Some(part @ Value::Object(object)) = message.explicit_content.as_ref()
        && object.get("type").and_then(Value::as_str).is_none()
    {
        return Ok(vec![normalize_claude_text_block(&part.to_string())]);
    }

    let parts = parse_canonical_message_content(message)?;
    let mut blocks = Vec::with_capacity(parts.len());

    for part in &parts {
        if let Some(block) = render_claude_content_part(part, name)? {
            blocks.push(block);
        }
    }

    if message.has_content() && blocks.is_empty() {
        blocks.push(normalize_claude_text_block(""));
    }

    Ok(blocks)
}

fn render_claude_content_part(
    part: &InputPart,
    name: Option<&str>,
) -> Result<Option<Value>, DomainError> {
    match part {
        InputPart::Text(text) => Ok(Some(normalize_claude_text_block(&prefix_name(text, name)))),
        InputPart::Image(media) => render_claude_image_block(media).map(Some),
        InputPart::Audio(_) | InputPart::Video(_) => Err(DomainError::InvalidData(
            "Claude Messages translator does not support audio or video content parts".to_string(),
        )),
        InputPart::Unknown { ty, value } => {
            render_unknown_claude_content_part(ty.as_deref(), value)
        }
    }
}

fn render_claude_image_block(media: &MediaPart) -> Result<Value, DomainError> {
    match &media.source {
        MediaSource::DataUrl { mime_type, data } => Ok(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": mime_type,
                "data": data,
            },
        })),
        MediaSource::Url(url) => {
            validate_remote_http_image_url(url)?;
            Ok(json!({
                "type": "image",
                "source": {
                    "type": "url",
                    "url": url,
                },
            }))
        }
        MediaSource::FileId(_) => Err(DomainError::InvalidData(
            "Claude Messages translator does not support provider file_id image references yet"
                .to_string(),
        )),
    }
}

fn render_unknown_claude_content_part(
    ty: Option<&str>,
    value: &Value,
) -> Result<Option<Value>, DomainError> {
    match ty {
        Some("input_audio" | "audio" | "input_video" | "video") => Err(DomainError::InvalidData(
            "Claude Messages translator does not support audio or video content parts".to_string(),
        )),
        Some("input_file" | "file") => Err(DomainError::InvalidData(
            "Claude Messages translator does not support file content parts yet".to_string(),
        )),
        Some("image") => {
            validate_native_claude_image_block(value)?;
            Ok(Some(value.clone()))
        }
        Some(_) => Ok(Some(value.clone())),
        None if value.is_object() => Ok(Some(value.clone())),
        None => Ok(None),
    }
}

fn validate_native_claude_image_block(value: &Value) -> Result<(), DomainError> {
    if !is_claude_image_block(value) {
        return Ok(());
    }

    let source_type = value
        .get("source")
        .and_then(Value::as_object)
        .and_then(|source| source.get("type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());

    if source_type != Some("url") {
        return Ok(());
    }

    let url = value
        .get("source")
        .and_then(Value::as_object)
        .and_then(|source| source.get("url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            DomainError::InvalidData("Claude image URL source is missing url".to_string())
        })?;
    validate_remote_http_image_url(url)
}

fn validate_remote_http_image_url(url: &str) -> Result<(), DomainError> {
    if Url::parse(url).is_ok_and(|parsed| matches!(parsed.scheme(), "http" | "https")) {
        Ok(())
    } else {
        Err(DomainError::InvalidData(
            "Claude Messages translator only supports remote http(s) image URLs; send a data URL for local images."
                .to_string(),
        ))
    }
}

fn is_claude_image_block(value: &Value) -> bool {
    value
        .as_object()
        .and_then(|object| object.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|entry| entry.trim() == "image")
}

pub(super) fn move_assistant_images_to_next_user_message(messages: &mut Vec<Value>) {
    let mut index = 0_usize;
    while index < messages.len() {
        let images: Vec<Value>;
        let remove_assistant: bool;

        {
            let mut collected_images = Vec::new();
            let Some(message_object) = messages.get_mut(index).and_then(Value::as_object_mut)
            else {
                index += 1;
                continue;
            };

            let role = message_object
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if role != "assistant" {
                index += 1;
                continue;
            }

            let Some(content) = message_object
                .get_mut("content")
                .and_then(Value::as_array_mut)
            else {
                index += 1;
                continue;
            };

            for block in content.iter() {
                if is_claude_image_block(block) {
                    collected_images.push(block.clone());
                }
            }

            if collected_images.is_empty() {
                index += 1;
                continue;
            }

            content.retain(|block| !is_claude_image_block(block));
            remove_assistant = content.is_empty();
            images = collected_images;
        }

        let mut target_index = index + 1;
        while target_index < messages.len() {
            let role = messages
                .get(target_index)
                .and_then(Value::as_object)
                .and_then(|object| object.get("role"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if role == "user" {
                break;
            }
            target_index += 1;
        }

        if target_index >= messages.len() {
            messages.insert(
                index + 1,
                json!({
                    "role": "user",
                    "content": [],
                }),
            );
            target_index = index + 1;
        }

        let Some(target_object) = messages
            .get_mut(target_index)
            .and_then(Value::as_object_mut)
        else {
            index += 1;
            continue;
        };

        let entry = target_object
            .entry("content".to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(target_blocks) = entry.as_array_mut() {
            target_blocks.extend(images);
        }

        if remove_assistant {
            messages.remove(index);
            continue;
        }

        index += 1;
    }
}

pub(super) fn merge_consecutive_messages(messages: &mut Vec<Value>) {
    let mut merged: Vec<Value> = Vec::with_capacity(messages.len());

    for message in std::mem::take(messages) {
        let role = message
            .as_object()
            .and_then(|object| object.get("role"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        let can_merge = merged
            .last()
            .and_then(Value::as_object)
            .and_then(|object| object.get("role"))
            .and_then(Value::as_str)
            .is_some_and(|previous| previous == role);

        if !can_merge {
            merged.push(message);
            continue;
        }

        let Some(next_blocks) = message
            .as_object()
            .and_then(|object| object.get("content"))
            .and_then(Value::as_array)
        else {
            continue;
        };

        let Some(last_object) = merged.last_mut().and_then(Value::as_object_mut) else {
            continue;
        };

        let entry = last_object
            .entry("content".to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        let Some(last_blocks) = entry.as_array_mut() else {
            continue;
        };

        last_blocks.extend(next_blocks.iter().cloned());
    }

    *messages = merged;
}

/// Encodes canonical `role == "tool"` extended metadata (`error_code`, `structured`,
/// `resource_refs`) into stable, readable text inside Claude's `tool_result.content`
/// so the Anthropic `tool_result` block stays strictly schema-compliant while enforcing
/// the exact same normalization, canonical deduplication, and size bounds as OpenAI wire.
fn format_tool_result_metadata_suffix(
    message: &CanonicalMessage,
    existing_text: &str,
) -> Result<Option<String>, DomainError> {
    if let Some(other) = message
        .extra
        .get("error_code")
        .filter(|value| !value.is_null())
    {
        return Err(DomainError::InvalidData(format!(
            "claude.invalid_tool_result_metadata: `error_code` must be a string, got {other}"
        )));
    }
    if let Some(other) = message
        .extra
        .get("resource_refs")
        .filter(|value| !value.is_null())
    {
        match other {
            Value::Array(items) => {
                for (idx, item) in items.iter().enumerate() {
                    if !item.is_string() {
                        return Err(DomainError::InvalidData(format!(
                            "claude.invalid_tool_result_metadata: `resource_refs[{idx}]` must be a non-empty string"
                        )));
                    }
                }
            }
            _ => {
                return Err(DomainError::InvalidData(format!(
                    "claude.invalid_tool_result_metadata: `resource_refs` must be an array of strings, got {other}"
                )));
            }
        }
    }

    let Some(raw_meta) = message.tool_result.as_ref() else {
        return Ok(None);
    };
    let meta = raw_meta.clone().normalize_and_validate().map_err(|msg| {
        DomainError::InvalidData(format!("claude.invalid_tool_result_metadata: {msg}"))
    })?;

    // Parse existing structured markers in `existing_text` so deduplication compares
    // structured values and canonical reference sets instead of brittle raw substrings.
    let mut existing_error_codes = BTreeSet::<&str>::new();
    let mut existing_structured_values = Vec::<Value>::new();
    let mut existing_resource_refs = BTreeSet::<&str>::new();

    let trimmed_existing = existing_text.trim();
    if let Ok(parsed) = serde_json::from_str::<Value>(trimmed_existing) {
        existing_structured_values.push(parsed);
    }
    if let Some(rest) = trimmed_existing.strip_prefix("## Tool error")
        && let Some((_, body)) = rest.split_once("\n\n")
        && let Ok(parsed) = serde_json::from_str::<Value>(body.trim())
    {
        existing_structured_values.push(parsed);
    }
    for line in existing_text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("## Tool error (")
            && let Some(code) = rest.strip_suffix(')').map(str::trim)
            && !code.is_empty()
        {
            existing_error_codes.insert(code);
        } else if let Some(code) = trimmed.strip_prefix("Error code:").map(str::trim)
            && !code.is_empty()
        {
            existing_error_codes.insert(code);
        } else if let Some(raw_json) = trimmed.strip_prefix("Structured result:").map(str::trim)
            && let Ok(parsed) = serde_json::from_str::<Value>(raw_json)
        {
            existing_structured_values.push(parsed);
        } else if let Some(raw_refs) = trimmed.strip_prefix("Resource refs:").map(str::trim) {
            for item in raw_refs.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                existing_resource_refs.insert(item);
            }
        }
    }

    let mut lines = Vec::<String>::new();

    if let Some(code) = meta.error_code.as_deref()
        && !existing_error_codes.contains(code)
    {
        lines.push(format!("Error code: {code}"));
    }

    if let Some(structured) = meta.structured.as_ref()
        && !existing_structured_values
            .iter()
            .any(|existing| existing == structured)
    {
        let serialized = serde_json::to_string(structured).map_err(|err| {
            DomainError::InternalError(format!(
                "claude.tool_result_structured_serialize_failed: {err}"
            ))
        })?;
        lines.push(format!("Structured result: {serialized}"));
    }

    if !meta.resource_refs.is_empty() {
        let missing_refs: Vec<&str> = meta
            .resource_refs
            .iter()
            .map(String::as_str)
            .filter(|r| !existing_resource_refs.contains(r))
            .collect();
        if !missing_refs.is_empty() {
            lines.push(format!("Resource refs: {}", missing_refs.join(", ")));
        }
    }

    if lines.is_empty() {
        Ok(None)
    } else {
        Ok(Some(lines.join("\n")))
    }
}
