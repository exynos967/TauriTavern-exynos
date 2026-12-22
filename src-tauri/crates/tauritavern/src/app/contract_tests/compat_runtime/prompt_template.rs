use std::sync::Arc;

use serde_json::{Map, Value, json};
use tokio::sync::watch;

use super::super::*;
use super::support::*;
use tt_application::services::chat_commit_service::ChatCommitService;
use tt_application::services::prompt_template_service::TemplateSessionInit;
use tt_contracts::prompt_template::{
    OutputSideEffectRequestDto, PromptTemplatePreviewRequestDto, TemplateEvalMode,
};
use tt_contracts::tavern_helper::{
    TavernChatContextDto, TavernVariableOptionDto, TavernVariableScopeDto,
};
use tt_domain::macro_engine::MacroEngine;
use tt_domain::models::chat::ChatMessage;
use tt_domain::models::chat_state::{ChatStateVersion, SceneWorkingSet, set_message_vars};
use tt_domain::models::settings::revision::{GlobalVariableOp, GlobalVariablesUpdate};
use tt_domain::models::world_info::WorldEntry;
use tt_ports::repositories::chat_commit_repository::ChatCommitOperation;
use tt_ports::repositories::chat_state_repository::AtomicOutputSideEffectCommit;
use tt_ports::repositories::settings_repository::SettingsRepository;

