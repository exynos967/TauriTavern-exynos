use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::Notify;

use super::super::*;
use super::support::*;
use crate::infrastructure::logging::llm_api_logs::{
    LlmApiLogStore, LoggingChatCompletionRepository,
};
use tt_adapter_llm_http::ProviderWirePayloadBuilder;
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
    req.read_only_preview = false;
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

#[tokio::test]
async fn tier1_flat_tool_calls_legacy_invocations_hidden_owners_and_strip_old_tool_calls() {
    use tt_application::services::context_compiler_service::CompileChatContextInput;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let char_name = "ToolHero";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;

    let inline_messages = vec![
        // Hidden system tool owner + its tool result MUST both be excluded.
        json!({
            "name": char_name,
            "is_user": false,
            "is_system": true,
            "mes": "hidden call",
            "tool_calls": [{ "id": "hidden_call_1", "name": "secret.tool", "parameters": "{}" }]
        }),
        json!({
            "role": "tool",
            "name": "secret.tool",
            "is_system": true,
            "is_user": false,
            "tool_call_id": "hidden_call_1",
            "mes": "secret output"
        }),
        // Old legacy ST 1.18 tool turn (preceded by plain assistant + system tool_invocations floor).
        json!({
            "name": char_name,
            "is_user": false,
            "mes": "Consulting legacy archives."
        }),
        json!({
            "name": "System",
            "is_user": false,
            "is_system": true,
            "mes": "",
            "extra": {
                "tool_invocations": [{
                    "id": "legacy_call_1",
                    "name": "archive.read",
                    "parameters": { "scroll": 7 },
                    "result": "Scroll 7 says dawn breaks.",
                    "signature": "legacy_sig_7"
                }]
            }
        }),
        // Pure assistant narrative before latest user message stays even when stripping old tools.
        json!({
            "name": char_name,
            "is_user": false,
            "mes": "Pure narrative turn."
        }),
        // Latest user turn.
        json!({
            "name": "Traveler",
            "is_user": true,
            "mes": "Run the active flat tool now."
        }),
        // Active flat ST `saveFunctionToolTurn` assistant call + `role: "tool"` with `error: true`.
        json!({
            "name": char_name,
            "is_user": false,
            "mes": "Running check.",
            "tool_calls": [{
                "id": "active_flat_1",
                "name": "world.check",
                "parameters": "{\"zone\":\"spire\"}",
                "signature": "thought_sig_active",
                "extra_content": { "google": { "thought_signature": "g_sig_1" } }
            }],
            "extra": {
                "tool_reasoning_content": "Verify spire wards first.",
                "native": { "claude": { "block": "keep" } }
            }
        }),
        json!({
            "role": "tool",
            "name": "world.check",
            "is_system": true,
            "is_user": false,
            "tool_call_id": "active_flat_1",
            "mes": "Ward offline",
            "error": true
        }),
    ];

    // 1. With strip_old_tool_calls = false: legacy tool_invocations projects onto preceding assistant
    //    + tool result, hidden tool owner + result are filtered out, active flat call preserves replay metadata.
    let mut full_input = CompileChatContextInput {
        stable_chat_id: "tier1-tools-full".to_string(),
        user_name: Some("Traveler".to_string()),
        character_id: Some(char_name.to_string()),
        inline_preset: Some(json!({ "prompts": [{ "identifier": "main", "content": "Base" }] })),
        inline_messages: Some(inline_messages.clone()),
        include_world_info: false,
        evaluate_ejs: false,
        strip_old_tool_calls: false,
        ..Default::default()
    };
    let compiled_full = fixture
        .context_compiler
        .compile_chat_context(full_input.clone())
        .await
        .expect("compile full tool history");
    let wire_full = compiled_full.to_openai_messages().expect("openai wire");

    // Hidden tool owner & result MUST be absent.
    assert!(
        wire_full
            .iter()
            .all(|m| m.get("tool_call_id") != Some(&json!("hidden_call_1"))
                && m.get("content") != Some(&json!("secret output"))),
        "hidden tool owner and its result must be filtered out: {wire_full:?}"
    );
    // Legacy invocation projected onto the preceding assistant message + emitted tool result.
    let legacy_asst = wire_full
        .iter()
        .find(|m| {
            m.get("role") == Some(&json!("assistant"))
                && m["tool_calls"][0]["id"] == json!("legacy_call_1")
        })
        .expect("legacy tool_invocations projected onto assistant tool_calls");
    assert_eq!(legacy_asst["content"], json!("Consulting legacy archives."));
    assert_eq!(
        legacy_asst["tool_calls"][0]["signature"],
        json!("legacy_sig_7")
    );
    let legacy_res = wire_full
        .iter()
        .find(|m| m.get("tool_call_id") == Some(&json!("legacy_call_1")))
        .expect("legacy tool result emitted");
    assert_eq!(legacy_res["content"], json!("Scroll 7 says dawn breaks."));

    // Active flat ST tool call + provider replay metadata + `error: true` tool result.
    let active_asst = wire_full
        .iter()
        .find(|m| {
            m.get("role") == Some(&json!("assistant"))
                && m["tool_calls"][0]["id"] == json!("active_flat_1")
        })
        .expect("active flat tool call present");
    assert_eq!(
        active_asst["reasoning_content"],
        json!("Verify spire wards first.")
    );
    assert_eq!(active_asst["native"]["claude"]["block"], json!("keep"));
    assert_eq!(
        active_asst["tool_calls"][0]["signature"],
        json!("thought_sig_active")
    );
    assert_eq!(
        active_asst["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
        json!("g_sig_1")
    );
    let active_res = wire_full
        .iter()
        .find(|m| m.get("tool_call_id") == Some(&json!("active_flat_1")))
        .expect("active tool result present");
    assert_eq!(active_res["is_error"], json!(true));
    assert!(
        active_res["content"]
            .as_str()
            .unwrap()
            .contains("Ward offline")
    );

    // 2. With strip_old_tool_calls = true: legacy tool turn before latest user message is stripped,
    //    pure narrative stays, active tool turn after latest user stays.
    full_input.strip_old_tool_calls = true;
    let compiled_stripped = fixture
        .context_compiler
        .compile_chat_context(full_input)
        .await
        .expect("compile with strip_old_tool_calls");
    let wire_stripped = compiled_stripped
        .to_openai_messages()
        .expect("stripped wire");
    assert!(
        wire_stripped
            .iter()
            .all(|m| m.get("tool_call_id") != Some(&json!("legacy_call_1"))
                && m.get("content") != Some(&json!("Consulting legacy archives."))),
        "old legacy tool turn must be stripped: {wire_stripped:?}"
    );
    assert!(
        wire_stripped
            .iter()
            .any(|m| m.get("content") == Some(&json!("Pure narrative turn."))),
        "pure assistant history before latest user must remain"
    );
    assert!(
        wire_stripped
            .iter()
            .any(|m| m.get("tool_call_id") == Some(&json!("active_flat_1"))),
        "active tool turn after latest user must remain"
    );
}

#[tokio::test]
async fn tier1_history_token_budget_trims_atomically_with_tool_overhead() {
    use tt_application::services::context_compiler_service::CompileChatContextInput;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let long_chunk = "aurora nebula constellation ".repeat(45);

    let input = CompileChatContextInput {
        stable_chat_id: "tier1-budget-trim".to_string(),
        user_name: Some("Traveler".to_string()),
        inline_preset: Some(json!({
            "prompts": [{ "identifier": "main", "content": "Concise system rule." }],
            "openai_max_context": 520,
            "openai_max_tokens": 120
        })),
        tool_token_overhead: 120,
        include_world_info: false,
        evaluate_ejs: false,
        inline_messages: Some(vec![
            json!({
                "name": "Alice",
                "is_user": false,
                "mes": format!("Old call: {long_chunk}"),
                "tool_calls": [{ "id": "old_budget_call", "name": "scan", "parameters": "{\"depth\":5}" }]
            }),
            json!({
                "role": "tool",
                "name": "scan",
                "is_system": true,
                "is_user": false,
                "tool_call_id": "old_budget_call",
                "mes": format!("Old result: {long_chunk}")
            }),
            json!({
                "name": "Traveler",
                "is_user": true,
                "mes": "Short final question?"
            }),
        ]),
        ..Default::default()
    };

    let compiled = fixture
        .context_compiler
        .compile_chat_context(input)
        .await
        .expect("compile with tight context budget");

    assert!(
        compiled.provenance.total_tokens + 120 + 120 <= 520,
        "total_tokens ({}) + overhead (120) + response (120) must fit within context (520)",
        compiled.provenance.total_tokens
    );
    let wire = compiled.to_openai_messages().expect("wire");
    assert!(
        wire.iter().all(|m| m["role"] != json!("tool")),
        "atomic tool-turn trim must never leave an orphaned tool message: {wire:?}"
    );
    assert!(
        wire.iter()
            .any(|m| m["content"] == json!("Short final question?")),
        "latest core user message must be retained"
    );
    for piece in &compiled.provenance.pieces {
        if let Some(idx) = piece.message_index {
            assert!(
                idx < compiled.messages.len(),
                "remapped provenance message_index {idx} out of bounds (len={})",
                compiled.messages.len()
            );
        }
    }
}

#[tokio::test]
async fn tier1_world_info_persisted_settings_forced_refs_and_include_false() {
    use tt_application::services::context_compiler_service::CompileChatContextInput;
    use tt_contracts::context_compiler::ForcedWorldInfoEntryDto;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let book = "Tier1SettingsBook";

    // Entry 1: matches only when `world_info_include_names` prepends `"Commander:"`
    let mut e_name = WorldEntry::new_default(book, 1, 0);
    e_name.keys = vec!["Commander:".to_string()];
    e_name.content = "NAME_SCAN_MATCHED".to_string();
    // Entry 2: unmatched keyword, activated via `forced_world_info_refs`
    let mut e_forced = WorldEntry::new_default(book, 2, 0);
    e_forced.keys = vec!["never_present_keyword_xyz".to_string()];
    e_forced.content = "FORCED_VECTOR_HIT".to_string();
    // Entry 3: disabled even if listed in `forced_world_info_refs`
    let mut e_disabled = WorldEntry::new_default(book, 3, 0);
    e_disabled.disabled = true;
    e_disabled.keys = vec!["never_present_keyword_xyz".to_string()];
    e_disabled.content = "DISABLED_MUST_NOT_ACTIVATE".to_string();

    fixture
        .world_info_engine
        .upsert_entries_batch(book, vec![e_name, e_forced, e_disabled])
        .await
        .expect("seed worldbook");

    // Persist ST `world_info_settings` with `world_info_include_names: true`, `world_info_match_whole_words: false`,
    // `world_info_depth: 1`, `world_info_budget: 20`, `world_info_budget_cap: 1024`, `world_info_character_strategy: 1`.
    fixture
        .settings_repository
        .save_user_settings(user_settings(json!({
            "world_info_settings": {
                "world_info_depth": 1,
                "world_info_include_names": true,
                "world_info_match_whole_words": false,
                "world_info_recursive": false,
                "world_info_character_strategy": 1,
                "world_info_budget": 20,
                "world_info_budget_cap": 1024
            }
        })))
        .await
        .expect("save persisted world_info settings");

    let base_input = CompileChatContextInput {
        stable_chat_id: "tier1-wi-settings".to_string(),
        user_name: Some("Commander".to_string()),
        inline_preset: Some(json!({ "prompts": [{ "identifier": "main", "content": "Base" }] })),
        inline_messages: Some(vec![json!({
            "name": "Commander",
            "is_user": true,
            "mes": "Report status."
        })]),
        include_world_info: true,
        evaluate_ejs: false,
        forced_world_info_refs: vec![
            ForcedWorldInfoEntryDto {
                world: book.to_string(),
                uid: "2".to_string(),
            },
            ForcedWorldInfoEntryDto {
                world: book.to_string(),
                uid: "3".to_string(),
            },
        ],
        ..Default::default()
    };

    let compiled = fixture
        .context_compiler
        .compile_chat_context(base_input.clone())
        .await
        .expect("compile with persisted WI settings & forced refs");
    let combined = compiled
        .to_openai_messages()
        .unwrap()
        .into_iter()
        .filter_map(|m| m["content"].as_str().map(ToOwned::to_owned))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        combined.contains("NAME_SCAN_MATCHED"),
        "expected world_info_include_names=true to match speaker name: {combined}"
    );
    assert!(
        combined.contains("FORCED_VECTOR_HIT"),
        "expected forced_world_info_refs to activate enabled entry: {combined}"
    );
    assert!(
        !combined.contains("DISABLED_MUST_NOT_ACTIVATE"),
        "disabled entry must not activate even when forced: {combined}"
    );
    assert_eq!(
        compiled
            .provenance
            .world_info_trace
            .as_ref()
            .unwrap()
            .effective_token_budget,
        1024
    );

    // With include_world_info: false, ALL WorldInfo activation and injection is skipped.
    let mut skipped_input = base_input;
    skipped_input.include_world_info = false;
    let compiled_skipped = fixture
        .context_compiler
        .compile_chat_context(skipped_input)
        .await
        .expect("compile with include_world_info=false");
    assert!(compiled_skipped.world_info.l0_catalog_text.is_empty());
    assert!(
        compiled_skipped
            .world_info
            .static_constant_entries
            .is_empty()
    );
    assert!(
        compiled_skipped
            .world_info
            .ephemeral_dynamic_entries
            .is_empty()
    );
}

