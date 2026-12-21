use std::sync::Arc;

use serde_json::{Map, Value, json};

use super::super::*;
use super::support::*;
use tt_adapter_storage_core::SqliteScriptRepository;
use tt_application::services::agent_identity::workspace_id_for_stable_chat_id;
use tt_contracts::tavern_helper::{
    TavernChatContextDto, TavernChatMessagePatchDto, TavernCreateChatMessageDto,
    TavernLorebookEntryInputDto, TavernVariableOptionDto, TavernVariableScopeDto,
};
use tt_domain::models::chat::{Chat, ChatMessage};
use tt_domain::models::chat_state::{SceneWorkingSet, set_swipe_state_id};
use tt_domain::models::script::{ScriptRecord, ScriptScopeKind, compute_script_sha256};
use tt_domain::models::world_info::SelectiveLogic;
use tt_ports::repositories::script_repository::ScriptRepository as _;
use tt_ports::repositories::settings_repository::SettingsRepository as _;

#[tokio::test]
async fn tavern_helper_partial_lorebook_and_integrity_workspace_key_unification() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    let char_name = "Alice";
    let chat_file = "integrity_unify.jsonl";
    let book = "CardBook";
    let integrity = "integrity-uuid-round12";
    save_test_character(&fixture.character_repository, char_name, book, json!({})).await;

    let chat_ref = AgentChatRef::Character {
        character_id: char_name.to_string(),
        file_name: chat_file.to_string(),
    };
    let expected_ws = workspace_id_for_stable_chat_id(&chat_ref, integrity).expect("workspace key");

    // 1. Partial community/ST lorebook entry create & update preserves extra_raw_json and refreshes L0/L1.
    let minimal_create: Vec<TavernLorebookEntryInputDto> = serde_json::from_value(json!([
        {
            "comment": "Vault",
            "keys": ["vault", "gold"],
            "content": "Ancient silver vault beneath the abbey."
        },
        {
            "name": "Gate",
            "key": ["gate"],
            "keysecondary": ["key"],
            "order": 33,
            "disable": true,
            "selectiveLogic": 2,
            "content": "Iron gate sealed by rune.",
            "extra_raw_json": "{\"customExtension\":77}"
        }
    ]))
    .expect("deserialize minimal community lorebook entries");

    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));

    let created = th
        .create_lorebook_entries(book, minimal_create)
        .await
        .expect("create minimal lorebook entries");
    assert_eq!(created.len(), 2);
    assert_eq!(created[0].comment, "Vault");
    assert_eq!(created[0].keys, vec!["vault", "gold"]);
    assert!(!created[0].l0_line.is_empty());
    assert_eq!(created[0].l1_card, created[0].content);
    assert!(created[0].token_count > 0);
    assert_eq!(created[1].comment, "Gate");
    assert_eq!(created[1].display_order, 33);
    assert!(created[1].disabled);
    assert_eq!(created[1].selective_logic, SelectiveLogic::NotAny);

    let gate_uid = created[1].uid;
    let partial_update: Vec<TavernLorebookEntryInputDto> = serde_json::from_value(json!([
        { "uid": gate_uid, "content": "Unlocked iron gate.", "enabled": true }
    ]))
    .expect("deserialize partial update");
    let updated = th
        .set_lorebook_entries(book, partial_update)
        .await
        .expect("partial set_lorebook_entries");
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].comment, "Gate");
    assert_eq!(updated[0].keys, vec!["gate"]);
    assert_eq!(updated[0].content, "Unlocked iron gate.");
    assert!(!updated[0].disabled);
    assert!(updated[0].extra_raw_json.contains("customExtension"));

    let missing_uid: Vec<TavernLorebookEntryInputDto> =
        serde_json::from_value(json!([{ "content": "No uid" }])).expect("deserialize");
    let missing_uid_err = th
        .set_lorebook_entries(book, missing_uid)
        .await
        .expect_err("set_lorebook_entries without uid must fail fast");
    assert!(missing_uid_err.to_string().contains("uid"));

    // 2. Seed an Agent-committed state version carrying a persist manifest under the integrity workspace key.
    let seed_manifest = json!({
        "version": 2,
        "stateId": "agent-persist-0",
        "runId": "run-seed",
        "baseStateId": null,
        "createdAt": "2026-01-01T00:00:00Z",
        "files": [],
        "directories": [],
        "changes": []
    })
    .to_string();
    let mut initial_vars = Map::new();
    initial_vars.insert("seed_flag".to_string(), json!("alive"));
    let agent_state = fixture
        .chat_state_service
        .commit_next_state(
            &expected_ws,
            None,
            Some("run-seed"),
            initial_vars,
            SceneWorkingSet::default(),
            Some(seed_manifest.clone()),
        )
        .await
        .expect("commit seed agent state");

    let mut msg0 = json!({
        "name": char_name,
        "is_user": false,
        "mes": "Welcome, traveler.",
        "swipe_id": 0,
        "swipes": ["Welcome, traveler."],
        "swipe_info": [{}]
    });
    set_swipe_state_id(&mut msg0, 0, &agent_state.state_id);

    save_test_chat_with_integrity(
        &fixture.chat_repository,
        char_name,
        chat_file,
        integrity,
        vec![serde_json::from_value::<ChatMessage>(msg0).expect("chat message")],
    )
    .await;

    // 3. Call TavernHelper WITHOUT passing `stable_chat_id` (only `chat_ref`).
    let ctx_without_stable = TavernChatContextDto {
        chat_ref: Some(chat_ref.clone()),
        stable_chat_id: None,
        character_name: Some(char_name.to_string()),
        user_name: Some("Traveler".to_string()),
        preset_name: None,
        message_id: Some(0),
        swipe_id: Some(0),
        ..Default::default()
    };
    let mut patch = Map::new();
    patch.insert("quest_rank".to_string(), json!("S"));
    let mutated = th
        .insert_or_assign_variables(
            &ctx_without_stable,
            patch,
            &TavernVariableOptionDto::default(),
        )
        .await
        .expect("TavernHelper variable mutation resolves workspace_key from header integrity");
    let committed_id = mutated.state_id.as_deref().expect("committed state id");
    assert_eq!(mutated.variables["seed_flag"], json!("alive"));
    assert_eq!(mutated.variables["quest_rank"], json!("S"));

    let stored = fixture
        .chat_state_service
        .get_state(&expected_ws, committed_id)
        .await
        .expect("read state")
        .expect("state must exist under canonical integrity workspace_key");
    assert_eq!(
        stored.persist_manifest_json.as_deref(),
        Some(seed_manifest.as_str())
    );
    assert_eq!(stored.variables["quest_rank"], json!("S"));

    let mut req = default_compile_request(chat_ref, integrity);
    req.user_name = Some("Traveler".to_string());
    req.inline_preset = Some(json!({
        "prompts": [
            {
                "identifier": "main",
                "role": "system",
                "content": "Rank is <%= getvar('quest_rank') %>"
            }
        ],
        "prompt_order": [{
            "character_id": 100001,
            "order": [
                { "identifier": "main", "enabled": true },
                { "identifier": "chatHistory", "enabled": true }
            ]
        }]
    }));
    let compiled = fixture
        .context_compiler
        .compile_chat_context(req)
        .await
        .expect("context compiler sees TavernHelper variable");
    let rendered_prompt = serde_json::to_string(&compiled.messages).expect("serialize compiled");
    assert!(
        rendered_prompt.contains("Rank is S"),
        "ContextCompiler must see variable written via TavernHelper without stableChatId: {rendered_prompt}"
    );

    // 4. Character chat missing `chat_metadata.integrity` with `stable_chat_id: None` must fail fast.
    let no_integrity_file = "missing_integrity.jsonl";
    let mut bad_chat = Chat::new("Traveler", char_name);
    bad_chat.file_name = Some(no_integrity_file.to_string());
    bad_chat.chat_metadata.integrity = None;
    fixture
        .chat_repository
        .save(&bad_chat)
        .await
        .expect("save chat without integrity");
    let missing_ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: char_name.to_string(),
            file_name: no_integrity_file.to_string(),
        }),
        stable_chat_id: None,
        ..Default::default()
    };
    let err = th
        .get_variables(&missing_ctx, &TavernVariableOptionDto::default())
        .await
        .expect_err(
            "missing chat_metadata.integrity must fail fast instead of fabricating workspace_key",
        );
    assert!(
        err.to_string().contains("chat_metadata.integrity"),
        "expected integrity validation error, got: {err}"
    );
}

