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

struct Segment2EvictableGroups {
    turn_groups: Vec<Vec<usize>>,
    group_has_chat: Vec<bool>,
    protected_chat_group_idx: Option<usize>,
    protected_tail_start_idx: usize,
    protected_tail_tokens: usize,
    tokens_by_msg_idx: HashMap<usize, usize>,
}

impl Segment2EvictableGroups {
    fn group_tokens(&self, group: &[usize]) -> usize {
        group.iter().fold(0usize, |acc, idx| {
            acc.saturating_add(self.tokens_by_msg_idx.get(idx).copied().unwrap_or(0))
        })
    }
}

/// Identifies evictable Segment 2 (`History`) messages and groups them into atomic turns.
///
/// Shared between [`compute_joint_world_info_available_tokens`] and
/// [`enforce_history_token_budget`] so both phases agree on exact Segment 2 bounds,
/// evictable source kinds (`Chat | Preset`), atomic tool/fields turn boundaries, and the
/// protected tail anchored at the latest real `Chat` turn group (so trailing `depth=0`
/// `Preset` injections never steal protection from the latest user/tool turn).
fn collect_segment2_evictable_groups(assembly: &PromptAssemblyState) -> Segment2EvictableGroups {
    let history_start = assembly.static_prefix_end_index;
    let history_end = assembly.history_end_index.min(assembly.messages.len());
    if history_start >= history_end {
        return Segment2EvictableGroups {
            turn_groups: Vec::new(),
            group_has_chat: Vec::new(),
            protected_chat_group_idx: None,
            protected_tail_start_idx: 0,
            protected_tail_tokens: 0,
            tokens_by_msg_idx: HashMap::new(),
        };
    }

    // Identify evictable chat and in-chat preset message indices inside Segment 2 so
    // runtime extension prompts / `@INJECT` / group depth prompts stay untouched while
    // in-chat preset tool turns evict atomically alongside old chat history.
    let mut evictable_index_set = HashSet::<usize>::new();
    let mut chat_index_set = HashSet::<usize>::new();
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
                if piece.source_kind == ProvenanceSourceKind::Chat {
                    chat_index_set.insert(msg_idx);
                }
            }
        }
    }

    if evictable_index_set.is_empty() {
        return Segment2EvictableGroups {
            turn_groups: Vec::new(),
            group_has_chat: Vec::new(),
            protected_chat_group_idx: None,
            protected_tail_start_idx: 0,
            protected_tail_tokens: 0,
            tokens_by_msg_idx,
        };
    }

    let mut evictable_indices: Vec<usize> = evictable_index_set.into_iter().collect();
    evictable_indices.sort_unstable();
    let turn_groups = group_evictable_history_turns(&evictable_indices, &assembly.messages);
    let group_has_chat: Vec<bool> = turn_groups
        .iter()
        .map(|group| group.iter().any(|idx| chat_index_set.contains(idx)))
        .collect();
    let protected_chat_group_idx = group_has_chat.iter().rposition(|&has_chat| has_chat);
    let protected_tail_start_idx =
        protected_chat_group_idx.unwrap_or_else(|| turn_groups.len().saturating_sub(1));
    let protected_tail_tokens =
        turn_groups[protected_tail_start_idx..]
            .iter()
            .fold(0usize, |acc, group| {
                group.iter().fold(acc, |group_acc, idx| {
                    group_acc.saturating_add(tokens_by_msg_idx.get(idx).copied().unwrap_or(0))
                })
            });

    Segment2EvictableGroups {
        turn_groups,
        group_has_chat,
        protected_chat_group_idx,
        protected_tail_start_idx,
        protected_tail_tokens,
        tokens_by_msg_idx,
    }
}

