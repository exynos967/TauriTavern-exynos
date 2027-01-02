use super::*;

#[tokio::test]
async fn character_service_reads_the_card_text_and_lists_v2_data_metadata() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let service = character_service(root).await;
    let mut card = character_card("Alice", json!({ "custom": "kept" }));
    card["creator"] = json!("stale root creator");
    card["creator_notes"] = json!("stale root notes");
    card["character_version"] = json!("stale root version");
    card["data"]["creator"] = json!("data creator");
    card["data"]["creator_notes"] = json!("data notes");
    card["data"]["character_version"] = json!("data version");

    fs::write(
        root.join("default-user/characters/Alice.png"),
        character_png(&card),
    )
    .await
    .expect("write character png");

    let dto = service.get_character("Alice").await.expect("get character");
    assert_eq!(dto.avatar, "Alice.png");
    let raw_json: Value = serde_json::from_str(&dto.json_data).expect("parse raw json");
    assert_eq!(raw_json.pointer("/unknownTop/kept"), Some(&json!(true)));

    let listed = service.get_all_characters().await.expect("list characters");
    assert_eq!(listed[0].creator, "data creator");
    assert_eq!(listed[0].creator_notes, "data notes");
    assert_eq!(listed[0].character_version, "data version");
}

#[tokio::test]
async fn character_service_create_keeps_character_when_lorebook_materialization_fails() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let service = character_service(root).await;
    let worlds_dir = root.join("default-user/worlds");
    fs::create_dir_all(&worlds_dir)
        .await
        .expect("create worlds dir");
    fs::write(worlds_dir.join("Broken Lore.json"), b"not json")
        .await
        .expect("write broken world info");
    let mut dto = create_character("Alice", json!({ "world": "Broken Lore" }));
    dto.primary_lorebook = Some("Broken Lore".to_string());

    service
        .create_character(dto)
        .await
        .expect("create character without optional embedded lorebook");

    let stored = read_stored_card(root, "Alice").await;
    assert_eq!(
        stored.pointer("/data/extensions/world"),
        Some(&json!("Broken Lore"))
    );
}

#[tokio::test]
async fn character_service_raw_card_update_preserves_embedded_lorebook_without_resolving_binding() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let service = character_service(root).await;
    service
        .create_character(create_character("Alice", json!({})))
        .await
        .expect("create character");

    let mut card = character_card("Alice", json!({ "world": "Missing Lore" }));
    card["data"]["character_book"] = json!({
        "name": "Embedded Lore",
        "entries": [{
            "uid": 1,
            "key": ["old"],
            "content": "embedded lore",
            "extensions": {}
        }]
    });
    service
        .update_character_card_data(
            "Alice",
            UpdateCharacterCardDataDto {
                card_json: serde_json::to_string(&card).expect("serialize card"),
                avatar_path: None,
                crop: None,
                materialize_primary_lorebook: false,
            },
        )
        .await
        .expect("update raw card data");

    let stored_card = read_stored_card(root, "Alice").await;
    assert_eq!(
        stored_card.pointer("/data/character_book/name"),
        Some(&json!("Embedded Lore"))
    );
    assert_eq!(
        stored_card.pointer("/data/character_book/entries/0/content"),
        Some(&json!("embedded lore"))
    );
}

#[tokio::test]
async fn character_form_update_refreshes_available_lorebook_without_blocking_raw_updates() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let (service, world_repository) = character_service_with_world_repository(root).await;
    world_repository
        .save_world_info("Local Lore", &world_info("current lore"))
        .await
        .expect("save world info");
    service
        .create_character(create_character("Alice", json!({})))
        .await
        .expect("create character");

    let mut card = character_card("Alice", json!({ "world": "Local Lore" }));
    card["data"]["character_book"] = character_book("Local Lore", "stale lore");
    service
        .update_character_card_data(
            "Alice",
            UpdateCharacterCardDataDto {
                card_json: serde_json::to_string(&card).expect("serialize card"),
                avatar_path: None,
                crop: None,
                materialize_primary_lorebook: true,
            },
        )
        .await
        .expect("update form card data");

    assert_eq!(
        read_stored_card(root, "Alice")
            .await
            .pointer("/data/character_book/entries/0/content"),
        Some(&json!("current lore"))
    );
}

#[tokio::test]
async fn character_service_export_sanitizes_private_fields_and_materializes_current_lorebook() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let (service, world_repository) = character_service_with_world_repository(root).await;
    world_repository
        .save_world_info("Lore", &world_info("current lore"))
        .await
        .expect("save current world info");
    let mut card = character_card(
        "Alice",
        json!({
            "world": "Lore",
            "custom": "kept",
            "fav": true,
            "tauritavern": {
                "agentProfiles": {
                    "version": 1,
                    "items": [{
                        "profile": {
                            "id": "embedded-writer",
                            "model": {
                                "mode": "connectionRef",
                                "connectionRef": "secret-connection",
                                "modelId": "secret-model"
                            }
                        }
                    }]
                }
            }
        }),
    );
    card["chat"] = json!("private-chat");
    card["fav"] = json!(true);
    card["data"]["character_book"] = character_book("Lore", "stale embedded lore");
    fs::write(
        root.join("default-user/characters/Alice.png"),
        character_png(&card),
    )
    .await
    .expect("write stale character card");

    let exported = service
        .export_character_content(ExportCharacterContentDto {
            name: "Alice".to_string(),
            format: "png".to_string(),
        })
        .await
        .expect("export png");
    let exported_card = read_card_json(&exported.data);
    assert_eq!(
        exported_card.pointer("/unknownTop/kept"),
        Some(&json!(true))
    );
    assert_eq!(
        exported_card.pointer("/data/extensions/custom"),
        Some(&json!("kept"))
    );
    assert_eq!(exported_card.get("fav"), Some(&json!(false)));
    assert!(exported_card.get("chat").is_none());
    assert_eq!(
        exported_card.pointer("/data/extensions/fav"),
        Some(&json!(false))
    );
    assert_eq!(
        exported_card.pointer("/data/character_book/entries/0/content"),
        Some(&json!("current lore"))
    );
    assert_eq!(
        exported_card.pointer("/data/extensions/tauritavern/agentProfiles/items/0/profile/model"),
        Some(&json!({ "mode": "requiresConfiguration" }))
    );

    let exported_json = service
        .export_character_content(ExportCharacterContentDto {
            name: "Alice".to_string(),
            format: "json".to_string(),
        })
        .await
        .expect("export json");
    let exported_file: Value =
        serde_json::from_slice(&exported_json.data).expect("parse exported json");
    assert_eq!(
        exported_file.pointer("/data/character_book/entries/0/content"),
        Some(&json!("current lore"))
    );

    let source_card = read_stored_card(root, "Alice").await;
    assert_eq!(
        source_card.pointer("/data/character_book/entries/0/content"),
        Some(&json!("stale embedded lore"))
    );
}

