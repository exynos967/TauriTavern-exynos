use std::collections::{BTreeMap, HashMap, HashSet};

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
use tt_domain::models::preset::{
    INJECTION_POSITION_ATTACH_EXISTING, PROMPT_ROLE_TOOL_DEFINITION, PresetDocument,
    PresetPromptEntry,
};
use tt_domain::models::regex_script::{
    JsRegexFallback, RegexExecutionOptions, RegexPlacement, RegexScript,
};
use tt_domain::models::tool::{ToolArguments, ToolId, ToolInvocation};

use super::ContextCompilerService;
use super::history_budget::{SequentialTurnItemKind, group_sequential_tool_turns};
use super::types::{
    CompileChatContextInput, ContextLimits, PromptAssemblyState, ReasoningPromptConfig,
};

const REASONING_PLACEHOLDER: &str = "\u{200B}";

const NAMES_BEHAVIOR_NONE: i32 = -1;
const NAMES_BEHAVIOR_DEFAULT: i32 = 0;
const NAMES_BEHAVIOR_COMPLETION: i32 = 1;
const NAMES_BEHAVIOR_CONTENT: i32 = 2;

struct HistoryRenderOptions<'a> {
    chat_locator: &'a str,
    user_name: &'a str,
    is_group: bool,
    names_behavior: i32,
    accepts_images: bool,
    reasoning_cfg: &'a ReasoningPromptConfig,
    macros: &'a MacroEngine,
    regex_scripts: &'a [RegexScript],
    js_regex_fallback: Option<&'a dyn JsRegexFallback>,
}

