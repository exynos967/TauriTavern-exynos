//! AI21 Jamba on AWS Bedrock.
//!
//! Jamba uses an OpenAI-compatible chat schema on Bedrock's
//! `/model/{id}/invoke` endpoint. We mostly pass payload fields through and
//! enforce Bedrock's streaming constraint (`n == 1`).
//!
//! Request body (per AWS Bedrock User Guide `model-parameters-jamba.md`):
//! ```json
//! {
//!   "messages": [
//!     { "role": "system",    "content": "..." },
//!     { "role": "user",      "content": "..." },
//!     { "role": "assistant", "content": "..." }
//!   ],
//!   "max_tokens": 512,
//!   "temperature": 0.7,
//!   "top_p": 0.9,
//!   "stop": ["###"],
//!   "n": 1,
//!   "frequency_penalty": 0.0,
//!   "presence_penalty": 0.0
//! }
//! ```
//!
//! Non-stream response (per AI21 Jamba chat-completion spec):
//! ```json
//! { "id": "...", "choices": [{ "index": 0,
//!     "message": { "role": "assistant", "content": "..." },
//!     "finish_reason": "stop|length|content_filter" }],
//!   "usage": { "prompt_tokens": N, "completion_tokens": M, "total_tokens": ... } }
//! ```
//!
//! Stream chunks: OpenAI-shape — `{ "choices": [{ "delta": {"content":"..."},
//! "finish_reason": null|"stop" }] }`. The terminal chunk includes `usage`
//! totals and a `[DONE]` sentinel is **not** emitted on Bedrock (Bedrock
//! wraps everything in EventStream frames).
//!
//! We require `n == 1` per Bedrock's streaming constraint (the doc says
//! `n must be 1 for streaming responses`), so we drop any `n` value > 1 to
//! prevent surprise errors.

use serde_json::{Map, Number, Value};

use super::super::canonical_input::CanonicalPromptInput;
use super::shared::{
    BEDROCK_INVOKE_SUFFIX, insert_array, insert_f64, insert_standard_sampling,
    passthrough_chat_messages, value_to_positive_i64,
};
use tt_domain::errors::DomainError;

pub(super) fn build(
    payload: Map<String, Value>,
    model_id: &str,
    messages: CanonicalPromptInput<'_>,
) -> Result<(String, Value), DomainError> {
    let endpoint_path = format!("/model/{model_id}/{BEDROCK_INVOKE_SUFFIX}");

    let messages = passthrough_chat_messages(messages)?;

    let mut body = Map::new();
    body.insert("messages".to_string(), Value::Array(messages));
    insert_standard_sampling(&mut body, &payload, "max_tokens");
    insert_array(&mut body, &payload, "stop", "stop");
    insert_f64(
        &mut body,
        &payload,
        "frequency_penalty",
        "frequency_penalty",
    );
    insert_f64(&mut body, &payload, "presence_penalty", "presence_penalty");

    // Streaming forbids n > 1; clamp streaming requests to the single-choice
    // shape Bedrock accepts.
    let n_value = value_to_positive_i64(payload.get("n")).unwrap_or(1);
    let n_value = if payload
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        1
    } else {
        n_value.max(1)
    };
    body.insert("n".to_string(), Value::Number(Number::from(n_value)));

    Ok((endpoint_path, Value::Object(body)))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::super::build;

    #[test]
    fn build_ai21_jamba_emits_openai_style_messages_body() {
        let payload = json!({
            "chat_completion_source": "aws_bedrock",
            "model": "ai21.jamba-1-5-large-v1:0",
            "messages": [
                { "role": "system", "content": "be terse" },
                { "role": "user", "content": "What causes earthquakes?" }
            ],
            "max_tokens": 512,
            "temperature": 0.7,
            "top_p": 0.9,
            "stop": ["###"],
            "presence_penalty": 0.1,
            "stream": true,
        })
        .as_object()
        .cloned()
        .expect("payload should be object");

        let (endpoint, body) = build(payload).expect("ai21 jamba build must succeed");

        assert_eq!(endpoint, "/model/ai21.jamba-1-5-large-v1:0/invoke");
        let messages = body
            .get("messages")
            .and_then(Value::as_array)
            .expect("messages must be array");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "be terse");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "What causes earthquakes?");

        assert_eq!(body.get("max_tokens"), Some(&json!(512)));
        assert_eq!(body.get("temperature"), Some(&json!(0.7)));
        assert_eq!(body.get("top_p"), Some(&json!(0.9)));
        assert_eq!(body.get("stop"), Some(&json!(["###"])));
        assert_eq!(body.get("presence_penalty"), Some(&json!(0.1)));
        assert_eq!(
            body.get("n"),
            Some(&json!(1)),
            "n defaults to 1 because streaming forbids n>1",
        );
    }
}
