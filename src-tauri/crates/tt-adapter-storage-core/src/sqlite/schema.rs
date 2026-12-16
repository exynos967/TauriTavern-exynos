use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use tt_domain::errors::DomainError;

use crate::chat_directory_identity::resolve_legacy_chat_dir_owner_map;

use super::{map_sqlite_error, now_epoch_ms};

pub const SCHEMA_VERSION: i64 = 3;
pub const META_V1_KV_UPGRADE_CONFLICTS: &str = "chat_store_kv_v1_conflicts";

/// Preserved v1→v2 `chat_store_kv` collision that could not be provably
/// disambiguated (e.g., edited after migration or lacking a trusted local backup).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatStoreKvUpgradeConflict {
    pub owner_identity: String,
    pub namespace: String,
    pub entry_key: String,
    pub candidate_owners: Vec<String>,
    pub raw_json: String,
    pub updated_at_ms: i64,
    pub backup_candidates: Option<BTreeMap<String, String>>,
    pub reason: String,
    pub recorded_at_ms: i64,
}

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

CREATE TABLE IF NOT EXISTS chat_store_kv_v1_conflicts (
    owner_identity TEXT NOT NULL,
    namespace TEXT NOT NULL,
    entry_key TEXT NOT NULL,
    candidate_owners_json TEXT NOT NULL,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    backup_candidates_json TEXT,
    reason TEXT NOT NULL,
    recorded_at_ms INTEGER NOT NULL,
    PRIMARY KEY (owner_identity, namespace, entry_key)
);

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

pub(super) fn apply_migrations(conn: &mut Connection, db_path: &Path) -> Result<(), DomainError> {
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
        migrate_v1_to_v2_in_tx(&tx, db_path)?;
    }

    if current_version >= 1 && current_version < 3 {
        // Idempotently ensure `chat_store_kv_v1_conflicts` exists for legacy `user_version = 2`
        // databases created before that table was added (e.g. revision `33cac00e`).
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS chat_store_kv_v1_conflicts (
                owner_identity TEXT NOT NULL,
                namespace TEXT NOT NULL,
                entry_key TEXT NOT NULL,
                candidate_owners_json TEXT NOT NULL,
                raw_json TEXT NOT NULL,
                updated_at_ms INTEGER NOT NULL,
                backup_candidates_json TEXT,
                reason TEXT NOT NULL,
                recorded_at_ms INTEGER NOT NULL,
                PRIMARY KEY (owner_identity, namespace, entry_key)
            );",
        )
        .map_err(|error| {
            map_sqlite_error("Failed to ensure chat_store_kv_v1_conflicts table", error)
        })?;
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

struct LegacyV1KvRow {
    scope_kind: String,
    owner_identity: String,
    namespace: String,
    entry_key: String,
    raw_json: String,
    updated_at_ms: i64,
}

struct BackupKvEntry {
    raw_json: String,
    mtime_ms: i64,
}

type BackupKvKey = (String, String, String);
type BackupKvIndex = BTreeMap<BackupKvKey, BTreeMap<String, BackupKvEntry>>;

