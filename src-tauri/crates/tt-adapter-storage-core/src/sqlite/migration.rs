use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::chat_jsonl::{
    HeaderMetadata, RecordPrefix, parse_header_integrity, parse_header_metadata,
};
use tt_contracts::settings::{
    APPEARANCE_FILE, CORE_FILE, LAYOUT_FILE, PERSONA_STATE_FILE, PRESETS_FILE,
};
use tt_domain::errors::DomainError;

use super::{SqliteLibrary, map_sqlite_error, now_epoch_ms};

pub const META_FLAT_MIGRATION_STATE: &str = "flat_migration_state";
pub const META_FLAT_MIGRATION_BACKUP_DIR: &str = "flat_migration_backup_dir";
pub const META_FLAT_MIGRATION_REPORT: &str = "flat_migration_report";
pub const MIGRATION_STATE_COMPLETED: &str = "completed";

const SETTINGS_SECTION_FILES: [(&str, &str); 5] = [
    ("appearance", APPEARANCE_FILE),
    ("presets", PRESETS_FILE),
    ("layout", LAYOUT_FILE),
    ("persona_state", PERSONA_STATE_FILE),
    ("core", CORE_FILE),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MigrationMode {
    /// First-run automatic migration from an existing flat `data_root`.
    StartupAutoMigrate,
    /// Incremental overlay import from a normalized legacy flat archive directory.
    ArchiveOverlayImport,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, Eq, PartialEq)]
pub struct CoreMigrationCounts {
    pub character_chats: usize,
    pub group_chats: usize,
    pub chat_messages: usize,
    pub chat_store_entries: usize,
    pub chat_backups: usize,
    pub settings_sections: usize,
    pub native_settings: usize,
    pub settings_snapshots: usize,
    pub groups: usize,
    pub themes: usize,
    pub quick_replies: usize,
    pub secrets: usize,
    pub prompt_cache: usize,
    pub llm_connections: usize,
    pub mcp_servers: usize,
    pub extension_kv: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, Eq, PartialEq)]
pub struct CoreMigrationSummary {
    pub counts: CoreMigrationCounts,
    pub settings_revision_sha256: Option<String>,
    pub chat_integrity_digest: String,
}

#[derive(Clone, Debug)]
pub struct ParsedChatMessageRow {
    pub msg_idx: i64,
    pub role: String,
    pub name: String,
    pub send_date: String,
    pub mes: String,
    pub raw_json: String,
}

#[derive(Clone, Debug)]
pub struct ParsedChatPayload {
    pub header_raw: String,
    pub chat_metadata_raw: Option<String>,
    pub integrity: Option<String>,
    pub chat_id_hash: Option<String>,
    pub messages: Vec<ParsedChatMessageRow>,
    pub last_message_preview: String,
    pub last_message_full: String,
    pub last_message_date: String,
    pub byte_size: i64,
}

pub fn truncate_preview(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let preview: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}...", preview)
    } else {
        preview
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub fn file_mtime_ms(path: &Path) -> i64 {
    fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_else(now_epoch_ms)
}

fn classify_role(role: Option<&str>, is_user: bool, is_system: bool) -> &'static str {
    if role == Some("tool") {
        "tool"
    } else if is_user {
        "user"
    } else if is_system {
        "system"
    } else {
        "assistant"
    }
}

/// Shared JSONL parser used by migration, SQLite chat repository and thin import codecs.
/// Preserves exact UTF-8 JSON record text while validating header and message structure.
pub fn parse_chat_jsonl_records(bytes: &[u8]) -> Result<ParsedChatPayload, DomainError> {
    let mut prefix = RecordPrefix::default();
    let mut header_raw: Option<String> = None;
    let mut chat_metadata_raw: Option<String> = None;
    let mut integrity: Option<String> = None;
    let mut chat_id_hash: Option<String> = None;
    let mut messages = Vec::new();

    for (line_idx, raw_line) in bytes.split(|&b| b == b'\n').enumerate() {
        let range = prefix.normalize(raw_line);
        if range.is_empty() {
            continue;
        }
        let record_bytes = &raw_line[range];
        let record_text = std::str::from_utf8(record_bytes).map_err(|error| {
            DomainError::InvalidData(format!(
                "Invalid UTF-8 in chat JSONL at line {}: {}",
                line_idx + 1,
                error
            ))
        })?;

        if header_raw.is_none() {
            let metadata = parse_header_metadata(record_bytes).map_err(|error| {
                DomainError::InvalidData(format!(
                    "Invalid chat header at line {}: {}",
                    line_idx + 1,
                    error
                ))
            })?;
            if let Some(meta_raw) = metadata {
                chat_metadata_raw = Some(meta_raw.get().to_string());
                if meta_raw.get().starts_with('{') {
                    let fields: HeaderMetadata =
                        serde_json::from_str(meta_raw.get()).map_err(|error| {
                            DomainError::InvalidData(format!(
                                "Invalid chat_metadata at line {}: {}",
                                line_idx + 1,
                                error
                            ))
                        })?;
                    chat_id_hash = fields.chat_id().ok().flatten();
                    integrity = fields.integrity;
                }
            } else {
                integrity = parse_header_integrity(record_bytes)?;
            }
            header_raw = Some(record_text.to_string());
            continue;
        }

        let value: serde_json::Map<String, serde_json::Value> = serde_json::from_str(record_text)
            .map_err(|error| {
            DomainError::InvalidData(format!(
                "Invalid chat message JSON at line {}: {}",
                line_idx + 1,
                error
            ))
        })?;
        let is_user = value
            .get("is_user")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let is_system = value
            .get("is_system")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let role_str = value.get("role").and_then(|v| v.as_str());
        let role = classify_role(role_str, is_user, is_system).to_string();
        let name = value
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let send_date = value
            .get("send_date")
            .map(|v| match v {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Number(n) => n.to_string(),
                _ => String::new(),
            })
            .unwrap_or_default();
        let mes = value
            .get("mes")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        messages.push(ParsedChatMessageRow {
            msg_idx: messages.len() as i64,
            role,
            name,
            send_date,
            mes,
            raw_json: record_text.to_string(),
        });
    }

    let header_raw = header_raw.unwrap_or_else(|| "{}".to_string());
    let (last_message_preview, last_message_full, last_message_date) =
        if let Some(last) = messages.last() {
            (
                truncate_preview(&last.mes, 400),
                last.mes.clone(),
                last.send_date.clone(),
            )
        } else {
            (String::new(), String::new(), String::new())
        };

    Ok(ParsedChatPayload {
        header_raw,
        chat_metadata_raw,
        integrity,
        chat_id_hash,
        messages,
        last_message_preview,
        last_message_full,
        last_message_date,
        byte_size: bytes.len() as i64,
    })
}