#[tokio::test]
async fn tavern_helper_and_template_message_vars_are_strictly_swipe_isolated() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    let char_name = "Alice";
    let chat_file = "swipe_msg_vars.jsonl";
    let integrity = "integrity-swipe-isolation";
    save_test_character(
        &fixture.character_repository,
        char_name,
        "SwipeBook",
        json!({}),
    )
    .await;

    let msg0 = json!({
        "name": char_name,
        "is_user": false,
        "mes": "Swipe zero text",
        "swipe_id": 0,
        "swipes": ["Swipe zero text", "Swipe one text"],
        "swipe_info": [{}, {}],
        "extra": {
            "tauritavern": {
                "messageVars": { "origin": "legacy_s0" }
            }
        }
    });
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        char_name,
        chat_file,
        integrity,
        vec![serde_json::from_value::<ChatMessage>(msg0).expect("chat message")],
    )
    .await;

    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));
    let base_ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: char_name.to_string(),
            file_name: chat_file.to_string(),
        }),
        stable_chat_id: None,
        character_name: Some(char_name.to_string()),
        user_name: Some("Traveler".to_string()),
        preset_name: None,
        message_id: Some(0),
        swipe_id: None,
        ..Default::default()
    };

    let mut s1_patch = Map::new();
    s1_patch.insert("mood".to_string(), json!("berserk"));
    s1_patch.insert("phase".to_string(), json!(2));
    th.insert_or_assign_variables(
        &base_ctx,
        s1_patch,
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Message,
            message_id: Some(0),
            swipe_id: Some(1),
            ..Default::default()
        },
    )
    .await
    .expect("write swipe 1 message vars");

    let mut s0_patch = Map::new();
    s0_patch.insert("mood".to_string(), json!("calm"));
    th.insert_or_assign_variables(
        &base_ctx,
        s0_patch,
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Message,
            message_id: Some(0),
            swipe_id: Some(0),
            ..Default::default()
        },
    )
    .await
    .expect("write swipe 0 message vars");

    let read_s0 = th
        .get_variables(
            &base_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Message,
                message_id: Some(0),
                swipe_id: Some(0),
                ..Default::default()
            },
        )
        .await
        .expect("read swipe 0");
    assert_eq!(read_s0.variables["origin"], json!("legacy_s0"));
    assert_eq!(read_s0.variables["mood"], json!("calm"));
    assert!(read_s0.variables.get("phase").is_none());

    let read_s1 = th
        .get_variables(
            &base_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Message,
                message_id: Some(0),
                swipe_id: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect("read swipe 1");
    assert_eq!(read_s1.variables["mood"], json!("berserk"));
    assert_eq!(read_s1.variables["phase"], json!(2));
    assert!(read_s1.variables.get("origin").is_none());

    let mut side_req = default_output_side_effect_request(
        char_name,
        chat_file,
        integrity,
        0,
        "<% setvar('observed_mood', getvar('mood', { scope: 'message' })); setvar('tag', 's1_done', { scope: 'message' }); %>Ok",
    );
    side_req.active_character_id = None;
    side_req.active_character_name = None;
    side_req.swipe_id = 1;
    side_req.user_name = Some("Traveler".to_string());
    let side_effect = fixture
        .prompt_template_service
        .apply_output_side_effects(side_req)
        .await
        .expect("apply output side effects on swipe 1");
    assert!(side_effect.applied);
    assert_eq!(
        side_effect.next_variables["observed_mood"],
        json!("berserk")
    );
    assert_eq!(side_effect.next_message_vars["mood"], json!("berserk"));
    assert_eq!(side_effect.next_message_vars["tag"], json!("s1_done"));
    assert!(side_effect.next_message_vars.get("origin").is_none());
}

