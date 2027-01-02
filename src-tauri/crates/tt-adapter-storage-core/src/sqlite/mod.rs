pub mod export;
pub mod migration;
pub mod schema;
pub mod world_compiler_sql;
pub mod world_info_sql;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub use rusqlite;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Params, Row, Transaction, TransactionBehavior,
};
use tokio::sync::{OwnedRwLockWriteGuard, RwLock};
use tt_domain::errors::DomainError;
use tt_ports::database::{
    SQLITE_IMPORT_CANDIDATE_FILE, SQLITE_IMPORT_PREVIOUS_FILE, SQLITE_IMPORT_STATE_FILE,
};

pub const LIBRARY_DB_RELATIVE_PATH: &str = "_tauritavern/library.db";
/// Monotonic revision watermark key in `schema_meta` for `world_books`.
pub const WORLD_BOOKS_REVISION_WATERMARK_KEY: &str = "world_books_revision_watermark";
/// Monotonic revision watermark key in `schema_meta` for `presets`.
pub const PRESETS_REVISION_WATERMARK_KEY: &str = "presets_revision_watermark";
const MAX_READ_POOL: usize = 4;
const BUSY_TIMEOUT_MS: i64 = 5_000;
const DEFAULT_CACHE_SIZE_KIB: i64 = -8_192;
const READER_CACHE_SIZE_KIB: i64 = -2_048;
const BULK_MIGRATION_CACHE_SIZE_KIB: i64 = -65_536;
const DEFAULT_WAL_AUTOCHECKPOINT: i64 = 4_000;
const COMPACT_FREE_SPACE_MARGIN_BYTES: u64 = 64 * 1024 * 1024;
const AUTO_COMPACT_COOLDOWN_MS: u64 = 60_000;

pub fn map_sqlite_error(context: &str, error: rusqlite::Error) -> DomainError {
    DomainError::InternalError(format!("{}: {}", context, error))
}

pub fn query_optional<T>(
    conn: &Connection,
    sql: &str,
    params: impl Params,
    map: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    context: &str,
) -> Result<Option<T>, DomainError> {
    conn.query_row(sql, params, map)
        .optional()
        .map_err(|e| map_sqlite_error(context, e))
}

/// Only use for fixed SQL shapes. Runtime values belong in bound parameters.
pub fn query_vec<T>(
    conn: &Connection,
    sql: &str,
    params: impl Params,
    map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
    [prepare, query, read]: [&str; 3],
) -> Result<Vec<T>, DomainError> {
    let mut stmt = conn
        .prepare_cached(sql)
        .map_err(|e| map_sqlite_error(prepare, e))?;
    let rows = stmt
        .query_map(params, map)
        .map_err(|e| map_sqlite_error(query, e))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| map_sqlite_error(read, e))
}

pub fn exec(
    conn: &Connection,
    sql: &str,
    params: impl Params,
    context: &str,
) -> Result<usize, DomainError> {
    conn.execute(sql, params)
        .map_err(|e| map_sqlite_error(context, e))
}

pub fn exec_or_not_found(
    conn: &Connection,
    sql: &str,
    params: impl Params,
    context: &str,
    missing: impl FnOnce() -> String,
) -> Result<(), DomainError> {
    if exec(conn, sql, params, context)? == 0 {
        return Err(DomainError::NotFound(missing()));
    }
    Ok(())
}

pub fn set_meta_in_tx(
    conn: &Connection,
    key: &str,
    value: &str,
    context: &str,
) -> Result<(), DomainError> {
    exec(
        conn,
        "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
        [key, value],
        context,
    )?;
    Ok(())
}

fn read_revision_watermark_in_tx(
    tx: &Transaction<'_>,
    watermark_key: &str,
) -> Result<i64, DomainError> {
    let raw = read_meta_on_conn(tx, watermark_key)?;
    match raw {
        None => Ok(0),
        Some(value) => value
            .trim()
            .parse::<i64>()
            .map(|v| v.max(0))
            .map_err(|error| {
                DomainError::InvalidData(format!(
                    "Corrupt monotonic revision watermark `{watermark_key}` = `{value}`: {error}"
                ))
            }),
    }
}

/// Reads a monotonic revision watermark stored in `schema_meta`, advances it strictly
/// past both the stored watermark and `current_revision` inside the caller's active
/// `IMMEDIATE` write transaction, persists the new watermark, and returns it.
///
/// Prevents delete-and-recreate ABA revision reuse without altering table schemas.
pub fn next_monotonic_revision_in_tx(
    tx: &Transaction<'_>,
    watermark_key: &str,
    current_revision: i64,
) -> Result<i64, DomainError> {
    let watermark = read_revision_watermark_in_tx(tx, watermark_key)?;
    let next = watermark.max(current_revision.max(0)).saturating_add(1);
    set_meta_in_tx(
        tx,
        watermark_key,
        &next.to_string(),
        "Persist monotonic revision watermark",
    )?;
    Ok(next)
}

/// Ensures the stored monotonic revision watermark in `schema_meta` is at least
/// `floor_revision` inside the caller's active `IMMEDIATE` write transaction.
///
/// Called on delete paths so rows created before the watermark existed can never have
/// their historical revision reused after deletion and same-name recreation.
pub fn raise_revision_watermark_in_tx(
    tx: &Transaction<'_>,
    watermark_key: &str,
    floor_revision: i64,
) -> Result<i64, DomainError> {
    let watermark = read_revision_watermark_in_tx(tx, watermark_key)?;
    let next = watermark.max(floor_revision.max(0));
    if next > watermark {
        set_meta_in_tx(
            tx,
            watermark_key,
            &next.to_string(),
            "Raise monotonic revision watermark",
        )?;
    }
    Ok(next)
}

pub fn mark_migration_completed_in_tx(tx: &Transaction<'_>) -> Result<(), DomainError> {
    set_meta_in_tx(
        tx,
        migration::META_FLAT_MIGRATION_STATE,
        migration::MIGRATION_STATE_COMPLETED,
        "Record migration completion state",
    )?;
    exec(
        tx,
        "DELETE FROM schema_meta WHERE key = ?1",
        [migration::META_FLAT_MIGRATION_PENDING_CLEANUP],
        "Clear pending migration cleanup manifest",
    )?;
    Ok(())
}

pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn now_epoch_ms_u64() -> u64 {
    u64::try_from(now_epoch_ms()).unwrap_or(0)
}

#[cfg(unix)]
fn available_disk_space_bytes(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let target = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ if path.is_dir() => path,
        _ => Path::new("."),
    };
    let c_path = CString::new(target.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return None;
    }
    #[allow(clippy::unnecessary_cast)]
    let block_size = if stat.f_frsize > 0 {
        stat.f_frsize as u64
    } else {
        stat.f_bsize as u64
    };
    #[allow(clippy::unnecessary_cast)]
    Some((stat.f_bavail as u64).saturating_mul(block_size))
}

#[cfg(not(unix))]
fn available_disk_space_bytes(_path: &Path) -> Option<u64> {
    None
}

