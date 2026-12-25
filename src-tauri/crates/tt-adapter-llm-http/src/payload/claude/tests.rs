use serde_json::{Value, json};

use super::build;

fn claude_payload(model: &str) -> serde_json::Map<String, Value> {
    json!({
        "model": model,
        "messages": [{"role": "user", "content": "hello"}],
    })
    .as_object()
    .cloned()
    .expect("payload must be object")
}

#[test]
fn claude_manual_reasoning_uses_legacy_thinking_and_clears_sampling() {
    let mut payload = claude_payload("claude-sonnet-4-5");
    payload.insert("max_tokens".to_string(), json!(1000));
    payload.insert("reasoning_effort".to_string(), json!("medium"));
    payload.insert("temperature".to_string(), json!(0.7));
    payload.insert("top_k".to_string(), json!(40));
    payload.insert("stream".to_string(), json!(false));

    let (_, upstream) = build(payload).expect("build should succeed");
    let body = upstream.as_object().expect("body must be object");

    assert_eq!(
        body.get("max_tokens")
            .and_then(Value::as_i64)
            .unwrap_or_default(),
        2024
    );
    assert_eq!(
        body.get("thinking")
            .and_then(Value::as_object)
            .and_then(|thinking| thinking.get("budget_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or_default(),
        1024
    );
    assert_eq!(
        body.get("thinking")
            .and_then(Value::as_object)
            .and_then(|thinking| thinking.get("type"))
            .and_then(Value::as_str)
            .unwrap_or_default(),
        "enabled"
    );
    assert!(body.get("temperature").is_none());
    assert!(body.get("top_p").is_none());
    assert!(body.get("top_k").is_none());
}

#[test]
fn claude_web_search_uses_anthropic_server_tool_for_direct_and_custom_routes() {
    for (source, custom_api_format) in [("claude", None), ("custom", Some("claude_messages"))] {
        let mut payload = claude_payload("claude-sonnet-4-5");
        payload.insert("chat_completion_source".to_string(), json!(source));
        payload.insert("enable_web_search".to_string(), json!(true));
        if let Some(format) = custom_api_format {
            payload.insert("custom_api_format".to_string(), json!(format));
        }

        let (_, upstream) = build(payload).expect("web search should map");
        assert_eq!(
            upstream["tools"][0],
            json!({
                "type": "web_search_20250305",
                "name": "web_search"
            })
        );
    }
}

#[test]
fn claude_web_search_does_not_leak_into_other_claude_transports() {
    let mut payload = claude_payload("claude-sonnet-4-5");
    payload.insert("chat_completion_source".to_string(), json!("aws_bedrock"));
    payload.insert("enable_web_search".to_string(), json!(true));

    let (_, upstream) = build(payload).expect("payload should build");
    assert!(upstream.get("tools").is_none());
}

#[test]
fn claude_rejects_unknown_tool_choice_instead_of_using_auto() {
    let mut payload = claude_payload("claude-sonnet-4-5");
    payload.insert(
        "tools".to_string(),
        json!([{
            "type": "function",
            "function": { "name": "weather", "parameters": { "type": "object" } }
        }]),
    );
    payload.insert("tool_choice".to_string(), json!("unexpected"));

    let error = build(payload).expect_err("unknown choice must fail");
    assert!(error.to_string().contains("provider.tool_choice_invalid"));
}

#[test]
fn claude_model_contract_builds_supported_requests() {
    for (model, parameters, expected) in [
        (
            "claude-sonnet-4-20250514",
            json!({"temperature": 0.7}),
            json!({"/temperature": 0.7}),
        ),
        (
            "claude-sonnet-4-20250514",
            json!({"reasoning_effort": "medium"}),
            json!({"/thinking/type": "enabled"}),
        ),
        (
            "claude-sonnet-4-5",
            json!({"temperature": 0.7, "top_p": 0.9}),
            json!({"/top_p": 0.9, "/temperature": null}),
        ),
        (
            "claude-sonnet-4-20250514",
            json!({"reasoning_effort": "medium", "assistant_prefill": "prefill"}),
            json!({"/messages": [{"role": "user", "content": [
                {"type": "text", "text": "hello"},
                {"type": "text", "text": "prefill"}
            ]}]}),
        ),
        (
            "claude-opus-5-5",
            json!({"json_schema": {"value": {"type": "object"}}}),
            json!({"/output_config/format": {"type": "json_schema", "schema": {"type": "object"}}}),
        ),
        (
            "claude-opus-5-6",
            json!({"json_schema": {"value": {"type": "object"}}}),
            json!({"/output_config/format": {"type": "json_schema", "schema": {"type": "object"}}}),
        ),
        (
            "claude-sonnet-5-5",
            json!({"json_schema": {"value": {"type": "object"}}}),
            json!({"/output_config/format": {"type": "json_schema", "schema": {"type": "object"}}}),
        ),
        (
            "claude-sonnet-5-6",
            json!({"json_schema": {"value": {"type": "object"}}}),
            json!({"/output_config/format": {"type": "json_schema", "schema": {"type": "object"}}}),
        ),
    ] {
        let mut payload = claude_payload(model);
        payload.extend(parameters.as_object().unwrap().clone());
        let (_, request) = build(payload).expect("supported request should build");
        for (pointer, value) in expected.as_object().unwrap() {
            assert_eq!(
                request.pointer(pointer).unwrap_or(&Value::Null),
                value,
                "{model}: {pointer}"
            );
        }
    }
}

#[test]
fn claude_use_sysprompt_collects_only_leading_system_messages() {
    let payload = json!({
        "model": "claude-3-5-sonnet-latest",
        "use_sysprompt": true,
        "messages": [
            {"role": "system", "content": "s1"},
            {"role": "system", "content": "s2"},
            {"role": "user", "content": "u1"},
            {"role": "system", "content": "late system"},
            {"role": "user", "content": "u2"}
        ]
    })
    .as_object()
    .cloned()
    .expect("payload must be object");

    let (_, upstream) = build(payload).expect("build should succeed");
    let body = upstream.as_object().expect("body must be object");

    let system = body
        .get("system")
        .and_then(Value::as_array)
        .expect("system must be array");
    assert_eq!(system.len(), 2);
    assert_eq!(system[0]["text"].as_str().unwrap_or_default(), "s1");
    assert_eq!(system[1]["text"].as_str().unwrap_or_default(), "s2");

    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .expect("messages must be array");
    let joined = messages
        .iter()
        .filter_map(|message| message.get("content").and_then(Value::as_array))
        .flat_map(|parts| parts.iter())
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("late system"));
}

#[test]
fn claude_tool_calls_and_results_are_structured() {
    let payload = json!({
        "model": "claude-3-5-sonnet-latest",
        "stream": true,
        "messages": [
            {
                "role": "assistant",
                "tool_calls": [{
                    "id": "call_weather",
                    "type": "function",
                    "function": {
                        "name": "weather",
                        "arguments": "{\"city\":\"Paris\"}"
                    }
                }]
            },
            {
                "role": "tool",
                "tool_call_id": "call_weather",
                "content": "{\"temperature\":20}"
            }
        ],
        "tools": [{
            "type": "function",
            "function": {
                "name": "weather",
                "description": "get weather",
                "parameters": { "type": "object", "properties": {} },
                "strict": true
            }
        }]
    })
    .as_object()
    .cloned()
    .expect("payload must be object");

    let (_, upstream) = build(payload).expect("build should succeed");
    let body = upstream.as_object().expect("body must be object");
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .expect("messages must be array");

    let assistant_blocks = messages
        .first()
        .and_then(Value::as_object)
        .and_then(|message| message.get("content"))
        .and_then(Value::as_array)
        .expect("assistant content must be array");
    assert_eq!(
        assistant_blocks[0]["type"].as_str().unwrap_or_default(),
        "tool_use"
    );
    assert_eq!(
        assistant_blocks[0]["id"].as_str().unwrap_or_default(),
        "call_weather"
    );
    assert_eq!(
        assistant_blocks[0]["name"].as_str().unwrap_or_default(),
        "weather"
    );
    assert_eq!(upstream["tools"][0]["eager_input_streaming"], true);
    assert_eq!(upstream["tools"][0]["strict"], true);

    let tool_result_block = messages
        .get(1)
        .and_then(Value::as_object)
        .and_then(|message| message.get("content"))
        .and_then(Value::as_array)
        .and_then(|parts| parts.first())
        .and_then(Value::as_object)
        .expect("tool result block must be object");
    assert_eq!(
        tool_result_block
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        "tool_result"
    );
    assert_eq!(
        tool_result_block
            .get("tool_use_id")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        "call_weather"
    );
}

#[test]
fn claude_native_content_blocks_are_replayed() {
    let payload = json!({
        "model": "claude-sonnet-4-20250514",
        "messages": [{
            "role": "assistant",
            "content": "",
            "native": {
                "claude": {
                    "content": [
                        { "type": "thinking", "thinking": "plan", "signature": "sig_thinking" },
                        { "type": "tool_use", "id": "call_1", "name": "weather", "input": { "city": "Paris" } }
                    ]
                }
            },
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": { "name": "weather", "arguments": "{\"city\":\"Paris\"}" }
            }]
        }],
        "tools": [{
            "type": "function",
            "function": {
                "name": "weather",
                "description": "get weather",
                "parameters": { "type": "object", "properties": {} }
            }
        }]
    })
    .as_object()
    .cloned()
    .expect("payload must be object");

    let (_, upstream) = build(payload).expect("build should succeed");
    let blocks = upstream
        .pointer("/messages/0/content")
        .and_then(Value::as_array)
        .expect("assistant native content should be replayed");

    assert_eq!(blocks[0]["type"], "thinking");
    assert_eq!(blocks[0]["signature"], "sig_thinking");
    assert_eq!(blocks[1]["type"], "tool_use");
    assert_eq!(blocks[1]["id"], "call_1");
}