#[tokio::test]
async fn six_scope_variables_insert_only_and_mvu_macro_expansion_compile_end_to_end() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));

    let char_name = "MvuHeroine";
    let preset_name = "MvuPreset";
    let chat_file = "mvu-chat.jsonl";
    let stable_chat_id = "stable-mvu-1";

    let card_json = json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "name": char_name,
        "description": "Heroine",
        "personality": "",
        "scenario": "",
        "first_mes": "Hello",
        "mes_example": "",
        "data": {
            "name": char_name,
            "description": "Heroine",
            "personality": "",
            "scenario": "",
            "first_mes": "Hello",
            "mes_example": "",
            "extensions": {
                "tavern_helper": [
                    ["scripts", [{"id": "bg-mvu", "name": "MVU Engine"}]],
                    ["variables", {"rank": "S", "$meta": {"keep": true}}]
                ]
            }
        }
    });
    fixture
        .character_repository
        .create_with_avatar(char_name, &card_json.to_string(), None, None)
        .await
        .expect("create character");

    let preset_json = json!({
        "name": preset_name,
        "openai_max_context": 4096,
        "openai_max_tokens": 256,
        "prompts": [
            {
                "identifier": "main",
                "name": "Main",
                "role": "system",
                "content": "G={{get_global_variable::world.era}}|P={{get_preset_variable::tier}}|C={{get_character_variable::rank}}|Ch={{get_chat_variable::bag.0.item}}|M={{get_message_variable::stat_data.体力}}|YAML:\n{{format_message_variable::stat_data}}\nQUOTED:\n{{format_message_variable_quoted::stat_data}}",
                "system_prompt": true,
                "enabled": true
            }
        ],
        "prompt_order": [{
            "character_id": 100001,
            "order": [
                { "identifier": "main", "enabled": true },
                { "identifier": "chatHistory", "enabled": true }
            ]
        }],
        "extensions": {
            "tavern_helper": {
                "scripts": [{"id": "preset-script"}],
                "variales": { "tier": "legacy-tier" }
            }
        }
    });
    let preset_doc =
        JsonDocument::parse(serde_json::to_vec(&preset_json).unwrap().as_slice()).unwrap();
    fixture
        .preset_repository
        .save_preset(preset_name, &PresetType::OpenAI, preset_doc)
        .await
        .expect("save preset");

    let chat_ref = AgentChatRef::Character {
        character_id: char_name.to_string(),
        file_name: chat_file.to_string(),
    };
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        char_name,
        chat_file,
        stable_chat_id,
        vec![
            serde_json::from_value::<ChatMessage>(json!({
                "name": char_name,
                "is_user": false,
                "mes": "Floor 0 greeting",
                "swipes": ["Floor 0 greeting"],
                "swipe_id": 0,
                "swipe_info": [{ "extra": { "tauritavern": { "messageVars": { "floor": "zero" } } } }],
                "extra": { "tauritavern": { "messageVars": { "floor": "zero" } } }
            }))
            .expect("floor 0"),
            serde_json::from_value::<ChatMessage>(json!({
                "name": "Player",
                "is_user": true,
                "mes": "Check status",
                "swipes": ["Check status"],
                "swipe_id": 0,
                "swipe_info": [{}],
                "extra": {}
            }))
            .expect("floor 1"),
        ],
    )
    .await;

    let ctx = TavernChatContextDto {
        chat_ref: Some(chat_ref.clone()),
        stable_chat_id: Some(stable_chat_id.to_string()),
        character_id: Some(char_name.to_string()),
        character_name: Some(char_name.to_string()),
        user_name: Some("Player".to_string()),
        preset_name: Some(preset_name.to_string()),
        message_id: None,
        swipe_id: None,
        script_scope_kind: Some(ScriptScopeKind::Global),
        script_owner_id: Some(String::new()),
        script_id: Some("bg-mvu".to_string()),
        extension_id: Some("third-party/hud".to_string()),
    };

    // 1. Global scope + insertVariables (must not overwrite existing keys)
    th.replace_variables(
        &ctx,
        serde_json::from_value(json!({ "world": { "era": "Edo" } })).unwrap(),
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Global,
            ..Default::default()
        },
    )
    .await
    .expect("replace global");
    let inserted = th
        .insert_variables(
            &ctx,
            serde_json::from_value(
                json!({ "world": { "era": "OVERWRITE_BLOCKED", "moon": "full" } }),
            )
            .unwrap(),
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Global,
                ..Default::default()
            },
        )
        .await
        .expect("insert global");
    assert_eq!(
        inserted.variables.get("world").unwrap()["era"],
        json!("Edo")
    );
    assert_eq!(
        inserted.variables.get("world").unwrap()["moon"],
        json!("full")
    );

    // 2. Preset scope reads legacy `variales`, updates cleanly, and preserves `scripts`
    let preset_before = th
        .get_variables(
            &ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Preset,
                ..Default::default()
            },
        )
        .await
        .expect("get preset vars");
    assert_eq!(
        preset_before.variables.get("tier"),
        Some(&json!("legacy-tier"))
    );
    th.insert_or_assign_variables(
        &ctx,
        serde_json::from_value(json!({ "tier": "Mythic" })).unwrap(),
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Preset,
            ..Default::default()
        },
    )
    .await
    .expect("update preset vars");
    let reloaded_preset = fixture
        .preset_repository
        .get_preset(preset_name, &PresetType::OpenAI)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reloaded_preset
            .get::<Value>(&["extensions", "tavern_helper", "scripts"])
            .unwrap()
            .unwrap()[0]["id"],
        json!("preset-script")
    );

    // 3. Character scope reads tuple format, updates cleanly, and preserves `scripts`
    let char_before = th
        .get_variables(
            &ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Character,
                ..Default::default()
            },
        )
        .await
        .expect("get char vars");
    assert_eq!(char_before.variables.get("rank"), Some(&json!("S")));
    th.insert_or_assign_variables(
        &ctx,
        serde_json::from_value(json!({ "rank": "SS" })).unwrap(),
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Character,
            ..Default::default()
        },
    )
    .await
    .expect("update char vars");
    let updated_card = fixture
        .character_repository
        .find_by_name(char_name)
        .await
        .expect("reload char");
    assert_eq!(
        updated_card.data.extensions.get("tavern_helper").unwrap()["scripts"][0]["id"],
        json!("bg-mvu")
    );

    // 4. Chat scope
    th.replace_variables(
        &ctx,
        serde_json::from_value(json!({ "bag": [{ "item": "Katana" }] })).unwrap(),
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Chat,
            ..Default::default()
        },
    )
    .await
    .expect("replace chat vars");

    // 5. Message scope with negative index `-2` (floor 0) and `'latest'` (-1, floor 1)
    let floor_zero = th
        .get_variables(
            &ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Message,
                message_id: Some(-2),
                ..Default::default()
            },
        )
        .await
        .expect("get floor -2");
    assert_eq!(floor_zero.variables.get("floor"), Some(&json!("zero")));

    let oob = th
        .get_variables(
            &ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Message,
                message_id: Some(-3),
                ..Default::default()
            },
        )
        .await;
    assert!(
        oob.is_err(),
        "message_id outside [-len, len) must fail fast"
    );

    th.replace_variables(
        &ctx,
        serde_json::from_value(json!({
            "stat_data": {
                "$meta": { "extensible": true },
                "体力": "100/100",
                "好感度": [88, "挚友"]
            }
        }))
        .unwrap(),
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Message,
            message_id: Some(-1),
            ..Default::default()
        },
    )
    .await
    .expect("set latest message vars");

    // 6. Script (registered in SQLite) & Extension scopes
    let script_repo = SqliteScriptRepository::new(Arc::clone(&fixture.sqlite_library));
    script_repo
        .upsert(ScriptRecord {
            id: "bg-mvu".to_string(),
            scope_kind: ScriptScopeKind::Global,
            owner_id: String::new(),
            parent_id: None,
            is_folder: false,
            name: "BG MVU".to_string(),
            enabled: true,
            effective_enabled: true,
            content: "console.log('bg');".to_string(),
            content_sha256: compute_script_sha256("console.log('bg');"),
            approved_sha256: None,
            info: String::new(),
            button_enabled: true,
            buttons: Vec::new(),
            data: Map::new(),
            export_with: Default::default(),
            display_order: 0,
            updated_at_ms: 1,
        })
        .await
        .expect("register bg-mvu script");
    th.replace_variables(
        &ctx,
        serde_json::from_value(json!({ "tick": 7 })).unwrap(),
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Script,
            ..Default::default()
        },
    )
    .await
    .expect("set script vars");
    assert_eq!(
        th.get_variables(
            &ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Script,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .variables
        .get("tick"),
        Some(&json!(7))
    );

    th.replace_variables(
        &ctx,
        serde_json::from_value(json!({ "theme": "neon" })).unwrap(),
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Extension,
            ..Default::default()
        },
    )
    .await
    .expect("set extension vars");
    assert_eq!(
        th.get_variables(
            &ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Extension,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .variables
        .get("theme"),
        Some(&json!("neon"))
    );

    // 7. Compile chat context and verify all 5 prompt-visible variable macros + MVU `$meta` stripping
    let mut req = default_compile_request(chat_ref, stable_chat_id);
    req.preset_name = Some(preset_name.to_string());
    req.user_name = Some("Player".to_string());
    req.world_info_hard_token_cap = Some(1024);
    let compiled = fixture
        .context_compiler
        .compile_chat_context(req)
        .await
        .expect("compile MVU context");

    let system_text = compiled.messages[0]
        .parts
        .iter()
        .filter_map(|p| match p {
            AgentModelContentPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");

    assert!(
        system_text.contains("G=Edo|P=Mythic|C=SS|Ch=Katana|M=100/100"),
        "expected all 5 scopes expanded cleanly, got:\n{system_text}"
    );
    assert!(
        !system_text.contains("$meta"),
        "MVU $meta keys must be stripped recursively:\n{system_text}"
    );
    assert!(
        system_text.contains("YAML:\n体力: 100/100"),
        "expected unquoted YAML block:\n{system_text}"
    );
    assert!(
        system_text.contains("QUOTED:\n体力: \"100/100\""),
        "expected quoted YAML block:\n{system_text}"
    );
    assert!(
        system_text.contains("- \"挚友\""),
        "expected quoted array string item:\n{system_text}"
    );
}

#[tokio::test]
async fn tavern_helper_delete_occurred_and_swipe_bounds_validation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));

    let char_name = "SwipeBoundsHero";
    let chat_file = "swipe_bounds.jsonl";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        char_name,
        chat_file,
        "stable-swipe-bounds",
        vec![
            ChatMessage::user("User", "First turn"),
            ChatMessage::character(char_name, "Last assistant line"),
        ],
    )
    .await;

    let ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: char_name.to_string(),
            file_name: chat_file.to_string(),
        }),
        stable_chat_id: Some("stable-swipe-bounds".to_string()),
        character_id: Some(char_name.to_string()),
        character_name: Some(char_name.to_string()),
        message_id: Some(1),
        swipe_id: Some(0),
        ..Default::default()
    };

    // P1-14: delete_variable on missing key reports `delete_occurred == Some(false)`.
    let del_missing = th
        .delete_variable(
            &ctx,
            "does_not_exist",
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Message,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(del_missing.delete_occurred, Some(false));

    // P0-08: Out-of-bounds message-scope swipe rejected.
    let bad_msg_var_swipe = th
        .replace_variables(
            &ctx,
            serde_json::from_value(json!({ "x": 1 })).unwrap(),
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Message,
                swipe_id: Some(99),
                ..Default::default()
            },
        )
        .await;
    assert!(bad_msg_var_swipe.is_err());

    // P0-R2-01: Chat-scope write & set_chat_messages both reject OOB swipe_id without mutating swipe_info.
    let bad_chat_swipe = th
        .replace_variables(
            &ctx,
            serde_json::from_value(json!({ "oob": true })).unwrap(),
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                swipe_id: Some(99),
                ..Default::default()
            },
        )
        .await;
    assert!(bad_chat_swipe.is_err());

    let bad_msg_swipe = th
        .set_chat_messages(
            &ctx,
            vec![TavernChatMessagePatchDto {
                message_id: 1,
                swipe_id: Some(99),
                message: Some("Exploit".to_string()),
                name: None,
                role: None,
                is_hidden: None,
                swipes: None,
                extra: None,
            }],
        )
        .await;
    assert!(bad_msg_swipe.is_err());
    let reloaded = fixture
        .chat_repository
        .get_chat(char_name, chat_file)
        .await
        .unwrap();
    let msg1_val = serde_json::to_value(&reloaded.messages[1]).unwrap();
    assert!(
        msg1_val
            .get("swipe_info")
            .and_then(Value::as_array)
            .is_none_or(|si| si.len() <= 1)
    );

    // P1-R5-02: Standalone `swipe_id` on an empty chat MUST be rejected.
    let empty_char = "EmptyChatCharR5";
    let empty_chat_file = "empty_r5.jsonl";
    save_test_character(&fixture.character_repository, empty_char, "", json!({})).await;
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        empty_char,
        empty_chat_file,
        "stable-empty-r5",
        Vec::new(),
    )
    .await;
    let empty_ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: empty_char.to_string(),
            file_name: empty_chat_file.to_string(),
        }),
        stable_chat_id: Some("stable-empty-r5".to_string()),
        character_id: Some(empty_char.to_string()),
        character_name: Some(empty_char.to_string()),
        ..Default::default()
    };
    let swipe_oob = th
        .get_variables(
            &empty_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                swipe_id: Some(3),
                ..Default::default()
            },
        )
        .await;
    assert!(
        swipe_oob.is_err(),
        "standalone swipe_id on empty chat MUST fail validation"
    );
}