/// Detects whether `data_root` contains any legacy structured flat files that should
/// be migrated into SQLite.
pub fn has_legacy_flat_data(data_root: &Path) -> bool {
    let default_user = data_root.join("default-user");
    let private_root = data_root.join("_tauritavern");

    let direct_files = [
        default_user.join("settings.json"),
        default_user.join("tauritavern-settings.json"),
        default_user.join("secrets.json"),
        default_user.join("settings/appearance.json"),
        default_user.join("settings/presets.json"),
        default_user.join("settings/layout.json"),
        default_user.join("settings/persona-state.json"),
        default_user.join("settings/dynamic-theme.json"),
    ];
    if direct_files.iter().any(|path| path.is_file()) {
        return true;
    }

    let structured_dirs = [
        default_user.join("chats"),
        default_user.join("group chats"),
        default_user.join("groups"),
        default_user.join("themes"),
        default_user.join("QuickReplies"),
        default_user.join("worlds"),
        default_user.join("characters"),
        default_user.join("backups"),
        default_user.join("snapshots"),
        private_root.join("prompt-cache"),
        private_root.join("llm-connections"),
        private_root.join("mcp"),
        private_root.join("agent-profiles"),
        private_root.join("agent-workspaces"),
        private_root.join("extension-store"),
    ];

    structured_dirs.iter().any(|dir| dir_has_any_file(dir))
}

fn dir_has_any_file(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            return true;
        }
        if path.is_dir() && dir_has_any_file(&path) {
            return true;
        }
    }
    false
}

/// Creates a complete backup of legacy structured flat files before migration under
/// `<data_root>/_tauritavern/legacy-flat-backup-<timestamp>-<short_id>/`.
///
/// Physical media directories (`User Avatars`, `backgrounds`, `assets`, `user/images`,
/// `user/files`, `extensions/third-party`, `_css`) and `characters/*.png` pixel files
/// are never touched or duplicated.
pub fn create_legacy_flat_backup(data_root: &Path) -> Result<PathBuf, DomainError> {
    let ts = Utc::now().format("%Y%m%d-%H%M%S");
    let short_id = &Uuid::new_v4().simple().to_string()[..8];
    let backup_root = data_root
        .join("_tauritavern")
        .join(format!("legacy-flat-backup-{ts}-{short_id}"));
    fs::create_dir_all(&backup_root).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to create legacy flat backup directory {}: {}",
            backup_root.display(),
            error
        ))
    })?;

    let single_files = [
        "default-user/settings.json",
        "default-user/tauritavern-settings.json",
        "default-user/secrets.json",
        "default-user/user/cache/chat_aliases_v1.json",
    ];
    for rel in single_files {
        let src = data_root.join(rel);
        if src.is_file() {
            let dst = backup_root.join(rel);
            copy_single_file(&src, &dst)?;
        }
    }

    let structured_dirs = [
        "default-user/settings",
        "default-user/chats",
        "default-user/group chats",
        "default-user/groups",
        "default-user/themes",
        "default-user/QuickReplies",
        "default-user/worlds",
        "default-user/backups",
        "default-user/snapshots",
        "_tauritavern/prompt-cache",
        "_tauritavern/llm-connections",
        "_tauritavern/mcp",
        "_tauritavern/agent-profiles",
    ];
    for rel in structured_dirs {
        let src = data_root.join(rel);
        if src.is_dir() {
            copy_dir_recursive(&src, &backup_root.join(rel), &|_| true)?;
        }
    }

    // For extension-store, back up structured `kv/` trees only (skip binary `blobs/`).
    let ext_store = data_root.join("_tauritavern/extension-store");
    if ext_store.is_dir()
        && let Ok(namespaces) = fs::read_dir(&ext_store)
    {
        for entry in namespaces.flatten() {
            let ns_path = entry.path();
            let kv_dir = ns_path.join("kv");
            if kv_dir.is_dir() {
                let rel = kv_dir.strip_prefix(data_root).unwrap_or(&kv_dir);
                copy_dir_recursive(&kv_dir, &backup_root.join(rel), &|_| true)?;
            }
        }
    }

    // For agent-workspaces, back up JSON/JSONL structured records (leave physical workspace trees in place).
    let agent_ws = data_root.join("_tauritavern/agent-workspaces");
    if agent_ws.is_dir() {
        copy_dir_recursive(
            &agent_ws,
            &backup_root.join("_tauritavern/agent-workspaces"),
            &|path| {
                if path
                    .components()
                    .any(|c| c.as_os_str() == "workspace" || c.as_os_str() == "model-responses")
                {
                    return false;
                }
                matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("json" | "jsonl")
                )
            },
        )?;
    }

    let manifest = serde_json::json!({
        "kind": "tauritavern-legacy-flat-backup",
        "created_at_utc": Utc::now().to_rfc3339(),
        "source_data_root": data_root.display().to_string(),
        "note": "Automatic read-only backup created prior to SQLite primary storage migration."
    });
    fs::write(
        backup_root.join("BACKUP_MANIFEST.json"),
        serde_json::to_vec_pretty(&manifest).unwrap_or_default(),
    )
    .map_err(|error| {
        DomainError::InternalError(format!("Failed to write legacy backup manifest: {}", error))
    })?;

    Ok(backup_root)
}

fn copy_single_file(src: &Path, dst: &Path) -> Result<(), DomainError> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to create backup parent {}: {}",
                parent.display(),
                error
            ))
        })?;
    }
    fs::copy(src, dst).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to backup {} -> {}: {}",
            src.display(),
            dst.display(),
            error
        ))
    })?;
    Ok(())
}

fn copy_dir_recursive(
    src: &Path,
    dst: &Path,
    include_file: &dyn Fn(&Path) -> bool,
) -> Result<(), DomainError> {
    let entries = fs::read_dir(src).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to read directory {} for backup: {}",
            src.display(),
            error
        ))
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read dir entry in {}: {}",
                src.display(),
                error
            ))
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|error| {
            DomainError::InternalError(format!("Failed to inspect {}: {}", path.display(), error))
        })?;
        if file_type.is_symlink() {
            continue;
        }
        let target = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&path, &target, include_file)?;
        } else if file_type.is_file() && include_file(&path) {
            copy_single_file(&path, &target)?;
        }
    }
    Ok(())
}

