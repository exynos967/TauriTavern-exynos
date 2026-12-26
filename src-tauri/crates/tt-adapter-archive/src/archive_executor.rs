use std::path::Path;
use std::sync::Arc;

use tt_domain::errors::DomainError;
use tt_domain::models::data_archive::DataArchiveImportFailure;
use tt_ports::data_archive::{
    ArchiveExportExecutionReport, ArchiveImportExecutionReport, DataArchiveExecutor,
    ExportArchiveExecutionRequest, ImportArchiveExecutionRequest, StructuredExportSink,
    UserBackupArchiveExecutionRequest,
};

use crate::data_archive::{
    run_export_data_archive, run_export_user_backup_archive, run_import_data_archive,
};

pub type StructuredUserBackupExporter = Arc<
    dyn Fn(&Path, bool, &mut dyn StructuredExportSink) -> Result<(), DomainError> + Send + Sync,
>;
pub type StagedSqliteValidator = Arc<dyn Fn(&Path) -> Result<(), DomainError> + Send + Sync>;
pub enum ImportedStoragePhase<'a> {
    /// Inspect a staged `normalized_root` BEFORE `apply_overlay` mutates live `data_root`,
    /// rejecting any entry conflicting with a retained unverified legacy file on disk.
    ///
    /// When `has_sqlite_db == false`, imports structured flat files strictly from
    /// `normalized_root` into SQLite (never scanning live `data_root`), removes those
    /// verified staged copies from `normalized_root`, and stores the imported count in
    /// `imported_files`.
    PrepareOverlay {
        normalized_root: &'a Path,
        has_sqlite_db: bool,
        imported_files: &'a std::sync::atomic::AtomicUsize,
    },
    /// Reopen and verify the live SQLite library after a `library.db` swap or pre-swap abort.
    ReopenAndVerify,
    /// Release open handles to an uncommitted candidate database so rollback can
    /// swap `library.db.import-prev` back into place (required on Windows).
    CloseForRollback,
    /// Seal the live storage engine against any further writes or reopens after
    /// both commit-marker clearing and rollback failed.
    QuarantineWrites(&'a str),
}

pub type ImportedStorageFinalizer =
    Arc<dyn Fn(&Path, ImportedStoragePhase<'_>) -> Result<(), DomainError> + Send + Sync>;

pub struct FileDataArchiveExecutor {
    /// Runs on the staged user files and the target's; an error stops the import before the target changes.
    pub prepare_user_data: fn(&Path, &Path) -> Result<(), DomainError>,
    pub read_personas: fn(&Path) -> Result<tt_domain::models::persona::Personas, DomainError>,
    /// Optional thin export codec materializing SQLite-backed structured user files
    /// (`settings.json`, `chats/*.jsonl`, `group chats/*.jsonl`, `worlds/*.json`, etc.)
    /// into SillyTavern-compatible user backup archives.
    pub export_user_structured_files: Option<StructuredUserBackupExporter>,
    /// Optional standalone validator executed on a staged archive `library.db` BEFORE
    /// touching the live data directory (format, schema version, quick_check, core tables).
    pub validate_staged_sqlite: Option<StagedSqliteValidator>,
    /// Optional storage lifecycle hook called while the maintenance lock is held:
    /// validates staged `normalized_root` against retained legacy files (and imports
    /// legacy flat structured data strictly from `normalized_root` when `has_sqlite_db == false`)
    /// before `apply_overlay`, then verifies/reopens or rolls back/quarantines `library.db`.
    pub finalize_imported_storage: Option<ImportedStorageFinalizer>,
}

impl DataArchiveExecutor for FileDataArchiveExecutor {
    fn import_full_data(
        &self,
        request: ImportArchiveExecutionRequest,
        report_progress: &mut dyn FnMut(&str, f32, &str),
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ArchiveImportExecutionReport, DataArchiveImportFailure> {
        let result = run_import_data_archive(
            &request.data_root,
            &request.archive_path,
            &request.workspace_root,
            report_progress,
            is_cancelled,
            self.prepare_user_data,
            self.validate_staged_sqlite.as_deref(),
            self.finalize_imported_storage.as_deref(),
        )?;

        Ok(ArchiveImportExecutionReport {
            source_users: result.source_users,
            target_user: result.target_user,
            local_applied: result.local_applied,
        })
    }

    fn export_full_data(
        &self,
        request: ExportArchiveExecutionRequest,
        report_progress: &mut dyn FnMut(&str, f32, &str),
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ArchiveExportExecutionReport, DomainError> {
        let file_name = request.file_name;
        let result = run_export_data_archive(
            &request.data_root,
            &request.output_path,
            report_progress,
            is_cancelled,
            self.read_personas,
        )?;

        Ok(ArchiveExportExecutionReport {
            file_name,
            archive_path: result.archive_path,
        })
    }

    fn export_user_backup(
        &self,
        request: UserBackupArchiveExecutionRequest,
        report_progress: &mut dyn FnMut(&str, f32, &str),
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(), DomainError> {
        let mut stream_structured = self
            .export_user_structured_files
            .as_deref()
            .map(|exporter| {
                let user_root = request.user_root.as_path();
                let include_secrets = request.include_secrets;
                move |sink: &mut dyn StructuredExportSink| {
                    exporter(user_root, include_secrets, sink)
                }
            });
        run_export_user_backup_archive(
            &request.user_root,
            &request.output_path,
            request.include_secrets,
            stream_structured.as_mut().map(|callback| {
                callback as &mut dyn FnMut(&mut dyn StructuredExportSink) -> Result<(), DomainError>
            }),
            report_progress,
            is_cancelled,
            self.read_personas,
        )?;

        Ok(())
    }
}
