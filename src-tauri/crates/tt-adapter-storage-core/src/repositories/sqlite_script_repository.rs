use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use rusqlite::{OptionalExtension, Row, params};
use serde_json::{Map, Value};
use tt_domain::errors::DomainError;
use tt_domain::models::script::{
    ScriptButton, ScriptExportPolicy, ScriptKey, ScriptRecord, ScriptScopeKind,
    collect_subtree_ids, compute_script_sha256, normalize_script_owner, populate_effective_enabled,
    validate_script_tree,
};
use tt_domain::models::settings::revision::validate_variable_payload_size;
use tt_ports::repositories::script_repository::{
    ScriptDataMutator, ScriptRepository, ScriptScopeSnapshot,
};

use crate::sqlite::{SqliteLibrary, map_sqlite_error, now_epoch_ms};

/// SQLite v7 repository for TavernHelper background scripts (`scripts` table).
///
/// Composite primary key `(scope_kind, owner_id, id)` guarantees scripts belonging to different
/// characters or presets can NEVER overwrite each other or inherit approvals across owners.
pub struct SqliteScriptRepository {
    library: Arc<SqliteLibrary>,
}

impl SqliteScriptRepository {
    pub fn new(library: Arc<SqliteLibrary>) -> Self {
        Self { library }
    }
}

fn decode_script_row(row: &Row<'_>) -> Result<ScriptRecord, DomainError> {
    let id: String = row
        .get(0)
        .map_err(|e| map_sqlite_error("Read scripts.id", e))?;
    let scope_raw: String = row
        .get(1)
        .map_err(|e| map_sqlite_error("Read scripts.scope_kind", e))?;
    let scope_kind = ScriptScopeKind::parse_db_str(&scope_raw)?;
    let owner_id: String = row
        .get(2)
        .map_err(|e| map_sqlite_error("Read scripts.owner_id", e))?;
    let parent_id: Option<String> = row
        .get(3)
        .map_err(|e| map_sqlite_error("Read scripts.parent_id", e))?;
    let is_folder: i64 = row
        .get(4)
        .map_err(|e| map_sqlite_error("Read scripts.is_folder", e))?;
    let name: String = row
        .get(5)
        .map_err(|e| map_sqlite_error("Read scripts.name", e))?;
    let enabled: i64 = row
        .get(6)
        .map_err(|e| map_sqlite_error("Read scripts.enabled", e))?;
    let content: String = row
        .get(7)
        .map_err(|e| map_sqlite_error("Read scripts.content", e))?;
    let content_sha256: String = row
        .get(8)
        .map_err(|e| map_sqlite_error("Read scripts.content_sha256", e))?;
    let approved_sha256: Option<String> = row
        .get(9)
        .map_err(|e| map_sqlite_error("Read scripts.approved_sha256", e))?;
    let info: String = row
        .get(10)
        .map_err(|e| map_sqlite_error("Read scripts.info", e))?;
    let button_enabled: i64 = row
        .get(11)
        .map_err(|e| map_sqlite_error("Read scripts.button_enabled", e))?;
    let buttons_json: String = row
        .get(12)
        .map_err(|e| map_sqlite_error("Read scripts.buttons_json", e))?;
    let data_json: String = row
        .get(13)
        .map_err(|e| map_sqlite_error("Read scripts.data_json", e))?;
    let export_with_json: String = row
        .get(14)
        .map_err(|e| map_sqlite_error("Read scripts.export_with_json", e))?;
    let display_order: i64 = row
        .get(15)
        .map_err(|e| map_sqlite_error("Read scripts.display_order", e))?;
    let updated_at_ms: i64 = row
        .get(16)
        .map_err(|e| map_sqlite_error("Read scripts.updated_at_ms", e))?;

    let buttons: Vec<ScriptButton> = serde_json::from_str(&buttons_json).map_err(|err| {
        DomainError::InvalidData(format!("Corrupt scripts.buttons_json for `{id}`: {err}"))
    })?;
    let data: Map<String, Value> = serde_json::from_str(&data_json).map_err(|err| {
        DomainError::InvalidData(format!("Corrupt scripts.data_json for `{id}`: {err}"))
    })?;
    let export_with: ScriptExportPolicy =
        serde_json::from_str(&export_with_json).map_err(|err| {
            DomainError::InvalidData(format!(
                "Corrupt scripts.export_with_json for `{id}`: {err}"
            ))
        })?;

    Ok(ScriptRecord {
        id,
        scope_kind,
        owner_id,
        parent_id,
        is_folder: is_folder != 0,
        name,
        enabled: enabled != 0,
        effective_enabled: enabled != 0,
        content,
        content_sha256,
        approved_sha256,
        info,
        button_enabled: button_enabled != 0,
        buttons,
        data,
        export_with,
        display_order,
        updated_at_ms,
    })
}

const SELECT_SCRIPT_COLS: &str = "SELECT id, scope_kind, owner_id, parent_id, is_folder, name,
    enabled, content, content_sha256, approved_sha256, info, button_enabled,
    buttons_json, data_json, export_with_json, display_order, updated_at_ms
FROM scripts";

fn is_character_replace_quarantined_in_conn(
    conn: &rusqlite::Connection,
    scope: ScriptScopeKind,
    owner: &str,
) -> Result<bool, DomainError> {
    if scope != ScriptScopeKind::Character || owner.trim().is_empty() {
        return Ok(false);
    }
    let key = crate::sqlite::character_replace_quarantine_key(owner);
    let exists: i64 = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_meta WHERE key = ?1)",
            params![key],
            |r| r.get(0),
        )
        .map_err(|e| map_sqlite_error("Check character replace quarantine marker", e))?;
    Ok(exists != 0)
}

