use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::super::*;
use super::support::*;
use tt_adapter_llm_http::ProviderWirePayloadBuilder;
use tt_adapter_storage_core::{SqlitePromptCacheRepository, SqliteScriptRepository};
use tt_application::dto::generation_stream_dto::GenerationStreamEventDto;
use tt_application::services::chat_commit_service::ChatCommitService;
use tt_application::services::chat_completion_service::ChatCompletionService;
use tt_application::services::generation_runtime::GenerationRuntime;
use tt_application::services::tavern_helper_service::TavernHelperService;
use tt_contracts::tavern_helper::{
    TavernChatContextDto, TavernChatMessagePatchDto, TavernChatMessagesOptionsDto,
    TavernCreateChatMessageDto, TavernFormatRegexRequestDto, TavernGenerateConfigDto,
    TavernLorebookEntryFilterDto, TavernRegexQueryDto, TavernVariableOptionDto,
    TavernVariableScopeDto,
};
use tt_domain::models::chat::ChatMessage;
use tt_domain::models::regex_script::{RegexScript, RegexScriptScope};
use tt_domain::models::world_info::WorldEntry;
use tt_ports::repositories::settings_repository::SettingsRepository as _;

#[tokio::test]
async fn tavern_helper_variables_lorebook_messages_regex_slash_and_concurrent_stream_stop() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let char_name = "Alice";
    let chat_file = "alice_th.jsonl";
    let book = "HelperBook";
    let preset_name = "HelperPreset";

    save_test_character(&fixture.character_repository, char_name, book, json!({})).await;
    save_test_chat(
        &fixture.chat_repository,
        char_name,
        chat_file,
        vec![ChatMessage::character(char_name, "Initial greeting")],
    )
    .await;
    let preset_doc = JsonDocument::from_serialize(&json!({
        "prompts": [
            { "identifier": "main", "role": "system", "content": "Helper test", "enabled": true },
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
        .save_preset(preset_name, &PresetType::OpenAI, preset_doc)
        .await
        .expect("save preset");

    let secret_repo = Arc::new(SqliteSecretRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    save_openai_secret(&secret_repo, "sk-helper-test").await;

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
        Arc::clone(&generation_runtime),
        ios_policy,
    ));
    let chat_history_coordinator = Arc::new(ChatHistoryCoordinator::new(
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    ));
    let chat_commit_service = Arc::new(
        ChatCommitService::new(fixture.chat_repository.clone(), chat_history_coordinator)
            .with_host_scope_coordinator(fixture.host_scope_coordinator.clone()),
    );

    let th = TavernHelperService::new(
        fixture.chat_state_service.clone(),
        fixture.world_info_engine.clone(),
        fixture.world_info_repository.clone(),
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
        chat_commit_service,
        fixture.character_repository.clone(),
        fixture.preset_repository.clone(),
        Arc::new(SqliteScriptRepository::new(Arc::clone(
            &fixture.sqlite_library,
        ))),
        fixture.settings_repository.clone(),
        fixture.regex_service.clone(),
        fixture.context_compiler.clone(),
        chat_completion_service,
        Arc::clone(&generation_runtime),
        fixture.llm_connection_service.clone(),
    )
    .with_host_scope_coordinator(fixture.host_scope_coordinator.clone())
    .with_compiled_turn_coordinator(fixture.compiled_turn_coordinator.clone());

    let ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: char_name.to_string(),
            file_name: chat_file.to_string(),
        }),
        stable_chat_id: Some("stable-th-1".to_string()),
        character_name: Some(char_name.to_string()),
        user_name: Some("Player".to_string()),
        preset_name: Some(preset_name.to_string()),
        message_id: Some(0),
        swipe_id: Some(0),
        ..Default::default()
    };

    // 1. Variables (chat + nested dot-path delete).
    let mut chat_vars = Map::new();
    chat_vars.insert("stats".to_string(), json!({ "hp": 100, "mp": 40 }));
    let res = th
        .insert_or_assign_variables(
            &ctx,
            chat_vars,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                ..Default::default()
            },
        )
        .await
        .expect("insert chat vars");
    assert!(res.state_id.is_some());
    assert_eq!(res.variables["stats"]["hp"], json!(100));

    let after_del = th
        .delete_variable(
            &ctx,
            "stats.mp",
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                ..Default::default()
            },
        )
        .await
        .expect("delete nested variable");
    assert!(after_del.variables["stats"].get("mp").is_none());
    assert_eq!(after_del.variables["stats"]["hp"], json!(100));

    // 2. Lossless single-entry WorldInfo CRUD.
    let mut entry = WorldEntry::new_default(book, 0, 0);
    entry.comment = "Sword Spec".to_string();
    entry.keys = vec!["sword".to_string()];
    entry.content = "Silver blade".to_string();
    let created_entries = th
        .create_lorebook_entries(book, vec![entry.into()])
        .await
        .expect("create lorebook entry");
    assert_eq!(created_entries.len(), 1);
    let uid = created_entries[0].uid;

    let fetched = th
        .get_lorebook_entries(
            book,
            Some(&TavernLorebookEntryFilterDto {
                uids: Some(vec![uid]),
                ..Default::default()
            }),
        )
        .await
        .expect("get lorebook entry");
    assert_eq!(fetched.len(), 1);
    assert_eq!(fetched[0].content, "Silver blade");

    let mut updated_entry = fetched[0].clone();
    updated_entry.content = "Enchanted silver blade".to_string();
    th.set_lorebook_entries(book, vec![updated_entry.into()])
        .await
        .expect("set lorebook entry");
    assert_eq!(
        th.get_lorebook_entries(book, None).await.unwrap()[0].content,
        "Enchanted silver blade"
    );

    // 3. Chat messages CRUD.
    let added = th
        .create_chat_messages(
            &ctx,
            vec![TavernCreateChatMessageDto {
                role: "user".to_string(),
                name: Some("Player".to_string()),
                message: "Draw the sword".to_string(),
                is_hidden: false,
                insert_at: None,
                extra: None,
            }],
        )
        .await
        .expect("create chat message");
    assert_eq!(added.len(), 1);
    assert_eq!(th.get_last_message_id(&ctx).await.unwrap(), 1);

    th.set_chat_messages(
        &ctx,
        vec![TavernChatMessagePatchDto {
            message_id: 1,
            message: Some("Draw the enchanted sword".to_string()),
            name: None,
            role: None,
            is_hidden: None,
            swipe_id: None,
            swipes: None,
            extra: None,
        }],
    )
    .await
    .expect("patch chat message");
    let msgs = th
        .get_chat_messages(&ctx, "0-1", &TavernChatMessagesOptionsDto::default())
        .await
        .expect("get chat messages");
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[1].message, "Draw the enchanted sword");

    // 4. 3-Layer Regex execution order: Global -> Preset -> Scoped.
    let mk_regex = |id: &str, find: &str, replace: &str| RegexScript {
        id: id.to_string(),
        script_name: id.to_string(),
        find_regex: find.to_string(),
        replace_string: replace.to_string(),
        trim_strings: Vec::new(),
        placement: vec![2],
        disabled: false,
        markdown_only: true,
        prompt_only: false,
        run_on_edit: false,
        substitute_regex: 0,
        min_depth: None,
        max_depth: None,
        extra: Map::new(),
    };
    th.replace_tavern_regexes(
        &ctx,
        RegexScriptScope::Global,
        vec![mk_regex("g1", "foo", "bar")],
    )
    .await
    .expect("set global regex");
    th.replace_tavern_regexes(
        &ctx,
        RegexScriptScope::Preset,
        vec![mk_regex("p1", "bar", "baz")],
    )
    .await
    .expect("set preset regex");
    th.replace_tavern_regexes(
        &ctx,
        RegexScriptScope::Scoped,
        vec![mk_regex("s1", "baz", "QUX")],
    )
    .await
    .expect("set scoped regex");

    let all_regexes = th
        .get_tavern_regexes(&ctx, &TavernRegexQueryDto::default())
        .await
        .expect("get regexes");
    assert_eq!(all_regexes.len(), 3);
    let formatted = th
        .format_as_tavern_regexed_string(
            &ctx,
            &TavernFormatRegexRequestDto {
                text: "foo".to_string(),
                placement: 2,
                is_markdown: true,
                is_prompt: false,
                is_edit: false,
                depth: Some(0),
            },
        )
        .await
        .expect("format regex");
    assert_eq!(
        formatted, "QUX",
        "regex layers must chain Global -> Preset -> Scoped"
    );

    // 5. High-frequency triggerSlash subset & fail-fast on unsupported commands/closures.
    let pipe_res = th
        .trigger_slash(
            &ctx,
            "/setvar key=gold 10 | /addvar key=gold 5 | /getvar gold | /echo Gold={{pipe}}",
        )
        .await
        .expect("triggerSlash pipeline");
    assert_eq!(pipe_res.pipe, "Gold=15");
    assert_eq!(pipe_res.echoes, vec!["Gold=15"]);
    assert!(pipe_res.mutated_variables);

    let unsupported_cmd = th.trigger_slash(&ctx, "/bg castle.png").await;
    assert!(
        matches!(&unsupported_cmd, Err(ApplicationError::ValidationError(msg)) if msg.contains("Unsupported")),
        "unsupported slash command must fail fast with Unsupported error, got: {unsupported_cmd:?}"
    );
    let unsupported_closure = th.trigger_slash(&ctx, "{: /echo hi :}").await;
    assert!(
        matches!(&unsupported_closure, Err(ApplicationError::ValidationError(msg)) if msg.contains("Unsupported")),
        "unsupported STscript closure must fail fast with Unsupported error, got: {unsupported_closure:?}"
    );

    // 6. Concurrent streaming generation + immediate stopGenerationById / stopAllGeneration.
    let ctrl_a = recording_repo.register_stream_control("STREAM_MARKER_A");
    let ctrl_b = recording_repo.register_stream_control("STREAM_MARKER_B");

    let started_a = th
        .generate(
            &ctx,
            TavernGenerateConfigDto {
                generation_id: Some("gen_a".to_string()),
                user_input: Some("STREAM_MARKER_A".to_string()),
                should_stream: true,
                model_id: Some("gpt-4o".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("start concurrent stream A");
    let started_b = th
        .generate(
            &ctx,
            TavernGenerateConfigDto {
                generation_id: Some("gen_b".to_string()),
                user_input: Some("STREAM_MARKER_B".to_string()),
                should_stream: true,
                model_id: Some("gpt-4o".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("start concurrent stream B");
    assert!(started_a.streaming && started_b.streaming);

    tokio::time::timeout(Duration::from_secs(5), ctrl_a.wait_started())
        .await
        .expect("stream A started");
    tokio::time::timeout(Duration::from_secs(5), ctrl_b.wait_started())
        .await
        .expect("stream B started");

    ctrl_a.release_first.notify_waiters();
    let stream_a_id = started_a.stream_id.expect("stream_a id");
    let batch = generation_runtime
        .read_stream(&stream_a_id, 0)
        .await
        .expect("read stream A token");
    assert!(
        batch.events.iter().any(|e| matches!(
            e,
            GenerationStreamEventDto::Chunk { data, .. } if data.contains("chunk-1")
        )),
        "expected streamed chunk-1 from stream A: {:?}",
        batch.events
    );

    let stopped_a = th.stop_generation_by_id("gen_a").await.expect("stop gen_a");
    assert_eq!(stopped_a.stopped_ids, vec!["gen_a".to_string()]);
    tokio::time::timeout(Duration::from_secs(5), ctrl_a.wait_cancelled())
        .await
        .expect("stream A cancelled deterministically");
    assert!(
        !ctrl_b.cancelled.load(Ordering::SeqCst),
        "stopping gen_a must not cancel independent concurrent stream gen_b"
    );

    let stopped_all = th.stop_all_generation().await.expect("stop all");
    assert!(stopped_all.stopped_ids.contains(&"gen_b".to_string()));
    tokio::time::timeout(Duration::from_secs(5), ctrl_b.wait_cancelled())
        .await
        .expect("stream B cancelled deterministically");
}

#[tokio::test]
async fn tavern_helper_prepared_generation_commits_atomically_and_detects_concurrent_conflicts() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));
    let secret_repo = Arc::new(SqliteSecretRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    save_openai_secret(&secret_repo, "sk-prep-gen-test").await;

    let char_name = "PreparedGenHero";
    let chat_file = "prep_gen.jsonl";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        char_name,
        chat_file,
        "integrity-prep-gen",
        vec![
            ChatMessage::user("User", "Start"),
            ChatMessage::character(char_name, "Reply"),
        ],
    )
    .await;

    let chat_ref = AgentChatRef::Character {
        character_id: char_name.to_string(),
        file_name: chat_file.to_string(),
    };
    let live_ctx = TavernChatContextDto {
        chat_ref: Some(chat_ref.clone()),
        stable_chat_id: Some("integrity-prep-gen".to_string()),
        character_id: Some(char_name.to_string()),
        character_name: Some(char_name.to_string()),
        message_id: Some(1),
        swipe_id: Some(0),
        ..Default::default()
    };

    // P1-R2-13: prepare_generate does NOT commit mutations before authorization;
    // commit_and_execute_prepared_generation commits them, advances revision, and returns committed_scopes.
    let initial_rev = th
        .get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .revision;
    let prepared_gen = th
        .prepare_generate(
            &live_ctx,
            TavernGenerateConfigDto {
                inline_preset: Some(json!({
                    "prompts": [{ "identifier": "main", "content": "<% setvar('prep_flag', 'committed'); %>Hi" }],
                    "openai_max_context": 8192,
                    "openai_max_tokens": 256,
                })),
                ..Default::default()
            },
        )
        .await
        .expect("prepare_generate compiles without premature commit");
    let before_commit = th
        .get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        before_commit.variables.get("prep_flag").is_none(),
        "prepare_generate must not commit side effects before endpoint authorization"
    );
    let gen_result = th
        .commit_and_execute_prepared_generation(prepared_gen)
        .await
        .expect("commit_and_execute_prepared_generation commits mutations");
    assert!(
        gen_result
            .committed_scopes
            .iter()
            .any(|s| s.scope == "chat" && s.variables.get("prep_flag") == Some(&json!("committed")))
    );
    let after_prep = th
        .get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        after_prep.variables.get("prep_flag"),
        Some(&json!("committed"))
    );
    assert!(after_prep.revision > initial_rev);

    // P1-R4-06: Concurrent chat write between prepare_generate and commit_and_execute fails with Conflict.
    let prepared_stale = th
        .prepare_generate(
            &live_ctx,
            TavernGenerateConfigDto {
                inline_preset: Some(json!({
                    "prompts": [{ "identifier": "main", "content": "<% setvar('gen_k', 'stale'); %>Hi" }],
                    "openai_max_context": 8192,
                    "openai_max_tokens": 256,
                })),
                ..Default::default()
            },
        )
        .await
        .expect("prepare_generate");
    th.replace_variables(
        &live_ctx,
        serde_json::from_value(json!({ "concurrent": "winner" })).unwrap(),
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Chat,
            ..Default::default()
        },
    )
    .await
    .expect("concurrent chat write while auth pending");
    let conflict_err = th
        .commit_and_execute_prepared_generation(prepared_stale)
        .await
        .expect_err("commit after concurrent chat mutation must fail with Conflict");
    assert!(matches!(conflict_err, ApplicationError::Conflict(_)));
    let after_conflict = th
        .get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        after_conflict.variables.get("concurrent"),
        Some(&json!("winner"))
    );
    assert!(after_conflict.variables.get("gen_k").is_none());

    // P1-R5-05A: Without explicit `stableChatId`, `prepare_generate` and `replace_variables` resolve
    // the exact same `chat_metadata.integrity` identity and detect concurrent conflicts identically.
    let no_stable_ctx = TavernChatContextDto {
        chat_ref: Some(chat_ref),
        stable_chat_id: None,
        character_id: Some(char_name.to_string()),
        character_name: Some(char_name.to_string()),
        ..Default::default()
    };
    let prepared_no_stable = th
        .prepare_generate(
            &no_stable_ctx,
            TavernGenerateConfigDto {
                inline_preset: Some(json!({
                    "prompts": [{ "identifier": "main", "content": "<% setvar('chat_turn', 1); %>Continue" }],
                    "openai_max_context": 8192,
                    "openai_max_tokens": 256,
                })),
                ..Default::default()
            },
        )
        .await
        .expect("prepare_generate without explicit stableChatId");
    let mut concurrent_chat_vars = Map::new();
    concurrent_chat_vars.insert("chat_turn".to_string(), json!(999));
    let chat_write_res = th
        .replace_variables(
            &no_stable_ctx,
            concurrent_chat_vars,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(chat_write_res.scope_key, "chat:integrity-prep-gen");
    let no_stable_conflict = th
        .commit_and_execute_prepared_generation(prepared_no_stable)
        .await
        .expect_err(
            "stale prepared generation MUST conflict when concurrent write omitted stableChatId",
        );
    assert!(matches!(no_stable_conflict, ApplicationError::Conflict(_)));
}

