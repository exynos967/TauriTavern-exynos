mod agent;
mod apply;
mod characters;
mod envelope;
mod key_codec;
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

use crate::repositories::character_avatar_outbox::reconcile_pending_character_avatars_blocking;
use tt_adapter_storage_core::sqlite::SqliteLibrary;
use tt_domain::errors::DomainError;
use tt_ports::sync::{
    SyncPrimaryStorageProjection, SyncProjectedEntry, SyncProjectedFile, SyncProjectedMutation,
};

#[allow(unused_imports)]
pub use envelope::{MAX_RECORD_COMPRESSED_BYTES, MAX_RECORD_UNCOMPRESSED_BYTES};

/// Native SQLite Record Pack sync layer (`LumenRecordSync`, exported as `SqliteSyncProjection`).
///
/// Projects dataset-selected records out of `SqliteLibrary` as Zstd-compressed binary LREC v1
/// envelopes under `_lumen/records/...` and atomically applies incoming dataset-scoped mutations
/// back into SQLite without touching unselected datasets (e.g. `secrets.api_keys`) or re-encoding
/// static disk PNGs under `default-user/characters/`.
pub struct SqliteSyncProjection {
    library: Arc<SqliteLibrary>,
    characters_dir: Option<PathBuf>,
    session_handoff: Mutex<meta_cache::SessionHandoffCache>,
    #[cfg(test)]
    last_scan_stats: Mutex<meta_cache::ProjectionScanStats>,
    #[cfg(test)]
    handoff_hits: AtomicUsize,
}

#[allow(dead_code)]
pub type LumenRecordSync = SqliteSyncProjection;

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

#[cfg(test)]
pub(crate) fn encode_character_sync_path(avatar: &str) -> String {
    key_codec::encode_record_path(targets::PREFIX_CHARACTERS, &[avatar])
}

