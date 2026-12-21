use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::Notify;

use super::super::*;
use super::support::*;
use crate::infrastructure::logging::llm_api_logs::{
    LlmApiLogStore, LoggingChatCompletionRepository,
};
use tt_adapter_provider_http::ProviderWirePayloadBuilder;
use tt_adapter_storage_core::SqlitePromptCacheRepository;
use tt_application::services::chat_completion_service::ChatCompletionService;
use tt_application::services::generation_runtime::GenerationRuntime;
use tt_application::services::prompt_template_service::resolve_authoritative_chat_scope_key;
use tt_contracts::context_compiler::{CompilationMode, ExtensionPromptDto};
use tt_contracts::tavern_helper::TavernLorebookEntryInputDto;
use tt_domain::models::chat::{Chat, ChatMessage};
use tt_domain::models::quick_reply::QuickReplySet;
use tt_domain::models::secret::Secrets;
use tt_domain::models::world_info::{WorldBookScope, WorldEntry};
use tt_ports::repositories::chat_commit_repository::{
    ChatCommitOperation, ChatCommitRepository, ChatCommitTarget,
};
use tt_ports::repositories::chat_completion_repository::ChatCompletionRepository;
use tt_ports::repositories::quick_reply_repository::QuickReplyRepository as _;
use tt_ports::repositories::secret_repository::SecretRepository;
use tt_ports::repositories::settings_repository::SettingsRepository;

#[tokio::test]
async fn context_compiler_provenance_persists_in_llm_api_log_and_strips_wire_field() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let char_name = "Alice";
    let chat_file = "alice_prov.jsonl";
    let book = "ProvBook";

    save_test_character(
        &fixture.character_repository,
        char_name,
        book,
        json!({ "hp": 88 }),
    )
    .await;
    let mut entry = WorldEntry::new_default(book, 1, 0);
    entry.comment = "Citadel Rule".to_string();
    entry.keys = vec!["citadel".to_string()];
    entry.content = "The Citadel floats above the sea.".to_string();
    fixture
        .world_info_engine
        .upsert_entries_batch(book, vec![entry])
        .await
        .expect("seed world book");

    let msg0 = ChatMessage::user("Traveler", "Tell me about the citadel.");
    save_test_chat(&fixture.chat_repository, char_name, chat_file, vec![msg0]).await;

    let preset_doc = JsonDocument::from_serialize(&json!({
        "prompts": [
            {
                "identifier": "main",
                "name": "Main System",
                "role": "system",
                "content": "You are {{char}}. <% setvar('seen', 1); %>Current HP=<%- getvar('hp') %>.",
                "enabled": true
            },
            { "identifier": "chatHistory", "marker": true, "enabled": true }
        ],
        "prompt_order": [{
            "character_id": 100001,
            "order": [
                { "identifier": "main", "enabled": true },
                { "identifier": "chatHistory", "enabled": true }
            ]
        }]
    }))
    .expect("preset doc");
    fixture
        .preset_repository
        .save_preset("ProvPreset", &PresetType::OpenAI, preset_doc)
        .await
        .expect("save preset");

    let mut req = default_compile_request(
        AgentChatRef::Character {
            character_id: char_name.to_string(),
            file_name: chat_file.to_string(),
        },
        "stable-prov-test",
    );
    req.preset_name = Some("ProvPreset".to_string());
    req.model_id = Some("gpt-4o".to_string());
    req.user_name = Some("Traveler".to_string());
    req.extra_world_books = vec![(WorldBookScope::Global, book.to_string())];
    req.world_info_hard_token_cap = Some(1200);
    req.include_world_info = true;

    let compiled = fixture
        .context_compiler
        .compile_chat_context(req)
        .await
        .expect("compile_chat_context succeeds");

    let mut req_dto = compiled
        .to_chat_completion_request_dto(false)
        .expect("build chat completion request dto with provenance");
    assert!(
        req_dto.payload.contains_key("_tauritavern_provenance"),
        "compiled request DTO should carry internal _tauritavern_provenance before preparation"
    );
    assert!(
        compiled
            .provenance
            .template_trace
            .as_ref()
            .is_some_and(|t| t.mutations.iter().any(|m| m.key == "seen")),
        "expected EJS template mutation trace in provenance: {:?}",
        compiled.provenance.template_trace
    );
    assert!(
        compiled
            .provenance
            .world_info_trace
            .as_ref()
            .is_some_and(|w| !w.entries.is_empty()),
        "expected world_info_trace in provenance"
    );

    // Wire ChatCompletionService with LoggingChatCompletionRepository + RecordingChatCompletionRepo.
    let secret_repo = Arc::new(SqliteSecretRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    save_openai_secret(&secret_repo, "sk-contract-test").await;

    let recorded_entry_id = Arc::new(StdMutex::new(None::<u64>));
    let log_published = Arc::new(Notify::new());
    let id_clone = Arc::clone(&recorded_entry_id);
    let notify_clone = Arc::clone(&log_published);
    let log_store = Arc::new(LlmApiLogStore::with_publisher(
        temp.path().join("llm-logs"),
        move |entry| {
            *id_clone.lock().unwrap() = Some(entry.id);
            notify_clone.notify_waiters();
        },
    ));
    log_store.set_stream_enabled(true);
    let recording_repo = Arc::new(RecordingChatCompletionRepo::new());
    let logging_repo: Arc<dyn ChatCompletionRepository> = Arc::new(
        LoggingChatCompletionRepository::new(recording_repo.clone(), Arc::clone(&log_store)),
    );
    let generation_runtime = Arc::new(GenerationRuntime::new(None, false));
    let ios_policy = tt_domain::ios_policy::resolve_ios_policy_activation_report(
        tt_domain::ios_policy::IosPolicyScope::Ignored,
        None,
        None,
    )
    .expect("ios policy");
    let chat_completion_service = ChatCompletionService::new(
        logging_repo,
        Arc::new(ProviderWirePayloadBuilder),
        secret_repo,
        fixture.settings_repository.clone(),
        Arc::new(SqlitePromptCacheRepository::new(Arc::clone(
            &fixture.sqlite_library,
        ))),
        Arc::clone(&generation_runtime),
        ios_policy,
    );

    req_dto
        .payload
        .insert("chat_completion_source".to_string(), json!("openai"));
    req_dto.payload.insert("model".to_string(), json!("gpt-4o"));

    let registered = generation_runtime
        .register_request("prov-req-1")
        .expect("register request");
    let _ = chat_completion_service
        .generate_request(registered, req_dto)
        .await
        .expect("chat_completion_service.generate_request succeeds");

    // Upstream wire payload MUST NOT leak `_tauritavern_provenance`.
    let sent = recording_repo.recorded_payloads.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].get("_tauritavern_provenance").is_none(),
        "internal _tauritavern_provenance leaked onto wire payload!"
    );

    // Wait deterministically for background log store write completion.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if recorded_entry_id.lock().unwrap().is_some() {
                break;
            }
            let notified = log_published.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if recorded_entry_id.lock().unwrap().is_some() {
                break;
            }
            notified.await;
        }
    })
    .await
    .expect("LLM API log persisted");

    let log_id = recorded_entry_id.lock().unwrap().expect("log id");
    let view = log_store.get_view(log_id).await.expect("load log view");
    let persisted_prov = view
        .provenance
        .expect("LlmApiLogViewDto must include persisted PromptProvenanceDto");
    assert!(!persisted_prov.pieces.is_empty());
    assert!(persisted_prov.total_tokens > 0);
    assert!(
        persisted_prov
            .template_trace
            .as_ref()
            .is_some_and(|t| t.mutations.iter().any(|m| m.key == "seen"))
    );
    assert!(
        persisted_prov
            .world_info_trace
            .as_ref()
            .is_some_and(|w| !w.entries.is_empty())
    );
}