#[tokio::test]
async fn tavern_helper_floor_scope_isolation_optimistic_cas_and_structural_revision_tracking() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));

    let char_name = "FloorCasHero";
    let chat_file = "floor_cas.jsonl";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;

    let mut swipe_msg: ChatMessage = serde_json::from_value(json!({
        "name": char_name,
        "is_user": false,
        "mes": "Swipe zero text",
        "swipe_id": 0,
        "swipes": ["Swipe zero text", "Swipe one text"],
        "swipe_info": [{}, {}]
    }))
    .unwrap();
    swipe_msg.name = char_name.to_string();
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        char_name,
        chat_file,
        "stable-floor-cas",
        vec![ChatMessage::user("User", "Floor 0 user"), swipe_msg],
    )
    .await;

    let live_ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: char_name.to_string(),
            file_name: chat_file.to_string(),
        }),
        stable_chat_id: Some("stable-floor-cas".to_string()),
        character_id: Some(char_name.to_string()),
        character_name: Some(char_name.to_string()),
        message_id: Some(1),
        swipe_id: Some(0),
        ..Default::default()
    };

    // P1-R2-05: Historical floor Chat scope uses distinct key `chat:<id>:floor:0:0` vs live `chat:<id>`.
    let floor0_res = th
        .get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                message_id: Some(0),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(floor0_res.scope_key, "chat:stable-floor-cas:floor:0:0");
    let live_res = th
        .get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(live_res.scope_key, "chat:stable-floor-cas");

    // P1-R2-06: Optimistic CAS rejects stale expected_revision and succeeds on matching revision.
    let first_write = th
        .replace_variables(
            &live_ctx,
            serde_json::from_value(json!({ "branch": "swipe0" })).unwrap(),
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                expected_revision: Some(live_res.revision),
                ..Default::default()
            },
        )
        .await
        .expect("matching expected_revision succeeds");
    assert_eq!(first_write.scope_key, "chat:stable-floor-cas");
    assert!(first_write.revision > live_res.revision);

    let stale_err = th
        .replace_variables(
            &live_ctx,
            serde_json::from_value(json!({ "branch": "stale" })).unwrap(),
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                expected_revision: Some(live_res.revision),
                ..Default::default()
            },
        )
        .await
        .expect_err("stale expected_revision must fail with Conflict");
    assert!(matches!(stale_err, ApplicationError::Conflict(_)));

    // P1-R3-06: Non-active swipe 1 isolates from active swipe 0 and rejects OOB indices.
    let s1_before = th
        .get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                message_id: Some(1),
                swipe_id: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect("read non-active swipe 1");
    assert_eq!(s1_before.scope_key, "chat:stable-floor-cas:floor:1:1");
    assert!(
        s1_before.variables.get("branch").is_none(),
        "non-active swipe 1 must NOT leak active swipe 0 state"
    );

    let s1_write = th
        .replace_variables(
            &live_ctx,
            serde_json::from_value(json!({ "branch": "swipe1" })).unwrap(),
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                message_id: Some(1),
                swipe_id: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect("write non-active swipe 1");
    assert_eq!(s1_write.scope_key, "chat:stable-floor-cas:floor:1:1");
    let s0_after = th
        .get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(s0_after.variables.get("branch"), Some(&json!("swipe0")));

    assert!(
        th.get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                message_id: Some(99),
                ..Default::default()
            },
        )
        .await
        .is_err()
    );
    assert!(
        th.get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                message_id: Some(-99),
                ..Default::default()
            },
        )
        .await
        .is_err()
    );

    // Shrinking swipes without updating swipe_id fails fast when active swipe_id goes OOB.
    th.set_chat_messages(
        &live_ctx,
        vec![TavernChatMessagePatchDto {
            message_id: 1,
            swipe_id: Some(1),
            message: None,
            name: None,
            role: None,
            is_hidden: None,
            swipes: None,
            extra: None,
        }],
    )
    .await
    .expect("switch active swipe to 1");
    let shrink_err = th
        .set_chat_messages(
            &live_ctx,
            vec![TavernChatMessagePatchDto {
                message_id: 1,
                swipe_id: None,
                message: None,
                name: None,
                role: None,
                is_hidden: None,
                swipes: Some(vec!["Only swipe 0".to_string()]),
                extra: None,
            }],
        )
        .await;
    assert!(
        shrink_err.is_err(),
        "shrinking swipes below active swipe_id without updating swipe_id must fail fast"
    );

    // P1-R3-07: Structural chat append advances revision.
    let rev_before_append = th
        .get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                message_id: Some(-1),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .revision;
    th.create_chat_messages(
        &live_ctx,
        vec![TavernCreateChatMessageDto {
            role: "assistant".to_string(),
            name: Some(char_name.to_string()),
            message: "Appended message".to_string(),
            is_hidden: false,
            insert_at: None,
            extra: None,
        }],
    )
    .await
    .expect("append chat message");
    let rev_after_append = th
        .get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                message_id: Some(-1),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .revision;
    assert!(rev_after_append > rev_before_append);
}