#[tokio::test]
async fn tier1_group_append_multi_member_cards_depth_prompts_and_group_nudge() {
    use tt_application::services::context_compiler_service::CompileChatContextInput;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    let save_member = |name: &'static str,
                       desc: &'static str,
                       pers: &'static str,
                       scen: &'static str,
                       ex: &'static str,
                       dp: &'static str,
                       depth: u64| {
        let repo = Arc::clone(&fixture.character_repository);
        async move {
            let raw = json!({
                "spec": "chara_card_v2",
                "spec_version": "2.0",
                "name": name,
                "description": desc,
                "personality": pers,
                "scenario": scen,
                "mes_example": ex,
                "first_mes": "Hi.",
                "data": {
                    "name": name,
                    "description": desc,
                    "personality": pers,
                    "scenario": scen,
                    "mes_example": ex,
                    "first_mes": "Hi.",
                    "extensions": {
                        "depth_prompt": { "prompt": dp, "depth": depth, "role": "system" }
                    }
                }
            });
            repo.create_with_avatar(name, &raw.to_string(), None, None)
                .await
                .expect("create group member character");
        }
    };

    save_member(
        "Lyra",
        "{{char}} wields starlight.",
        "Calm",
        "Astral Observatory",
        "{{char}}: Behold.",
        "LYRA_DEPTH_NOTE for {{char}}",
        1,
    )
    .await;
    save_member(
        "Orin",
        "{{char}} guards the gate.",
        "Fierce",
        "Gatehouse",
        "<START>\n{{char}}: Halt!",
        "ORIN_DEPTH_NOTE for {{char}}",
        0,
    )
    .await;

    let input = CompileChatContextInput {
        chat_ref: Some(AgentChatRef::Group {
            chat_id: "grp-append-tier1".to_string(),
        }),
        stable_chat_id: "grp-append-tier1".to_string(),
        generation_type: "normal".to_string(),
        user_name: Some("Traveler".to_string()),
        active_character_name: Some("Lyra".to_string()),
        group_member_names: vec!["Lyra".to_string(), "Orin".to_string()],
        group_generation_mode: Some(1), // APPEND
        group_join_prefix: Some("[<FIELDNAME> of {{char}}] ".to_string()),
        group_join_suffix: Some(" </end>".to_string()),
        group_member_character_ids: vec!["Lyra".to_string(), "Orin".to_string()],
        group_nudge_prompt: None, // falls back to preset.group_nudge_prompt
        inline_preset: Some(json!({
            "prompts": [{ "identifier": "main", "content": "Group={{group}}" }],
            "group_nudge_prompt": "[Reply strictly as {{char}}.]"
        })),
        inline_messages: Some(vec![
            json!({ "name": "Traveler", "is_user": true, "mes": "First line" }),
            json!({ "name": "Orin", "is_user": false, "mes": "Ready!" }),
        ]),
        include_world_info: false,
        evaluate_ejs: false,
        ..Default::default()
    };

    let compiled = fixture
        .context_compiler
        .compile_chat_context(input)
        .await
        .expect("compile group APPEND context");
    let wire = compiled.to_openai_messages().expect("wire");
    let static_sys = wire[0]["content"].as_str().expect("static prefix system");
    assert!(
        static_sys.contains("[Description of Lyra] Lyra wields starlight. </end>")
            && static_sys.contains("[Description of Orin] Orin guards the gate. </end>"),
        "expected joined group descriptions with prefix/suffix and per-member {{{{char}}}}: {static_sys}"
    );
    assert!(
        static_sys.contains("[Personality of Lyra] Calm </end>")
            && static_sys.contains("[Personality of Orin] Fierce </end>"),
        "expected joined personalities: {static_sys}"
    );
    assert!(
        static_sys.contains("[Example Messages of Lyra] <START>\nLyra: Behold. </end>")
            && static_sys.contains("[Example Messages of Orin] <START>\nOrin: Halt! </end>"),
        "expected joined example messages: {static_sys}"
    );

    let all_texts: Vec<&str> = wire.iter().filter_map(|m| m["content"].as_str()).collect();
    assert!(
        all_texts.contains(&"LYRA_DEPTH_NOTE for Lyra"),
        "expected Lyra depth_prompt injected: {all_texts:?}"
    );
    assert!(
        all_texts.contains(&"ORIN_DEPTH_NOTE for Orin"),
        "expected Orin depth_prompt injected: {all_texts:?}"
    );
    assert_eq!(
        all_texts.last().copied(),
        Some("[Reply strictly as Lyra.]"),
        "expected preset group_nudge_prompt rendered in EphemeralTail"
    );
    // Group default names_behavior prepends non-user speaker name ("Orin: Ready!").
    assert!(
        all_texts.contains(&"Orin: Ready!"),
        "expected default group names_behavior prefix: {all_texts:?}"
    );
}

#[tokio::test]
async fn tier1_empty_persisted_chat_inline_dto_bias_continue_prefill_literal_tail_and_metadata_overrides()
 {
    use crate::presentation::commands::chat_completion_compile::{
        CompileChatContextDto, into_compile_request,
    };
    use tt_application::services::context_compiler_service::CompileChatContextInput;
    use tt_contracts::context_compiler::ChatMetadataOverridesDto;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let char_name = "MetaHero";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;

    // 1. Empty persisted chat (0 messages) compiles cleanly without failing.
    let empty_file = "empty_chat.jsonl";
    save_test_chat(&fixture.chat_repository, char_name, empty_file, Vec::new()).await;
    let empty_compiled = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextInput {
            chat_ref: Some(AgentChatRef::Character {
                character_id: char_name.to_string(),
                file_name: empty_file.to_string(),
            }),
            stable_chat_id: "stable-empty-0".to_string(),
            generation_type: "quiet".to_string(),
            quiet_prompt: Some("Write an opening hook for {{char}}.".to_string()),
            inline_preset: Some(
                json!({ "prompts": [{ "identifier": "main", "content": "Opening rules." }] }),
            ),
            include_world_info: false,
            evaluate_ejs: false,
            ..Default::default()
        })
        .await
        .expect("empty persisted chat (0 messages) must compile cleanly");
    assert_eq!(
        empty_compiled.static_prefix_end_index,
        empty_compiled.history_end_index
    );
    let empty_wire = empty_compiled.to_openai_messages().unwrap();
    assert_eq!(
        empty_wire.last().unwrap()["content"],
        json!("Write an opening hook for MetaHero.")
    );

    // 2. Deserialized CompileChatContextDto WITHOUT `chatRef`, with `inlineMessages`, `inlineHeaderMeta`,
    //    `chatMetadataOverrides`, `promptBias`, and `literalTailPrompt` (no macro expansion!).
    let dto: CompileChatContextDto = serde_json::from_value(json!({
        "userName": "Hero",
        "characterId": char_name,
        "inlinePreset": {
            "prompts": [{ "identifier": "main", "content": "Sys" }]
        },
        "includeWorldInfo": false,
        "evaluateEjs": false,
        "inlineHeaderMeta": {
            "scenario": "Header Scenario Override"
        },
        "chatMetadataOverrides": {
            "systemPrompt": "Override System Prompt",
            "mesExample": "<START>\nHero: Yo\nMetaHero: Ready"
        },
        "inlineMessages": [
            { "name": "Hero", "is_user": true, "mes": "Hello there" }
        ],
        "promptBias": "Assistant bias for {{char}}",
        "promptBiasIsUser": false,
        "literalTailPrompt": "Keep literal {{char}} and <% 1+1 %> untouched!",
        "forcedWorldInfoRefs": [{ "world": "AnyBook", "uid": 42 }]
    }))
    .expect("deserialize CompileChatContextDto without chatRef and numeric forced uid");
    assert!(dto.chat_ref.is_none());
    assert_eq!(dto.forced_world_info_refs[0].uid, "42");

    let inline_compiled = fixture
        .context_compiler
        .compile_chat_context(into_compile_request(dto, false))
        .await
        .expect("compile inline chat without chatRef");
    assert!(
        inline_compiled.read_only_preview,
        "inline compilation without chatRef must enforce read_only_preview = true"
    );
    assert!(inline_compiled.state_binding.is_none());
    let inline_wire = inline_compiled.to_openai_messages().unwrap();
    let static_text = inline_wire[0]["content"].as_str().unwrap();
    assert!(static_text.contains("Override System Prompt"));
    assert!(static_text.contains("Header Scenario Override"));
    assert!(static_text.contains("MetaHero: Ready"));
    // promptBias emitted as assistant message before literalTailPrompt.
    assert_eq!(
        inline_wire[inline_wire.len() - 2]["role"],
        json!("assistant")
    );
    assert_eq!(
        inline_wire[inline_wire.len() - 2]["content"],
        json!("Assistant bias for MetaHero")
    );
    // literalTailPrompt appended verbatim at the very end without macro or EJS expansion!
    assert_eq!(inline_wire.last().unwrap()["role"], json!("user"));
    assert_eq!(
        inline_wire.last().unwrap()["content"],
        json!("Keep literal {{char}} and <% 1+1 %> untouched!")
    );

    // 3. `continue_prefill: true` with `continue_mode: true`: displaces final assistant message to
    //    the tail as prefill and MUST NOT inject `continue_nudge_prompt`.
    let continue_compiled = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextInput {
            stable_chat_id: "tier1-continue-prefill".to_string(),
            generation_type: "continue".to_string(),
            continue_mode: true,
            continue_prefill: true,
            character_id: Some(char_name.to_string()),
            inline_preset: Some(json!({
                "prompts": [
                    { "identifier": "main", "content": "Base" },
                    { "identifier": "chatHistory", "marker": true },
                    { "identifier": "jailbreak", "content": "Tail system guidance." }
                ],
                "prompt_order": [{
                    "character_id": 100001,
                    "order": [
                        { "identifier": "main", "enabled": true },
                        { "identifier": "chatHistory", "enabled": true },
                        { "identifier": "jailbreak", "enabled": true }
                    ]
                }],
                "continue_nudge_prompt": "SHOULD_NOT_APPEAR"
            })),
            inline_messages: Some(vec![
                json!({ "name": "Hero", "is_user": true, "mes": "Tell a story." }),
                json!({ "name": char_name, "is_user": false, "mes": "Once upon a" }),
            ]),
            chat_metadata_overrides: Some(ChatMetadataOverridesDto {
                scenario: Some("Explicit Scenario".to_string()),
                ..Default::default()
            }),
            include_world_info: false,
            evaluate_ejs: false,
            ..Default::default()
        })
        .await
        .expect("compile continue_prefill");
    let cont_wire = continue_compiled.to_openai_messages().unwrap();
    assert!(
        cont_wire.iter().all(|m| !m["content"]
            .as_str()
            .unwrap_or("")
            .contains("SHOULD_NOT_APPEAR")),
        "continue_prefill=true must not inject continue_nudge_prompt: {cont_wire:?}"
    );
    assert_eq!(cont_wire.last().unwrap()["role"], json!("assistant"));
    assert_eq!(cont_wire.last().unwrap()["content"], json!("Once upon a"));
}