#[test]
fn claude_coalesces_exact_split_native_turn() {
    let native_content = json!([
        { "type": "text", "text": "Checking weather" },
        { "type": "tool_use", "id": "call_1", "name": "weather", "input": { "city": "Paris" } }
    ]);
    let mut messages = json!([
        {
            "role": "assistant",
            "content": "Checking weather",
            "native": { "claude": { "content": native_content.clone() } }
        },
        {
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": { "name": "weather", "arguments": "{\"city\":\"Paris\"}" }
            }],
            "native": { "claude": { "content": native_content.clone() } }
        },
        {
            "role": "tool",
            "tool_call_id": "call_1",
            "content": "Sunny"
        }
    ]);
    let payload = json!({
        "model": "claude-sonnet-4-20250514",
        "messages": messages.clone(),
        "tools": [{
            "type": "function",
            "function": {
                "name": "weather",
                "description": "get weather",
                "parameters": { "type": "object", "properties": {} }
            }
        }]
    })
    .as_object()
    .cloned()
    .expect("payload must be object");

    let (_, upstream) = build(payload).expect("build should succeed");
    assert_eq!(
        upstream.pointer("/messages/0/content"),
        Some(&native_content)
    );
    assert_eq!(upstream["messages"].as_array().map(Vec::len), Some(2));

    *messages
        .pointer_mut("/1/native/claude/content/0/text")
        .expect("native text must exist") = json!("Different");
    let payload = json!({
        "model": "claude-sonnet-4-20250514",
        "messages": messages,
        "tools": [{
            "type": "function",
            "function": {
                "name": "weather",
                "description": "get weather",
                "parameters": { "type": "object", "properties": {} }
            }
        }]
    })
    .as_object()
    .cloned()
    .expect("payload must be object");
    let error = build(payload).expect_err("mismatched split native content must fail");
    assert!(error.to_string().contains("mismatched native content"));
}