#[tokio::test]
async fn prompt_template_five_scopes_readonly_preview_and_single_commit_idempotency() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let book = "Chronicle";
    let char_name = "Alice";
    let chat_file = "alice_tpl.jsonl";
    let stable_chat_id = "stable-alice-tpl";

    save_test_character(
        &fixture.character_repository,
        char_name,
        book,
        json!({ "hp": 100, "mana": 50 }),
    )
    .await;

    let mut init_entry = WorldEntry::new_default(book, 1, 0);
    init_entry.comment = "[initvar]".to_string();
    init_entry.content = r#"{"gold": 25}"#.to_string();
    let mut lore_entry = WorldEntry::new_default(book, 2, 1);
    lore_entry.comment = "Vault Lore".to_string();
    lore_entry.keys = vec!["vault".to_string()];
    lore_entry.content = "Secrets of the Vault".to_string();
    fixture
        .world_info_engine
        .upsert_entries_batch(book, vec![init_entry, lore_entry])
        .await
        .expect("seed world book");

    let mut global_vars = Map::new();
    global_vars.insert("world_day".to_string(), json!(7));
    fixture
        .chat_state_service
        .set_global_variables(global_vars)
        .await
        .expect("seed global vars");

    let mut msg0_val =
        serde_json::to_value(ChatMessage::character(char_name, "Opening line")).expect("msg val");
    let mut msg_vars = Map::new();
    msg_vars.insert("mood".to_string(), json!("calm"));
    set_message_vars(&mut msg0_val, msg_vars);
    let msg0: ChatMessage = serde_json::from_value(msg0_val).expect("msg roundtrip");
    save_test_chat(&fixture.chat_repository, char_name, chat_file, vec![msg0]).await;

    let template = concat!(
        "<% setvar('tmp', 99, { scope: 'cache' }); ",
        "setvar('hp', 80); ",
        "setvar('world_day', 8, { scope: 'global' }); %>",
        "@INJECT(id=dyn_rule, role=system, priority=10) Dynamic note\n",
        "@INJECT(id=static_rule, static=true, priority=5) Static note\n",
        "day=<%- getvar('world_day', { scope: 'global' }) %>|",
        "hp=<%- getvar('hp') %>|",
        "init_hp=<%- getvar('hp', { scope: 'initial' }) %>|",
        "gold=<%- getvar('gold') %>|",
        "mood=<%- getmessagevar('mood') %>|",
        "tmp=<%- getvar('tmp', { scope: 'cache' }) %>|",
        "wi=<%- getwi('Chronicle', 'Vault Lore') %>|",
        "char=<%- getchar('name') %>|",
        "pair=<%- subst('{{user}}/{{char}}') %>"
    );

    let preview = fixture
        .prompt_template_service
        .preview_template(PromptTemplatePreviewRequestDto {
            template: template.to_string(),
            source_label: Some("preview:test".to_string()),
            character_name: Some(char_name.to_string()),
            chat_file: Some(chat_file.to_string()),
            group_id: None,
            stable_chat_id: Some(stable_chat_id.to_string()),
            user_name: Some("Traveler".to_string()),
            preset_name: None,
            message_index: Some(0),
            active_world_books: vec![book.to_string()],
        })
        .await
        .expect("preview_template succeeds");

    assert!(
        preview.errors.is_empty(),
        "unexpected errors: {:?}",
        preview.errors
    );
    assert!(
        preview.rendered.contains(
            "day=8|hp=80|init_hp=100|gold=25|mood=calm|tmp=99|wi=Secrets of the Vault|char=Alice|pair=Traveler/Alice"
        ),
        "rendered mismatch: {}",
        preview.rendered
    );
    assert!(
        preview
            .mutations
            .iter()
            .any(|m| m.scope == "local" && m.key == "hp"),
        "expected local hp mutation preview: {:?}",
        preview.mutations
    );
    assert!(
        preview
            .mutations
            .iter()
            .any(|m| m.scope == "global" && m.key == "world_day"),
        "expected global world_day mutation preview: {:?}",
        preview.mutations
    );
    assert_eq!(preview.injects.len(), 2, "expected two @INJECT directives");

    // ReadOnlyPreview MUST leave SQLite completely untouched (zero dirty writes).
    let persisted_global = fixture
        .chat_state_service
        .get_global_variables()
        .await
        .expect("read global vars");
    assert_eq!(
        persisted_global.get("world_day"),
        Some(&json!(7)),
        "ReadOnlyPreview mutated persisted global variables!"
    );
    let loaded_chat = fixture
        .chat_repository
        .get_chat(char_name, chat_file)
        .await
        .expect("load chat");
    let raw_messages: Vec<Value> = loaded_chat
        .messages
        .iter()
        .map(|m| serde_json::to_value(m).expect("serialize msg"))
        .collect();
    let effective = fixture
        .chat_state_service
        .resolve_effective_state(stable_chat_id, &raw_messages, Some(0), None)
        .await
        .expect("resolve state");
    assert!(
        effective.state_id.is_empty(),
        "ReadOnlyPreview unexpectedly created a persisted state version: {}",
        effective.state_id
    );

    // AI output side-effect atomic single-commit idempotency under concurrency (local + global).
    let mut output_req = default_output_side_effect_request(
        char_name,
        chat_file,
        stable_chat_id,
        0,
        "<% setvar('hp', 77); addvar('score', 5); addvar('world_day', 1, { scope: 'global' }); %>Done",
    );
    output_req.active_character_id = None;
    output_req.active_character_name = None;
    output_req.user_name = Some("Traveler".to_string());
    output_req.active_world_books = vec![book.to_string()];

    let (res_a, res_b) = tokio::join!(
        fixture
            .prompt_template_service
            .apply_output_side_effects(output_req.clone()),
        fixture
            .prompt_template_service
            .apply_output_side_effects(output_req.clone()),
    );
    let res_a = res_a.expect("concurrent side effect A");
    let res_b = res_b.expect("concurrent side effect B");
    assert_ne!(
        res_a.applied, res_b.applied,
        "exactly one concurrent caller must commit the side effect"
    );
    let first = if res_a.applied { res_a } else { res_b };
    assert!(first.state_id.is_some());
    assert_eq!(first.next_variables.get("hp"), Some(&json!(77)));
    assert_eq!(first.next_variables.get("score"), Some(&json!(5)));
    assert_eq!(first.rendered_text, "Done");

    let global_after_first = fixture
        .chat_state_service
        .get_global_variables()
        .await
        .expect("read global vars after atomic commit");
    assert_eq!(global_after_first.get("world_day"), Some(&json!(8)));

    // Re-running with same (chat_id, msg_idx, swipe_id, content_sha256) must be a strict no-op.
    let mut second_req = output_req.clone();
    second_req.parent_state_id = first.state_id.clone();
    let second = fixture
        .prompt_template_service
        .apply_output_side_effects(second_req)
        .await
        .expect("second duplicate side effect call");
    assert!(
        !second.applied,
        "duplicate output must not re-apply side effects"
    );
    assert_eq!(second.idempotency_key, first.idempotency_key);
    assert_eq!(second.next_variables.get("score"), Some(&json!(5)));
    let global_after_dup = fixture
        .chat_state_service
        .get_global_variables()
        .await
        .expect("read global vars after duplicate");
    assert_eq!(global_after_dup.get("world_day"), Some(&json!(8)));

    // Transaction rollback check: colliding state_id rolls back global variables too.
    let rollback_ws = "ws_atomic_rollback_test";
    let mut seed_version =
        ChatStateVersion::empty_root(rollback_ws, chrono::Utc::now().timestamp_millis());
    seed_version.state_id = "existing-state-id".to_string();
    fixture
        .agent_repository
        .commit_state(seed_version)
        .await
        .expect("seed existing state for collision rollback test");

    let mut poisoned_version =
        ChatStateVersion::empty_root(rollback_ws, chrono::Utc::now().timestamp_millis());
    poisoned_version.state_id = "existing-state-id".to_string();
    poisoned_version
        .variables
        .insert("poison".to_string(), json!(true));
    let rollback_err = fixture
        .agent_repository
        .commit_output_side_effect_atomic(AtomicOutputSideEffectCommit {
            workspace_key: rollback_ws.to_string(),
            idempotency_key: "forced-rollback-key".to_string(),
            version: poisoned_version,
            binding: None,
            global_variables_update: Some(GlobalVariablesUpdate::ReplaceAll(Map::from_iter([(
                "world_day".into(),
                json!(999),
            )]))),
            pending_aux_json: None,
        })
        .await
        .expect_err("colliding state_id must fail atomic commit");
    assert!(!rollback_err.to_string().is_empty());
    let global_after_rollback = fixture
        .chat_state_service
        .get_global_variables()
        .await
        .expect("read global vars after rollback");
    assert_eq!(
        global_after_rollback.get("world_day"),
        Some(&json!(8)),
        "global variable write must roll back when branch state commit fails"
    );
    assert!(
        fixture
            .chat_state_service
            .get_output_side_effect_state(rollback_ws, "forced-rollback-key")
            .await
            .expect("check rolled-back idempotency key")
            .is_none(),
        "idempotency key must not be persisted when transaction rolls back"
    );

    // Different swipe_id on the same message creates a distinct idempotency key and applies once.
    let settings_before_swipe1 = fixture
        .settings_repository
        .load_user_settings()
        .await
        .expect("load settings rev before swipe 1");
    let rev_before_swipe1 = settings_before_swipe1.revision;
    let core_hash_before_swipe1 = settings_before_swipe1.section_hashes.get("core").cloned();
    let mut swipe1_req = output_req;
    swipe1_req.swipe_id = 1;
    swipe1_req.parent_state_id = first.state_id.clone();
    let swipe1 = fixture
        .prompt_template_service
        .apply_output_side_effects(swipe1_req)
        .await
        .expect("swipe 1 side effect");
    assert!(swipe1.applied, "new swipe_id must apply side effects");
    assert_ne!(swipe1.idempotency_key, first.idempotency_key);
    assert_eq!(swipe1.next_variables.get("score"), Some(&json!(10)));
    let swipe1_rev = swipe1
        .settings_revision_transition
        .as_ref()
        .expect("global variable mutation must return settings revision transition");
    assert_eq!(swipe1_rev.previous, rev_before_swipe1);
    assert_eq!(
        swipe1_rev.current, rev_before_swipe1,
        "decoupled global variable write must keep settings_sections revision invariant"
    );
    let settings_after_swipe1 = fixture
        .settings_repository
        .load_user_settings()
        .await
        .expect("load settings rev after swipe 1");
    let rev_after_swipe1 = settings_after_swipe1.revision;
    assert_eq!(swipe1_rev.current, rev_after_swipe1);
    assert_eq!(
        settings_after_swipe1.section_hashes.get("core").cloned(),
        core_hash_before_swipe1
    );
    let global_after_swipe1 = fixture
        .chat_state_service
        .get_global_variables()
        .await
        .expect("read global vars after swipe 1");
    assert_eq!(global_after_swipe1.get("world_day"), Some(&json!(9)));
    assert_eq!(
        read_decoupled_global_variables(&fixture.sqlite_library)
            .await
            .get("world_day"),
        Some(&json!(9))
    );

    // Atomic compiled-context commit persists both branch state and decoupled globals in one transaction.
    let mut compiled_vars = Map::new();
    compiled_vars.insert("turn_flag".to_string(), json!("committed"));
    let mut compiled_globals = global_after_swipe1.clone();
    compiled_globals.insert("world_day".to_string(), json!(10));
    let committed_outcome = fixture
        .chat_state_service
        .commit_compiled_context_state(
            None,
            &ChatStateVersion::empty_root(rollback_ws, chrono::Utc::now().timestamp_millis()),
            compiled_vars,
            SceneWorkingSet::default(),
            Some(GlobalVariablesUpdate::ReplaceAll(compiled_globals)),
        )
        .await
        .expect("atomic compiled context state commit");
    let committed_rev = committed_outcome
        .settings_revision_transition
        .as_ref()
        .expect("compiled context global write must return settings revision transition");
    assert_eq!(committed_rev.previous, rev_after_swipe1);
    assert_eq!(
        committed_rev.current, rev_after_swipe1,
        "decoupled global variable write must keep settings_sections revision invariant"
    );
    let settings_after_compiled = fixture
        .settings_repository
        .load_user_settings()
        .await
        .expect("load settings rev after compiled commit");
    assert_eq!(committed_rev.current, settings_after_compiled.revision);
    assert_eq!(
        settings_after_compiled.section_hashes.get("core").cloned(),
        core_hash_before_swipe1
    );
    let committed = committed_outcome
        .state
        .expect("branch state version created");
    assert_eq!(
        committed.variables.get("turn_flag"),
        Some(&json!("committed"))
    );
    assert_eq!(
        fixture
            .chat_state_service
            .get_global_variables()
            .await
            .unwrap()
            .get("world_day"),
        Some(&json!(10))
    );
    assert_eq!(
        read_decoupled_global_variables(&fixture.sqlite_library)
            .await
            .get("world_day"),
        Some(&json!(10))
    );
    assert_core_section_excludes_global_variables(&fixture.sqlite_library).await;
}

