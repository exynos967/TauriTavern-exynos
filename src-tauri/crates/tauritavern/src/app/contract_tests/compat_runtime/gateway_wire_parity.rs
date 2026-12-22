use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::watch;

use super::super::*;
use super::support::*;
use tt_adapter_llm_http::ProviderWirePayloadBuilder;
use tt_adapter_storage_core::SqlitePromptCacheRepository;
use tt_application::services::agent_model_gateway::{
    AgentModelGateway, ChatCompletionAgentModelGateway, canonical_request_messages,
    decode_chat_completion_response,
};
use tt_application::services::chat_completion_service::ChatCompletionService;
use tt_application::services::generation_runtime::GenerationRuntime;
use tt_domain::models::agent::{AgentModelMessage, AgentModelRequest, AgentModelTool};
use tt_domain::models::secret::{SecretKeys, Secrets};
use tt_domain::models::tool::{ToolChoice, ToolId};
use tt_ports::repositories::secret_repository::SecretRepository;

async fn build_gateway_harness(
    temp_path: &std::path::Path,
) -> (
    ChatCompletionAgentModelGateway,
    Arc<RecordingChatCompletionRepo>,
) {
    let fixture = agent_runtime_fixture(temp_path);
    let secret_repo = Arc::new(SqliteSecretRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    let mut secrets = Secrets::new();
    for (key, label) in [
        (SecretKeys::CLAUDE, "claude"),
        (SecretKeys::MAKERSUITE, "makersuite"),
        (SecretKeys::CUSTOM, "custom"),
        (SecretKeys::OPENAI, "openai"),
    ] {
        secrets.write_secret(
            key.to_string(),
            format!("test-secret-{label}"),
            label.to_string(),
        );
    }
    secret_repo.save(&secrets).await.expect("save test secrets");

    let recording_repo = Arc::new(RecordingChatCompletionRepo::new());
    let generation_runtime = Arc::new(GenerationRuntime::new(None, false));
    let ios_policy = tt_domain::ios_policy::resolve_ios_policy_activation_report(
        tt_domain::ios_policy::IosPolicyScope::Ignored,
        None,
        None,
    )
    .expect("ios policy");
    let chat_completion_service = Arc::new(ChatCompletionService::new(
        recording_repo.clone(),
        Arc::new(ProviderWirePayloadBuilder),
        secret_repo,
        fixture.settings_repository.clone(),
        Arc::new(SqlitePromptCacheRepository::new(Arc::clone(
            &fixture.sqlite_library,
        ))),
        generation_runtime,
        ios_policy,
    ));
    let gateway = ChatCompletionAgentModelGateway::new(chat_completion_service);
    (gateway, recording_repo)
}

fn gateway_request(
    payload: Value,
    messages: Vec<AgentModelMessage>,
    tools: Vec<AgentModelTool>,
) -> AgentModelRequest {
    AgentModelRequest {
        payload: payload.as_object().cloned().expect("payload object"),
        messages,
        tools,
        tool_choice: ToolChoice::Auto,
        provider_state: json!({ "sessionId": "gateway-wire-parity-session" }),
    }
}

#[tokio::test]
async fn agent_gateway_replays_gemini_tool_call_signature_to_makersuite_and_interactions() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (gateway, recording_repo) = build_gateway_harness(temp.path()).await;
    let (_cancel_tx, cancel_rx) = watch::channel(false);

    // Path 1: Prompt history converted via `canonical_request_messages`.
    let prompt_history = canonical_request_messages(vec![
        json!({ "role": "user", "content": "Check Tokyo weather" }),
        json!({
            "role": "assistant",
            "content": "Checking now",
            "tool_calls": [{
                "id": "call_hist_1",
                "type": "function",
                "signature": "sig-from-prompt-history",
                "function": {
                    "name": "get_weather",
                    "arguments": "{\"city\":\"Tokyo\"}"
                }
            }]
        }),
        json!({
            "role": "tool",
            "tool_call_id": "call_hist_1",
            "content": "{\"temp_c\":22}"
        }),
    ])
    .expect("canonical_request_messages succeeds");

    // 1a. Makersuite (Gemini generateContent)
    let makersuite_req = gateway_request(
        json!({
            "chat_completion_source": "makersuite",
            "model": "gemini-2.5-pro"
        }),
        prompt_history.clone(),
        Vec::new(),
    );
    gateway
        .generate_with_cancel(&makersuite_req, None, cancel_rx.clone())
        .await
        .expect("makersuite gateway generate succeeds");

    // 1b. Gemini Interactions
    let interactions_req = gateway_request(
        json!({
            "chat_completion_source": "custom",
            "custom_api_format": "gemini_interactions",
            "custom_url": "https://example.invalid/v1beta",
            "model": "gemini-2.5-pro"
        }),
        prompt_history,
        Vec::new(),
    );
    gateway
        .generate_with_cancel(&interactions_req, None, cancel_rx.clone())
        .await
        .expect("gemini_interactions gateway generate succeeds");

    // Path 2: Assistant turn decoded from real provider response via `decode_chat_completion_response`.
    let tools = vec![AgentModelTool {
        tool_id: ToolId::builtin("get_weather").expect("builtin tool id"),
        model_alias: "get_weather".to_string(),
        description: Some("Get weather".to_string()),
        input_schema: json!({ "type": "object" }),
        fields: Default::default(),
    }];
    let decoded_response = decode_chat_completion_response(
        json!({
            "id": "resp_gemini_1",
            "model": "gemini-2.5-pro",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_dec_1",
                        "type": "function",
                        "signature": "sig-from-decoded-response",
                        "function": {
                            "name": "get_weather",
                            "arguments": "{\"city\":\"Osaka\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }),
        &tools,
    )
    .expect("decode_chat_completion_response succeeds");

    let mut follow_up_messages = canonical_request_messages(vec![json!({
        "role": "user",
        "content": "Check Osaka weather"
    })])
    .expect("user message");
    follow_up_messages.push(decoded_response.message);
    follow_up_messages.extend(
        canonical_request_messages(vec![json!({
            "role": "tool",
            "tool_call_id": "call_dec_1",
            "name": "get_weather",
            "content": "{\"temp_c\":24}"
        })])
        .expect("tool result"),
    );

    let decoded_makersuite_req = gateway_request(
        json!({
            "chat_completion_source": "makersuite",
            "model": "gemini-2.5-pro"
        }),
        follow_up_messages.clone(),
        tools.clone(),
    );
    gateway
        .generate_with_cancel(&decoded_makersuite_req, None, cancel_rx.clone())
        .await
        .expect("makersuite decoded replay succeeds");

    let decoded_interactions_req = gateway_request(
        json!({
            "chat_completion_source": "custom",
            "custom_api_format": "gemini_interactions",
            "custom_url": "https://example.invalid/v1beta",
            "model": "gemini-2.5-pro"
        }),
        follow_up_messages,
        tools,
    );
    gateway
        .generate_with_cancel(&decoded_interactions_req, None, cancel_rx)
        .await
        .expect("gemini_interactions decoded replay succeeds");

    let payloads = recording_repo.recorded_payloads.lock().unwrap().clone();
    assert_eq!(payloads.len(), 4);

    let find_gemini_thought_sig = |body: &Value, call_id: &str| -> Option<String> {
        body["contents"]
            .as_array()?
            .iter()
            .filter_map(|content| content.get("parts").and_then(Value::as_array))
            .flatten()
            .find(|part| part.pointer("/functionCall/id").and_then(Value::as_str) == Some(call_id))
            .and_then(|part| part.get("thoughtSignature"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    };
    let find_interactions_sig = |body: &Value, call_id: &str| -> Option<String> {
        body["input"]
            .as_array()?
            .iter()
            .find(|step| {
                step.get("type").and_then(Value::as_str) == Some("function_call")
                    && step.get("id").and_then(Value::as_str) == Some(call_id)
            })
            .and_then(|step| step.get("signature"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    };

    assert_eq!(
        find_gemini_thought_sig(&payloads[0], "call_hist_1").as_deref(),
        Some("sig-from-prompt-history")
    );
    assert_eq!(
        find_interactions_sig(&payloads[1], "call_hist_1").as_deref(),
        Some("sig-from-prompt-history")
    );
    assert_eq!(
        find_gemini_thought_sig(&payloads[2], "call_dec_1").as_deref(),
        Some("sig-from-decoded-response")
    );
    assert_eq!(
        find_interactions_sig(&payloads[3], "call_dec_1").as_deref(),
        Some("sig-from-decoded-response")
    );
}

#[tokio::test]
async fn agent_gateway_preserves_claude_tool_result_metadata_and_rejects_malformed_error_code() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (gateway, recording_repo) = build_gateway_harness(temp.path()).await;
    let (_cancel_tx, cancel_rx) = watch::channel(false);

    let messages = canonical_request_messages(vec![
        json!({ "role": "user", "content": "Run diagnostic" }),
        json!({
            "role": "assistant",
            "content": "Running tool",
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": { "name": "run_diag", "arguments": "{}" }
            }]
        }),
        json!({
            "role": "tool",
            "tool_call_id": "call_1",
            "content": "failed",
            "is_error": true,
            "error_code": "TIMEOUT",
            "structured": { "retry": true },
            "resource_refs": ["resource:1"]
        }),
    ])
    .expect("canonical_request_messages succeeds");

    let claude_req = gateway_request(
        json!({
            "chat_completion_source": "claude",
            "model": "claude-sonnet-4-5"
        }),
        messages,
        Vec::new(),
    );
    gateway
        .generate_with_cancel(&claude_req, None, cancel_rx.clone())
        .await
        .expect("valid Claude tool result metadata through Agent Gateway must succeed");

    let payloads = recording_repo.recorded_payloads.lock().unwrap().clone();
    assert_eq!(payloads.len(), 1);

    let tool_block = payloads[0]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|msg| msg.get("content").and_then(Value::as_array))
        .flatten()
        .find(|block| {
            block.get("type").and_then(Value::as_str) == Some("tool_result")
                && block.get("tool_use_id").and_then(Value::as_str) == Some("call_1")
        })
        .expect("Claude tool_result block present");

    assert_eq!(tool_block["is_error"], true);
    let content = tool_block["content"].as_str().expect("string content");
    assert!(content.contains("failed"), "content={content}");
    assert!(content.contains("Error code: TIMEOUT"), "content={content}");
    assert!(
        content.contains(r#"Structured result: {"retry":true}"#),
        "content={content}"
    );
    assert!(
        content.contains("Resource refs: resource:1"),
        "content={content}"
    );

    // Malformed non-string error_code must still fail fast with `claude.invalid_tool_result_metadata`.
    let bad_messages = canonical_request_messages(vec![
        json!({ "role": "user", "content": "Run diagnostic" }),
        json!({
            "role": "assistant",
            "content": "Running tool",
            "tool_calls": [{
                "id": "call_bad",
                "type": "function",
                "function": { "name": "run_diag", "arguments": "{}" }
            }]
        }),
        json!({
            "role": "tool",
            "tool_call_id": "call_bad",
            "content": "failed",
            "is_error": true,
            "error_code": 123
        }),
    ])
    .expect("canonical_request_messages accepts passthrough fields");

    let bad_req = gateway_request(
        json!({
            "chat_completion_source": "claude",
            "model": "claude-sonnet-4-5"
        }),
        bad_messages,
        Vec::new(),
    );
    let err = gateway
        .generate_with_cancel(&bad_req, None, cancel_rx)
        .await
        .expect_err("malformed numeric error_code must fail fast");
    assert!(
        err.to_string()
            .contains("claude.invalid_tool_result_metadata"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn agent_gateway_preserves_non_tool_message_name_across_claude_and_post_processing() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (gateway, recording_repo) = build_gateway_harness(temp.path()).await;
    let (_cancel_tx, cancel_rx) = watch::channel(false);

    let messages = canonical_request_messages(vec![
        json!({
            "role": "user",
            "name": "Alice",
            "content": "Hello from Alice"
        }),
        json!({
            "role": "assistant",
            "name": "Bob",
            "content": "Reply from Bob"
        }),
    ])
    .expect("canonical_request_messages succeeds");

    // 1. Direct Claude wire builder without prompt post-processing.
    let direct_req = gateway_request(
        json!({
            "chat_completion_source": "claude",
            "model": "claude-sonnet-4-5"
        }),
        messages.clone(),
        Vec::new(),
    );
    gateway
        .generate_with_cancel(&direct_req, None, cancel_rx.clone())
        .await
        .expect("direct Claude request succeeds");

    // 2. Claude wire builder WITH `custom_prompt_post_processing = "merge"`.
    let merged_req = gateway_request(
        json!({
            "chat_completion_source": "claude",
            "model": "claude-sonnet-4-5",
            "custom_prompt_post_processing": "merge"
        }),
        messages,
        Vec::new(),
    );
    gateway
        .generate_with_cancel(&merged_req, None, cancel_rx)
        .await
        .expect("merged Claude request succeeds");

    let payloads = recording_repo.recorded_payloads.lock().unwrap().clone();
    assert_eq!(payloads.len(), 2);

    assert_eq!(
        payloads[0]["messages"][0]["content"][0]["text"],
        "Alice: Hello from Alice"
    );
    assert_eq!(
        payloads[0]["messages"][1]["content"][0]["text"],
        "Bob: Reply from Bob"
    );

    assert_eq!(
        payloads[1]["messages"][0]["content"][0]["text"],
        "Alice: Hello from Alice"
    );
    assert_eq!(
        payloads[1]["messages"][1]["content"][0]["text"],
        "Bob: Reply from Bob"
    );
}