fn has_enough_disk_space_for_vacuum(total_bytes: u64, available_bytes: Option<u64>) -> bool {
    match available_bytes {
        Some(avail) => avail >= total_bytes.saturating_add(COMPACT_FREE_SPACE_MARGIN_BYTES),
        None => true,
    }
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

fn read_meta_on_conn(conn: &Connection, key: &str) -> Result<Option<String>, DomainError> {
    let mut stmt = conn
        .prepare_cached("SELECT value FROM schema_meta WHERE key = ?1")
        .map_err(|error| map_sqlite_error("Failed to prepare schema_meta query", error))?;
    match stmt.query_row([key], |row| row.get::<_, String>(0)) {
        Ok(value) => Ok(Some(value)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(error) => Err(map_sqlite_error("Failed to read schema_meta", error)),
    }
}

fn parse_legacy_unverified_cleanup_paths(raw: Option<String>) -> Result<Vec<String>, DomainError> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    serde_json::from_str(&raw).map_err(|e| {
        DomainError::InvalidData(format!("Invalid legacy unverified cleanup paths JSON: {e}"))
    })
}

fn configure_writer_connection(conn: &Connection) -> Result<(), DomainError> {
    conn.execute_batch(&format!(
        "PRAGMA busy_timeout = {BUSY_TIMEOUT_MS};
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = {DEFAULT_CACHE_SIZE_KIB};
         PRAGMA wal_autocheckpoint = {DEFAULT_WAL_AUTOCHECKPOINT};"
    ))
    .map_err(|error| map_sqlite_error("Failed to configure SQLite writer PRAGMAs", error))
}

fn configure_reader_connection(conn: &Connection) -> Result<(), DomainError> {
    conn.execute_batch(&format!(
        "PRAGMA busy_timeout = {BUSY_TIMEOUT_MS};
         PRAGMA foreign_keys = ON;
         PRAGMA query_only = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = {READER_CACHE_SIZE_KIB};"
    ))
    .map_err(|error| map_sqlite_error("Failed to configure SQLite reader PRAGMAs", error))
}

fn should_compact_after_migration(total_bytes: u64, reclaimable_bytes: u64) -> bool {
    const SMALL_DB_LIMIT: u64 = 64 * 1024 * 1024;
    const ABSOLUTE_RECLAIM_LIMIT: u64 = 128 * 1024 * 1024;
    reclaimable_bytes > 0
        && (total_bytes <= SMALL_DB_LIMIT
            || reclaimable_bytes >= ABSOLUTE_RECLAIM_LIMIT
            || (reclaimable_bytes >= SMALL_DB_LIMIT
                && reclaimable_bytes.saturating_mul(4) >= total_bytes))
}

fn read_compaction_metrics(conn: &Connection) -> Result<(u64, u64), DomainError> {
    let (page_size, page_count, freelist_count): (i64, i64, i64) = conn
        .query_row(
            "SELECT (SELECT page_size FROM pragma_page_size), (SELECT page_count FROM pragma_page_count), (SELECT freelist_count FROM pragma_freelist_count)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|error| map_sqlite_error("Read SQLite compaction metrics", error))?;
    let page_bytes = page_size.max(0) as u64;
    let total_bytes = page_bytes.saturating_mul(page_count.max(0) as u64);
    let reclaimable_bytes = page_bytes.saturating_mul(freelist_count.max(0) as u64);
    Ok((total_bytes, reclaimable_bytes))
}

fn run_compaction_on_writer_conn_with<F>(
    conn: &Connection,
    vacuum_op: F,
) -> Result<bool, DomainError>
where
    F: FnOnce(&Connection) -> Result<(), DomainError>,
{
    // Step 1: Verify WAL can be truncated before running VACUUM; if an active WAL reader
    // pins an older snapshot, skip without falsely claiming physical space was reclaimed.
    if let Err(error) = checkpoint_connection_truncate(conn) {
        if matches!(error, DomainError::InvalidData(_)) {
            tracing::info!(
                error = %error,
                "Skipped SQLite compaction because an active WAL reader blocked pre-VACUUM checkpoint truncation"
            );
            return Ok(false);
        }
        return Err(error);
    }

    // Step 2: Configure temporary compaction PRAGMAs and run VACUUM.
    let prep_result = conn
        .execute_batch(&format!(
            "PRAGMA temp_store = FILE; PRAGMA cache_size = {BULK_MIGRATION_CACHE_SIZE_KIB};"
        ))
        .map_err(|error| map_sqlite_error("Failed to configure SQLite compaction PRAGMAs", error));
    let vacuum_result = match prep_result {
        Ok(()) => vacuum_op(conn),
        Err(error) => Err(error),
    };

    // Step 3: Always restore normal writer PRAGMAs, even when VACUUM fails.
    let restore_result = conn.execute_batch(&format!(
        "PRAGMA temp_store = MEMORY; PRAGMA cache_size = {DEFAULT_CACHE_SIZE_KIB}; PRAGMA shrink_memory;"
    ));
    if let Err(error) = restore_result {
        tracing::warn!("Failed to restore SQLite connection PRAGMAs after compaction: {error}");
    }

    vacuum_result?;

    // Step 4: Verify post-VACUUM WAL truncation completed before reporting success.
    if let Err(error) = checkpoint_connection_truncate(conn) {
        if matches!(error, DomainError::InvalidData(_)) {
            tracing::warn!(
                error = %error,
                "SQLite VACUUM finished, but an active WAL reader blocked post-VACUUM checkpoint truncation"
            );
            return Ok(false);
        }
        return Err(error);
    }

    Ok(true)
}

fn run_compaction_on_writer_conn(conn: &Connection) -> Result<bool, DomainError> {
    run_compaction_on_writer_conn_with(conn, |c| {
        c.execute_batch("VACUUM;")
            .map_err(|error| map_sqlite_error("Failed to run SQLite VACUUM compaction", error))
    })
}

fn open_writer_connection(db_path: &Path) -> Result<Connection, DomainError> {
    open_writer_connection_with_progress(db_path, &|_| {})
}

fn open_writer_connection_with_progress(
    db_path: &Path,
    on_stage: &dyn Fn(&str),
) -> Result<Connection, DomainError> {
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
    let needs_vacuum = schema::apply_migrations(&mut conn, db_path, on_stage)?;
    if needs_vacuum {
        let (total_bytes, reclaimable_bytes) = read_compaction_metrics(&conn)?;
        if should_compact_after_migration(total_bytes, reclaimable_bytes) {
            let available_bytes = available_disk_space_bytes(db_path);
            if !has_enough_disk_space_for_vacuum(total_bytes, available_bytes) {
                tracing::warn!(
                    total_bytes,
                    reclaimable_bytes,
                    available_bytes = available_bytes.unwrap_or(0),
                    required_bytes = total_bytes.saturating_add(COMPACT_FREE_SPACE_MARGIN_BYTES),
                    "Skipped SQLite migration compaction due to insufficient free disk space"
                );
            } else {
                on_stage("migrating_compact");
                let started = std::time::Instant::now();
                match run_compaction_on_writer_conn(&conn) {
                    Ok(true) => tracing::info!(
                        total_bytes,
                        reclaimable_bytes,
                        elapsed_ms = started.elapsed().as_millis(),
                        "SQLite migration compaction completed"
                    ),
                    Ok(false) => tracing::info!(
                        total_bytes,
                        reclaimable_bytes,
                        elapsed_ms = started.elapsed().as_millis(),
                        "SQLite migration compaction skipped or WAL truncation incomplete due to active reader"
                    ),
                    Err(error) => tracing::warn!(
                        total_bytes,
                        reclaimable_bytes,
                        elapsed_ms = started.elapsed().as_millis(),
                        "Failed to compact SQLite database after schema upgrade: {error}"
                    ),
                }
            }
        } else {
            tracing::info!(
                total_bytes,
                reclaimable_bytes,
                "Skipped SQLite migration compaction; freelist pages will be reused"
            );
        }
    }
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

/// Merges still-existing local retained pre-fingerprint legacy cleanup paths directly
/// into a standalone staged `library.db` file BEFORE it is atomically swapped into place,
/// leaving a self-contained database file with no WAL/SHM sidecars.
pub fn merge_legacy_unverified_cleanup_paths_on_file(
    db_path: &Path,
    retained: &[String],
) -> Result<(), DomainError> {
    if retained.is_empty() {
        return Ok(());
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, flags).map_err(|error| {
        map_sqlite_error(
            &format!("Failed to open staged SQLite file {}", db_path.display()),
            error,
        )
    })?;
    let current = parse_legacy_unverified_cleanup_paths(read_meta_on_conn(
        &conn,
        migration::META_FLAT_MIGRATION_LEGACY_UNVERIFIED_CLEANUP,
    )?)?;
    let mut merged: std::collections::BTreeSet<String> = current.iter().cloned().collect();
    merged.extend(retained.iter().cloned());
    let merged_vec: Vec<String> = merged.into_iter().collect();
    if merged_vec != current {
        let json = serde_json::to_string(&merged_vec).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to serialize retained legacy cleanup paths: {error}"
            ))
        })?;
        // Switch staged candidate to rollback journal mode so the committed update lives
        // solely in the single `library.db` file with no sidecar left behind.
        conn.execute_batch("PRAGMA journal_mode = DELETE;")
            .map_err(|error| {
                map_sqlite_error("Failed to switch staged SQLite journal_mode", error)
            })?;
        conn.execute(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
            [
                migration::META_FLAT_MIGRATION_LEGACY_UNVERIFIED_CLEANUP,
                json.as_str(),
            ],
        )
        .map_err(|error| map_sqlite_error("Failed to update staged schema_meta", error))?;
    }
    conn.close().map_err(|(_, error)| {
        map_sqlite_error("Failed to close staged SQLite file after update", error)
    })?;
    for sidecar in sqlite_sidecar_paths(db_path) {
        if sidecar.exists() {
            let _ = fs::remove_file(sidecar);
        }
    }
    Ok(())
}

/// Validates that an on-disk SQLite file (e.g. a staged snapshot or archive
/// candidate) has a valid SQLite header, passes `PRAGMA quick_check`, and has a
/// compatible `user_version` (`<= SCHEMA_VERSION`).
pub fn verify_sqlite_file_integrity(db_path: &Path) -> Result<(), DomainError> {
    let mut header = [0u8; 16];
    let mut file = fs::File::open(db_path).map_err(|error| {
        DomainError::InvalidData(format!(
            "Failed to open SQLite file {}: {}",
            db_path.display(),
            error
        ))
    })?;
    use std::io::Read as _;
    file.read_exact(&mut header).map_err(|error| {
        DomainError::InvalidData(format!(
            "Invalid or truncated SQLite file {}: {}",
            db_path.display(),
            error
        ))
    })?;
    if &header != b"SQLite format 3\0" {
        return Err(DomainError::InvalidData(format!(
            "File is not a valid SQLite 3 database: {}",
            db_path.display()
        )));
    }
    drop(file);

    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, flags)
        .map_err(|error| map_sqlite_error("Failed to open staged SQLite file", error))?;
    let user_version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| map_sqlite_error("Failed to read staged SQLite user_version", error))?;
    if user_version < 1 {
        return Err(DomainError::InvalidData(format!(
            "Uninitialized or invalid SQLite schema version {}",
            user_version
        )));
    }
    if user_version > schema::SCHEMA_VERSION {
        return Err(DomainError::InvalidData(format!(
            "Unsupported SQLite schema version {} (max supported: {})",
            user_version,
            schema::SCHEMA_VERSION
        )));
    }
    let status: String = conn
        .pragma_query_value(None, "quick_check", |row| row.get(0))
        .map_err(|error| map_sqlite_error("Failed to run staged SQLite quick_check", error))?;
    if !status.eq_ignore_ascii_case("ok") {
        return Err(DomainError::InvalidData(format!(
            "SQLite integrity check failed: {}",
            status
        )));
    }
    let required_tables: &[&str] = if user_version >= 6 {
        &[
            "schema_meta",
            "chats",
            "chat_messages",
            "chat_store_kv",
            "settings_sections",
            "world_books",
            "world_entries",
            "chat_state_versions",
            "chat_output_side_effects",
            "characters",
        ]
    } else if user_version >= 5 {
        &[
            "schema_meta",
            "chats",
            "chat_messages",
            "chat_store_kv",
            "settings_sections",
            "world_books",
            "world_entries",
            "chat_state_versions",
            "characters",
        ]
    } else {
        &[
            "schema_meta",
            "chats",
            "chat_messages",
            "chat_store_kv",
            "settings_sections",
            "world_infos",
            "characters",
        ]
    };
    for required_table in required_tables {
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [required_table],
                |row| row.get(0),
            )
            .map(Some)
            .or_else(|err| match err {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })
            .map_err(|error| map_sqlite_error("Failed to inspect staged SQLite schema", error))?;
        if exists.is_none() {
            return Err(DomainError::InvalidData(format!(
                "Staged SQLite database is missing required table '{}'",
                required_table
            )));
        }
    }
    Ok(())
}

fn checkpoint_connection_truncate(conn: &Connection) -> Result<(), DomainError> {
    let (busy, log, checkpointed): (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(|error| map_sqlite_error("Failed to checkpoint SQLite WAL", error))?;
    // `log == -1` indicates WAL mode is not active (nothing to checkpoint).
    if busy != 0 || (log > 0 && checkpointed != log) {
        return Err(DomainError::InvalidData(format!(
            "SQLite WAL checkpoint did not complete (busy={busy}, log={log}, checkpointed={checkpointed})"
        )));
    }
    Ok(())
}

fn remove_sidecar_files(db_path: &Path) -> Result<(), DomainError> {
    for sidecar in sqlite_sidecar_paths(db_path) {
        match fs::remove_file(&sidecar) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(DomainError::InternalError(format!(
                    "Failed to remove SQLite sidecar {}: {}",
                    sidecar.display(),
                    error
                )));
            }
        }
    }
    Ok(())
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
    mutation_epoch: AtomicU64,
    last_auto_compact_ms: Arc<AtomicU64>,
    write_quarantine: Mutex<Option<String>>,
}

impl std::fmt::Debug for SqliteLibrary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteLibrary")
            .field("db_path", &self.db_path)
            .field("reopen_epoch", &self.reopen_epoch.load(Ordering::Relaxed))
            .finish()
    }
}

/// Recovers any interrupted `library.db` archive import publish BEFORE opening
/// SQLite with `SQLITE_OPEN_CREATE`, preventing an empty database from ever
/// replacing a previous database moved aside mid-swap or letting an unverified
/// candidate survive a crash.
pub fn recover_interrupted_sqlite_import(db_path: &Path) -> Result<bool, DomainError> {
    let Some(private_root) = db_path.parent() else {
        return Ok(false);
    };
    let state_path = private_root.join(SQLITE_IMPORT_STATE_FILE);
    let previous_db = private_root.join(SQLITE_IMPORT_PREVIOUS_FILE);
    let candidate_db = private_root.join(SQLITE_IMPORT_CANDIDATE_FILE);

    if state_path.exists() {
        let raw_state = fs::read_to_string(&state_path).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read interrupted SQLite import state {}: {}",
                state_path.display(),
                error
            ))
        })?;
        let state: serde_json::Value = serde_json::from_str(&raw_state).map_err(|error| {
            DomainError::InternalError(format!(
                "Corrupt SQLite import state {}: {}",
                state_path.display(),
                error
            ))
        })?;
        let had_previous = state
            .get("had_previous")
            .and_then(serde_json::Value::as_bool)
            .ok_or_else(|| {
                DomainError::InternalError(format!(
                    "SQLite import state {} is missing boolean `had_previous`",
                    state_path.display()
                ))
            })?;

        remove_sidecar_files(db_path)?;
        if candidate_db.exists() {
            fs::remove_file(&candidate_db).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to remove interrupted import candidate {}: {}",
                    candidate_db.display(),
                    error
                ))
            })?;
        }

        if had_previous {
            if previous_db.is_file() {
                if db_path.exists() {
                    fs::remove_file(db_path).map_err(|error| {
                        DomainError::InternalError(format!(
                            "Failed to discard unverified imported library.db {}: {}",
                            db_path.display(),
                            error
                        ))
                    })?;
                }
                fs::rename(&previous_db, db_path).map_err(|error| {
                    DomainError::InternalError(format!(
                        "Failed to restore previous library.db from {} to {}: {}",
                        previous_db.display(),
                        db_path.display(),
                        error
                    ))
                })?;
            } else if !db_path.is_file() {
                return Err(DomainError::InternalError(format!(
                    "Interrupted SQLite import recovery failed: neither {} nor backup {} exists",
                    db_path.display(),
                    previous_db.display()
                )));
            }
        } else if db_path.exists() {
            fs::remove_file(db_path).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to discard unverified imported library.db {}: {}",
                    db_path.display(),
                    error
                ))
            })?;
        }

        fs::remove_file(&state_path).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to clear SQLite import recovery state {}: {}",
                state_path.display(),
                error
            ))
        })?;
        tracing::warn!(
            db_path = %db_path.display(),
            "Recovered previous library.db after interrupted archive import"
        );
        return Ok(true);
    }

    if !db_path.exists() && previous_db.is_file() {
        remove_sidecar_files(db_path)?;
        if candidate_db.exists() {
            let _ = fs::remove_file(&candidate_db);
        }
        fs::rename(&previous_db, db_path).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to restore orphaned previous library.db from {} to {}: {}",
                previous_db.display(),
                db_path.display(),
                error
            ))
        })?;
        return Ok(true);
    }

    if db_path.is_file() {
        if previous_db.exists() {
            let _ = fs::remove_file(&previous_db);
        }
        if candidate_db.exists() {
            let _ = fs::remove_file(&candidate_db);
        }
    }

    Ok(false)
}

