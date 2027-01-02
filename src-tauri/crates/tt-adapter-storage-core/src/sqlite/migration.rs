use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use chrono::Utc;
use rusqlite::{Connection, Transaction, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::chat_directory_identity::resolve_legacy_chat_dir_owner_map;
use crate::chat_jsonl::{
    HeaderMetadata, RecordPrefix, parse_header_integrity, parse_header_metadata,
};
use crate::file_system::{
    NoOverwritePublishOutcome, publish_file_no_overwrite_with_fallback_hook_blocking,
};
use tt_contracts::settings::{
    APPEARANCE_FILE, CORE_FILE, LAYOUT_FILE, PERSONA_STATE_FILE, PRESETS_FILE,
};
use tt_domain::errors::DomainError;
use tt_ports::database::SQLITE_CLEANUP_CLAIMS_DIR;

use super::{SqliteLibrary, exec, map_sqlite_error, now_epoch_ms, query_optional, query_vec};

pub const META_FLAT_MIGRATION_STATE: &str = "flat_migration_state";
pub const META_FLAT_MIGRATION_BACKUP_DIR: &str = "flat_migration_backup_dir";
pub const META_FLAT_MIGRATION_REPORT: &str = "flat_migration_report";
pub const META_FLAT_MIGRATION_PENDING_CLEANUP: &str = "flat_migration_pending_cleanup";
pub const META_FLAT_MIGRATION_LEGACY_UNVERIFIED_CLEANUP: &str =
    "flat_migration_legacy_unverified_cleanup";
pub const MIGRATION_STATE_CLEANUP_PENDING: &str = "cleanup_pending";
pub const MIGRATION_STATE_COMPLETED: &str = "completed";

#[derive(Clone, Debug, Default)]
pub struct CoreMigrationOptions<'a> {
    /// Optional staged replacement for `default-user/settings.json` (for example,
    /// after staged legacy Persona extraction into `User Avatars/`).
    pub settings_json_override: Option<&'a Path>,
    /// Exact pre-conversion source bytes read from live `default-user/settings.json`
    /// when `settings_json_override` is supplied, so post-migration cleanup verifies
    /// the original source bytes rather than re-reading the live file (preventing TOCTOU).
    pub settings_json_source_bytes: Option<&'a [u8]>,
}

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
    pub moving_ui_presets: usize,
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

pub(crate) fn finalize_sha256_hex(hasher: Sha256) -> String {
    let mut out = String::with_capacity(64);
    for byte in hasher.finalize() {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    finalize_sha256_hex(hasher)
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

/// Probes filesystem metadata for `path`, treating only `NotFound` as absent and
/// propagating every other I/O error (such as permission denied or broken mounts).
pub fn probe_path_metadata(path: &Path) -> Result<Option<fs::Metadata>, DomainError> {
    match fs::metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(DomainError::InternalError(format!(
            "Failed to inspect path {}: {}",
            path.display(),
            error
        ))),
    }
}

/// Returns `Ok(true)` if `path` exists and is a directory, `Ok(false)` if absent,
/// and fails fast on non-directory collisions or I/O errors.
pub fn existing_dir(path: &Path) -> Result<bool, DomainError> {
    match probe_path_metadata(path)? {
        None => Ok(false),
        Some(meta) if meta.is_dir() => Ok(true),
        Some(_) => Err(DomainError::InvalidData(format!(
            "Expected directory at {}, found non-directory",
            path.display()
        ))),
    }
}

/// Returns `Ok(true)` if `path` exists and is a regular file, `Ok(false)` if absent,
/// and fails fast on non-file collisions or I/O errors.
pub fn existing_file(path: &Path) -> Result<bool, DomainError> {
    match probe_path_metadata(path)? {
        None => Ok(false),
        Some(meta) if meta.is_file() => Ok(true),
        Some(_) => Err(DomainError::InvalidData(format!(
            "Expected file at {}, found non-file",
            path.display()
        ))),
    }
}

/// Reads and deterministically sorts all direct child paths in `dir`, propagating
/// both directory open errors and per-entry enumeration errors.
pub fn read_dir_entries_sorted(dir: &Path) -> Result<Vec<PathBuf>, DomainError> {
    let entries = fs::read_dir(dir).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to read directory {}: {}",
            dir.display(),
            error
        ))
    })?;
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to enumerate directory {}: {}",
                dir.display(),
                error
            ))
        })?;
        paths.push(entry.path());
    }
    paths.sort();
    Ok(paths)
}

/// A verified flat file imported into SQLite, carrying its exact content fingerprint
/// so post-migration cleanup refuses to delete any file modified after import.
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct MigratedFileRecord {
    pub relative_path: String,
    pub byte_len: u64,
    pub sha256: String,
}

/// Backward-compatible pending cleanup entry covering both fingerprinted records
/// and legacy path-only `Vec<String>` manifests persisted by pre-fingerprint builds
/// (such as revision `33cac00e`).
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(untagged)]
pub enum PendingCleanupEntry {
    Fingerprinted(MigratedFileRecord),
    LegacyUnverifiedPath(String),
}

/// Parses a `flat_migration_pending_cleanup` JSON array into fingerprinted records
/// (which may be strictly verified and deleted) and legacy unverified path strings
/// (which lack a source digest and MUST NEVER be auto-deleted).
pub fn parse_pending_cleanup_manifest(
    json: &str,
) -> Result<(Vec<MigratedFileRecord>, Vec<String>), DomainError> {
    let entries: Vec<PendingCleanupEntry> = serde_json::from_str(json).map_err(|e| {
        DomainError::InternalError(format!(
            "Failed to parse pending migration cleanup manifest: {e}"
        ))
    })?;
    let mut fingerprinted = Vec::new();
    let mut legacy_paths = Vec::new();
    for entry in entries {
        match entry {
            PendingCleanupEntry::Fingerprinted(rec) => fingerprinted.push(rec),
            PendingCleanupEntry::LegacyUnverifiedPath(path) => legacy_paths.push(path),
        }
    }
    Ok((fingerprinted, legacy_paths))
}

/// Validates legacy path-only cleanup entries and returns the deduplicated, sorted
/// subset that still exists on disk. Never hashes or deletes these files because
/// their original pre-migration bytes cannot be proven without a stored digest.
pub fn collect_existing_legacy_unverified_paths(
    data_root: &Path,
    legacy_paths: &[String],
) -> Result<Vec<String>, DomainError> {
    let mut retained = BTreeSet::new();
    for rel in legacy_paths {
        let safe_rel = validate_relative_cleanup_path(rel)?;
        let target = data_root.join(&safe_rel);
        if existing_file(&target)? {
            retained.insert(rel.clone());
        }
    }
    Ok(retained.into_iter().collect())
}

/// Records a migrated file path together with the exact byte length and SHA-256
/// digest computed directly from the already-read `bytes` that were parsed and
/// imported into SQLite (never re-reading the file from disk, eliminating TOCTOU).
pub fn record_migrated_file_bytes(
    migrated_files: &mut Vec<MigratedFileRecord>,
    source_root: &Path,
    file_path: &Path,
    bytes: &[u8],
) -> Result<(), DomainError> {
    let rel = file_path.strip_prefix(source_root).map_err(|error| {
        DomainError::InternalError(format!(
            "Migrated file {} is outside root {}: {}",
            file_path.display(),
            source_root.display(),
            error
        ))
    })?;
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => {
                return Err(DomainError::InvalidData(format!(
                    "Invalid relative migrated path {}",
                    rel.display()
                )));
            }
        }
    }
    if !parts.is_empty() {
        migrated_files.push(MigratedFileRecord {
            relative_path: parts.join("/"),
            byte_len: bytes.len() as u64,
            sha256: sha256_hex(bytes),
        });
    }
    Ok(())
}

/// Detects whether `data_root` contains any legacy structured flat files that should
/// be migrated into SQLite, failing fast on unreadable directories or path-type errors.
pub fn has_legacy_flat_data(data_root: &Path) -> Result<bool, DomainError> {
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
    for path in direct_files {
        if existing_file(&path)? {
            return Ok(true);
        }
    }

    let structured_dirs = [
        default_user.join("chats"),
        default_user.join("group chats"),
        default_user.join("groups"),
        default_user.join("themes"),
        default_user.join("QuickReplies"),
        default_user.join("movingUI"),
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

    for dir in structured_dirs {
        if dir_has_any_file(&dir)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn dir_has_any_file(dir: &Path) -> Result<bool, DomainError> {
    if !existing_dir(dir)? {
        return Ok(false);
    }
    let entries = fs::read_dir(dir).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to read directory {}: {}",
            dir.display(),
            error
        ))
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to enumerate directory {}: {}",
                dir.display(),
                error
            ))
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to inspect entry {}: {}",
                path.display(),
                error
            ))
        })?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_file() {
            return Ok(true);
        }
        if file_type.is_dir() && dir_has_any_file(&path)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Creates a complete backup of legacy structured flat files and `User Avatars/`
/// before migration under `<data_root>/_tauritavern/legacy-flat-backup-<timestamp>-<short_id>/`.
///
/// `User Avatars/` is snapshotted so staged legacy Persona conversion can be rolled
/// back byte-for-byte on failure. Unrelated physical media (`backgrounds`, `assets`,
/// `user/images`, `user/files`, `extensions/third-party`, `_css`) and `characters/*.png`
/// are never modified.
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
        "default-user/user/cache/character_shallow_index_v1.json",
        "default-user/user/cache/chat_summary_index_v1.json",
    ];
    for rel in single_files {
        let src = data_root.join(rel);
        if existing_file(&src)? {
            let dst = backup_root.join(rel);
            copy_single_file(&src, &dst)?;
        }
    }

    let structured_dirs = [
        "default-user/User Avatars",
        "default-user/settings",
        "default-user/chats",
        "default-user/group chats",
        "default-user/groups",
        "default-user/themes",
        "default-user/QuickReplies",
        "default-user/movingUI",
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
        if existing_dir(&src)? {
            copy_dir_recursive(&src, &backup_root.join(rel), &|_| true)?;
        }
    }

    // For extension-store, back up structured `kv/` trees only (skip binary `blobs/`).
    let ext_store = data_root.join("_tauritavern/extension-store");
    if existing_dir(&ext_store)? {
        for ns_path in read_dir_entries_sorted(&ext_store)? {
            let Some(meta) = probe_path_metadata(&ns_path)? else {
                continue;
            };
            if !meta.is_dir() {
                continue;
            }
            let kv_dir = ns_path.join("kv");
            if existing_dir(&kv_dir)? {
                let rel = kv_dir.strip_prefix(data_root).unwrap_or(&kv_dir);
                copy_dir_recursive(&kv_dir, &backup_root.join(rel), &|_| true)?;
            }
        }
    }

    // For agent-workspaces, back up JSON/JSONL structured records (leave physical workspace trees in place).
    let agent_ws = data_root.join("_tauritavern/agent-workspaces");
    if existing_dir(&agent_ws)? {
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
    upsert_parsed_chat_with_revision_in_tx(tx, kind, owner_key, file_name, parsed, mtime_ms, None)
        .map(|(chat_id, _)| chat_id)
}

