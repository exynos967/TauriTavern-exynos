use serde_json::{Map, Value, json};
use std::collections::HashMap;

use crate::dto::chat_completion_dto::ChatCompletionGenerateRequestDto;
use crate::errors::ApplicationError;
use crate::services::agent_model_gateway::fields;
use crate::services::agent_model_gateway::format::resolve_request_adapter;
use crate::services::agent_model_gateway::provider_state;
use crate::services::agent_model_gateway::providers::AgentProviderAdapter;
use tt_contracts::llm_ir::{
    CanonicalContentPart, CanonicalMessage, CanonicalRole, CanonicalToolCall, CanonicalToolChoice,
    CanonicalToolDef,
};
use tt_domain::models::agent::{
    AgentModelContentPart, AgentModelMessage, AgentModelRequest, AgentModelRole, AgentModelTool,
    AgentToolResult, OPENAI_CONTENT_PART_PROVIDER,
};
use tt_domain::models::tool::{ToolChoice, ToolId, ToolInvocation};

pub(crate) fn encode_chat_completion_request(
    request: &AgentModelRequest,
    stream: bool,
) -> Result<ChatCompletionGenerateRequestDto, ApplicationError> {
    let (_source, adapter) = resolve_request_adapter(request)?;
    let mut payload = request.payload.clone();
    provider_state::apply_provider_state_to_payload(&mut payload, request, adapter)?;
    payload.remove("tools");
    payload.remove("tool_choice");

    let mut sent = adapter
        .messages_for_request(request)?
        .into_iter()
        .peekable();
    let mut call_aliases = HashMap::new();
    let mut canonical_messages = Vec::new();
    let mut tool_images = Vec::new();
    for message in &request.messages {
        // Record omitted Responses calls too, but never use future calls to name results.
        record_call_aliases(message, &request.tools, &mut call_aliases)?;
        if sent.next_if(|next| std::ptr::eq(*next, message)).is_none() {
            continue;
        }
        if message.role != AgentModelRole::Tool && !tool_images.is_empty() {
            canonical_messages.push(tool_image_message(std::mem::take(&mut tool_images)));
        }
        let (canonical, images) =
            encode_canonical_message(message, &request.tools, &call_aliases, adapter)?;
        canonical_messages.push(canonical);
        tool_images.extend(images);
    }
    if !tool_images.is_empty() {
        canonical_messages.push(tool_image_message(tool_images));
    }
    let messages = canonical_messages
        .iter()
        .cloned()
        .map(CanonicalMessage::into_openai_value)
        .collect();
    payload.insert("messages".into(), Value::Array(messages));

    if request.tools.is_empty() {
        if matches!(
            request.tool_choice,
            ToolChoice::Required | ToolChoice::Specific(_)
        ) {
            return Err(ApplicationError::ValidationError(
                "agent.tool_choice_requires_tools: required and specific tool choice need at least one advertised tool"
                    .to_string(),
            ));
        }
    } else {
        let encoded_tools = request
            .tools
            .iter()
            .map(encode_tool_definition)
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(CanonicalToolDef::into_openai_value)
            .collect();
        payload.insert("tools".to_string(), Value::Array(encoded_tools));
        payload.insert(
            "tool_choice".to_string(),
            encode_tool_choice(&request.tool_choice, &request.tools)?.into_openai_value(),
        );
    }

    adapter.finalize_payload(&mut payload);
    payload.insert("stream".to_string(), Value::Bool(stream));
    payload.insert("n".to_string(), json!(1));
    Ok(ChatCompletionGenerateRequestDto::from_payload(payload)
        .with_canonical_messages(canonical_messages))
}

fn tool_image_message(images: Vec<Value>) -> CanonicalMessage {
    let mut msg = CanonicalMessage::new(CanonicalRole::User);
    msg.parts.push(CanonicalContentPart::Text(
        "Attached image(s) from tool result:".to_string(),
    ));
    msg.parts
        .extend(images.into_iter().map(CanonicalContentPart::Raw));
    msg
}