/// Inserts or incrementally updates one parsed chat (header + messages) inside an active SQLite transaction.
/// Unchanged message rows are left untouched so FTS5 trigram indexes and WAL pages avoid full rebuilds.
pub fn upsert_parsed_chat_in_tx(
    tx: &Transaction<'_>,
    kind: &str,
    owner_key: &str,
    file_name: &str,
    parsed: &ParsedChatPayload,
    mtime_ms: i64,
) -> Result<i64, DomainError> {
    let existing_chat_id: Option<i64> = tx
        .query_row(
            "SELECT id FROM chats WHERE kind = ?1 AND owner_key = ?2 AND file_name = ?3",
            params![kind, owner_key, file_name],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| {
            map_sqlite_error("Failed to check existing chat row during upsert", error)
        })?;

    let chat_id = if let Some(chat_id) = existing_chat_id {
        tx.execute(
            "UPDATE chats
             SET integrity = ?1,
                 chat_id_hash = ?2,
                 header_raw = ?3,
                 chat_metadata_raw = ?4,
                 message_count = ?5,
                 last_message_preview = ?6,
                 last_message_full = ?7,
                 last_message_date = ?8,
                 last_message_epoch_ms = ?9,
                 byte_size = ?10,
                 updated_at_ms = ?11
             WHERE id = ?12",
            params![
                parsed.integrity,
                parsed.chat_id_hash,
                parsed.header_raw,
                parsed.chat_metadata_raw,
                parsed.messages.len() as i64,
                parsed.last_message_preview,
                parsed.last_message_full,
                parsed.last_message_date,
                mtime_ms,
                parsed.byte_size,
                mtime_ms,
                chat_id,
            ],
        )
        .map_err(|error| map_sqlite_error("Failed to update chat row", error))?;

        let mut existing_rows = HashMap::<i64, String>::new();
        {
            let mut select_stmt = tx
                .prepare_cached("SELECT msg_idx, raw_json FROM chat_messages WHERE chat_id = ?1")
                .map_err(|error| {
                    map_sqlite_error("Failed to prepare chat_messages diff scan", error)
                })?;
            let rows = select_stmt
                .query_map([chat_id], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|error| {
                    map_sqlite_error("Failed to scan existing chat_messages", error)
                })?;
            for row in rows {
                let (idx, raw) = row.map_err(|error| {
                    map_sqlite_error("Failed to read existing chat_message", error)
                })?;
                existing_rows.insert(idx, raw);
            }
        }

        let new_len = parsed.messages.len() as i64;
        if existing_rows.keys().any(|&idx| idx >= new_len) {
            tx.execute(
                "DELETE FROM chat_messages WHERE chat_id = ?1 AND msg_idx >= ?2",
                params![chat_id, new_len],
            )
            .map_err(|error| map_sqlite_error("Failed to delete truncated chat_messages", error))?;
        }

        let mut update_stmt = tx
            .prepare_cached(
                "UPDATE chat_messages
                 SET role = ?1, name = ?2, send_date = ?3, mes = ?4, raw_json = ?5
                 WHERE chat_id = ?6 AND msg_idx = ?7",
            )
            .map_err(|error| map_sqlite_error("Failed to prepare chat_messages update", error))?;
        let mut insert_stmt = tx
            .prepare_cached(
                "INSERT INTO chat_messages (chat_id, msg_idx, role, name, send_date, mes, raw_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .map_err(|error| map_sqlite_error("Failed to prepare chat_messages insert", error))?;

        for msg in &parsed.messages {
            match existing_rows.get(&msg.msg_idx) {
                Some(prev_raw) if prev_raw == &msg.raw_json => continue,
                Some(_) => {
                    update_stmt
                        .execute(params![
                            msg.role,
                            msg.name,
                            msg.send_date,
                            msg.mes,
                            msg.raw_json,
                            chat_id,
                            msg.msg_idx,
                        ])
                        .map_err(|error| {
                            map_sqlite_error("Failed to update changed chat_message row", error)
                        })?;
                }
                None => {
                    insert_stmt
                        .execute(params![
                            chat_id,
                            msg.msg_idx,
                            msg.role,
                            msg.name,
                            msg.send_date,
                            msg.mes,
                            msg.raw_json,
                        ])
                        .map_err(|error| {
                            map_sqlite_error("Failed to insert appended chat_message row", error)
                        })?;
                }
            }
        }
        chat_id
    } else {
        tx.execute(
            "INSERT INTO chats (
                kind, owner_key, file_name, integrity, chat_id_hash,
                header_raw, chat_metadata_raw, message_count,
                last_message_preview, last_message_full, last_message_date,
                last_message_epoch_ms, byte_size, revision, created_at_ms, updated_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 1, ?14, ?14)",
            params![
                kind,
                owner_key,
                file_name,
                parsed.integrity,
                parsed.chat_id_hash,
                parsed.header_raw,
                parsed.chat_metadata_raw,
                parsed.messages.len() as i64,
                parsed.last_message_preview,
                parsed.last_message_full,
                parsed.last_message_date,
                mtime_ms,
                parsed.byte_size,
                mtime_ms,
            ],
        )
        .map_err(|error| map_sqlite_error("Failed to insert chat row", error))?;

        let chat_id = tx.last_insert_rowid();
        let mut stmt = tx
            .prepare_cached(
                "INSERT INTO chat_messages (chat_id, msg_idx, role, name, send_date, mes, raw_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .map_err(|error| map_sqlite_error("Failed to prepare chat_messages insert", error))?;
        for msg in &parsed.messages {
            stmt.execute(params![
                chat_id,
                msg.msg_idx,
                msg.role,
                msg.name,
                msg.send_date,
                msg.mes,
                msg.raw_json,
            ])
            .map_err(|error| map_sqlite_error("Failed to insert chat_message row", error))?;
        }
        chat_id
    };

    Ok(chat_id)
}

/// Migrates all `tt-adapter-storage-core` structured flat files from `source_root`
/// into SQLite inside the caller's transaction, verifying record counts and digests
/// before returning.
pub fn migrate_core_flat_data_in_tx(
    tx: &Transaction<'_>,
    source_root: &Path,
    mode: MigrationMode,
) -> Result<CoreMigrationSummary, DomainError> {
    let default_user = source_root.join("default-user");
    let private_root = source_root.join("_tauritavern");
    let mut counts = CoreMigrationCounts::default();
    let mut expected_chat_digests: Vec<String> = Vec::new();

    // 1. Character chats + per-chat extension store
    let chats_dir = default_user.join("chats");
    if chats_dir.is_dir() {
        let mut char_dirs: Vec<PathBuf> = fs::read_dir(&chats_dir)
            .map_err(|e| DomainError::InternalError(format!("Failed to read chats dir: {e}")))?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| path.is_dir())
            .collect();
        char_dirs.sort();

        for char_dir in char_dirs {
            let Some(owner_key) = char_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if owner_key.starts_with('.') {
                continue;
            }
            let mut chat_files: Vec<PathBuf> = fs::read_dir(&char_dir)
                .map_err(|e| {
                    DomainError::InternalError(format!(
                        "Failed to read character chat dir {}: {e}",
                        char_dir.display()
                    ))
                })?
                .filter_map(|entry| entry.ok().map(|e| e.path()))
                .filter(|path| {
                    path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("jsonl")
                })
                .collect();
            chat_files.sort();

            for file_path in chat_files {
                let Some(stem) = file_path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let bytes = fs::read(&file_path).map_err(|e| {
                    DomainError::InternalError(format!(
                        "Failed to read chat file {}: {e}",
                        file_path.display()
                    ))
                })?;
                let parsed = parse_chat_jsonl_records(&bytes).map_err(|error| {
                    DomainError::InvalidData(format!(
                        "Migration failed parsing character chat {}: {}",
                        file_path.display(),
                        error
                    ))
                })?;
                let mtime_ms = file_mtime_ms(&file_path);
                upsert_parsed_chat_in_tx(tx, "character", owner_key, stem, &parsed, mtime_ms)?;
                counts.character_chats += 1;
                counts.chat_messages += parsed.messages.len();
                expected_chat_digests.push(format!(
                    "character|{}|{}|{}|{}",
                    owner_key,
                    stem,
                    parsed.integrity.as_deref().unwrap_or(""),
                    parsed.messages.len()
                ));
            }

            // Per-chat extension store: `<char_dir>/.tauritavern/<integrity>/<ns>/<key>.json`
            let store_root = char_dir.join(".tauritavern");
            if store_root.is_dir() {
                counts.chat_store_entries +=
                    import_chat_store_tree_in_tx(tx, "character", owner_key, &store_root, mode)?;
            }
        }
    }

    // 2. Group chats + group chat extension store
    let group_chats_dir = default_user.join("group chats");
    if group_chats_dir.is_dir() {
        let mut files: Vec<PathBuf> = fs::read_dir(&group_chats_dir)
            .map_err(|e| {
                DomainError::InternalError(format!("Failed to read group chats dir: {e}"))
            })?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| {
                path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("jsonl")
            })
            .collect();
        files.sort();

        for file_path in files {
            let Some(stem) = file_path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let bytes = fs::read(&file_path).map_err(|e| {
                DomainError::InternalError(format!(
                    "Failed to read group chat {}: {e}",
                    file_path.display()
                ))
            })?;
            let parsed = parse_chat_jsonl_records(&bytes).map_err(|error| {
                DomainError::InvalidData(format!(
                    "Migration failed parsing group chat {}: {}",
                    file_path.display(),
                    error
                ))
            })?;
            let mtime_ms = file_mtime_ms(&file_path);
            upsert_parsed_chat_in_tx(tx, "group", "", stem, &parsed, mtime_ms)?;
            counts.group_chats += 1;
            counts.chat_messages += parsed.messages.len();
            expected_chat_digests.push(format!(
                "group||{}|{}|{}",
                stem,
                parsed.integrity.as_deref().unwrap_or(""),
                parsed.messages.len()
            ));
        }

        let store_root = group_chats_dir.join(".tauritavern");
        if store_root.is_dir() {
            counts.chat_store_entries +=
                import_chat_store_tree_in_tx(tx, "group", "", &store_root, mode)?;
        }
    }

    // 3. Chat backups + Settings snapshots (`default-user/backups/` & legacy `snapshots/`)
    let backups_dir = default_user.join("backups");
    if backups_dir.is_dir() {
        let mut files: Vec<PathBuf> = fs::read_dir(&backups_dir)
            .map_err(|e| DomainError::InternalError(format!("Failed to read backups dir: {e}")))?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| path.is_file())
            .collect();
        files.sort();

        for file_path in files {
            let Some(name) = file_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with(".tmp-") {
                continue;
            }
            if name.starts_with("settings_") && name.ends_with(".json") {
                let raw = read_utf8_json_file(&file_path)?;
                let mtime_ms = file_mtime_ms(&file_path);
                tx.execute(
                    "INSERT OR REPLACE INTO settings_snapshots (id, created_at_ms, raw_json)
                     VALUES (?1, ?2, ?3)",
                    params![name, mtime_ms, raw],
                )
                .map_err(|e| map_sqlite_error("Failed to insert settings_snapshot", e))?;
                counts.settings_snapshots += 1;
            } else if name.ends_with(".jsonl") || name.ends_with(".jsonl.zst") {
                import_chat_backup_file_in_tx(tx, &file_path, name)?;
                counts.chat_backups += 1;
            }
        }
    }
    let legacy_snapshots_dir = default_user.join("snapshots");
    if legacy_snapshots_dir.is_dir() {
        for file_path in sorted_json_files(&legacy_snapshots_dir)? {
            let Some(name) = file_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let raw = read_utf8_json_file(&file_path)?;
            let mtime_ms = file_mtime_ms(&file_path);
            tx.execute(
                "INSERT OR IGNORE INTO settings_snapshots (id, created_at_ms, raw_json)
                 VALUES (?1, ?2, ?3)",
                params![name, mtime_ms, raw],
            )
            .map_err(|e| map_sqlite_error("Failed to insert legacy settings_snapshot", e))?;
            counts.settings_snapshots += 1;
        }
    }

    // 4. User settings 5-sections (exact raw bytes preserved) + native settings
    let mut section_digests = [[0u8; 32]; 5];
    let mut any_section = false;
    for (idx, (section_key, rel_path)) in SETTINGS_SECTION_FILES.iter().enumerate() {
        let file_path = default_user.join(rel_path);
        if file_path.is_file() {
            let bytes = fs::read(&file_path).map_err(|e| {
                DomainError::InternalError(format!(
                    "Failed to read settings section {}: {e}",
                    file_path.display()
                ))
            })?;
            let text = String::from_utf8(bytes).map_err(|e| {
                DomainError::InvalidData(format!(
                    "Settings section {} is not valid UTF-8: {e}",
                    file_path.display()
                ))
            })?;
            let digest: [u8; 32] = Sha256::digest(text.as_bytes()).into();
            section_digests[idx] = digest;
            let hex = sha256_hex(text.as_bytes());
            let mtime_ms = file_mtime_ms(&file_path);
            tx.execute(
                "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![section_key, text, hex, mtime_ms],
            )
            .map_err(|e| map_sqlite_error("Failed to insert settings_section", e))?;
            counts.settings_sections += 1;
            any_section = true;
        } else {
            section_digests[idx] = Sha256::digest(b"").into();
        }
    }
    let settings_revision_sha256 = if any_section {
        let mut hasher = Sha256::new();
        for digest in &section_digests {
            hasher.update(digest);
        }
        let hash_bytes = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for byte in hash_bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        Some(hex)
    } else {
        None
    };

    for (key, rel_path) in [
        ("tauritavern", "tauritavern-settings.json"),
        ("dynamic_theme", "settings/dynamic-theme.json"),
    ] {
        let file_path = default_user.join(rel_path);
        if file_path.is_file() {
            let raw = read_utf8_json_file(&file_path)?;
            let mtime_ms = file_mtime_ms(&file_path);
            tx.execute(
                "INSERT OR REPLACE INTO native_settings (key, raw_json, updated_at_ms)
                 VALUES (?1, ?2, ?3)",
                params![key, raw, mtime_ms],
            )
            .map_err(|e| map_sqlite_error("Failed to insert native_settings", e))?;
            counts.native_settings += 1;
        }
    }

    // 5. Groups, Themes, QuickReplies, Secrets
    counts.groups = import_named_json_dir_in_tx(
        tx,
        &default_user.join("groups"),
        "INSERT OR REPLACE INTO groups (id, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
    )?;
    counts.themes = import_named_json_dir_in_tx(
        tx,
        &default_user.join("themes"),
        "INSERT OR REPLACE INTO themes (name, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
    )?;
    counts.quick_replies = import_named_json_dir_in_tx(
        tx,
        &default_user.join("QuickReplies"),
        "INSERT OR REPLACE INTO quick_replies (name, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
    )?;

    let secrets_path = default_user.join("secrets.json");
    if secrets_path.is_file() {
        let raw = read_utf8_json_file(&secrets_path)?;
        let mtime_ms = file_mtime_ms(&secrets_path);
        tx.execute(
            "INSERT OR REPLACE INTO secrets (id, raw_json, updated_at_ms) VALUES (1, ?1, ?2)",
            params![raw, mtime_ms],
        )
        .map_err(|e| map_sqlite_error("Failed to insert secrets", e))?;
        counts.secrets = 1;
    }

    // 6. Prompt cache, LLM connections, MCP servers, Extension Store KV
    counts.prompt_cache = import_named_json_dir_in_tx(
        tx,
        &private_root.join("prompt-cache"),
        "INSERT OR REPLACE INTO prompt_cache (cache_key, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
    )?;
    counts.llm_connections = import_named_json_dir_in_tx(
        tx,
        &private_root.join("llm-connections").join("connections"),
        "INSERT OR REPLACE INTO llm_connections (id, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
    )?;

    let mcp_root = private_root.join("mcp");
    let mcp_regs = mcp_root.join("registrations");
    if mcp_regs.is_dir() {
        let mcp_cats = mcp_root.join("catalogs");
        for file_path in sorted_json_files(&mcp_regs)? {
            let Some(stem) = file_path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let raw = read_utf8_json_file(&file_path)?;
            let catalog_path = mcp_cats.join(format!("{stem}.json"));
            let catalog_json = if catalog_path.is_file() {
                Some(read_utf8_json_file(&catalog_path)?)
            } else {
                None
            };
            let mtime_ms = file_mtime_ms(&file_path);
            tx.execute(
                "INSERT OR REPLACE INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![stem, raw, catalog_json, mtime_ms],
            )
            .map_err(|e| map_sqlite_error("Failed to insert mcp_server", e))?;
            counts.mcp_servers += 1;
        }
    }

    let ext_store_root = private_root.join("extension-store");
    if ext_store_root.is_dir() {
        counts.extension_kv = import_extension_kv_tree_in_tx(tx, &ext_store_root)?;
    }

    // 7. Verification gate inside transaction before committing
    expected_chat_digests.sort();
    let chat_integrity_digest = sha256_hex(expected_chat_digests.join("\n").as_bytes());
    if mode == MigrationMode::StartupAutoMigrate {
        verify_core_migration_in_tx(
            tx,
            &counts,
            settings_revision_sha256.as_deref(),
            &chat_integrity_digest,
        )?;
    }

    Ok(CoreMigrationSummary {
        counts,
        settings_revision_sha256,
        chat_integrity_digest,
    })
}

