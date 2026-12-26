use std::io::Write;

use crate::app::composition::services::archive::build_file_archive_executor;
use crate::infrastructure::persistence::data_archive_adapters::prepare_imported_user_data;
use tt_adapter_archive::{FileDataArchiveExecutor, ImportedStoragePhase};
use tt_ports::data_archive::{DataArchiveExecutor, ImportArchiveExecutionRequest};

#[test]
fn an_archive_whose_settings_cannot_be_split_leaves_the_target_as_it_was() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let data_root = temp.path().join("data");
    let settings_path = data_root.join("default-user/settings.json");
    std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
    std::fs::write(&settings_path, br#"{"marker":"old"}"#).unwrap();
    let workspace_root = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace_root).unwrap();
    let archive_path = temp.path().join("import.zip");
    let mut archive = zip::ZipWriter::new(std::fs::File::create(&archive_path).unwrap());
    archive
        .start_file("settings.json", zip::write::SimpleFileOptions::default())
        .unwrap();
    // Splitting opens accountStorage, whose key Rust cannot decode.
    archive
        .write_all(br#"{"accountStorage":{"\ud800":1}}"#)
        .unwrap();
    archive.finish().unwrap();
    let executor = FileDataArchiveExecutor {
        prepare_user_data: prepare_imported_user_data,
        read_personas: tt_adapter_media::persona_cards::read_personas,
        export_user_structured_files: None,
        validate_staged_sqlite: None,
        finalize_imported_storage: None,
    };

    let imported = executor.import_full_data(
        ImportArchiveExecutionRequest {
            data_root,
            archive_path,
            workspace_root,
        },
        &mut |_, _, _| {},
        &|| false,
    );

    assert!(imported.is_err());
    assert_eq!(
        std::fs::read(settings_path).unwrap(),
        br#"{"marker":"old"}"#
    );
}

