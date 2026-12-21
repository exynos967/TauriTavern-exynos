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
    let alpaca_rev0 = preset_service
        .save_preset_with_revision(
            "Alpaca",
            &PresetType::Instruct,
            r#"{"input_sequence":"v2","version":2}"#,
            Some(0),
        )
        .await
        .expect("seed Instruct Alpaca");
    assert_eq!(shared_rev0, 1);
    assert_eq!(alpaca_rev0, 2);

    let writer_service = Arc::clone(&preset_service);
    let writer = tokio::spawn(async move {
        let mut shared_rev = shared_rev0;
        let mut alpaca_rev = alpaca_rev0;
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
                let payload =
                    format!(r#"{{"input_sequence":"seq-{next_rev}","version":{next_rev}}}"#);
                let saved = writer_service
                    .save_preset_with_revision(
                        "Alpaca",
                        &PresetType::Instruct,
                        &payload,
                        Some(alpaca_rev),
                    )
                    .await
                    .expect("concurrent Alpaca write");
                assert_eq!(saved, next_rev);
                alpaca_rev = saved;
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

            let instruct_list = payload["instruct"].as_array().unwrap();
            let alpaca_body = instruct_list
                .iter()
                .find(|item| item["name"].as_str() == Some("Alpaca"))
                .expect("Alpaca present in instruct");
            let alpaca_rev = payload["preset_revisions"]["instruct"]["Alpaca"]
                .as_i64()
                .expect("Alpaca revision present");
            assert_eq!(
                alpaca_body["version"].as_i64(),
                Some(alpaca_rev),
                "settings_get must never pair stale Instruct preset body with newer revision"
            );
        }
    });

    writer.await.unwrap();
    reader.await.unwrap();
}