fn verify_core_migration_in_tx(
    tx: &Connection,
    expected: &CoreMigrationCounts,
    expected_settings_rev: Option<&str>,
    expected_chat_digest: &str,
) -> Result<(), DomainError> {
    let actual_char_chats: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM chats WHERE kind = 'character'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| map_sqlite_error("Verify character chats count", e))?;
    let actual_group_chats: i64 = tx
        .query_row("SELECT COUNT(*) FROM chats WHERE kind = 'group'", [], |r| {
            r.get(0)
        })
        .map_err(|e| map_sqlite_error("Verify group chats count", e))?;
    let actual_messages: i64 = tx
        .query_row("SELECT COUNT(*) FROM chat_messages", [], |r| r.get(0))
        .map_err(|e| map_sqlite_error("Verify chat messages count", e))?;

    if actual_char_chats as usize != expected.character_chats
        || actual_group_chats as usize != expected.group_chats
        || actual_messages as usize != expected.chat_messages
    {
        return Err(DomainError::InternalError(format!(
            "SQLite chat migration count verification mismatch: expected ({}, {}, {}), got ({}, {}, {})",
            expected.character_chats,
            expected.group_chats,
            expected.chat_messages,
            actual_char_chats,
            actual_group_chats,
            actual_messages
        )));
    }

    let mut stmt = tx
        .prepare(
            "SELECT kind, owner_key, file_name, COALESCE(integrity, ''), message_count
             FROM chats",
        )
        .map_err(|e| map_sqlite_error("Prepare chat digest verification", e))?;
    let mut actual_digests: Vec<String> = stmt
        .query_map([], |row| {
            Ok(format!(
                "{}|{}|{}|{}|{}",
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query chat digest verification", e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| map_sqlite_error("Collect chat digest verification", e))?;
    actual_digests.sort();
    let actual_chat_digest = sha256_hex(actual_digests.join("\n").as_bytes());
    if actual_chat_digest != expected_chat_digest {
        return Err(DomainError::InternalError(
            "SQLite chat integrity digest verification failed".to_string(),
        ));
    }

    if let Some(expected_rev) = expected_settings_rev {
        let mut by_section = BTreeMap::<String, Vec<u8>>::new();
        let mut stmt = tx
            .prepare("SELECT section, raw_json FROM settings_sections")
            .map_err(|e| map_sqlite_error("Prepare settings verification", e))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| map_sqlite_error("Query settings verification", e))?;
        for row in rows {
            let (section, raw) =
                row.map_err(|e| map_sqlite_error("Read settings verification row", e))?;
            by_section.insert(section, raw.into_bytes());
        }
        let mut hasher = Sha256::new();
        for (section_key, _) in SETTINGS_SECTION_FILES {
            let bytes = by_section
                .get(section_key)
                .map(Vec::as_slice)
                .unwrap_or(b"");
            let digest: [u8; 32] = Sha256::digest(bytes).into();
            hasher.update(digest);
        }
        let actual_rev: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if actual_rev != expected_rev {
            return Err(DomainError::InternalError(format!(
                "SQLite settings revision verification failed: expected {}, got {}",
                expected_rev, actual_rev
            )));
        }
    }

    Ok(())
}

fn import_chat_store_tree_in_tx(
    tx: &Transaction<'_>,
    scope_kind: &str,
    owner_key: &str,
    store_root: &Path,
    mode: MigrationMode,
) -> Result<usize, DomainError> {
    let mut inserted = 0usize;
    let owners = fs::read_dir(store_root).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to read chat store directory {}: {}",
            store_root.display(),
            error
        ))
    })?;
    let mut owner_paths = Vec::new();
    for entry in owners {
        let entry = entry.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to enumerate chat store directory {}: {}",
                store_root.display(),
                error
            ))
        })?;
        owner_paths.push(entry.path());
    }
    owner_paths.sort();

    for owner_path in owner_paths {
        if !owner_path.is_dir() {
            continue;
        }
        let Some(owner_identity) = owner_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let namespaces = fs::read_dir(&owner_path).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read chat store namespace dir {}: {}",
                owner_path.display(),
                error
            ))
        })?;
        let mut ns_paths = Vec::new();
        for entry in namespaces {
            let entry = entry.map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to enumerate chat store namespace dir {}: {}",
                    owner_path.display(),
                    error
                ))
            })?;
            ns_paths.push(entry.path());
        }
        ns_paths.sort();

        for ns_path in ns_paths {
            if !ns_path.is_dir() {
                continue;
            }
            let Some(namespace) = ns_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            for file_path in sorted_json_files(&ns_path)? {
                let Some(entry_key) = file_path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let raw = read_utf8_json_file(&file_path)?;
                let mtime_ms = file_mtime_ms(&file_path);
                let sql = match mode {
                    MigrationMode::StartupAutoMigrate => {
                        "INSERT INTO chat_store_kv
                            (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"
                    }
                    MigrationMode::ArchiveOverlayImport => {
                        "INSERT OR REPLACE INTO chat_store_kv
                            (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"
                    }
                };
                tx.execute(
                    sql,
                    params![
                        scope_kind,
                        owner_key,
                        owner_identity,
                        namespace,
                        entry_key,
                        raw,
                        mtime_ms
                    ],
                )
                .map_err(|error| match error {
                    rusqlite::Error::SqliteFailure(err, _)
                        if err.code == rusqlite::ErrorCode::ConstraintViolation =>
                    {
                        DomainError::InvalidData(format!(
                            "Conflicting chat_store_kv entry during migration: {scope_kind}/{owner_key}/{owner_identity}/{namespace}/{entry_key}"
                        ))
                    }
                    other => map_sqlite_error("Failed to insert chat_store_kv", other),
                })?;
                inserted += 1;
            }
        }
    }
    Ok(inserted)
}