fn encode_tool_definition(tool: &AgentModelTool) -> Result<CanonicalToolDef, ApplicationError> {
    let mut extra = Map::new();
    fields::extend_with_fields(
        &mut extra,
        &tool.fields,
        fields::TOOL_FUNCTION_STRUCTURE_KEYS,
    )?;
    Ok(CanonicalToolDef {
        name: tool.model_alias.clone(),
        description: tool.description.clone(),
        parameters: (!tool.input_schema.is_null()).then(|| tool.input_schema.clone()),
        extra,
    })
}

fn encode_tool_choice(
    choice: &ToolChoice,
    tools: &[AgentModelTool],
) -> Result<CanonicalToolChoice, ApplicationError> {
    match choice {
        ToolChoice::None => Ok(CanonicalToolChoice::None),
        ToolChoice::Auto => Ok(CanonicalToolChoice::Auto),
        ToolChoice::Required => Ok(CanonicalToolChoice::Required),
        ToolChoice::Specific(tool_id) => {
            let tool = model_tool_for_id(tool_id, tools).ok_or_else(|| {
                ApplicationError::ValidationError(format!(
                    "agent.tool_choice_tool_not_advertised: tool `{tool_id}` is not advertised in this request"
                ))
            })?;
            Ok(CanonicalToolChoice::Specific(tool.model_alias.clone()))
        }
    }
}

fn encode_canonical_message(
    message: &AgentModelMessage,
    tools: &[AgentModelTool],
    call_aliases: &HashMap<&str, &str>,
    adapter: AgentProviderAdapter,
) -> Result<(CanonicalMessage, Vec<Value>), ApplicationError> {
    let mut canonical = CanonicalMessage::new(CanonicalRole::from(message.role));
    let mut tool_images = Vec::new();

    match message.role {
        AgentModelRole::Assistant => {
            canonical.parts = canonical_parts(&message.parts);
            canonical.tool_calls = message
                .parts
                .iter()
                .filter_map(|part| match part {
                    AgentModelContentPart::ToolCall { call } => Some(call),
                    _ => None,
                })
                .map(|call| encode_canonical_tool_call(call, tools))
                .collect::<Result<Vec<_>, _>>()?;
        }
        AgentModelRole::Tool => {
            let result = message
                .parts
                .iter()
                .find_map(|part| match part {
                    AgentModelContentPart::ToolResult { result } => Some(result),
                    _ => None,
                })
                .ok_or_else(|| {
                    ApplicationError::ValidationError(
                        "agent.invalid_model_message: tool message is missing tool result"
                            .to_string(),
                    )
                })?;

            canonical.tool_call_id = Some(result.call_id.clone());
            if !call_aliases.contains_key(result.call_id.as_str()) {
                let name = tool_model_name(&result.tool_id, tools).ok_or_else(|| {
                    ApplicationError::ValidationError(format!(
                        "agent.tool_result_call_missing: no call for tool result `{}`",
                        result.call_id
                    ))
                })?;
                canonical.name = Some(name.to_string());
            }

            let mut text = tool_result_message_content(result);
            let media = message
                .parts
                .iter()
                .filter_map(|part| match part {
                    AgentModelContentPart::Media { value, .. } => Some(value.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            canonical.explicit_content = Some(if media.is_empty() {
                Value::String(text)
            } else if adapter == AgentProviderAdapter::OpenAiCompatible {
                tool_images = media;
                if text.is_empty() {
                    text = "(see attached image)".to_string();
                }
                Value::String(text)
            } else {
                let mut parts = vec![json!({ "type": "text", "text": text })];
                parts.extend(media);
                Value::Array(parts)
            });
        }
        _ => {
            canonical.parts = canonical_parts(&message.parts);
        }
    }

    for part in &message.parts {
        if let AgentModelContentPart::Native { provider, value } = part
            && provider != OPENAI_CONTENT_PART_PROVIDER
        {
            canonical.native.insert(provider.clone(), value.clone());
        }
    }

    // Preserve empty reasoning text: tool-call protocols can require the field.
    let reasoning = message
        .parts
        .iter()
        .filter_map(|part| match part {
            AgentModelContentPart::Reasoning { text, .. } => text.as_deref(),
            _ => None,
        })
        .collect::<Vec<_>>();
    if !reasoning.is_empty() {
        canonical.reasoning_content = Some(reasoning.join("\n\n"));
    }

    fields::merge_fields(
        &mut canonical.extra,
        &message.provider_metadata,
        fields::message_structure_keys(message.role),
    )?;
    canonical.promote_extra_fields();

    Ok((canonical, tool_images))
}

fn canonical_parts(parts: &[AgentModelContentPart]) -> Vec<CanonicalContentPart> {
    parts
        .iter()
        .filter_map(|part| match part {
            AgentModelContentPart::Text { text } => Some(CanonicalContentPart::Text(text.clone())),
            AgentModelContentPart::Media { value, .. } => {
                Some(CanonicalContentPart::Raw(value.clone()))
            }
            AgentModelContentPart::Native { provider, value }
                if provider == OPENAI_CONTENT_PART_PROVIDER =>
            {
                Some(CanonicalContentPart::Raw(value.clone()))
            }
            _ => None,
        })
        .collect()
}

fn encode_canonical_tool_call(
    call: &ToolInvocation,
    tools: &[AgentModelTool],
) -> Result<CanonicalToolCall, ApplicationError> {
    let model_alias = call_model_alias(call, tools)?;
    let mut extra = Map::new();
    fields::merge_fields(
        &mut extra,
        &call.provider_metadata,
        fields::TOOL_CALL_STRUCTURE_KEYS,
    )?;
    let mut tool_call = CanonicalToolCall {
        id: call.call_id.clone(),
        name: model_alias.to_string(),
        arguments: call.arguments.clone(),
        signature: None,
        extra,
    };
    tool_call.promote_signature_from_extra();
    Ok(tool_call)
}

fn model_tool_for_id<'a>(
    tool_id: &ToolId,
    tools: &'a [AgentModelTool],
) -> Option<&'a AgentModelTool> {
    tools.iter().find(|tool| tool.tool_id == *tool_id)
}

pub(crate) fn call_model_alias<'a>(
    call: &'a ToolInvocation,
    tools: &'a [AgentModelTool],
) -> Result<&'a str, ApplicationError> {
    call.provider_metadata
        .get("modelAlias")
        .and_then(Value::as_str)
        .or_else(|| tool_model_name(&call.tool_id, tools))
        .ok_or_else(|| {
            ApplicationError::ValidationError(format!(
                "agent.tool_history_alias_missing: call `{}` has no recorded model alias",
                call.call_id
            ))
        })
}

