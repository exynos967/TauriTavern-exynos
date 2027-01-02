use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use tt_adapter_storage_core::sqlite::migration::sha256_hex;
use tt_adapter_storage_core::sqlite::rusqlite::{Transaction, params};
use tt_adapter_storage_core::sqlite::{
    PRESETS_REVISION_WATERMARK_KEY, exec, map_sqlite_error, next_monotonic_revision_in_tx,
    query_optional, raise_revision_watermark_in_tx,
};
use tt_adapter_storage_core::{SqliteSettingsRepository, validate_preset_name};
use tt_domain::errors::DomainError;

use super::agent::{
    apply_agent_persistent_state_delete_in_tx, apply_agent_persistent_state_upsert_in_tx,
    apply_agent_run_checkpoint_delete_in_tx, apply_agent_run_checkpoint_upsert_in_tx,
    apply_agent_run_context_delete_in_tx, apply_agent_run_context_upsert_in_tx,
    apply_agent_run_journal_delete_in_tx, apply_agent_run_journal_upsert_in_tx,
    apply_agent_run_tasks_delete_in_tx, apply_agent_run_tasks_upsert_in_tx,
};
use super::characters::{
    apply_character_avatar_png_delete_in_tx, apply_character_avatar_png_upsert_in_tx,
    apply_character_delete_in_tx, apply_character_upsert_in_tx,
};
use super::envelope::{ChatMessageRecord, LumenRecordPayload, decode_record, validate_json_str};
use super::project::{
    extract_mcp_endpoint, extract_mcp_headers, has_non_empty_mcp_headers, normalize_mcp_endpoint,
    set_mcp_headers_in_raw_json,
};
use super::targets::{
    NamedJsonKind, SyncTarget, is_reserved_lumen_records_path, parse_sync_target,
};
use super::world_info::{
    apply_world_book_delete_in_tx, apply_world_book_upsert_in_tx,
    apply_world_compiler_ir_delete_in_tx, apply_world_compiler_ir_upsert_in_tx,
};

pub(super) const DEVICE_LOCAL_TAURITAVERN_SETTINGS_KEYS: [&str; 3] =
    ["chat_backups", "request_proxy", "allow_keys_exposure"];

fn canonicalize_json_value(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let sorted: BTreeMap<String, serde_json::Value> = map
                .into_iter()
                .map(|(k, v)| (k, canonicalize_json_value(v)))
                .collect();
            let mut out = serde_json::Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k, v);
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(canonicalize_json_value).collect())
        }
        other => other,
    }
}

pub(super) fn strip_device_local_tauritavern_settings(
    raw_json: &str,
) -> Result<Option<String>, DomainError> {
    let mut map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(raw_json)
        .map_err(|e| {
            DomainError::InvalidData(format!(
                "Invalid JSON object in native_settings tauritavern: {e}"
            ))
        })?;
    for key in DEVICE_LOCAL_TAURITAVERN_SETTINGS_KEYS {
        map.remove(key);
    }
    if map.is_empty() {
        return Ok(None);
    }
    let canonical = canonicalize_json_value(serde_json::Value::Object(map));
    let serialized = serde_json::to_string(&canonical).map_err(|e| {
        DomainError::InternalError(format!("Serialize stripped settings.core.tauritavern: {e}"))
    })?;
    Ok(Some(serialized))
}