fn import_chat_backup_file_in_tx(
    tx: &Transaction<'_>,
    file_path: &Path,
    file_name: &str,
) -> Result<(), DomainError> {
    let raw_bytes = fs::read(file_path).map_err(|e| {
        DomainError::InternalError(format!(
            "Failed to read chat backup {}: {e}",
            file_path.display()
        ))
    })?;
    let is_zst = file_name.ends_with(".zst");
    let decoded_bytes = if is_zst {
        let mut decoder = zstd::stream::read::Decoder::new(&raw_bytes[..]).map_err(|e| {
            DomainError::InvalidData(format!(
                "Failed to decode zstd backup {}: {e}",
                file_path.display()
            ))
        })?;
        let mut out = Vec::new();
        decoder.read_to_end(&mut out).map_err(|e| {
            DomainError::InvalidData(format!(
                "Failed to decompress zstd backup {}: {e}",
                file_path.display()
            ))
        })?;
        out
    } else {
        raw_bytes.clone()
    };

    let (message_count, last_preview, last_date) = match parse_chat_jsonl_records(&decoded_bytes) {
        Ok(parsed) => (
            parsed.messages.len() as i64,
            parsed.last_message_preview,
            parsed.last_message_date,
        ),
        Err(_) => (0, "Preview unavailable".to_string(), String::new()),
    };
    let compressed_payload = if is_zst {
        raw_bytes
    } else {
        zstd::stream::encode_all(&decoded_bytes[..], 1).map_err(|e| {
            DomainError::InternalError(format!("Failed to compress chat backup {file_name}: {e}"))
        })?
    };

    let logical_name = file_name.strip_suffix(".zst").unwrap_or(file_name);
    let backup_kind = if logical_name.starts_with("chat_group_") {
        "group"
    } else {
        "character"
    };
    let prefix = logical_name
        .rsplit_once('_')
        .map(|(p, _)| p)
        .unwrap_or(logical_name);
    let content_sig = sha256_hex(&decoded_bytes);
    let mtime_ms = file_mtime_ms(file_path);

    tx.execute(
        "INSERT OR REPLACE INTO chat_backups (
            file_name, backup_kind, prefix, source_name, content_sig, format,
            byte_size, compressed_size, message_count, last_message_preview,
            last_message_date, created_at_ms, payload
        ) VALUES (?1, ?2, ?3, ?4, ?5, 'zstd', ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            logical_name,
            backup_kind,
            prefix,
            logical_name,
            content_sig,
            decoded_bytes.len() as i64,
            compressed_payload.len() as i64,
            message_count,
            last_preview,
            last_date,
            mtime_ms,
            compressed_payload,
        ],
    )
    .map_err(|e| map_sqlite_error("Failed to insert chat_backup", e))?;
    Ok(())
}

