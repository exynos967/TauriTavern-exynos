use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde_json::{Map, Value, json};

use super::super::*;
use super::support::*;
use tt_application::services::prompt_template_service::compute_output_idempotency_key;
use tt_contracts::tavern_helper::{
    TavernChatContextDto, TavernVariableOptionDto, TavernVariableScopeDto,
};
use tt_domain::models::chat::ChatMessage;
use tt_domain::models::chat_state::{SceneWorkingSet, chat_workspace_key};
use tt_domain::models::settings::revision::{GlobalVariableOp, GlobalVariablesUpdate};
use tt_ports::repositories::chat_state_repository::ChatStateBinding;
use tt_ports::repositories::settings_repository::SettingsRepository;

#[tokio::test]
async fn outbox_recovery_heals_failed_character_write_without_rerunning_ejs() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));

    // P1-R3-10: Outbox recovery heals failed auxiliary character write on retry WITHOUT re-running EJS.
    let char_name = "OutboxCharRetryHero";
    let chat_file = "outbox_char_retry.jsonl";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        char_name,
        chat_file,
        "stable-outbox-r3",
        vec![
            ChatMessage::user("User", "Turn 0"),
            ChatMessage::character(char_name, "Turn 1"),
        ],
    )
    .await;

    let flaky_char_repo = Arc::new(
        FaultInjectingCharacterRepo::new(fixture.character_repository.clone())
            .with_fail_write_card(1, "Simulated transient character card I/O failure"),
    );
    let flaky_tpl_svc = build_test_prompt_template_service(
        &fixture,
        fixture.world_info_repository.clone(),
        flaky_char_repo,
        fixture.preset_repository.clone(),
    );

    let aux_req = default_output_side_effect_request(
        char_name,
        chat_file,
        "stable-outbox-r3",
        1,
        "<% setvar('chat_once', (Number(getvar('chat_once') || 0)) + 1); setvar('char_once', (Number(getvar('char_once', { scope: 'character' }) || 0)) + 1, { scope: 'character' }); %>Recovered",
    );

    // Attempt 1: SQLite commits chat_once=1 with outbox, then simulated char write fails.
    assert!(
        flaky_tpl_svc
            .apply_output_side_effects(aux_req.clone())
            .await
            .is_err()
    );
    // Attempt 2: recovers pending character outbox WITHOUT re-evaluating EJS.
    let recovered = flaky_tpl_svc
        .apply_output_side_effects(aux_req.clone())
        .await
        .expect("retry heals pending auxiliary outbox");
    assert!(recovered.applied);
    assert_eq!(recovered.next_variables.get("chat_once"), Some(&json!(1)));
    assert!(
        recovered
            .committed_scopes
            .iter()
            .any(|s| s.scope == "character" && s.variables.get("char_once") == Some(&json!(1)))
    );
    // Attempt 3: fully drained -> pure idempotent no-op.
    let replayed = flaky_tpl_svc
        .apply_output_side_effects(aux_req)
        .await
        .expect("third call is pure idempotent no-op");
    assert!(!replayed.applied);
    assert!(replayed.committed_scopes.is_empty());

    let final_char_vars = th
        .get_variables(
            &TavernChatContextDto {
                character_id: Some(char_name.to_string()),
                ..Default::default()
            },
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Character,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(final_char_vars.variables.get("char_once"), Some(&json!(1)));
}