#[tokio::test]
async fn contract_world_info_scan_depth_source_case_regex_whole_words_recursion_and_group_override()
{
    use crate::presentation::commands::world_info_commands::{
        WorldInfoEngineRequest, execute_world_info_engine_request_with_settings,
    };
    use tt_domain::models::world_info::{MATCH_SOURCE_SCENARIO, SelectiveLogic};

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    // Part A: depth / scenario source / caseSensitive / regex `/BLUE/` / matchWholeWords / recursion chain
    let make_scan_entry = |uid: i64, key: &str| {
        let mut e = WorldEntry::new_default("ScanBook", uid, 0);
        e.keys = vec![key.to_string()];
        e.content = uid.to_string();
        e.scan_depth = Some(1);
        e.match_whole_words = Some(true);
        e.case_sensitive = Some(false);
        e.ignore_budget = true;
        e.selective = true;
        e.selective_logic = SelectiveLogic::AndAny;
        e
    };

    let mut e0 = make_scan_entry(0, "blue");
    e0.secondary_keys = vec!["port".to_string()];
    e0.content = "signal".to_string();

    let mut e1 = make_scan_entry(1, "blue");
    e1.case_sensitive = Some(true);

    let e2 = make_scan_entry(2, "/BLUE/");
    let e3 = make_scan_entry(3, "ports");

    let mut e4 = make_scan_entry(4, "ports");
    e4.match_whole_words = Some(false);

    let mut e5 = make_scan_entry(5, "quiet bay");
    e5.match_sources_mask = MATCH_SOURCE_SCENARIO;

    let e6 = make_scan_entry(6, "quiet bay");

    let mut e7 = make_scan_entry(7, "north");
    e7.scan_depth = Some(2);

    let e8 = make_scan_entry(8, "north");

    let mut e9 = make_scan_entry(9, "blue");
    e9.secondary_keys = vec!["sea.port".to_string()];

    let e10 = make_scan_entry(10, "signal");

    fixture
        .world_info_engine
        .upsert_entries_batch(
            "ScanBook",
            vec![e0, e1, e2, e3, e4, e5, e6, e7, e8, e9, e10],
        )
        .await
        .expect("seed ScanBook");

    let scan_settings_doc = JsonDocument::from_serialize(&json!({
        "world_info_settings": {
            "world_info": { "globalSelect": ["ScanBook"] },
            "world_info_recursive": true,
            "world_info_depth": 1,
            "world_info_case_sensitive": false,
            "world_info_match_whole_words": true
        }
    }))
    .expect("scan settings doc");

    let scan_req: WorldInfoEngineRequest = serde_json::from_value(json!({
        "action": "activate",
        "messages": ["North", "BLUE sea.portside sea.port!"],
        "maxContext": 8192,
        "generationType": "normal",
        "scenario": "quiet bay.",
        "isDryRun": true
    }))
    .expect("deserialize Activate request");

    let scan_resp = execute_world_info_engine_request_with_settings(
        scan_req,
        &fixture.world_info_engine,
        Some(&scan_settings_doc),
    )
    .await
    .expect("world_info_engine_handle Activate succeeds");

    let mut scan_uids: Vec<i64> = scan_resp["entries"]
        .as_array()
        .expect("entries array")
        .iter()
        .map(|entry| entry["uid"].as_i64().expect("uid"))
        .collect();
    scan_uids.sort_unstable();
    assert_eq!(
        scan_uids,
        vec![0, 2, 4, 5, 7, 9, 10],
        "expected exact SillyTavern scan parity (depth/scenario/case/regex/wholeWords/recursion): {scan_resp}"
    );

    // Part B: disabled / constant / empty-key / groupOverride winner vs loser / Activate output shape
    let mut g0 = WorldEntry::new_default("ArenaBook", 0, 0);
    g0.disabled = true;
    g0.keys = vec!["disabled".to_string()];
    g0.content = "off".to_string();

    let mut g1 = WorldEntry::new_default("ArenaBook", 1, 0);
    g1.constant = true;
    g1.position = 0;
    g1.content = "always".to_string();
    g1.ignore_budget = true;

    let mut g2 = WorldEntry::new_default("ArenaBook", 2, 0);
    g2.content = "nokey".to_string();

    let mut g3 = WorldEntry::new_default("ArenaBook", 3, 0);
    g3.keys = vec!["lantern".to_string()];
    g3.position = 1;
    g3.content = "matched".to_string();
    g3.scan_depth = Some(1);
    g3.ignore_budget = true;

    let mut g4 = WorldEntry::new_default("ArenaBook", 4, 0);
    g4.keys = vec!["lantern".to_string()];
    g4.content = "winner".to_string();
    g4.inclusion_group = "arena".to_string();
    g4.group_override = true;
    g4.display_order = 200;
    g4.position = 4;
    g4.depth = 2;
    g4.role = 0;
    g4.scan_depth = Some(1);
    g4.ignore_budget = true;

    let mut g5 = WorldEntry::new_default("ArenaBook", 5, 0);
    g5.keys = vec!["lantern".to_string()];
    g5.content = "loser".to_string();
    g5.inclusion_group = "arena".to_string();
    g5.group_override = false;
    g5.display_order = 100;
    g5.scan_depth = Some(1);
    g5.ignore_budget = true;

    let mut g6 = WorldEntry::new_default("ArenaBook", 6, 0);
    g6.keys = vec!["lantern".to_string()];
    g6.position = 5;
    g6.content = "example-lore".to_string();
    g6.scan_depth = Some(1);
    g6.ignore_budget = true;

    let mut g7 = WorldEntry::new_default("ArenaBook", 7, 0);
    g7.keys = vec!["lantern".to_string()];
    g7.position = 7;
    g7.outlet_name = "beacon".to_string();
    g7.content = "outlet-lore".to_string();
    g7.scan_depth = Some(1);
    g7.ignore_budget = true;

    fixture
        .world_info_engine
        .upsert_entries_batch("ArenaBook", vec![g0, g1, g2, g3, g4, g5, g6, g7])
        .await
        .expect("seed ArenaBook");

    let arena_req: WorldInfoEngineRequest = serde_json::from_value(json!({
        "action": "activate",
        "books": ["ArenaBook"],
        "messages": ["bright lantern"],
        "maxContext": 8192,
        "generationType": "normal",
        "isDryRun": true
    }))
    .expect("deserialize Arena Activate request");

    let arena_resp = execute_world_info_engine_request_with_settings(
        arena_req,
        &fixture.world_info_engine,
        None,
    )
    .await
    .expect("Arena Activate succeeds");

    let mut arena_uids: Vec<i64> = arena_resp["entries"]
        .as_array()
        .expect("arena entries")
        .iter()
        .map(|entry| entry["uid"].as_i64().expect("uid"))
        .collect();
    arena_uids.sort_unstable();
    assert_eq!(arena_uids, vec![1, 3, 4, 6, 7]);
    assert_eq!(arena_resp["worldInfoBefore"], json!("always"));
    assert_eq!(arena_resp["worldInfoAfter"], json!("matched"));
    assert_eq!(
        arena_resp["worldInfoExamples"],
        json!([{ "position": 0, "content": "example-lore" }])
    );
    assert_eq!(
        arena_resp["worldInfoDepth"],
        json!([{ "depth": 2, "role": 0, "entries": ["winner"] }])
    );
    assert_eq!(
        arena_resp["outletEntries"],
        json!({ "beacon": ["outlet-lore"] })
    );
}