#[tokio::test]
async fn agent_output_side_effect_failure_halts_in_partial_success_with_exact_swipe_and_group_lookup()
 {
    let temp = tempfile::tempdir().expect("tempdir");
    let responses = vec![
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Writing and committing reply.",
                    "tool_calls": [
                        {
                            "id": "call_write_broken_ejs",
                            "type": "function",
                            "function": {
                                "name": "workspace_write_file",
                                "arguments": "{\"path\":\"output/main.md\",\"content\":\"<% throw new Error('template_boom'); %>Committed draft\"}"
                            }
                        },
                        {
                            "id": "call_commit_broken_ejs",
                            "type": "function",
                            "function": {
                                "name": "workspace_commit",
                                "arguments": "{}"
                            }
                        }
                    ]
                }
            }]
        }),
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_finish_never_reached",
                        "type": "function",
                        "function": {
                            "name": "workspace_finish",
                            "arguments": "{}"
                        }
                    }]
                }
            }]
        }),
    ];
    let fixture = agent_runtime_fixture_with_responses(temp.path(), responses);
    let profile = resolve_contract_profile(&fixture).await;

    let label = "side_effect_fail";
    let file_name = format!("{label}.jsonl");
    let mut msg0 = ChatMessage::character("Alice", "Original swipe 0");
    msg0.additional.insert("swipe_id".to_string(), json!(2));
    msg0.additional.insert(
        "swipes".to_string(),
        json!(["Original swipe 0", "Swipe 1", "Swipe 2"]),
    );
    save_test_chat(&fixture.chat_repository, "Alice", &file_name, vec![msg0]).await;

    let mut run = contract_run(
        "run_side_effect_failure_contract",
        AgentRunPresentation::Foreground,
        &profile,
    );
    run.target = tt_domain::models::agent::AgentRunTarget::Chat(
        tt_domain::models::agent::AgentChatRunTarget {
            stable_chat_id: format!("stable-{label}"),
            chat_ref: AgentChatRef::Character {
                character_id: "Alice".to_string(),
                file_name: file_name.clone(),
            },
            generation_type: "normal".to_string(),
            skill_scope_refs: Default::default(),
            persist_base_state_id: None,
            input_message_count: None,
            presentation: AgentRunPresentation::Foreground,
        },
    );
    fixture
        .agent_repository
        .create_run(&run)
        .await
        .expect("create run");

    let prompt_snapshot = json!({
        "chatCompletionPayload": chat_request(label).payload,
    });
    let (_cancel_sender, mut cancel_receiver) = watch::channel(false);
    let resolver = resolve_chat_commits_until_terminal(
        fixture.service.clone(),
        fixture.agent_repository.clone(),
        run.id.clone(),
        "0",
    );

    let _loop_res = execute_agent_loop_with_host_resolver(
        fixture.service.clone(),
        run.id.clone(),
        prompt_snapshot,
        profile,
        &mut cancel_receiver,
        resolver,
    )
    .await;

    let terminal = fixture
        .agent_repository
        .load_run(&run.id)
        .await
        .expect("load terminal run");
    assert_eq!(
        terminal.status,
        AgentRunStatus::PartialSuccess,
        "output side-effect failure after host commit must halt run in PartialSuccess, not swallow error"
    );
    assert_eq!(
        fixture.model_gateway.requests().await.len(),
        1,
        "agent loop must halt immediately without running round 2 after side-effect failure"
    );

    let events = read_agent_events(&fixture.agent_repository, &run.id).await;
    let se_fail = events
        .iter()
        .find(|e| e.event_type == "output_side_effects_failed")
        .expect("output_side_effects_failed event emitted");
    assert_eq!(se_fail.level, AgentRunEventLevel::Error);
    assert_eq!(se_fail.payload["swipeId"], json!(2));
    assert_eq!(
        se_fail.payload["retryAction"],
        json!("prompt_template_handle:apply_output_side_effects")
    );
    assert!(
        se_fail.payload["message"]
            .as_str()
            .unwrap_or_default()
            .contains("template_boom"),
        "expected root EJS error in event payload: {:?}",
        se_fail.payload
    );
    assert!(
        events.iter().any(|e| e.event_type == "run_partial_success"),
        "expected run_partial_success terminal event"
    );

    // 2. Exact absolute-index raw message lookup on group chats (O(1) by msg_idx).
    let chat_history_coordinator = Arc::new(ChatHistoryCoordinator::new(
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    ));
    let chat_commit_service = Arc::new(
        ChatCommitService::new(fixture.chat_repository.clone(), chat_history_coordinator)
            .with_host_scope_coordinator(fixture.host_scope_coordinator.clone()),
    );
    let group_id = "grp_exact_swipe_test";
    let group_jsonl = [
        json!({ "chat_metadata": { "integrity": "g-int-1" } }).to_string(),
        json!({ "name": "User", "is_user": true, "mes": "m0" }).to_string(),
        json!({ "name": "Alice", "is_user": false, "mes": "m1", "swipe_id": 1 }).to_string(),
        json!({ "name": "Bob", "is_user": false, "mes": "m2", "swipe_id": 4 }).to_string(),
    ]
    .join("\n");
    let begin = chat_commit_service
        .begin(
            tt_application::dto::chat_history_dto::ChatHistoryLocator::Group {
                chat_id: group_id.to_string(),
            },
            ChatCommitOperation::Payload {
                force: true,
                cold_source: None,
            },
        )
        .await
        .expect("begin group chat commit");
    chat_commit_service
        .append(&begin.session_id, 0, group_jsonl.as_bytes())
        .await
        .expect("append group jsonl");
    chat_commit_service
        .finish(
            &begin.session_id,
            group_jsonl.len() as u64,
            tt_application::dto::chat_history_dto::CurrentCommitReason::Mutation,
        )
        .await
        .expect("finish group commit");

    let msg2 = fixture
        .chat_repository
        .get_group_chat_raw_message(group_id, 2)
        .await
        .expect("read group raw msg 2")
        .expect("msg 2 present");
    assert_eq!(msg2["swipe_id"], json!(4));
    assert_eq!(msg2["mes"], json!("m2"));
    assert!(
        fixture
            .chat_repository
            .get_group_chat_raw_message(group_id, 99)
            .await
            .expect("out-of-bounds query succeeds with None")
            .is_none()
    );

    // 3. Global-only commit_compiled_context_state goes through unified transactional port,
    // and Patch preserves disjoint concurrent global keys without lost updates.
    fixture
        .chat_state_service
        .set_global_variables(Map::from_iter([("concurrent_b".to_string(), json!(1))]))
        .await
        .expect("seed concurrent_b");
    let base =
        ChatStateVersion::empty_root("ws_global_only_tx", chrono::Utc::now().timestamp_millis());
    let branch_res = fixture
        .chat_state_service
        .commit_compiled_context_state(
            None,
            &base,
            base.variables.clone(),
            base.scene_working_set.clone(),
            Some(GlobalVariablesUpdate::Patch(vec![GlobalVariableOp::Set {
                key: "era".to_string(),
                value: json!("gold"),
            }])),
        )
        .await
        .expect("global-only atomic commit succeeds");
    assert!(
        branch_res.state.is_none(),
        "no branch row created for global-only"
    );
    assert!(
        branch_res.settings_revision_transition.is_some(),
        "global-only commit must report settings revision transition"
    );
    assert_eq!(
        branch_res
            .global_variables
            .as_ref()
            .and_then(|g| g.get("concurrent_b")),
        Some(&json!(1)),
        "Patch must merge against live SQLite globals without clobbering concurrent disjoint keys"
    );
    assert_eq!(
        branch_res
            .global_variables
            .as_ref()
            .and_then(|g| g.get("era")),
        Some(&json!("gold"))
    );
    let persisted_globals = fixture
        .chat_state_service
        .get_global_variables()
        .await
        .unwrap();
    assert_eq!(persisted_globals.get("era"), Some(&json!("gold")));
    assert_eq!(persisted_globals.get("concurrent_b"), Some(&json!(1)));

    // 4. Out-of-bounds swipe_id on committed message fails fast BEFORE applying output side effects.
    let oob_temp = tempfile::tempdir().expect("oob tempdir");
    let oob_responses = vec![json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "Commit with valid side-effect EJS.",
                "tool_calls": [
                    {
                        "id": "call_write_oob",
                        "type": "function",
                        "function": {
                            "name": "workspace_write_file",
                            "arguments": "{\"path\":\"output/main.md\",\"content\":\"<% setvar('should_not_commit', 99, { scope: 'global' }); %>Draft\"}"
                        }
                    },
                    {
                        "id": "call_commit_oob",
                        "type": "function",
                        "function": {
                            "name": "workspace_commit",
                            "arguments": "{}"
                        }
                    }
                ]
            }
        }]
    })];
    let oob_fixture = agent_runtime_fixture_with_responses(oob_temp.path(), oob_responses);
    let oob_profile = resolve_contract_profile(&oob_fixture).await;
    let oob_file = "oob_swipe.jsonl";
    let mut oob_msg = ChatMessage::character("Alice", "Swipe 0");
    oob_msg.additional.insert("swipe_id".to_string(), json!(5));
    oob_msg
        .additional
        .insert("swipes".to_string(), json!(["Swipe 0", "Swipe 1"]));
    save_test_chat(
        &oob_fixture.chat_repository,
        "Alice",
        oob_file,
        vec![oob_msg],
    )
    .await;

    let mut oob_run = contract_run(
        "run_oob_swipe_contract",
        AgentRunPresentation::Foreground,
        &oob_profile,
    );
    oob_run.target = tt_domain::models::agent::AgentRunTarget::Chat(
        tt_domain::models::agent::AgentChatRunTarget {
            stable_chat_id: "stable-oob-swipe".to_string(),
            chat_ref: AgentChatRef::Character {
                character_id: "Alice".to_string(),
                file_name: oob_file.to_string(),
            },
            generation_type: "normal".to_string(),
            skill_scope_refs: Default::default(),
            persist_base_state_id: None,
            input_message_count: None,
            presentation: AgentRunPresentation::Foreground,
        },
    );
    oob_fixture
        .agent_repository
        .create_run(&oob_run)
        .await
        .expect("create oob run");
    let (_oob_cancel_tx, mut oob_cancel_rx) = watch::channel(false);
    let oob_resolver = resolve_chat_commits_until_terminal(
        oob_fixture.service.clone(),
        oob_fixture.agent_repository.clone(),
        oob_run.id.clone(),
        "0",
    );
    let _ = execute_agent_loop_with_host_resolver(
        oob_fixture.service.clone(),
        oob_run.id.clone(),
        json!({ "chatCompletionPayload": chat_request("oob").payload }),
        oob_profile,
        &mut oob_cancel_rx,
        oob_resolver,
    )
    .await;

    let oob_terminal = oob_fixture
        .agent_repository
        .load_run(&oob_run.id)
        .await
        .expect("load oob terminal");
    assert_eq!(oob_terminal.status, AgentRunStatus::PartialSuccess);
    let oob_events = read_agent_events(&oob_fixture.agent_repository, &oob_run.id).await;
    let oob_err = oob_events
        .iter()
        .find(|e| e.event_type == "output_side_effects_failed")
        .expect("output_side_effects_failed emitted for out-of-bounds swipe_id");
    assert_eq!(oob_err.level, AgentRunEventLevel::Error);
    let oob_msg_text = oob_err.payload["message"].as_str().unwrap_or_default();
    assert!(
        oob_msg_text.contains("index 0") && oob_msg_text.contains("swipe_id 5"),
        "expected out-of-bounds swipe error with index & swipe_id, got: {oob_msg_text}"
    );
    assert!(
        oob_fixture
            .chat_state_service
            .get_global_variables()
            .await
            .unwrap()
            .get("should_not_commit")
            .is_none(),
        "side effects must NOT execute when swipe_id is out of swipes bounds"
    );
}

