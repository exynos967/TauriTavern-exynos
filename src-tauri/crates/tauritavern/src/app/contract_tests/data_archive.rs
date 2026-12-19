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
