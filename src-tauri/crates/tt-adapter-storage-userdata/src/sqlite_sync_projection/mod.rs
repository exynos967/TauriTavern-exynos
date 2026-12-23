mod agent;
mod apply;
mod characters;
mod meta_cache;
mod project;
mod targets;
mod world_info;

#[cfg(test)]
mod tests;

use std::path::PathBuf;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::repositories::character_avatar_outbox::{
    reconcile_pending_character_avatars_blocking, with_consistent_character_avatars_blocking,
};
use tt_adapter_storage_core::sqlite::SqliteLibrary;
use tt_domain::errors::DomainError;
use tt_ports::sync::{
    SyncPrimaryStorageProjection, SyncProjectedEntry, SyncProjectedFile, SyncProjectedMutation,
};

/// Projects dataset-selected records out of `SqliteLibrary` as canonical sync files
/// and atomically applies incoming dataset-scoped mutations back into SQLite.
///
/// Both LAN Sync and TT-Sync share this adapter via `TauriTavernSyncWorkspace`, ensuring
/// selected datasets transfer cleanly while unselected datasets (such as `secrets.api_keys`)
/// are never projected, transmitted, or overwritten.
pub struct SqliteSyncProjection {
    library: Arc<SqliteLibrary>,
    characters_dir: Option<PathBuf>,
    session_handoff: Mutex<meta_cache::SessionHandoffCache>,
    #[cfg(test)]
    last_scan_stats: Mutex<meta_cache::ProjectionScanStats>,
    #[cfg(test)]
    handoff_hits: AtomicUsize,
}

impl SqliteSyncProjection {
    pub fn new(library: Arc<SqliteLibrary>) -> Self {
        Self {
            library,
            characters_dir: None,
            session_handoff: Mutex::new(meta_cache::SessionHandoffCache::default()),
            #[cfg(test)]
            last_scan_stats: Mutex::new(meta_cache::ProjectionScanStats::default()),
            #[cfg(test)]
            handoff_hits: AtomicUsize::new(0),
        }
    }

    pub fn with_characters_dir(mut self, dir: PathBuf) -> Self {
        self.characters_dir = Some(dir);
        self
    }

    #[cfg(test)]
    pub(crate) fn last_scan_cache_stats(&self) -> (usize, usize) {
        let stats = *self
            .last_scan_stats
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        (stats.hits, stats.misses)
    }

    #[cfg(test)]
    pub(crate) fn take_handoff_hits(&self) -> usize {
        self.handoff_hits.swap(0, Ordering::AcqRel)
    }
}

impl SyncPrimaryStorageProjection for SqliteSyncProjection {
    fn owns_sync_path(&self, relative_path: &str) -> bool {
        match targets::parse_sync_target(relative_path) {
            Some(targets::SyncTarget::Character { .. }) => self.characters_dir.is_some(),
            Some(_) => true,
            None => false,
        }
    }

    fn project_selected(
        &self,
        include_path: &(dyn Fn(&str) -> bool + Sync),
        holds_exclusive_lease: bool,
    ) -> Result<Vec<SyncProjectedFile>, DomainError> {
        let _read_lease =
            (!holds_exclusive_lease).then(|| self.library.acquire_read_lease_blocking());
        let characters_dir = self.characters_dir.as_deref();
        match characters_dir {
            Some(dir) => {
                with_consistent_character_avatars_blocking(&self.library, dir, None, || {
                    self.library.with_read(|conn| {
                        project::project_selected_conn(conn, characters_dir, include_path)
                    })
                })
            }
            None => self
                .library
                .with_read(|conn| project::project_selected_conn(conn, None, include_path)),
        }
    }