#[tokio::test]
async fn contract_moonshot_prefill_reasoning_extraction_and_exclusions() {
    use tt_application::services::context_compiler_service::CompileChatContextInput;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    let run_moonshot = |prefill: Option<(&'static str, Option<Value>)>,
                        bias: Option<&'static str>,
                        continued: Option<&'static str>| {
        let compiler = Arc::clone(&fixture.context_compiler);
        async move {
            let mut prompts = vec![
                json!({ "identifier": "main", "name": "Main", "role": "system", "content": "System rules." }),
                json!({ "identifier": "chatHistory", "marker": true }),
            ];
            let mut order = vec![
                json!({ "identifier": "main", "enabled": true }),
                json!({ "identifier": "chatHistory", "enabled": true }),
            ];
            if let Some((text, fields)) = prefill {
                let mut entry = json!({
                    "identifier": "prefill",
                    "name": "Prefill",
                    "role": "assistant",
                    "content": text,
                    "system_prompt": false
                });
                if let Some(f) = fields {
                    entry.as_object_mut().unwrap().insert("fields".into(), f);
                }
                prompts.push(entry);
                order.push(json!({ "identifier": "prefill", "enabled": true }));
            }

            let mut history = vec![json!({ "name": "User", "is_user": true, "mes": "hello" })];
            if let Some(cont) = continued {
                history.push(json!({ "name": "Assistant", "is_user": false, "mes": cont }));
            }

            let compiled = compiler
                .compile_chat_context(CompileChatContextInput {
                    stable_chat_id: "moonshot-prefill-contract".to_string(),
                    generation_type: if continued.is_some() {
                        "continue".to_string()
                    } else {
                        "normal".to_string()
                    },
                    continue_mode: continued.is_some(),
                    continue_prefill: true,
                    prompt_bias: bias.map(ToOwned::to_owned),
                    inline_preset: Some(json!({
                        "chat_completion_source": "moonshot",
                        "model": "kimi-k3",
                        "openai_max_context": 1024,
                        "openai_max_tokens": 64,
                        "continue_prefill": true,
                        "prompts": prompts,
                        "prompt_order": [{ "character_id": 100001, "order": order }]
                    })),
                    inline_messages: Some(history),
                    include_world_info: false,
                    evaluate_ejs: false,
                    ..Default::default()
                })
                .await
                .expect("compile moonshot context");

            compiled
                .to_openai_messages()
                .expect("wire messages")
                .pop()
                .expect("last message")
        }
    };

    // 1. Unclosed `<think>reasoning` -> content="", reasoning_content="Plan the reply"
    assert_eq!(
        run_moonshot(Some(("<think>Plan the reply", None)), None, None).await,
        json!({
            "role": "assistant",
            "content": "",
            "reasoning_content": "Plan the reply"
        })
    );

    // 2. Closed `<think>\nPlan\n</think>\n\nMara` -> content="Mara", reasoning_content="Plan"
    assert_eq!(
        run_moonshot(Some(("<think>\nPlan\n</think>\n\nMara", None)), None, None).await,
        json!({
            "role": "assistant",
            "content": "Mara",
            "reasoning_content": "Plan"
        })
    );

    // 3. `prompt_bias` remains plain text without extracting `reasoning_content`
    assert_eq!(
        run_moonshot(None, Some("<think>\nPlan"), None).await,
        json!({
            "role": "assistant",
            "content": "<think>\nPlan"
        })
    );

    // 4. `continue_prefill` remains plain text without extracting `reasoning_content`
    assert_eq!(
        run_moonshot(None, None, Some("<think>\nPlan")).await,
        json!({
            "role": "assistant",
            "content": "<think>\nPlan"
        })
    );

    // 5. Assistant prefill carrying custom `fields` remains plain text and forwards custom fields
    assert_eq!(
        run_moonshot(
            Some(("<think>Keep literal", Some(json!({ "custom_note": "ok" })))),
            None,
            None,
        )
        .await,
        json!({
            "role": "assistant",
            "content": "<think>Keep literal",
            "custom_note": "ok"
        })
    );
}

#[tokio::test]
async fn contract_preset_tool_entries_custom_fields_in_chat_atomic_trim_fail_fast_and_original_override()
 {
    use tt_application::services::context_compiler_service::CompileChatContextInput;
    use tt_contracts::context_compiler::ChatMetadataOverridesDto;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    let shared_vars = json!({
        "variables": {
            "quote": "Say \"hi\"\nthen go",
            "hp": "3",
            "field": "reasoning_content",
            "macro": "{{getvar::hp}}"
        }
    });

    let read_state_tool = json!({
        "identifier": "readStateTool",
        "name": "Read state tool",
        "system_prompt": false,
        "role": "tool_definition",
        "content": "Reads the current state.",
        "fields": {
            "name": "read_state",
            "parameters": {
                "type": "object",
                "properties": { "target": { "type": "string" } }
            }
        }
    });
    let read_state_call = json!({
        "identifier": "readStateCall",
        "name": "Read state call",
        "system_prompt": false,
        "role": "assistant",
        "content": "",
        "fields": {
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": { "name": "read_state", "arguments": { "target": "{{getvar::quote}}" } },
                "signature": "skip_thought_signature_validator"
            }],
            "{{getvar::field}}": ""
        }
    });
    let read_state_result = json!({
        "identifier": "readStateResult",
        "name": "Read state result",
        "system_prompt": false,
        "role": "tool",
        "content": "hp: {{getvar::hp}}",
        "fields": { "tool_call_id": "call_1" }
    });

    let expected_call = json!({
        "role": "assistant",
        "content": "",
        "reasoning_content": "",
        "tool_calls": [{
            "id": "call_1",
            "type": "function",
            "function": {
                "name": "read_state",
                "arguments": serde_json::to_string(&json!({ "target": "Say \"hi\"\nthen go" })).unwrap()
            },
            "signature": "skip_thought_signature_validator"
        }]
    });
    let expected_result = json!({
        "role": "tool",
        "content": "hp: 3",
        "tool_call_id": "call_1"
    });

    // 1. Relative entries: emit tool_definition to `preset_tool_definitions` & standalone call/result messages.
    let relative_compiled = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextInput {
            stable_chat_id: "preset-tools-relative".to_string(),
            inline_header_meta: Some(shared_vars.clone()),
            inline_preset: Some(json!({
                "chat_completion_source": "openai",
                "model": "gpt-4o",
                "openai_max_context": 4096,
                "openai_max_tokens": 16,
                "prompts": [
                    { "identifier": "main", "name": "Main", "role": "system", "content": "Base." },
                    { "identifier": "chatHistory", "marker": true },
                    read_state_tool.clone(),
                    read_state_call.clone(),
                    read_state_result.clone()
                ],
                "prompt_order": [{
                    "character_id": 100001,
                    "order": [
                        { "identifier": "main", "enabled": true },
                        { "identifier": "readStateTool", "enabled": true },
                        { "identifier": "chatHistory", "enabled": true },
                        { "identifier": "readStateCall", "enabled": true },
                        { "identifier": "readStateResult", "enabled": true }
                    ]
                }]
            })),
            inline_messages: Some(vec![
                json!({ "name": "User", "is_user": true, "mes": "Latest" }),
            ]),
            include_world_info: false,
            evaluate_ejs: false,
            ..Default::default()
        })
        .await
        .expect("compile relative preset tool entries");

    let relative_wire = relative_compiled.to_openai_messages().expect("wire");
    assert_eq!(
        &relative_wire[relative_wire.len() - 3..],
        &[
            json!({ "role": "user", "content": "Latest" }),
            expected_call.clone(),
            expected_result.clone()
        ]
    );
    let expected_tool_defs = vec![json!({
        "type": "function",
        "function": {
            "name": "read_state",
            "description": "Reads the current state.",
            "parameters": {
                "type": "object",
                "properties": { "target": { "type": "string" } }
            }
        }
    })];
    assert_eq!(
        relative_compiled.preset_tool_definitions,
        expected_tool_defs
    );
    let req_dto = relative_compiled
        .to_chat_completion_request_dto(false)
        .expect("to request dto");
    assert_eq!(req_dto.payload["tools"], Value::Array(expected_tool_defs));
    assert!(req_dto.payload.get("tool_choice").is_none());

    // 2. In-chat entries (`injection_position: 1, injection_depth: 1, injection_order: 100`):
    //    roomy retains full sequence; tight budget atomically drops tool_call + tool_result together.
    let at_depth = |mut entry: Value| {
        let obj = entry.as_object_mut().unwrap();
        obj.insert("injection_position".into(), json!(1));
        obj.insert("injection_depth".into(), json!(1));
        obj.insert("injection_order".into(), json!(100));
        entry
    };
    let reminder = json!({
        "identifier": "reminder",
        "name": "Reminder",
        "system_prompt": false,
        "role": "system",
        "content": "Stay in character."
    });
    let in_chat_history = vec![
        json!({ "name": "User", "is_user": true, "mes": "Oldest" }),
        json!({ "name": "Assistant", "is_user": false, "mes": "Earlier reply" }),
        json!({ "name": "User", "is_user": true, "mes": "Latest" }),
    ];

    let roomy = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextInput {
            stable_chat_id: "preset-tools-inchat-roomy".to_string(),
            inline_header_meta: Some(shared_vars.clone()),
            inline_preset: Some(json!({
                "chat_completion_source": "openai",
                "model": "gpt-4o",
                "openai_max_context": 4096,
                "openai_max_tokens": 16,
                "prompts": [
                    { "identifier": "main", "name": "Main", "role": "system", "content": "Base." },
                    { "identifier": "chatHistory", "marker": true },
                    at_depth(read_state_call.clone()),
                    at_depth(read_state_result.clone()),
                    at_depth(reminder.clone())
                ],
                "prompt_order": [{
                    "character_id": 100001,
                    "order": [
                        { "identifier": "main", "enabled": true },
                        { "identifier": "chatHistory", "enabled": true },
                        { "identifier": "readStateCall", "enabled": true },
                        { "identifier": "readStateResult", "enabled": true },
                        { "identifier": "reminder", "enabled": true }
                    ]
                }]
            })),
            inline_messages: Some(in_chat_history.clone()),
            include_world_info: false,
            evaluate_ejs: false,
            ..Default::default()
        })
        .await
        .expect("compile roomy in-chat preset entries");

    let roomy_wire = roomy.to_openai_messages().expect("roomy wire");
    assert_eq!(
        &roomy_wire[roomy_wire.len() - 6..],
        &[
            json!({ "role": "user", "content": "Oldest" }),
            json!({ "role": "assistant", "content": "Earlier reply" }),
            expected_call,
            expected_result,
            json!({ "role": "system", "content": "Stay in character." }),
            json!({ "role": "user", "content": "Latest" })
        ]
    );

    // Give the in-chat tool call a large argument payload so tight context forces atomic eviction.
    let mut heavy_call = read_state_call.clone();
    heavy_call["fields"]["tool_calls"][0]["function"]["arguments"]["blob"] =
        json!("state_snapshot_payload ".repeat(120));

    let tight = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextInput {
            stable_chat_id: "preset-tools-inchat-tight".to_string(),
            inline_header_meta: Some(shared_vars.clone()),
            inline_preset: Some(json!({
                "chat_completion_source": "openai",
                "model": "gpt-4o",
                "openai_max_context": 120,
                "openai_max_tokens": 16,
                "prompts": [
                    { "identifier": "main", "name": "Main", "role": "system", "content": "Base." },
                    { "identifier": "chatHistory", "marker": true },
                    at_depth(heavy_call),
                    at_depth(read_state_result.clone()),
                    at_depth(reminder)
                ],
                "prompt_order": [{
                    "character_id": 100001,
                    "order": [
                        { "identifier": "main", "enabled": true },
                        { "identifier": "chatHistory", "enabled": true },
                        { "identifier": "readStateCall", "enabled": true },
                        { "identifier": "readStateResult", "enabled": true },
                        { "identifier": "reminder", "enabled": true }
                    ]
                }]
            })),
            inline_messages: Some(in_chat_history),
            include_world_info: false,
            evaluate_ejs: false,
            ..Default::default()
        })
        .await
        .expect("compile tight in-chat preset entries");

    let tight_wire = tight.to_openai_messages().expect("tight wire");
    assert_eq!(
        &tight_wire[tight_wire.len() - 2..],
        &[
            json!({ "role": "system", "content": "Stay in character." }),
            json!({ "role": "user", "content": "Latest" })
        ]
    );
    assert!(
        tight_wire
            .iter()
            .all(|m| m["role"] != json!("tool") && m.get("tool_calls").is_none()),
        "in-chat tool call and tool result must be evicted atomically together: {tight_wire:?}"
    );

    // 3. All 7 invalid field configurations fail fast and include `"Broken entry"`.
    let valid_call = read_state_call["fields"]["tool_calls"][0].clone();
    let mut call_without_id = valid_call.clone();
    call_without_id.as_object_mut().unwrap().remove("id");

    let broken_cases = vec![
        json!({ "role": "tool", "content": "hp: 3" }),
        json!({ "role": "tool", "content": "", "fields": { "tool_call_id": "call_1", "content": "hp: 3" } }),
        json!({ "role": "assistant", "content": "", "fields": { "tool_calls": [call_without_id] } }),
        json!({ "role": "tool_definition", "content": "Reads.", "fields": { "parameters": {} } }),
        json!({ "role": "user", "content": "Hi", "fields": ["not", "an", "object"] }),
        json!({ "role": "user", "content": "Hi", "fields": { "reasoning_content": "a", "{{getvar::field}}": "b" } }),
        json!({ "role": "assistant", "content": "", "injection_position": 2, "fields": { "tool_calls": [valid_call] } }),
    ];

    for (idx, mut broken) in broken_cases.into_iter().enumerate() {
        let obj = broken.as_object_mut().unwrap();
        obj.insert("identifier".into(), json!("broken"));
        obj.insert("name".into(), json!("Broken entry"));
        obj.insert("system_prompt".into(), json!(false));

        let err = fixture
            .context_compiler
            .compile_chat_context(CompileChatContextInput {
                stable_chat_id: format!("preset-broken-{idx}"),
                inline_header_meta: Some(shared_vars.clone()),
                inline_preset: Some(json!({
                    "chat_completion_source": "openai",
                    "model": "gpt-4o",
                    "prompts": [
                        { "identifier": "main", "name": "Main", "role": "system", "content": "Base." },
                        { "identifier": "chatHistory", "marker": true },
                        broken
                    ],
                    "prompt_order": [{
                        "character_id": 100001,
                        "order": [
                            { "identifier": "main", "enabled": true },
                            { "identifier": "chatHistory", "enabled": true },
                            { "identifier": "broken", "enabled": true }
                        ]
                    }]
                })),
                inline_messages: Some(vec![
                    json!({ "name": "User", "is_user": true, "mes": "Latest" }),
                ]),
                include_world_info: false,
                evaluate_ejs: false,
                ..Default::default()
            })
            .await
            .expect_err(&format!("broken case #{idx} must fail fast"));
        assert!(
            err.to_string().contains("\"Broken entry\""),
            "broken case #{idx} must name the entry, got: {err}"
        );
    }

    // 4. Character card `{{original}}` override replaces `main` content and preserves `fields` verbatim (with macros expanded, never `{{original}}`).
    let main_with_fields = json!({
        "identifier": "main",
        "name": "Main Prompt",
        "system_prompt": true,
        "role": "system",
        "content": "Main: {{getvar::hp}}",
        "fields": { "note": "{{getvar::macro}}", "quoted": "{{original}}" }
    });
    let make_override_input = |override_prompt: Option<&str>| CompileChatContextInput {
        stable_chat_id: "preset-main-override".to_string(),
        inline_header_meta: Some(shared_vars.clone()),
        chat_metadata_overrides: override_prompt.map(|sp| ChatMetadataOverridesDto {
            system_prompt: Some(sp.to_string()),
            ..Default::default()
        }),
        inline_preset: Some(json!({
            "prompts": [
                main_with_fields.clone(),
                { "identifier": "chatHistory", "marker": true }
            ],
            "prompt_order": [{
                "character_id": 100001,
                "order": [
                    { "identifier": "main", "enabled": true },
                    { "identifier": "chatHistory", "enabled": true }
                ]
            }]
        })),
        inline_messages: Some(vec![
            json!({ "name": "User", "is_user": true, "mes": "Latest" }),
        ]),
        include_world_info: false,
        evaluate_ejs: false,
        ..Default::default()
    };

    let plain_wire = fixture
        .context_compiler
        .compile_chat_context(make_override_input(None))
        .await
        .expect("compile plain main")
        .to_openai_messages()
        .expect("plain wire");
    let overridden_wire = fixture
        .context_compiler
        .compile_chat_context(make_override_input(Some("Card. {{original}}")))
        .await
        .expect("compile overridden main")
        .to_openai_messages()
        .expect("overridden wire");

    assert_eq!(
        plain_wire[0],
        json!({
            "role": "system",
            "content": "Main: 3",
            "note": "{{getvar::hp}}",
            "quoted": "{{original}}"
        })
    );
    assert_eq!(
        overridden_wire[0],
        json!({
            "role": "system",
            "content": "Card. Main: 3",
            "note": "{{getvar::hp}}",
            "quoted": "{{original}}"
        })
    );
}

