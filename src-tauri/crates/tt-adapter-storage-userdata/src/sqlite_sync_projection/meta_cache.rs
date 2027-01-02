use std::collections::HashMap;

use tt_adapter_storage_core::sqlite::migration::sha256_hex;
use tt_adapter_storage_core::sqlite::rusqlite::{Connection, params};
use tt_adapter_storage_core::sqlite::{SqliteLibrary, exec, map_sqlite_error, now_epoch_ms};
use tt_domain::errors::DomainError;

pub(super) const DOMAIN_WORLD_BOOK: &str = "world_book";
pub(super) const DOMAIN_PRESET: &str = "preset";
pub(super) const DOMAIN_CHAT_STATE: &str = "chat_state";
pub(super) const DOMAIN_CHARACTER: &str = "character";
pub(super) const DOMAIN_CHAT: &str = "chat";
pub(super) const DOMAIN_SETTINGS_CORE: &str = "settings_core";

const MAX_SESSION_HANDOFF_TOTAL_BYTES: usize = 32 * 1024 * 1024;
const MAX_SESSION_HANDOFF_ENTRY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug)]
pub(super) struct SessionHandoffEntry {
    pub(super) bytes: Vec<u8>,
    pub(super) modified_ms: u64,
}

/// Bounded one-shot scan-to-upload handoff buffer storing freshly-projected `.lrec.zst` payloads
/// computed during `scan_selected_metadata`, avoiding double serialization/compression when
/// `read_projected_file` immediately uploads the modified file.
///
/// Safety guarantees:
/// - Strictly gated by `mutation_epoch`: any SQLite write invalidates the entire buffer.
/// - Consumed via `remove()` on hit and cleared completely when the sync session finishes,
///   retaining 0 idle bytes between sync runs.
#[derive(Default)]
pub(super) struct SessionHandoffCache {
    epoch: u64,
    total_bytes: usize,
    entries: HashMap<String, SessionHandoffEntry>,
}

impl SessionHandoffCache {
    pub(super) fn replace_for_epoch(
        &mut self,
        epoch: u64,
        entries: HashMap<String, SessionHandoffEntry>,
        total_bytes: usize,
    ) {
        self.epoch = epoch;
        self.entries = entries;
        self.total_bytes = total_bytes;
    }

    pub(super) fn take_if_valid(
        &mut self,
        current_epoch: u64,
        relative_path: &str,
    ) -> Option<SessionHandoffEntry> {
        if self.entries.is_empty() {
            return None;
        }
        if self.epoch != current_epoch {
            self.clear();
            return None;
        }
        let entry = self.entries.remove(relative_path)?;
        self.total_bytes = self.total_bytes.saturating_sub(entry.bytes.len());
        Some(entry)
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
        self.epoch = 0;
    }
}

#[derive(Clone, Debug)]
pub(super) struct CachedProjectionEntry {
    pub(super) source_fingerprint: String,
    pub(super) projected_size: u64,
    pub(super) is_omitted: bool,
}