#[test]
fn sqlite_user_backup_export_materializes_sillytavern_files_and_legacy_import_overlays_into_sqlite()
{
    use tt_adapter_storage_core::sqlite::SqliteLibrary;
    use tt_ports::data_archive::UserBackupArchiveExecutionRequest;

    let temp = tempfile::tempdir().expect("create temp dir");
    let data_root = temp.path().join("data");
    let user_root = data_root.join("default-user");
    std::fs::create_dir_all(&user_root).unwrap();

    // 1. Import a legacy SillyTavern flat ZIP into a fresh SQLite data_root.
    let import_zip = temp.path().join("legacy-st.zip");
    {
        let mut archive = zip::ZipWriter::new(std::fs::File::create(&import_zip).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        archive.start_file("settings.json", opts).unwrap();
        archive
            .write_all(br#"{"username":"Alice","power_user":{"theme":"Default"}}"#)
            .unwrap();
        archive.start_file("chats/Alice/chat1.jsonl", opts).unwrap();
        archive
            .write_all(b"{\"chat_metadata\":{\"integrity\":\"integ-alice\"}}\n{\"name\":\"Alice\",\"is_user\":false,\"mes\":\"Hello from flat backup\"}\n")
            .unwrap();
        archive
            .start_file("chats/Alice/.tauritavern/integ-alice/ext1/state.json", opts)
            .unwrap();
        archive.write_all(br#"{"progress":42}"#).unwrap();
        archive.start_file("group chats/grp1.jsonl", opts).unwrap();
        archive
            .write_all(b"{\"chat_metadata\":{}}\n{\"name\":\"Bob\",\"mes\":\"Group msg\"}\n")
            .unwrap();
        archive
            .start_file("group chats/.tauritavern/grp1/ext1/flag.json", opts)
            .unwrap();
        archive.write_all(br#"{"group_flag":true}"#).unwrap();
        archive
            .start_file("backups/chat_Alice_20260101.jsonl", opts)
            .unwrap();
        archive
            .write_all(b"{\"chat_metadata\":{}}\n{\"name\":\"Alice\",\"mes\":\"Backup line\"}\n")
            .unwrap();
        archive
            .start_file("backups/settings_default-user_20260101.json", opts)
            .unwrap();
        archive.write_all(br#"{"snapshot_marker":1}"#).unwrap();
        archive
            .start_file("tauritavern-settings.json", opts)
            .unwrap();
        archive.write_all(br#"{"safe_mode":false}"#).unwrap();
        archive.start_file("worlds/Lore.json", opts).unwrap();
        archive
            .write_all(br#"{"entries":{"0":{"uid":0,"comment":"Citadel","key":["citadel"],"content":"Ancient walls"}}}"#)
            .unwrap();
        archive.start_file("secrets.json", opts).unwrap();
        archive
            .write_all(br#"{"api_key_openai":[{"id":"s1","value":"sk-secret"}]}"#)
            .unwrap();
        archive.finish().unwrap();
    }

    let library = SqliteLibrary::open(&data_root).expect("open sqlite library");
    let executor = build_file_archive_executor(library);

    let workspace_root = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace_root).unwrap();
    executor
        .import_full_data(
            ImportArchiveExecutionRequest {
                data_root: data_root.clone(),
                archive_path: import_zip,
                workspace_root,
            },
            &mut |_, _, _| {},
            &|| false,
        )
        .expect("import legacy archive into SQLite");

    // Shadow flat files must have been cleaned up while data lives in SQLite.
    assert!(!user_root.join("settings.json").exists());
    assert!(!user_root.join("worlds/Lore.json").exists());
    assert!(!user_root.join("chats/Alice/chat1.jsonl").exists());

    // 2. Export SillyTavern user backup (without secrets) from SQLite and verify contents.
    let backup_zip = temp.path().join("user-backup.zip");
    executor
        .export_user_backup(
            UserBackupArchiveExecutionRequest {
                user_root,
                output_path: backup_zip.clone(),
                include_secrets: false,
            },
            &mut |_, _, _| {},
            &|| false,
        )
        .expect("export user backup from SQLite");

    let mut reader = zip::ZipArchive::new(std::fs::File::open(&backup_zip).unwrap()).unwrap();
    let names: Vec<String> = reader
        .file_names()
        .map(|n| n.unwrap().into_owned())
        .collect();
    assert!(names.contains(&"settings.json".to_string()), "{names:?}");
    assert!(
        names.contains(&"tauritavern-settings.json".to_string()),
        "{names:?}"
    );
    assert!(
        names.contains(&"chats/Alice/chat1.jsonl".to_string()),
        "{names:?}"
    );
    assert!(
        names.contains(&"chats/Alice/.tauritavern/integ-alice/ext1/state.json".to_string()),
        "{names:?}"
    );
    assert!(
        names.contains(&"group chats/.tauritavern/grp1/ext1/flag.json".to_string()),
        "{names:?}"
    );
    assert!(
        names.contains(&"backups/chat_Alice_20260101.jsonl.zst".to_string()),
        "{names:?}"
    );
    assert!(
        names.contains(&"backups/settings_default-user_20260101.json".to_string()),
        "{names:?}"
    );
    assert!(names.contains(&"worlds/Lore.json".to_string()), "{names:?}");
    assert!(
        !names.contains(&"secrets.json".to_string()),
        "secrets must be excluded when include_secrets=false"
    );
    let exported_chat =
        std::io::read_to_string(reader.by_name("chats/Alice/chat1.jsonl").unwrap()).unwrap();
    assert!(exported_chat.contains("Hello from flat backup"));
    drop(reader);

    // 3. Round-trip re-import of the materialized user backup into a clean SQLite data_root
    //    must restore chats, .tauritavern KV, chat backups, settings snapshots, and worlds.
    let restored_root = temp.path().join("restored-data");
    std::fs::create_dir_all(restored_root.join("default-user")).unwrap();
    let restored_lib = SqliteLibrary::open(&restored_root).expect("open restored sqlite");
    let restore_executor = build_file_archive_executor(std::sync::Arc::clone(&restored_lib));
    restore_executor
        .import_full_data(
            ImportArchiveExecutionRequest {
                data_root: restored_root.clone(),
                archive_path: backup_zip,
                workspace_root: temp.path().join("workspace-restore"),
            },
            &mut |_, _, _| {},
            &|| false,
        )
        .expect("round-trip restore user backup into clean SQLite");

    let (kv_count, backup_count, snap_count, secret_count): (i64, i64, i64, i64) = restored_lib
        .with_read(|conn| {
            let kv = conn
                .query_row("SELECT COUNT(*) FROM chat_store_kv", [], |r| r.get(0))
                .unwrap();
            let b = conn
                .query_row("SELECT COUNT(*) FROM chat_backups", [], |r| r.get(0))
                .unwrap();
            let s = conn
                .query_row("SELECT COUNT(*) FROM settings_snapshots", [], |r| r.get(0))
                .unwrap();
            let sec = conn
                .query_row("SELECT COUNT(*) FROM secrets", [], |r| r.get(0))
                .unwrap();
            Ok((kv, b, s, sec))
        })
        .unwrap();
    assert_eq!(
        (kv_count, backup_count, snap_count, secret_count),
        (2, 1, 1, 0)
    );
}

#[test]
fn sqlite_archive_import_validates_in_staging_and_rolls_back_on_corrupt_future_or_publish_failure()
{
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tt_adapter_storage_core::sqlite::schema::SCHEMA_VERSION;
    use tt_adapter_storage_core::sqlite::{
        SqliteLibrary, map_sqlite_error, verify_sqlite_file_integrity,
    };
    use tt_domain::errors::DomainError;

    let temp = tempfile::tempdir().expect("tempdir");
    let data_root = temp.path().join("data");
    std::fs::create_dir_all(data_root.join("default-user")).unwrap();

    // Seed an existing live SQLite library with a sentinel theme row.
    let library = SqliteLibrary::open(&data_root).expect("open live sqlite");
    library
        .with_write(|conn| {
            conn.execute(
                "INSERT INTO themes (name, raw_json, updated_at_ms) VALUES ('LiveSentinel', '{\"live\":true}', 1)",
                [],
            )
            .map_err(|e| map_sqlite_error("seed sentinel theme", e))?;
            Ok(())
        })
        .expect("seed sentinel");

    let assert_sentinel_intact = |lib: &SqliteLibrary| {
        let raw: String = lib
            .with_read(|conn| {
                conn.query_row(
                    "SELECT raw_json FROM themes WHERE name = 'LiveSentinel'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read sentinel", e))
            })
            .expect("live sentinel must remain intact and queryable");
        assert_eq!(raw, r#"{"live":true}"#);
    };

    let build_archive_with_db = |zip_path: &std::path::Path, db_bytes: &[u8]| {
        let mut archive = zip::ZipWriter::new(std::fs::File::create(zip_path).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        archive.start_file("_tauritavern/library.db", opts).unwrap();
        archive.write_all(db_bytes).unwrap();
        archive.start_file("default-user/note.txt", opts).unwrap();
        archive.write_all(b"archive-note").unwrap();
        archive.finish().unwrap();
    };

    let make_executor = build_file_archive_executor;

    // 1. Corrupt `library.db` inside archive must fail in staging before touching live data.
    let corrupt_zip = temp.path().join("corrupt-db.zip");
    build_archive_with_db(&corrupt_zip, b"not-a-valid-sqlite-database-at-all");
    library
        .close_all_connections()
        .expect("close before import");
    let failure = make_executor(Arc::clone(&library))
        .import_full_data(
            ImportArchiveExecutionRequest {
                data_root: data_root.clone(),
                archive_path: corrupt_zip,
                workspace_root: temp.path().join("ws-corrupt"),
            },
            &mut |_, _, _| {},
            &|| false,
        )
        .err()
        .expect("corrupt library.db must fail");
    assert!(matches!(failure.error, DomainError::InvalidData(_)));
    assert!(!failure.local_applied.changed());
    assert!(!data_root.join("default-user/note.txt").exists());
    assert_sentinel_intact(&library);

    // 2. Future schema version (`SCHEMA_VERSION + 1`) must fail in staging before touching live data.
    let future_src_dir = temp.path().join("future-db-src");
    let future_lib = SqliteLibrary::open(&future_src_dir).expect("open future src");
    future_lib
        .with_write(|conn| {
            conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
                .map_err(|e| map_sqlite_error("bump user_version", e))
        })
        .expect("set future version");
    future_lib
        .close_all_connections()
        .expect("close future src");
    let future_bytes = std::fs::read(future_src_dir.join("_tauritavern/library.db")).unwrap();
    let future_zip = temp.path().join("future-db.zip");
    build_archive_with_db(&future_zip, &future_bytes);

    library
        .close_all_connections()
        .expect("close before import");
    let failure = make_executor(Arc::clone(&library))
        .import_full_data(
            ImportArchiveExecutionRequest {
                data_root: data_root.clone(),
                archive_path: future_zip,
                workspace_root: temp.path().join("ws-future"),
            },
            &mut |_, _, _| {},
            &|| false,
        )
        .err()
        .expect("future schema version must fail");
    assert!(matches!(failure.error, DomainError::InvalidData(_)));
    assert!(!failure.local_applied.changed());
    assert_sentinel_intact(&library);

    // 3. Valid staged DB whose publish verification fails mid-publish must roll back live library.db
    //    byte-for-byte and reopen the original live DB cleanly.
    let valid_src_dir = temp.path().join("valid-db-src");
    let valid_lib = SqliteLibrary::open(&valid_src_dir).expect("open valid src");
    valid_lib
        .with_write(|conn| {
            conn.execute(
                "INSERT INTO themes (name, raw_json, updated_at_ms) VALUES ('ImportedOnly', '{\"imported\":true}', 2)",
                [],
            )
            .map_err(|e| map_sqlite_error("seed imported theme", e))?;
            Ok(())
        })
        .expect("seed imported theme");
    valid_lib.close_all_connections().expect("close valid src");
    let valid_bytes = std::fs::read(valid_src_dir.join("_tauritavern/library.db")).unwrap();
    let valid_zip = temp.path().join("valid-db.zip");
    build_archive_with_db(&valid_zip, &valid_bytes);

    let fail_first_finalize = Arc::new(AtomicBool::new(true));
    let finalize_calls = Arc::new(AtomicUsize::new(0));
    let fail_flag = Arc::clone(&fail_first_finalize);
    let call_counter = Arc::clone(&finalize_calls);
    let rollback_lib = Arc::clone(&library);
    let failing_publish_executor = FileDataArchiveExecutor {
        prepare_user_data: prepare_imported_user_data,
        read_personas: tt_adapter_media::persona_cards::read_personas,
        export_user_structured_files: None,
        validate_staged_sqlite: Some(Arc::new(verify_sqlite_file_integrity)),
        finalize_imported_storage: Some(Arc::new(move |_d_root, phase| match phase {
            ImportedStoragePhase::PrepareOverlay { .. } => Ok(()),
            ImportedStoragePhase::ReopenAndVerify => {
                call_counter.fetch_add(1, Ordering::SeqCst);
                if fail_flag.swap(false, Ordering::SeqCst) {
                    return Err(DomainError::InternalError(
                        "injected publish verification failure".to_string(),
                    ));
                }
                rollback_lib.reopen_and_verify()
            }
            ImportedStoragePhase::CloseForRollback => {
                rollback_lib.drop_all_connections_unverified()
            }
            ImportedStoragePhase::QuarantineWrites(reason) => {
                rollback_lib.quarantine_writes(reason);
                let _ = rollback_lib.drop_all_connections_unverified();
                Ok(())
            }
        })),
    };

    library
        .close_all_connections()
        .expect("close before publish failure test");
    let failure = failing_publish_executor
        .import_full_data(
            ImportArchiveExecutionRequest {
                data_root: data_root.clone(),
                archive_path: valid_zip,
                workspace_root: temp.path().join("ws-rollback"),
            },
            &mut |_, _, _| {},
            &|| false,
        )
        .err()
        .expect("injected publish failure must fail and roll back");
    assert!(
        failure
            .error
            .to_string()
            .contains("injected publish verification failure")
    );
    assert!(finalize_calls.load(Ordering::SeqCst) >= 2);
    assert_sentinel_intact(&library);

    // Ensure the rolled-back imported theme is NOT present in live DB.
    let imported_count: i64 = library
        .with_read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM themes WHERE name = 'ImportedOnly'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("check rolled back theme", e))
        })
        .unwrap();
    assert_eq!(imported_count, 0);
}

#[test]
fn sqlite_archive_import_quarantines_writes_when_state_marker_removal_fails_after_finalize() {
    use std::sync::{Arc, Mutex};
    use tt_adapter_storage_core::sqlite::{SqliteLibrary, verify_sqlite_file_integrity};
    use tt_ports::database::{SQLITE_IMPORT_PREVIOUS_FILE, SQLITE_IMPORT_STATE_FILE};

    let temp = tempfile::tempdir().expect("tempdir");
    let data_root = temp.path().join("data");
    std::fs::create_dir_all(data_root.join("default-user")).unwrap();

    let library = SqliteLibrary::open(&data_root).expect("open live sqlite");
    library.set_meta("owner_marker", "original-value").unwrap();

    // Build a valid staged candidate DB with a distinct marker.
    let cand_dir = temp.path().join("cand-src");
    let cand_lib = SqliteLibrary::open(&cand_dir).expect("open candidate");
    cand_lib
        .set_meta("owner_marker", "imported-uncommitted")
        .unwrap();
    cand_lib.close_all_connections().unwrap();
    let cand_bytes = std::fs::read(cand_dir.join("_tauritavern/library.db")).unwrap();

    let zip_path = temp.path().join("cand.zip");
    {
        let mut archive = zip::ZipWriter::new(std::fs::File::create(&zip_path).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        archive.start_file("_tauritavern/library.db", opts).unwrap();
        archive.write_all(&cand_bytes).unwrap();
        archive.finish().unwrap();
    }

    let saved_state_bytes = Arc::new(Mutex::new(Vec::<u8>::new()));
    let saved_clone = Arc::clone(&saved_state_bytes);
    let hook_lib = Arc::clone(&library);
    let executor = FileDataArchiveExecutor {
        prepare_user_data: prepare_imported_user_data,
        read_personas: tt_adapter_media::persona_cards::read_personas,
        export_user_structured_files: None,
        validate_staged_sqlite: Some(Arc::new(verify_sqlite_file_integrity)),
        finalize_imported_storage: Some(Arc::new(move |d_root, phase| match phase {
            ImportedStoragePhase::PrepareOverlay { .. } => Ok(()),
            ImportedStoragePhase::ReopenAndVerify => {
                // Reopen and verify the candidate DB successfully first.
                hook_lib.reopen_and_verify()?;
                // Cross-platform deterministic fault: swap `import-state.json` to a non-empty
                // directory right after finalize returns Ok so `fs::remove_file` fails cleanly.
                let state_path = d_root.join("_tauritavern").join(SQLITE_IMPORT_STATE_FILE);
                let orig = std::fs::read(&state_path).unwrap();
                *saved_clone.lock().unwrap() = orig;
                std::fs::remove_file(&state_path).unwrap();
                std::fs::create_dir_all(state_path.join("unremovable")).unwrap();
                Ok(())
            }
            ImportedStoragePhase::CloseForRollback => hook_lib.drop_all_connections_unverified(),
            ImportedStoragePhase::QuarantineWrites(reason) => {
                hook_lib.quarantine_writes(reason);
                let _ = hook_lib.drop_all_connections_unverified();
                Ok(())
            }
        })),
    };

    library.close_all_connections().unwrap();
    let failure = executor
        .import_full_data(
            ImportArchiveExecutionRequest {
                data_root: data_root.clone(),
                archive_path: zip_path,
                workspace_root: temp.path().join("ws"),
            },
            &mut |_, _, _| {},
            &|| false,
        )
        .err()
        .expect("import must fail when commit state marker cannot be cleared");
    let msg = failure.error.to_string();
    assert!(msg.contains(SQLITE_IMPORT_STATE_FILE), "got: {msg}");
    assert!(msg.contains(SQLITE_IMPORT_PREVIOUS_FILE), "got: {msg}");
    assert!(library.write_quarantine_reason().is_some());

    // Subsequent writes and reopens MUST be rejected so no write reports success and vanishes on restart.
    assert!(library.set_meta("lost_write", "must-not-succeed").is_err());
    assert!(library.reopen_and_verify().is_err());

    // Restore the directory fault back to the original verifying marker and simulate restart.
    let state_path = data_root
        .join("_tauritavern")
        .join(SQLITE_IMPORT_STATE_FILE);
    std::fs::remove_dir_all(&state_path).unwrap();
    std::fs::write(&state_path, saved_state_bytes.lock().unwrap().as_slice()).unwrap();

    let restarted = SqliteLibrary::open(&data_root).expect("restart recovers cleanly");
    assert_eq!(
        restarted.get_meta("owner_marker").unwrap().as_deref(),
        Some("original-value")
    );
    assert_eq!(restarted.get_meta("lost_write").unwrap(), None);
    assert!(!state_path.exists());
    restarted
        .set_meta("after_restart", "durable")
        .expect("restarted DB is writable");
}

#[test]
fn archive_with_foreign_import_recovery_files_cannot_affect_local_db_after_failure_and_restart() {
    use std::sync::Arc;
    use tt_adapter_storage_core::sqlite::{SqliteLibrary, verify_sqlite_file_integrity};
    use tt_ports::database::{
        SQLITE_IMPORT_CANDIDATE_FILE, SQLITE_IMPORT_PREVIOUS_FILE, SQLITE_IMPORT_STATE_FILE,
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let data_root = temp.path().join("data");
    let private_root = data_root.join("_tauritavern");
    std::fs::create_dir_all(data_root.join("default-user")).unwrap();

    // Seed real live SQLite DB.
    let live_lib = SqliteLibrary::open(&data_root).expect("open live");
    live_lib.set_meta("marker", "real-live").unwrap();
    live_lib.close_all_connections().unwrap();

    // Build an archive carrying a CORRUPT library.db alongside poisoned foreign recovery files.
    let poisoned_zip = temp.path().join("poisoned.zip");
    {
        let mut archive = zip::ZipWriter::new(std::fs::File::create(&poisoned_zip).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        archive.start_file("_tauritavern/library.db", opts).unwrap();
        archive.write_all(b"corrupt-db").unwrap();
        archive
            .start_file(format!("_tauritavern/{SQLITE_IMPORT_STATE_FILE}"), opts)
            .unwrap();
        archive
            .write_all(br#"{"phase":"verifying","had_previous":true}"#)
            .unwrap();
        archive
            .start_file(format!("_tauritavern/{SQLITE_IMPORT_PREVIOUS_FILE}"), opts)
            .unwrap();
        archive.write_all(b"poisoned-foreign-prev").unwrap();
        archive
            .start_file(format!("_tauritavern/{SQLITE_IMPORT_CANDIDATE_FILE}"), opts)
            .unwrap();
        archive.write_all(b"poisoned-foreign-cand").unwrap();
        archive.start_file("default-user/note.txt", opts).unwrap();
        archive.write_all(b"should-not-apply").unwrap();
        archive.finish().unwrap();
    }

    // Also build a flat archive (no library.db) carrying poisoned foreign recovery files.
    let flat_poisoned_zip = temp.path().join("flat-poisoned.zip");
    {
        let mut archive = zip::ZipWriter::new(std::fs::File::create(&flat_poisoned_zip).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        archive
            .start_file(format!("_tauritavern/{SQLITE_IMPORT_STATE_FILE}"), opts)
            .unwrap();
        archive
            .write_all(br#"{"phase":"verifying","had_previous":true}"#)
            .unwrap();
        archive
            .start_file(format!("_tauritavern/{SQLITE_IMPORT_PREVIOUS_FILE}"), opts)
            .unwrap();
        archive.write_all(b"poisoned-foreign-prev").unwrap();
        archive.start_file("default-user/note.txt", opts).unwrap();
        archive.write_all(b"flat-note").unwrap();
        archive.finish().unwrap();
    }

    let make_exec = || FileDataArchiveExecutor {
        prepare_user_data: prepare_imported_user_data,
        read_personas: tt_adapter_media::persona_cards::read_personas,
        export_user_structured_files: None,
        validate_staged_sqlite: Some(Arc::new(verify_sqlite_file_integrity)),
        finalize_imported_storage: Some(Arc::new(|_, _| Ok(()))),
    };

    // 1. Corrupt DB + poisoned recovery files -> rejected, no foreign recovery files written, restart intact.
    assert!(
        make_exec()
            .import_full_data(
                ImportArchiveExecutionRequest {
                    data_root: data_root.clone(),
                    archive_path: poisoned_zip,
                    workspace_root: temp.path().join("ws-1"),
                },
                &mut |_, _, _| {},
                &|| false,
            )
            .is_err()
    );
    assert!(!private_root.join(SQLITE_IMPORT_STATE_FILE).exists());
    assert!(!private_root.join(SQLITE_IMPORT_PREVIOUS_FILE).exists());
    assert!(!private_root.join(SQLITE_IMPORT_CANDIDATE_FILE).exists());

    // 2. Flat overlay carrying poisoned recovery files -> excluded during extraction/normalization.
    make_exec()
        .import_full_data(
            ImportArchiveExecutionRequest {
                data_root: data_root.clone(),
                archive_path: flat_poisoned_zip.clone(),
                workspace_root: temp.path().join("ws-2"),
            },
            &mut |_, _, _| {},
            &|| false,
        )
        .expect("flat overlay succeeds with recovery files stripped");
    assert!(!private_root.join(SQLITE_IMPORT_STATE_FILE).exists());
    assert!(!private_root.join(SQLITE_IMPORT_PREVIOUS_FILE).exists());

    // Restart must still see real-live DB untouched.
    let restarted = SqliteLibrary::open(&data_root).expect("restart succeeds");
    assert_eq!(
        restarted.get_meta("marker").unwrap().as_deref(),
        Some("real-live")
    );
    restarted.close_all_connections().unwrap();
    drop(restarted);

    // 3. When local pending recovery artifacts ALREADY exist, import is rejected BEFORE overlay mutation.
    std::fs::remove_file(data_root.join("default-user/note.txt")).unwrap();
    let real_live_bytes = std::fs::read(private_root.join("library.db")).unwrap();
    std::fs::rename(
        private_root.join("library.db"),
        private_root.join(SQLITE_IMPORT_PREVIOUS_FILE),
    )
    .unwrap();
    std::fs::write(private_root.join("library.db"), b"unverified-local").unwrap();
    std::fs::write(
        private_root.join(SQLITE_IMPORT_STATE_FILE),
        br#"{"phase":"verifying","had_previous":true}"#,
    )
    .unwrap();

    let failure = make_exec()
        .import_full_data(
            ImportArchiveExecutionRequest {
                data_root: data_root.clone(),
                archive_path: flat_poisoned_zip,
                workspace_root: temp.path().join("ws-3"),
            },
            &mut |_, _, _| {},
            &|| false,
        )
        .err()
        .expect("must reject import when local recovery artifacts exist");
    assert!(!failure.local_applied.changed());
    assert!(!data_root.join("default-user/note.txt").exists());
    assert_eq!(
        std::fs::read(private_root.join(SQLITE_IMPORT_PREVIOUS_FILE)).unwrap(),
        real_live_bytes
    );

    // Restart recovers the genuine local previous DB.
    let recovered = SqliteLibrary::open(&data_root).expect("recover genuine local prev");
    assert_eq!(
        recovered.get_meta("marker").unwrap().as_deref(),
        Some("real-live")
    );
}

#[tokio::test]
async fn archive_import_consumes_staged_input_only_and_protects_retained_legacy_unverified_files() {
    use std::sync::Arc;
    use tt_adapter_storage_core::load_tauritavern_settings_for_data_root;
    use tt_adapter_storage_core::sqlite::migration::{
        META_FLAT_MIGRATION_PENDING_CLEANUP, META_FLAT_MIGRATION_STATE,
        MIGRATION_STATE_CLEANUP_PENDING, MIGRATION_STATE_COMPLETED, parse_chat_jsonl_records,
        upsert_parsed_chat_in_tx,
    };
    use tt_adapter_storage_core::sqlite::rusqlite::params;
    use tt_adapter_storage_core::sqlite::{SqliteLibrary, map_sqlite_error};
    use tt_adapter_storage_userdata::sqlite_migration::run_full_flat_migration_if_needed;
    use tt_domain::errors::DomainError;
    use tt_domain::models::settings::TauriTavernSettings;
    use tt_ports::sync::DataChangeReconciler;

    let write_zip = |zip_path: &std::path::Path, entries: &[(&str, &[u8])]| {
        let mut archive = zip::ZipWriter::new(std::fs::File::create(zip_path).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        for (name, bytes) in entries {
            archive.start_file(*name, opts).unwrap();
            archive.write_all(bytes).unwrap();
        }
        archive.finish().unwrap();
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let data_root = temp.path().join("data");
    let user_root = data_root.join("default-user");
    let retained_valid_path = user_root.join("chats/Alice/c1.jsonl");
    let retained_invalid_path = user_root.join("chats/Bob/broken.jsonl");
    std::fs::create_dir_all(retained_valid_path.parent().unwrap()).unwrap();
    std::fs::create_dir_all(retained_invalid_path.parent().unwrap()).unwrap();
    let retained_valid_bytes =
        b"{\"chat_metadata\":{\"integrity\":\"integ-old\"}}\n{\"name\":\"Alice\",\"mes\":\"OLD_FLAT_A\"}\n";
    let retained_invalid_bytes = b"keep-me-untouched";
    std::fs::write(&retained_valid_path, retained_valid_bytes).unwrap();
    std::fs::write(&retained_invalid_path, retained_invalid_bytes).unwrap();
    // Stale flat native settings left behind beside SQLite after completed migration.
    std::fs::write(
        user_root.join("tauritavern-settings.json"),
        br#"{"allow_keys_exposure":true}"#,
    )
    .unwrap();

    // Simulate interrupted pre-fingerprint v2 cleanup_pending upgrade.
    let library = SqliteLibrary::open(&data_root).expect("open sqlite");
    let legacy_manifest = serde_json::json!([
        "default-user/chats/Alice/c1.jsonl",
        "default-user/chats/Bob/broken.jsonl",
    ])
    .to_string();
    library
        .with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
                params![META_FLAT_MIGRATION_STATE, MIGRATION_STATE_CLEANUP_PENDING],
            )
            .map_err(|e| map_sqlite_error("set state", e))?;
            tx.execute(
                "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
                params![META_FLAT_MIGRATION_PENDING_CLEANUP, legacy_manifest],
            )
            .map_err(|e| map_sqlite_error("set pending", e))?;
            let parsed_b = parse_chat_jsonl_records(
                b"{\"chat_metadata\":{\"integrity\":\"integ-b\"}}\n{\"name\":\"Alice\",\"mes\":\"NEW_SQLITE_B\"}\n",
            )?;
            upsert_parsed_chat_in_tx(tx, "character", "Alice", "c1", &parsed_b, 2000)?;
            tx.execute(
                "INSERT OR REPLACE INTO native_settings (key, raw_json, updated_at_ms) VALUES ('tauritavern', ?1, 2000)",
                [r#"{"allow_keys_exposure":false}"#],
            )
            .map_err(|e| map_sqlite_error("seed native settings", e))?;
            Ok(())
        })
        .unwrap();

    let report = run_full_flat_migration_if_needed(&library)
        .expect("resume migration")
        .expect("migration report returned");
    assert_eq!(
        report.retained_legacy_cleanup_paths,
        vec![
            "default-user/chats/Alice/c1.jsonl".to_string(),
            "default-user/chats/Bob/broken.jsonl".to_string(),
        ]
    );
    drop(library);

    // Completed migration with retained legacy files MUST still load native settings from SQLite,
    // NOT from stale flat `tauritavern-settings.json`.
    let loaded_native =
        load_tauritavern_settings_for_data_root(&data_root, &TauriTavernSettings::default())
            .expect("load native settings");
    assert!(!loaded_native.allow_keys_exposure);

    let library = SqliteLibrary::open(&data_root).expect("reopen sqlite");
    let read_alice_mes = |lib: &SqliteLibrary| -> String {
        lib.with_read(|conn| {
            conn.query_row(
                "SELECT m.mes FROM chats c JOIN chat_messages m ON m.chat_id = c.id WHERE c.owner_key = 'Alice' AND c.file_name = 'c1'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("read alice c1", e))
        })
        .unwrap()
    };

    // 1. Unrelated legacy flat archive (structured + non-structured) must succeed without
    //    scanning or deleting retained files in live `data_root`, and mark local_applied changed.
    let unrelated_zip = temp.path().join("unrelated-flat.zip");
    write_zip(
        &unrelated_zip,
        &[
            (
                "worlds/NewLore.json",
                br#"{"entries":{"0":{"uid":0,"comment":"Harbor","key":["harbor"],"content":"Calm bay"}}}"#,
            ),
            ("note.txt", b"unrelated-note"),
        ],
    );
    library.close_all_connections().unwrap();
    let import_report = build_file_archive_executor(Arc::clone(&library))
        .import_full_data(
            ImportArchiveExecutionRequest {
                data_root: data_root.clone(),
                archive_path: unrelated_zip,
                workspace_root: temp.path().join("ws-unrelated"),
            },
            &mut |_, _, _| {},
            &|| false,
        )
        .expect("unrelated flat archive import succeeds");
    assert!(import_report.local_applied.changed());

    // Real production ServiceCacheReconciler must also leave retained files untouched.
    let reconciler = super::sync_selective::build_real_reconciler(&data_root, Arc::clone(&library));
    reconciler
        .reconcile("import")
        .await
        .expect("reconcile after archive import succeeds");

    assert_eq!(read_alice_mes(&library), "NEW_SQLITE_B");
    assert_eq!(
        std::fs::read(&retained_valid_path).unwrap(),
        retained_valid_bytes
    );
    assert_eq!(
        std::fs::read(&retained_invalid_path).unwrap(),
        retained_invalid_bytes
    );
    assert!(!user_root.join("worlds/NewLore.json").exists());
    assert_eq!(
        std::fs::read(user_root.join("note.txt")).unwrap(),
        b"unrelated-note"
    );
    let world_exists: i64 = library
        .with_read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM world_books WHERE name = 'NewLore'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("check world", e))
        })
        .unwrap();
    assert_eq!(world_exists, 1);

    // 2. Structured-only legacy flat archive still marks `local_applied.changed()`.
    let structured_only_zip = temp.path().join("structured-only.zip");
    write_zip(
        &structured_only_zip,
        &[(
            "chats/Carol/c2.jsonl",
            b"{\"chat_metadata\":{}}\n{\"name\":\"Carol\",\"mes\":\"HELLO_CAROL\"}\n",
        )],
    );
    let structured_report = build_file_archive_executor(Arc::clone(&library))
        .import_full_data(
            ImportArchiveExecutionRequest {
                data_root: data_root.clone(),
                archive_path: structured_only_zip,
                workspace_root: temp.path().join("ws-structured-only"),
            },
            &mut |_, _, _| {},
            &|| false,
        )
        .expect("structured-only flat import succeeds");
    assert!(structured_report.local_applied.changed());
    assert!(!user_root.join("chats/Carol/c2.jsonl").exists());

    // 3. Conflicting legacy flat archive (same path as retained unverified file) must be rejected
    //    BEFORE mutating SQLite or `data_root`.
    let conflicting_flat_zip = temp.path().join("conflict-flat.zip");
    write_zip(
        &conflicting_flat_zip,
        &[
            (
                "chats/Alice/c1.jsonl",
                b"{\"chat_metadata\":{}}\n{\"name\":\"Alice\",\"mes\":\"ATTACKER_OR_OTHER\"}\n",
            ),
            (
                "worlds/ShouldNotImport.json",
                br#"{"entries":{"0":{"uid":0,"comment":"No","key":["no"],"content":"No"}}}"#,
            ),
            ("should-not-write.txt", b"nope"),
        ],
    );
    let failure = build_file_archive_executor(Arc::clone(&library))
        .import_full_data(
            ImportArchiveExecutionRequest {
                data_root: data_root.clone(),
                archive_path: conflicting_flat_zip,
                workspace_root: temp.path().join("ws-conflict-flat"),
            },
            &mut |_, _, _| {},
            &|| false,
        )
        .err()
        .expect("conflicting flat archive must be rejected");
    assert!(matches!(failure.error, DomainError::InvalidData(_)));
    assert!(!failure.local_applied.changed());
    assert!(!user_root.join("should-not-write.txt").exists());
    let blocked_world: i64 = library
        .with_read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM world_books WHERE name = 'ShouldNotImport'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("check blocked world", e))
        })
        .unwrap();
    assert_eq!(blocked_world, 0);
    assert_eq!(read_alice_mes(&library), "NEW_SQLITE_B");
    assert_eq!(
        std::fs::read(&retained_valid_path).unwrap(),
        retained_valid_bytes
    );

    // 4. Conflicting SQLite archive must also be rejected BEFORE touching `data_root` or `library.db`.
    let peer_src = temp.path().join("peer-src");
    let peer_lib = SqliteLibrary::open(&peer_src).expect("open peer sqlite");
    peer_lib
        .set_meta(META_FLAT_MIGRATION_STATE, MIGRATION_STATE_COMPLETED)
        .unwrap();
    peer_lib.set_meta("peer_marker", "from-peer").unwrap();
    peer_lib.close_all_connections().unwrap();
    let peer_db_bytes = std::fs::read(peer_src.join("_tauritavern/library.db")).unwrap();

    let conflicting_db_zip = temp.path().join("conflict-db.zip");
    write_zip(
        &conflicting_db_zip,
        &[
            ("_tauritavern/library.db", &peer_db_bytes),
            ("default-user/chats/Alice/c1.jsonl", b"overwrite-attempt"),
            ("default-user/should-not-write-db.txt", b"nope"),
        ],
    );
    library.close_all_connections().unwrap();
    let db_failure = build_file_archive_executor(Arc::clone(&library))
        .import_full_data(
            ImportArchiveExecutionRequest {
                data_root: data_root.clone(),
                archive_path: conflicting_db_zip,
                workspace_root: temp.path().join("ws-conflict-db"),
            },
            &mut |_, _, _| {},
            &|| false,
        )
        .err()
        .expect("conflicting SQLite archive must be rejected");
    assert!(matches!(db_failure.error, DomainError::InvalidData(_)));
    assert!(!db_failure.local_applied.changed());
    assert!(!user_root.join("should-not-write-db.txt").exists());
    assert_eq!(read_alice_mes(&library), "NEW_SQLITE_B");
    assert_eq!(library.get_meta("peer_marker").unwrap(), None);
    assert_eq!(
        std::fs::read(&retained_valid_path).unwrap(),
        retained_valid_bytes
    );

    // 5. Non-conflicting SQLite archive succeeds AND carries forward protection of still-existing
    //    local retained unverified paths across restart.
    let clean_db_zip = temp.path().join("clean-db.zip");
    write_zip(
        &clean_db_zip,
        &[("_tauritavern/library.db", &peer_db_bytes)],
    );
    library.close_all_connections().unwrap();
    build_file_archive_executor(Arc::clone(&library))
        .import_full_data(
            ImportArchiveExecutionRequest {
                data_root: data_root.clone(),
                archive_path: clean_db_zip,
                workspace_root: temp.path().join("ws-clean-db"),
            },
            &mut |_, _, _| {},
            &|| false,
        )
        .expect("non-conflicting SQLite archive succeeds");
    drop(reconciler);
    drop(library);

    let restarted = SqliteLibrary::open(&data_root).expect("restart after clean sqlite import");
    assert!(
        run_full_flat_migration_if_needed(&restarted)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        restarted.get_meta("peer_marker").unwrap().as_deref(),
        Some("from-peer")
    );
    assert_eq!(
        restarted.legacy_unverified_cleanup_paths().unwrap(),
        vec![
            "default-user/chats/Alice/c1.jsonl".to_string(),
            "default-user/chats/Bob/broken.jsonl".to_string(),
        ]
    );
    assert_eq!(
        std::fs::read(&retained_valid_path).unwrap(),
        retained_valid_bytes
    );
    assert_eq!(
        std::fs::read(&retained_invalid_path).unwrap(),
        retained_invalid_bytes
    );
}

#[test]
fn streaming_user_backup_round_trip_supports_large_chats_characters_secrets_cancellation_and_fail_closed_cleanup()
 {
    use std::collections::BTreeMap;
    use std::io::Read as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use image::{DynamicImage, ImageFormat, RgbaImage};
    use tt_adapter_storage_core::sqlite::rusqlite::params;
    use tt_adapter_storage_core::sqlite::{SqliteLibrary, map_sqlite_error};
    use tt_adapter_storage_userdata::png_card_metadata::read_character_data_from_png;
    use tt_domain::errors::DomainError;
    use tt_ports::data_archive::UserBackupArchiveExecutionRequest;

    let temp = tempfile::tempdir().expect("tempdir");
    let data_root = temp.path().join("data");
    let user_root = data_root.join("default-user");
    let chars_dir = user_root.join("characters");
    std::fs::create_dir_all(chars_dir.join("Alice")).unwrap();
    std::fs::create_dir_all(user_root.join("backgrounds")).unwrap();

    // Pure avatar PNG on disk + sprite subdirectory + background asset + stale disk shadow file
    // that structured export must override/dedup.
    let mut avatar_png = Vec::new();
    DynamicImage::ImageRgba8(RgbaImage::from_pixel(
        4,
        4,
        image::Rgba([12, 120, 220, 255]),
    ))
    .write_to(&mut std::io::Cursor::new(&mut avatar_png), ImageFormat::Png)
    .expect("encode avatar png");
    std::fs::write(chars_dir.join("Alice.png"), &avatar_png).unwrap();
    std::fs::write(chars_dir.join("Alice/smile.png"), b"sprite-smile").unwrap();
    std::fs::write(user_root.join("backgrounds/sky.png"), b"bg-sky").unwrap();
    std::fs::write(user_root.join("settings.json"), b"{\"stale\":\"disk\"}").unwrap();

    let library = SqliteLibrary::open(&data_root).expect("open sqlite");

    // Seed settings, secrets, world book, two chats (one large multi-chunk > 300 KiB),
    // and an authoritative SQLite character row.
    let large_chat_header = r#"{"chat_metadata":{"integrity":"large-chat-1"}}"#;
    let mut expected_large_chat = String::new();
    expected_large_chat.push_str(large_chat_header);
    expected_large_chat.push('\n');
    let large_msg_count = 160usize;
    let alice_card_json = r#"{"spec":"chara_card_v2","spec_version":"2.0","name":"Alice","description":"Streaming hero"}"#;

    library
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                 VALUES ('core', '{\"username\":\"StreamUser\"}', 'h1', 100)",
                [],
            )
            .map_err(|e| map_sqlite_error("seed settings", e))?;
            tx.execute(
                "INSERT INTO secrets (id, raw_json, updated_at_ms)
                 VALUES (1, '{\"api_key_openai\":[{\"id\":\"k1\",\"value\":\"sk-stream\"}]}', 100)",
                [],
            )
            .map_err(|e| map_sqlite_error("seed secrets", e))?;
            tx.execute(
                "INSERT INTO world_books (name, display_name, book_meta_raw, entry_key_order_json, entry_count, revision, updated_at_ms)
                 VALUES ('Atlas', 'Atlas', '{}', '[\"0\"]', 1, 1, 100)",
                [],
            )
            .map_err(|e| map_sqlite_error("seed world book", e))?;
            tx.execute(
                "INSERT INTO world_entries (book_name, entry_key, uid, comment, content, content_sha256, keys_json, keys_text, updated_at_ms)
                 VALUES ('Atlas', '0', 0, 'Tower', 'High spire', 'sha0', '[\"tower\"]', 'tower', 100)",
                [],
            )
            .map_err(|e| map_sqlite_error("seed world entry", e))?;
            tx.execute(
                "INSERT INTO chats (kind, owner_key, file_name, header_raw, message_count, byte_size, created_at_ms, updated_at_ms)
                 VALUES ('character', 'Alice', 'small', '{\"chat_metadata\":{}}', 1, 64, 100, 100)",
                [],
            )
            .map_err(|e| map_sqlite_error("seed small chat", e))?;
            let small_id = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO chat_messages (chat_id, msg_idx, role, name, mes, raw_json)
                 VALUES (?1, 0, 'assistant', 'Alice', 'Hi', '{\"name\":\"Alice\",\"mes\":\"Hi\"}')",
                [small_id],
            )
            .map_err(|e| map_sqlite_error("seed small msg", e))?;

            let mut large_messages = Vec::with_capacity(large_msg_count);
            let mut large_bytes = large_chat_header.len() + 1;
            for idx in 0..large_msg_count {
                let raw = format!(
                    r#"{{"name":"Alice","is_user":false,"mes":"msg-{idx:04}-{}"}}"#,
                    "m".repeat(2_048)
                );
                large_bytes += raw.len() + 1;
                expected_large_chat.push_str(&raw);
                expected_large_chat.push('\n');
                large_messages.push(raw);
            }
            tx.execute(
                "INSERT INTO chats (kind, owner_key, file_name, header_raw, message_count, byte_size, created_at_ms, updated_at_ms)
                 VALUES ('character', 'Alice', 'large', ?1, ?2, ?3, 100, 100)",
                params![large_chat_header, large_msg_count as i64, large_bytes as i64],
            )
            .map_err(|e| map_sqlite_error("seed large chat", e))?;
            let large_id = tx.last_insert_rowid();
            for (idx, raw) in large_messages.iter().enumerate() {
                tx.execute(
                    "INSERT INTO chat_messages (chat_id, msg_idx, role, name, mes, raw_json)
                     VALUES (?1, ?2, 'assistant', 'Alice', '', ?3)",
                    params![large_id, idx as i64, raw],
                )
                .map_err(|e| map_sqlite_error("seed large msg", e))?;
            }

            tx.execute(
                "INSERT INTO characters (avatar, name, chat_stem, shallow_json, full_card_json, png_size, png_mtime_ms, png_ctime_ms, updated_at_ms, revision)
                 VALUES ('Alice.png', 'Alice', NULL, '{\"name\":\"Alice\"}', ?1, ?2, 100, 100, 100, 1)",
                params![alice_card_json, avatar_png.len() as i64],
            )
            .map_err(|e| map_sqlite_error("seed character", e))?;
            Ok(())
        })
        .unwrap();

    let executor = build_file_archive_executor(Arc::clone(&library));

    // 1. Export without secrets, verifying smooth monotonic progress, dedup, byte-for-byte chat
    //    content, embedded character PNG metadata, and sprite/background retention.
    let no_secrets_zip = temp.path().join("backup-no-secrets.zip");
    let mut progress_log = Vec::<(String, f32)>::new();
    executor
        .export_user_backup(
            UserBackupArchiveExecutionRequest {
                user_root: user_root.clone(),
                output_path: no_secrets_zip.clone(),
                include_secrets: false,
            },
            &mut |stage, percent, _| progress_log.push((stage.to_string(), percent)),
            &|| false,
        )
        .expect("export user backup without secrets");

    assert_eq!(progress_log.first(), Some(&("preparing".to_string(), 0.0)));
    assert_eq!(
        progress_log.last(),
        Some(&("finalizing".to_string(), 100.0))
    );
    for pair in progress_log.windows(2) {
        assert!(
            pair[1].1 >= pair[0].1 && (0.0..=100.0).contains(&pair[1].1),
            "progress must remain monotonic within [0, 100]: {progress_log:?}"
        );
    }
    assert!(
        progress_log
            .iter()
            .any(|(stage, pct)| stage == "zipping" && *pct > 3.0 && *pct < 96.0),
        "large chat streaming must emit intermediate zipping progress: {progress_log:?}"
    );

    let read_zip_entries = |zip_path: &std::path::Path| -> BTreeMap<String, Vec<u8>> {
        let mut archive = zip::ZipArchive::new(std::fs::File::open(zip_path).unwrap()).unwrap();
        let mut entries = BTreeMap::new();
        for idx in 0..archive.len() {
            let mut file = archive.by_index(idx).unwrap();
            if file.is_dir() {
                continue;
            }
            let name = file.name().unwrap().into_owned();
            let mut buf = Vec::new();
            file.read_to_end(&mut buf).unwrap();
            assert!(
                entries.insert(name.clone(), buf).is_none(),
                "duplicate ZIP file entry: {name}"
            );
        }
        entries
    };

    let entries = read_zip_entries(&no_secrets_zip);
    assert!(!entries.contains_key("secrets.json"));
    assert_eq!(
        entries["chats/Alice/large.jsonl"],
        expected_large_chat.as_bytes()
    );
    assert_eq!(
        entries["chats/Alice/small.jsonl"],
        b"{\"chat_metadata\":{}}\n{\"name\":\"Alice\",\"mes\":\"Hi\"}\n"
    );
    assert_eq!(entries["characters/Alice/smile.png"], b"sprite-smile");
    assert_eq!(entries["backgrounds/sky.png"], b"bg-sky");
    let exported_settings: serde_json::Value =
        serde_json::from_slice(&entries["settings.json"]).unwrap();
    assert_eq!(exported_settings["username"], "StreamUser");
    assert!(
        exported_settings.get("stale").is_none(),
        "structured SQLite settings.json must win over stale disk shadow file"
    );
    let embedded_card: serde_json::Value = serde_json::from_str(
        &read_character_data_from_png(&entries["characters/Alice.png"])
            .expect("character PNG in backup must embed card metadata"),
    )
    .unwrap();
    assert_eq!(embedded_card["name"], "Alice");
    assert_eq!(embedded_card["description"], "Streaming hero");

    // 2. Export with secrets=true includes secrets.json and round-trips into a fresh SQLite root.
    let with_secrets_zip = temp.path().join("backup-with-secrets.zip");
    executor
        .export_user_backup(
            UserBackupArchiveExecutionRequest {
                user_root: user_root.clone(),
                output_path: with_secrets_zip.clone(),
                include_secrets: true,
            },
            &mut |_, _, _| {},
            &|| false,
        )
        .expect("export user backup with secrets");
    let entries_with_secrets = read_zip_entries(&with_secrets_zip);
    assert!(entries_with_secrets.contains_key("secrets.json"));

    let restored_root = temp.path().join("restored");
    std::fs::create_dir_all(restored_root.join("default-user")).unwrap();
    let restored_lib = SqliteLibrary::open(&restored_root).expect("open restored sqlite");
    build_file_archive_executor(Arc::clone(&restored_lib))
        .import_full_data(
            ImportArchiveExecutionRequest {
                data_root: restored_root.clone(),
                archive_path: with_secrets_zip,
                workspace_root: temp.path().join("ws-restore"),
            },
            &mut |_, _, _| {},
            &|| false,
        )
        .expect("restore user backup into fresh SQLite");

    let (restored_msgs, restored_worlds, restored_secrets, restored_char_json): (
        i64,
        i64,
        i64,
        String,
    ) = restored_lib
        .with_read(|conn| {
            let msgs = conn
                .query_row("SELECT COUNT(*) FROM chat_messages", [], |r| r.get(0))
                .map_err(|e| map_sqlite_error("count msgs", e))?;
            let worlds = conn
                .query_row(
                    "SELECT COUNT(*) FROM world_books WHERE name = 'Atlas'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("count worlds", e))?;
            let secrets = conn
                .query_row("SELECT COUNT(*) FROM secrets", [], |r| r.get(0))
                .map_err(|e| map_sqlite_error("count secrets", e))?;
            let char_json = conn
                .query_row(
                    "SELECT full_card_json FROM characters WHERE avatar = 'Alice.png'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read restored character", e))?;
            Ok((msgs, worlds, secrets, char_json))
        })
        .unwrap();
    assert_eq!(restored_msgs, (large_msg_count + 1) as i64);
    assert_eq!(restored_worlds, 1);
    assert_eq!(restored_secrets, 1);
    let restored_card: serde_json::Value = serde_json::from_str(&restored_char_json).unwrap();
    assert_eq!(restored_card["name"], "Alice");
    assert_eq!(restored_card["description"], "Streaming hero");
    assert_eq!(
        std::fs::read(restored_root.join("default-user/characters/Alice.png")).unwrap(),
        avatar_png,
        "restored character disk PNG must retain pure avatar pixels"
    );
    assert_eq!(
        std::fs::read(restored_root.join("default-user/characters/Alice/smile.png")).unwrap(),
        b"sprite-smile"
    );
    assert_eq!(
        std::fs::read(restored_root.join("default-user/backgrounds/sky.png")).unwrap(),
        b"bg-sky"
    );

    // 3. Mid-write cancellation during the large single-chat SQLite stream aborts with
    //    `Job cancelled` and deletes the newly created partial output ZIP.
    let cancel_zip = temp.path().join("cancelled-streaming.zip");
    let cancel_flag = AtomicBool::new(false);
    let cancel_err = executor
        .export_user_backup(
            UserBackupArchiveExecutionRequest {
                user_root: user_root.clone(),
                output_path: cancel_zip.clone(),
                include_secrets: false,
            },
            &mut |stage, percent, _| {
                if stage == "zipping" && percent > 15.0 {
                    cancel_flag.store(true, Ordering::SeqCst);
                }
            },
            &|| cancel_flag.load(Ordering::SeqCst),
        )
        .expect_err("mid-chat cancellation must abort export");
    assert!(
        matches!(&cancel_err, DomainError::Cancelled(msg) if msg == "Job cancelled"),
        "expected Job cancelled, got: {cancel_err:?}"
    );
    assert!(
        !cancel_zip.exists(),
        "partial archive must be removed after mid-chat cancellation"
    );

    // 4. Fail-closed error during character streaming (corrupt/unreconcilable pending avatar op
    //    against a non-regular directory path) must abort and remove the partial output ZIP.
    let blocker_avatar = chars_dir.join("Blocked.png");
    std::fs::create_dir_all(&blocker_avatar).unwrap();
    library
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO pending_character_avatar_ops (avatar, op_seq, op_kind, avatar_bytes, expected_source_sha256, created_at_ms)
                 VALUES ('Blocked.png', 1, 'write', ?1, NULL, 200)",
                [avatar_png.as_slice()],
            )
            .map_err(|e| map_sqlite_error("seed blocked pending avatar", e))?;
            Ok(())
        })
        .unwrap();

    let fail_closed_zip = temp.path().join("fail-closed-pending.zip");
    let fail_closed_err = executor
        .export_user_backup(
            UserBackupArchiveExecutionRequest {
                user_root,
                output_path: fail_closed_zip.clone(),
                include_secrets: false,
            },
            &mut |_, _, _| {},
            &|| false,
        )
        .expect_err("pending unpublished avatar must fail closed");
    assert!(
        !matches!(fail_closed_err, DomainError::Cancelled(_)),
        "expected storage error, got: {fail_closed_err:?}"
    );
    assert!(
        !fail_closed_zip.exists(),
        "partial archive must be removed after fail-closed character export error"
    );
}

