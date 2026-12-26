use std::sync::Arc;

use uuid::Uuid;

use crate::dto::data_archive_dto::UserBackupArchiveResult;
use tt_domain::errors::DomainError;

use super::{
    CompletedExportArchive, DataArchiveFileGateway, DataArchiveJobHandle, DataArchiveService,
    RegistryRetention, run_blocking,
};

struct CancelJobOnDrop {
    job_id: String,
    job: Arc<DataArchiveJobHandle>,
    files: Arc<dyn DataArchiveFileGateway>,
    armed: bool,
}

impl CancelJobOnDrop {
    fn new(
        job_id: String,
        job: Arc<DataArchiveJobHandle>,
        files: Arc<dyn DataArchiveFileGateway>,
    ) -> Self {
        Self {
            job_id,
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
        if let Ok(Some(completed_path)) = self.job.discard_export_or_cancel(&self.job_id)
            && let Err(error) = self.files.cleanup_export(&completed_path)
            && !matches!(error, DomainError::NotFound(_))
        {
            tracing::warn!(
                job_id = %self.job_id,
                path = %completed_path.display(),
                error = %error,
                "Failed to remove completed export archive after dropped backup future"
            );
        }
    }
}

impl DataArchiveService {
    /// Removes the artifact from the available set before opening a native dialog.
    pub fn claim_export_artifact(
        &self,
        job_id: &str,
    ) -> Result<CompletedExportArchive, DomainError> {
        self.jobs.get(job_id)?.claim_export_artifact(job_id)
    }

    /// Delivery consumes an artifact on success, cancellation, and failure alike.
    pub fn finish_export_delivery(&self, job_id: &str) -> Result<(), DomainError> {
        self.jobs.get(job_id)?.mark_export_artifact_disposed()?;
        self.jobs.prune_evictable_terminal_jobs();
        Ok(())
    }

    /// Cancels an active export job or disposes and cleans up an unclaimed completed export.
    pub fn discard_export_job(&self, job_id: &str) -> Result<(), DomainError> {
        let job = self.jobs.get(job_id)?;
        let cleanup_result = if let Some(completed_path) = job.discard_export_or_cancel(job_id)? {
            match self.files.cleanup_export(&completed_path) {
                Ok(()) | Err(DomainError::NotFound(_)) => Ok(()),
                Err(error) => {
                    tracing::warn!(
                        job_id = %job_id,
                        path = %completed_path.display(),
                        error = %error,
                        "Failed to remove discarded export archive"
                    );
                    Err(error)
                }
            }
        } else {
            Ok(())
        };
        self.jobs.prune_evictable_terminal_jobs();
        cleanup_result
    }

    /// Synchronously performs the atomic discard/cancel state transition (never blocks on disk IO)
    /// and, if an unclaimed archive path was taken, schedules physical deletion on the service's
    /// blocking pool, returning an optional `JoinHandle<()>` for deterministic test awaiting.
    pub fn discard_export_job_nonblocking(
        &self,
        job_id: &str,
    ) -> Result<Option<tokio::task::JoinHandle<()>>, DomainError> {
        let job = self.jobs.get(job_id)?;
        let claimed = job.discard_export_or_cancel(job_id)?;
        self.jobs.prune_evictable_terminal_jobs();
        if let Some(completed_path) = claimed {
            let files = self.files.clone();
            let job_id = job_id.to_string();
            let handle = self.runtime.spawn_blocking(move || {
                if let Err(error) = files.cleanup_export(&completed_path)
                    && !matches!(error, DomainError::NotFound(_))
                {
                    tracing::warn!(
                        job_id = %job_id,
                        path = %completed_path.display(),
                        error = %error,
                        "Failed to remove discarded export archive in background cleanup"
                    );
                }
            });
            Ok(Some(handle))
        } else {
            Ok(None)
        }
    }

    /// Cancels all active export jobs and synchronously disposes and deletes all unclaimed
    /// completed export archives. Already-claimed in-flight deliveries and non-export jobs are
    /// left untouched. Idempotent across repeated calls (e.g., window destruction followed by
    /// process exit).
    pub fn shutdown_discard_exports(&self) {
        for (job_id, job) in self.jobs.export_job_entries() {
            match job.discard_export_or_cancel(&job_id) {
                Ok(Some(completed_path)) => {
                    if let Err(error) = self.files.cleanup_export(&completed_path)
                        && !matches!(error, DomainError::NotFound(_))
                    {
                        tracing::warn!(
                            job_id = %job_id,
                            path = %completed_path.display(),
                            error = %error,
                            "Failed to remove completed export archive during shutdown"
                        );
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(
                        job_id = %job_id,
                        error = %error,
                        "Failed to discard export job during shutdown"
                    );
                }
            }
        }
        self.jobs.prune_evictable_terminal_jobs();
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
        let spawned = self.spawn_user_backup_export_job(
            job_id.clone(),
            target,
            RegistryRetention::RemoveOnFinish,
        )?;
        let mut cancel_on_drop =
            CancelJobOnDrop::new(job_id, spawned.job.clone(), self.files.clone());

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
                Err(DomainError::InternalError(format!(
                    "User backup export task join error: {error}"
                )))
            }
        }
    }
}