impl ContextCompilerService {
    /// === SEGMENT 2: Append-Only Immutable Chat History & Runtime Extension Prompts ===
    /// Strict invariant: NEVER insert dynamic worldinfo or mutable variable blocks into history.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn assemble_history_and_extensions(
        &self,
        request: &CompileChatContextInput,
        preset_doc: &PresetDocument,
        preset_in_chat_prompts: &[&PresetPromptEntry],
        raw_messages: &[Value],
        effective_extension_prompts: &[ExtensionPromptDto],
        active_char_name: Option<&str>,
        is_group: bool,
        accepts_images: bool,
        reasoning_cfg: &ReasoningPromptConfig,
        template_session: &TemplateSession,
        regex_scripts: &[RegexScript],
        context_limits: &ContextLimits,
        assembly: &mut PromptAssemblyState,
    ) -> Result<(), ApplicationError> {
        let history_macros = template_session.macro_engine_snapshot();
        let chat_locator = format_chat_ref_locator(request.chat_ref.as_ref());
        let user_name = request
            .user_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("User");
        let names_behavior = request
            .names_behavior
            .or(preset_doc.names_behavior)
            .unwrap_or(NAMES_BEHAVIOR_DEFAULT);
        let is_continue = request.continue_mode || request.generation_type == "continue";

        // 1. Validate message record shapes & filter hidden tool owners (`hiddenToolOwners`).
        let mut filtered: Vec<(usize, &Value)> = Vec::with_capacity(raw_messages.len());
        let mut hidden_tool_owners = HashMap::<String, bool>::new();
        for (orig_idx, raw_msg) in raw_messages.iter().enumerate() {
            let obj = raw_msg.as_object().ok_or_else(|| {
                ApplicationError::ValidationError(format!(
                    "context_compiler.invalid_message_record: message at `{chat_locator}` index {orig_idx} must be a JSON object"
                ))
            })?;
            let explicit_role = obj.get("role").and_then(Value::as_str);
            let is_user = obj.get("is_user").and_then(Value::as_bool).unwrap_or(false);
            let is_system = obj
                .get("is_system")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            if explicit_role == Some("tool") {
                if let Some(call_id) = obj
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    && hidden_tool_owners.get(call_id) == Some(&true)
                {
                    continue;
                }
                filtered.push((orig_idx, raw_msg));
                continue;
            }

            if !is_user && let Some(calls) = obj.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    if let Some(id) = call
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        hidden_tool_owners.insert(id.to_owned(), is_system);
                    }
                }
            }

            if is_system
                && explicit_role != Some("system")
                && !has_non_empty_legacy_tool_invocations(obj)
            {
                continue;
            }

            filtered.push((orig_idx, raw_msg));
        }

        // 2. Optionally strip completed tool turns occurring strictly before the latest user message.
        if request.strip_old_tool_calls {
            filtered = strip_old_tool_turns(filtered);
        }

        // 3. Precompute PromptReasoning overlays (reverse scan, newest -> oldest).
        let js_regex_fallback = self.regex_service.js_regex_fallback();
        let reasoning_overlays = compute_reasoning_overlays(
            &filtered,
            is_group,
            active_char_name,
            is_continue,
            reasoning_cfg,
            &history_macros,
            regex_scripts,
            js_regex_fallback,
        )?;

        let render_opts = HistoryRenderOptions {
            chat_locator: &chat_locator,
            user_name,
            is_group,
            names_behavior,
            accepts_images,
            reasoning_cfg,
            macros: &history_macros,
            regex_scripts,
            js_regex_fallback,
        };

        // 4. Convert retained records into `AgentModelMessage`s (handling legacy `tool_invocations`).
        let filtered_len = filtered.len();
        let mut last_emitted_chat_idx: Option<usize> = None;

        for (pos, (orig_idx, raw_msg)) in filtered.into_iter().enumerate() {
            let obj = raw_msg.as_object().expect("validated JSON object");
            let explicit_role = obj.get("role").and_then(Value::as_str);
            let is_user = obj.get("is_user").and_then(Value::as_bool).unwrap_or(false);
            let is_system = obj
                .get("is_system")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            // Legacy ST 1.18 `is_system: true` + non-empty `extra.tool_invocations[]`.
            if has_non_empty_legacy_tool_invocations(obj) {
                if !is_system || is_user || explicit_role == Some("tool") {
                    return Err(ApplicationError::ValidationError(format!(
                        "context_compiler.invalid_legacy_tool_invocations: message at `{chat_locator}` index {orig_idx} has `extra.tool_invocations` outside a legacy system tool floor"
                    )));
                }
                if has_non_empty_tool_calls(obj) {
                    return Err(ApplicationError::ValidationError(format!(
                        "context_compiler.conflicting_tool_fields: message at `{chat_locator}` index {orig_idx} cannot contain both `tool_calls` and `extra.tool_invocations`"
                    )));
                }

                let LegacyToolFloorProjection {
                    call_parts,
                    tool_result_msgs,
                    replay_parts: floor_replay_parts,
                    signature: floor_sig,
                } = project_legacy_tool_invocations(obj, orig_idx, &chat_locator)?;

                // Attach tool calls to an immediately preceding plain Assistant message if adjacent
                // (mirroring `tool-turn-projection.js:154-175`), otherwise emit a synthetic Assistant.
                let can_attach_to_prev = last_emitted_chat_idx
                    .is_some_and(|prev_idx| prev_idx + 1 == orig_idx)
                    && assembly.messages.len() > assembly.static_prefix_end_index
                    && assembly.messages.last().is_some_and(|prev| {
                        prev.role == AgentModelRole::Assistant
                            && !prev
                                .parts
                                .iter()
                                .any(|p| matches!(p, AgentModelContentPart::ToolCall { .. }))
                    });

                if can_attach_to_prev {
                    let prev_idx = assembly.messages.len() - 1;
                    let prev_msg = &mut assembly.messages[prev_idx];
                    prev_msg.parts.extend(call_parts);
                    for part in floor_replay_parts {
                        prev_msg.parts.push(part);
                    }
                    if let Some(sig) = floor_sig {
                        set_provider_metadata_field(
                            &mut prev_msg.provider_metadata,
                            "signature",
                            Value::String(sig),
                        );
                    }
                    let updated_text = message_token_text(prev_msg);
                    let new_tok = self
                        .count_tokens(&context_limits.tokenizer_model, &updated_text)
                        .await;
                    if let Some(piece) = assembly
                        .pieces
                        .iter_mut()
                        .rev()
                        .find(|p| p.message_index == Some(prev_idx))
                    {
                        assembly.history_tokens =
                            assembly.history_tokens.saturating_sub(piece.tokens) + new_tok;
                        piece.tokens = new_tok;
                    }
                } else {
                    let mut parts = call_parts;
                    parts.extend(floor_replay_parts);
                    let mut provider_metadata = Value::Null;
                    if let Some(sig) = floor_sig {
                        set_provider_metadata_field(
                            &mut provider_metadata,
                            "signature",
                            Value::String(sig),
                        );
                    }
                    let synthetic_asst = AgentModelMessage {
                        role: AgentModelRole::Assistant,
                        parts,
                        provider_metadata,
                    };
                    let msg_idx = assembly.messages.len();
                    let tok = self
                        .count_tokens(
                            &context_limits.tokenizer_model,
                            &message_token_text(&synthetic_asst),
                        )
                        .await;
                    assembly.history_tokens += tok;
                    assembly.pieces.push(ProvenancePieceDto {
                        segment: ProvenanceSegmentKind::History,
                        source_kind: ProvenanceSourceKind::Chat,
                        identifier: format!("chat:{orig_idx}:calls"),
                        label: format!("Message #{orig_idx} (tool calls)"),
                        tokens: tok,
                        cache_pinned: true,
                        message_index: Some(msg_idx),
                    });
                    assembly.messages.push(synthetic_asst);
                }

                for (inv_idx, tool_msg) in tool_result_msgs.into_iter().enumerate() {
                    let msg_idx = assembly.messages.len();
                    let tok = self
                        .count_tokens(
                            &context_limits.tokenizer_model,
                            &message_token_text(&tool_msg),
                        )
                        .await;
                    assembly.history_tokens += tok;
                    assembly.pieces.push(ProvenancePieceDto {
                        segment: ProvenanceSegmentKind::History,
                        source_kind: ProvenanceSourceKind::Chat,
                        identifier: format!("chat:{orig_idx}:tool:{inv_idx}"),
                        label: format!("Message #{orig_idx} (tool result #{inv_idx})"),
                        tokens: tok,
                        cache_pinned: true,
                        message_index: Some(msg_idx),
                    });
                    assembly.messages.push(tool_msg);
                }
                last_emitted_chat_idx = Some(orig_idx);
                continue;
            }

            let depth = filtered_len.saturating_sub(1).saturating_sub(pos) as i32;
            let reasoning_overlay = reasoning_overlays.get(&pos);
            let Some(model_msg) = convert_chat_record_to_model_message(
                raw_msg,
                orig_idx,
                depth,
                reasoning_overlay,
                &render_opts,
            )?
            else {
                continue;
            };
            let msg_idx = assembly.messages.len();
            let text_preview = message_token_text(&model_msg);
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, &text_preview)
                .await;
            assembly.history_tokens += tok;
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::History,
                source_kind: ProvenanceSourceKind::Chat,
                identifier: format!("chat:{orig_idx}"),
                label: format!("Message #{orig_idx}"),
                tokens: tok,
                cache_pinned: true,
                message_index: Some(msg_idx),
            });
            assembly.messages.push(model_msg);
            last_emitted_chat_idx = Some(orig_idx);
        }

        // Runtime prompts use ST positions (before prompt, after prompt, in-chat depth),
        // alongside preset in-chat (`injection_position == 1`) entries anchored to the original
        // chat history length.
        let orig_history_len = assembly.messages.len() - assembly.static_prefix_end_index;

        // 1. Insert non-in-chat extension prompts (`position == 2` before prompt, `position == 0` after prompt).
        let mut static_extensions = Vec::new();
        let mut in_chat_inserts: BTreeMap<usize, Vec<InChatInsert>> = BTreeMap::new();

        for (seq, prompt) in effective_extension_prompts.iter().enumerate() {
            if prompt.identifier.starts_with("customWIOutlet_") {
                continue;
            }
            if !matches!(prompt.position, 0..=2) {
                continue;
            }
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
            let message = AgentModelMessage {
                role,
                parts: vec![AgentModelContentPart::Text { text }],
                provider_metadata: Value::Null,
            };
            if prompt.position == 1 {
                let anchor_offset = orig_history_len.saturating_sub(prompt.depth);
                in_chat_inserts
                    .entry(anchor_offset)
                    .or_default()
                    .push(InChatInsert {
                        injection_order: 100,
                        kind_rank: 2,
                        role_rank: 0,
                        seq,
                        source_kind: ProvenanceSourceKind::TemplateInject,
                        identifier: format!("extension:{}", prompt.identifier),
                        label: prompt.identifier.clone(),
                        tokens,
                        message,
                    });
            } else {
                let index = if prompt.position == 2 {
                    0
                } else {
                    assembly.static_prefix_end_index
                };
                static_extensions.push((index, prompt, tokens, message));
            }
        }

        static_extensions.sort_by_key(|(index, _, _, _)| *index);
        for (index, prompt, tokens, message) in static_extensions.into_iter().rev() {
            for piece in &mut assembly.pieces {
                if let Some(i) = &mut piece.message_index
                    && *i >= index
                {
                    *i += 1;
                }
            }
            assembly.static_prefix_end_index += 1;
            assembly.static_prefix_tokens += tokens;
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::TemplateInject,
                identifier: format!("extension:{}", prompt.identifier),
                label: prompt.identifier.clone(),
                tokens,
                cache_pinned: false,
                message_index: Some(index),
            });
            assembly.messages.insert(index, message);
        }

        // 2. Evaluate & validate preset in-chat entries (`injection_position == 1`), assigning
        // a shared atomic group ID to `fields` entries within the same `(depth, injection_order)`.
        let mut fields_group_ids: HashMap<(usize, i32), usize> = HashMap::new();
        let mut next_fields_group_id = 1usize;
        for (seq, entry) in preset_in_chat_prompts.iter().enumerate() {
            let macro_snap = template_session.macro_engine_snapshot();
            let fields = prepare_preset_entry_fields(entry, &macro_snap)?;
            let rendered = template_session
                .evaluate_segment(
                    &entry.content,
                    &format!("preset:{}", entry.identifier),
                    None,
                )
                .await?;
            if fields.is_none() && rendered.trim().is_empty() {
                continue;
            }
            let depth = entry.injection_depth.max(0) as usize;
            let has_fields = fields.is_some();
            let fields_group_id = if has_fields {
                let id = *fields_group_ids
                    .entry((depth, entry.injection_order))
                    .or_insert_with(|| {
                        let allocated = next_fields_group_id;
                        next_fields_group_id += 1;
                        allocated
                    });
                Some(id)
            } else {
                None
            };
            let message = build_preset_entry_message(entry, rendered, fields, fields_group_id)?;
            let tokens = self
                .count_tokens(
                    &context_limits.tokenizer_model,
                    &message_token_text(&message),
                )
                .await;
            let role_rank = match message.role {
                AgentModelRole::Assistant => 0,
                AgentModelRole::User => 1,
                AgentModelRole::System | AgentModelRole::Developer | AgentModelRole::Tool => 2,
            };
            let anchor_offset = orig_history_len.saturating_sub(depth);
            in_chat_inserts
                .entry(anchor_offset)
                .or_default()
                .push(InChatInsert {
                    injection_order: entry.injection_order,
                    kind_rank: if has_fields { 0 } else { 1 },
                    role_rank: if has_fields { 0 } else { role_rank },
                    seq,
                    source_kind: ProvenanceSourceKind::Preset,
                    identifier: entry.identifier.clone(),
                    label: if entry.name.is_empty() {
                        entry.identifier.clone()
                    } else {
                        entry.name.clone()
                    },
                    tokens,
                    message,
                });
        }

        // 3. Splice in-chat inserts from highest anchor offset down to lowest; within each
        // anchor group insert sequentially so chronological order is preserved verbatim.
        for (anchor_offset, mut batch) in in_chat_inserts.into_iter().rev() {
            batch.sort_by_key(|item| {
                (
                    item.injection_order,
                    item.kind_rank,
                    item.role_rank,
                    item.seq,
                )
            });
            let base_idx = assembly.static_prefix_end_index + anchor_offset;
            let batch_len = batch.len();
            for piece in &mut assembly.pieces {
                if let Some(i) = &mut piece.message_index
                    && *i >= base_idx
                {
                    *i += batch_len;
                }
            }
            for (offset, item) in batch.into_iter().enumerate() {
                let final_idx = base_idx + offset;
                assembly.history_tokens += item.tokens;
                assembly.pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::History,
                    source_kind: item.source_kind,
                    identifier: item.identifier,
                    label: item.label,
                    tokens: item.tokens,
                    cache_pinned: false,
                    message_index: Some(final_idx),
                });
                assembly.messages.insert(final_idx, item.message);
            }
        }
        assembly.history_end_index = assembly.messages.len();
        Ok(())
    }
}

