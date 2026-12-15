pub mod export;
pub mod migration;
pub mod schema;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub use rusqlite;
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};
use tokio::sync::{OwnedRwLockWriteGuard, RwLock};
use tt_domain::errors::DomainError;

pub const LIBRARY_DB_RELATIVE_PATH: &str = "_tauritavern/library.db";
const MAX_READ_POOL: usize = 8;
const BUSY_TIMEOUT_MS: i64 = 5_000;

pub fn map_sqlite_error(context: &str, error: rusqlite::Error) -> DomainError {
    DomainError::InternalError(format!("{}: {}", context, error))
}

pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

pub fn library_db_path(data_root: &Path) -> PathBuf {
    data_root.join("_tauritavern").join("library.db")
}

pub fn sqlite_sidecar_paths(db_path: &Path) -> [PathBuf; 3] {
    let base = db_path.as_os_str();
    let mut wal = base.to_os_string();
    wal.push("-wal");
    let mut shm = base.to_os_string();
    shm.push("-shm");
    let mut journal = base.to_os_string();
    journal.push("-journal");
    [
        PathBuf::from(wal),
        PathBuf::from(shm),
        PathBuf::from(journal),
    ]
}

fn configure_writer_connection(conn: &Connection) -> Result<(), DomainError> {
    conn.execute_batch(&format!(
        "PRAGMA busy_timeout = {BUSY_TIMEOUT_MS};
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -16384;
         PRAGMA wal_autocheckpoint = 1000;"
    ))
    .map_err(|error| map_sqlite_error("Failed to configure SQLite writer PRAGMAs", error))
}

fn configure_reader_connection(conn: &Connection) -> Result<(), DomainError> {
    conn.execute_batch(&format!(
        "PRAGMA busy_timeout = {BUSY_TIMEOUT_MS};
         PRAGMA foreign_keys = ON;
         PRAGMA query_only = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -8192;"
    ))
    .map_err(|error| map_sqlite_error("Failed to configure SQLite reader PRAGMAs", error))
}

fn open_writer_connection(db_path: &Path) -> Result<Connection, DomainError> {
    if let Some(parent) = db_path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to create SQLite directory {}: {}",
                parent.display(),
                error
            ))
        })?;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let mut conn = Connection::open_with_flags(db_path, flags).map_err(|error| {
        map_sqlite_error(
            &format!("Failed to open SQLite library at {}", db_path.display()),
            error,
        )
    })?;
    configure_writer_connection(&conn)?;
    schema::apply_migrations(&mut conn)?;
    Ok(conn)
}

fn open_reader_connection(db_path: &Path) -> Result<Connection, DomainError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, flags).map_err(|error| {
        map_sqlite_error(
            &format!("Failed to open SQLite reader at {}", db_path.display()),
            error,
        )
    })?;
    configure_reader_connection(&conn)?;
    Ok(conn)
}

fn checkpoint_connection_truncate(conn: &Connection) -> Result<(), DomainError> {
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .map_err(|error| map_sqlite_error("Failed to checkpoint SQLite WAL", error))
}

fn remove_sidecar_files(db_path: &Path) {
    for sidecar in sqlite_sidecar_paths(db_path) {
        if sidecar.exists() {
            let _ = fs::remove_file(&sidecar);
        }
    }
}

/// Primary SQLite WAL storage engine shared by `tt-adapter-storage-core` and
/// `tt-adapter-storage-userdata`.
///
/// Concurrency model:
/// - Single serialized writer connection (`Mutex<Option<Connection>>`) eliminates
///   multi-writer `SQLITE_BUSY` contention.
/// - Bounded pool of `query_only` WAL reader connections (`Mutex<Vec<Connection>>`)
///   allows lock-free concurrent reads against writers.
/// - Async `maintenance: Arc<RwLock<()>>` coordinates exclusive snapshots and
///   connection shutdowns for Sync / Data Archive without leaking `rusqlite`
///   outside storage adapters.
pub struct SqliteLibrary {
    data_root: PathBuf,
    db_path: PathBuf,
    writer: Mutex<Option<Connection>>,
    readers: Mutex<Vec<Connection>>,
    maintenance: Arc<RwLock<()>>,
    reopen_epoch: AtomicU64,
}

impl std::fmt::Debug for SqliteLibrary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteLibrary")
            .field("db_path", &self.db_path)
            .field("reopen_epoch", &self.reopen_epoch.load(Ordering::Relaxed))
            .finish()
    }
}