/// Upgrades a v1 database to v2:
/// - Adds `owner_key` to `chat_store_kv` primary key so character chat stores
///   are strictly isolated by `(owner_key, integrity)`.
/// - Non-colliding rows (`group` or character integrities owned by <=1 character)
///   ALWAYS treat the current v1 database as the sole source of truth and never
///   read or revert from legacy backups.
/// - Colliding character rows (`>=2` distinct characters sharing `integrity`)
///   are NEVER broadcast/copied across owners. Per-owner values are restored from
///   backup ONLY when a trusted local backup under `<data_root>/_tauritavern/legacy-flat-backup-*`
///   proves exact pre-collision provenance and no post-migration edit occurred.
///   Any ambiguous collision is preserved verbatim in `chat_store_kv_v1_conflicts`
///   and explicitly reported in `schema_meta[chat_store_kv_v1_conflicts]`.
fn migrate_v1_to_v2_in_tx(tx: &Transaction<'_>, db_path: &Path) -> Result<(), DomainError> {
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
         CREATE TABLE IF NOT EXISTS chat_store_kv_v1_conflicts (
             owner_identity TEXT NOT NULL,
             namespace TEXT NOT NULL,
             entry_key TEXT NOT NULL,
             candidate_owners_json TEXT NOT NULL,
             raw_json TEXT NOT NULL,
             updated_at_ms INTEGER NOT NULL,
             backup_candidates_json TEXT,
             reason TEXT NOT NULL,
             recorded_at_ms INTEGER NOT NULL,
             PRIMARY KEY (owner_identity, namespace, entry_key)
         );",
    )
    .map_err(|error| map_sqlite_error("Failed to prepare chat_store_kv v2 tables", error))?;

    // Map each character integrity to its sorted distinct owner keys in current `chats`.
    let mut owners_by_integrity = BTreeMap::<String, Vec<String>>::new();
    {
        let mut stmt = tx
            .prepare(
                "SELECT DISTINCT integrity, owner_key
                 FROM chats
                 WHERE kind = 'character' AND integrity IS NOT NULL AND integrity != ''
                 ORDER BY integrity ASC, owner_key ASC",
            )
            .map_err(|error| {
                map_sqlite_error("Failed to query character chat integrities", error)
            })?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| {
                map_sqlite_error("Failed to scan character chat integrities", error)
            })?;
        for row in rows {
            let (integrity, owner_key) = row.map_err(|error| {
                map_sqlite_error("Failed to read character chat integrity row", error)
            })?;
            owners_by_integrity
                .entry(integrity)
                .or_default()
                .push(owner_key);
        }
    }

    // Load all existing v1 chat_store_kv rows (current DB is truth for which keys exist).
    let mut legacy_rows = Vec::<LegacyV1KvRow>::new();
    {
        let mut stmt = tx
            .prepare(
                "SELECT scope_kind, owner_identity, namespace, entry_key, raw_json, updated_at_ms
                 FROM chat_store_kv
                 ORDER BY scope_kind ASC, owner_identity ASC, namespace ASC, entry_key ASC",
            )
            .map_err(|error| map_sqlite_error("Failed to read legacy v1 chat_store_kv", error))?;
        let rows = stmt
            .query_map([], |row| {
                Ok(LegacyV1KvRow {
                    scope_kind: row.get(0)?,
                    owner_identity: row.get(1)?,
                    namespace: row.get(2)?,
                    entry_key: row.get(3)?,
                    raw_json: row.get(4)?,
                    updated_at_ms: row.get(5)?,
                })
            })
            .map_err(|error| map_sqlite_error("Failed to scan legacy v1 chat_store_kv", error))?;
        for row in rows {
            legacy_rows.push(row.map_err(|error| {
                map_sqlite_error("Failed to decode legacy v1 chat_store_kv row", error)
            })?);
        }
    }

    // Only consult a trusted local backup if there is at least one colliding character row.
    let has_any_collision = legacy_rows.iter().any(|row| {
        row.scope_kind == "character"
            && owners_by_integrity
                .get(&row.owner_identity)
                .is_some_and(|owners| owners.len() > 1)
    });
    let trusted_backup_index = if has_any_collision {
        resolve_trusted_local_backup_dir(tx, db_path)?
            .and_then(|backup_root| load_backup_character_store_index(&backup_root).ok())
    } else {
        None
    };

    let mut conflicts = Vec::<ChatStoreKvUpgradeConflict>::new();
    let now_ms = now_epoch_ms();

    for row in legacy_rows {
        if row.scope_kind == "group" {
            tx.execute(
                "INSERT INTO chat_store_kv_v2
                    (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
                 VALUES ('group', '', ?1, ?2, ?3, ?4, ?5)",
                params![
                    row.owner_identity,
                    row.namespace,
                    row.entry_key,
                    row.raw_json,
                    row.updated_at_ms
                ],
            )
            .map_err(|error| map_sqlite_error("Failed to migrate group chat_store_kv row", error))?;
            continue;
        }

        let owners = owners_by_integrity
            .get(&row.owner_identity)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        if owners.len() <= 1 {
            // Non-colliding: current DB is the sole source of truth.
            let owner_key = owners.first().map(String::as_str).unwrap_or("");
            tx.execute(
                "INSERT INTO chat_store_kv_v2
                    (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
                 VALUES ('character', ?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    owner_key,
                    row.owner_identity,
                    row.namespace,
                    row.entry_key,
                    row.raw_json,
                    row.updated_at_ms
                ],
            )
            .map_err(|error| {
                map_sqlite_error("Failed to migrate non-colliding character chat_store_kv row", error)
            })?;
            continue;
        }

        // Colliding integrity across >= 2 characters: only recover when a trusted local
        // backup proves exact pre-collision provenance and no post-migration edit occurred.
        let owner_set: BTreeSet<&str> = owners.iter().map(String::as_str).collect();
        let backup_key = (
            row.owner_identity.clone(),
            row.namespace.clone(),
            row.entry_key.clone(),
        );
        let matching_backup_entries: Option<BTreeMap<String, &BackupKvEntry>> =
            trusted_backup_index.as_ref().and_then(|index| {
                let per_owner = index.get(&backup_key)?;
                let filtered: BTreeMap<String, &BackupKvEntry> = per_owner
                    .iter()
                    .filter(|(owner, _)| owner_set.contains(owner.as_str()))
                    .map(|(owner, entry)| (owner.clone(), entry))
                    .collect();
                if filtered.is_empty() {
                    None
                } else {
                    Some(filtered)
                }
            });

        let provably_unedited_from_backup =
            matching_backup_entries.as_ref().is_some_and(|entries| {
                entries.values().any(|entry| {
                    entry.raw_json == row.raw_json && row.updated_at_ms <= entry.mtime_ms
                })
            });

        if provably_unedited_from_backup && let Some(entries) = matching_backup_entries {
            for (owner_key, entry) in entries {
                tx.execute(
                    "INSERT INTO chat_store_kv_v2
                        (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
                     VALUES ('character', ?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        owner_key,
                        row.owner_identity,
                        row.namespace,
                        row.entry_key,
                        entry.raw_json,
                        entry.mtime_ms
                    ],
                )
                .map_err(|error| {
                    map_sqlite_error("Failed to recover disambiguated chat_store_kv row", error)
                })?;
            }
        } else {
            let (reason, backup_candidates) = match matching_backup_entries {
                Some(entries) => (
                    "post_migration_edit_ambiguous".to_string(),
                    Some(
                        entries
                            .into_iter()
                            .map(|(owner, entry)| (owner, entry.raw_json.clone()))
                            .collect::<BTreeMap<String, String>>(),
                    ),
                ),
                None => ("missing_or_untrusted_backup".to_string(), None),
            };
            let conflict = ChatStoreKvUpgradeConflict {
                owner_identity: row.owner_identity,
                namespace: row.namespace,
                entry_key: row.entry_key,
                candidate_owners: owners.to_vec(),
                raw_json: row.raw_json,
                updated_at_ms: row.updated_at_ms,
                backup_candidates,
                reason,
                recorded_at_ms: now_ms,
            };
            let owners_json = serde_json::to_string(&conflict.candidate_owners).map_err(|e| {
                DomainError::InternalError(format!("Failed to serialize conflict owners: {e}"))
            })?;
            let backup_json = conflict
                .backup_candidates
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(|e| {
                    DomainError::InternalError(format!(
                        "Failed to serialize conflict backup candidates: {e}"
                    ))
                })?;
            tx.execute(
                "INSERT OR REPLACE INTO chat_store_kv_v1_conflicts (
                    owner_identity, namespace, entry_key, candidate_owners_json,
                    raw_json, updated_at_ms, backup_candidates_json, reason, recorded_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    conflict.owner_identity,
                    conflict.namespace,
                    conflict.entry_key,
                    owners_json,
                    conflict.raw_json,
                    conflict.updated_at_ms,
                    backup_json,
                    conflict.reason,
                    conflict.recorded_at_ms,
                ],
            )
            .map_err(|error| {
                map_sqlite_error(
                    "Failed to preserve ambiguous v1 chat_store_kv conflict",
                    error,
                )
            })?;
            conflicts.push(conflict);
        }
    }

    if !conflicts.is_empty() {
        let summary_json = serde_json::to_string(&conflicts).map_err(|e| {
            DomainError::InternalError(format!("Failed to serialize v1 KV conflict report: {e}"))
        })?;
        tx.execute(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
            params![META_V1_KV_UPGRADE_CONFLICTS, summary_json],
        )
        .map_err(|error| map_sqlite_error("Failed to record v1 KV upgrade conflicts", error))?;
        tracing::error!(
            conflict_count = conflicts.len(),
            "Preserved {} ambiguous v1 chat_store_kv collision(s) in chat_store_kv_v1_conflicts instead of silently copying or overwriting",
            conflicts.len()
        );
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

/// Validates that `schema_meta[flat_migration_backup_dir]` points to an actual local
/// `legacy-flat-backup-*` directory directly inside THIS library's `_tauritavern/` root.
/// Rejects foreign absolute paths carried inside imported Data Archives.
fn resolve_trusted_local_backup_dir(
    tx: &Transaction<'_>,
    db_path: &Path,
) -> Result<Option<PathBuf>, DomainError> {
    let backup_dir: Option<String> = tx
        .query_row(
            "SELECT value FROM schema_meta WHERE key = 'flat_migration_backup_dir'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| map_sqlite_error("Failed to read migration backup dir", error))?;
    let Some(raw_dir) = backup_dir else {
        return Ok(None);
    };
    let Some(private_root) = db_path.parent() else {
        return Ok(None);
    };
    let Ok(canon_private) = fs::canonicalize(private_root) else {
        return Ok(None);
    };
    let Ok(canon_backup) = fs::canonicalize(Path::new(&raw_dir)) else {
        return Ok(None);
    };
    let is_direct_child = canon_backup.parent() == Some(canon_private.as_path());
    let has_expected_prefix = canon_backup
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("legacy-flat-backup-"));
    if !is_direct_child || !has_expected_prefix || !canon_backup.join("default-user/chats").is_dir()
    {
        return Ok(None);
    }
    Ok(Some(canon_backup))
}

fn load_backup_character_store_index(backup_root: &Path) -> Result<BackupKvIndex, DomainError> {
    let backup_chats_dir = backup_root.join("default-user").join("chats");
    let (dir_owner_map, _) = resolve_legacy_chat_dir_owner_map(backup_root)?;
    let mut index = BackupKvIndex::new();

    let entries = fs::read_dir(&backup_chats_dir).map_err(|error| {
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
        if raw_dir_name.starts_with('.') {
            continue;
        }
        let owner_key = dir_owner_map
            .get(raw_dir_name)
            .map(String::as_str)
            .unwrap_or(raw_dir_name)
            .to_string();
        let store_root = char_dir.join(".tauritavern");
        if !store_root.is_dir() {
            continue;
        }
        for id_entry in fs::read_dir(&store_root).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read backup chat store {}: {}",
                store_root.display(),
                error
            ))
        })? {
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
            for ns_entry in fs::read_dir(&id_path).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to read backup store namespace dir {}: {}",
                    id_path.display(),
                    error
                ))
            })? {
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
                for kv_entry in fs::read_dir(&ns_path).map_err(|error| {
                    DomainError::InternalError(format!(
                        "Failed to read backup store kv dir {}: {}",
                        ns_path.display(),
                        error
                    ))
                })? {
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
                    let raw_json = fs::read_to_string(&kv_path).map_err(|error| {
                        DomainError::InternalError(format!(
                            "Failed to read backup store file {}: {}",
                            kv_path.display(),
                            error
                        ))
                    })?;
                    let _: serde::de::IgnoredAny =
                        serde_json::from_str(&raw_json).map_err(|error| {
                            DomainError::InvalidData(format!(
                                "Invalid JSON in backup store file {}: {}",
                                kv_path.display(),
                                error
                            ))
                        })?;
                    let mtime_ms = fs::metadata(&kv_path)
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0);
                    let key = (
                        owner_identity.to_string(),
                        namespace.to_string(),
                        entry_key.to_string(),
                    );
                    index
                        .entry(key)
                        .or_default()
                        .insert(owner_key.clone(), BackupKvEntry { raw_json, mtime_ms });
                }
            }
        }
    }
    Ok(index)
}
