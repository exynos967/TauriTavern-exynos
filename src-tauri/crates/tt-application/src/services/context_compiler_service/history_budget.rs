use std::collections::{HashMap, HashSet};

use crate::errors::ApplicationError;
use tt_contracts::observability::{ProvenanceSegmentKind, ProvenanceSourceKind};
use tt_domain::models::agent::{AgentModelContentPart, AgentModelMessage, AgentModelRole};

use super::types::{ContextLimits, PromptAssemblyState};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SequentialTurnItemKind {
    ToolCallTurn {
        call_ids: Vec<String>,
        fields_group_id: Option<u64>,
    },
    ToolResult {
        call_ids: Vec<String>,
        fields_group_id: Option<u64>,
    },
    LegacyToolFloor {
        attach_prev_plain_assistant: bool,
    },
    Other {
        is_plain_assistant: bool,
        fields_group_id: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SequentialTurnGroup {
    pub(super) positions: Vec<usize>,
    pub(super) is_tool_turn: bool,
    pub(super) is_unmatched_tool_result: bool,
}

/// Groups a chronologically ordered message slice into atomic local tool turns and
/// `inChatFieldsGroup` batches without cross-turn `call_id` absorption:
/// - Starting a new tool-call turn immediately closes any prior open tool turn.
/// - `ToolResult` messages attach ONLY to the currently active tool turn when they answer
///   a pending `call_id`; once all pending `call_id`s are answered, the turn closes immediately.
/// - Any non-Tool message outside the active `inChatFieldsGroup` closes the active tool turn.
pub(super) fn group_sequential_tool_turns<T, F>(
    items: &[T],
    mut classify: F,
) -> Vec<SequentialTurnGroup>
where
    F: FnMut(&T) -> SequentialTurnItemKind,
{
    let mut groups = Vec::<SequentialTurnGroup>::new();
    let mut active_tool_turn: Option<(usize, HashSet<String>)> = None;
    let mut active_fields_group: Option<(u64, usize)> = None;
    let mut last_plain_assistant_group: Option<(usize, usize)> = None;

    for (pos, item) in items.iter().enumerate() {
        match classify(item) {
            SequentialTurnItemKind::ToolCallTurn {
                call_ids,
                fields_group_id,
            } => {
                last_plain_assistant_group = None;
                let same_fields_group = fields_group_id.is_some()
                    && active_fields_group
                        .is_some_and(|(active_gid, _)| Some(active_gid) == fields_group_id);

                let group_idx = if same_fields_group {
                    let (_, existing_idx) = active_fields_group.expect("checked above");
                    groups[existing_idx].positions.push(pos);
                    groups[existing_idx].is_tool_turn = true;
                    existing_idx
                } else {
                    active_tool_turn = None;
                    let idx = groups.len();
                    groups.push(SequentialTurnGroup {
                        positions: vec![pos],
                        is_tool_turn: true,
                        is_unmatched_tool_result: false,
                    });
                    active_fields_group = fields_group_id.map(|gid| (gid, idx));
                    idx
                };

                let mut pending: HashSet<String> = call_ids.into_iter().collect();
                if let Some((turn_group_idx, existing_pending)) = active_tool_turn.take()
                    && same_fields_group
                    && turn_group_idx == group_idx
                {
                    pending.extend(existing_pending);
                }
                if !pending.is_empty() {
                    active_tool_turn = Some((group_idx, pending));
                }
            }
            SequentialTurnItemKind::ToolResult {
                call_ids,
                fields_group_id,
            } => {
                last_plain_assistant_group = None;
                let same_fields_group = fields_group_id.is_some()
                    && active_fields_group
                        .is_some_and(|(active_gid, _)| Some(active_gid) == fields_group_id);

                if same_fields_group {
                    let (_, existing_idx) = active_fields_group.expect("checked above");
                    groups[existing_idx].positions.push(pos);
                    if let Some((turn_group_idx, ref mut pending)) = active_tool_turn
                        && turn_group_idx == existing_idx
                    {
                        for cid in &call_ids {
                            pending.remove(cid);
                        }
                        if pending.is_empty() {
                            active_tool_turn = None;
                        }
                    }
                    continue;
                }

                active_fields_group = None;

                let matched_group_idx =
                    if let Some((turn_group_idx, ref mut pending)) = active_tool_turn {
                        let mut matched_any = false;
                        for cid in &call_ids {
                            if pending.remove(cid) {
                                matched_any = true;
                            }
                        }
                        let exhausted = pending.is_empty();
                        if matched_any {
                            if exhausted {
                                active_tool_turn = None;
                            }
                            Some(turn_group_idx)
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                if let Some(group_idx) = matched_group_idx {
                    groups[group_idx].positions.push(pos);
                } else {
                    let idx = groups.len();
                    groups.push(SequentialTurnGroup {
                        positions: vec![pos],
                        is_tool_turn: false,
                        is_unmatched_tool_result: true,
                    });
                    if let Some(gid) = fields_group_id {
                        active_fields_group = Some((gid, idx));
                    }
                }
            }
            SequentialTurnItemKind::LegacyToolFloor {
                attach_prev_plain_assistant,
            } => {
                active_tool_turn = None;
                active_fields_group = None;
                if attach_prev_plain_assistant
                    && let Some((prev_pos, prev_group_idx)) = last_plain_assistant_group.take()
                    && prev_pos + 1 == pos
                {
                    groups[prev_group_idx].positions.push(pos);
                    groups[prev_group_idx].is_tool_turn = true;
                } else {
                    last_plain_assistant_group = None;
                    groups.push(SequentialTurnGroup {
                        positions: vec![pos],
                        is_tool_turn: true,
                        is_unmatched_tool_result: false,
                    });
                }
            }
            SequentialTurnItemKind::Other {
                is_plain_assistant,
                fields_group_id,
            } => {
                let same_fields_group = fields_group_id.is_some()
                    && active_fields_group
                        .is_some_and(|(active_gid, _)| Some(active_gid) == fields_group_id);

                if same_fields_group {
                    let (_, existing_idx) = active_fields_group.expect("checked above");
                    groups[existing_idx].positions.push(pos);
                    last_plain_assistant_group = None;
                } else {
                    active_tool_turn = None;
                    let idx = groups.len();
                    groups.push(SequentialTurnGroup {
                        positions: vec![pos],
                        is_tool_turn: false,
                        is_unmatched_tool_result: false,
                    });
                    active_fields_group = fields_group_id.map(|gid| (gid, idx));
                    last_plain_assistant_group =
                        (is_plain_assistant && fields_group_id.is_none()).then_some((pos, idx));
                }
            }
        }
    }

    groups
}

fn group_evictable_history_turns(
    evictable_indices: &[usize],
    messages: &[AgentModelMessage],
) -> Vec<Vec<usize>> {
    group_sequential_tool_turns(evictable_indices, |&msg_idx| {
        let msg = &messages[msg_idx];
        let fields_group_id = msg
            .provider_metadata
            .get("inChatFieldsGroup")
            .and_then(serde_json::Value::as_u64);

        if msg.role == AgentModelRole::Tool {
            let call_ids: Vec<String> = msg
                .parts
                .iter()
                .filter_map(|part| match part {
                    AgentModelContentPart::ToolResult { result } => {
                        let trimmed = result.call_id.trim();
                        (!trimmed.is_empty()).then(|| trimmed.to_owned())
                    }
                    _ => None,
                })
                .collect();
            return SequentialTurnItemKind::ToolResult {
                call_ids,
                fields_group_id,
            };
        }

        let call_ids: Vec<String> = msg
            .parts
            .iter()
            .filter_map(|part| match part {
                AgentModelContentPart::ToolCall { call } => {
                    let trimmed = call.call_id.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_owned())
                }
                _ => None,
            })
            .collect();
        if !call_ids.is_empty() {
            return SequentialTurnItemKind::ToolCallTurn {
                call_ids,
                fields_group_id,
            };
        }

        SequentialTurnItemKind::Other {
            is_plain_assistant: msg.role == AgentModelRole::Assistant,
            fields_group_id,
        }
    })
    .into_iter()
    .map(|group| {
        group
            .positions
            .into_iter()
            .map(|pos| evictable_indices[pos])
            .collect()
    })
    .collect()
}

/// Enforces the hard context token budget across Segment 2 (`History`) after all segments are assembled.
///
/// Trims oldest chat turns first while preserving:
/// - **Local sequential tool-turn atomicity**: an assistant message with `ToolCall` parts and its
///   immediately following matching `role == "tool"` results are evicted together without ever
///   absorbing matching `call_id`s from later turns.
/// - **Hard budget invariant**: when `context_limits.context > 0`, the final prompt tokens plus
///   `response` and `tool_token_overhead` MUST NOT exceed `context_limits.context`; if fixed
///   non-evictable content exceeds the budget, fails fast with `ApplicationError::ValidationError`.
/// - **Exact provenance alignment**: `assembly.messages`, `assembly.pieces`, `message_index`
///   pointers, `assembly.history_end_index`, and per-segment token totals stay 100% consistent.
pub(super) fn enforce_history_token_budget(
    assembly: &mut PromptAssemblyState,
    context_limits: &ContextLimits,
    tool_token_overhead: usize,
) -> Result<(), ApplicationError> {
    if context_limits.context == 0 {
        return Ok(());
    }

    let max_prompt_tokens = context_limits
        .context
        .saturating_sub(context_limits.response)
        .saturating_sub(tool_token_overhead);
    let current_total =
        assembly.static_prefix_tokens + assembly.history_tokens + assembly.ephemeral_tail_tokens;
    if current_total <= max_prompt_tokens
        && current_total
            .saturating_add(context_limits.response)
            .saturating_add(tool_token_overhead)
            <= context_limits.context
    {
        return Ok(());
    }

    let history_start = assembly.static_prefix_end_index;
    let history_end = assembly.history_end_index.min(assembly.messages.len());
    if history_start < history_end {
        // Identify evictable chat and in-chat preset message indices inside Segment 2 so
        // runtime extension prompts / `@INJECT` / group depth prompts stay untouched while
        // in-chat preset tool turns evict atomically alongside old chat history.
        let mut evictable_index_set = HashSet::<usize>::new();
        let mut tokens_by_msg_idx = HashMap::<usize, usize>::new();
        for piece in &assembly.pieces {
            let Some(msg_idx) = piece.message_index else {
                continue;
            };
            if msg_idx >= history_start && msg_idx < history_end {
                *tokens_by_msg_idx.entry(msg_idx).or_insert(0) += piece.tokens;
                if matches!(
                    piece.source_kind,
                    ProvenanceSourceKind::Chat | ProvenanceSourceKind::Preset
                ) {
                    evictable_index_set.insert(msg_idx);
                }
            }
        }

        if !evictable_index_set.is_empty() {
            let mut evictable_indices: Vec<usize> = evictable_index_set.into_iter().collect();
            evictable_indices.sort_unstable();

            let turn_groups = group_evictable_history_turns(&evictable_indices, &assembly.messages);

            let mut remaining_total = current_total;
            let mut drop_set = HashSet::<usize>::new();

            for group in &turn_groups {
                if remaining_total <= max_prompt_tokens {
                    break;
                }
                let group_tokens: usize = group
                    .iter()
                    .map(|idx| tokens_by_msg_idx.get(idx).copied().unwrap_or(0))
                    .sum();
                for &idx in group {
                    drop_set.insert(idx);
                }
                remaining_total = remaining_total.saturating_sub(group_tokens);
            }

            if !drop_set.is_empty() {
                let old_len = assembly.messages.len();
                let mut index_remap: Vec<Option<usize>> = vec![None; old_len];
                let mut kept_messages = Vec::with_capacity(old_len.saturating_sub(drop_set.len()));
                for (old_idx, msg) in assembly.messages.drain(..).enumerate() {
                    if drop_set.contains(&old_idx) {
                        continue;
                    }
                    let new_idx = kept_messages.len();
                    index_remap[old_idx] = Some(new_idx);
                    kept_messages.push(msg);
                }
                assembly.messages = kept_messages;

                let mut kept_pieces = Vec::with_capacity(assembly.pieces.len());
                for mut piece in assembly.pieces.drain(..) {
                    if let Some(old_idx) = piece.message_index {
                        if drop_set.contains(&old_idx) {
                            continue;
                        }
                        piece.message_index = index_remap.get(old_idx).copied().flatten();
                    }
                    kept_pieces.push(piece);
                }
                assembly.pieces = kept_pieces;

                assembly.history_end_index =
                    assembly.history_end_index.saturating_sub(drop_set.len());
                recompute_segment_token_totals(assembly);
            }
        }
    }

    let final_total =
        assembly.static_prefix_tokens + assembly.history_tokens + assembly.ephemeral_tail_tokens;
    if context_limits.context > 0
        && (final_total > max_prompt_tokens
            || final_total
                .saturating_add(context_limits.response)
                .saturating_add(tool_token_overhead)
                > context_limits.context)
    {
        return Err(ApplicationError::ValidationError(format!(
            "Compiled chat context ({final_total} tokens) plus response ({}) and tool overhead ({tool_token_overhead}) exceeds context limit ({})",
            context_limits.response, context_limits.context
        )));
    }
    Ok(())
}

pub(super) fn recompute_segment_token_totals(assembly: &mut PromptAssemblyState) {
    let mut static_tokens = 0usize;
    let mut history_tokens = 0usize;
    let mut tail_tokens = 0usize;
    for piece in &assembly.pieces {
        match piece.segment {
            ProvenanceSegmentKind::StaticPrefix => static_tokens += piece.tokens,
            ProvenanceSegmentKind::History => history_tokens += piece.tokens,
            ProvenanceSegmentKind::EphemeralTail => tail_tokens += piece.tokens,
        }
    }
    assembly.static_prefix_tokens = static_tokens;
    assembly.history_tokens = history_tokens;
    assembly.ephemeral_tail_tokens = tail_tokens;
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use tt_contracts::observability::ProvenancePieceDto;
    use tt_domain::models::agent::{AgentModelMessage, AgentToolResult};
    use tt_domain::models::tool::{ToolArguments, ToolId, ToolInvocation};

    use super::*;

    fn text_msg(role: AgentModelRole, text: &str) -> AgentModelMessage {
        AgentModelMessage {
            role,
            parts: vec![AgentModelContentPart::Text {
                text: text.to_string(),
            }],
            provider_metadata: Value::Null,
        }
    }

    #[test]
    fn budget_trims_oldest_tool_turn_atomically_and_remaps_provenance() {
        let mut assembly = PromptAssemblyState::default();
        // 0: static prefix (50 tok)
        assembly
            .messages
            .push(text_msg(AgentModelRole::System, "sys"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::StaticPrefix,
            source_kind: ProvenanceSourceKind::Preset,
            identifier: "main".into(),
            label: "Main".into(),
            tokens: 50,
            cache_pinned: true,
            message_index: Some(0),
        });
        assembly.static_prefix_end_index = 1;
        assembly.static_prefix_tokens = 50;

        // 1: old assistant tool call (80 tok)
        assembly.messages.push(AgentModelMessage {
            role: AgentModelRole::Assistant,
            parts: vec![AgentModelContentPart::ToolCall {
                call: ToolInvocation {
                    call_id: "call_old".into(),
                    tool_id: ToolId::prompt("lookup").unwrap(),
                    arguments: ToolArguments::decode(Some(&json!({"q":"old"}))),
                    provider_metadata: json!({"modelAlias":"lookup"}),
                },
            }],
            provider_metadata: Value::Null,
        });
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Chat,
            identifier: "chat:0".into(),
            label: "Message #0".into(),
            tokens: 80,
            cache_pinned: true,
            message_index: Some(1),
        });

        // 2: old tool result (90 tok)
        assembly.messages.push(AgentModelMessage {
            role: AgentModelRole::Tool,
            parts: vec![AgentModelContentPart::ToolResult {
                result: AgentToolResult {
                    call_id: "call_old".into(),
                    tool_id: ToolId::prompt("lookup").unwrap(),
                    content: "old result".into(),
                    structured: Value::Null,
                    is_error: false,
                    error_code: None,
                    resource_refs: Vec::new(),
                    images: Vec::new(),
                },
            }],
            provider_metadata: Value::Null,
        });
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Chat,
            identifier: "chat:1".into(),
            label: "Message #1".into(),
            tokens: 90,
            cache_pinned: true,
            message_index: Some(2),
        });

        // 3: newest user message (40 tok)
        assembly
            .messages
            .push(text_msg(AgentModelRole::User, "latest"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Chat,
            identifier: "chat:2".into(),
            label: "Message #2".into(),
            tokens: 40,
            cache_pinned: true,
            message_index: Some(3),
        });
        assembly.history_end_index = 4;
        assembly.history_tokens = 210;

        // 4: ephemeral tail (30 tok)
        assembly
            .messages
            .push(text_msg(AgentModelRole::System, "tail"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::EphemeralTail,
            source_kind: ProvenanceSourceKind::Preset,
            identifier: "tail".into(),
            label: "Tail".into(),
            tokens: 30,
            cache_pinned: false,
            message_index: Some(4),
        });
        assembly.ephemeral_tail_tokens = 30;

        // context=300, response=100, tool_overhead=50 => max_prompt_tokens = 150
        // static(50) + newest(40) + tail(30) = 120 <= 150 after dropping old tool turn (80+90=170)
        let limits = ContextLimits {
            context: 300,
            response: 100,
            tokenizer_model: "gpt-4o".into(),
        };
        enforce_history_token_budget(&mut assembly, &limits, 50)
            .expect("trimming old tool turn fits within budget");

        assert_eq!(assembly.messages.len(), 3);
        assert_eq!(assembly.static_prefix_end_index, 1);
        assert_eq!(assembly.history_end_index, 2);
        assert_eq!(assembly.history_tokens, 40);
        assert_eq!(
            assembly.static_prefix_tokens
                + assembly.history_tokens
                + assembly.ephemeral_tail_tokens,
            120
        );
        assert!(
            assembly
                .messages
                .iter()
                .all(|m| m.role != AgentModelRole::Tool),
            "no orphaned tool message may remain"
        );
        let tail_piece = assembly
            .pieces
            .iter()
            .find(|p| p.identifier == "tail")
            .unwrap();
        assert_eq!(tail_piece.message_index, Some(2));
        let user_piece = assembly
            .pieces
            .iter()
            .find(|p| p.identifier == "chat:2")
            .unwrap();
        assert_eq!(user_piece.message_index, Some(1));
    }

    #[test]
    fn budget_trims_in_chat_preset_tool_pair_atomically_while_keeping_newer_reminder_and_user() {
        let mut assembly = PromptAssemblyState::default();
        // 0: static prefix (20 tok)
        assembly
            .messages
            .push(text_msg(AgentModelRole::System, "sys"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::StaticPrefix,
            source_kind: ProvenanceSourceKind::Preset,
            identifier: "main".into(),
            label: "Main".into(),
            tokens: 20,
            cache_pinned: true,
            message_index: Some(0),
        });
        assembly.static_prefix_end_index = 1;
        assembly.static_prefix_tokens = 20;

        // 1: old user message (10 tok)
        assembly
            .messages
            .push(text_msg(AgentModelRole::User, "Oldest"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Chat,
            identifier: "chat:0".into(),
            label: "Message #0".into(),
            tokens: 10,
            cache_pinned: true,
            message_index: Some(1),
        });

        // 2: in-chat preset assistant tool call (250 tok)
        assembly.messages.push(AgentModelMessage {
            role: AgentModelRole::Assistant,
            parts: vec![AgentModelContentPart::ToolCall {
                call: ToolInvocation {
                    call_id: "call_1".into(),
                    tool_id: ToolId::prompt("read_state").unwrap(),
                    arguments: ToolArguments::decode(Some(&json!({"target":"hp"}))),
                    provider_metadata: json!({"modelAlias":"read_state"}),
                },
            }],
            provider_metadata: json!({"hasPresetFields": true, "inChatFieldsGroup": 1}),
        });
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Preset,
            identifier: "readStateCall".into(),
            label: "Read state call".into(),
            tokens: 250,
            cache_pinned: false,
            message_index: Some(2),
        });

        // 3: in-chat preset tool result (10 tok)
        assembly.messages.push(AgentModelMessage {
            role: AgentModelRole::Tool,
            parts: vec![AgentModelContentPart::ToolResult {
                result: AgentToolResult {
                    call_id: "call_1".into(),
                    tool_id: ToolId::prompt("tool").unwrap(),
                    content: "hp: 3".into(),
                    structured: Value::Null,
                    is_error: false,
                    error_code: None,
                    resource_refs: Vec::new(),
                    images: Vec::new(),
                },
            }],
            provider_metadata: json!({"hasPresetFields": true, "inChatFieldsGroup": 1, "omitToolName": true}),
        });
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Preset,
            identifier: "readStateResult".into(),
            label: "Read state result".into(),
            tokens: 10,
            cache_pinned: false,
            message_index: Some(3),
        });

        // 4: in-chat preset reminder (10 tok)
        assembly
            .messages
            .push(text_msg(AgentModelRole::System, "Stay in character."));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Preset,
            identifier: "reminder".into(),
            label: "Reminder".into(),
            tokens: 10,
            cache_pinned: false,
            message_index: Some(4),
        });

        // 5: latest user message (10 tok)
        assembly
            .messages
            .push(text_msg(AgentModelRole::User, "Latest"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Chat,
            identifier: "chat:1".into(),
            label: "Message #1".into(),
            tokens: 10,
            cache_pinned: true,
            message_index: Some(5),
        });
        assembly.history_end_index = 6;
        assembly.history_tokens = 290;

        // context=100, response=16 => max_prompt_tokens=84.
        // Dropping chat:0 (10) + [readStateCall (250) + readStateResult (10)] leaves 20+10+10 = 40 <= 84!
        let limits = ContextLimits {
            context: 100,
            response: 16,
            tokenizer_model: "gpt-4o".into(),
        };
        enforce_history_token_budget(&mut assembly, &limits, 0)
            .expect("trimming in-chat preset tool pair fits within budget");

        assert_eq!(assembly.messages.len(), 3);
        assert_eq!(assembly.history_end_index, 3);
        assert!(assembly.messages.iter().all(|m| {
            m.role != AgentModelRole::Tool
                && !m
                    .parts
                    .iter()
                    .any(|p| matches!(p, AgentModelContentPart::ToolCall { .. }))
        }));
        assert_eq!(
            assembly.messages[1].parts[0],
            AgentModelContentPart::Text {
                text: "Stay in character.".to_string()
            }
        );
        assert_eq!(
            assembly.messages[2].parts[0],
            AgentModelContentPart::Text {
                text: "Latest".to_string()
            }
        );
    }

    fn tool_call_msg(call_id: &str, name: &str) -> AgentModelMessage {
        AgentModelMessage {
            role: AgentModelRole::Assistant,
            parts: vec![AgentModelContentPart::ToolCall {
                call: ToolInvocation {
                    call_id: call_id.into(),
                    tool_id: ToolId::prompt(name).unwrap(),
                    arguments: ToolArguments::decode(Some(&json!({}))),
                    provider_metadata: json!({"modelAlias": name}),
                },
            }],
            provider_metadata: Value::Null,
        }
    }

    fn tool_result_msg(call_id: &str, name: &str, content: &str) -> AgentModelMessage {
        AgentModelMessage {
            role: AgentModelRole::Tool,
            parts: vec![AgentModelContentPart::ToolResult {
                result: AgentToolResult {
                    call_id: call_id.into(),
                    tool_id: ToolId::prompt(name).unwrap(),
                    content: content.into(),
                    structured: Value::Null,
                    is_error: false,
                    error_code: None,
                    resource_refs: Vec::new(),
                    images: Vec::new(),
                },
            }],
            provider_metadata: Value::Null,
        }
    }

    #[test]
    fn budget_hard_invariant_never_exempts_overflowing_last_turn() {
        // Codex R1 counterexample:
        // context=8192, response=1024, tool_overhead=1024 => max_prompt_tokens=6144.
        // fixed=5000 + last_turn=2000 = 7000 > 6144 (even though 2000 <= 8192 - 1024).
        let mut assembly = PromptAssemblyState::default();
        assembly
            .messages
            .push(text_msg(AgentModelRole::System, "fixed"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::StaticPrefix,
            source_kind: ProvenanceSourceKind::Preset,
            identifier: "main".into(),
            label: "Main".into(),
            tokens: 5000,
            cache_pinned: true,
            message_index: Some(0),
        });
        assembly.static_prefix_end_index = 1;
        assembly.static_prefix_tokens = 5000;

        assembly
            .messages
            .push(text_msg(AgentModelRole::User, "huge last turn"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Chat,
            identifier: "chat:0".into(),
            label: "Message #0".into(),
            tokens: 2000,
            cache_pinned: true,
            message_index: Some(1),
        });
        assembly.history_end_index = 2;
        assembly.history_tokens = 2000;

        let limits = ContextLimits {
            context: 8192,
            response: 1024,
            tokenizer_model: "gpt-4o".into(),
        };
        enforce_history_token_budget(&mut assembly, &limits, 1024)
            .expect("evicting overflowing last turn restores budget invariant");

        let final_total = assembly.static_prefix_tokens
            + assembly.history_tokens
            + assembly.ephemeral_tail_tokens;
        assert!(
            final_total + 1024 + 1024 <= 8192,
            "final_total ({final_total}) + tool_overhead (1024) + response (1024) must not exceed 8192"
        );
        assert_eq!(final_total, 5000);
        assert_eq!(assembly.messages.len(), 1);
        assert_eq!(assembly.history_end_index, 1);
    }

    #[test]
    fn budget_hard_invariant_rejects_fixed_content_overflow_with_and_without_history() {
        let limits = ContextLimits {
            context: 8192,
            response: 1024,
            tokenizer_model: "gpt-4o".into(),
        };

        // 1. Empty history, fixed static prefix (6500) > max_prompt_tokens (6144).
        let mut empty_hist = PromptAssemblyState::default();
        empty_hist
            .messages
            .push(text_msg(AgentModelRole::System, "huge fixed"));
        empty_hist.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::StaticPrefix,
            source_kind: ProvenanceSourceKind::Preset,
            identifier: "main".into(),
            label: "Main".into(),
            tokens: 6500,
            cache_pinned: true,
            message_index: Some(0),
        });
        empty_hist.static_prefix_end_index = 1;
        empty_hist.history_end_index = 1;
        empty_hist.static_prefix_tokens = 6500;

        let err_empty = enforce_history_token_budget(&mut empty_hist, &limits, 1024)
            .expect_err("fixed overflow with empty history must fail fast");
        assert!(matches!(err_empty, ApplicationError::ValidationError(_)));

        // 2. Non-empty history, even after evicting all history fixed static + tail (6500) > 6144.
        let mut with_hist = PromptAssemblyState::default();
        with_hist
            .messages
            .push(text_msg(AgentModelRole::System, "huge fixed"));
        with_hist.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::StaticPrefix,
            source_kind: ProvenanceSourceKind::Preset,
            identifier: "main".into(),
            label: "Main".into(),
            tokens: 5500,
            cache_pinned: true,
            message_index: Some(0),
        });
        with_hist.static_prefix_end_index = 1;
        with_hist.static_prefix_tokens = 5500;

        with_hist
            .messages
            .push(text_msg(AgentModelRole::User, "chat msg"));
        with_hist.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Chat,
            identifier: "chat:0".into(),
            label: "Message #0".into(),
            tokens: 400,
            cache_pinned: true,
            message_index: Some(1),
        });
        with_hist.history_end_index = 2;
        with_hist.history_tokens = 400;

        with_hist
            .messages
            .push(text_msg(AgentModelRole::System, "fixed tail"));
        with_hist.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::EphemeralTail,
            source_kind: ProvenanceSourceKind::Preset,
            identifier: "tail".into(),
            label: "Tail".into(),
            tokens: 1000,
            cache_pinned: false,
            message_index: Some(2),
        });
        with_hist.ephemeral_tail_tokens = 1000;

        let err_with_hist = enforce_history_token_budget(&mut with_hist, &limits, 1024)
            .expect_err("fixed overflow with non-empty history must fail fast");
        assert!(matches!(
            err_with_hist,
            ApplicationError::ValidationError(_)
        ));
    }

    #[test]
    fn budget_eviction_does_not_absorb_later_turn_with_reused_tool_call_id() {
        let mut assembly = PromptAssemblyState::default();
        // 0: static prefix (20 tok)
        assembly
            .messages
            .push(text_msg(AgentModelRole::System, "sys"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::StaticPrefix,
            source_kind: ProvenanceSourceKind::Preset,
            identifier: "main".into(),
            label: "Main".into(),
            tokens: 20,
            cache_pinned: true,
            message_index: Some(0),
        });
        assembly.static_prefix_end_index = 1;
        assembly.static_prefix_tokens = 20;

        // 1: Turn 1 Assistant(call_1) (80 tok)
        assembly.messages.push(tool_call_msg("call_1", "lookup"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Chat,
            identifier: "chat:0".into(),
            label: "Message #0".into(),
            tokens: 80,
            cache_pinned: true,
            message_index: Some(1),
        });

        // 2: Turn 1 Tool(call_1) (80 tok)
        assembly
            .messages
            .push(tool_result_msg("call_1", "lookup", "turn 1 result"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Chat,
            identifier: "chat:1".into(),
            label: "Message #1".into(),
            tokens: 80,
            cache_pinned: true,
            message_index: Some(2),
        });

        // 3: User (20 tok)
        assembly
            .messages
            .push(text_msg(AgentModelRole::User, "next question"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Chat,
            identifier: "chat:2".into(),
            label: "Message #2".into(),
            tokens: 20,
            cache_pinned: true,
            message_index: Some(3),
        });

        // 4: Turn 2 Assistant(call_1) (40 tok)
        assembly.messages.push(tool_call_msg("call_1", "lookup"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Chat,
            identifier: "chat:3".into(),
            label: "Message #3".into(),
            tokens: 40,
            cache_pinned: true,
            message_index: Some(4),
        });

        // 5: Turn 2 Tool(call_1) (40 tok)
        assembly
            .messages
            .push(tool_result_msg("call_1", "lookup", "turn 2 result"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Chat,
            identifier: "chat:4".into(),
            label: "Message #4".into(),
            tokens: 40,
            cache_pinned: true,
            message_index: Some(5),
        });

        assembly.history_end_index = 6;
        assembly.history_tokens = 260;

        // context=200, response=50 => max_prompt_tokens=150.
        // Evicting Turn 1 (80+80=160) leaves static(20)+user(20)+turn2(40+40)=120 <= 150!
        let limits = ContextLimits {
            context: 200,
            response: 50,
            tokenizer_model: "gpt-4o".into(),
        };
        enforce_history_token_budget(&mut assembly, &limits, 0)
            .expect("evicting turn 1 leaves turn 2 intact within budget");

        assert_eq!(assembly.messages.len(), 4);
        assert_eq!(assembly.history_end_index, 4);
        assert_eq!(assembly.messages[1].role, AgentModelRole::User);
        assert_eq!(assembly.messages[2].role, AgentModelRole::Assistant);
        assert_eq!(assembly.messages[3].role, AgentModelRole::Tool);
        match &assembly.messages[3].parts[0] {
            AgentModelContentPart::ToolResult { result } => {
                assert_eq!(result.call_id, "call_1");
                assert_eq!(result.content, "turn 2 result");
            }
            other => panic!("expected turn 2 ToolResult, got {other:?}"),
        }
    }

    #[test]
    fn sequential_grouping_closes_unanswered_turn_on_next_turn_or_non_tool_and_exhaustion() {
        let items = vec![
            // 0: unanswered Turn 1 call_1
            SequentialTurnItemKind::ToolCallTurn {
                call_ids: vec!["call_1".into()],
                fields_group_id: None,
            },
            // 1: Turn 2 call_1 closes Turn 1 immediately
            SequentialTurnItemKind::ToolCallTurn {
                call_ids: vec!["call_1".into()],
                fields_group_id: None,
            },
            // 2: answers Turn 2 and closes Turn 2 immediately
            SequentialTurnItemKind::ToolResult {
                call_ids: vec!["call_1".into()],
                fields_group_id: None,
            },
            // 3: stray duplicate call_1 result must NOT attach to already-closed Turn 2
            SequentialTurnItemKind::ToolResult {
                call_ids: vec!["call_1".into()],
                fields_group_id: None,
            },
            // 4: unanswered Turn 3 call_2
            SequentialTurnItemKind::ToolCallTurn {
                call_ids: vec!["call_2".into()],
                fields_group_id: None,
            },
            // 5: User message closes Turn 3 immediately
            SequentialTurnItemKind::Other {
                is_plain_assistant: false,
                fields_group_id: None,
            },
            // 6: late ToolResult(call_2) must NOT attach back across User to Turn 3
            SequentialTurnItemKind::ToolResult {
                call_ids: vec!["call_2".into()],
                fields_group_id: None,
            },
        ];

        let groups = group_sequential_tool_turns(&items, |item| item.clone());
        let positions: Vec<Vec<usize>> = groups.iter().map(|g| g.positions.clone()).collect();
        assert_eq!(
            positions,
            vec![vec![0], vec![1, 2], vec![3], vec![4], vec![5], vec![6]]
        );
        assert!(groups[0].is_tool_turn);
        assert!(groups[1].is_tool_turn);
        assert!(groups[2].is_unmatched_tool_result);
        assert!(groups[3].is_tool_turn);
        assert!(!groups[4].is_tool_turn && !groups[4].is_unmatched_tool_result);
        assert!(groups[5].is_unmatched_tool_result);
    }
}