impl SyncPrimaryStorageProjection for SqliteSyncProjection {
    fn owns_sync_path(&self, relative_path: &str) -> bool {
        if targets::is_reserved_lumen_records_path(relative_path) {
            return true;
        }
        match targets::parse_sync_target(relative_path) {
            Some(targets::SyncTarget::CharacterAvatarPng { .. }) => self.characters_dir.is_some(),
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
        if let Some(dir) = characters_dir {
            let _ = reconcile_pending_character_avatars_blocking(&self.library, dir, None)?;
        }
        self.library
            .with_read(|conn| project::project_selected_conn(conn, characters_dir, include_path))
    }

    fn scan_selected_metadata(
        &self,
        include_path: &(dyn Fn(&str) -> bool + Sync),
        holds_exclusive_lease: bool,
    ) -> Result<Vec<SyncProjectedEntry>, DomainError> {
        let _read_lease =
            (!holds_exclusive_lease).then(|| self.library.acquire_read_lease_blocking());
        // Drain pending local character avatar ops before sampling `mutation_epoch` so static
        // disk PNGs under `default-user/characters/` are consistent before scanning and without
        // invalidating cache backfill.
        let characters_dir = self.characters_dir.as_deref();
        if let Some(dir) = characters_dir {
            let _ = reconcile_pending_character_avatars_blocking(&self.library, dir, None)?;
        }
        let expected_mutation_epoch = self.library.mutation_epoch();
        let (entries, cache_updates, scan_stats, handoff_entries, handoff_bytes) =
            self.library.with_read(|conn| {
                project::scan_selected_metadata_conn(conn, characters_dir, include_path)
            })?;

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
        if target.is_none() && targets::is_reserved_lumen_records_path(relative_path) {
            return Err(DomainError::InvalidData(format!(
                "Invalid virtual record path: {relative_path}"
            )));
        }
        if let Some(targets::SyncTarget::CharacterAvatarPng { file_name, .. }) = target {
            let Some(dir) = self.characters_dir.as_deref() else {
                return Ok(None);
            };
            let _ = reconcile_pending_character_avatars_blocking(&self.library, dir, None)?;
            return characters::read_character_avatar_png_file(Some(dir), &file_name);
        }
        let current_epoch = self.library.mutation_epoch();
        if let Some(entry) = self
            .session_handoff
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take_if_valid(current_epoch, relative_path)
        {
            #[cfg(test)]
            self.handoff_hits.fetch_add(1, Ordering::AcqRel);
            return Ok(Some(SyncProjectedFile {
                relative_path: relative_path.to_owned(),
                bytes: entry.bytes,
                modified_ms: entry.modified_ms,
            }));
        }
        let characters_dir = self.characters_dir.as_deref();
        self.library.with_read(|conn| {
            project::read_projected_file_conn(conn, characters_dir, relative_path)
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

        // Fail closed up front on any malformed `_lumen/records/` path or unconfigured PNG target.
        for &idx in &ordered_indices {
            let rel = mutations[idx].relative_path();
            match targets::parse_sync_target(rel) {
                None if targets::is_reserved_lumen_records_path(rel) => {
                    return Err(DomainError::InvalidData(format!(
                        "Invalid virtual record path: {rel}"
                    )));
                }
                None => {
                    return Err(DomainError::InvalidData(format!(
                        "Unsupported SQLite sync mutation path: {rel}"
                    )));
                }
                Some(targets::SyncTarget::CharacterAvatarPng { .. })
                    if characters_dir.is_none() =>
                {
                    return Err(DomainError::InvalidData(format!(
                        "Cannot apply character avatar PNG sync path {rel} without characters_dir"
                    )));
                }
                Some(_) => {}
            }
        }

        let apply_all = |tx: &tt_adapter_storage_core::sqlite::rusqlite::Transaction<'_>| {
            let mut has_avatar_png_ops = false;

            for &idx in &ordered_indices {
                let mutation = &mutations[idx];
                let queued_avatar_op = match mutation {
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
                        )?
                    }
                    SyncProjectedMutation::Delete { relative_path } => {
                        apply::apply_delete_in_tx(tx, characters_dir, relative_path)?
                    }
                };
                has_avatar_png_ops |= queued_avatar_op;
            }
            Ok(has_avatar_png_ops)
        };

        let has_avatar_png_ops = if ordered_indices.len() >= 4 {
            self.library.with_bulk_tx(apply_all)?
        } else {
            self.library.with_tx(apply_all)?
        };

        // Publish queued pure PNG avatar writes/deletes strictly AFTER the SQLite transaction
        // commits, so any failed/corrupt LREC rolls back SQLite and leaves disk PNGs 100% untouched.
        if has_avatar_png_ops && let Some(dir) = characters_dir {
            let _ = reconcile_pending_character_avatars_blocking(&self.library, dir, None)?;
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
    read_unbound_staged_file_safely_with_limit(
        staged_path,
        relative_path,
        envelope::MAX_RECORD_COMPRESSED_BYTES as u64,
    )
}

pub(super) fn read_unbound_staged_file_safely_with_limit(
    staged_path: &std::path::Path,
    relative_path: &str,
    max_bytes: u64,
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
    if meta.len() > max_bytes {
        return Err(DomainError::InvalidData(format!(
            "Staged sync payload {} for {relative_path} size {} bytes exceeds maximum allowed size of {max_bytes} bytes",
            staged_path.display(),
            meta.len()
        )));
    }
    let mut open_opts = std::fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open_opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = open_opts.open(staged_path).map_err(|error| {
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
    if opened_meta.len() > max_bytes {
        return Err(DomainError::InvalidData(format!(
            "Staged sync payload {} for {relative_path} size {} bytes exceeds maximum allowed size of {max_bytes} bytes",
            staged_path.display(),
            opened_meta.len()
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
    let mut bytes = Vec::with_capacity(opened_meta.len() as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read staged sync payload {} for {relative_path}: {error}",
                staged_path.display()
            ))
        })?;
    if (bytes.len() as u64) > max_bytes {
        return Err(DomainError::InvalidData(format!(
            "Staged sync payload {} for {relative_path} exceeds maximum allowed size of {max_bytes} bytes",
            staged_path.display()
        )));
    }
    Ok(bytes)
}