#[tokio::test]
async fn character_service_export_keeps_stored_card_when_optional_enrichment_is_invalid() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let service = character_service(root).await;
    let mut card = character_card("Alice", json!({ "world": "Missing Lore" }));
    card["data"]["character_book"] = character_book("Stored Lore", "stored lore");
    card["data"]["extensions"]["tauritavern"] = json!({
        "agentProfiles": { "version": 2, "items": [] },
        "kept": true
    });
    fs::write(
        root.join("default-user/characters/Alice.png"),
        character_png(&card),
    )
    .await
    .expect("write character card");

    let exported = service
        .export_character_content(ExportCharacterContentDto {
            name: "Alice".to_string(),
            format: "json".to_string(),
        })
        .await
        .expect("export without optional enrichment");
    let exported_card: Value = serde_json::from_slice(&exported.data).expect("parse exported card");

    assert_eq!(
        exported_card.pointer("/data/character_book/entries/0/content"),
        Some(&json!("stored lore"))
    );
    assert!(
        exported_card
            .pointer("/data/extensions/tauritavern/agentProfiles")
            .is_none()
    );
    assert_eq!(
        exported_card.pointer("/data/extensions/tauritavern/kept"),
        Some(&json!(true))
    );
}

#[tokio::test]
async fn character_service_update_avatar_preserves_embedded_lorebook() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let service = character_service(root).await;
    let mut card = character_card("Alice", json!({ "world": "" }));
    card["data"]["character_book"] = character_book("Embedded Lore", "embedded avatar lore");
    fs::write(
        root.join("default-user/characters/Alice.png"),
        character_png(&card),
    )
    .await
    .expect("write stale character card");
    let replacement_avatar = root.join("replacement.png");
    fs::write(&replacement_avatar, minimal_png())
        .await
        .expect("write replacement avatar");

    service
        .update_avatar(UpdateAvatarDto {
            name: "Alice".to_string(),
            avatar_path: replacement_avatar.to_string_lossy().to_string(),
            crop: None,
        })
        .await
        .expect("update avatar");

    let stored_card = read_stored_card(root, "Alice").await;
    assert_eq!(
        stored_card.pointer("/data/character_book/entries/0/content"),
        Some(&json!("embedded avatar lore"))
    );
}

#[tokio::test]
async fn character_service_replacement_adopts_the_new_lorebook_and_keeps_local_edits() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let (service, worlds) = character_service_with_world_repository(root).await;
    let local = world_info("local edits");
    worlds
        .save_world_info("Lore v1", &local)
        .await
        .expect("save local lorebook");
    fs::write(
        root.join("default-user/characters/Alice.png"),
        character_png(&character_card("Alice", json!({ "world": "Lore v1" }))),
    )
    .await
    .expect("write existing character");
    service
        .get_character("Alice")
        .await
        .expect("cache old character");
    let mut incoming = character_card("Updated Alice", json!({ "world": "Lore v2" }));
    incoming["data"]["character_book"] = character_book("Lore v2", "new version");
    let source = root.join("incoming.png");
    fs::write(&source, character_png(&incoming))
        .await
        .expect("write incoming card");

    let imported = service
        .replace_character(ReplaceCharacterDto {
            name: "Alice".into(),
            file_path: source.to_string_lossy().into(),
        })
        .await
        .expect("replace character");
    assert_eq!(imported.character_id, "Alice");
    let CharacterLorebookAdoptionDto::Decision {
        world,
        target,
        can_update,
        token,
    } = imported.lorebook
    else {
        panic!("replacing different local content requires a decision");
    };
    assert_eq!(world, "Lore v1");
    assert_eq!(target, "Lore v2");
    assert!(!can_update);
    let stored = read_stored_card(root, "Alice").await;
    assert_eq!(stored.pointer("/name"), Some(&json!("Updated Alice")));
    assert_eq!(
        stored.pointer("/data/extensions/world"),
        Some(&json!("Lore v1"))
    );
    assert!(
        worlds
            .get_world_info("Lore v2")
            .await
            .expect("read proposed lorebook")
            .is_none()
    );

    let result = service
        .resolve_lorebook_adoption(ResolveCharacterLorebookAdoptionDto {
            name: "Alice".into(),
            choice: CharacterLorebookAdoptionChoice::Adopt,
            token,
        })
        .await
        .expect("adopt incoming lorebook");
    assert!(
        matches!(result, CharacterLorebookAdoptionDto::Linked { world, created: true, .. } if world == "Lore v2")
    );
    assert_eq!(
        read_stored_card(root, "Alice")
            .await
            .pointer("/data/extensions/world"),
        Some(&json!("Lore v2"))
    );
    assert_eq!(
        worlds
            .get_world_info("Lore v1")
            .await
            .expect("read local lorebook"),
        Some(local)
    );
    assert_eq!(
        worlds
            .get_world_info("Lore v2")
            .await
            .expect("read adopted lorebook")
            .expect("adopted lorebook exists")
            .pointer("/entries/0/content"),
        Some(&json!("new version"))
    );
}