#[tokio::test]
async fn context_compiler_fails_fast_on_missing_invalid_corrupt_preset_and_malformed_tool_ids() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let char_name = "Alice";
    let chat_file = "strict_compile.jsonl";
    save_test_chat(
        &fixture.chat_repository,
        char_name,
        chat_file,
        vec![ChatMessage::user("Traveler", "Hello world")],
    )
    .await;

    let make_compile_req = |file: &str| {
        let mut req = default_compile_request(
            AgentChatRef::Character {
                character_id: char_name.to_string(),
                file_name: file.to_string(),
            },
            "stable-strict-compile",
        );
        req.user_name = Some("Traveler".to_string());
        req.world_info_hard_token_cap = Some(512);
        req
    };

    // 1a. Missing named active preset configured in user settings fails fast instead of falling back to Default.
    fixture
        .settings_repository
        .save_user_settings(user_settings(json!({
            "oai_settings": { "preset_settings_openai": "MissingActivePreset" }
        })))
        .await
        .expect("save missing active preset setting");
    let missing_preset_err = fixture
        .context_compiler
        .compile_chat_context(make_compile_req(chat_file))
        .await
        .expect_err("missing active preset must fail fast");
    assert!(
        missing_preset_err
            .to_string()
            .contains("MissingActivePreset"),
        "expected MissingActivePreset locator, got: {missing_preset_err}"
    );

    // 1b. Invalid active preset setting type fails fast instead of falling back to Default.
    fixture
        .settings_repository
        .save_user_settings(user_settings(json!({
            "oai_settings": { "preset_settings_openai": 12345 }
        })))
        .await
        .expect("save invalid active preset setting type");
    let invalid_setting_err = fixture
        .context_compiler
        .compile_chat_context(make_compile_req(chat_file))
        .await
        .expect_err("non-string preset_settings_openai must fail fast");
    assert!(
        invalid_setting_err
            .to_string()
            .contains("preset_settings_openai"),
        "expected setting key locator, got: {invalid_setting_err}"
    );

    // 1c. Corrupt preset document fails fast instead of falling back to Default.
    fixture
        .preset_repository
        .save_preset(
            "BrokenPreset",
            &PresetType::OpenAI,
            JsonDocument::parse(br#"{"prompts": "not-an-array"}"#)
                .expect("parse invalid preset json doc"),
        )
        .await
        .expect("save corrupt preset doc");
    fixture
        .settings_repository
        .save_user_settings(user_settings(json!({
            "oai_settings": { "preset_settings_openai": "BrokenPreset" }
        })))
        .await
        .expect("select BrokenPreset");
    let corrupt_preset_err = fixture
        .context_compiler
        .compile_chat_context(make_compile_req(chat_file))
        .await
        .expect_err("corrupt active preset document must fail fast");
    assert!(
        corrupt_preset_err.to_string().contains("BrokenPreset"),
        "expected BrokenPreset locator, got: {corrupt_preset_err}"
    );

    // 1d. Explicit "Default" active preset with no stored file legitimately uses built-in Default.
    fixture
        .settings_repository
        .save_user_settings(user_settings(json!({
            "oai_settings": { "preset_settings_openai": "Default" }
        })))
        .await
        .expect("select Default preset");
    fixture
        .context_compiler
        .compile_chat_context(make_compile_req(chat_file))
        .await
        .expect("Default preset allowed");

    // 2a. Tool result missing tool_call_id fails fast with exact chat locator and index.
    let bad_tool_res_file = "bad_tool_res.jsonl";
    let mut bad_tool_msg = ChatMessage::character(char_name, "tool output");
    bad_tool_msg
        .additional
        .insert("role".to_string(), json!("tool"));
    bad_tool_msg.is_system = true;
    save_test_chat(
        &fixture.chat_repository,
        char_name,
        bad_tool_res_file,
        vec![ChatMessage::user("Traveler", "run tool"), bad_tool_msg],
    )
    .await;
    let missing_call_id_err = fixture
        .context_compiler
        .compile_chat_context(make_compile_req(bad_tool_res_file))
        .await
        .expect_err("tool result missing tool_call_id must fail fast");
    let missing_call_id_str = missing_call_id_err.to_string();
    assert!(
        missing_call_id_str.contains("tool_call_id")
            && missing_call_id_str.contains("index 1")
            && missing_call_id_str.contains("character:Alice/bad_tool_res.jsonl"),
        "expected locator and index in missing tool_call_id error, got: {missing_call_id_str}"
    );

    // 2b. Assistant tool_calls[0] missing id fails fast with exact locator, index, and slot.
    let bad_tool_call_file = "bad_tool_call.jsonl";
    let mut bad_asst_msg = ChatMessage::character(char_name, "");
    bad_asst_msg.additional.insert(
        "tool_calls".to_string(),
        json!([{ "type": "function", "function": { "name": "lookup", "arguments": "{}" } }]),
    );
    save_test_chat(
        &fixture.chat_repository,
        char_name,
        bad_tool_call_file,
        vec![bad_asst_msg],
    )
    .await;
    let missing_id_err = fixture
        .context_compiler
        .compile_chat_context(make_compile_req(bad_tool_call_file))
        .await
        .expect_err("assistant tool_call missing id must fail fast");
    let missing_id_str = missing_id_err.to_string();
    assert!(
        missing_id_str.contains("tool_calls[0]")
            && missing_id_str.contains("index 0")
            && missing_id_str.contains("character:Alice/bad_tool_call.jsonl"),
        "expected locator, index, and tool_calls[0] in error, got: {missing_id_str}"
    );
}

