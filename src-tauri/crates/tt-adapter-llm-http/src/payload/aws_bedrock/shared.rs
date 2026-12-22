//! Cross-provider helpers shared by every Bedrock builder branch.
//!
//! The non-Anthropic providers (Nova, Llama, Mistral, DeepSeek, Cohere,
//! AI21 Jamba, ...) all start from the same OpenAI-shape `messages` array
//! and need a common way to:
//!
//! 1. Flatten that array into a `(system_text, [user/assistant turns])`
//!    pair so each provider can re-shape it (Nova `system`, Llama prompt
//!    template, Cohere `chat_history` + `preamble`, ...).
//! 2. Optionally pass an OpenAI-shape messages array through (Mistral chat,
//!    DeepSeek V3+, AI21 Jamba).
//! 3. Coerce numeric fields without panicking on non-numbers.
//!
//! Provider-specific prompt templates (Llama 3, Mistral instruct, DeepSeek
//! R1, ...) live in the matching submodule alongside their `build_*` entry
//! point.

use std::collections::HashMap;

use serde_json::{Map, Number, Value, json};

use tt_contracts::llm_ir::{CanonicalMessage, CanonicalRole};
use tt_domain::errors::DomainError;

use super::super::canonical_input::CanonicalPromptInput;
#[cfg(test)]
use super::super::canonical_input::{LegacyDecodeMode, decode_legacy_openai_messages};
use super::super::content_parts::{
    canonical_message_content_to_lossy_text, reject_media_for_text_only_canonical_messages,
};
use super::super::tool_calls::answered_tool_name;

/// Bedrock invoke path suffix — the body posts to
/// `/model/{modelId}/invoke` and the streaming variant rewrites the tail to
/// `invoke-with-response-stream` in the infrastructure layer.
pub(super) const BEDROCK_INVOKE_SUFFIX: &str = "invoke";

/// Lightweight per-message representation used by every non-Anthropic builder.
/// Provider-native shapes (Nova content blocks, Llama prompt template, Cohere
/// chat_history, ...) are reconstructed from this flat list in each builder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FlatMessage {
    pub role: String,
    pub text: String,
}

/// These models take no tool turns, so calls and results travel as text: a call reads as
/// `name(arguments)` after the assistant's text, and a result as user text naming its tool.
#[derive(Default)]
struct ToolTurnText {
    call_names: HashMap<String, String>,
}

impl ToolTurnText {
    fn render(&mut self, message: &CanonicalMessage) -> String {
        let text = canonical_message_content_to_lossy_text(message);
        match message.role {
            CanonicalRole::Assistant => {
                let mut lines = Vec::new();
                if !text.is_empty() {
                    lines.push(text);
                }
                for call in &message.tool_calls {
                    lines.push(format!(
                        "{}({})",
                        call.name,
                        call.arguments.encode_for_replay()
                    ));
                    self.call_names.insert(call.id.clone(), call.name.clone());
                }
                lines.join("\n")
            }
            CanonicalRole::Tool if !text.is_empty() => {
                let call_name = message
                    .trimmed_tool_call_id()
                    .and_then(|id| self.call_names.get(id).map(String::as_str));
                match answered_tool_name(call_name, message) {
                    Some(name) => format!("{name} returned:\n{text}"),
                    None => format!("Tool returned:\n{text}"),
                }
            }
            _ => text,
        }
    }
}

