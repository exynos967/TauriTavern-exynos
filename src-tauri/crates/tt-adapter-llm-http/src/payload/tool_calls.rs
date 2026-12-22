use serde_json::{Value, json};

pub(super) use tt_contracts::llm_ir::{CanonicalMessage, CanonicalToolCall};

use tt_domain::errors::DomainError;

pub(super) fn is_tool_role(role: &str) -> bool {
    matches!(role, "tool" | "function")
}

/// A tool result is named after the call it answers, then after its own `name`.
pub(super) fn answered_tool_name(
    call_name: Option<&str>,
    message: &CanonicalMessage,
) -> Option<String> {
    call_name
        .map(str::to_string)
        .or_else(|| message.trimmed_name().map(str::to_string))
}

pub(super) fn tool_response_name(
    format: &str,
    index: usize,
    call_name: Option<&str>,
    message: &CanonicalMessage,
) -> Result<String, DomainError> {
    answered_tool_name(call_name, message).ok_or_else(|| {
        DomainError::InvalidData(format!(
            "{format} tool message {index} answers no earlier call and has no name"
        ))
    })
}

pub(super) fn normalize_tool_result_payload(content: &str) -> Value {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return json!({ "content": "" });
    }

    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(object)) => Value::Object(object),
        Ok(other) => json!({ "content": other }),
        Err(_) => json!({ "content": content }),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use tt_contracts::llm_ir::extract_openai_tool_calls;

    #[test]
    fn extract_openai_tool_calls_parses_arguments_and_signature() {
        let value = json!([{
            "id": "call_1",
            "type": "function",
            "function": {
                "name": "weather",
                "arguments": "{\"city\":\"Paris\"}"
            },
            "signature": "sig_1"
        }]);

        let calls = extract_openai_tool_calls(Some(&value));
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].name, "weather");
        assert_eq!(calls[0].signature.as_deref(), Some("sig_1"));
        assert_eq!(calls[0].arguments.as_map().unwrap()["city"], "Paris");
    }
}
