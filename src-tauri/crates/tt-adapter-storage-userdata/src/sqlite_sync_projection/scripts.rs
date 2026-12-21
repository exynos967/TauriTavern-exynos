use std::collections::{BTreeSet, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tt_adapter_storage_core::sqlite::migration::sha256_hex;
use tt_adapter_storage_core::sqlite::rusqlite::{
    Connection, OptionalExtension, Transaction, params,
};
use tt_adapter_storage_core::sqlite::{exec, map_sqlite_error};
use tt_domain::errors::DomainError;
use tt_domain::models::script::{
    ScriptButton, ScriptExportPolicy, ScriptRecord, ScriptScopeKind, compute_script_sha256,
    normalize_script_owner, validate_script_tree,
};
use tt_domain::models::settings::revision::validate_variable_payload_size;
use tt_ports::sync::{SyncProjectedEntry, SyncProjectedFile};

use super::non_negative_ms;

/// Reserved namespace under `extensions.store` (`_tauritavern/extension-store`) that is
/// natively accepted by upstream `ttsync-server 2.6.0` while strictly disjoint from real
/// third-party extension namespaces (`validate_store_identifier` rejects leading dots).
pub(super) const SCRIPTS_SYNC_PREFIX: &str = "_tauritavern/extension-store/.tauritavern/scripts";

const SYNC_SCRIPT_SCOPE_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncScriptScopeDoc {
    version: u32,
    scope_kind: ScriptScopeKind,
    #[serde(default)]
    owner_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seeded_at_ms: Option<i64>,
    #[serde(default)]
    scripts: Vec<SyncScriptItem>,
}

/// Sync-safe representation of one script or folder row.
///
/// Intentionally omits `approved_sha256`: execution approval is strictly device-local and
/// must never be transferred across devices.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncScriptItem {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_id: Option<String>,
    #[serde(default)]
    is_folder: bool,
    #[serde(default)]
    name: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    content: String,
    #[serde(default)]
    info: String,
    #[serde(default = "default_true")]
    button_enabled: bool,
    #[serde(default)]
    buttons: Vec<ScriptButton>,
    #[serde(default)]
    data: Map<String, Value>,
    #[serde(default)]
    export_with: ScriptExportPolicy,
    #[serde(default)]
    display_order: i64,
    #[serde(default)]
    updated_at_ms: i64,
}

fn default_true() -> bool {
    true
}

pub(super) fn script_scope_sync_path(scope_kind: ScriptScopeKind, owner_id: &str) -> String {
    match scope_kind {
        ScriptScopeKind::Global => format!("{SCRIPTS_SYNC_PREFIX}/global.json"),
        ScriptScopeKind::Preset => {
            let hash = sha256_hex(owner_id.as_bytes());
            format!("{SCRIPTS_SYNC_PREFIX}/preset/{hash}.json")
        }
        ScriptScopeKind::Character => {
            let hash = sha256_hex(owner_id.as_bytes());
            format!("{SCRIPTS_SYNC_PREFIX}/character/{hash}.json")
        }
    }
}

pub(super) fn is_valid_owner_hash(raw: &str) -> bool {
    raw.len() == 64 && raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn collect_script_scopes(conn: &Connection) -> Result<Vec<(ScriptScopeKind, String)>, DomainError> {
    let mut scopes = BTreeSet::<(String, String)>::new();
    for sql in [
        "SELECT DISTINCT scope_kind, owner_id FROM scripts",
        "SELECT DISTINCT scope_kind, owner_id FROM script_scope_seed_state",
    ] {
        let mut stmt = conn
            .prepare(sql)
            .map_err(|e| map_sqlite_error("Prepare list script sync scopes", e))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| map_sqlite_error("Query list script sync scopes", e))?;
        for row in rows {
            let (scope_raw, owner_id) =
                row.map_err(|e| map_sqlite_error("Read script sync scope row", e))?;
            scopes.insert((scope_raw, owner_id));
        }
    }

    let mut out = Vec::with_capacity(scopes.len());
    for (scope_raw, owner_id) in scopes {
        let scope_kind = ScriptScopeKind::parse_db_str(&scope_raw)?;
        let normalized = normalize_script_owner(scope_kind, &owner_id);
        if scope_kind != ScriptScopeKind::Global && normalized.is_empty() {
            continue;
        }
        out.push((scope_kind, normalized));
    }
    Ok(out)
}