/// Inserts or incrementally updates one parsed chat inside an active SQLite transaction,
/// enforcing an optional optimistic-locking `expected_revision` check (`0` for newly created rows)
/// and returning `(chat_id, new_revision)`.
pub fn upsert_parsed_chat_with_revision_in_tx(
    tx: &Transaction<'_>,
    kind: &str,
    owner_key: &str,
    file_name: &str,
    parsed: &ParsedChatPayload,
    mtime_ms: i64,
    expected_revision: Option<i64>,
) -> Result<(i64, i64), DomainError> {
    let existing: Option<(i64, i64)> = query_optional(
        tx,
        "SELECT id, revision FROM chats WHERE kind = ?1 AND owner_key = ?2 AND file_name = ?3",
        params![kind, owner_key, file_name],
        |row| Ok((row.get(0)?, row.get(1)?)),
        "Failed to check existing chat row during upsert",
    )?;
    let current_revision = existing.map(|(_, rev)| rev).unwrap_or(0);
    if let Some(expected) = expected_revision
        && expected != current_revision
    {
        return Err(DomainError::Conflict(format!(
            "Chat revision conflict for {kind}/{owner_key}/{file_name}: expected revision {expected}, current revision {current_revision}"
        )));
    }
    let next_revision = current_revision + 1;

    let chat_id = if let Some((chat_id, _)) = existing {
        exec(
            tx,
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
                 revision = ?11,
                 updated_at_ms = ?12
             WHERE id = ?13",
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
                next_revision,
                mtime_ms,
                chat_id,
            ],
            "Failed to update chat row",
        )?;

        let existing_rows: HashMap<i64, String> = query_vec(
            tx,
            "SELECT msg_idx, raw_json FROM chat_messages WHERE chat_id = ?1",
            [chat_id],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            [
                "Failed to prepare chat_messages diff scan",
                "Failed to scan existing chat_messages",
                "Failed to read existing chat_message",
            ],
        )?
        .into_iter()
        .collect();

        let new_len = parsed.messages.len() as i64;
        if existing_rows.keys().any(|&idx| idx >= new_len) {
            exec(
                tx,
                "DELETE FROM chat_messages WHERE chat_id = ?1 AND msg_idx >= ?2",
                params![chat_id, new_len],
                "Failed to delete truncated chat_messages",
            )?;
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
        exec(
            tx,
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
            "Failed to insert chat row",
        )?;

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

    Ok((chat_id, next_revision))
}

/// Migrates all `tt-adapter-storage-core` structured flat files from `source_root`
/// into SQLite inside the caller's transaction, verifying record counts and digests
/// before returning the summary and the exact list of migrated relative file paths.
pub fn migrate_core_flat_data_in_tx(
    tx: &Transaction<'_>,
    source_root: &Path,
    mode: MigrationMode,
) -> Result<(CoreMigrationSummary, Vec<MigratedFileRecord>), DomainError> {
    migrate_core_flat_data_in_tx_with_options(
        tx,
        source_root,
        mode,
        &CoreMigrationOptions::default(),
    )
}

/// Same as [`migrate_core_flat_data_in_tx`] with optional staged overrides (e.g.,
/// staged persona-converted `settings.json`).
pub fn migrate_core_flat_data_in_tx_with_options(
    tx: &Transaction<'_>,
    source_root: &Path,
    mode: MigrationMode,
    options: &CoreMigrationOptions<'_>,
) -> Result<(CoreMigrationSummary, Vec<MigratedFileRecord>), DomainError> {
    let default_user = source_root.join("default-user");
    let private_root = source_root.join("_tauritavern");
    let mut counts = CoreMigrationCounts::default();
    let mut expected_chat_digests: Vec<String> = Vec::new();
    let mut migrated_files: Vec<MigratedFileRecord> = Vec::new();
    let mut chat_backup_keys = BTreeSet::<String>::new();
    let mut settings_snapshot_keys = BTreeSet::<String>::new();

    // 1. Character chats + per-chat extension store (consuming legacy chat_aliases_v1.json)
    let (legacy_dir_owner_map, aliases_raw_bytes) = resolve_legacy_chat_dir_owner_map(source_root)?;
    let mut seen_character_chats = BTreeSet::<(String, String)>::new();
    let chats_dir = default_user.join("chats");
    if existing_dir(&chats_dir)? {
        for char_dir in read_dir_entries_sorted(&chats_dir)? {
            let Some(meta) = probe_path_metadata(&char_dir)? else {
                continue;
            };
            if !meta.is_dir() {
                continue;
            }
            let Some(raw_dir_name) = char_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if raw_dir_name.starts_with('.') {
                continue;
            }
            let owner_key = legacy_dir_owner_map
                .get(raw_dir_name)
                .map(String::as_str)
                .unwrap_or(raw_dir_name);
            for file_path in read_dir_entries_sorted(&char_dir)? {
                let Some(entry_meta) = probe_path_metadata(&file_path)? else {
                    continue;
                };
                if !entry_meta.is_file()
                    || file_path.extension().and_then(|e| e.to_str()) != Some("jsonl")
                {
                    continue;
                }
                let Some(stem) = file_path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                if mode == MigrationMode::StartupAutoMigrate
                    && !seen_character_chats.insert((owner_key.to_string(), stem.to_string()))
                {
                    return Err(DomainError::InvalidData(format!(
                        "Conflicting character chat '{owner_key}/{stem}' across canonical and aliased directories during migration"
                    )));
                }
                let bytes = fs::read(&file_path).map_err(|e| {
                    DomainError::InternalError(format!(
                        "Failed to read chat file {}: {e}",
                        file_path.display()
                    ))
                })?;
                #[cfg(test)]
                tests::invoke_after_chat_read_hook(&file_path);
                let parsed = parse_chat_jsonl_records(&bytes).map_err(|error| {
                    DomainError::InvalidData(format!(
                        "Migration failed parsing character chat {}: {}",
                        file_path.display(),
                        error
                    ))
                })?;
                let mtime_ms = file_mtime_ms(&file_path);
                upsert_parsed_chat_in_tx(tx, "character", owner_key, stem, &parsed, mtime_ms)?;
                record_migrated_file_bytes(&mut migrated_files, source_root, &file_path, &bytes)?;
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
            if existing_dir(&store_root)? {
                counts.chat_store_entries += import_chat_store_tree_in_tx(
                    tx,
                    "character",
                    owner_key,
                    &store_root,
                    source_root,
                    mode,
                    &mut migrated_files,
                )?;
            }
        }
    }

    // 2. Group chats + group chat extension store
    let group_chats_dir = default_user.join("group chats");
    if existing_dir(&group_chats_dir)? {
        for file_path in read_dir_entries_sorted(&group_chats_dir)? {
            let Some(entry_meta) = probe_path_metadata(&file_path)? else {
                continue;
            };
            if !entry_meta.is_file()
                || file_path.extension().and_then(|e| e.to_str()) != Some("jsonl")
            {
                continue;
            }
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
            record_migrated_file_bytes(&mut migrated_files, source_root, &file_path, &bytes)?;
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
        if existing_dir(&store_root)? {
            counts.chat_store_entries += import_chat_store_tree_in_tx(
                tx,
                "group",
                "",
                &store_root,
                source_root,
                mode,
                &mut migrated_files,
            )?;
        }
    }

    // 3. Chat backups + Settings snapshots (`default-user/backups/` & legacy `snapshots/`)
    let backups_dir = default_user.join("backups");
    if existing_dir(&backups_dir)? {
        for file_path in read_dir_entries_sorted(&backups_dir)? {
            let Some(entry_meta) = probe_path_metadata(&file_path)? else {
                continue;
            };
            if !entry_meta.is_file() {
                continue;
            }
            let Some(name) = file_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with(".tmp-") {
                continue;
            }
            if name.starts_with("settings_") && name.ends_with(".json") {
                let raw = read_utf8_json_file(&file_path)?;
                let mtime_ms = file_mtime_ms(&file_path);
                exec(
                    tx,
                    "INSERT OR REPLACE INTO settings_snapshots (id, created_at_ms, raw_json)
                     VALUES (?1, ?2, ?3)",
                    params![name, mtime_ms, raw],
                    "Failed to insert settings_snapshot",
                )?;
                record_migrated_file_bytes(
                    &mut migrated_files,
                    source_root,
                    &file_path,
                    raw.as_bytes(),
                )?;
                settings_snapshot_keys.insert(name.to_string());
            } else if name.ends_with(".jsonl") || name.ends_with(".jsonl.zst") {
                let (logical_name, backup_bytes) =
                    import_chat_backup_file_in_tx(tx, &file_path, name)?;
                record_migrated_file_bytes(
                    &mut migrated_files,
                    source_root,
                    &file_path,
                    &backup_bytes,
                )?;
                chat_backup_keys.insert(logical_name);
            }
        }
    }
    let legacy_snapshots_dir = default_user.join("snapshots");
    if existing_dir(&legacy_snapshots_dir)? {
        for file_path in sorted_json_files(&legacy_snapshots_dir)? {
            let Some(name) = file_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let raw = read_utf8_json_file(&file_path)?;
            let mtime_ms = file_mtime_ms(&file_path);
            exec(
                tx,
                "INSERT OR IGNORE INTO settings_snapshots (id, created_at_ms, raw_json)
                 VALUES (?1, ?2, ?3)",
                params![name, mtime_ms, raw],
                "Failed to insert legacy settings_snapshot",
            )?;
            record_migrated_file_bytes(
                &mut migrated_files,
                source_root,
                &file_path,
                raw.as_bytes(),
            )?;
            settings_snapshot_keys.insert(name.to_string());
        }
    }
    counts.chat_backups = chat_backup_keys.len();
    counts.settings_snapshots = settings_snapshot_keys.len();

    // 4. User settings 5-sections (exact raw bytes preserved) + native settings
    let mut section_digests = [[0u8; 32]; 5];
    let mut any_section = false;
    for (idx, (section_key, rel_path)) in SETTINGS_SECTION_FILES.iter().enumerate() {
        let live_file_path = default_user.join(rel_path);
        let source_file_path = if *rel_path == CORE_FILE {
            options
                .settings_json_override
                .map(Path::to_path_buf)
                .unwrap_or_else(|| live_file_path.clone())
        } else {
            live_file_path.clone()
        };
        let live_exists = existing_file(&live_file_path)?;
        let source_exists = if source_file_path == live_file_path {
            live_exists
        } else {
            existing_file(&source_file_path)?
        };
        if source_exists {
            let bytes = fs::read(&source_file_path).map_err(|e| {
                DomainError::InternalError(format!(
                    "Failed to read settings section {}: {e}",
                    source_file_path.display()
                ))
            })?;
            let text = String::from_utf8(bytes).map_err(|e| {
                DomainError::InvalidData(format!(
                    "Settings section {} is not valid UTF-8: {e}",
                    source_file_path.display()
                ))
            })?;
            let digest: [u8; 32] = Sha256::digest(text.as_bytes()).into();
            section_digests[idx] = digest;
            let hex = sha256_hex(text.as_bytes());
            let mtime_ms = file_mtime_ms(&source_file_path);
            exec(
                tx,
                "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![section_key, text, hex, mtime_ms],
                "Failed to insert settings_section",
            )?;
            if live_exists {
                let fingerprint_bytes = if source_file_path != live_file_path {
                    options.settings_json_source_bytes.ok_or_else(|| {
                        DomainError::InvalidData(
                            "settings_json_override requires settings_json_source_bytes for source fingerprinting"
                                .to_string(),
                        )
                    })?
                } else {
                    text.as_bytes()
                };
                record_migrated_file_bytes(
                    &mut migrated_files,
                    source_root,
                    &live_file_path,
                    fingerprint_bytes,
                )?;
            }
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
        Some(finalize_sha256_hex(hasher))
    } else {
        None
    };

    for (key, rel_path) in [
        ("tauritavern", "tauritavern-settings.json"),
        ("dynamic_theme", "settings/dynamic-theme.json"),
    ] {
        let file_path = default_user.join(rel_path);
        if existing_file(&file_path)? {
            let raw = read_utf8_json_file(&file_path)?;
            let mtime_ms = file_mtime_ms(&file_path);
            exec(
                tx,
                "INSERT OR REPLACE INTO native_settings (key, raw_json, updated_at_ms)
                 VALUES (?1, ?2, ?3)",
                params![key, raw, mtime_ms],
                "Failed to insert native_settings",
            )?;
            record_migrated_file_bytes(
                &mut migrated_files,
                source_root,
                &file_path,
                raw.as_bytes(),
            )?;
            counts.native_settings += 1;
        }
    }

    // 5. Groups, Themes, QuickReplies, Secrets
    counts.groups = import_named_json_dir_in_tx(
        tx,
        &default_user.join("groups"),
        source_root,
        "INSERT OR REPLACE INTO groups (id, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
        &mut migrated_files,
    )?;
    counts.themes = import_named_json_dir_in_tx(
        tx,
        &default_user.join("themes"),
        source_root,
        "INSERT OR REPLACE INTO themes (name, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
        &mut migrated_files,
    )?;
    counts.quick_replies = import_named_json_dir_in_tx(
        tx,
        &default_user.join("QuickReplies"),
        source_root,
        "INSERT OR REPLACE INTO quick_replies (name, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
        &mut migrated_files,
    )?;
    counts.moving_ui_presets = import_named_json_dir_in_tx(
        tx,
        &default_user.join("movingUI"),
        source_root,
        "INSERT OR REPLACE INTO moving_ui_presets (name, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
        &mut migrated_files,
    )?;

    if mode == MigrationMode::ArchiveOverlayImport {
        use crate::preset_file_naming::read_named_preset_file_blocking;
        use crate::{ALL_SYNC_PRESET_BUCKETS, validate_preset_name};

        for bucket in ALL_SYNC_PRESET_BUCKETS {
            let preset_dir = default_user.join(bucket.dir_name);
            if !existing_dir(&preset_dir)? {
                continue;
            }
            let type_key = bucket.db_type;
            for file_path in sorted_json_files(&preset_dir)? {
                let parsed = read_named_preset_file_blocking(&file_path)?;
                let name = validate_preset_name(&parsed.name)?;
                let digest = sha256_hex(parsed.raw_content.as_bytes());
                let mtime_ms = file_mtime_ms(&file_path);
                exec(
                    tx,
                    "INSERT INTO presets
                        (preset_type, name, raw_json, sha256, revision, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, 1, ?5)
                     ON CONFLICT(preset_type, name) DO UPDATE SET
                        raw_json = excluded.raw_json,
                        sha256 = excluded.sha256,
                        revision = presets.revision + 1,
                        updated_at_ms = excluded.updated_at_ms",
                    params![type_key, name, parsed.raw_content, digest, mtime_ms],
                    "Failed to import preset during archive overlay",
                )?;
                record_migrated_file_bytes(
                    &mut migrated_files,
                    source_root,
                    &file_path,
                    parsed.raw_content.as_bytes(),
                )?;
            }
        }
    }

    let secrets_path = default_user.join("secrets.json");
    if existing_file(&secrets_path)? {
        let raw = read_utf8_json_file(&secrets_path)?;
        let mtime_ms = file_mtime_ms(&secrets_path);
        exec(
            tx,
            "INSERT OR REPLACE INTO secrets (id, raw_json, updated_at_ms) VALUES (1, ?1, ?2)",
            params![raw, mtime_ms],
            "Failed to insert secrets",
        )?;
        record_migrated_file_bytes(
            &mut migrated_files,
            source_root,
            &secrets_path,
            raw.as_bytes(),
        )?;
        counts.secrets = 1;
    }

    // 6. Prompt cache, LLM connections, MCP servers, Extension Store KV
    counts.prompt_cache = import_named_json_dir_in_tx(
        tx,
        &private_root.join("prompt-cache"),
        source_root,
        "INSERT OR REPLACE INTO prompt_cache (cache_key, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
        &mut migrated_files,
    )?;
    counts.llm_connections = import_named_json_dir_in_tx(
        tx,
        &private_root.join("llm-connections").join("connections"),
        source_root,
        "INSERT OR REPLACE INTO llm_connections (id, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
        &mut migrated_files,
    )?;

    let mcp_root = private_root.join("mcp");
    let mcp_regs = mcp_root.join("registrations");
    if existing_dir(&mcp_regs)? {
        let mcp_cats = mcp_root.join("catalogs");
        for file_path in sorted_json_files(&mcp_regs)? {
            let Some(stem) = file_path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let raw = read_utf8_json_file(&file_path)?;
            let catalog_path = mcp_cats.join(format!("{stem}.json"));
            let catalog_json = if existing_file(&catalog_path)? {
                let catalog_raw = read_utf8_json_file(&catalog_path)?;
                record_migrated_file_bytes(
                    &mut migrated_files,
                    source_root,
                    &catalog_path,
                    catalog_raw.as_bytes(),
                )?;
                Some(catalog_raw)
            } else {
                None
            };
            let mtime_ms = file_mtime_ms(&file_path);
            let headers_updated_at_ms = if super::schema::mcp_raw_json_has_non_empty_headers(&raw) {
                mtime_ms
            } else {
                0
            };
            exec(
                tx,
                "INSERT OR REPLACE INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms, headers_updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![stem, raw, catalog_json, mtime_ms, headers_updated_at_ms],
                "Failed to insert mcp_server",
            )?;
            record_migrated_file_bytes(
                &mut migrated_files,
                source_root,
                &file_path,
                raw.as_bytes(),
            )?;
            counts.mcp_servers += 1;
        }
    }

    let ext_store_root = private_root.join("extension-store");
    if existing_dir(&ext_store_root)? {
        counts.extension_kv =
            import_extension_kv_tree_in_tx(tx, &ext_store_root, source_root, &mut migrated_files)?;
    }

    // Legacy runtime cache files superseded by SQLite indexes
    if mode == MigrationMode::StartupAutoMigrate {
        let cache_dir = default_user.join("user").join("cache");
        for cache_name in [
            "character_shallow_index_v1.json",
            "chat_summary_index_v1.json",
        ] {
            let cache_path = cache_dir.join(cache_name);
            if existing_file(&cache_path)? {
                let cache_bytes = fs::read(&cache_path).map_err(|e| {
                    DomainError::InternalError(format!(
                        "Failed to read legacy cache file {}: {e}",
                        cache_path.display()
                    ))
                })?;
                record_migrated_file_bytes(
                    &mut migrated_files,
                    source_root,
                    &cache_path,
                    &cache_bytes,
                )?;
            }
        }
        if let Some(alias_bytes) = aliases_raw_bytes.as_deref() {
            record_migrated_file_bytes(
                &mut migrated_files,
                source_root,
                &cache_dir.join("chat_aliases_v1.json"),
                alias_bytes,
            )?;
        }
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

    Ok((
        CoreMigrationSummary {
            counts,
            settings_revision_sha256,
            chat_integrity_digest,
        },
        migrated_files,
    ))
}

pub fn verify_table_count_in_tx(
    tx: &Connection,
    table_label: &str,
    sql: &str,
    expected: usize,
) -> Result<(), DomainError> {
    let actual: i64 = tx
        .query_row(sql, [], |r| r.get(0))
        .map_err(|e| map_sqlite_error(&format!("Verify {table_label} count"), e))?;
    if actual as usize != expected {
        return Err(DomainError::InternalError(format!(
            "SQLite migration count verification mismatch for {table_label}: expected {expected}, got {actual}"
        )));
    }
    Ok(())
}

fn verify_core_migration_in_tx(
    tx: &Connection,
    expected: &CoreMigrationCounts,
    expected_settings_rev: Option<&str>,
    expected_chat_digest: &str,
) -> Result<(), DomainError> {
    for (label, sql, count) in [
        (
            "chats(character)",
            "SELECT COUNT(*) FROM chats WHERE kind = 'character'",
            expected.character_chats,
        ),
        (
            "chats(group)",
            "SELECT COUNT(*) FROM chats WHERE kind = 'group'",
            expected.group_chats,
        ),
        (
            "chat_messages",
            "SELECT COUNT(*) FROM chat_messages",
            expected.chat_messages,
        ),
        (
            "chat_store_kv",
            "SELECT COUNT(*) FROM chat_store_kv",
            expected.chat_store_entries,
        ),
        (
            "chat_backups",
            "SELECT COUNT(*) FROM chat_backups",
            expected.chat_backups,
        ),
        (
            "settings_sections",
            "SELECT COUNT(*) FROM settings_sections",
            expected.settings_sections,
        ),
        (
            "native_settings",
            "SELECT COUNT(*) FROM native_settings",
            expected.native_settings,
        ),
        (
            "settings_snapshots",
            "SELECT COUNT(*) FROM settings_snapshots",
            expected.settings_snapshots,
        ),
        ("groups", "SELECT COUNT(*) FROM groups", expected.groups),
        ("themes", "SELECT COUNT(*) FROM themes", expected.themes),
        (
            "quick_replies",
            "SELECT COUNT(*) FROM quick_replies",
            expected.quick_replies,
        ),
        (
            "moving_ui_presets",
            "SELECT COUNT(*) FROM moving_ui_presets",
            expected.moving_ui_presets,
        ),
        ("secrets", "SELECT COUNT(*) FROM secrets", expected.secrets),
        (
            "prompt_cache",
            "SELECT COUNT(*) FROM prompt_cache",
            expected.prompt_cache,
        ),
        (
            "llm_connections",
            "SELECT COUNT(*) FROM llm_connections",
            expected.llm_connections,
        ),
        (
            "mcp_servers",
            "SELECT COUNT(*) FROM mcp_servers",
            expected.mcp_servers,
        ),
        (
            "extension_kv",
            "SELECT COUNT(*) FROM extension_kv",
            expected.extension_kv,
        ),
    ] {
        verify_table_count_in_tx(tx, label, sql, count)?;
    }

    let mut actual_digests: Vec<String> = query_vec(
        tx,
        "SELECT kind, owner_key, file_name, COALESCE(integrity, ''), message_count
         FROM chats",
        [],
        |row| {
            Ok(format!(
                "{}|{}|{}|{}|{}",
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
            ))
        },
        [
            "Prepare chat digest verification",
            "Query chat digest verification",
            "Collect chat digest verification",
        ],
    )?;
    actual_digests.sort();
    let actual_chat_digest = sha256_hex(actual_digests.join("\n").as_bytes());
    if actual_chat_digest != expected_chat_digest {
        return Err(DomainError::InternalError(
            "SQLite chat integrity digest verification failed".to_string(),
        ));
    }

    if let Some(expected_rev) = expected_settings_rev {
        let by_section: BTreeMap<String, Vec<u8>> = query_vec(
            tx,
            "SELECT section, raw_json FROM settings_sections",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            [
                "Prepare settings verification",
                "Query settings verification",
                "Read settings verification row",
            ],
        )?
        .into_iter()
        .map(|(section, raw)| (section, raw.into_bytes()))
        .collect();
        let mut hasher = Sha256::new();
        for (section_key, _) in SETTINGS_SECTION_FILES {
            let bytes = by_section
                .get(section_key)
                .map(Vec::as_slice)
                .unwrap_or(b"");
            let digest: [u8; 32] = Sha256::digest(bytes).into();
            hasher.update(digest);
        }
        let actual_rev = finalize_sha256_hex(hasher);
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
    source_root: &Path,
    mode: MigrationMode,
    migrated_files: &mut Vec<MigratedFileRecord>,
) -> Result<usize, DomainError> {
    let mut inserted = 0usize;
    for owner_path in read_dir_entries_sorted(store_root)? {
        let Some(owner_meta) = probe_path_metadata(&owner_path)? else {
            continue;
        };
        if !owner_meta.is_dir() {
            continue;
        }
        let Some(owner_identity) = owner_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        for ns_path in read_dir_entries_sorted(&owner_path)? {
            let Some(ns_meta) = probe_path_metadata(&ns_path)? else {
                continue;
            };
            if !ns_meta.is_dir() {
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
                record_migrated_file_bytes(
                    migrated_files,
                    source_root,
                    &file_path,
                    raw.as_bytes(),
                )?;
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
) -> Result<(String, Vec<u8>), DomainError> {
    let raw_bytes = fs::read(file_path).map_err(|e| {
        DomainError::InternalError(format!(
            "Failed to read chat backup {}: {e}",
            file_path.display()
        ))
    })?;
    let mtime_ms = file_mtime_ms(file_path);
    let logical_name = import_chat_backup_bytes_in_tx(tx, file_name, &raw_bytes, mtime_ms)?;
    Ok((logical_name, raw_bytes))
}

/// Parses and inserts a single chat backup payload (`.jsonl` or `.jsonl.zst`) into
/// `chat_backups`, returning its logical `.jsonl` file name.
pub fn import_chat_backup_bytes_in_tx(
    tx: &Transaction<'_>,
    file_name: &str,
    raw_bytes: &[u8],
    mtime_ms: i64,
) -> Result<String, DomainError> {
    let is_zst = file_name.ends_with(".zst");
    let decoded_bytes = if is_zst {
        let mut decoder = zstd::stream::read::Decoder::new(raw_bytes).map_err(|e| {
            DomainError::InvalidData(format!("Failed to decode zstd backup {file_name}: {e}"))
        })?;
        let mut out = Vec::new();
        decoder.read_to_end(&mut out).map_err(|e| {
            DomainError::InvalidData(format!("Failed to decompress zstd backup {file_name}: {e}"))
        })?;
        out
    } else {
        raw_bytes.to_vec()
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
        raw_bytes.to_vec()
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

    exec(
        tx,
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
        "Failed to insert chat_backup",
    )?;
    Ok(logical_name.to_string())
}

fn import_extension_kv_tree_in_tx(
    tx: &Transaction<'_>,
    ext_store_root: &Path,
    source_root: &Path,
    migrated_files: &mut Vec<MigratedFileRecord>,
) -> Result<usize, DomainError> {
    let mut inserted = 0usize;
    for ns_path in read_dir_entries_sorted(ext_store_root)? {
        let Some(ns_meta) = probe_path_metadata(&ns_path)? else {
            continue;
        };
        if !ns_meta.is_dir() {
            continue;
        }
        let kv_root = ns_path.join("kv");
        if !existing_dir(&kv_root)? {
            continue;
        }
        let Some(namespace) = ns_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        for table_path in read_dir_entries_sorted(&kv_root)? {
            let Some(table_meta) = probe_path_metadata(&table_path)? else {
                continue;
            };
            if !table_meta.is_dir() {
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
                exec(
                    tx,
                    "INSERT OR REPLACE INTO extension_kv
                        (namespace, table_name, entry_key, raw_json, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![namespace, table_name, entry_key, raw, mtime_ms],
                    "Failed to insert extension_kv",
                )?;
                record_migrated_file_bytes(
                    migrated_files,
                    source_root,
                    &file_path,
                    raw.as_bytes(),
                )?;
                inserted += 1;
            }
        }
    }
    Ok(inserted)
}

pub fn import_named_json_dir_in_tx(
    tx: &Transaction<'_>,
    dir: &Path,
    source_root: &Path,
    sql: &str,
    migrated_files: &mut Vec<MigratedFileRecord>,
) -> Result<usize, DomainError> {
    if !existing_dir(dir)? {
        return Ok(0);
    }
    let mut count = 0usize;
    for file_path in sorted_json_files(dir)? {
        let Some(stem) = file_path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let raw = read_utf8_json_file(&file_path)?;
        let mtime_ms = file_mtime_ms(&file_path);
        exec(
            tx,
            sql,
            params![stem, raw, mtime_ms],
            "Failed to insert named JSON row",
        )?;
        record_migrated_file_bytes(migrated_files, source_root, &file_path, raw.as_bytes())?;
        count += 1;
    }
    Ok(count)
}

pub fn sorted_json_files(dir: &Path) -> Result<Vec<PathBuf>, DomainError> {
    let mut files = Vec::new();
    for path in read_dir_entries_sorted(dir)? {
        let Some(meta) = probe_path_metadata(&path)? else {
            continue;
        };
        if meta.is_file() && path.extension().and_then(|e| e.to_str()) == Some("json") {
            files.push(path);
        }
    }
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
#[cfg(test)]
fn migrate_core_only_if_needed(
    library: &SqliteLibrary,
) -> Result<Option<(PathBuf, CoreMigrationSummary)>, DomainError> {
    if is_flat_migration_completed(library)? {
        return Ok(None);
    }
    if !has_legacy_flat_data(library.data_root())? {
        library.set_meta(META_FLAT_MIGRATION_STATE, MIGRATION_STATE_COMPLETED)?;
        return Ok(None);
    }

    let backup_dir = create_legacy_flat_backup(library.data_root())?;
    let data_root = library.data_root().to_path_buf();
    let backup_str = backup_dir.display().to_string();
    let summary = library.with_tx(|tx| {
        let (summary, _migrated_files) =
            migrate_core_flat_data_in_tx(tx, &data_root, MigrationMode::StartupAutoMigrate)?;
        super::set_meta_in_tx(
            tx,
            META_FLAT_MIGRATION_STATE,
            MIGRATION_STATE_COMPLETED,
            "Record migration state",
        )?;
        super::set_meta_in_tx(
            tx,
            META_FLAT_MIGRATION_BACKUP_DIR,
            &backup_str,
            "Record migration backup dir",
        )?;
        let report_json = serde_json::to_string(&summary).unwrap_or_default();
        super::set_meta_in_tx(
            tx,
            META_FLAT_MIGRATION_REPORT,
            &report_json,
            "Record migration report",
        )?;
        Ok(summary)
    })?;

    Ok(Some((backup_dir, summary)))
}

pub fn validate_relative_cleanup_path(rel: &str) -> Result<PathBuf, DomainError> {
    let path = Path::new(rel);
    if path.as_os_str().is_empty() || path.is_absolute() {
        return Err(DomainError::InvalidData(format!(
            "Invalid cleanup relative path: {rel}"
        )));
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => normalized.push(part),
            _ => {
                return Err(DomainError::InvalidData(format!(
                    "Disallowed path component in cleanup manifest: {rel}"
                )));
            }
        }
    }
    Ok(normalized)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CleanupClaimMetadata {
    relative_path: String,
}

fn remove_file_if_exists(path: &Path, context: &str) -> Result<(), DomainError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(DomainError::InternalError(format!(
            "{context} {}: {error}",
            path.display()
        ))),
    }
}

fn remove_dir_if_empty(dir: &Path, context: &str) -> Result<(), DomainError> {
    match fs::remove_dir(dir) {
        Ok(()) => Ok(()),
        Err(error)
            if error.kind() == ErrorKind::NotFound
                || error.kind() == ErrorKind::DirectoryNotEmpty
                || error.raw_os_error() == Some(145) =>
        {
            Ok(())
        }
        Err(error) => Err(DomainError::InternalError(format!(
            "{context} {}: {error}",
            dir.display()
        ))),
    }
}

fn write_claim_metadata_durable(meta_path: &Path, relative_path: &str) -> Result<(), DomainError> {
    let payload = serde_json::to_vec(&CleanupClaimMetadata {
        relative_path: relative_path.to_string(),
    })
    .map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to serialize cleanup claim metadata: {error}"
        ))
    })?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(meta_path)
        .map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to create cleanup claim metadata {}: {error}",
                meta_path.display()
            ))
        })?;
    if let Err(error) = file.write_all(&payload).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(meta_path);
        return Err(DomainError::InternalError(format!(
            "Failed to persist cleanup claim metadata {}: {error}",
            meta_path.display()
        )));
    }
    Ok(())
}

fn write_synced_copying_marker(path: &Path) -> std::io::Result<()> {
    let mut file = fs::File::create(path)?;
    if let Err(error) = file.write_all(b"restore").and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(error);
    }
    Ok(())
}