/// Computes the joint context token headroom available to WorldCompiler before Segment 2 history
/// trimming runs in [`enforce_history_token_budget`].
///
/// Shares [`collect_segment2_evictable_groups`] with `enforce_history_token_budget`:
/// - Returns `usize::MAX` when `context_limits.context == 0` (callers cap via WorldInfo budget).
/// - Reserves fixed non-evictable overhead (`static_prefix`, non-evictable Segment 2 items such
///   as `TemplateInject`/`Worldinfo*`, and already-assembled `ephemeral_tail`).
/// - Protects at least `min(evictable_history_tokens, max(protected_tail_tokens, flexible_pool / 3))`
///   for recent history so the latest real `Chat` atomic turn (together with any trailing `depth=0`
///   `Preset` injections) is never displaced, while single-turn tight budgets remain mathematically
///   identical to `max_prompt_tokens - (static + history + tail)`.
pub(super) fn compute_joint_world_info_available_tokens(
    assembly: &PromptAssemblyState,
    context_limits: &ContextLimits,
    tool_token_overhead: usize,
) -> usize {
    if context_limits.context == 0 {
        return usize::MAX;
    }

    let max_prompt_tokens = context_limits
        .context
        .saturating_sub(context_limits.response)
        .saturating_sub(tool_token_overhead);
    let segment2 = collect_segment2_evictable_groups(assembly);
    let evictable_history_tokens = segment2.turn_groups.iter().fold(0usize, |acc, group| {
        acc.saturating_add(segment2.group_tokens(group))
    });
    let non_evictable_history_tokens = assembly
        .history_tokens
        .saturating_sub(evictable_history_tokens);

    let fixed_non_history = assembly
        .static_prefix_tokens
        .saturating_add(non_evictable_history_tokens)
        .saturating_add(assembly.ephemeral_tail_tokens);
    let flexible_pool = max_prompt_tokens.saturating_sub(fixed_non_history);
    let protected_recent_history_floor =
        evictable_history_tokens.min(segment2.protected_tail_tokens.max(flexible_pool / 3));

    flexible_pool.saturating_sub(protected_recent_history_floor)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct BudgetEnforcementOutcome {
    pub(super) reclaimed_world_compiler_scene_brief: bool,
    pub(super) reclaimed_scene_brief_tokens: usize,
}

/// Identifies standalone `EphemeralTail` messages exclusively owned by
/// `world_compiler:scene_brief` so budget enforcement can reclaim compiled WorldInfo
/// before ever evicting the latest atomic turn group.
fn find_reclaimable_scene_brief_messages(assembly: &PromptAssemblyState) -> Vec<(usize, usize)> {
    let mut brief_tokens_by_msg = HashMap::<usize, usize>::new();
    let mut non_brief_msgs = HashSet::<usize>::new();

    for piece in &assembly.pieces {
        let Some(msg_idx) = piece.message_index else {
            continue;
        };
        if piece.segment == ProvenanceSegmentKind::EphemeralTail
            && piece.identifier == "world_compiler:scene_brief"
        {
            *brief_tokens_by_msg.entry(msg_idx).or_insert(0) += piece.tokens;
        } else {
            non_brief_msgs.insert(msg_idx);
        }
    }

    let mut reclaimable: Vec<(usize, usize)> = brief_tokens_by_msg
        .into_iter()
        .filter(|&(msg_idx, tokens)| {
            tokens > 0
                && msg_idx >= assembly.history_end_index
                && msg_idx < assembly.messages.len()
                && !non_brief_msgs.contains(&msg_idx)
        })
        .collect();
    reclaimable.sort_unstable_by_key(|&(msg_idx, _)| msg_idx);
    reclaimable
}

/// Enforces the hard context token budget across Segment 2 (`History`) after all segments are assembled.
///
/// Trims oldest chat turns first while preserving:
/// - **Local sequential tool-turn atomicity**: an assistant message with `ToolCall` parts and its
///   immediately following matching `role == "tool"` results are evicted together without ever
///   absorbing matching `call_id`s from later turns.
/// - **Latest-turn protection against WorldInfo overflow**: older turn groups are evicted first; if
///   the prompt still overflows, standalone `world_compiler:scene_brief` messages in `EphemeralTail`
///   are reclaimed before ever touching the latest atomic turn group.
/// - **Hard budget invariant**: when `context_limits.context > 0`, the final prompt tokens plus
///   `response` and `tool_token_overhead` MUST NOT exceed `context_limits.context`; if fixed
///   non-evictable content exceeds the budget, fails fast with `ApplicationError::ValidationError`.
/// - **Exact provenance alignment**: `assembly.messages`, `assembly.pieces`, `message_index`
///   pointers, `assembly.history_end_index`, and per-segment token totals stay 100% consistent.
pub(super) fn enforce_history_token_budget(
    assembly: &mut PromptAssemblyState,
    context_limits: &ContextLimits,
    tool_token_overhead: usize,
) -> Result<BudgetEnforcementOutcome, ApplicationError> {
    if context_limits.context == 0 {
        return Ok(BudgetEnforcementOutcome::default());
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
        return Ok(BudgetEnforcementOutcome::default());
    }

    let segment2 = collect_segment2_evictable_groups(assembly);
    let mut remaining_total = current_total;
    let mut drop_set = HashSet::<usize>::new();
    let mut outcome = BudgetEnforcementOutcome::default();

    // 1. Evict older atomic turn groups strictly BEFORE the latest real Chat turn (or the
    //    final group when Segment 2 has no Chat messages).
    for group in &segment2.turn_groups[..segment2.protected_tail_start_idx] {
        if remaining_total <= max_prompt_tokens {
            break;
        }
        let group_tokens = segment2.group_tokens(group);
        for &idx in group {
            drop_set.insert(idx);
        }
        remaining_total = remaining_total.saturating_sub(group_tokens);
    }

    // 2. Hard invariant fallback: reclaim standalone `world_compiler:scene_brief` messages
    //    before ever evicting the latest real Chat turn or trailing `depth=0` preset groups.
    if remaining_total > max_prompt_tokens {
        for (brief_msg_idx, brief_tokens) in find_reclaimable_scene_brief_messages(assembly) {
            if remaining_total <= max_prompt_tokens {
                break;
            }
            drop_set.insert(brief_msg_idx);
            remaining_total = remaining_total.saturating_sub(brief_tokens);
            outcome.reclaimed_world_compiler_scene_brief = true;
            outcome.reclaimed_scene_brief_tokens = outcome
                .reclaimed_scene_brief_tokens
                .saturating_add(brief_tokens);
        }
    }

    // 3. If no reclaimable `world_compiler:scene_brief` remains and we still overflow,
    //    evict standalone trailing non-Chat preset groups after `protected_chat_group_idx`
    //    before ever touching the latest real Chat turn.
    if remaining_total > max_prompt_tokens
        && let Some(chat_idx) = segment2.protected_chat_group_idx
    {
        for (offset, group) in segment2.turn_groups[(chat_idx + 1)..].iter().enumerate() {
            let group_idx = chat_idx + 1 + offset;
            if segment2.group_has_chat[group_idx] {
                continue;
            }
            if remaining_total <= max_prompt_tokens {
                break;
            }
            let group_tokens = segment2.group_tokens(group);
            for &idx in group {
                drop_set.insert(idx);
            }
            remaining_total = remaining_total.saturating_sub(group_tokens);
        }
    }

    // 4. Only when no reclaimable `world_compiler:scene_brief` or trailing preset remains and
    //    `fixed_non_evictable + protected_group` still exceeds `max_prompt_tokens`, evict the
    //    protected group to uphold the hard context budget invariant (identical to WI-off).
    if remaining_total > max_prompt_tokens
        && let Some(protected_group) = segment2.turn_groups.get(segment2.protected_tail_start_idx)
    {
        for &idx in protected_group {
            drop_set.insert(idx);
        }
    }

    if !drop_set.is_empty() {
        let dropped_history_count = drop_set
            .iter()
            .filter(|&&idx| {
                idx >= assembly.static_prefix_end_index && idx < assembly.history_end_index
            })
            .count();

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

        assembly.history_end_index = assembly
            .history_end_index
            .saturating_sub(dropped_history_count);
        recompute_segment_token_totals(assembly);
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
    Ok(outcome)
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

    #[test]
    fn joint_world_info_budget_handles_zero_context_and_single_turn_tight_cap() {
        let mut assembly = PromptAssemblyState::default();
        assembly
            .messages
            .push(text_msg(AgentModelRole::System, "sys"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::StaticPrefix,
            source_kind: ProvenanceSourceKind::Preset,
            identifier: "main".into(),
            label: "Main".into(),
            tokens: 60,
            cache_pinned: true,
            message_index: Some(0),
        });
        assembly.static_prefix_end_index = 1;
        assembly.static_prefix_tokens = 60;

        assembly
            .messages
            .push(text_msg(AgentModelRole::User, "single turn"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Chat,
            identifier: "chat:0".into(),
            label: "Message #0".into(),
            tokens: 40,
            cache_pinned: true,
            message_index: Some(1),
        });
        assembly.history_end_index = 2;
        assembly.history_tokens = 40;

        // Unlimited context (`context == 0`) defers cap to caller's total WorldInfo budget.
        let unlimited = ContextLimits {
            context: 0,
            response: 128,
            tokenizer_model: "gpt-4o".into(),
        };
        assert_eq!(
            compute_joint_world_info_available_tokens(&assembly, &unlimited, 20),
            usize::MAX
        );

        // Single-turn tight 100-token remaining context:
        // context=300, response=80, tool=20 => max_prompt=200; static(60)+single_turn(40)=100 => 100 exact.
        let tight = ContextLimits {
            context: 300,
            response: 80,
            tokenizer_model: "gpt-4o".into(),
        };
        assert_eq!(
            compute_joint_world_info_available_tokens(&assembly, &tight, 20),
            100
        );
    }

    #[test]
    fn joint_world_info_budget_unlocks_pool_in_long_history_while_protecting_latest_tool_turn_and_non_evictable()
     {
        let mut assembly = PromptAssemblyState::default();
        // 0: static prefix (100 tok)
        assembly
            .messages
            .push(text_msg(AgentModelRole::System, "sys"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::StaticPrefix,
            source_kind: ProvenanceSourceKind::Preset,
            identifier: "main".into(),
            label: "Main".into(),
            tokens: 100,
            cache_pinned: true,
            message_index: Some(0),
        });
        assembly.static_prefix_end_index = 1;
        assembly.static_prefix_tokens = 100;

        // 1..=20: 20 old evictable chat turns (150 tok each = 3,000 tok > 2,048 window)
        for i in 0..20 {
            let msg_idx = assembly.messages.len();
            assembly.messages.push(text_msg(
                if i % 2 == 0 {
                    AgentModelRole::User
                } else {
                    AgentModelRole::Assistant
                },
                "old turn",
            ));
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::History,
                source_kind: ProvenanceSourceKind::Chat,
                identifier: format!("chat:{i}"),
                label: format!("Message #{i}"),
                tokens: 150,
                cache_pinned: true,
                message_index: Some(msg_idx),
            });
        }

        // 21: non-evictable extension/@INJECT prompt inside Segment 2 (80 tok)
        let ext_idx = assembly.messages.len();
        assembly
            .messages
            .push(text_msg(AgentModelRole::System, "extension prompt"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::TemplateInject,
            identifier: "ext:depth".into(),
            label: "Extension".into(),
            tokens: 80,
            cache_pinned: false,
            message_index: Some(ext_idx),
        });

        // 22..=23: latest atomic tool turn (250 + 250 = 500 tok)
        let call_idx = assembly.messages.len();
        assembly.messages.push(tool_call_msg("call_latest", "scan"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Chat,
            identifier: "chat:20".into(),
            label: "Tool Call".into(),
            tokens: 250,
            cache_pinned: true,
            message_index: Some(call_idx),
        });
        let res_idx = assembly.messages.len();
        assembly
            .messages
            .push(tool_result_msg("call_latest", "scan", "ok"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Chat,
            identifier: "chat:21".into(),
            label: "Tool Result".into(),
            tokens: 250,
            cache_pinned: true,
            message_index: Some(res_idx),
        });

        assembly.history_end_index = assembly.messages.len();
        assembly.history_tokens = 3_000 + 80 + 500;
        assembly.ephemeral_tail_tokens = 20;

        // context=2048, response=248, tool=100 => max_prompt=1700.
        // fixed_non_history = static(100) + non_evictable_history(80) + tail(20) = 200.
        // flexible_pool = 1700 - 200 = 1500.
        // latest_turn_group_tokens = 250 + 250 = 500 == flexible_pool / 3 (500).
        // protected_recent_history_floor = min(3500, max(500, 500)) = 500.
        // available = 1500 - 500 = 1000.
        let limits = ContextLimits {
            context: 2048,
            response: 248,
            tokenizer_model: "gpt-4o".into(),
        };
        assert_eq!(
            compute_joint_world_info_available_tokens(&assembly, &limits, 100),
            1000
        );
    }

    #[test]
    fn joint_world_info_budget_protects_oversized_latest_turn_without_starving_or_overflowing() {
        let mut assembly = PromptAssemblyState::default();
        assembly
            .messages
            .push(text_msg(AgentModelRole::System, "sys"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::StaticPrefix,
            source_kind: ProvenanceSourceKind::Preset,
            identifier: "main".into(),
            label: "Main".into(),
            tokens: 100,
            cache_pinned: true,
            message_index: Some(0),
        });
        assembly.static_prefix_end_index = 1;
        assembly.static_prefix_tokens = 100;

        // Old turn (1,000 tok) + huge latest user turn (1,200 tok)
        assembly
            .messages
            .push(text_msg(AgentModelRole::User, "old"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Chat,
            identifier: "chat:0".into(),
            label: "Old".into(),
            tokens: 1_000,
            cache_pinned: true,
            message_index: Some(1),
        });
        assembly
            .messages
            .push(text_msg(AgentModelRole::User, "huge latest"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Chat,
            identifier: "chat:1".into(),
            label: "Latest".into(),
            tokens: 1_200,
            cache_pinned: true,
            message_index: Some(2),
        });
        assembly.history_end_index = 3;
        assembly.history_tokens = 2_200;

        // context=2048, response=248 => max_prompt=1800, flexible_pool=1700.
        // latest_turn_group_tokens=1200 > flexible_pool/3 (566) => protected=1200 => available=500.
        let limits = ContextLimits {
            context: 2048,
            response: 248,
            tokenizer_model: "gpt-4o".into(),
        };
        assert_eq!(
            compute_joint_world_info_available_tokens(&assembly, &limits, 0),
            500
        );

        // If latest turn exceeds flexible_pool (e.g. context=1400, response=200 => flexible_pool=1100),
        // available saturates safely to 0.
        let overflowing = ContextLimits {
            context: 1400,
            response: 200,
            tokenizer_model: "gpt-4o".into(),
        };
        assert_eq!(
            compute_joint_world_info_available_tokens(&assembly, &overflowing, 0),
            0
        );
    }

    #[test]
    fn budget_fallback_reclaims_world_compiler_scene_brief_before_evicting_latest_atomic_tool_turn()
    {
        // Reproduces Codex P1-01 counterexample directly against `enforce_history_token_budget`:
        // max_prompt_tokens = 1_000 = static(200) + old_history(600) + latest_tool_turn(150+150)
        // + world_compiler:scene_brief(500) + post_wi_dynamic_inject(100).
        // Evicting old_history(600) leaves 1_100 > 1_000; fallback MUST reclaim scene_brief(500)
        // instead of evicting the latest atomic ToolCall+ToolResult turn (300)!
        let mut assembly = PromptAssemblyState::default();

        // 0: static prefix (200 tok)
        assembly
            .messages
            .push(text_msg(AgentModelRole::System, "static prefix"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::StaticPrefix,
            source_kind: ProvenanceSourceKind::Preset,
            identifier: "main".into(),
            label: "Main".into(),
            tokens: 200,
            cache_pinned: true,
            message_index: Some(0),
        });
        assembly.static_prefix_end_index = 1;
        assembly.static_prefix_tokens = 200;

        // 1: old history (600 tok)
        assembly
            .messages
            .push(text_msg(AgentModelRole::User, "old history"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Chat,
            identifier: "chat:0".into(),
            label: "Old".into(),
            tokens: 600,
            cache_pinned: true,
            message_index: Some(1),
        });

        // 2..=3: latest atomic tool turn (150 + 150 = 300 tok)
        assembly
            .messages
            .push(tool_call_msg("call_latest", "inspect"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Chat,
            identifier: "chat:1".into(),
            label: "Latest Call".into(),
            tokens: 150,
            cache_pinned: true,
            message_index: Some(2),
        });
        assembly
            .messages
            .push(tool_result_msg("call_latest", "inspect", "tool payload"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Chat,
            identifier: "chat:2".into(),
            label: "Latest Result".into(),
            tokens: 150,
            cache_pinned: true,
            message_index: Some(3),
        });
        assembly.history_end_index = 4;
        assembly.history_tokens = 900;

        // 4: standalone world_compiler:scene_brief (500 tok)
        assembly.messages.push(text_msg(
            AgentModelRole::System,
            "<scene_brief>lore</scene_brief>",
        ));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::EphemeralTail,
            source_kind: ProvenanceSourceKind::WorldinfoL2,
            identifier: "world_compiler:scene_brief".into(),
            label: "World Compiler Scene Brief".into(),
            tokens: 500,
            cache_pinned: false,
            message_index: Some(4),
        });

        // 5: post-WI dynamic @INJECT (100 tok)
        assembly
            .messages
            .push(text_msg(AgentModelRole::System, "dynamic inject"));
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::EphemeralTail,
            source_kind: ProvenanceSourceKind::TemplateInject,
            identifier: "dyn_inject".into(),
            label: "Dynamic Inject".into(),
            tokens: 100,
            cache_pinned: false,
            message_index: Some(5),
        });
        assembly.ephemeral_tail_tokens = 600;

        let limits = ContextLimits {
            context: 1_200,
            response: 200,
            tokenizer_model: "gpt-4o".into(),
        };
        let outcome = enforce_history_token_budget(&mut assembly, &limits, 0)
            .expect("reclaiming scene_brief preserves latest atomic tool turn within budget");

        assert!(outcome.reclaimed_world_compiler_scene_brief);
        assert_eq!(outcome.reclaimed_scene_brief_tokens, 500);
        assert_eq!(assembly.static_prefix_end_index, 1);
        assert_eq!(assembly.history_end_index, 3);
        assert_eq!(assembly.messages.len(), 4);
        assert_eq!(assembly.static_prefix_tokens, 200);
        assert_eq!(assembly.history_tokens, 300);
        assert_eq!(assembly.ephemeral_tail_tokens, 100);
        assert_eq!(assembly.messages[1].role, AgentModelRole::Assistant);
        assert_eq!(assembly.messages[2].role, AgentModelRole::Tool);
        assert!(
            assembly
                .pieces
                .iter()
                .all(|p| p.identifier != "world_compiler:scene_brief"),
            "reclaimed scene_brief piece must be removed"
        );
        let dyn_piece = assembly
            .pieces
            .iter()
            .find(|p| p.identifier == "dyn_inject")
            .expect("dynamic inject preserved");
        assert_eq!(dyn_piece.message_index, Some(3));
        assert_eq!(
            assembly.messages[3].parts[0],
            AgentModelContentPart::Text {
                text: "dynamic inject".to_string()
            }
        );
    }

    #[test]
    fn depth0_preset_never_steals_protected_tail_budget_or_eviction_priority_from_latest_chat() {
        // Codex P1-R2-01 counterexample:
        // available = 1000, old = 800, latest_user = 600, depth=0 preset = 20.
        let make_base_assembly = || {
            let mut assembly = PromptAssemblyState::default();
            assembly
                .messages
                .push(text_msg(AgentModelRole::User, "old history"));
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::History,
                source_kind: ProvenanceSourceKind::Chat,
                identifier: "chat:0".into(),
                label: "Old".into(),
                tokens: 800,
                cache_pinned: true,
                message_index: Some(0),
            });
            assembly
                .messages
                .push(text_msg(AgentModelRole::User, "latest user turn"));
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::History,
                source_kind: ProvenanceSourceKind::Chat,
                identifier: "chat:1".into(),
                label: "Latest".into(),
                tokens: 600,
                cache_pinned: true,
                message_index: Some(1),
            });
            assembly
                .messages
                .push(text_msg(AgentModelRole::System, "depth0 preset"));
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::History,
                source_kind: ProvenanceSourceKind::Preset,
                identifier: "depth0_guard".into(),
                label: "Depth0 Guard".into(),
                tokens: 20,
                cache_pinned: false,
                message_index: Some(2),
            });
            assembly.history_end_index = 3;
            assembly.history_tokens = 1420;
            assembly
        };

        let limits = ContextLimits {
            context: 1000,
            response: 0,
            tokenizer_model: "gpt-4o".into(),
        };
        let assembly = make_base_assembly();
        let segment2 = collect_segment2_evictable_groups(&assembly);
        assert_eq!(segment2.group_has_chat, vec![true, true, false]);
        assert_eq!(segment2.protected_chat_group_idx, Some(1));
        assert_eq!(segment2.protected_tail_start_idx, 1);
        assert_eq!(segment2.protected_tail_tokens, 620);

        // Joint headroom reserves both latest_user (600) + depth=0 preset (20) = 620 => 380 exact.
        assert_eq!(
            compute_joint_world_info_available_tokens(&assembly, &limits, 0),
            380
        );

        // Add a 380-token scene_brief -> evicting old (800) keeps latest_user (600) + depth0 (20)
        // + scene_brief (380) = 1000 <= 1000.
        let mut exact_fit = make_base_assembly();
        exact_fit.messages.push(text_msg(
            AgentModelRole::System,
            "<scene_brief>ok</scene_brief>",
        ));
        exact_fit.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::EphemeralTail,
            source_kind: ProvenanceSourceKind::WorldinfoL2,
            identifier: "world_compiler:scene_brief".into(),
            label: "Scene Brief".into(),
            tokens: 380,
            cache_pinned: false,
            message_index: Some(3),
        });
        exact_fit.ephemeral_tail_tokens = 380;

        let outcome_fit =
            enforce_history_token_budget(&mut exact_fit, &limits, 0).expect("exact fit succeeds");
        assert!(!outcome_fit.reclaimed_world_compiler_scene_brief);
        assert_eq!(exact_fit.messages.len(), 3);
        assert_eq!(exact_fit.history_end_index, 2);
        assert_eq!(exact_fit.history_tokens, 620);
        assert_eq!(exact_fit.ephemeral_tail_tokens, 380);

        // Overflowing scene_brief (500 tok) MUST be reclaimed in Stage 2 before touching either
        // latest_user or depth=0 preset!
        let mut overflow_brief = make_base_assembly();
        overflow_brief.messages.push(text_msg(
            AgentModelRole::System,
            "<scene_brief>oversized</scene_brief>",
        ));
        overflow_brief.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::EphemeralTail,
            source_kind: ProvenanceSourceKind::WorldinfoL2,
            identifier: "world_compiler:scene_brief".into(),
            label: "Scene Brief".into(),
            tokens: 500,
            cache_pinned: false,
            message_index: Some(3),
        });
        overflow_brief.ephemeral_tail_tokens = 500;

        let outcome_reclaim = enforce_history_token_budget(&mut overflow_brief, &limits, 0)
            .expect("reclaiming scene_brief protects latest user and depth0 preset");
        assert!(outcome_reclaim.reclaimed_world_compiler_scene_brief);
        assert_eq!(outcome_reclaim.reclaimed_scene_brief_tokens, 500);
        assert_eq!(overflow_brief.messages.len(), 2);
        assert_eq!(overflow_brief.history_end_index, 2);
        assert_eq!(overflow_brief.history_tokens, 620);
        assert_eq!(overflow_brief.ephemeral_tail_tokens, 0);

        // When even without scene_brief, `latest_user (600) + huge_depth0_preset (500) > 1000`,
        // Stage 3 evicts the trailing preset before ever touching `latest_user`!
        let mut oversized_trailing_preset = make_base_assembly();
        oversized_trailing_preset.pieces[2].tokens = 500;
        oversized_trailing_preset.history_tokens = 800 + 600 + 500;
        let outcome_stage3 =
            enforce_history_token_budget(&mut oversized_trailing_preset, &limits, 0)
                .expect("stage 3 evicts trailing preset to preserve latest chat turn");
        assert!(!outcome_stage3.reclaimed_world_compiler_scene_brief);
        assert_eq!(oversized_trailing_preset.messages.len(), 1);
        assert_eq!(oversized_trailing_preset.history_end_index, 1);
        assert_eq!(oversized_trailing_preset.history_tokens, 600);
        assert_eq!(
            oversized_trailing_preset.messages[0].parts[0],
            AgentModelContentPart::Text {
                text: "latest user turn".to_string()
            }
        );
    }
}