#[tokio::test]
async fn outbox_recovery_re_delivers_settings_transition_on_combined_global_and_character_retry() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    // P1-R4-08 (Outbox): Combined global + character output write recovers BOTH character var
    // and settings_revision_transition on retry.
    let char_name = "OutboxTransitionHeroR4";
    let chat_file = "outbox_tr_r4.jsonl";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        char_name,
        chat_file,
        "stable-outbox-r4",
        vec![ChatMessage::user("User", "Floor 0 user")],
    )
    .await;

    let settings_before_outbox = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap();
    let rev_before_outbox = settings_before_outbox.revision;
    let core_hash_before_outbox = settings_before_outbox.section_hashes.get("core").cloned();
    let flaky_char_repo = Arc::new(
        FaultInjectingCharacterRepo::new(fixture.character_repository.clone())
            .with_fail_write_card(1, "Transient card I/O fail"),
    );
    let flaky_tpl = build_test_prompt_template_service(
        &fixture,
        fixture.world_info_repository.clone(),
        flaky_char_repo,
        fixture.preset_repository.clone(),
    );
    let outbox_req = default_output_side_effect_request(
        char_name,
        chat_file,
        "stable-outbox-r4",
        0,
        "<% setvar('g_outbox', 99, { scope: 'global' }); setvar('c_outbox', 7, { scope: 'character' }); %>Both",
    );
    assert!(
        flaky_tpl
            .apply_output_side_effects(outbox_req.clone())
            .await
            .is_err()
    );
    let recovered = flaky_tpl
        .apply_output_side_effects(outbox_req)
        .await
        .expect("outbox retry recovers character + settings transition");
    assert!(recovered.applied);
    let recovered_tr = recovered
        .settings_revision_transition
        .expect("outbox retry MUST re-deliver committed settings_revision_transition");
    assert_eq!(recovered_tr.previous, rev_before_outbox);
    assert_eq!(
        recovered_tr.current, rev_before_outbox,
        "decoupled global variable outbox write must keep settings_sections revision invariant"
    );
    assert_eq!(
        recovered
            .next_global_variables
            .as_ref()
            .and_then(|g| g.get("g_outbox")),
        Some(&json!(99))
    );
    let settings_after_outbox = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap();
    assert_eq!(settings_after_outbox.revision, rev_before_outbox);
    assert_eq!(
        settings_after_outbox.section_hashes.get("core").cloned(),
        core_hash_before_outbox
    );
    assert_eq!(
        read_decoupled_global_variables(&fixture.sqlite_library)
            .await
            .get("g_outbox"),
        Some(&json!(99))
    );
    assert_core_section_excludes_global_variables(&fixture.sqlite_library).await;
}

