use std::path::Path;

use tt_adapter_storage_core::sqlite::migration::{
    import_chat_backup_bytes_in_tx, parse_chat_jsonl_records, sha256_hex, upsert_parsed_chat_in_tx,
};
use tt_adapter_storage_core::sqlite::rusqlite::{Transaction, params};
use tt_adapter_storage_core::sqlite::{
    PRESETS_REVISION_WATERMARK_KEY, exec, map_sqlite_error, next_monotonic_revision_in_tx,
    query_optional, raise_revision_watermark_in_tx,
};
use tt_adapter_storage_core::{SqliteSettingsRepository, preset_type_db_key, validate_preset_name};
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::preset::PresetType;

use super::agent::{
    apply_agent_chat_state_version_delete_in_tx, apply_agent_chat_state_version_upsert_in_tx,
    apply_agent_persistent_state_manifest_delete_in_tx,
    apply_agent_persistent_state_manifest_upsert_in_tx, apply_agent_run_delete_in_tx,
    apply_agent_run_upsert_in_tx,
};
use super::characters::{apply_character_delete_in_tx, apply_character_upsert_in_tx};
use super::scripts::{apply_script_scope_delete_in_tx, apply_script_scope_upsert_in_tx};
use super::targets::{SyncTarget, parse_sync_target};
use super::validate_utf8_json;
use super::world_info::{
    apply_world_info_delete_in_tx, apply_world_info_l1_overlay_delete_in_tx,
    apply_world_info_l1_overlay_upsert_in_tx, apply_world_info_upsert_in_tx,
};

fn preset_db_keys_for_type(preset_type: &PresetType) -> Vec<&'static str> {
    let canonical = preset_type_db_key(preset_type);
    let api_id = preset_type.to_api_id();
    let mut keys = vec![canonical];
    if api_id != canonical {
        keys.push(api_id);
    }
    if matches!(preset_type, PresetType::Kobold) {
        keys.push("koboldhorde");
    }
    keys
}

fn max_preset_revision_in_tx(
    tx: &Transaction<'_>,
    type_keys: &[&str],
    name: &str,
    context: &str,
) -> Result<Option<i64>, DomainError> {
    let mut max_revision: Option<i64> = None;
    for &key in type_keys {
        if let Some(revision) = query_optional(
            tx,
            "SELECT revision FROM presets WHERE preset_type = ?1 AND name = ?2",
            params![key, name],
            |row| row.get::<_, i64>(0),
            context,
        )? {
            max_revision = Some(max_revision.map_or(revision, |curr| curr.max(revision)));
        }
    }
    Ok(max_revision)
}