impl SqliteLibrary {
    pub fn open(data_root: impl Into<PathBuf>) -> Result<Arc<Self>, DomainError> {
        Self::open_with_progress(data_root, &|_| {})
    }

    pub fn open_with_progress(
        data_root: impl Into<PathBuf>,
        on_stage: &dyn Fn(&str),
    ) -> Result<Arc<Self>, DomainError> {
        let data_root = data_root.into();
        let db_path = library_db_path(&data_root);
        recover_interrupted_sqlite_import(&db_path)?;
        let writer = open_writer_connection_with_progress(&db_path, on_stage)?;
        Ok(Arc::new(Self {
            data_root,
            db_path,
            writer: Mutex::new(Some(writer)),
            readers: Mutex::new(Vec::with_capacity(MAX_READ_POOL)),
            maintenance: Arc::new(RwLock::new(())),
            reopen_epoch: AtomicU64::new(1),
            mutation_epoch: AtomicU64::new(1),
            last_auto_compact_ms: Arc::new(AtomicU64::new(0)),
            write_quarantine: Mutex::new(None),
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

    /// Monotonically advances after every successful write or connection reopen on this
    /// `SqliteLibrary` handle. Used by best-effort read-side cache backfillers (e.g.
    /// `sync_projection_meta_cache`) to detect concurrent writes between a read snapshot
    /// and a deferred write transaction so stale entries are never written back over
    /// trigger-invalidated rows.
    pub fn mutation_epoch(&self) -> u64 {
        self.mutation_epoch.load(Ordering::Acquire)
    }

    /// Permanently blocks subsequent writes and reopens on this `SqliteLibrary`
    /// instance after an unrecoverable archive import publish/rollback failure,
    /// ensuring no write can report success against an uncommitted candidate DB
    /// that the next startup would discard.
    pub fn quarantine_writes(&self, reason: impl Into<String>) {
        let reason = reason.into();
        tracing::error!(
            db_path = %self.db_path.display(),
            reason = %reason,
            "SQLite library entered write-quarantine; restart after resolving recovery artifacts"
        );
        if let Ok(mut guard) = self.write_quarantine.lock()
            && guard.is_none()
        {
            *guard = Some(reason);
        }
    }

    pub fn write_quarantine_reason(&self) -> Option<String> {
        self.write_quarantine
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    fn recovery_artifacts_summary(&self) -> String {
        match self.db_path.parent() {
            Some(private_root) => format!(
                "live={}, previous={}, state={}",
                self.db_path.display(),
                private_root.join(SQLITE_IMPORT_PREVIOUS_FILE).display(),
                private_root.join(SQLITE_IMPORT_STATE_FILE).display(),
            ),
            None => format!("live={}", self.db_path.display()),
        }
    }

    fn ensure_not_quarantined(&self) -> Result<(), DomainError> {
        if let Some(reason) = self.write_quarantine_reason() {
            return Err(DomainError::InternalError(format!(
                "SQLite storage is write-quarantined due to interrupted archive import recovery ({}): {}",
                self.recovery_artifacts_summary(),
                reason
            )));
        }
        Ok(())
    }

    fn ensure_writes_allowed(&self) -> Result<(), DomainError> {
        self.ensure_not_quarantined()?;
        if let Some(private_root) = self.db_path.parent() {
            let state_path = private_root.join(SQLITE_IMPORT_STATE_FILE);
            if state_path.exists() {
                return Err(DomainError::InternalError(format!(
                    "Refusing SQLite write while uncommitted import publish state marker {} is present ({}); restart to recover first",
                    state_path.display(),
                    self.recovery_artifacts_summary()
                )));
            }
        }
        Ok(())
    }

    fn ensure_writer_open(&self) -> Result<(), DomainError> {
        self.ensure_not_quarantined()?;
        let mut guard = self
            .writer
            .lock()
            .map_err(|_| DomainError::InternalError("SQLite writer mutex poisoned".to_string()))?;
        if guard.is_none() {
            let conn = open_writer_connection(&self.db_path)?;
            *guard = Some(conn);
            self.reopen_epoch.fetch_add(1, Ordering::Release);
            self.mutation_epoch.fetch_add(1, Ordering::Release);
        }
        Ok(())
    }

    /// Executes a read-only closure inside a `DEFERRED` snapshot transaction on a
    /// pooled WAL reader connection so multi-statement queries observe a single
    /// point-in-time WAL snapshot even under concurrent writes.
    ///
    /// Tracks `reopen_epoch` across checkout/checkin so a reader opened before a
    /// database close/reopen can never re-enter the pool for the reopened database.
    pub fn with_read<T, F>(&self, f: F) -> Result<T, DomainError>
    where
        F: FnOnce(&Connection) -> Result<T, DomainError>,
    {
        let start_epoch = self.reopen_epoch.load(Ordering::Acquire);
        let conn = {
            let mut pool = self.readers.lock().map_err(|_| {
                DomainError::InternalError("SQLite reader pool mutex poisoned".to_string())
            })?;
            pool.pop()
        };

        let mut conn = match conn {
            Some(conn) => conn,
            None => {
                // Ensure DB file & schema exist before opening a READ_ONLY handle.
                self.ensure_writer_open()?;
                open_reader_connection(&self.db_path)?
            }
        };

        let result = {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Deferred)
                .map_err(|error| {
                    map_sqlite_error("Failed to begin SQLite read snapshot transaction", error)
                })?;
            // `Transaction` derefs to `Connection` and rolls back on drop,
            // releasing the WAL read mark before returning `conn` to the pool.
            f(&tx)
        };

        if result.is_ok()
            && conn.is_autocommit()
            && self.reopen_epoch.load(Ordering::Acquire) == start_epoch
            && let Ok(mut pool) = self.readers.lock()
            && self.reopen_epoch.load(Ordering::Acquire) == start_epoch
            && pool.len() < MAX_READ_POOL
        {
            pool.push(conn);
        }

        result
    }

    /// Acquires a shared maintenance read lease on a blocking thread so concurrent
    /// exclusive maintenance (e.g. Archive `library.db` swap) waits until this lease drops.
    pub fn acquire_read_lease_blocking(&self) -> tokio::sync::RwLockReadGuard<'_, ()> {
        self.maintenance.blocking_read()
    }

    /// Executes a read-only snapshot closure on a blocking thread while holding a
    /// shared maintenance read lease (mutually exclusive with Archive/Sync DB swaps).
    pub fn read_blocking<T, F>(&self, f: F) -> Result<T, DomainError>
    where
        F: FnOnce(&Connection) -> Result<T, DomainError>,
    {
        let _guard = self.acquire_read_lease_blocking();
        self.with_read(f)
    }

    /// Executes a closure against the serialized writer connection.
    pub fn with_write<T, F>(&self, f: F) -> Result<T, DomainError>
    where
        F: FnOnce(&mut Connection) -> Result<T, DomainError>,
    {
        self.ensure_writes_allowed()?;
        let mut guard = self
            .writer
            .lock()
            .map_err(|_| DomainError::InternalError("SQLite writer mutex poisoned".to_string()))?;
        if guard.is_none() {
            let conn = open_writer_connection(&self.db_path)?;
            *guard = Some(conn);
            self.reopen_epoch.fetch_add(1, Ordering::Release);
            self.mutation_epoch.fetch_add(1, Ordering::Release);
        }
        let conn = guard.as_mut().expect("writer connection initialized");
        let result = f(conn);
        if result.is_ok() {
            self.mutation_epoch.fetch_add(1, Ordering::Release);
        }
        result
    }

    /// Executes a closure inside an `IMMEDIATE` write transaction with a larger
    /// page cache (64 MiB) and deferred autocheckpoint to avoid WAL spill/read-back
    /// thrashing during bulk migrations. Always restores default PRAGMAs before returning.
    pub fn with_bulk_tx<T, F>(&self, f: F) -> Result<T, DomainError>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, DomainError>,
    {
        self.with_write(|conn| {
            let _ = conn.execute_batch(&format!(
                "PRAGMA cache_size = {BULK_MIGRATION_CACHE_SIZE_KIB};
                 PRAGMA wal_autocheckpoint = 0;"
            ));
            let result = (|| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|error| {
                        map_sqlite_error("Failed to begin SQLite bulk transaction", error)
                    })?;
                let value = f(&tx)?;
                tx.commit().map_err(|error| {
                    map_sqlite_error("Failed to commit SQLite bulk transaction", error)
                })?;
                Ok(value)
            })();
            let _ = conn.execute_batch(&format!(
                "PRAGMA cache_size = {DEFAULT_CACHE_SIZE_KIB};
                 PRAGMA wal_autocheckpoint = {DEFAULT_WAL_AUTOCHECKPOINT};
                 PRAGMA shrink_memory;"
            ));
            result
        })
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

    pub async fn read_raw_json_async(
        self: &Arc<Self>,
        sql: &'static str,
        key: &str,
        context: &'static str,
    ) -> Result<Option<String>, DomainError> {
        let key = key.to_owned();
        self.read_async(move |conn| query_optional(conn, sql, [key], |r| r.get(0), context))
            .await
    }

    pub async fn upsert_raw_json_async(
        self: &Arc<Self>,
        sql: &'static str,
        key: String,
        raw_json: String,
        context: &'static str,
    ) -> Result<(), DomainError> {
        let now = now_epoch_ms();
        self.write_async(move |conn| {
            exec(conn, sql, rusqlite::params![key, raw_json, now], context)?;
            Ok(())
        })
        .await
    }

    pub async fn delete_row_async(
        self: &Arc<Self>,
        sql: &'static str,
        key: String,
        context: &'static str,
        missing: Option<String>,
    ) -> Result<(), DomainError> {
        self.write_async(move |conn| {
            if let Some(message) = missing {
                return exec_or_not_found(conn, sql, [key], context, || message);
            }
            exec(conn, sql, [key], context)?;
            Ok(())
        })
        .await
    }

    pub async fn read_async<T, F>(self: &Arc<Self>, f: F) -> Result<T, DomainError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, DomainError> + Send + 'static,
    {
        let guard = self.maintenance.clone().read_owned().await;
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            this.with_read(f)
        })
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
        let guard = self.maintenance.clone().read_owned().await;
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            this.with_write(f)
        })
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
        let guard = self.maintenance.clone().read_owned().await;
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            this.with_tx(f)
        })
        .await
        .map_err(|error| DomainError::InternalError(format!("SQLite tx task failed: {}", error)))?
    }

    /// Returns any unresolved v1→v2 `chat_store_kv` collisions preserved during schema upgrade.
    pub fn unresolved_v1_kv_conflicts(
        &self,
    ) -> Result<Vec<schema::ChatStoreKvUpgradeConflict>, DomainError> {
        self.with_read(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT owner_identity, namespace, entry_key, candidate_owners_json,
                            raw_json, updated_at_ms, backup_candidates_json, reason, recorded_at_ms
                     FROM chat_store_kv_v1_conflicts
                     ORDER BY owner_identity ASC, namespace ASC, entry_key ASC",
                )
                .map_err(|error| {
                    map_sqlite_error("Failed to prepare v1 KV conflict query", error)
                })?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, String>(7)?,
                        row.get::<_, i64>(8)?,
                    ))
                })
                .map_err(|error| map_sqlite_error("Failed to scan v1 KV conflicts", error))?;
            let mut out = Vec::new();
            for row in rows {
                let (
                    owner_identity,
                    namespace,
                    entry_key,
                    candidate_owners_json,
                    raw_json,
                    updated_at_ms,
                    backup_candidates_json,
                    reason,
                    recorded_at_ms,
                ) =
                    row.map_err(|error| map_sqlite_error("Failed to read v1 KV conflict", error))?;
                let candidate_owners: Vec<String> = serde_json::from_str(&candidate_owners_json)
                    .map_err(|e| {
                        DomainError::InvalidData(format!("Invalid conflict owners JSON: {e}"))
                    })?;
                let backup_candidates = backup_candidates_json
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()
                    .map_err(|e| {
                        DomainError::InvalidData(format!(
                            "Invalid conflict backup candidates JSON: {e}"
                        ))
                    })?;
                out.push(schema::ChatStoreKvUpgradeConflict {
                    owner_identity,
                    namespace,
                    entry_key,
                    candidate_owners,
                    raw_json,
                    updated_at_ms,
                    backup_candidates,
                    reason,
                    recorded_at_ms,
                });
            }
            Ok(out)
        })
    }

    /// Returns any pre-fingerprint legacy flat-file paths that were retained on disk
    /// (never auto-deleted) when resuming an interrupted `cleanup_pending` migration
    /// from an older path-only manifest.
    pub fn legacy_unverified_cleanup_paths(&self) -> Result<Vec<String>, DomainError> {
        parse_legacy_unverified_cleanup_paths(
            self.get_meta(migration::META_FLAT_MIGRATION_LEGACY_UNVERIFIED_CLEANUP)?,
        )
    }

    /// Reads retained pre-fingerprint legacy flat-file paths via a short-lived
    /// read-only connection without touching `self.writer` or `self.readers`.
    ///
    /// Used while the maintenance lock is held with connections intentionally closed
    /// (for example, before swapping `library.db` during an archive import on Windows).
    pub fn read_legacy_unverified_cleanup_paths_detached(
        &self,
    ) -> Result<Vec<String>, DomainError> {
        if !self.db_path.is_file() {
            return Ok(Vec::new());
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&self.db_path, flags).map_err(|error| {
            map_sqlite_error(
                &format!(
                    "Failed to open detached SQLite reader at {}",
                    self.db_path.display()
                ),
                error,
            )
        })?;
        let raw = read_meta_on_conn(
            &conn,
            migration::META_FLAT_MIGRATION_LEGACY_UNVERIFIED_CLEANUP,
        )?;
        drop(conn);
        parse_legacy_unverified_cleanup_paths(raw)
    }

    /// Reads a value from `schema_meta`.
    pub fn get_meta(&self, key: &str) -> Result<Option<String>, DomainError> {
        self.with_read(|conn| read_meta_on_conn(conn, key))
    }

    /// Writes a value into `schema_meta`.
    pub fn set_meta(&self, key: &str, value: &str) -> Result<(), DomainError> {
        self.with_write(|conn| set_meta_in_tx(conn, key, value, "Failed to write schema_meta"))
    }

    /// Flushes completed WAL frames into `library.db` opportunistically without
    /// blocking active readers or truncating the WAL file. Used after selective
    /// sync commits where `library.db` stays open for normal operation.
    pub fn checkpoint_passive(&self) -> Result<(), DomainError> {
        self.with_write(|conn| {
            let (_busy, _log, _checkpointed): (i64, i64, i64) = conn
                .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .map_err(|error| {
                    map_sqlite_error("Failed to run passive SQLite WAL checkpoint", error)
                })?;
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

    /// Reclaims free SQLite pages back to the OS via `VACUUM` + `wal_checkpoint(TRUNCATE)`
    /// when freelist bytes meet either `absolute_reclaimable_bytes` (when `> 0`) or both
    /// `min_reclaimable_bytes` and `min_ratio_percent` of the total database size.
    ///
    /// Enforces a per-library cooldown (`AUTO_COMPACT_COOLDOWN_MS`), a free-disk-space safety
    /// margin (`total_bytes + 64 MiB`), and verified WAL truncation before reporting `Ok(true)`.
    pub async fn compact_if_reclaimable(
        self: &Arc<Self>,
        min_reclaimable_bytes: u64,
        min_ratio_percent: u64,
        absolute_reclaimable_bytes: u64,
    ) -> Result<bool, DomainError> {
        let now_ms = now_epoch_ms_u64();
        let last_ms = self.last_auto_compact_ms.load(Ordering::Acquire);
        if last_ms > 0 && now_ms.saturating_sub(last_ms) < AUTO_COMPACT_COOLDOWN_MS {
            return Ok(false);
        }

        let db_path = self.db_path.clone();
        let last_auto_compact_ms = Arc::clone(&self.last_auto_compact_ms);
        self.write_async(move |conn| {
            let now_ms = now_epoch_ms_u64();
            let last_ms = last_auto_compact_ms.load(Ordering::Acquire);
            if last_ms > 0 && now_ms.saturating_sub(last_ms) < AUTO_COMPACT_COOLDOWN_MS {
                return Ok(false);
            }

            let (total_bytes, reclaimable_bytes) = read_compaction_metrics(conn)?;
            let should_compact = reclaimable_bytes > 0
                && ((absolute_reclaimable_bytes > 0
                    && reclaimable_bytes >= absolute_reclaimable_bytes)
                    || (reclaimable_bytes >= min_reclaimable_bytes
                        && reclaimable_bytes.saturating_mul(100)
                            >= total_bytes.saturating_mul(min_ratio_percent)));
            if !should_compact {
                return Ok(false);
            }

            let available_bytes = available_disk_space_bytes(&db_path);
            if !has_enough_disk_space_for_vacuum(total_bytes, available_bytes) {
                tracing::warn!(
                    total_bytes,
                    reclaimable_bytes,
                    available_bytes = available_bytes.unwrap_or(0),
                    required_bytes = total_bytes.saturating_add(COMPACT_FREE_SPACE_MARGIN_BYTES),
                    "Skipped SQLite space reclamation compaction due to insufficient free disk space"
                );
                return Ok(false);
            }

            let started = std::time::Instant::now();
            let mut vacuum_attempted = false;
            let compact_result = run_compaction_on_writer_conn_with(conn, |c| {
                vacuum_attempted = true;
                c.execute_batch("VACUUM;").map_err(|error| {
                    map_sqlite_error("Failed to run SQLite VACUUM compaction", error)
                })
            });
            if vacuum_attempted {
                last_auto_compact_ms.store(now_epoch_ms_u64().max(1), Ordering::Release);
            }
            let compacted = compact_result?;
            if compacted {
                tracing::info!(
                    total_bytes,
                    reclaimable_bytes,
                    elapsed_ms = started.elapsed().as_millis(),
                    "SQLite space reclamation compaction completed"
                );
            }
            Ok(compacted)
        })
        .await
    }

    /// Produces a standalone, consistent, compacted SQLite snapshot at `dest_path`
    /// via staged `VACUUM INTO`, verifying integrity before publishing.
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
        let staged_path = crate::file_system::unique_temp_path(dest_path);
        let staged_str = staged_path.to_str().ok_or_else(|| {
            DomainError::InvalidData(format!(
                "Snapshot destination path is not valid UTF-8: {}",
                staged_path.display()
            ))
        })?;
        let build_result = self.with_write(|conn| {
            conn.execute("VACUUM INTO ?1", [staged_str])
                .map_err(|error| map_sqlite_error("Failed to run VACUUM INTO snapshot", error))?;
            Ok(())
        });
        if let Err(error) = build_result {
            let _ = fs::remove_file(&staged_path);
            return Err(error);
        }
        if let Err(error) = verify_sqlite_file_integrity(&staged_path) {
            let _ = fs::remove_file(&staged_path);
            return Err(error);
        }
        if dest_path.exists() {
            fs::remove_file(dest_path).map_err(|error| {
                let _ = fs::remove_file(&staged_path);
                DomainError::InternalError(format!(
                    "Failed to clear existing snapshot file {}: {}",
                    dest_path.display(),
                    error
                ))
            })?;
        }
        fs::rename(&staged_path, dest_path).map_err(|error| {
            let _ = fs::remove_file(&staged_path);
            DomainError::InternalError(format!(
                "Failed to publish snapshot {}: {}",
                dest_path.display(),
                error
            ))
        })
    }

    /// Closes all pooled readers and the writer connection, checkpointing WAL
    /// and removing sidecar files so external maintenance (Archive/Sync) can
    /// safely replace `library.db` even on Windows.
    ///
    /// Fails fast if `PRAGMA wal_checkpoint(TRUNCATE)` reports `busy != 0` or
    /// incomplete checkpointing; sidecar files are never removed unless
    /// checkpointing succeeded.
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
            if let Some(conn) = writer.as_ref() {
                checkpoint_connection_truncate(conn)?;
            }
            if let Some(conn) = writer.take() {
                drop(conn);
            }
        }
        remove_sidecar_files(&self.db_path)?;
        self.reopen_epoch.fetch_add(1, Ordering::Release);
        self.mutation_epoch.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Drops all pooled readers and the writer handle without checkpointing or
    /// touching sidecar files. Used strictly to release OS file handles on an
    /// uncommitted candidate database during archive import rollback or quarantine.
    pub fn drop_all_connections_unverified(&self) -> Result<(), DomainError> {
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
            drop(writer.take());
        }
        self.reopen_epoch.fetch_add(1, Ordering::Release);
        self.mutation_epoch.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Reopens the writer connection and runs `PRAGMA quick_check` to validate
    /// database integrity (e.g. after Archive/Sync replacement).
    ///
    /// On failure, no broken handle is stored in `self.writer` so callers on
    /// Windows can immediately roll back `library.db` and reopen the previous file.
    pub fn reopen_and_verify(&self) -> Result<(), DomainError> {
        self.ensure_not_quarantined()?;
        {
            let mut pool = self.readers.lock().map_err(|_| {
                DomainError::InternalError("SQLite reader pool mutex poisoned".to_string())
            })?;
            pool.clear();
        }
        let mut guard = self
            .writer
            .lock()
            .map_err(|_| DomainError::InternalError("SQLite writer mutex poisoned".to_string()))?;
        if guard.is_none() {
            let conn = open_writer_connection(&self.db_path)?;
            let status: String = conn
                .pragma_query_value(None, "quick_check", |row| row.get(0))
                .map_err(|error| map_sqlite_error("Failed to run SQLite quick_check", error))?;
            if !status.eq_ignore_ascii_case("ok") {
                drop(conn);
                return Err(DomainError::InvalidData(format!(
                    "SQLite integrity check failed: {}",
                    status
                )));
            }
            *guard = Some(conn);
            self.reopen_epoch.fetch_add(1, Ordering::Release);
            self.mutation_epoch.fetch_add(1, Ordering::Release);
            return Ok(());
        }
        let conn = guard.as_ref().expect("writer connection initialized");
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
    }

    /// Acquires the exclusive maintenance write lock (waiting for in-flight
    /// reads/writes) and either closes all connections (`close = true`) or
    /// truncates the WAL (`close = false`). The lock is held by the blocking
    /// task until completion and returned to the caller only on success.
    pub async fn prepare_maintenance_async(
        self: &Arc<Self>,
        close: bool,
        preserve_mtime: bool,
    ) -> Result<OwnedRwLockWriteGuard<()>, DomainError> {
        let guard = self.maintenance.clone().write_owned().await;
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let outcome = if close {
                this.close_all_connections()
            } else {
                this.checkpoint_truncate(preserve_mtime)
            };
            outcome.map(|()| guard)
        })
        .await
        .map_err(|error| {
            DomainError::InternalError(format!("SQLite maintenance task failed: {}", error))
        })?
    }

    /// Non-blocking exclusive maintenance lock acquisition for selective Sync.
    ///
    /// Selective Sync reads and mutates SQLite through `SqliteSyncProjection` rather
    /// than reading or replacing `library.db` on disk, so it only needs mutual exclusion
    /// with Archive imports without tearing down live connections or truncating WAL.
    pub fn try_acquire_maintenance_lock(&self) -> Result<OwnedRwLockWriteGuard<()>, DomainError> {
        self.ensure_not_quarantined()?;
        self.maintenance.clone().try_write_owned().map_err(|_| {
            DomainError::InvalidData(
                "Library database is busy; try again after active operations finish".to_string(),
            )
        })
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
            let outcome = if close {
                this.close_all_connections()
            } else {
                this.checkpoint_truncate(preserve_mtime)
            };
            outcome.map(|()| guard)
        })
        .await
        .map_err(|error| {
            DomainError::InternalError(format!("SQLite maintenance task failed: {}", error))
        })?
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
    fn compaction_policy_uses_size_and_reclaimable_ratio() {
        const MIB: u64 = 1024 * 1024;
        assert!(should_compact_after_migration(32 * MIB, 1));
        assert!(!should_compact_after_migration(32 * MIB, 0));
        assert!(!should_compact_after_migration(512 * MIB, 63 * MIB));
        assert!(!should_compact_after_migration(512 * MIB, 127 * MIB));
        assert!(should_compact_after_migration(512 * MIB, 128 * MIB));
        // Large DBs (>= 1 GiB) still compact when at least 128 MiB is reclaimable.
        assert!(should_compact_after_migration(1700 * MIB, 128 * MIB));
        assert!(!should_compact_after_migration(1700 * MIB, 127 * MIB));
        assert!(should_compact_after_migration(256 * MIB, 64 * MIB));
    }

    #[tokio::test]
    async fn compact_if_reclaimable_respects_thresholds_and_shrinks_db_file() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite library");

        // Fresh DB has no freelist pages -> returns Ok(false).
        assert!(
            !library
                .compact_if_reclaimable(4096, 1, 4096)
                .await
                .expect("compact on empty freelist")
        );

        // Insert ~1 MiB of payload rows into `chat_backups` and checkpoint to materialize on disk.
        let payload = vec![0x5Au8; 64 * 1024];
        library
            .tx_async(move |tx| {
                for idx in 0..16_i64 {
                    tx.execute(
                        "INSERT INTO chat_backups (
                            file_name, backup_kind, prefix, source_name, content_sig, format,
                            byte_size, compressed_size, message_count, last_message_preview,
                            last_message_date, created_at_ms, payload
                         ) VALUES (?1, 'character', 'chat_Big', 'Big/c1', ?1, 'plain', ?2, ?2, 1, '', '', ?3, ?4)",
                        rusqlite::params![
                            format!("big_{idx}.jsonl"),
                            payload.len() as i64,
                            idx,
                            payload.as_slice(),
                        ],
                    )
                    .map_err(|e| map_sqlite_error("seed large backup row", e))?;
                }
                Ok(())
            })
            .await
            .expect("seed large rows");
        library
            .checkpoint_truncate(false)
            .expect("checkpoint seeded rows");
        let size_with_rows = fs::metadata(library.db_path()).expect("stat db").len();

        // Delete all seeded rows so freelist pages accumulate, then checkpoint.
        library
            .write_async(|conn| {
                conn.execute("DELETE FROM chat_backups", [])
                    .map_err(|e| map_sqlite_error("delete large backup rows", e))?;
                Ok(())
            })
            .await
            .expect("delete large rows");
        library
            .checkpoint_truncate(false)
            .expect("checkpoint after delete");

        // Threshold higher than freelist -> skipped (returns Ok(false)).
        assert!(
            !library
                .compact_if_reclaimable(64 * 1024 * 1024, 99, 64 * 1024 * 1024)
                .await
                .expect("skip when below threshold")
        );

        // Threshold met -> compacts (returns Ok(true)) and measurably shrinks physical `.db` file.
        assert!(
            library
                .compact_if_reclaimable(64 * 1024, 15, 0)
                .await
                .expect("compact when reclaimable threshold met")
        );
        let size_after_compact = fs::metadata(library.db_path())
            .expect("stat compacted db")
            .len();
        assert!(
            size_after_compact < size_with_rows / 2,
            "expected physical DB file to shrink significantly ({size_after_compact} < {} / 2)",
            size_with_rows
        );

        // Verify PRAGMAs were restored after compaction.
        let (cache_size, temp_store): (i64, i64) = library
            .with_write(|conn| {
                let cache: i64 = conn
                    .pragma_query_value(None, "cache_size", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read cache_size", e))?;
                let temp: i64 = conn
                    .pragma_query_value(None, "temp_store", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read temp_store", e))?;
                Ok((cache, temp))
            })
            .expect("read restored pragmas");
        assert_eq!(cache_size, DEFAULT_CACHE_SIZE_KIB);
        assert_eq!(temp_store, 2);
    }

    #[tokio::test]
    async fn compact_if_reclaimable_skips_when_wal_reader_blocks_truncation_and_succeeds_after_release()
     {
        let temp = tempfile::tempdir().expect("create temp dir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite library");

        // Seed ~1 MiB of rows and checkpoint so the physical DB file grows on disk.
        let payload = vec![0xA5u8; 64 * 1024];
        library
            .tx_async(move |tx| {
                for idx in 0..16_i64 {
                    tx.execute(
                        "INSERT INTO chat_backups (
                            file_name, backup_kind, prefix, source_name, content_sig, format,
                            byte_size, compressed_size, message_count, last_message_preview,
                            last_message_date, created_at_ms, payload
                         ) VALUES (?1, 'character', 'chat_Busy', 'Busy/c1', ?1, 'plain', ?2, ?2, 1, '', '', ?3, ?4)",
                        rusqlite::params![
                            format!("busy_{idx}.jsonl"),
                            payload.len() as i64,
                            idx,
                            payload.as_slice(),
                        ],
                    )
                    .map_err(|e| map_sqlite_error("seed busy backup row", e))?;
                }
                Ok(())
            })
            .await
            .expect("seed rows");
        library
            .checkpoint_truncate(false)
            .expect("checkpoint seeded rows");
        let size_with_rows = fs::metadata(library.db_path()).expect("stat db").len();

        // Pin an older WAL snapshot on an external reader BEFORE deleting rows.
        let external_reader =
            open_reader_connection(library.db_path()).expect("open external reader");
        external_reader
            .execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM chat_backups;")
            .expect("pin WAL snapshot");

        // Delete rows so freelist pages exist in WAL while the reader blocks WAL truncation.
        library
            .write_async(|conn| {
                conn.execute("DELETE FROM chat_backups", [])
                    .map_err(|e| map_sqlite_error("delete busy backup rows", e))?;
                Ok(())
            })
            .await
            .expect("delete rows");

        // Compaction MUST return Ok(false) rather than falsely claiming truncation/reclamation.
        assert!(
            !library
                .compact_if_reclaimable(64 * 1024, 15, 0)
                .await
                .expect("busy reader skip should return Ok(false)"),
            "compact_if_reclaimable must return Ok(false) when active WAL reader blocks truncation"
        );
        // Busy-reader skip must NOT arm the cooldown.
        assert_eq!(
            library.last_auto_compact_ms.load(Ordering::Acquire),
            0,
            "busy-reader skip must not record auto-compact cooldown"
        );

        // Release the reader snapshot; retry now succeeds and physically shrinks library.db.
        external_reader
            .execute_batch("ROLLBACK;")
            .expect("release reader snapshot");
        drop(external_reader);

        assert!(
            library
                .compact_if_reclaimable(64 * 1024, 15, 0)
                .await
                .expect("compact after reader release"),
            "compact_if_reclaimable must succeed once WAL reader releases"
        );
        let size_after_compact = fs::metadata(library.db_path())
            .expect("stat compacted db")
            .len();
        assert!(
            size_after_compact < size_with_rows / 2,
            "expected physical DB file to shrink significantly ({size_after_compact} < {} / 2)",
            size_with_rows
        );
    }

    #[test]
    fn run_compaction_on_writer_conn_with_restores_pragmas_and_keeps_writer_usable_after_vacuum_error()
     {
        let temp = tempfile::tempdir().expect("create temp dir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite library");
        library.set_meta("before_fail", "1").expect("seed meta");

        library
            .with_write(|conn| {
                let err = run_compaction_on_writer_conn_with(conn, |c| {
                    let temp_during: i64 =
                        c.pragma_query_value(None, "temp_store", |r| r.get(0))
                            .map_err(|e| map_sqlite_error("read temp_store during vacuum", e))?;
                    let cache_during: i64 = c
                        .pragma_query_value(None, "cache_size", |r| r.get(0))
                        .map_err(|e| map_sqlite_error("read cache_size during vacuum", e))?;
                    assert_eq!(temp_during, 1, "temp_store must be FILE (1) during VACUUM");
                    assert_eq!(cache_during, BULK_MIGRATION_CACHE_SIZE_KIB);
                    Err(DomainError::InternalError(
                        "injected VACUUM failure".to_string(),
                    ))
                })
                .expect_err("injected VACUUM error must propagate");
                assert!(err.to_string().contains("injected VACUUM failure"));

                let temp_after: i64 = conn
                    .pragma_query_value(None, "temp_store", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read restored temp_store", e))?;
                let cache_after: i64 = conn
                    .pragma_query_value(None, "cache_size", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read restored cache_size", e))?;
                assert_eq!(temp_after, 2, "temp_store must be restored to MEMORY (2)");
                assert_eq!(cache_after, DEFAULT_CACHE_SIZE_KIB);
                Ok(())
            })
            .expect("verify pragma restore after VACUUM failure");

        // Subsequent writes and reads on the same writer connection must still succeed cleanly.
        library
            .set_meta("after_failed_vacuum", "still_healthy")
            .expect("write after failed VACUUM");
        assert_eq!(
            library
                .get_meta("after_failed_vacuum")
                .expect("read after failed VACUUM")
                .as_deref(),
            Some("still_healthy")
        );
    }

    #[tokio::test]
    async fn compact_if_reclaimable_enforces_cooldown_between_back_to_back_compactions() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite library");

        async fn seed_and_delete_round(library: &Arc<SqliteLibrary>, tag: &'static str) {
            let payload = vec![0x3Cu8; 64 * 1024];
            library
                .tx_async(move |tx| {
                    for idx in 0..16_i64 {
                        tx.execute(
                            "INSERT INTO chat_backups (
                                file_name, backup_kind, prefix, source_name, content_sig, format,
                                byte_size, compressed_size, message_count, last_message_preview,
                                last_message_date, created_at_ms, payload
                             ) VALUES (?1, 'character', 'chat_Cool', 'Cool/c1', ?1, 'plain', ?2, ?2, 1, '', '', ?3, ?4)",
                            rusqlite::params![
                                format!("{tag}_{idx}.jsonl"),
                                payload.len() as i64,
                                idx,
                                payload.as_slice(),
                            ],
                        )
                        .map_err(|e| map_sqlite_error("seed cooldown row", e))?;
                    }
                    Ok(())
                })
                .await
                .expect("seed cooldown rows");
            library
                .checkpoint_truncate(false)
                .expect("checkpoint seeded cooldown rows");
            library
                .write_async(|conn| {
                    conn.execute("DELETE FROM chat_backups", [])
                        .map_err(|e| map_sqlite_error("delete cooldown rows", e))?;
                    Ok(())
                })
                .await
                .expect("delete cooldown rows");
            library
                .checkpoint_truncate(false)
                .expect("checkpoint deleted cooldown rows");
        }

        // First round compacts and arms the 60s cooldown.
        seed_and_delete_round(&library, "round1").await;
        assert!(
            library
                .compact_if_reclaimable(64 * 1024, 15, 0)
                .await
                .expect("first compaction")
        );
        let recorded_ms = library.last_auto_compact_ms.load(Ordering::Acquire);
        assert!(recorded_ms > 0);

        // Immediate second round is skipped by cooldown despite reclaimable pages.
        seed_and_delete_round(&library, "round2").await;
        assert!(
            !library
                .compact_if_reclaimable(64 * 1024, 15, 0)
                .await
                .expect("second compaction skipped by cooldown"),
            "second back-to-back compaction within 60s must be skipped"
        );

        // Once cooldown has elapsed, compaction runs again.
        library.last_auto_compact_ms.store(
            recorded_ms.saturating_sub(AUTO_COMPACT_COOLDOWN_MS + 1),
            Ordering::Release,
        );
        assert!(
            library
                .compact_if_reclaimable(64 * 1024, 15, 0)
                .await
                .expect("compaction after cooldown expires")
        );
    }

    #[test]
    fn free_space_guardrail_for_vacuum_enforces_safety_margin() {
        const MIB: u64 = 1024 * 1024;
        let total = 200 * MIB;
        let required = total + COMPACT_FREE_SPACE_MARGIN_BYTES;

        assert!(has_enough_disk_space_for_vacuum(total, Some(required)));
        assert!(has_enough_disk_space_for_vacuum(total, Some(required + 1)));
        assert!(!has_enough_disk_space_for_vacuum(total, Some(required - 1)));
        assert!(!has_enough_disk_space_for_vacuum(total, Some(total)));
        assert!(has_enough_disk_space_for_vacuum(total, None));
        assert!(!has_enough_disk_space_for_vacuum(
            u64::MAX,
            Some(u64::MAX - 1)
        ));

        #[cfg(unix)]
        {
            let temp = tempfile::tempdir().expect("create temp dir");
            let probe_path = temp.path().join("library.db");
            let avail = available_disk_space_bytes(&probe_path);
            assert!(
                avail.is_some_and(|bytes| bytes > 0),
                "expected positive available disk space on unix, got {avail:?}"
            );
        }
    }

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
    fn upgrades_v3_database_to_v4_and_drops_redundant_world_info_entries() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = library_db_path(temp.path());
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();

        {
            let conn = Connection::open(&db_path).expect("open seed");
            conn.execute_batch(
                "CREATE TABLE schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE world_infos (
                     name TEXT PRIMARY KEY,
                     display_name TEXT NOT NULL DEFAULT '',
                     extensions_raw TEXT NOT NULL DEFAULT '{}',
                     raw_json TEXT NOT NULL,
                     entry_count INTEGER NOT NULL DEFAULT 0,
                     updated_at_ms INTEGER NOT NULL
                 );
                 CREATE TABLE world_info_entries (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     world_name TEXT NOT NULL,
                     uid TEXT NOT NULL,
                     content TEXT NOT NULL DEFAULT ''
                 );
                 CREATE VIRTUAL TABLE world_info_entries_fts USING fts5(content, tokenize='trigram');
                 CREATE TRIGGER trg_world_info_entries_ai AFTER INSERT ON world_info_entries BEGIN
                     INSERT INTO world_info_entries_fts(rowid, content) VALUES (new.id, new.content);
                 END;
                 INSERT INTO world_infos (name, raw_json, entry_count, updated_at_ms)
                 VALUES ('Lore', '{\"entries\":{\"0\":{\"content\":\"keep\"}}}', 1, 1);
                 PRAGMA user_version = 3;",
            )
            .expect("seed v3 db");
            for index in 0..20 {
                conn.execute(
                    "INSERT INTO world_info_entries (world_name, uid, content) VALUES ('Legacy', ?1, ?2)",
                    rusqlite::params![index.to_string(), "x".repeat(4096)],
                )
                .expect("seed reclaimable legacy row");
            }
            conn.execute(
                "INSERT INTO world_info_entries (world_name, uid, content) VALUES ('Lore', '0', 'keep')",
                [],
            ).expect("seed retained legacy row");
        }

        let stages = Mutex::new(Vec::<String>::new());
        let library = SqliteLibrary::open_with_progress(temp.path(), &|stage| {
            stages.lock().unwrap().push(stage.to_string());
        })
        .expect("upgrade v3 to v4");

        let recorded = stages.lock().unwrap().clone();
        assert_eq!(recorded, vec!["migrating_schema", "migrating_compact"]);

        library
            .with_write(|conn| {
                let version: i64 = conn
                    .pragma_query_value(None, "user_version", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("user_version", e))?;
                let cache_size: i64 = conn
                    .pragma_query_value(None, "cache_size", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("cache_size", e))?;
                let temp_store: i64 = conn
                    .pragma_query_value(None, "temp_store", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("temp_store", e))?;
                let leftover: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'world_info_entries%' OR name LIKE 'trg_world_info_entries%'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("count leftover", e))?;
                let legacy_world_infos: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM sqlite_master WHERE name = 'world_infos'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("count legacy world_infos", e))?;
                let content: String = conn
                    .query_row(
                        "SELECT content FROM world_entries WHERE book_name = 'Lore' AND entry_key = '0'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("read migrated world_entries", e))?;
                let fts_hits: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM world_entries_fts WHERE world_entries_fts MATCH '\"keep\"'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("query world_entries_fts", e))?;
                assert_eq!(version, schema::SCHEMA_VERSION);
                assert_eq!(cache_size, DEFAULT_CACHE_SIZE_KIB);
                assert_eq!(temp_store, 2);
                assert_eq!(leftover, 0);
                assert_eq!(legacy_world_infos, 0);
                assert_eq!(content, "keep");
                assert_eq!(fts_hits, 1);
                Ok(())
            })
            .expect("verify v5");

        library
            .with_read(|conn| {
                let reader_cache_size: i64 = conn
                    .pragma_query_value(None, "cache_size", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("reader cache_size", e))?;
                assert_eq!(reader_cache_size, READER_CACHE_SIZE_KIB);
                Ok(())
            })
            .expect("verify reader pragmas");
    }

    #[test]
    fn upgrades_v4_database_to_v5_losslessly_and_migrates_persistent_manifests() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let db_path = library_db_path(temp.path());
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();

        let original_book = r#"{"name":"Grand Lore","extensions":{"vendor":"x"},"entries":{"k1":{"uid":7,"key":["dragon"],"comment":"Dragon","content":"Ancient wyrm of fire.","order":50,"customField":9007199254740993}}}"#;
        let manifest_json = r#"{"version":2,"stateId":"s1","runId":"r1","baseStateId":"s0","createdAt":"2026-01-01T00:00:00Z","files":[],"changes":[]}"#;

        {
            let conn = Connection::open(&db_path).expect("open seed");
            conn.execute_batch(
                "CREATE TABLE schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE world_infos (
                     name TEXT PRIMARY KEY,
                     display_name TEXT NOT NULL DEFAULT '',
                     extensions_raw TEXT NOT NULL DEFAULT '{}',
                     raw_json TEXT NOT NULL,
                     entry_count INTEGER NOT NULL DEFAULT 0,
                     updated_at_ms INTEGER NOT NULL
                 );
                 CREATE TABLE agent_persistent_state_manifests (
                     workspace_key TEXT NOT NULL,
                     state_id TEXT NOT NULL,
                     raw_json TEXT NOT NULL,
                     updated_at_ms INTEGER NOT NULL,
                     PRIMARY KEY (workspace_key, state_id)
                 );
                 PRAGMA user_version = 4;",
            )
            .expect("seed v4 schema");
            conn.execute(
                "INSERT INTO world_infos (name, display_name, extensions_raw, raw_json, entry_count, updated_at_ms)
                 VALUES ('Grand Lore', 'Grand Lore', '{\"vendor\":\"x\"}', ?1, 1, 100)",
                [original_book],
            )
            .expect("seed world_infos");
            conn.execute(
                "INSERT INTO agent_persistent_state_manifests (workspace_key, state_id, raw_json, updated_at_ms)
                 VALUES ('chat_abc', 's1', ?1, 200)",
                [manifest_json],
            )
            .expect("seed manifest");
        }

        let library = SqliteLibrary::open(temp.path()).expect("upgrade v4 to v5");
        library
            .with_read(|conn| {
                let rebuilt = world_info_sql::reconstruct_world_book_json_from_conn(conn, "Grand Lore")?
                    .expect("world book present");
                let rebuilt_str = String::from_utf8(rebuilt).unwrap();
                assert!(rebuilt_str.contains(r#""vendor":"x""#));
                assert!(rebuilt_str.contains(r#""customField":9007199254740993"#));
                assert!(rebuilt_str.contains(r#""Ancient wyrm of fire.""#));

                let (parent, run_id, manifest): (Option<String>, Option<String>, Option<String>) = conn
                    .query_row(
                        "SELECT parent_state_id, run_id, persist_manifest_json FROM chat_state_versions WHERE workspace_key = 'chat_abc' AND state_id = 's1'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .map_err(|e| map_sqlite_error("read migrated chat_state_version", e))?;
                assert_eq!(parent.as_deref(), Some("s0"));
                assert_eq!(run_id.as_deref(), Some("r1"));
                assert_eq!(manifest.as_deref(), Some(manifest_json));
                Ok(())
            })
            .expect("verify v5 upgrade");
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

    #[tokio::test]
    async fn cancelled_async_read_holds_maintenance_lock_until_blocking_task_exits() {
        use std::sync::Barrier;

        let temp = tempfile::tempdir().expect("create temp dir");
        let library = SqliteLibrary::open(temp.path()).expect("open library");

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let entered_bg = Arc::clone(&entered);
        let release_bg = Arc::clone(&release);

        let lib_read = Arc::clone(&library);
        let read_handle = tokio::spawn(async move {
            lib_read
                .read_async(move |_conn| {
                    entered_bg.wait();
                    release_bg.wait();
                    Ok(())
                })
                .await
        });

        // Wait deterministically until the blocking thread is inside `with_read`.
        tokio::task::spawn_blocking(move || entered.wait())
            .await
            .expect("join entered barrier");

        // Cancel the outer future while the blocking task is still mid-flight.
        read_handle.abort();
        let _ = read_handle.await;

        // Maintenance must STILL see the read lock held by the blocking task.
        let busy = library.try_prepare_maintenance_async(true, false).await;
        assert!(
            matches!(busy, Err(DomainError::InvalidData(_))),
            "maintenance must be blocked until cancelled blocking task actually exits"
        );

        // Release the blocking task and verify maintenance can now acquire cleanly.
        tokio::task::spawn_blocking(move || release.wait())
            .await
            .expect("join release barrier");

        let guard = library
            .prepare_maintenance_async(true, false)
            .await
            .expect("maintenance succeeds after blocking read exits");
        drop(guard);
        library.reopen_and_verify().expect("reopen succeeds");
    }

    #[test]
    fn busy_reader_blocks_checkpoint_and_close_without_removing_wal() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let library = SqliteLibrary::open(temp.path()).expect("open library");
        library.set_meta("k1", "v1").expect("write k1");
        library
            .checkpoint_truncate(false)
            .expect("initial checkpoint");

        // Hold an active WAL read snapshot on an external reader connection.
        let external_reader =
            open_reader_connection(library.db_path()).expect("open external reader");
        external_reader
            .execute_batch("BEGIN DEFERRED; SELECT value FROM schema_meta WHERE key = 'k1';")
            .expect("pin WAL snapshot");

        // Commit a new write into the WAL while the old snapshot is pinned.
        library.set_meta("k2", "v2_in_wal").expect("write k2");
        let wal_path = sqlite_sidecar_paths(library.db_path())[0].clone();
        assert!(
            wal_path.exists() && fs::metadata(&wal_path).expect("wal stat").len() > 0,
            "WAL must contain uncheckpointed frames"
        );

        // Both checkpoint_truncate and close_all_connections MUST fail fast
        // and MUST NOT delete the WAL sidecar.
        let cp_err = library.checkpoint_truncate(false);
        assert!(matches!(cp_err, Err(DomainError::InvalidData(_))));
        let close_err = library.close_all_connections();
        assert!(matches!(close_err, Err(DomainError::InvalidData(_))));
        assert!(
            wal_path.exists() && fs::metadata(&wal_path).expect("wal stat").len() > 0,
            "WAL sidecar must remain intact after failed checkpoint"
        );

        // Release the external reader and verify checkpoint + close + reopen preserve k2.
        external_reader
            .execute_batch("ROLLBACK;")
            .expect("release snapshot");
        drop(external_reader);

        library
            .close_all_connections()
            .expect("close succeeds once reader releases");
        library.reopen_and_verify().expect("reopen succeeds");
        assert_eq!(
            library.get_meta("k2").expect("read k2"),
            Some("v2_in_wal".to_string())
        );
    }

    #[test]
    fn with_read_isolates_multi_statement_snapshot_from_concurrent_write() {
        use std::sync::Barrier;

        let temp = tempfile::tempdir().expect("create temp dir");
        let library = SqliteLibrary::open(temp.path()).expect("open library");

        // Seed revision 1 of a chat with message "v1-msg".
        let now = now_epoch_ms();
        library
            .with_tx(|tx| {
                tx.execute(
                    "INSERT INTO chats (kind, owner_key, file_name, header_raw, message_count, revision, created_at_ms, updated_at_ms)
                     VALUES ('character', 'Alice', 'snap-chat', '{\"rev\":1}', 1, 1, ?1, ?1)",
                    [now],
                )
                .map_err(|e| map_sqlite_error("insert chat", e))?;
                let chat_id = tx.last_insert_rowid();
                tx.execute(
                    "INSERT INTO chat_messages (chat_id, msg_idx, role, name, mes, raw_json)
                     VALUES (?1, 0, 'assistant', 'Alice', 'v1-msg', '{\"mes\":\"v1-msg\"}')",
                    [chat_id],
                )
                .map_err(|e| map_sqlite_error("insert v1 msg", e))?;
                Ok(())
            })
            .expect("seed rev 1");

        let header_read = Arc::new(Barrier::new(2));
        let write_committed = Arc::new(Barrier::new(2));
        let lib_writer = Arc::clone(&library);
        let hr_w = Arc::clone(&header_read);
        let wc_w = Arc::clone(&write_committed);

        let writer_thread = std::thread::spawn(move || {
            hr_w.wait();
            lib_writer
                .with_tx(|tx| {
                    tx.execute(
                        "UPDATE chats SET header_raw = '{\"rev\":2}', revision = 2 WHERE file_name = 'snap-chat'",
                        [],
                    )
                    .map_err(|e| map_sqlite_error("update rev 2", e))?;
                    tx.execute(
                        "UPDATE chat_messages SET mes = 'v2-msg', raw_json = '{\"mes\":\"v2-msg\"}' WHERE msg_idx = 0",
                        [],
                    )
                    .map_err(|e| map_sqlite_error("update v2 msg", e))?;
                    Ok(())
                })
                .expect("commit rev 2");
            wc_w.wait();
        });

        let (rev, mes): (i64, String) = library
            .with_read(|conn| {
                let (chat_id, rev): (i64, i64) = conn
                    .query_row(
                        "SELECT id, revision FROM chats WHERE file_name = 'snap-chat'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(|e| map_sqlite_error("read rev", e))?;
                // Let the writer commit rev 2 BEFORE our second SELECT in this closure.
                header_read.wait();
                write_committed.wait();
                let mes: String = conn
                    .query_row(
                        "SELECT mes FROM chat_messages WHERE chat_id = ?1 AND msg_idx = 0",
                        [chat_id],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("read msg", e))?;
                Ok((rev, mes))
            })
            .expect("snapshot read");

        writer_thread.join().expect("join writer");
        assert_eq!(rev, 1);
        assert_eq!(
            mes, "v1-msg",
            "second SELECT in with_read must observe the exact same rev-1 snapshot as the first SELECT"
        );

        // A fresh read now sees rev 2 consistently.
        let (rev2, mes2): (i64, String) = library
            .with_read(|conn| {
                let (chat_id, rev): (i64, i64) = conn
                    .query_row(
                        "SELECT id, revision FROM chats WHERE file_name = 'snap-chat'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(|e| map_sqlite_error("read rev2", e))?;
                let mes: String = conn
                    .query_row(
                        "SELECT mes FROM chat_messages WHERE chat_id = ?1 AND msg_idx = 0",
                        [chat_id],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("read msg2", e))?;
                Ok((rev, mes))
            })
            .expect("fresh read");
        assert_eq!(rev2, 2);
        assert_eq!(mes2, "v2-msg");
    }

    #[test]
    fn startup_recovers_original_library_from_both_archive_swap_crash_breakpoints() {
        // Seed an original database with durable user data.
        let seed_original = |root: &Path| {
            let lib = SqliteLibrary::open(root).expect("open original");
            lib.set_meta("user_marker", "original-durable-value")
                .expect("write marker");
            lib.close_all_connections().expect("close original");
        };

        // Breakpoint 1: Process exited AFTER moving `library.db` -> `library.db.import-prev`
        // and BEFORE moving `library.db.import-candidate` -> `library.db`.
        {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            seed_original(root);

            let private = root.join("_tauritavern");
            let live = private.join("library.db");
            let prev = private.join(SQLITE_IMPORT_PREVIOUS_FILE);
            let cand = private.join(SQLITE_IMPORT_CANDIDATE_FILE);
            let state = private.join(SQLITE_IMPORT_STATE_FILE);

            fs::rename(&live, &prev).unwrap();
            fs::write(&cand, b"partial-candidate").unwrap();
            fs::write(&state, r#"{"phase":"swapping","had_previous":true}"#).unwrap();
            assert!(!live.exists());

            // Fresh startup must restore original DB (NOT create an empty DB!) and be writable.
            let reopened = SqliteLibrary::open(root).expect("recover from breakpoint 1");
            assert_eq!(
                reopened.get_meta("user_marker").unwrap().as_deref(),
                Some("original-durable-value")
            );
            reopened
                .set_meta("post_recovery_write", "ok-1")
                .expect("recovered DB must be writable");
            assert!(!state.exists());
            assert!(!prev.exists());
            assert!(!cand.exists());
        }

        // Breakpoint 2: Process exited AFTER moving candidate into `library.db` and writing
        // `phase = "verifying"`, BEFORE `finalize` verified and cleared state marker.
        {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            seed_original(root);

            let private = root.join("_tauritavern");
            let live = private.join("library.db");
            let prev = private.join(SQLITE_IMPORT_PREVIOUS_FILE);
            let state = private.join(SQLITE_IMPORT_STATE_FILE);

            fs::rename(&live, &prev).unwrap();
            // Simulate unverified (even corrupt!) candidate sitting at live path.
            fs::write(&live, b"unverified-corrupt-candidate").unwrap();
            fs::write(&state, r#"{"phase":"verifying","had_previous":true}"#).unwrap();

            // Fresh startup must discard unverified candidate, restore original DB, and be writable.
            let reopened = SqliteLibrary::open(root).expect("recover from breakpoint 2");
            assert_eq!(
                reopened.get_meta("user_marker").unwrap().as_deref(),
                Some("original-durable-value")
            );
            reopened
                .set_meta("post_recovery_write", "ok-2")
                .expect("recovered DB must be writable");
            assert!(!state.exists());
            assert!(!prev.exists());
        }
    }

    #[test]
    fn with_write_refuses_writes_while_quarantined_or_import_state_marker_exists() {
        let temp = tempfile::tempdir().unwrap();
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        lib.set_meta("before", "ok").expect("initial write ok");

        // 1. Presence of uncommitted import state marker alone blocks writes.
        let state_path = temp
            .path()
            .join("_tauritavern")
            .join(SQLITE_IMPORT_STATE_FILE);
        fs::write(&state_path, r#"{"phase":"verifying","had_previous":true}"#).unwrap();
        let err = lib
            .set_meta("blocked_by_marker", "nope")
            .expect_err("write must fail while import-state.json exists");
        let msg = err.to_string();
        assert!(msg.contains(SQLITE_IMPORT_STATE_FILE), "got: {msg}");
        assert!(msg.contains(SQLITE_IMPORT_PREVIOUS_FILE), "got: {msg}");

        // Removing marker without quarantine allows writes again.
        fs::remove_file(&state_path).unwrap();
        lib.set_meta("after_marker_removed", "ok")
            .expect("write resumes after marker removed");

        // 2. Permanent write-quarantine blocks both writes and reopen_and_verify.
        lib.quarantine_writes("injected unrecoverable rollback");
        let q_err = lib
            .set_meta("blocked_by_quarantine", "nope")
            .expect_err("write must fail once quarantined");
        assert!(q_err.to_string().contains("write-quarantined"));
        let r_err = lib
            .reopen_and_verify()
            .expect_err("reopen must fail once quarantined");
        assert!(r_err.to_string().contains("write-quarantined"));
        assert!(lib.write_quarantine_reason().is_some());
    }

    #[test]
    fn legacy_v2_without_conflicts_table_upgrades_idempotently_to_v3() {
        let temp = tempfile::tempdir().unwrap();
        let lib = SqliteLibrary::open(temp.path()).expect("open fresh sqlite");
        lib.set_meta("keep_me", "yes").unwrap();
        lib.with_write(|conn| {
            conn.execute("DROP TABLE chat_store_kv_v1_conflicts", [])
                .map_err(|e| map_sqlite_error("drop conflicts table", e))?;
            conn.execute(
                "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('schema_version', '2')",
                [],
            )
            .map_err(|e| map_sqlite_error("downgrade schema_version meta", e))?;
            conn.execute(
                "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('flat_migration_state', 'completed')",
                [],
            )
            .map_err(|e| map_sqlite_error("mark migration completed", e))?;
            conn.pragma_update(None, "user_version", 2i64)
                .map_err(|e| map_sqlite_error("downgrade user_version", e))?;
            Ok(())
        })
        .unwrap();
        lib.close_all_connections().unwrap();
        drop(lib);

        // Reopening a legacy v2 DB without `chat_store_kv_v1_conflicts` must upgrade cleanly.
        let reopened = SqliteLibrary::open(temp.path()).expect("upgrade legacy v2 to v3");
        let uv: i64 = reopened
            .with_read(|conn| {
                conn.pragma_query_value(None, "user_version", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read user_version", e))
            })
            .unwrap();
        assert_eq!(uv, schema::SCHEMA_VERSION);
        assert_eq!(
            reopened.get_meta("keep_me").unwrap().as_deref(),
            Some("yes")
        );
        assert_eq!(
            reopened
                .unresolved_v1_kv_conflicts()
                .expect("conflicts query must succeed after upgrade"),
            Vec::new()
        );
        assert_eq!(
            reopened.legacy_unverified_cleanup_paths().unwrap(),
            Vec::<String>::new()
        );
        reopened
            .set_meta("after_upgrade", "ok")
            .expect("upgraded DB is writable");
    }

    #[test]
    fn recover_interrupted_sqlite_import_handles_no_previous_orphan_missing_and_corrupt_state() {
        // 1. had_previous = false discards unverified live + candidate + sidecars + state.
        {
            let temp = tempfile::tempdir().unwrap();
            let private = temp.path().join("_tauritavern");
            fs::create_dir_all(&private).unwrap();
            let live = private.join("library.db");
            let cand = private.join(SQLITE_IMPORT_CANDIDATE_FILE);
            let state = private.join(SQLITE_IMPORT_STATE_FILE);
            let wal = sqlite_sidecar_paths(&live)[0].clone();
            fs::write(&live, b"unverified-live").unwrap();
            fs::write(&cand, b"unverified-candidate").unwrap();
            fs::write(&wal, b"stale-wal").unwrap();
            fs::write(&state, r#"{"phase":"verifying","had_previous":false}"#).unwrap();

            assert!(recover_interrupted_sqlite_import(&live).unwrap());
            assert!(!live.exists());
            assert!(!cand.exists());
            assert!(!wal.exists());
            assert!(!state.exists());
        }

        // 2. Missing state file with orphan previous_db and no live auto-restores previous_db.
        {
            let temp = tempfile::tempdir().unwrap();
            let lib = SqliteLibrary::open(temp.path()).unwrap();
            lib.set_meta("orphan_marker", "restored-ok").unwrap();
            lib.close_all_connections().unwrap();
            drop(lib);

            let private = temp.path().join("_tauritavern");
            let live = private.join("library.db");
            let prev = private.join(SQLITE_IMPORT_PREVIOUS_FILE);
            let cand = private.join(SQLITE_IMPORT_CANDIDATE_FILE);
            fs::rename(&live, &prev).unwrap();
            fs::write(&cand, b"leftover-candidate").unwrap();
            assert!(!live.exists());

            assert!(recover_interrupted_sqlite_import(&live).unwrap());
            assert!(live.is_file());
            assert!(!prev.exists());
            assert!(!cand.exists());

            let reopened = SqliteLibrary::open(temp.path()).unwrap();
            assert_eq!(
                reopened.get_meta("orphan_marker").unwrap().as_deref(),
                Some("restored-ok")
            );
        }

        // 3. had_previous = true with BOTH live and previous_db missing fails fast.
        {
            let temp = tempfile::tempdir().unwrap();
            let private = temp.path().join("_tauritavern");
            fs::create_dir_all(&private).unwrap();
            let live = private.join("library.db");
            let state = private.join(SQLITE_IMPORT_STATE_FILE);
            fs::write(&state, r#"{"phase":"swapping","had_previous":true}"#).unwrap();

            let err = recover_interrupted_sqlite_import(&live)
                .expect_err("missing both live and previous_db must fail fast");
            assert!(matches!(err, DomainError::InternalError(_)), "got: {err:?}");
            assert!(
                state.is_file(),
                "state file must remain on unrecoverable error"
            );
        }

        // 4. Corrupt state JSON (and state missing boolean had_previous) errors WITHOUT deleting previous_db.
        for bad_state in ["{not-json", r#"{"phase":"swapping"}"#] {
            let temp = tempfile::tempdir().unwrap();
            let private = temp.path().join("_tauritavern");
            fs::create_dir_all(&private).unwrap();
            let live = private.join("library.db");
            let prev = private.join(SQLITE_IMPORT_PREVIOUS_FILE);
            let state = private.join(SQLITE_IMPORT_STATE_FILE);
            fs::write(&prev, b"precious-previous-db").unwrap();
            fs::write(&state, bad_state).unwrap();

            let err = recover_interrupted_sqlite_import(&live)
                .expect_err("corrupt or incomplete state JSON must fail");
            assert!(matches!(err, DomainError::InternalError(_)), "got: {err:?}");
            assert_eq!(
                fs::read(&prev).unwrap(),
                b"precious-previous-db",
                "previous_db must NOT be deleted on corrupt state JSON"
            );
        }
    }

    #[test]
    fn reopen_and_verify_on_corrupt_db_does_not_store_bad_writer_and_allows_rollback() {
        let temp = tempfile::tempdir().unwrap();
        let library = SqliteLibrary::open(temp.path()).unwrap();
        library.set_meta("good_marker", "intact").unwrap();
        // Seed a large payload so the DB spans multiple pages and page 1 stays intact
        // when we corrupt a trailing data page for PRAGMA quick_check.
        let large_value = "A".repeat(32 * 1024);
        library.set_meta("big_blob", &large_value).unwrap();
        library.close_all_connections().unwrap();

        let backup_good = temp.path().join("good-backup.db");
        fs::copy(library.db_path(), &backup_good).unwrap();

        // Case A: non-SQLite garbage file fails open_writer_connection and leaves writer = None.
        let epoch_before_a = library.reopen_epoch();
        fs::write(library.db_path(), b"completely corrupt garbage").unwrap();
        assert!(library.reopen_and_verify().is_err());
        assert!(library.writer.lock().unwrap().is_none());
        assert_eq!(library.reopen_epoch(), epoch_before_a);

        // Case B: corrupt B-tree page passes open_writer_connection (header/user_version intact)
        // but fails PRAGMA quick_check -> returns InvalidData and MUST NOT store bad connection.
        fs::copy(&backup_good, library.db_path()).unwrap();
        let mut db_bytes = fs::read(library.db_path()).unwrap();
        let len = db_bytes.len();
        assert!(len >= 16_384, "expected multi-page DB, got {len} bytes");
        // Corrupt the interior of the final data page (leaving page 1 header untouched).
        for byte in &mut db_bytes[len - 4096..len - 2048] {
            *byte ^= 0xFF;
        }
        fs::write(library.db_path(), &db_bytes).unwrap();

        let epoch_before_b = library.reopen_epoch();
        let err = library
            .reopen_and_verify()
            .expect_err("corrupt data page must fail quick_check");
        assert!(
            matches!(
                err,
                DomainError::InvalidData(_) | DomainError::InternalError(_)
            ),
            "got: {err:?}"
        );
        assert!(
            library.writer.lock().unwrap().is_none(),
            "bad connection must NOT be stored into self.writer"
        );
        assert_eq!(library.reopen_epoch(), epoch_before_b);

        // Restoring the good backup and calling reopen_and_verify succeeds cleanly.
        fs::copy(&backup_good, library.db_path()).unwrap();
        library.reopen_and_verify().expect("reopen restored DB");
        assert!(library.writer.lock().unwrap().is_some());
        assert_eq!(
            library.get_meta("good_marker").unwrap().as_deref(),
            Some("intact")
        );
    }

    #[test]
    fn with_read_discards_old_epoch_reader_instead_of_returning_it_to_pool() {
        use std::sync::Barrier;

        let temp = tempfile::tempdir().unwrap();
        let library = SqliteLibrary::open(temp.path()).unwrap();
        library.set_meta("epoch_test", "v1").unwrap();
        assert!(library.readers.lock().unwrap().is_empty());

        let reader_entered = Arc::new(Barrier::new(2));
        let epoch_advanced = Arc::new(Barrier::new(2));
        let lib_reader = Arc::clone(&library);
        let b_enter = Arc::clone(&reader_entered);
        let b_advance = Arc::clone(&epoch_advanced);

        let handle = std::thread::spawn(move || {
            lib_reader
                .with_read(|conn| {
                    let val: Option<String> = read_meta_on_conn(conn, "epoch_test")?;
                    b_enter.wait();
                    b_advance.wait();
                    Ok(val)
                })
                .expect("in-flight read succeeds")
        });

        reader_entered.wait();
        let epoch_before = library.reopen_epoch();
        library.drop_all_connections_unverified().unwrap();
        library.reopen_and_verify().unwrap();
        assert!(library.reopen_epoch() > epoch_before);
        epoch_advanced.wait();

        assert_eq!(handle.join().unwrap().as_deref(), Some("v1"));
        assert_eq!(
            library.readers.lock().unwrap().len(),
            0,
            "reader checked out under old reopen_epoch must be discarded, not returned to pool"
        );

        // A read at the current epoch DOES return its connection to the pool.
        assert_eq!(
            library.get_meta("epoch_test").unwrap().as_deref(),
            Some("v1")
        );
        assert_eq!(library.readers.lock().unwrap().len(), 1);
    }

    #[test]
    fn with_bulk_tx_restores_pragmas_and_rolls_back_on_error() {
        let temp = tempfile::tempdir().unwrap();
        let library = SqliteLibrary::open(temp.path()).unwrap();

        let err = library
            .with_bulk_tx::<(), _>(|tx| {
                let bulk_cache: i64 = tx
                    .pragma_query_value(None, "cache_size", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read bulk cache_size", e))?;
                let bulk_ckpt: i64 = tx
                    .pragma_query_value(None, "wal_autocheckpoint", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read bulk wal_autocheckpoint", e))?;
                assert_eq!(bulk_cache, BULK_MIGRATION_CACHE_SIZE_KIB);
                assert_eq!(bulk_ckpt, 0);

                set_meta_in_tx(tx, "should_rollback", "yes", "seed inside bulk tx")?;
                Err(DomainError::InvalidData("forced bulk abort".to_string()))
            })
            .expect_err("bulk tx should propagate closure error");
        assert!(matches!(err, DomainError::InvalidData(_)));

        // Transaction rolled back AND writer PRAGMAs were restored to defaults.
        assert_eq!(library.get_meta("should_rollback").unwrap(), None);
        let (restored_cache, restored_ckpt): (i64, i64) = library
            .with_write(|conn| {
                let cache: i64 = conn
                    .pragma_query_value(None, "cache_size", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read restored cache_size", e))?;
                let ckpt: i64 = conn
                    .pragma_query_value(None, "wal_autocheckpoint", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read restored wal_autocheckpoint", e))?;
                Ok((cache, ckpt))
            })
            .unwrap();
        assert_eq!(restored_cache, DEFAULT_CACHE_SIZE_KIB);
        assert_eq!(restored_ckpt, DEFAULT_WAL_AUTOCHECKPOINT);
    }
}
