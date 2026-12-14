use std::path::Path;
use std::sync::Mutex;

use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::settings::revision::UserSettingsRevision;
use tt_ports::repositories::settings_repository::SettingsCommitResult;

use super::sections::{self, SectionFileStamps, StoredSections};
use super::{CachedStoredSections, FileSettingsRepository};
use crate::commit_stage::CommitStage;

impl FileSettingsRepository {
    pub async fn cleanup_orphaned_commit_staging(&self) {
        self.commit_sessions.cleanup_orphans().await;
    }
}

pub(super) fn load_or_read_stored_sections(
    root: &Path,
    cache: &Mutex<Option<CachedStoredSections>>,
) -> Result<(StoredSections, SectionFileStamps), DomainError> {
    let stamps = sections::read_section_stamps(root)?;
    if let Ok(guard) = cache.lock()
        && let Some(cached) = guard.as_ref()
        && cached.stamps == stamps
    {
        return Ok((cached.stored.clone(), stamps));
    }
    let stored = StoredSections::read(root)?;
    if let Ok(mut guard) = cache.lock() {
        *guard = Some(CachedStoredSections {
            stamps,
            stored: stored.clone(),
        });
    }
    Ok((stored, stamps))
}

pub(super) fn update_stored_sections_cache(
    root: &Path,
    cache: &Mutex<Option<CachedStoredSections>>,
    stored: StoredSections,
) {
    if let Ok(stamps) = sections::read_section_stamps(root)
        && let Ok(mut guard) = cache.lock()
    {
        *guard = Some(CachedStoredSections { stamps, stored });
    }
}

/// The service serializes saves and restores; conflict detection and publishing use the same snapshot.
pub(super) fn publish(
    root: &Path,
    stage: CommitStage,
    expected: Option<&UserSettingsRevision>,
    sections_cache: &Mutex<Option<CachedStoredSections>>,
) -> Result<SettingsCommitResult, DomainError> {
    let (stored, _) = load_or_read_stored_sections(root, sections_cache)?;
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
    let (result, updated) = sections::replace_user(root, settings, stored)?;
    update_stored_sections_cache(root, sections_cache, updated);
    Ok(result)
}
