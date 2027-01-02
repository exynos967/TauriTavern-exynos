use super::*;
use tt_adapter_media::FileAvatarRepository;
use tt_adapter_storage_core::sqlite::rusqlite::params;
use tt_application::services::generation_runtime::GenerationRuntime;
use tt_application::services::settings_service::SettingsService;

fn settings_service(root: &Path) -> (Arc<SqliteLibrary>, SettingsService) {
    let library = SqliteLibrary::open(root).expect("open sqlite library");
    let service = SettingsService::new(
        Arc::new(FileAvatarRepository::new(
            root.join("default-user/User Avatars"),
        )),
        Arc::new(SqliteSettingsRepository::new(
            Arc::clone(&library),
            root.join("default-user"),
            JsonDocument::default(),
            Default::default(),
            Arc::default(),
            4 * 1024 * 1024,
        )),
        Arc::new(HttpClientPool::new("TauriTavern contract tests")),
        Arc::new(SqliteChatRepository::new(
            Arc::clone(&library),
            Default::default(),
            Arc::default(),
            4 * 1024 * 1024,
        )),
        Arc::new(GenerationRuntime::new(None, true)),
    );
    (library, service)
}

async fn commit(service: &SettingsService, settings: &str) {
    let commit = service.begin_commit(None).await.unwrap();
    service
        .append_commit(&commit.session_id, 0, settings.as_bytes())
        .await
        .unwrap();
    service
        .finish_commit(&commit.session_id, settings.len() as u64)
        .await
        .unwrap();
}