#[tokio::test]
async fn output_side_effects_event_persistence_failure_does_not_mask_root_error() {
    let temp = tempfile::tempdir().expect("tempdir");
    let responses = vec![json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "Commit broken template.",
                "tool_calls": [
                    {
                        "id": "call_write_mask",
                        "type": "function",
                        "function": {
                            "name": "workspace_write_file",
                            "arguments": "{\"path\":\"output/main.md\",\"content\":\"<% throw new Error('template_boom'); %>Committed\"}"
                        }
                    },
                    {
                        "id": "call_commit_mask",
                        "type": "function",
                        "function": {
                            "name": "workspace_commit",
                            "arguments": "{}"
                        }
                    }
                ]
            }
        }]
    })];
    let fixture = agent_runtime_fixture_with_responses(temp.path(), responses);
    fixture
        .agent_repository
        .fail_append_event_for("output_side_effects_failed", "event journal disk full");
    let profile = resolve_contract_profile(&fixture).await;

    let file_name = "mask_test.jsonl";
    let mut msg0 = ChatMessage::character("Alice", "Swipe 0");
    msg0.additional.insert("swipe_id".to_string(), json!(2));
    msg0.additional
        .insert("swipes".to_string(), json!(["s0", "s1", "s2"]));
    save_test_chat(&fixture.chat_repository, "Alice", file_name, vec![msg0]).await;

    let mut run = contract_run(
        "run_event_fail_no_mask",
        AgentRunPresentation::Foreground,
        &profile,
    );
    run.target = tt_domain::models::agent::AgentRunTarget::Chat(
        tt_domain::models::agent::AgentChatRunTarget {
            stable_chat_id: "stable-mask-check".to_string(),
            chat_ref: AgentChatRef::Character {
                character_id: "Alice".to_string(),
                file_name: file_name.to_string(),
            },
            generation_type: "normal".to_string(),
            skill_scope_refs: Default::default(),
            persist_base_state_id: None,
            input_message_count: None,
            presentation: AgentRunPresentation::Foreground,
        },
    );
    fixture
        .agent_repository
        .create_run(&run)
        .await
        .expect("create run");

    let (_cancel_tx, mut cancel_rx) = watch::channel(false);
    let resolver = resolve_chat_commits_until_terminal(
        fixture.service.clone(),
        fixture.agent_repository.clone(),
        run.id.clone(),
        "0",
    );

    let loop_result = execute_agent_loop_with_host_resolver(
        fixture.service.clone(),
        run.id.clone(),
        json!({ "chatCompletionPayload": chat_request("mask").payload }),
        profile,
        &mut cancel_rx,
        resolver,
    )
    .await;

    let terminal = fixture
        .agent_repository
        .load_run(&run.id)
        .await
        .expect("load terminal run");
    assert_eq!(terminal.status, AgentRunStatus::PartialSuccess);

    let events = read_agent_events(&fixture.agent_repository, &run.id).await;
    let partial_ev = events
        .iter()
        .find(|e| e.event_type == "run_partial_success")
        .expect("run_partial_success emitted");
    let partial_msg = partial_ev.payload["message"].as_str().unwrap_or_default();
    assert!(
        partial_msg.contains("template_boom")
            && partial_msg.contains("stableChatId=stable-mask-check")
            && partial_msg.contains("messageIndex=0")
            && partial_msg.contains("swipeId=2")
            && partial_msg.contains("retryAction=prompt_template_handle:apply_output_side_effects")
            && !partial_msg.contains("event journal disk full"),
        "original side-effect error and retry context must survive event write failure, got: {partial_msg}"
    );
    if let Err(err) = loop_result {
        let err_str = err.to_string();
        assert!(
            err_str.contains("template_boom") && !err_str.contains("event journal disk full"),
            "returned loop error must preserve original side-effect error: {err_str}"
        );
    }
}