#[tokio::test]
async fn character_service_rejects_stale_lorebook_adoption() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let (service, worlds) = character_service_with_world_repository(root).await;
    worlds
        .save_world_info("Lore", &world_info("local version one"))
        .await
        .expect("save local lorebook");
    let mut card = character_card("Alice", json!({ "world": "Lore" }));
    card["data"]["character_book"] = character_book("Lore", "embedded update");
    fs::write(
        root.join("default-user/characters/Alice.png"),
        character_png(&card),
    )
    .await
    .expect("write character card");
    let CharacterLorebookAdoptionDto::Decision { token, .. } = service
        .adopt_character_lorebook("Alice")
        .await
        .expect("prepare menu adoption")
    else {
        panic!("menu adoption must ask before changing local content");
    };
    let newer = world_info("local version two");
    worlds
        .save_world_info("Lore", &newer)
        .await
        .expect("edit lorebook while decision is pending");
    let error = service
        .resolve_lorebook_adoption(ResolveCharacterLorebookAdoptionDto {
            name: "Alice".into(),
            choice: CharacterLorebookAdoptionChoice::Update,
            token,
        })
        .await
        .expect_err("reject the stale decision");
    assert!(matches!(error, ApplicationError::Conflict(_)));
    assert_eq!(
        worlds
            .get_world_info("Lore")
            .await
            .expect("read newer local lorebook"),
        Some(newer)
    );
}

#[tokio::test]
async fn character_service_import_auto_links_embedded_lorebook_without_dropping_unknown_fields() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let (service, world_repository) = character_service_with_world_repository(root).await;
    let agent_assets = json!({ "skills": { "version": 1, "items": [] } });
    let mut card = character_card(
        "Alice",
        json!({ "custom": "kept", "tauritavern": agent_assets }),
    );
    card["data"]["character_book"] = json!({
        "name": "Embedded Lore",
        "entries": [{
            "id": 1,
            "keys": ["alpha"],
            "content": "embedded lore",
            "enabled": true,
            "extensions": {}
        }],
        "extensions": {}
    });
    let import_path = root.join("import.png");
    fs::write(&import_path, character_png(&card))
        .await
        .expect("write import png");

    let imported = service
        .import_character(ImportCharacterDto {
            file_path: import_path.to_string_lossy().to_string(),
            preserve_file_name: None,
        })
        .await
        .expect("import character");

    assert_eq!(imported.agent_assets, Some(agent_assets));
    let stored_card = read_stored_card(root, &imported.character_id).await;
    assert_eq!(
        stored_card.pointer("/data/extensions/world"),
        Some(&json!("Embedded Lore"))
    );
    assert_eq!(stored_card.pointer("/unknownTop/kept"), Some(&json!(true)));
    assert_eq!(
        stored_card.pointer("/data/extensions/custom"),
        Some(&json!("kept"))
    );
    let world = world_repository
        .get_world_info("Embedded Lore")
        .await
        .expect("read world info")
        .expect("world info imported");
    assert_eq!(
        world.pointer("/entries/1/content"),
        Some(&json!("embedded lore"))
    );

    let mut named_card = character_card("Named Import", json!({ "world": "Embedded Lore" }));
    named_card["data"]["character_book"] = character_book("Embedded Lore", "updated embedded lore");
    let named_import_path = root.join("named-import.png");
    fs::write(&named_import_path, character_png(&named_card))
        .await
        .expect("write named import png");

    let named_import = service
        .import_character(ImportCharacterDto {
            file_path: named_import_path.to_string_lossy().to_string(),
            preserve_file_name: Some("Named.png".to_string()),
        })
        .await
        .expect("import new character with a prescribed file name");
    assert_eq!(named_import.character_id, "Named");
    let named_stored_card = read_stored_card(root, "Named").await;
    assert_eq!(
        named_stored_card.pointer("/data/extensions/world"),
        Some(&json!("Embedded Lore (1)"))
    );
    assert!(
        world_repository
            .get_world_info("Embedded Lore (1)")
            .await
            .expect("read named import world info")
            .is_some()
    );

    // Legacy V1 card storing top-level `extensions.tauritavern` must also populate `agent_assets`.
    let legacy_assets = json!({
        "agentProfiles": { "version": 1, "items": [{ "profile": { "id": "legacy-prof" } }] }
    });
    let legacy_card = json!({
        "name": "LegacyAgentCard",
        "description": "v1 card",
        "extensions": { "tauritavern": legacy_assets }
    });
    let legacy_path = root.join("legacy-agent.json");
    fs::write(
        &legacy_path,
        serde_json::to_vec(&legacy_card).expect("serialize legacy card"),
    )
    .await
    .expect("write legacy card");
    let legacy_imported = service
        .import_character(ImportCharacterDto {
            file_path: legacy_path.to_string_lossy().to_string(),
            preserve_file_name: None,
        })
        .await
        .expect("import legacy card with top-level extensions.tauritavern");
    assert_eq!(legacy_imported.agent_assets, Some(legacy_assets));
}