/// Restores a claimed file back to `target_path` WITHOUT ever overwriting an existing
/// entry at `target_path`. Returns `Ok(true)` if restored (and `claim_path` + marker removed),
/// or `Ok(false)` if `target_path` already exists (leaving both files untouched).
fn restore_claimed_file_no_overwrite(
    claim_path: &Path,
    target_path: &Path,
    copying_marker_path: &Path,
) -> Result<bool, DomainError> {
    if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to create parent directory {} while restoring claimed file: {error}",
                parent.display()
            ))
        })?;
    }
    let mut wrote_marker = false;
    match publish_file_no_overwrite_with_fallback_hook_blocking(claim_path, target_path, || {
        write_synced_copying_marker(copying_marker_path)?;
        wrote_marker = true;
        Ok(())
    }) {
        Ok(NoOverwritePublishOutcome::Published) => {
            remove_file_if_exists(
                copying_marker_path,
                "Failed to remove cleanup restore copying marker",
            )?;
            remove_file_if_exists(claim_path, "Failed to remove restored cleanup claim")?;
            Ok(true)
        }
        Ok(NoOverwritePublishOutcome::AlreadyExists) => {
            if wrote_marker {
                remove_file_if_exists(
                    copying_marker_path,
                    "Failed to remove unused cleanup restore copying marker",
                )?;
            }
            Ok(false)
        }
        Err(error) => {
            if wrote_marker
                && matches!(
                    fs::symlink_metadata(target_path),
                    Err(ref e) if e.kind() == ErrorKind::NotFound
                )
            {
                let _ = fs::remove_file(copying_marker_path);
            }
            Err(DomainError::InternalError(format!(
                "Failed to restore claimed file {} to {}: {error}",
                claim_path.display(),
                target_path.display()
            )))
        }
    }
}

