use serde_json::{Map, Value, json};

use crate::errors::ApplicationError;
use crate::services::prompt_template_service::TemplateSession;
use crate::services::regex_service::RegexService;
use tt_contracts::context_compiler::ExtensionPromptDto;
use tt_contracts::llm_ir::{
    CanonicalMessage, CanonicalRole, CanonicalToolCall, CanonicalToolResultMeta,
};
use tt_contracts::observability::{
    ProvenancePieceDto, ProvenanceSegmentKind, ProvenanceSourceKind,
};
use tt_domain::macro_engine::{MAX_EXPANDED_TEXT_BYTES, MacroEngine};
use tt_domain::models::agent::{
    AgentChatRef, AgentModelContentPart, AgentModelMessage, AgentModelRole, AgentToolResult,
};
use tt_domain::models::regex_script::{RegexExecutionOptions, RegexPlacement, RegexScript};
use tt_domain::models::tool::{ToolArguments, ToolId, ToolInvocation};

use super::ContextCompilerService;
use super::types::{ContextLimits, PromptAssemblyState};

impl ContextCompilerService {
    /// === SEGMENT 2: Append-Only Immutable Chat History & Runtime Extension Prompts ===
    /// Strict invariant: NEVER insert dynamic worldinfo or mutable variable blocks into history.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn assemble_history_and_extensions(
        &self,
        chat_ref: &AgentChatRef,
        raw_messages: &[Value],
        extension_prompts: &[ExtensionPromptDto],
        template_session: &TemplateSession,
        regex_scripts: &[RegexScript],
        context_limits: &ContextLimits,
        assembly: &mut PromptAssemblyState,
    ) -> Result<(), ApplicationError> {
        let history_macros = template_session.macro_engine_snapshot();
        let chat_locator = format_chat_ref_locator(chat_ref);
        let total_history = raw_messages.len();
        for (chat_idx, raw_msg) in raw_messages.iter().enumerate() {
            let depth = total_history.saturating_sub(1).saturating_sub(chat_idx) as i32;
            let Some(model_msg) = convert_chat_record_to_model_message(
                raw_msg,
                chat_idx,
                &chat_locator,
                &history_macros,
                regex_scripts,
                depth,
            )?
            else {
                continue;
            };
            let msg_idx = assembly.messages.len();
            let text_preview = message_plain_text(&model_msg);
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, &text_preview)
                .await;
            assembly.history_tokens += tok;
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::History,
                source_kind: ProvenanceSourceKind::Chat,
                identifier: format!("chat:{chat_idx}"),
                label: format!("Message #{chat_idx}"),
                tokens: tok,
                cache_pinned: true,
                message_index: Some(msg_idx),
            });
            assembly.messages.push(model_msg);
        }

        // Runtime prompts use ST positions (before prompt, after prompt, in-chat depth).
        // Insert from the back so equal-depth entries keep their original order.
        let history_len = assembly.messages.len() - assembly.static_prefix_end_index;
        let mut extensions = Vec::new();
        for prompt in extension_prompts {
            let index = match prompt.position {
                2 => 0,
                0 => assembly.static_prefix_end_index,
                1 => assembly.static_prefix_end_index + history_len.saturating_sub(prompt.depth),
                _ => continue,
            };
            let text = template_session
                .evaluate_segment(
                    &prompt.value,
                    &format!("extension:{}", prompt.identifier),
                    None,
                )
                .await?;
            if text.trim().is_empty() {
                continue;
            }
            let tokens = self
                .count_tokens(&context_limits.tokenizer_model, &text)
                .await;
            let role = match prompt.role {
                1 => AgentModelRole::User,
                2 => AgentModelRole::Assistant,
                _ => AgentModelRole::System,
            };
            extensions.push((
                index,
                prompt,
                tokens,
                AgentModelMessage {
                    role,
                    parts: vec![AgentModelContentPart::Text { text }],
                    provider_metadata: Value::Null,
                },
            ));
        }
        extensions.sort_by_key(|(index, _, _, _)| *index);
        for (index, prompt, tokens, message) in extensions.into_iter().rev() {
            for piece in &mut assembly.pieces {
                if let Some(i) = &mut piece.message_index
                    && *i >= index
                {
                    *i += 1;
                }
            }
            let segment = if prompt.position == 1 {
                assembly.history_tokens += tokens;
                ProvenanceSegmentKind::History
            } else {
                assembly.static_prefix_end_index += 1;
                assembly.static_prefix_tokens += tokens;
                ProvenanceSegmentKind::StaticPrefix
            };
            assembly.pieces.push(ProvenancePieceDto {
                segment,
                source_kind: ProvenanceSourceKind::TemplateInject,
                identifier: format!("extension:{}", prompt.identifier),
                label: prompt.identifier.clone(),
                tokens,
                cache_pinned: false,
                message_index: Some(index),
            });
            assembly.messages.insert(index, message);
        }
        assembly.history_end_index = assembly.messages.len();
        Ok(())
    }
}