fn import_extension_kv_tree_in_tx(
    tx: &Transaction<'_>,
    ext_store_root: &Path,
) -> Result<usize, DomainError> {
    let mut inserted = 0usize;
    let Ok(namespaces) = fs::read_dir(ext_store_root) else {
        return Ok(0);
    };
    for ns_entry in namespaces.flatten() {
        let ns_path = ns_entry.path();
        let kv_root = ns_path.join("kv");
        if !kv_root.is_dir() {
            continue;
        }
        let Some(namespace) = ns_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Ok(tables) = fs::read_dir(&kv_root) else {
            continue;
        };
        for table_entry in tables.flatten() {
            let table_path = table_entry.path();
            if !table_path.is_dir() {
                continue;
            }
            let Some(table_name) = table_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            for file_path in sorted_json_files(&table_path)? {
                let Some(entry_key) = file_path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let raw = read_utf8_json_file(&file_path)?;
                let mtime_ms = file_mtime_ms(&file_path);
                tx.execute(
                    "INSERT OR REPLACE INTO extension_kv
                        (namespace, table_name, entry_key, raw_json, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![namespace, table_name, entry_key, raw, mtime_ms],
                )
                .map_err(|e| map_sqlite_error("Failed to insert extension_kv", e))?;
                inserted += 1;
            }
        }
    }
    Ok(inserted)
}

fn import_named_json_dir_in_tx(
    tx: &Transaction<'_>,
    dir: &Path,
    sql: &str,
) -> Result<usize, DomainError> {
    if !dir.is_dir() {
        return Ok(0);
    }
    let mut count = 0usize;
    for file_path in sorted_json_files(dir)? {
        let Some(stem) = file_path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let raw = read_utf8_json_file(&file_path)?;
        let mtime_ms = file_mtime_ms(&file_path);
        tx.execute(sql, params![stem, raw, mtime_ms])
            .map_err(|e| map_sqlite_error("Failed to insert named JSON row", e))?;
        count += 1;
    }
    Ok(count)
}

pub fn sorted_json_files(dir: &Path) -> Result<Vec<PathBuf>, DomainError> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| {
            DomainError::InternalError(format!("Failed to read directory {}: {e}", dir.display()))
        })?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect();
    files.sort();
    Ok(files)
}

pub fn read_utf8_json_file(path: &Path) -> Result<String, DomainError> {
    let bytes = fs::read(path).map_err(|e| {
        DomainError::InternalError(format!("Failed to read {}: {e}", path.display()))
    })?;
    let text = String::from_utf8(bytes).map_err(|e| {
        DomainError::InvalidData(format!("File {} is not valid UTF-8: {e}", path.display()))
    })?;
    // Validate JSON syntax without re-ordering keys or altering big integers.
    let _: serde::de::IgnoredAny = serde_json::from_str(&text).map_err(|e| {
        DomainError::InvalidData(format!("Invalid JSON in {}: {e}", path.display()))
    })?;
    Ok(text)
}

/// Checks whether startup migration has already completed for this `SqliteLibrary`.
pub fn is_flat_migration_completed(library: &SqliteLibrary) -> Result<bool, DomainError> {
    Ok(library.get_meta(META_FLAT_MIGRATION_STATE)?.as_deref() == Some(MIGRATION_STATE_COMPLETED))
}

/// Standalone core-only startup migration helper (for tests and core tools; full
/// runtime composition uses the full userdata+core migration orchestrator).
pub fn migrate_core_only_if_needed(
    library: &SqliteLibrary,
) -> Result<Option<(PathBuf, CoreMigrationSummary)>, DomainError> {
    if is_flat_migration_completed(library)? {
        return Ok(None);
    }
    if !has_legacy_flat_data(library.data_root()) {
        library.set_meta(META_FLAT_MIGRATION_STATE, MIGRATION_STATE_COMPLETED)?;
        return Ok(None);
    }

    let backup_dir = create_legacy_flat_backup(library.data_root())?;
    let data_root = library.data_root().to_path_buf();
    let backup_str = backup_dir.display().to_string();
    let summary = library.with_tx(|tx| {
        let summary =
            migrate_core_flat_data_in_tx(tx, &data_root, MigrationMode::StartupAutoMigrate)?;
        tx.execute(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
            params![META_FLAT_MIGRATION_STATE, MIGRATION_STATE_COMPLETED],
        )
        .map_err(|e| map_sqlite_error("Record migration state", e))?;
        tx.execute(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
            params![META_FLAT_MIGRATION_BACKUP_DIR, backup_str],
        )
        .map_err(|e| map_sqlite_error("Record migration backup dir", e))?;
        let report_json = serde_json::to_string(&summary).unwrap_or_default();
        tx.execute(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
            params![META_FLAT_MIGRATION_REPORT, report_json],
        )
        .map_err(|e| map_sqlite_error("Record migration report", e))?;
        Ok(summary)
    })?;

    Ok(Some((backup_dir, summary)))
}