#[tokio::test]
async fn prompt_template_service_propagates_worldinfo_and_character_repo_errors_while_allowing_not_found()
 {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    let wi_repo = Arc::new(
        FaultInjectingWorldInfoRepo::new(fixture.world_info_repository.clone())
            .with_list_entries_override("EmptyBook", FaultOutcome::OkEmpty)
            .with_list_entries_override(
                "MissingBook",
                FaultOutcome::NotFound("book not found".to_string()),
            )
            .with_list_entries_override(
                "CorruptBook",
                FaultOutcome::InternalError("sqlite page corrupt".to_string()),
            ),
    );
    let char_repo = Arc::new(
        FaultInjectingCharacterRepo::new(fixture.character_repository.clone())
            .with_find_by_name_fault(
                "MissingChar",
                FaultOutcome::NotFound("character missing".to_string()),
            )
            .with_find_by_name_fault(
                "CorruptChar",
                FaultOutcome::InternalError("card png corrupt".to_string()),
            ),
    );
    let tpl_svc = build_test_prompt_template_service(
        &fixture,
        wi_repo,
        char_repo,
        fixture.preset_repository.clone(),
    );

    // 1. Existing empty world book succeeds; missing (NotFound) and corrupt world books BOTH fail fast
    // in begin_session AND dynamic getwi (never cached as empty books).
    let ok_session = tpl_svc
        .begin_session(TemplateSessionInit {
            mode: TemplateEvalMode::ReadOnlyPreview,
            character: None,
            chat_messages: Vec::new(),
            active_world_books: vec!["EmptyBook".to_string()],
            global_variables: Map::new(),
            local_variables: Map::new(),
            message_variables: Map::new(),
            evaluate_ejs: true,
            materialize_initial_into_local: false,
            macro_engine: MacroEngine::default(),
            preset_json: Value::Null,
            quick_replies_json: Value::Null,
            ..Default::default()
        })
        .await
        .expect("existing empty world book allowed in begin_session");

    let empty_wi_rendered = ok_session
        .evaluate_segment("<%= getwi('EmptyBook', 'any') %>", "test:empty_wi", None)
        .await
        .expect("getwi on existing empty book returns empty string");
    assert_eq!(empty_wi_rendered, "");

    for (book, needle) in [
        ("MissingBook", "book not found"),
        ("CorruptBook", "sqlite page corrupt"),
    ] {
        for attempt in 0..2 {
            let err = ok_session
                .evaluate_segment(
                    &format!("<%= getwi('{book}', 'any') %>"),
                    "test:getwi_fail",
                    None,
                )
                .await
                .expect_err("getwi on missing/corrupt world book must fail fast");
            assert!(
                err.to_string().contains(book) && err.to_string().contains(needle),
                "attempt {attempt}: expected locator `{book}` + `{needle}`, got: {err}"
            );
        }

        let begin_err = match tpl_svc
            .begin_session(TemplateSessionInit {
                mode: TemplateEvalMode::ReadOnlyPreview,
                character: None,
                chat_messages: Vec::new(),
                active_world_books: vec![book.to_string()],
                global_variables: Map::new(),
                local_variables: Map::new(),
                message_variables: Map::new(),
                evaluate_ejs: true,
                materialize_initial_into_local: false,
                macro_engine: MacroEngine::default(),
                preset_json: Value::Null,
                quick_replies_json: Value::Null,
                ..Default::default()
            })
            .await
        {
            Ok(_) => panic!("begin_session must fail fast on `{book}`"),
            Err(err) => err,
        };
        assert!(
            begin_err.to_string().contains(book) && begin_err.to_string().contains(needle),
            "expected `{book}` locator + `{needle}`, got: {begin_err}"
        );
    }

    // 2. preview_template allows NotFound character & omitted message_index,
    //    but fails fast on corrupt character card or out-of-bounds message_index.
    let preview_missing = tpl_svc
        .preview_template(PromptTemplatePreviewRequestDto {
            template: "<%= 2 + 2 %>".to_string(),
            character_name: Some("MissingChar".to_string()),
            chat_file: None,
            group_id: None,
            stable_chat_id: None,
            message_index: None,
            user_name: None,
            preset_name: None,
            active_world_books: vec!["EmptyBook".to_string()],
            source_label: None,
        })
        .await
        .expect("NotFound character + empty world book + omitted message_index allowed");
    assert_eq!(preview_missing.rendered, "4");

    let preview_corrupt = tpl_svc
        .preview_template(PromptTemplatePreviewRequestDto {
            template: "<%= 2 + 2 %>".to_string(),
            character_name: Some("CorruptChar".to_string()),
            chat_file: None,
            group_id: None,
            stable_chat_id: None,
            message_index: None,
            user_name: None,
            preset_name: None,
            active_world_books: Vec::new(),
            source_label: None,
        })
        .await
        .expect_err("corrupt character must fail fast in preview_template");
    assert!(
        preview_corrupt.to_string().contains("CorruptChar")
            && preview_corrupt.to_string().contains("card png corrupt"),
        "expected CorruptChar locator + error, got: {preview_corrupt}"
    );

    let seeded_file = "seeded_bounds.jsonl";
    save_test_chat(
        &fixture.chat_repository,
        "CorruptChar",
        seeded_file,
        vec![ChatMessage::character("CorruptChar", "hello")],
    )
    .await;

    let preview_oob = tpl_svc
        .preview_template(PromptTemplatePreviewRequestDto {
            template: "<%= getmessagevar('mood') %>".to_string(),
            character_name: Some("MissingChar".to_string()),
            chat_file: Some(seeded_file.to_string()),
            group_id: None,
            stable_chat_id: None,
            message_index: Some(5),
            user_name: None,
            preset_name: None,
            active_world_books: Vec::new(),
            source_label: None,
        })
        .await
        .expect_err("out-of-bounds message_index in preview_template must fail fast");
    assert!(
        preview_oob.to_string().contains("index 5")
            && preview_oob
                .to_string()
                .contains("character:MissingChar/seeded_bounds.jsonl"),
        "expected locator + index in preview_oob error, got: {preview_oob}"
    );

    // 3. apply_output_side_effects fails fast on OOB message_index, missing parent_state_id, corrupt character.
    let mut oob_req = default_output_side_effect_request(
        "CorruptChar",
        seeded_file,
        "stable-oob-msg",
        9,
        "<% setvar('oob_leak', 1, { scope: 'global' }); %>hi",
    );
    oob_req.active_character_id = None;
    oob_req.active_character_name = None;
    oob_req.user_name = None;
    let side_effect_oob = tpl_svc
        .apply_output_side_effects(oob_req)
        .await
        .expect_err("out-of-bounds message_index must fail fast in apply_output_side_effects");
    assert!(
        side_effect_oob.to_string().contains("index 9")
            && side_effect_oob
                .to_string()
                .contains("character:CorruptChar/seeded_bounds.jsonl"),
        "expected locator + index in side_effect_oob error, got: {side_effect_oob}"
    );

    let mut bad_parent_req = default_output_side_effect_request(
        "CorruptChar",
        seeded_file,
        "stable-bad-parent",
        0,
        "<% setvar('parent_leak', 1, { scope: 'global' }); %>hi",
    );
    bad_parent_req.active_character_id = None;
    bad_parent_req.active_character_name = None;
    bad_parent_req.user_name = None;
    bad_parent_req.parent_state_id = Some("nonexistent-parent-state-id".to_string());
    let side_effect_bad_parent = tpl_svc
        .apply_output_side_effects(bad_parent_req)
        .await
        .expect_err("missing explicit parent_state_id must fail fast instead of falling back");
    let bad_parent_msg = side_effect_bad_parent.to_string();
    assert!(
        bad_parent_msg.contains("nonexistent-parent-state-id")
            && bad_parent_msg.contains("message index 0"),
        "expected parent id + workspace + message index in error, got: {bad_parent_msg}"
    );
    let globals_after_bad = fixture
        .chat_state_service
        .get_global_variables()
        .await
        .expect("read globals");
    assert!(globals_after_bad.get("oob_leak").is_none());
    assert!(globals_after_bad.get("parent_leak").is_none());

    let mut corrupt_req = default_output_side_effect_request(
        "CorruptChar",
        seeded_file,
        "stable-corrupt-char",
        0,
        "<% setvar('x', 1); %>hi",
    );
    corrupt_req.active_character_id = None;
    corrupt_req.active_character_name = None;
    corrupt_req.user_name = None;
    let side_effect_corrupt = tpl_svc
        .apply_output_side_effects(corrupt_req)
        .await
        .expect_err("corrupt character must fail fast in apply_output_side_effects");
    assert!(
        side_effect_corrupt.to_string().contains("CorruptChar")
            && side_effect_corrupt.to_string().contains("card png corrupt"),
        "expected CorruptChar locator + error, got: {side_effect_corrupt}"
    );
}