    fn scan_selected_metadata(
        &self,
        include_path: &(dyn Fn(&str) -> bool + Sync),
        holds_exclusive_lease: bool,
    ) -> Result<Vec<SyncProjectedEntry>, DomainError> {
        let _read_lease =
            (!holds_exclusive_lease).then(|| self.library.acquire_read_lease_blocking());
        let characters_dir = self.characters_dir.as_deref();
        // Sample `expected_mutation_epoch` AFTER outbox reconciliation so draining pending
        // avatar ops before `with_read` never causes the scan to abandon cache backfill.
        let (
            expected_mutation_epoch,
            (entries, cache_updates, scan_stats, handoff_entries, handoff_bytes),
        ) = match characters_dir {
            Some(dir) => {
                with_consistent_character_avatars_blocking(&self.library, dir, None, || {
                    let epoch = self.library.mutation_epoch();
                    let scan = self.library.with_read(|conn| {
                        project::scan_selected_metadata_conn(conn, characters_dir, include_path)
                    })?;
                    Ok((epoch, scan))
                })?
            }
            None => {
                let epoch = self.library.mutation_epoch();
                let scan = self.library.with_read(|conn| {
                    project::scan_selected_metadata_conn(conn, None, include_path)
                })?;
                (epoch, scan)
            }
        };
        #[cfg(test)]
        {
            *self
                .last_scan_stats
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = scan_stats;
        }
        #[cfg(not(test))]
        let _ = scan_stats;
        let post_epoch = meta_cache::persist_projection_cache_updates(
            &self.library,
            expected_mutation_epoch,
            &cache_updates,
        );
        // Publish bounded scan-to-upload handoff bytes stamped with `post_epoch` (which accounts
        // for our own cache backfill write incrementing `mutation_epoch` by 1) strictly when no
        // external SQLite mutation occurred since the read snapshot started.
        {
            let mut guard = self
                .session_handoff
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(post_epoch) = post_epoch
                && !handoff_entries.is_empty()
                && self.library.mutation_epoch() == post_epoch
            {
                guard.replace_for_epoch(post_epoch, handoff_entries, handoff_bytes);
            } else {
                guard.clear();
            }
        }
        Ok(entries)
    }

    fn read_projected_file(
        &self,
        relative_path: &str,
        holds_exclusive_lease: bool,
    ) -> Result<Option<SyncProjectedFile>, DomainError> {
        let _read_lease =
            (!holds_exclusive_lease).then(|| self.library.acquire_read_lease_blocking());
        let target = targets::parse_sync_target(relative_path);
        if let Some(targets::SyncTarget::Character { stem }) = target {
            let Some(dir) = self.characters_dir.as_deref() else {
                return Ok(None);
            };
            return with_consistent_character_avatars_blocking(&self.library, dir, None, || {
                // Fail-closed on symlinks/non-regular avatar paths identically to metadata scans.
                let disk_sig = characters::disk_avatar_stat_fingerprint(dir, stem)?;
                let current_epoch = self.library.mutation_epoch();
                let cached = self
                    .session_handoff
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take_if_valid(current_epoch, relative_path, Some(disk_sig.as_str()));
                if let Some(entry) = cached {
                    #[cfg(test)]
                    self.handoff_hits.fetch_add(1, Ordering::AcqRel);
                    return Ok(Some(SyncProjectedFile {
                        relative_path: relative_path.to_owned(),
                        bytes: entry.bytes,
                        modified_ms: entry.modified_ms,
                    }));
                }
                self.library.with_read(|conn| {
                    project::read_projected_file_conn(conn, Some(dir), relative_path)
                })
            });
        }
        let current_epoch = self.library.mutation_epoch();
        if let Some(entry) = self
            .session_handoff
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take_if_valid(current_epoch, relative_path, None)
        {
            #[cfg(test)]
            self.handoff_hits.fetch_add(1, Ordering::AcqRel);
            return Ok(Some(SyncProjectedFile {
                relative_path: relative_path.to_owned(),
                bytes: entry.bytes,
                modified_ms: entry.modified_ms,
            }));
        }
        self.library.with_read(|conn| {
            project::read_projected_file_conn(conn, self.characters_dir.as_deref(), relative_path)
        })
    }

