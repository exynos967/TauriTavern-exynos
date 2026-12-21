use async_trait::async_trait;
use tokio::sync::OwnedRwLockWriteGuard;
use tt_contracts::database::{DatabaseRequest, DatabaseResponse};
use tt_domain::errors::DomainError;

#[async_trait]
pub trait DatabaseBackend: Send + Sync {
    async fn execute(&self, request: DatabaseRequest) -> Result<DatabaseResponse, DomainError>;
}

/// Exclusive maintenance lease held across Archive/Sync file operations.
///
/// Holds both TriviumDB's maintenance lock and (when wired) the primary SQLite
/// library's maintenance lock so no concurrent query can reopen database files
/// while maintenance is active.
pub struct DatabaseMaintenanceGuard {
    _guards: Vec<OwnedRwLockWriteGuard<()>>,
}

impl DatabaseMaintenanceGuard {
    pub fn new(guards: Vec<OwnedRwLockWriteGuard<()>>) -> Self {
        Self { _guards: guards }
    }
}

/// Lifecycle hook executed under `DatabaseService` maintenance coordination so
/// primary SQLite storage (and sibling stores such as `RedbVectorStore`) checkpoint
/// or release file handles atomically alongside TriviumDB.
#[async_trait]
pub trait PrimaryStorageMaintenance: Send + Sync {
    async fn prepare_maintenance(
        &self,
        close_connections: bool,
        non_blocking: bool,
    ) -> Result<OwnedRwLockWriteGuard<()>, DomainError>;

    /// Acquires maintenance coordination for Sync transfers.
    ///
    /// Defaults to `prepare_maintenance(receiving, true)` for stores whose files are
    /// read or replaced directly on disk. Stores accessed strictly through SQLite
    /// selective projection can override this to acquire the exclusive maintenance lock
    /// without tearing down connections or forcing an upfront WAL truncate.
    async fn prepare_sync_maintenance(
        &self,
        receiving: bool,
    ) -> Result<OwnedRwLockWriteGuard<()>, DomainError> {
        self.prepare_maintenance(receiving, true).await
    }
}

/// Fixed sibling filenames inside `<data_root>/_tauritavern/` forming the
/// crash-recoverable two-phase publish protocol for `library.db` archive imports.
pub const SQLITE_IMPORT_CANDIDATE_FILE: &str = "library.db.import-candidate";
pub const SQLITE_IMPORT_PREVIOUS_FILE: &str = "library.db.import-prev";
pub const SQLITE_IMPORT_STATE_FILE: &str = "library.db.import-state.json";
/// Staging directory inside `<data_root>/_tauritavern/` holding atomically claimed
/// migrated flat files while their SHA-256 fingerprints are verified before deletion.
pub const SQLITE_CLEANUP_CLAIMS_DIR: &str = ".cleanup-claims";

/// Returns `true` for local-only two-phase SQLite archive publish/recovery files
/// under `<data_root>/_tauritavern/` that must never be exported into archives or
/// imported from external archives.
pub fn is_sqlite_import_recovery_file(file_name: &str) -> bool {
    matches!(
        file_name,
        SQLITE_IMPORT_CANDIDATE_FILE
            | SQLITE_IMPORT_PREVIOUS_FILE
            | SQLITE_IMPORT_STATE_FILE
            | "library.db.import-candidate-wal"
            | "library.db.import-candidate-shm"
            | "library.db.import-candidate-journal"
            | "library.db.import-prev-wal"
            | "library.db.import-prev-shm"
            | "library.db.import-prev-journal"
    )
}

/// Hold exclusive database access while Sync reads or replaces native files.
#[async_trait]
pub trait DatabaseFileAccess: Send + Sync {
    async fn prepare_sync(&self, receiving: bool) -> Result<DatabaseMaintenanceGuard, DomainError>;
}