#[tokio::test]
async fn contract_macro_shared_variable_scope_outlets_and_group_example_priority() {
    use tt_application::services::context_compiler_service::CompileChatContextInput;
    use tt_contracts::context_compiler::ChatMetadataOverridesDto;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    // 1. Shared variable scope across prompts, greetings, outlets, and read-only preview idempotence.
    let char_raw = json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "name": "Aria",
        "description": "Astronomer",
        "first_mes": "Default greeting",
        "data": {
            "name": "Aria",
            "description": "Astronomer",
            "first_mes": "Default greeting",
            "alternate_greetings": ["Alternate Greeting One"]
        }
    });
    fixture
        .character_repository
        .create_with_avatar("Aria", &char_raw.to_string(), None, None)
        .await
        .expect("create Aria");

    let shared_input = CompileChatContextInput {
        stable_chat_id: "macro-shared-scope".to_string(),
        character_id: Some("Aria".to_string()),
        model_id: Some("claude-3-5-sonnet-latest".to_string()),
        read_only_preview: true,
        inline_header_meta: Some(json!({
            "variables": { "phase": "live", "count": "0" }
        })),
        extension_prompts: vec![ExtensionPromptDto {
            identifier: "customWIOutlet_probe".to_string(),
            value: "Captured outlet".to_string(),
            position: -1,
            depth: 0,
            role: 0,
            scan: false,
        }],
        inline_preset: Some(json!({
            "chat_completion_source": "claude",
            "model": "claude-3-5-sonnet-latest",
            "openai_max_context": 1024,
            "openai_max_tokens": 64,
            "prompts": [
                {
                    "identifier": "main",
                    "name": "Main",
                    "role": "system",
                    "content": "{{setvar::phase::prompt}}Main {{greeting::1}} / {{outlet::probe}}"
                },
                { "identifier": "chatHistory", "marker": true },
                {
                    "identifier": "stopProbe",
                    "name": "Stop Probe",
                    "role": "system",
                    "content": "Step={{getvar::phase}}/{{incvar::count}}"
                },
                {
                    "identifier": "prefill",
                    "name": "Prefill",
                    "role": "assistant",
                    "content": "{{setvar::phase::prefill}}Prefill {{getvar::count}} ({{model}})"
                }
            ],
            "prompt_order": [{
                "character_id": 100001,
                "order": [
                    { "identifier": "main", "enabled": true },
                    { "identifier": "chatHistory", "enabled": true },
                    { "identifier": "stopProbe", "enabled": true },
                    { "identifier": "prefill", "enabled": true }
                ]
            }]
        })),
        inline_messages: Some(Vec::new()),
        include_world_info: false,
        evaluate_ejs: false,
        ..Default::default()
    };

    for attempt in 0..2 {
        let compiled = fixture
            .context_compiler
            .compile_chat_context(shared_input.clone())
            .await
            .expect("compile shared macro scope");
        let wire = compiled.to_openai_messages().expect("wire");
        assert!(
            wire.iter().any(|m| m["content"]
                .as_str()
                .unwrap_or("")
                .contains("Main Alternate Greeting One / Captured outlet")),
            "attempt {attempt}: expected greeting + outlet expansion: {wire:?}"
        );
        assert!(
            wire.iter()
                .any(|m| m["content"].as_str().unwrap_or("") == "Step=prompt/1"),
            "attempt {attempt}: expected shared setvar + incvar across prompts: {wire:?}"
        );
        assert_eq!(
            wire.last().unwrap(),
            &json!({
                "role": "assistant",
                "content": "Prefill 1 (claude-3-5-sonnet-latest)"
            }),
            "attempt {attempt}: expected prefill seeing incremented count and model"
        );
        assert_eq!(
            compiled.next_variables.get("phase"),
            Some(&json!("prefill"))
        );
        assert_eq!(compiled.next_variables.get("count"), Some(&json!("1")));
        assert!(compiled.read_only_preview);
    }

    // 2. Group prompt (`new_group_chat_prompt`) and pinned example priority over tight-budget history.
    let oversized_history = format!(
        "history-priority {}",
        "long narrative filler sentence ".repeat(60)
    );
    let group_compiled = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextInput {
            chat_ref: Some(AgentChatRef::Group {
                chat_id: "group-example-priority".to_string(),
            }),
            stable_chat_id: "group-example-priority".to_string(),
            group_member_names: vec!["Aria".to_string(), "Orin".to_string()],
            chat_metadata_overrides: Some(ChatMetadataOverridesDto {
                mes_example: Some("example-priority".to_string()),
                ..Default::default()
            }),
            inline_preset: Some(json!({
                "chat_completion_source": "custom",
                "model": "test-model",
                "openai_max_context": 120,
                "openai_max_tokens": 16,
                "new_chat_prompt": "Live solo header",
                "new_group_chat_prompt": "Captured group header",
                "prompts": [
                    { "identifier": "main", "name": "Main", "role": "system", "content": "Core." },
                    { "identifier": "dialogueExamples", "marker": true },
                    { "identifier": "chatHistory", "marker": true }
                ],
                "prompt_order": [{
                    "character_id": 100001,
                    "order": [
                        { "identifier": "main", "enabled": true },
                        { "identifier": "dialogueExamples", "enabled": true },
                        { "identifier": "chatHistory", "enabled": true }
                    ]
                }]
            })),
            inline_messages: Some(vec![json!({
                "name": "User",
                "is_user": true,
                "mes": oversized_history
            })]),
            include_world_info: false,
            evaluate_ejs: false,
            ..Default::default()
        })
        .await
        .expect("compile group example priority");

    let group_wire = group_compiled.to_openai_messages().expect("group wire");
    let group_texts: Vec<&str> = group_wire
        .iter()
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert!(
        group_texts.contains(&"Captured group header"),
        "group chat must emit new_group_chat_prompt: {group_texts:?}"
    );
    assert!(
        group_texts.iter().all(|t| !t.contains("Live solo header")),
        "group chat must not emit solo new_chat_prompt: {group_texts:?}"
    );
    let example_idx = group_texts
        .iter()
        .position(|t| t.contains("example-priority"))
        .expect("pinned example-priority must survive tight budget");
    let group_header_idx = group_texts
        .iter()
        .position(|t| *t == "Captured group header")
        .expect("Captured group header present");
    assert!(
        example_idx < group_header_idx,
        "dialogue examples must precede group chat header: {group_texts:?}"
    );
    assert!(
        group_texts.iter().all(|t| !t.contains("history-priority")),
        "oversized history-priority must be evicted before pinned examples: {group_texts:?}"
    );
}