#[test]
fn claude_converts_openai_image_url_blocks() {
    let payload = json!({
        "model": "claude-3-5-sonnet-latest",
        "messages": [{
            "role": "user",
            "content": [
                { "type": "text", "text": "describe" },
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } }
            ]
        }]
    })
    .as_object()
    .cloned()
    .expect("payload must be object");

    let (_, upstream) = build(payload).expect("build should succeed");
    let body = upstream.as_object().expect("body must be object");
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .expect("messages must be array");

    let content = messages[0]
        .get("content")
        .and_then(Value::as_array)
        .expect("message content must be array");

    assert_eq!(content[0]["type"].as_str().unwrap_or_default(), "text");
    assert_eq!(content[0]["text"].as_str().unwrap_or_default(), "describe");

    assert_eq!(content[1]["type"].as_str().unwrap_or_default(), "image");
    assert_eq!(
        content[1]["source"]["type"].as_str().unwrap_or_default(),
        "base64"
    );
    assert_eq!(
        content[1]["source"]["media_type"]
            .as_str()
            .unwrap_or_default(),
        "image/png"
    );
    assert_eq!(
        content[1]["source"]["data"].as_str().unwrap_or_default(),
        "AAAA"
    );
}

#[test]
fn claude_direct_rejects_non_remote_image_urls() {
    for url in ["/user/images/cat.png", "file:///tmp/cat.png"] {
        let payload = json!({
            "model": "claude-3-5-sonnet-latest",
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "image_url", "image_url": { "url": url } }
                ]
            }]
        })
        .as_object()
        .cloned()
        .expect("payload must be object");

        let error = build(payload).expect_err("local image URL should fail");
        assert!(
            error.to_string().contains("remote http(s) image URLs"),
            "{url}: {error}"
        );
    }
}