impl SqliteLibrary {
    pub fn open(data_root: impl Into<PathBuf>) -> Result<Arc<Self>, DomainError> {
        let data_root = data_root.into();
        let db_path = library_db_path(&data_root);
        let writer = open_writer_connection(&db_path)?;
        Ok(Arc::new(Self {
            data_root,
            db_path,
            writer: Mutex::new(Some(writer)),
            readers: Mutex::new(Vec::with_capacity(MAX_READ_POOL)),
            maintenance: Arc::new(RwLock::new(())),
            reopen_epoch: AtomicU64::new(1),
        }))
    }

    pub fn data_root(&self) -> &Path {
        &self.data_root
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn reopen_epoch(&self) -> u64 {
        self.reopen_epoch.load(Ordering::Acquire)
    }

    fn ensure_writer_open(&self) -> Result<(), DomainError> {
        let mut guard = self
            .writer
            .lock()
            .map_err(|_| DomainError::InternalError("SQLite writer mutex poisoned".to_string()))?;
        if guard.is_none() {
            let conn = open_writer_connection(&self.db_path)?;
            *guard = Some(conn);
            self.reopen_epoch.fetch_add(1, Ordering::Release);
        }
        Ok(())
    }

    /// Executes a read-only closure on a pooled WAL reader connection.
    pub fn with_read<T, F>(&self, f: F) -> Result<T, DomainError>
    where
        F: FnOnce(&Connection) -> Result<T, DomainError>,
    {
        let conn = {
            let mut pool = self.readers.lock().map_err(|_| {
                DomainError::InternalError("SQLite reader pool mutex poisoned".to_string())
            })?;
            pool.pop()
        };

        let conn = match conn {
            Some(conn) => conn,
            None => {
                // Ensure DB file & schema exist before opening a READ_ONLY handle.
                self.ensure_writer_open()?;
                open_reader_connection(&self.db_path)?
            }
        };

        let result = f(&conn);

        if result.is_ok()
            && let Ok(mut pool) = self.readers.lock()
            && pool.len() < MAX_READ_POOL
        {
            pool.push(conn);
        }

        result
    }

    /// Executes a closure against the serialized writer connection.
    pub fn with_write<T, F>(&self, f: F) -> Result<T, DomainError>
    where
        F: FnOnce(&mut Connection) -> Result<T, DomainError>,
    {
        let mut guard = self
            .writer
            .lock()
            .map_err(|_| DomainError::InternalError("SQLite writer mutex poisoned".to_string()))?;
        if guard.is_none() {
            let conn = open_writer_connection(&self.db_path)?;
            *guard = Some(conn);
            self.reopen_epoch.fetch_add(1, Ordering::Release);
        }
        let conn = guard.as_mut().expect("writer connection initialized");
        f(conn)
    }

    /// Executes a closure inside an `IMMEDIATE` write transaction, rolling back
    /// automatically on error.
    pub fn with_tx<T, F>(&self, f: F) -> Result<T, DomainError>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, DomainError>,
    {
        self.with_write(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|error| map_sqlite_error("Failed to begin SQLite transaction", error))?;
            let value = f(&tx)?;
            tx.commit()
                .map_err(|error| map_sqlite_error("Failed to commit SQLite transaction", error))?;
            Ok(value)
        })
    }

    pub async fn read_async<T, F>(self: &Arc<Self>, f: F) -> Result<T, DomainError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, DomainError> + Send + 'static,
    {
        let _guard = self.maintenance.clone().read_owned().await;
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || this.with_read(f))
            .await
            .map_err(|error| {
                DomainError::InternalError(format!("SQLite read task failed: {}", error))
            })?
    }

    pub async fn write_async<T, F>(self: &Arc<Self>, f: F) -> Result<T, DomainError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, DomainError> + Send + 'static,
    {
        let _guard = self.maintenance.clone().read_owned().await;
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || this.with_write(f))
            .await
            .map_err(|error| {
                DomainError::InternalError(format!("SQLite write task failed: {}", error))
            })?
    }

    pub async fn tx_async<T, F>(self: &Arc<Self>, f: F) -> Result<T, DomainError>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>) -> Result<T, DomainError> + Send + 'static,
    {
        let _guard = self.maintenance.clone().read_owned().await;
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || this.with_tx(f))
            .await
            .map_err(|error| {
                DomainError::InternalError(format!("SQLite tx task failed: {}", error))
            })?
    }

    /// Reads a value from `schema_meta`.
    pub fn get_meta(&self, key: &str) -> Result<Option<String>, DomainError> {
        self.with_read(|conn| {
            let mut stmt = conn
                .prepare_cached("SELECT value FROM schema_meta WHERE key = ?1")
                .map_err(|error| map_sqlite_error("Failed to prepare schema_meta query", error))?;
            match stmt.query_row([key], |row| row.get::<_, String>(0)) {
                Ok(value) => Ok(Some(value)),
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(error) => Err(map_sqlite_error("Failed to read schema_meta", error)),
            }
        })
    }

    /// Writes a value into `schema_meta`.
    pub fn set_meta(&self, key: &str, value: &str) -> Result<(), DomainError> {
        self.with_write(|conn| {
            conn.execute(
                "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
                [key, value],
            )
            .map_err(|error| map_sqlite_error("Failed to write schema_meta", error))?;
            Ok(())
        })
    }

    /// Flushes all WAL frames back into `library.db` and truncates the WAL file.
    /// Optionally preserves the file's previous modification time (required for
    /// `PreferNewer` sync policies).
    pub fn checkpoint_truncate(&self, preserve_mtime: bool) -> Result<(), DomainError> {
        let original_mtime = if preserve_mtime {
            fs::metadata(&self.db_path)
                .ok()
                .and_then(|meta| meta.modified().ok())
        } else {
            None
        };

        self.with_write(|conn| checkpoint_connection_truncate(conn))?;

        if let Some(mtime) = original_mtime
            && let Ok(file) = fs::OpenOptions::new().write(true).open(&self.db_path)
        {
            let _ = file.set_modified(mtime);
        }
        Ok(())
    }

    /// Produces a standalone, consistent, compacted SQLite snapshot at `dest_path`
    /// via `VACUUM INTO`.
    pub fn vacuum_into_snapshot(&self, dest_path: &Path) -> Result<(), DomainError> {
        if let Some(parent) = dest_path.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to create snapshot parent directory {}: {}",
                    parent.display(),
                    error
                ))
            })?;
        }
        if dest_path.exists() {
            fs::remove_file(dest_path).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to clear existing snapshot file {}: {}",
                    dest_path.display(),
                    error
                ))
            })?;
        }
        let dest_str = dest_path.to_str().ok_or_else(|| {
            DomainError::InvalidData(format!(
                "Snapshot destination path is not valid UTF-8: {}",
                dest_path.display()
            ))
        })?;
        self.with_write(|conn| {
            conn.execute("VACUUM INTO ?1", [dest_str])
                .map_err(|error| map_sqlite_error("Failed to run VACUUM INTO snapshot", error))?;
            Ok(())
        })
    }

    /// Closes all pooled readers and the writer connection, checkpointing WAL
    /// and removing sidecar files so external maintenance (Archive/Sync) can
    /// safely replace `library.db` even on Windows.
    pub fn close_all_connections(&self) -> Result<(), DomainError> {
        {
            let mut pool = self.readers.lock().map_err(|_| {
                DomainError::InternalError("SQLite reader pool mutex poisoned".to_string())
            })?;
            pool.clear();
        }
        {
            let mut writer = self.writer.lock().map_err(|_| {
                DomainError::InternalError("SQLite writer mutex poisoned".to_string())
            })?;
            if let Some(conn) = writer.take() {
                let _ = checkpoint_connection_truncate(&conn);
                drop(conn);
            }
        }
        remove_sidecar_files(&self.db_path);
        self.reopen_epoch.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Reopens the writer connection and runs `PRAGMA quick_check` to validate
    /// database integrity (e.g. after Archive/Sync replacement).
    pub fn reopen_and_verify(&self) -> Result<(), DomainError> {
        self.with_write(|conn| {
            let status: String = conn
                .pragma_query_value(None, "quick_check", |row| row.get(0))
                .map_err(|error| map_sqlite_error("Failed to run SQLite quick_check", error))?;
            if status.eq_ignore_ascii_case("ok") {
                Ok(())
            } else {
                Err(DomainError::InvalidData(format!(
                    "SQLite integrity check failed: {}",
                    status
                )))
            }
        })
    }

    /// Acquires the exclusive maintenance write lock (waiting for in-flight
    /// reads/writes) and either closes all connections (`close = true`) or
    /// truncates the WAL (`close = false`).
    pub async fn prepare_maintenance_async(
        self: &Arc<Self>,
        close: bool,
        preserve_mtime: bool,
    ) -> Result<OwnedRwLockWriteGuard<()>, DomainError> {
        let guard = self.maintenance.clone().write_owned().await;
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            if close {
                this.close_all_connections()
            } else {
                this.checkpoint_truncate(preserve_mtime)
            }
        })
        .await
        .map_err(|error| {
            DomainError::InternalError(format!("SQLite maintenance task failed: {}", error))
        })??;
        Ok(guard)
    }

    /// Non-blocking maintenance lock acquisition for Sync (fail-fast if busy).
    pub async fn try_prepare_maintenance_async(
        self: &Arc<Self>,
        close: bool,
        preserve_mtime: bool,
    ) -> Result<OwnedRwLockWriteGuard<()>, DomainError> {
        let guard = self.maintenance.clone().try_write_owned().map_err(|_| {
            DomainError::InvalidData(
                "Library database is busy; try again after active operations finish".to_string(),
            )
        })?;
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            if close {
                this.close_all_connections()
            } else {
                this.checkpoint_truncate(preserve_mtime)
            }
        })
        .await
        .map_err(|error| {
            DomainError::InternalError(format!("SQLite maintenance task failed: {}", error))
        })??;
        Ok(guard)
    }
}

