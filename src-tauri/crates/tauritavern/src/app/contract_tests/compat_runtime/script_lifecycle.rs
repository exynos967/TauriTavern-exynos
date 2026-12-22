use std::sync::Arc;

use serde_json::{Value, json};

use super::super::*;
use super::support::*;
use tt_adapter_storage_core::sqlite::character_replace_quarantine_key;
use tt_adapter_storage_core::sqlite::migration::sha256_hex;
use tt_application::dto::character_dto::{
    DeleteCharacterDto, ExportCharacterContentDto, ImportCharacterDto, RenameCharacterDto,
    ReplaceCharacterDto,
};
use tt_application::services::preset_service::PresetService;
use tt_contracts::tavern_helper::{
    TavernChatContextDto, TavernGenerateConfigDto, TavernVariableOptionDto, TavernVariableScopeDto,
};
use tt_domain::models::chat::ChatMessage;
use tt_domain::models::script::{ScriptButton, ScriptKey, ScriptScopeKind};
use tt_ports::repositories::character_repository::CharacterRepository;

#[tokio::test]
async fn script_service_auto_seeds_unapproved_card_scripts_binds_data_json_and_sanitizes_exports() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let (script_repo, script_service) = build_test_script_service(&fixture);
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));
    let char_svc =
        build_test_character_service(&fixture, temp.path(), Some(Arc::clone(&script_service)));

    let char_name = "ScriptCard";
    let card_json = json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "name": char_name,
        "description": "Has background MVU script",
        "personality": "",
        "scenario": "",
        "first_mes": "Hi",
        "mes_example": "",
        "data": {
            "name": char_name,
            "description": "Has background MVU script",
            "personality": "",
            "scenario": "",
            "first_mes": "Hi",
            "mes_example": "",
            "extensions": {
                "TavernHelper_scripts": [{ "type": "script", "id": "legacy-leak", "data": { "secret": "LEAK" } }],
                "tavern_helper": [
                    ["scripts", [{
                        "type": "script",
                        "id": "char-mvu-1",
                        "name": "MVU Auto Tracker",
                        "enabled": true,
                        "content": "import { z } from 'zod';\nconst s = z.object({ hp: z.number() });",
                        "button": {
                            "enabled": true,
                            "buttons": [{ "name": "Recalc", "visible": true }]
                        },
                        "data": { "seed": 1 },
                        "export_with": { "data": false, "button": true }
                    }]]
                ]
            }
        }
    });
    fixture
        .character_repository
        .create_with_avatar(char_name, &card_json.to_string(), None, None)
        .await
        .expect("create script character");

    // 1. First list auto-imports from card, strictly unapproved (`approved_sha256 = None`).
    let active = script_service
        .list_active_scripts(None, Some(char_name))
        .await
        .expect("list active scripts");
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, "char-mvu-1");
    assert!(!active[0].is_approved());
    assert!(!active[0].is_runnable());

    // 2. Approving exact SHA-256 enables execution; TavernHelper script scope writes straight to `scripts.data_json`.
    let key = ScriptKey::new(ScriptScopeKind::Character, char_name, "char-mvu-1").unwrap();
    let approved = script_service
        .approve_script(&key, &active[0].content_sha256)
        .await
        .expect("approve script");
    assert!(approved.is_runnable());

    let ctx = TavernChatContextDto {
        character_id: Some(char_name.to_string()),
        character_name: Some(char_name.to_string()),
        script_scope_kind: Some(ScriptScopeKind::Character),
        script_owner_id: Some(char_name.to_string()),
        script_id: Some("char-mvu-1".to_string()),
        ..Default::default()
    };
    th.insert_or_assign_variables(
        &ctx,
        serde_json::from_value(json!({ "runtimeSecret": "do-not-export" })).unwrap(),
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Script,
            ..Default::default()
        },
    )
    .await
    .expect("persist script variable to scripts.data_json");

    let persisted_data = script_repo
        .get_data(&key)
        .await
        .expect("read scripts.data_json")
        .expect("row exists");
    assert_eq!(
        persisted_data.get("runtimeSecret"),
        Some(&json!("do-not-export"))
    );

    // 3. Updating buttons and exporting via both ScriptService AND CharacterService honors
    // `export_with: { data: false, button: true }` and strips legacy `TavernHelper_scripts` (P0-07).
    script_service
        .update_script_buttons(
            &key,
            vec![ScriptButton {
                name: "Force Sync".to_string(),
                visible: true,
            }],
        )
        .await
        .expect("update buttons");
    let exported = script_service
        .export_scope_scripts(ScriptScopeKind::Character, char_name)
        .await
        .expect("export scripts");
    assert_eq!(exported[0]["data"], json!({}));
    assert_eq!(
        exported[0]["button"]["buttons"][0]["name"],
        json!("Force Sync")
    );

    let exported_card = char_svc
        .export_character_content(ExportCharacterContentDto {
            name: char_name.to_string(),
            format: "json".to_string(),
        })
        .await
        .expect("export character json");
    let exported_val: Value = serde_json::from_slice(&exported_card.data).unwrap();
    let exported_ext = &exported_val["data"]["extensions"];
    assert!(exported_ext.get("TavernHelper_scripts").is_none());
    assert_eq!(
        exported_ext["tavern_helper"]["scripts"][0]["data"],
        json!({})
    );
    assert_eq!(
        exported_ext["tavern_helper"]["scripts"][0]["button"]["buttons"][0]["name"],
        json!("Force Sync")
    );

    // 4. Deleting the script does NOT resurrect it from the card on subsequent opens.
    assert_eq!(script_service.delete_script(&key).await.unwrap(), 1);
    let after_delete = script_service
        .list_active_scripts(None, Some(char_name))
        .await
        .expect("re-list after delete");
    assert!(after_delete.is_empty());
}

