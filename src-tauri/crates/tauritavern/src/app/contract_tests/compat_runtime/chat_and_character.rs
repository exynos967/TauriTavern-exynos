use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::super::*;
use super::support::*;
use tt_application::dto::character_dto::{DeleteCharacterDto, RenameCharacterDto};
use tt_application::services::agent_identity::workspace_id_for_stable_chat_id;
use tt_application::services::prompt_template_service::character_scope_lock_key;
use tt_contracts::prompt_template::OutputSideEffectRequestDto;
use tt_contracts::tavern_helper::{TavernChatContextDto, TavernGenerateConfigDto};
use tt_domain::models::chat::{Chat, ChatMessage};
use tt_domain::models::chat_state::{
    SceneWorkingSet, extract_swipe_message_vars, set_swipe_message_vars, set_swipe_state_id,
};
use tt_domain::models::script::ScriptScopeKind;
use tt_ports::repositories::chat_commit_repository::{
    ChatCommitOperation, ChatCommitRepository, ChatCommitTarget,
};
use tt_ports::repositories::chat_state_repository::ChatStateBinding;

#[tokio::test]
async fn agent_workspace_commit_ejs_side_effects_survive_workspace_finish_with_and_without_persist_edits()
 {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();

    // Run 1: NO `persist/` edits + 2 `workspace_commit`s mutating chat vars, persistent `@INJECT`, and message vars.
    // Run 2: Modifies `persist/journal.md` AND triggers EJS `workspace_commit`, chaining from Run 1's state.
    let fixture = agent_runtime_fixture_with_responses(
        root,
        vec![
            test_tool_response(vec![
                test_tool_call(
                    "r1_write_1",
                    "workspace_write_file",
                    json!({
                        "path": "output/main.md",
                        "content": "<% setvar('hp', 85); setvar('tag', 'step1', { scope: 'message' }); %>\n@INJECT(id=combat, role=system, priority=10, persistent=true) Boss enraged\nDraft 1"
                    }),
                ),
                test_tool_call("r1_commit_1", "workspace_commit", json!({})),
            ]),
            test_tool_response(vec![
                test_tool_call(
                    "r1_write_2",
                    "workspace_write_file",
                    json!({
                        "path": "output/main.md",
                        "content": "<% setvar('mp', 40); setvar('mood', 'alert', { scope: 'message' }); %>Final reply 1"
                    }),
                ),
                test_tool_call("r1_commit_2", "workspace_commit", json!({})),
                test_tool_call("r1_finish", "workspace_finish", json!({})),
            ]),
            test_tool_response(vec![
                test_tool_call(
                    "r2_persist",
                    "workspace_write_file",
                    json!({
                        "path": "persist/journal.md",
                        "content": "Boss defeated in turn 2."
                    }),
                ),
                test_tool_call(
                    "r2_write",
                    "workspace_write_file",
                    json!({
                        "path": "output/main.md",
                        "content": "<% setvar('hp', 42); setvar('mood', 'weary', { scope: 'message' }); %>Final reply 2"
                    }),
                ),
                test_tool_call("r2_commit", "workspace_commit", json!({})),
                test_tool_call("r2_finish", "workspace_finish", json!({})),
            ]),
        ],
    );

    let char_name = "Alice";
    let chat_file = "agent_ejs_finish.jsonl";
    let stable_chat_id = "stable-agent-ejs-finish";
    save_test_character(
        &fixture.character_repository,
        char_name,
        "AgentBook",
        json!({}),
    )
    .await;

    let chat_ref = AgentChatRef::Character {
        character_id: char_name.to_string(),
        file_name: chat_file.to_string(),
    };
    let workspace_id =
        workspace_id_for_stable_chat_id(&chat_ref, stable_chat_id).expect("workspace id");

    // Seed initial state S_0 and message 0.
    let mut s0_vars = Map::new();
    s0_vars.insert("initial_var".to_string(), json!("from_s0"));
    let s0 = fixture
        .chat_state_service
        .commit_next_state(
            &workspace_id,
            None,
            None,
            s0_vars,
            SceneWorkingSet::default(),
            None,
        )
        .await
        .expect("commit S_0");

    let mut msg0 = json!({
        "name": char_name,
        "is_user": false,
        "mes": "Welcome to the boss arena.",
        "swipe_id": 0,
        "swipes": ["Welcome to the boss arena."],
        "swipe_info": [{}]
    });
    set_swipe_state_id(&mut msg0, 0, &s0.state_id);

    let mut chat = Chat::new("Traveler", char_name);
    chat.file_name = Some(chat_file.to_string());
    chat.chat_metadata.integrity = Some(stable_chat_id.to_string());
    chat.messages
        .push(serde_json::from_value::<ChatMessage>(msg0).expect("msg0"));
    fixture
        .chat_repository
        .save(&chat)
        .await
        .expect("save chat");

    let profile = resolve_contract_profile(&fixture).await;
    let request = chat_request("Execute boss turn");

    let run_and_resolve = |run_label: &'static str,
                           base_state_id: String,
                           target_msg_index: usize| {
        let service = fixture.service.clone();
        let agent_repo = fixture.agent_repository.clone();
        let chat_repo = fixture.chat_repository.clone();
        let profile = profile.clone();
        let chat_ref = chat_ref.clone();
        let payload = request.payload.clone();
        async move {
            let started = service
                .start_run(AgentStartRunDto {
                    chat_ref: chat_ref.clone(),
                    stable_chat_id: stable_chat_id.to_string(),
                    generation_type: "normal".to_string(),
                    profile_id: Some(profile.id.as_str().to_string()),
                    persist_base_state_id: Some(base_state_id),
                    prompt_snapshot: Some(json!({
                        "contextPolicy": &profile.context,
                        "chatCompletionPayload": payload,
                    })),
                    frozen_run_input_snapshot: Some(contract_frozen_run_input()),
                    generation_intent: None,
                    skill_scope_refs: AgentSkillScopeRefsDto::default(),
                    options: Default::default(),
                })
                .await
                .unwrap_or_else(|e| panic!("start {run_label}: {e}"));

            let run_id = started.run_id.clone();
            let mut resolved_commits = 0usize;
            let metadata_payload = tokio::time::timeout(AGENT_CONTRACT_ASYNC_TIMEOUT, async {
                loop {
                    let notified = agent_repo.notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    let events = read_agent_events(&agent_repo, &run_id).await;
                    for event in events
                        .iter()
                        .filter(|e| e.event_type == "chat_commit_requested")
                        .skip(resolved_commits)
                    {
                        let mut persisted = chat_repo
                            .get_chat(char_name, chat_file)
                            .await
                            .expect("load chat");
                        while persisted.messages.len() <= target_msg_index {
                            let placeholder: ChatMessage = serde_json::from_value(json!({
                                "name": char_name,
                                "is_user": false,
                                "mes": "committed",
                                "swipe_id": 0,
                                "swipes": ["committed"],
                                "swipe_info": [{}]
                            }))
                            .expect("placeholder msg");
                            persisted.messages.push(placeholder);
                        }
                        chat_repo
                            .save(&persisted)
                            .await
                            .expect("save committed msg");

                        service
                            .resolve_chat_commit(AgentResolveChatCommitDto {
                                run_id: run_id.clone(),
                                commit_id: event.payload["commitId"].as_str().unwrap().to_string(),
                                message_id: Some(target_msg_index.to_string()),
                                error: None,
                            })
                            .await
                            .expect("resolve chat commit");
                        resolved_commits += 1;
                    }
                    if let Some(meta_event) = events
                        .iter()
                        .find(|e| e.event_type == "persistent_state_metadata_update_requested")
                    {
                        let state_id = meta_event.payload["stateId"]
                            .as_str()
                            .expect("stateId")
                            .to_string();
                        let msg_vars = meta_event
                            .payload
                            .get("messageVars")
                            .and_then(Value::as_object)
                            .cloned();

                        let mut persisted = chat_repo
                            .get_chat(char_name, chat_file)
                            .await
                            .expect("load chat");
                        let mut msg_val =
                            serde_json::to_value(&persisted.messages[target_msg_index])
                                .expect("serialize msg");
                        set_swipe_state_id(&mut msg_val, 0, &state_id);
                        if let Some(vars) = msg_vars {
                            set_swipe_message_vars(&mut msg_val, 0, vars);
                        }
                        persisted.messages[target_msg_index] =
                            serde_json::from_value(msg_val).expect("deserialize msg");
                        chat_repo
                            .save(&persisted)
                            .await
                            .expect("save metadata-bound chat");

                        service
                            .resolve_persistent_state_metadata_update(
                                AgentResolvePersistentStateMetadataUpdateDto {
                                    run_id: run_id.clone(),
                                    update_id: meta_event.payload["updateId"]
                                        .as_str()
                                        .unwrap()
                                        .to_string(),
                                    error: None,
                                },
                            )
                            .await
                            .expect("resolve persistent metadata update");
                        return meta_event.payload.clone();
                    }
                    notified.await;
                }
            })
            .await
            .expect("agent host resolver timed out");

            let terminal = wait_for_terminal_agent_run(&agent_repo, &run_id).await;
            assert_eq!(terminal.status, AgentRunStatus::Completed);
            (run_id, metadata_payload)
        }
    };

    // === Verify Run 1 (no persist/ edits, 2 commits) ===
    let (_run1_id, meta1) = run_and_resolve("run1", s0.state_id.clone(), 1).await;
    let state1_id = meta1["stateId"].as_str().expect("run1 stateId").to_string();
    assert_eq!(meta1["changeCount"], json!(0));
    assert_eq!(meta1["messageVars"]["tag"], json!("step1"));
    assert_eq!(meta1["messageVars"]["mood"], json!("alert"));

    let state1 = fixture
        .chat_state_service
        .get_state(&workspace_id, &state1_id)
        .await
        .expect("get state1")
        .expect("state1 exists");
    assert_eq!(state1.variables["initial_var"], json!("from_s0"));
    assert_eq!(state1.variables["hp"], json!(85));
    assert_eq!(state1.variables["mp"], json!(40));
    assert!(
        state1
            .scene_working_set
            .persistent_injects
            .iter()
            .any(|inj| inj.id == "combat" && inj.content == "Boss enraged"),
        "persistent @INJECT from workspace_commit must survive workspace_finish"
    );

    // === Verify Run 2 (WITH persist/journal.md edit AND EJS commit) ===
    let (run2_id, meta2) = run_and_resolve("run2", state1_id.clone(), 2).await;
    let state2_id = meta2["stateId"].as_str().expect("run2 stateId").to_string();
    assert_ne!(state2_id, state1_id);
    assert_eq!(meta2["changeCount"], json!(1));
    assert_eq!(meta2["messageVars"]["mood"], json!("weary"));

    let state2 = fixture
        .chat_state_service
        .get_state(&workspace_id, &state2_id)
        .await
        .expect("get state2")
        .expect("state2 exists");
    assert!(
        state2.persist_manifest_json.is_some(),
        "Run 2 must publish persist/journal.md manifest"
    );
    assert_eq!(state2.variables["initial_var"], json!("from_s0"));
    assert_eq!(state2.variables["hp"], json!(42));
    assert_eq!(state2.variables["mp"], json!(40));
    assert!(
        state2
            .scene_working_set
            .persistent_injects
            .iter()
            .any(|inj| inj.id == "combat"),
        "Run 2 final persist state must retain persistent @INJECT from earlier state"
    );
    let run2_parent = state2
        .parent_state_id
        .as_deref()
        .expect("state2 has parent");
    assert_ne!(run2_parent, state1_id.as_str());
    let run2_ejs = fixture
        .chat_state_service
        .get_state(&workspace_id, run2_parent)
        .await
        .expect("get run2 ejs")
        .expect("run2 ejs exists");
    assert_eq!(run2_ejs.run_id.as_deref(), Some(run2_id.as_str()));

    let final_chat = fixture
        .chat_repository
        .get_chat(char_name, chat_file)
        .await
        .expect("load final chat");
    let raw_msgs: Vec<Value> = final_chat
        .messages
        .iter()
        .map(|m| serde_json::to_value(m).expect("msg json"))
        .collect();
    let effective = fixture
        .chat_state_service
        .resolve_effective_state(&workspace_id, &raw_msgs, None, None)
        .await
        .expect("resolve effective state");
    assert_eq!(effective.state_id, state2_id);
    assert_eq!(effective.variables["hp"], json!(42));
    assert_eq!(effective.variables["mp"], json!(40));
    assert!(effective.persist_manifest_json.is_some());
    assert_eq!(
        extract_swipe_message_vars(&raw_msgs[1], Some(0))["tag"],
        json!("step1")
    );
    assert_eq!(
        extract_swipe_message_vars(&raw_msgs[1], Some(0))["mood"],
        json!("alert")
    );
    assert_eq!(
        extract_swipe_message_vars(&raw_msgs[2], Some(0))["mood"],
        json!("weary")
    );
}

