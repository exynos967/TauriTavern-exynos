use async_trait::async_trait;
use std::io::Write;
use std::path::{Path, PathBuf};

use tt_domain::errors::DomainError;
use tt_domain::models::data_archive::{DataArchiveImportFailure, DataArchiveLocalMutationSummary};

/// Streaming destination for SQLite-backed structured user backup entries.
///
/// Implemented by archive writers so storage adapters can stream entries (including
/// large chat JSONL histories and character PNG cards) directly into an active archive
/// with bounded memory, cooperative cancellation, and incremental progress without
/// introducing cross-adapter crate dependencies.
pub trait StructuredExportSink {
    fn ensure_not_cancelled(&self) -> Result<(), DomainError>;

    /// Adds a lightweight pre-stream byte estimate so byte-weighted progress stays smooth
    /// without pre-materializing structured entries. Call before writing entries.
    fn add_estimated_bytes(&mut self, _bytes: u64) {}

    fn write_entry(&mut self, rel_path: &str, bytes: &[u8]) -> Result<(), DomainError> {
        self.write_entry_with(rel_path, &mut |writer| {
            writer.write_all(bytes).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to write structured entry `{rel_path}`: {error}"
                ))
            })
        })
    }

    fn write_entry_with(
        &mut self,
        rel_path: &str,
        write_body: &mut dyn FnMut(&mut dyn Write) -> Result<(), DomainError>,
    ) -> Result<(), DomainError>;
}

pub struct ImportArchiveExecutionRequest {
    pub data_root: PathBuf,
    pub archive_path: PathBuf,
    pub workspace_root: PathBuf,
}

pub struct ExportArchiveExecutionRequest {
    pub data_root: PathBuf,
    pub output_path: PathBuf,
    pub file_name: String,
}

pub struct UserBackupArchiveExecutionRequest {
    pub user_root: PathBuf,
    pub output_path: PathBuf,
    pub include_secrets: bool,
}

pub struct UserBackupArchiveTarget {
    pub file_name: String,
    pub request: UserBackupArchiveExecutionRequest,
}

pub struct ArchiveImportExecutionReport {
    pub source_users: Vec<String>,
    pub target_user: String,
    pub local_applied: DataArchiveLocalMutationSummary,
}

pub struct ArchiveExportExecutionReport {
    pub file_name: String,
    pub archive_path: PathBuf,
}

pub trait DataArchiveExecutor: Send + Sync {
    fn import_full_data(
        &self,
        request: ImportArchiveExecutionRequest,
        report_progress: &mut dyn FnMut(&str, f32, &str),
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ArchiveImportExecutionReport, DataArchiveImportFailure>;

    fn export_full_data(
        &self,
        request: ExportArchiveExecutionRequest,
        report_progress: &mut dyn FnMut(&str, f32, &str),
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ArchiveExportExecutionReport, DomainError>;

    fn export_user_backup(
        &self,
        request: UserBackupArchiveExecutionRequest,
        report_progress: &mut dyn FnMut(&str, f32, &str),
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(), DomainError>;
}

#[async_trait]
pub trait DataArchiveFileGateway: Send + Sync {
    fn prepare_incoming_import_archive_path(&self) -> Result<PathBuf, DomainError>;
    fn prepare_import_archive(
        &self,
        archive_path: &Path,
        archive_is_temporary: bool,
        job_id: &str,
    ) -> Result<ImportArchiveExecutionRequest, DomainError>;
    fn prepare_export_archive(
        &self,
        job_id: &str,
        protected_paths: &[PathBuf],
    ) -> Result<ExportArchiveExecutionRequest, DomainError>;
    fn prepare_user_backup_archive(
        &self,
        handle: &str,
        include_secrets: bool,
        protected_paths: &[PathBuf],
    ) -> Result<UserBackupArchiveTarget, DomainError>;
    fn cleanup_directory(&self, path: &Path);
    fn cleanup_export(&self, archive_path: &Path) -> Result<(), DomainError>;
    async fn initialize_data_root(&self, data_root: &Path) -> Result<(), DomainError>;
}