#[tokio::test]
async fn tool_result_wire_fidelity_and_downstream_provenance_validation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let char_name = "Alice";
    let chat_file = "tool_wire_fidelity.jsonl";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;

    // 1. Lossless ToolResult OpenAI + Claude wire mapping & malformed metadata rejection
    let mut asst_calls = ChatMessage::character(char_name, "Checking lore and stats.");
    asst_calls.additional.insert(
        "tool_calls".to_string(),
        json!([
            {
                "id": "call_err",
                "type": "function",
                "function": { "name": "worldinfo.search", "arguments": "{\"query\":\"citadel\"}" }
            },
            {
                "id": "call_ok",
                "type": "function",
                "function": { "name": "lookup", "arguments": "{\"key\":\"stats\"}" }
            }
        ]),
    );
    let mut err_tool_msg = ChatMessage::character(char_name, "Book is locked");
    err_tool_msg
        .additional
        .insert("role".to_string(), json!("tool"));
    err_tool_msg.is_system = true;
    err_tool_msg
        .additional
        .insert("tool_call_id".to_string(), json!("call_err"));
    err_tool_msg
        .additional
        .insert("name".to_string(), json!("worldinfo.search"));
    err_tool_msg
        .additional
        .insert("is_error".to_string(), json!(true));
    err_tool_msg
        .additional
        .insert("error_code".to_string(), json!("worldinfo.book_locked"));
    err_tool_msg.additional.insert(
        "structured".to_string(),
        json!({ "book": "Lore", "retryable": false }),
    );
    err_tool_msg.additional.insert(
        "resource_refs".to_string(),
        json!(["worldinfo:Lore#7", "doc:alpha", "worldinfo:Lore#7"]),
    );

    let mut ok_structured_msg = ChatMessage::character(char_name, "");
    ok_structured_msg
        .additional
        .insert("role".to_string(), json!("tool"));
    ok_structured_msg.is_system = true;
    ok_structured_msg
        .additional
        .insert("tool_call_id".to_string(), json!("call_ok"));
    ok_structured_msg
        .additional
        .insert("name".to_string(), json!("lookup"));
    ok_structured_msg.additional.insert(
        "structured".to_string(),
        json!({ "hp": 88, "zone": "citadel" }),
    );
    ok_structured_msg
        .additional
        .insert("resource_refs".to_string(), json!(["state:sheet"]));

    save_test_chat(
        &fixture.chat_repository,
        char_name,
        chat_file,
        vec![
            ChatMessage::user("Traveler", "Check citadel lore"),
            asst_calls,
            err_tool_msg,
            ok_structured_msg,
        ],
    )
    .await;

    let compile_req = |file: &str| {
        let mut req = default_compile_request(
            AgentChatRef::Character {
                character_id: char_name.to_string(),
                file_name: file.to_string(),
            },
            "stable-tool-wire",
        );
        req.user_name = Some("Traveler".to_string());
        req.world_info_hard_token_cap = Some(512);
        req
    };

    let compiled = fixture
        .context_compiler
        .compile_chat_context(compile_req(chat_file))
        .await
        .expect("compile chat with rich tool results");
    let wire_dto = compiled
        .to_chat_completion_request_dto(false)
        .expect("build wire dto");
    let wire_msgs = wire_dto.payload["messages"]
        .as_array()
        .expect("wire messages array");
    let err_wire = wire_msgs
        .iter()
        .find(|m| m.get("tool_call_id").and_then(Value::as_str) == Some("call_err"))
        .expect("error tool message present on OpenAI wire");
    assert_eq!(err_wire["role"], json!("tool"));
    assert_eq!(err_wire["name"], json!("worldinfo.search"));
    assert_eq!(err_wire["is_error"], json!(true));
    assert_eq!(err_wire["error_code"], json!("worldinfo.book_locked"));
    assert_eq!(
        err_wire["structured"],
        json!({ "book": "Lore", "retryable": false })
    );
    assert_eq!(
        err_wire["resource_refs"],
        json!(["doc:alpha", "worldinfo:Lore#7"])
    );
    let err_content = err_wire["content"].as_str().expect("error content string");
    assert!(
        err_content.contains("## Tool error (worldinfo.book_locked)")
            && err_content.contains("Book is locked"),
        "expected structured error banner in content, got: {err_content}"
    );

    let ok_wire = wire_msgs
        .iter()
        .find(|m| m.get("tool_call_id").and_then(Value::as_str) == Some("call_ok"))
        .expect("structured tool message present on OpenAI wire");
    assert_eq!(ok_wire["name"], json!("lookup"));
    assert!(ok_wire.get("is_error").is_none());
    assert_eq!(
        ok_wire["structured"],
        json!({ "hp": 88, "zone": "citadel" })
    );
    assert_eq!(ok_wire["resource_refs"], json!(["state:sheet"]));
    let ok_content = ok_wire["content"]
        .as_str()
        .expect("structured fallback content string");
    assert!(
        ok_content.contains("\"hp\":88") && ok_content.contains("\"zone\":\"citadel\""),
        "empty-text structured tool result must expose JSON text on wire: {ok_content}"
    );

    // Invalid tool result metadata type fails fast instead of silently defaulting.
    let bad_meta_file = "bad_tool_meta.jsonl";
    let mut bad_meta_msg = ChatMessage::character(char_name, "boom");
    bad_meta_msg
        .additional
        .insert("role".to_string(), json!("tool"));
    bad_meta_msg.is_system = true;
    bad_meta_msg
        .additional
        .insert("tool_call_id".to_string(), json!("call_bad_meta"));
    bad_meta_msg
        .additional
        .insert("is_error".to_string(), json!("not-a-bool"));
    save_test_chat(
        &fixture.chat_repository,
        char_name,
        bad_meta_file,
        vec![bad_meta_msg],
    )
    .await;
    let bad_meta_err = fixture
        .context_compiler
        .compile_chat_context(compile_req(bad_meta_file))
        .await
        .expect_err("non-boolean is_error must fail fast");
    assert!(
        bad_meta_err.to_string().contains("is_error")
            && bad_meta_err.to_string().contains(bad_meta_file),
        "expected is_error locator, got: {bad_meta_err}"
    );

    // Oversized structured payload fails fast identically on the OpenAI compile path.
    let huge_meta_file = "huge_tool_meta.jsonl";
    let mut huge_meta_msg = ChatMessage::character(char_name, "ok");
    huge_meta_msg
        .additional
        .insert("role".to_string(), json!("tool"));
    huge_meta_msg.is_system = true;
    huge_meta_msg
        .additional
        .insert("tool_call_id".to_string(), json!("call_huge_meta"));
    huge_meta_msg.additional.insert(
        "structured".to_string(),
        json!({ "blob": "x".repeat(tt_contracts::llm_ir::MAX_TOOL_RESULT_STRUCTURED_BYTES + 32) }),
    );
    save_test_chat(
        &fixture.chat_repository,
        char_name,
        huge_meta_file,
        vec![huge_meta_msg],
    )
    .await;
    let huge_meta_err = fixture
        .context_compiler
        .compile_chat_context(compile_req(huge_meta_file))
        .await
        .expect_err("oversized structured payload must fail fast on OpenAI path");
    assert!(
        huge_meta_err.to_string().contains("structured")
            && huge_meta_err.to_string().contains("exceeds"),
        "expected structured size limit error, got: {huge_meta_err}"
    );

    // Direct `CompiledContext::to_openai_messages()` shares the exact same checked validation path.
    let mut mutated_compiled = compiled;
    for msg in &mut mutated_compiled.messages {
        for part in &mut msg.parts {
            if let AgentModelContentPart::ToolResult { result } = part
                && result.call_id == "call_err"
            {
                result.error_code =
                    Some("e".repeat(tt_contracts::llm_ir::MAX_TOOL_RESULT_ERROR_CODE_BYTES + 1));
                result.resource_refs = vec![
                    "z:ref".to_string(),
                    "a:ref".to_string(),
                    "z:ref".to_string(),
                ];
            }
        }
    }
    let direct_oversized_err = mutated_compiled
        .to_openai_messages()
        .expect_err("to_openai_messages() must reject oversized error_code without bypass");
    assert!(
        direct_oversized_err.to_string().contains("error_code")
            && direct_oversized_err.to_string().contains("exceeds"),
        "expected error_code size limit error from to_openai_messages(), got: {direct_oversized_err}"
    );
    for msg in &mut mutated_compiled.messages {
        for part in &mut msg.parts {
            if let AgentModelContentPart::ToolResult { result } = part
                && result.call_id == "call_err"
            {
                result.error_code = Some("worldinfo.book_locked".to_string());
            }
        }
    }
    let direct_wire = mutated_compiled
        .to_openai_messages()
        .expect("to_openai_messages() succeeds after fixing error_code");
    let direct_err_msg = direct_wire
        .iter()
        .find(|m| m.get("tool_call_id").and_then(Value::as_str) == Some("call_err"))
        .expect("call_err in direct to_openai_messages");
    assert_eq!(
        direct_err_msg["resource_refs"],
        json!(["a:ref", "z:ref"]),
        "to_openai_messages() must normalize duplicate/unordered resource_refs"
    );

    // 2. Downstream provenance fail-fast + Claude is_error forwarding
    let secret_repo = Arc::new(SqliteSecretRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    let mut secrets = Secrets::new();
    secrets.write_secret(
        "api_key_openai".to_string(),
        "sk-prov-test".to_string(),
        "openai-test".to_string(),
    );
    secrets.write_secret(
        "api_key_claude".to_string(),
        "sk-ant-test".to_string(),
        "claude-test".to_string(),
    );
    secret_repo.save(&secrets).await.expect("save test secrets");

    let recording_repo = Arc::new(RecordingChatCompletionRepo::new());
    let generation_runtime = Arc::new(GenerationRuntime::new(None, false));
    let ios_policy = tt_domain::ios_policy::resolve_ios_policy_activation_report(
        tt_domain::ios_policy::IosPolicyScope::Ignored,
        None,
        None,
    )
    .expect("ios policy");
    let chat_completion_service = ChatCompletionService::new(
        recording_repo,
        Arc::new(ProviderWirePayloadBuilder),
        secret_repo,
        fixture.settings_repository.clone(),
        Arc::new(SqlitePromptCacheRepository::new(Arc::clone(
            &fixture.sqlite_library,
        ))),
        generation_runtime,
        ios_policy,
    );

    // 2a. Valid compiled DTO previews cleanly for Claude strictly within Anthropic's schema.
    let mut claude_dto = wire_dto.clone();
    claude_dto
        .payload
        .insert("chat_completion_source".to_string(), json!("claude"));
    claude_dto
        .payload
        .insert("model".to_string(), json!("claude-3-5-sonnet-20241022"));
    let claude_preview = chat_completion_service
        .preview_request(claude_dto)
        .await
        .expect("claude preview with valid provenance succeeds");
    let claude_msgs = claude_preview.payload["messages"]
        .as_array()
        .expect("claude messages array");
    let claude_tool_blocks: Vec<&serde_json::Map<String, Value>> = claude_msgs
        .iter()
        .filter_map(|msg| msg.get("content").and_then(Value::as_array))
        .flatten()
        .filter_map(Value::as_object)
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
        .collect();
    assert_eq!(
        claude_tool_blocks.len(),
        2,
        "expected both call_err and call_ok Claude tool_result blocks: {:?}",
        claude_msgs
    );
    for block in &claude_tool_blocks {
        for key in block.keys() {
            assert!(
                matches!(
                    key.as_str(),
                    "type" | "tool_use_id" | "content" | "is_error"
                ),
                "illegal non-Anthropic key `{key}` on Claude tool_result block: {block:?}"
            );
        }
    }
    let claude_err_block = claude_tool_blocks
        .iter()
        .find(|b| b.get("tool_use_id").and_then(Value::as_str) == Some("call_err"))
        .expect("Claude call_err tool_result block");
    assert_eq!(claude_err_block.get("is_error"), Some(&json!(true)));
    let claude_err_text = claude_err_block
        .get("content")
        .and_then(Value::as_str)
        .expect("Claude call_err text");
    assert!(
        claude_err_text.contains("## Tool error (worldinfo.book_locked)")
            && claude_err_text.matches("worldinfo.book_locked").count() == 1
            && claude_err_text.contains("Book is locked")
            && claude_err_text
                .contains("Structured result: {\"book\":\"Lore\",\"retryable\":false}")
            && claude_err_text.contains("Resource refs: doc:alpha, worldinfo:Lore#7"),
        "Claude call_err tool_result must preserve full metadata without duplicating banner: {claude_err_text}"
    );
    let claude_ok_block = claude_tool_blocks
        .iter()
        .find(|b| b.get("tool_use_id").and_then(Value::as_str) == Some("call_ok"))
        .expect("Claude call_ok tool_result block");
    assert!(claude_ok_block.get("is_error").is_none());
    let claude_ok_text = claude_ok_block
        .get("content")
        .and_then(Value::as_str)
        .expect("Claude call_ok text");
    assert!(
        claude_ok_text
            .matches("{\"hp\":88,\"zone\":\"citadel\"}")
            .count()
            == 1
            && claude_ok_text.contains("Resource refs: state:sheet"),
        "Claude call_ok tool_result must preserve structured JSON (deduplicated) & resource_refs: {claude_ok_text}"
    );

    // 2b. Malformed `_tauritavern_provenance` fails fast instead of silently becoming None.
    let mut malformed_prov_dto = wire_dto.clone();
    malformed_prov_dto
        .payload
        .insert("model".to_string(), json!("gpt-4o"));
    malformed_prov_dto.payload.insert(
        "_tauritavern_provenance".to_string(),
        json!({ "broken": 123 }),
    );
    let malformed_err = chat_completion_service
        .preview_request(malformed_prov_dto)
        .await
        .expect_err("malformed _tauritavern_provenance must fail fast");
    assert!(
        matches!(&malformed_err, ApplicationError::ValidationError(msg) if msg.contains("chat_completion.invalid_provenance")),
        "expected chat_completion.invalid_provenance ValidationError, got: {malformed_err:?}"
    );

    // 2c. Explicit missing or null `_tauritavern_provenance` remains valid.
    let mut null_prov_dto = wire_dto;
    null_prov_dto
        .payload
        .insert("model".to_string(), json!("gpt-4o"));
    null_prov_dto
        .payload
        .insert("_tauritavern_provenance".to_string(), Value::Null);
    chat_completion_service
        .preview_request(null_prov_dto)
        .await
        .expect("explicit null provenance remains allowed");
}