#[tokio::test]
async fn outbox_recovery_three_scope_partial_retry_preserves_transition_and_intervening_globals() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));

    // P1-R5-06 & P1-R5-05B: 3-scope outbox (Global + Character + Preset via active settings preset)
    // where Character succeeds on attempt 1 and Preset fails, followed by an intervening global write:
    // retry recovers settings_revision_transition AND returns authoritative latest globals.
    let char_name = "ThreeScopeHeroR5";
    let chat_file = "three_scope_r5.jsonl";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        char_name,
        chat_file,
        "integrity-r5-3scope",
        vec![
            ChatMessage::user("User", "Start"),
            ChatMessage::character(char_name, "Reply"),
        ],
    )
    .await;

    let active_preset = "ActivePreset3ScopeR5";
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

    let flaky_preset_repo = Arc::new(FaultInjectingPresetRepo::new(
        fixture.preset_repository.clone(),
        1,
        "simulated preset save failure after character succeeded",
    ));
    let flaky_tpl = build_test_prompt_template_service(
        &fixture,
        fixture.world_info_repository.clone(),
        fixture.character_repository.clone(),
        flaky_preset_repo,
    );

    let rev_before_3scope = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap()
        .revision;
    let outbox_3scope_req = default_output_side_effect_request(
        char_name,
        chat_file,
        "integrity-r5-3scope",
        1,
        "<% setvar('g_3scope', 10, { scope: 'global' }); setvar('c_3scope', 20, { scope: 'character' }); setvar('p_3scope', 30, { scope: 'preset' }); %>3-scope outbox",
    );
    assert!(
        flaky_tpl
            .apply_output_side_effects(outbox_3scope_req.clone())
            .await
            .is_err(),
        "attempt 1 must fail on preset AFTER character already succeeded and rewrote pending_aux_json"
    );

    let ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: char_name.to_string(),
            file_name: chat_file.to_string(),
        }),
        character_id: Some(char_name.to_string()),
        character_name: Some(char_name.to_string()),
        ..Default::default()
    };
    let mut extra_global = Map::new();
    extra_global.insert("g_intervening".to_string(), json!(777));
    th.insert_or_assign_variables(
        &ctx,
        extra_global,
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Global,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let rev_after_intervening = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap()
        .revision;

    let recovered = flaky_tpl
        .apply_output_side_effects(outbox_3scope_req)
        .await
        .expect(
            "attempt 2 must drain remaining preset + recover transition & authoritative globals",
        );
    assert!(recovered.applied);
    let tr = recovered
        .settings_revision_transition
        .expect("3-scope partial outbox retry MUST NOT lose settings_revision_transition");
    assert_eq!(tr.previous, rev_before_3scope);
    assert_eq!(tr.current, rev_after_intervening);
    let rec_globals = recovered
        .next_global_variables
        .as_ref()
        .expect("must return authoritative current globals");
    assert_eq!(rec_globals.get("g_3scope"), Some(&json!(10)));
    assert_eq!(
        rec_globals.get("g_intervening"),
        Some(&json!(777)),
        "recovered globals MUST reflect latest authoritative SQLite globals, never stale pre-intervening snapshot"
    );
    let preset_after = th
        .get_variables(
            &ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Preset,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(preset_after.variables.get("p_3scope"), Some(&json!(30)));
}

#[tokio::test]
async fn outbox_recovery_merges_concurrent_preset_writes_and_retains_outbox_on_settings_read_failure()
 {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));

    // P1-R6-07, P1-R6-08 & R8-10 (P1-R7-07):
    // (a) Outbox retry merges incremental Preset ops onto concurrent `{ newValue: 777 }` write;
    // (b) When global settings read fails AFTER preset succeeded, outbox stays persisted (with
    //     preset already cleared) so attempt 3 recovers transition + all 3 scopes without re-saving preset.
    let ws_char = "OutboxMergeHeroR6";
    let ws_file = "outbox_merge_r6.jsonl";
    save_test_character(&fixture.character_repository, ws_char, "", json!({})).await;
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        ws_char,
        ws_file,
        "integrity-r6-merge",
        vec![
            ChatMessage::user("User", "Hello"),
            ChatMessage::character(ws_char, "World"),
        ],
    )
    .await;

    let merge_preset = "OutboxMergePresetR6";
    fixture
        .preset_repository
        .save_preset(
            merge_preset,
            &PresetType::OpenAI,
            JsonDocument::parse(
                &serde_json::to_vec(&json!({
                    "name": merge_preset,
                    "extensions": { "tavern_helper": { "variables": { "count": 1 } } }
                }))
                .unwrap(),
            )
            .unwrap(),
        )
        .await
        .unwrap();

    let flaky_preset = Arc::new(FaultInjectingPresetRepo::new(
        fixture.preset_repository.clone(),
        1,
        "simulated preset save failure R6",
    ));
    let r6_tpl = build_test_prompt_template_service(
        &fixture,
        fixture.world_info_repository.clone(),
        fixture.character_repository.clone(),
        flaky_preset.clone(),
    );

    let settings_before_r6_outbox = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap();
    let rev_before_r6_outbox = settings_before_r6_outbox.revision;
    let core_hash_before_r6_outbox = settings_before_r6_outbox
        .section_hashes
        .get("core")
        .cloned();
    let mut r6_outbox_req = default_output_side_effect_request(
        ws_char,
        ws_file,
        "integrity-r6-merge",
        1,
        "<% setvar('g_r6_out', 42, { scope: 'global' }); setvar('c_r6_out', 99, { scope: 'character' }); setvar('count', 2, { scope: 'preset' }); %>R6 merge",
    );
    r6_outbox_req.preset_name = Some(merge_preset.to_string());

    // Attempt 1: commits SQLite (global `g_r6_out = 42`), FAILS on preset save.
    assert!(
        r6_tpl
            .apply_output_side_effects(r6_outbox_req.clone())
            .await
            .is_err()
    );
    assert_eq!(flaky_preset.save_calls.load(Ordering::SeqCst), 1);

    // Concurrent user preset write adds `{ newValue: 777 }` BEFORE retry.
    let mut preset_concurrent = Map::new();
    preset_concurrent.insert("newValue".to_string(), json!(777));
    th.insert_or_assign_variables(
        &TavernChatContextDto {
            preset_name: Some(merge_preset.to_string()),
            ..Default::default()
        },
        preset_concurrent,
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Preset,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Attempt 2: Preset save SUCCEEDS, THEN real SQLite decoupled `global_variables_v1` read FAILS.
    let globals_key =
        tt_adapter_storage_core::SqliteSettingsRepository::GLOBAL_VARIABLES_NATIVE_KEY;
    let saved_globals_raw: String = fixture
        .sqlite_library
        .write_async(move |conn| {
            let orig: String = conn
                .query_row(
                    "SELECT raw_json FROM native_settings WHERE key = ?1",
                    [globals_key],
                    |r| r.get(0),
                )
                .unwrap();
            conn.execute(
                "UPDATE native_settings SET raw_json = '\"corrupt\"' WHERE key = ?1",
                [globals_key],
            )
            .unwrap();
            Ok(orig)
        })
        .await
        .unwrap();
    assert!(
        r6_tpl
            .apply_output_side_effects(r6_outbox_req.clone())
            .await
            .is_err(),
        "global authoritative read failure MUST propagate fail-fast and retain outbox"
    );
    fixture
        .sqlite_library
        .write_async(move |conn| {
            conn.execute(
                "UPDATE native_settings SET raw_json = ?1 WHERE key = ?2",
                [saved_globals_raw.as_str(), globals_key],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(flaky_preset.save_calls.load(Ordering::SeqCst), 2);

    let merged_preset = th
        .get_variables(
            &TavernChatContextDto {
                preset_name: Some(merge_preset.to_string()),
                ..Default::default()
            },
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Preset,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(merged_preset.variables.get("count"), Some(&json!(2)));
    assert_eq!(
        merged_preset.variables.get("newValue"),
        Some(&json!(777)),
        "outbox retry MUST merge incremental ops without clobbering concurrent preset keys"
    );

    // Attempt 3: recovers transition & ALL THREE committed scopes without re-saving preset.
    let final_recovered = r6_tpl
        .apply_output_side_effects(r6_outbox_req)
        .await
        .expect("attempt 3 must recover retained global transition & globals");
    assert!(final_recovered.applied);
    assert_eq!(
        flaky_preset.save_calls.load(Ordering::SeqCst),
        2,
        "already-drained preset MUST NOT be re-saved on attempt 3"
    );
    let tr = final_recovered
        .settings_revision_transition
        .expect("attempt 3 must recover committed settings_revision_transition");
    assert_eq!(tr.previous, rev_before_r6_outbox);
    assert_eq!(
        tr.current, rev_before_r6_outbox,
        "decoupled global variable outbox write must keep settings_sections revision invariant"
    );
    let settings_after_r6 = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap();
    assert_eq!(settings_after_r6.revision, rev_before_r6_outbox);
    assert_eq!(
        settings_after_r6.section_hashes.get("core").cloned(),
        core_hash_before_r6_outbox
    );
    assert_eq!(
        read_decoupled_global_variables(&fixture.sqlite_library)
            .await
            .get("g_r6_out"),
        Some(&json!(42))
    );
    assert_core_section_excludes_global_variables(&fixture.sqlite_library).await;
    assert_eq!(
        final_recovered
            .next_global_variables
            .as_ref()
            .and_then(|g| g.get("g_r6_out")),
        Some(&json!(42))
    );
    let recovered_char_scope = final_recovered
        .committed_scopes
        .iter()
        .find(|s| s.scope == "character" && s.scope_key == format!("character:{ws_char}"))
        .expect("attempt 3 recovery MUST include previously drained character scope");
    assert_eq!(
        recovered_char_scope.variables.get("c_r6_out"),
        Some(&json!(99))
    );
    let recovered_preset_scope = final_recovered
        .committed_scopes
        .iter()
        .find(|s| s.scope == "preset" && s.scope_key == format!("preset:{merge_preset}"))
        .expect("attempt 3 recovery MUST include previously drained preset scope");
    assert_eq!(
        recovered_preset_scope.variables.get("count"),
        Some(&json!(2))
    );
    assert_eq!(
        recovered_preset_scope.variables.get("newValue"),
        Some(&json!(777))
    );
    let recovered_global_scope = final_recovered
        .committed_scopes
        .iter()
        .find(|s| s.scope == "global" && s.scope_key == "global")
        .expect("attempt 3 recovery MUST include global scope");
    assert_eq!(
        recovered_global_scope.variables.get("g_r6_out"),
        Some(&json!(42))
    );
}

#[tokio::test]
async fn outbox_replay_array_element_delete_does_not_double_delete() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));

    // R8-11 (P1-R7-08): Array element deletion `delvar('items[0]')` MUST NOT double-delete when
    // preset save succeeds and subsequent outbox clearing fails before retry.
    let alice = "ArrayDelHeroR7";
    let chat_file = "arr_del_r7.jsonl";
    save_test_character(&fixture.character_repository, alice, "", json!({})).await;
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        alice,
        chat_file,
        "integrity-r7-arr-del",
        vec![
            ChatMessage::user("User", "Hello"),
            ChatMessage::character(alice, "Hi"),
        ],
    )
    .await;

    let arr_preset = "ArrayDelIdempotentR7";
    fixture
        .preset_repository
        .save_preset(
            arr_preset,
            &PresetType::OpenAI,
            JsonDocument::parse(
                &serde_json::to_vec(&json!({
                    "name": arr_preset,
                    "extensions": {
                        "tavern_helper": {
                            "variables": { "items": ["A", "B", "C"] }
                        }
                    }
                }))
                .unwrap(),
            )
            .unwrap(),
        )
        .await
        .unwrap();

    let tpl_svc = build_test_prompt_template_service(
        &fixture,
        fixture.world_info_repository.clone(),
        fixture.character_repository.clone(),
        fixture.preset_repository.clone(),
    );
    let mut del_req = default_output_side_effect_request(
        alice,
        chat_file,
        "integrity-r7-arr-del",
        1,
        "<% delvar('items[0]', { scope: 'preset' }); %>Del0",
    );
    del_req.preset_name = Some(arr_preset.to_string());
    let first_del = tpl_svc
        .apply_output_side_effects(del_req.clone())
        .await
        .expect("first array delete succeeds");
    assert!(first_del.applied);

    let replayed_outbox = json!({
        "presetOps": [arr_preset, [{ "op": "delete", "key": "items[0]" }]]
    })
    .to_string();
    fixture
        .sqlite_library
        .write_async({
            let idem = first_del.idempotency_key.clone();
            move |conn| {
                conn.execute(
                    "UPDATE chat_output_side_effects SET pending_aux_json = ?1 WHERE idempotency_key = ?2",
                    [&replayed_outbox, &idem],
                )
                .unwrap();
                Ok(())
            }
        })
        .await
        .unwrap();
    let _retry_del = tpl_svc
        .apply_output_side_effects(del_req)
        .await
        .expect("retry after simulated outbox clear failure succeeds");
    let items_after = th
        .get_variables(
            &TavernChatContextDto {
                preset_name: Some(arr_preset.to_string()),
                ..Default::default()
            },
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Preset,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        items_after.variables.get("items"),
        Some(&json!(["B", "C"])),
        "retrying delvar('items[0]') MUST NOT double-delete to ['C']"
    );
}