#[test]
fn claude_rejects_audio_video_content_parts() {
    for part in [
        json!({ "type": "audio_url", "audio_url": { "url": "data:audio/wav;base64,AAAA" } }),
        json!({ "type": "video_url", "video_url": { "url": "data:video/mp4;base64,AAAA" } }),
    ] {
        for content in [json!([part.clone()]), part.clone()] {
            let payload = json!({
                "model": "claude-3-5-sonnet-latest",
                "messages": [{
                    "role": "user",
                    "content": content
                }]
            })
            .as_object()
            .cloned()
            .expect("payload must be object");

            let error = build(payload).expect_err("unsupported media should fail");
            assert!(
                error
                    .to_string()
                    .contains("does not support audio or video content parts"),
                "{part}"
            );
        }
    }
}

#[test]
fn claude_rejects_media_in_system_prompt() {
    let payload = json!({
        "model": "claude-3-5-sonnet-latest",
        "use_sysprompt": true,
        "messages": [
            {
                "role": "system",
                "content": [
                    { "type": "audio_url", "audio_url": { "url": "data:audio/wav;base64,AAAA" } }
                ]
            },
            { "role": "user", "content": "ok" }
        ]
    })
    .as_object()
    .cloned()
    .expect("payload must be object");

    let error = build(payload).expect_err("system media should fail");
    assert!(error.to_string().contains("cannot preserve audio input"));
}

#[test]
fn claude_moves_images_out_of_assistant_messages() {
    let payload = json!({
        "model": "claude-3-5-sonnet-latest",
        "messages": [
            {
                "role": "assistant",
                "content": [
                    { "type": "text", "text": "here" },
                    { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } }
                ]
            },
            { "role": "user", "content": "ok" }
        ]
    })
    .as_object()
    .cloned()
    .expect("payload must be object");

    let (_, upstream) = build(payload).expect("build should succeed");
    let body = upstream.as_object().expect("body must be object");
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .expect("messages must be array");

    let assistant_content = messages[0]
        .get("content")
        .and_then(Value::as_array)
        .expect("assistant content must be array");
    assert!(
        !assistant_content
            .iter()
            .any(|block| block.get("type").and_then(Value::as_str) == Some("image"))
    );

    let user_content = messages[1]
        .get("content")
        .and_then(Value::as_array)
        .expect("user content must be array");
    assert!(
        user_content
            .iter()
            .any(|block| block.get("type").and_then(Value::as_str) == Some("image"))
    );
}

#[test]
fn claude_sampling_free_models_drop_non_default_sampling_params() {
    for model in [
        "claude-opus-5",
        "claude-fable-5",
        "claude-mythos-5",
        "claude-sonnet-5",
        "claude-opus-4-7",
    ] {
        let mut payload = claude_payload(model);
        payload.insert("temperature".to_string(), json!(0.7));
        payload.insert("top_p".to_string(), json!(0.9));
        payload.insert("top_k".to_string(), json!(40));

        let (_, upstream) = build(payload).expect("build should succeed");
        let body = upstream.as_object().expect("body must be object");

        assert!(body.get("temperature").is_none(), "{model}");
        assert!(body.get("top_p").is_none(), "{model}");
        assert!(body.get("top_k").is_none(), "{model}");
    }
}

#[test]
fn claude_unknown_models_do_not_inherit_reasoning_support() {
    let mut payload = claude_payload("claude-unknown");
    payload.insert("reasoning_effort".to_string(), json!("medium"));

    let error = build(payload).expect_err("build should fail");
    assert!(
        error
            .to_string()
            .contains("does not support reasoning_effort")
    );
}