async fn build_contract_test_app_state(
    root: &std::path::Path,
) -> (crate::app::AppState, Arc<SqliteLibrary>) {
    use async_trait::async_trait;
    use std::path::{Path, PathBuf};

    use crate::app::{AppState, HostEnvironment, StartupProfile};
    use crate::infrastructure::agent_extension_tools::AgentExtensionTools;
    use crate::infrastructure::assets::BundledResources;
    use crate::infrastructure::paths::{RuntimeMode, RuntimePaths};
    use tt_adapter_storage_core::commit_stage::PageGeneration;
    use tt_contracts::lan_discovery::LanDiscoveredDevice;
    use tt_contracts::sync::SyncJobEvent;
    use tt_contracts::sync_automation::{SyncAutomationStatus, SyncAutomationToastEvent};
    use tt_contracts::vector::LocalModelDownloadEvent;
    use tt_ports::bundled_template::BundledTemplateStore;
    use tt_ports::data_archive::{
        DataArchiveFileGateway, ExportArchiveExecutionRequest, ImportArchiveExecutionRequest,
        UserBackupArchiveTarget,
    };
    use tt_ports::lan_sync::{LanPairingApprovalRequest, PairingApproval};
    use tt_ports::repositories::vector_repository::LocalModelDownloadEventPublisher;
    use tt_ports::sync::SyncHostEvents;

    struct DetachedHost {
        resource_mappings: Vec<(String, PathBuf)>,
    }

    impl DetachedHost {
        fn load() -> Self {
            let config_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            let config_path = config_dir.join("tauri.conf.json");
            let config: Value =
                serde_json::from_slice(&std::fs::read(&config_path).expect("read tauri.conf.json"))
                    .expect("parse tauri.conf.json");
            let resource_mappings = config["bundle"]["resources"]
                .as_object()
                .expect("bundle.resources object")
                .iter()
                .map(|(source, target)| {
                    (
                        target
                            .as_str()
                            .expect("bundle resource target string")
                            .to_string(),
                        config_dir.join(source),
                    )
                })
                .collect();
            Self { resource_mappings }
        }
    }

    impl BundledResources for DetachedHost {
        fn read_bytes(&self, relative_path: &str) -> Result<Vec<u8>, DomainError> {
            let normalized = relative_path.trim_start_matches('/');
            let path = self
                .resource_mappings
                .iter()
                .find_map(|(target, source)| {
                    Some(source.join(normalized.strip_prefix(target.as_str())?))
                })
                .ok_or_else(|| {
                    DomainError::NotFound(format!("Resource not found: {relative_path}"))
                })?;
            std::fs::read(&path).map_err(|err| {
                DomainError::NotFound(format!("Resource read failed ({}): {err}", path.display()))
            })
        }

        fn list_default_files_under(&self, root: &str, prefix: &str) -> Vec<String> {
            crate::infrastructure::assets::list_default_files_under(root, prefix)
        }
    }

    impl BundledTemplateStore for DetachedHost {
        fn read_text(&self, relative_path: &str) -> Result<String, DomainError> {
            let bytes = self.read_bytes(relative_path)?;
            String::from_utf8(bytes)
                .map_err(|err| DomainError::InvalidData(format!("Invalid UTF-8 resource: {err}")))
        }
    }

    #[async_trait]
    impl DataArchiveFileGateway for DetachedHost {
        fn prepare_incoming_import_archive_path(&self) -> Result<PathBuf, DomainError> {
            Err(DomainError::InternalError("unavailable".to_string()))
        }
        fn prepare_import_archive(
            &self,
            _archive_path: &Path,
            _archive_is_temporary: bool,
            _job_id: &str,
        ) -> Result<ImportArchiveExecutionRequest, DomainError> {
            Err(DomainError::InternalError("unavailable".to_string()))
        }
        fn prepare_export_archive(
            &self,
            _job_id: &str,
            _protected_paths: &[PathBuf],
        ) -> Result<ExportArchiveExecutionRequest, DomainError> {
            Err(DomainError::InternalError("unavailable".to_string()))
        }
        fn prepare_user_backup_archive(
            &self,
            _handle: &str,
            _include_secrets: bool,
            _protected_paths: &[PathBuf],
        ) -> Result<UserBackupArchiveTarget, DomainError> {
            Err(DomainError::InternalError("unavailable".to_string()))
        }
        fn cleanup_directory(&self, _path: &Path) {}
        fn cleanup_export(&self, _archive_path: &Path) -> Result<(), DomainError> {
            Ok(())
        }
        async fn initialize_data_root(&self, _data_root: &Path) -> Result<(), DomainError> {
            Ok(())
        }
    }

    #[async_trait]
    impl SyncHostEvents for DetachedHost {
        fn publish_sync_job(&self, _event: SyncJobEvent) {}
        fn publish_automation_status(&self, _status: SyncAutomationStatus) {}
        fn publish_automation_toast(&self, _event: SyncAutomationToastEvent) {}
        fn report_lan_server_error(&self, _message: String) {}
        fn pairing_completed(&self) {}
        async fn set_lan_discovery_enabled(&self, _enabled: bool) -> Result<(), DomainError> {
            Ok(())
        }
        fn publish_lan_devices_changed(&self, _devices: Vec<LanDiscoveredDevice>) {}
    }

    impl LocalModelDownloadEventPublisher for DetachedHost {
        fn publish_local_model_download(&self, _event: LocalModelDownloadEvent) {}
    }

    #[async_trait]
    impl PairingApproval for DetachedHost {
        async fn request(&self, _request: LanPairingApprovalRequest) -> Result<bool, DomainError> {
            Ok(false)
        }
        async fn claim(&self, _request_id: &str) -> Result<LanPairingApprovalRequest, DomainError> {
            Err(DomainError::NotFound("none".to_string()))
        }
        async fn confirm(&self, _request_id: &str, _accept: bool) -> Result<(), DomainError> {
            Ok(())
        }
        async fn cancel_all(&self) {}
    }

    let runtime_paths = RuntimePaths::new(RuntimeMode::Standard, root.to_path_buf());
    let (startup_profile, sqlite_library) =
        StartupProfile::load_with_progress(&runtime_paths.data_root, &|_| {})
            .expect("load startup profile");
    let lib = sqlite_library
        .clone()
        .expect("standard mode initializes sqlite library");
    let host = Arc::new(DetachedHost::load());
    let environment = HostEnvironment {
        http_client_pool: Arc::new(HttpClientPool::new("tauritavern-contract-test")),
        page_generation: Arc::new(PageGeneration::default()),
        llm_api_log_store: Arc::new(LlmApiLogStore::with_publisher(
            runtime_paths.log_root.clone(),
            |_| {},
        )),
        agent_extension_tools: Arc::new(AgentExtensionTools::default()),
        bundled_resources: Arc::clone(&host) as Arc<dyn BundledResources>,
        generation_background_runtime: None,
        data_archive_file_gateway: Arc::clone(&host) as Arc<dyn DataArchiveFileGateway>,
        sync_host_events: Arc::clone(&host) as Arc<dyn SyncHostEvents>,
        pairing_approval: Arc::clone(&host) as Arc<dyn PairingApproval>,
        local_model_download_events: Arc::clone(&host) as Arc<dyn LocalModelDownloadEventPublisher>,
        startup_status: Arc::new(|_| {}),
        chat_projection_revision_observer: Arc::new(|_, _| {}),
    };
    let app_state = AppState::new(environment, runtime_paths, startup_profile, sqlite_library)
        .await
        .expect("build AppState");
    assert!(Arc::ptr_eq(
        &app_state.services.runtime.host_scope_coordinator,
        app_state
            .services
            .runtime
            .prompt_template_service
            .host_scope_coordinator(),
    ));
    assert!(Arc::ptr_eq(
        &app_state.services.runtime.host_scope_coordinator,
        app_state
            .services
            .runtime
            .context_compiler_service
            .host_scope_coordinator(),
    ));
    assert!(Arc::ptr_eq(
        &app_state.services.runtime.host_scope_coordinator,
        app_state
            .services
            .runtime
            .compiled_turn_coordinator
            .host_scope_coordinator(),
    ));
    assert!(Arc::ptr_eq(
        &app_state.services.runtime.host_scope_coordinator,
        app_state
            .services
            .runtime
            .tavern_helper_service
            .host_scope_coordinator(),
    ));
    (app_state, lib)
}