fn format_chat_ref_locator(chat_ref: &AgentChatRef) -> String {
    match chat_ref {
        AgentChatRef::Character {
            character_id,
            file_name,
        } => format!("character:{character_id}/{file_name}"),
        AgentChatRef::Group { chat_id } => format!("group:{chat_id}"),
    }
}

fn parse_required_tool_id(raw_name: &str, context_label: &str) -> Result<ToolId, ApplicationError> {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return Err(ApplicationError::ValidationError(format!(
            "context_compiler.invalid_tool_name: {context_label} has empty tool name"
        )));
    }
    ToolId::parse(trimmed)
        .or_else(|_| ToolId::prompt(trimmed))
        .map_err(|err| {
            ApplicationError::ValidationError(format!(
                "context_compiler.invalid_tool_name: {context_label} has invalid tool name `{trimmed}`: {err}"
            ))
        })
}

fn convert_chat_record_to_model_message(
    record: &Value,
    message_index: usize,
    chat_locator: &str,
    macros: &MacroEngine,
    regex_scripts: &[RegexScript],
    depth: i32,
) -> Result<Option<AgentModelMessage>, ApplicationError> {
    let obj = record.as_object().ok_or_else(|| {
        ApplicationError::ValidationError(format!(
            "context_compiler.invalid_message_record: message at `{chat_locator}` index {message_index} must be a JSON object"
        ))
    })?;
    let explicit_role = obj.get("role").and_then(Value::as_str);
    let is_user = obj.get("is_user").and_then(Value::as_bool).unwrap_or(false);
    let is_system = obj
        .get("is_system")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mes = obj.get("mes").and_then(Value::as_str).unwrap_or("");
    let macro_rendered = macros
        .render(mes, MAX_EXPANDED_TEXT_BYTES)
        .map(std::borrow::Cow::into_owned)
        .map_err(|err| {
            ApplicationError::ValidationError(format!(
                "context_compiler.macro_render_failed: message at `{chat_locator}` index {message_index}: {err}"
            ))
        })?;

    let placement = if explicit_role == Some("user") || (explicit_role.is_none() && is_user) {
        Some(RegexPlacement::UserInput)
    } else if explicit_role == Some("assistant")
        || (explicit_role.is_none() && !is_user && !is_system)
    {
        Some(RegexPlacement::AiOutput)
    } else {
        None
    };

    let rendered_mes = if let Some(placement) = placement {
        RegexService::apply_preloaded_scripts(
            regex_scripts,
            &macro_rendered,
            RegexExecutionOptions {
                placement: Some(placement),
                is_markdown: false,
                is_prompt: true,
                is_edit: false,
                depth: Some(depth),
            },
            Some(macros),
        )?
    } else {
        macro_rendered
    };

    // First-class Tool result messages (`role == "tool"`).
    if explicit_role == Some("tool") {
        let locator = format!("tool result at `{chat_locator}` index {message_index}");
        let call_id = obj
            .get("tool_call_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ApplicationError::ValidationError(format!(
                    "context_compiler.invalid_tool_result: {locator} is missing a non-empty `tool_call_id`"
                ))
            })?
            .to_owned();
        let (tool_id, provider_metadata) = match obj.get("name") {
            None | Some(Value::Null) => (
                ToolId::prompt("tool").expect("static valid tool id"),
                json!({ "omitToolName": true }),
            ),
            Some(Value::String(raw)) if raw.trim().is_empty() => (
                ToolId::prompt("tool").expect("static valid tool id"),
                json!({ "omitToolName": true }),
            ),
            Some(Value::String(raw)) => {
                let trimmed = raw.trim();
                (
                    parse_required_tool_id(trimmed, &locator)?,
                    json!({ "toolName": trimmed }),
                )
            }
            Some(other) => {
                return Err(ApplicationError::ValidationError(format!(
                    "context_compiler.invalid_tool_name: {locator} has non-string `name`: {other}"
                )));
            }
        };
        let is_error = match obj.get("is_error").or_else(|| obj.get("isError")) {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(other) => {
                return Err(ApplicationError::ValidationError(format!(
                    "context_compiler.invalid_tool_result: {locator} has non-boolean `is_error`: {other}"
                )));
            }
        };
        let error_code = match obj.get("error_code").or_else(|| obj.get("errorCode")) {
            None | Some(Value::Null) => None,
            Some(Value::String(raw)) => {
                let trimmed = raw.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            }
            Some(other) => {
                return Err(ApplicationError::ValidationError(format!(
                    "context_compiler.invalid_tool_result: {locator} has non-string `error_code`: {other}"
                )));
            }
        };
        let structured = obj
            .get("structured")
            .or_else(|| obj.get("structured_content"))
            .or_else(|| obj.get("structuredContent"))
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(Value::Null);
        let resource_refs = match obj.get("resource_refs").or_else(|| obj.get("resourceRefs")) {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .enumerate()
                .map(|(ref_idx, item)| {
                    item.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .ok_or_else(|| {
                            ApplicationError::ValidationError(format!(
                                "context_compiler.invalid_tool_result: {locator} has invalid `resource_refs[{ref_idx}]`: expected non-empty string"
                            ))
                        })
                })
                .collect::<Result<Vec<_>, _>>()?,
            Some(other) => {
                return Err(ApplicationError::ValidationError(format!(
                    "context_compiler.invalid_tool_result: {locator} has non-array `resource_refs`: {other}"
                )));
            }
        };
        let normalized_meta = CanonicalToolResultMeta {
            is_error,
            error_code,
            structured: (!structured.is_null()).then_some(structured),
            resource_refs,
        }
        .normalize_and_validate()
        .map_err(|msg| {
            ApplicationError::ValidationError(format!(
                "context_compiler.invalid_tool_result: {locator}: {msg}"
            ))
        })?;
        return Ok(Some(AgentModelMessage {
            role: AgentModelRole::Tool,
            parts: vec![AgentModelContentPart::ToolResult {
                result: AgentToolResult {
                    call_id,
                    tool_id,
                    content: rendered_mes,
                    structured: normalized_meta.structured.unwrap_or(Value::Null),
                    is_error: normalized_meta.is_error,
                    error_code: normalized_meta.error_code,
                    resource_refs: normalized_meta.resource_refs,
                    images: Vec::new(),
                },
            }],
            provider_metadata,
        }));
    }

    // Hidden system narration messages in ST (`is_system: true` without explicit tool role) are skipped
    // unless `extra.type` is empty and text is non-empty system prompt.
    if is_system && explicit_role != Some("system") {
        return Ok(None);
    }

    let role = match explicit_role {
        Some("system") => AgentModelRole::System,
        Some("user") => AgentModelRole::User,
        Some("assistant") => AgentModelRole::Assistant,
        _ if is_user => AgentModelRole::User,
        _ => AgentModelRole::Assistant,
    };

    let mut parts = Vec::new();
    if !rendered_mes.is_empty() {
        parts.push(AgentModelContentPart::Text { text: rendered_mes });
    }

    // First-class Assistant `tool_calls[]`.
    if role == AgentModelRole::Assistant
        && let Some(raw_calls) = obj.get("tool_calls")
        && !raw_calls.is_null()
    {
        let calls = raw_calls.as_array().ok_or_else(|| {
            ApplicationError::ValidationError(format!(
                "context_compiler.invalid_tool_calls: assistant message at `{chat_locator}` index {message_index} has non-array `tool_calls`"
            ))
        })?;
        for (call_idx, call) in calls.iter().enumerate() {
            let call_obj = call.as_object().ok_or_else(|| {
                ApplicationError::ValidationError(format!(
                    "context_compiler.invalid_tool_call: assistant message at `{chat_locator}` index {message_index} tool_calls[{call_idx}] must be a JSON object"
                ))
            })?;
            let call_id = call_obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ApplicationError::ValidationError(format!(
                        "context_compiler.invalid_tool_call_id: assistant message at `{chat_locator}` index {message_index} tool_calls[{call_idx}] is missing a non-empty `id`"
                    ))
                })?
                .to_owned();
            let func = call_obj
                .get("function")
                .and_then(Value::as_object)
                .ok_or_else(|| {
                    ApplicationError::ValidationError(format!(
                        "context_compiler.invalid_tool_call: assistant message at `{chat_locator}` index {message_index} tool_calls[{call_idx}] is missing `function` object"
                    ))
                })?;
            let name = func
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ApplicationError::ValidationError(format!(
                        "context_compiler.invalid_tool_call_name: assistant message at `{chat_locator}` index {message_index} tool_calls[{call_idx}] is missing a non-empty `function.name`"
                    ))
                })?;
            let arguments = ToolArguments::decode(func.get("arguments"));
            let tool_id = parse_required_tool_id(
                name,
                &format!(
                    "assistant message at `{chat_locator}` index {message_index} tool_calls[{call_idx}]"
                ),
            )?;
            parts.push(AgentModelContentPart::ToolCall {
                call: ToolInvocation {
                    call_id,
                    tool_id,
                    arguments,
                    provider_metadata: json!({ "modelAlias": name }),
                },
            });
        }
    }

    if parts.is_empty() {
        return Ok(None);
    }

    Ok(Some(AgentModelMessage {
        role,
        parts,
        provider_metadata: Value::Null,
    }))
}