#[test]
fn claude_adaptive_reasoning_uses_adaptive_thinking_and_effort() {
    for model in [
        "claude-opus-5",
        "claude-fable-5",
        "claude-mythos-5",
        "claude-sonnet-5",
        "claude-haiku-5-5",
        "claude-opus-4-7",
        "claude-opus-4-8",
    ] {
        let mut payload = claude_payload(model);
        payload.insert("reasoning_effort".to_string(), json!("high"));
        payload.insert("include_reasoning".to_string(), json!(true));

        let (_, upstream) = build(payload).expect("build should succeed");
        let body = upstream.as_object().expect("body must be object");

        assert_eq!(
            body.get("thinking")
                .and_then(Value::as_object)
                .and_then(|thinking| thinking.get("type"))
                .and_then(Value::as_str)
                .unwrap_or_default(),
            "adaptive",
            "{model} should use adaptive thinking"
        );
        assert_eq!(
            body.get("thinking")
                .and_then(Value::as_object)
                .and_then(|thinking| thinking.get("display"))
                .and_then(Value::as_str)
                .unwrap_or_default(),
            "summarized",
            "{model} should request summarized reasoning"
        );
        assert_eq!(
            body.get("output_config")
                .and_then(Value::as_object)
                .and_then(|config| config.get("effort"))
                .and_then(Value::as_str)
                .unwrap_or_default(),
            "high",
            "{model} should map reasoning_effort to output_config.effort"
        );
        assert!(
            body.get("thinking")
                .and_then(Value::as_object)
                .and_then(|thinking| thinking.get("budget_tokens"))
                .is_none(),
            "{model} should not use legacy budget_tokens"
        );
    }
}

#[test]
fn claude_default_thinking_only_requests_visible_summary() {
    for model in [
        "claude-opus-5",
        "claude-fable-5",
        "claude-mythos-5",
        "claude-sonnet-5",
        "claude-haiku-5-5",
    ] {
        let mut visible_payload = claude_payload(model);
        visible_payload.insert("include_reasoning".to_string(), json!(true));

        let (_, visible) = build(visible_payload).expect("build should succeed");
        assert_eq!(
            visible.pointer("/thinking/type").and_then(Value::as_str),
            Some("adaptive"),
            "{model}"
        );
        assert_eq!(
            visible.pointer("/thinking/display").and_then(Value::as_str),
            Some("summarized"),
            "{model}"
        );
        assert!(visible.get("output_config").is_none(), "{model}");

        let (_, hidden) = build(claude_payload(model)).expect("build should succeed");
        assert!(hidden.get("thinking").is_none(), "{model}");
        assert!(hidden.get("output_config").is_none(), "{model}");
    }

    let mut opt_in_payload = claude_payload("claude-opus-4-8");
    opt_in_payload.insert("include_reasoning".to_string(), json!(true));
    let (_, opt_in) = build(opt_in_payload).expect("build should succeed");
    assert!(opt_in.get("thinking").is_none());
}

#[test]
fn claude_json_output_coexists_with_thinking_and_tools() {
    let schema = json!({"type": "object", "properties": {"answer": {"type": "string"}}});
    let mut payload = claude_payload("claude-fable-5-1");
    payload.insert("reasoning_effort".into(), json!("high"));
    payload.insert(
        "json_schema".into(),
        json!({"name": "answer", "value": schema}),
    );
    payload.insert(
        "tools".into(),
        json!([{"type": "function", "function": {
            "name": "lookup", "parameters": {"type": "object"}
        }}]),
    );
    let (_, request) = build(payload).unwrap();
    assert_eq!(
        request["output_config"],
        json!({"effort": "high", "format": {"type": "json_schema", "schema": schema}})
    );
    assert_eq!(request["tools"][0]["name"], "lookup");
    assert_eq!(request["tools"].as_array().unwrap().len(), 1);
    assert!(request.get("tool_choice").is_none());
}

#[test]
fn tool_turns_do_not_depend_on_tool_definitions() {
    let payload = json!({"model":"claude-sonnet-4-5", "tools":[{"type":"function","function":{"name":"capture","parameters":{"type":"object"}}}],
            "messages":[
                {"role":"user","content":"capture"},
                {"role":"assistant","content":"","tool_calls":[{"id":"call_1","type":"function","function":{"name":"capture","arguments":"{}"}}]},
                {"role":"tool","tool_call_id":"call_1","name":"capture","content":[{"type":"text","text":"screen"},{"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}}]}
            ]}).as_object().unwrap().clone();
    let expected = json!([
        {"role":"assistant","content":[{"type":"tool_use","id":"call_1","name":"capture","input":{}}]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":[
            {"type":"text","text":"screen"},
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}}
        ]}]}
    ]);
    for with_tools in [true, false] {
        let mut payload = payload.clone();
        if !with_tools {
            payload.remove("tools");
        }
        let (_, upstream) = build(payload).unwrap();
        assert_eq!(
            upstream["messages"].as_array().unwrap()[1..],
            expected.as_array().unwrap()[..]
        );
    }
}