#[tokio::test]
async fn atomic_persisted_prune_rejects_mismatched_chat_and_timed_world_info_reconciles() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let char_name = "PruneAndTimedChar";
    let chat_file = "prune-timed-chat.jsonl";
    let stable_id = "prune-timed-stable-id";

    save_test_character(
        &fixture.character_repository,
        char_name,
        "PruneTimedBook",
        json!({}),
    )
    .await;

    save_test_chat_with_integrity(
        &fixture.chat_repository,
        char_name,
        chat_file,
        stable_id,
        vec![
            serde_json::from_value::<ChatMessage>(json!({
                "name": "User",
                "is_user": true,
                "mes": "Turn 1"
            }))
            .expect("turn 1"),
            serde_json::from_value::<ChatMessage>(json!({
                "name": char_name,
                "is_user": false,
                "mes": "Turn 2"
            }))
            .expect("turn 2"),
        ],
    )
    .await;

    let chat_ref = AgentChatRef::Character {
        character_id: char_name.to_string(),
        file_name: chat_file.to_string(),
    };
    let workspace_key = workspace_id_for_stable_chat_id(&chat_ref, stable_id).expect("workspace");

    // Commit one orphan state and one active state bound to message 1.
    let orphan = fixture
        .chat_state_service
        .commit_next_state(
            &workspace_key,
            None,
            None,
            serde_json::from_value(json!({"branch": "orphan"})).unwrap(),
            Default::default(),
            None,
        )
        .await
        .expect("commit orphan state");

    let mut active_vars = Map::new();
    active_vars.insert("branch".into(), json!("active"));
    let active = fixture
        .chat_state_service
        .commit_compiled_context_state(
            Some(ChatStateBinding {
                chat_ref: chat_ref.clone(),
                message_index: 1,
                swipe_id: 0,
                message_variables: None,
                allow_append_next_swipe: false,
                bind_chat_state_pointer: true,
            }),
            &tt_domain::models::chat_state::ChatStateVersion::empty_root(&workspace_key, 0),
            active_vars,
            Default::default(),
            None,
        )
        .await
        .expect("commit active state")
        .state
        .expect("active state created");

    // 1. Cross-chat safety: mismatched stable_chat_id must prune nothing.
    let wrong_pruned = fixture
        .chat_state_service
        .prune_persisted_chat_states(&chat_ref, "other-chat-stable-id")
        .await
        .expect("mismatched stable_chat_id should no-op");
    assert!(wrong_pruned.is_empty());
    assert!(
        fixture
            .chat_state_service
            .get_state(&workspace_key, &orphan.state_id)
            .await
            .expect("get orphan")
            .is_some()
    );

    // 2. Authoritative SQLite prune removes orphan while preserving active state.
    let pruned = fixture
        .chat_state_service
        .prune_persisted_chat_states(&chat_ref, stable_id)
        .await
        .expect("prune persisted chat states");
    assert_eq!(pruned, vec![orphan.state_id.clone()]);
    assert!(
        fixture
            .chat_state_service
            .get_state(&workspace_key, &active.state_id)
            .await
            .expect("get active")
            .is_some()
    );

    // 3. Editing ST camelCase `timedWorldInfo` when a branch state already exists reconciles
    // into `scene_working_set.timed_world_info`, and re-saving unchanged metadata stays idempotent.
    let mut loaded = fixture
        .chat_repository
        .get_chat(char_name, chat_file)
        .await
        .expect("reload chat");
    let mut meta_val = serde_json::to_value(&loaded.chat_metadata).expect("meta json");
    meta_val["timedWorldInfo"] = json!({
        "sticky": {
            "Lore#Book.7": { "hash": 1, "start": 1, "end": 5, "protected": false }
        },
        "cooldown": {}
    });
    loaded.chat_metadata = serde_json::from_value(meta_val).expect("roundtrip meta");
    let commit_chat_payload = |c: &Chat| {
        let mut payload = String::new();
        let header_value = json!({
            "user_name": c.user_name,
            "character_name": c.character_name,
            "create_date": c.create_date,
            "chat_metadata": c.chat_metadata,
        });
        payload.push_str(&serde_json::to_string(&header_value).unwrap());
        payload.push('\n');
        for msg in &c.messages {
            payload.push_str(&serde_json::to_string(msg).unwrap());
            payload.push('\n');
        }
        payload.into_bytes()
    };

    let bytes = commit_chat_payload(&loaded);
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
        .expect("begin timed commit");
    fixture
        .chat_repository
        .append(&begin.session_id, 0, &bytes)
        .await
        .expect("append timed commit");
    fixture
        .chat_repository
        .finish(&begin.session_id, bytes.len() as u64)
        .await
        .expect("finish timed commit");

    let after_timed = fixture
        .chat_repository
        .get_chat(char_name, chat_file)
        .await
        .expect("reload after timed commit");
    let raw_msgs: Vec<Value> = after_timed
        .messages
        .iter()
        .map(|m| serde_json::to_value(m).unwrap())
        .collect();
    let after_meta = serde_json::to_value(&after_timed.chat_metadata).unwrap();
    let timed_state = fixture
        .chat_state_service
        .resolve_effective_state(&workspace_key, &raw_msgs, None, Some(&after_meta))
        .await
        .expect("resolve timed state");
    assert_ne!(timed_state.state_id, active.state_id);
    // `message_count == 2`, `start == 1`, `end == 5` => remaining turns = 5 - 2 = 3.
    assert_eq!(
        timed_state
            .scene_working_set
            .timed_world_info
            .sticky
            .get("Lore#Book#7"),
        Some(&3)
    );
    assert!(after_timed.chat_metadata.timed_world_info.sticky.is_empty());
    assert!(
        after_timed
            .chat_metadata
            .timed_world_info
            .cooldown
            .is_empty()
    );

    // Re-committing unchanged metadata must not create a duplicate state version.
    let bytes2 = commit_chat_payload(&after_timed);
    let begin2 = fixture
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
        .expect("begin idempotent commit");
    fixture
        .chat_repository
        .append(&begin2.session_id, 0, &bytes2)
        .await
        .expect("append idempotent commit");
    fixture
        .chat_repository
        .finish(&begin2.session_id, bytes2.len() as u64)
        .await
        .expect("finish idempotent commit");

    let after_second = fixture
        .chat_repository
        .get_chat(char_name, chat_file)
        .await
        .expect("reload after second commit");
    let raw_msgs2: Vec<Value> = after_second
        .messages
        .iter()
        .map(|m| serde_json::to_value(m).unwrap())
        .collect();
    let after_meta2 = serde_json::to_value(&after_second.chat_metadata).unwrap();
    let idempotent_state = fixture
        .chat_state_service
        .resolve_effective_state(&workspace_key, &raw_msgs2, None, Some(&after_meta2))
        .await
        .expect("resolve idempotent state");
    assert_eq!(idempotent_state.state_id, timed_state.state_id);

    // 4. Shared-integrity cross-character isolation + ancestor preservation (P0-A & P0-B).
    let char_b = "SharedIntegrityCharB";
    let chat_b_file = "shared-b-chat.jsonl";
    save_test_character(
        &fixture.character_repository,
        char_b,
        "SharedBookB",
        json!({}),
    )
    .await;
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        char_b,
        chat_b_file,
        stable_id,
        vec![
            serde_json::from_value::<ChatMessage>(json!({
                "name": char_b,
                "is_user": false,
                "mes": "Branch B message"
            }))
            .expect("b msg"),
        ],
    )
    .await;

    let chat_b_ref = AgentChatRef::Character {
        character_id: char_b.to_string(),
        file_name: chat_b_file.to_string(),
    };
    let ancestor_b = fixture
        .chat_state_service
        .commit_next_state(
            &workspace_key,
            None,
            None,
            serde_json::from_value(json!({"owner": "B-ancestor"})).unwrap(),
            Default::default(),
            None,
        )
        .await
        .expect("commit B ancestor");
    let leaf_b = fixture
        .chat_state_service
        .commit_compiled_context_state(
            Some(ChatStateBinding {
                chat_ref: chat_b_ref,
                message_index: 0,
                swipe_id: 0,
                message_variables: None,
                allow_append_next_swipe: false,
                bind_chat_state_pointer: true,
            }),
            &ancestor_b,
            serde_json::from_value(json!({"owner": "B-leaf"})).unwrap(),
            Default::default(),
            None,
        )
        .await
        .expect("commit B leaf")
        .state
        .expect("leaf B created");

    let extra_orphan = fixture
        .chat_state_service
        .commit_next_state(
            &workspace_key,
            None,
            None,
            serde_json::from_value(json!({"owner": "orphan-2"})).unwrap(),
            Default::default(),
            None,
        )
        .await
        .expect("commit extra orphan");

    let pruned_shared = fixture
        .chat_state_service
        .prune_persisted_chat_states(&chat_ref, stable_id)
        .await
        .expect("prune from chat A with shared-integrity chat B");
    assert_eq!(pruned_shared, vec![extra_orphan.state_id]);
    assert!(
        fixture
            .chat_state_service
            .get_state(&workspace_key, &ancestor_b.state_id)
            .await
            .expect("get B ancestor")
            .is_some(),
        "ancestor of shared-integrity chat B leaf must be preserved"
    );
    assert!(
        fixture
            .chat_state_service
            .get_state(&workspace_key, &leaf_b.state_id)
            .await
            .expect("get B leaf")
            .is_some(),
        "leaf of shared-integrity chat B must be preserved"
    );

    // 5. Shared-workspace output side-effect idempotency isolation (P1-7) &
    // projected-header root truncation isolation (P1-4).
    let side_a = fixture
        .prompt_template_service
        .apply_output_side_effects(OutputSideEffectRequestDto {
            character_name: Some(char_name.to_string()),
            active_character_id: None,
            active_character_name: None,
            chat_file: Some(chat_file.to_string()),
            group_id: None,
            stable_chat_id: stable_id.to_string(),
            message_index: 0,
            swipe_id: 0,
            content: "<% setvar('side_marker', 'applied') %>hello".to_string(),
            parent_state_id: Some(String::new()),
            run_id: None,
            user_name: Some("User".to_string()),
            preset_name: None,
            active_world_books: vec![],
            base_message_vars: None,
        })
        .await
        .expect("apply output side effect on char A");
    assert!(side_a.applied);

    let side_b = fixture
        .prompt_template_service
        .apply_output_side_effects(OutputSideEffectRequestDto {
            character_name: Some(char_b.to_string()),
            active_character_id: None,
            active_character_name: None,
            chat_file: Some(chat_b_file.to_string()),
            group_id: None,
            stable_chat_id: stable_id.to_string(),
            message_index: 0,
            swipe_id: 0,
            content: "<% setvar('side_marker', 'applied') %>hello".to_string(),
            parent_state_id: Some(String::new()),
            run_id: None,
            user_name: Some("User".to_string()),
            preset_name: None,
            active_world_books: vec![],
            base_message_vars: None,
        })
        .await
        .expect("apply output side effect on char B");
    assert!(
        side_b.applied,
        "shared-integrity character B must not collide with character A idempotency key"
    );
    assert_ne!(side_a.idempotency_key, side_b.idempotency_key);

    // A truncated uncommitted prefix must NOT inherit a committed sibling's projected metadata.
    let truncated_root = fixture
        .chat_state_service
        .resolve_effective_state(&workspace_key, &[], None, Some(&after_meta2))
        .await
        .expect("resolve truncated root");
    assert!(truncated_root.state_id.is_empty());
    assert!(truncated_root.variables.is_empty());
    assert!(
        truncated_root
            .scene_working_set
            .timed_world_info
            .sticky
            .is_empty()
    );

    // 6. Active vs terminal (`partial_success`) Agent run protection (P0-C & P1-9).
    fixture
        .sqlite_library
        .tx_async({
            let ws = workspace_key.clone();
            move |tx| {
                tx.execute(
                    "INSERT INTO agent_runs (run_id, scope_kind, scope_id, status, created_at_ms, updated_at_ms, raw_json)
                     VALUES (?1, 'chat', ?2, 'partial_success', 1, 1, '{}')",
                    tt_adapter_storage_core::sqlite::rusqlite::params!["terminal-partial-1", ws],
                )
                .map_err(|e| DomainError::InternalError(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .expect("insert partial_success agent run");

    let prune_with_partial = fixture
        .chat_state_service
        .prune_persisted_chat_states(&chat_ref, stable_id)
        .await
        .expect("terminal partial_success run must not wedge GC");
    assert!(
        prune_with_partial.contains(&leaf_b.state_id),
        "expected superseded leaf_b to be pruned when only partial_success run exists, got: {prune_with_partial:?}"
    );
    assert!(
        fixture
            .chat_state_service
            .get_state(&workspace_key, side_a.state_id.as_deref().unwrap())
            .await
            .expect("get side_a")
            .is_some()
            && fixture
                .chat_state_service
                .get_state(&workspace_key, side_b.state_id.as_deref().unwrap())
                .await
                .expect("get side_b")
                .is_some(),
        "active side_a and side_b states must remain reachable after GC"
    );

    fixture
        .sqlite_library
        .tx_async({
            let ws = workspace_key.clone();
            move |tx| {
                tx.execute(
                    "INSERT INTO agent_runs (run_id, scope_kind, scope_id, status, created_at_ms, updated_at_ms, raw_json)
                     VALUES (?1, 'chat', ?2, 'calling_model', 2, 2, '{}')",
                    tt_adapter_storage_core::sqlite::rusqlite::params!["active-run-1", ws],
                )
                .map_err(|e| DomainError::InternalError(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .expect("insert active agent run");

    let active_err = fixture
        .chat_state_service
        .prune_persisted_chat_states(&chat_ref, stable_id)
        .await
        .expect_err("pruning during active agent run must fail fast");
    assert!(
        active_err.to_string().contains("agent.workspace_in_use"),
        "expected agent.workspace_in_use error, got: {active_err}"
    );
}

#[tokio::test]
async fn tavern_helper_character_lookup_rejects_traversal_and_unregistered_names() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));

    // P0-02: Character path traversal & unregistered lookup MUST be rejected.
    let bad_ctx = TavernChatContextDto::default();
    assert!(th.get_character(&bad_ctx, Some("../escape")).await.is_err());
    assert!(
        th.replace_character(&bad_ctx, Some("sub/evil"), json!({"name": "x"}))
            .await
            .is_err()
    );
    assert!(
        th.get_character(&bad_ctx, Some("NonExistentChar"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn character_delete_and_rename_atomicity_and_generation_conflict_without_script_service() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));
    let secret_repo = Arc::new(SqliteSecretRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    save_openai_secret(&secret_repo, "sk-r7-del-ren").await;
    let (_script_repo, script_svc) = build_test_script_service(&fixture);

    // Intentionally construct WITHOUT `.with_script_service(...)` to prove P2-R7-02.
    let char_svc_no_scripts = build_test_character_service(&fixture, temp.path(), None);

    // R8-15 (P1-R7-11): Failed character delete (DB trigger abort) MUST preserve original PNG
    // AND original approved script + private data intact.
    let del_hero = "DeleteAtomicHeroR7";
    save_test_character(&fixture.character_repository, del_hero, "", json!({})).await;
    let del_script = script_svc
        .upsert_script(make_script_record(
            ScriptScopeKind::Character,
            del_hero,
            "del-keep-1",
            "KeepOnFail",
            "console.log('keep-on-del-fail');",
            json!({ "treasure": 555 }),
        ))
        .await
        .unwrap();
    let del_key = del_script.key().unwrap();
    script_svc
        .approve_script(&del_key, &del_script.content_sha256)
        .await
        .unwrap();
    fixture
        .sqlite_library
        .write_async(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER trg_fail_char_delete_r7
                 BEFORE DELETE ON characters
                 WHEN OLD.avatar = 'DeleteAtomicHeroR7.png'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated delete failure');
                 END;",
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    let del_err = char_svc_no_scripts
        .delete_character(DeleteCharacterDto {
            name: del_hero.to_string(),
            delete_chats: false,
        })
        .await;
    assert!(del_err.is_err());
    fixture
        .sqlite_library
        .write_async(|conn| {
            conn.execute_batch("DROP TRIGGER trg_fail_char_delete_r7;")
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();

    assert!(
        fixture
            .character_repository
            .find_by_name(del_hero)
            .await
            .is_ok()
    );
    let scripts_after_del_fail = script_svc
        .list_scope_scripts(ScriptScopeKind::Character, del_hero)
        .await
        .unwrap();
    assert_eq!(scripts_after_del_fail.len(), 1);
    assert_eq!(
        scripts_after_del_fail[0].approved_sha256.as_deref(),
        Some(del_script.content_sha256.as_str())
    );
    assert_eq!(
        scripts_after_del_fail[0].data.get("treasure"),
        Some(&json!(555))
    );

    // R8-16 (P2-R7-02): Prepare generation mutating character var -> rename character (WITHOUT
    // script_service) during auth wait -> MUST fail with Conflict. Same for delete.
    let del_chat_file = "del_r7.jsonl";
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        del_hero,
        del_chat_file,
        "integrity-r7-del",
        vec![
            ChatMessage::user("User", "Go"),
            ChatMessage::character(del_hero, "Ok"),
        ],
    )
    .await;
    let del_ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: del_hero.to_string(),
            file_name: del_chat_file.to_string(),
        }),
        stable_chat_id: Some("integrity-r7-del".to_string()),
        character_id: Some(del_hero.to_string()),
        character_name: Some(del_hero.to_string()),
        ..Default::default()
    };
    let prep_before_rename = th
        .prepare_generate(
            &del_ctx,
            TavernGenerateConfigDto {
                inline_preset: Some(json!({
                    "prompts": [{ "identifier": "main", "content": "<% setvar('c_r7', 1, { scope: 'character' }); %>Hi" }],
                    "openai_max_context": 8192,
                    "openai_max_tokens": 256,
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let renamed_hero = "RenamedHeroR7";
    char_svc_no_scripts
        .rename_character(RenameCharacterDto {
            old_name: del_hero.to_string(),
            new_name: renamed_hero.to_string(),
        })
        .await
        .unwrap();
    let rename_conflict = th
        .commit_and_execute_prepared_generation(prep_before_rename)
        .await
        .expect_err("rename during auth wait MUST trigger Conflict even without ScriptService");
    assert!(matches!(rename_conflict, ApplicationError::Conflict(_)));

    // Prepare generation on `renamed_hero` -> delete character during auth wait -> Conflict.
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        renamed_hero,
        "renamed_r7.jsonl",
        "integrity-r7-ren",
        vec![
            ChatMessage::user("User", "Go"),
            ChatMessage::character(renamed_hero, "Ok"),
        ],
    )
    .await;
    let ren_ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: renamed_hero.to_string(),
            file_name: "renamed_r7.jsonl".to_string(),
        }),
        stable_chat_id: Some("integrity-r7-ren".to_string()),
        character_id: Some(renamed_hero.to_string()),
        character_name: Some(renamed_hero.to_string()),
        ..Default::default()
    };
    let prep_before_delete = th
        .prepare_generate(
            &ren_ctx,
            TavernGenerateConfigDto {
                inline_preset: Some(json!({
                    "prompts": [{ "identifier": "main", "content": "<% setvar('c_del_r7', 1, { scope: 'character' }); %>Hi" }],
                    "openai_max_context": 8192,
                    "openai_max_tokens": 256,
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    char_svc_no_scripts
        .delete_character(DeleteCharacterDto {
            name: renamed_hero.to_string(),
            delete_chats: false,
        })
        .await
        .unwrap();
    let delete_conflict = th
        .commit_and_execute_prepared_generation(prep_before_delete)
        .await
        .expect_err("delete during auth wait MUST trigger Conflict even without ScriptService");
    assert!(matches!(delete_conflict, ApplicationError::Conflict(_)));
}

#[tokio::test]
async fn character_auto_suffixed_rename_locks_actual_resolved_target_stem() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let (_script_repo, script_svc) = build_test_script_service(&fixture);

    // R9-16 (P2-R8-01): Auto-suffixed rename (`AliceAutoR8` -> `BobAutoR8` when `BobAutoR8.png`
    // exists, resolving to `BobAutoR81`) MUST acquire and hold `2_character:BobAutoR81` (not
    // merely `2_character:BobAutoR8`) across `rename_to_exact_stem`.
    let auto_alice = "AliceAutoR8";
    let auto_bob = "BobAutoR8";
    let auto_bob1 = "BobAutoR81";
    save_test_character(&fixture.character_repository, auto_alice, "", json!({})).await;
    save_test_character(&fixture.character_repository, auto_bob, "", json!({})).await;

    let barrier = RenameBarrier::new();
    let instrumented_repo = Arc::new(
        FaultInjectingCharacterRepo::new(fixture.character_repository.clone())
            .with_rename_barrier(Arc::clone(&barrier)),
    );
    let char_svc = Arc::new(build_test_character_service_with_repo(
        &fixture,
        temp.path(),
        instrumented_repo,
        Some(script_svc),
    ));

    let rename_task_svc = Arc::clone(&char_svc);
    let rename_handle = tokio::spawn(async move {
        rename_task_svc
            .rename_character(RenameCharacterDto {
                old_name: auto_alice.to_string(),
                new_name: auto_bob.to_string(),
            })
            .await
    });

    // Wait deterministically for `rename_character` to reach `rename_to_exact_stem` while holding
    // its resolved scope locks — zero wall-clock timeout assumptions.
    tokio::time::timeout(Duration::from_secs(5), barrier.wait_entered())
        .await
        .expect("rename_character reached rename_to_exact_stem barrier");

    assert_eq!(
        barrier.observed_exact_stem.lock().unwrap().as_deref(),
        Some(auto_bob1),
        "auto-suffixed rename must target resolved stem `{auto_bob1}`"
    );
    assert!(
        try_lock_host_variable_scope_now(&character_scope_lock_key(auto_bob1)).is_none(),
        "resolved target stem lock `2_character:{auto_bob1}` MUST be held during rename_to_exact_stem"
    );
    assert!(
        try_lock_host_variable_scope_now(&character_scope_lock_key(auto_alice)).is_none(),
        "source stem lock `2_character:{auto_alice}` MUST be held during rename_to_exact_stem"
    );
    assert!(
        try_lock_host_variable_scope_now(&character_scope_lock_key(auto_bob)).is_some(),
        "un-suffixed `{auto_bob}` lock should NOT be held when collision resolved to `{auto_bob1}`"
    );

    barrier.release();
    let renamed_dto = rename_handle
        .await
        .expect("auto rename join")
        .expect("auto rename completes cleanly after barrier release");
    assert_eq!(renamed_dto.avatar, format!("{auto_bob1}.png"));
    assert!(
        try_lock_host_variable_scope_now(&character_scope_lock_key(auto_bob1)).is_some(),
        "resolved target stem lock MUST be released after rename completes"
    );
}

#[tokio::test]
async fn character_delete_reports_both_sql_failure_and_png_rollback_failure() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    // R9-17 (P2-R8-02): Delete SQL failure + PNG rollback failure MUST report BOTH errors.
    let del_double_fail = "DeleteDoubleFailR8";
    save_test_character(
        &fixture.character_repository,
        del_double_fail,
        "",
        json!({}),
    )
    .await;
    let chars_dir = temp.path().join("default-user").join("characters");

    fixture
        .sqlite_library
        .write_async(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER trg_double_fail_delete_r8
                 BEFORE DELETE ON characters
                 WHEN OLD.avatar = 'DeleteDoubleFailR8.png'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated sql delete failure r8');
                 END;",
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();

    // Deterministic cross-platform fault synchronization:
    // Hold an independent SQLite IMMEDIATE write transaction so `SqliteCharacterRepository::delete()`
    // invokes our writer connection's `busy_handler` strictly AFTER `fs::rename(file_path, staged_path)`
    // has completed. Inside the busy handler, remove the staged `.tauritavern-*.tmp` file and roll
    // back the blocker transaction so the `BEFORE DELETE` trigger fires and rollback `fs::rename`
    // deterministically fails with `NotFound` across macOS, Linux, and Windows (zero polling, zero EISDIR).
    let lock_conn = tt_adapter_storage_core::sqlite::rusqlite::Connection::open(
        fixture.sqlite_library.db_path(),
    )
    .expect("open independent SQLite lock connection");
    lock_conn
        .execute_batch("BEGIN IMMEDIATE;")
        .expect("acquire SQLite write lock");

    let removed_staged = Arc::new(AtomicBool::new(false));
    let removed_flag = Arc::clone(&removed_staged);
    let chars_dir_for_hook = chars_dir.clone();
    fixture
        .sqlite_library
        .write_async(move |conn| {
            let mut held_lock = Some(lock_conn);
            conn.busy_handler(Some(move |_retries| {
                if let Some(blocker) = held_lock.take() {
                    for entry in std::fs::read_dir(&chars_dir_for_hook).unwrap().flatten() {
                        if entry.file_name().to_str().is_some_and(|name| {
                            name.starts_with(".tauritavern-") && name.ends_with(".tmp")
                        }) {
                            std::fs::remove_file(entry.path()).unwrap();
                            removed_flag.store(true, Ordering::SeqCst);
                        }
                    }
                    let _ = blocker.execute_batch("ROLLBACK;");
                    drop(blocker);
                    return true;
                }
                false
            }))
            .expect("register deterministic busy_handler");
            Ok(())
        })
        .await
        .unwrap();

    let double_del_err = fixture
        .character_repository
        .delete(del_double_fail, false)
        .await
        .expect_err("double delete failure MUST return combined error");
    assert!(
        removed_staged.load(Ordering::SeqCst),
        "busy_handler must have deterministically intercepted and removed the staged PNG"
    );
    let double_del_msg = double_del_err.to_string();
    assert!(
        double_del_msg.contains("simulated sql delete failure r8")
            && double_del_msg.contains("additionally restoring staged PNG"),
        "delete error MUST report BOTH SQL failure AND PNG rollback failure, got: {double_del_msg}"
    );
}
