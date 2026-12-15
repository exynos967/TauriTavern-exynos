//! Non-Claude AWS Bedrock response & EventStream dialect adapters.
//!
//! Normalizes Amazon Nova, Meta Llama, Mistral, DeepSeek, Cohere Command R,
//! AI21 Jamba, and user-defined custom JSON-path responses directly into
//! [`CanonicalChatResponse`] (eliminating the legacy fake-Claude JSON hop),
//! while projecting EventStream chunks into the Anthropic `content_block_delta`
//! wire format expected by the frontend Bedrock stream consumer.

use serde_json::{Map, Value, json};

use tt_contracts::llm_ir::{CanonicalChatResponse, CanonicalChatUsage};
use tt_domain::errors::DomainError;
use tt_domain::models::bedrock_model::BedrockModelFamily;

fn build_bedrock_response(
    content: String,
    finish_reason: String,
    usage: Option<(Option<u64>, Option<u64>)>,
) -> CanonicalChatResponse {
    let usage = usage.and_then(|(input, output)| {
        if input.is_none() && output.is_none() {
            None
        } else {
            Some(
                CanonicalChatUsage::new(
                    input.unwrap_or_default(),
                    output.unwrap_or_default(),
                    None,
                    None,
                )
                .into_openai_value(),
            )
        }
    });

    CanonicalChatResponse {
        id: Value::String("bedrock-chat-completion".to_string()),
        model: Value::String(String::new()),
        content,
        reasoning_parts: Vec::new(),
        tool_calls: Vec::new(),
        finish_reason: Value::String(finish_reason),
        usage,
        native: None,
        extra_root_fields: Map::new(),
    }
}

fn normalize_finish_reason(raw: Option<&str>) -> String {
    match raw {
        None | Some("end_turn" | "stop" | "stop_sequence" | "complete") => "stop".to_string(),
        Some("length" | "max_tokens") => "length".to_string(),
        Some("user_cancel") => "error".to_string(),
        Some(other) if other.starts_with("error") => "error".to_string(),
        Some(other) => other.to_string(),
    }
}

fn usage_pair(
    obj: Option<&Map<String, Value>>,
    input_keys: &[&str],
    output_keys: &[&str],
) -> Option<(Option<u64>, Option<u64>)> {
    let obj = obj?;
    let input = input_keys
        .iter()
        .find_map(|key| obj.get(*key).and_then(Value::as_u64));
    let output = output_keys
        .iter()
        .find_map(|key| obj.get(*key).and_then(Value::as_u64));
    Some((input, output))
}

fn anthropic_text_delta(index: u64, text: &str) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    Some(
        json!({
            "type": "content_block_delta",
            "index": index,
            "delta": { "type": "text_delta", "text": text },
        })
        .to_string(),
    )
}