struct InChatInsert {
    injection_order: i32,
    kind_rank: u8,
    role_rank: u8,
    seq: usize,
    source_kind: ProvenanceSourceKind,
    identifier: String,
    label: String,
    tokens: usize,
    message: AgentModelMessage,
}

/// Validates and macro-expands custom `fields` on a `PresetPromptEntry` in 100% parity
/// with SillyTavern's `prompt-entry-fields.js::prepareEntryFields`.
pub(super) fn prepare_preset_entry_fields(
    entry: &PresetPromptEntry,
    macro_engine: &MacroEngine,
) -> Result<Option<Map<String, Value>>, ApplicationError> {
    let entry_label = if !entry.name.trim().is_empty() {
        entry.name.as_str()
    } else {
        entry.identifier.as_str()
    };
    let fail =
        |msg: String| ApplicationError::ValidationError(format!("Prompt \"{entry_label}\": {msg}"));

    let mut fields: Option<Map<String, Value>> = match entry.fields.as_ref() {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => {
            let expanded = expand_preset_field_object(map, macro_engine, entry_label)?;
            (!expanded.is_empty()).then_some(expanded)
        }
        Some(_) => return Err(fail("fields must be a JSON object.".to_string())),
    };

    let normalized_role = entry.role.trim().to_ascii_lowercase();
    let owned_keys: &[&str] = if normalized_role == PROMPT_ROLE_TOOL_DEFINITION {
        &["role", "content", "description"]
    } else {
        &["role", "content"]
    };
    if let Some(ref map) = fields {
        for key in owned_keys {
            if map.contains_key(*key) {
                return Err(fail(format!("fields cannot contain \"{key}\".")));
            }
        }
    }

    match normalized_role.as_str() {
        PROMPT_ROLE_TOOL_DEFINITION => {
            let has_name = fields
                .as_ref()
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_name {
                return Err(fail("a tool definition needs a name.".to_string()));
            }
            return Ok(fields);
        }
        "tool" => {
            let has_call_id = fields
                .as_ref()
                .and_then(|f| f.get("tool_call_id"))
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_call_id {
                return Err(fail("a tool response needs a tool_call_id.".to_string()));
            }
        }
        "assistant" => {
            if let Some(ref mut map) = fields
                && let Some(raw_calls) = map.get_mut("tool_calls")
            {
                let Some(calls) = raw_calls.as_array_mut() else {
                    return Err(fail(
                        "tool_calls must be an array of calls, each with an id and a function name."
                            .to_string(),
                    ));
                };
                if !calls.iter().all(is_named_preset_tool_call) {
                    return Err(fail(
                        "tool_calls must be an array of calls, each with an id and a function name."
                            .to_string(),
                    ));
                }
                for call in calls.iter_mut() {
                    serialize_preset_tool_call_arguments(call, entry_label)?;
                }
            }
        }
        _ => {}
    }

    if fields.is_some() && entry.injection_position == INJECTION_POSITION_ATTACH_EXISTING {
        return Err(fail(
            "an entry with fields cannot attach to an existing message.".to_string(),
        ));
    }

    Ok(fields)
}

/// Converts a prepared `role: "tool_definition"` preset entry into an OpenAI function tool schema.
pub(super) fn tool_definition_from_entry(content: &str, mut fields: Map<String, Value>) -> Value {
    let name = fields
        .remove("name")
        .unwrap_or_else(|| Value::String(String::new()));
    let mut function_obj = Map::new();
    function_obj.insert("name".to_string(), name);
    if !content.is_empty() {
        function_obj.insert(
            "description".to_string(),
            Value::String(content.to_string()),
        );
    }
    for (k, v) in fields {
        function_obj.insert(k, v);
    }
    json!({
        "type": "function",
        "function": Value::Object(function_obj),
    })
}

/// Builds a standalone `AgentModelMessage` from a prepared preset prompt entry, preserving
/// role, `tool_calls`, `tool_call_id`, `reasoning_content`, and arbitrary custom `fields`.
pub(super) fn build_preset_entry_message(
    entry: &PresetPromptEntry,
    rendered_content: String,
    fields: Option<Map<String, Value>>,
    in_chat_fields_group: Option<usize>,
) -> Result<AgentModelMessage, ApplicationError> {
    let entry_label = if !entry.name.trim().is_empty() {
        entry.name.as_str()
    } else {
        entry.identifier.as_str()
    };
    let role = match entry.role.trim().to_ascii_lowercase().as_str() {
        "developer" => AgentModelRole::Developer,
        "user" => AgentModelRole::User,
        "assistant" => AgentModelRole::Assistant,
        "tool" => AgentModelRole::Tool,
        _ => AgentModelRole::System,
    };

    let mut provider_metadata = Value::Null;
    if fields.is_some() {
        set_provider_metadata_field(&mut provider_metadata, "hasPresetFields", Value::Bool(true));
    }
    if let Some(gid) = in_chat_fields_group {
        set_provider_metadata_field(
            &mut provider_metadata,
            "inChatFieldsGroup",
            Value::from(gid as u64),
        );
    }

    if role == AgentModelRole::Tool {
        let mut map = fields.unwrap_or_default();
        let call_id = map
            .remove("tool_call_id")
            .and_then(|v| v.as_str().map(str::trim).map(ToOwned::to_owned))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ApplicationError::ValidationError(format!(
                    "Prompt \"{entry_label}\": a tool response needs a tool_call_id."
                ))
            })?;
        let tool_id = match map.get("name").and_then(Value::as_str).map(str::trim) {
            Some(name) if !name.is_empty() => {
                let owned = name.to_owned();
                map.remove("name");
                set_provider_metadata_field(
                    &mut provider_metadata,
                    "toolName",
                    Value::String(owned.clone()),
                );
                parse_required_tool_id(&owned, &format!("Prompt \"{entry_label}\""))?
            }
            _ => {
                set_provider_metadata_field(
                    &mut provider_metadata,
                    "omitToolName",
                    Value::Bool(true),
                );
                ToolId::prompt("tool").expect("static valid tool id")
            }
        };
        if !map.is_empty() {
            set_provider_metadata_field(&mut provider_metadata, "presetFields", Value::Object(map));
        }
        return Ok(AgentModelMessage {
            role: AgentModelRole::Tool,
            parts: vec![AgentModelContentPart::ToolResult {
                result: AgentToolResult {
                    call_id,
                    tool_id,
                    content: rendered_content,
                    structured: Value::Null,
                    is_error: false,
                    error_code: None,
                    resource_refs: Vec::new(),
                    images: Vec::new(),
                },
            }],
            provider_metadata,
        });
    }

    let mut parts = vec![AgentModelContentPart::Text {
        text: rendered_content,
    }];

    if let Some(mut map) = fields {
        if role == AgentModelRole::Assistant
            && let Some(Value::Array(calls)) = map.remove("tool_calls")
        {
            for (call_idx, call) in calls.iter().enumerate() {
                let context_label = format!("Prompt \"{entry_label}\" tool_calls[{call_idx}]");
                let invocation = parse_tool_call_entry(call, &context_label)?;
                parts.push(AgentModelContentPart::ToolCall { call: invocation });
            }
        }
        if let Some(rc_val) = map.remove("reasoning_content") {
            if let Value::String(rc_str) = rc_val {
                parts.push(AgentModelContentPart::Reasoning {
                    text: Some(rc_str),
                    provider_metadata: json!({ "source": "preset_fields" }),
                });
            } else {
                map.insert("reasoning_content".to_string(), rc_val);
            }
        }
        if let Some(name_str) = map
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
        {
            map.remove("name");
            set_provider_metadata_field(
                &mut provider_metadata,
                "messageName",
                Value::String(name_str),
            );
        }
        if !map.is_empty() {
            set_provider_metadata_field(&mut provider_metadata, "presetFields", Value::Object(map));
        }
    }

    Ok(AgentModelMessage {
        role,
        parts,
        provider_metadata,
    })
}