/// Removes migrated structured flat files after a verified flat→SQLite migration
/// or legacy flat archive overlay import so `library.db` remains the single source
/// of truth (zero second-truth shadow files).
///
/// Physical media (`characters/*.png`, `User Avatars/`, `backgrounds/`, `assets/`,
/// `user/`, presets, `extensions/`, `vectors/`, `databases/`, `skills/`,
/// `extension-store/blobs/`, physical agent `workspace/` & `persistent-states/`,
/// and `_tauritavern/legacy-flat-backup-*`) are NEVER touched.
pub fn cleanup_migrated_flat_structured_files(data_root: &Path) {
    let default_user = data_root.join("default-user");
    let private_root = data_root.join("_tauritavern");

    let remove_file = |p: PathBuf| {
        if p.is_file() {
            let _ = fs::remove_file(&p);
        }
    };
    let remove_dir = |p: PathBuf| {
        if p.is_dir() {
            let _ = fs::remove_dir_all(&p);
        }
    };

    // Structured user directories & files migrated into SQLite
    for dir_name in [
        "chats",
        "group chats",
        "worlds",
        "groups",
        "themes",
        "QuickReplies",
        "backups",
        "settings",
    ] {
        remove_dir(default_user.join(dir_name));
    }
    for file_name in [
        "settings.json",
        "tauritavern-settings.json",
        "dynamic-theme.json",
        "secrets.json",
    ] {
        remove_file(default_user.join(file_name));
    }

    // Legacy runtime cache files replaced by SQLite indexes
    let cache_dir = default_user.join("user").join("cache");
    for cache_file in [
        "character_shallow_index_v1.json",
        "chat_summary_index_v1.json",
        "chat_aliases_v1.json",
    ] {
        remove_file(cache_dir.join(cache_file));
    }

    // Structured `_tauritavern/` directories migrated into SQLite (blobs & physical workspaces preserved)
    for dir_name in ["prompt-cache", "llm-connections", "mcp", "agent-profiles"] {
        remove_dir(private_root.join(dir_name));
    }
    // Remove only JSON KV subdirectories in `extension-store/<ns>/kv/` while preserving `blobs/`.
    let ext_store = private_root.join("extension-store");
    if ext_store.is_dir()
        && let Ok(namespaces) = fs::read_dir(&ext_store)
    {
        for ns_entry in namespaces.flatten() {
            let ns_path = ns_entry.path();
            if ns_path.is_dir() {
                remove_dir(ns_path.join("kv"));
                remove_dir(ns_path.join("json"));
            }
        }
    }

    // Clean structured JSON/JSONL records in `agent-workspaces/` while preserving physical `workspace/` and `persistent-states/` files.
    let ws_root = private_root.join("agent-workspaces");
    if ws_root.is_dir() {
        remove_dir(ws_root.join("index"));
        let sessions_dir = ws_root.join("sessions");
        if sessions_dir.is_dir() {
            remove_file(sessions_dir.join("profile.json"));
            if let Ok(entries) = fs::read_dir(&sessions_dir) {
                for entry in entries.flatten() {
                    let sdir = entry.path();
                    if sdir.is_dir() {
                        remove_file(sdir.join("session.json"));
                        remove_file(sdir.join("history.jsonl"));
                        cleanup_migrated_run_records(&sdir.join("runs"));
                    }
                }
            }
        }
        let chats_dir = ws_root.join("chats");
        if chats_dir.is_dir()
            && let Ok(entries) = fs::read_dir(&chats_dir)
        {
            for entry in entries.flatten() {
                let cdir = entry.path();
                if cdir.is_dir() {
                    cleanup_migrated_run_records(&cdir.join("runs"));
                }
            }
        }
    }
}