#[tokio::test]
async fn context_compiler_ejs_opt_out_extension_prompt_positions_and_chat_global_var_convergence() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    let char_name = "Alice";
    let chat_file = "ordinary_compile_convergence.jsonl";
    let integrity = "integrity-ordinary-convergence";
    save_test_character(
        &fixture.character_repository,
        char_name,
        "ConvBook",
        json!({}),
    )
    .await;

    let mut chat = Chat::new("Traveler", char_name);
    chat.file_name = Some(chat_file.to_string());
    chat.chat_metadata.integrity = Some(integrity.to_string());
    chat.chat_metadata
        .variables
        .insert("legacy_seed".to_string(), json!("from_meta"));
    let user_msg = json!({
        "name": "Traveler",
        "is_user": true,
        "mes": "Hello <% setvar('should_not_run', 1) %><%= 2 + 2 %>"
    });
    let ai_msg = json!({
        "name": char_name,
        "is_user": false,
        "mes": "Greetings"
    });
    chat.messages
        .push(serde_json::from_value::<ChatMessage>(user_msg).expect("user msg"));
    chat.messages
        .push(serde_json::from_value::<ChatMessage>(ai_msg).expect("ai msg"));
    fixture
        .chat_repository
        .save(&chat)
        .await
        .expect("save initial chat");

    let chat_ref = AgentChatRef::Character {
        character_id: char_name.to_string(),
        file_name: chat_file.to_string(),
    };
    let workspace_id = tt_application::services::agent_identity::workspace_id_for_stable_chat_id(
        &chat_ref, integrity,
    )
    .expect("workspace_id");

    // 1. evaluate_ejs = false must preserve `<% ... %>` verbatim & insert extension_prompts at ST positions 2/0/1.
    let mut req = default_compile_request(chat_ref.clone(), integrity);
    req.user_name = Some("Traveler".to_string());
    req.evaluate_ejs = false;
    req.extension_prompts = vec![
        ExtensionPromptDto {
            identifier: "ext_before".to_string(),
            value: "EXT_POS_BEFORE".to_string(),
            position: 2,
            depth: 0,
            role: 0,
            scan: false,
        },
        ExtensionPromptDto {
            identifier: "ext_after_prefix".to_string(),
            value: "EXT_POS_AFTER_PREFIX".to_string(),
            position: 0,
            depth: 0,
            role: 0,
            scan: false,
        },
        ExtensionPromptDto {
            identifier: "ext_depth_1".to_string(),
            value: "EXT_POS_DEPTH_1".to_string(),
            position: 1,
            depth: 1,
            role: 0,
            scan: false,
        },
    ];

    let compiled = fixture
        .context_compiler
        .compile_chat_context(req)
        .await
        .expect("compile with evaluate_ejs=false and extension_prompts");

    let texts: Vec<String> = compiled
        .messages
        .iter()
        .map(|m| {
            m.parts
                .iter()
                .filter_map(|p| match p {
                    AgentModelContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect();
    assert_eq!(texts.first().map(String::as_str), Some("EXT_POS_BEFORE"));
    assert!(
        texts
            .iter()
            .any(|t| t.contains("<% setvar('should_not_run', 1) %><%= 2 + 2 %>")),
        "evaluate_ejs=false must pass raw EJS tags through untouched: {texts:?}"
    );
    assert!(
        !compiled.next_variables.contains_key("should_not_run"),
        "evaluate_ejs=false must not mutate variables"
    );
    let idx_after = texts
        .iter()
        .position(|t| t == "EXT_POS_AFTER_PREFIX")
        .expect("position=0 prompt present");
    let idx_depth = texts
        .iter()
        .position(|t| t == "EXT_POS_DEPTH_1")
        .expect("position=1 depth=1 prompt present");
    assert!(
        idx_after < compiled.static_prefix_end_index,
        "position=0 prompt must stay within static_prefix_end_index"
    );
    assert!(
        idx_depth >= compiled.static_prefix_end_index && idx_depth < compiled.history_end_index,
        "position=1 in-chat prompt must land inside history window"
    );
    assert!(compiled.history_end_index <= compiled.messages.len());

    // 2. Global variable convergence: writing via ChatStateService persists into decoupled
    // `native_settings['global_variables_v1']` while keeping `settings_sections.core` hash
    // invariant and still surfacing through merged `load_user_settings()`.
    let initial_settings = fixture
        .settings_repository
        .load_user_settings()
        .await
        .expect("load initial settings revision");
    let committed_outcome = fixture
        .chat_state_service
        .commit_compiled_context_state(
            compiled.state_binding.clone(),
            &compiled.effective_state,
            Map::from_iter([
                ("legacy_seed".to_string(), json!("from_meta")),
                ("local_score".to_string(), json!(5)),
            ]),
            compiled.effective_state.scene_working_set.clone(),
            Some(
                tt_domain::models::settings::revision::GlobalVariablesUpdate::Patch(vec![
                    tt_domain::models::settings::revision::GlobalVariableOp::Set {
                        key: "shared_day".to_string(),
                        value: json!(17),
                    },
                ]),
            ),
        )
        .await
        .expect("commit compiled state and global var");
    let committed = committed_outcome.state.expect("state committed");
    let rev_transition = committed_outcome
        .settings_revision_transition
        .expect("global var write must emit settings revision transition");
    assert_eq!(rev_transition.previous, initial_settings.revision);
    assert_eq!(
        rev_transition.current, initial_settings.revision,
        "decoupled global variable write must keep settings_sections revision invariant"
    );

    let global_vars = fixture
        .chat_state_service
        .get_global_variables()
        .await
        .expect("read global variables");
    assert_eq!(global_vars.get("shared_day"), Some(&json!(17)));

    let stored_settings = fixture
        .settings_repository
        .load_user_settings()
        .await
        .expect("load merged settings");
    assert_eq!(stored_settings.revision, rev_transition.current);
    assert_eq!(
        stored_settings.section_hashes.get("core"),
        initial_settings.section_hashes.get("core")
    );
    let shared_day: Option<Value> = stored_settings
        .settings
        .get(&["extension_settings", "variables", "global", "shared_day"])
        .expect("read shared_day from merged settings");
    assert_eq!(shared_day, Some(json!(17)));
    assert_eq!(
        read_decoupled_global_variables(&fixture.sqlite_library)
            .await
            .get("shared_day"),
        Some(&json!(17))
    );
    assert_core_section_excludes_global_variables(&fixture.sqlite_library).await;

    // 3. Chat/Local convergence: editing `chat_metadata.variables` via ChatCommitService::finish
    // (external ST plugin mutation with stale projectedStateId watermark) reconciles a new state version.
    let mut updated_chat = fixture
        .chat_repository
        .get_chat(char_name, chat_file)
        .await
        .expect("reload projected chat");
    assert_eq!(
        updated_chat.chat_metadata.variables.get("local_score"),
        Some(&json!(5))
    );
    updated_chat
        .chat_metadata
        .variables
        .insert("plugin_edited".to_string(), json!("yes"));

    let mut payload = String::new();
    let header_value = serde_json::json!({
        "user_name": updated_chat.user_name,
        "character_name": updated_chat.character_name,
        "create_date": updated_chat.create_date,
        "chat_metadata": updated_chat.chat_metadata,
    });
    payload.push_str(&serde_json::to_string(&header_value).expect("header"));
    payload.push('\n');
    for msg in &updated_chat.messages {
        payload.push_str(&serde_json::to_string(msg).expect("msg"));
        payload.push('\n');
    }
    let bytes = payload.into_bytes();
    let begin = fixture
        .chat_repository
        .begin(
            ChatCommitTarget::Character {
                character_id: char_name.to_string(),
                file_name: chat_file.to_string(),
            },
            ChatCommitOperation::Payload {
                force: false,
                cold_source: None,
            },
        )
        .await
        .expect("begin commit");
    fixture
        .chat_repository
        .append(&begin.session_id, 0, &bytes)
        .await
        .expect("append commit");
    fixture
        .chat_repository
        .finish(&begin.session_id, bytes.len() as u64)
        .await
        .expect("finish commit");

    let reloaded = fixture
        .chat_repository
        .get_chat(char_name, chat_file)
        .await
        .expect("reload chat after commit");
    let raw_msgs: Vec<Value> = reloaded
        .messages
        .iter()
        .map(|m| serde_json::to_value(m).expect("msg"))
        .collect();
    let header_meta = serde_json::to_value(&reloaded.chat_metadata).expect("meta");
    let reconciled = fixture
        .chat_state_service
        .resolve_effective_state(&workspace_id, &raw_msgs, None, Some(&header_meta))
        .await
        .expect("resolve reconciled state");
    assert_ne!(reconciled.state_id, committed.state_id);
    assert_eq!(
        reconciled.variables.get("plugin_edited"),
        Some(&json!("yes"))
    );
    assert_eq!(reconciled.variables.get("local_score"), Some(&json!(5)));
}

#[tokio::test]
async fn async_ejs_three_mode_worldinfo_injects_generate_shortcuts_and_group_speaker() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    let speaker_name = "Elysia";
    let book_name = "Phase1InjectBook";
    fixture
        .world_info_repository
        .upsert_entry(book_name, {
            let mut e = WorldEntry::new_default(book_name, 1, 0);
            e.disabled = true;
            e.display_order = 10;
            e.comment = "[GENERATE:BEFORE] Prelude".to_string();
            e.content = "PRELUDE_<%= await Promise.resolve('ASYNC') %>".to_string();
            e
        })
        .await
        .expect("upsert generate before");
    fixture
        .world_info_repository
        .upsert_entry(book_name, {
            let mut e = WorldEntry::new_default(book_name, 2, 0);
            e.disabled = true;
            e.display_order = 20;
            e.comment = "SubRule".to_string();
            e.content = "NestedRule(<%= getpreset('name') %>)".to_string();
            e
        })
        .await
        .expect("upsert subrule");
    fixture
        .world_info_repository
        .upsert_entry(book_name, {
            let mut e = WorldEntry::new_default(book_name, 3, 0);
            e.disabled = true;
            e.display_order = 30;
            e.comment = "@INJECT(target=user, index=-1, at=before, role=system)".to_string();
            e.content = "<% define('fmt', function(tag) { return tag + ':' + this.getwi('SubRule'); }); %><%= fmt('TARGET_BEFORE_USER') %>".to_string();
            e
        })
        .await
        .expect("upsert target inject");
    fixture
        .world_info_repository
        .upsert_entry(book_name, {
            let mut e = WorldEntry::new_default(book_name, 4, 0);
            e.disabled = true;
            e.display_order = 40;
            e.comment = r#"@INJECT regex="/crimson.*gate/i" at=after role=system"#.to_string();
            e.content = "REGEX_AFTER_GATE".to_string();
            e
        })
        .await
        .expect("upsert regex inject");
    fixture
        .world_info_repository
        .upsert_entry(book_name, {
            let mut e = WorldEntry::new_default(book_name, 5, 0);
            e.disabled = true;
            e.display_order = 50;
            e.comment = "[GENERATE:AFTER] Postscript".to_string();
            e.content = "POSTSCRIPT_TAIL".to_string();
            e
        })
        .await
        .expect("upsert generate after");

    save_test_character(
        &fixture.character_repository,
        speaker_name,
        book_name,
        json!({}),
    )
    .await;
    let group_id = "group-phase1-inject";
    let group_jsonl = [
        json!({ "chat_metadata": { "integrity": group_id } }),
        json!({ "name": "Traveler", "is_user": true, "mes": "We approach the Crimson Gate." }),
        json!({ "name": speaker_name, "is_user": false, "mes": "Stay sharp." }),
        json!({ "name": "Traveler", "is_user": true, "mes": "Open it now!" }),
    ]
    .iter()
    .map(|v| serde_json::to_string(v).expect("jsonl line"))
    .collect::<Vec<_>>()
    .join("\n")
        + "\n";
    commit_group_chat_jsonl(&fixture.chat_repository, group_id, &group_jsonl, false).await;

    let mut req = default_compile_request(
        AgentChatRef::Group {
            chat_id: group_id.to_string(),
        },
        group_id,
    );
    req.inline_preset = Some(json!({
        "name": "Phase1Preset",
        "prompts": [{ "identifier": "main", "role": "system", "content": "Group={{group}} Speaker={{char}}" }],
        "prompt_order": [{
            "character_id": 100001,
            "order": [
                { "identifier": "main", "enabled": true },
                { "identifier": "chatHistory", "enabled": true }
            ]
        }]
    }));
    req.user_name = Some("Traveler".to_string());
    req.world_info_hard_token_cap = Some(1024);
    req.include_world_info = true;
    req.active_character_name = Some(speaker_name.to_string());
    req.group_member_names = vec![speaker_name.to_string(), "Vesper".to_string()];

    let compiled = fixture
        .context_compiler
        .compile_chat_context(req)
        .await
        .expect("compile group context with 3-mode @INJECT");

    let texts: Vec<String> = compiled
        .messages
        .iter()
        .map(|m| {
            m.parts
                .iter()
                .filter_map(|p| match p {
                    AgentModelContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("")
        })
        .collect();

    assert_eq!(texts.first().map(String::as_str), Some("PRELUDE_ASYNC"));
    assert_eq!(texts.last().map(String::as_str), Some("POSTSCRIPT_TAIL"));
    assert!(
        texts
            .iter()
            .any(|t| t.contains("Group=Elysia, Vesper Speaker=Elysia")),
        "group speaker and member names must resolve: {texts:?}"
    );
    let gate_idx = texts
        .iter()
        .position(|t| t.contains("Crimson Gate"))
        .expect("gate msg");
    assert_eq!(texts[gate_idx + 1], "REGEX_AFTER_GATE");
    let last_user_idx = texts
        .iter()
        .position(|t| t.contains("Open it now!"))
        .expect("last user msg");
    assert_eq!(
        texts[last_user_idx - 1],
        "TARGET_BEFORE_USER:NestedRule(Phase1Preset)"
    );
}

#[tokio::test]
async fn context_compiler_inject_ordering_unmatched_skips_ejs_getqr_and_quiet_image() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));

    let char_name = "InjectOrderHero";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;

    // P1-03 + P1-04 + P1-07 + P1-02: `@INJECT` same-pos ascending order, unmatched skips EJS,
    // real `getqr()`, and `quiet_image` multimodal output.
    let qr_repo = tt_adapter_storage_core::SqliteQuickReplyRepository::new(Arc::clone(
        &fixture.sqlite_library,
    ));
    let qr_doc = JsonDocument::parse(
        br#"{"name":"CombatQR","qrList":[{"label":"Strike","message":"Slash!"}]}"#,
    )
    .unwrap();
    qr_repo
        .save_quick_reply_set(&QuickReplySet {
            name: "CombatQR".into(),
            data: qr_doc,
        })
        .await
        .unwrap();

    th.create_worldbook(
        "InjectOrderBook",
        vec![
            TavernLorebookEntryInputDto {
                uid: Some(1),
                disabled: Some(true),
                display_order: Some(10),
                comment: Some("@INJECT pos=0".into()),
                content: Some("ORDER_TEN qr=<%- getqr('CombatQR', 'Strike')?.message %>".into()),
                ..Default::default()
            },
            TavernLorebookEntryInputDto {
                uid: Some(2),
                disabled: Some(true),
                display_order: Some(20),
                comment: Some("@INJECT pos=0".into()),
                content: Some("ORDER_TWENTY".into()),
                ..Default::default()
            },
            TavernLorebookEntryInputDto {
                uid: Some(3),
                disabled: Some(true),
                display_order: Some(30),
                comment: Some("@INJECT regex=/WILL_NEVER_MATCH/ at=after".into()),
                content: Some("<% setvar('leaked_unmatched', 'BAD'); %>NEVER".into()),
                ..Default::default()
            },
        ],
    )
    .await
    .unwrap();

    let chat_file = "phase1_invariants.jsonl";
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        char_name,
        chat_file,
        "stable-p1-inv",
        vec![ChatMessage::user("User", "Hello")],
    )
    .await;

    let mut req = default_compile_request(
        AgentChatRef::Character {
            character_id: char_name.to_string(),
            file_name: chat_file.to_string(),
        },
        "stable-p1-inv",
    );
    req.generation_type = "quiet".to_string();
    req.inline_preset = Some(json!({
        "prompts": [{ "identifier": "main", "content": "Base" }],
        "openai_max_context": 8192,
        "openai_max_tokens": 512,
    }));
    req.extra_world_books = vec![(WorldBookScope::Global, "InjectOrderBook".to_string())];
    req.world_info_budget_pct = Some(0.25);
    req.world_info_hard_token_cap = Some(2048);
    req.include_world_info = true;
    req.quiet_prompt = Some("Describe image".to_string());
    req.quiet_image = Some("data:image/png;base64,AAAA".to_string());
    req.character_id = Some(char_name.to_string());

    let compiled = fixture
        .context_compiler
        .compile_chat_context(req)
        .await
        .expect("compile phase1 invariants");

    let wire = compiled.to_openai_messages().unwrap();
    // P1-03: order 10 MUST precede order 20 at pos=0, and P1-07 `getqr` resolved "Slash!"
    assert_eq!(wire[0]["content"], json!("ORDER_TEN qr=Slash!"));
    assert_eq!(wire[1]["content"], json!("ORDER_TWENTY"));
    // P1-04: unmatched `@INJECT` produced ZERO variable side effects
    assert!(compiled.next_variables.get("leaked_unmatched").is_none());
    // P1-02: `quiet_image` produced multimodal `image_url` content array
    let last_wire = wire.last().unwrap();
    assert!(last_wire["content"].is_array());
    assert_eq!(
        last_wire["content"][1]["image_url"]["url"],
        json!("data:image/png;base64,AAAA")
    );
}