#[tokio::test]
async fn character_service_import_keeps_unrecognized_embedded_lorebook_data() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let service = character_service(root).await;
    let mut card = character_card("Alice", json!({}));
    card["data"]["character_book"] = json!({ "entries": "not a supported entry set" });
    let import_path = root.join("import.png");
    fs::write(&import_path, character_png(&card))
        .await
        .expect("write import png");

    let imported = service
        .import_character(ImportCharacterDto {
            file_path: import_path.to_string_lossy().to_string(),
            preserve_file_name: None,
        })
        .await
        .expect("import card with opaque optional lorebook data");

    assert!(matches!(
        imported.lorebook,
        CharacterLorebookAdoptionDto::Failed
    ));
    let stored = read_stored_card(root, &imported.character_id).await;
    assert_eq!(
        stored.pointer("/data/character_book/entries"),
        Some(&json!("not a supported entry set"))
    );
    service
        .adopt_character_lorebook(&imported.character_id)
        .await
        .expect_err("standalone adoption reports the invalid lorebook as an error");
}

#[tokio::test]
async fn character_service_updates_the_linked_copy_without_overwriting_the_base_book() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let (service, worlds) = character_service_with_world_repository(root).await;
    let unrelated = world_info("another character's book");
    let local = world_info("local edits in the copy");
    worlds
        .save_world_info("Lore", &unrelated)
        .await
        .expect("save unrelated lorebook");
    let mut incoming = character_card("Updated", json!({ "world": "Lore" }));
    incoming["data"]["character_book"] = character_book("Lore", "incoming content");
    let source = root.join("incoming.png");
    fs::write(&source, character_png(&incoming))
        .await
        .expect("write incoming card");
    worlds
        .save_world_info("Lore (1)", &local)
        .await
        .expect("save current copy");
    fs::write(
        root.join("default-user/characters/Update.png"),
        character_png(&character_card("Update", json!({ "world": "Lore (1)" }))),
    )
    .await
    .expect("write character to update");
    let imported = service
        .replace_character(ReplaceCharacterDto {
            name: "Update".into(),
            file_path: source.to_string_lossy().into(),
        })
        .await
        .expect("replace character to update");
    let CharacterLorebookAdoptionDto::Decision {
        world,
        target,
        can_update,
        token,
    } = imported.lorebook
    else {
        panic!("copy update requires a decision");
    };
    assert_eq!(world, "Lore (1)");
    assert_eq!(target, "Lore (2)");
    assert!(can_update);
    service
        .resolve_lorebook_adoption(ResolveCharacterLorebookAdoptionDto {
            name: "Update".into(),
            choice: CharacterLorebookAdoptionChoice::Update,
            token,
        })
        .await
        .expect("update current copy");
    assert_eq!(
        read_stored_card(root, "Update")
            .await
            .pointer("/data/extensions/world"),
        Some(&json!("Lore (1)"))
    );
    assert_eq!(
        worlds
            .get_world_info("Lore (1)")
            .await
            .expect("read updated copy")
            .expect("updated copy exists")
            .pointer("/entries/0/content"),
        Some(&json!("incoming content"))
    );

    assert_eq!(
        worlds
            .get_world_info("Lore")
            .await
            .expect("read unrelated lorebook"),
        Some(unrelated)
    );
}

#[tokio::test]
async fn character_service_keeps_an_equal_copy_when_an_earlier_name_is_vacant() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let (service, worlds) = character_service_with_world_repository(root).await;
    let mut incoming = character_card("Seed", json!({}));
    incoming["data"]["character_book"] = character_book("Lore", "incoming content");
    let source = root.join("incoming.png");
    fs::write(&source, character_png(&incoming))
        .await
        .expect("write incoming card");
    service
        .import_character(ImportCharacterDto {
            file_path: source.to_string_lossy().into(),
            preserve_file_name: None,
        })
        .await
        .expect("import embedded lorebook");
    let adopted = worlds
        .get_world_info("Lore")
        .await
        .expect("read imported lorebook")
        .expect("imported lorebook exists");
    worlds
        .save_world_info("Lore (1)", &adopted)
        .await
        .expect("save identical copy");
    worlds
        .delete_world_info("Lore")
        .await
        .expect("vacate the earlier name");
    service
        .create_character(create_character("Gap", json!({ "world": "Lore (1)" })))
        .await
        .expect("create character using the copy");

    let imported = service
        .replace_character(ReplaceCharacterDto {
            name: "Gap".into(),
            file_path: source.to_string_lossy().into(),
        })
        .await
        .expect("replace character with the same lorebook content");
    assert!(
        matches!(imported.lorebook, CharacterLorebookAdoptionDto::Linked { world, created: false, updated: false, .. } if world == "Lore (1)")
    );
    assert!(
        worlds
            .get_world_info("Lore")
            .await
            .expect("check the earlier name remains vacant")
            .is_none()
    );
}

#[tokio::test]
async fn character_service_replaces_an_unreadable_existing_card() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let service = character_service(root).await;
    service
        .create_character(create_character("Broken", json!({})))
        .await
        .expect("create character to corrupt");
    let db_path = root.join("_tauritavern/library.db");
    tokio::task::spawn_blocking(move || {
        let conn = tt_adapter_storage_core::sqlite::rusqlite::Connection::open(&db_path)
            .expect("open library.db");
        conn.execute(
            "UPDATE characters SET full_card_json = '{' WHERE avatar = 'Broken.png'",
            [],
        )
        .expect("corrupt stored card json");
    })
    .await
    .expect("join corrupt update");
    let replacement_path = root.join("replacement.png");
    fs::write(
        &replacement_path,
        character_png(&character_card(
            "Recovered",
            json!({ "world": "OtherBook" }),
        )),
    )
    .await
    .expect("write replacement card");

    let replaced = service
        .replace_character(ReplaceCharacterDto {
            file_path: replacement_path.to_string_lossy().to_string(),
            name: "Broken".to_string(),
        })
        .await
        .expect("replace unreadable card");

    assert_eq!(replaced.character_id, "Broken");
    let stored = read_stored_card(root, "Broken").await;
    assert_eq!(stored.pointer("/name"), Some(&json!("Recovered")));
    assert_eq!(stored.pointer("/data/extensions/world"), Some(&json!("")));
}