fn merge_tauritavern_settings_preserving_device_local(
    tx: &Transaction<'_>,
    incoming_raw: Option<&str>,
) -> Result<Option<String>, DomainError> {
    let local_raw: Option<String> = query_optional(
        tx,
        "SELECT raw_json FROM native_settings WHERE key = 'tauritavern'",
        [],
        |r| r.get(0),
        "Load local native_settings tauritavern to preserve device-local policies",
    )?;
    let local_obj = local_raw
        .as_deref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .and_then(|val| match val {
            serde_json::Value::Object(map) => Some(map),
            _ => None,
        });

    match incoming_raw {
        Some(raw) => {
            let mut incoming_map: serde_json::Map<String, serde_json::Value> =
                serde_json::from_str(raw).map_err(|e| {
                    DomainError::InvalidData(format!(
                        "Invalid JSON object in settings.core.tauritavern: {e}"
                    ))
                })?;
            for key in DEVICE_LOCAL_TAURITAVERN_SETTINGS_KEYS {
                if let Some(local_val) = local_obj.as_ref().and_then(|m| m.get(key)) {
                    incoming_map.insert(key.to_owned(), local_val.clone());
                } else {
                    incoming_map.remove(key);
                }
            }
            let merged =
                serde_json::to_string(&serde_json::Value::Object(incoming_map)).map_err(|e| {
                    DomainError::InternalError(format!(
                        "Serialize merged settings.core.tauritavern: {e}"
                    ))
                })?;
            Ok(Some(merged))
        }
        None => {
            let Some(local_map) = local_obj else {
                return Ok(None);
            };
            let mut preserved = serde_json::Map::new();
            for key in DEVICE_LOCAL_TAURITAVERN_SETTINGS_KEYS {
                if let Some(local_val) = local_map.get(key) {
                    preserved.insert(key.to_owned(), local_val.clone());
                }
            }
            if preserved.is_empty() {
                return Ok(None);
            }
            let serialized =
                serde_json::to_string(&serde_json::Value::Object(preserved)).map_err(|e| {
                    DomainError::InternalError(format!(
                        "Serialize preserved device-local tauritavern settings: {e}"
                    ))
                })?;
            Ok(Some(serialized))
        }
    }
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

/// Applies a single upsert mutation inside the active SQLite transaction.
/// Returns `Ok(true)` when a `pending_character_avatar_ops` entry was enqueued.
pub(super) fn apply_upsert_in_tx(
    tx: &Transaction<'_>,
    characters_dir: Option<&Path>,
    relative_path: &str,
    bytes: &[u8],
    mtime_ms: i64,
) -> Result<bool, DomainError> {
    let Some(target) = parse_sync_target(relative_path) else {
        if is_reserved_lumen_records_path(relative_path) {
            return Err(DomainError::InvalidData(format!(
                "Invalid virtual record path: {relative_path}"
            )));
        }
        return Err(DomainError::InvalidData(format!(
            "Unsupported SQLite sync upsert path: {relative_path}"
        )));
    };
    if let SyncTarget::CharacterAvatarPng { avatar, .. } = target {
        if characters_dir.is_none() {
            return Err(DomainError::InvalidData(format!(
                "Cannot apply character avatar PNG sync path {relative_path} without characters_dir"
            )));
        }
        apply_character_avatar_png_upsert_in_tx(tx, &avatar, bytes, mtime_ms)?;
        return Ok(true);
    }
    let payload = decode_record(bytes)?;

    match (target, payload) {
        (
            SyncTarget::SettingsCore,
            LumenRecordPayload::SettingsCore {
                core_raw_json,
                global_variables_raw_json,
                tauritavern_raw_json,
                ..
            },
        ) => {
            if let Some(ref raw) = core_raw_json {
                validate_json_str("settings.core", raw)?;
            }
            if let Some(ref raw) = global_variables_raw_json {
                let _: serde_json::Map<String, serde_json::Value> = serde_json::from_str(raw)
                    .map_err(|e| {
                        DomainError::InvalidData(format!(
                            "Invalid JSON object in settings.core global_variables_raw_json: {e}"
                        ))
                    })?;
            }
            let merged_tauritavern = merge_tauritavern_settings_preserving_device_local(
                tx,
                tauritavern_raw_json.as_deref(),
            )?;

            if let Some(raw) = core_raw_json {
                let hex = sha256_hex(raw.as_bytes());
                exec(
                    tx,
                    "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                     VALUES ('core', ?1, ?2, ?3)",
                    params![raw, hex, mtime_ms],
                    "Apply LREC sync settings_sections core",
                )?;
            } else {
                exec(
                    tx,
                    "DELETE FROM settings_sections WHERE section = 'core'",
                    [],
                    "Clear LREC sync settings_sections core",
                )?;
            }

            if let Some(raw) = global_variables_raw_json {
                exec(
                    tx,
                    "INSERT OR REPLACE INTO native_settings (key, raw_json, updated_at_ms)
                     VALUES (?1, ?2, ?3)",
                    params![
                        SqliteSettingsRepository::GLOBAL_VARIABLES_NATIVE_KEY,
                        raw,
                        mtime_ms
                    ],
                    "Apply LREC sync global_variables_v1",
                )?;
                SqliteSettingsRepository::clear_legacy_globals(tx)?;
            } else {
                exec(
                    tx,
                    "DELETE FROM native_settings WHERE key = ?1",
                    [SqliteSettingsRepository::GLOBAL_VARIABLES_NATIVE_KEY],
                    "Clear LREC sync global_variables_v1",
                )?;
                SqliteSettingsRepository::clear_legacy_globals(tx)?;
            }

            if let Some(raw) = merged_tauritavern {
                exec(
                    tx,
                    "INSERT OR REPLACE INTO native_settings (key, raw_json, updated_at_ms)
                     VALUES ('tauritavern', ?1, ?2)",
                    params![raw, mtime_ms],
                    "Apply LREC sync native_settings tauritavern",
                )?;
            } else {
                exec(
                    tx,
                    "DELETE FROM native_settings WHERE key = 'tauritavern'",
                    [],
                    "Clear LREC sync native_settings tauritavern",
                )?;
            }
        }
        (
            SyncTarget::SettingsAppearance,
            LumenRecordPayload::SettingsAppearance {
                appearance_raw_json,
                dynamic_theme_raw_json,
                ..
            },
        ) => {
            if let Some(ref raw) = appearance_raw_json {
                validate_json_str("settings.appearance", raw)?;
            }
            if let Some(ref raw) = dynamic_theme_raw_json {
                validate_json_str("settings.appearance.dynamic_theme", raw)?;
            }

            if let Some(raw) = appearance_raw_json {
                let hex = sha256_hex(raw.as_bytes());
                exec(
                    tx,
                    "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                     VALUES ('appearance', ?1, ?2, ?3)",
                    params![raw, hex, mtime_ms],
                    "Apply LREC sync settings_sections appearance",
                )?;
            } else {
                exec(
                    tx,
                    "DELETE FROM settings_sections WHERE section = 'appearance'",
                    [],
                    "Clear LREC sync settings_sections appearance",
                )?;
            }

            if let Some(raw) = dynamic_theme_raw_json {
                exec(
                    tx,
                    "INSERT OR REPLACE INTO native_settings (key, raw_json, updated_at_ms)
                     VALUES ('dynamic_theme', ?1, ?2)",
                    params![raw, mtime_ms],
                    "Apply LREC sync native_settings dynamic_theme",
                )?;
            } else {
                exec(
                    tx,
                    "DELETE FROM native_settings WHERE key = 'dynamic_theme'",
                    [],
                    "Clear LREC sync native_settings dynamic_theme",
                )?;
            }
        }
        (
            SyncTarget::SettingsSection(target_section),
            LumenRecordPayload::SettingsSection {
                section, raw_json, ..
            },
        ) => {
            if section != target_section {
                return Err(DomainError::InvalidData(format!(
                    "SettingsSection sync payload key mismatch: path expects '{target_section}', payload has '{section}'"
                )));
            }
            validate_json_str("settings_section.raw_json", &raw_json)?;
            let hex = sha256_hex(raw_json.as_bytes());
            exec(
                tx,
                "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![section, raw_json, hex, mtime_ms],
                "Apply LREC sync settings_section",
            )?;
        }
        (SyncTarget::SecretsApiKeys, LumenRecordPayload::SecretsApiKeys { raw_json, .. }) => {
            validate_json_str("secrets.raw_json", &raw_json)?;
            exec(
                tx,
                "INSERT OR REPLACE INTO secrets (id, raw_json, updated_at_ms)
                 VALUES (1, ?1, ?2)",
                params![raw_json, mtime_ms],
                "Apply LREC sync secrets",
            )?;
        }
        (
            SyncTarget::McpServerHeaders { id: target_id },
            LumenRecordPayload::McpServerHeaders {
                id,
                endpoint,
                headers,
                ..
            },
        ) => {
            if id != target_id {
                return Err(DomainError::InvalidData(format!(
                    "McpServerHeaders sync payload key mismatch: path expects '{target_id}', payload has '{id}'"
                )));
            }
            if headers.is_empty() {
                return Err(DomainError::InvalidData(format!(
                    "McpServerHeaders sync payload for '{id}' must not carry empty headers"
                )));
            }
            let Some(normalized_endpoint) = normalize_mcp_endpoint(&endpoint) else {
                return Err(DomainError::InvalidData(format!(
                    "McpServerHeaders sync payload for '{id}' must carry a non-empty endpoint"
                )));
            };
            let Some(existing_raw) = query_optional(
                tx,
                "SELECT raw_json FROM mcp_servers WHERE id = ?1",
                [&id],
                |r| r.get::<_, String>(0),
                "Load existing mcp_server for opt-in secrets header merge",
            )?
            else {
                tracing::warn!(
                    mcp_id = %id,
                    endpoint = %normalized_endpoint,
                    "Skipping opt-in MCP auth headers because local mcp_server registration does not exist"
                );
                return Ok(false);
            };
            let local_endpoint = extract_mcp_endpoint(&existing_raw);
            if local_endpoint.as_deref() == Some(normalized_endpoint) {
                let merged = set_mcp_headers_in_raw_json(&existing_raw, &headers)?;
                exec(
                    tx,
                    "UPDATE mcp_servers SET raw_json = ?1, headers_updated_at_ms = ?2 WHERE id = ?3",
                    params![merged, mtime_ms.max(0), id],
                    "Apply LREC sync mcp_server_headers",
                )?;
            } else {
                tracing::warn!(
                    mcp_id = %id,
                    local_endpoint = ?local_endpoint,
                    payload_endpoint = %normalized_endpoint,
                    "Skipping opt-in MCP auth headers due to endpoint mismatch"
                );
                if has_non_empty_mcp_headers(&existing_raw) {
                    let cleared = set_mcp_headers_in_raw_json(&existing_raw, &BTreeMap::new())?;
                    exec(
                        tx,
                        "UPDATE mcp_servers SET raw_json = ?1, headers_updated_at_ms = 0 WHERE id = ?2",
                        params![cleared, id],
                        "Clear mismatched local mcp_server headers during secrets sync",
                    )?;
                }
            }
        }
        (
            SyncTarget::Character {
                avatar: target_avatar,
            },
            LumenRecordPayload::Character {
                avatar,
                name,
                chat_stem,
                shallow_json,
                full_card_json,
                png_ctime_ms,
                updated_at_ms,
                ..
            },
        ) => {
            apply_character_upsert_in_tx(
                tx,
                characters_dir,
                &target_avatar,
                avatar,
                name,
                chat_stem,
                shallow_json,
                full_card_json,
                png_ctime_ms,
                updated_at_ms,
                mtime_ms,
            )?;
        }
        (
            SyncTarget::Chat {
                kind: target_kind,
                owner_key: target_owner_key,
                file_name: target_file_name,
            },
            LumenRecordPayload::Chat {
                chat_kind: kind,
                owner_key,
                file_name,
                integrity,
                chat_id_hash,
                header_raw,
                chat_metadata_raw,
                last_message_preview,
                last_message_full,
                last_message_date,
                last_message_epoch_ms,
                byte_size,
                created_at_ms,
                updated_at_ms,
                messages,
                ..
            },
        ) => {
            apply_chat_upsert_in_tx(
                tx,
                target_kind,
                &target_owner_key,
                &target_file_name,
                kind,
                owner_key,
                file_name,
                integrity,
                chat_id_hash,
                header_raw,
                chat_metadata_raw,
                last_message_preview,
                last_message_full,
                last_message_date,
                last_message_epoch_ms,
                byte_size,
                created_at_ms,
                updated_at_ms,
                messages,
                mtime_ms,
            )?;
        }
        (
            SyncTarget::ChatStore {
                scope_kind: target_scope_kind,
                owner_key: target_owner_key,
                owner_identity: target_owner_identity,
                namespace: target_namespace,
                entry_key: target_entry_key,
            },
            LumenRecordPayload::ChatStoreKv {
                scope_kind,
                owner_key,
                owner_identity,
                namespace,
                entry_key,
                raw_json,
                updated_at_ms,
                ..
            },
        ) => {
            if scope_kind != target_scope_kind
                || owner_key != target_owner_key
                || owner_identity != target_owner_identity
                || namespace != target_namespace
                || entry_key != target_entry_key
            {
                return Err(DomainError::InvalidData(format!(
                    "ChatStoreKv sync payload key mismatch for path {relative_path}"
                )));
            }
            validate_json_str("chat_store_kv.raw_json", &raw_json)?;
            let effective_mtime = if updated_at_ms > 0 {
                updated_at_ms
            } else {
                mtime_ms
            };
            exec(
                tx,
                "INSERT OR REPLACE INTO chat_store_kv
                    (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    scope_kind,
                    owner_key,
                    owner_identity,
                    namespace,
                    entry_key,
                    raw_json,
                    effective_mtime
                ],
                "Apply LREC sync chat_store_kv",
            )?;
        }
        (
            SyncTarget::WorldBook { book_name },
            LumenRecordPayload::WorldBook {
                name,
                display_name,
                book_meta_raw,
                entry_key_order_json,
                updated_at_ms,
                entries,
                ..
            },
        ) => {
            apply_world_book_upsert_in_tx(
                tx,
                &book_name,
                name,
                display_name,
                book_meta_raw,
                entry_key_order_json,
                updated_at_ms,
                entries,
                mtime_ms,
            )?;
        }
        (
            SyncTarget::WorldCompilerIr {
                book_name: target_book_name,
            },
            LumenRecordPayload::WorldCompilerIr {
                book_name,
                book_content_sha256,
                manifest,
                entries,
                units,
                triples,
                entity_aliases,
                dependencies,
                graph_state,
                scope_views,
                ..
            },
        ) => {
            apply_world_compiler_ir_upsert_in_tx(
                tx,
                &target_book_name,
                book_name,
                book_content_sha256,
                manifest,
                entries,
                units,
                triples,
                entity_aliases,
                dependencies,
                graph_state,
                scope_views,
            )?;
        }
        (
            SyncTarget::Preset {
                slug: target_slug,
                bucket,
                name: target_name,
            },
            LumenRecordPayload::Preset {
                preset_type,
                name,
                raw_json,
                updated_at_ms,
                ..
            },
        ) => {
            if preset_type != target_slug || name != target_name {
                return Err(DomainError::InvalidData(format!(
                    "Preset sync payload key mismatch: path expects '{target_slug}/{target_name}', payload has '{preset_type}/{name}'"
                )));
            }
            let validated_name = validate_preset_name(&name)?;
            let parsed: serde_json::Value = serde_json::from_str(&raw_json).map_err(|e| {
                DomainError::InvalidData(format!(
                    "Invalid JSON in preset sync payload {relative_path}: {e}"
                ))
            })?;
            let Some(map) = parsed.as_object() else {
                return Err(DomainError::InvalidData(format!(
                    "Preset sync payload {relative_path} must be a JSON object"
                )));
            };
            if let Some(body_name) = map.get("name").and_then(serde_json::Value::as_str)
                && !body_name.trim().is_empty()
                && body_name != validated_name
            {
                return Err(DomainError::InvalidData(format!(
                    "Preset sync payload {relative_path} declares conflicting name '{body_name}' (expected '{validated_name}')"
                )));
            }
            let digest = sha256_hex(raw_json.as_bytes());
            let type_key = bucket.db_type;
            let all_keys: Vec<&'static str> = bucket.all_db_keys().collect();
            let max_existing = max_preset_revision_in_tx(
                tx,
                &all_keys,
                validated_name,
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
                        params![legacy_key, validated_name],
                        "Delete legacy preset alias before canonical sync upsert",
                    )?;
                }
            }
            let effective_mtime = if updated_at_ms > 0 {
                updated_at_ms
            } else {
                mtime_ms
            };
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
                params![
                    type_key,
                    validated_name,
                    raw_json,
                    digest,
                    next_revision,
                    effective_mtime
                ],
                "Apply LREC sync preset",
            )?;
        }
        (
            SyncTarget::NamedJson {
                domain,
                key: target_key,
            },
            payload,
        ) => {
            let (payload_key, raw_json, updated_at_ms) = match (domain.kind, payload) {
                (
                    NamedJsonKind::Group,
                    LumenRecordPayload::Group {
                        id,
                        raw_json,
                        updated_at_ms,
                        ..
                    },
                ) => (id, raw_json, updated_at_ms),
                (
                    NamedJsonKind::QuickReply,
                    LumenRecordPayload::QuickReply {
                        name,
                        raw_json,
                        updated_at_ms,
                        ..
                    },
                ) => (name, raw_json, updated_at_ms),
                (
                    NamedJsonKind::Theme,
                    LumenRecordPayload::Theme {
                        name,
                        raw_json,
                        updated_at_ms,
                        ..
                    },
                ) => (name, raw_json, updated_at_ms),
                (
                    NamedJsonKind::MovingUi,
                    LumenRecordPayload::MovingUi {
                        name,
                        raw_json,
                        updated_at_ms,
                        ..
                    },
                ) => (name, raw_json, updated_at_ms),
                (
                    NamedJsonKind::AgentProfile,
                    LumenRecordPayload::AgentProfile {
                        id,
                        raw_json,
                        updated_at_ms,
                        ..
                    },
                ) => (id, raw_json, updated_at_ms),
                (
                    NamedJsonKind::LlmConnection,
                    LumenRecordPayload::LlmConnection {
                        id,
                        raw_json,
                        updated_at_ms,
                        ..
                    },
                ) => (id, raw_json, updated_at_ms),
                _ => {
                    return Err(DomainError::InvalidData(format!(
                        "LREC payload kind mismatch for {} path {relative_path}",
                        domain.label
                    )));
                }
            };
            if payload_key != target_key {
                return Err(DomainError::InvalidData(format!(
                    "{} sync payload key mismatch: path expects '{target_key}', payload has '{payload_key}'",
                    domain.label
                )));
            }
            validate_json_str(domain.label, &raw_json)?;
            let effective_mtime = if updated_at_ms > 0 {
                updated_at_ms
            } else {
                mtime_ms
            };
            let sql = format!(
                "INSERT OR REPLACE INTO {} ({}, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                domain.table, domain.key_col
            );
            exec(
                tx,
                &sql,
                params![payload_key, raw_json, effective_mtime],
                &format!("Apply LREC sync {}", domain.label),
            )?;
        }
        (
            SyncTarget::McpServer { id: target_id },
            LumenRecordPayload::McpServer {
                id,
                raw_json,
                catalog_json,
                updated_at_ms,
                ..
            },
        ) => {
            if id != target_id {
                return Err(DomainError::InvalidData(format!(
                    "McpServer sync payload key mismatch: path expects '{target_id}', payload has '{id}'"
                )));
            }
            validate_json_str("mcp_servers.raw_json", &raw_json)?;
            if let Some(ref cat) = catalog_json {
                validate_json_str("mcp_servers.catalog_json", cat)?;
            }
            if has_non_empty_mcp_headers(&raw_json) {
                return Err(DomainError::InvalidData(
                    "MCP sync payload must not carry auth headers; use secrets.api_keys".to_owned(),
                ));
            }
            let incoming_endpoint = extract_mcp_endpoint(&raw_json);
            let existing_raw = query_optional(
                tx,
                "SELECT raw_json FROM mcp_servers WHERE id = ?1",
                [&id],
                |r| r.get::<_, String>(0),
                "Load existing mcp_server to preserve endpoint-bound local auth headers",
            )?;
            let effective_mtime = if updated_at_ms > 0 {
                updated_at_ms
            } else {
                mtime_ms
            };
            match existing_raw {
                Some(existing_raw) => {
                    let existing_endpoint = extract_mcp_endpoint(&existing_raw);
                    let existing_local_headers = extract_mcp_headers(&existing_raw);
                    let same_endpoint =
                        incoming_endpoint.is_some() && existing_endpoint == incoming_endpoint;
                    if same_endpoint && !existing_local_headers.is_empty() {
                        let preserved =
                            set_mcp_headers_in_raw_json(&raw_json, &existing_local_headers)?;
                        exec(
                            tx,
                            "UPDATE mcp_servers
                             SET raw_json = ?1, catalog_json = ?2, updated_at_ms = ?3
                             WHERE id = ?4",
                            params![preserved, catalog_json, effective_mtime, id],
                            "Apply LREC sync mcp_server preserving local headers clock",
                        )?;
                    } else {
                        exec(
                            tx,
                            "UPDATE mcp_servers
                             SET raw_json = ?1, catalog_json = ?2, updated_at_ms = ?3, headers_updated_at_ms = 0
                             WHERE id = ?4",
                            params![raw_json, catalog_json, effective_mtime, id],
                            "Apply LREC sync mcp_server clearing local headers clock",
                        )?;
                    }
                }
                None => {
                    exec(
                        tx,
                        "INSERT INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms, headers_updated_at_ms)
                         VALUES (?1, ?2, ?3, ?4, 0)",
                        params![id, raw_json, catalog_json, effective_mtime],
                        "Insert LREC sync mcp_server",
                    )?;
                }
            }
        }
        (
            SyncTarget::ExtensionKv {
                namespace: target_ns,
                table_name: target_tbl,
                entry_key: target_key,
            },
            LumenRecordPayload::ExtensionKv {
                namespace,
                table_name,
                entry_key,
                raw_json,
                updated_at_ms,
                ..
            },
        ) => {
            if namespace != target_ns || table_name != target_tbl || entry_key != target_key {
                return Err(DomainError::InvalidData(format!(
                    "ExtensionKv sync payload key mismatch for path {relative_path}"
                )));
            }
            validate_json_str("extension_kv.raw_json", &raw_json)?;
            let effective_mtime = if updated_at_ms > 0 {
                updated_at_ms
            } else {
                mtime_ms
            };
            exec(
                tx,
                "INSERT OR REPLACE INTO extension_kv
                    (namespace, table_name, entry_key, raw_json, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![namespace, table_name, entry_key, raw_json, effective_mtime],
                "Apply LREC sync extension_kv",
            )?;
        }
        (
            SyncTarget::ChatBackup {
                file_name: target_file_name,
            },
            LumenRecordPayload::ChatBackup {
                file_name,
                backup_kind,
                prefix,
                source_name,
                content_sig,
                format,
                byte_size,
                compressed_size,
                message_count,
                last_message_preview,
                last_message_date,
                created_at_ms,
                payload_base64,
                ..
            },
        ) => {
            if file_name != target_file_name {
                return Err(DomainError::InvalidData(format!(
                    "ChatBackup sync payload key mismatch: path expects '{target_file_name}', payload has '{file_name}'"
                )));
            }
            let payload_bytes = URL_SAFE_NO_PAD
                .decode(payload_base64.as_bytes())
                .map_err(|e| {
                    DomainError::InvalidData(format!(
                        "Invalid base64 payload in ChatBackup sync record {relative_path}: {e}"
                    ))
                })?;
            let effective_created = if created_at_ms > 0 {
                created_at_ms
            } else {
                mtime_ms
            };
            exec(
                tx,
                "INSERT OR REPLACE INTO chat_backups (
                    file_name, backup_kind, prefix, source_name, content_sig, format,
                    byte_size, compressed_size, message_count, last_message_preview,
                    last_message_date, created_at_ms, payload
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    file_name,
                    backup_kind,
                    prefix,
                    source_name,
                    content_sig,
                    format,
                    byte_size,
                    compressed_size,
                    message_count,
                    last_message_preview,
                    last_message_date,
                    effective_created,
                    payload_bytes,
                ],
                "Apply LREC sync chat_backup",
            )?;
        }
        (
            SyncTarget::SettingsSnapshot { id: target_id },
            LumenRecordPayload::SettingsSnapshot {
                id,
                created_at_ms,
                raw_json,
                ..
            },
        ) => {
            if id != target_id {
                return Err(DomainError::InvalidData(format!(
                    "SettingsSnapshot sync payload key mismatch: path expects '{target_id}', payload has '{id}'"
                )));
            }
            validate_json_str("settings_snapshots.raw_json", &raw_json)?;
            let effective_created = if created_at_ms > 0 {
                created_at_ms
            } else {
                mtime_ms
            };
            exec(
                tx,
                "INSERT OR REPLACE INTO settings_snapshots (id, created_at_ms, raw_json)
                 VALUES (?1, ?2, ?3)",
                params![id, effective_created, raw_json],
                "Apply LREC sync settings_snapshot",
            )?;
        }
        (
            SyncTarget::AgentPersistentState {
                workspace_key: target_ws,
                state_id: target_state_id,
            },
            LumenRecordPayload::AgentPersistentState {
                workspace_key,
                state_id,
                parent_state_id,
                run_id,
                variables_json,
                scene_working_set_json,
                persist_manifest_json,
                content_digest,
                created_at_ms,
                ..
            },
        ) => {
            apply_agent_persistent_state_upsert_in_tx(
                tx,
                &target_ws,
                &target_state_id,
                workspace_key,
                state_id,
                parent_state_id,
                run_id,
                variables_json,
                scene_working_set_json,
                persist_manifest_json,
                content_digest,
                created_at_ms,
                mtime_ms,
            )?;
        }
        (
            SyncTarget::AgentRunJournal {
                workspace_key: target_ws,
                run_id: target_run_id,
            },
            LumenRecordPayload::AgentRunJournal {
                workspace_key,
                run_id,
                status,
                created_at_ms,
                updated_at_ms,
                raw_json,
                summary_json,
                events,
                ..
            },
        ) => {
            apply_agent_run_journal_upsert_in_tx(
                tx,
                &target_ws,
                &target_run_id,
                workspace_key,
                run_id,
                status,
                created_at_ms,
                updated_at_ms,
                raw_json,
                summary_json,
                events,
                mtime_ms,
            )?;
        }
        (
            SyncTarget::AgentRunContext {
                workspace_key: target_ws,
                run_id: target_run_id,
            },
            LumenRecordPayload::AgentRunContext {
                workspace_key,
                run_id,
                manifest_json,
                input_prompt_json,
                input_profile_json,
                input_persist_json,
                invocations,
                ..
            },
        ) => {
            apply_agent_run_context_upsert_in_tx(
                tx,
                &target_ws,
                &target_run_id,
                workspace_key,
                run_id,
                manifest_json,
                input_prompt_json,
                input_profile_json,
                input_persist_json,
                invocations,
                mtime_ms,
            )?;
        }
        (
            SyncTarget::AgentRunTasks {
                workspace_key: target_ws,
                run_id: target_run_id,
            },
            LumenRecordPayload::AgentRunTasks {
                workspace_key,
                run_id,
                tasks,
                ..
            },
        ) => {
            apply_agent_run_tasks_upsert_in_tx(
                tx,
                &target_ws,
                &target_run_id,
                workspace_key,
                run_id,
                tasks,
                mtime_ms,
            )?;
        }
        (
            SyncTarget::AgentRunCheckpoint {
                workspace_key: target_ws,
                run_id: target_run_id,
            },
            LumenRecordPayload::AgentRunCheckpoint {
                workspace_key,
                run_id,
                checkpoint_json,
                ..
            },
        ) => {
            apply_agent_run_checkpoint_upsert_in_tx(
                tx,
                &target_ws,
                &target_run_id,
                workspace_key,
                run_id,
                checkpoint_json,
                mtime_ms,
            )?;
        }
        _ => {
            return Err(DomainError::InvalidData(format!(
                "LREC payload kind does not match sync path {relative_path}"
            )));
        }
    }

    Ok(false)
}

