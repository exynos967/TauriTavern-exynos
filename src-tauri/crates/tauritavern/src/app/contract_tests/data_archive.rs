use std::io::Write;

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
    use std::sync::Arc;
    use tt_adapter_storage_core::sqlite::SqliteLibrary;
    use tt_adapter_storage_core::sqlite::export::export_user_structured_files;
    use tt_adapter_storage_core::sqlite::migration::cleanup_migrated_files_strict;
    use tt_adapter_storage_userdata::sqlite_migration::import_flat_directory_overlay;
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
    let export_lib = Arc::clone(&library);
    let import_lib = Arc::clone(&library);
    let executor = FileDataArchiveExecutor {
        prepare_user_data: prepare_imported_user_data,
        read_personas: tt_adapter_media::persona_cards::read_personas,
        export_user_structured_files: Some(Arc::new(move |u_root, include_secrets| {
            export_user_structured_files(
                &export_lib,
                u_root,
                include_secrets,
                tt_adapter_media::persona_cards::read_personas,
            )
        })),
        validate_staged_sqlite: Some(Arc::new(
            tt_adapter_storage_core::sqlite::verify_sqlite_file_integrity,
        )),
        finalize_imported_storage: Some(Arc::new(move |d_root, phase| match phase {
            ImportedStoragePhase::ReopenAndVerify {
                has_sqlite_db: true,
            } => import_lib.reopen_and_verify(),
            ImportedStoragePhase::ReopenAndVerify {
                has_sqlite_db: false,
            } => {
                import_lib.reopen_and_verify()?;
                let (_report, migrated_files) = import_flat_directory_overlay(&import_lib, d_root)?;
                cleanup_migrated_files_strict(d_root, &migrated_files)?;
                Ok(())
            }
            ImportedStoragePhase::CloseForRollback => import_lib.drop_all_connections_unverified(),
            ImportedStoragePhase::QuarantineWrites(reason) => {
                import_lib.quarantine_writes(reason);
                let _ = import_lib.drop_all_connections_unverified();
                Ok(())
            }
        })),
    };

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
    let restored_import_lib = Arc::clone(&restored_lib);
    let restore_executor = FileDataArchiveExecutor {
        prepare_user_data: prepare_imported_user_data,
        read_personas: tt_adapter_media::persona_cards::read_personas,
        export_user_structured_files: None,
        validate_staged_sqlite: Some(Arc::new(
            tt_adapter_storage_core::sqlite::verify_sqlite_file_integrity,
        )),
        finalize_imported_storage: Some(Arc::new(move |d_root, phase| match phase {
            ImportedStoragePhase::ReopenAndVerify {
                has_sqlite_db: false,
            } => {
                restored_import_lib.reopen_and_verify()?;
                let (_report, migrated_files) =
                    import_flat_directory_overlay(&restored_import_lib, d_root)?;
                cleanup_migrated_files_strict(d_root, &migrated_files)?;
                Ok(())
            }
            ImportedStoragePhase::CloseForRollback => {
                restored_import_lib.drop_all_connections_unverified()
            }
            ImportedStoragePhase::QuarantineWrites(reason) => {
                restored_import_lib.quarantine_writes(reason);
                let _ = restored_import_lib.drop_all_connections_unverified();
                Ok(())
            }
            ImportedStoragePhase::ReopenAndVerify {
                has_sqlite_db: true,
            } => panic!("expected legacy flat archive import"),
        })),
    };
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

    let make_executor = |lib: Arc<SqliteLibrary>| FileDataArchiveExecutor {
        prepare_user_data: prepare_imported_user_data,
        read_personas: tt_adapter_media::persona_cards::read_personas,
        export_user_structured_files: None,
        validate_staged_sqlite: Some(Arc::new(verify_sqlite_file_integrity)),
        finalize_imported_storage: Some(Arc::new(move |_d_root, phase| match phase {
            ImportedStoragePhase::ReopenAndVerify {
                has_sqlite_db: true,
            } => lib.reopen_and_verify(),
            ImportedStoragePhase::CloseForRollback => lib.drop_all_connections_unverified(),
            ImportedStoragePhase::QuarantineWrites(reason) => {
                lib.quarantine_writes(reason);
                let _ = lib.drop_all_connections_unverified();
                Ok(())
            }
            ImportedStoragePhase::ReopenAndVerify {
                has_sqlite_db: false,
            } => panic!("expected sqlite archive import"),
        })),
    };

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
            ImportedStoragePhase::ReopenAndVerify { .. } => {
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
            ImportedStoragePhase::ReopenAndVerify {
                has_sqlite_db: true,
            } => {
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
            ImportedStoragePhase::ReopenAndVerify {
                has_sqlite_db: false,
            } => panic!("expected sqlite archive"),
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
