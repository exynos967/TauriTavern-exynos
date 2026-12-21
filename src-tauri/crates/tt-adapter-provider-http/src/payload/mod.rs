use serde_json::{Map, Value};

use tt_contracts::llm_ir::{CanonicalMessage, filter_openai_messages_extensions};
use tt_domain::errors::DomainError;
use tt_ports::repositories::chat_completion_repository::{
    CACHE_HISTORY_END_FIELD, CACHE_SCOPE_FIELD, CACHE_STATIC_PREFIX_END_FIELD,
    ChatCompletionSource, ChatCompletionWireCodec, ChatCompletionWireFormat,
    ChatCompletionWirePayloadRequest, CustomApiFormat, EncodedWirePayload, FETCH_REWRITE_FIELD,
    OpenCodeApiFormat, PROVENANCE_FIELD, STABLE_CHAT_ID_FIELD,
};

use crate::provider_profile::openai_compat_provider_profile;

mod aws_bedrock;
mod claude;
mod cohere;
mod content_parts;
mod deepseek;
mod gemini_interactions;
mod makersuite;
mod mistralai;
mod model_capabilities;
mod openai;
mod openai_compat;
mod openai_reasoning;
mod openai_responses;
mod prompt_post_processing;
mod shared;
mod tool_calls;
mod tool_choice;
mod vertexai;

/// Stateless wire-format payload encoder implementing [`ChatCompletionWireCodec`].
#[derive(Debug, Clone, Copy, Default)]
pub struct ProviderWirePayloadBuilder;

impl ProviderWirePayloadBuilder {
    pub const fn new() -> Self {
        Self
    }
}

impl ChatCompletionWireCodec for ProviderWirePayloadBuilder {
    fn encode_request(
        &self,
        request: ChatCompletionWirePayloadRequest,
    ) -> Result<EncodedWirePayload, DomainError> {
        let mut payload = request.payload;
        if let Some(canonical_messages) = request.canonical_messages {
            let wire_messages = canonical_messages
                .into_iter()
                .map(CanonicalMessage::into_openai_value)
                .collect();
            payload.insert("messages".to_string(), Value::Array(wire_messages));
        }

        let (endpoint_path, body) =
            build_payload_with_format(request.source, Some(request.format), payload)?;
        Ok(EncodedWirePayload {
            endpoint_path,
            body,
        })
    }
}

fn reads_signatures(source: ChatCompletionSource, format: ChatCompletionWireFormat) -> bool {
    matches!(
        format,
        ChatCompletionWireFormat::Gemini | ChatCompletionWireFormat::GeminiInteractions
    ) || source == ChatCompletionSource::OpenRouter
}

fn build_custom(payload: Map<String, Value>) -> Result<(String, Value), DomainError> {
    let format = CustomApiFormat::parse(
        payload
            .get("custom_api_format")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    )?;

    match format {
        CustomApiFormat::OpenAiResponses => openai_responses::build(payload),
        CustomApiFormat::GeminiInteractions => gemini_interactions::build(payload),
        CustomApiFormat::GeminiGenerateContent => makersuite::build_custom(payload),
        CustomApiFormat::ClaudeMessages => claude::build_passthrough(payload),
        CustomApiFormat::OpenAiCompat => openai::build(payload),
    }
}

#[cfg(test)]
pub(crate) fn build_payload(
    source: ChatCompletionSource,
    payload: Map<String, Value>,
) -> Result<(String, Value), DomainError> {
    build_payload_with_format(source, None, payload)
}