fn serialize_script_scope(
    conn: &Connection,
    scope_kind: ScriptScopeKind,
    owner_id: &str,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    let seeded_at_ms: Option<i64> = conn
        .query_row(
            "SELECT seeded_at_ms
             FROM script_scope_seed_state
             WHERE scope_kind = ?1 AND owner_id = ?2",
            params![scope_kind.as_db_str(), owner_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| map_sqlite_error("Read script_scope_seed_state for sync", e))?;

    let mut stmt = conn
        .prepare(
            "SELECT id, parent_id, is_folder, name, enabled, content, info,
                    button_enabled, buttons_json, data_json, export_with_json,
                    display_order, updated_at_ms
             FROM scripts
             WHERE scope_kind = ?1 AND owner_id = ?2
             ORDER BY display_order ASC, id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project scripts scope", e))?;
    let rows = stmt
        .query_map(params![scope_kind.as_db_str(), owner_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, String>(9)?,
                r.get::<_, String>(10)?,
                r.get::<_, i64>(11)?,
                r.get::<_, i64>(12)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query project scripts scope", e))?;

    let mut items = Vec::<SyncScriptItem>::new();
    let mut latest_ms = seeded_at_ms.unwrap_or(0);
    for row in rows {
        let (
            id,
            parent_id,
            is_folder,
            name,
            enabled,
            content,
            info,
            button_enabled,
            buttons_json,
            data_json,
            export_with_json,
            display_order,
            updated_at_ms,
        ) = row.map_err(|e| map_sqlite_error("Read project script row", e))?;
        let buttons: Vec<ScriptButton> = serde_json::from_str(&buttons_json).map_err(|e| {
            DomainError::InvalidData(format!("Invalid scripts.buttons_json for `{id}`: {e}"))
        })?;
        let data: Map<String, Value> = serde_json::from_str(&data_json).map_err(|e| {
            DomainError::InvalidData(format!("Invalid scripts.data_json for `{id}`: {e}"))
        })?;
        let export_with: ScriptExportPolicy =
            serde_json::from_str(&export_with_json).map_err(|e| {
                DomainError::InvalidData(format!(
                    "Invalid scripts.export_with_json for `{id}`: {e}"
                ))
            })?;
        latest_ms = latest_ms.max(updated_at_ms);
        items.push(SyncScriptItem {
            id,
            parent_id,
            is_folder: is_folder != 0,
            name,
            enabled: enabled != 0,
            content,
            info,
            button_enabled: button_enabled != 0,
            buttons,
            data,
            export_with,
            display_order,
            updated_at_ms,
        });
    }

    if items.is_empty() && seeded_at_ms.is_none() {
        return Ok(None);
    }

    let doc = SyncScriptScopeDoc {
        version: SYNC_SCRIPT_SCOPE_VERSION,
        scope_kind,
        owner_id: owner_id.to_owned(),
        seeded_at_ms,
        scripts: items,
    };
    let bytes = serde_json::to_vec(&doc).map_err(|e| {
        DomainError::InternalError(format!(
            "Serialize script sync scope `{}:{}`: {e}",
            scope_kind.as_db_str(),
            owner_id
        ))
    })?;
    Ok(Some(SyncProjectedFile {
        relative_path: script_scope_sync_path(scope_kind, owner_id),
        bytes,
        modified_ms: non_negative_ms(latest_ms),
    }))
}

pub(super) fn project_script_scopes(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    if !include_path(&format!("{SCRIPTS_SYNC_PREFIX}/global.json")) {
        return Ok(());
    }
    for (scope_kind, owner_id) in collect_script_scopes(conn)? {
        let rel_path = script_scope_sync_path(scope_kind, &owner_id);
        if !include_path(&rel_path) {
            continue;
        }
        if let Some(file) = serialize_script_scope(conn, scope_kind, &owner_id)? {
            files.push(file);
        }
    }
    Ok(())
}

pub(super) fn scan_script_scopes_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    entries_out: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    if !include_path(&format!("{SCRIPTS_SYNC_PREFIX}/global.json")) {
        return Ok(());
    }
    for (scope_kind, owner_id) in collect_script_scopes(conn)? {
        let rel_path = script_scope_sync_path(scope_kind, &owner_id);
        if !include_path(&rel_path) {
            continue;
        }
        if let Some(file) = serialize_script_scope(conn, scope_kind, &owner_id)? {
            entries_out.push(SyncProjectedEntry {
                relative_path: file.relative_path,
                size_bytes: file.bytes.len() as u64,
                modified_ms: file.modified_ms,
            });
        }
    }
    Ok(())
}

fn find_owners_by_hash(
    conn: &Connection,
    scope_kind: ScriptScopeKind,
    owner_hash: &str,
) -> Result<Vec<String>, DomainError> {
    let mut owners = BTreeSet::<String>::new();
    for sql in [
        "SELECT DISTINCT owner_id FROM scripts WHERE scope_kind = ?1",
        "SELECT DISTINCT owner_id FROM script_scope_seed_state WHERE scope_kind = ?1",
    ] {
        let mut stmt = conn
            .prepare(sql)
            .map_err(|e| map_sqlite_error("Prepare lookup script owner by hash", e))?;
        let rows = stmt
            .query_map([scope_kind.as_db_str()], |r| r.get::<_, String>(0))
            .map_err(|e| map_sqlite_error("Query lookup script owner by hash", e))?;
        for row in rows {
            let owner_id =
                row.map_err(|e| map_sqlite_error("Read lookup script owner by hash", e))?;
            if sha256_hex(owner_id.as_bytes()) == owner_hash {
                owners.insert(owner_id);
            }
        }
    }
    Ok(owners.into_iter().collect())
}

pub(super) fn read_script_scope_file(
    conn: &Connection,
    scope_kind: ScriptScopeKind,
    owner_hash: Option<&str>,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    match scope_kind {
        ScriptScopeKind::Global => serialize_script_scope(conn, ScriptScopeKind::Global, ""),
        ScriptScopeKind::Preset | ScriptScopeKind::Character => {
            let Some(hash) = owner_hash else {
                return Ok(None);
            };
            let owners = find_owners_by_hash(conn, scope_kind, hash)?;
            let Some(owner_id) = owners.into_iter().next() else {
                return Ok(None);
            };
            serialize_script_scope(conn, scope_kind, &owner_id)
        }
    }
}

pub(super) fn apply_script_scope_upsert_in_tx(
    tx: &Transaction<'_>,
    relative_path: &str,
    expected_scope: ScriptScopeKind,
    expected_owner_hash: Option<&str>,
    bytes: &[u8],
    mtime_ms: i64,
) -> Result<(), DomainError> {
    let doc: SyncScriptScopeDoc = serde_json::from_slice(bytes).map_err(|e| {
        DomainError::InvalidData(format!("Invalid script sync payload {relative_path}: {e}"))
    })?;
    if doc.version != SYNC_SCRIPT_SCOPE_VERSION {
        return Err(DomainError::InvalidData(format!(
            "Unsupported script sync payload version {} in {relative_path}",
            doc.version
        )));
    }
    if doc.scope_kind != expected_scope {
        return Err(DomainError::InvalidData(format!(
            "Script sync payload {relative_path} declares scope `{}` (expected `{}`)",
            doc.scope_kind.as_db_str(),
            expected_scope.as_db_str()
        )));
    }
    let owner_id = normalize_script_owner(expected_scope, &doc.owner_id);
    match expected_scope {
        ScriptScopeKind::Global => {
            if !owner_id.is_empty() {
                return Err(DomainError::InvalidData(format!(
                    "Global script sync payload {relative_path} must have empty ownerId"
                )));
            }
        }
        ScriptScopeKind::Preset | ScriptScopeKind::Character => {
            if owner_id.is_empty() {
                return Err(DomainError::InvalidData(format!(
                    "Scoped script sync payload {relative_path} must declare non-empty ownerId"
                )));
            }
            let actual_hash = sha256_hex(owner_id.as_bytes());
            if expected_owner_hash != Some(actual_hash.as_str()) {
                return Err(DomainError::InvalidData(format!(
                    "Script sync payload {relative_path} ownerId hash mismatch"
                )));
            }
        }
    }

    // Build domain records with freshly recomputed content SHA-256 digests and validate
    // the complete folder/parent tree before mutating SQLite.
    let mut records = Vec::<ScriptRecord>::with_capacity(doc.scripts.len());
    for item in doc.scripts {
        let id = item.id.trim().to_owned();
        let parent_id = item
            .parent_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        validate_variable_payload_size(&item.data)?;
        let content_sha256 = compute_script_sha256(&item.content);
        records.push(ScriptRecord {
            id,
            scope_kind: expected_scope,
            owner_id: owner_id.clone(),
            parent_id,
            is_folder: item.is_folder,
            name: item.name,
            enabled: item.enabled,
            effective_enabled: item.enabled,
            content: item.content,
            content_sha256,
            approved_sha256: None,
            info: item.info,
            button_enabled: item.button_enabled,
            buttons: item.buttons,
            data: item.data,
            export_with: item.export_with,
            display_order: item.display_order,
            updated_at_ms: if item.updated_at_ms > 0 {
                item.updated_at_ms
            } else {
                mtime_ms
            },
        });
    }

    validate_script_tree(expected_scope, &owner_id, &records)?;

    // Preserve device-local execution approval ONLY when this device previously approved
    // the exact same script content SHA-256 for the same `(scope_kind, owner_id, id)`.
    let mut existing_approvals = HashMap::<String, String>::new();
    {
        let mut stmt = tx
            .prepare(
                "SELECT id, approved_sha256
                 FROM scripts
                 WHERE scope_kind = ?1 AND owner_id = ?2 AND approved_sha256 IS NOT NULL",
            )
            .map_err(|e| map_sqlite_error("Prepare read local script approvals", e))?;
        let rows = stmt
            .query_map(params![expected_scope.as_db_str(), &owner_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| map_sqlite_error("Query local script approvals", e))?;
        for row in rows {
            let (id, approved) =
                row.map_err(|e| map_sqlite_error("Read local script approval row", e))?;
            existing_approvals.insert(id, approved);
        }
    }

    exec(
        tx,
        "DELETE FROM scripts WHERE scope_kind = ?1 AND owner_id = ?2",
        params![expected_scope.as_db_str(), &owner_id],
        "Replace synced script scope rows",
    )?;

    for rec in &records {
        let preserved_approval = existing_approvals
            .get(&rec.id)
            .filter(|approved| {
                !rec.content_sha256.is_empty() && approved.as_str() == rec.content_sha256.as_str()
            })
            .cloned();
        let buttons_json = serde_json::to_string(&rec.buttons).map_err(|e| {
            DomainError::InvalidData(format!("Serialize script buttons for `{}`: {e}", rec.id))
        })?;
        let data_json = serde_json::to_string(&rec.data).map_err(|e| {
            DomainError::InvalidData(format!("Serialize script data for `{}`: {e}", rec.id))
        })?;
        let export_with_json = serde_json::to_string(&rec.export_with).map_err(|e| {
            DomainError::InvalidData(format!(
                "Serialize script export_with for `{}`: {e}",
                rec.id
            ))
        })?;
        exec(
            tx,
            "INSERT INTO scripts (
                scope_kind, owner_id, id, parent_id, is_folder, name, enabled,
                content, content_sha256, approved_sha256, info, button_enabled,
                buttons_json, data_json, export_with_json, display_order, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            params![
                expected_scope.as_db_str(),
                &owner_id,
                &rec.id,
                &rec.parent_id,
                i64::from(rec.is_folder),
                &rec.name,
                i64::from(rec.enabled),
                &rec.content,
                &rec.content_sha256,
                preserved_approval,
                &rec.info,
                i64::from(rec.button_enabled),
                buttons_json,
                data_json,
                export_with_json,
                rec.display_order,
                rec.updated_at_ms,
            ],
            "Insert synced script row",
        )?;
    }

    match doc.seeded_at_ms {
        Some(seeded_at_ms) => {
            exec(
                tx,
                "INSERT OR REPLACE INTO script_scope_seed_state (scope_kind, owner_id, seeded_at_ms)
                 VALUES (?1, ?2, ?3)",
                params![expected_scope.as_db_str(), &owner_id, seeded_at_ms],
                "Upsert synced script_scope_seed_state",
            )?;
        }
        None => {
            exec(
                tx,
                "DELETE FROM script_scope_seed_state WHERE scope_kind = ?1 AND owner_id = ?2",
                params![expected_scope.as_db_str(), &owner_id],
                "Clear synced script_scope_seed_state",
            )?;
        }
    }
    Ok(())
}

pub(super) fn apply_script_scope_delete_in_tx(
    tx: &Transaction<'_>,
    scope_kind: ScriptScopeKind,
    owner_hash: Option<&str>,
) -> Result<(), DomainError> {
    let owners = match scope_kind {
        ScriptScopeKind::Global => vec![String::new()],
        ScriptScopeKind::Preset | ScriptScopeKind::Character => {
            let Some(hash) = owner_hash else {
                return Ok(());
            };
            find_owners_by_hash(tx, scope_kind, hash)?
        }
    };
    for owner_id in owners {
        exec(
            tx,
            "DELETE FROM scripts WHERE scope_kind = ?1 AND owner_id = ?2",
            params![scope_kind.as_db_str(), &owner_id],
            "Delete synced scripts for scope",
        )?;
        exec(
            tx,
            "DELETE FROM script_scope_seed_state WHERE scope_kind = ?1 AND owner_id = ?2",
            params![scope_kind.as_db_str(), &owner_id],
            "Delete synced script_scope_seed_state for scope",
        )?;
    }
    Ok(())
}
