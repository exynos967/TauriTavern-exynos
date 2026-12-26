use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::infrastructure::persistence::data_archive_adapters::prepare_imported_user_data;
use tt_adapter_archive::{FileDataArchiveExecutor, ImportedStorageFinalizer, ImportedStoragePhase};
use tt_adapter_storage_core::sqlite::export::export_user_structured_files;
use tt_adapter_storage_core::sqlite::migration::{
    cleanup_migrated_files_strict, collect_existing_legacy_unverified_paths,
    validate_relative_cleanup_path,
};
use tt_adapter_storage_core::sqlite::{
    SqliteLibrary, merge_legacy_unverified_cleanup_paths_on_file, verify_sqlite_file_integrity,
};
use tt_adapter_storage_userdata::sqlite_migration::import_flat_directory_overlay;
use tt_adapter_storage_userdata::{
    SqliteAgentRepository, estimate_character_structured_bytes, export_character_structured_files,
};
use tt_application::services::data_archive_service::{DataArchiveJobRegistry, DataArchiveService};
use tt_application::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator;
use tt_domain::errors::DomainError;
use tt_ports::sync::DataChangeReconciler;

use super::super::HostEnvironment;

fn reject_conflicting_legacy_unverified_paths(
    data_root: &Path,
    normalized_root: &Path,
    existing_retained_paths: &[String],
) -> Result<(), DomainError> {
    for rel in existing_retained_paths {
        let safe_rel = validate_relative_cleanup_path(rel)?;
        let staged_target = normalized_root.join(&safe_rel);
        let ancestor_conflict = safe_rel.ancestors().skip(1).any(|ancestor| {
            !ancestor.as_os_str().is_empty()
                && normalized_root
                    .join(ancestor)
                    .symlink_metadata()
                    .is_ok_and(|meta| !meta.is_dir())
        });
        if staged_target.symlink_metadata().is_ok() || ancestor_conflict {
            return Err(DomainError::InvalidData(format!(
                "Refusing to import archive entry '{rel}' because '{}' is a retained unverified legacy file awaiting manual review",
                data_root.join(&safe_rel).display()
            )));
        }
    }
    Ok(())
}

pub(in crate::app) fn build_archive_storage_finalizer(
    import_lib: Arc<SqliteLibrary>,
) -> ImportedStorageFinalizer {
    Arc::new(move |data_root, phase| match phase {
        ImportedStoragePhase::PrepareOverlay {
            normalized_root,
            has_sqlite_db,
            imported_files,
        } => {
            let protected = if has_sqlite_db {
                // Keep `import_lib` connections closed so Windows can rename `library.db`.
                import_lib.read_legacy_unverified_cleanup_paths_detached()?
            } else {
                import_lib.reopen_and_verify()?;
                import_lib.legacy_unverified_cleanup_paths()?
            };
            let existing_retained =
                collect_existing_legacy_unverified_paths(data_root, &protected)?;
            reject_conflicting_legacy_unverified_paths(
                data_root,
                normalized_root,
                &existing_retained,
            )?;
            if has_sqlite_db {
                // Carry forward local retained-path protection and strip bloated Agent prompt
                // snapshots from the staged archive BEFORE the swap, so `ReopenAndVerify` never
                // writes while `import-state.json` exists and host markers never skip cleanup.
                let staged_db = normalized_root.join("_tauritavern").join("library.db");
                merge_legacy_unverified_cleanup_paths_on_file(&staged_db, &existing_retained)?;
                SqliteAgentRepository::strip_prompt_snapshots_in_dir(
                    &normalized_root
                        .join("_tauritavern")
                        .join("agent-workspaces"),
                )?;
                SqliteAgentRepository::strip_sqlite_run_prompt_snapshots_on_file(&staged_db)?;
                return Ok(());
            }
            // Consume legacy flat structured data strictly from the staged archive directory,
            // never scanning live `data_root` (preserving retained unverified legacy files).
            let (_report, migrated_files) =
                import_flat_directory_overlay(&import_lib, normalized_root)?;
            imported_files.store(migrated_files.len(), Ordering::SeqCst);
            cleanup_migrated_files_strict(normalized_root, &migrated_files)?;
            Ok(())
        }
        ImportedStoragePhase::ReopenAndVerify => import_lib.reopen_and_verify(),
        ImportedStoragePhase::CloseForRollback => import_lib.drop_all_connections_unverified(),
        ImportedStoragePhase::QuarantineWrites(reason) => {
            import_lib.quarantine_writes(reason);
            let _ = import_lib.drop_all_connections_unverified();
            Ok(())
        }
    })
}

pub(in crate::app) fn build_file_archive_executor(
    sqlite_library: Arc<SqliteLibrary>,
) -> FileDataArchiveExecutor {
    let export_lib = Arc::clone(&sqlite_library);
    FileDataArchiveExecutor {
        prepare_user_data: prepare_imported_user_data,
        read_personas: tt_adapter_media::persona_cards::read_personas,
        export_user_structured_files: Some(Arc::new(move |user_root, include_secrets, sink| {
            sink.ensure_not_cancelled()?;
            sink.add_estimated_bytes(estimate_character_structured_bytes(&export_lib)?);
            export_user_structured_files(
                &export_lib,
                user_root,
                include_secrets,
                tt_adapter_media::persona_cards::read_personas,
                sink,
            )?;
            export_character_structured_files(&export_lib, &user_root.join("characters"), sink)?;
            Ok(())
        })),
        validate_staged_sqlite: Some(Arc::new(verify_sqlite_file_integrity)),
        finalize_imported_storage: Some(build_archive_storage_finalizer(sqlite_library)),
    }
}

pub(super) fn build(
    environment: &HostEnvironment,
    sqlite_library: Arc<SqliteLibrary>,
    data_change_reconciler: Arc<dyn DataChangeReconciler>,
    storage_maintenance: Arc<StorageMaintenanceCoordinator>,
) -> Arc<DataArchiveService> {
    Arc::new(DataArchiveService::new(
        storage_maintenance,
        Arc::new(DataArchiveJobRegistry::new()),
        tokio::runtime::Handle::current(),
        Arc::new(build_file_archive_executor(sqlite_library)),
        environment.data_archive_file_gateway.clone(),
        data_change_reconciler,
    ))
}