pub(super) fn apply_upsert_in_tx(
    tx: &Transaction<'_>,
    characters_dir: Option<&Path>,
    relative_path: &str,
    bytes: &[u8],
    mtime_ms: i64,
) -> Result<(), DomainError> {
    let Some(target) = parse_sync_target(relative_path) else {
        return Err(DomainError::InvalidData(format!(
            "Unsupported SQLite sync upsert path: {relative_path}"
        )));
    };
    match target {
        SyncTarget::SettingsSection("core") => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            let mut doc = JsonDocument::parse(raw.as_bytes()).map_err(|e| {
                DomainError::InvalidData(format!(
                    "Invalid JSON in sync payload {relative_path}: {e}"
                ))
            })?;
            let had_global_key = doc
                .get_raw("extension_settings")
                .is_some_and(|r| r.get().contains("\"variables\""))
                && doc
                    .object_mut(&["extension_settings", "variables"])
                    .map_err(|e| {
                        DomainError::InvalidData(format!("Invalid variable settings: {e}"))
                    })?
                    .is_some_and(|vars| vars.get_raw("global").is_some());
            let extracted_globals =
                SqliteSettingsRepository::strip_global_variables_from_doc(&mut doc)?;
            let stored_raw = if had_global_key {
                String::from_utf8(doc.to_vec()).map_err(|e| {
                    DomainError::InvalidData(format!(
                        "Sync payload {relative_path} invalid UTF-8: {e}"
                    ))
                })?
            } else {
                raw
            };
            // Full-document sync semantics: whether remote `settings.json` carries a non-empty
            // global map, an explicit `{}`, or omits `extension_settings.variables.global`,
            // overwrite `global_variables_v1` authoritatively (and retire legacy
            // `template_global_vars`) so stale local globals never linger or resurrect.
            let synced_globals = extracted_globals.unwrap_or_default();
            SqliteSettingsRepository::write_global_variables_raw_in_tx(
                tx,
                &synced_globals,
                mtime_ms,
            )?;
            let hex = sha256_hex(stored_raw.as_bytes());
            tx.execute(
                "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params!["core", stored_raw, hex, mtime_ms],
            )
            .map_err(|e| map_sqlite_error("Apply sync settings_section", e))?;
        }
        SyncTarget::SettingsSection(section) => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            let hex = sha256_hex(raw.as_bytes());
            tx.execute(
                "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![section, raw, hex, mtime_ms],
            )
            .map_err(|e| map_sqlite_error("Apply sync settings_section", e))?;
        }
        SyncTarget::NativeSetting(key) => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            tx.execute(
                "INSERT OR REPLACE INTO native_settings (key, raw_json, updated_at_ms)
                 VALUES (?1, ?2, ?3)",
                params![key, raw, mtime_ms],
            )
            .map_err(|e| map_sqlite_error("Apply sync native_settings", e))?;
        }
        SyncTarget::Secrets => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            tx.execute(
                "INSERT OR REPLACE INTO secrets (id, raw_json, updated_at_ms)
                 VALUES (1, ?1, ?2)",
                params![raw, mtime_ms],
            )
            .map_err(|e| map_sqlite_error("Apply sync secrets", e))?;
        }
        SyncTarget::Character { stem } => {
            apply_character_upsert_in_tx(tx, characters_dir, stem, bytes, mtime_ms)?;
        }
        SyncTarget::Chat {
            kind,
            owner_key,
            stem,
        } => {
            let parsed = parse_chat_jsonl_records(bytes)?;
            upsert_parsed_chat_in_tx(tx, kind, owner_key, stem, &parsed, mtime_ms)?;
        }
        SyncTarget::ChatStore {
            scope_kind,
            owner_key,
            owner_identity,
            namespace,
            entry_key,
        } => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            exec(
                tx,
                "INSERT OR REPLACE INTO chat_store_kv
                    (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![scope_kind, owner_key, owner_identity, namespace, entry_key, raw, mtime_ms],
                &format!("Apply sync {scope_kind} chat_store_kv"),
            )?;
        }
        SyncTarget::WorldInfo { name } => {
            apply_world_info_upsert_in_tx(tx, name, bytes, mtime_ms)?;
        }
        SyncTarget::WorldInfoL1Overlay { name } => {
            apply_world_info_l1_overlay_upsert_in_tx(
                tx,
                relative_path,
                name,
                bytes,
                mtime_ms,
                true,
            )?;
        }
        SyncTarget::Preset { preset_type, name } => {
            let name = validate_preset_name(name)?;
            let raw = String::from_utf8(bytes.to_vec()).map_err(|e| {
                DomainError::InvalidData(format!("Sync payload {relative_path} is not UTF-8: {e}"))
            })?;
            let parsed: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
                DomainError::InvalidData(format!(
                    "Invalid JSON in sync payload {relative_path}: {e}"
                ))
            })?;
            let Some(map) = parsed.as_object() else {
                return Err(DomainError::InvalidData(format!(
                    "Preset sync payload {relative_path} must be a JSON object"
                )));
            };
            if let Some(body_name) = map.get("name").and_then(serde_json::Value::as_str)
                && !body_name.trim().is_empty()
                && body_name != name
            {
                return Err(DomainError::InvalidData(format!(
                    "Preset sync payload {relative_path} declares conflicting name '{body_name}' (expected '{name}')"
                )));
            }
            let digest = sha256_hex(raw.as_bytes());
            let type_key = preset_type_db_key(&preset_type);
            let all_keys = preset_db_keys_for_type(&preset_type);
            let max_existing = max_preset_revision_in_tx(
                tx,
                &all_keys,
                name,
                "Read existing sync preset revision",
            )?;
            let next_revision = next_monotonic_revision_in_tx(
                tx,
                PRESETS_REVISION_WATERMARK_KEY,
                max_existing.unwrap_or(0),
            )?;
            for &legacy_key in &all_keys {
                if legacy_key != type_key {
                    exec(
                        tx,
                        "DELETE FROM presets WHERE preset_type = ?1 AND name = ?2",
                        params![legacy_key, name],
                        "Delete legacy preset alias before canonical sync upsert",
                    )?;
                }
            }
            exec(
                tx,
                "INSERT INTO presets
                    (preset_type, name, raw_json, sha256, revision, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(preset_type, name) DO UPDATE SET
                    raw_json = excluded.raw_json,
                    sha256 = excluded.sha256,
                    revision = excluded.revision,
                    updated_at_ms = excluded.updated_at_ms",
                params![type_key, name, raw, digest, next_revision, mtime_ms],
                "Apply sync preset",
            )?;
        }
        SyncTarget::NamedJson(table, key) => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            let sql = format!(
                "INSERT OR REPLACE INTO {} ({}, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                table.table, table.key_col
            );
            exec(
                tx,
                &sql,
                params![key, raw, mtime_ms],
                &format!("Apply sync {}", table.label),
            )?;
        }
        SyncTarget::ChatBackup { file_name } => {
            let _ = import_chat_backup_bytes_in_tx(tx, file_name, bytes, mtime_ms)?;
        }
        SyncTarget::SettingsSnapshot { id } => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            exec(
                tx,
                "INSERT OR REPLACE INTO settings_snapshots (id, created_at_ms, raw_json)
                 VALUES (?1, ?2, ?3)",
                params![id, mtime_ms, raw],
                "Apply sync settings_snapshot",
            )?;
        }
        SyncTarget::McpRegistration { id } => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            tx.execute(
                "INSERT INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms)
                 VALUES (?1, ?2, NULL, ?3)
                 ON CONFLICT(id) DO UPDATE SET raw_json = excluded.raw_json, updated_at_ms = excluded.updated_at_ms",
                params![id, raw, mtime_ms],
            )
            .map_err(|e| map_sqlite_error("Apply sync mcp registration", e))?;
        }
        SyncTarget::McpCatalog { id } => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            tx.execute(
                "UPDATE mcp_servers SET catalog_json = ?1, updated_at_ms = ?2 WHERE id = ?3",
                params![raw, mtime_ms, id],
            )
            .map_err(|e| map_sqlite_error("Apply sync mcp catalog", e))?;
        }
        SyncTarget::ScriptScope {
            scope_kind,
            owner_hash,
        } => {
            apply_script_scope_upsert_in_tx(
                tx,
                relative_path,
                scope_kind,
                owner_hash,
                bytes,
                mtime_ms,
            )?;
        }
        SyncTarget::ExtensionKv {
            namespace,
            table_name,
            entry_key,
        } => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            tx.execute(
                "INSERT OR REPLACE INTO extension_kv
                    (namespace, table_name, entry_key, raw_json, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![namespace, table_name, entry_key, raw, mtime_ms],
            )
            .map_err(|e| map_sqlite_error("Apply sync extension_kv", e))?;
        }
        SyncTarget::AgentRunIndex { .. } => {
            // `index/runs/{run_id}.json` is a projected copy of `run.json` (not `summary_json`).
            // Keep `run.json` as the single authoritative record in SQLite so incoming index
            // files never overwrite the derived `summary_json` cache.
            let _ = validate_utf8_json(relative_path, bytes)?;
        }
        SyncTarget::AgentRunFile {
            workspace_key,
            run_id,
            kind,
        } => apply_agent_run_upsert_in_tx(
            tx,
            relative_path,
            workspace_key,
            run_id,
            kind,
            bytes,
            mtime_ms,
        )?,
        SyncTarget::AgentPersistentStateManifest {
            workspace_key,
            state_id,
        } => apply_agent_persistent_state_manifest_upsert_in_tx(
            tx,
            relative_path,
            workspace_key,
            state_id,
            bytes,
            mtime_ms,
        )?,
        SyncTarget::AgentChatStateVersion {
            workspace_key,
            state_id,
        } => apply_agent_chat_state_version_upsert_in_tx(
            tx,
            relative_path,
            workspace_key,
            state_id,
            bytes,
            mtime_ms,
        )?,
    }
    Ok(())
}