#[tokio::test]
async fn data_archive_service_preserves_existing_files_and_cancels_user_backup_exports_end_to_end()
{
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use tt_adapter_storage_core::sqlite::rusqlite::params;
    use tt_adapter_storage_core::sqlite::{SqliteLibrary, map_sqlite_error};
    use tt_application::dto::data_archive_dto::{
        DATA_ARCHIVE_ARTIFACT_AVAILABLE, DATA_ARCHIVE_ARTIFACT_DISPOSED,
        DATA_ARCHIVE_STATE_CANCELLED, DATA_ARCHIVE_STATE_COMPLETED, DATA_ARCHIVE_STATE_FAILED,
        DATA_ARCHIVE_STATE_RUNNING,
    };
    use tt_application::services::data_archive_service::{
        DataArchiveJobRegistry, DataArchiveService,
    };
    use tt_application::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator;
    use tt_domain::errors::DomainError;
    use tt_domain::models::data_archive::DataArchiveImportFailure;
    use tt_ports::data_archive::{
        ArchiveExportExecutionReport, ArchiveImportExecutionReport, DataArchiveFileGateway,
        ExportArchiveExecutionRequest, UserBackupArchiveExecutionRequest, UserBackupArchiveTarget,
    };
    use tt_ports::database::PrimaryStorageMaintenance;
    use tt_ports::sync::DataChangeReconciler;

    struct TestMaintenanceHook {
        lock: Arc<tokio::sync::RwLock<()>>,
        fail: bool,
    }

    #[async_trait]
    impl PrimaryStorageMaintenance for TestMaintenanceHook {
        async fn prepare_maintenance(
            &self,
            _close_connections: bool,
            _non_blocking: bool,
        ) -> Result<tokio::sync::OwnedRwLockWriteGuard<()>, DomainError> {
            if self.fail {
                return Err(DomainError::InternalError(
                    "injected prepare_archive failure".to_string(),
                ));
            }
            Ok(self.lock.clone().write_owned().await)
        }

        async fn prepare_sync_maintenance(
            &self,
            _receiving: bool,
        ) -> Result<tokio::sync::OwnedRwLockWriteGuard<()>, DomainError> {
            unreachable!()
        }
    }

    struct RealFsTestFileGateway {
        data_root: PathBuf,
        output_path: Mutex<PathBuf>,
        last_protected_paths: Mutex<Vec<PathBuf>>,
    }

    #[async_trait]
    impl DataArchiveFileGateway for RealFsTestFileGateway {
        fn prepare_incoming_import_archive_path(&self) -> Result<PathBuf, DomainError> {
            unreachable!()
        }

        fn prepare_import_archive(
            &self,
            _archive_path: &Path,
            _archive_is_temporary: bool,
            _job_id: &str,
        ) -> Result<ImportArchiveExecutionRequest, DomainError> {
            unreachable!()
        }

        fn prepare_export_archive(
            &self,
            _job_id: &str,
            protected_paths: &[PathBuf],
        ) -> Result<ExportArchiveExecutionRequest, DomainError> {
            *self.last_protected_paths.lock().unwrap() = protected_paths.to_vec();
            Ok(ExportArchiveExecutionRequest {
                data_root: self.data_root.clone(),
                output_path: self.output_path.lock().unwrap().clone(),
                file_name: "full-export.zip".to_string(),
            })
        }

        fn prepare_user_backup_archive(
            &self,
            handle: &str,
            include_secrets: bool,
            protected_paths: &[PathBuf],
        ) -> Result<UserBackupArchiveTarget, DomainError> {
            *self.last_protected_paths.lock().unwrap() = protected_paths.to_vec();
            Ok(UserBackupArchiveTarget {
                file_name: format!("{handle}-backup.zip"),
                request: UserBackupArchiveExecutionRequest {
                    user_root: self.data_root.join(handle),
                    output_path: self.output_path.lock().unwrap().clone(),
                    include_secrets,
                },
            })
        }

        fn cleanup_directory(&self, _path: &Path) {}

        fn cleanup_export(&self, archive_path: &Path) -> Result<(), DomainError> {
            std::fs::remove_file(archive_path).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to remove {}: {error}",
                    archive_path.display()
                ))
            })
        }

        async fn initialize_data_root(&self, _data_root: &Path) -> Result<(), DomainError> {
            Ok(())
        }
    }

    struct NoopReconciler;

    #[async_trait]
    impl DataChangeReconciler for NoopReconciler {
        async fn reconcile(&self, _reason: &str) -> Result<(), DomainError> {
            Ok(())
        }
    }

    struct PausingExportExecutor {
        inner: FileDataArchiveExecutor,
        writing_started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        observed_cancelled: Arc<AtomicBool>,
    }

    impl DataArchiveExecutor for PausingExportExecutor {
        fn import_full_data(
            &self,
            request: ImportArchiveExecutionRequest,
            report_progress: &mut dyn FnMut(&str, f32, &str),
            is_cancelled: &dyn Fn() -> bool,
        ) -> Result<ArchiveImportExecutionReport, DataArchiveImportFailure> {
            self.inner
                .import_full_data(request, report_progress, is_cancelled)
        }

        fn export_full_data(
            &self,
            request: ExportArchiveExecutionRequest,
            report_progress: &mut dyn FnMut(&str, f32, &str),
            is_cancelled: &dyn Fn() -> bool,
        ) -> Result<ArchiveExportExecutionReport, DomainError> {
            self.inner
                .export_full_data(request, report_progress, is_cancelled)
        }

        fn export_user_backup(
            &self,
            request: UserBackupArchiveExecutionRequest,
            report_progress: &mut dyn FnMut(&str, f32, &str),
            is_cancelled: &dyn Fn() -> bool,
        ) -> Result<(), DomainError> {
            let mut paused = false;
            let mut wrapped_progress = |stage: &str, pct: f32, msg: &str| {
                report_progress(stage, pct, msg);
                if stage == "zipping" && pct > 3.0 && !paused {
                    paused = true;
                    if let Some(tx) = self.writing_started.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = self.release.lock().unwrap().take() {
                        rx.recv_timeout(Duration::from_secs(5))
                            .expect("test must release pausing executor after cancelling");
                    }
                    self.observed_cancelled
                        .store(is_cancelled(), Ordering::Release);
                }
            };
            self.inner
                .export_user_backup(request, &mut wrapped_progress, is_cancelled)
        }
    }

    let wait_terminal =
        |service: Arc<DataArchiveService>, job_id: String, expected: &'static str| async move {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let status = service.get_status(&job_id).expect("job status");
                    if matches!(
                        status.state.as_str(),
                        DATA_ARCHIVE_STATE_COMPLETED
                            | DATA_ARCHIVE_STATE_FAILED
                            | DATA_ARCHIVE_STATE_CANCELLED
                    ) {
                        assert_eq!(status.state, expected, "unexpected status: {status:?}");
                        return status;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                let status = service.get_status(&job_id);
                panic!("timed out waiting for job {job_id} to reach {expected}: {status:?}")
            })
        };

    let temp = tempfile::tempdir().expect("tempdir");
    let data_root = temp.path().join("data");
    let user_root = data_root.join("default-user");
    std::fs::create_dir_all(&user_root).unwrap();

    let library = SqliteLibrary::open(&data_root).expect("open sqlite");
    library
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO chats (kind, owner_key, file_name, header_raw, message_count, byte_size, created_at_ms, updated_at_ms)
                 VALUES ('character', 'Alice', 'stream', '{\"chat_metadata\":{}}', 120, 260000, 100, 100)",
                [],
            )
            .map_err(|e| map_sqlite_error("seed chat", e))?;
            let chat_id = tx.last_insert_rowid();
            let body = format!(r#"{{"name":"Alice","mes":"{}"}}"#, "m".repeat(2_048));
            for idx in 0..120i64 {
                tx.execute(
                    "INSERT INTO chat_messages (chat_id, msg_idx, role, name, mes, raw_json)
                     VALUES (?1, ?2, 'assistant', 'Alice', '', ?3)",
                    params![chat_id, idx, &body],
                )
                .map_err(|e| map_sqlite_error("seed msg", e))?;
            }
            Ok(())
        })
        .unwrap();

    // 1. Pre-existing file at `output_path` must NEVER be deleted when `export_user_backup`,
    //    `start_user_backup_export`, or `start_export` fails at `create_new(true)` OR before
    //    writing (`prepare_archive` failure).
    let existing_output = temp.path().join("preexisting.zip");
    std::fs::write(&existing_output, b"precious-preexisting-archive").unwrap();

    let ok_hook = Arc::new(TestMaintenanceHook {
        lock: Arc::new(tokio::sync::RwLock::new(())),
        fail: false,
    });
    let jobs = Arc::new(DataArchiveJobRegistry::new());
    let gateway = Arc::new(RealFsTestFileGateway {
        data_root: data_root.clone(),
        output_path: Mutex::new(existing_output.clone()),
        last_protected_paths: Mutex::new(Vec::new()),
    });
    let service = Arc::new(DataArchiveService::new(
        Arc::new(StorageMaintenanceCoordinator::with_primary_storage(
            ok_hook.clone(),
        )),
        jobs.clone(),
        tokio::runtime::Handle::current(),
        Arc::new(build_file_archive_executor(Arc::clone(&library))),
        gateway.clone(),
        Arc::new(NoopReconciler),
    ));

    let err = service
        .export_user_backup("default-user".to_string(), false)
        .await
        .expect_err("export_user_backup must fail when output_path already exists");
    assert!(
        err.to_string()
            .contains("Failed to create export archive file"),
        "unexpected error: {err}"
    );
    assert_eq!(
        std::fs::read(&existing_output).unwrap(),
        b"precious-preexisting-archive",
        "export_user_backup must not delete pre-existing file"
    );

    let full_job_id = service.start_export().expect("start_export");
    wait_terminal(service.clone(), full_job_id, DATA_ARCHIVE_STATE_FAILED).await;
    assert_eq!(
        std::fs::read(&existing_output).unwrap(),
        b"precious-preexisting-archive",
        "start_export must not delete pre-existing file on create_new collision"
    );

    let backup_job_id = service
        .start_user_backup_export("default-user".to_string(), false)
        .expect("start_user_backup_export");
    wait_terminal(service.clone(), backup_job_id, DATA_ARCHIVE_STATE_FAILED).await;
    assert_eq!(
        std::fs::read(&existing_output).unwrap(),
        b"precious-preexisting-archive",
        "start_user_backup_export must not delete pre-existing file on create_new collision"
    );

    let failing_maint_service = Arc::new(DataArchiveService::new(
        Arc::new(StorageMaintenanceCoordinator::with_primary_storage(
            Arc::new(TestMaintenanceHook {
                lock: Arc::new(tokio::sync::RwLock::new(())),
                fail: true,
            }),
        )),
        Arc::new(DataArchiveJobRegistry::new()),
        tokio::runtime::Handle::current(),
        Arc::new(build_file_archive_executor(Arc::clone(&library))),
        gateway.clone(),
        Arc::new(NoopReconciler),
    ));
    let prewrite_job_id = failing_maint_service.start_export().expect("start_export");
    wait_terminal(
        failing_maint_service.clone(),
        prewrite_job_id,
        DATA_ARCHIVE_STATE_FAILED,
    )
    .await;
    assert_eq!(
        std::fs::read(&existing_output).unwrap(),
        b"precious-preexisting-archive",
        "prepare_archive failure must not delete pre-existing file"
    );

    // 2. `start_user_backup_export` + `cancel(&job_id)` mid-flight against real ZIP streaming:
    //    transitions to cancelled, deletes partial ZIP via `PartialArchiveFileGuard`, and releases
    //    the maintenance guard.
    let cancel_output = temp.path().join("cancel-mid-flight.zip");
    *gateway.output_path.lock().unwrap() = cancel_output.clone();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let cancel_observed = Arc::new(AtomicBool::new(false));
    let pausing_service = Arc::new(DataArchiveService::new(
        Arc::new(StorageMaintenanceCoordinator::with_primary_storage(
            ok_hook.clone(),
        )),
        Arc::new(DataArchiveJobRegistry::new()),
        tokio::runtime::Handle::current(),
        Arc::new(PausingExportExecutor {
            inner: build_file_archive_executor(Arc::clone(&library)),
            writing_started: Mutex::new(Some(started_tx)),
            release: Mutex::new(Some(release_rx)),
            observed_cancelled: Arc::clone(&cancel_observed),
        }),
        gateway.clone(),
        Arc::new(NoopReconciler),
    ));

    let job_id = pausing_service
        .start_user_backup_export("default-user".to_string(), false)
        .expect("start cancellable user backup");
    tokio::time::timeout(Duration::from_secs(5), started_rx)
        .await
        .expect("real streaming backup must reach zipping stage")
        .expect("started signal");
    assert!(
        cancel_output.exists(),
        "real partial ZIP must exist on disk while writing"
    );
    assert!(
        ok_hook.lock.try_read().is_err(),
        "maintenance lock must be held while streaming"
    );
    let running_status = pausing_service.get_status(&job_id).expect("running status");
    assert_eq!(running_status.state, DATA_ARCHIVE_STATE_RUNNING);
    assert_eq!(running_status.stage, "zipping");
    assert!(running_status.progress_percent > 3.0);

    pausing_service.cancel(&job_id).expect("cancel job");
    release_tx.send(()).expect("release pausing executor");
    wait_terminal(
        pausing_service.clone(),
        job_id,
        DATA_ARCHIVE_STATE_CANCELLED,
    )
    .await;
    assert!(cancel_observed.load(Ordering::Acquire));
    assert!(
        !cancel_output.exists(),
        "partial ZIP must be removed after mid-flight cancel"
    );
    assert!(
        ok_hook.lock.try_read().is_ok(),
        "maintenance lock must be released after mid-flight cancel"
    );

    // 3. Dropping `export_user_backup` future mid-flight triggers real cancellation inside the
    //    streaming archive writer, removes the partial ZIP, and releases the maintenance lock.
    let drop_output = temp.path().join("drop-mid-flight.zip");
    *gateway.output_path.lock().unwrap() = drop_output.clone();
    let (drop_started_tx, drop_started_rx) = tokio::sync::oneshot::channel();
    let (drop_release_tx, drop_release_rx) = std::sync::mpsc::channel();
    let drop_observed = Arc::new(AtomicBool::new(false));
    let drop_service = DataArchiveService::new(
        Arc::new(StorageMaintenanceCoordinator::with_primary_storage(
            ok_hook.clone(),
        )),
        Arc::new(DataArchiveJobRegistry::new()),
        tokio::runtime::Handle::current(),
        Arc::new(PausingExportExecutor {
            inner: build_file_archive_executor(Arc::clone(&library)),
            writing_started: Mutex::new(Some(drop_started_tx)),
            release: Mutex::new(Some(drop_release_rx)),
            observed_cancelled: Arc::clone(&drop_observed),
        }),
        gateway.clone(),
        Arc::new(NoopReconciler),
    );

    {
        let export_fut = drop_service.export_user_backup("default-user".to_string(), false);
        tokio::pin!(export_fut);
        tokio::select! {
            res = &mut export_fut => panic!("export unexpectedly finished before drop: {res:?}"),
            started = tokio::time::timeout(Duration::from_secs(5), drop_started_rx) => {
                started
                    .expect("real streaming backup must reach zipping stage")
                    .expect("started signal");
            }
        }
        assert!(
            drop_output.exists(),
            "real partial ZIP must exist on disk before future drop"
        );
        assert!(ok_hook.lock.try_read().is_err());
        // Dropping `export_fut` triggers `CancelJobOnDrop`.
    }

    drop_release_tx
        .send(())
        .expect("release dropped pausing executor");

    let _lock = tokio::time::timeout(Duration::from_secs(5), ok_hook.lock.read())
        .await
        .expect("dropped export_user_backup did not abort and release lock promptly");
    drop(_lock);
    assert!(
        drop_observed.load(Ordering::Acquire),
        "dropping export_user_backup future must trigger is_cancelled() == true in executor"
    );
    assert!(
        !drop_output.exists(),
        "partial ZIP must be removed when export_user_backup future is dropped"
    );

    // 4. Late `cancel(&job_id)` AFTER `start_user_backup_export` completes must never revoke
    //    `COMPLETED + AVAILABLE` or delete the delivered ZIP artifact.
    let completed_output = temp.path().join("completed-late-cancel.zip");
    *gateway.output_path.lock().unwrap() = completed_output.clone();
    let completed_job_id = service
        .start_user_backup_export("default-user".to_string(), false)
        .expect("start completing user backup export");
    wait_terminal(
        service.clone(),
        completed_job_id.clone(),
        DATA_ARCHIVE_STATE_COMPLETED,
    )
    .await;
    service
        .cancel(&completed_job_id)
        .expect("late cancel on completed job is a no-op");
    let after_late_cancel = service
        .get_status(&completed_job_id)
        .expect("completed job status");
    assert_eq!(after_late_cancel.state, DATA_ARCHIVE_STATE_COMPLETED);
    assert_eq!(
        after_late_cancel
            .result
            .as_ref()
            .and_then(|r| r.artifact_state.as_deref()),
        Some(DATA_ARCHIVE_ARTIFACT_AVAILABLE)
    );
    assert!(
        completed_output.exists(),
        "late cancel must not remove completed ZIP"
    );
    let claimed = service
        .claim_export_artifact(&completed_job_id)
        .expect("claim after late cancel");
    assert_eq!(claimed.archive_path, completed_output);
    service
        .finish_export_delivery(&completed_job_id)
        .expect("finish delivery");

    // 5. `discard_export_job` on a real completed user backup deletes its unclaimed ZIP on disk
    //    and drops it from `protected_export_artifact_paths()` without affecting another completed
    //    backup's ZIP.
    let kept_output = temp.path().join("kept-completed-backup.zip");
    *gateway.output_path.lock().unwrap() = kept_output.clone();
    let kept_job_id = service
        .start_user_backup_export("default-user".to_string(), false)
        .expect("start kept user backup export");
    wait_terminal(
        service.clone(),
        kept_job_id.clone(),
        DATA_ARCHIVE_STATE_COMPLETED,
    )
    .await;

    let discarded_output = temp.path().join("discarded-completed-backup.zip");
    *gateway.output_path.lock().unwrap() = discarded_output.clone();
    let discarded_job_id = service
        .start_user_backup_export("default-user".to_string(), false)
        .expect("start discarded user backup export");
    wait_terminal(
        service.clone(),
        discarded_job_id.clone(),
        DATA_ARCHIVE_STATE_COMPLETED,
    )
    .await;
    assert!(kept_output.exists());
    assert!(discarded_output.exists());

    service
        .discard_export_job(&discarded_job_id)
        .expect("discard completed user backup export");

    assert!(
        !discarded_output.exists(),
        "discard_export_job must delete the discarded job's unclaimed ZIP on disk"
    );
    assert!(
        kept_output.exists(),
        "discard_export_job must not delete another completed backup's ZIP"
    );
    let discarded_status = service
        .get_status(&discarded_job_id)
        .expect("discarded job status");
    assert_eq!(discarded_status.state, DATA_ARCHIVE_STATE_COMPLETED);
    assert_eq!(
        discarded_status
            .result
            .as_ref()
            .and_then(|r| r.artifact_state.as_deref()),
        Some(DATA_ARCHIVE_ARTIFACT_DISPOSED)
    );
    assert!(service.claim_export_artifact(&discarded_job_id).is_err());

    // Starting another backup passes `jobs.protected_export_artifact_paths()` to the gateway:
    // wait for completion (prepare runs asynchronously in the export task), then verify the
    // discarded path was dropped while the other completed backup remains protected.
    let probe_output = temp.path().join("probe-after-discard.zip");
    *gateway.output_path.lock().unwrap() = probe_output.clone();
    let probe_job_id = service
        .start_user_backup_export("default-user".to_string(), false)
        .expect("start probe user backup export");
    wait_terminal(
        service.clone(),
        probe_job_id.clone(),
        DATA_ARCHIVE_STATE_COMPLETED,
    )
    .await;
    let observed_protected = gateway.last_protected_paths.lock().unwrap().clone();
    assert!(
        observed_protected.contains(&kept_output),
        "other completed backup must remain in protected_export_artifact_paths(): {observed_protected:?}"
    );
    assert!(
        !observed_protected.contains(&discarded_output),
        "discarded backup must be removed from protected_export_artifact_paths(): {observed_protected:?}"
    );
    service
        .discard_export_job(&probe_job_id)
        .expect("clean up probe backup");
    assert!(!probe_output.exists());

    let kept_claimed = service
        .claim_export_artifact(&kept_job_id)
        .expect("kept backup must remain claimable");
    assert_eq!(kept_claimed.archive_path, kept_output);
    assert!(kept_output.exists());
    service
        .finish_export_delivery(&kept_job_id)
        .expect("finish kept backup delivery");
}
