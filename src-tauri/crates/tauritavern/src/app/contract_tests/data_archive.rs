use std::io::Write;

use crate::infrastructure::persistence::data_archive_adapters::prepare_imported_user_data;
use tt_adapter_archive::FileDataArchiveExecutor;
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
            .write_all(b"{\"chat_metadata\":{}}\n{\"name\":\"Alice\",\"is_user\":false,\"mes\":\"Hello from flat backup\"}\n")
            .unwrap();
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
        finalize_imported_storage: Some(Arc::new(move |d_root, has_sqlite_db| {
            if has_sqlite_db {
                import_lib.reopen_and_verify()
            } else {
                import_lib.reopen_and_verify()?;
                let (_report, migrated_files) = import_flat_directory_overlay(&import_lib, d_root)?;
                cleanup_migrated_files_strict(d_root, &migrated_files)?;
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
        names.contains(&"chats/Alice/chat1.jsonl".to_string()),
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
}