#[test]
fn tool_result_preserves_error_code_structured_and_resource_refs_within_claude_schema() {
    let payload = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            {"role": "user", "content": "run checks"},
            {
                "role": "assistant",
                "content": "",
                "tool_calls": [
                    {"id": "call_raw_err", "type": "function", "function": {"name": "fetch", "arguments": "{}"}},
                    {"id": "call_compiled_err", "type": "function", "function": {"name": "worldinfo.search", "arguments": "{}"}},
                    {"id": "call_structured_only", "type": "function", "function": {"name": "lookup", "arguments": "{}"}},
                    {"id": "call_media_err", "type": "function", "function": {"name": "capture", "arguments": "{}"}}
                ]
            },
            {
                "role": "tool",
                "tool_call_id": "call_raw_err",
                "name": "fetch",
                "is_error": true,
                "error_code": "tool.timeout",
                "structured": {"elapsed_ms": 5000, "retryable": true},
                "resource_refs": ["log:run-1", "doc:spec"],
                "content": "Timed out"
            },
            {
                "role": "tool",
                "tool_call_id": "call_compiled_err",
                "name": "worldinfo.search",
                "is_error": true,
                "error_code": "worldinfo.book_locked",
                "structured": {"book": "Lore", "retryable": false},
                "resource_refs": ["worldinfo:Lore#7"],
                "content": "## Tool error (worldinfo.book_locked)\n\nBook is locked"
            },
            {
                "role": "tool",
                "tool_call_id": "call_structured_only",
                "name": "lookup",
                "structured": {"hp": 88, "zone": "citadel"},
                "resource_refs": ["state:sheet"],
                "content": "{\"hp\":88,\"zone\":\"citadel\"}"
            },
            {
                "role": "tool",
                "tool_call_id": "call_media_err",
                "name": "capture",
                "is_error": true,
                "error_code": "capture.truncated",
                "structured": {"clipped": true},
                "resource_refs": ["media:frame-1"],
                "content": [
                    {"type": "text", "text": "partial screen"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
                ]
            }
        ]
    })
    .as_object()
    .unwrap()
    .clone();

    let (_, upstream) = build(payload).expect("claude payload builds with full tool metadata");
    let tool_blocks: Vec<&serde_json::Map<String, Value>> = upstream["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m.get("content").and_then(Value::as_array))
        .flatten()
        .filter_map(Value::as_object)
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
        .collect();
    assert_eq!(tool_blocks.len(), 4);

    // Every Anthropic tool_result block must strictly stay within native schema keys.
    for block in &tool_blocks {
        for key in block.keys() {
            assert!(
                matches!(
                    key.as_str(),
                    "type" | "tool_use_id" | "content" | "is_error"
                ),
                "unexpected non-Anthropic key `{key}` on Claude tool_result block: {block:?}"
            );
        }
    }

    // 1. Raw string error encodes error_code, structured, and resource_refs.
    let raw_err = tool_blocks[0];
    assert_eq!(raw_err["tool_use_id"], "call_raw_err");
    assert_eq!(raw_err["is_error"], true);
    let raw_text = raw_err["content"].as_str().unwrap();
    assert!(raw_text.contains("Timed out"));
    assert!(raw_text.contains("Error code: tool.timeout"));
    assert!(raw_text.contains("Structured result: {\"elapsed_ms\":5000,\"retryable\":true}"));
    assert!(raw_text.contains("Resource refs: doc:spec, log:run-1"));

    // 2. Pre-formatted error banner does not duplicate error_code, while still encoding structured & resource_refs.
    let compiled_err = tool_blocks[1];
    assert_eq!(compiled_err["tool_use_id"], "call_compiled_err");
    assert_eq!(compiled_err["is_error"], true);
    let compiled_text = compiled_err["content"].as_str().unwrap();
    assert_eq!(
        compiled_text.matches("worldinfo.book_locked").count(),
        1,
        "error_code already in banner must not be duplicated: {compiled_text}"
    );
    assert!(compiled_text.contains("Structured result: {\"book\":\"Lore\",\"retryable\":false}"));
    assert!(compiled_text.contains("Resource refs: worldinfo:Lore#7"));

    // 3. Structured-only string content does not duplicate the JSON payload, while still encoding resource_refs.
    let structured_only = tool_blocks[2];
    assert_eq!(structured_only["tool_use_id"], "call_structured_only");
    assert!(structured_only.get("is_error").is_none());
    let structured_text = structured_only["content"].as_str().unwrap();
    assert_eq!(
        structured_text
            .matches("{\"hp\":88,\"zone\":\"citadel\"}")
            .count(),
        1,
        "structured JSON already in content must not be duplicated: {structured_text}"
    );
    assert!(structured_text.contains("Resource refs: state:sheet"));

    // 4. Array (text + image) content preserves existing blocks and appends one metadata text block.
    let media_err = tool_blocks[3];
    assert_eq!(media_err["tool_use_id"], "call_media_err");
    assert_eq!(media_err["is_error"], true);
    let media_blocks = media_err["content"].as_array().unwrap();
    assert_eq!(media_blocks.len(), 3);
    assert_eq!(
        media_blocks[0],
        json!({"type": "text", "text": "partial screen"})
    );
    assert_eq!(media_blocks[1]["type"], "image");
    let appended = media_blocks[2]["text"].as_str().unwrap();
    assert!(appended.contains("Error code: capture.truncated"));
    assert!(appended.contains("Structured result: {\"clipped\":true}"));
    assert!(appended.contains("Resource refs: media:frame-1"));
}