impl Drop for SqliteLibrary {
    fn drop(&mut self) {
        if let Ok(mut pool) = self.readers.lock() {
            pool.clear();
        }
        if let Ok(mut writer) = self.writer.lock()
            && let Some(conn) = writer.take()
        {
            let _ = checkpoint_connection_truncate(&conn);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_wal_database_with_fts5_and_enforces_schema_version() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite library");

        assert!(library.db_path().is_file());
        let journal_mode: String = library
            .with_read(|conn| {
                conn.pragma_query_value(None, "journal_mode", |row| row.get(0))
                    .map_err(|e| map_sqlite_error("read journal_mode", e))
            })
            .expect("read journal_mode");
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

        let foreign_keys: i64 = library
            .with_read(|conn| {
                conn.pragma_query_value(None, "foreign_keys", |row| row.get(0))
                    .map_err(|e| map_sqlite_error("read foreign_keys", e))
            })
            .expect("read foreign_keys");
        assert_eq!(foreign_keys, 1);

        assert_eq!(
            library
                .get_meta("schema_version")
                .expect("get schema_version"),
            Some(schema::SCHEMA_VERSION.to_string())
        );

        // Verify FTS5 trigram indexing and cascade delete triggers work end-to-end.
        let now = now_epoch_ms();
        library
            .with_tx(|tx| {
                tx.execute(
                    "INSERT INTO chats (kind, owner_key, file_name, header_raw, message_count, created_at_ms, updated_at_ms)
                     VALUES ('character', 'Alice', 'chat1', '{}', 1, ?1, ?1)",
                    [now],
                )
                .map_err(|e| map_sqlite_error("insert chat", e))?;
                let chat_id = tx.last_insert_rowid();
                tx.execute(
                    "INSERT INTO chat_messages (chat_id, msg_idx, role, name, mes, raw_json)
                     VALUES (?1, 0, 'assistant', 'Alice', '星辰大海与量子纠缠 hello world', '{}')",
                    rusqlite::params![chat_id],
                )
                .map_err(|e| map_sqlite_error("insert chat_message", e))?;
                Ok(())
            })
            .expect("insert chat and message");

        let matched: i64 = library
            .with_read(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM chat_messages_fts WHERE chat_messages_fts MATCH '\"星辰大海\"'",
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| map_sqlite_error("fts query", e))
            })
            .expect("fts query");
        assert_eq!(matched, 1);

