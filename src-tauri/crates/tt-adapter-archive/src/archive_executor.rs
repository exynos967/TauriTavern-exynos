use std::path::Path;
use std::sync::Arc;

use tt_domain::errors::DomainError;
use tt_domain::models::data_archive::DataArchiveImportFailure;
use tt_ports::data_archive::{
    ArchiveExportExecutionReport, ArchiveImportExecutionReport, DataArchiveExecutor,
    ExportArchiveExecutionRequest, ImportArchiveExecutionRequest,
    UserBackupArchiveExecutionRequest,
};

use crate::data_archive::{
    run_export_data_archive, run_export_user_backup_archive, run_import_data_archive,
};

pub type StructuredUserBackupExporter =
    Arc<dyn Fn(&Path, bool) -> Result<Vec<(String, Vec<u8>)>, DomainError> + Send + Sync>;
pub type StagedSqliteValidator = Arc<dyn Fn(&Path) -> Result<(), DomainError> + Send + Sync>;
pub enum ImportedStoragePhase<'a> {
    /// Reopen and verify the live SQLite library (`has_sqlite_db == true`), or
    /// absorb overlaid legacy flat files into SQLite and remove verified copies (`false`).
    ReopenAndVerify { has_sqlite_db: bool },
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
    /// Optional post-overlay storage hook called while the maintenance lock is held:
    /// verifies replaced `library.db` (`has_sqlite_db == true`) or atomically imports
    /// legacy flat files into SQLite and removes shadow copies (`has_sqlite_db == false`).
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
        let structured_files = match &self.export_user_structured_files {
            Some(exporter) => Some(exporter(&request.user_root, request.include_secrets)?),
            None => None,
        };
        run_export_user_backup_archive(
            &request.user_root,
            &request.output_path,
            request.include_secrets,
            structured_files,
            report_progress,
            is_cancelled,
            self.read_personas,
        )?;

        Ok(())
    }
}