pub(super) fn apply_delete_in_tx(
    tx: &Transaction<'_>,
    characters_dir: Option<&Path>,
    relative_path: &str,
) -> Result<(), DomainError> {
    let Some(target) = parse_sync_target(relative_path) else {
        return Err(DomainError::InvalidData(format!(
            "Unsupported SQLite sync delete path: {relative_path}"
        )));
    };
    match target {
        SyncTarget::SettingsSection(section) => {
            tx.execute(
                "DELETE FROM settings_sections WHERE section = ?1",
                [section],
            )
            .map_err(|e| map_sqlite_error("Delete sync settings_section", e))?;
            if section == "core" {
                tx.execute(
                    "DELETE FROM native_settings WHERE key = ?1",
                    [SqliteSettingsRepository::GLOBAL_VARIABLES_NATIVE_KEY],
                )
                .map_err(|e| map_sqlite_error("Delete sync decoupled global variables", e))?;
                SqliteSettingsRepository::clear_legacy_globals(tx)?;
            }
        }
        SyncTarget::NativeSetting(key) => {
            tx.execute("DELETE FROM native_settings WHERE key = ?1", [key])
                .map_err(|e| map_sqlite_error("Delete sync native_settings", e))?;
        }
        SyncTarget::Secrets => {
            tx.execute("DELETE FROM secrets WHERE id = 1", [])
                .map_err(|e| map_sqlite_error("Delete sync secrets", e))?;
        }
        SyncTarget::Character { stem } => {
            apply_character_delete_in_tx(tx, characters_dir, stem)?;
        }
        SyncTarget::Chat {
            kind,
            owner_key,
            stem,
        } => {
            exec(
                tx,
                "DELETE FROM chats WHERE kind = ?1 AND owner_key = ?2 AND file_name = ?3",
                params![kind, owner_key, stem],
                &format!("Delete sync {kind} chat"),
            )?;
        }
        SyncTarget::ChatStore {
            scope_kind,
            owner_key,
            owner_identity,
            namespace,
            entry_key,
        } => {
            exec(
                tx,
                "DELETE FROM chat_store_kv
                 WHERE scope_kind = ?1 AND owner_key = ?2 AND owner_identity = ?3
                   AND namespace = ?4 AND entry_key = ?5",
                params![scope_kind, owner_key, owner_identity, namespace, entry_key],
                &format!("Delete sync {scope_kind} chat_store_kv"),
            )?;
        }
        SyncTarget::WorldInfo { name } => {
            apply_world_info_delete_in_tx(tx, name)?;
        }
        SyncTarget::WorldInfoL1Overlay { name } => {
            apply_world_info_l1_overlay_delete_in_tx(tx, name)?;
        }
        SyncTarget::Preset { preset_type, name } => {
            let name = validate_preset_name(name)?;
            let all_keys = preset_db_keys_for_type(&preset_type);
            if let Some(max_revision) = max_preset_revision_in_tx(
                tx,
                &all_keys,
                name,
                "Read sync preset revision before delete",
            )? {
                raise_revision_watermark_in_tx(tx, PRESETS_REVISION_WATERMARK_KEY, max_revision)?;
            }
            for &key in &all_keys {
                exec(
                    tx,
                    "DELETE FROM presets WHERE preset_type = ?1 AND name = ?2",
                    params![key, name],
                    "Delete sync preset",
                )?;
            }
        }
        SyncTarget::NamedJson(table, key) => {
            exec(
                tx,
                &format!("DELETE FROM {} WHERE {} = ?1", table.table, table.key_col),
                [key],
                &format!("Delete sync {}", table.label),
            )?;
        }
        SyncTarget::ChatBackup { file_name } => {
            let logical = file_name.strip_suffix(".zst").unwrap_or(file_name);
            exec(
                tx,
                "DELETE FROM chat_backups WHERE file_name = ?1",
                [logical],
                "Delete sync chat_backup",
            )?;
        }
        SyncTarget::SettingsSnapshot { id } => {
            exec(
                tx,
                "DELETE FROM settings_snapshots WHERE id = ?1",
                [id],
                "Delete sync settings_snapshot",
            )?;
        }
        SyncTarget::McpRegistration { id } => {
            tx.execute("DELETE FROM mcp_servers WHERE id = ?1", [id])
                .map_err(|e| map_sqlite_error("Delete sync mcp_server", e))?;
        }
        SyncTarget::McpCatalog { id } => {
            tx.execute(
                "UPDATE mcp_servers SET catalog_json = NULL WHERE id = ?1",
                [id],
            )
            .map_err(|e| map_sqlite_error("Delete sync mcp catalog", e))?;
        }
        SyncTarget::ScriptScope {
            scope_kind,
            owner_hash,
        } => {
            apply_script_scope_delete_in_tx(tx, scope_kind, owner_hash)?;
        }
        SyncTarget::ExtensionKv {
            namespace,
            table_name,
            entry_key,
        } => {
            tx.execute(
                "DELETE FROM extension_kv WHERE namespace = ?1 AND table_name = ?2 AND entry_key = ?3",
                params![namespace, table_name, entry_key],
            )
            .map_err(|e| map_sqlite_error("Delete sync extension_kv", e))?;
        }
        SyncTarget::AgentRunIndex { .. } => {}
        SyncTarget::AgentRunFile { run_id, kind, .. } => {
            apply_agent_run_delete_in_tx(tx, run_id, kind)?;
        }
        SyncTarget::AgentPersistentStateManifest {
            workspace_key,
            state_id,
        } => apply_agent_persistent_state_manifest_delete_in_tx(tx, workspace_key, state_id)?,
        SyncTarget::AgentChatStateVersion {
            workspace_key,
            state_id,
        } => apply_agent_chat_state_version_delete_in_tx(tx, workspace_key, state_id)?,
    }
    Ok(())
}