pub(crate) fn files_have_identical_bytes(a: &Path, b: &Path) -> bool {
    let (Ok(meta_a), Ok(meta_b)) = (fs::symlink_metadata(a), fs::symlink_metadata(b)) else {
        return false;
    };
    if !meta_a.file_type().is_file()
        || !meta_b.file_type().is_file()
        || meta_a.len() != meta_b.len()
    {
        return false;
    }
    match (fs::read(a), fs::read(b)) {
        (Ok(bytes_a), Ok(bytes_b)) => bytes_a == bytes_b,
        _ => false,
    }
}

pub(crate) fn is_strict_file_prefix(partial_path: &Path, full_path: &Path) -> bool {
    let (Ok(meta_partial), Ok(meta_full)) = (
        fs::symlink_metadata(partial_path),
        fs::symlink_metadata(full_path),
    ) else {
        return false;
    };
    if !meta_partial.file_type().is_file()
        || !meta_full.file_type().is_file()
        || meta_partial.len() >= meta_full.len()
    {
        return false;
    }
    match (fs::read(partial_path), fs::read(full_path)) {
        (Ok(partial_bytes), Ok(full_bytes)) => {
            partial_bytes.len() < full_bytes.len() && full_bytes.starts_with(&partial_bytes)
        }
        _ => false,
    }
}

