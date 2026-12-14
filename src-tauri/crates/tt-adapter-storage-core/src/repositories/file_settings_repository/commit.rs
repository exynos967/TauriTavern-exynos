use std::path::Path;

use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::settings::revision::UserSettingsRevision;
use tt_ports::repositories::settings_repository::SettingsCommitResult;

use super::FileSettingsRepository;
use super::sections::{self, StoredSections};
use crate::commit_stage::CommitStage;

impl FileSettingsRepository {
    pub async fn cleanup_orphaned_commit_staging(&self) {
        self.commit_sessions.cleanup_orphans().await;
    }
}

/// The service serializes saves and restores; conflict detection and publishing read actual on-disk section bytes.
pub(super) fn publish(
    root: &Path,
    stage: CommitStage,
    expected: Option<&UserSettingsRevision>,
) -> Result<SettingsCommitResult, DomainError> {
    let stored = StoredSections::read(root)?;
    if let Some(expected) = expected
        && &stored.revision() != expected
    {
        return Err(DomainError::Conflict(
            "Settings revision mismatch. Reload settings before saving again.".into(),
        ));
    }
    let text = stage.take_bytes_blocking()?;
    let settings = JsonDocument::parse(&text).map_err(|error| {
        DomainError::InvalidData(format!("Invalid settings replacement: {error}"))
    })?;
    drop(text);
    sections::replace_user(root, settings, stored)
}