#[tokio::test]
async fn character_service_replace_rejects_non_segment_storage_identity() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let service = character_service(root).await;

    let error = service
        .replace_character(ReplaceCharacterDto {
            file_path: root.join("replacement.png").to_string_lossy().to_string(),
            name: "../outside".to_string(),
        })
        .await
        .expect_err("path-like replacement identity must fail before repository lookup");

    assert!(matches!(error, ApplicationError::ValidationError(_)));
}

#[tokio::test]
async fn character_service_single_merge_preserves_open_fields_and_uses_upstream_validation() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let service = character_service(root).await;
    service
        .create_character(create_character("Alice", json!({ "custom": "kept" })))
        .await
        .expect("create character");

    service
        .merge_character_card_data(
            "Alice",
            MergeCharacterCardDataDto {
                update_json: json!({
                    "description": "merged description",
                    "data": {
                        "description": "merged description",
                        "extensions": {
                            "newFlag": true
                        }
                    }
                })
                .to_string(),
            },
        )
        .await
        .expect("merge card data");
    let merged = read_stored_card(root, "Alice").await;
    assert_eq!(
        merged.pointer("/data/description"),
        Some(&json!("merged description"))
    );
    assert_eq!(merged.pointer("/unknownTop/kept"), Some(&json!(true)));
    assert_eq!(
        merged.pointer("/data/extensions/newFlag"),
        Some(&json!(true))
    );

    service
        .merge_character_card_data(
            "Alice",
            MergeCharacterCardDataDto {
                update_json: json!({
                    "data": {
                        "extensions": "not an object"
                    }
                })
                .to_string(),
            },
        )
        .await
        .expect("V3 accepts open extension field types");
    assert_eq!(
        read_stored_card(root, "Alice")
            .await
            .pointer("/data/extensions"),
        Some(&json!("not an object"))
    );

    let error = service
        .merge_character_card_data(
            "Alice",
            MergeCharacterCardDataDto {
                update_json: json!({
                    "description": "__@@UNSET@@__",
                    "data": "not an object"
                })
                .to_string(),
            },
        )
        .await
        .expect_err("V3 still requires an object data container");
    assert!(matches!(error, ApplicationError::ValidationError(_)));
}

fn stored_extensions(png: &[u8]) -> [String; 2] {
    let chunks = read_text_chunks_from_png(png).expect("read card chunks");
    ["chara", "ccv3"].map(|keyword| {
        let chunk = chunks
            .iter()
            .find(|chunk| chunk.keyword == keyword)
            .expect("card chunk");
        let card = BASE64.decode(&chunk.text).expect("decode card chunk");
        JsonDocument::parse(&card)
            .expect("parse card")
            .object_mut(&["data", "extensions"])
            .expect("open extensions")
            .expect("extensions object")
            .to_string()
    })
}

fn json_extensions_raw(card_json: &str) -> String {
    JsonDocument::parse(card_json.as_bytes())
        .expect("parse card")
        .object_mut(&["data", "extensions"])
        .expect("open extensions")
        .expect("extensions object")
        .to_string()
}

#[tokio::test]
async fn character_card_writes_keep_the_order_of_keys_rust_does_not_own() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let service = character_service(root).await;
    let both = |extensions: &str| [extensions.to_string(), extensions.to_string()];

    let assert_disk_pure_avatar = |name: &str| {
        let path = root.join(format!("default-user/characters/{name}.png"));
        let disk_png = std::fs::read(&path).expect("read disk avatar png");
        assert!(
            read_character_data_from_png(&disk_png).is_err(),
            "disk character PNG `{name}.png` must be pure avatar with zero chara/ccv3 chunks"
        );
    };
    let check_sqlite_and_export =
        |name: &'static str, expected_sqlite: &'static str, expected_export: &'static str| {
            let svc = &service;
            async move {
                assert_disk_pure_avatar(name);
                let stored_json = svc
                    .get_character(name)
                    .await
                    .expect("get character")
                    .json_data;
                assert_eq!(json_extensions_raw(&stored_json), expected_sqlite);
                let exported_png = svc
                    .export_character_content(ExportCharacterContentDto {
                        name: name.to_string(),
                        format: "png".to_string(),
                    })
                    .await
                    .expect("export png")
                    .data;
                assert_eq!(stored_extensions(&exported_png), both(expected_export));
                exported_png
            }
        };

    let extensions = r#"{"zeta":1,"alpha":{"b":1,"a":2},"mid":[{"y":1,"x":2}]}"#;
    let extensions_exported =
        r#"{"zeta":1,"alpha":{"b":1,"a":2},"mid":[{"y":1,"x":2}],"fav":false}"#;
    let card_json = format!(
        r#"{{"spec":"chara_card_v2","spec_version":"2.0","name":"Alice","description":"","personality":"","scenario":"","first_mes":"","mes_example":"","data":{{"name":"Alice","extensions":{extensions}}}}}"#
    );
    service
        .create_character(CreateCharacterDto {
            card_json,
            file_name: None,
            primary_lorebook: None,
        })
        .await
        .expect("create character");
    let _ = check_sqlite_and_export("Alice", extensions, extensions_exported).await;

    let read_card = service
        .get_character("Alice")
        .await
        .expect("get character")
        .json_data;
    service
        .update_character_card_data(
            "Alice",
            UpdateCharacterCardDataDto {
                card_json: read_card,
                avatar_path: None,
                crop: None,
                materialize_primary_lorebook: true,
            },
        )
        .await
        .expect("save edited card");
    let _ = check_sqlite_and_export("Alice", extensions, extensions_exported).await;

    service
        .merge_character_card_data(
            "Alice",
            MergeCharacterCardDataDto {
                update_json: r#"{"data":{"extensions":{"added":true,"alpha":{"c":3}}}}"#
                    .to_string(),
            },
        )
        .await
        .expect("merge attributes");
    let merged = r#"{"zeta":1,"alpha":{"b":1,"a":2,"c":3},"mid":[{"y":1,"x":2}],"added":true}"#;
    let exported_extensions =
        r#"{"zeta":1,"alpha":{"b":1,"a":2,"c":3},"mid":[{"y":1,"x":2}],"added":true,"fav":false}"#;
    let _ = check_sqlite_and_export("Alice", merged, exported_extensions).await;

    service
        .rename_character(RenameCharacterDto {
            old_name: "Alice".to_string(),
            new_name: "Bob".to_string(),
        })
        .await
        .expect("rename character");
    let exported = check_sqlite_and_export("Bob", merged, exported_extensions).await;

    let import_path = root.join("import.png");
    fs::write(&import_path, exported)
        .await
        .expect("write import png");
    service
        .import_character(ImportCharacterDto {
            file_path: import_path.to_string_lossy().to_string(),
            preserve_file_name: Some("Carol.png".to_string()),
        })
        .await
        .expect("import character");
    let _ = check_sqlite_and_export("Carol", exported_extensions, exported_extensions).await;
}