/// Flatten strongly-typed canonical messages into a `(system_text, [user/assistant turns])`
/// pair. System messages are concatenated with `\n\n` and pulled out of the
/// conversation list — every Bedrock non-Anthropic provider treats `system`
/// as a separate top-level field (Nova `system`, Llama `<|start_header_id|>system`,
/// Cohere `preamble`, AI21 `role:"system"`, DeepSeek prompt prefix, ...).
/// Tool calls and results become text (see `ToolTurnText`).
pub(super) fn flatten_messages(
    messages: CanonicalPromptInput<'_>,
) -> Result<(Option<String>, Vec<FlatMessage>), DomainError> {
    let mut system_parts: Vec<String> = Vec::new();
    let mut turns: Vec<FlatMessage> = Vec::new();

    let entries = match messages {
        CanonicalPromptInput::Empty => return Ok((None, turns)),
        CanonicalPromptInput::PromptString(prompt) => {
            turns.push(FlatMessage {
                role: "user".to_string(),
                text: prompt.to_string(),
            });
            return Ok((None, turns));
        }
        CanonicalPromptInput::Messages(entries) => entries,
    };

    reject_media_for_text_only_canonical_messages("AWS Bedrock text-only invoke", entries)?;

    let mut tool_turns = ToolTurnText::default();
    for message in entries {
        let text = tool_turns.render(message);
        if text.is_empty() {
            continue;
        }

        match message.role {
            CanonicalRole::System | CanonicalRole::Developer => system_parts.push(text),
            CanonicalRole::Assistant => turns.push(FlatMessage {
                role: "assistant".to_string(),
                text,
            }),
            CanonicalRole::User | CanonicalRole::Tool => turns.push(FlatMessage {
                role: "user".to_string(),
                text,
            }),
        }
    }

    let system_text = if system_parts.is_empty() {
        None
    } else {
        Some(system_parts.join("\n\n"))
    };

    Ok((system_text, turns))
}

/// Pass strongly-typed messages through to a chat-completion endpoint mostly
/// verbatim. We collapse multi-part content into plain text because none of
/// the Bedrock chat-completion `/invoke` schemas document content-block arrays
/// (multimodal goes through the Converse API).
///
/// Roles are folded to the OpenAI core set (`system`/`user`/`assistant`);
/// tool results become `user` text (see `ToolTurnText`) so providers that don't
/// grok the `tool` role (Mistral, AI21 Jamba on Bedrock, ...) don't reject the call.
pub(super) fn passthrough_chat_messages(
    messages: CanonicalPromptInput<'_>,
) -> Result<Vec<Value>, DomainError> {
    let mut out = Vec::new();
    let entries = match messages {
        CanonicalPromptInput::Empty => return Ok(out),
        CanonicalPromptInput::PromptString(prompt) => {
            out.push(json!({ "role": "user", "content": prompt }));
            return Ok(out);
        }
        CanonicalPromptInput::Messages(entries) => entries,
    };

    reject_media_for_text_only_canonical_messages("AWS Bedrock text-only invoke", entries)?;

    let mut tool_turns = ToolTurnText::default();
    for message in entries {
        let text = tool_turns.render(message);
        if text.is_empty() {
            continue;
        }
        let role = match message.role {
            CanonicalRole::System | CanonicalRole::Developer => "system",
            CanonicalRole::Assistant => "assistant",
            CanonicalRole::User | CanonicalRole::Tool => "user",
        };
        out.push(json!({ "role": role, "content": text }));
    }

    Ok(out)
}

#[cfg(test)]
fn flatten_openai_messages(
    messages: Option<&Value>,
) -> Result<(Option<String>, Vec<FlatMessage>), DomainError> {
    let input = decode_legacy_openai_messages(messages, LegacyDecodeMode::Tolerant)?;
    flatten_messages(input.as_ref())
}

#[cfg(test)]
fn passthrough_openai_chat_messages(messages: Option<&Value>) -> Result<Vec<Value>, DomainError> {
    let input = decode_legacy_openai_messages(messages, LegacyDecodeMode::Tolerant)?;
    passthrough_chat_messages(input.as_ref())
}

/// Coerce an optional JSON value to a strictly positive `i64`, dropping
/// zero / negative / non-integer inputs.
pub(super) fn value_to_positive_i64(value: Option<&Value>) -> Option<i64> {
    value.and_then(Value::as_i64).filter(|number| *number > 0)
}

pub(super) fn insert_positive_i64(
    dst: &mut Map<String, Value>,
    src: &Map<String, Value>,
    src_key: &str,
    dst_key: &str,
) {
    if let Some(value) = value_to_positive_i64(src.get(src_key)) {
        dst.insert(dst_key.to_string(), Value::Number(Number::from(value)));
    }
}

pub(super) fn insert_f64(
    dst: &mut Map<String, Value>,
    src: &Map<String, Value>,
    src_key: &str,
    dst_key: &str,
) {
    if let Some(value) = src.get(src_key).and_then(Value::as_f64)
        && let Some(number) = Number::from_f64(value)
    {
        dst.insert(dst_key.to_string(), Value::Number(number));
    }
}

