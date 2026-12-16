use std::sync::Arc;

use crate::infrastructure::persistence::data_archive_adapters::prepare_imported_user_data;
use tt_adapter_archive::{FileDataArchiveExecutor, ImportedStoragePhase};
use tt_adapter_storage_core::sqlite::export::export_user_structured_files;
use tt_adapter_storage_core::sqlite::migration::cleanup_migrated_files_strict;
use tt_adapter_storage_core::sqlite::{SqliteLibrary, verify_sqlite_file_integrity};
use tt_adapter_storage_userdata::sqlite_migration::import_flat_directory_overlay;
use tt_application::services::data_archive_service::{DataArchiveJobRegistry, DataArchiveService};
use tt_application::services::database_service::DatabaseService;
use tt_ports::sync::DataChangeReconciler;

use super::super::HostEnvironment;

pub(super) fn build(
    environment: &HostEnvironment,
    sqlite_library: Arc<SqliteLibrary>,
    data_change_reconciler: Arc<dyn DataChangeReconciler>,
    database_service: Arc<DatabaseService>,
) -> Arc<DataArchiveService> {
    let export_lib = Arc::clone(&sqlite_library);
    let import_lib = Arc::clone(&sqlite_library);

    Arc::new(DataArchiveService::new(
        database_service,
        Arc::new(DataArchiveJobRegistry::new()),
        tokio::runtime::Handle::current(),
        Arc::new(FileDataArchiveExecutor {
            prepare_user_data: prepare_imported_user_data,
            read_personas: tt_adapter_media::persona_cards::read_personas,
            export_user_structured_files: Some(Arc::new(move |user_root, include_secrets| {
                export_user_structured_files(
                    &export_lib,
                    user_root,
                    include_secrets,
                    tt_adapter_media::persona_cards::read_personas,
                )
            })),
            validate_staged_sqlite: Some(Arc::new(verify_sqlite_file_integrity)),
            finalize_imported_storage: Some(Arc::new(move |data_root, phase| match phase {
                ImportedStoragePhase::ReopenAndVerify {
                    has_sqlite_db: true,
                } => import_lib.reopen_and_verify(),
                ImportedStoragePhase::ReopenAndVerify {
                    has_sqlite_db: false,
                } => {
                    import_lib.reopen_and_verify()?;
                    let (_report, migrated_files) =
                        import_flat_directory_overlay(&import_lib, data_root)?;
                    cleanup_migrated_files_strict(data_root, &migrated_files)?;
                    Ok(())
                }
                ImportedStoragePhase::CloseForRollback => {
                    import_lib.drop_all_connections_unverified()
                }
                ImportedStoragePhase::QuarantineWrites(reason) => {
                    import_lib.quarantine_writes(reason);
                    let _ = import_lib.drop_all_connections_unverified();
                    Ok(())
                }
            })),
        }),
        environment.data_archive_file_gateway.clone(),
        data_change_reconciler,
    ))
}