#[tokio::test]
async fn output_side_effects_group_chat_commits_active_character_idempotently() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));

    // P1-R2-08 & P1-R2-12 & P1-R2-13: Group chat output side-effect resolves active_character_id,
    // emits committed_scopes, updates shared revision registry, and idempotent replay does NOT
    // double-mutate character vars.
    let char_name = "GroupSideEffectHero";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;

    let group_id = "r2-group-chat";
    let group_jsonl = [
        json!({ "chat_metadata": { "integrity": "stable-r2-group" } }).to_string(),
        json!({
            "name": char_name,
            "is_user": false,
            "mes": "Group turn",
            "original_avatar": format!("{char_name}.png")
        })
        .to_string(),
    ]
    .join("\n");
    commit_group_chat_jsonl(&fixture.chat_repository, group_id, &group_jsonl, true).await;

    let group_req = OutputSideEffectRequestDto {
        character_name: None,
        active_character_id: Some(char_name.to_string()),
        active_character_name: Some(char_name.to_string()),
        chat_file: Some(group_id.to_string()),
        group_id: Some(group_id.to_string()),
        stable_chat_id: "stable-r2-group".to_string(),
        message_index: 0,
        swipe_id: 0,
        content: "<% setvar('bond', (Number(getvar('bond', { scope: 'character' }) || 0)) + 1, { scope: 'character' }); setvar('turn', 1); %>Hello group"
            .to_string(),
        parent_state_id: None,
        run_id: None,
        user_name: Some("User".to_string()),
        preset_name: None,
        active_world_books: Vec::new(),
        base_message_vars: None,
    };
    let group_res_1 = fixture
        .prompt_template_service
        .apply_output_side_effects(group_req.clone())
        .await
        .expect("group output side effect #1");
    assert!(group_res_1.applied);
    assert!(
        group_res_1
            .committed_scopes
            .iter()
            .any(|s| s.scope == "character"
                && s.scope_key == format!("character:{char_name}")
                && s.variables.get("bond") == Some(&json!(1)))
    );
    let char_scope_rev = group_res_1
        .committed_scopes
        .iter()
        .find(|s| s.scope == "character")
        .unwrap()
        .revision;

    let group_res_2 = fixture
        .prompt_template_service
        .apply_output_side_effects(group_req)
        .await
        .expect("group output side effect #2");
    assert!(!group_res_2.applied);
    assert!(group_res_2.committed_scopes.is_empty());

    let char_ctx = TavernChatContextDto {
        character_id: Some(char_name.to_string()),
        character_name: Some(char_name.to_string()),
        ..Default::default()
    };
    let char_vars_after = th
        .get_variables(
            &char_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Character,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(char_vars_after.variables.get("bond"), Some(&json!(1)));
    assert_eq!(char_vars_after.revision, char_scope_rev);
}