/// Recovers any leftover atomic cleanup claims from a prior interrupted run before
/// claiming new files. Never deletes unknown or unverified claims and never overwrites
/// a different file now occupying the original path.
fn recover_interrupted_cleanup_claims(
    data_root: &Path,
    claims_dir: &Path,
    conflicted_rels: &mut BTreeSet<String>,
    conflicts: &mut Vec<String>,
) -> Result<(), DomainError> {
    if !existing_dir(claims_dir)? {
        return Ok(());
    }
    let mut meta_files = BTreeMap::<String, PathBuf>::new();
    let mut claim_files = BTreeMap::<String, PathBuf>::new();
    let mut copying_files = BTreeSet::<String>::new();
    for entry in read_dir_entries_sorted(claims_dir)? {
        let Some(name) = entry.file_name().and_then(|n| n.to_str()) else {
            conflicts.push(format!(
                "unexpected cleanup claim entry retained at {}",
                entry.display()
            ));
            continue;
        };
        if let Some(id) = name.strip_suffix(".json") {
            meta_files.insert(id.to_string(), entry);
        } else if let Some(id) = name.strip_suffix(".claim") {
            claim_files.insert(id.to_string(), entry);
        } else if let Some(id) = name.strip_suffix(".copying") {
            copying_files.insert(id.to_string());
        } else {
            conflicts.push(format!(
                "unexpected cleanup claim entry retained at {}",
                entry.display()
            ));
        }
    }

    for (id, meta_path) in meta_files {
        let copying_path = claims_dir.join(format!("{id}.copying"));
        let had_copying_marker = copying_files.remove(&id);
        let Some(claim_path) = claim_files.remove(&id) else {
            // Crash occurred either before `rename(target, claim)` or after `remove_file(claim)`.
            if had_copying_marker {
                remove_file_if_exists(
                    &copying_path,
                    "Failed to remove orphaned cleanup restore copying marker",
                )?;
            }
            remove_file_if_exists(
                &meta_path,
                "Failed to remove orphaned cleanup claim metadata",
            )?;
            continue;
        };
        let meta = match fs::read(&meta_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<CleanupClaimMetadata>(&bytes).ok())
        {
            Some(meta) => meta,
            None => {
                conflicts.push(format!(
                    "unreadable cleanup claim metadata {}; retained claim at {}",
                    meta_path.display(),
                    claim_path.display()
                ));
                continue;
            }
        };
        let Ok(safe_rel) = validate_relative_cleanup_path(&meta.relative_path) else {
            conflicts.push(format!(
                "invalid relative path '{}' in {}; retained claim at {}",
                meta.relative_path,
                meta_path.display(),
                claim_path.display()
            ));
            continue;
        };
        let target = data_root.join(&safe_rel);
        if restore_claimed_file_no_overwrite(&claim_path, &target, &copying_path)? {
            remove_file_if_exists(
                &meta_path,
                "Failed to remove recovered cleanup claim metadata",
            )?;
        } else if files_have_identical_bytes(&claim_path, &target) {
            // Handles a crash between publishing `claim` to `target` and `remove_file(claim)`.
            remove_file_if_exists(
                &copying_path,
                "Failed to remove recovered cleanup restore copying marker",
            )?;
            remove_file_if_exists(
                &claim_path,
                "Failed to remove duplicate restored cleanup claim",
            )?;
            remove_file_if_exists(
                &meta_path,
                "Failed to remove recovered cleanup claim metadata",
            )?;
        } else if had_copying_marker
            && copying_path.exists()
            && is_strict_file_prefix(&target, &claim_path)
        {
            // Handles a crash mid-copy on filesystems without hard links (e.g. Android FUSE):
            // `target` is provably our own truncated fallback copy, never an external file.
            remove_file_if_exists(&target, "Failed to remove truncated restored cleanup file")?;
            remove_file_if_exists(
                &copying_path,
                "Failed to remove stale cleanup restore copying marker",
            )?;
            if restore_claimed_file_no_overwrite(&claim_path, &target, &copying_path)? {
                remove_file_if_exists(
                    &meta_path,
                    "Failed to remove recovered cleanup claim metadata",
                )?;
            } else {
                conflicted_rels.insert(meta.relative_path.clone());
                conflicts.push(format!(
                    "{} (interrupted cleanup claim retained at {}; concurrent entry appeared at original path during recovery)",
                    meta.relative_path,
                    claim_path.display()
                ));
            }
        } else {
            conflicted_rels.insert(meta.relative_path.clone());
            conflicts.push(format!(
                "{} (interrupted cleanup claim retained at {}; newer entry at original path untouched)",
                meta.relative_path,
                claim_path.display()
            ));
        }
    }

    for id in copying_files {
        if !claim_files.contains_key(&id) {
            remove_file_if_exists(
                &claims_dir.join(format!("{id}.copying")),
                "Failed to remove orphaned cleanup restore copying marker",
            )?;
        }
    }

    for claim_path in claim_files.into_values() {
        conflicts.push(format!(
            "orphaned cleanup claim without metadata retained at {}",
            claim_path.display()
        ));
    }

    Ok(())
}