#[tokio::test]
async fn character_service_import_supports_json_png_and_uppercase_extensions_without_preserved_name()
 {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let service = character_service(root).await;

    let cases = [
        ("alpha.json", "Alpha Json", "Lowercase JSON card", false),
        ("BETA.JSON", "Beta UpperJson", "Uppercase JSON card", false),
        ("gamma.png", "Gamma Png", "Lowercase PNG card", true),
        ("DELTA.PNG", "Delta UpperPng", "Uppercase PNG card", true),
    ];

    let mut imported_stems = Vec::new();
    for (file_name, char_name, greeting, is_png) in cases {
        let mut card = character_card(char_name, json!({ "importSource": file_name }));
        card["first_mes"] = json!(greeting);
        card["data"]["first_mes"] = json!(greeting);
        let source_path = root.join(file_name);
        let bytes = if is_png {
            character_png(&card)
        } else {
            serde_json::to_vec(&card).expect("serialize character json")
        };
        fs::write(&source_path, bytes)
            .await
            .expect("write import card fixture");

        let imported = service
            .import_character(ImportCharacterDto {
                file_path: source_path.to_string_lossy().to_string(),
                preserve_file_name: None,
            })
            .await
            .unwrap_or_else(|err| {
                panic!("importing {file_name} with preserve_file_name=None failed: {err}")
            });

        let stem = imported.character_id;

        let fetched = service
            .get_character(&stem)
            .await
            .expect("read imported character back from SQLite");
        assert_eq!(fetched.avatar, format!("{stem}.png"));
        let fetched_json: Value =
            serde_json::from_str(&fetched.json_data).expect("parse fetched json_data");
        assert_eq!(fetched_json.pointer("/data/name"), Some(&json!(char_name)));
        assert_eq!(
            fetched_json.pointer("/data/first_mes"),
            Some(&json!(greeting))
        );
        assert_eq!(
            fetched_json.pointer("/data/extensions/importSource"),
            Some(&json!(file_name))
        );

        let stored = read_stored_card(root, &stem).await;
        assert_eq!(stored.pointer("/data/name"), Some(&json!(char_name)));
        assert_eq!(stored.pointer("/data/first_mes"), Some(&json!(greeting)));
        assert_eq!(
            stored.pointer("/data/extensions/importSource"),
            Some(&json!(file_name))
        );
        assert_eq!(stored.pointer("/unknownTop/kept"), Some(&json!(true)));
        imported_stems.push(stem);
    }

    let listed = service
        .get_all_characters()
        .await
        .expect("list all imported characters");
    assert_eq!(listed.len(), 4);
    for stem in imported_stems {
        assert!(
            listed.iter().any(|c| c.avatar == format!("{stem}.png")),
            "expected {stem}.png in get_all_characters"
        );
    }
}