#[tokio::test]
async fn p1_02_persisted_empty_chat_forces_read_only_zero_side_effects_while_swipe_zero_commits() {
    use crate::presentation::commands::chat_completion_compile::commit_compiled_context_state_and_scopes;
    use tt_application::services::agent_identity::workspace_id_for_stable_chat_id;
    use tt_application::services::context_compiler_service::CompileChatContextInput;
    use tt_domain::models::tavern_helper::{
        extract_character_tavern_variables, extract_preset_tavern_variables,
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let (app_state, sqlite_lib) = build_contract_test_app_state(temp.path()).await;
    let chat_repo = Arc::new(SqliteChatRepository::new(
        Arc::clone(&sqlite_lib),
        Default::default(),
        Arc::default(),
        4 * 1024 * 1024,
    ));

    let char_name = "EmptyGuard";
    let book_name = "EmptyGuardBook";
    let preset_name = "SideEffectPreset";

    let char_card = json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "name": char_name,
        "description": "Guardian of empty chats.",
        "first_mes": "Welcome.",
        "data": {
            "name": char_name,
            "description": "Guardian of empty chats.",
            "first_mes": "Welcome.",
            "extensions": {
                "world": book_name,
                "tavern_helper": { "variables": {} }
            }
        }
    });
    app_state
        .services
        .library
        .character_service
        .create_character(CreateCharacterDto {
            card_json: char_card.to_string(),
            file_name: Some(char_name.to_string()),
            primary_lorebook: Some(book_name.to_string()),
        })
        .await
        .expect("create EmptyGuard character");

    let mut sticky_entry = WorldEntry::new_default(book_name, 1, 0);
    sticky_entry.comment = "StickyGuard".to_string();
    sticky_entry.constant = true;
    sticky_entry.sticky = Some(3);
    sticky_entry.content = "Sticky rule active.".to_string();
    app_state
        .services
        .runtime
        .world_info_engine_service
        .upsert_entries_batch(book_name, vec![sticky_entry])
        .await
        .expect("seed sticky world entry");

    let preset_json = json!({
        "chat_completion_source": "openai",
        "model": "gpt-4o",
        "prompts": [
            {
                "identifier": "main",
                "name": "Main",
                "role": "system",
                "content": "<% setvar('local_flag', 'mutated'); setvar('global_flag', 'mutated', { scope: 'global' }); setvar('char_flag', 'mutated', { scope: 'character' }); setvar('preset_flag', 'mutated', { scope: 'preset' }); %>You are {{char}}.",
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
    });
    app_state
        .services
        .library
        .preset_service
        .save_preset(preset_name, &PresetType::OpenAI, &preset_json.to_string())
        .await
        .expect("save SideEffectPreset");

    // 1. Persisted empty chat (0 messages) with read_only_preview = false MUST be forced read-only
    //    and commit ZERO state versions, ZERO globals, ZERO character vars, ZERO preset vars, ZERO timed WI.
    let empty_file = "empty_chat.jsonl";
    let empty_integrity = "integrity-empty-chat-p1-02";
    save_test_chat_with_integrity(&chat_repo, char_name, empty_file, empty_integrity, vec![]).await;
    let empty_chat_ref = AgentChatRef::Character {
        character_id: char_name.to_string(),
        file_name: empty_file.to_string(),
    };
    let empty_ws =
        workspace_id_for_stable_chat_id(&empty_chat_ref, empty_integrity).expect("workspace id");

    let compiled_empty = app_state
        .services
        .runtime
        .context_compiler_service
        .compile_chat_context(CompileChatContextInput {
            chat_ref: Some(empty_chat_ref.clone()),
            stable_chat_id: empty_integrity.to_string(),
            preset_name: Some(preset_name.to_string()),
            character_id: Some(char_name.to_string()),
            read_only_preview: false,
            include_world_info: true,
            evaluate_ejs: true,
            ..Default::default()
        })
        .await
        .expect("compile persisted empty chat");

    assert!(
        compiled_empty.read_only_preview,
        "persisted empty chat MUST force read_only_preview = true"
    );
    assert!(
        compiled_empty.state_binding.is_none(),
        "persisted empty chat MUST have state_binding = None"
    );
    assert!(
        !compiled_empty.is_live_tail_bound,
        "persisted empty chat MUST have is_live_tail_bound = false"
    );

    let (empty_outcome, empty_scopes) = commit_compiled_context_state_and_scopes(
        &app_state,
        empty_integrity,
        false,
        &compiled_empty,
    )
    .await
    .expect("commit path on empty chat succeeds as no-op");
    assert!(empty_outcome.state.is_none());
    assert!(empty_outcome.global_variables.is_none());
    assert!(empty_scopes.is_empty());

    assert!(
        app_state
            .services
            .runtime
            .chat_state_service
            .list_states(&empty_ws)
            .await
            .expect("list empty states")
            .is_empty(),
        "empty chat must commit 0 ChatStateVersion rows"
    );
    let globals_after_empty = app_state
        .services
        .runtime
        .chat_state_service
        .get_global_variables()
        .await
        .expect("read globals");
    assert!(
        !globals_after_empty.contains_key("global_flag"),
        "empty chat must not commit global variables"
    );
    let char_after_empty = app_state
        .services
        .library
        .character_service
        .get_character(char_name)
        .await
        .expect("reload character");
    let char_vars_after_empty = char_after_empty
        .extensions
        .as_ref()
        .and_then(Value::as_object)
        .map(extract_character_tavern_variables)
        .unwrap_or_default();
    assert!(
        !char_vars_after_empty.contains_key("char_flag"),
        "empty chat must not commit character variables"
    );
    let (preset_doc_after_empty, _) = app_state
        .services
        .library
        .preset_service
        .get_preset_with_revision(preset_name, &PresetType::OpenAI)
        .await
        .expect("reload preset")
        .expect("preset exists");
    let preset_extra_after_empty: Map<String, Value> = preset_doc_after_empty
        .get(&[])
        .expect("parse preset json")
        .unwrap_or_default();
    let preset_vars_after_empty = extract_preset_tavern_variables(&preset_extra_after_empty);
    assert!(
        !preset_vars_after_empty.contains_key("preset_flag"),
        "empty chat must not commit preset variables"
    );

    // 2. Contrast: 1-message persisted chat performing swipe on message #0 (`up_to_message_count: Some(0)`)
    //    is NOT an empty chat (`persisted_messages_empty == false`) and retains normal commit semantics.
    let swipe_file = "swipe_zero_chat.jsonl";
    let swipe_integrity = "integrity-swipe-zero-p1-02";
    save_test_chat_with_integrity(
        &chat_repo,
        char_name,
        swipe_file,
        swipe_integrity,
        vec![ChatMessage::character(char_name, "Initial greeting.")],
    )
    .await;
    let swipe_chat_ref = AgentChatRef::Character {
        character_id: char_name.to_string(),
        file_name: swipe_file.to_string(),
    };
    let swipe_ws =
        workspace_id_for_stable_chat_id(&swipe_chat_ref, swipe_integrity).expect("swipe ws");

    let compiled_swipe = app_state
        .services
        .runtime
        .context_compiler_service
        .compile_chat_context(CompileChatContextInput {
            chat_ref: Some(swipe_chat_ref),
            stable_chat_id: swipe_integrity.to_string(),
            generation_type: "swipe".to_string(),
            preset_name: Some(preset_name.to_string()),
            character_id: Some(char_name.to_string()),
            read_only_preview: false,
            up_to_message_count: Some(0),
            include_world_info: true,
            evaluate_ejs: true,
            ..Default::default()
        })
        .await
        .expect("compile swipe on message #0");

    assert!(
        !compiled_swipe.read_only_preview,
        "swiping message #0 of a 1-message persisted chat must NOT be forced read-only"
    );
    let (swipe_outcome, swipe_scopes) = commit_compiled_context_state_and_scopes(
        &app_state,
        swipe_integrity,
        false,
        &compiled_swipe,
    )
    .await
    .expect("commit swipe on message #0");
    assert!(
        swipe_outcome.state.is_some(),
        "swipe on message #0 should commit state mutations when read_only_preview is false"
    );
    assert!(
        swipe_scopes.iter().any(|s| s.scope == "global")
            && swipe_scopes.iter().any(|s| s.scope == "character")
            && swipe_scopes.iter().any(|s| s.scope == "preset"),
        "expected global/character/preset scopes committed on non-empty swipe #0: {swipe_scopes:?}"
    );
    assert!(
        !app_state
            .services
            .runtime
            .chat_state_service
            .list_states(&swipe_ws)
            .await
            .expect("list swipe states")
            .is_empty()
    );
}

#[tokio::test]
async fn p1_03_tier1_context_budget_hard_invariant_and_fixed_overflow_rejection() {
    use tt_application::services::agent_identity::workspace_id_for_stable_chat_id;
    use tt_application::services::context_compiler_service::CompileChatContextInput;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    // 1. Codex R1 counterexample:
    //    context=8192, response=1024, tool_overhead=1024 => max_prompt_tokens=6144.
    //    fixed ~5000 tokens + single latest turn ~2000 tokens = ~7000 > 6144.
    //    Compiler MUST NOT return an over-budget prompt!
    let fixed_block = "celestial observatory archive chronicle ".repeat(700);
    let huge_last_turn = "resonant harmonic refraction telemetry ".repeat(280);

    let compiled = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextInput {
            stable_chat_id: "p1-03-counterexample".to_string(),
            user_name: Some("Traveler".to_string()),
            inline_preset: Some(json!({
                "chat_completion_source": "openai",
                "model": "gpt-4o",
                "openai_max_context": 8192,
                "openai_max_tokens": 1024,
                "prompts": [
                    { "identifier": "main", "role": "system", "content": fixed_block },
                    { "identifier": "chatHistory", "marker": true }
                ],
                "prompt_order": [{
                    "character_id": 100001,
                    "order": [
                        { "identifier": "main", "enabled": true },
                        { "identifier": "chatHistory", "enabled": true }
                    ]
                }]
            })),
            tool_token_overhead: 1024,
            include_world_info: false,
            evaluate_ejs: false,
            inline_messages: Some(vec![json!({
                "name": "Traveler",
                "is_user": true,
                "mes": huge_last_turn
            })]),
            ..Default::default()
        })
        .await
        .expect("evicting overflowing last turn restores hard budget invariant");

    assert!(
        compiled.provenance.static_prefix_tokens >= 4000
            && compiled.provenance.static_prefix_tokens <= 6144,
        "expected static prefix in ~5000 token band, got {}",
        compiled.provenance.static_prefix_tokens
    );
    assert!(
        compiled.provenance.total_tokens + 1024 + 1024 <= 8192,
        "hard invariant violated: total_tokens ({}) + tool_overhead (1024) + response (1024) > 8192",
        compiled.provenance.total_tokens
    );
    assert_eq!(
        compiled.provenance.history_tokens, 0,
        "overflowing single last turn must be evicted rather than exempt"
    );

    // 2. Fixed content alone exceeding budget MUST fail fast with ValidationError and ZERO commits
    //    for both empty history and non-empty persisted history.
    let char_name = "BudgetChar";
    let chat_file = "budget_overflow.jsonl";
    let integrity = "integrity-budget-overflow";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        char_name,
        chat_file,
        integrity,
        vec![ChatMessage::user("Traveler", "Hello")],
    )
    .await;
    let chat_ref = AgentChatRef::Character {
        character_id: char_name.to_string(),
        file_name: chat_file.to_string(),
    };
    let ws = workspace_id_for_stable_chat_id(&chat_ref, integrity).expect("workspace id");

    let oversized_fixed = format!(
        "<% setvar('must_not_persist', 1); %>{}",
        "chronicle ".repeat(600)
    );
    let err_non_empty = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextInput {
            chat_ref: Some(chat_ref),
            stable_chat_id: integrity.to_string(),
            read_only_preview: false,
            inline_preset: Some(json!({
                "chat_completion_source": "openai",
                "model": "gpt-4o",
                "openai_max_context": 512,
                "openai_max_tokens": 128,
                "prompts": [
                    { "identifier": "main", "role": "system", "content": oversized_fixed },
                    { "identifier": "chatHistory", "marker": true }
                ]
            })),
            tool_token_overhead: 128,
            include_world_info: false,
            evaluate_ejs: true,
            ..Default::default()
        })
        .await
        .expect_err("fixed content overflow with non-empty history must return ValidationError");
    assert!(
        matches!(&err_non_empty, ApplicationError::ValidationError(msg) if msg.contains("exceeds context limit")),
        "expected context limit ValidationError, got: {err_non_empty:?}"
    );
    assert!(
        fixture
            .chat_state_service
            .list_states(&ws)
            .await
            .expect("list states")
            .is_empty(),
        "budget validation failure must leave zero committed states"
    );

    let err_empty = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextInput {
            stable_chat_id: "p1-03-empty-overflow".to_string(),
            inline_preset: Some(json!({
                "chat_completion_source": "openai",
                "model": "gpt-4o",
                "openai_max_context": 512,
                "openai_max_tokens": 128,
                "prompts": [{ "identifier": "main", "role": "system", "content": "chronicle ".repeat(600) }]
            })),
            tool_token_overhead: 128,
            include_world_info: false,
            evaluate_ejs: false,
            inline_messages: Some(Vec::new()),
            ..Default::default()
        })
        .await
        .expect_err("fixed content overflow with empty history must return ValidationError");
    assert!(
        matches!(&err_empty, ApplicationError::ValidationError(msg) if msg.contains("exceeds context limit")),
        "expected context limit ValidationError on empty history, got: {err_empty:?}"
    );
}