#[tokio::test]
async fn script_lifecycle_tracks_character_replace_rename_delete_and_preset_delete() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let (script_repo, script_service) = build_test_script_service(&fixture);
    let char_svc =
        build_test_character_service(&fixture, temp.path(), Some(Arc::clone(&script_service)));
    let preset_svc = PresetService::new(fixture.preset_repository.clone())
        .with_script_service(Arc::clone(&script_service));

    let make_script_card = |name: &str, script_code: &str| {
        json!({
            "spec": "chara_card_v2",
            "spec_version": "2.0",
            "name": name,
            "description": "Lifecycle test",
            "personality": "",
            "scenario": "",
            "first_mes": "Hi",
            "mes_example": "",
            "data": {
                "name": name,
                "description": "Lifecycle test",
                "personality": "",
                "scenario": "",
                "first_mes": "Hi",
                "mes_example": "",
                "extensions": {
                    "tavern_helper": {
                        "scripts": [{
                            "type": "script",
                            "id": "life-1",
                            "name": "Life",
                            "enabled": true,
                            "content": script_code
                        }]
                    }
                }
            }
        })
    };

    // P1-R2-10: Character replace/rename/delete and Preset delete clean up / migrate scripts atomically.
    let life_char = "ScriptLifecycleChar";
    fixture
        .character_repository
        .create_with_avatar(
            life_char,
            &make_script_card(life_char, "console.log(1);").to_string(),
            None,
            None,
        )
        .await
        .unwrap();
    let seeded = script_service
        .list_active_scripts(None, Some(life_char))
        .await
        .unwrap();
    assert_eq!(seeded.len(), 1);
    let life_key = ScriptKey::new(ScriptScopeKind::Character, life_char, "life-1").unwrap();
    script_service
        .approve_script(&life_key, &seeded[0].content_sha256)
        .await
        .unwrap();
    assert!(
        script_service
            .list_active_scripts(None, Some(life_char))
            .await
            .unwrap()[0]
            .is_approved()
    );

    let replace_card_path = temp.path().join("replace_life.json");
    std::fs::write(
        &replace_card_path,
        make_script_card(life_char, "console.log(2);").to_string(),
    )
    .unwrap();
    char_svc
        .replace_character(ReplaceCharacterDto {
            name: life_char.to_string(),
            file_path: replace_card_path.to_string_lossy().to_string(),
        })
        .await
        .expect("replace character");
    let reseeded = script_service
        .list_active_scripts(None, Some(life_char))
        .await
        .unwrap();
    assert_eq!(reseeded.len(), 1);
    assert!(!reseeded[0].is_approved());

    let renamed_char = "ScriptLifecycleCharRenamed";
    char_svc
        .rename_character(RenameCharacterDto {
            old_name: life_char.to_string(),
            new_name: renamed_char.to_string(),
        })
        .await
        .expect("rename character");
    assert!(
        script_repo
            .list_by_scope(ScriptScopeKind::Character, life_char)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        script_repo
            .list_by_scope(ScriptScopeKind::Character, renamed_char)
            .await
            .unwrap()
            .len(),
        1
    );

    char_svc
        .delete_character(DeleteCharacterDto {
            name: renamed_char.to_string(),
            delete_chats: false,
        })
        .await
        .expect("delete character");
    assert!(
        script_repo
            .list_by_scope(ScriptScopeKind::Character, renamed_char)
            .await
            .unwrap()
            .is_empty()
    );

    let preset_name = "ScriptLifecyclePreset";
    let preset_doc = JsonDocument::parse(
        br#"{"prompts":[],"extensions":{"tavern_helper":{"scripts":[{"type":"script","id":"ps-1","name":"PS","enabled":true,"content":"1;"}]}}}"#,
    )
    .unwrap();
    fixture
        .preset_repository
        .save_preset(preset_name, &PresetType::OpenAI, preset_doc)
        .await
        .unwrap();
    let ps_list = script_service
        .list_active_scripts(Some(preset_name), None)
        .await
        .unwrap();
    assert_eq!(ps_list.len(), 1);
    preset_svc
        .delete_preset(preset_name, &PresetType::OpenAI)
        .await
        .expect("delete preset");
    assert!(
        script_repo
            .list_by_scope(ScriptScopeKind::Preset, preset_name)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn script_owner_rename_and_character_rename_reject_occupied_target_without_mutating_source() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let (script_repo, script_svc) = build_test_script_service(&fixture);
    let char_svc =
        build_test_character_service(&fixture, temp.path(), Some(Arc::clone(&script_svc)));

    // P1-R3-09: rename_scope_owner refuses silent overwrite when target owner already has scripts.
    script_repo
        .upsert(make_script_record(
            ScriptScopeKind::Character,
            "OwnerA",
            "s1",
            "s1",
            "1;",
            json!({}),
        ))
        .await
        .unwrap();
    script_repo
        .upsert(make_script_record(
            ScriptScopeKind::Character,
            "OwnerB",
            "s2",
            "s2",
            "1;",
            json!({}),
        ))
        .await
        .unwrap();
    let repo_rename_conflict = script_repo
        .rename_scope_owner(ScriptScopeKind::Character, "OwnerA", "OwnerB")
        .await
        .expect_err("renaming onto owner with existing scripts must fail with Conflict");
    assert!(matches!(repo_rename_conflict, DomainError::Conflict(_)));
    assert_eq!(
        script_repo
            .list_by_scope(ScriptScopeKind::Character, "OwnerB")
            .await
            .unwrap()
            .len(),
        1
    );

    // P1-R4-10: CharacterService::rename_character fails fast BEFORE mutating asset when target has scripts.
    let src_char = "RenameSourceR4";
    let dst_char = "RenameConflictTargetR4";
    save_test_character(&fixture.character_repository, src_char, "", json!({})).await;
    script_repo
        .upsert(make_script_record(
            ScriptScopeKind::Character,
            dst_char,
            "existing-dst",
            "Existing",
            "1;",
            json!({}),
        ))
        .await
        .unwrap();
    let rename_err = char_svc
        .rename_character(RenameCharacterDto {
            old_name: src_char.to_string(),
            new_name: dst_char.to_string(),
        })
        .await
        .expect_err("renaming character onto target with existing scripts must fail with Conflict");
    assert!(matches!(rename_err, ApplicationError::Conflict(_)));
    assert!(
        fixture
            .character_repository
            .find_by_name(src_char)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn script_foreign_data_guard_preserves_sibling_data_and_rejects_stale_or_corrupt_trees() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let (_script_repo, script_svc) = build_test_script_service(&fixture);

    let owner = "SiblingGuardHero";
    save_test_character(&fixture.character_repository, owner, "", json!({})).await;

    let script_a = make_script_record(
        ScriptScopeKind::Character,
        owner,
        "script-a",
        "Script A",
        "console.log('a');",
        json!({ "progress": 42, "secret": "keep-me" }),
    );
    let script_b = make_script_record(
        ScriptScopeKind::Character,
        owner,
        "script-b",
        "Script B",
        "console.log('b');",
        json!({ "mine": 1 }),
    );
    script_svc
        .replace_scope_scripts(
            ScriptScopeKind::Character,
            owner,
            vec![script_a.clone(), script_b.clone()],
        )
        .await
        .unwrap();

    // P1-R5-03: Unprivileged writeback with sanitized sibling preserves sibling `data_json`.
    let mut sanitized_a = script_a.clone();
    sanitized_a.data.clear();
    let mut updated_b = script_b.clone();
    updated_b.name = "Script B Renamed".to_string();
    updated_b.data.insert("mine".to_string(), json!(2));
    script_svc
        .replace_scope_scripts_with_data_guard(
            ScriptScopeKind::Character,
            owner,
            vec![sanitized_a.clone(), updated_b.clone()],
            Some("script-b"),
        )
        .await
        .unwrap();
    let persisted = script_svc
        .list_scope_scripts(ScriptScopeKind::Character, owner)
        .await
        .unwrap();
    let persisted_a = persisted.iter().find(|s| s.id == "script-a").unwrap();
    let persisted_b = persisted.iter().find(|s| s.id == "script-b").unwrap();
    assert_eq!(persisted_a.data.get("progress"), Some(&json!(42)));
    assert_eq!(persisted_a.data.get("secret"), Some(&json!("keep-me")));
    assert_eq!(persisted_b.name, "Script B Renamed");
    assert_eq!(persisted_b.data.get("mine"), Some(&json!(2)));

    // P1-R6-03: Stale tree omitting concurrently added Script C aborts with Conflict.
    let script_c = make_script_record(
        ScriptScopeKind::Character,
        owner,
        "script-c",
        "Script C",
        "console.log('c');",
        json!({ "progress": 999 }),
    );
    script_svc.upsert_script(script_c.clone()).await.unwrap();
    let stale_err = script_svc
        .replace_scope_scripts_with_data_guard(
            ScriptScopeKind::Character,
            owner,
            vec![sanitized_a.clone(), updated_b.clone()],
            Some("script-b"),
        )
        .await
        .expect_err("stale unprivileged tree omitting sibling Script C MUST conflict");
    assert!(matches!(stale_err, ApplicationError::Conflict(_)));
    let after_conflict = script_svc
        .list_scope_scripts(ScriptScopeKind::Character, owner)
        .await
        .unwrap();
    assert_eq!(after_conflict.len(), 3);
    assert_eq!(
        after_conflict
            .iter()
            .find(|s| s.id == "script-c")
            .unwrap()
            .data
            .get("progress"),
        Some(&json!(999))
    );

    // P1-R6-03: Corrupt persisted sibling `data_json` aborts with ValidationError instead of wiping to `{}`.
    fixture
        .sqlite_library
        .write_async({
            let owner = owner.to_string();
            move |conn| {
                conn.execute(
                    "UPDATE scripts SET data_json = '{corrupt' WHERE scope_kind = 'character' AND owner_id = ?1 AND id = 'script-a'",
                    [owner],
                )
                .unwrap();
                Ok(())
            }
        })
        .await
        .unwrap();
    let mut sanitized_c = script_c;
    sanitized_c.data.clear();
    let corrupt_err = script_svc
        .replace_scope_scripts_with_data_guard(
            ScriptScopeKind::Character,
            owner,
            vec![sanitized_a, updated_b, sanitized_c],
            Some("script-b"),
        )
        .await
        .expect_err(
            "corrupt persisted sibling data_json MUST abort tx instead of overwriting with {}",
        );
    assert!(matches!(corrupt_err, ApplicationError::ValidationError(_)));
}

#[tokio::test]
async fn character_replace_failure_restores_png_and_scripts_while_valid_replace_wipes_approvals() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));
    let secret_repo = Arc::new(SqliteSecretRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    save_openai_secret(&secret_repo, "sk-replace-atomic").await;
    let (script_repo, script_svc) = build_test_script_service(&fixture);
    let char_svc =
        build_test_character_service(&fixture, temp.path(), Some(Arc::clone(&script_svc)));

    let rep_char = "ReplaceAtomicHero";
    let rep_chat_file = "rep_atomic.jsonl";
    save_test_character(&fixture.character_repository, rep_char, "", json!({})).await;
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        rep_char,
        rep_chat_file,
        "integrity-rep-atomic",
        vec![
            ChatMessage::user("User", "Hi"),
            ChatMessage::character(rep_char, "Hello"),
        ],
    )
    .await;

    let rep_script = script_svc
        .upsert_script(make_script_record(
            ScriptScopeKind::Character,
            rep_char,
            "atomic-rep-script",
            "Trusted",
            "console.log('trusted-rep');",
            json!({ "keep": 123 }),
        ))
        .await
        .unwrap();
    let rep_key = rep_script.key().unwrap();
    script_svc
        .approve_script(&rep_key, &rep_script.content_sha256)
        .await
        .unwrap();

    let char_png_path = temp
        .path()
        .join("default-user")
        .join("characters")
        .join(format!("{rep_char}.png"));
    let orig_png_bytes = std::fs::read(&char_png_path).expect("read original character PNG");

    // P1-R5-07: Failed replacement (nonexistent file) preserves original scripts, approval, data, and seed state.
    let missing_file = temp.path().join("does-not-exist.json");
    assert!(
        char_svc
            .replace_character(ReplaceCharacterDto {
                name: rep_char.to_string(),
                file_path: missing_file.to_string_lossy().into_owned(),
            })
            .await
            .is_err()
    );
    let after_missing = script_svc
        .list_scope_scripts(ScriptScopeKind::Character, rep_char)
        .await
        .unwrap();
    assert_eq!(after_missing.len(), 1);
    assert_eq!(
        after_missing[0].approved_sha256.as_deref(),
        Some(rep_script.content_sha256.as_str())
    );
    assert_eq!(after_missing[0].data.get("keep"), Some(&json!(123)));
    assert!(
        script_repo
            .is_scope_seeded(ScriptScopeKind::Character, rep_char)
            .await
            .unwrap()
    );

    let replacement_card_path = temp.path().join("valid-replace.json");
    std::fs::write(
        &replacement_card_path,
        serde_json::to_vec(&json!({
            "spec": "chara_card_v2",
            "spec_version": "2.0",
            "data": {
                "name": rep_char,
                "description": "Brand new replaced card",
                "extensions": {
                    "tavern_helper": {
                        "scripts": [{
                            "id": "atomic-rep-script",
                            "name": "Trusted",
                            "enabled": true,
                            "content": "console.log('trusted-rep');"
                        }]
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // P1-R6-09: SQLite failure AFTER disk PNG write restores exact original PNG bytes AND preserves
    // original scripts/approvals intact.
    fixture
        .sqlite_library
        .write_async(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER trg_fail_char_replace_upd_r6
                 BEFORE UPDATE ON characters
                 WHEN NEW.avatar = 'ReplaceAtomicHero.png'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated sqlite update failure after disk png write');
                 END;
                 CREATE TRIGGER trg_fail_char_replace_ins_r6
                 BEFORE INSERT ON characters
                 WHEN NEW.avatar = 'ReplaceAtomicHero.png'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated sqlite insert failure after disk png write');
                 END;",
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    let db_fail_err = char_svc
        .replace_character(ReplaceCharacterDto {
            name: rep_char.to_string(),
            file_path: replacement_card_path.to_string_lossy().into_owned(),
        })
        .await;
    assert!(
        db_fail_err.is_err(),
        "DB trigger must fail replace_character after PNG write"
    );
    fixture
        .sqlite_library
        .write_async(|conn| {
            conn.execute_batch(
                "DROP TRIGGER trg_fail_char_replace_upd_r6;
                 DROP TRIGGER trg_fail_char_replace_ins_r6;",
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();

    assert_eq!(
        std::fs::read(&char_png_path).expect("read restored PNG"),
        orig_png_bytes,
        "disk PNG MUST be restored byte-for-byte when SQLite replace tx fails"
    );
    let scripts_after_db_fail = script_svc
        .list_scope_scripts(ScriptScopeKind::Character, rep_char)
        .await
        .unwrap();
    assert_eq!(scripts_after_db_fail.len(), 1);
    assert_eq!(
        scripts_after_db_fail[0].approved_sha256.as_deref(),
        Some(rep_script.content_sha256.as_str())
    );
    assert_eq!(scripts_after_db_fail[0].data.get("keep"), Some(&json!(123)));

    // P1-R6-06 & P1-R5-07: Valid replacement during pending generation auth advances character
    // revision (triggering Conflict) AND atomically wipes prior approval.
    let rep_ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: rep_char.to_string(),
            file_name: rep_chat_file.to_string(),
        }),
        stable_chat_id: Some("integrity-rep-atomic".to_string()),
        character_id: Some(rep_char.to_string()),
        character_name: Some(rep_char.to_string()),
        ..Default::default()
    };
    let prepared_char_gen = th
        .prepare_generate(
            &rep_ctx,
            TavernGenerateConfigDto {
                inline_preset: Some(json!({
                    "prompts": [{ "identifier": "main", "content": "<% setvar('stale_char_var', 1, { scope: 'character' }); %>Hi" }],
                    "openai_max_context": 8192,
                    "openai_max_tokens": 256,
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    char_svc
        .replace_character(ReplaceCharacterDto {
            name: rep_char.to_string(),
            file_path: replacement_card_path.to_string_lossy().into_owned(),
        })
        .await
        .expect("valid replace_character should succeed");
    let conflict_after_rep = th
        .commit_and_execute_prepared_generation(prepared_char_gen)
        .await
        .expect_err("successful replace_character during auth window MUST trigger Conflict");
    assert!(matches!(conflict_after_rep, ApplicationError::Conflict(_)));

    let scripts_after_ok_rep = script_svc
        .list_scope_scripts(ScriptScopeKind::Character, rep_char)
        .await
        .unwrap();
    assert_eq!(scripts_after_ok_rep.len(), 1);
    assert_eq!(
        scripts_after_ok_rep[0].approved_sha256, None,
        "valid replace_character MUST atomically wipe prior approval in SQLite"
    );
}

#[tokio::test]
async fn character_replace_quarantine_blocks_stale_approvals_and_recovers_on_migration() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let (script_repo, script_svc) = build_test_script_service(&fixture);

    // Pre-v9 legacy quarantine guard: `SqliteScriptRepository` STILL fail-closes any unresolved
    // `character_replace_in_progress:` marker left in `schema_meta`, and one-time v8->v9
    // `migrate_legacy_disk_characters()` reconciles it cleanly on startup.
    let alice = "ReplacementSourceR7";
    let crash_char = "CrashQuarantineR7";
    save_test_character(&fixture.character_repository, alice, "", json!({})).await;
    save_test_character(&fixture.character_repository, crash_char, "", json!({})).await;

    let crash_script = script_svc
        .upsert_script(make_script_record(
            ScriptScopeKind::Character,
            crash_char,
            "quarantined-1",
            "Trusted",
            "console.log('crash-r7');",
            json!({}),
        ))
        .await
        .unwrap();
    let crash_key = crash_script.key().unwrap();
    script_svc
        .approve_script(&crash_key, &crash_script.content_sha256)
        .await
        .unwrap();

    let chars_dir = temp.path().join("default-user").join("characters");
    let crash_png_path = chars_dir.join(format!("{crash_char}.png"));
    let orig_crash_sha = sha256_hex(&std::fs::read(&crash_png_path).unwrap());

    let alice_card_json = fixture
        .character_repository
        .read_character_card_json(alice)
        .await
        .unwrap();
    let alice_exported_png = fixture
        .character_repository
        .export_character_png_bytes(alice, &alice_card_json)
        .await
        .unwrap();

    let marker_key = character_replace_quarantine_key(crash_char);
    fixture
        .sqlite_library
        .write_async({
            let k = marker_key.clone();
            let v = orig_crash_sha.clone();
            move |conn| {
                conn.execute(
                    "DELETE FROM schema_meta WHERE key = ?1",
                    [tt_adapter_storage_userdata::META_CHARACTERS_SQLITE_TRUTH_MIGRATED],
                )
                .unwrap();
                conn.execute(
                    "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
                    [&k, &v],
                )
                .unwrap();
                Ok(())
            }
        })
        .await
        .unwrap();
    std::fs::write(&crash_png_path, &alice_exported_png).unwrap();

    // Active legacy quarantine still strips approval on list AND rejects approve_script with Conflict.
    let quarantined_list = script_svc
        .list_scope_scripts(ScriptScopeKind::Character, crash_char)
        .await
        .unwrap();
    assert_eq!(quarantined_list.len(), 1);
    assert_eq!(
        quarantined_list[0].approved_sha256, None,
        "quarantined character MUST NEVER expose prior approved_sha256"
    );
    let approve_quarantined_err = script_svc
        .approve_script(&crash_key, &crash_script.content_sha256)
        .await
        .expect_err("approving scripts under active replace quarantine MUST fail");
    assert!(
        matches!(approve_quarantined_err, ApplicationError::Conflict(_)),
        "quarantined approve MUST explicitly return Conflict, got: {approve_quarantined_err:?}"
    );

    // Startup v8->v9 migration on a fresh repository instance reconciles the legacy marker,
    // updates the SQLite character row, wipes old scripts/seed state, and removes the marker.
    let fresh_repo = SqliteCharacterRepository::new(
        Arc::clone(&fixture.sqlite_library),
        chars_dir,
        temp.path().join("default-user/default.png"),
        Arc::new(tt_adapter_media::MediaAvatarImageProcessor),
    );
    fresh_repo
        .migrate_legacy_disk_characters()
        .await
        .expect("v8->v9 migration reconciles legacy quarantine cleanly");

    let recovered_char = fresh_repo
        .find_by_name(crash_char)
        .await
        .expect("character access after migration reads recovered row");
    assert_eq!(
        recovered_char.name, alice,
        "recovered character row MUST match replacement PNG content"
    );
    assert!(
        script_repo
            .list_by_scope(ScriptScopeKind::Character, crash_char)
            .await
            .unwrap()
            .is_empty(),
        "migration recovery on changed disk PNG MUST wipe old scripts & approvals"
    );
    let (marker_left, seed_left, db_char_name): (i64, i64, String) = fixture
        .sqlite_library
        .read_async({
            let mk = marker_key.clone();
            let owner = crash_char.to_string();
            let avatar = format!("{crash_char}.png");
            move |conn| {
                let m: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM schema_meta WHERE key = ?1",
                        [&mk],
                        |r| r.get(0),
                    )
                    .unwrap();
                let s: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM script_scope_seed_state WHERE scope_kind = 'character' AND owner_id = ?1",
                        [&owner],
                        |r| r.get(0),
                    )
                    .unwrap();
                let n: String = conn
                    .query_row(
                        "SELECT name FROM characters WHERE avatar = ?1",
                        [&avatar],
                        |r| r.get(0),
                    )
                    .unwrap();
                Ok((m, s, n))
            }
        })
        .await
        .unwrap();
    assert_eq!(marker_left, 0);
    assert_eq!(seed_left, 0);
    assert_eq!(db_char_name, alice);
}

#[tokio::test]
async fn character_double_replace_wipes_approvals_atomically_without_quarantine_markers() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let (script_repo, script_svc) = build_test_script_service(&fixture);

    // Under SQLite sole truth, replace commits `characters` + script/approval wipe in ONE
    // SQLite tx before updating the pure avatar PNG on disk, creating ZERO quarantine markers.
    let dbl_char = "DoubleReplaceR8";
    let card_y_char = "ReplacementYSourceR8";
    let card_z_char = "ReplacementZSourceR8";
    save_test_character(&fixture.character_repository, dbl_char, "", json!({})).await;
    save_test_character(&fixture.character_repository, card_y_char, "", json!({})).await;
    save_test_character(&fixture.character_repository, card_z_char, "", json!({})).await;

    let dbl_script = script_svc
        .upsert_script(make_script_record(
            ScriptScopeKind::Character,
            dbl_char,
            "dbl-trusted-1",
            "OldApproved",
            "console.log('old-approved');",
            json!({}),
        ))
        .await
        .unwrap();
    script_svc
        .approve_script(&dbl_script.key().unwrap(), &dbl_script.content_sha256)
        .await
        .unwrap();

    let y_json = fixture
        .character_repository
        .read_character_card_json(card_y_char)
        .await
        .unwrap();
    let y_export = fixture
        .character_repository
        .export_character_png_bytes(card_y_char, &y_json)
        .await
        .unwrap();
    let y_import = temp.path().join("y_import.png");
    std::fs::write(&y_import, &y_export).unwrap();

    let z_json = fixture
        .character_repository
        .read_character_card_json(card_z_char)
        .await
        .unwrap();
    let z_export = fixture
        .character_repository
        .export_character_png_bytes(card_z_char, &z_json)
        .await
        .unwrap();
    let z_import = temp.path().join("z_import.png");
    std::fs::write(&z_import, &z_export).unwrap();

    // First valid replacement: updates character to Y, wipes old approvals, creates 0 markers.
    let after_y = fixture
        .character_repository
        .replace_character(&y_import, dbl_char, "")
        .await
        .expect("first replace succeeds atomically");
    assert_eq!(after_y.name, card_y_char);
    assert!(
        script_repo
            .list_by_scope(ScriptScopeKind::Character, dbl_char)
            .await
            .unwrap()
            .is_empty()
    );

    // Second replacement aborted by SQLite trigger leaves Y intact with 0 quarantine markers.
    fixture
        .sqlite_library
        .write_async(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER trg_abort_second_replace_r8
                 BEFORE INSERT ON characters
                 WHEN NEW.avatar = 'DoubleReplaceR8.png'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated crash during Z replace');
                 END;",
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    let second_replace_err = fixture
        .character_repository
        .replace_character(&z_import, dbl_char, "")
        .await
        .expect_err("second replace aborts cleanly on SQLite error");
    assert!(second_replace_err.to_string().contains("simulated crash"));
    fixture
        .sqlite_library
        .write_async(|conn| {
            conn.execute_batch("DROP TRIGGER trg_abort_second_replace_r8;")
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();

    let (markers_left, scripts_left, seeds_left, db_char_name): (i64, i64, i64, String) = fixture
        .sqlite_library
        .read_async({
            let owner = dbl_char.to_string();
            let avatar = format!("{dbl_char}.png");
            move |conn| {
                let m: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM schema_meta WHERE key LIKE 'character_replace_in_progress:%'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                let sc: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM scripts WHERE scope_kind = 'character' AND owner_id = ?1",
                        [&owner],
                        |r| r.get(0),
                    )
                    .unwrap();
                let sd: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM script_scope_seed_state WHERE scope_kind = 'character' AND owner_id = ?1",
                        [&owner],
                        |r| r.get(0),
                    )
                    .unwrap();
                let name: String = conn
                    .query_row(
                        "SELECT name FROM characters WHERE avatar = ?1",
                        [&avatar],
                        |r| r.get(0),
                    )
                    .unwrap();
                Ok((m, sc, sd, name))
            }
        })
        .await
        .unwrap();
    assert_eq!(markers_left, 0);
    assert_eq!(scripts_left, 0);
    assert_eq!(seeds_left, 0);
    assert_eq!(db_char_name, card_y_char);
}

#[tokio::test]
async fn character_rename_blocks_direct_script_migration_under_legacy_quarantine_and_migrates_cleanly()
 {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let (script_repo, script_svc) = build_test_script_service(&fixture);
    let char_svc =
        build_test_character_service(&fixture, temp.path(), Some(Arc::clone(&script_svc)));

    // Legacy quarantine fail-closed guard on `SqliteScriptRepository::rename_scope_owner` MUST
    // still refuse direct script migration while a legacy quarantine marker is present, and
    // once v8->v9 migration reconciles it, renaming MUST NOT carry over prior approvals.
    let card_y_char = "QuarantineRenameSourceY";
    let ren_q_char = "RenameQuarantineA_R8";
    let ren_q_target = "RenameQuarantineB_R8";
    save_test_character(&fixture.character_repository, card_y_char, "", json!({})).await;
    save_test_character(&fixture.character_repository, ren_q_char, "", json!({})).await;

    let ren_q_script = script_svc
        .upsert_script(make_script_record(
            ScriptScopeKind::Character,
            ren_q_char,
            "ren-q-1",
            "ShouldNotMigrate",
            "console.log('do-not-migrate');",
            json!({}),
        ))
        .await
        .unwrap();
    script_svc
        .approve_script(&ren_q_script.key().unwrap(), &ren_q_script.content_sha256)
        .await
        .unwrap();

    let chars_dir = temp.path().join("default-user").join("characters");
    let ren_q_png = chars_dir.join(format!("{ren_q_char}.png"));
    let y_card_json = fixture
        .character_repository
        .read_character_card_json(card_y_char)
        .await
        .unwrap();
    let y_bytes = fixture
        .character_repository
        .export_character_png_bytes(card_y_char, &y_card_json)
        .await
        .unwrap();
    let ren_q_old_sha = sha256_hex(&std::fs::read(&ren_q_png).unwrap());
    let ren_q_marker = character_replace_quarantine_key(ren_q_char);
    fixture
        .sqlite_library
        .write_async({
            let mk = ren_q_marker.clone();
            let v = ren_q_old_sha.clone();
            move |conn| {
                conn.execute(
                    "DELETE FROM schema_meta WHERE key = ?1",
                    [tt_adapter_storage_userdata::META_CHARACTERS_SQLITE_TRUTH_MIGRATED],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO schema_meta (key, value) VALUES (?1, ?2)",
                    [&mk, &v],
                )
                .unwrap();
                Ok(())
            }
        })
        .await
        .unwrap();
    std::fs::write(&ren_q_png, &y_bytes).unwrap();

    let direct_script_ren_err = script_repo
        .rename_scope_owner(ScriptScopeKind::Character, ren_q_char, ren_q_target)
        .await
        .expect_err("direct script owner rename during active quarantine MUST fail");
    assert!(matches!(direct_script_ren_err, DomainError::Conflict(_)));
    assert!(
        script_repo
            .list_by_scope(ScriptScopeKind::Character, ren_q_target)
            .await
            .unwrap()
            .is_empty(),
        "rejected quarantine script rename MUST NOT move any scripts to target owner"
    );

    // Startup v8->v9 migration reconciles the legacy marker and wipes old approvals cleanly.
    let fresh_repo = SqliteCharacterRepository::new(
        Arc::clone(&fixture.sqlite_library),
        chars_dir,
        temp.path().join("default-user/default.png"),
        Arc::new(tt_adapter_media::MediaAvatarImageProcessor),
    );
    fresh_repo
        .migrate_legacy_disk_characters()
        .await
        .expect("v8->v9 migration reconciles legacy quarantine");

    let renamed_after_q = char_svc
        .rename_character(RenameCharacterDto {
            old_name: ren_q_char.to_string(),
            new_name: ren_q_target.to_string(),
        })
        .await
        .expect("character rename succeeds after legacy quarantine migration");
    assert_eq!(renamed_after_q.avatar, format!("{ren_q_target}.png"));
    assert!(
        script_repo
            .list_by_scope(ScriptScopeKind::Character, ren_q_target)
            .await
            .unwrap()
            .is_empty(),
        "renamed character MUST NOT inherit prior approvals from quarantined pre-replace card"
    );
}

#[tokio::test]
async fn character_import_rejects_existing_and_orphaned_script_stems() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let (script_repo, script_svc) = build_test_script_service(&fixture);
    let char_svc =
        build_test_character_service(&fixture, temp.path(), Some(Arc::clone(&script_svc)));

    let chars_dir = temp.path().join("default-user").join("characters");
    let source_y = "ImportSourceY";
    save_test_character(&fixture.character_repository, source_y, "", json!({})).await;
    let source_y_json = fixture
        .character_repository
        .read_character_card_json(source_y)
        .await
        .unwrap();
    let y_exported_bytes = fixture
        .character_repository
        .export_character_png_bytes(source_y, &source_y_json)
        .await
        .unwrap();
    let y_png_path = temp.path().join("import_source_y.png");
    std::fs::write(&y_png_path, &y_exported_bytes).unwrap();

    // R10-09 (P1-R9-07): Ordinary `import_character` with `preserve_file_name` targeting an
    // existing character MUST fail with `Conflict` without overwriting PNG or script approvals.
    let preserve_char = "AlicePreserveR9";
    save_test_character(&fixture.character_repository, preserve_char, "", json!({})).await;
    let preserve_script = script_svc
        .upsert_script(make_script_record(
            ScriptScopeKind::Character,
            preserve_char,
            "preserve-approved-1",
            "TrustedPreserve",
            "console.log('keep-trusted');",
            json!({}),
        ))
        .await
        .unwrap();
    script_svc
        .approve_script(
            &preserve_script.key().unwrap(),
            &preserve_script.content_sha256,
        )
        .await
        .unwrap();
    let preserve_png = chars_dir.join(format!("{preserve_char}.png"));
    let orig_preserve_bytes = std::fs::read(&preserve_png).unwrap();

    let overwrite_err = char_svc
        .import_character(ImportCharacterDto {
            file_path: y_png_path.to_string_lossy().to_string(),
            preserve_file_name: Some(format!("{preserve_char}.png")),
        })
        .await
        .expect_err("import_character with existing preserve_file_name MUST reject with Conflict");
    assert!(
        matches!(overwrite_err, ApplicationError::Conflict(_)),
        "expected Conflict when preserve_file_name targets an existing character, got: {overwrite_err:?}"
    );
    assert_eq!(std::fs::read(&preserve_png).unwrap(), orig_preserve_bytes);
    let preserve_loaded = fixture
        .character_repository
        .find_by_name(preserve_char)
        .await
        .unwrap();
    assert_eq!(preserve_loaded.name, preserve_char);
    let preserve_scripts_after = script_svc
        .list_scope_scripts(ScriptScopeKind::Character, preserve_char)
        .await
        .unwrap();
    assert_eq!(preserve_scripts_after.len(), 1);
    assert_eq!(
        preserve_scripts_after[0].approved_sha256.as_deref(),
        Some(preserve_script.content_sha256.as_str())
    );

    // R11-09 (P1-R10-08): Orphaned character script approvals / seed state (with 0 `characters`
    // rows and no disk PNG) MUST NEVER be inherited by newly imported or created cards.
    let orphan_char = "AliceOrphanR10";
    save_test_character(&fixture.character_repository, orphan_char, "", json!({})).await;
    let orphan_script = script_svc
        .upsert_script(make_script_record(
            ScriptScopeKind::Character,
            orphan_char,
            "orphan-approved-1",
            "HistoricalApproved",
            "console.log('historical-approved');",
            json!({}),
        ))
        .await
        .unwrap();
    script_svc
        .approve_script(&orphan_script.key().unwrap(), &orphan_script.content_sha256)
        .await
        .unwrap();

    let orphan_png = chars_dir.join(format!("{orphan_char}.png"));
    std::fs::remove_file(&orphan_png).unwrap();
    fixture
        .sqlite_library
        .write_async({
            let avatar = format!("{orphan_char}.png");
            move |conn| {
                conn.execute("DELETE FROM characters WHERE avatar = ?1", [&avatar])
                    .unwrap();
                Ok(())
            }
        })
        .await
        .unwrap();
    let (orphan_char_rows, orphan_markers, orphan_scripts_left): (i64, i64, i64) = fixture
        .sqlite_library
        .read_async({
            let avatar = format!("{orphan_char}.png");
            let mk = character_replace_quarantine_key(orphan_char);
            let owner = orphan_char.to_string();
            move |conn| {
                let c: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM characters WHERE avatar = ?1",
                        [&avatar],
                        |r| r.get(0),
                    )
                    .unwrap();
                let m: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM schema_meta WHERE key = ?1",
                        [&mk],
                        |r| r.get(0),
                    )
                    .unwrap();
                let s: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM scripts WHERE scope_kind = 'character' AND owner_id = ?1",
                        [&owner],
                        |r| r.get(0),
                    )
                    .unwrap();
                Ok((c, m, s))
            }
        })
        .await
        .unwrap();
    assert_eq!(orphan_char_rows, 0);
    assert_eq!(orphan_markers, 0);
    assert_eq!(orphan_scripts_left, 1);
    assert!(!orphan_png.exists());

    let orphan_preserve_err = char_svc
        .import_character(ImportCharacterDto {
            file_path: y_png_path.to_string_lossy().to_string(),
            preserve_file_name: Some(format!("{orphan_char}.png")),
        })
        .await
        .expect_err("import_character MUST reject reusing a stem with orphaned script approvals");
    assert!(matches!(orphan_preserve_err, ApplicationError::Conflict(_)));
    assert!(!orphan_png.exists());

    let orphan_import_card = json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "name": orphan_char,
        "description": "new card with same display name",
        "data": { "name": orphan_char, "description": "new card with same display name" }
    })
    .to_string();
    let orphan_import_json = temp.path().join("orphan_import.json");
    std::fs::write(&orphan_import_json, &orphan_import_card).unwrap();
    let imported_auto = char_svc
        .import_character(ImportCharacterDto {
            file_path: orphan_import_json.to_string_lossy().to_string(),
            preserve_file_name: None,
        })
        .await
        .expect("auto-allocated import skips orphaned script stem cleanly");
    assert_ne!(
        imported_auto.character.avatar,
        format!("{orphan_char}.png"),
        "auto-allocated import MUST NOT reuse a stem carrying orphaned script approvals"
    );
    let imported_auto_stem = imported_auto.character.avatar.strip_suffix(".png").unwrap();
    assert!(
        script_repo
            .list_by_scope(ScriptScopeKind::Character, imported_auto_stem)
            .await
            .unwrap()
            .is_empty(),
        "newly imported character MUST inherit 0 prior script approvals"
    );

    let created_auto = fixture
        .character_repository
        .create_with_avatar(orphan_char, &orphan_import_card, None, None)
        .await
        .expect("create_with_avatar skips orphaned script stem cleanly");
    assert_ne!(
        created_auto.character.avatar,
        format!("{orphan_char}.png"),
        "create_with_avatar MUST NOT reuse a stem carrying orphaned script approvals"
    );
}