/// D3-R5-02 (R4-P1-02): If Sync concurrently replaces a character (A -> B, changing BOTH card
/// metadata AND avatar pixels) AFTER `CharacterService::export_character_content` builds export
/// card A and BEFORE PNG encoding, export MUST NOT emit mixed `metadata A + avatar B`! Instead
/// it detects the revision conflict, rebuilds from coherent snapshot B (preserving application
/// export processing like private-field stripping & lorebook materialization), and encodes
/// complete Version B (metadata B + avatar B).
#[tokio::test]
async fn character_service_png_export_never_mixes_stale_card_json_with_newer_sync_avatar() {
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tt_adapter_storage_userdata::SqliteSyncProjection;
    use tt_adapter_storage_userdata::png_card_metadata::{
        read_character_data_from_png, strip_character_data_from_png,
    };
    use tt_domain::models::character::Character;
    use tt_ports::repositories::character_repository::{
        CharacterChat, CharacterCreateResult, CharacterExportSnapshot, CharacterRepository,
        StoredCharacter,
    };
    use tt_ports::sync::{SyncPrimaryStorageProjection, SyncProjectedMutation};

    struct ExportRaceCharacterRepo {
        inner: Arc<SqliteCharacterRepository>,
        attempts: Arc<AtomicUsize>,
        on_first_export_encode: Arc<dyn Fn() + Send + Sync>,
    }

    #[async_trait]
    impl CharacterRepository for ExportRaceCharacterRepo {
        async fn find_by_name(&self, name: &str) -> Result<StoredCharacter, DomainError> {
            self.inner.find_by_name(name).await
        }
        async fn find_all(&self) -> Result<Vec<Character>, DomainError> {
            self.inner.find_all().await
        }
        async fn list_avatar_filenames(&self) -> Result<Vec<String>, DomainError> {
            self.inner.list_avatar_filenames().await
        }
        async fn delete(&self, name: &str, delete_chats: bool) -> Result<(), DomainError> {
            self.inner.delete(name, delete_chats).await
        }
        async fn write_character_card_json(
            &self,
            name: &str,
            character_card_json: &str,
            avatar_path: Option<&Path>,
            crop: Option<tt_ports::avatar_images::ImageCrop>,
        ) -> Result<(), DomainError> {
            self.inner
                .write_character_card_json(name, character_card_json, avatar_path, crop)
                .await
        }
        async fn rename(&self, old_name: &str, new_name: &str) -> Result<String, DomainError> {
            self.inner.rename(old_name, new_name).await
        }
        async fn duplicate(&self, name: &str) -> Result<String, DomainError> {
            self.inner.duplicate(name).await
        }
        async fn import_character(
            &self,
            file_path: &Path,
            preserve_file_name: Option<String>,
        ) -> Result<StoredCharacter, DomainError> {
            self.inner
                .import_character(file_path, preserve_file_name)
                .await
        }
        async fn replace_character(
            &self,
            file_path: &Path,
            name: &str,
            primary_lorebook: &str,
        ) -> Result<StoredCharacter, DomainError> {
            self.inner
                .replace_character(file_path, name, primary_lorebook)
                .await
        }
        async fn read_character_card_json(&self, name: &str) -> Result<String, DomainError> {
            self.inner.read_character_card_json(name).await
        }
        async fn read_character_export_snapshot(
            &self,
            name: &str,
        ) -> Result<CharacterExportSnapshot, DomainError> {
            self.inner.read_character_export_snapshot(name).await
        }
        async fn verify_character_export_snapshot_revision(
            &self,
            name: &str,
            snapshot: &CharacterExportSnapshot,
        ) -> Result<(), DomainError> {
            self.inner
                .verify_character_export_snapshot_revision(name, snapshot)
                .await
        }
        async fn export_character_png_bytes_from_snapshot(
            &self,
            name: &str,
            snapshot: &CharacterExportSnapshot,
            character_card_json: &str,
        ) -> Result<Vec<u8>, DomainError> {
            let call_idx = self.attempts.fetch_add(1, Ordering::SeqCst);
            if call_idx == 0 {
                (self.on_first_export_encode)();
            }
            self.inner
                .export_character_png_bytes_from_snapshot(name, snapshot, character_card_json)
                .await
        }
        async fn export_character_png_bytes(
            &self,
            name: &str,
            character_card_json: &str,
        ) -> Result<Vec<u8>, DomainError> {
            self.inner
                .export_character_png_bytes(name, character_card_json)
                .await
        }
        async fn create_with_avatar(
            &self,
            file_name: &str,
            character_card_json: &str,
            avatar_path: Option<&Path>,
            crop: Option<tt_ports::avatar_images::ImageCrop>,
        ) -> Result<CharacterCreateResult, DomainError> {
            self.inner
                .create_with_avatar(file_name, character_card_json, avatar_path, crop)
                .await
        }
        async fn get_character_chats(
            &self,
            name: &str,
            simple: bool,
        ) -> Result<Vec<CharacterChat>, DomainError> {
            self.inner.get_character_chats(name, simple).await
        }
        async fn clear_cache(&self) -> Result<(), DomainError> {
            self.inner.clear_cache().await
        }
    }

    fn make_rgb_png(r: u8, g: u8, b: u8) -> Vec<u8> {
        let mut img = image::RgbaImage::new(4, 4);
        for pixel in img.pixels_mut() {
            *pixel = image::Rgba([r, g, b, 255]);
        }
        let mut out = Vec::new();
        let mut cursor = std::io::Cursor::new(&mut out);
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .expect("encode solid rgb png");
        out
    }

    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let default_user = root.join("default-user");
    let characters_dir = default_user.join("characters");
    let default_avatar = default_user.join("default.png");
    fs::create_dir_all(&characters_dir)
        .await
        .expect("create characters dir");
    fs::write(&default_avatar, minimal_png())
        .await
        .expect("write default avatar");

    let library = SqliteLibrary::open(root).expect("open sqlite library");
    let sqlite_chat_repository = Arc::new(SqliteChatRepository::new(
        Arc::clone(&library),
        Default::default(),
        Arc::default(),
        4 * 1024 * 1024,
    ));
    let sqlite_character_repository = Arc::new(SqliteCharacterRepository::new(
        Arc::clone(&library),
        characters_dir.clone(),
        default_user.join("user/images"),
        default_avatar,
        Arc::new(tt_adapter_media::MediaAvatarImageProcessor),
    ));
    let world_repository = Arc::new(SqliteWorldInfoRepository::new(
        Arc::clone(&library),
        Arc::default(),
        4 * 1024 * 1024,
    ));
    let agent_repository = Arc::new(SqliteAgentRepository::new(
        Arc::clone(&library),
        root.join("_tauritavern/agent-workspaces"),
    ));
    let lifecycle_service = Arc::new(AgentWorkspaceLifecycleService::new(
        agent_repository,
        Arc::new(NoActiveAgentRuns),
        Arc::new(Mutex::new(())),
    ));
    let chat_history_coordinator = Arc::new(ChatHistoryCoordinator::new(
        sqlite_chat_repository.clone(),
        sqlite_chat_repository.clone(),
    ));

    let avatar_a = make_rgb_png(220, 20, 20);
    let avatar_b = make_rgb_png(20, 220, 60);
    assert_ne!(avatar_a, avatar_b);

    let mut card_a = character_card("ExportRace", json!({}));
    card_a["description"] = json!("Export Version A");
    card_a["data"]["description"] = json!("Export Version A");
    card_a["fav"] = json!(true);

    let mut card_b = character_card("ExportRace", json!({}));
    card_b["description"] = json!("Export Version B");
    card_b["data"]["description"] = json!("Export Version B");
    card_b["fav"] = json!(true);
    card_b["chat"] = json!("private-chat-session");

    fn encode_character_lrec_mutation(
        avatar: &str,
        name: &str,
        card_json: &str,
        modified_ms: u64,
    ) -> SyncProjectedMutation {
        let scratch = tempfile::tempdir().expect("create scratch tempdir");
        let scratch_lib = SqliteLibrary::open(scratch.path()).expect("open scratch sqlite");
        let shallow_json = json!({ "name": name }).to_string();
        scratch_lib
            .with_tx(|tx| {
                tx.execute(
                    "INSERT INTO characters (
                        avatar, name, chat_stem, shallow_json, full_card_json,
                        png_size, png_mtime_ms, png_ctime_ms, updated_at_ms, revision
                     ) VALUES (?1, ?2, NULL, ?3, ?4, 0, ?5, ?5, ?5, 1)",
                    tt_adapter_storage_core::sqlite::rusqlite::params![
                        avatar,
                        name,
                        shallow_json,
                        card_json,
                        modified_ms as i64
                    ],
                )
                .map_err(|e| DomainError::InternalError(e.to_string()))?;
                Ok(())
            })
            .expect("seed scratch character row");
        let files = SqliteSyncProjection::new(scratch_lib)
            .project_selected(&|rel| rel.starts_with("_lumen/records/characters/"), true)
            .expect("project character LREC");
        assert_eq!(files.len(), 1);
        let file = files.into_iter().next().unwrap();
        SyncProjectedMutation::Upsert {
            relative_path: file.relative_path,
            bytes: file.bytes,
            modified_ms,
        }
    }

    let pure_avatar_a = strip_character_data_from_png(&avatar_a).unwrap();
    let pure_avatar_b = strip_character_data_from_png(&avatar_b).unwrap();
    let mutation_a = encode_character_lrec_mutation(
        "ExportRace.png",
        "ExportRace",
        &serde_json::to_string(&card_a).unwrap(),
        5_000,
    );
    let mutation_b = encode_character_lrec_mutation(
        "ExportRace.png",
        "ExportRace",
        &serde_json::to_string(&card_b).unwrap(),
        6_000,
    );

    let proj =
        SqliteSyncProjection::new(Arc::clone(&library)).with_characters_dir(characters_dir.clone());
    std::fs::write(characters_dir.join("ExportRace.png"), &pure_avatar_a)
        .expect("seed pure disk avatar A");
    proj.apply_mutations(&[mutation_a], true)
        .expect("seed Version A via Policy v2 LREC Sync");
    sqlite_character_repository
        .migrate_legacy_disk_characters()
        .await
        .expect("complete v9 migration");

    let attempts = Arc::new(AtomicUsize::new(0));
    let proj_hook =
        SqliteSyncProjection::new(Arc::clone(&library)).with_characters_dir(characters_dir.clone());
    let chars_dir_hook = characters_dir;

    let race_repo = Arc::new(ExportRaceCharacterRepo {
        inner: sqlite_character_repository,
        attempts: Arc::clone(&attempts),
        on_first_export_encode: Arc::new(move || {
            std::fs::write(chars_dir_hook.join("ExportRace.png"), &pure_avatar_b)
                .expect("concurrent LT-Sync writes pure disk avatar B");
            proj_hook
                .apply_mutations(std::slice::from_ref(&mutation_b), true)
                .expect(
                    "concurrent Policy v2 LREC replaces ExportRace A -> B after build_export_card",
                );
        }),
    });

    let service = CharacterService::new(
        race_repo,
        sqlite_chat_repository,
        world_repository,
        lifecycle_service,
        chat_history_coordinator,
    );

    let exported = service
        .export_character_content(ExportCharacterContentDto {
            name: "ExportRace".to_string(),
            format: "png".to_string(),
        })
        .await
        .expect("PNG export retries and succeeds with coherent Version B");

    assert_eq!(
        attempts.load(Ordering::SeqCst),
        2,
        "export MUST detect version conflict on attempt 1 and retry on attempt 2"
    );

    let exported_card_json =
        read_character_data_from_png(&exported.data).expect("decode exported PNG card JSON");
    let exported_card: Value =
        serde_json::from_str(&exported_card_json).expect("parse exported card JSON");
    assert_eq!(
        exported_card.pointer("/data/description"),
        Some(&json!("Export Version B")),
        "exported PNG metadata MUST belong to Version B, NOT stale Version A"
    );
    // Application-level export sanitization (`unset_private_fields`: `fav = false`, `chat` removed)
    // MUST still apply on retry!
    assert_eq!(
        exported_card.get("fav"),
        Some(&json!(false)),
        "application export processing (fav reset) MUST still run on retry"
    );
    assert!(
        exported_card.get("chat").is_none(),
        "application export processing (private chat removal) MUST still run on retry"
    );
    assert_eq!(
        strip_character_data_from_png(&exported.data).unwrap(),
        strip_character_data_from_png(&avatar_b).unwrap(),
        "exported PNG avatar pixels MUST match Version B, strictly matching exported metadata B"
    );
}