#[tokio::test]
async fn context_compiler_continue_nudge_prompt_and_global_worldbook_activation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));

    // P1-R2-01 & P1-R2-02: continue_nudge_prompt reads explicit PresetDocument field + expands
    // `{{lastChatMessage}}`, and auto-includes global worldbook from nested settings.
    th.create_worldbook(
        "ContinueGlobalLore",
        vec![TavernLorebookEntryInputDto {
            uid: Some(1),
            comment: Some("Original".into()),
            content: Some("SafeLore".into()),
            keys: Some(vec!["dragon".into()]),
            constant: Some(true),
            ..Default::default()
        }],
    )
    .await
    .expect("create ContinueGlobalLore");
    th.rebind_global_worldbooks(vec!["ContinueGlobalLore".to_string()])
        .await
        .expect("rebind global worldbooks");

    let char_name = "ContinueHero";
    let chat_file = "continue_nudge.jsonl";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        char_name,
        chat_file,
        "stable-continue-inv",
        vec![
            ChatMessage::user("User", "First turn"),
            ChatMessage::character(char_name, "Last assistant line"),
        ],
    )
    .await;

    let mut req = default_compile_request(
        AgentChatRef::Character {
            character_id: char_name.to_string(),
            file_name: chat_file.to_string(),
        },
        "stable-continue-inv",
    );
    req.generation_type = "continue".to_string();
    req.inline_preset = Some(json!({
        "prompts": [
            { "identifier": "main", "content": "Base" },
            { "identifier": "worldInfoBefore", "marker": true },
            { "identifier": "chatHistory", "marker": true }
        ],
        "continue_nudge_prompt": "[Continue from: {{lastChatMessage}}]",
        "openai_max_context": 8192,
        "openai_max_tokens": 512,
    }));
    req.world_info_budget_pct = Some(0.25);
    req.world_info_hard_token_cap = Some(2048);
    req.include_world_info = true;
    req.continue_mode = true;
    req.character_id = Some(char_name.to_string());

    let compiled_continue = fixture
        .context_compiler
        .compile_chat_context(req)
        .await
        .expect("compile continue mode");
    let wire_continue = compiled_continue.to_openai_messages().unwrap();
    let combined_continue = wire_continue
        .iter()
        .filter_map(|m| m["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        combined_continue.contains("[Continue from: Last assistant line]"),
        "expected continue_nudge_prompt with expanded {{{{lastChatMessage}}}}, got: {combined_continue}"
    );
    assert!(
        combined_continue.contains("SafeLore"),
        "expected global worldbook compiled from nested settings, got: {combined_continue}"
    );
}