    fn apply_mutations(
        &self,
        mutations: &[SyncProjectedMutation],
        holds_exclusive_lease: bool,
    ) -> Result<(), DomainError> {
        if mutations.is_empty() {
            return Ok(());
        }
        let _read_lease =
            (!holds_exclusive_lease).then(|| self.library.acquire_read_lease_blocking());

        let ordered_indices = targets::coalesce_sync_mutations(mutations);
        let characters_dir = self.characters_dir.as_deref();
        let apply_all = |tx: &tt_adapter_storage_core::sqlite::rusqlite::Transaction<'_>| {
            for &idx in &ordered_indices {
                match &mutations[idx] {
                    SyncProjectedMutation::Upsert {
                        relative_path,
                        bytes,
                        modified_ms,
                    } => apply::apply_upsert_in_tx(
                        tx,
                        characters_dir,
                        relative_path,
                        bytes,
                        *modified_ms as i64,
                    )?,
                    SyncProjectedMutation::UpsertStaged {
                        relative_path,
                        staged_path,
                        staged_reader,
                        modified_ms,
                    } => {
                        // Read strictly ONE staged file at a time (preferring the workspace-bound
                        // descriptor reader to avoid path-resolution TOCTOU) and drop its bytes at
                        // the end of this arm, keeping commit peak RAM O(single largest file).
                        let bytes = match staged_reader {
                            Some(reader) => reader.read_bytes()?,
                            None => read_unbound_staged_file_safely(staged_path, relative_path)?,
                        };
                        apply::apply_upsert_in_tx(
                            tx,
                            characters_dir,
                            relative_path,
                            &bytes,
                            *modified_ms as i64,
                        )?;
                    }
                    SyncProjectedMutation::Delete { relative_path } => {
                        apply::apply_delete_in_tx(tx, characters_dir, relative_path)?
                    }
                }
            }
            Ok(())
        };

        if ordered_indices.len() >= 4 {
            self.library.with_bulk_tx(apply_all)?;
        } else {
            self.library.with_tx(apply_all)?;
        }
        if let Some(dir) = characters_dir {
            reconcile_pending_character_avatars_blocking(&self.library, dir, None)?;
        }

        if let Err(error) = self.library.checkpoint_passive() {
            tracing::warn!(
                "Failed to passively checkpoint SQLite WAL after selective sync commit: {error}"
            );
        }
        self.finish_sync_session();
        Ok(())
    }

    fn finish_sync_session(&self) {
        self.session_handoff
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }
}

pub(super) fn non_negative_ms(value: i64) -> u64 {
    value.max(0) as u64
}

fn read_unbound_staged_file_safely(
    staged_path: &std::path::Path,
    relative_path: &str,
) -> Result<Vec<u8>, DomainError> {
    use std::io::Read as _;

    let meta = std::fs::symlink_metadata(staged_path).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to inspect staged sync payload {} for {relative_path}: {error}",
            staged_path.display()
        ))
    })?;
    if !meta.file_type().is_file() {
        return Err(DomainError::InvalidData(format!(
            "Refusing to apply non-regular staged sync payload {} for {relative_path}",
            staged_path.display()
        )));
    }
    let mut open_opts = std::fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // O_NOFOLLOW blocks symlink traversal; O_NONBLOCK prevents opening a swapped FIFO from
        // blocking indefinitely while holding SQLite write locks (P1-04).
        open_opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = open_opts.open(staged_path).map_err(|error| {
        #[cfg(unix)]
        if matches!(error.raw_os_error(), Some(libc::ELOOP) | Some(libc::EMLINK)) {
            return DomainError::InvalidData(format!(
                "Refusing to open symlink staged sync payload {} for {relative_path}: {error}",
                staged_path.display()
            ));
        }
        DomainError::InternalError(format!(
            "Failed to open staged sync payload {} for {relative_path}: {error}",
            staged_path.display()
        ))
    })?;
    let opened_meta = file.metadata().map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to stat opened staged sync payload {} for {relative_path}: {error}",
            staged_path.display()
        ))
    })?;
    if !opened_meta.file_type().is_file() {
        return Err(DomainError::InvalidData(format!(
            "Opened staged sync payload {} for {relative_path} is not a regular file",
            staged_path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if opened_meta.dev() != meta.dev() || opened_meta.ino() != meta.ino() {
            return Err(DomainError::InvalidData(format!(
                "Staged sync payload {} for {relative_path} changed identity during open",
                staged_path.display()
            )));
        }
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to read staged sync payload {} for {relative_path}: {error}",
            staged_path.display()
        ))
    })?;
    Ok(bytes)
}

pub(super) fn validate_utf8_json(path: &str, bytes: &[u8]) -> Result<String, DomainError> {
    let text = String::from_utf8(bytes.to_vec())
        .map_err(|e| DomainError::InvalidData(format!("Sync payload {path} is not UTF-8: {e}")))?;
    let _: serde::de::IgnoredAny = serde_json::from_str(&text).map_err(|e| {
        DomainError::InvalidData(format!("Invalid JSON in sync payload {path}: {e}"))
    })?;
    Ok(text)
}
