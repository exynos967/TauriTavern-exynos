use std::fs;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use tt_domain::errors::DomainError;

use crate::chat_directory_identity::resolve_legacy_chat_dir_owner_map;

use super::map_sqlite_error;

pub const SCHEMA_VERSION: i64 = 2;

const SCHEMA_V1_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS schema_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- =========================================================================
-- Chats & Backups
-- =========================================================================
CREATE TABLE IF NOT EXISTS chats (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL CHECK(kind IN ('character', 'group')),
    owner_key TEXT NOT NULL,
    file_name TEXT NOT NULL,
    integrity TEXT,
    chat_id_hash TEXT,
    header_raw TEXT NOT NULL,
    chat_metadata_raw TEXT,
    message_count INTEGER NOT NULL DEFAULT 0,
    last_message_preview TEXT NOT NULL DEFAULT '',
    last_message_full TEXT NOT NULL DEFAULT '',
    last_message_date TEXT NOT NULL DEFAULT '',
    last_message_epoch_ms INTEGER NOT NULL DEFAULT 0,
    byte_size INTEGER NOT NULL DEFAULT 0,
    revision INTEGER NOT NULL DEFAULT 1,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    UNIQUE(kind, owner_key, file_name)
);

CREATE INDEX IF NOT EXISTS idx_chats_kind_owner_updated
    ON chats(kind, owner_key, updated_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_chats_integrity
    ON chats(integrity) WHERE integrity IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_chats_updated
    ON chats(updated_at_ms DESC);

CREATE TABLE IF NOT EXISTS chat_messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id INTEGER NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    msg_idx INTEGER NOT NULL,
    role TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    send_date TEXT NOT NULL DEFAULT '',
    mes TEXT NOT NULL DEFAULT '',
    raw_json TEXT NOT NULL,
    UNIQUE(chat_id, msg_idx)
);

CREATE INDEX IF NOT EXISTS idx_chat_messages_chat_idx
    ON chat_messages(chat_id, msg_idx);

CREATE VIRTUAL TABLE IF NOT EXISTS chat_messages_fts USING fts5(
    mes,
    name,
    content='chat_messages',
    content_rowid='id',
    tokenize='trigram'
);

CREATE TRIGGER IF NOT EXISTS trg_chat_messages_ai AFTER INSERT ON chat_messages BEGIN
    INSERT INTO chat_messages_fts(rowid, mes, name) VALUES (new.id, new.mes, new.name);
END;

CREATE TRIGGER IF NOT EXISTS trg_chat_messages_ad AFTER DELETE ON chat_messages BEGIN
    INSERT INTO chat_messages_fts(chat_messages_fts, rowid, mes, name)
    VALUES ('delete', old.id, old.mes, old.name);
END;

CREATE TRIGGER IF NOT EXISTS trg_chat_messages_au AFTER UPDATE ON chat_messages
WHEN old.mes IS NOT new.mes OR old.name IS NOT new.name BEGIN
    INSERT INTO chat_messages_fts(chat_messages_fts, rowid, mes, name)
    VALUES ('delete', old.id, old.mes, old.name);
    INSERT INTO chat_messages_fts(rowid, mes, name) VALUES (new.id, new.mes, new.name);
END;

CREATE TABLE IF NOT EXISTS chat_store_kv (
    scope_kind TEXT NOT NULL CHECK(scope_kind IN ('character', 'group')),
    owner_key TEXT NOT NULL DEFAULT '',
    owner_identity TEXT NOT NULL,
    namespace TEXT NOT NULL,
    entry_key TEXT NOT NULL,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (scope_kind, owner_key, owner_identity, namespace, entry_key)
);

CREATE INDEX IF NOT EXISTS idx_chat_store_kv_owner
    ON chat_store_kv(scope_kind, owner_key, owner_identity);