fn load_scope_records_in_conn(
    conn: &rusqlite::Connection,
    scope: ScriptScopeKind,
    owner: &str,
) -> Result<Vec<ScriptRecord>, DomainError> {
    let quarantined = is_character_replace_quarantined_in_conn(conn, scope, owner)?;
    let mut stmt = conn
        .prepare(&format!(
            "{SELECT_SCRIPT_COLS} WHERE scope_kind = ?1 AND owner_id = ?2 ORDER BY display_order ASC, id ASC"
        ))
        .map_err(|e| map_sqlite_error("Prepare list scripts", e))?;
    let mut rows = stmt
        .query(params![scope.as_db_str(), owner])
        .map_err(|e| map_sqlite_error("Query list scripts", e))?;
    let mut out = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|e| map_sqlite_error("Step list scripts", e))?
    {
        let mut rec = decode_script_row(row)?;
        if quarantined {
            // Fail-closed quarantine (P1-R7-10): while a character replace is in progress or
            // left unrecovered after crash/double-failure, prior approvals MUST NOT take effect.
            rec.approved_sha256 = None;
        }
        out.push(rec);
    }
    populate_effective_enabled(&mut out);
    Ok(out)
}

fn mark_scope_seeded_in_tx(
    tx: &rusqlite::Transaction<'_>,
    scope: ScriptScopeKind,
    owner: &str,
    now_ms: i64,
) -> Result<(), DomainError> {
    if scope == ScriptScopeKind::Global || owner.is_empty() {
        return Ok(());
    }
    tx.execute(
        "INSERT OR REPLACE INTO script_scope_seed_state (scope_kind, owner_id, seeded_at_ms)
         VALUES (?1, ?2, ?3)",
        params![scope.as_db_str(), owner, now_ms],
    )
    .map_err(|e| map_sqlite_error("Mark script scope seeded", e))?;
    Ok(())
}

fn normalize_record_for_write(
    mut script: ScriptRecord,
    existing_digest_and_approval: Option<(String, Option<String>)>,
    now_ms: i64,
) -> Result<ScriptRecord, DomainError> {
    let key = script.key()?;
    script.id = key.id;
    script.owner_id = key.owner_id;
    script.parent_id = script
        .parent_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    validate_variable_payload_size(&script.data)?;
    script.content_sha256 = compute_script_sha256(&script.content);
    // Security invariant: upsert/replace_scope can NEVER grant new execution approval;
    // they may only preserve an existing approval for the EXACT SAME `(scope_kind, owner_id, id)`
    // when `content_sha256` is unchanged.
    script.approved_sha256 = match existing_digest_and_approval {
        Some((prev_sha, prev_approved)) if prev_sha == script.content_sha256 => {
            prev_approved.filter(|a| a == &script.content_sha256)
        }
        _ => None,
    };
    script.updated_at_ms = now_ms;
    Ok(script)
}

fn upsert_script_in_tx(
    tx: &rusqlite::Transaction<'_>,
    script: &ScriptRecord,
) -> Result<(), DomainError> {
    upsert_script_in_tx_with_raw_data(tx, script, None)
}

fn upsert_script_in_tx_with_raw_data(
    tx: &rusqlite::Transaction<'_>,
    script: &ScriptRecord,
    raw_data_override: Option<&str>,
) -> Result<(), DomainError> {
    let buttons_json = serde_json::to_string(&script.buttons)
        .map_err(|e| DomainError::InternalError(format!("Encode script buttons: {e}")))?;
    let encoded_data_json;
    let data_json: &str = match raw_data_override {
        Some(raw) => raw,
        None => {
            encoded_data_json = serde_json::to_string(&script.data)
                .map_err(|e| DomainError::InternalError(format!("Encode script data: {e}")))?;
            encoded_data_json.as_str()
        }
    };
    let export_with_json = serde_json::to_string(&script.export_with)
        .map_err(|e| DomainError::InternalError(format!("Encode script export_with: {e}")))?;

    tx.execute(
        "INSERT INTO scripts (
            scope_kind, owner_id, id, parent_id, is_folder, name, enabled,
            content, content_sha256, approved_sha256, info, button_enabled,
            buttons_json, data_json, export_with_json, display_order, updated_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
         ON CONFLICT(scope_kind, owner_id, id) DO UPDATE SET
            parent_id = excluded.parent_id,
            is_folder = excluded.is_folder,
            name = excluded.name,
            enabled = excluded.enabled,
            content = excluded.content,
            content_sha256 = excluded.content_sha256,
            approved_sha256 = excluded.approved_sha256,
            info = excluded.info,
            button_enabled = excluded.button_enabled,
            buttons_json = excluded.buttons_json,
            data_json = excluded.data_json,
            export_with_json = excluded.export_with_json,
            display_order = excluded.display_order,
            updated_at_ms = excluded.updated_at_ms",
        params![
            script.scope_kind.as_db_str(),
            script.owner_id,
            script.id,
            script.parent_id,
            i64::from(script.is_folder),
            script.name,
            i64::from(script.enabled),
            script.content,
            script.content_sha256,
            script.approved_sha256,
            script.info,
            i64::from(script.button_enabled),
            buttons_json,
            data_json,
            export_with_json,
            script.display_order,
            script.updated_at_ms,
        ],
    )
    .map_err(|e| map_sqlite_error("Upsert script row", e))?;
    Ok(())
}