        // Reject opening a database with a newer unknown schema version (fail-fast).
        library
            .with_write(|conn| {
                conn.pragma_update(None, "user_version", schema::SCHEMA_VERSION + 1)
                    .map_err(|e| map_sqlite_error("bump user_version", e))
            })
            .expect("bump user_version");
        library.close_all_connections().expect("close all");
        let reopen = SqliteLibrary::open(temp.path());
        assert!(matches!(reopen, Err(DomainError::InvalidData(_))));
    }

    #[test]
    fn vacuum_into_snapshot_and_close_reopen_verify_succeed() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let library = SqliteLibrary::open(temp.path()).expect("open library");
        library.set_meta("probe", "ok").expect("set meta");

        let snapshot_path = temp.path().join("snapshot.db");
        library
            .vacuum_into_snapshot(&snapshot_path)
            .expect("vacuum into snapshot");
        assert!(snapshot_path.is_file());

        library.close_all_connections().expect("close connections");
        for sidecar in sqlite_sidecar_paths(library.db_path()) {
            assert!(!sidecar.exists(), "sidecar {:?} should be removed", sidecar);
        }

        // Replace live DB with snapshot (Windows file handle release verification).
        fs::copy(&snapshot_path, library.db_path()).expect("replace db from snapshot");
        library.reopen_and_verify().expect("reopen and verify");
        assert_eq!(
            library.get_meta("probe").expect("read meta"),
            Some("ok".to_string())
        );
    }
}
