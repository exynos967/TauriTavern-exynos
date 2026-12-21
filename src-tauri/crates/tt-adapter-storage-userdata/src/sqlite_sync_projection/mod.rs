mod agent;
mod apply;
mod project;
mod scripts;
mod targets;
mod world_info;

#[cfg(test)]
mod tests;

use std::sync::Arc;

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
}

impl SqliteSyncProjection {
    pub fn new(library: Arc<SqliteLibrary>) -> Self {
        Self { library }
    }
}

impl SyncPrimaryStorageProjection for SqliteSyncProjection {
    fn owns_sync_path(&self, relative_path: &str) -> bool {
        targets::parse_sync_target(relative_path).is_some()
    }

    fn project_selected(
        &self,
        include_path: &(dyn Fn(&str) -> bool + Sync),
        holds_exclusive_lease: bool,
    ) -> Result<Vec<SyncProjectedFile>, DomainError> {
        let _read_lease =
            (!holds_exclusive_lease).then(|| self.library.acquire_read_lease_blocking());
        self.library
            .with_read(|conn| project::project_selected_conn(conn, include_path))
    }

    fn scan_selected_metadata(
        &self,
        include_path: &(dyn Fn(&str) -> bool + Sync),
        holds_exclusive_lease: bool,
    ) -> Result<Vec<SyncProjectedEntry>, DomainError> {
        let _read_lease =
            (!holds_exclusive_lease).then(|| self.library.acquire_read_lease_blocking());
        self.library
            .with_read(|conn| project::scan_selected_metadata_conn(conn, include_path))
    }

    fn read_projected_file(
        &self,
        relative_path: &str,
        holds_exclusive_lease: bool,
    ) -> Result<Option<SyncProjectedFile>, DomainError> {
        let _read_lease =
            (!holds_exclusive_lease).then(|| self.library.acquire_read_lease_blocking());
        self.library
            .with_read(|conn| project::read_projected_file_conn(conn, relative_path))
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
        let apply_all = |tx: &tt_adapter_storage_core::sqlite::rusqlite::Transaction<'_>| {
            for &idx in &ordered_indices {
                match &mutations[idx] {
                    SyncProjectedMutation::Upsert {
                        relative_path,
                        bytes,
                        modified_ms,
                    } => apply::apply_upsert_in_tx(tx, relative_path, bytes, *modified_ms as i64)?,
                    SyncProjectedMutation::Delete { relative_path } => {
                        apply::apply_delete_in_tx(tx, relative_path)?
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

        if let Err(error) = self.library.checkpoint_passive() {
            tracing::warn!(
                "Failed to passively checkpoint SQLite WAL after selective sync commit: {error}"
            );
        }
        Ok(())
    }
}

pub(super) fn non_negative_ms(value: i64) -> u64 {
    value.max(0) as u64
}

pub(super) fn validate_utf8_json(path: &str, bytes: &[u8]) -> Result<String, DomainError> {
    let text = String::from_utf8(bytes.to_vec())
        .map_err(|e| DomainError::InvalidData(format!("Sync payload {path} is not UTF-8: {e}")))?;
    let _: serde::de::IgnoredAny = serde_json::from_str(&text).map_err(|e| {
        DomainError::InvalidData(format!("Invalid JSON in sync payload {path}: {e}"))
    })?;
    Ok(text)
}