#[tokio::test]
async fn p1_04_duplicate_tool_call_id_across_turns_isolated_in_budget_trim_and_strip_old_turns() {
    use tt_application::services::context_compiler_service::CompileChatContextInput;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    let turn1_filler = "ancient archival record ".repeat(55);
    let messages = vec![
        json!({
            "name": "Alice",
            "is_user": false,
            "mes": format!("Turn 1 call: {turn1_filler}"),
            "tool_calls": [{ "id": "call_1", "name": "lookup", "parameters": "{\"turn\":1}" }]
        }),
        json!({
            "role": "tool",
            "name": "lookup",
            "is_system": true,
            "is_user": false,
            "tool_call_id": "call_1",
            "mes": format!("Turn 1 result: {turn1_filler}")
        }),
        json!({
            "name": "Traveler",
            "is_user": true,
            "mes": "Latest question?"
        }),
        json!({
            "name": "Alice",
            "is_user": false,
            "mes": "Turn 2 call",
            "tool_calls": [{ "id": "call_1", "name": "lookup", "parameters": "{\"turn\":2}" }]
        }),
        json!({
            "role": "tool",
            "name": "lookup",
            "is_system": true,
            "is_user": false,
            "tool_call_id": "call_1",
            "mes": "Turn 2 result"
        }),
    ];

    // 1. Tight budget eviction: drops Turn 1 atomically while Turn 2 (same `call_1`) stays intact!
    let budget_compiled = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextInput {
            stable_chat_id: "p1-04-budget-dup-call-id".to_string(),
            user_name: Some("Traveler".to_string()),
            inline_preset: Some(json!({
                "chat_completion_source": "openai",
                "model": "gpt-4o",
                "openai_max_context": 260,
                "openai_max_tokens": 60,
                "prompts": [
                    { "identifier": "main", "role": "system", "content": "Concise." },
                    { "identifier": "chatHistory", "marker": true }
                ]
            })),
            strip_old_tool_calls: false,
            include_world_info: false,
            evaluate_ejs: false,
            inline_messages: Some(messages.clone()),
            ..Default::default()
        })
        .await
        .expect("compile duplicate call_id with tight budget");

    let budget_wire = budget_compiled.to_openai_messages().expect("budget wire");
    assert!(
        budget_wire
            .iter()
            .all(|m| !m["content"].as_str().unwrap_or("").contains("Turn 1")),
        "Turn 1 must be evicted under tight budget: {budget_wire:?}"
    );
    let asst_calls: Vec<&Value> = budget_wire
        .iter()
        .filter(|m| m["role"] == json!("assistant") && m.get("tool_calls").is_some())
        .collect();
    let tool_results: Vec<&Value> = budget_wire
        .iter()
        .filter(|m| m["role"] == json!("tool"))
        .collect();
    assert_eq!(asst_calls.len(), 1, "Turn 2 assistant call must survive");
    assert_eq!(
        tool_results.len(),
        1,
        "Turn 2 tool result must survive (not absorbed into evicted Turn 1!)"
    );
    assert_eq!(asst_calls[0]["tool_calls"][0]["id"], json!("call_1"));
    assert_eq!(tool_results[0]["tool_call_id"], json!("call_1"));
    assert_eq!(tool_results[0]["content"], json!("Turn 2 result"));

    // 2. `strip_old_tool_calls: true` with roomy budget: strips Turn 1 cleanly and preserves Turn 2!
    let strip_compiled = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextInput {
            stable_chat_id: "p1-04-strip-dup-call-id".to_string(),
            user_name: Some("Traveler".to_string()),
            inline_preset: Some(json!({
                "chat_completion_source": "openai",
                "model": "gpt-4o",
                "openai_max_context": 4096,
                "openai_max_tokens": 256,
                "prompts": [
                    { "identifier": "main", "role": "system", "content": "Concise." },
                    { "identifier": "chatHistory", "marker": true }
                ]
            })),
            strip_old_tool_calls: true,
            include_world_info: false,
            evaluate_ejs: false,
            inline_messages: Some(messages),
            ..Default::default()
        })
        .await
        .expect("compile duplicate call_id with strip_old_tool_calls");

    let strip_wire = strip_compiled.to_openai_messages().expect("strip wire");
    assert!(
        strip_wire
            .iter()
            .all(|m| !m["content"].as_str().unwrap_or("").contains("Turn 1")),
        "Turn 1 must be stripped before latest user: {strip_wire:?}"
    );
    let strip_calls: Vec<&Value> = strip_wire
        .iter()
        .filter(|m| m["role"] == json!("assistant") && m.get("tool_calls").is_some())
        .collect();
    let strip_tools: Vec<&Value> = strip_wire
        .iter()
        .filter(|m| m["role"] == json!("tool"))
        .collect();
    assert_eq!(strip_calls.len(), 1);
    assert_eq!(strip_tools.len(), 1);
    assert_eq!(strip_calls[0]["tool_calls"][0]["id"], json!("call_1"));
    assert_eq!(strip_tools[0]["tool_call_id"], json!("call_1"));
    assert_eq!(strip_tools[0]["content"], json!("Turn 2 result"));
}

#[tokio::test]
async fn p2_03_standalone_timed_world_info_state_load_and_commit() {
    use tt_application::services::agent_identity::workspace_id_for_stable_chat_id;
    use tt_domain::models::chat_state::TimedWorldInfoState;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let char_name = "TimedAlice";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;

    // 1. Empty persisted chat returns Ok(None) (strictly read-only, no floor to bind).
    let empty_file = "timed_empty.jsonl";
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        char_name,
        empty_file,
        "integrity-timed-empty",
        vec![],
    )
    .await;
    let empty_ref = AgentChatRef::Character {
        character_id: char_name.to_string(),
        file_name: empty_file.to_string(),
    };
    let empty_ctx = fixture
        .context_compiler
        .load_chat_timed_world_info_state(&empty_ref, None)
        .await
        .expect("load empty chat timed WI state");
    assert!(
        empty_ctx.is_none(),
        "empty persisted chat must return None for standalone timed WI state"
    );

    // 2. Non-empty persisted chat resolves integrity automatically, skips no-op commits,
    //    and persists sticky/cooldown updates when changed.
    let chat_file = "timed_active.jsonl";
    let integrity = "integrity-timed-active";
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        char_name,
        chat_file,
        integrity,
        vec![ChatMessage::user("Traveler", "Activate lore")],
    )
    .await;
    let chat_ref = AgentChatRef::Character {
        character_id: char_name.to_string(),
        file_name: chat_file.to_string(),
    };
    let ws = workspace_id_for_stable_chat_id(&chat_ref, integrity).expect("ws");

    let initial_ctx = fixture
        .context_compiler
        .load_chat_timed_world_info_state(&chat_ref, None)
        .await
        .expect("load active chat timed WI state")
        .expect("non-empty chat returns StandaloneTimedWorldInfoContext");
    assert_eq!(initial_ctx.stable_chat_id, integrity);
    assert_eq!(initial_ctx.binding.message_index, 0);
    assert!(initial_ctx.binding.bind_chat_state_pointer);
    assert_eq!(
        initial_ctx
            .effective_state
            .scene_working_set
            .timed_world_info,
        TimedWorldInfoState::default()
    );

    // Unchanged timed state -> returns Ok((false, None)) with zero SQLite commits.
    let (no_op, no_op_rev) = fixture
        .context_compiler
        .commit_standalone_timed_world_info(&initial_ctx, TimedWorldInfoState::default())
        .await
        .expect("no-op commit");
    assert!(!no_op);
    assert!(no_op_rev.is_none());
    assert!(
        fixture
            .chat_state_service
            .list_states(&ws)
            .await
            .expect("list states after no-op")
            .is_empty()
    );

    // Mutated sticky/cooldown -> commits and reloads cleanly on next scan.
    let mut updated = TimedWorldInfoState::default();
    updated.sticky.insert("Lore#1".to_string(), 3);
    updated.cooldown.insert("Lore#2".to_string(), 2);
    let (committed, committed_rev) = fixture
        .context_compiler
        .commit_standalone_timed_world_info(&initial_ctx, updated.clone())
        .await
        .expect("commit updated timed WI state");
    assert!(committed);
    assert!(
        committed_rev.is_some_and(|r| r >= 2),
        "committing timed WI state must return updated chats.revision, got {committed_rev:?}"
    );

    let reloaded = fixture
        .context_compiler
        .load_chat_timed_world_info_state(&chat_ref, None)
        .await
        .expect("reload timed WI state")
        .expect("reloaded context present");
    assert_eq!(
        reloaded.effective_state.scene_working_set.timed_world_info,
        updated
    );
    assert_eq!(
        fixture
            .chat_state_service
            .list_states(&ws)
            .await
            .expect("list states after commit")
            .len(),
        1
    );
}