CREATE TABLE IF NOT EXISTS chat_backups (
    file_name TEXT PRIMARY KEY,
    backup_kind TEXT NOT NULL,
    prefix TEXT NOT NULL,
    source_name TEXT NOT NULL,
    content_sig TEXT NOT NULL,
    format TEXT NOT NULL,
    byte_size INTEGER NOT NULL,
    compressed_size INTEGER NOT NULL,
    message_count INTEGER NOT NULL,
    last_message_preview TEXT NOT NULL DEFAULT '',
    last_message_date TEXT NOT NULL DEFAULT '',
    created_at_ms INTEGER NOT NULL,
    payload BLOB NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_chat_backups_prefix_created
    ON chat_backups(prefix, created_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_chat_backups_created
    ON chat_backups(created_at_ms DESC);

-- =========================================================================
-- Settings, Core Config & Extension Store KV
-- =========================================================================
CREATE TABLE IF NOT EXISTS settings_sections (
    section TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS native_settings (
    key TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS settings_snapshots (
    id TEXT PRIMARY KEY,
    created_at_ms INTEGER NOT NULL,
    raw_json TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_settings_snapshots_created
    ON settings_snapshots(created_at_ms DESC);

CREATE TABLE IF NOT EXISTS groups (
    id TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS themes (
    name TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS quick_replies (
    name TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS secrets (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS prompt_cache (
    cache_key TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS llm_connections (
    id TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS mcp_servers (
    id TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    catalog_json TEXT,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS extension_kv (
    namespace TEXT NOT NULL,
    table_name TEXT NOT NULL,
    entry_key TEXT NOT NULL,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (namespace, table_name, entry_key)
);

-- =========================================================================
-- Userdata: Characters Metadata, World Info, Agent Records
-- =========================================================================
CREATE TABLE IF NOT EXISTS characters (
    avatar TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    chat_stem TEXT,
    shallow_json TEXT NOT NULL,
    full_card_json TEXT NOT NULL,
    png_size INTEGER NOT NULL DEFAULT 0,
    png_mtime_ms INTEGER NOT NULL DEFAULT 0,
    png_ctime_ms INTEGER NOT NULL DEFAULT 0,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS world_infos (
    name TEXT PRIMARY KEY,
    display_name TEXT NOT NULL DEFAULT '',
    extensions_raw TEXT NOT NULL DEFAULT '{}',
    raw_json TEXT NOT NULL,
    entry_count INTEGER NOT NULL DEFAULT 0,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS world_info_entries (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    world_name TEXT NOT NULL REFERENCES world_infos(name) ON DELETE CASCADE,
    uid TEXT NOT NULL,
    comment TEXT NOT NULL DEFAULT '',
    keys_text TEXT NOT NULL DEFAULT '',
    secondary_keys_text TEXT NOT NULL DEFAULT '',
    content TEXT NOT NULL DEFAULT '',
    entry_raw_json TEXT NOT NULL,
    entry_order INTEGER NOT NULL DEFAULT 0,
    UNIQUE(world_name, uid)
);

CREATE INDEX IF NOT EXISTS idx_world_info_entries_world_order
    ON world_info_entries(world_name, entry_order);

CREATE VIRTUAL TABLE IF NOT EXISTS world_info_entries_fts USING fts5(
    comment,
    keys_text,
    secondary_keys_text,
    content,
    content='world_info_entries',
    content_rowid='id',
    tokenize='trigram'
);

CREATE TRIGGER IF NOT EXISTS trg_world_info_entries_ai AFTER INSERT ON world_info_entries BEGIN
    INSERT INTO world_info_entries_fts(rowid, comment, keys_text, secondary_keys_text, content)
    VALUES (new.id, new.comment, new.keys_text, new.secondary_keys_text, new.content);
END;

CREATE TRIGGER IF NOT EXISTS trg_world_info_entries_ad AFTER DELETE ON world_info_entries BEGIN
    INSERT INTO world_info_entries_fts(world_info_entries_fts, rowid, comment, keys_text, secondary_keys_text, content)
    VALUES ('delete', old.id, old.comment, old.keys_text, old.secondary_keys_text, old.content);
END;

CREATE TRIGGER IF NOT EXISTS trg_world_info_entries_au AFTER UPDATE ON world_info_entries
WHEN old.comment IS NOT new.comment
  OR old.keys_text IS NOT new.keys_text
  OR old.secondary_keys_text IS NOT new.secondary_keys_text
  OR old.content IS NOT new.content BEGIN
    INSERT INTO world_info_entries_fts(world_info_entries_fts, rowid, comment, keys_text, secondary_keys_text, content)
    VALUES ('delete', old.id, old.comment, old.keys_text, old.secondary_keys_text, old.content);
    INSERT INTO world_info_entries_fts(rowid, comment, keys_text, secondary_keys_text, content)
    VALUES (new.id, new.comment, new.keys_text, new.secondary_keys_text, new.content);
END;

CREATE TABLE IF NOT EXISTS agent_profiles (
    id TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS agent_sessions (
    session_id TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS agent_session_meta (
    key TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS agent_session_messages (
    session_id TEXT NOT NULL REFERENCES agent_sessions(session_id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    raw_json TEXT NOT NULL,
    PRIMARY KEY (session_id, seq)
);

CREATE TABLE IF NOT EXISTS agent_runs (
    run_id TEXT PRIMARY KEY,
    scope_kind TEXT NOT NULL,
    scope_id TEXT NOT NULL,
    session_id TEXT,
    status TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    raw_json TEXT NOT NULL,
    summary_json TEXT,
    checkpoint_json TEXT,
    manifest_json TEXT,
    input_prompt_json TEXT,
    input_profile_json TEXT,
    input_persist_json TEXT
);

CREATE INDEX IF NOT EXISTS idx_agent_runs_scope_updated
    ON agent_runs(scope_kind, scope_id, updated_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_agent_runs_session_updated
    ON agent_runs(session_id, updated_at_ms DESC) WHERE session_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS agent_run_events (
    run_id TEXT NOT NULL REFERENCES agent_runs(run_id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    invocation_id TEXT,
    raw_json TEXT NOT NULL,
    PRIMARY KEY (run_id, seq)
);

CREATE INDEX IF NOT EXISTS idx_agent_run_events_invocation
    ON agent_run_events(run_id, invocation_id, seq) WHERE invocation_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS agent_run_invocations (
    run_id TEXT NOT NULL REFERENCES agent_runs(run_id) ON DELETE CASCADE,
    invocation_id TEXT NOT NULL,
    raw_json TEXT NOT NULL,
    PRIMARY KEY (run_id, invocation_id)
);

CREATE TABLE IF NOT EXISTS agent_run_tasks (
    run_id TEXT NOT NULL REFERENCES agent_runs(run_id) ON DELETE CASCADE,
    task_id TEXT NOT NULL,
    raw_json TEXT NOT NULL,
    PRIMARY KEY (run_id, task_id)
);

CREATE TABLE IF NOT EXISTS agent_persistent_state_manifests (
    workspace_key TEXT NOT NULL,
    state_id TEXT NOT NULL,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (workspace_key, state_id)
);
"#;

pub(super) fn apply_migrations(conn: &mut Connection) -> Result<(), DomainError> {
    let current_version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| map_sqlite_error("Failed to read SQLite user_version", error))?;

    if current_version > SCHEMA_VERSION {
        return Err(DomainError::InvalidData(format!(
            "Unsupported SQLite library schema version {} (runtime supports up to {})",
            current_version, SCHEMA_VERSION
        )));
    }

    if current_version == SCHEMA_VERSION {
        return Ok(());
    }

    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| map_sqlite_error("Failed to begin schema migration transaction", error))?;

    if current_version < 1 {
        tx.execute_batch(SCHEMA_V1_SQL)
            .map_err(|error| map_sqlite_error("Failed to apply SQLite schema", error))?;
    } else if current_version < 2 {
        migrate_v1_to_v2_in_tx(&tx)?;
    }

    tx.execute(
        "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('schema_version', ?1)",
        [SCHEMA_VERSION.to_string()],
    )
    .map_err(|error| map_sqlite_error("Failed to record SQLite schema_version", error))?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)
        .map_err(|error| map_sqlite_error("Failed to update SQLite user_version", error))?;

    tx.commit()
        .map_err(|error| map_sqlite_error("Failed to commit SQLite schema migration", error))?;

    Ok(())
}

/// Upgrades a v1 database to v2:
/// - Adds `owner_key` to `chat_store_kv` primary key so character chat stores
///   are strictly isolated by `(owner_key, integrity)` and never collide across
///   characters that imported chats sharing an integrity UUID.
/// - If a pre-migration flat backup directory is recorded in `schema_meta` and
///   still exists on disk, restores exact per-character `.tauritavern` store
///   values from the backup to heal any cross-character overwrites from v1.
fn migrate_v1_to_v2_in_tx(tx: &Transaction<'_>) -> Result<(), DomainError> {
    tx.execute_batch(
        "CREATE TABLE chat_store_kv_v2 (
             scope_kind TEXT NOT NULL CHECK(scope_kind IN ('character', 'group')),
             owner_key TEXT NOT NULL DEFAULT '',
             owner_identity TEXT NOT NULL,
             namespace TEXT NOT NULL,
             entry_key TEXT NOT NULL,
             raw_json TEXT NOT NULL,
             updated_at_ms INTEGER NOT NULL,
             PRIMARY KEY (scope_kind, owner_key, owner_identity, namespace, entry_key)
         );
         INSERT INTO chat_store_kv_v2
             (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
         SELECT scope_kind, '', owner_identity, namespace, entry_key, raw_json, updated_at_ms
         FROM chat_store_kv
         WHERE scope_kind = 'group';
         INSERT OR IGNORE INTO chat_store_kv_v2
             (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
         SELECT kv.scope_kind, c.owner_key, kv.owner_identity, kv.namespace, kv.entry_key, kv.raw_json, kv.updated_at_ms
         FROM chat_store_kv kv
         JOIN (
             SELECT DISTINCT owner_key, integrity
             FROM chats
             WHERE kind = 'character' AND integrity IS NOT NULL AND integrity != ''
         ) c ON c.integrity = kv.owner_identity
         WHERE kv.scope_kind = 'character';
         INSERT OR IGNORE INTO chat_store_kv_v2
             (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
         SELECT kv.scope_kind, '', kv.owner_identity, kv.namespace, kv.entry_key, kv.raw_json, kv.updated_at_ms
         FROM chat_store_kv kv
         WHERE kv.scope_kind = 'character'
           AND NOT EXISTS (
               SELECT 1 FROM chats c
               WHERE c.kind = 'character' AND c.integrity = kv.owner_identity
           );",
    )
    .map_err(|error| map_sqlite_error("Failed to upgrade chat_store_kv to v2", error))?;

    // Recover any cross-character colliding values from the legacy flat backup if available.
    let backup_dir: Option<String> = tx
        .query_row(
            "SELECT value FROM schema_meta WHERE key = 'flat_migration_backup_dir'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| map_sqlite_error("Failed to read migration backup dir", error))?;
    if let Some(dir) = backup_dir {
        let backup_chats = Path::new(&dir).join("default-user").join("chats");
        if backup_chats.is_dir() {
            recover_character_store_from_backup_in_tx(tx, &backup_chats)?;
        }
    }

    tx.execute_batch(
        "DROP TABLE chat_store_kv;
         ALTER TABLE chat_store_kv_v2 RENAME TO chat_store_kv;
         CREATE INDEX IF NOT EXISTS idx_chat_store_kv_owner
             ON chat_store_kv(scope_kind, owner_key, owner_identity);",
    )
    .map_err(|error| map_sqlite_error("Failed to finalize chat_store_kv v2 table", error))?;

    Ok(())
}

fn recover_character_store_from_backup_in_tx(
    tx: &Transaction<'_>,
    backup_chats_dir: &Path,
) -> Result<(), DomainError> {
    let dir_owner_map = backup_chats_dir
        .parent()
        .and_then(Path::parent)
        .and_then(|backup_root| resolve_legacy_chat_dir_owner_map(backup_root).ok())
        .map(|(map, _)| map)
        .unwrap_or_default();
    let entries = fs::read_dir(backup_chats_dir).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to read backup chats directory {}: {}",
            backup_chats_dir.display(),
            error
        ))
    })?;
    for char_entry in entries {
        let char_entry = char_entry.map_err(|error| {
            DomainError::InternalError(format!("Failed to enumerate backup chat entry: {error}"))
        })?;
        let char_dir = char_entry.path();
        if !char_dir.is_dir() {
            continue;
        }
        let Some(raw_dir_name) = char_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let owner_key = dir_owner_map
            .get(raw_dir_name)
            .map(String::as_str)
            .unwrap_or(raw_dir_name);
        let store_root = char_dir.join(".tauritavern");
        if !store_root.is_dir() {
            continue;
        }
        let identities = fs::read_dir(&store_root).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read backup chat store {}: {}",
                store_root.display(),
                error
            ))
        })?;
        for id_entry in identities {
            let id_entry = id_entry.map_err(|error| {
                DomainError::InternalError(format!("Failed to read backup store id: {error}"))
            })?;
            let id_path = id_entry.path();
            if !id_path.is_dir() {
                continue;
            }
            let Some(owner_identity) = id_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let namespaces = fs::read_dir(&id_path).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to read backup store namespace dir {}: {}",
                    id_path.display(),
                    error
                ))
            })?;
            for ns_entry in namespaces {
                let ns_entry = ns_entry.map_err(|error| {
                    DomainError::InternalError(format!("Failed to read backup store ns: {error}"))
                })?;
                let ns_path = ns_entry.path();
                if !ns_path.is_dir() {
                    continue;
                }
                let Some(namespace) = ns_path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let kv_files = fs::read_dir(&ns_path).map_err(|error| {
                    DomainError::InternalError(format!(
                        "Failed to read backup store kv dir {}: {}",
                        ns_path.display(),
                        error
                    ))
                })?;
                for kv_entry in kv_files {
                    let kv_entry = kv_entry.map_err(|error| {
                        DomainError::InternalError(format!(
                            "Failed to read backup store file entry: {error}"
                        ))
                    })?;
                    let kv_path = kv_entry.path();
                    if !kv_path.is_file()
                        || kv_path.extension().and_then(|e| e.to_str()) != Some("json")
                    {
                        continue;
                    }
                    let Some(entry_key) = kv_path.file_stem().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    let Ok(raw) = fs::read_to_string(&kv_path) else {
                        continue;
                    };
                    if serde_json::from_str::<serde_json::Value>(&raw).is_err() {
                        continue;
                    }
                    let mtime_ms = fs::metadata(&kv_path)
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0);
                    tx.execute(
                        "INSERT OR REPLACE INTO chat_store_kv_v2
                            (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
                         VALUES ('character', ?1, ?2, ?3, ?4, ?5, ?6)",
                        params![owner_key, owner_identity, namespace, entry_key, raw, mtime_ms],
                    )
                    .map_err(|error| {
                        map_sqlite_error("Failed to recover backup chat_store_kv row", error)
                    })?;
                }
            }
        }
    }
    Ok(())
}