/// Removes ONLY the exact flat files verified and imported into SQLite whose on-disk
/// `(byte_len, sha256)` fingerprint STILL matches the migrated bytes.
///
/// - Each candidate file is first atomically claimed via same-volume `rename` into
///   `<data_root>/_tauritavern/.cleanup-claims/<uuid>.claim` (paired with durable
///   `<uuid>.json` metadata), then read and hashed from the claimed object, and ONLY
///   the claimed object is removed. Any concurrent replacement at the original path
///   (including between the final read and delete) is never touched.
/// - Any claimed file whose bytes do not match is restored WITHOUT overwriting any
///   entry now at the original path; on collision or missing metadata, the claimed
///   object is retained as recovery material and reported as an explicit conflict error.
/// - Recovers leftover claims from interrupted runs before claiming new files.
/// - Fails fast on any I/O error other than `NotFound` (idempotent on retry).
/// - Prunes empty parent directories without ever calling `remove_dir_all`.
pub fn cleanup_migrated_files_strict(
    data_root: &Path,
    records: &[MigratedFileRecord],
) -> Result<(), DomainError> {
    let private_root = data_root.join("_tauritavern");
    let claims_dir = private_root.join(SQLITE_CLEANUP_CLAIMS_DIR);
    let claims_dir_existed = match fs::symlink_metadata(&claims_dir) {
        Ok(_) => true,
        Err(error) if error.kind() == ErrorKind::NotFound => false,
        Err(error) => {
            return Err(DomainError::InternalError(format!(
                "Failed to inspect cleanup claims directory {}: {error}",
                claims_dir.display()
            )));
        }
    };
    if records.is_empty() && !claims_dir_existed {
        return Ok(());
    }

    let protected_roots: BTreeSet<PathBuf> = [
        data_root.to_path_buf(),
        data_root.join("default-user"),
        private_root.clone(),
        claims_dir.clone(),
        data_root.join("default-user").join("user"),
        data_root.join("default-user").join("user").join("cache"),
        private_root.join("extension-store"),
        private_root.join("agent-workspaces"),
    ]
    .into_iter()
    .collect();

    let mut unique_files = BTreeMap::<String, (u64, String)>::new();
    for rec in records {
        if let Some((prev_len, prev_sha)) = unique_files.get(&rec.relative_path) {
            if *prev_len != rec.byte_len || *prev_sha != rec.sha256 {
                return Err(DomainError::InvalidData(format!(
                    "Conflicting fingerprints in cleanup manifest for {}",
                    rec.relative_path
                )));
            }
        } else {
            unique_files.insert(
                rec.relative_path.clone(),
                (rec.byte_len, rec.sha256.clone()),
            );
        }
    }

    let mut conflicted_rels = BTreeSet::<String>::new();
    let mut modified_conflicts = Vec::<String>::new();
    if claims_dir_existed {
        recover_interrupted_cleanup_claims(
            data_root,
            &claims_dir,
            &mut conflicted_rels,
            &mut modified_conflicts,
        )?;
    }

    let created_private_root = !private_root.exists();
    let mut ensured_claims_dir = claims_dir_existed;
    let mut candidate_dirs = BTreeSet::<PathBuf>::new();

    for (rel, (expected_len, expected_sha)) in &unique_files {
        if conflicted_rels.contains(rel) {
            continue;
        }
        let safe_rel = validate_relative_cleanup_path(rel)?;
        let target = data_root.join(&safe_rel);
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => {
                modified_conflicts.push(format!(
                    "{rel} (expected regular file, found non-file; retained untouched)"
                ));
                continue;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(DomainError::InternalError(format!(
                    "Failed to inspect migrated flat file {}: {error}",
                    target.display()
                )));
            }
        }

        if !ensured_claims_dir {
            fs::create_dir_all(&claims_dir).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to create cleanup claims directory {}: {error}",
                    claims_dir.display()
                ))
            })?;
            ensured_claims_dir = true;
        }

        let claim_id = Uuid::new_v4().simple().to_string();
        let claim_path = claims_dir.join(format!("{claim_id}.claim"));
        let meta_path = claims_dir.join(format!("{claim_id}.json"));
        let copying_path = claims_dir.join(format!("{claim_id}.copying"));
        write_claim_metadata_durable(&meta_path, rel)?;

        match fs::rename(&target, &claim_path) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let _ = fs::remove_file(&meta_path);
                continue;
            }
            Err(error) => {
                let _ = fs::remove_file(&meta_path);
                return Err(DomainError::InternalError(format!(
                    "Failed to atomically claim migrated flat file {} into {}: {error}",
                    target.display(),
                    claim_path.display()
                )));
            }
        }

        let current_bytes = match fs::read(&claim_path) {
            Ok(bytes) => bytes,
            Err(error) => {
                if matches!(
                    restore_claimed_file_no_overwrite(&claim_path, &target, &copying_path),
                    Ok(true)
                ) {
                    let _ = fs::remove_file(&meta_path);
                }
                return Err(DomainError::InternalError(format!(
                    "Failed to read claimed migrated flat file {} (original {}) for fingerprint verification: {error}",
                    claim_path.display(),
                    target.display()
                )));
            }
        };

        #[cfg(test)]
        tests::invoke_after_cleanup_read_hook(&target);

        if current_bytes.len() as u64 == *expected_len
            && sha256_hex(&current_bytes) == *expected_sha
        {
            remove_file_if_exists(&claim_path, "Failed to remove verified claimed flat file")?;
            remove_file_if_exists(&meta_path, "Failed to remove cleanup claim metadata")?;

            let mut current = target.parent();
            while let Some(dir) = current {
                if protected_roots.contains(dir) || !dir.starts_with(data_root) {
                    break;
                }
                candidate_dirs.insert(dir.to_path_buf());
                current = dir.parent();
            }
        } else if restore_claimed_file_no_overwrite(&claim_path, &target, &copying_path)? {
            remove_file_if_exists(
                &meta_path,
                "Failed to remove restored cleanup claim metadata",
            )?;
            modified_conflicts.push(rel.clone());
        } else {
            modified_conflicts.push(format!(
                "{rel} (unverified claimed file retained at {}; concurrent file at original path untouched)",
                claim_path.display()
            ));
        }
    }

    let mut dirs_deepest_first: Vec<PathBuf> = candidate_dirs.into_iter().collect();
    dirs_deepest_first.sort_by(|a, b| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| b.cmp(a))
    });

    for dir in dirs_deepest_first {
        remove_dir_if_empty(&dir, "Failed to prune empty migrated directory")?;
    }
    if ensured_claims_dir {
        remove_dir_if_empty(
            &claims_dir,
            "Failed to prune empty cleanup claims directory",
        )?;
    }
    if created_private_root {
        remove_dir_if_empty(
            &private_root,
            "Failed to prune empty temporary _tauritavern directory",
        )?;
    }

    if !modified_conflicts.is_empty() {
        return Err(DomainError::InvalidData(format!(
            "Refused to delete migrated flat file(s) whose contents changed since migration (retained on disk): {}",
            modified_conflicts.join(", ")
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    type AfterChatReadHook = Box<dyn FnMut(&Path)>;

    std::thread_local! {
        static AFTER_CHAT_READ_HOOK: std::cell::RefCell<Option<AfterChatReadHook>> =
            std::cell::RefCell::new(None);
        static AFTER_CLEANUP_READ_HOOK: std::cell::RefCell<Option<AfterChatReadHook>> =
            std::cell::RefCell::new(None);
    }

    pub(super) fn invoke_after_chat_read_hook(path: &Path) {
        AFTER_CHAT_READ_HOOK.with(|cell| {
            if let Some(hook) = cell.borrow_mut().as_mut() {
                hook(path);
            }
        });
    }

    pub(super) fn invoke_after_cleanup_read_hook(path: &Path) {
        AFTER_CLEANUP_READ_HOOK.with(|cell| {
            if let Some(hook) = cell.borrow_mut().as_mut() {
                hook(path);
            }
        });
    }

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
        fs::create_dir_all(user.join("movingUI")).unwrap();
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
        fs::write(
            user.join("movingUI/Layout1.json"),
            r#"{"name":"Layout1","movingUIState":{}}"#,
        )
        .unwrap();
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
        assert!(
            backup_dir
                .join("default-user/movingUI/Layout1.json")
                .is_file()
        );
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
        assert_eq!(summary.counts.moving_ui_presets, 1);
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

        // 2. Simulate an already-migrated v1 DB where Bob overwrote Alice's KV entry
        // (with timestamp matching pre-edit migration), then reopen with v2 and verify
        // trusted local backup recovery restores Alice's exact value without conflicts.
        let bob_backup_mtime = file_mtime_ms(
            &backup_dir.join("default-user/chats/Bob/.tauritavern/dup-id/ext/state.json"),
        );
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
                     PRAGMA user_version = 1;",
                )
                .map_err(|e| map_sqlite_error("downgrade to v1", e))?;
                conn.execute(
                    "INSERT INTO chat_store_kv
                         (scope_kind, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
                     VALUES ('character', 'dup-id', 'ext', 'state', '{\"from\":\"bob\"}', ?1)",
                    [bob_backup_mtime],
                )
                .map_err(|e| map_sqlite_error("seed v1 collision", e))?;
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
        assert!(upgraded.unresolved_v1_kv_conflicts().unwrap().is_empty());
    }

    #[test]
    fn v1_to_v2_upgrade_preserves_non_colliding_edits_and_quarantines_unprovable_collisions() {
        use crate::sqlite::schema::META_V1_KV_UPGRADE_CONFLICTS;

        let read_kv_opt =
            |lib: &SqliteLibrary, owner: &str, id: &str, key: &str| -> Option<String> {
                lib.with_read(|conn| {
                    query_optional(
                        conn,
                        "SELECT raw_json FROM chat_store_kv
                     WHERE scope_kind = 'character' AND owner_key = ?1 AND owner_identity = ?2
                       AND namespace = 'ext' AND entry_key = ?3",
                        params![owner, id, key],
                        |r| r.get(0),
                        "read kv opt",
                    )
                })
                .expect("read kv opt")
            };

        // Case A: Single character (non-colliding) edited value A -> B and deleted key D in v1.
        // Upgrade MUST keep B and MUST NOT resurrect D from the initial backup.
        {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            let user = root.join("default-user");
            fs::create_dir_all(user.join("chats/Solo/.tauritavern/solo-id/ext")).unwrap();
            fs::write(
                user.join("chats/Solo/c1.jsonl"),
                "{\"chat_metadata\":{\"integrity\":\"solo-id\"}}\n{\"name\":\"Solo\",\"mes\":\"hi\"}\n",
            )
            .unwrap();
            fs::write(
                user.join("chats/Solo/.tauritavern/solo-id/ext/state.json"),
                r#"{"v":"A"}"#,
            )
            .unwrap();
            fs::write(
                user.join("chats/Solo/.tauritavern/solo-id/ext/removed.json"),
                r#"{"v":"D"}"#,
            )
            .unwrap();

            let lib = SqliteLibrary::open(root).unwrap();
            let (backup_dir, _) = migrate_core_only_if_needed(&lib).unwrap().unwrap();
            lib.with_write(|conn| {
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
                     VALUES ('character', 'solo-id', 'ext', 'state', '{\"v\":\"B\"}', 9999999999999);
                     PRAGMA user_version = 1;",
                )
                .map_err(|e| map_sqlite_error("downgrade solo to v1", e))?;
                conn.execute(
                    "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('flat_migration_backup_dir', ?1)",
                    [backup_dir.display().to_string()],
                )
                .map_err(|e| map_sqlite_error("set backup dir", e))?;
                Ok(())
            })
            .unwrap();
            lib.close_all_connections().unwrap();

            let upgraded = SqliteLibrary::open(root).unwrap();
            assert_eq!(
                read_kv_opt(&upgraded, "Solo", "solo-id", "state").as_deref(),
                Some(r#"{"v":"B"}"#)
            );
            assert_eq!(read_kv_opt(&upgraded, "Solo", "solo-id", "removed"), None);
            assert!(upgraded.unresolved_v1_kv_conflicts().unwrap().is_empty());
        }

        // Case B: Two characters share integrity, backup exists, but v1 value was edited post-migration.
        // Upgrade MUST NOT overwrite with stale backup and MUST NOT copy to both characters;
        // it must quarantine & report the ambiguous collision explicitly.
        {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            let user = root.join("default-user");
            fs::create_dir_all(user.join("chats/Alice/.tauritavern/dup-id/ext")).unwrap();
            fs::create_dir_all(user.join("chats/Bob/.tauritavern/dup-id/ext")).unwrap();
            for ch in ["Alice", "Bob"] {
                fs::write(
                    user.join(format!("chats/{ch}/c1.jsonl")),
                    format!(
                        "{{\"chat_metadata\":{{\"integrity\":\"dup-id\"}}}}\n{{\"name\":\"{ch}\",\"mes\":\"hi\"}}\n"
                    ),
                )
                .unwrap();
            }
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

            let lib = SqliteLibrary::open(root).unwrap();
            let (backup_dir, _) = migrate_core_only_if_needed(&lib).unwrap().unwrap();
            lib.with_write(|conn| {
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
                     VALUES ('character', 'dup-id', 'ext', 'state', '{\"from\":\"edited-in-v1\"}', 9999999999999);
                     PRAGMA user_version = 1;",
                )
                .map_err(|e| map_sqlite_error("downgrade edited collision", e))?;
                conn.execute(
                    "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('flat_migration_backup_dir', ?1)",
                    [backup_dir.display().to_string()],
                )
                .map_err(|e| map_sqlite_error("set backup dir", e))?;
                Ok(())
            })
            .unwrap();
            lib.close_all_connections().unwrap();

            let upgraded = SqliteLibrary::open(root).unwrap();
            assert_eq!(read_kv_opt(&upgraded, "Alice", "dup-id", "state"), None);
            assert_eq!(read_kv_opt(&upgraded, "Bob", "dup-id", "state"), None);
            let conflicts = upgraded.unresolved_v1_kv_conflicts().unwrap();
            assert_eq!(conflicts.len(), 1);
            assert_eq!(conflicts[0].reason, "post_migration_edit_ambiguous");
            assert_eq!(conflicts[0].raw_json, r#"{"from":"edited-in-v1"}"#);
            assert_eq!(conflicts[0].candidate_owners, vec!["Alice", "Bob"]);
            assert!(conflicts[0].backup_candidates.is_some());
            assert!(
                upgraded
                    .get_meta(META_V1_KV_UPGRADE_CONFLICTS)
                    .unwrap()
                    .is_some()
            );
        }

        // Case C: Two characters share integrity, with NO backup OR an untrusted foreign backup path
        // (e.g. carried inside an imported Data Archive). Upgrade MUST reject the foreign path,
        // NOT broadcast the value to both characters, and preserve the conflict explicitly.
        {
            let foreign_temp = tempfile::tempdir().unwrap();
            let foreign_backup = foreign_temp.path().join("legacy-flat-backup-foreign");
            fs::create_dir_all(
                foreign_backup.join("default-user/chats/Alice/.tauritavern/dup-id/ext"),
            )
            .unwrap();
            fs::create_dir_all(
                foreign_backup.join("default-user/chats/Bob/.tauritavern/dup-id/ext"),
            )
            .unwrap();
            fs::write(
                foreign_backup.join("default-user/chats/Alice/.tauritavern/dup-id/ext/state.json"),
                r#"{"from":"foreign-alice"}"#,
            )
            .unwrap();
            fs::write(
                foreign_backup.join("default-user/chats/Bob/.tauritavern/dup-id/ext/state.json"),
                r#"{"from":"foreign-bob"}"#,
            )
            .unwrap();
            let foreign_mtime = file_mtime_ms(
                &foreign_backup.join("default-user/chats/Bob/.tauritavern/dup-id/ext/state.json"),
            );

            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            let lib = SqliteLibrary::open(root).unwrap();
            lib.with_write(|conn| {
                conn.execute_batch(
                    "INSERT INTO chats (kind, owner_key, file_name, integrity, header_raw, created_at_ms, updated_at_ms)
                     VALUES ('character', 'Alice', 'c1', 'dup-id', '{}', 1, 1),
                            ('character', 'Bob', 'c1', 'dup-id', '{}', 1, 1);
                     DROP TABLE chat_store_kv;
                     CREATE TABLE chat_store_kv (
                         scope_kind TEXT NOT NULL CHECK(scope_kind IN ('character', 'group')),
                         owner_identity TEXT NOT NULL,
                         namespace TEXT NOT NULL,
                         entry_key TEXT NOT NULL,
                         raw_json TEXT NOT NULL,
                         updated_at_ms INTEGER NOT NULL,
                         PRIMARY KEY (scope_kind, owner_identity, namespace, entry_key)
                     );
                     PRAGMA user_version = 1;",
                )
                .map_err(|e| map_sqlite_error("seed foreign backup collision", e))?;
                conn.execute(
                    "INSERT INTO chat_store_kv
                         (scope_kind, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
                     VALUES ('character', 'dup-id', 'ext', 'state', '{\"from\":\"foreign-bob\"}', ?1)",
                    [foreign_mtime],
                )
                .map_err(|e| map_sqlite_error("insert foreign collision kv", e))?;
                conn.execute(
                    "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('flat_migration_backup_dir', ?1)",
                    [foreign_backup.display().to_string()],
                )
                .map_err(|e| map_sqlite_error("set foreign backup path", e))?;
                Ok(())
            })
            .unwrap();
            lib.close_all_connections().unwrap();

            let upgraded = SqliteLibrary::open(root).unwrap();
            assert_eq!(read_kv_opt(&upgraded, "Alice", "dup-id", "state"), None);
            assert_eq!(read_kv_opt(&upgraded, "Bob", "dup-id", "state"), None);
            let conflicts = upgraded.unresolved_v1_kv_conflicts().unwrap();
            assert_eq!(conflicts.len(), 1);
            assert_eq!(conflicts[0].reason, "missing_or_untrusted_backup");
            assert_eq!(conflicts[0].raw_json, r#"{"from":"foreign-bob"}"#);
            assert!(conflicts[0].backup_candidates.is_none());
        }
    }

    #[test]
    fn migration_consumes_chat_aliases_and_validates_ownership_conflicts() {
        // 1. Alice#1 -> Alice alias migrates chats and .tauritavern store under canonical `Alice#1`.
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let user = root.join("default-user");
        fs::create_dir_all(user.join("characters")).unwrap();
        fs::create_dir_all(user.join("chats/Alice/.tauritavern/integ-hash/ext")).unwrap();
        fs::create_dir_all(user.join("user/cache")).unwrap();

        fs::write(user.join("characters/Alice#1.png"), b"placeholder-png").unwrap();
        fs::write(
            user.join("user/cache/chat_aliases_v1.json"),
            r#"{"version":1,"aliases":{"Alice#1":{"dir":"Alice","reason":"legacy-avatar-url-normalizer","created_at":"2026-06-06T00:00:00Z"}}}"#,
        )
        .unwrap();
        fs::write(
            user.join("chats/Alice/history.jsonl"),
            "{\"chat_metadata\":{\"integrity\":\"integ-hash\"}}\n{\"name\":\"Alice\",\"mes\":\"Remember me\"}\n",
        )
        .unwrap();
        fs::write(
            user.join("chats/Alice/.tauritavern/integ-hash/ext/memo.json"),
            r#"{"kept":true}"#,
        )
        .unwrap();

        let library = SqliteLibrary::open(root).expect("open library");
        let (_, summary) = migrate_core_only_if_needed(&library)
            .expect("migrate with alias")
            .expect("ran");
        assert_eq!(summary.counts.character_chats, 1);
        assert_eq!(summary.counts.chat_store_entries, 1);

        let (chat_owner, store_owner): (String, String) = library
            .with_read(|conn| {
                let c = conn
                    .query_row(
                        "SELECT owner_key FROM chats WHERE kind = 'character' AND file_name = 'history'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("read aliased chat owner", e))?;
                let s = conn
                    .query_row(
                        "SELECT owner_key FROM chat_store_kv WHERE scope_kind = 'character' AND owner_identity = 'integ-hash'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("read aliased store owner", e))?;
                Ok((c, s))
            })
            .unwrap();
        assert_eq!(chat_owner, "Alice#1");
        assert_eq!(store_owner, "Alice#1");

        // 2. Ownership conflict: if `characters/Alice.png` also exists, aliasing `Alice#1 -> Alice` must fail fast.
        let conflict_temp = tempfile::tempdir().expect("tempdir");
        let conflict_root = conflict_temp.path();
        let conflict_user = conflict_root.join("default-user");
        fs::create_dir_all(conflict_user.join("characters")).unwrap();
        fs::create_dir_all(conflict_user.join("chats/Alice")).unwrap();
        fs::create_dir_all(conflict_user.join("user/cache")).unwrap();
        fs::write(conflict_user.join("characters/Alice#1.png"), b"p1").unwrap();
        fs::write(conflict_user.join("characters/Alice.png"), b"p2").unwrap();
        fs::write(
            conflict_user.join("user/cache/chat_aliases_v1.json"),
            r#"{"version":1,"aliases":{"Alice#1":{"dir":"Alice"}}}"#,
        )
        .unwrap();
        fs::write(
            conflict_user.join("chats/Alice/c1.jsonl"),
            "{\"chat_metadata\":{}}\n{\"name\":\"Alice\",\"mes\":\"hi\"}\n",
        )
        .unwrap();

        let conflict_lib = SqliteLibrary::open(conflict_root).expect("open conflict lib");
        let err = migrate_core_only_if_needed(&conflict_lib).unwrap_err();
        assert!(matches!(err, DomainError::InvalidData(_)));
    }

    #[test]
    fn chat_migration_fingerprint_binds_parsed_bytes_and_retains_same_length_replacement() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let chat_dir = root.join("default-user/chats/Alice");
        fs::create_dir_all(&chat_dir).unwrap();
        let chat_path = chat_dir.join("c1.jsonl");
        let original =
            b"{\"chat_metadata\":{}}\n{\"name\":\"Alice\",\"mes\":\"payload-from-AAA\"}\n";
        let replacement =
            b"{\"chat_metadata\":{}}\n{\"name\":\"Alice\",\"mes\":\"payload-from-BBB\"}\n";
        assert_eq!(original.len(), replacement.len());
        fs::write(&chat_path, original).unwrap();

        let target_clone = chat_path.clone();
        let replaced_bytes = replacement.to_vec();
        AFTER_CHAT_READ_HOOK.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |p: &Path| {
                if p == target_clone {
                    fs::write(p, &replaced_bytes).unwrap();
                }
            }));
        });

        let lib = SqliteLibrary::open(root).expect("open sqlite");
        let migrated_files = lib.with_tx(|tx| {
            let (_summary, files) =
                migrate_core_flat_data_in_tx(tx, root, MigrationMode::StartupAutoMigrate)?;
            Ok(files)
        });
        AFTER_CHAT_READ_HOOK.with(|cell| *cell.borrow_mut() = None);
        let migrated_files = migrated_files.expect("migration of original bytes succeeds");

        // SQLite contains the originally read bytes (AAA), not the concurrent replacement (BBB).
        let stored_mes: String = lib
            .with_read(|conn| {
                conn.query_row("SELECT mes FROM chat_messages LIMIT 1", [], |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read stored mes", e))
            })
            .unwrap();
        assert_eq!(stored_mes, "payload-from-AAA");

        // Cleanup MUST compare against AAA's fingerprint, refuse to delete BBB, and report conflict.
        let err = cleanup_migrated_files_strict(root, &migrated_files)
            .expect_err("cleanup must reject file replaced between read and manifest recording");
        assert!(
            err.to_string()
                .contains("default-user/chats/Alice/c1.jsonl")
        );
        assert_eq!(
            fs::read(&chat_path).unwrap(),
            replacement,
            "unmigrated same-length replacement B must stay intact on disk"
        );
    }

    #[test]
    fn cleanup_atomic_claim_preserves_file_replaced_between_read_and_delete_on_match() {
        use std::sync::{Arc, Barrier};

        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let target = root.join("default-user/chats/Alice/c1.jsonl");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        let migrated_a = b"{\"chat_metadata\":{}}\n{\"name\":\"Alice\",\"mes\":\"AAA\"}\n";
        let replacement_b = b"{\"chat_metadata\":{}}\n{\"name\":\"Alice\",\"mes\":\"BBB\"}\n";
        fs::write(&target, migrated_a).unwrap();

        let read_done = Arc::new(Barrier::new(2));
        let replace_done = Arc::new(Barrier::new(2));
        let t_read = Arc::clone(&read_done);
        let t_replace = Arc::clone(&replace_done);
        let t_target = target.clone();
        let replacer = std::thread::spawn(move || {
            t_read.wait();
            fs::write(&t_target, replacement_b).expect("write replacement B at original path");
            t_replace.wait();
        });

        let expected_target = target.clone();
        AFTER_CLEANUP_READ_HOOK.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |p: &Path| {
                if p == expected_target {
                    read_done.wait();
                    replace_done.wait();
                }
            }));
        });
        let record = MigratedFileRecord {
            relative_path: "default-user/chats/Alice/c1.jsonl".to_string(),
            byte_len: migrated_a.len() as u64,
            sha256: sha256_hex(migrated_a),
        };
        let result = cleanup_migrated_files_strict(root, &[record]);
        AFTER_CLEANUP_READ_HOOK.with(|cell| *cell.borrow_mut() = None);
        replacer.join().expect("replacer thread joined");

        result.expect("matching claimed file A should be deleted cleanly");
        assert_eq!(
            fs::read(&target).unwrap(),
            replacement_b,
            "concurrent replacement B written between final read and delete must remain intact"
        );
        assert!(
            !root.join("_tauritavern").exists(),
            "temporary _tauritavern/.cleanup-claims directory should be pruned when empty"
        );
    }

    #[test]
    fn cleanup_atomic_claim_preserves_both_files_when_replaced_between_read_and_restore_on_mismatch()
     {
        use std::sync::{Arc, Barrier};

        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let target = root.join("default-user/chats/Alice/c1.jsonl");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        let expected_a = b"migrated-bytes-AAA";
        let modified_a_prime = b"modified-before-claim-A-prime";
        let concurrent_c = b"brand-new-concurrent-CCC";
        fs::write(&target, modified_a_prime).unwrap();

        let read_done = Arc::new(Barrier::new(2));
        let replace_done = Arc::new(Barrier::new(2));
        let t_read = Arc::clone(&read_done);
        let t_replace = Arc::clone(&replace_done);
        let t_target = target.clone();
        let replacer = std::thread::spawn(move || {
            t_read.wait();
            fs::write(&t_target, concurrent_c).expect("write concurrent C at original path");
            t_replace.wait();
        });

        let expected_target = target.clone();
        AFTER_CLEANUP_READ_HOOK.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |p: &Path| {
                if p == expected_target {
                    read_done.wait();
                    replace_done.wait();
                }
            }));
        });
        let record = MigratedFileRecord {
            relative_path: "default-user/chats/Alice/c1.jsonl".to_string(),
            byte_len: expected_a.len() as u64,
            sha256: sha256_hex(expected_a),
        };
        let err = cleanup_migrated_files_strict(root, std::slice::from_ref(&record)).expect_err(
            "mismatching claimed file colliding with concurrent C must report conflict",
        );
        AFTER_CLEANUP_READ_HOOK.with(|cell| *cell.borrow_mut() = None);
        replacer.join().expect("replacer thread joined");

        let msg = err.to_string();
        assert!(msg.contains("default-user/chats/Alice/c1.jsonl"), "{msg}");
        assert!(msg.contains(".claim"), "{msg}");
        assert_eq!(fs::read(&target).unwrap(), concurrent_c);

        let claims_dir = root.join("_tauritavern").join(SQLITE_CLEANUP_CLAIMS_DIR);
        let claim_files: Vec<PathBuf> = read_dir_entries_sorted(&claims_dir)
            .unwrap()
            .into_iter()
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("claim"))
            .collect();
        assert_eq!(claim_files.len(), 1);
        assert_eq!(fs::read(&claim_files[0]).unwrap(), modified_a_prime);

        // Retrying cleanup while C is still at `target` keeps both C and the claim untouched.
        assert!(cleanup_migrated_files_strict(root, &[record]).is_err());
        assert_eq!(fs::read(&target).unwrap(), concurrent_c);
        assert_eq!(fs::read(&claim_files[0]).unwrap(), modified_a_prime);
    }

    #[test]
    fn cleanup_recovers_interrupted_claims_and_handles_conflicts_and_orphans() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let claims_dir = root.join("_tauritavern").join(SQLITE_CLEANUP_CLAIMS_DIR);
        fs::create_dir_all(&claims_dir).unwrap();

        let matching_bytes = b"match-AAA";
        let mismatch_bytes = b"mismatch-OLD";
        let conflict_claim_bytes = b"conflict-CLAIMED";
        let conflict_new_bytes = b"conflict-NEW-D";

        // 1. Interrupted matching claim with target absent -> restored then verified-deleted.
        fs::write(claims_dir.join("id1.claim"), matching_bytes).unwrap();
        write_claim_metadata_durable(
            &claims_dir.join("id1.json"),
            "default-user/chats/Alice/m1.jsonl",
        )
        .unwrap();
        // 2. Interrupted mismatching claim with target absent -> restored to target & reported.
        fs::write(claims_dir.join("id2.claim"), mismatch_bytes).unwrap();
        write_claim_metadata_durable(
            &claims_dir.join("id2.json"),
            "default-user/chats/Alice/m2.jsonl",
        )
        .unwrap();
        // 3. Interrupted claim with DIFFERENT new file D at target -> D untouched, claim preserved.
        let conflict_target = root.join("default-user/chats/Alice/m3.jsonl");
        fs::create_dir_all(conflict_target.parent().unwrap()).unwrap();
        fs::write(&conflict_target, conflict_new_bytes).unwrap();
        fs::write(claims_dir.join("id3.claim"), conflict_claim_bytes).unwrap();
        write_claim_metadata_durable(
            &claims_dir.join("id3.json"),
            "default-user/chats/Alice/m3.jsonl",
        )
        .unwrap();
        // 4. Orphaned metadata (crash after unlink or before rename) -> cleanly removed.
        write_claim_metadata_durable(
            &claims_dir.join("id4.json"),
            "default-user/chats/Alice/gone.jsonl",
        )
        .unwrap();
        // 5. Orphaned claim without metadata -> preserved & reported.
        fs::write(claims_dir.join("id5.claim"), b"orphan-payload").unwrap();

        let records = vec![
            MigratedFileRecord {
                relative_path: "default-user/chats/Alice/m1.jsonl".to_string(),
                byte_len: matching_bytes.len() as u64,
                sha256: sha256_hex(matching_bytes),
            },
            MigratedFileRecord {
                relative_path: "default-user/chats/Alice/m2.jsonl".to_string(),
                byte_len: matching_bytes.len() as u64,
                sha256: sha256_hex(matching_bytes),
            },
            MigratedFileRecord {
                relative_path: "default-user/chats/Alice/m3.jsonl".to_string(),
                byte_len: conflict_new_bytes.len() as u64,
                sha256: sha256_hex(conflict_new_bytes),
            },
        ];

        let err = cleanup_migrated_files_strict(root, &records)
            .expect_err("conflicts and orphan claim must be reported");
        let msg = err.to_string();
        assert!(msg.contains("m2.jsonl"), "{msg}");
        assert!(msg.contains("m3.jsonl"), "{msg}");
        assert!(msg.contains("id5.claim"), "{msg}");

        assert!(!root.join("default-user/chats/Alice/m1.jsonl").exists());
        assert_eq!(
            fs::read(root.join("default-user/chats/Alice/m2.jsonl")).unwrap(),
            mismatch_bytes
        );
        // Even though D matched m3's expected fingerprint, conflicted_rels blocked deleting D!
        assert_eq!(fs::read(&conflict_target).unwrap(), conflict_new_bytes);
        assert_eq!(
            fs::read(claims_dir.join("id3.claim")).unwrap(),
            conflict_claim_bytes
        );
        assert!(claims_dir.join("id3.json").exists());
        assert!(!claims_dir.join("id4.json").exists());
        assert_eq!(
            fs::read(claims_dir.join("id5.claim")).unwrap(),
            b"orphan-payload"
        );
    }

    #[test]
    fn cleanup_recovers_interrupted_copying_prefix_and_preserves_external_non_prefix() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let claims_dir = root.join("_tauritavern").join(SQLITE_CLEANUP_CLAIMS_DIR);
        let alice_dir = root.join("default-user/chats/Alice");
        fs::create_dir_all(&claims_dir).unwrap();
        fs::create_dir_all(&alice_dir).unwrap();

        let full_bytes = b"full-migrated-chat-contents-for-fuse-recovery";

        // 1. Truncated prefix + `.copying` marker -> recovers full file and removes claim artifacts.
        let trunc_target = alice_dir.join("trunc.jsonl");
        fs::write(&trunc_target, &full_bytes[..12]).unwrap();
        fs::write(claims_dir.join("trunc.claim"), full_bytes).unwrap();
        write_claim_metadata_durable(
            &claims_dir.join("trunc.json"),
            "default-user/chats/Alice/trunc.jsonl",
        )
        .unwrap();
        write_synced_copying_marker(&claims_dir.join("trunc.copying")).unwrap();

        // 2. Zero-byte target + `.copying` marker -> recovers full file cleanly.
        let empty_target = alice_dir.join("empty.jsonl");
        fs::write(&empty_target, b"").unwrap();
        fs::write(claims_dir.join("empty.claim"), full_bytes).unwrap();
        write_claim_metadata_durable(
            &claims_dir.join("empty.json"),
            "default-user/chats/Alice/empty.jsonl",
        )
        .unwrap();
        write_synced_copying_marker(&claims_dir.join("empty.copying")).unwrap();

        // 3. External shorter non-prefix file + `.copying` marker -> MUST conflict & preserve untouched!
        let ext_claim_bytes = b"original-claimed-bytes-longer-payload";
        let ext_new_bytes = b"external-new!";
        let ext_target = alice_dir.join("ext.jsonl");
        fs::write(&ext_target, ext_new_bytes).unwrap();
        fs::write(claims_dir.join("ext.claim"), ext_claim_bytes).unwrap();
        write_claim_metadata_durable(
            &claims_dir.join("ext.json"),
            "default-user/chats/Alice/ext.jsonl",
        )
        .unwrap();
        write_synced_copying_marker(&claims_dir.join("ext.copying")).unwrap();

        // 4. Orphan `.copying` without `.claim` or `.json` -> cleaned up without conflict.
        write_synced_copying_marker(&claims_dir.join("orphan.copying")).unwrap();

        let err = cleanup_migrated_files_strict(root, &[])
            .expect_err("external non-prefix target must still surface conflict");
        let msg = err.to_string();
        assert!(msg.contains("default-user/chats/Alice/ext.jsonl"), "{msg}");
        assert!(!msg.contains("trunc.jsonl"), "{msg}");
        assert!(!msg.contains("empty.jsonl"), "{msg}");
        assert!(!msg.contains("orphan.copying"), "{msg}");

        assert_eq!(fs::read(&trunc_target).unwrap(), full_bytes);
        assert!(!claims_dir.join("trunc.claim").exists());
        assert!(!claims_dir.join("trunc.json").exists());
        assert!(!claims_dir.join("trunc.copying").exists());

        assert_eq!(fs::read(&empty_target).unwrap(), full_bytes);
        assert!(!claims_dir.join("empty.claim").exists());
        assert!(!claims_dir.join("empty.json").exists());
        assert!(!claims_dir.join("empty.copying").exists());

        assert!(!claims_dir.join("orphan.copying").exists());

        assert_eq!(fs::read(&ext_target).unwrap(), ext_new_bytes);
        assert_eq!(
            fs::read(claims_dir.join("ext.claim")).unwrap(),
            ext_claim_bytes
        );
        assert!(claims_dir.join("ext.json").exists());
    }

    #[test]
    fn cleanup_pending_manifest_resume_cleans_unchanged_files_and_marks_completed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let alice_dir = root.join("default-user/chats/Alice");
        fs::create_dir_all(&alice_dir).unwrap();
        let chat_file = alice_dir.join("c1.jsonl");
        let legacy_file = root.join("default-user/settings.json");
        let chat_bytes = b"{\"chat_metadata\":{}}\n{\"name\":\"Alice\",\"mes\":\"hi\"}\n";
        fs::write(&chat_file, chat_bytes).unwrap();
        fs::write(&legacy_file, b"{\"legacy\":true}").unwrap();

        let library = SqliteLibrary::open(root).expect("open sqlite");
        let manifest_json = serde_json::to_string(&vec![
            PendingCleanupEntry::Fingerprinted(MigratedFileRecord {
                relative_path: "default-user/chats/Alice/c1.jsonl".to_string(),
                byte_len: chat_bytes.len() as u64,
                sha256: sha256_hex(chat_bytes),
            }),
            PendingCleanupEntry::LegacyUnverifiedPath("default-user/settings.json".to_string()),
            PendingCleanupEntry::LegacyUnverifiedPath("default-user/already-gone.json".to_string()),
        ])
        .unwrap();

        library
            .set_meta(META_FLAT_MIGRATION_STATE, MIGRATION_STATE_CLEANUP_PENDING)
            .unwrap();
        library
            .set_meta(META_FLAT_MIGRATION_PENDING_CLEANUP, &manifest_json)
            .unwrap();

        // Parse mixed pending manifest and reject corrupt manifest JSON.
        assert!(parse_pending_cleanup_manifest("{not-valid-json").is_err());
        let raw_manifest = library
            .get_meta(META_FLAT_MIGRATION_PENDING_CLEANUP)
            .unwrap()
            .expect("pending manifest present");
        let (fingerprinted, legacy_paths) =
            parse_pending_cleanup_manifest(&raw_manifest).expect("parse pending manifest");
        assert_eq!(fingerprinted.len(), 1);
        assert_eq!(legacy_paths.len(), 2);

        // Unchanged fingerprinted file is removed and empty subdir pruned; protected roots remain.
        cleanup_migrated_files_strict(root, &fingerprinted).expect("cleanup unchanged files");
        assert!(!chat_file.exists());
        assert!(!alice_dir.exists());
        assert!(root.join("default-user").is_dir());

        // Legacy unverified paths are retained untouched (never auto-deleted).
        let retained =
            collect_existing_legacy_unverified_paths(root, &legacy_paths).expect("collect legacy");
        assert_eq!(retained, vec!["default-user/settings.json"]);
        assert!(legacy_file.is_file());

        // Completing migration transitions state to completed and clears pending cleanup manifest.
        library
            .with_tx(super::super::mark_migration_completed_in_tx)
            .expect("mark completed");
        assert_eq!(
            library
                .get_meta(META_FLAT_MIGRATION_STATE)
                .unwrap()
                .as_deref(),
            Some(MIGRATION_STATE_COMPLETED)
        );
        assert_eq!(
            library
                .get_meta(META_FLAT_MIGRATION_PENDING_CLEANUP)
                .unwrap(),
            None
        );
    }

    #[test]
    fn cleanup_strict_rejects_conflicting_duplicates_traversals_and_preserves_dirs_and_symlinks() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let chats_dir = root.join("default-user/chats/Alice");
        fs::create_dir_all(&chats_dir).unwrap();

        // 1. Conflicting duplicate fingerprints for the same path fail fast without deleting file.
        let dup_file = chats_dir.join("dup.jsonl");
        let dup_bytes = b"exact-bytes";
        fs::write(&dup_file, dup_bytes).unwrap();
        let rec_a = MigratedFileRecord {
            relative_path: "default-user/chats/Alice/dup.jsonl".to_string(),
            byte_len: dup_bytes.len() as u64,
            sha256: sha256_hex(dup_bytes),
        };
        let rec_b = MigratedFileRecord {
            relative_path: "default-user/chats/Alice/dup.jsonl".to_string(),
            byte_len: dup_bytes.len() as u64,
            sha256: sha256_hex(b"other-bytes"),
        };
        // Place mismatching rec_b BEFORE matching rec_a so overwriting earlier duplicates would
        // erroneously match on-disk bytes and delete dup_file.
        let dup_err = cleanup_migrated_files_strict(root, &[rec_b, rec_a.clone()])
            .expect_err("conflicting duplicate manifest entries must fail");
        assert!(
            matches!(dup_err, DomainError::InvalidData(ref m) if m.contains("Conflicting fingerprints")),
            "got: {dup_err:?}"
        );
        assert_eq!(fs::read(&dup_file).unwrap(), dup_bytes);

        // Identical duplicate manifest entries succeed cleanly.
        cleanup_migrated_files_strict(root, &[rec_a.clone(), rec_a])
            .expect("identical duplicates succeed");
        assert!(!dup_file.exists());

        // 2. Traversal, absolute, empty, and leading `.` paths are rejected.
        for bad_rel in [
            "",
            "../outside.txt",
            "default-user/../../outside.txt",
            "./default-user/chats/a.jsonl",
            "/tmp/absolute.jsonl",
        ] {
            let rec = MigratedFileRecord {
                relative_path: bad_rel.to_string(),
                byte_len: 1,
                sha256: sha256_hex(b"x"),
            };
            let err = cleanup_migrated_files_strict(root, &[rec])
                .expect_err("traversal or invalid path must be rejected");
            assert!(
                matches!(err, DomainError::InvalidData(_)),
                "path {bad_rel:?} returned {err:?}"
            );
        }

        // 3. Directory at target path is preserved untouched and reported as conflict.
        let dir_target = root.join("default-user/chats/NotAFile");
        fs::create_dir_all(&dir_target).unwrap();
        let inner_keep = dir_target.join("keep.txt");
        fs::write(&inner_keep, b"stay").unwrap();
        let dir_rec = MigratedFileRecord {
            relative_path: "default-user/chats/NotAFile".to_string(),
            byte_len: 0,
            sha256: sha256_hex(b""),
        };
        let dir_err = cleanup_migrated_files_strict(root, &[dir_rec])
            .expect_err("directory at target path must report conflict");
        assert!(matches!(dir_err, DomainError::InvalidData(_)));
        assert!(dir_target.is_dir());
        assert_eq!(fs::read(&inner_keep).unwrap(), b"stay");

        // 4. Symlink at target path preserves both symlink and external target untouched.
        #[cfg(unix)]
        {
            let outside_dir = tempfile::tempdir().expect("outside tempdir");
            let external_target = outside_dir.path().join("external.jsonl");
            let ext_bytes = b"do-not-delete-external";
            fs::write(&external_target, ext_bytes).unwrap();

            let link_path = root.join("default-user/chats/sym.jsonl");
            std::os::unix::fs::symlink(&external_target, &link_path).unwrap();
            let sym_rec = MigratedFileRecord {
                relative_path: "default-user/chats/sym.jsonl".to_string(),
                byte_len: ext_bytes.len() as u64,
                sha256: sha256_hex(ext_bytes),
            };
            let sym_err = cleanup_migrated_files_strict(root, &[sym_rec])
                .expect_err("symlink at target path must report conflict");
            assert!(matches!(sym_err, DomainError::InvalidData(_)));
            assert!(
                fs::symlink_metadata(&link_path)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "symlink itself must stay untouched"
            );
            assert_eq!(
                fs::read(&external_target).unwrap(),
                ext_bytes,
                "symlink target outside root must stay untouched"
            );
        }
    }
}