/// Extracts leading `<think>` reasoning blocks from the final Assistant prefill message
/// for Moonshot (`chat_completion_source == "moonshot"`), leaving `prompt_bias`,
/// `continue_prefill`, and entries carrying custom `fields` untouched as plain text.
pub(super) fn extract_moonshot_prefill_reasoning(
    assembly: &mut PromptAssemblyState,
    generation_parameters: &Map<String, Value>,
    reasoning_cfg: &ReasoningPromptConfig,
) {
    let is_moonshot = generation_parameters
        .get("chat_completion_source")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("moonshot"));
    if !is_moonshot {
        return;
    }

    let Some(last) = assembly.messages.last_mut() else {
        return;
    };
    if last.role != AgentModelRole::Assistant {
        return;
    }
    if last
        .provider_metadata
        .get("hasPresetFields")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return;
    }
    if matches!(
        last.provider_metadata
            .get("promptComponent")
            .and_then(Value::as_str),
        Some("promptBias" | "continuePrefill")
    ) {
        return;
    }
    if !last
        .parts
        .iter()
        .all(|p| matches!(p, AgentModelContentPart::Text { .. }))
        || last.parts.is_empty()
    {
        return;
    }

    let full_text: String = last
        .parts
        .iter()
        .filter_map(|p| match p {
            AgentModelContentPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");

    let prefix = reasoning_cfg.prefix.trim();
    let suffix = reasoning_cfg.suffix.trim();
    if prefix.is_empty() || suffix.is_empty() {
        return;
    }
    let trimmed = full_text.trim_start();
    let Some(body) = trimmed.strip_prefix(prefix) else {
        return;
    };
    let (reasoning, content) = match body.find(suffix) {
        Some(end_idx) => (
            body[..end_idx].trim().to_string(),
            body[end_idx + suffix.len()..].trim_start().to_string(),
        ),
        None => (body.trim().to_string(), String::new()),
    };

    last.parts = vec![
        AgentModelContentPart::Text { text: content },
        AgentModelContentPart::Reasoning {
            text: Some(reasoning),
            provider_metadata: json!({ "source": "moonshot_prefill" }),
        },
    ];
}

fn expand_preset_field_value(
    value: &Value,
    macro_engine: &MacroEngine,
    entry_label: &str,
) -> Result<Value, ApplicationError> {
    match value {
        Value::String(s) => macro_engine
            .render(s, MAX_EXPANDED_TEXT_BYTES)
            .map(|cow| Value::String(cow.into_owned()))
            .map_err(|err| {
                ApplicationError::ValidationError(format!(
                    "Prompt \"{entry_label}\": failed to expand macro in fields: {err}"
                ))
            }),
        Value::Array(items) => items
            .iter()
            .map(|item| expand_preset_field_value(item, macro_engine, entry_label))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        Value::Object(map) => {
            expand_preset_field_object(map, macro_engine, entry_label).map(Value::Object)
        }
        other => Ok(other.clone()),
    }
}

fn expand_preset_field_object(
    map: &Map<String, Value>,
    macro_engine: &MacroEngine,
    entry_label: &str,
) -> Result<Map<String, Value>, ApplicationError> {
    let mut expanded = Map::with_capacity(map.len());
    for (key, item) in map {
        let expanded_key = macro_engine
            .render(key, MAX_EXPANDED_TEXT_BYTES)
            .map(std::borrow::Cow::into_owned)
            .map_err(|err| {
                ApplicationError::ValidationError(format!(
                    "Prompt \"{entry_label}\": failed to expand macro in field key `{key}`: {err}"
                ))
            })?;
        if expanded.contains_key(&expanded_key) {
            return Err(ApplicationError::ValidationError(format!(
                "Prompt \"{entry_label}\": fields contain \"{expanded_key}\" twice once macros are replaced."
            )));
        }
        let expanded_val = expand_preset_field_value(item, macro_engine, entry_label)?;
        expanded.insert(expanded_key, expanded_val);
    }
    Ok(expanded)
}

fn is_named_preset_tool_call(call: &Value) -> bool {
    let Some(obj) = call.as_object() else {
        return false;
    };
    let has_id = obj
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let has_func_name = obj
        .get("function")
        .and_then(Value::as_object)
        .and_then(|f| f.get("name"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    has_id && has_func_name
}

fn serialize_preset_tool_call_arguments(
    call: &mut Value,
    entry_label: &str,
) -> Result<(), ApplicationError> {
    if let Some(func) = call.get_mut("function").and_then(Value::as_object_mut)
        && let Some(args) = func.get_mut("arguments")
        && matches!(args, Value::Object(_) | Value::Array(_))
    {
        let serialized = serde_json::to_string(args).map_err(|err| {
            ApplicationError::ValidationError(format!(
                "Prompt \"{entry_label}\": failed to serialize tool_calls function.arguments: {err}"
            ))
        })?;
        *args = Value::String(serialized);
    }
    Ok(())
}

fn format_chat_ref_locator(chat_ref: Option<&AgentChatRef>) -> String {
    match chat_ref {
        Some(AgentChatRef::Character {
            character_id,
            file_name,
        }) => format!("character:{character_id}/{file_name}"),
        Some(AgentChatRef::Group { chat_id }) => format!("group:{chat_id}"),
        None => "inline".to_string(),
    }
}

fn has_non_empty_tool_calls(obj: &Map<String, Value>) -> bool {
    match obj.get("tool_calls") {
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Null) | None => false,
        Some(_) => true,
    }
}

fn has_non_empty_legacy_tool_invocations(obj: &Map<String, Value>) -> bool {
    let Some(extra) = obj.get("extra").and_then(Value::as_object) else {
        return false;
    };
    match extra.get("tool_invocations") {
        None | Some(Value::Null) => false,
        Some(Value::Array(items)) => !items.is_empty(),
        Some(_) => true,
    }
}

fn is_user_record(obj: &Map<String, Value>) -> bool {
    match obj.get("role").and_then(Value::as_str) {
        Some("user") => true,
        Some(_) => false,
        None => obj.get("is_user").and_then(Value::as_bool).unwrap_or(false),
    }
}

fn is_plain_assistant_record(obj: &Map<String, Value>) -> bool {
    let role = obj.get("role").and_then(Value::as_str);
    if role == Some("tool") || role == Some("user") || role == Some("system") {
        return false;
    }
    let is_user = obj.get("is_user").and_then(Value::as_bool).unwrap_or(false);
    let is_system = obj
        .get("is_system")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    !is_user && !is_system && !has_non_empty_tool_calls(obj)
}

/// Strips completed tool turns occurring strictly before the latest user message,
/// reusing the shared local sequential tool-turn state machine so duplicate `call_id`s
/// in later turns are never absorbed into earlier turns.
fn strip_old_tool_turns(filtered: Vec<(usize, &Value)>) -> Vec<(usize, &Value)> {
    let Some(latest_user_pos) = filtered
        .iter()
        .rposition(|(_, msg)| msg.as_object().is_some_and(is_user_record))
    else {
        return filtered;
    };

    let groups = group_sequential_tool_turns(&filtered, |(_, msg)| {
        let Some(obj) = msg.as_object() else {
            return SequentialTurnItemKind::Other {
                is_plain_assistant: false,
                fields_group_id: None,
            };
        };
        let role = obj.get("role").and_then(Value::as_str);
        let is_user = obj.get("is_user").and_then(Value::as_bool).unwrap_or(false);
        let is_system = obj
            .get("is_system")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if role == Some("tool") {
            let call_ids = obj
                .get("tool_call_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| vec![s.to_owned()])
                .unwrap_or_default();
            return SequentialTurnItemKind::ToolResult {
                call_ids,
                fields_group_id: None,
            };
        }

        if !is_user
            && !is_system
            && let Some(calls) = obj.get("tool_calls").and_then(Value::as_array)
            && !calls.is_empty()
        {
            let call_ids: Vec<String> = calls
                .iter()
                .filter_map(|c| {
                    c.get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                })
                .collect();
            return SequentialTurnItemKind::ToolCallTurn {
                call_ids,
                fields_group_id: None,
            };
        }

        if is_system && !is_user && has_non_empty_legacy_tool_invocations(obj) {
            return SequentialTurnItemKind::LegacyToolFloor {
                attach_prev_plain_assistant: true,
            };
        }

        SequentialTurnItemKind::Other {
            is_plain_assistant: is_plain_assistant_record(obj),
            fields_group_id: None,
        }
    });

    let mut stripped = HashSet::<usize>::new();
    for group in groups {
        if (group.is_tool_turn || group.is_unmatched_tool_result)
            && group.positions.iter().all(|&p| p < latest_user_pos)
        {
            stripped.extend(group.positions);
        }
    }

    filtered
        .into_iter()
        .enumerate()
        .filter_map(|(pos, item)| (!stripped.contains(&pos)).then_some(item))
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn compute_reasoning_overlays(
    filtered: &[(usize, &Value)],
    is_group: bool,
    active_char_name: Option<&str>,
    is_continue: bool,
    cfg: &ReasoningPromptConfig,
    macros: &MacroEngine,
    regex_scripts: &[RegexScript],
    js_regex_fallback: Option<&dyn JsRegexFallback>,
) -> Result<HashMap<usize, (String, bool)>, ApplicationError> {
    let mut overlays = HashMap::new();
    if filtered.is_empty() {
        return Ok(overlays);
    }

    let mut counter = 0usize;
    let total = filtered.len();
    for pos in (0..total).rev() {
        let Some(obj) = filtered[pos].1.as_object() else {
            continue;
        };
        if obj.get("role").and_then(Value::as_str) == Some("tool")
            || has_non_empty_legacy_tool_invocations(obj)
        {
            continue;
        }
        let is_prefix = is_continue && pos == total - 1;
        if !is_prefix && (!cfg.add_to_prompts || counter >= cfg.max_additions) {
            break;
        }

        // In group chats, only include reasoning from the currently generating character.
        if is_group && let Some(speaker) = active_char_name.map(str::trim).filter(|s| !s.is_empty())
        {
            let msg_name = obj
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if msg_name != speaker {
                if !cfg.add_to_prompts || counter >= cfg.max_additions {
                    break;
                }
                continue;
            }
        }

        let raw_reasoning = obj
            .get("extra")
            .and_then(Value::as_object)
            .and_then(|e| e.get("reasoning"))
            .and_then(Value::as_str)
            .unwrap_or("");

        if !raw_reasoning.is_empty() && raw_reasoning != REASONING_PLACEHOLDER {
            let depth = (total - 1 - pos) as i32 - i32::from(is_continue);
            let regexed = RegexService::apply_preloaded_scripts_with_fallback(
                regex_scripts,
                raw_reasoning,
                RegexExecutionOptions {
                    placement: Some(RegexPlacement::Reasoning),
                    is_markdown: false,
                    is_prompt: true,
                    is_edit: false,
                    depth: Some(depth),
                },
                Some(macros),
                js_regex_fallback,
            )?;
            if !regexed.is_empty() && regexed != REASONING_PLACEHOLDER {
                overlays.insert(pos, (regexed, is_prefix));
                counter += 1;
            }
        }

        if !cfg.add_to_prompts || counter >= cfg.max_additions {
            break;
        }
    }

    Ok(overlays)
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

fn parse_tool_call_entry(
    call: &Value,
    context_label: &str,
) -> Result<ToolInvocation, ApplicationError> {
    let call_obj = call.as_object().ok_or_else(|| {
        ApplicationError::ValidationError(format!(
            "context_compiler.invalid_tool_call: {context_label} must be a JSON object"
        ))
    })?;
    let call_id = call_obj
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ApplicationError::ValidationError(format!(
                "context_compiler.invalid_tool_call_id: {context_label} is missing a non-empty `id`"
            ))
        })?
        .to_owned();

    // Support both OpenAI wire format (`{ id, type, function: { name, arguments } }`)
    // and SillyTavern `saveFunctionToolTurn` persisted flat format
    // (`{ id, name, parameters, signature, extra_content }`).
    let (name, arguments) = if let Some(func_val) = call_obj.get("function") {
        let func = func_val.as_object().ok_or_else(|| {
            ApplicationError::ValidationError(format!(
                "context_compiler.invalid_tool_call: {context_label} `function` must be a JSON object"
            ))
        })?;
        let name = func
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ApplicationError::ValidationError(format!(
                    "context_compiler.invalid_tool_call_name: {context_label} is missing a non-empty `function.name`"
                ))
            })?;
        let arguments = ToolArguments::decode(func.get("arguments"));
        (name, arguments)
    } else if let Some(flat_name) = call_obj.get("name") {
        let name = flat_name
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ApplicationError::ValidationError(format!(
                    "context_compiler.invalid_tool_call_name: {context_label} is missing a non-empty `name`"
                ))
            })?;
        let raw_args = call_obj
            .get("parameters")
            .or_else(|| call_obj.get("arguments"));
        let arguments = ToolArguments::decode(raw_args);
        (name, arguments)
    } else {
        return Err(ApplicationError::ValidationError(format!(
            "context_compiler.invalid_tool_call: {context_label} is missing `function` object or flat `name`"
        )));
    };

    let tool_id = parse_required_tool_id(name, context_label)?;
    let mut meta = Map::new();
    meta.insert("modelAlias".to_string(), Value::String(name.to_string()));
    if let Some(sig) = call_obj
        .get("signature")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        meta.insert("signature".to_string(), Value::String(sig.to_string()));
    }
    if let Some(extra_content) = call_obj.get("extra_content")
        && !extra_content.is_null()
    {
        meta.insert("extra_content".to_string(), extra_content.clone());
    }
    let mut extra_fields = Map::new();
    for (k, v) in call_obj {
        if !matches!(
            k.as_str(),
            "id" | "type"
                | "function"
                | "name"
                | "parameters"
                | "arguments"
                | "signature"
                | "extra_content"
        ) {
            extra_fields.insert(k.clone(), v.clone());
        }
    }
    if !extra_fields.is_empty() {
        meta.insert("extraFields".to_string(), Value::Object(extra_fields));
    }

    Ok(ToolInvocation {
        call_id,
        tool_id,
        arguments,
        provider_metadata: Value::Object(meta),
    })
}