#[derive(Clone, Debug)]
pub(super) struct ProjectionCacheUpdate {
    pub(super) relative_path: String,
    pub(super) domain: &'static str,
    pub(super) scope_key: String,
    pub(super) source_fingerprint: String,
    pub(super) projected_size: u64,
    pub(super) projected_sha256: String,
    pub(super) is_omitted: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ProjectionScanStats {
    pub(super) hits: usize,
    pub(super) misses: usize,
}

/// Read-snapshot cache over SQLite's `sync_projection_meta_cache` table.
///
/// Safety guarantees:
/// - **Zero-drift correctness**: SQLite triggers purge rows on any table mutation, AND every
///   lookup requires an exact match against the live metadata `source_fingerprint`.
/// - **Zero write lock during read scan**: Misses are buffered in `pending_updates` and
///   persisted best-effort AFTER `with_read` releases its read connection.
pub(super) struct ProjectionScanCache {
    existing: HashMap<String, CachedProjectionEntry>,
    pending_updates: Vec<ProjectionCacheUpdate>,
    handoff_entries: HashMap<String, SessionHandoffEntry>,
    handoff_bytes: usize,
    hits: usize,
    misses: usize,
}

impl ProjectionScanCache {
    pub(super) fn load(conn: &Connection) -> Result<Self, DomainError> {
        let mut stmt = conn
            .prepare(
                "SELECT relative_path, source_fingerprint, projected_size, is_omitted
                 FROM sync_projection_meta_cache",
            )
            .map_err(|e| map_sqlite_error("Prepare load sync_projection_meta_cache", e))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })
            .map_err(|e| map_sqlite_error("Query load sync_projection_meta_cache", e))?;
        let mut existing = HashMap::new();
        for row in rows {
            let (relative_path, source_fingerprint, projected_size, is_omitted) =
                row.map_err(|e| map_sqlite_error("Read sync_projection_meta_cache row", e))?;
            existing.insert(
                relative_path,
                CachedProjectionEntry {
                    source_fingerprint,
                    projected_size: projected_size.max(0) as u64,
                    is_omitted: is_omitted != 0,
                },
            );
        }
        Ok(Self {
            existing,
            pending_updates: Vec::new(),
            handoff_entries: HashMap::new(),
            handoff_bytes: 0,
            hits: 0,
            misses: 0,
        })
    }

    /// Returns `Some(entry)` strictly when a cached row exists for `relative_path` AND its
    /// stored `source_fingerprint` matches `expected_fingerprint` byte-for-byte.
    pub(super) fn lookup(
        &mut self,
        relative_path: &str,
        expected_fingerprint: &str,
    ) -> Option<&CachedProjectionEntry> {
        let hit = self
            .existing
            .get(relative_path)
            .filter(|entry| entry.source_fingerprint == expected_fingerprint);
        if hit.is_some() {
            self.hits += 1;
        } else {
            self.misses += 1;
        }
        hit
    }

    pub(super) fn record_computed(
        &mut self,
        relative_path: String,
        domain: &'static str,
        scope_key: String,
        source_fingerprint: String,
        bytes: &[u8],
    ) {
        self.pending_updates.push(ProjectionCacheUpdate {
            relative_path,
            domain,
            scope_key,
            source_fingerprint,
            projected_size: bytes.len() as u64,
            projected_sha256: sha256_hex(bytes),
            is_omitted: false,
        });
    }

    /// Records a computed payload both in persistent `sync_projection_meta_cache` AND (when
    /// within bounded budget) in the one-shot scan-to-upload handoff map so the immediately
    /// following `read_projected_file` avoids re-serializing/re-compressing the record.
    pub(super) fn record_computed_with_handoff(
        &mut self,
        relative_path: String,
        domain: &'static str,
        scope_key: String,
        source_fingerprint: String,
        bytes: Vec<u8>,
        modified_ms: u64,
    ) {
        self.record_computed(
            relative_path.clone(),
            domain,
            scope_key,
            source_fingerprint,
            &bytes,
        );
        self.record_handoff_only(relative_path, bytes, modified_ms);
    }

    /// Stores a freshly computed `.lrec.zst` payload strictly in the transient scan-to-upload
    /// handoff buffer (for domains without persistent `sync_projection_meta_cache` triggers).
    pub(super) fn record_handoff_only(
        &mut self,
        relative_path: String,
        bytes: Vec<u8>,
        modified_ms: u64,
    ) {
        let len = bytes.len();
        if len <= MAX_SESSION_HANDOFF_ENTRY_BYTES
            && self.handoff_bytes.saturating_add(len) <= MAX_SESSION_HANDOFF_TOTAL_BYTES
        {
            self.handoff_bytes += len;
            self.handoff_entries
                .insert(relative_path, SessionHandoffEntry { bytes, modified_ms });
        }
    }

    pub(super) fn into_parts(
        self,
    ) -> (
        Vec<ProjectionCacheUpdate>,
        ProjectionScanStats,
        HashMap<String, SessionHandoffEntry>,
        usize,
    ) {
        (
            self.pending_updates,
            ProjectionScanStats {
                hits: self.hits,
                misses: self.misses,
            },
            self.handoff_entries,
            self.handoff_bytes,
        )
    }
}

/// Best-effort persistence of freshly computed projection metadata back to SQLite after the
/// read-only scan snapshot has closed.
pub(super) fn persist_projection_cache_updates(
    library: &SqliteLibrary,
    expected_mutation_epoch: u64,
    updates: &[ProjectionCacheUpdate],
) -> Option<u64> {
    if updates.is_empty() {
        return (library.mutation_epoch() == expected_mutation_epoch)
            .then_some(expected_mutation_epoch);
    }
    if library.mutation_epoch() != expected_mutation_epoch {
        return None;
    }
    let now = now_epoch_ms();
    let result = library.with_tx(|tx| {
        if library.mutation_epoch() != expected_mutation_epoch {
            return Ok(false);
        }
        for update in updates {
            exec(
                tx,
                "INSERT OR REPLACE INTO sync_projection_meta_cache (
                    relative_path, domain, scope_key, source_fingerprint,
                    projected_size, projected_sha256, is_omitted, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    update.relative_path,
                    update.domain,
                    update.scope_key,
                    update.source_fingerprint,
                    update.projected_size as i64,
                    update.projected_sha256,
                    i64::from(update.is_omitted),
                    now,
                ],
                "Persist sync_projection_meta_cache entry",
            )?;
        }
        Ok(true)
    });
    match result {
        Ok(true) => Some(expected_mutation_epoch.wrapping_add(1)),
        Ok(false) => None,
        Err(error) => {
            tracing::debug!(
                updates = updates.len(),
                "Skipped best-effort sync_projection_meta_cache backfill: {error}"
            );
            None
        }
    }
}
