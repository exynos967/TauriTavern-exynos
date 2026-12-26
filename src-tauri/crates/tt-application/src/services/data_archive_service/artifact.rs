use std::sync::Arc;

use uuid::Uuid;

use crate::dto::data_archive_dto::{
    DATA_ARCHIVE_ARTIFACT_AVAILABLE, DATA_ARCHIVE_ARTIFACT_DISPOSED, DATA_ARCHIVE_KIND_EXPORT,
    DATA_ARCHIVE_STATE_COMPLETED, UserBackupArchiveResult,
};
use tt_domain::errors::DomainError;

use super::{
    CompletedExportArchive, DataArchiveFileGateway, DataArchiveJobHandle, DataArchiveService,
    run_blocking,
};

struct CancelJobOnDrop {
    job: Arc<DataArchiveJobHandle>,
    files: Arc<dyn DataArchiveFileGateway>,
    armed: bool,
}

impl CancelJobOnDrop {
    fn new(job: Arc<DataArchiveJobHandle>, files: Arc<dyn DataArchiveFileGateway>) -> Self {
        Self {
            job,
            files,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelJobOnDrop {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.job.request_cancel();
        // If the export finished and published `COMPLETED` right before the caller dropped the
        // future, claim and dispose the newly created artifact so neither the file nor its
        // protected registry path leaks.
        if let Ok(status) = self.job.snapshot()
            && status.state == DATA_ARCHIVE_STATE_COMPLETED
            && let Ok(Some(completed_path)) = self.job.claim_export_artifact_path()
        {
            let _ = self.job.mark_export_artifact_disposed();
            let _ = self.files.cleanup_export(&completed_path);
        }
    }
}

impl DataArchiveService {
    /// Removes the artifact from the available set before opening a native dialog.
    pub fn claim_export_artifact(
        &self,
        job_id: &str,
    ) -> Result<CompletedExportArchive, DomainError> {
        let job = self.jobs.get(job_id)?;
        let status = job.snapshot()?;
        if status.kind != DATA_ARCHIVE_KIND_EXPORT || status.state != DATA_ARCHIVE_STATE_COMPLETED {
            return Err(DomainError::InvalidData(format!(
                "Export job is not completed: {job_id}"
            )));
        }
        let result = status.result.ok_or_else(|| {
            DomainError::InvalidData(format!("Export job has no result: {job_id}"))
        })?;
        match result.artifact_state.as_deref() {
            Some(DATA_ARCHIVE_ARTIFACT_AVAILABLE) => {}
            Some(DATA_ARCHIVE_ARTIFACT_DISPOSED) => {
                return Err(DomainError::InvalidData(format!(
                    "Export archive has already been handled: {job_id}"
                )));
            }
            state => {
                return Err(DomainError::InvalidData(format!(
                    "Invalid export artifact state for {job_id}: {state:?}"
                )));
            }
        }
        let file_name = result.file_name.ok_or_else(|| {
            DomainError::InvalidData(format!("Export job has no file name: {job_id}"))
        })?;
        let archive_path = job.claim_export_artifact_path()?.ok_or_else(|| {
            DomainError::InvalidData(format!("Export archive is already being handled: {job_id}"))
        })?;
        Ok(CompletedExportArchive {
            archive_path,
            file_name,
        })
    }

    /// Delivery consumes an artifact on success, cancellation, and failure alike.
    pub fn finish_export_delivery(&self, job_id: &str) -> Result<(), DomainError> {
        self.jobs.get(job_id)?.mark_export_artifact_disposed()
    }

    pub async fn export_user_backup(
        &self,
        handle: String,
        include_secrets: bool,
    ) -> Result<UserBackupArchiveResult, DomainError> {
        let protected_paths = self.jobs.protected_export_artifact_paths()?;
        let files = self.files.clone();
        let target = run_blocking(
            self.runtime.clone(),
            "User backup preparation task join error",
            move || files.prepare_user_backup_archive(&handle, include_secrets, &protected_paths),
        )
        .await?;

        let job_id = Uuid::new_v4().simple().to_string();
        let spawned = self.spawn_user_backup_export_job(job_id, target)?;
        let mut cancel_on_drop = CancelJobOnDrop::new(spawned.job.clone(), self.files.clone());

        let result = spawned.task_handle.await;
        cancel_on_drop.disarm();

        match result {
            Ok(Ok(report)) => {
                let _ = spawned.job.mark_export_artifact_disposed();
                Ok(UserBackupArchiveResult {
                    file_name: report.file_name,
                    archive_path: report.archive_path.to_string_lossy().to_string(),
                })
            }
            Ok(Err(error)) => Err(error),
            Err(error) => {
                let _ = spawned
                    .job
                    .mark_failed(&format!("User backup export task join error: {error}"));
                let _ = spawned.job.clear_export_artifact_path();
                Err(DomainError::InternalError(format!(
                    "User backup export task join error: {error}"
                )))
            }
        }
    }
}