struct LegacyToolFloorProjection {
    call_parts: Vec<AgentModelContentPart>,
    tool_result_msgs: Vec<AgentModelMessage>,
    replay_parts: Vec<AgentModelContentPart>,
    signature: Option<String>,
}

fn project_legacy_tool_invocations(
    obj: &Map<String, Value>,
    message_index: usize,
    chat_locator: &str,
) -> Result<LegacyToolFloorProjection, ApplicationError> {
    let extra = obj.get("extra").and_then(Value::as_object);
    let raw_invocations = extra.and_then(|e| e.get("tool_invocations"));
    let invocations = raw_invocations.and_then(Value::as_array).ok_or_else(|| {
        ApplicationError::ValidationError(format!(
            "context_compiler.invalid_legacy_tool_invocations: message at `{chat_locator}` index {message_index} `extra.tool_invocations` must be an array"
        ))
    })?;

    let mut seen_ids = HashSet::<String>::new();
    let mut call_parts = Vec::with_capacity(invocations.len());
    let mut tool_msgs = Vec::with_capacity(invocations.len());

    for (inv_idx, inv) in invocations.iter().enumerate() {
        let context_label = format!(
            "legacy tool floor at `{chat_locator}` index {message_index} extra.tool_invocations[{inv_idx}]"
        );
        let inv_obj = inv.as_object().ok_or_else(|| {
            ApplicationError::ValidationError(format!(
                "context_compiler.invalid_legacy_tool_invocation: {context_label} must be a JSON object"
            ))
        })?;
        let invocation = parse_tool_call_entry(inv, &context_label)?;
        if !seen_ids.insert(invocation.call_id.clone()) {
            return Err(ApplicationError::ValidationError(format!(
                "context_compiler.duplicate_tool_call_id: {context_label} duplicates call id `{}`",
                invocation.call_id
            )));
        }

        let alias = invocation
            .provider_metadata
            .get("modelAlias")
            .and_then(Value::as_str)
            .unwrap_or(invocation.tool_id.native_name())
            .to_string();

        let result_text = match inv_obj.get("result") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
        };
        let is_error = match inv_obj
            .get("is_error")
            .or_else(|| inv_obj.get("isError"))
            .or_else(|| inv_obj.get("error"))
        {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(other) => {
                return Err(ApplicationError::ValidationError(format!(
                    "context_compiler.invalid_legacy_tool_invocation: {context_label} has non-boolean `error`: {other}"
                )));
            }
        };

        let call_id = invocation.call_id.clone();
        let tool_id = invocation.tool_id.clone();
        call_parts.push(AgentModelContentPart::ToolCall { call: invocation });
        tool_msgs.push(AgentModelMessage {
            role: AgentModelRole::Tool,
            parts: vec![AgentModelContentPart::ToolResult {
                result: AgentToolResult {
                    call_id,
                    tool_id,
                    content: result_text,
                    structured: Value::Null,
                    is_error,
                    error_code: None,
                    resource_refs: Vec::new(),
                    images: Vec::new(),
                },
            }],
            provider_metadata: json!({ "toolName": alias }),
        });
    }

    let (replay_parts, signature) = extract_message_replay_metadata(obj);
    Ok(LegacyToolFloorProjection {
        call_parts,
        tool_result_msgs: tool_msgs,
        replay_parts,
        signature,
    })
}