#[tokio::test]
async fn outbox_pending_keys_survive_fifo_eviction_past_64_ops_for_preset_and_character() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));

    // R9-11 (P1-R8-06): Unfinished outbox idempotency key for BOTH Preset AND Character MUST
    // NOT be evicted by 64+ subsequent operations on the same asset, preventing duplicate delvar.
    let fifo_preset = "FifoProtectedPresetR8";
    fixture
        .preset_repository
        .save_preset(
            fifo_preset,
            &PresetType::OpenAI,
            JsonDocument::parse(
                &serde_json::to_vec(&json!({
                    "name": fifo_preset,
                    "extensions": {
                        "tavern_helper": {
                            "variables": { "items": ["A", "B", "C"] }
                        }
                    }
                }))
                .unwrap(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let fifo_char = "FifoProtectedCharR8";
    save_test_character(&fixture.character_repository, fifo_char, "", json!({})).await;
    let mut init_fifo_char_vars = Map::new();
    init_fifo_char_vars.insert("items".to_string(), json!(["X", "Y", "Z"]));
    th.replace_variables(
        &TavernChatContextDto {
            character_id: Some(fifo_char.to_string()),
            ..Default::default()
        },
        init_fifo_char_vars,
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Character,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let fifo_chat_file = "r8_fifo.jsonl";
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        fifo_char,
        fifo_chat_file,
        "integrity-r8-fifo",
        vec![
            ChatMessage::user("User", "Start"),
            ChatMessage::character(fifo_char, "Go"),
        ],
    )
    .await;

    let tpl_svc = build_test_prompt_template_service(
        &fixture,
        fixture.world_info_repository.clone(),
        fixture.character_repository.clone(),
        fixture.preset_repository.clone(),
    );
    let mut k_req = default_output_side_effect_request(
        fifo_char,
        fifo_chat_file,
        "integrity-r8-fifo",
        1,
        "<% delvar('items[0]', { scope: 'preset' }); delvar('items[0]', { scope: 'character' }); %>K",
    );
    k_req.preset_name = Some(fifo_preset.to_string());
    let k_first = tpl_svc
        .apply_output_side_effects(k_req.clone())
        .await
        .unwrap();
    let k_pending_aux = json!({
        "characterOps": [fifo_char, [{ "op": "delete", "key": "items[0]" }]],
        "presetOps": [fifo_preset, [{ "op": "delete", "key": "items[0]" }]]
    })
    .to_string();
    fixture
        .sqlite_library
        .write_async({
            let idem = k_first.idempotency_key.clone();
            move |conn| {
                conn.execute(
                    "UPDATE chat_output_side_effects SET pending_aux_json = ?1 WHERE idempotency_key = ?2",
                    [&k_pending_aux, &idem],
                )
                .unwrap();
                Ok(())
            }
        })
        .await
        .unwrap();

    for i in 0..70usize {
        let mut other_req = default_output_side_effect_request(
            fifo_char,
            fifo_chat_file,
            "integrity-r8-fifo",
            1,
            format!(
                "<% setvar('tick', {i}, {{ scope: 'preset' }}); setvar('tick', {i}, {{ scope: 'character' }}); %>Other-{i}"
            ),
        );
        other_req.preset_name = Some(fifo_preset.to_string());
        tpl_svc
            .apply_output_side_effects(other_req)
            .await
            .expect("intervening op succeeds");
    }

    tpl_svc
        .apply_output_side_effects(k_req)
        .await
        .expect("retry K after 70 intervening ops succeeds");
    let preset_after_70 = th
        .get_variables(
            &TavernChatContextDto {
                preset_name: Some(fifo_preset.to_string()),
                ..Default::default()
            },
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Preset,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let char_after_70 = th
        .get_variables(
            &TavernChatContextDto {
                character_id: Some(fifo_char.to_string()),
                ..Default::default()
            },
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Character,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        preset_after_70.variables.get("items"),
        Some(&json!(["B", "C"])),
        "preset pending outbox key MUST NOT be evicted after 70 intervening ops"
    );
    assert_eq!(
        char_after_70.variables.get("items"),
        Some(&json!(["Y", "Z"])),
        "character pending outbox key MUST NOT be evicted after 70 intervening ops"
    );
}

#[tokio::test]
async fn outbox_replay_retains_pending_aux_when_preset_array_growth_exceeds_limit() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));

    // R8-12 (P1-R7-09): Outbox replay MUST fail & retain outbox when concurrent array shrink
    // causes `items[499]` to exceed `MAX_VARIABLE_ARRAY_GROWTH = 256`.
    let alice = "ArrayGrowthHeroR7";
    let chat_file = "arr_grow_r7.jsonl";
    save_test_character(&fixture.character_repository, alice, "", json!({})).await;
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        alice,
        chat_file,
        "integrity-r7-grow",
        vec![
            ChatMessage::user("User", "Hello"),
            ChatMessage::character(alice, "Hi"),
        ],
    )
    .await;

    let grow_preset = "ArrayGrowthFailR7";
    let init_500: Vec<Value> = (0..500).map(|i| json!(i)).collect();
    fixture
        .preset_repository
        .save_preset(
            grow_preset,
            &PresetType::OpenAI,
            JsonDocument::parse(
                &serde_json::to_vec(&json!({
                    "name": grow_preset,
                    "extensions": {
                        "tavern_helper": {
                            "variables": { "items": init_500 }
                        }
                    }
                }))
                .unwrap(),
            )
            .unwrap(),
        )
        .await
        .unwrap();

    let flaky_preset = Arc::new(FaultInjectingPresetRepo::new(
        fixture.preset_repository.clone(),
        1,
        "fail attempt 1",
    ));
    let flaky_grow_tpl = build_test_prompt_template_service(
        &fixture,
        fixture.world_info_repository.clone(),
        fixture.character_repository.clone(),
        flaky_preset,
    );
    let mut grow_req = default_output_side_effect_request(
        alice,
        chat_file,
        "integrity-r7-grow",
        1,
        "<% setvar('items[499]', 42, { scope: 'preset' }); %>Grow499",
    );
    grow_req.preset_name = Some(grow_preset.to_string());
    assert!(
        flaky_grow_tpl
            .apply_output_side_effects(grow_req.clone())
            .await
            .is_err()
    );

    let mut shrunk = Map::new();
    shrunk.insert("items".to_string(), json!([]));
    th.replace_variables(
        &TavernChatContextDto {
            preset_name: Some(grow_preset.to_string()),
            ..Default::default()
        },
        shrunk,
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Preset,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let grow_err = flaky_grow_tpl
        .apply_output_side_effects(grow_req)
        .await
        .expect_err("out-of-bounds array growth during outbox replay MUST fail explicitly");
    assert!(matches!(grow_err, ApplicationError::ValidationError(_)));

    let grow_chat_ref = AgentChatRef::Character {
        character_id: alice.to_string(),
        file_name: chat_file.to_string(),
    };
    let expected_grow_ws = chat_workspace_key("character", "integrity-r7-grow");
    let expected_grow_idem = compute_output_idempotency_key(
        &grow_chat_ref,
        "integrity-r7-grow",
        1,
        0,
        "<% setvar('items[499]', 42, { scope: 'preset' }); %>Grow499",
    );
    let remaining_outbox: Option<String> = fixture
        .sqlite_library
        .read_async({
            let ws = expected_grow_ws.clone();
            let idem = expected_grow_idem.clone();
            move |conn| {
                let pending: Option<String> = conn
                    .query_row(
                        "SELECT pending_aux_json FROM chat_output_side_effects
                         WHERE workspace_key = ?1 AND idempotency_key = ?2",
                        [&ws, &idem],
                        |r| r.get(0),
                    )
                    .unwrap();
                Ok(pending)
            }
        })
        .await
        .unwrap();
    let parsed_outbox: Value = serde_json::from_str(
        remaining_outbox
            .as_deref()
            .expect("failed outbox replay MUST retain target pending_aux_json"),
    )
    .expect("pending_aux_json must be valid JSON");
    assert_eq!(
        parsed_outbox
            .get("presetOps")
            .and_then(|v| v.get(0))
            .and_then(Value::as_str),
        Some(grow_preset),
        "failed outbox replay MUST retain the exact target (workspace_key, idempotency_key) pending_aux_json, got: {parsed_outbox}"
    );
    assert!(
        parsed_outbox
            .get("presetOps")
            .and_then(|v| v.get(1))
            .and_then(Value::as_array)
            .is_some_and(|ops| ops.iter().any(|op| {
                op.get("key")
                    .and_then(Value::as_str)
                    .is_some_and(|k| k.contains("items") && k.contains("499"))
            })),
        "retained pending_aux_json MUST carry the exact failed preset op, got: {parsed_outbox}"
    );
}