#[allow(clippy::too_many_arguments)]
fn apply_chat_upsert_in_tx(
    tx: &Transaction<'_>,
    target_kind: &str,
    target_owner_key: &str,
    target_file_name: &str,
    kind: String,
    owner_key: String,
    file_name: String,
    integrity: Option<String>,
    chat_id_hash: Option<String>,
    header_raw: String,
    chat_metadata_raw: Option<String>,
    last_message_preview: String,
    last_message_full: String,
    last_message_date: String,
    last_message_epoch_ms: i64,
    byte_size: i64,
    created_at_ms: i64,
    updated_at_ms: i64,
    messages: Vec<ChatMessageRecord>,
    mtime_ms: i64,
) -> Result<(), DomainError> {
    if kind != target_kind || owner_key != target_owner_key || file_name != target_file_name {
        return Err(DomainError::InvalidData(format!(
            "Chat sync payload key mismatch: path expects '{target_kind}/{target_owner_key}/{target_file_name}', payload has '{kind}/{owner_key}/{file_name}'"
        )));
    }
    validate_json_str("chats.header_raw", &header_raw)?;
    if let Some(ref meta) = chat_metadata_raw {
        validate_json_str("chats.chat_metadata_raw", meta)?;
    }
    let mut seen_indices = HashSet::<i64>::with_capacity(messages.len());
    for msg in &messages {
        if !seen_indices.insert(msg.msg_idx) {
            return Err(DomainError::InvalidData(format!(
                "Duplicate msg_idx {} in Chat sync payload '{kind}/{owner_key}/{file_name}'",
                msg.msg_idx
            )));
        }
        validate_json_str("chat_messages.raw_json", &msg.raw_json)?;
    }

    let effective_updated = if updated_at_ms > 0 {
        updated_at_ms
    } else {
        mtime_ms
    };
    let effective_created = if created_at_ms > 0 {
        created_at_ms
    } else {
        effective_updated
    };
    let message_count = messages.len() as i64;

    let existing: Option<(i64, i64)> = query_optional(
        tx,
        "SELECT id, revision FROM chats WHERE kind = ?1 AND owner_key = ?2 AND file_name = ?3",
        params![kind, owner_key, file_name],
        |r| Ok((r.get(0)?, r.get(1)?)),
        "Check existing chat row for LREC sync upsert",
    )?;
    let next_revision = existing.map(|(_, r)| r).unwrap_or(0) + 1;

    let chat_id = if let Some((existing_id, _)) = existing {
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
                 created_at_ms = ?12,
                 updated_at_ms = ?13
             WHERE id = ?14",
            params![
                integrity,
                chat_id_hash,
                header_raw,
                chat_metadata_raw,
                message_count,
                last_message_preview,
                last_message_full,
                last_message_date,
                last_message_epoch_ms,
                byte_size,
                next_revision,
                effective_created,
                effective_updated,
                existing_id,
            ],
            "Update LREC sync chat row",
        )?;
        exec(
            tx,
            "DELETE FROM chat_messages WHERE chat_id = ?1",
            [existing_id],
            "Clear chat_messages before LREC sync replace",
        )?;
        existing_id
    } else {
        exec(
            tx,
            "INSERT INTO chats (
                kind, owner_key, file_name, integrity, chat_id_hash,
                header_raw, chat_metadata_raw, message_count,
                last_message_preview, last_message_full, last_message_date,
                last_message_epoch_ms, byte_size, revision, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                kind,
                owner_key,
                file_name,
                integrity,
                chat_id_hash,
                header_raw,
                chat_metadata_raw,
                message_count,
                last_message_preview,
                last_message_full,
                last_message_date,
                last_message_epoch_ms,
                byte_size,
                next_revision,
                effective_created,
                effective_updated,
            ],
            "Insert LREC sync chat row",
        )?;
        tx.last_insert_rowid()
    };

    if !messages.is_empty() {
        let mut insert_stmt = tx
            .prepare_cached(
                "INSERT INTO chat_messages (chat_id, msg_idx, role, name, send_date, mes, raw_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .map_err(|e| map_sqlite_error("Prepare insert LREC sync chat_messages", e))?;
        for msg in messages {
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
                .map_err(|e| map_sqlite_error("Insert LREC sync chat_message", e))?;
        }
    }
    Ok(())
}