fn extract_message_replay_metadata(
    obj: &Map<String, Value>,
) -> (Vec<AgentModelContentPart>, Option<String>) {
    let extra = obj.get("extra").and_then(Value::as_object);
    let mut parts = Vec::new();

    if let Some(reasoning_content) = extra
        .and_then(|e| e.get("tool_reasoning_content"))
        .or_else(|| obj.get("reasoning_content"))
        .and_then(Value::as_str)
    {
        parts.push(AgentModelContentPart::Reasoning {
            text: Some(reasoning_content.to_string()),
            provider_metadata: json!({ "source": "tool_reasoning_content" }),
        });
    }

    if let Some(native_obj) = extra
        .and_then(|e| e.get("native"))
        .or_else(|| obj.get("native"))
        .and_then(Value::as_object)
    {
        for (provider, val) in native_obj {
            parts.push(AgentModelContentPart::Native {
                provider: provider.clone(),
                value: val.clone(),
            });
        }
    }

    let signature = extra
        .and_then(|e| e.get("reasoning_signature"))
        .or_else(|| obj.get("signature"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    (parts, signature)
}

fn set_provider_metadata_field(target: &mut Value, key: &str, value: Value) {
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    if let Some(map) = target.as_object_mut() {
        map.insert(key.to_string(), value);
    }
}

fn sanitize_openai_name(name: &str) -> String {
    let is_valid = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if is_valid {
        return name.to_string();
    }
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
}

fn infer_media_mime(url: &str) -> &str {
    if let Some(rest) = url.strip_prefix("data:")
        && let Some((mime, _)) = rest.split_once(';')
        && !mime.trim().is_empty()
    {
        return mime.trim();
    }
    "image/png"
}

fn extract_media_image_parts(obj: &Map<String, Value>) -> Vec<AgentModelContentPart> {
    let Some(extra) = obj.get("extra").and_then(Value::as_object) else {
        return Vec::new();
    };
    let Some(media_list) = extra.get("media").and_then(Value::as_array) else {
        return Vec::new();
    };
    if media_list.is_empty() {
        return Vec::new();
    }

    let is_gallery = extra
        .get("media_display")
        .and_then(Value::as_str)
        .is_some_and(|d| d.eq_ignore_ascii_case("gallery"));
    let selected: Vec<&Value> = if is_gallery {
        let idx = extra
            .get("media_index")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        media_list.get(idx).into_iter().collect()
    } else {
        media_list.iter().collect()
    };

    let mut parts = Vec::new();
    for item in selected {
        let Some(media_obj) = item.as_object() else {
            continue;
        };
        let media_type = media_obj
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("image");
        if !media_type.eq_ignore_ascii_case("image") {
            continue;
        }
        let Some(url) = media_obj
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        parts.push(AgentModelContentPart::Media {
            mime_type: infer_media_mime(url).to_string(),
            value: json!({
                "type": "image_url",
                "image_url": { "url": url }
            }),
        });
    }
    parts
}

fn append_extra_titles(obj: &Map<String, Value>, rendered_mes: &mut String) {
    let Some(extra) = obj.get("extra").and_then(Value::as_object) else {
        return;
    };
    let mut titles = Vec::<&str>::new();
    if extra.get("append_title").and_then(Value::as_bool) == Some(true)
        && let Some(title) = extra
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    {
        titles.push(title);
    }
    if let Some(media) = extra.get("media").and_then(Value::as_array) {
        for item in media {
            let Some(mobj) = item.as_object() else {
                continue;
            };
            if mobj.get("append_title").and_then(Value::as_bool) == Some(true)
                && let Some(title) = mobj
                    .get("title")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            {
                titles.push(title);
            }
        }
    }
    if !titles.is_empty() {
        rendered_mes.push_str("\n\n");
        rendered_mes.push_str(&titles.join("\n\n"));
    }
}

fn convert_chat_record_to_model_message(
    record: &Value,
    message_index: usize,
    depth: i32,
    reasoning_overlay: Option<&(String, bool)>,
    opts: &HistoryRenderOptions<'_>,
) -> Result<Option<AgentModelMessage>, ApplicationError> {
    let chat_locator = opts.chat_locator;
    let macros = opts.macros;
    let regex_scripts = opts.regex_scripts;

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

    let mut rendered_mes = if let Some(placement) = placement {
        RegexService::apply_preloaded_scripts_with_fallback(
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
            opts.js_regex_fallback,
        )?
    } else {
        macro_rendered
    };

    // First-class Tool result messages (`role == "tool"`).
    if explicit_role == Some("tool") {
        let locator = format!("tool result at `{chat_locator}` index {message_index}");
        if has_non_empty_tool_calls(obj) {
            return Err(ApplicationError::ValidationError(format!(
                "context_compiler.invalid_tool_result: {locator} cannot also contain `tool_calls`"
            )));
        }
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
        let is_error = match obj
            .get("is_error")
            .or_else(|| obj.get("isError"))
            .or_else(|| obj.get("error"))
        {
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

    // Hidden system narration messages in ST (`is_system: true` without explicit tool/system role).
    if is_system && explicit_role != Some("system") {
        return Ok(None);
    }

    let is_narrator = obj
        .get("extra")
        .and_then(Value::as_object)
        .and_then(|e| e.get("type"))
        .and_then(Value::as_str)
        == Some("narrator");

    let role = if is_narrator {
        AgentModelRole::System
    } else {
        match explicit_role {
            Some("system") => AgentModelRole::System,
            Some("user") => AgentModelRole::User,
            Some("assistant") => AgentModelRole::Assistant,
            _ if is_user => AgentModelRole::User,
            _ => AgentModelRole::Assistant,
        }
    };

    if rendered_mes.contains('\r') {
        rendered_mes = rendered_mes.replace('\r', "");
    }
    append_extra_titles(obj, &mut rendered_mes);

    // Apply PromptReasoning overlay when active for this message.
    if let Some((reasoning_text, is_prefix)) = reasoning_overlay {
        let prefix = macros
            .render(&opts.reasoning_cfg.prefix, MAX_EXPANDED_TEXT_BYTES)
            .map(std::borrow::Cow::into_owned)
            .unwrap_or_else(|_| opts.reasoning_cfg.prefix.clone());
        let suffix = macros
            .render(&opts.reasoning_cfg.suffix, MAX_EXPANDED_TEXT_BYTES)
            .map(std::borrow::Cow::into_owned)
            .unwrap_or_else(|_| opts.reasoning_cfg.suffix.clone());
        let separator = macros
            .render(&opts.reasoning_cfg.separator, MAX_EXPANDED_TEXT_BYTES)
            .map(std::borrow::Cow::into_owned)
            .unwrap_or_else(|_| opts.reasoning_cfg.separator.clone());
        if *is_prefix && rendered_mes.is_empty() {
            rendered_mes = format!("{prefix}{reasoning_text}");
        } else {
            rendered_mes = format!("{prefix}{reasoning_text}{suffix}{separator}{rendered_mes}");
        }
    }

    let mut provider_metadata = Value::Null;
    let msg_name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let has_force_avatar = obj
        .get("force_avatar")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());

    // Apply SillyTavern `names_behavior` (`-1=None`, `0=Default`, `1=Completion`, `2=Content`).
    if let Some(name) = msg_name
        && !is_narrator
        && role != AgentModelRole::System
    {
        match opts.names_behavior {
            NAMES_BEHAVIOR_NONE => {}
            NAMES_BEHAVIOR_DEFAULT => {
                if !rendered_mes.is_empty()
                    && ((opts.is_group && name != opts.user_name)
                        || (has_force_avatar && name != opts.user_name))
                {
                    rendered_mes = format!("{name}: {rendered_mes}");
                }
            }
            NAMES_BEHAVIOR_CONTENT => {
                if !rendered_mes.is_empty() {
                    rendered_mes = format!("{name}: {rendered_mes}");
                }
            }
            NAMES_BEHAVIOR_COMPLETION => {
                let sanitized = sanitize_openai_name(name);
                if !sanitized.is_empty() {
                    set_provider_metadata_field(
                        &mut provider_metadata,
                        "messageName",
                        Value::String(sanitized),
                    );
                }
            }
            _ => {}
        }
    }

    let mut parts = Vec::new();
    if !rendered_mes.is_empty() {
        parts.push(AgentModelContentPart::Text { text: rendered_mes });
    }

    if opts.accepts_images {
        parts.extend(extract_media_image_parts(obj));
    }

    // First-class Assistant `tool_calls[]` (dual OpenAI wire & ST flat schema).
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
            let context_label = format!(
                "assistant message at `{chat_locator}` index {message_index} tool_calls[{call_idx}]"
            );
            let invocation = parse_tool_call_entry(call, &context_label)?;
            parts.push(AgentModelContentPart::ToolCall { call: invocation });
        }
    }

    // Preserve provider replay metadata (`tool_reasoning_content`, `native`, `reasoning_signature`).
    if role == AgentModelRole::Assistant {
        let (replay_parts, sig) = extract_message_replay_metadata(obj);
        parts.extend(replay_parts);
        if let Some(sig) = sig {
            set_provider_metadata_field(&mut provider_metadata, "signature", Value::String(sig));
        }
    }

    if parts.is_empty() {
        return Ok(None);
    }

    Ok(Some(AgentModelMessage {
        role,
        parts,
        provider_metadata,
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
    let mut reasoning_parts: Vec<&str> = Vec::new();

    for part in &message.parts {
        match part {
            AgentModelContentPart::Text { text } => texts.push(text.clone()),
            AgentModelContentPart::Media { value, .. } => {
                if value.is_object() {
                    media_parts.push(value.clone());
                }
            }
            AgentModelContentPart::Reasoning { text, .. } => {
                if let Some(t) = text.as_deref() {
                    reasoning_parts.push(t);
                }
            }
            AgentModelContentPart::Native { provider, value } => {
                canonical.native.insert(provider.clone(), value.clone());
            }
            AgentModelContentPart::ToolCall { call } => {
                let alias = call
                    .provider_metadata
                    .get("modelAlias")
                    .and_then(Value::as_str)
                    .unwrap_or(call.tool_id.native_name());
                let signature = call
                    .provider_metadata
                    .get("signature")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let mut extra = Map::new();
                if let Some(extra_content) = call.provider_metadata.get("extra_content")
                    && !extra_content.is_null()
                {
                    extra.insert("extra_content".to_string(), extra_content.clone());
                }
                if let Some(extra_fields) = call
                    .provider_metadata
                    .get("extraFields")
                    .and_then(Value::as_object)
                {
                    for (k, v) in extra_fields {
                        extra.insert(k.clone(), v.clone());
                    }
                }
                canonical.tool_calls.push(CanonicalToolCall {
                    id: call.call_id.clone(),
                    name: alias.to_string(),
                    arguments: call.arguments.clone(),
                    signature,
                    extra,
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

    if !reasoning_parts.is_empty() {
        canonical.reasoning_content = Some(reasoning_parts.join("\n\n"));
    } else if let Some(rc) = message
        .provider_metadata
        .get("toolReasoningContent")
        .or_else(|| message.provider_metadata.get("reasoningContent"))
        .and_then(Value::as_str)
    {
        canonical.reasoning_content = Some(rc.to_string());
    }

    if let Some(native_obj) = message
        .provider_metadata
        .get("native")
        .and_then(Value::as_object)
    {
        for (provider, value) in native_obj {
            canonical
                .native
                .entry(provider.clone())
                .or_insert_with(|| value.clone());
        }
    }

    if let Some(sig) = message
        .provider_metadata
        .get("signature")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        canonical
            .extra
            .insert("signature".to_string(), Value::String(sig.to_string()));
    }

    if canonical.name.is_none()
        && let Some(msg_name) = message
            .provider_metadata
            .get("messageName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        canonical.name = Some(msg_name.to_string());
    }

    if let Some(preset_fields) = message
        .provider_metadata
        .get("presetFields")
        .and_then(Value::as_object)
    {
        for (key, value) in preset_fields {
            canonical.extra.insert(key.clone(), value.clone());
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
    canonical.promote_extra_fields();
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
    if let Some(preset_fields) = message
        .provider_metadata
        .get("presetFields")
        .and_then(Value::as_object)
        && !preset_fields.is_empty()
        && let Ok(serialized) = serde_json::to_string(preset_fields)
    {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&serialized);
    }
    out
}

pub(super) fn message_token_text(message: &AgentModelMessage) -> String {
    let mut out = String::new();
    for part in &message.parts {
        match part {
            AgentModelContentPart::Text { text } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
            AgentModelContentPart::Reasoning { text: Some(t), .. } if !t.is_empty() => {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(t);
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
                let args = call.arguments.encode_for_replay();
                if !args.is_empty() && args != "{}" {
                    out.push(' ');
                    out.push_str(&args);
                }
            }
            _ => {}
        }
    }
    if let Some(preset_fields) = message
        .provider_metadata
        .get("presetFields")
        .and_then(Value::as_object)
        && !preset_fields.is_empty()
        && let Ok(serialized) = serde_json::to_string(preset_fields)
    {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&serialized);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_st_tool_calls_replay_metadata_and_tool_error_bool_roundtrip_wire() {
        let macros = MacroEngine::default();
        let cfg = ReasoningPromptConfig::default();
        let opts = HistoryRenderOptions {
            chat_locator: "character:Alice/tool.jsonl",
            user_name: "Traveler",
            is_group: false,
            names_behavior: NAMES_BEHAVIOR_DEFAULT,
            accepts_images: true,
            reasoning_cfg: &cfg,
            macros: &macros,
            regex_scripts: &[],
            js_regex_fallback: None,
        };

        let assistant_record = json!({
            "name": "Alice",
            "is_user": false,
            "mes": "Checking lore.",
            "tool_calls": [
                {
                    "id": "call_flat_1",
                    "name": "lore.lookup",
                    "parameters": { "topic": "citadel" },
                    "signature": "sig_thought_abc",
                    "extra_content": { "google": { "thought_signature": "opaque_sig" } }
                },
                {
                    "id": "call_wire_2",
                    "type": "function",
                    "function": { "name": "roll_dice", "arguments": "{\"sides\":20}" }
                }
            ],
            "extra": {
                "tool_reasoning_content": "Need citadel context first.",
                "reasoning_signature": "msg_sig_99",
                "native": { "claude": { "thinking_blocks": [{ "type": "thinking" }] } },
                "append_title": true,
                "title": "Scene Note",
                "media": [
                    { "type": "image", "url": "data:image/png;base64,QUJD", "title": "Map", "append_title": true }
                ]
            }
        });
        let asst_msg = convert_chat_record_to_model_message(&assistant_record, 1, 1, None, &opts)
            .expect("convert flat tool_calls assistant")
            .expect("assistant message emitted");
        let asst_wire = agent_message_to_canonical(&asst_msg, 1)
            .expect("canonical assistant")
            .into_openai_value();

        assert_eq!(asst_wire["role"], json!("assistant"));
        assert_eq!(
            asst_wire["reasoning_content"],
            json!("Need citadel context first.")
        );
        assert_eq!(asst_wire["signature"], json!("msg_sig_99"));
        assert_eq!(
            asst_wire["native"]["claude"]["thinking_blocks"][0]["type"],
            json!("thinking")
        );
        assert_eq!(asst_wire["tool_calls"][0]["id"], json!("call_flat_1"));
        assert_eq!(
            asst_wire["tool_calls"][0]["function"]["name"],
            json!("lore.lookup")
        );
        assert_eq!(
            asst_wire["tool_calls"][0]["signature"],
            json!("sig_thought_abc")
        );
        assert_eq!(
            asst_wire["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
            json!("opaque_sig")
        );
        assert_eq!(
            asst_wire["tool_calls"][1]["function"]["name"],
            json!("roll_dice")
        );
        // Multimodal media + appended titles preserved on wire content array.
        let content_arr = asst_wire["content"].as_array().expect("multimodal content");
        let text_block = content_arr[0]["text"].as_str().unwrap();
        assert!(text_block.contains("Checking lore."));
        assert!(text_block.contains("Scene Note"));
        assert!(text_block.contains("Map"));
        assert_eq!(
            content_arr[1]["image_url"]["url"],
            json!("data:image/png;base64,QUJD")
        );

        // ST persisted `role: "tool"` with `error: true`.
        let tool_record = json!({
            "role": "tool",
            "name": "lore.lookup",
            "is_system": true,
            "is_user": false,
            "tool_call_id": "call_flat_1",
            "mes": "Entry missing",
            "error": true
        });
        let tool_msg = convert_chat_record_to_model_message(&tool_record, 2, 0, None, &opts)
            .expect("convert tool result with error: true")
            .expect("tool message emitted");
        let tool_wire = agent_message_to_canonical(&tool_msg, 2)
            .expect("canonical tool")
            .into_openai_value();
        assert_eq!(tool_wire["role"], json!("tool"));
        assert_eq!(tool_wire["tool_call_id"], json!("call_flat_1"));
        assert_eq!(tool_wire["name"], json!("lore.lookup"));
        assert_eq!(tool_wire["is_error"], json!(true));
        assert!(
            tool_wire["content"]
                .as_str()
                .unwrap()
                .contains("## Tool error")
        );
    }

    #[test]
    fn strip_old_tool_turns_keeps_active_turn_and_pure_assistant_history() {
        let old_asst = json!({
            "is_user": false,
            "mes": "Old tool call text",
            "tool_calls": [{ "id": "old_1", "name": "lookup", "parameters": "{}" }]
        });
        let old_tool = json!({
            "role": "tool",
            "tool_call_id": "old_1",
            "name": "lookup",
            "mes": "old result"
        });
        let pure_asst = json!({ "is_user": false, "mes": "Pure narrative stays" });
        let user_msg = json!({ "is_user": true, "mes": "Latest question" });
        let cur_asst = json!({
            "is_user": false,
            "mes": "",
            "tool_calls": [{ "id": "cur_1", "name": "lookup", "parameters": "{}" }]
        });
        let cur_tool = json!({
            "role": "tool",
            "tool_call_id": "cur_1",
            "name": "lookup",
            "mes": "active result"
        });

        let raw = [old_asst, old_tool, pure_asst, user_msg, cur_asst, cur_tool];
        let indexed: Vec<(usize, &Value)> = raw.iter().enumerate().collect();
        let kept = strip_old_tool_turns(indexed);
        let kept_indices: Vec<usize> = kept.into_iter().map(|(i, _)| i).collect();
        assert_eq!(kept_indices, vec![2, 3, 4, 5]);
    }

    #[test]
    fn strip_old_tool_turns_isolates_duplicate_call_ids_across_turns() {
        // Two turns reuse identical `call_1`: Turn 1 must be stripped cleanly while Turn 2
        // (both Assistant call and Tool result) stays 100% intact.
        let turn1_asst = json!({
            "is_user": false,
            "mes": "",
            "tool_calls": [{ "id": "call_1", "name": "lookup", "parameters": "{}" }]
        });
        let turn1_tool = json!({
            "role": "tool",
            "tool_call_id": "call_1",
            "name": "lookup",
            "mes": "turn 1 result"
        });
        let user_msg = json!({ "is_user": true, "mes": "Latest question" });
        let turn2_asst = json!({
            "is_user": false,
            "mes": "",
            "tool_calls": [{ "id": "call_1", "name": "lookup", "parameters": "{}" }]
        });
        let turn2_tool = json!({
            "role": "tool",
            "tool_call_id": "call_1",
            "name": "lookup",
            "mes": "turn 2 result"
        });

        let raw = [turn1_asst, turn1_tool, user_msg, turn2_asst, turn2_tool];
        let indexed: Vec<(usize, &Value)> = raw.iter().enumerate().collect();
        let kept = strip_old_tool_turns(indexed);
        let kept_indices: Vec<usize> = kept.into_iter().map(|(i, _)| i).collect();
        assert_eq!(kept_indices, vec![2, 3, 4]);

        // Unanswered old call_1 before User must NOT absorb Turn 2's Tool(call_1) either.
        let unanswered_old = json!({
            "is_user": false,
            "mes": "",
            "tool_calls": [{ "id": "call_1", "name": "lookup", "parameters": "{}" }]
        });
        let raw_unanswered = [
            unanswered_old,
            raw[2].clone(),
            raw[3].clone(),
            raw[4].clone(),
        ];
        let indexed_unanswered: Vec<(usize, &Value)> = raw_unanswered.iter().enumerate().collect();
        let kept_unanswered = strip_old_tool_turns(indexed_unanswered);
        let kept_unanswered_indices: Vec<usize> =
            kept_unanswered.into_iter().map(|(i, _)| i).collect();
        assert_eq!(kept_unanswered_indices, vec![1, 2, 3]);
    }

    #[test]
    fn names_behavior_and_reasoning_overlay_align_with_sillytavern() {
        let macros = MacroEngine::default();
        let cfg = ReasoningPromptConfig {
            add_to_prompts: true,
            max_additions: 1,
            prefix: "<think>".into(),
            suffix: "</think>".into(),
            separator: "\n".into(),
        };
        let msg = json!({
            "name": "Alice Star",
            "is_user": false,
            "mes": "Hello!",
            "extra": { "reasoning": "Plan quietly" }
        });
        let overlay = ("Plan quietly".to_string(), false);

        // Completion mode (`1`) sets sanitized `name` metadata without prefixing content.
        let completion_opts = HistoryRenderOptions {
            chat_locator: "inline",
            user_name: "Traveler",
            is_group: false,
            names_behavior: NAMES_BEHAVIOR_COMPLETION,
            accepts_images: false,
            reasoning_cfg: &cfg,
            macros: &macros,
            regex_scripts: &[],
            js_regex_fallback: None,
        };
        let comp_msg =
            convert_chat_record_to_model_message(&msg, 0, 0, Some(&overlay), &completion_opts)
                .unwrap()
                .unwrap();
        let comp_wire = agent_message_to_canonical(&comp_msg, 0)
            .unwrap()
            .into_openai_value();
        assert_eq!(comp_wire["name"], json!("Alice_Star"));
        assert_eq!(
            comp_wire["content"],
            json!("<think>Plan quietly</think>\nHello!")
        );

        // Content mode (`2`) prepends `"{name}: "` to content.
        let content_opts = HistoryRenderOptions {
            names_behavior: NAMES_BEHAVIOR_CONTENT,
            ..completion_opts
        };
        let cont_msg = convert_chat_record_to_model_message(&msg, 0, 0, None, &content_opts)
            .unwrap()
            .unwrap();
        let cont_wire = agent_message_to_canonical(&cont_msg, 0)
            .unwrap()
            .into_openai_value();
        assert!(cont_wire.get("name").is_none());
        assert_eq!(cont_wire["content"], json!("Alice Star: Hello!"));
    }
}