pub(super) fn insert_array(
    dst: &mut Map<String, Value>,
    src: &Map<String, Value>,
    src_key: &str,
    dst_key: &str,
) -> bool {
    if let Some(value) = src.get(src_key).filter(|value| value.is_array()).cloned() {
        dst.insert(dst_key.to_string(), value);
        true
    } else {
        false
    }
}

pub(super) fn insert_standard_sampling(
    dst: &mut Map<String, Value>,
    src: &Map<String, Value>,
    max_tokens_key: &str,
) {
    insert_positive_i64(dst, src, "max_tokens", max_tokens_key);
    insert_f64(dst, src, "temperature", "temperature");
    insert_f64(dst, src, "top_p", "top_p");
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        FlatMessage, flatten_openai_messages,
        passthrough_openai_chat_messages as passthrough_chat_messages,
    };

    #[test]
    fn flatten_openai_messages_extracts_system_and_normalizes_roles() {
        let messages = json!([
            { "role": "system", "content": "rules apply" },
            { "role": "developer", "content": "extra system" },
            { "role": "user", "content": "hi" },
            { "role": "assistant", "content": "hello" },
            { "role": "tool", "content": "tool result" }
        ]);

        let (system, turns) =
            flatten_openai_messages(Some(&messages)).expect("messages should flatten");
        assert_eq!(system.as_deref(), Some("rules apply\n\nextra system"));
        assert_eq!(
            turns,
            vec![
                FlatMessage {
                    role: "user".to_string(),
                    text: "hi".to_string()
                },
                FlatMessage {
                    role: "assistant".to_string(),
                    text: "hello".to_string()
                },
                FlatMessage {
                    role: "user".to_string(),
                    text: "Tool returned:\ntool result".to_string(),
                },
            ]
        );
    }

    #[test]
    fn passthrough_chat_messages_demotes_tool_role_to_user() {
        let messages = json!([
            { "role": "system", "content": "be terse" },
            { "role": "tool", "content": "tool output" },
            { "role": "assistant", "content": "ack" }
        ]);
        let projected = passthrough_chat_messages(Some(&messages)).expect("messages should pass");
        assert_eq!(projected.len(), 3);
        assert_eq!(projected[0]["role"], "system");
        assert_eq!(projected[1]["role"], "user");
        assert_eq!(projected[1]["content"], "Tool returned:\ntool output");
        assert_eq!(projected[2]["role"], "assistant");
    }

    #[test]
    fn tool_turns_become_text_that_names_the_tool() {
        let messages = json!([
            { "role": "user", "content": "How is Mara?" },
            { "role": "assistant", "content": "", "tool_calls": [{
                "id": "call_1", "type": "function",
                "function": { "name": "read_state", "arguments": "{\"target\":\"Mara\"}" }
            }] },
            { "role": "tool", "tool_call_id": "call_1", "content": "hp: 3" },
            { "role": "tool", "name": "roll", "content": "4" }
        ]);
        let expected = [
            ("user", "How is Mara?"),
            ("assistant", "read_state({\"target\":\"Mara\"})"),
            ("user", "read_state returned:\nhp: 3"),
            ("user", "roll returned:\n4"),
        ];

        let (_, turns) = flatten_openai_messages(Some(&messages)).expect("messages should flatten");
        let flattened: Vec<_> = turns
            .iter()
            .map(|turn| (turn.role.as_str(), turn.text.as_str()))
            .collect();
        assert_eq!(flattened, expected);

        let passed = passthrough_chat_messages(Some(&messages)).expect("messages should pass");
        let passed: Vec<_> = passed
            .iter()
            .map(|message| {
                (
                    message["role"].as_str().unwrap(),
                    message["content"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(passed, expected);
    }

    #[test]
    fn text_only_bedrock_helpers_reject_media_parts() {
        let messages = json!([{
            "role": "user",
            "content": [
                { "type": "text", "text": "describe" },
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } }
            ]
        }]);

        let error = flatten_openai_messages(Some(&messages)).expect_err("media should fail fast");
        assert!(error.to_string().contains("cannot preserve image input"));
    }
}