#[tokio::test]
async fn tavern_helper_trigger_slash_authorizer_and_chained_settings_transitions() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));
    let secret_repo = Arc::new(SqliteSecretRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    save_openai_secret(&secret_repo, "sk-slash-auth").await;

    let char_name = "SlashAuthHero";
    let chat_file = "slash_auth.jsonl";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        char_name,
        chat_file,
        "stable-slash-auth",
        vec![
            ChatMessage::user("User", "Floor 0 user"),
            ChatMessage::character(char_name, "Tail reply"),
        ],
    )
    .await;

    let live_ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: char_name.to_string(),
            file_name: chat_file.to_string(),
        }),
        stable_chat_id: Some("stable-slash-auth".to_string()),
        character_id: Some(char_name.to_string()),
        character_name: Some(char_name.to_string()),
        message_id: Some(1),
        swipe_id: Some(0),
        ..Default::default()
    };

    // P1-R3-11: trigger_slash on historical floor returns authoritative committed_scopes + settings transition.
    let floor0_ctx = TavernChatContextDto {
        message_id: Some(0),
        swipe_id: Some(0),
        ..live_ctx.clone()
    };
    let slash_res = th
        .trigger_slash(
            &floor0_ctx,
            "/setvar key=floor_var ok | /setglobalvar key=g_slash 7",
        )
        .await
        .expect("trigger_slash historical floor + global");
    assert!(slash_res.committed_scopes.iter().any(|s| s.scope == "chat"
        && s.scope_key == "chat:stable-slash-auth:floor:0:0"
        && s.revision > 1));
    assert!(
        slash_res
            .committed_scopes
            .iter()
            .any(|s| s.scope == "global"
                && s.scope_key == "global"
                && s.variables.get("g_slash") == Some(&json!(7)))
    );
    assert!(slash_res.settings_revision_transition.is_some());

    // P1-R4-08 (Slash): Multi `/setglobalvar` pipeline returns chained 2-step transitions & contiguous net A->C.
    let baseline_settings_rev = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap()
        .revision;
    let multi_slash = th
        .trigger_slash(&live_ctx, "/setglobalvar key=x 1 | /setglobalvar key=y 2")
        .await
        .expect("multi global var slash");
    assert_eq!(multi_slash.settings_revision_transitions.len(), 2);
    assert_eq!(
        multi_slash.settings_revision_transitions[0].previous,
        baseline_settings_rev
    );
    assert_eq!(
        multi_slash.settings_revision_transitions[0].current,
        multi_slash.settings_revision_transitions[1].previous
    );
    let merged = multi_slash
        .settings_revision_transition
        .expect("merged net transition");
    assert_eq!(merged.previous, baseline_settings_rev);
    assert_eq!(
        merged.current,
        multi_slash.settings_revision_transitions[1].current
    );

    // P1-R4-11: `/gen` and `/genraw` authorizers both receive the exact prepared generation DTO
    // and abort cleanly on denial.
    let mut saw_gen_prompt = false;
    let gen_denied = th
        .trigger_slash_with_authorizer(&live_ctx, "/gen Write a poem", |dto| {
            let has_user_input = dto
                .payload
                .get("messages")
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().any(|m| m.to_string().contains("Write a poem")));
            saw_gen_prompt = has_user_input;
            async {
                Err(ApplicationError::ValidationError(
                    "User denied endpoint access".to_string(),
                ))
            }
        })
        .await;
    assert!(gen_denied.is_err());
    assert!(
        saw_gen_prompt,
        "/gen authorizer must receive the exact prepared generation DTO"
    );

    let mut saw_genraw_prompt = false;
    let genraw_denied = th
        .trigger_slash_with_authorizer(&live_ctx, "/genraw Raw prompt check", |dto| {
            let has_raw_prompt = dto
                .payload
                .get("messages")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .any(|m| m.to_string().contains("Raw prompt check"))
                });
            saw_genraw_prompt = has_raw_prompt;
            async {
                Err(ApplicationError::ValidationError(
                    "User denied /genraw endpoint access".to_string(),
                ))
            }
        })
        .await;
    assert!(genraw_denied.is_err());
    assert!(
        saw_genraw_prompt,
        "/genraw authorizer must receive the exact prepared generation DTO"
    );
}