fn cleanup_migrated_run_records(runs_dir: &Path) {
    if !runs_dir.is_dir() {
        return;
    }
    if let Ok(entries) = fs::read_dir(runs_dir) {
        for entry in entries.flatten() {
            let rdir = entry.path();
            if !rdir.is_dir() {
                continue;
            }
            for f in ["run.json", "events.jsonl", "manifest.json"] {
                let p = rdir.join(f);
                if p.is_file() {
                    let _ = fs::remove_file(p);
                }
            }
            for d in ["invocations", "tasks", "checkpoints"] {
                let p = rdir.join(d);
                if p.is_dir() {
                    let _ = fs::remove_dir_all(p);
                }
            }
            let persist_snap = rdir.join("input").join("persist_snapshot.json");
            if persist_snap.is_file() {
                let _ = fs::remove_file(persist_snap);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_core_flat_data_with_backup_verification_and_idempotency() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let user = root.join("default-user");
        fs::create_dir_all(user.join("chats/Alice")).unwrap();
        fs::create_dir_all(user.join("chats/Alice/.tauritavern/integ-1/myext")).unwrap();
        fs::create_dir_all(user.join("group chats")).unwrap();
        fs::create_dir_all(user.join("settings")).unwrap();
        fs::create_dir_all(user.join("groups")).unwrap();
        fs::create_dir_all(user.join("themes")).unwrap();
        fs::create_dir_all(user.join("QuickReplies")).unwrap();
        fs::create_dir_all(user.join("backups")).unwrap();
        fs::create_dir_all(root.join("_tauritavern/mcp/registrations")).unwrap();
        fs::create_dir_all(root.join("_tauritavern/extension-store/ext1/kv/tbl")).unwrap();

        fs::write(
            user.join("chats/Alice/chat1.jsonl"),
            concat!(
                r#"{"user_name":"You","character_name":"Alice","chat_metadata":{"integrity":"integ-1","note":"hello"}}"#,
                "\n",
                r#"{"name":"You","is_user":true,"is_system":false,"send_date":"2026-01-01","mes":"Hi Alice!"}"#,
                "\n",
                r#"{"name":"Alice","is_user":false,"is_system":false,"send_date":"2026-01-02","mes":"你好世界，星辰大海！"}"#,
                "\n"
            ),
        )
        .unwrap();
        fs::write(
            user.join("chats/Alice/.tauritavern/integ-1/myext/state.json"),
            r#"{"z":1,"a":2}"#,
        )
        .unwrap();
        fs::write(
            user.join("group chats/grp1.jsonl"),
            concat!(
                r#"{"chat_metadata":{"integrity":"grp-integ"}}"#,
                "\n",
                r#"{"name":"Bob","is_user":false,"mes":"Group hello"}"#,
                "\n"
            ),
        )
        .unwrap();
        fs::write(user.join("settings.json"), r#"{"z_key":1,"a_key":2}"#).unwrap();
        fs::write(user.join("settings/appearance.json"), r#"{"theme":"Dark"}"#).unwrap();
        fs::write(
            user.join("tauritavern-settings.json"),
            r#"{"safe_mode":false}"#,
        )
        .unwrap();
        fs::write(user.join("groups/g1.json"), r#"{"id":"g1","name":"Team"}"#).unwrap();
        fs::write(user.join("themes/Night.json"), r#"{"name":"Night"}"#).unwrap();
        fs::write(user.join("QuickReplies/QR1.json"), r#"{"name":"QR1"}"#).unwrap();
        fs::write(user.join("secrets.json"), r#"{"api_key_openai":[]}"#).unwrap();
        fs::write(
            user.join("backups/settings_default-user_20260101.json"),
            r#"{"snap":true}"#,
        )
        .unwrap();
        fs::write(
            user.join("backups/chat_Alice_20260101.jsonl"),
            "{\"chat_metadata\":{}}\n{\"name\":\"Alice\",\"mes\":\"backup msg\"}\n",
        )
        .unwrap();
        fs::write(
            root.join("_tauritavern/mcp/registrations/srv1.json"),
            r#"{"id":"srv1"}"#,
        )
        .unwrap();
        fs::write(
            root.join("_tauritavern/extension-store/ext1/kv/tbl/k1.json"),
            r#"{"v":42}"#,
        )
        .unwrap();

        let library = SqliteLibrary::open(root).expect("open library");
        let (backup_dir, summary) = migrate_core_only_if_needed(&library)
            .expect("migrate")
            .expect("should run migration");

        assert!(backup_dir.join("BACKUP_MANIFEST.json").is_file());
        assert!(
            backup_dir
                .join("default-user/chats/Alice/chat1.jsonl")
                .is_file()
        );
        assert!(backup_dir.join("default-user/settings.json").is_file());
        assert_eq!(summary.counts.character_chats, 1);
        assert_eq!(summary.counts.group_chats, 1);
        assert_eq!(summary.counts.chat_messages, 3);
        assert_eq!(summary.counts.chat_store_entries, 1);
        assert_eq!(summary.counts.chat_backups, 1);
        assert_eq!(summary.counts.settings_sections, 2);
        assert_eq!(summary.counts.native_settings, 1);
        assert_eq!(summary.counts.settings_snapshots, 1);
        assert_eq!(summary.counts.groups, 1);
        assert_eq!(summary.counts.themes, 1);
        assert_eq!(summary.counts.quick_replies, 1);
        assert_eq!(summary.counts.secrets, 1);
        assert_eq!(summary.counts.mcp_servers, 1);
        assert_eq!(summary.counts.extension_kv, 1);
        assert!(summary.settings_revision_sha256.is_some());

        // Exact raw JSON key order preserved in settings_sections.
        let stored_core: String = library
            .with_read(|conn| {
                conn.query_row(
                    "SELECT raw_json FROM settings_sections WHERE section = 'core'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read core", e))
            })
            .unwrap();
        assert_eq!(stored_core, r#"{"z_key":1,"a_key":2}"#);

        // Idempotent second call skips migration completely.
        assert!(migrate_core_only_if_needed(&library).unwrap().is_none());
    }

    #[test]
    fn rolls_back_atomically_on_corrupt_flat_chat_without_touching_source() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let user = root.join("default-user");
        fs::create_dir_all(user.join("chats/Alice")).unwrap();
        let bad_chat = user.join("chats/Alice/bad.jsonl");
        fs::write(&bad_chat, "{\"chat_metadata\":{}}\n{not valid json}\n").unwrap();
        fs::write(user.join("settings.json"), r#"{"ok":true}"#).unwrap();

        let library = SqliteLibrary::open(root).expect("open library");
        let result = migrate_core_only_if_needed(&library);
        assert!(matches!(result, Err(DomainError::InvalidData(_))));

        // Source file untouched, transaction rolled back completely.
        assert!(bad_chat.is_file());
        assert!(!is_flat_migration_completed(&library).unwrap());
        let chat_rows: i64 = library
            .with_read(|conn| {
                conn.query_row("SELECT COUNT(*) FROM chats", [], |r| r.get(0))
                    .map_err(|e| map_sqlite_error("count chats", e))
            })
            .unwrap();
        assert_eq!(chat_rows, 0);
    }

    #[test]
    fn migrates_same_integrity_across_characters_and_recovers_v1_collision_from_backup() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let user = root.join("default-user");
        fs::create_dir_all(user.join("chats/Alice/.tauritavern/dup-id/ext")).unwrap();
        fs::create_dir_all(user.join("chats/Bob/.tauritavern/dup-id/ext")).unwrap();

        let shared_chat = concat!(
            r#"{"user_name":"User","character_name":"X","chat_metadata":{"integrity":"dup-id"}}"#,
            "\n",
            r#"{"name":"User","is_user":true,"mes":"hello"}"#,
            "\n"
        );
        fs::write(user.join("chats/Alice/c1.jsonl"), shared_chat).unwrap();
        fs::write(user.join("chats/Bob/c1.jsonl"), shared_chat).unwrap();
        fs::write(
            user.join("chats/Alice/.tauritavern/dup-id/ext/state.json"),
            r#"{"from":"alice"}"#,
        )
        .unwrap();
        fs::write(
            user.join("chats/Bob/.tauritavern/dup-id/ext/state.json"),
            r#"{"from":"bob"}"#,
        )
        .unwrap();

        // 1. Direct v2 migration keeps both characters' store entries isolated.
        let library = SqliteLibrary::open(root).expect("open library");
        let (backup_dir, summary) = migrate_core_only_if_needed(&library)
            .expect("migrate")
            .expect("ran");
        assert_eq!(summary.counts.chat_store_entries, 2);

        let read_kv = |lib: &SqliteLibrary, owner: &str| -> String {
            lib.with_read(|conn| {
                conn.query_row(
                    "SELECT raw_json FROM chat_store_kv
                     WHERE scope_kind = 'character' AND owner_key = ?1 AND owner_identity = 'dup-id' AND namespace = 'ext' AND entry_key = 'state'",
                    [owner],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read kv", e))
            })
            .expect("read kv")
        };
        assert_eq!(read_kv(&library, "Alice"), r#"{"from":"alice"}"#);
        assert_eq!(read_kv(&library, "Bob"), r#"{"from":"bob"}"#);

        // 2. Simulate an already-migrated v1 DB where Bob overwrote Alice's KV entry,
        // then reopen with v2 and verify backup recovery restores Alice's exact value.
        library
            .with_write(|conn| {
                conn.execute_batch(
                    "DROP TABLE chat_store_kv;
                     CREATE TABLE chat_store_kv (
                         scope_kind TEXT NOT NULL CHECK(scope_kind IN ('character', 'group')),
                         owner_identity TEXT NOT NULL,
                         namespace TEXT NOT NULL,
                         entry_key TEXT NOT NULL,
                         raw_json TEXT NOT NULL,
                         updated_at_ms INTEGER NOT NULL,
                         PRIMARY KEY (scope_kind, owner_identity, namespace, entry_key)
                     );
                     INSERT INTO chat_store_kv
                         (scope_kind, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
                     VALUES ('character', 'dup-id', 'ext', 'state', '{\"from\":\"bob\"}', 1);
                     PRAGMA user_version = 1;",
                )
                .map_err(|e| map_sqlite_error("downgrade to v1", e))?;
                conn.execute(
                    "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('flat_migration_backup_dir', ?1)",
                    [backup_dir.display().to_string()],
                )
                .map_err(|e| map_sqlite_error("set backup dir", e))?;
                Ok(())
            })
            .expect("simulate v1 collision");
        library.close_all_connections().expect("close");

        let upgraded = SqliteLibrary::open(root).expect("reopen and upgrade v1->v2");
        assert_eq!(read_kv(&upgraded, "Alice"), r#"{"from":"alice"}"#);
        assert_eq!(read_kv(&upgraded, "Bob"), r#"{"from":"bob"}"#);
    }
}