fn tool_id_wire_name(tool_id: &ToolId) -> &str {
    if tool_id.is_prompt() {
        tool_id.native_name()
    } else {
        tool_id.as_str()
    }
}

fn tool_result_wire_content(result: &AgentToolResult) -> String {
    let base = if result.content.trim().is_empty() && !result.structured.is_null() {
        serde_json::to_string(&result.structured).unwrap_or_else(|_| result.content.clone())
    } else {
        result.content.clone()
    };
    if !result.is_error {
        return base;
    }
    let trimmed = base.trim();
    if trimmed.starts_with("## Tool error") {
        return base;
    }
    match (
        result
            .error_code
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        trimmed.is_empty(),
    ) {
        (Some(code), true) => format!("## Tool error ({code})"),
        (Some(code), false) => format!("## Tool error ({code})\n\n{trimmed}"),
        (None, true) => "## Tool error".to_string(),
        (None, false) => format!("## Tool error\n\n{trimmed}"),
    }
}

pub(super) fn agent_message_to_canonical(
    message: &AgentModelMessage,
    message_index: usize,
) -> Result<CanonicalMessage, ApplicationError> {
    let role = CanonicalRole::from(message.role);
    let mut canonical = CanonicalMessage::new(role);
    let mut texts = Vec::new();
    let mut media_parts: Vec<Value> = Vec::new();
    for part in &message.parts {
        match part {
            AgentModelContentPart::Text { text } => texts.push(text.clone()),
            AgentModelContentPart::Media { value, .. } => {
                if value.is_object() {
                    media_parts.push(value.clone());
                }
            }
            AgentModelContentPart::ToolCall { call } => {
                let alias = call
                    .provider_metadata
                    .get("modelAlias")
                    .and_then(Value::as_str)
                    .unwrap_or(call.tool_id.native_name());
                canonical.tool_calls.push(CanonicalToolCall {
                    id: call.call_id.clone(),
                    name: alias.to_string(),
                    arguments: call.arguments.clone(),
                    signature: None,
                    extra: Map::new(),
                });
            }
            AgentModelContentPart::ToolResult { result } => {
                canonical.tool_call_id = Some(result.call_id.clone());
                let explicit_name = message
                    .provider_metadata
                    .get("toolName")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let omit_name = message
                    .provider_metadata
                    .get("omitToolName")
                    .and_then(Value::as_bool)
                    == Some(true);
                canonical.name = explicit_name.or_else(|| {
                    (!omit_name).then(|| tool_id_wire_name(&result.tool_id).to_owned())
                });
                let meta = CanonicalToolResultMeta {
                    is_error: result.is_error,
                    error_code: result.error_code.clone(),
                    structured: (!result.structured.is_null()).then(|| result.structured.clone()),
                    resource_refs: result.resource_refs.clone(),
                }
                .normalize_and_validate()
                .map_err(|err| {
                    ApplicationError::ValidationError(format!(
                        "context_compiler.invalid_tool_result: compiled message index {message_index} (tool_call_id `{}`): {err}",
                        result.call_id
                    ))
                })?;
                if !meta.is_empty() {
                    canonical.tool_result = Some(meta);
                }
                texts.push(tool_result_wire_content(result));
            }
            _ => {}
        }
    }
    if !media_parts.is_empty() {
        let mut content_arr =
            Vec::with_capacity(media_parts.len() + usize::from(!texts.is_empty()));
        if !texts.is_empty() {
            content_arr.push(json!({ "type": "text", "text": texts.join("\n") }));
        }
        content_arr.extend(media_parts);
        canonical.explicit_content = Some(Value::Array(content_arr));
    } else if !texts.is_empty() {
        canonical.explicit_content = Some(Value::String(texts.join("\n")));
    }
    Ok(canonical)
}

pub(super) fn message_plain_text(message: &AgentModelMessage) -> String {
    let mut out = String::new();
    for part in &message.parts {
        match part {
            AgentModelContentPart::Text { text } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
            AgentModelContentPart::ToolResult { result } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&tool_result_wire_content(result));
            }
            AgentModelContentPart::ToolCall { call } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(call.tool_id.as_str());
            }
            _ => {}
        }
    }
    out
}