/// Normalize a non-Claude Bedrock family response directly into `CanonicalChatResponse`.
pub(super) fn normalize_family_response(
    family: BedrockModelFamily,
    body: Value,
) -> Result<CanonicalChatResponse, DomainError> {
    let response = match family {
        BedrockModelFamily::AmazonNova => {
            let content = body
                .pointer("/output/message/content")
                .and_then(Value::as_array)
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(|part| {
                            part.get("text")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|text| !text.is_empty())
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n")
                })
                .unwrap_or_default();
            let finish_reason =
                normalize_finish_reason(body.get("stopReason").and_then(Value::as_str));
            let usage = usage_pair(
                body.get("usage").and_then(Value::as_object),
                &["inputTokens", "input_tokens"],
                &["outputTokens", "output_tokens"],
            );
            build_bedrock_response(content, finish_reason, usage)
        }
        BedrockModelFamily::MetaLlama => {
            let content = body
                .get("generation")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            let finish_reason =
                normalize_finish_reason(body.get("stop_reason").and_then(Value::as_str));
            let usage = usage_pair(
                body.as_object(),
                &["prompt_token_count"],
                &["generation_token_count"],
            );
            build_bedrock_response(content, finish_reason, usage)
        }
        BedrockModelFamily::MistralTextCompletion | BedrockModelFamily::MistralChat => {
            let content = if let Some(outputs) = body.get("outputs").and_then(Value::as_array) {
                outputs
                    .iter()
                    .filter_map(|output| output.get("text").and_then(Value::as_str))
                    .collect::<String>()
            } else if let Some(choices) = body.get("choices").and_then(Value::as_array) {
                choices
                    .iter()
                    .filter_map(|choice| choice.pointer("/message/content").and_then(Value::as_str))
                    .collect::<String>()
            } else if let Some(content) = body.get("content").and_then(Value::as_array) {
                content
                    .iter()
                    .filter_map(|message| message.get("content").and_then(Value::as_array))
                    .flatten()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<String>()
            } else {
                String::new()
            };
            let finish_reason = normalize_finish_reason(
                body.pointer("/choices/0/stop_reason")
                    .or_else(|| body.pointer("/outputs/0/stop_reason"))
                    .and_then(Value::as_str),
            );
            let usage = usage_pair(
                body.get("usage").and_then(Value::as_object),
                &["prompt_tokens", "input_tokens"],
                &["completion_tokens", "output_tokens"],
            );
            build_bedrock_response(content.trim().to_string(), finish_reason, usage)
        }
        BedrockModelFamily::DeepSeekTextCompletion | BedrockModelFamily::DeepSeekChat => {
            let content = body
                .pointer("/choices/0/message/content")
                .or_else(|| body.pointer("/choices/0/text"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            let finish_reason = normalize_finish_reason(
                body.pointer("/choices/0/finish_reason")
                    .or_else(|| body.pointer("/choices/0/stop_reason"))
                    .and_then(Value::as_str),
            );
            let usage = usage_pair(
                body.get("usage").and_then(Value::as_object),
                &["prompt_tokens", "input_tokens"],
                &["completion_tokens", "output_tokens"],
            );
            build_bedrock_response(content, finish_reason, usage)
        }
        BedrockModelFamily::CohereCommandR => {
            let content = body
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            let finish_reason =
                normalize_finish_reason(body.get("finish_reason").and_then(Value::as_str));
            let usage = usage_pair(
                body.pointer("/meta/billed_units")
                    .and_then(Value::as_object),
                &["input_tokens"],
                &["output_tokens"],
            );
            build_bedrock_response(content, finish_reason, usage)
        }
        BedrockModelFamily::Ai21Jamba => {
            let content = body
                .pointer("/choices/0/message/content")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            let finish_reason = normalize_finish_reason(
                body.pointer("/choices/0/finish_reason")
                    .and_then(Value::as_str),
            );
            let usage = usage_pair(
                body.get("usage").and_then(Value::as_object),
                &["prompt_tokens"],
                &["completion_tokens"],
            );
            build_bedrock_response(content, finish_reason, usage)
        }
        BedrockModelFamily::AnthropicClaude | BedrockModelFamily::Unsupported => {
            return Err(DomainError::InvalidData(
                "AWS Bedrock unsupported model reached response normalization without custom template paths".to_string(),
            ));
        }
    };
    Ok(response)
}

/// Transform a non-Claude Bedrock EventStream chunk into Anthropic `content_block_delta`.
pub(super) fn transform_family_chunk(family: BedrockModelFamily, decoded: &str) -> Option<String> {
    if family == BedrockModelFamily::AnthropicClaude {
        return Some(decoded.to_string());
    }
    let value: Value = serde_json::from_str(decoded).ok()?;
    let (index, text) = match family {
        BedrockModelFamily::AmazonNova => (
            value
                .pointer("/contentBlockDelta/contentBlockIndex")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            value
                .pointer("/contentBlockDelta/delta/text")
                .and_then(Value::as_str)?,
        ),
        BedrockModelFamily::MetaLlama => (0, value.get("generation").and_then(Value::as_str)?),
        BedrockModelFamily::MistralTextCompletion | BedrockModelFamily::MistralChat => (
            0,
            value
                .pointer("/choices/0/delta/content")
                .and_then(Value::as_str)
                .or_else(|| value.pointer("/content/0/text").and_then(Value::as_str))
                .or_else(|| value.pointer("/outputs/0/text").and_then(Value::as_str))?,
        ),
        BedrockModelFamily::DeepSeekTextCompletion | BedrockModelFamily::DeepSeekChat => (
            0,
            value
                .pointer("/choices/0/delta/content")
                .and_then(Value::as_str)
                .or_else(|| value.pointer("/choices/0/text").and_then(Value::as_str))?,
        ),
        BedrockModelFamily::CohereCommandR => (
            0,
            match value.get("event_type").and_then(Value::as_str) {
                Some("text-generation") => value.get("text").and_then(Value::as_str)?,
                Some(_) => return None,
                None => value
                    .pointer("/generations/0/text")
                    .and_then(Value::as_str)?,
            },
        ),
        BedrockModelFamily::Ai21Jamba => (
            0,
            value
                .pointer("/choices/0/delta/content")
                .and_then(Value::as_str)?,
        ),
        BedrockModelFamily::AnthropicClaude | BedrockModelFamily::Unsupported => return None,
    };
    anthropic_text_delta(index, text)
}

/// Translate a dotted JSON path (`a.b.0.c`) into an RFC 6901 JSON Pointer (`/a/b/0/c`).
pub(super) fn to_json_pointer(path: &str) -> Option<String> {
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    if path.starts_with('/') {
        return Some(path.to_string());
    }
    let mut out = String::with_capacity(path.len() + 1);
    for segment in path.split('.') {
        out.push('/');
        for ch in segment.chars() {
            match ch {
                '~' => out.push_str("~0"),
                '/' => out.push_str("~1"),
                other => out.push(other),
            }
        }
    }
    Some(out)
}

pub(super) fn normalize_custom_response(
    body: Value,
    path: &str,
) -> Result<CanonicalChatResponse, DomainError> {
    let pointer = to_json_pointer(path).ok_or_else(|| {
        DomainError::InvalidData("AWS Bedrock custom response path cannot be empty".to_string())
    })?;
    let value = body.pointer(&pointer).ok_or_else(|| {
        DomainError::InvalidData(format!(
            "AWS Bedrock custom response path `{path}` did not match the upstream response"
        ))
    })?;
    let text = value.as_str().ok_or_else(|| {
        DomainError::InvalidData(format!(
            "AWS Bedrock custom response path `{path}` must resolve to a string"
        ))
    })?;

    Ok(build_bedrock_response(
        text.trim().to_string(),
        "stop".to_string(),
        None,
    ))
}

pub(super) fn transform_custom_chunk(
    decoded: &str,
    path: &str,
) -> Result<Option<String>, DomainError> {
    let pointer = to_json_pointer(path).ok_or_else(|| {
        DomainError::InvalidData("AWS Bedrock custom stream path cannot be empty".to_string())
    })?;
    let value: Value = serde_json::from_str(decoded).map_err(|error| {
        DomainError::InvalidData(format!(
            "AWS Bedrock custom stream chunk was not valid JSON: {error}"
        ))
    })?;
    let Some(text) = value.pointer(&pointer).and_then(Value::as_str) else {
        return Ok(None);
    };
    Ok(anthropic_text_delta(0, text))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use tt_domain::models::bedrock_model::BedrockModelFamily;

    use super::{
        normalize_custom_response, normalize_family_response, to_json_pointer,
        transform_custom_chunk, transform_family_chunk,
    };

    #[test]
    fn nova_response_and_chunks_normalize_directly() {
        let chunk = json!({
            "contentBlockDelta": { "delta": { "text": "Hello, " }, "contentBlockIndex": 0 }
        })
        .to_string();
        let parsed: Value = serde_json::from_str(
            &transform_family_chunk(BedrockModelFamily::AmazonNova, &chunk).unwrap(),
        )
        .unwrap();
        assert_eq!(parsed["type"], "content_block_delta");
        assert_eq!(parsed["delta"]["text"], "Hello, ");

        for ignored in [
            json!({ "messageStart": { "role": "assistant" } }).to_string(),
            json!({ "messageStop": { "stopReason": "end_turn" } }).to_string(),
            json!({ "metadata": { "usage": { "inputTokens": 1, "outputTokens": 1 } } }).to_string(),
        ] {
            assert!(transform_family_chunk(BedrockModelFamily::AmazonNova, &ignored).is_none());
        }

        let res = normalize_family_response(
            BedrockModelFamily::AmazonNova,
            json!({
                "output": { "message": { "role": "assistant", "content": [{ "text": "Hello," }, { "text": "world!" }] } },
                "stopReason": "end_turn",
                "usage": { "inputTokens": 12, "outputTokens": 3 }
            }),
        )
        .unwrap();
        assert_eq!(res.content, "Hello,\n\nworld!");
        assert_eq!(res.finish_reason, json!("stop"));
        assert_eq!(res.usage.as_ref().unwrap()["prompt_tokens"], 12);
        assert_eq!(res.usage.as_ref().unwrap()["completion_tokens"], 3);
    }

    #[test]
    fn llama_response_and_chunks_normalize_directly() {
        let chunk = json!({ "generation": "world!", "stop_reason": null }).to_string();
        let parsed: Value = serde_json::from_str(
            &transform_family_chunk(BedrockModelFamily::MetaLlama, &chunk).unwrap(),
        )
        .unwrap();
        assert_eq!(parsed["delta"]["text"], "world!");
        assert!(
            transform_family_chunk(
                BedrockModelFamily::MetaLlama,
                &json!({ "generation": "", "stop_reason": "stop" }).to_string()
            )
            .is_none()
        );

        let res = normalize_family_response(
            BedrockModelFamily::MetaLlama,
            json!({
                "generation": "hello there",
                "prompt_token_count": 7,
                "generation_token_count": 4,
                "stop_reason": "length"
            }),
        )
        .unwrap();
        assert_eq!(res.content, "hello there");
        assert_eq!(res.finish_reason, json!("length"));
        assert_eq!(res.usage.as_ref().unwrap()["prompt_tokens"], 7);
        assert_eq!(res.usage.as_ref().unwrap()["completion_tokens"], 4);
    }

    #[test]
    fn mistral_all_three_dialects_normalize_directly() {
        for (chunk, expected) in [
            (
                json!({ "outputs": [{ "text": " hi", "stop_reason": null }] }).to_string(),
                " hi",
            ),
            (
                json!({ "content": [{ "text": " from" }] }).to_string(),
                " from",
            ),
            (
                json!({ "choices": [{ "index": 0, "delta": { "content": " mistral" } }] })
                    .to_string(),
                " mistral",
            ),
        ] {
            let parsed: Value = serde_json::from_str(
                &transform_family_chunk(BedrockModelFamily::MistralChat, &chunk).unwrap(),
            )
            .unwrap();
            assert_eq!(parsed["delta"]["text"], expected);
        }
        assert!(
            transform_family_chunk(
                BedrockModelFamily::MistralTextCompletion,
                &json!({ "outputs": [{ "text": "", "stop_reason": "stop" }] }).to_string()
            )
            .is_none()
        );

        assert_eq!(
            normalize_family_response(
                BedrockModelFamily::MistralTextCompletion,
                json!({ "outputs": [{ "text": "legacy text", "stop_reason": "stop" }] }),
            )
            .unwrap()
            .content,
            "legacy text"
        );
        assert_eq!(
            normalize_family_response(
                BedrockModelFamily::MistralChat,
                json!({ "content": [{ "role": "assistant", "content": [{ "text": "chat 2407 text" }] }] }),
            )
            .unwrap()
            .content,
            "chat 2407 text"
        );
        let openai_res = normalize_family_response(
            BedrockModelFamily::MistralChat,
            json!({ "choices": [{ "index": 0, "message": { "role": "assistant", "content": "chat openai text" }, "stop_reason": "length" }] }),
        )
        .unwrap();
        assert_eq!(openai_res.content, "chat openai text");
        assert_eq!(openai_res.finish_reason, json!("length"));
    }

    #[test]
    fn deepseek_r1_and_v3_normalize_directly() {
        for (chunk, expected) in [
            (
                json!({ "choices": [{ "text": " hello", "stop_reason": null }] }).to_string(),
                " hello",
            ),
            (
                json!({ "choices": [{ "delta": { "content": " world" } }] }).to_string(),
                " world",
            ),
        ] {
            let parsed: Value = serde_json::from_str(
                &transform_family_chunk(BedrockModelFamily::DeepSeekChat, &chunk).unwrap(),
            )
            .unwrap();
            assert_eq!(parsed["delta"]["text"], expected);
        }
        assert!(
            transform_family_chunk(
                BedrockModelFamily::DeepSeekTextCompletion,
                &json!({ "choices": [{ "text": "", "stop_reason": "stop" }] }).to_string()
            )
            .is_none()
        );

        let r1 = normalize_family_response(
            BedrockModelFamily::DeepSeekTextCompletion,
            json!({
                "choices": [{ "text": "r1 reply", "stop_reason": "length" }],
                "usage": { "prompt_tokens": 10, "completion_tokens": 5 }
            }),
        )
        .unwrap();
        assert_eq!(r1.content, "r1 reply");
        assert_eq!(r1.finish_reason, json!("length"));
        assert_eq!(r1.usage.as_ref().unwrap()["total_tokens"], 15);

        let v3 = normalize_family_response(
            BedrockModelFamily::DeepSeekChat,
            json!({ "choices": [{ "message": { "role": "assistant", "content": "v3 reply" }, "finish_reason": "stop" }] }),
        )
        .unwrap();
        assert_eq!(v3.content, "v3 reply");
        assert_eq!(v3.finish_reason, json!("stop"));
    }

    #[test]
    fn cohere_and_jamba_normalize_directly() {
        let cohere_delta: Value = serde_json::from_str(
            &transform_family_chunk(
                BedrockModelFamily::CohereCommandR,
                &json!({ "event_type": "text-generation", "text": " hi", "is_finished": false })
                    .to_string(),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(cohere_delta["delta"]["text"], " hi");
        assert!(
            transform_family_chunk(
                BedrockModelFamily::CohereCommandR,
                &json!({ "event_type": "stream-start", "generation_id": "abc" }).to_string()
            )
            .is_none()
        );
        let legacy: Value = serde_json::from_str(
            &transform_family_chunk(
                BedrockModelFamily::CohereCommandR,
                &json!({ "generations": [{ "text": " legacy" }] }).to_string(),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(legacy["delta"]["text"], " legacy");

        let cohere_res = normalize_family_response(
            BedrockModelFamily::CohereCommandR,
            json!({
                "text": "cohere reply",
                "finish_reason": "max_tokens",
                "meta": { "billed_units": { "input_tokens": 42, "output_tokens": 7 } }
            }),
        )
        .unwrap();
        assert_eq!(cohere_res.content, "cohere reply");
        assert_eq!(cohere_res.finish_reason, json!("length"));
        assert_eq!(cohere_res.usage.as_ref().unwrap()["prompt_tokens"], 42);
        assert_eq!(
            normalize_family_response(
                BedrockModelFamily::CohereCommandR,
                json!({ "text": "", "finish_reason": "error_toxic" }),
            )
            .unwrap()
            .finish_reason,
            json!("error")
        );

        let jamba_delta: Value = serde_json::from_str(
            &transform_family_chunk(
                BedrockModelFamily::Ai21Jamba,
                &json!({ "choices": [{ "delta": { "role": "assistant", "content": " jamba" } }] })
                    .to_string(),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(jamba_delta["delta"]["text"], " jamba");
        assert!(
            transform_family_chunk(
                BedrockModelFamily::Ai21Jamba,
                &json!({ "choices": [{ "delta": { "role": "assistant" } }] }).to_string()
            )
            .is_none()
        );
        let jamba_res = normalize_family_response(
            BedrockModelFamily::Ai21Jamba,
            json!({
                "choices": [{ "message": { "role": "assistant", "content": "jamba reply" }, "finish_reason": "length" }],
                "usage": { "prompt_tokens": 12, "completion_tokens": 3 }
            }),
        )
        .unwrap();
        assert_eq!(jamba_res.content, "jamba reply");
        assert_eq!(jamba_res.finish_reason, json!("length"));
        assert_eq!(jamba_res.usage.as_ref().unwrap()["total_tokens"], 15);
    }

    #[test]
    fn custom_json_pointer_and_response_extraction() {
        assert_eq!(
            to_json_pointer("output.message.content.0.text").as_deref(),
            Some("/output/message/content/0/text")
        );
        assert_eq!(
            to_json_pointer("/already/escaped").as_deref(),
            Some("/already/escaped")
        );
        assert_eq!(to_json_pointer("a/b.c~d").as_deref(), Some("/a~1b/c~0d"));
        assert_eq!(to_json_pointer("   "), None);

        let res = normalize_custom_response(
            json!({ "output": { "message": { "content": [{ "text": "hello world" }] } } }),
            "output.message.content.0.text",
        )
        .unwrap();
        assert_eq!(res.content, "hello world");
        assert_eq!(res.finish_reason, json!("stop"));
        assert!(normalize_custom_response(json!({ "output": {} }), "output.text").is_err());
        assert!(
            normalize_custom_response(json!({ "output": { "text": 42 } }), "output.text").is_err()
        );

        let chunk: Value = serde_json::from_str(
            &transform_custom_chunk(
                &json!({ "delta": { "text": "incremental " } }).to_string(),
                "delta.text",
            )
            .unwrap()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(chunk["delta"]["text"], "incremental ");
        assert!(
            transform_custom_chunk(&json!({ "delta": {} }).to_string(), "delta.text")
                .unwrap()
                .is_none()
        );
        assert!(
            transform_custom_chunk(&json!({ "delta": { "text": "x" } }).to_string(), "").is_err()
        );
    }
}