#[tokio::test]
async fn context_compiler_group_and_single_char_scope_lock_identities_and_frozen_default_preset() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    let alice = "AliceLockScope";
    let bob = "BobLockScope";
    let group_speaker = "GroupAliceR6";
    save_test_character(&fixture.character_repository, alice, "", json!({})).await;
    save_test_character(&fixture.character_repository, bob, "", json!({})).await;
    save_test_character(&fixture.character_repository, group_speaker, "", json!({})).await;

    let chat_file = "lock_identities.jsonl";
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        alice,
        chat_file,
        "integrity-lock-identities",
        vec![
            ChatMessage::user("User", "Hello"),
            ChatMessage::character(alice, "Hi"),
        ],
    )
    .await;

    // P1-R6-05: Group chat with ONLY `activeCharacterName` resolves speaker lock stem,
    // and default preset resolves to `Default`.
    let (grp_chat_key, grp_char_stem, grp_preset) = fixture
        .context_compiler
        .resolve_compile_scope_lock_identities(
            &AgentChatRef::Group {
                chat_id: "grp-r6-1".to_string(),
            },
            None,
            None,
            Some(group_speaker),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(grp_chat_key, "grp-r6-1");
    assert_eq!(grp_char_stem.as_deref(), Some(group_speaker));
    assert_eq!(grp_preset.as_deref(), Some("Default"));

    // R8-08 (P1-R7-05): Single-character chat with conflicting `activeCharacterName: Some("Bob")`
    // MUST still resolve `Alice` (from `chatRef.characterId`), NEVER switching to `Bob`.
    let (_chat_key, resolved_stem, _preset) = fixture
        .context_compiler
        .resolve_compile_scope_lock_identities(
            &AgentChatRef::Character {
                character_id: alice.to_string(),
                file_name: chat_file.to_string(),
            },
            Some("integrity-lock-identities"),
            None,
            Some(bob),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        resolved_stem.as_deref(),
        Some(alice),
        "single-character chat MUST NOT let activeCharacterName override chatRef.characterId"
    );

    // P1-R6-05: Frozen `Default` preset stays `Default` even if active preset switches to `CustomR6`.
    fixture
        .preset_repository
        .save_preset(
            "CustomR6",
            &PresetType::OpenAI,
            JsonDocument::parse(
                &serde_json::to_vec(&json!({
                    "name": "CustomR6",
                    "prompts": [{ "identifier": "main", "content": "CUSTOM_SENTINEL_R6" }],
                    "openai_max_context": 8192,
                    "openai_max_tokens": 256
                }))
                .unwrap(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let mut s_doc = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap();
    s_doc
        .settings
        .object_entry(&["oai_settings"])
        .unwrap()
        .set("preset_settings_openai", &json!("CustomR6"));
    fixture
        .settings_repository
        .save_user_settings(s_doc.settings)
        .await
        .unwrap();

    let mut req = default_compile_request(
        AgentChatRef::Character {
            character_id: alice.to_string(),
            file_name: chat_file.to_string(),
        },
        "integrity-lock-identities",
    );
    req.preset_name = Some("Default".to_string());
    req.compilation_mode = CompilationMode::Standard;
    req.evaluate_ejs = false;
    req.character_id = Some(alice.to_string());

    let compiled_default = fixture
        .context_compiler
        .compile_chat_context(req)
        .await
        .expect(
            "frozen Default preset MUST compile with built-in Default without reading CustomR6",
        );
    assert_eq!(compiled_default.preset_name, "Default");
}

#[tokio::test]
async fn scope_lock_resolution_fails_fast_on_corrupt_chat_header_and_invalid_preset_setting() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    let alice = "AliceR7HeaderFail";
    save_test_character(&fixture.character_repository, alice, "", json!({})).await;
    let chat_file = "r7_chat.jsonl";
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        alice,
        chat_file,
        "integrity-r7-real",
        vec![
            ChatMessage::user("User", "Hello"),
            ChatMessage::character(alice, "Hi"),
        ],
    )
    .await;

    // R8-07 (P1-R7-04): Chat header read failure propagates error instead of fabricating `char:C:file`.
    let saved_header_raw: String = fixture
        .sqlite_library
        .write_async(|conn| {
            let orig: String = conn
                .query_row(
                    "SELECT header_raw FROM chats WHERE file_name = 'r7_chat'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            conn.execute(
                "UPDATE chats SET header_raw = '{corrupt' WHERE file_name = 'r7_chat'",
                [],
            )
            .unwrap();
            Ok(orig)
        })
        .await
        .unwrap();
    let header_err = resolve_authoritative_chat_scope_key(
        &AgentChatRef::Character {
            character_id: alice.to_string(),
            file_name: chat_file.to_string(),
        },
        None,
        fixture.chat_repository.as_ref(),
        fixture.chat_repository.as_ref(),
    )
    .await
    .expect_err(
        "corrupt/failing header read MUST propagate error instead of fabricating char:C:file",
    );
    assert!(
        !header_err.to_string().contains("char:AliceR7HeaderFail"),
        "error must not silently fabricate fallback key"
    );
    fixture
        .sqlite_library
        .write_async(move |conn| {
            conn.execute(
                "UPDATE chats SET header_raw = ?1 WHERE file_name = 'r7_chat'",
                [saved_header_raw],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();

    // R8-09 (P1-R7-06): Invalid `oai_settings.preset_settings_openai` type (integer 123) MUST
    // fail with ValidationError instead of silently falling back to `Default`.
    let mut bad_preset_settings = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap()
        .settings;
    bad_preset_settings
        .object_entry(&["oai_settings"])
        .unwrap()
        .set("preset_settings_openai", &json!(123));
    fixture
        .settings_repository
        .save_user_settings(bad_preset_settings)
        .await
        .unwrap();
    let bad_preset_err = fixture
        .context_compiler
        .resolve_compile_scope_lock_identities(
            &AgentChatRef::Character {
                character_id: alice.to_string(),
                file_name: chat_file.to_string(),
            },
            Some("integrity-r7-real"),
            None,
            None,
            None,
            None,
        )
        .await
        .expect_err("non-string oai_settings.preset_settings_openai MUST fail fast");
    assert!(matches!(
        bad_preset_err,
        ApplicationError::ValidationError(_)
    ));
}