#[test]
fn tool_result_deduplicates_unordered_refs_structured_values_and_enforces_size_bounds() {
    use tt_contracts::llm_ir::{
        MAX_TOOL_RESULT_ERROR_CODE_BYTES, MAX_TOOL_RESULT_RESOURCE_REF_BYTES,
        MAX_TOOL_RESULT_RESOURCE_REFS, MAX_TOOL_RESULT_STRUCTURED_BYTES,
    };

    // 1. Duplicate + out-of-order resource_refs collapse to one deterministic sorted list;
    // existing unordered refs and whitespace/key-order-different structured JSON are deduplicated
    // by structured equality rather than brittle substring matching.
    let payload = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            {"role": "user", "content": "dedup check"},
            {
                "role": "assistant",
                "content": "",
                "tool_calls": [
                    {"id": "call_dedup_new", "type": "function", "function": {"name": "search", "arguments": "{}"}},
                    {"id": "call_dedup_existing_unordered", "type": "function", "function": {"name": "search", "arguments": "{}"}},
                    {"id": "call_dedup_partial", "type": "function", "function": {"name": "search", "arguments": "{}"}}
                ]
            },
            {
                "role": "tool",
                "tool_call_id": "call_dedup_new",
                "name": "search",
                "resource_refs": ["z:1", "a:2", "z:1", "m:3", " a:2 "],
                "content": "ok"
            },
            {
                "role": "tool",
                "tool_call_id": "call_dedup_existing_unordered",
                "name": "search",
                "structured": {"hp": 88, "zone": "citadel"},
                "resource_refs": ["z:1", "a:2", "z:1"],
                "content": "Summary\n\nStructured result: { \"zone\": \"citadel\", \"hp\": 88 }\nResource refs: z:1, a:2"
            },
            {
                "role": "tool",
                "tool_call_id": "call_dedup_partial",
                "name": "search",
                "resource_refs": ["z:1", "m:3", "a:2", "m:3"],
                "content": "Partial\n\nResource refs: z:1, a:2"
            }
        ]
    })
    .as_object()
    .unwrap()
    .clone();

    let (_, upstream) = build(payload).expect("dedup payload builds cleanly");
    let tool_blocks: Vec<&serde_json::Map<String, Value>> = upstream["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m.get("content").and_then(Value::as_array))
        .flatten()
        .filter_map(Value::as_object)
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
        .collect();
    assert_eq!(tool_blocks.len(), 3);

    assert_eq!(
        tool_blocks[0]["content"],
        json!("ok\n\nResource refs: a:2, m:3, z:1")
    );
    assert_eq!(
        tool_blocks[1]["content"],
        json!(
            "Summary\n\nStructured result: { \"zone\": \"citadel\", \"hp\": 88 }\nResource refs: z:1, a:2"
        ),
        "equivalent unordered refs & whitespace-different JSON must not be re-emitted"
    );
    assert_eq!(
        tool_blocks[2]["content"],
        json!("Partial\n\nResource refs: z:1, a:2\n\nResource refs: m:3"),
        "only refs absent from the existing set should be appended"
    );

    // 2. Oversized error_code, structured payload, ref count, and single ref fail fast.
    let run_with_tool_msg = |tool_msg: Value| {
        let payload = json!({
            "model": "claude-sonnet-4-5",
            "messages": [
                {"role": "user", "content": "check limits"},
                {"role": "assistant", "content": "", "tool_calls": [{"id": "call_lim", "type": "function", "function": {"name": "search", "arguments": "{}"}}]},
                tool_msg
            ]
        })
        .as_object()
        .unwrap()
        .clone();
        build(payload)
    };

    let long_code = "e".repeat(MAX_TOOL_RESULT_ERROR_CODE_BYTES + 1);
    let err = run_with_tool_msg(json!({
        "role": "tool",
        "tool_call_id": "call_lim",
        "is_error": true,
        "error_code": long_code,
        "content": "fail"
    }))
    .expect_err("oversized error_code must fail fast");
    assert!(err.to_string().contains("error_code") && err.to_string().contains("exceeds"));

    let huge_structured = "x".repeat(MAX_TOOL_RESULT_STRUCTURED_BYTES + 16);
    let err = run_with_tool_msg(json!({
        "role": "tool",
        "tool_call_id": "call_lim",
        "structured": {"blob": huge_structured},
        "content": "ok"
    }))
    .expect_err("oversized structured payload must fail fast");
    assert!(err.to_string().contains("structured") && err.to_string().contains("exceeds"));

    let too_many_refs: Vec<String> = (0..=MAX_TOOL_RESULT_RESOURCE_REFS)
        .map(|i| format!("ref:{i}"))
        .collect();
    let err = run_with_tool_msg(json!({
        "role": "tool",
        "tool_call_id": "call_lim",
        "resource_refs": too_many_refs,
        "content": "ok"
    }))
    .expect_err("excessive unique resource_refs count must fail fast");
    assert!(err.to_string().contains("resource_refs") && err.to_string().contains("exceeds"));

    let huge_ref = "r".repeat(MAX_TOOL_RESULT_RESOURCE_REF_BYTES + 1);
    let err = run_with_tool_msg(json!({
        "role": "tool",
        "tool_call_id": "call_lim",
        "resource_refs": [huge_ref],
        "content": "ok"
    }))
    .expect_err("oversized single resource_ref must fail fast");
    assert!(err.to_string().contains("resource_refs") && err.to_string().contains("exceeds"));
}