#[tokio::test]
async fn output_side_effects_historical_and_unactivated_swipe_broadcast_floor_scope_key() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    let char_name = "FloorScopeHero";
    let chat_file = "floor_scope_out.jsonl";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        char_name,
        chat_file,
        "stable-floor-scope",
        vec![
            ChatMessage::user("User", "Floor 0 user"),
            ChatMessage::character(char_name, "Tail swipe 0"),
        ],
    )
    .await;

    // P1-R3-07: Historical floor (index 0 < last index 1) broadcasts `chat:<id>:floor:0:0`.
    let historical_output = fixture
        .prompt_template_service
        .apply_output_side_effects(default_output_side_effect_request(
            char_name,
            chat_file,
            "stable-floor-scope",
            0,
            "<% setvar('hist_only', 'yes'); %>Floor0",
        ))
        .await
        .expect("historical output side effect");
    assert!(
        historical_output
            .committed_scopes
            .iter()
            .any(|s| s.scope == "chat" && s.scope_key == "chat:stable-floor-scope:floor:0:0"),
        "historical output commit must NOT broadcast under live chat:<id>, got: {:?}",
        historical_output.committed_scopes
    );

    // P1-R4-07: Newly appended unactivated swipe (swipe_id == 1 on active swipe 0) must also
    // broadcast floor scope key rather than live `chat:<id>`.
    let mut new_swipe_req = default_output_side_effect_request(
        char_name,
        chat_file,
        "stable-floor-scope",
        1,
        "<% setvar('unactivated_swipe', true); %>Swipe 1",
    );
    new_swipe_req.swipe_id = 1;
    let new_swipe_out = fixture
        .prompt_template_service
        .apply_output_side_effects(new_swipe_req)
        .await
        .expect("apply output side effects on newly appended swipe 1");
    assert!(
        new_swipe_out
            .committed_scopes
            .iter()
            .any(|s| s.scope == "chat" && s.scope_key == "chat:stable-floor-scope:floor:1:1"),
        "unactivated new swipe 1 must broadcast floor key, not live chat:<id>: {:?}",
        new_swipe_out.committed_scopes
    );
}