/// Applies a single delete mutation inside the active SQLite transaction.
/// Returns `Ok(true)` when a `pending_character_avatar_ops` entry was enqueued.
pub(super) fn apply_delete_in_tx(
    tx: &Transaction<'_>,
    characters_dir: Option<&Path>,
    relative_path: &str,
) -> Result<bool, DomainError> {
    let Some(target) = parse_sync_target(relative_path) else {
        if is_reserved_lumen_records_path(relative_path) {
            return Err(DomainError::InvalidData(format!(
                "Invalid virtual record path: {relative_path}"
            )));
        }
        return Err(DomainError::InvalidData(format!(
            "Unsupported SQLite sync delete path: {relative_path}"
        )));
    };
    match target {
        SyncTarget::SettingsCore => {
            exec(
                tx,
                "DELETE FROM settings_sections WHERE section = 'core'",
                [],
                "Delete LREC sync settings_sections core",
            )?;
            exec(
                tx,
                "DELETE FROM native_settings WHERE key = ?1",
                [SqliteSettingsRepository::GLOBAL_VARIABLES_NATIVE_KEY],
                "Delete LREC sync global_variables_v1",
            )?;
            if let Some(preserved) = merge_tauritavern_settings_preserving_device_local(tx, None)? {
                exec(
                    tx,
                    "UPDATE native_settings SET raw_json = ?1 WHERE key = 'tauritavern'",
                    [preserved],
                    "Preserve device-local tauritavern settings during core delete",
                )?;
            } else {
                exec(
                    tx,
                    "DELETE FROM native_settings WHERE key = 'tauritavern'",
                    [],
                    "Delete LREC sync native_settings tauritavern",
                )?;
            }
            SqliteSettingsRepository::clear_legacy_globals(tx)?;
        }
        SyncTarget::SettingsAppearance => {
            exec(
                tx,
                "DELETE FROM settings_sections WHERE section = 'appearance'",
                [],
                "Delete LREC sync settings_sections appearance",
            )?;
            exec(
                tx,
                "DELETE FROM native_settings WHERE key = 'dynamic_theme'",
                [],
                "Delete LREC sync dynamic_theme",
            )?;
        }
        SyncTarget::SettingsSection(section) => {
            exec(
                tx,
                "DELETE FROM settings_sections WHERE section = ?1",
                [section],
                "Delete LREC sync settings_section",
            )?;
        }
        SyncTarget::SecretsApiKeys => {
            exec(
                tx,
                "DELETE FROM secrets WHERE id = 1",
                [],
                "Delete LREC sync secrets",
            )?;
        }
        SyncTarget::McpServerHeaders { id } => {
            if let Some(existing_raw) = query_optional(
                tx,
                "SELECT raw_json FROM mcp_servers WHERE id = ?1",
                [&id],
                |r| r.get::<_, String>(0),
                "Load existing mcp_server for secrets header delete",
            )? && has_non_empty_mcp_headers(&existing_raw)
            {
                let cleared = set_mcp_headers_in_raw_json(&existing_raw, &BTreeMap::new())?;
                exec(
                    tx,
                    "UPDATE mcp_servers SET raw_json = ?1, headers_updated_at_ms = 0 WHERE id = ?2",
                    params![cleared, id],
                    "Delete LREC sync mcp_server_headers",
                )?;
            }
        }
        SyncTarget::Character { avatar } => {
            apply_character_delete_in_tx(tx, &avatar)?;
        }
        SyncTarget::CharacterAvatarPng { avatar, .. } => {
            if characters_dir.is_none() {
                return Err(DomainError::InvalidData(format!(
                    "Cannot apply character avatar PNG delete path {relative_path} without characters_dir"
                )));
            }
            apply_character_avatar_png_delete_in_tx(tx, &avatar)?;
            return Ok(true);
        }
        SyncTarget::Chat {
            kind,
            owner_key,
            file_name,
        } => {
            exec(
                tx,
                "DELETE FROM chats WHERE kind = ?1 AND owner_key = ?2 AND file_name = ?3",
                params![kind, owner_key, file_name],
                "Delete LREC sync chat",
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
                "Delete LREC sync chat_store_kv",
            )?;
        }
        SyncTarget::WorldBook { book_name } => {
            apply_world_book_delete_in_tx(tx, &book_name)?;
        }
        SyncTarget::WorldCompilerIr { book_name } => {
            apply_world_compiler_ir_delete_in_tx(tx, &book_name)?;
        }
        SyncTarget::Preset { bucket, name, .. } => {
            let validated_name = validate_preset_name(&name)?;
            let all_keys: Vec<&'static str> = bucket.all_db_keys().collect();
            if let Some(max_revision) = max_preset_revision_in_tx(
                tx,
                &all_keys,
                validated_name,
                "Read sync preset revision before delete",
            )? {
                raise_revision_watermark_in_tx(tx, PRESETS_REVISION_WATERMARK_KEY, max_revision)?;
            }
            for &key in &all_keys {
                exec(
                    tx,
                    "DELETE FROM presets WHERE preset_type = ?1 AND name = ?2",
                    params![key, validated_name],
                    "Delete LREC sync preset",
                )?;
            }
        }
        SyncTarget::NamedJson { domain, key } => {
            exec(
                tx,
                &format!("DELETE FROM {} WHERE {} = ?1", domain.table, domain.key_col),
                [key],
                &format!("Delete LREC sync {}", domain.label),
            )?;
        }
        SyncTarget::McpServer { id } => {
            exec(
                tx,
                "DELETE FROM mcp_servers WHERE id = ?1",
                [id],
                "Delete LREC sync mcp_server",
            )?;
        }
        SyncTarget::ExtensionKv {
            namespace,
            table_name,
            entry_key,
        } => {
            exec(
                tx,
                "DELETE FROM extension_kv WHERE namespace = ?1 AND table_name = ?2 AND entry_key = ?3",
                params![namespace, table_name, entry_key],
                "Delete LREC sync extension_kv",
            )?;
        }
        SyncTarget::ChatBackup { file_name } => {
            exec(
                tx,
                "DELETE FROM chat_backups WHERE file_name = ?1",
                [file_name],
                "Delete LREC sync chat_backup",
            )?;
        }
        SyncTarget::SettingsSnapshot { id } => {
            exec(
                tx,
                "DELETE FROM settings_snapshots WHERE id = ?1",
                [id],
                "Delete LREC sync settings_snapshot",
            )?;
        }
        SyncTarget::AgentPersistentState {
            workspace_key,
            state_id,
        } => apply_agent_persistent_state_delete_in_tx(tx, &workspace_key, &state_id)?,
        SyncTarget::AgentRunJournal {
            workspace_key,
            run_id,
        } => {
            apply_agent_run_journal_delete_in_tx(tx, &workspace_key, &run_id)?;
        }
        SyncTarget::AgentRunContext {
            workspace_key,
            run_id,
        } => {
            apply_agent_run_context_delete_in_tx(tx, &workspace_key, &run_id)?;
        }
        SyncTarget::AgentRunTasks {
            workspace_key,
            run_id,
        } => {
            apply_agent_run_tasks_delete_in_tx(tx, &workspace_key, &run_id)?;
        }
        SyncTarget::AgentRunCheckpoint {
            workspace_key,
            run_id,
        } => {
            apply_agent_run_checkpoint_delete_in_tx(tx, &workspace_key, &run_id)?;
        }
    }
    Ok(false)
}