#[tokio::test]
async fn atomic_output_commit_rolls_back_tx_when_global_array_growth_exceeds_limit() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    // R9-12 (P1-R8-07): Global variable out-of-bounds array growth replay MUST abort the ENTIRE
    // SQLite atomic transaction (rolling back chat state version AND idempotency row).
    let char_name = "GlobalGrowthHeroR8";
    let chat_file = "r8_global_grow.jsonl";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        char_name,
        chat_file,
        "integrity-r8-global-grow",
        vec![
            ChatMessage::user("User", "Start"),
            ChatMessage::character(char_name, "Go"),
        ],
    )
    .await;

    let mut empty_global = Map::new();
    empty_global.insert("items".to_string(), json!([]));
    fixture
        .chat_state_service
        .set_global_variables(empty_global)
        .await
        .unwrap();

    let global_ws = chat_workspace_key("character", "integrity-r8-global-grow");
    let global_oob_idem = "r9-12-global-oob-tx-abort";
    let global_oob_err = fixture
        .chat_state_service
        .commit_output_side_effect_atomic(
            &global_ws,
            global_oob_idem,
            None,
            None,
            Map::from_iter([("should_rollback".to_string(), json!(true))]),
            SceneWorkingSet::default(),
            None,
            Some(GlobalVariablesUpdate::Patch(vec![GlobalVariableOp::Set {
                key: "items[499]".to_string(),
                value: json!(42),
            }])),
            ChatStateBinding {
                chat_ref: AgentChatRef::Character {
                    character_id: char_name.to_string(),
                    file_name: chat_file.to_string(),
                },
                message_index: 1,
                swipe_id: 0,
                message_variables: None,
                allow_append_next_swipe: false,
                bind_chat_state_pointer: true,
            },
            None,
        )
        .await
        .expect_err("global array growth > 256 MUST fail SQLite commit_output_side_effect_atomic");
    assert!(
        matches!(global_oob_err, ApplicationError::ValidationError(_)),
        "expected ValidationError for global array growth violation, got: {global_oob_err:?}"
    );
    let recorded_after_oob = fixture
        .chat_state_service
        .get_output_side_effect_record(&global_ws, global_oob_idem)
        .await
        .unwrap();
    assert!(
        recorded_after_oob.is_none(),
        "failed global replay MUST roll back chat_output_side_effects idempotency record in same tx"
    );
}