#[tokio::test]
async fn tavern_helper_active_preset_resolution_and_context_snapshot_character_regexes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));

    let char_name = "SnapshotPresetHero";
    let chat_file = "snapshot_preset.jsonl";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        char_name,
        chat_file,
        "stable-snap-preset",
        vec![ChatMessage::user("User", "Hi")],
    )
    .await;

    let ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: char_name.to_string(),
            file_name: chat_file.to_string(),
        }),
        stable_chat_id: None,
        character_id: Some(char_name.to_string()),
        character_name: Some(char_name.to_string()),
        ..Default::default()
    };

    // P2-R3-01: get_context_snapshot computes real character_regexes_enabled from settings.
    let snap_before_regex = th.get_context_snapshot(&ctx).await.unwrap();
    assert!(!snap_before_regex.character_regexes_enabled);
    let mut settings_doc = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap()
        .settings;
    settings_doc
        .object_entry(&["extension_settings"])
        .unwrap()
        .set(
            "character_allowed_regex",
            &json!([format!("{char_name}.png")]),
        );
    fixture
        .settings_repository
        .save_user_settings(settings_doc)
        .await
        .unwrap();
    let snap_after_regex = th.get_context_snapshot(&ctx).await.unwrap();
    assert!(snap_after_regex.character_regexes_enabled);

    // P1-R5-05B: Active default preset from `oai_settings.preset_settings_openai` is resolved
    // when `ctx.preset_name` is `None`.
    let active_preset = "ActivePresetR5";
    fixture
        .preset_repository
        .save_preset(
            active_preset,
            &PresetType::OpenAI,
            JsonDocument::parse(
                &serde_json::to_vec(&json!({
                    "name": active_preset,
                    "extensions": { "tavern_helper": { "variables": { "p_init": 1 } } }
                }))
                .unwrap(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let mut stored_settings = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap();
    stored_settings
        .settings
        .object_entry(&["oai_settings"])
        .unwrap()
        .set("preset_settings_openai", &json!(active_preset));
    fixture
        .settings_repository
        .save_user_settings(stored_settings.settings)
        .await
        .unwrap();
    let preset_read = th
        .get_variables(
            &ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Preset,
                ..Default::default()
            },
        )
        .await
        .expect(
            "preset scope should resolve active preset from oai_settings.preset_settings_openai",
        );
    assert_eq!(preset_read.scope_key, format!("preset:{active_preset}"));
    assert_eq!(preset_read.variables.get("p_init"), Some(&json!(1)));
}