#[tokio::test]
async fn output_side_effects_blank_stable_chat_id_resolves_to_header_integrity() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));

    // P1-R6-04: Blank/whitespace `stableChatId` resolves ONCE to authoritative `chat_metadata.integrity`.
    let ws_char = "R6WhitespaceHero";
    let ws_file = "ws_r6.jsonl";
    save_test_character(&fixture.character_repository, ws_char, "", json!({})).await;
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        ws_char,
        ws_file,
        "integrity-r6-ws",
        vec![
            ChatMessage::user("User", "Hello"),
            ChatMessage::character(ws_char, "World"),
        ],
    )
    .await;

    let tpl_svc = build_test_prompt_template_service(
        &fixture,
        fixture.world_info_repository.clone(),
        fixture.character_repository.clone(),
        fixture.preset_repository.clone(),
    );
    let blank_stable_res = tpl_svc
        .apply_output_side_effects(default_output_side_effect_request(
            ws_char,
            ws_file,
            "   ",
            1,
            "<% setvar('ws_key', 'unified'); %>Unified",
        ))
        .await
        .expect("blank stableChatId must resolve to integrity-r6-ws");
    assert!(blank_stable_res.applied);
    assert!(
        blank_stable_res
            .committed_scopes
            .iter()
            .any(|s| s.scope_key == "chat:integrity-r6-ws"),
        "committed scope key must use authoritative integrity-r6-ws"
    );

    let read_back_ws = th
        .get_variables(
            &TavernChatContextDto {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: ws_char.to_string(),
                    file_name: ws_file.to_string(),
                }),
                stable_chat_id: Some("integrity-r6-ws".to_string()),
                ..Default::default()
            },
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        read_back_ws.variables.get("ws_key"),
        Some(&json!("unified"))
    );
}

#[tokio::test]
async fn output_side_effects_character_registry_lookup_failure_propagates_fail_fast() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));

    // R9-10 (P1-R8-05): Output side-effect character registry lookup failure MUST propagate
    // fail-fast instead of swallowing via `.ok().flatten()` and locking the wrong owner.
    let real_stem = "AliceR8_2";
    let display_name = "AliceR8Display";
    let alice_card = json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "name": display_name,
        "description": "real Alice_2",
        "data": { "name": display_name, "description": "real Alice_2" }
    })
    .to_string();
    fixture
        .character_repository
        .create_with_avatar(real_stem, &alice_card, None, None)
        .await
        .unwrap();

    let r8_chat_file = "r8_chat.jsonl";
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        real_stem,
        r8_chat_file,
        "integrity-r8-main",
        vec![
            ChatMessage::user("User", "Hi"),
            ChatMessage::character(display_name, "Hello"),
        ],
    )
    .await;

    let flaky_char_repo = Arc::new(
        FaultInjectingCharacterRepo::new(fixture.character_repository.clone())
            .with_fail_list_avatars(1, "simulated transient registry failure"),
    );
    let flaky_reg_tpl = build_test_prompt_template_service(
        &fixture,
        fixture.world_info_repository.clone(),
        flaky_char_repo,
        fixture.preset_repository.clone(),
    );
    let mut r9_10_req = default_output_side_effect_request(
        real_stem,
        r8_chat_file,
        "integrity-r8-main",
        1,
        "<% setvar('c_r9_10', 123, { scope: 'character' }); %>R9-10",
    );
    r9_10_req.active_character_id = Some(display_name.to_string());
    r9_10_req.active_character_name = Some(display_name.to_string());

    let reg_err = flaky_reg_tpl
        .apply_output_side_effects(r9_10_req.clone())
        .await
        .expect_err(
            "transient registry lookup failure MUST fail fast instead of locking wrong owner",
        );
    assert!(
        reg_err
            .to_string()
            .contains("simulated transient registry failure"),
        "expected propagated registry error, got: {reg_err:?}"
    );
    let reg_ok = flaky_reg_tpl
        .apply_output_side_effects(r9_10_req)
        .await
        .expect("retry after transient failure resolves real_stem and commits");
    assert!(reg_ok.applied);
    let char_vars = th
        .get_variables(
            &TavernChatContextDto {
                character_id: Some(real_stem.to_string()),
                ..Default::default()
            },
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Character,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(char_vars.variables.get("c_r9_10"), Some(&json!(123)));
}