fn build_payload_with_format(
    source: ChatCompletionSource,
    resolved_format: Option<ChatCompletionWireFormat>,
    mut payload: Map<String, Value>,
) -> Result<(String, Value), DomainError> {
    // Capture provider controls before wire builders discard internal fields.
    let format = match resolved_format {
        Some(format) => format,
        None => ChatCompletionWireFormat::from_payload(source, &payload)?,
    };
    let deepseek_options = deepseek::RequestOptions::from_payload(source, &payload)?;
    let opencode_format = (source == ChatCompletionSource::OpenCode)
        .then(|| OpenCodeApiFormat::from_payload(&payload))
        .transpose()?;
    payload.remove(STABLE_CHAT_ID_FIELD);
    payload.remove(CACHE_SCOPE_FIELD);
    payload.remove(CACHE_STATIC_PREFIX_END_FIELD);
    payload.remove(CACHE_HISTORY_END_FIELD);
    payload.remove(PROVENANCE_FIELD);
    payload.remove(FETCH_REWRITE_FIELD);
    if opencode_format.is_some() {
        payload.remove("opencode_endpoint");
        payload.remove("opencode_api_format");
    }

    if let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) {
        filter_openai_messages_extensions(
            messages,
            format.native_key(),
            reads_signatures(source, format),
        )
        .map_err(DomainError::InvalidData)?;
    }

    if !matches!(source, ChatCompletionSource::DeepSeek) {
        prompt_post_processing::apply_custom_prompt_post_processing(&mut payload);
    }

    if source == ChatCompletionSource::OpenAi && format == ChatCompletionWireFormat::OpenAiResponses
    {
        openai_reasoning::prepare_openai_reasoning_request(&mut payload);
        return openai_responses::build(payload);
    }

    let (endpoint, mut body) = match source {
        ChatCompletionSource::OpenCode => {
            match opencode_format.expect("OpenCode format resolved") {
                OpenCodeApiFormat::OpenAiCompat => openai::build_chat(payload),
                OpenCodeApiFormat::OpenAiResponses => openai_responses::build(payload),
                OpenCodeApiFormat::ClaudeMessages => claude::build_passthrough(payload),
                OpenCodeApiFormat::Gemini => makersuite::build(payload),
            }
        }
        ChatCompletionSource::DeepSeek => deepseek::build(payload),
        ChatCompletionSource::Cohere => cohere::build(payload),
        ChatCompletionSource::MistralAi => Ok(mistralai::build(payload)),
        ChatCompletionSource::Custom => build_custom(payload),
        ChatCompletionSource::Claude => claude::build(payload),
        ChatCompletionSource::AwsBedrock => aws_bedrock::build(payload),
        ChatCompletionSource::Makersuite => makersuite::build(payload),
        ChatCompletionSource::VertexAi => vertexai::build(payload),
        other => {
            let profile = openai_compat_provider_profile(other).ok_or_else(|| {
                DomainError::InvalidData(format!(
                    "Unsupported OpenAI-compatible provider source: {}",
                    other.key()
                ))
            })?;
            openai_compat::build(profile, payload)
        }
    }?;

    if endpoint == "/chat/completions"
        && let Some(options) = deepseek_options
    {
        options.apply(body.as_object_mut().expect("wire builders return objects"));
    }
    Ok((endpoint, body))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::build_payload;
    use tt_ports::repositories::chat_completion_repository::ChatCompletionSource;

    #[test]
    fn converted_tool_call_history_replays_unusable_arguments_as_an_empty_object() {
        let error = "## Tool error\n\nRequest rejected";
        for arguments in ["null", "[1,2]", r#"{"path":"#] {
            for (format, arguments_path, error_path) in [
                ("openai_responses", "/input/1/arguments", "/input/2/output"),
                (
                    "claude_messages",
                    "/messages/1/content/0/input",
                    "/messages/2/content/0/content",
                ),
                (
                    "gemini_generate_content",
                    "/contents/1/parts/0/functionCall/args",
                    "/contents/2/parts/0/functionResponse/response/content",
                ),
                (
                    "gemini_interactions",
                    "/input/1/arguments",
                    "/input/2/result/0/text",
                ),
            ] {
                let payload = json!({
                    "chat_completion_source": "custom",
                    "custom_api_format": format,
                    "model": "test-model",
                    "tools": [{ "type": "function", "function": {
                        "name": "read_file", "parameters": { "type": "object" }
                    } }],
                    "messages": [
                        { "role": "user", "content": "Read a file" },
                        { "role": "assistant", "tool_calls": [{
                            "id": "call_1", "type": "function",
                            "function": { "name": "read_file", "arguments": arguments }
                        }] },
                        { "role": "tool", "tool_call_id": "call_1", "content": error }
                    ]
                });
                let (_, upstream) = build_payload(
                    ChatCompletionSource::Custom,
                    payload.as_object().unwrap().clone(),
                )
                .unwrap();
                let replay = upstream
                    .pointer(arguments_path)
                    .unwrap_or_else(|| panic!("{format} missing {arguments_path}: {upstream}"));
                let replay = match replay.as_str() {
                    Some(encoded) => serde_json::from_str::<Value>(encoded).unwrap(),
                    None => replay.clone(),
                };
                assert_eq!(replay, json!({}), "{format}: {arguments}");
                assert_eq!(
                    upstream.pointer(error_path),
                    Some(&json!(error)),
                    "{format}"
                );
            }
        }
    }

    #[test]
    fn each_format_receives_only_the_extension_fields_it_reads() {
        let call = |id: &str, signature: Option<&str>| {
            let mut call = json!({
                "id": id, "type": "function",
                "function": { "name": "weather", "arguments": "{\"city\":\"Paris\"}" }
            });
            if let Some(signature) = signature {
                call["signature"] = json!(signature);
            }
            call
        };
        let messages = json!([
            { "role": "user", "content": "Weather?" },
            {
                "role": "assistant",
                "content": "",
                "tool_calls": [call("call_1", None)],
                "native": {
                    "claude": { "content": [{
                        "type": "tool_use", "id": "call_1", "name": "weather",
                        "input": { "city": "claude-native" }
                    }] },
                    "gemini": { "content": { "role": "model", "parts": [{
                        "functionCall": { "id": "call_1", "name": "weather",
                                          "args": { "city": "gemini-native" } },
                        "thoughtSignature": "gemini-native-sig"
                    }] } },
                    "gemini_interactions": { "steps": [{
                        "type": "function_call", "id": "call_1", "name": "weather",
                        "arguments": { "city": "interactions-native" }, "signature": "opaque"
                    }] },
                    "openai_responses": { "responseId": "resp_1", "output": [{
                        "type": "function_call", "call_id": "call_1", "name": "weather",
                        "arguments": "{\"city\":\"responses-native\"}"
                    }] }
                }
            },
            { "role": "tool", "tool_call_id": "call_1", "content": "Sunny" },
            {
                "role": "assistant",
                "content": "And Rome?",
                "signature": "message-sig",
                "custom_field": "kept-field",
                "tool_calls": [call("call_2", Some("call-sig"))]
            },
            { "role": "tool", "tool_call_id": "call_2", "content": "Cloudy" }
        ]);
        let markers = [
            "claude-native",
            "gemini-native",
            "interactions-native",
            "responses-native",
            "message-sig",
            "call-sig",
            "kept-field",
        ];
        for (format, present) in [
            ("openai_compat", &["kept-field"][..]),
            ("claude_messages", &["claude-native"][..]),
            ("openai_responses", &["responses-native"][..]),
            (
                "gemini_generate_content",
                &["gemini-native", "message-sig", "call-sig"][..],
            ),
            (
                "gemini_interactions",
                &["interactions-native", "call-sig"][..],
            ),
        ] {
            let payload = json!({
                "chat_completion_source": "custom",
                "custom_api_format": format,
                "model": "test-model",
                "tools": [{ "type": "function", "function": {
                    "name": "weather", "parameters": { "type": "object" }
                } }],
                "messages": messages.clone()
            });
            let (_, upstream) = build_payload(
                ChatCompletionSource::Custom,
                payload.as_object().unwrap().clone(),
            )
            .unwrap();
            let upstream = upstream.to_string();
            for marker in markers {
                assert_eq!(
                    upstream.contains(marker),
                    present.contains(&marker),
                    "{format}: {marker} in {upstream}"
                );
            }
        }
    }

    #[test]
    fn openrouter_sends_signatures_as_reasoning_details() {
        let payload = json!({
            "chat_completion_source": "openrouter",
            "model": "google/gemini-3.5-flash",
            "messages": [
                { "role": "user", "content": "Weather?" },
                {
                    "role": "assistant",
                    "content": "Checking",
                    "signature": "text-sig",
                    "reasoning_details": [{ "type": "reasoning.text", "text": "Plan", "index": 0 }],
                    "native": { "gemini": { "content": { "role": "model", "parts": [] } } },
                    "tool_calls": [{
                        "id": "call_1", "type": "function", "signature": "call-sig",
                        "function": { "name": "weather", "arguments": "{}" }
                    }]
                },
                { "role": "tool", "tool_call_id": "call_1", "content": "Sunny" }
            ]
        });
        let (_, upstream) = build_payload(
            ChatCompletionSource::OpenRouter,
            payload.as_object().unwrap().clone(),
        )
        .unwrap();
        let message = &upstream["messages"][1];

        assert_eq!(
            message["reasoning_details"],
            json!([
                { "type": "reasoning.text", "text": "Plan", "index": 0 },
                { "index": 1, "id": "signature-1", "type": "reasoning.encrypted",
                  "data": "text-sig", "format": "google-gemini-v1" },
                { "index": 2, "id": "call_1", "type": "reasoning.encrypted",
                  "data": "call-sig", "format": "google-gemini-v1" }
            ])
        );
        assert!(message.get("signature").is_none());
        assert!(message.get("native").is_none());
        assert!(message["tool_calls"][0].get("signature").is_none());
    }

    #[test]
    fn claude_leaves_additional_body_overrides_to_service_layer() {
        let payload = json!({
            "chat_completion_source": "claude",
            "model": "claude-sonnet-4-5",
            "messages": [{"role": "user", "content": "hello"}],
            "stream": true,
            "custom_include_body": "{\"metadata\":{\"feature\":\"override\"}}",
            "custom_exclude_body": "[\"stream\"]"
        })
        .as_object()
        .cloned()
        .expect("payload must be object");

        let (_, upstream) =
            build_payload(ChatCompletionSource::Claude, payload).expect("payload should build");
        let body = upstream.as_object().expect("body must be object");

        assert!(body.get("metadata").is_none());
        assert_eq!(
            body.get("stream").and_then(serde_json::Value::as_bool),
            Some(true)
        );
    }

    #[test]
    fn openai_gpt_6_family_uses_responses_api_with_model_effort_levels() {
        for (model, minimum_effort) in [
            ("gpt-6-astra", "low"),
            ("gpt-6-sol", "none"),
            ("gpt-6-luna", "none"),
            ("gpt-6.1-sol", "low"),
            ("gpt-6.1-terra", "none"),
            ("gpt-6.2-astra", "low"),
            ("gpt-6.2-sol", "low"),
            ("gpt-6.3-astra", "low"),
        ] {
            for (effort, expected) in [("min", minimum_effort), ("max", "max")] {
                let payload = json!({
                    "model": model,
                    "messages": [{"role": "user", "content": "hello"}],
                    "temperature": 0.7,
                    "reasoning_effort": effort
                })
                .as_object()
                .cloned()
                .expect("payload must be object");

                let (endpoint, upstream) = build_payload(ChatCompletionSource::OpenAi, payload)
                    .expect("payload should build");

                assert_eq!(endpoint, "/responses", "{model}");
                assert_eq!(upstream["model"], model);
                assert_eq!(
                    upstream["reasoning"]["effort"], expected,
                    "{model} {effort}"
                );
                assert_eq!(
                    upstream.get("temperature").is_some(),
                    expected == "none",
                    "{model} {effort}"
                );
            }
        }
    }

    #[test]
    fn opencode_selects_existing_wire_adapter_explicitly() {
        for (format, endpoint, model) in [
            (
                "openai_compat",
                "/chat/completions",
                "gpt-3.5-turbo-instruct",
            ),
            ("openai_responses", "/responses", "gateway/deepseek-v4-pro"),
            ("claude_messages", "/messages", "gateway/deepseek-v4-pro"),
            ("gemini", "/generateContent", "gateway/deepseek-v4-pro"),
        ] {
            let payload = json!({
                "chat_completion_source": "opencode",
                "opencode_endpoint": "zen",
                "opencode_api_format": format,
                "model": model,
                "messages": [{"role": "user", "content": "hello"}],
                "stream": false
            })
            .as_object()
            .cloned()
            .unwrap();

            let (actual_endpoint, upstream) =
                build_payload(ChatCompletionSource::OpenCode, payload).unwrap();
            assert_eq!(actual_endpoint, endpoint);
            assert!(upstream.get("thinking").is_none(), "{format}");
        }
    }

    #[test]
    fn custom_openai_responses_replays_native_function_call_through_payload_boundary() {
        let payload = json!({
            "chat_completion_source": "custom",
            "custom_api_format": "openai_responses",
            "model": "gateway/deepseek-v4-pro",
            "reasoning_effort": "medium",
            "messages": [
                { "role": "user", "content": "hi" },
                {
                    "role": "assistant",
                    "content": "",
                    "native": {
                        "openai_responses": {
                            "responseId": "resp_1",
                            "output": [{
                                "id": "fc_1",
                                "type": "function_call",
                                "call_id": "call_1",
                                "name": "workspace_write_file",
                                "arguments": "{\"path\":\"output/main.md\",\"content\":\"hi\"}"
                            }]
                        }
                    }
                },
                { "role": "tool", "tool_call_id": "call_1", "content": "ok" }
            ]
        })
        .as_object()
        .cloned()
        .expect("payload must be object");

        let (endpoint, upstream) =
            build_payload(ChatCompletionSource::Custom, payload).expect("payload should build");

        assert_eq!(endpoint, "/responses");
        assert_eq!(upstream["reasoning"]["effort"], "medium");
        assert!(upstream.get("thinking").is_none());
        assert!(upstream.get("reasoning_effort").is_none());
        let input = upstream
            .get("input")
            .and_then(Value::as_array)
            .expect("responses input should exist");
        assert_eq!(input[1]["type"], "function_call");
        assert_eq!(input[1]["call_id"], "call_1");
        assert_eq!(input[2]["type"], "function_call_output");
        assert_eq!(input[2]["call_id"], "call_1");
    }

    #[test]
    fn compat_deepseek_preserves_explicit_parameters() {
        for (source, model, effort) in [
            (
                ChatCompletionSource::Custom,
                " GO/deepseek-flash ",
                "provider-specific",
            ),
            (
                ChatCompletionSource::OpenCode,
                "OR/DeepSeek-v4.1-flash",
                "medium",
            ),
        ] {
            let payload = json!({
                "chat_completion_source": source.key(),
                "model": model,
                "messages": [{"role": "user", "content": "hello"}],
                "reasoning_effort": effort,
                "temperature": 1.2,
                "top_p": 0.7,
                "presence_penalty": 0.1,
                "frequency_penalty": 0.2
            });
            let (_, body) = build_payload(source, payload.as_object().unwrap().clone()).unwrap();

            assert_eq!(body["thinking"]["type"], "enabled", "{source:?}");
            assert_eq!(body["reasoning_effort"], effort, "{source:?}");
            assert_eq!(body["temperature"], 1.2);
            assert_eq!(body["top_p"], 0.7);
            assert_eq!(body["presence_penalty"], 0.1);
            assert_eq!(body["frequency_penalty"], 0.2);
        }
    }

    #[test]
    fn deepseek_repairs_tool_continuations_without_overwriting_reasoning() {
        for (source, reasoning) in [
            (ChatCompletionSource::DeepSeek, Value::Null),
            (
                ChatCompletionSource::Custom,
                json!("  original\nreasoning  "),
            ),
            (
                ChatCompletionSource::OpenCode,
                json!("  original\nreasoning  "),
            ),
        ] {
            let payload = json!({
                "chat_completion_source": source.key(),
                "model": "deepseek-v4-flash",
                "messages": [
                    {"role": "user", "content": "weather"},
                    {"role": "assistant", "content": "I'll check.", "reasoning_content": reasoning},
                    {"role": "user", "content": "please do"},
                    {"role": "assistant", "content": "", "tool_calls": [{
                        "id": "call_1", "type": "function",
                        "function": {"name": "weather", "arguments": "{}"}
                    }]},
                    {"role": "tool", "tool_call_id": "call_1", "content": "cloudy"}
                ],
                "tools": [{"type": "function", "function": {"name": "weather", "parameters": {
                    "type": "object", "properties": {}, "required": []
                }}}]
            });
            let (_, body) = build_payload(source, payload.as_object().unwrap().clone()).unwrap();

            assert_eq!(
                body["messages"][1].get("reasoning_content"),
                Some(&reasoning),
                "{source:?}"
            );
            assert_eq!(
                body["messages"][3].get("reasoning_content"),
                Some(&json!(""))
            );
            assert_eq!(
                body["tools"][0]["function"]["parameters"],
                json!({"type": "object", "properties": {}})
            );
            assert!(body.get("reasoning_effort").is_none());
        }
    }

    #[test]
    fn compat_deepseek_respects_disabled_thinking() {
        let payload = json!({
            "chat_completion_source": "opencode",
            "model": "deepseek-v4-pro",
            "include_reasoning": false,
            "reasoning_effort": "medium",
            "messages": [
                {"role": "user", "content": "weather"},
                {"role": "assistant", "content": "I'll check."}
            ],
            "tools": [{"type": "function", "function": {"name": "weather", "parameters": {"type": "object"}}}]
        });
        let (_, body) = build_payload(
            ChatCompletionSource::OpenCode,
            payload.as_object().unwrap().clone(),
        )
        .unwrap();

        assert_eq!(body["thinking"]["type"], "disabled");
        assert_eq!(body["reasoning_effort"], "medium");
        assert!(body["messages"][1].get("reasoning_content").is_none());
    }

    #[test]
    fn deepseek_compat_does_not_affect_other_sources_or_model_families() {
        for (source, model) in [
            (ChatCompletionSource::Custom, "deepseek-chat"),
            (ChatCompletionSource::OpenRouter, "deepseek/deepseek-v4-pro"),
        ] {
            let payload = json!({
                "chat_completion_source": source.key(),
                "model": model,
                "messages": [{"role": "user", "content": "hello"}],
                "include_reasoning": true
            });
            let (_, body) = build_payload(source, payload.as_object().unwrap().clone()).unwrap();
            assert!(body.get("thinking").is_none(), "{source:?}: {model}");
        }
    }

    #[test]
    fn post_processing_folds_speaker_names_and_keeps_tool_messages_whole() {
        for (format, speech, result_path, result) in [
            (
                "openai_compat",
                "/messages/0/content",
                "/messages/1",
                json!({ "role": "tool", "tool_call_id": "call_state", "name": "read_state", "content": "hp: 3" }),
            ),
            (
                "gemini_generate_content",
                "/contents/0/parts/0/text",
                "/contents/0/parts/1",
                json!({ "functionResponse": { "name": "read_state", "response": { "content": "hp: 3" } } }),
            ),
            (
                "gemini_interactions",
                "/input/0/content/0/text",
                "/input/1",
                json!({ "type": "function_result", "name": "read_state", "call_id": "call_state",
                        "result": [{ "type": "text", "text": "hp: 3" }] }),
            ),
        ] {
            let payload = json!({
                "chat_completion_source": "custom",
                "custom_api_format": format,
                "custom_prompt_post_processing": "semi_tools",
                "model": "test-model",
                "messages": [
                    { "role": "user", "name": "Alice", "content": "How is Mara?" },
                    { "role": "tool", "tool_call_id": "call_state", "name": "read_state", "content": "hp: 3" }
                ]
            });
            let (_, upstream) = build_payload(
                ChatCompletionSource::Custom,
                payload.as_object().unwrap().clone(),
            )
            .unwrap();
            assert_eq!(
                upstream.pointer(speech),
                Some(&json!("Alice: How is Mara?")),
                "{format}: {upstream}"
            );
            assert_eq!(
                upstream.pointer(result_path),
                Some(&result),
                "{format}: {upstream}"
            );
        }
    }

    #[test]
    fn custom_gemini_replays_native_parts_and_pairs_tool_results() {
        let native_parts = json!([
            { "text": "Plan", "thought": true, "thoughtSignature": "thought-sig" },
            { "text": "Calling tool", "thoughtSignature": "text-sig" },
            { "functionCall": { "id": "call_1", "name": "weather", "args": {} },
              "thoughtSignature": "tool-sig", "futureField": true },
            { "functionCall": { "name": "weather", "args": { "city": "Paris" } },
              "thoughtSignature": "second-tool-sig" }
        ]);
        let payload = json!({
            "chat_completion_source": "custom",
            "custom_api_format": "gemini_generate_content",
            "model": "model-alias",
            "messages": [
                { "role": "user", "content": "Weather?" },
                { "role": "assistant", "content": "Calling tool", "signature": "canonical-sig",
                  "native": { "gemini": { "content": { "role": "model", "parts": native_parts } } },
                  "tool_calls": [
                    { "id": "call_1", "type": "function",
                      "function": { "name": "weather", "arguments": "{}" } },
                    { "id": "internal_2", "type": "function",
                      "function": { "name": "weather", "arguments": "{\"city\":\"Paris\"}" } }
                  ] },
                { "role": "tool", "tool_call_id": "internal_2", "content": "Cloudy" },
                { "role": "tool", "tool_call_id": "call_1", "content": "Sunny" }
            ]
        });
        let (_, upstream) = build_payload(
            ChatCompletionSource::Custom,
            payload.as_object().unwrap().clone(),
        )
        .unwrap();
        assert_eq!(upstream["contents"][1]["parts"], native_parts);
        assert_eq!(
            upstream["contents"][2]["parts"][0]["functionResponse"]["name"],
            "weather"
        );
        assert_eq!(
            upstream["contents"][2]["parts"][1]["functionResponse"]["id"],
            "call_1"
        );
        assert!(
            upstream["contents"][2]["parts"][0]["functionResponse"]
                .get("id")
                .is_none()
        );
    }

    #[test]
    fn custom_gemini_does_not_gate_explicit_parameters_on_model_alias() {
        let request = |model: &str, extra: Value| {
            let mut payload = json!({
                "chat_completion_source": "custom",
                "custom_api_format": "gemini_generate_content",
                "model": model,
                "max_tokens": 8000,
                "messages": [{"role": "user", "content": "hi"}]
            });
            payload
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            build_payload(
                ChatCompletionSource::Custom,
                payload.as_object().unwrap().clone(),
            )
        };

        let (_, upstream) =
            request("my-gemini-alias", json!({ "reasoning_effort": "high" })).unwrap();
        assert_eq!(
            upstream["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "high"
        );

        let (_, upstream) =
            request("my-gemini-alias", json!({ "include_reasoning": true })).unwrap();
        assert_eq!(
            upstream["generationConfig"]["thinkingConfig"],
            json!({ "includeThoughts": true })
        );

        let (_, upstream) = request(
            "models/gemini-3-pro-preview",
            json!({ "reasoning_effort": "high", "include_reasoning": true }),
        )
        .unwrap();
        assert_eq!(upstream["model"], "models/gemini-3-pro-preview");
        assert_eq!(
            upstream["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "high"
        );
        assert_eq!(
            upstream["generationConfig"]["thinkingConfig"]["includeThoughts"],
            true
        );

        let (_, upstream) = request(
            "gemini-3.7-flash",
            json!({ "temperature": 0.3, "top_p": 0.9 }),
        )
        .unwrap();
        assert_eq!(upstream["generationConfig"]["temperature"], 0.3);
        assert_eq!(upstream["generationConfig"]["topP"], 0.9);

        let (_, upstream) = request(
            "relay/gemini-4-argon",
            json!({ "reasoning_effort": "min", "temperature": 0.3 }),
        )
        .unwrap();
        assert_eq!(upstream["model"], "relay/gemini-4-argon");
        assert_eq!(
            upstream["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "low"
        );
        assert_eq!(upstream["generationConfig"]["temperature"], 0.3);

        for model in [
            "gemini-3-pro-image-preview",
            "models/gemini-3-pro-image-preview",
            "my-image-alias",
        ] {
            let (_, upstream) = request(model, json!({
                "frequency_penalty": 0.3, "presence_penalty": 0.5,
                "request_images": true,
                "request_image_resolution": "2K", "request_image_aspect_ratio": "16:9",
                "use_sysprompt": true,
                "messages": [{"role": "system", "content": "Draw a scene"}, {"role": "user", "content": "hi"}],
                "tools": [{"type": "function", "function": {"name": "lookup", "parameters": {"type": "object"}}}]
            })).unwrap();
            let config = &upstream["generationConfig"];
            assert_eq!(config["responseModalities"], json!(["text", "image"]));
            assert_eq!(
                config["imageConfig"],
                json!({"imageSize": "2K", "aspectRatio": "16:9"})
            );
            assert_eq!(config["frequencyPenalty"], 0.3);
            assert_eq!(config["presencePenalty"], 0.5);
            assert_eq!(
                upstream["systemInstruction"]["parts"][0]["text"],
                "Draw a scene"
            );
            assert_eq!(
                upstream["tools"][0]["function_declarations"][0]["name"],
                "lookup"
            );
        }
    }

    #[test]
    fn custom_native_formats_only_relocate_reasoning_effort_and_defer_overrides() {
        for (format, pointer) in [
            ("openai_responses", "/reasoning/effort"),
            ("claude_messages", "/output_config/effort"),
            ("gemini_interactions", "/generation_config/thinking_level"),
        ] {
            let payload = json!({
                "chat_completion_source": "custom",
                "custom_api_format": format,
                "model": "custom-model",
                "messages": [{"role": "user", "content": "hello"}],
                "reasoning_effort": "max"
            });
            let (_, upstream) = build_payload(
                ChatCompletionSource::Custom,
                payload.as_object().cloned().unwrap(),
            )
            .unwrap();
            assert_eq!(upstream.pointer(pointer), Some(&json!("max")), "{format}");
        }

        let (endpoint, upstream) = build_payload(
            ChatCompletionSource::Custom,
            json!({
                "chat_completion_source": "custom",
                "model": "gpt-5-2025-08-07",
                "messages": [{"role": "user", "content": "hello"}],
                "temperature": 0.1,
                "custom_include_body": "reasoning_effort: auto\nthinking: { type: 'enabled' }",
                "custom_exclude_body": "[\"messages\"]",
                "custom_include_headers": "{\"x-test\":\"1\"}",
                "custom_url": "http://localhost:1234/v1"
            })
            .as_object()
            .cloned()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(endpoint, "/chat/completions");
        assert_eq!(upstream["temperature"], 0.1);
        assert!(upstream.get("messages").is_some());
        for stripped in [
            "custom_include_body",
            "custom_exclude_body",
            "custom_include_headers",
            "custom_url",
            "reasoning_effort",
            "thinking",
        ] {
            assert!(upstream.get(stripped).is_none(), "{stripped}");
        }

        let (claude_ep, claude_body) = build_payload(
            ChatCompletionSource::Custom,
            json!({
                "chat_completion_source": "custom",
                "custom_api_format": "claude_messages",
                "model": "claude-3-5-sonnet-latest",
                "messages": [{"role": "user", "content": "hello"}],
                "temperature": 0.1,
                "custom_include_body": "{\"max_tokens\":77}",
                "custom_exclude_body": "[\"temperature\"]",
                "custom_url": "https://api.anthropic.com/v1"
            })
            .as_object()
            .cloned()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(claude_ep, "/messages");
        assert!(claude_body.get("max_tokens").is_some());
        assert_eq!(claude_body["temperature"], 0.1);
    }

    #[test]
    fn wire_codec_encodes_canonical_messages_ir_across_providers() {
        use tt_contracts::llm_ir::{CanonicalContentPart, CanonicalMessage, CanonicalRole};
        use tt_ports::repositories::chat_completion_repository::{
            ChatCompletionWireCodec, ChatCompletionWireFormat, ChatCompletionWirePayloadRequest,
        };

        let codec = super::ProviderWirePayloadBuilder::new();
        let mut system = CanonicalMessage::new(CanonicalRole::System);
        system
            .parts
            .push(CanonicalContentPart::Text("Stay concise.".to_string()));
        let mut user = CanonicalMessage::new(CanonicalRole::User);
        user.parts
            .push(CanonicalContentPart::Text("Hello IR".to_string()));

        let claude_request = ChatCompletionWirePayloadRequest::from_payload(
            ChatCompletionSource::Claude,
            ChatCompletionWireFormat::ClaudeMessages,
            json!({
                "model": "claude-sonnet-4-5",
                "use_sysprompt": true,
                "max_tokens": 512
            })
            .as_object()
            .cloned()
            .unwrap(),
        )
        .with_canonical_messages(vec![system.clone(), user.clone()]);

        let claude = codec.encode_request(claude_request).unwrap();
        assert_eq!(claude.endpoint_path, "/messages");
        assert_eq!(claude.body["system"][0]["text"], "Stay concise.");
        assert_eq!(claude.body["messages"][0]["content"][0]["text"], "Hello IR");

        let gemini_request = ChatCompletionWirePayloadRequest::from_payload(
            ChatCompletionSource::Makersuite,
            ChatCompletionWireFormat::Gemini,
            json!({
                "model": "gemini-2.5-flash",
                "use_sysprompt": true
            })
            .as_object()
            .cloned()
            .unwrap(),
        )
        .with_canonical_messages(vec![system, user]);

        let gemini = codec.encode_request(gemini_request).unwrap();
        assert_eq!(gemini.endpoint_path, "/generateContent");
        assert_eq!(
            gemini.body["systemInstruction"]["parts"][0]["text"],
            "Stay concise."
        );
        assert_eq!(gemini.body["contents"][0]["parts"][0]["text"], "Hello IR");
    }
}