fn tool_model_name<'a>(tool_id: &'a ToolId, tools: &'a [AgentModelTool]) -> Option<&'a str> {
    model_tool_for_id(tool_id, tools)
        .map(|tool| tool.model_alias.as_str())
        .or_else(|| tool_id.is_prompt().then_some(tool_id.native_name()))
}

fn record_call_aliases<'a>(
    message: &'a AgentModelMessage,
    tools: &'a [AgentModelTool],
    aliases: &mut HashMap<&'a str, &'a str>,
) -> Result<(), ApplicationError> {
    for part in &message.parts {
        if let AgentModelContentPart::ToolCall { call } = part {
            aliases.insert(call.call_id.as_str(), call_model_alias(call, tools)?);
        }
    }
    Ok(())
}

fn tool_result_message_content(result: &AgentToolResult) -> String {
    if result.is_error {
        format!("## Tool error\n\n{}", result.content.trim())
    } else {
        result.content.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_chat_completion_request_populates_canonical_messages_ir() {
        let request = AgentModelRequest {
            payload: json!({
                "chat_completion_source": "claude",
                "model": "claude-sonnet-4-5"
            })
            .as_object()
            .cloned()
            .unwrap(),
            messages: vec![
                AgentModelMessage {
                    role: AgentModelRole::System,
                    parts: vec![AgentModelContentPart::Text {
                        text: "System prompt".to_string(),
                    }],
                    provider_metadata: Value::Null,
                },
                AgentModelMessage {
                    role: AgentModelRole::User,
                    parts: vec![AgentModelContentPart::Text {
                        text: "Hello gateway".to_string(),
                    }],
                    provider_metadata: Value::Null,
                },
            ],
            tools: Vec::new(),
            tool_choice: ToolChoice::Auto,
            provider_state: json!({ "sessionId": "session-ir-1" }),
        };

        let dto = encode_chat_completion_request(&request, false).expect("encode succeeds");
        let canonical = dto
            .canonical_messages
            .expect("canonical_messages IR must be populated");
        assert_eq!(canonical.len(), 2);
        assert_eq!(canonical[0].role, CanonicalRole::System);
        assert_eq!(
            canonical[0].parts,
            vec![CanonicalContentPart::Text("System prompt".to_string())]
        );
        assert_eq!(canonical[1].role, CanonicalRole::User);
        assert_eq!(
            canonical[1].parts,
            vec![CanonicalContentPart::Text("Hello gateway".to_string())]
        );
        let projected: Vec<Value> = canonical
            .into_iter()
            .map(CanonicalMessage::into_openai_value)
            .collect();
        assert_eq!(dto.payload["messages"], Value::Array(projected));
    }

    #[test]
    fn encode_chat_completion_request_promotes_signature_tool_result_and_name_out_of_extra() {
        let prompt_messages =
            crate::services::agent_model_gateway::canonical_request_messages(vec![
                json!({
                    "role": "user",
                    "name": "Alice",
                    "content": "Check status"
                }),
                json!({
                    "role": "assistant",
                    "name": "Planner",
                    "content": "Calling tool",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "signature": "sig-gemini-1",
                        "function": { "name": "check_status", "arguments": "{}" }
                    }]
                }),
                json!({
                    "role": "tool",
                    "tool_call_id": "call_1",
                    "content": "failed",
                    "is_error": true,
                    "error_code": "TIMEOUT",
                    "structured": { "retry": true },
                    "resource_refs": ["resource:1"]
                }),
            ])
            .expect("canonical_request_messages succeeds");

        let request = AgentModelRequest {
            payload: json!({
                "chat_completion_source": "claude",
                "model": "claude-sonnet-4-5"
            })
            .as_object()
            .cloned()
            .unwrap(),
            messages: prompt_messages,
            tools: Vec::new(),
            tool_choice: ToolChoice::Auto,
            provider_state: Value::Null,
        };

        let dto = encode_chat_completion_request(&request, false).expect("encode succeeds");
        let canonical = dto.canonical_messages.expect("canonical_messages present");
        assert_eq!(canonical.len(), 3);

        // Non-tool `name` promoted out of `extra`.
        assert_eq!(canonical[0].trimmed_name(), Some("Alice"));
        assert!(!canonical[0].extra.contains_key("name"));
        assert_eq!(canonical[1].trimmed_name(), Some("Planner"));
        assert!(!canonical[1].extra.contains_key("name"));

        // Tool-call `signature` promoted out of `extra`.
        assert_eq!(canonical[1].tool_calls.len(), 1);
        assert_eq!(
            canonical[1].tool_calls[0].trimmed_signature(),
            Some("sig-gemini-1")
        );
        assert!(!canonical[1].tool_calls[0].extra.contains_key("signature"));

        // Tool-result metadata promoted out of `extra`.
        let meta = canonical[2]
            .tool_result
            .as_ref()
            .expect("tool_result metadata must be promoted");
        assert!(meta.is_error);
        assert_eq!(meta.error_code.as_deref(), Some("TIMEOUT"));
        assert_eq!(meta.structured, Some(json!({ "retry": true })));
        assert_eq!(meta.resource_refs, vec!["resource:1".to_string()]);
        assert!(!canonical[2].extra.contains_key("is_error"));
        assert!(!canonical[2].extra.contains_key("error_code"));
        assert!(!canonical[2].extra.contains_key("structured"));
        assert!(!canonical[2].extra.contains_key("resource_refs"));
    }
}