#[async_trait]
impl ScriptRepository for SqliteScriptRepository {
    async fn list_by_scope(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
    ) -> Result<Vec<ScriptRecord>, DomainError> {
        let owner = normalize_script_owner(scope, owner_id);
        self.library
            .read_async(move |conn| load_scope_records_in_conn(conn, scope, &owner))
            .await
    }

    async fn get(&self, key: &ScriptKey) -> Result<Option<ScriptRecord>, DomainError> {
        let key = ScriptKey::new(key.scope_kind, &key.owner_id, &key.id)?;
        self.library
            .read_async(move |conn| {
                let mut records = load_scope_records_in_conn(conn, key.scope_kind, &key.owner_id)?;
                Ok(records.drain(..).find(|rec| rec.id == key.id))
            })
            .await
    }

    async fn upsert(&self, script: ScriptRecord) -> Result<ScriptRecord, DomainError> {
        let key = script.key()?;
        self.library
            .write_async(move |conn| {
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| map_sqlite_error("Begin script upsert tx", e))?;

                let mut scope_records =
                    load_scope_records_in_conn(&tx, key.scope_kind, &key.owner_id)?;
                let existing = scope_records
                    .iter()
                    .find(|rec| rec.id == key.id)
                    .map(|rec| (rec.content_sha256.clone(), rec.approved_sha256.clone()));

                let now_ms = now_epoch_ms();
                let normalized = normalize_record_for_write(script, existing, now_ms)?;

                if let Some(slot) = scope_records.iter_mut().find(|rec| rec.id == normalized.id) {
                    *slot = normalized.clone();
                } else {
                    scope_records.push(normalized.clone());
                }
                validate_script_tree(key.scope_kind, &key.owner_id, &scope_records)?;
                populate_effective_enabled(&mut scope_records);

                upsert_script_in_tx(&tx, &normalized)?;
                mark_scope_seeded_in_tx(&tx, key.scope_kind, &key.owner_id, now_ms)?;
                tx.commit()
                    .map_err(|e| map_sqlite_error("Commit script upsert tx", e))?;

                Ok(scope_records
                    .into_iter()
                    .find(|rec| rec.id == normalized.id)
                    .unwrap_or(normalized))
            })
            .await
    }

    async fn replace_scope_with_data_guard(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
        scripts: Vec<ScriptRecord>,
        preserve_foreign_data_except_script_id: Option<&str>,
    ) -> Result<Vec<ScriptRecord>, DomainError> {
        let owner = normalize_script_owner(scope, owner_id);
        if scope != ScriptScopeKind::Global && owner.is_empty() {
            return Err(DomainError::InvalidData(format!(
                "owner_id is required for script scope `{}`",
                scope.as_db_str()
            )));
        }
        let scope_str = scope.as_db_str().to_string();
        let caller_script_id = preserve_foreign_data_except_script_id.map(|s| s.trim().to_string());
        self.library
            .write_async(move |conn| {
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| map_sqlite_error("Begin replace_scope scripts tx", e))?;

                let mut existing_map: HashMap<String, (String, Option<String>, String)> =
                    HashMap::new();
                {
                    let mut stmt = tx
                        .prepare(
                            "SELECT id, content_sha256, approved_sha256, data_json FROM scripts
                             WHERE scope_kind = ?1 AND owner_id = ?2",
                        )
                        .map_err(|e| map_sqlite_error("Prepare read existing scope scripts", e))?;
                    let mut rows = stmt
                        .query(params![scope_str, owner])
                        .map_err(|e| map_sqlite_error("Query existing scope scripts", e))?;
                    while let Some(row) = rows
                        .next()
                        .map_err(|e| map_sqlite_error("Step existing scope scripts", e))?
                    {
                        let id: String = row
                            .get(0)
                            .map_err(|e| map_sqlite_error("Read script id", e))?;
                        let sha: String = row
                            .get(1)
                            .map_err(|e| map_sqlite_error("Read script sha", e))?;
                        let approved: Option<String> = row
                            .get(2)
                            .map_err(|e| map_sqlite_error("Read script approved", e))?;
                        let data_raw: String = row
                            .get(3)
                            .map_err(|e| map_sqlite_error("Read script data_json", e))?;
                        existing_map.insert(id, (sha, approved, data_raw));
                    }
                }

                // Fail-closed foreign script existence guard (P1-R6-03): an unprivileged sandbox
                // writing back a sanitized/stale tree MUST NOT drop unseen sibling scripts added
                // concurrently in SQLite.
                if let Some(ref allowed_id) = caller_script_id {
                    let incoming_ids: HashSet<String> =
                        scripts.iter().map(|s| s.id.trim().to_string()).collect();
                    for existing_id in existing_map.keys() {
                        let is_own = !allowed_id.is_empty() && existing_id == allowed_id;
                        if !is_own && !incoming_ids.contains(existing_id) {
                            return Err(DomainError::Conflict(format!(
                                "Unprivileged script tree write cannot drop unseen sibling script `{existing_id}` in scope `{scope_str}`/`{owner}`; reload script tree first"
                            )));
                        }
                    }
                }

                let now_ms = now_epoch_ms();
                let mut normalized_all = Vec::with_capacity(scripts.len());
                let mut preserved_raw_data: HashMap<String, String> = HashMap::new();
                for (idx, mut rec) in scripts.into_iter().enumerate() {
                    rec.scope_kind = scope;
                    rec.owner_id = owner.clone();
                    if rec.display_order == 0 && idx > 0 {
                        rec.display_order = idx as i64;
                    }
                    let trimmed_id = rec.id.trim().to_string();
                    let prev_entry = existing_map.remove(&trimmed_id);
                    let (prev_digest, prev_raw_data) = match prev_entry {
                        Some((sha, approved, data_raw)) => (Some((sha, approved)), Some(data_raw)),
                        None => (None, None),
                    };
                    // Fail-closed foreign data guard (P1-R5-03, P1-R6-03): preserve the exact
                    // verbatim `data_json` string for untouched sibling scripts; abort on corrupt
                    // persisted JSON instead of silently replacing with `{}`.
                    if let Some(ref allowed_id) = caller_script_id {
                        let is_own = !allowed_id.is_empty() && trimmed_id == *allowed_id;
                        if !is_own {
                            match prev_raw_data {
                                Some(raw) => {
                                    rec.data =
                                        serde_json::from_str::<Map<String, Value>>(&raw).map_err(
                                            |e| {
                                                DomainError::InvalidData(format!(
                                                    "Refusing to overwrite corrupt persisted data_json on sibling script `{trimmed_id}`: {e}"
                                                ))
                                            },
                                        )?;
                                    preserved_raw_data.insert(trimmed_id.clone(), raw);
                                }
                                None => {
                                    rec.data = Map::new();
                                }
                            }
                        }
                    }
                    normalized_all.push(normalize_record_for_write(rec, prev_digest, now_ms)?);
                }
                validate_script_tree(scope, &owner, &normalized_all)?;
                populate_effective_enabled(&mut normalized_all);

                tx.execute(
                    "DELETE FROM scripts WHERE scope_kind = ?1 AND owner_id = ?2",
                    params![scope_str, owner],
                )
                .map_err(|e| map_sqlite_error("Delete old scope scripts", e))?;

                for rec in &normalized_all {
                    let raw_override = preserved_raw_data.get(&rec.id).map(String::as_str);
                    upsert_script_in_tx_with_raw_data(&tx, rec, raw_override)?;
                }
                mark_scope_seeded_in_tx(&tx, scope, &owner, now_ms)?;

                tx.commit()
                    .map_err(|e| map_sqlite_error("Commit replace_scope scripts tx", e))?;
                Ok(normalized_all)
            })
            .await
    }

    async fn snapshot_scope(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
    ) -> Result<ScriptScopeSnapshot, DomainError> {
        let owner = normalize_script_owner(scope, owner_id);
        if scope != ScriptScopeKind::Global && owner.is_empty() {
            return Ok(ScriptScopeSnapshot::default());
        }
        self.library
            .read_async(move |conn| {
                let scripts = load_scope_records_in_conn(conn, scope, &owner)?;
                let seeded: i64 = conn
                    .query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM script_scope_seed_state
                            WHERE scope_kind = ?1 AND owner_id = ?2
                        )",
                        params![scope.as_db_str(), owner],
                        |row| row.get(0),
                    )
                    .map_err(|e| map_sqlite_error("Query script_scope_seed_state snapshot", e))?;
                Ok(ScriptScopeSnapshot {
                    scripts,
                    was_seeded: seeded != 0,
                })
            })
            .await
    }

    async fn restore_scope_snapshot(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
        snapshot: ScriptScopeSnapshot,
    ) -> Result<(), DomainError> {
        let owner = normalize_script_owner(scope, owner_id);
        if scope != ScriptScopeKind::Global && owner.is_empty() {
            return Ok(());
        }
        self.library
            .write_async(move |conn| {
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| map_sqlite_error("Begin restore_scope_snapshot tx", e))?;
                tx.execute(
                    "DELETE FROM scripts WHERE scope_kind = ?1 AND owner_id = ?2",
                    params![scope.as_db_str(), owner],
                )
                .map_err(|e| map_sqlite_error("Clear scripts for snapshot restore", e))?;
                tx.execute(
                    "DELETE FROM script_scope_seed_state WHERE scope_kind = ?1 AND owner_id = ?2",
                    params![scope.as_db_str(), owner],
                )
                .map_err(|e| map_sqlite_error("Clear seed state for snapshot restore", e))?;
                for rec in &snapshot.scripts {
                    upsert_script_in_tx(&tx, rec)?;
                }
                if snapshot.was_seeded {
                    mark_scope_seeded_in_tx(&tx, scope, &owner, now_epoch_ms())?;
                }
                tx.commit()
                    .map_err(|e| map_sqlite_error("Commit restore_scope_snapshot tx", e))?;
                Ok(())
            })
            .await
    }

    async fn seed_scope_once(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
        scripts: Vec<ScriptRecord>,
    ) -> Result<Vec<ScriptRecord>, DomainError> {
        let owner = normalize_script_owner(scope, owner_id);
        if scope == ScriptScopeKind::Global || owner.is_empty() {
            return self.list_by_scope(scope, &owner).await;
        }
        self.library
            .write_async(move |conn| {
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| map_sqlite_error("Begin seed_scope_once tx", e))?;

                let existing = load_scope_records_in_conn(&tx, scope, &owner)?;
                if !existing.is_empty() {
                    return Ok(existing);
                }

                let already_seeded: bool = tx
                    .query_row(
                        "SELECT 1 FROM script_scope_seed_state
                         WHERE scope_kind = ?1 AND owner_id = ?2 LIMIT 1",
                        params![scope.as_db_str(), owner],
                        |_| Ok(true),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check script_scope_seed_state", e))?
                    .unwrap_or(false);
                if already_seeded || scripts.is_empty() {
                    return Ok(Vec::new());
                }

                let now_ms = now_epoch_ms();
                let mut normalized_all = Vec::with_capacity(scripts.len());
                for (idx, mut rec) in scripts.into_iter().enumerate() {
                    rec.scope_kind = scope;
                    rec.owner_id = owner.clone();
                    if rec.display_order == 0 && idx > 0 {
                        rec.display_order = idx as i64;
                    }
                    // Seeded scripts ALWAYS start unapproved (`existing = None`).
                    normalized_all.push(normalize_record_for_write(rec, None, now_ms)?);
                }
                validate_script_tree(scope, &owner, &normalized_all)?;
                populate_effective_enabled(&mut normalized_all);

                for rec in &normalized_all {
                    upsert_script_in_tx(&tx, rec)?;
                }
                mark_scope_seeded_in_tx(&tx, scope, &owner, now_ms)?;
                tx.commit()
                    .map_err(|e| map_sqlite_error("Commit seed_scope_once tx", e))?;
                Ok(normalized_all)
            })
            .await
    }

    async fn is_scope_seeded(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
    ) -> Result<bool, DomainError> {
        let owner = normalize_script_owner(scope, owner_id);
        if scope == ScriptScopeKind::Global || owner.is_empty() {
            return Ok(false);
        }
        self.library
            .read_async(move |conn| {
                let exists: bool = conn
                    .query_row(
                        "SELECT 1 FROM script_scope_seed_state
                         WHERE scope_kind = ?1 AND owner_id = ?2 LIMIT 1",
                        params![scope.as_db_str(), owner],
                        |_| Ok(true),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Read script_scope_seed_state", e))?
                    .unwrap_or(false);
                Ok(exists)
            })
            .await
    }

    async fn clear_scope_seed_state(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
    ) -> Result<(), DomainError> {
        let owner = normalize_script_owner(scope, owner_id);
        if scope == ScriptScopeKind::Global || owner.is_empty() {
            return Ok(());
        }
        self.library
            .write_async(move |conn| {
                conn.execute(
                    "DELETE FROM script_scope_seed_state WHERE scope_kind = ?1 AND owner_id = ?2",
                    params![scope.as_db_str(), owner],
                )
                .map_err(|e| map_sqlite_error("Clear script_scope_seed_state", e))?;
                Ok(())
            })
            .await
    }

    async fn delete_scope(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
    ) -> Result<usize, DomainError> {
        let owner = normalize_script_owner(scope, owner_id);
        if scope != ScriptScopeKind::Global && owner.is_empty() {
            return Ok(0);
        }
        self.library
            .write_async(move |conn| {
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| map_sqlite_error("Begin delete_scope scripts tx", e))?;
                let removed = tx
                    .execute(
                        "DELETE FROM scripts WHERE scope_kind = ?1 AND owner_id = ?2",
                        params![scope.as_db_str(), owner],
                    )
                    .map_err(|e| map_sqlite_error("Delete scope scripts", e))?;
                tx.execute(
                    "DELETE FROM script_scope_seed_state WHERE scope_kind = ?1 AND owner_id = ?2",
                    params![scope.as_db_str(), owner],
                )
                .map_err(|e| map_sqlite_error("Delete scope seed state", e))?;
                tx.commit()
                    .map_err(|e| map_sqlite_error("Commit delete_scope scripts tx", e))?;
                Ok(removed)
            })
            .await
    }

    async fn rename_scope_owner(
        &self,
        scope: ScriptScopeKind,
        old_owner_id: &str,
        new_owner_id: &str,
    ) -> Result<usize, DomainError> {
        let old_owner = normalize_script_owner(scope, old_owner_id);
        let new_owner = normalize_script_owner(scope, new_owner_id);
        if scope == ScriptScopeKind::Global
            || old_owner.is_empty()
            || new_owner.is_empty()
            || old_owner == new_owner
        {
            return Ok(0);
        }
        self.library
            .write_async(move |conn| {
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| map_sqlite_error("Begin rename_scope_owner tx", e))?;
                // Refuse script ownership migration if either source or target character is under
                // an unrecovered replace quarantine so stale approvals can NEVER be migrated to a
                // new owner (P1-R8-09).
                if is_character_replace_quarantined_in_conn(&tx, scope, &old_owner)? {
                    return Err(DomainError::Conflict(format!(
                        "Cannot rename `{}` scripts from `{old_owner}` to `{new_owner}` while replace quarantine is active for `{old_owner}`",
                        scope.as_db_str()
                    )));
                }
                if is_character_replace_quarantined_in_conn(&tx, scope, &new_owner)? {
                    return Err(DomainError::Conflict(format!(
                        "Cannot rename `{}` scripts from `{old_owner}` to `{new_owner}` while replace quarantine is active for `{new_owner}`",
                        scope.as_db_str()
                    )));
                }
                let existing_target_rows: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM scripts WHERE scope_kind = ?1 AND owner_id = ?2",
                        params![scope.as_db_str(), new_owner],
                        |row| row.get(0),
                    )
                    .map_err(|e| map_sqlite_error("Check target owner scripts before rename", e))?;
                if existing_target_rows > 0 {
                    return Err(DomainError::Conflict(format!(
                        "Cannot rename `{}` scripts from `{old_owner}` to `{new_owner}`: target owner already has {existing_target_rows} script(s)",
                        scope.as_db_str()
                    )));
                }
                let moved = tx
                    .execute(
                        "UPDATE scripts SET owner_id = ?1, updated_at_ms = ?2
                         WHERE scope_kind = ?3 AND owner_id = ?4",
                        params![new_owner, now_epoch_ms(), scope.as_db_str(), old_owner],
                    )
                    .map_err(|e| map_sqlite_error("Rename scripts owner_id", e))?;
                let existing_target_seed: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM script_scope_seed_state WHERE scope_kind = ?1 AND owner_id = ?2",
                        params![scope.as_db_str(), new_owner],
                        |row| row.get(0),
                    )
                    .map_err(|e| map_sqlite_error("Check target seed state before rename", e))?;
                if existing_target_seed == 0 {
                    tx.execute(
                        "UPDATE script_scope_seed_state SET owner_id = ?1
                         WHERE scope_kind = ?2 AND owner_id = ?3",
                        params![new_owner, scope.as_db_str(), old_owner],
                    )
                    .map_err(|e| map_sqlite_error("Rename script_scope_seed_state owner_id", e))?;
                } else {
                    tx.execute(
                        "DELETE FROM script_scope_seed_state WHERE scope_kind = ?1 AND owner_id = ?2",
                        params![scope.as_db_str(), old_owner],
                    )
                    .map_err(|e| map_sqlite_error("Cleanup old seed state after rename", e))?;
                }
                tx.commit()
                    .map_err(|e| map_sqlite_error("Commit rename_scope_owner tx", e))?;
                Ok(moved)
            })
            .await
    }

    async fn delete(&self, key: &ScriptKey) -> Result<usize, DomainError> {
        let key = ScriptKey::new(key.scope_kind, &key.owner_id, &key.id)?;
        self.library
            .write_async(move |conn| {
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| map_sqlite_error("Begin delete script tx", e))?;
                let scope_records =
                    load_scope_records_in_conn(&tx, key.scope_kind, &key.owner_id)?;
                if !scope_records.iter().any(|rec| rec.id == key.id) {
                    return Ok(0);
                }
                let subtree_ids = collect_subtree_ids(&scope_records, &key.id);
                let mut removed = 0usize;
                for target_id in &subtree_ids {
                    removed += tx
                        .execute(
                            "DELETE FROM scripts WHERE scope_kind = ?1 AND owner_id = ?2 AND id = ?3",
                            params![key.scope_kind.as_db_str(), key.owner_id, target_id],
                        )
                        .map_err(|e| map_sqlite_error("Delete script subtree row", e))?;
                }
                mark_scope_seeded_in_tx(&tx, key.scope_kind, &key.owner_id, now_epoch_ms())?;
                tx.commit()
                    .map_err(|e| map_sqlite_error("Commit delete script tx", e))?;
                Ok(removed)
            })
            .await
    }

    async fn approve(
        &self,
        key: &ScriptKey,
        expected_sha256: &str,
    ) -> Result<ScriptRecord, DomainError> {
        let key = ScriptKey::new(key.scope_kind, &key.owner_id, &key.id)?;
        let expected = expected_sha256.trim().to_ascii_lowercase();
        if expected.is_empty() {
            return Err(DomainError::InvalidData(
                "expected_sha256 must not be empty when approving a script".to_string(),
            ));
        }
        self.library
            .write_async(move |conn| {
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| map_sqlite_error("Begin approve script tx", e))?;
                if is_character_replace_quarantined_in_conn(&tx, key.scope_kind, &key.owner_id)? {
                    return Err(DomainError::Conflict(format!(
                        "Character `{}` has an unfinished replacement quarantine; recover character before approving scripts",
                        key.owner_id
                    )));
                }
                let mut scope_records =
                    load_scope_records_in_conn(&tx, key.scope_kind, &key.owner_id)?;
                let mut rec = scope_records
                    .drain(..)
                    .find(|r| r.id == key.id)
                    .ok_or_else(|| {
                        DomainError::NotFound(format!(
                            "Script `{}` not found",
                            key.canonical_instance_key()
                        ))
                    })?;
                if rec.content_sha256 != expected {
                    return Err(DomainError::InvalidData(format!(
                        "Script `{}` source digest changed (expected `{expected}`, current `{}`); re-review before approving",
                        key.canonical_instance_key(),
                        rec.content_sha256
                    )));
                }
                rec.approved_sha256 = Some(rec.content_sha256.clone());
                rec.updated_at_ms = now_epoch_ms();
                tx.execute(
                    "UPDATE scripts
                     SET approved_sha256 = ?1, updated_at_ms = ?2
                     WHERE scope_kind = ?3 AND owner_id = ?4 AND id = ?5",
                    params![
                        rec.approved_sha256,
                        rec.updated_at_ms,
                        key.scope_kind.as_db_str(),
                        key.owner_id,
                        key.id
                    ],
                )
                .map_err(|e| map_sqlite_error("Update script approval", e))?;
                tx.commit()
                    .map_err(|e| map_sqlite_error("Commit approve script tx", e))?;
                Ok(rec)
            })
            .await
    }

    async fn revoke_approval(&self, key: &ScriptKey) -> Result<ScriptRecord, DomainError> {
        let key = ScriptKey::new(key.scope_kind, &key.owner_id, &key.id)?;
        self.library
            .write_async(move |conn| {
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| map_sqlite_error("Begin revoke script approval tx", e))?;
                let mut scope_records =
                    load_scope_records_in_conn(&tx, key.scope_kind, &key.owner_id)?;
                let mut rec = scope_records
                    .drain(..)
                    .find(|r| r.id == key.id)
                    .ok_or_else(|| {
                        DomainError::NotFound(format!(
                            "Script `{}` not found",
                            key.canonical_instance_key()
                        ))
                    })?;
                rec.approved_sha256 = None;
                rec.updated_at_ms = now_epoch_ms();
                tx.execute(
                    "UPDATE scripts
                     SET approved_sha256 = NULL, updated_at_ms = ?1
                     WHERE scope_kind = ?2 AND owner_id = ?3 AND id = ?4",
                    params![
                        rec.updated_at_ms,
                        key.scope_kind.as_db_str(),
                        key.owner_id,
                        key.id
                    ],
                )
                .map_err(|e| map_sqlite_error("Revoke script approval", e))?;
                tx.commit()
                    .map_err(|e| map_sqlite_error("Commit revoke script approval tx", e))?;
                Ok(rec)
            })
            .await
    }

    async fn update_buttons(
        &self,
        key: &ScriptKey,
        buttons: Vec<ScriptButton>,
    ) -> Result<ScriptRecord, DomainError> {
        let key = ScriptKey::new(key.scope_kind, &key.owner_id, &key.id)?;
        self.library
            .write_async(move |conn| {
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| map_sqlite_error("Begin update script buttons tx", e))?;
                let mut scope_records =
                    load_scope_records_in_conn(&tx, key.scope_kind, &key.owner_id)?;
                let mut rec = scope_records
                    .drain(..)
                    .find(|r| r.id == key.id)
                    .ok_or_else(|| {
                        DomainError::NotFound(format!(
                            "Script `{}` not found",
                            key.canonical_instance_key()
                        ))
                    })?;
                let encoded = serde_json::to_string(&buttons)
                    .map_err(|e| DomainError::InternalError(format!("Encode buttons: {e}")))?;
                rec.buttons = buttons;
                rec.updated_at_ms = now_epoch_ms();
                tx.execute(
                    "UPDATE scripts
                     SET buttons_json = ?1, updated_at_ms = ?2
                     WHERE scope_kind = ?3 AND owner_id = ?4 AND id = ?5",
                    params![
                        encoded,
                        rec.updated_at_ms,
                        key.scope_kind.as_db_str(),
                        key.owner_id,
                        key.id
                    ],
                )
                .map_err(|e| map_sqlite_error("Update script buttons", e))?;
                tx.commit()
                    .map_err(|e| map_sqlite_error("Commit update script buttons tx", e))?;
                Ok(rec)
            })
            .await
    }

    async fn get_data(&self, key: &ScriptKey) -> Result<Option<Map<String, Value>>, DomainError> {
        let key = ScriptKey::new(key.scope_kind, &key.owner_id, &key.id)?;
        self.library
            .read_async(move |conn| {
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT data_json FROM scripts
                         WHERE scope_kind = ?1 AND owner_id = ?2 AND id = ?3",
                        params![key.scope_kind.as_db_str(), key.owner_id, key.id],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Read script data_json", e))?;
                match raw {
                    Some(json_str) => {
                        let map: Map<String, Value> =
                            serde_json::from_str(&json_str).map_err(|err| {
                                DomainError::InvalidData(format!(
                                    "Corrupt scripts.data_json for `{}`: {err}",
                                    key.canonical_instance_key()
                                ))
                            })?;
                        Ok(Some(map))
                    }
                    None => Ok(None),
                }
            })
            .await
    }

    async fn mutate_data(
        &self,
        key: &ScriptKey,
        mutator: ScriptDataMutator,
    ) -> Result<Option<Map<String, Value>>, DomainError> {
        let key = ScriptKey::new(key.scope_kind, &key.owner_id, &key.id)?;
        self.library
            .write_async(move |conn| {
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| map_sqlite_error("Begin mutate script data tx", e))?;
                let raw: Option<String> = tx
                    .query_row(
                        "SELECT data_json FROM scripts
                         WHERE scope_kind = ?1 AND owner_id = ?2 AND id = ?3",
                        params![key.scope_kind.as_db_str(), key.owner_id, key.id],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Read script data_json for mutate", e))?;
                let Some(json_str) = raw else {
                    return Ok(None);
                };
                let current: Map<String, Value> =
                    serde_json::from_str(&json_str).map_err(|err| {
                        DomainError::InvalidData(format!(
                            "Corrupt scripts.data_json for `{}`: {err}",
                            key.canonical_instance_key()
                        ))
                    })?;
                let next = mutator(current)?;
                validate_variable_payload_size(&next)?;
                let encoded = serde_json::to_string(&next)
                    .map_err(|e| DomainError::InternalError(format!("Encode script data: {e}")))?;
                tx.execute(
                    "UPDATE scripts
                     SET data_json = ?1, updated_at_ms = ?2
                     WHERE scope_kind = ?3 AND owner_id = ?4 AND id = ?5",
                    params![
                        encoded,
                        now_epoch_ms(),
                        key.scope_kind.as_db_str(),
                        key.owner_id,
                        key.id
                    ],
                )
                .map_err(|e| map_sqlite_error("Update script data_json", e))?;
                tx.commit()
                    .map_err(|e| map_sqlite_error("Commit mutate script data tx", e))?;
                Ok(Some(next))
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;

    fn sample_script(scope: ScriptScopeKind, owner: &str, id: &str, code: &str) -> ScriptRecord {
        ScriptRecord {
            id: id.to_string(),
            scope_kind: scope,
            owner_id: owner.to_string(),
            parent_id: None,
            is_folder: false,
            name: format!("Script {id}"),
            enabled: true,
            effective_enabled: true,
            content: code.to_string(),
            content_sha256: compute_script_sha256(code),
            approved_sha256: None,
            info: String::new(),
            button_enabled: true,
            buttons: vec![ScriptButton {
                name: "Run".to_string(),
                visible: true,
            }],
            data: serde_json::from_value(json!({ "counter": 1 })).unwrap(),
            export_with: ScriptExportPolicy::default(),
            display_order: 0,
            updated_at_ms: 1,
        }
    }

    #[tokio::test]
    async fn migrates_v6_to_v7_and_isolates_duplicate_script_ids_across_owners() {
        let dir = tempdir().unwrap();
        let db_dir = dir.path().join("_tauritavern");
        std::fs::create_dir_all(&db_dir).unwrap();
        let db_path = db_dir.join("library.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO schema_meta VALUES ('schema_version', '6');
                 PRAGMA user_version = 6;",
            )
            .unwrap();
        }

        let library = Arc::new(SqliteLibrary::open(dir.path()).unwrap());
        let repo = SqliteScriptRepository::new(Arc::clone(&library));

        // Character A and Character B both import a community script with the EXACT same external ID!
        let mut s_a = sample_script(ScriptScopeKind::Character, "HeroA", "mvu-core", "runA();");
        s_a.approved_sha256 = Some(s_a.content_sha256.clone()); // Attempted self-approval MUST be stripped.
        s_a.data = serde_json::from_value(json!({ "owner": "A" })).unwrap();
        let saved_a = repo.upsert(s_a).await.unwrap();
        assert!(saved_a.approved_sha256.is_none());

        let key_a = ScriptKey::new(ScriptScopeKind::Character, "HeroA", "mvu-core").unwrap();
        let approved_a = repo.approve(&key_a, &saved_a.content_sha256).await.unwrap();
        assert!(approved_a.is_approved());

        // Now Character B imports the exact same ID AND even identical code — MUST NOT overwrite A or inherit A's approval!
        let mut s_b = sample_script(ScriptScopeKind::Character, "HeroB", "mvu-core", "runA();");
        s_b.data = serde_json::from_value(json!({ "owner": "B" })).unwrap();
        let saved_b = repo.upsert(s_b).await.unwrap();
        assert!(saved_b.approved_sha256.is_none());
        assert!(!saved_b.is_runnable());

        // HeroA's record, data, and approval MUST be 100% untouched!
        let loaded_a = repo.get(&key_a).await.unwrap().unwrap();
        assert!(loaded_a.is_approved());
        assert_eq!(loaded_a.data.get("owner"), Some(&json!("A")));

        let key_b = ScriptKey::new(ScriptScopeKind::Character, "HeroB", "mvu-core").unwrap();
        let loaded_b = repo.get(&key_b).await.unwrap().unwrap();
        assert!(!loaded_b.is_approved());
        assert_eq!(loaded_b.data.get("owner"), Some(&json!("B")));

        // Atomic data mutation on HeroA does not affect HeroB.
        let mutated_a = repo
            .mutate_data(
                &key_a,
                Box::new(|mut d| {
                    d.insert("hp".into(), json!(99));
                    Ok(d)
                }),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mutated_a.get("hp"), Some(&json!(99)));
        assert_eq!(
            repo.get_data(&key_b).await.unwrap().unwrap().get("hp"),
            None
        );

        // Deleting a folder cascades to its children and marks the scope seeded.
        let folder = ScriptRecord {
            id: "fld-1".into(),
            scope_kind: ScriptScopeKind::Character,
            owner_id: "HeroB".into(),
            parent_id: None,
            is_folder: true,
            name: "Group".into(),
            enabled: false,
            effective_enabled: false,
            content: String::new(),
            content_sha256: compute_script_sha256(""),
            approved_sha256: None,
            info: String::new(),
            button_enabled: false,
            buttons: Vec::new(),
            data: Map::new(),
            export_with: ScriptExportPolicy::default(),
            display_order: 0,
            updated_at_ms: 1,
        };
        let mut child = sample_script(ScriptScopeKind::Character, "HeroB", "child-1", "1;");
        child.parent_id = Some("fld-1".into());
        let replaced = repo
            .replace_scope(ScriptScopeKind::Character, "HeroB", vec![folder, child])
            .await
            .unwrap();
        let child_rec = replaced.iter().find(|r| r.id == "child-1").unwrap();
        assert!(!child_rec.effective_enabled);

        let folder_key = ScriptKey::new(ScriptScopeKind::Character, "HeroB", "fld-1").unwrap();
        assert_eq!(repo.delete(&folder_key).await.unwrap(), 2);
        assert!(
            repo.list_by_scope(ScriptScopeKind::Character, "HeroB")
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            repo.is_scope_seeded(ScriptScopeKind::Character, "HeroB")
                .await
                .unwrap()
        );
    }
}
