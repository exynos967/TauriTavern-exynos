use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::services::hashing::hex_lower;
use tt_ports::repositories::prompt_cache_repository::PromptDigestSnapshot;

const PROMPT_CACHE_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DigestLocation {
    Tool {
        index: usize,
    },
    System {
        index: usize,
    },
    Message {
        message_index: usize,
        block_index: usize,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct PromptCacheAnchors {
    pub static_prefix_end_index: Option<usize>,
    pub history_end_index: Option<usize>,
}

#[cfg(test)]
fn apply_claude_prompt_caching(
    payload: &mut Value,
    previous: Option<&PromptDigestSnapshot>,
    ttl: &str,
) -> PromptDigestSnapshot {
    apply_claude_prompt_caching_with_anchors(payload, previous, ttl, PromptCacheAnchors::default())
}

pub(super) fn apply_claude_prompt_caching_with_anchors(
    payload: &mut Value,
    previous: Option<&PromptDigestSnapshot>,
    ttl: &str,
    anchors: PromptCacheAnchors,
) -> PromptDigestSnapshot {
    apply_claude_prompt_caching_with_options(
        payload,
        previous,
        ttl,
        ClaudePromptCachingMode::AutomaticPlusExplicit,
        anchors,
    )
}

#[cfg(test)]
fn apply_claude_explicit_prompt_caching(
    payload: &mut Value,
    previous: Option<&PromptDigestSnapshot>,
    ttl: &str,
) -> PromptDigestSnapshot {
    apply_claude_explicit_prompt_caching_with_anchors(
        payload,
        previous,
        ttl,
        PromptCacheAnchors::default(),
    )
}

pub(super) fn apply_claude_explicit_prompt_caching_with_anchors(
    payload: &mut Value,
    previous: Option<&PromptDigestSnapshot>,
    ttl: &str,
    anchors: PromptCacheAnchors,
) -> PromptDigestSnapshot {
    apply_claude_prompt_caching_with_options(
        payload,
        previous,
        ttl,
        ClaudePromptCachingMode::ExplicitOnly,
        anchors,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaudePromptCachingMode {
    AutomaticPlusExplicit,
    ExplicitOnly,
}

fn apply_claude_prompt_caching_with_options(
    payload: &mut Value,
    previous: Option<&PromptDigestSnapshot>,
    ttl: &str,
    mode: ClaudePromptCachingMode,
    anchors: PromptCacheAnchors,
) -> PromptDigestSnapshot {
    let (locations, snapshot) = collect_digests(payload, true, false);
    if snapshot.digests.is_empty() {
        return snapshot;
    }

    let Some(object) = payload.as_object_mut() else {
        return snapshot;
    };

    let automatic_root = mode == ClaudePromptCachingMode::AutomaticPlusExplicit;
    if automatic_root {
        object.insert("cache_control".to_string(), cache_control(ttl));
    }

    let last_message_location = last_message_location(&locations);
    let max_explicit_breakpoints = if automatic_root { 3 } else { 4 };
    let mut explicit_breakpoints = Vec::new();

    if mode == ClaudePromptCachingMode::ExplicitOnly
        && let Some(location) = last_tool_location(&locations)
    {
        insert_unique_breakpoint(
            payload,
            &mut explicit_breakpoints,
            location,
            ttl,
            max_explicit_breakpoints,
        );
    }

    if let Some(location) = find_claude_system_break_location(payload) {
        insert_unique_breakpoint(
            payload,
            &mut explicit_breakpoints,
            location,
            ttl,
            max_explicit_breakpoints,
        );
    }

    if let Some(location) = find_claude_pre_history_break_location(payload)
        && Some(location) != last_message_location
    {
        insert_unique_breakpoint(
            payload,
            &mut explicit_breakpoints,
            location,
            ttl,
            max_explicit_breakpoints,
        );
    }

    // When `ContextCompilerService` provides explicit `History` end anchor, align a breakpoint
    // directly on the stable tail of Append-only History (adjusted for extracted `system` blocks).
    let extracted_system_count = payload
        .as_object()
        .and_then(|o| o.get("system"))
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    if let Some(history_end) = anchors.history_end_index {
        let adjusted_msg_end = history_end.saturating_sub(extracted_system_count);
        if let Some(loc) = find_message_tail_location(payload, adjusted_msg_end)
            && !(automatic_root && Some(loc) == last_message_location)
        {
            insert_unique_breakpoint(
                payload,
                &mut explicit_breakpoints,
                loc,
                ttl,
                max_explicit_breakpoints,
            );
        }
    }

    if let Some(candidate) = lcp_message_candidate(previous, &locations, &snapshot.digests)
        && !(automatic_root && Some(candidate) == last_message_location)
    {
        insert_unique_breakpoint(
            payload,
            &mut explicit_breakpoints,
            candidate,
            ttl,
            max_explicit_breakpoints,
        );
    }

    if mode == ClaudePromptCachingMode::ExplicitOnly
        && let Some(location) = last_message_location
    {
        insert_unique_breakpoint(
            payload,
            &mut explicit_breakpoints,
            location,
            ttl,
            max_explicit_breakpoints,
        );
    }

    snapshot
}

fn insert_unique_breakpoint(
    payload: &mut Value,
    inserted: &mut Vec<DigestLocation>,
    location: DigestLocation,
    ttl: &str,
    max_breakpoints: usize,
) {
    if inserted.contains(&location) || inserted.len() >= max_breakpoints {
        return;
    }

    insert_cache_control(payload, location, ttl);
    inserted.push(location);
}

fn lcp_message_candidate(
    previous: Option<&PromptDigestSnapshot>,
    locations: &[DigestLocation],
    current_digests: &[String],
) -> Option<DigestLocation> {
    let previous = previous.filter(|snapshot| snapshot.version == PROMPT_CACHE_VERSION)?;
    let lcp_len = common_prefix_len(&previous.digests, current_digests);
    let candidate = locations.get(lcp_len.checked_sub(1)?).copied()?;
    matches!(candidate, DigestLocation::Message { .. }).then_some(candidate)
}

#[cfg(test)]
fn apply_openai_compatible_claude_prompt_caching(
    payload: &mut Value,
    previous: Option<&PromptDigestSnapshot>,
    ttl: &str,
) -> PromptDigestSnapshot {
    apply_openai_compatible_claude_prompt_caching_with_anchors(
        payload,
        previous,
        ttl,
        PromptCacheAnchors::default(),
    )
}

pub(super) fn apply_openai_compatible_claude_prompt_caching_with_anchors(
    payload: &mut Value,
    previous: Option<&PromptDigestSnapshot>,
    ttl: &str,
    anchors: PromptCacheAnchors,
) -> PromptDigestSnapshot {
    let (locations, snapshot) = collect_digests(payload, false, true);
    if snapshot.digests.is_empty() {
        return snapshot;
    }

    let Some(object) = payload.as_object_mut() else {
        return snapshot;
    };

    object.insert("cache_control".to_string(), cache_control(ttl));

    let Some(messages) = object.get("messages").and_then(Value::as_array) else {
        return snapshot;
    };

    let static_anchor = anchors
        .static_prefix_end_index
        .and_then(|end| find_message_tail_in_slice(messages, end));
    let history_anchor = anchors
        .history_end_index
        .and_then(|end| find_message_tail_in_slice(messages, end));
    let system_location =
        static_anchor.or_else(|| find_openai_compatible_system_break_location(messages));
    let pre_history_location = history_anchor
        .or_else(|| find_openai_compatible_pre_history_break_location(messages, system_location));
    let last_location = last_message_location(&locations);
    let lcp_location = lcp_message_candidate(previous, &locations, &snapshot.digests);
    let mut explicit_breakpoints = Vec::new();

    for location in [system_location, pre_history_location, lcp_location]
        .into_iter()
        .flatten()
        .filter(|location| Some(*location) != last_location)
    {
        insert_unique_breakpoint(payload, &mut explicit_breakpoints, location, ttl, 3);
    }

    snapshot
}

fn find_message_tail_location(payload: &Value, end_exclusive: usize) -> Option<DigestLocation> {
    let messages = payload.as_object()?.get("messages")?.as_array()?;
    find_message_tail_in_slice(messages, end_exclusive)
}

fn find_message_tail_in_slice(messages: &[Value], end_exclusive: usize) -> Option<DigestLocation> {
    if end_exclusive == 0 || messages.is_empty() {
        return None;
    }
    let idx = end_exclusive.min(messages.len()) - 1;
    let content = messages.get(idx)?.as_object()?.get("content")?.as_array()?;
    last_eligible_block_index(content).map(|block_index| DigestLocation::Message {
        message_index: idx,
        block_index,
    })
}

fn collect_digests(
    payload: &mut Value,
    include_system: bool,
    normalize_string_content: bool,
) -> (Vec<DigestLocation>, PromptDigestSnapshot) {
    let mut locations = Vec::new();
    let mut digests = Vec::new();

    if let Some(object) = payload.as_object_mut() {
        if let Some(tools) = object.get("tools").and_then(Value::as_array) {
            for (index, tool) in tools.iter().enumerate() {
                if !tool.is_object() {
                    continue;
                }

                locations.push(DigestLocation::Tool { index });
                digests.push(digest_value(&json!({
                    "segment": "tools",
                    "tool": strip_cache_control(tool),
                })));
            }
        }

        if include_system && let Some(system) = object.get("system").and_then(Value::as_array) {
            for (index, block) in system.iter().enumerate() {
                if !is_cache_control_eligible_block(block) {
                    continue;
                }

                locations.push(DigestLocation::System { index });
                digests.push(digest_value(&json!({
                    "segment": "system",
                    "block": strip_cache_control(block),
                })));
            }
        }

        if let Some(messages) = object.get_mut("messages").and_then(Value::as_array_mut) {
            for (message_index, message) in messages.iter_mut().enumerate() {
                let Some(message_object) = message.as_object_mut() else {
                    continue;
                };

                if normalize_string_content {
                    ensure_openai_compatible_message_content_parts(message_object);
                }

                let role = message_object
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or_default();

                let Some(content) = message_object.get("content").and_then(Value::as_array) else {
                    continue;
                };

                for (block_index, block) in content.iter().enumerate() {
                    if !is_cache_control_eligible_block(block) {
                        continue;
                    }

                    locations.push(DigestLocation::Message {
                        message_index,
                        block_index,
                    });
                    digests.push(digest_value(&json!({
                        "segment": "messages",
                        "role": role,
                        "block": strip_cache_control(block),
                    })));
                }
            }
        }
    }

    (
        locations,
        PromptDigestSnapshot {
            version: PROMPT_CACHE_VERSION,
            digests,
        },
    )
}

fn last_eligible_block_index(blocks: &[Value]) -> Option<usize> {
    blocks.iter().rposition(is_cache_control_eligible_block)
}

fn find_claude_system_break_location(payload: &Value) -> Option<DigestLocation> {
    let system = payload
        .as_object()?
        .get("system")
        .and_then(Value::as_array)?;
    last_eligible_block_index(system).map(|index| DigestLocation::System { index })
}

fn last_tool_location(locations: &[DigestLocation]) -> Option<DigestLocation> {
    locations
        .iter()
        .rev()
        .copied()
        .find(|location| matches!(location, DigestLocation::Tool { .. }))
}

fn find_claude_pre_history_break_location(payload: &Value) -> Option<DigestLocation> {
    let content = payload
        .as_object()?
        .get("messages")
        .and_then(Value::as_array)?
        .first()?
        .as_object()?
        .get("content")
        .and_then(Value::as_array)?;
    last_eligible_block_index(content).map(|block_index| DigestLocation::Message {
        message_index: 0,
        block_index,
    })
}

fn last_message_location(locations: &[DigestLocation]) -> Option<DigestLocation> {
    locations
        .iter()
        .rev()
        .copied()
        .find(|location| matches!(location, DigestLocation::Message { .. }))
}

fn find_openai_compatible_system_break_location(messages: &[Value]) -> Option<DigestLocation> {
    let mut last_system_message: Option<usize> = None;

    for (index, message) in messages.iter().enumerate() {
        let Some(message_object) = message.as_object() else {
            continue;
        };

        let role = message_object
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();

        if role == "system" {
            last_system_message = Some(index);
            continue;
        }

        break;
    }

    let message_index = last_system_message?;
    let content = messages
        .get(message_index)
        .and_then(Value::as_object)?
        .get("content")
        .and_then(Value::as_array)?;
    last_eligible_block_index(content).map(|block_index| DigestLocation::Message {
        message_index,
        block_index,
    })
}

fn find_openai_compatible_pre_history_break_location(
    messages: &[Value],
    system_location: Option<DigestLocation>,
) -> Option<DigestLocation> {
    let start_index = match system_location {
        Some(DigestLocation::Message { message_index, .. }) => message_index + 1,
        _ => 0,
    };

    for (message_index, message) in messages.iter().enumerate().skip(start_index) {
        let Some(message_object) = message.as_object() else {
            continue;
        };

        let role = message_object
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();

        if role == "system" {
            continue;
        }

        let content = message_object.get("content").and_then(Value::as_array)?;
        return last_eligible_block_index(content).map(|block_index| DigestLocation::Message {
            message_index,
            block_index,
        });
    }

    None
}

fn insert_cache_control(payload: &mut Value, location: DigestLocation, ttl: &str) {
    let Some(object) = payload.as_object_mut() else {
        return;
    };

    let block = match location {
        DigestLocation::Tool { index } => object
            .get_mut("tools")
            .and_then(Value::as_array_mut)
            .and_then(|tools| tools.get_mut(index)),
        DigestLocation::System { index } => object
            .get_mut("system")
            .and_then(Value::as_array_mut)
            .and_then(|blocks| blocks.get_mut(index)),
        DigestLocation::Message {
            message_index,
            block_index,
        } => object
            .get_mut("messages")
            .and_then(Value::as_array_mut)
            .and_then(|messages| messages.get_mut(message_index))
            .and_then(Value::as_object_mut)
            .and_then(|message| message.get_mut("content"))
            .and_then(Value::as_array_mut)
            .and_then(|blocks| blocks.get_mut(block_index)),
    };

    if let Some(block) = block {
        insert_cache_control_on_block(block, ttl);
    }
}

fn insert_cache_control_on_block(block: &mut Value, ttl: &str) {
    let Some(object) = block.as_object_mut() else {
        return;
    };

    if object.contains_key("cache_control") {
        return;
    }

    object.insert("cache_control".to_string(), cache_control(ttl));
}

fn ensure_openai_compatible_message_content_parts(message: &mut Map<String, Value>) {
    let Some(content) = message.get_mut("content") else {
        return;
    };

    if let Value::String(text) = content {
        let text = std::mem::take(text);
        *content = Value::Array(vec![json!({
            "type": "text",
            "text": text,
        })]);
    }
}

fn common_prefix_len(previous: &[String], current: &[String]) -> usize {
    let max_len = previous.len().min(current.len());

    for index in 0..max_len {
        if previous[index] != current[index] {
            return index;
        }
    }

    max_len
}

pub(super) fn contains_cache_control(value: &Value) -> bool {
    match value {
        Value::Object(object) => {
            object.contains_key("cache_control") || object.values().any(contains_cache_control)
        }
        Value::Array(array) => array.iter().any(contains_cache_control),
        _ => false,
    }
}

fn is_cache_control_eligible_block(block: &Value) -> bool {
    let Some(object) = block.as_object() else {
        return false;
    };

    let block_type = object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();

    if block_type.contains("thinking") {
        return false;
    }

    if block_type == "text" {
        let text = object
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if text.is_empty() {
            return false;
        }
    }

    true
}

fn strip_cache_control(value: &Value) -> Value {
    let Value::Object(object) = value else {
        return value.clone();
    };

    let mut cloned = object.clone();
    cloned.remove("cache_control");
    Value::Object(cloned)
}

fn digest_value(value: &Value) -> String {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    hex_lower(&digest)
}

fn cache_control(ttl: &str) -> Value {
    json!({
        "type": "ephemeral",
        "ttl": ttl,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{
        apply_claude_explicit_prompt_caching, apply_claude_prompt_caching,
        apply_openai_compatible_claude_prompt_caching,
    };

    fn has_cache_control(value: &Value) -> bool {
        value
            .as_object()
            .is_some_and(|object| object.contains_key("cache_control"))
    }

    #[test]
    fn claude_prompt_caching_inserts_expected_breakpoints() {
        let mut payload = json!({
            "model": "claude-3-5-sonnet-latest",
            "system": [
                { "type": "text", "text": "sys1" },
                { "type": "text", "text": "sys2" }
            ],
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "prehistory" }] },
                { "role": "assistant", "content": [{ "type": "text", "text": "a1" }] },
                { "role": "user", "content": [{ "type": "text", "text": "u1" }] }
            ]
        });

        let _snapshot = apply_claude_prompt_caching(&mut payload, None, "5m");

        let root = payload.as_object().expect("payload must be object");
        assert!(
            root.get("cache_control")
                .and_then(Value::as_object)
                .is_some_and(|cache_control| {
                    cache_control.get("type").and_then(Value::as_str) == Some("ephemeral")
                        && cache_control.get("ttl").and_then(Value::as_str) == Some("5m")
                })
        );

        let system = root
            .get("system")
            .and_then(Value::as_array)
            .expect("system must be array");
        assert!(has_cache_control(
            system.last().expect("system must not be empty")
        ));

        let messages = root
            .get("messages")
            .and_then(Value::as_array)
            .expect("messages must be array");

        let pre_history_block = messages
            .first()
            .and_then(Value::as_object)
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array)
            .and_then(|blocks| blocks.last())
            .expect("prehistory block must exist");
        assert!(has_cache_control(pre_history_block));

        let last_block = messages
            .last()
            .and_then(Value::as_object)
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array)
            .and_then(|blocks| blocks.last())
            .expect("last message block must exist");
        assert!(!has_cache_control(last_block));
    }

    #[test]
    fn claude_prompt_caching_marks_last_common_block_when_suffix_changes() {
        let mut payload1 = json!({
            "model": "claude-3-5-sonnet-latest",
            "system": [{ "type": "text", "text": "sys" }],
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "prehistory" }] },
                { "role": "assistant", "content": [{ "type": "text", "text": "a1" }] },
                { "role": "user", "content": [{ "type": "text", "text": "u1" }] }
            ]
        });
        let snapshot = apply_claude_prompt_caching(&mut payload1, None, "5m");

        let mut payload2 = json!({
            "model": "claude-3-5-sonnet-latest",
            "system": [{ "type": "text", "text": "sys" }],
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "prehistory" }] },
                { "role": "assistant", "content": [{ "type": "text", "text": "a1" }] },
                { "role": "user", "content": [{ "type": "text", "text": "u1 changed" }] }
            ]
        });

        let _snapshot2 = apply_claude_prompt_caching(&mut payload2, Some(&snapshot), "5m");

        let messages = payload2
            .as_object()
            .and_then(|root| root.get("messages"))
            .and_then(Value::as_array)
            .expect("messages must be array");

        let last_common_block = messages
            .get(1)
            .and_then(Value::as_object)
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array)
            .and_then(|blocks| blocks.last())
            .expect("assistant block must exist");
        assert!(has_cache_control(last_common_block));

        let last_block = messages
            .last()
            .and_then(Value::as_object)
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array)
            .and_then(|blocks| blocks.last())
            .expect("last message block must exist");
        assert!(!has_cache_control(last_block));
    }

    #[test]
    fn claude_explicit_prompt_caching_marks_tool_definitions() {
        let mut payload = json!({
            "model": "claude-sonnet-4-5@20250929",
            "tools": [
                {
                    "name": "lookup",
                    "description": "lookup",
                    "input_schema": { "type": "object" }
                }
            ],
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "u1" }] }
            ]
        });

        let _snapshot = apply_claude_explicit_prompt_caching(&mut payload, None, "5m");

        let tool = payload
            .pointer("/tools/0")
            .expect("tool definition must exist");
        assert!(has_cache_control(tool));
    }

    #[test]
    fn claude_explicit_prompt_caching_marks_lcp_and_final_blocks() {
        let mut payload1 = json!({
            "model": "claude-sonnet-4-5@20250929",
            "system": [{ "type": "text", "text": "sys" }],
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "prehistory" }] },
                { "role": "assistant", "content": [{ "type": "text", "text": "a1" }] },
                { "role": "user", "content": [{ "type": "text", "text": "u1" }] }
            ]
        });
        let snapshot = apply_claude_explicit_prompt_caching(&mut payload1, None, "5m");

        let mut payload2 = json!({
            "model": "claude-sonnet-4-5@20250929",
            "system": [{ "type": "text", "text": "sys" }],
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "prehistory" }] },
                { "role": "assistant", "content": [{ "type": "text", "text": "a1" }] },
                { "role": "user", "content": [{ "type": "text", "text": "u1 changed" }] }
            ]
        });

        let _snapshot2 = apply_claude_explicit_prompt_caching(&mut payload2, Some(&snapshot), "5m");

        let messages = payload2
            .as_object()
            .and_then(|root| root.get("messages"))
            .and_then(Value::as_array)
            .expect("messages must be array");

        let last_common_block = messages
            .get(1)
            .and_then(Value::as_object)
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array)
            .and_then(|blocks| blocks.last())
            .expect("assistant block must exist");
        assert!(has_cache_control(last_common_block));

        let last_block = messages
            .last()
            .and_then(Value::as_object)
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array)
            .and_then(|blocks| blocks.last())
            .expect("last message block must exist");
        assert!(has_cache_control(last_block));
    }

    #[test]
    fn openai_compatible_prompt_caching_inserts_expected_breakpoints() {
        let mut payload = json!({
            "model": "anthropic/claude-3.5-sonnet",
            "messages": [
                { "role": "system", "content": "sys" },
                { "role": "user", "content": "prehistory" },
                { "role": "assistant", "content": "a1" },
                { "role": "user", "content": "u1" }
            ]
        });

        let _snapshot = apply_openai_compatible_claude_prompt_caching(&mut payload, None, "5m");

        let root = payload.as_object().expect("payload must be object");
        assert!(
            root.get("cache_control")
                .and_then(Value::as_object)
                .is_some_and(|cache_control| {
                    cache_control.get("type").and_then(Value::as_str) == Some("ephemeral")
                        && cache_control.get("ttl").and_then(Value::as_str) == Some("5m")
                })
        );

        let messages = root
            .get("messages")
            .and_then(Value::as_array)
            .expect("messages must be array");

        for index in [0_usize, 1_usize] {
            let block = messages
                .get(index)
                .and_then(Value::as_object)
                .and_then(|message| message.get("content"))
                .and_then(Value::as_array)
                .and_then(|parts| parts.last())
                .expect("cached block must exist");
            assert!(has_cache_control(block));
        }

        let last_block = messages
            .last()
            .and_then(Value::as_object)
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array)
            .and_then(|parts| parts.last())
            .expect("last message block must exist");
        assert!(!has_cache_control(last_block));
    }
}