#[test]
fn claude_preserves_explicit_array_and_null_vs_omitted_content_shapes() {
    let payload = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            { "role": "assistant" },
            { "role": "assistant", "content": null },
            { "role": "user", "content": "Run tools" },
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [
                    { "id": "call_single_arr", "type": "function", "function": { "name": "f1", "arguments": "{}" } },
                    { "id": "call_empty_arr", "type": "function", "function": { "name": "f2", "arguments": "{}" } }
                ]
            },
            {
                "role": "tool",
                "tool_call_id": "call_single_arr",
                "content": [{ "type": "text", "text": "abc" }]
            },
            {
                "role": "tool",
                "tool_call_id": "call_empty_arr",
                "content": []
            }
        ]
    });

    let (_, body) = build(payload.as_object().cloned().unwrap()).expect("claude payload builds");
    let messages = body["messages"].as_array().unwrap();

    // Missing `content` assistant message is omitted; explicit `content: null` assistant emits placeholder.
    assert_eq!(messages[0]["role"], "assistant");
    assert_eq!(
        messages[0]["content"],
        json!([{ "type": "text", "text": "\u{200b}" }])
    );
    // Assistant with `content: null` + tool_calls must NOT emit a spurious placeholder before tool_use blocks.
    assert_eq!(messages[2]["role"], "assistant");
    assert_eq!(messages[2]["content"][0]["type"], "tool_use");
    assert_eq!(messages[2]["content"][1]["type"], "tool_use");

    // Both single-text array and empty array tool results stay on Claude's array content branch.
    let tool_blocks: Vec<&Value> = messages[3]["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|block| block["type"] == "tool_result")
        .collect();
    assert_eq!(tool_blocks.len(), 2);
    assert_eq!(tool_blocks[0]["tool_use_id"], "call_single_arr");
    assert_eq!(
        tool_blocks[0]["content"],
        json!([{ "type": "text", "text": "abc" }])
    );
    assert_eq!(tool_blocks[1]["tool_use_id"], "call_empty_arr");
    assert_eq!(
        tool_blocks[1]["content"],
        json!([{ "type": "text", "text": "\u{200b}" }])
    );
}