async fn read_settings(service: &SettingsService) -> String {
    let response = service.get_sillytavern_settings().await.unwrap();
    let response: Value = serde_json::from_slice(&response.bytes).unwrap();
    response["settings"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn committed_settings_read_back_as_the_text_that_was_committed() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let (_library, service) = settings_service(temp.path());
    // Rust strings cannot hold the lone surrogate that JavaScript writes as this escape.
    let extension_settings = r#"{"zeta":1,"alpha":{"b":"\ud83d","a":2},"mid":[3]}"#;
    commit(
        &service,
        &format!(r#"{{"firstRun":false,"extension_settings":{extension_settings}}}"#),
    )
    .await;

    let settings = read_settings(&service).await;
    assert!(settings.contains(extension_settings), "{settings}");
}

#[tokio::test]
async fn restoring_a_snapshot_that_cannot_be_split_changes_nothing() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let (library, service) = settings_service(temp.path());
    commit(&service, r#"{"marker":"old"}"#).await;
    // Splitting opens accountStorage, whose key Rust cannot decode.
    let snapshot = "settings_default-user_20260101-000000.json";
    library
        .write_async(move |conn| {
            conn.execute(
                "INSERT INTO settings_snapshots (id, created_at_ms, raw_json) VALUES (?1, ?2, ?3)",
                params![
                    snapshot,
                    1_767_225_600_000_i64,
                    r#"{"power_user":{"personas":{"review.png":"Alice"}},"accountStorage":{"\ud800":1}}"#,
                ],
            )
            .expect("insert corrupt snapshot");
            Ok(())
        })
        .await
        .unwrap();

    assert!(service.restore_snapshot(snapshot).await.is_err());

    assert!(
        !temp
            .path()
            .join("default-user/User Avatars/review.png")
            .exists()
    );
    let settings = read_settings(&service).await;
    assert!(settings.contains(r#""marker":"old""#), "{settings}");
}

#[tokio::test]
async fn settings_get_exposes_authoritative_preset_revisions_and_guards_dual_window_saves() {
    use crate::presentation::errors::CommandError;
    use tt_adapter_storage_core::repositories::SqlitePresetRepository;
    use tt_application::services::preset_service::PresetService;
    use tt_domain::errors::DomainError;
    use tt_domain::models::preset::PresetType;

    let temp = tempfile::tempdir().expect("create temp dir");
    let (library, settings_service) = settings_service(temp.path());
    let preset_repo = Arc::new(SqlitePresetRepository::new(Arc::clone(&library)));
    let preset_service = PresetService::new(preset_repo);

    // Seed initial preset with expected_revision = 0 -> revision 1.
    let initial_rev = preset_service
        .save_preset_with_revision(
            "Shared",
            &PresetType::OpenAI,
            r#"{"temperature":0.7,"top_p":0.95}"#,
            Some(0),
        )
        .await
        .expect("seed preset");
    assert_eq!(initial_rev, 1);

    // Two windows load settings concurrently and observe authoritative preset_revisions = 1.
    let window_a_payload: Value = serde_json::from_slice(
        &settings_service
            .get_sillytavern_settings()
            .await
            .unwrap()
            .bytes,
    )
    .unwrap();
    let window_b_payload: Value = serde_json::from_slice(
        &settings_service
            .get_sillytavern_settings()
            .await
            .unwrap()
            .bytes,
    )
    .unwrap();
    let rev_a = window_a_payload["preset_revisions"]["openai"]["Shared"]
        .as_i64()
        .expect("window A sees authoritative openai preset revision");
    let rev_b = window_b_payload["preset_revisions"]["openai"]["Shared"]
        .as_i64()
        .expect("window B sees authoritative openai preset revision");
    assert_eq!(rev_a, 1);
    assert_eq!(rev_b, 1);

    // Window A saves first with expected_revision = 1 -> succeeds at revision 2.
    let next_rev = preset_service
        .save_preset_with_revision(
            "Shared",
            &PresetType::OpenAI,
            r#"{"temperature":1.15,"marker":"window-a"}"#,
            Some(rev_a),
        )
        .await
        .expect("window A save succeeds");
    assert_eq!(next_rev, 2);

    // Window B saves with stale expected_revision = 1 -> fails with Conflict (CommandError::Conflict / HTTP 409).
    let conflict = preset_service
        .save_preset_with_revision(
            "Shared",
            &PresetType::OpenAI,
            r#"{"temperature":0.2,"marker":"window-b-stale"}"#,
            Some(rev_b),
        )
        .await
        .expect_err("window B stale revision must conflict");
    assert!(matches!(conflict, DomainError::Conflict(_)));
    assert!(matches!(
        CommandError::from(conflict),
        CommandError::Conflict(_)
    ));

    // Cached settings aggregate invalidates immediately and exposes revision 2 with Window A intact.
    let refreshed: Value = serde_json::from_slice(
        &settings_service
            .get_sillytavern_settings()
            .await
            .unwrap()
            .bytes,
    )
    .unwrap();
    assert_eq!(
        refreshed["preset_revisions"]["openai"]["Shared"].as_i64(),
        Some(2)
    );
    let (stored_doc, stored_rev) = preset_service
        .get_preset_with_revision("Shared", &PresetType::OpenAI)
        .await
        .unwrap()
        .expect("preset preserved");
    assert_eq!(stored_rev, 2);
    assert_eq!(
        stored_doc.get::<String>(&["marker"]).unwrap().as_deref(),
        Some("window-a")
    );
}

#[tokio::test]
async fn settings_get_preset_body_and_revision_stay_snapshot_consistent_under_concurrent_writes() {
    use tt_adapter_storage_core::repositories::SqlitePresetRepository;
    use tt_application::services::preset_service::PresetService;
    use tt_domain::models::preset::PresetType;

    let temp = tempfile::tempdir().expect("create temp dir");
    let (library, settings_service) = settings_service(temp.path());
    let settings_service = Arc::new(settings_service);
    let preset_service = Arc::new(PresetService::new(Arc::new(SqlitePresetRepository::new(
        Arc::clone(&library),
    ))));

    let shared_rev0 = preset_service
        .save_preset_with_revision(
            "Shared",
            &PresetType::OpenAI,
            r#"{"temperature":0.7,"version":1}"#,
            Some(0),
        )
        .await
        .expect("seed OpenAI Shared");
    let reasoning_rev0 = preset_service
        .save_preset_with_revision(
            "DeepSeek",
            &PresetType::Reasoning,
            r#"{"prefix":"<think>","version":2}"#,
            Some(0),
        )
        .await
        .expect("seed Reasoning DeepSeek");
    assert_eq!(shared_rev0, 1);
    assert_eq!(reasoning_rev0, 2);

    let writer_service = Arc::clone(&preset_service);
    let writer = tokio::spawn(async move {
        let mut shared_rev = shared_rev0;
        let mut reasoning_rev = reasoning_rev0;
        for (step, next_rev) in (0..30).zip(3_i64..) {
            if step % 2 == 0 {
                let payload =
                    format!(r#"{{"temperature":0.8,"version":{next_rev},"step":{step}}}"#);
                let saved = writer_service
                    .save_preset_with_revision(
                        "Shared",
                        &PresetType::OpenAI,
                        &payload,
                        Some(shared_rev),
                    )
                    .await
                    .expect("concurrent Shared write");
                assert_eq!(saved, next_rev);
                shared_rev = saved;
            } else {
                let payload = format!(r#"{{"prefix":"<think-{next_rev}>","version":{next_rev}}}"#);
                let saved = writer_service
                    .save_preset_with_revision(
                        "DeepSeek",
                        &PresetType::Reasoning,
                        &payload,
                        Some(reasoning_rev),
                    )
                    .await
                    .expect("concurrent DeepSeek write");
                assert_eq!(saved, next_rev);
                reasoning_rev = saved;
            }
        }
    });

    let reader_service = Arc::clone(&settings_service);
    let reader = tokio::spawn(async move {
        for _ in 0..50 {
            let bytes = reader_service
                .get_sillytavern_settings()
                .await
                .unwrap()
                .bytes;
            let payload: Value = serde_json::from_slice(&bytes).unwrap();

            let names = payload["openai_setting_names"].as_array().unwrap();
            let values = payload["openai_settings"].as_array().unwrap();
            let shared_idx = names
                .iter()
                .position(|n| n.as_str() == Some("Shared"))
                .expect("Shared present in openai_setting_names");
            let shared_body: Value =
                serde_json::from_str(values[shared_idx].as_str().unwrap()).unwrap();
            let shared_rev = payload["preset_revisions"]["openai"]["Shared"]
                .as_i64()
                .expect("Shared revision present");
            assert_eq!(
                shared_body["version"].as_i64(),
                Some(shared_rev),
                "settings_get must never pair stale OpenAI preset body with newer revision"
            );

            let reasoning_list = payload["reasoning"].as_array().unwrap();
            let reasoning_body = reasoning_list
                .iter()
                .find(|item| item["name"].as_str() == Some("DeepSeek"))
                .expect("DeepSeek present in reasoning");
            let reasoning_rev = payload["preset_revisions"]["reasoning"]["DeepSeek"]
                .as_i64()
                .expect("DeepSeek revision present");
            assert_eq!(
                reasoning_body["version"].as_i64(),
                Some(reasoning_rev),
                "settings_get must never pair stale Reasoning preset body with newer revision"
            );
        }
    });

    writer.await.unwrap();
    reader.await.unwrap();
}

#[tokio::test]
async fn commit_settings_sections_allows_disjoint_concurrent_writes_and_rejects_stale_section() {
    use std::collections::BTreeMap;
    use tt_application::dto::settings_dto::{
        CommitSettingsSectionsRequestDto, UserSettingsRevisionDto,
    };
    use tt_application::errors::ApplicationError;

    let temp = tempfile::tempdir().expect("create temp dir");
    let (_library, service) = settings_service(temp.path());

    commit(
        &service,
        r#"{"power_user":{"theme":"Default","movingUI":false},"firstRun":false,"extension_settings":{"foo":"bar"}}"#,
    )
    .await;

    let initial_resp: Value =
        serde_json::from_slice(&service.get_sillytavern_settings().await.unwrap().bytes).unwrap();
    let initial_rev: UserSettingsRevisionDto =
        serde_json::from_value(initial_resp["tauritavern_settings_revision"].clone())
            .expect("parse initial revision");
    assert_eq!(initial_rev.section_hashes.len(), 5);
    for key in ["appearance", "presets", "layout", "persona_state", "core"] {
        assert!(
            initial_rev.section_hashes.contains_key(key),
            "missing section hash for {key}"
        );
    }

    // Window A updates ONLY `appearance` using initial section hashes.
    let appearance_result = service
        .commit_sections(CommitSettingsSectionsRequestDto {
            sections: BTreeMap::from([(
                "appearance".to_string(),
                json!({ "power_user": { "theme": "Midnight" } }),
            )]),
            expected_section_hashes: BTreeMap::from([(
                "appearance".to_string(),
                initial_rev.section_hashes["appearance"].clone(),
            )]),
            persona_updates: None,
        })
        .await
        .expect("appearance section commit succeeds");
    assert_eq!(appearance_result.result, "ok");
    assert_ne!(
        appearance_result
            .tauritavern_settings_revision
            .section_hashes["appearance"],
        initial_rev.section_hashes["appearance"]
    );
    assert_eq!(
        appearance_result
            .tauritavern_settings_revision
            .section_hashes["layout"],
        initial_rev.section_hashes["layout"],
        "unrelated layout section hash must remain untouched"
    );

    // Window B concurrently updates ONLY `layout` using the STILL-initial `layout` hash -> NO 409!
    let layout_result = service
        .commit_sections(CommitSettingsSectionsRequestDto {
            sections: BTreeMap::from([(
                "layout".to_string(),
                json!({ "firstRun": false, "power_user": { "movingUI": true } }),
            )]),
            expected_section_hashes: BTreeMap::from([(
                "layout".to_string(),
                initial_rev.section_hashes["layout"].clone(),
            )]),
            persona_updates: None,
        })
        .await
        .expect("concurrent disjoint layout section commit must not conflict");
    assert_ne!(
        layout_result.tauritavern_settings_revision.section_hashes["layout"],
        initial_rev.section_hashes["layout"]
    );
    assert_eq!(
        layout_result.tauritavern_settings_revision.section_hashes["appearance"],
        appearance_result
            .tauritavern_settings_revision
            .section_hashes["appearance"],
        "layout commit must preserve appearance section"
    );

    // Stale `appearance` hash returns Conflict with 0 mutation!
    let stale_err = service
        .commit_sections(CommitSettingsSectionsRequestDto {
            sections: BTreeMap::from([(
                "appearance".to_string(),
                json!({ "power_user": { "theme": "Clobbered" } }),
            )]),
            expected_section_hashes: BTreeMap::from([(
                "appearance".to_string(),
                initial_rev.section_hashes["appearance"].clone(),
            )]),
            persona_updates: None,
        })
        .await
        .expect_err("stale appearance hash must conflict");
    assert!(matches!(stale_err, ApplicationError::Conflict(_)));

    // Unknown section name returns ValidationError.
    let invalid_err = service
        .commit_sections(CommitSettingsSectionsRequestDto {
            sections: BTreeMap::from([("bogus".to_string(), json!({}))]),
            expected_section_hashes: BTreeMap::new(),
            persona_updates: None,
        })
        .await
        .expect_err("unknown section name must fail validation");
    assert!(matches!(invalid_err, ApplicationError::ValidationError(_)));

    // Final merged settings contain BOTH Midnight (appearance) and movingUI:true (layout), not Clobbered.
    let merged: Value = serde_json::from_str(&read_settings(&service).await).unwrap();
    assert_eq!(merged["power_user"]["theme"], "Midnight");
    assert_eq!(merged["power_user"]["movingUI"], true);
    assert_eq!(merged["extension_settings"]["foo"], "bar");
}

#[tokio::test]
async fn decoupled_global_variables_do_not_change_core_hash_and_project_into_settings_and_sync() {
    use std::collections::BTreeMap;
    use tt_adapter_storage_userdata::{SqliteAgentRepository, SqliteSyncProjection};
    use tt_application::dto::settings_dto::{
        CommitSettingsSectionsRequestDto, UserSettingsRevisionDto,
    };
    use tt_application::services::chat_state_service::ChatStateService;
    use tt_ports::sync::SyncPrimaryStorageProjection;

    let temp = tempfile::tempdir().expect("create temp dir");
    let library = SqliteLibrary::open(temp.path()).expect("open sqlite library");
    let settings_repo = Arc::new(SqliteSettingsRepository::new(
        Arc::clone(&library),
        temp.path().join("default-user"),
        JsonDocument::parse(
            br#"{"power_user":{"theme":"Default"},"extension_settings":{"variables":{"global":{"seeded":1}},"other":"keep"}}"#,
        )
        .unwrap(),
        Default::default(),
        Arc::default(),
        4 * 1024 * 1024,
    ));
    let service = SettingsService::new(
        Arc::new(FileAvatarRepository::new(
            temp.path().join("default-user/User Avatars"),
        )),
        settings_repo.clone(),
        Arc::new(HttpClientPool::new("TauriTavern contract tests")),
        Arc::new(SqliteChatRepository::new(
            Arc::clone(&library),
            Default::default(),
            Arc::default(),
            4 * 1024 * 1024,
        )),
        Arc::new(GenerationRuntime::new(None, true)),
    );
    let agent_repo = Arc::new(SqliteAgentRepository::new(
        Arc::clone(&library),
        temp.path().join("_tauritavern/agent-workspaces"),
    ));
    let chat_state_service = ChatStateService::new(agent_repo, settings_repo.clone());

    // Initial load transparently migrates legacy default `variables.global` into `native_settings['global_variables_v1']`.
    let resp0: Value =
        serde_json::from_slice(&service.get_sillytavern_settings().await.unwrap().bytes).unwrap();
    let rev0: UserSettingsRevisionDto =
        serde_json::from_value(resp0["tauritavern_settings_revision"].clone()).unwrap();
    let settings0: Value = serde_json::from_str(resp0["settings"].as_str().unwrap()).unwrap();
    assert_eq!(
        settings0["extension_settings"]["variables"]["global"]["seeded"],
        1
    );

    // Raw `settings_sections.core` has stripped `variables.global`.
    let raw_core: String = library
        .with_read(|conn| {
            conn.query_row(
                "SELECT raw_json FROM settings_sections WHERE section = 'core'",
                [],
                |row| row.get(0),
            )
            .map_err(|e| tt_domain::errors::DomainError::InternalError(e.to_string()))
        })
        .unwrap();
    let parsed_raw_core: Value = serde_json::from_str(&raw_core).unwrap();
    assert!(
        parsed_raw_core
            .pointer("/extension_settings/variables/global")
            .is_none(),
        "settings_sections.core must not store variables.global: {raw_core}"
    );

    // Native `set_global_variables` writes to `global_variables_v1` WITHOUT changing `core` SHA-256 or composite `settings_hash`!
    let mut next_globals = serde_json::Map::new();
    next_globals.insert("seeded".to_string(), json!(1));
    next_globals.insert("gold".to_string(), json!(999));
    let transition = chat_state_service
        .set_global_variables(next_globals)
        .await
        .expect("set_global_variables succeeds")
        .expect("transition returned");
    assert_eq!(transition.previous, transition.current);
    assert_eq!(transition.current.settings_hash, rev0.settings_hash);

    // Settings response cache invalidates immediately and returns updated `variables.global` with UNCHANGED hashes!
    let resp1: Value =
        serde_json::from_slice(&service.get_sillytavern_settings().await.unwrap().bytes).unwrap();
    let rev1: UserSettingsRevisionDto =
        serde_json::from_value(resp1["tauritavern_settings_revision"].clone()).unwrap();
    assert_eq!(rev1.settings_hash, rev0.settings_hash);
    assert_eq!(rev1.section_hashes["core"], rev0.section_hashes["core"]);
    let settings1: Value = serde_json::from_str(resp1["settings"].as_str().unwrap()).unwrap();
    assert_eq!(
        settings1["extension_settings"]["variables"]["global"]["gold"],
        999
    );

    // Sync projection for `_lumen/records/settings/core.lrec.zst` ALSO carries updated
    // `variables.global` (while legacy `default-user/settings.json` is no longer projected).
    let projection = SqliteSyncProjection::new(Arc::clone(&library));
    assert!(
        projection
            .read_projected_file("default-user/settings.json", true)
            .unwrap()
            .is_none(),
        "legacy default-user/settings.json must not be projected under Policy v2"
    );
    let synced_core = projection
        .read_projected_file("_lumen/records/settings/core.lrec.zst", true)
        .unwrap()
        .expect("_lumen/records/settings/core.lrec.zst projected");
    let dst_temp = tempfile::tempdir().expect("create sync dst temp dir");
    let dst_library = SqliteLibrary::open(dst_temp.path()).expect("open dst sqlite library");
    SqliteSyncProjection::new(Arc::clone(&dst_library))
        .apply_mutations(
            &[tt_ports::sync::SyncProjectedMutation::Upsert {
                relative_path: synced_core.relative_path,
                bytes: synced_core.bytes,
                modified_ms: synced_core.modified_ms,
            }],
            true,
        )
        .expect("apply projected settings core LREC to destination library");
    let synced_globals_raw: String = dst_library
        .with_read(|conn| {
            conn.query_row(
                "SELECT raw_json FROM native_settings WHERE key = ?1",
                [SqliteSettingsRepository::GLOBAL_VARIABLES_NATIVE_KEY],
                |row| row.get(0),
            )
            .map_err(|e| tt_domain::errors::DomainError::InternalError(e.to_string()))
        })
        .unwrap();
    let synced_globals: Value = serde_json::from_str(&synced_globals_raw).unwrap();
    assert_eq!(synced_globals["gold"], 999);

    // Concurrent frontend `core` section commit using pre-write `rev0` succeeds with ZERO 409
    // AND strips any stale `variables.global` without clobbering `gold = 999`!
    let core_commit = service
        .commit_sections(CommitSettingsSectionsRequestDto {
            sections: BTreeMap::from([(
                "core".to_string(),
                json!({
                    "extension_settings": {
                        "other": "updated",
                        "variables": { "global": { "stale": true } }
                    }
                }),
            )]),
            expected_section_hashes: BTreeMap::from([(
                "core".to_string(),
                rev0.section_hashes["core"].clone(),
            )]),
            persona_updates: None,
        })
        .await
        .expect("concurrent core save after native global var write must NOT 409");
    assert_ne!(
        core_commit.tauritavern_settings_revision.section_hashes["core"],
        rev0.section_hashes["core"]
    );

    let after_core_save: Value = serde_json::from_str(&read_settings(&service).await).unwrap();
    assert_eq!(after_core_save["extension_settings"]["other"], "updated");
    assert_eq!(
        after_core_save["extension_settings"]["variables"]["global"]["gold"], 999,
        "settings save must never clobber decoupled global variables"
    );
    assert!(
        after_core_save["extension_settings"]["variables"]["global"]
            .get("stale")
            .is_none()
    );
}

#[tokio::test]
async fn c2_r1_02_commit_settings_sections_requires_expected_hash_for_every_submitted_section() {
    use std::collections::BTreeMap;
    use tt_application::dto::settings_dto::{
        CommitSettingsSectionsRequestDto, UserSettingsRevisionDto,
    };
    use tt_application::errors::ApplicationError;
    use tt_domain::errors::DomainError;
    use tt_ports::repositories::settings_repository::SettingsRepository;

    let temp = tempfile::tempdir().expect("create temp dir");
    let (library, service) = settings_service(temp.path());
    let repo = SqliteSettingsRepository::new(
        Arc::clone(&library),
        temp.path().join("default-user"),
        JsonDocument::default(),
        Default::default(),
        Arc::default(),
        4 * 1024 * 1024,
    );

    commit(
        &service,
        r#"{"power_user":{"theme":"Default","movingUI":false},"firstRun":false}"#,
    )
    .await;

    let initial_resp: Value =
        serde_json::from_slice(&service.get_sillytavern_settings().await.unwrap().bytes).unwrap();
    let initial_rev: UserSettingsRevisionDto =
        serde_json::from_value(initial_resp["tauritavern_settings_revision"].clone()).unwrap();

    // 1. JSON missing `expectedSectionHashes` completely fails DTO deserialization!
    let missing_field = serde_json::from_value::<CommitSettingsSectionsRequestDto>(json!({
        "sections": { "appearance": { "power_user": { "theme": "Clobber" } } }
    }));
    assert!(
        missing_field.is_err(),
        "CommitSettingsSectionsRequestDto must reject omitted expectedSectionHashes"
    );

    // 2. Empty `expected_section_hashes` while submitting a section fails with ValidationError.
    let err_empty = service
        .commit_sections(CommitSettingsSectionsRequestDto {
            sections: BTreeMap::from([(
                "appearance".to_string(),
                json!({ "power_user": { "theme": "ClobberEmpty" } }),
            )]),
            expected_section_hashes: BTreeMap::new(),
            persona_updates: None,
        })
        .await
        .expect_err("empty expected_section_hashes must be rejected");
    assert!(matches!(err_empty, ApplicationError::ValidationError(_)));

    // 3. Submitting two sections (`appearance` + `layout`) while providing expected hash for only
    // `appearance` fails with ValidationError and modifies NEITHER section in DB!
    let err_partial = service
        .commit_sections(CommitSettingsSectionsRequestDto {
            sections: BTreeMap::from([
                (
                    "appearance".to_string(),
                    json!({ "power_user": { "theme": "PartialClobber" } }),
                ),
                (
                    "layout".to_string(),
                    json!({ "firstRun": false, "power_user": { "movingUI": true } }),
                ),
            ]),
            expected_section_hashes: BTreeMap::from([(
                "appearance".to_string(),
                initial_rev.section_hashes["appearance"].clone(),
            )]),
            persona_updates: None,
        })
        .await
        .expect_err("partial expected_section_hashes must be rejected");
    assert!(matches!(err_partial, ApplicationError::ValidationError(_)));

    // 4. Whitespace-only expected hash fails with ValidationError.
    let err_blank = service
        .commit_sections(CommitSettingsSectionsRequestDto {
            sections: BTreeMap::from([(
                "appearance".to_string(),
                json!({ "power_user": { "theme": "BlankHash" } }),
            )]),
            expected_section_hashes: BTreeMap::from([(
                "appearance".to_string(),
                "   ".to_string(),
            )]),
            persona_updates: None,
        })
        .await
        .expect_err("blank expected hash must be rejected");
    assert!(matches!(err_blank, ApplicationError::ValidationError(_)));

    // 5. Direct repository call also enforces non-empty expected hash for every section.
    let repo_err = repo
        .commit_sections(
            BTreeMap::from([(
                "appearance".to_string(),
                JsonDocument::parse(br#"{"power_user":{"theme":"DirectRepoBypass"}}"#).unwrap(),
            )]),
            BTreeMap::new(),
        )
        .await
        .err()
        .expect("repository commit_sections must also reject missing expected hash");
    assert!(matches!(repo_err, DomainError::InvalidData(_)));

    // Verify DB had ZERO mutations across all rejected attempts!
    let after: Value = serde_json::from_str(&read_settings(&service).await).unwrap();
    assert_eq!(after["power_user"]["theme"], "Default");
    assert_eq!(after["power_user"]["movingUI"], false);
}

#[tokio::test]
async fn c2_r1_08_patch_global_variables_preserves_disjoint_keys_and_literal_dotted_names() {
    use tt_adapter_storage_userdata::SqliteAgentRepository;
    use tt_application::dto::settings_dto::UserSettingsRevisionDto;
    use tt_application::services::chat_state_service::ChatStateService;
    use tt_domain::models::settings::revision::{GlobalVariableOp, GlobalVariablesUpdate};
    use tt_ports::repositories::chat_state_repository::ChatStateRepository;

    let temp = tempfile::tempdir().expect("create temp dir");
    let library = SqliteLibrary::open(temp.path()).expect("open sqlite library");
    let settings_repo = Arc::new(SqliteSettingsRepository::new(
        Arc::clone(&library),
        temp.path().join("default-user"),
        JsonDocument::parse(br#"{"extension_settings":{"other":"keep"}}"#).unwrap(),
        Default::default(),
        Arc::default(),
        4 * 1024 * 1024,
    ));
    let service = SettingsService::new(
        Arc::new(FileAvatarRepository::new(
            temp.path().join("default-user/User Avatars"),
        )),
        settings_repo.clone(),
        Arc::new(HttpClientPool::new("TauriTavern contract tests")),
        Arc::new(SqliteChatRepository::new(
            Arc::clone(&library),
            Default::default(),
            Arc::default(),
            4 * 1024 * 1024,
        )),
        Arc::new(GenerationRuntime::new(None, true)),
    );
    let agent_repo = Arc::new(SqliteAgentRepository::new(
        Arc::clone(&library),
        temp.path().join("_tauritavern/agent-workspaces"),
    ));
    let chat_state_service = ChatStateService::new(agent_repo.clone(), settings_repo.clone());

    let resp0: Value =
        serde_json::from_slice(&service.get_sillytavern_settings().await.unwrap().bytes).unwrap();
    let rev0: UserSettingsRevisionDto =
        serde_json::from_value(resp0["tauritavern_settings_revision"].clone()).unwrap();

    // Order 1: Native dot-path write sets `b = 2`, then frontend `patch_global_variables` sets `a = 1`
    // and literal dotted/bracketed keys `"foo.bar"` & `"arr[0].hp"` without splitting them!
    agent_repo
        .commit_state_and_globals(
            None,
            None,
            Some(GlobalVariablesUpdate::Patch(vec![GlobalVariableOp::Set {
                key: "b".to_string(),
                value: json!(2),
            }])),
        )
        .await
        .expect("native write b=2");

    let mut set_map = serde_json::Map::new();
    set_map.insert("a".to_string(), json!(1));
    set_map.insert("foo.bar".to_string(), json!("literal-dot"));
    set_map.insert("arr[0].hp".to_string(), json!(77));
    let patch_res = chat_state_service
        .patch_global_variables(set_map, Vec::new())
        .await
        .expect("patch_global_variables succeeds");
    assert_eq!(patch_res.variables.get("a"), Some(&json!(1)));
    assert_eq!(patch_res.variables.get("b"), Some(&json!(2)));
    assert_eq!(
        patch_res.variables.get("foo.bar"),
        Some(&json!("literal-dot"))
    );
    assert_eq!(patch_res.variables.get("arr[0].hp"), Some(&json!(77)));
    assert!(
        patch_res.variables.get("foo").is_none(),
        "PatchTopLevel must NOT split dotted keys into nested objects"
    );
    assert!(
        patch_res.variables.get("arr").is_none(),
        "PatchTopLevel must NOT split bracketed keys into nested objects"
    );

    // Order 2: Frontend `patch_global_variables` deletes `"foo.bar"` and sets `"c": 3`,
    // then native write sets `"d": 4` -> all disjoint keys survive!
    let mut set_map2 = serde_json::Map::new();
    set_map2.insert("c".to_string(), json!(3));
    let patch_res2 = chat_state_service
        .patch_global_variables(set_map2, vec!["foo.bar".to_string()])
        .await
        .expect("second patch succeeds");
    assert!(patch_res2.variables.get("foo.bar").is_none());
    assert_eq!(patch_res2.variables.get("arr[0].hp"), Some(&json!(77)));
    assert_eq!(patch_res2.variables.get("c"), Some(&json!(3)));

    agent_repo
        .commit_state_and_globals(
            None,
            None,
            Some(GlobalVariablesUpdate::Patch(vec![GlobalVariableOp::Set {
                key: "d".to_string(),
                value: json!(4),
            }])),
        )
        .await
        .expect("native write d=4");

    let final_globals = chat_state_service
        .get_global_variables()
        .await
        .expect("read final globals");
    assert_eq!(final_globals.get("a"), Some(&json!(1)));
    assert_eq!(final_globals.get("b"), Some(&json!(2)));
    assert_eq!(final_globals.get("c"), Some(&json!(3)));
    assert_eq!(final_globals.get("d"), Some(&json!(4)));
    assert_eq!(final_globals.get("arr[0].hp"), Some(&json!(77)));
    assert!(final_globals.get("foo.bar").is_none());

    // `patch_global_variables` must NOT modify `settings_sections.core` SHA-256 or composite `settings_hash`!
    let resp1: Value =
        serde_json::from_slice(&service.get_sillytavern_settings().await.unwrap().bytes).unwrap();
    let rev1: UserSettingsRevisionDto =
        serde_json::from_value(resp1["tauritavern_settings_revision"].clone()).unwrap();
    assert_eq!(rev1.settings_hash, rev0.settings_hash);
    assert_eq!(rev1.section_hashes["core"], rev0.section_hashes["core"]);
}
