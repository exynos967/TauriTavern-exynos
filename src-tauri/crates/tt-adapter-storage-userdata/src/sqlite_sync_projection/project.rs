use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use tt_adapter_storage_core::sqlite::migration::sha256_hex;
use tt_adapter_storage_core::sqlite::rusqlite::{Connection, params};
use tt_adapter_storage_core::sqlite::{map_sqlite_error, query_optional};
use tt_adapter_storage_core::{
    ALL_SYNC_PRESET_BUCKETS, SqliteSettingsRepository, SyncPresetBucket, validate_preset_name,
};
use tt_domain::errors::DomainError;
use tt_ports::sync::{SyncProjectedEntry, SyncProjectedFile};

use super::agent::{
    project_agent_persistent_states, project_chat_agent_runs, read_agent_persistent_state_file,
    read_agent_run_checkpoint_file, read_agent_run_context_file, read_agent_run_journal_file,
    read_agent_run_tasks_file, scan_agent_persistent_states_metadata,
    scan_chat_agent_runs_metadata,
};
use super::apply::strip_device_local_tauritavern_settings;
use super::characters::{
    project_character_avatar_pngs, project_characters, read_character_avatar_png_file,
    read_character_file, scan_character_avatar_pngs_metadata, scan_characters_metadata,
};
use super::envelope::{
    ChatMessageRecord, LumenRecordPayload, RECORD_SCHEMA_VERSION, encode_record,
};
use super::key_codec::encode_record_path;
use super::meta_cache::{
    DOMAIN_CHAT, DOMAIN_PRESET, DOMAIN_SETTINGS_CORE, ProjectionCacheUpdate, ProjectionScanCache,
    ProjectionScanStats, SessionHandoffEntry,
};
use super::non_negative_ms;
use super::targets::{
    NAMED_JSON_DOMAINS, NamedJsonDomain, NamedJsonKind, PATH_SECRETS_API_KEYS,
    PATH_SETTINGS_APPEARANCE, PATH_SETTINGS_CORE, PREFIX_CHAT_BACKUPS, PREFIX_CHAT_STORE_CHARACTER,
    PREFIX_CHAT_STORE_GROUP, PREFIX_CHATS_CHARACTER, PREFIX_CHATS_GROUP, PREFIX_EXTENSION_KV,
    PREFIX_MCP, PREFIX_SECRETS_MCP_HEADERS, PREFIX_SETTINGS_SNAPSHOTS, SIMPLE_SETTINGS_SECTIONS,
    SyncTarget, is_reserved_lumen_records_path, parse_sync_target, preset_record_path,
    preset_slug_for_bucket,
};
use super::world_info::{
    project_world_books, project_world_compiler_ir, read_world_book_file,
    read_world_compiler_ir_file, scan_world_books_metadata, scan_world_compiler_ir_metadata,
};

pub(super) type MetadataScanOutput = (
    Vec<SyncProjectedEntry>,
    Vec<ProjectionCacheUpdate>,
    ProjectionScanStats,
    HashMap<String, SessionHandoffEntry>,
    usize,
);

fn normalize_preset_sync_json(logical_name: &str, raw_json: String) -> String {
    let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(&raw_json) else {
        return raw_json;
    };
    let Some(map) = parsed.as_object_mut() else {
        return raw_json;
    };
    let conflicts = map
        .get("name")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|body_name| !body_name.trim().is_empty() && body_name != logical_name);
    if !conflicts {
        return raw_json;
    }
    map.insert(
        "name".to_owned(),
        serde_json::Value::String(logical_name.to_owned()),
    );
    serde_json::to_string(&parsed).unwrap_or(raw_json)
}

fn named_json_payload(
    domain: &NamedJsonDomain,
    key: String,
    raw_json: String,
    updated_at_ms: i64,
) -> LumenRecordPayload {
    match domain.kind {
        NamedJsonKind::Group => LumenRecordPayload::Group {
            schema_version: RECORD_SCHEMA_VERSION,
            id: key,
            raw_json,
            updated_at_ms,
        },
        NamedJsonKind::QuickReply => LumenRecordPayload::QuickReply {
            schema_version: RECORD_SCHEMA_VERSION,
            name: key,
            raw_json,
            updated_at_ms,
        },
        NamedJsonKind::Theme => LumenRecordPayload::Theme {
            schema_version: RECORD_SCHEMA_VERSION,
            name: key,
            raw_json,
            updated_at_ms,
        },
        NamedJsonKind::MovingUi => LumenRecordPayload::MovingUi {
            schema_version: RECORD_SCHEMA_VERSION,
            name: key,
            raw_json,
            updated_at_ms,
        },
        NamedJsonKind::AgentProfile => LumenRecordPayload::AgentProfile {
            schema_version: RECORD_SCHEMA_VERSION,
            id: key,
            raw_json,
            updated_at_ms,
        },
        NamedJsonKind::LlmConnection => LumenRecordPayload::LlmConnection {
            schema_version: RECORD_SCHEMA_VERSION,
            id: key,
            raw_json,
            updated_at_ms,
        },
    }
}

// =========================================================================
// Singleton Settings & Secrets builders
// =========================================================================

fn build_settings_core_record(conn: &Connection) -> Result<Option<(Vec<u8>, u64)>, DomainError> {
    let core_row: Option<(String, i64)> = query_optional(
        conn,
        "SELECT raw_json, updated_at_ms FROM settings_sections WHERE section = 'core'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
        "Read settings_sections core for LREC projection",
    )?;
    let v1_globals: Option<(String, i64)> = query_optional(
        conn,
        "SELECT raw_json, updated_at_ms FROM native_settings WHERE key = ?1",
        [SqliteSettingsRepository::GLOBAL_VARIABLES_NATIVE_KEY],
        |r| Ok((r.get(0)?, r.get(1)?)),
        "Read native_settings global_variables_v1 for LREC projection",
    )?;
    let globals_row: Option<(String, i64)> = match v1_globals {
        Some(row) => Some(row),
        None => SqliteSettingsRepository::read_authoritative_global_variables_on_conn(conn)?
            .map(|(vars, ts)| {
                serde_json::to_string(&vars)
                    .map(|raw| (raw, ts))
                    .map_err(|e| {
                        DomainError::InternalError(format!(
                            "Serialize authoritative global variables for LREC projection: {e}"
                        ))
                    })
            })
            .transpose()?,
    };
    let tauritavern_row: Option<(String, i64)> = query_optional(
        conn,
        "SELECT raw_json, updated_at_ms FROM native_settings WHERE key = 'tauritavern'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
        "Read native_settings tauritavern for LREC projection",
    )?;
    let stripped_tauritavern_row: Option<(String, i64)> = match tauritavern_row {
        Some((raw, ts)) => {
            strip_device_local_tauritavern_settings(&raw)?.map(|stripped| (stripped, ts))
        }
        None => None,
    };

    if core_row.is_none() && globals_row.is_none() && stripped_tauritavern_row.is_none() {
        return Ok(None);
    }

    let mut max_ts = 0i64;
    let core_raw_json = core_row.map(|(raw, ts)| {
        max_ts = max_ts.max(ts);
        raw
    });
    let global_variables_raw_json = globals_row.map(|(raw, ts)| {
        max_ts = max_ts.max(ts);
        raw
    });
    let tauritavern_raw_json = stripped_tauritavern_row.map(|(raw, ts)| {
        max_ts = max_ts.max(ts);
        raw
    });

    let payload = LumenRecordPayload::SettingsCore {
        schema_version: RECORD_SCHEMA_VERSION,
        core_raw_json,
        global_variables_raw_json,
        tauritavern_raw_json,
    };
    let bytes = encode_record(&payload)?;
    Ok(Some((bytes, non_negative_ms(max_ts))))
}

fn build_settings_appearance_record(
    conn: &Connection,
) -> Result<Option<(Vec<u8>, u64)>, DomainError> {
    let appearance_row: Option<(String, i64)> = query_optional(
        conn,
        "SELECT raw_json, updated_at_ms FROM settings_sections WHERE section = 'appearance'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
        "Read settings_sections appearance for LREC projection",
    )?;
    let dynamic_theme_row: Option<(String, i64)> = query_optional(
        conn,
        "SELECT raw_json, updated_at_ms FROM native_settings WHERE key = 'dynamic_theme'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
        "Read native_settings dynamic_theme for LREC projection",
    )?;

    if appearance_row.is_none() && dynamic_theme_row.is_none() {
        return Ok(None);
    }

    let mut max_ts = 0i64;
    let appearance_raw_json = appearance_row.map(|(raw, ts)| {
        max_ts = max_ts.max(ts);
        raw
    });
    let dynamic_theme_raw_json = dynamic_theme_row.map(|(raw, ts)| {
        max_ts = max_ts.max(ts);
        raw
    });

    let payload = LumenRecordPayload::SettingsAppearance {
        schema_version: RECORD_SCHEMA_VERSION,
        appearance_raw_json,
        dynamic_theme_raw_json,
    };
    let bytes = encode_record(&payload)?;
    Ok(Some((bytes, non_negative_ms(max_ts))))
}

fn build_simple_settings_section_record(
    conn: &Connection,
    section: &str,
) -> Result<Option<(Vec<u8>, u64)>, DomainError> {
    let Some((raw_json, updated_at_ms)) = query_optional(
        conn,
        "SELECT raw_json, updated_at_ms FROM settings_sections WHERE section = ?1",
        [section],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        "Read settings_section for LREC projection",
    )?
    else {
        return Ok(None);
    };
    let payload = LumenRecordPayload::SettingsSection {
        schema_version: RECORD_SCHEMA_VERSION,
        section: section.to_owned(),
        raw_json,
    };
    let bytes = encode_record(&payload)?;
    Ok(Some((bytes, non_negative_ms(updated_at_ms))))
}

/// Sanitizes `headers` in an MCP server registration JSON object to `{}` before default-dataset
/// sync projection so auth credentials (`Authorization`, API keys, custom tokens) NEVER leak.
pub(super) fn sanitize_mcp_registration_headers(raw_json: &str) -> String {
    let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(raw_json) else {
        return raw_json.to_owned();
    };
    let Some(obj) = parsed.as_object_mut() else {
        return raw_json.to_owned();
    };
    if obj.contains_key("headers") {
        obj.insert(
            "headers".to_owned(),
            serde_json::Value::Object(serde_json::Map::new()),
        );
        return serde_json::to_string(&parsed).unwrap_or_else(|_| raw_json.to_owned());
    }
    raw_json.to_owned()
}

/// Normalizes an MCP endpoint string by trimming outer whitespace and rejecting blank values.
pub(super) fn normalize_mcp_endpoint(endpoint: &str) -> Option<&str> {
    let trimmed = endpoint.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Extracts the non-empty normalized `endpoint` string from an MCP registration JSON object.
pub(super) fn extract_mcp_endpoint(raw_json: &str) -> Option<String> {
    let parsed = serde_json::from_str::<serde_json::Value>(raw_json).ok()?;
    let endpoint = parsed.as_object()?.get("endpoint")?.as_str()?;
    normalize_mcp_endpoint(endpoint).map(str::to_owned)
}

/// Returns `true` if the MCP registration JSON object carries a `headers` field other than an
/// empty JSON object `{}` (used to fail closed on plain `mcp` records and detect local headers).
pub(super) fn has_non_empty_mcp_headers(raw_json: &str) -> bool {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(raw_json) else {
        return false;
    };
    let Some(headers_val) = parsed.as_object().and_then(|o| o.get("headers")) else {
        return false;
    };
    !matches!(headers_val, serde_json::Value::Object(map) if map.is_empty())
}

/// Extracts string key-value pairs from the `headers` field of an MCP registration JSON object.
pub(super) fn extract_mcp_headers(raw_json: &str) -> BTreeMap<String, String> {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(raw_json) else {
        return BTreeMap::new();
    };
    let Some(headers_obj) = parsed
        .as_object()
        .and_then(|o| o.get("headers"))
        .and_then(serde_json::Value::as_object)
    else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for (k, v) in headers_obj {
        if let Some(s) = v.as_str() {
            out.insert(k.clone(), s.to_owned());
        }
    }
    out
}

/// Sets the `headers` map inside an MCP registration JSON object.
pub(super) fn set_mcp_headers_in_raw_json(
    raw_json: &str,
    headers: &BTreeMap<String, String>,
) -> Result<String, DomainError> {
    let mut parsed: serde_json::Value = serde_json::from_str(raw_json).map_err(|e| {
        DomainError::InvalidData(format!("Invalid JSON in mcp_servers.raw_json: {e}"))
    })?;
    let Some(obj) = parsed.as_object_mut() else {
        return Ok(raw_json.to_owned());
    };
    let mut map = serde_json::Map::with_capacity(headers.len());
    for (k, v) in headers {
        map.insert(k.clone(), serde_json::Value::String(v.clone()));
    }
    obj.insert("headers".to_owned(), serde_json::Value::Object(map));
    serde_json::to_string(&parsed).map_err(|e| {
        DomainError::InternalError(format!("Failed to serialize mcp_servers.raw_json: {e}"))
    })
}

fn build_secrets_record(conn: &Connection) -> Result<Option<(Vec<u8>, u64)>, DomainError> {
    let Some((raw_json, updated_at_ms)) = query_optional(
        conn,
        "SELECT raw_json, updated_at_ms FROM secrets WHERE id = 1",
        [],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        "Read secrets for LREC projection",
    )?
    else {
        return Ok(None);
    };

    let payload = LumenRecordPayload::SecretsApiKeys {
        schema_version: RECORD_SCHEMA_VERSION,
        raw_json,
    };
    let bytes = encode_record(&payload)?;
    Ok(Some((bytes, non_negative_ms(updated_at_ms))))
}

fn build_mcp_server_headers_record(
    id: String,
    raw_json: &str,
    updated_at_ms: i64,
    headers_updated_at_ms: i64,
) -> Result<Option<(Vec<u8>, u64)>, DomainError> {
    let headers = extract_mcp_headers(raw_json);
    if headers.is_empty() {
        return Ok(None);
    }
    let Some(endpoint) = extract_mcp_endpoint(raw_json) else {
        tracing::warn!(
            mcp_id = %id,
            "Skipping MCP auth headers without a valid endpoint during secrets sync projection"
        );
        return Ok(None);
    };
    let effective_headers_mtime = if headers_updated_at_ms > 0 {
        headers_updated_at_ms
    } else {
        updated_at_ms
    };
    let payload = LumenRecordPayload::McpServerHeaders {
        schema_version: RECORD_SCHEMA_VERSION,
        id,
        endpoint,
        headers,
    };
    let bytes = encode_record(&payload)?;
    Ok(Some((bytes, non_negative_ms(effective_headers_mtime))))
}

fn project_mcp_server_headers(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, raw_json, updated_at_ms, headers_updated_at_ms
             FROM mcp_servers
             ORDER BY id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project mcp_server_headers", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query project mcp_server_headers", e))?;
    for row in rows {
        let (id, raw_json, updated_at_ms, headers_updated_at_ms) =
            row.map_err(|e| map_sqlite_error("Read project mcp_server_headers row", e))?;
        if id.is_empty() {
            continue;
        }
        let rel_path = encode_record_path(PREFIX_SECRETS_MCP_HEADERS, &[&id]);
        if !include_path(&rel_path) {
            continue;
        }
        let Some((bytes, modified_ms)) =
            build_mcp_server_headers_record(id, &raw_json, updated_at_ms, headers_updated_at_ms)?
        else {
            continue;
        };
        files.push(SyncProjectedFile {
            relative_path: rel_path,
            bytes,
            modified_ms,
        });
    }
    Ok(())
}

fn scan_mcp_server_headers_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    cache: &mut ProjectionScanCache,
    entries: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, raw_json, updated_at_ms, headers_updated_at_ms
             FROM mcp_servers
             ORDER BY id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare scan mcp_server_headers metadata", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query scan mcp_server_headers metadata", e))?;
    for row in rows {
        let (id, raw_json, updated_at_ms, headers_updated_at_ms) =
            row.map_err(|e| map_sqlite_error("Read scan mcp_server_headers row", e))?;
        if id.is_empty() {
            continue;
        }
        let rel_path = encode_record_path(PREFIX_SECRETS_MCP_HEADERS, &[&id]);
        if !include_path(&rel_path) {
            continue;
        }
        let Some((bytes, modified_ms)) =
            build_mcp_server_headers_record(id, &raw_json, updated_at_ms, headers_updated_at_ms)?
        else {
            continue;
        };
        let size_bytes = bytes.len() as u64;
        cache.record_handoff_only(rel_path.clone(), bytes, modified_ms);
        entries.push(SyncProjectedEntry {
            relative_path: rel_path,
            size_bytes,
            modified_ms,
        });
    }
    Ok(())
}

// =========================================================================
// Chats & Chat Store builders
// =========================================================================

fn chat_record_path(kind: &str, owner_key: &str, file_name: &str) -> String {
    if kind == "group" {
        encode_record_path(PREFIX_CHATS_GROUP, &[file_name])
    } else {
        encode_record_path(PREFIX_CHATS_CHARACTER, &[owner_key, file_name])
    }
}

fn chat_store_record_path(
    scope_kind: &str,
    owner_key: &str,
    owner_identity: &str,
    namespace: &str,
    entry_key: &str,
) -> String {
    if scope_kind == "group" {
        encode_record_path(
            PREFIX_CHAT_STORE_GROUP,
            &[owner_identity, namespace, entry_key],
        )
    } else {
        encode_record_path(
            PREFIX_CHAT_STORE_CHARACTER,
            &[owner_key, owner_identity, namespace, entry_key],
        )
    }
}

fn build_chat_record_by_id(
    conn: &Connection,
    chat_id: i64,
) -> Result<Option<(Vec<u8>, u64)>, DomainError> {
    struct ChatHeaderRow {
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
    }

    let Some(header) = query_optional(
        conn,
        "SELECT kind, owner_key, file_name, integrity, chat_id_hash, header_raw,
                chat_metadata_raw, last_message_preview, last_message_full,
                last_message_date, last_message_epoch_ms, byte_size,
                created_at_ms, updated_at_ms
         FROM chats
         WHERE id = ?1",
        [chat_id],
        |r| {
            Ok(ChatHeaderRow {
                kind: r.get(0)?,
                owner_key: r.get(1)?,
                file_name: r.get(2)?,
                integrity: r.get(3)?,
                chat_id_hash: r.get(4)?,
                header_raw: r.get(5)?,
                chat_metadata_raw: r.get(6)?,
                last_message_preview: r.get(7)?,
                last_message_full: r.get(8)?,
                last_message_date: r.get(9)?,
                last_message_epoch_ms: r.get(10)?,
                byte_size: r.get(11)?,
                created_at_ms: r.get(12)?,
                updated_at_ms: r.get(13)?,
            })
        },
        "Read chat row for LREC projection",
    )?
    else {
        return Ok(None);
    };

    let mut msg_stmt = conn
        .prepare(
            "SELECT msg_idx, role, name, send_date, mes, raw_json
             FROM chat_messages
             WHERE chat_id = ?1
             ORDER BY msg_idx ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare read chat_messages for LREC projection", e))?;
    let messages: Vec<ChatMessageRecord> = msg_stmt
        .query_map([chat_id], |r| {
            Ok(ChatMessageRecord {
                msg_idx: r.get(0)?,
                role: r.get(1)?,
                name: r.get(2)?,
                send_date: r.get(3)?,
                mes: r.get(4)?,
                raw_json: r.get(5)?,
            })
        })
        .map_err(|e| map_sqlite_error("Query chat_messages for LREC projection", e))?
        .collect::<Result<_, _>>()
        .map_err(|e| map_sqlite_error("Read chat_message row for LREC projection", e))?;

    let modified_ms = non_negative_ms(header.updated_at_ms);
    let payload = LumenRecordPayload::Chat {
        schema_version: RECORD_SCHEMA_VERSION,
        chat_kind: header.kind,
        owner_key: header.owner_key,
        file_name: header.file_name,
        integrity: header.integrity,
        chat_id_hash: header.chat_id_hash,
        header_raw: header.header_raw,
        chat_metadata_raw: header.chat_metadata_raw,
        last_message_preview: header.last_message_preview,
        last_message_full: header.last_message_full,
        last_message_date: header.last_message_date,
        last_message_epoch_ms: header.last_message_epoch_ms,
        byte_size: header.byte_size,
        created_at_ms: header.created_at_ms,
        updated_at_ms: header.updated_at_ms,
        messages,
    };
    let bytes = encode_record(&payload)?;
    Ok(Some((bytes, modified_ms)))
}

// =========================================================================
// Full projection (`project_selected_conn`)
// =========================================================================

pub(super) fn project_selected_conn(
    conn: &Connection,
    characters_dir: Option<&Path>,
    include_path: &(dyn Fn(&str) -> bool + Sync),
) -> Result<Vec<SyncProjectedFile>, DomainError> {
    let mut files = Vec::<SyncProjectedFile>::new();

    // 1. Settings singletons
    if include_path(PATH_SETTINGS_CORE)
        && let Some((bytes, modified_ms)) = build_settings_core_record(conn)?
    {
        files.push(SyncProjectedFile {
            relative_path: PATH_SETTINGS_CORE.to_owned(),
            bytes,
            modified_ms,
        });
    }
    if include_path(PATH_SETTINGS_APPEARANCE)
        && let Some((bytes, modified_ms)) = build_settings_appearance_record(conn)?
    {
        files.push(SyncProjectedFile {
            relative_path: PATH_SETTINGS_APPEARANCE.to_owned(),
            bytes,
            modified_ms,
        });
    }
    for (section, rel_path) in SIMPLE_SETTINGS_SECTIONS {
        if include_path(rel_path)
            && let Some((bytes, modified_ms)) = build_simple_settings_section_record(conn, section)?
        {
            files.push(SyncProjectedFile {
                relative_path: rel_path.to_owned(),
                bytes,
                modified_ms,
            });
        }
    }

    // 2. Secrets — strictly opt-in; never queried unless explicitly included
    if include_path(PATH_SECRETS_API_KEYS)
        && let Some((bytes, modified_ms)) = build_secrets_record(conn)?
    {
        files.push(SyncProjectedFile {
            relative_path: PATH_SECRETS_API_KEYS.to_owned(),
            bytes,
            modified_ms,
        });
    }
    project_mcp_server_headers(conn, include_path, &mut files)?;

    // 3. Characters (SQLite rows + raw pure PNGs on disk with zero re-encoding)
    project_characters(conn, include_path, &mut files)?;
    project_character_avatar_pngs(characters_dir, include_path, &mut files)?;

    // 4. Chats & Chat Store KV
    project_chats_and_store(conn, include_path, &mut files)?;

    // 5. World Books (with embedded L1) & World Compiler IR (8 persisted tables)
    project_world_books(conn, include_path, &mut files)?;
    project_world_compiler_ir(conn, include_path, &mut files)?;

    // 6. Presets & Named JSON tables
    project_presets(conn, include_path, &mut files)?;
    for domain in &NAMED_JSON_DOMAINS {
        project_named_json_domain(conn, domain, include_path, &mut files)?;
    }

    // 7. MCP Servers & Extension KV
    project_mcp_servers(conn, include_path, &mut files)?;
    project_extension_kv(conn, include_path, &mut files)?;

    // 8. Chat Backups & Settings Snapshots
    project_chat_backups(conn, include_path, &mut files)?;
    project_settings_snapshots(conn, include_path, &mut files)?;

    // 9. Agent Persistent States & Terminal Chat Agent Runs
    project_agent_persistent_states(conn, include_path, &mut files)?;
    project_chat_agent_runs(conn, include_path, &mut files)?;

    Ok(files)
}

fn project_chats_and_store(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let mut chat_stmt = conn
        .prepare(
            "SELECT id, kind, owner_key, file_name
             FROM chats
             ORDER BY kind ASC, owner_key ASC, file_name ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project chats keys", e))?;
    let chat_keys: Vec<(i64, String, String, String)> = chat_stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map_err(|e| map_sqlite_error("Query project chats keys", e))?
        .collect::<Result<_, _>>()
        .map_err(|e| map_sqlite_error("Read project chat key", e))?;

    for (chat_id, kind, owner_key, file_name) in chat_keys {
        if file_name.is_empty() || (kind == "character" && owner_key.is_empty()) {
            continue;
        }
        let rel_path = chat_record_path(&kind, &owner_key, &file_name);
        if !include_path(&rel_path) {
            continue;
        }
        let Some((bytes, modified_ms)) = build_chat_record_by_id(conn, chat_id)? else {
            continue;
        };
        files.push(SyncProjectedFile {
            relative_path: rel_path,
            bytes,
            modified_ms,
        });
    }

    let mut kv_stmt = conn
        .prepare(
            "SELECT scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms
             FROM chat_store_kv
             ORDER BY scope_kind ASC, owner_key ASC, owner_identity ASC, namespace ASC, entry_key ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project chat_store_kv", e))?;
    let kv_rows = kv_stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query project chat_store_kv", e))?;

    for row in kv_rows {
        let (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms) =
            row.map_err(|e| map_sqlite_error("Read project chat_store_kv row", e))?;
        if owner_identity.is_empty()
            || namespace.is_empty()
            || entry_key.is_empty()
            || (scope_kind == "character" && owner_key.is_empty())
        {
            continue;
        }
        let rel_path = chat_store_record_path(
            &scope_kind,
            &owner_key,
            &owner_identity,
            &namespace,
            &entry_key,
        );
        if !include_path(&rel_path) {
            continue;
        }
        let payload = LumenRecordPayload::ChatStoreKv {
            schema_version: RECORD_SCHEMA_VERSION,
            scope_kind,
            owner_key,
            owner_identity,
            namespace,
            entry_key,
            raw_json,
            updated_at_ms,
        };
        let bytes = encode_record(&payload)?;
        files.push(SyncProjectedFile {
            relative_path: rel_path,
            bytes,
            modified_ms: non_negative_ms(updated_at_ms),
        });
    }
    Ok(())
}

fn project_presets(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT name, raw_json, updated_at_ms
             FROM presets
             WHERE preset_type = ?1
             ORDER BY name ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project presets", e))?;

    for bucket in ALL_SYNC_PRESET_BUCKETS {
        let Some(slug) = preset_slug_for_bucket(bucket) else {
            continue;
        };
        let mut seen_names = HashSet::<String>::new();
        for type_key in bucket.all_db_keys() {
            let rows = stmt
                .query_map([type_key], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })
                .map_err(|e| map_sqlite_error("Query project presets", e))?;
            for row in rows {
                let (name, raw_json, updated_at_ms) =
                    row.map_err(|e| map_sqlite_error("Read project preset row", e))?;
                if let Err(error) = validate_preset_name(&name) {
                    tracing::warn!(
                        preset_type = type_key,
                        preset_name = %name,
                        "Skipped invalid preset name during LREC sync projection: {error}"
                    );
                    continue;
                }
                if !seen_names.insert(name.clone()) {
                    continue;
                }
                let rel_path = preset_record_path(slug, &name);
                if !include_path(&rel_path) {
                    continue;
                }
                let normalized = normalize_preset_sync_json(&name, raw_json);
                let payload = LumenRecordPayload::Preset {
                    schema_version: RECORD_SCHEMA_VERSION,
                    preset_type: slug.to_owned(),
                    name,
                    raw_json: normalized,
                    updated_at_ms,
                };
                let bytes = encode_record(&payload)?;
                files.push(SyncProjectedFile {
                    relative_path: rel_path,
                    bytes,
                    modified_ms: non_negative_ms(updated_at_ms),
                });
            }
        }
    }
    Ok(())
}

fn project_named_json_domain(
    conn: &Connection,
    domain: &NamedJsonDomain,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let sql = format!(
        "SELECT {}, raw_json, updated_at_ms FROM {} ORDER BY {} ASC",
        domain.key_col, domain.table, domain.key_col
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| map_sqlite_error("Prepare project named json domain", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query project named json domain", e))?;
    for row in rows {
        let (key, raw_json, updated_at_ms) =
            row.map_err(|e| map_sqlite_error("Read project named json row", e))?;
        if key.is_empty() {
            continue;
        }
        let rel_path = encode_record_path(domain.prefix, &[&key]);
        if !include_path(&rel_path) {
            continue;
        }
        let payload = named_json_payload(domain, key, raw_json, updated_at_ms);
        let bytes = encode_record(&payload)?;
        files.push(SyncProjectedFile {
            relative_path: rel_path,
            bytes,
            modified_ms: non_negative_ms(updated_at_ms),
        });
    }
    Ok(())
}

fn project_mcp_servers(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, raw_json, catalog_json, updated_at_ms
             FROM mcp_servers
             ORDER BY id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project mcp_servers", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query project mcp_servers", e))?;
    for row in rows {
        let (id, raw_json, catalog_json, updated_at_ms) =
            row.map_err(|e| map_sqlite_error("Read project mcp_server row", e))?;
        if id.is_empty() {
            continue;
        }
        let rel_path = encode_record_path(PREFIX_MCP, &[&id]);
        if !include_path(&rel_path) {
            continue;
        }
        let sanitized_raw_json = sanitize_mcp_registration_headers(&raw_json);
        let payload = LumenRecordPayload::McpServer {
            schema_version: RECORD_SCHEMA_VERSION,
            id,
            raw_json: sanitized_raw_json,
            catalog_json,
            updated_at_ms,
        };
        let bytes = encode_record(&payload)?;
        files.push(SyncProjectedFile {
            relative_path: rel_path,
            bytes,
            modified_ms: non_negative_ms(updated_at_ms),
        });
    }
    Ok(())
}

fn project_extension_kv(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT namespace, table_name, entry_key, raw_json, updated_at_ms
             FROM extension_kv
             ORDER BY namespace ASC, table_name ASC, entry_key ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project extension_kv", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query project extension_kv", e))?;
    for row in rows {
        let (namespace, table_name, entry_key, raw_json, updated_at_ms) =
            row.map_err(|e| map_sqlite_error("Read project extension_kv row", e))?;
        if namespace.is_empty() || table_name.is_empty() || entry_key.is_empty() {
            continue;
        }
        let rel_path =
            encode_record_path(PREFIX_EXTENSION_KV, &[&namespace, &table_name, &entry_key]);
        if !include_path(&rel_path) {
            continue;
        }
        let payload = LumenRecordPayload::ExtensionKv {
            schema_version: RECORD_SCHEMA_VERSION,
            namespace,
            table_name,
            entry_key,
            raw_json,
            updated_at_ms,
        };
        let bytes = encode_record(&payload)?;
        files.push(SyncProjectedFile {
            relative_path: rel_path,
            bytes,
            modified_ms: non_negative_ms(updated_at_ms),
        });
    }
    Ok(())
}

fn project_chat_backups(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT file_name, backup_kind, prefix, source_name, content_sig, format,
                    byte_size, compressed_size, message_count, last_message_preview,
                    last_message_date, created_at_ms, payload
             FROM chat_backups
             ORDER BY file_name ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project chat_backups", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, String>(9)?,
                r.get::<_, String>(10)?,
                r.get::<_, i64>(11)?,
                r.get::<_, Vec<u8>>(12)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query project chat_backups", e))?;
    for row in rows {
        let (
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
            payload_bytes,
        ) = row.map_err(|e| map_sqlite_error("Read project chat_backup row", e))?;
        if file_name.is_empty() {
            continue;
        }
        let rel_path = encode_record_path(PREFIX_CHAT_BACKUPS, &[&file_name]);
        if !include_path(&rel_path) {
            continue;
        }
        let payload = LumenRecordPayload::ChatBackup {
            schema_version: RECORD_SCHEMA_VERSION,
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
            payload_base64: URL_SAFE_NO_PAD.encode(&payload_bytes),
        };
        let bytes = encode_record(&payload)?;
        files.push(SyncProjectedFile {
            relative_path: rel_path,
            bytes,
            modified_ms: non_negative_ms(created_at_ms),
        });
    }
    Ok(())
}

fn project_settings_snapshots(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, created_at_ms, raw_json
             FROM settings_snapshots
             ORDER BY id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project settings_snapshots", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query project settings_snapshots", e))?;
    for row in rows {
        let (id, created_at_ms, raw_json) =
            row.map_err(|e| map_sqlite_error("Read project settings_snapshot row", e))?;
        if id.is_empty() {
            continue;
        }
        let rel_path = encode_record_path(PREFIX_SETTINGS_SNAPSHOTS, &[&id]);
        if !include_path(&rel_path) {
            continue;
        }
        let payload = LumenRecordPayload::SettingsSnapshot {
            schema_version: RECORD_SCHEMA_VERSION,
            id,
            created_at_ms,
            raw_json,
        };
        let bytes = encode_record(&payload)?;
        files.push(SyncProjectedFile {
            relative_path: rel_path,
            bytes,
            modified_ms: non_negative_ms(created_at_ms),
        });
    }
    Ok(())
}

// =========================================================================
// Warm metadata scan (`scan_selected_metadata_conn`)
// =========================================================================

pub(super) fn scan_selected_metadata_conn(
    conn: &Connection,
    characters_dir: Option<&Path>,
    include_path: &(dyn Fn(&str) -> bool + Sync),
) -> Result<MetadataScanOutput, DomainError> {
    let mut entries = Vec::<SyncProjectedEntry>::new();
    let mut cache = ProjectionScanCache::load(conn)?;

    // 1. Settings singletons
    if include_path(PATH_SETTINGS_CORE) {
        scan_settings_core_metadata(conn, &mut cache, &mut entries)?;
    }
    if include_path(PATH_SETTINGS_APPEARANCE)
        && let Some((bytes, modified_ms)) = build_settings_appearance_record(conn)?
    {
        let size_bytes = bytes.len() as u64;
        cache.record_handoff_only(PATH_SETTINGS_APPEARANCE.to_owned(), bytes, modified_ms);
        entries.push(SyncProjectedEntry {
            relative_path: PATH_SETTINGS_APPEARANCE.to_owned(),
            size_bytes,
            modified_ms,
        });
    }
    for (section, rel_path) in SIMPLE_SETTINGS_SECTIONS {
        if include_path(rel_path)
            && let Some((bytes, modified_ms)) = build_simple_settings_section_record(conn, section)?
        {
            let size_bytes = bytes.len() as u64;
            cache.record_handoff_only(rel_path.to_owned(), bytes, modified_ms);
            entries.push(SyncProjectedEntry {
                relative_path: rel_path.to_owned(),
                size_bytes,
                modified_ms,
            });
        }
    }

    // 2. Secrets — strictly opt-in
    if include_path(PATH_SECRETS_API_KEYS)
        && let Some((bytes, modified_ms)) = build_secrets_record(conn)?
    {
        let size_bytes = bytes.len() as u64;
        cache.record_handoff_only(PATH_SECRETS_API_KEYS.to_owned(), bytes, modified_ms);
        entries.push(SyncProjectedEntry {
            relative_path: PATH_SECRETS_API_KEYS.to_owned(),
            size_bytes,
            modified_ms,
        });
    }
    scan_mcp_server_headers_metadata(conn, include_path, &mut cache, &mut entries)?;

    // 3. Cached heavy domains (backed by SQLite auto-invalidation triggers + covering indexes)
    scan_characters_metadata(conn, include_path, &mut cache, &mut entries)?;
    scan_character_avatar_pngs_metadata(characters_dir, include_path, &mut entries)?;
    scan_chats_and_store_metadata(conn, include_path, &mut cache, &mut entries)?;
    scan_world_books_metadata(conn, include_path, &mut cache, &mut entries)?;
    scan_world_compiler_ir_metadata(conn, include_path, &mut cache, &mut entries)?;
    scan_presets_metadata(conn, include_path, &mut cache, &mut entries)?;

    // 4. Lightweight / handoff-accelerated domains
    for domain in &NAMED_JSON_DOMAINS {
        scan_named_json_domain_metadata(conn, domain, include_path, &mut cache, &mut entries)?;
    }
    scan_mcp_servers_metadata(conn, include_path, &mut cache, &mut entries)?;
    scan_extension_kv_metadata(conn, include_path, &mut cache, &mut entries)?;
    scan_chat_backups_metadata(conn, include_path, &mut cache, &mut entries)?;
    scan_settings_snapshots_metadata(conn, include_path, &mut cache, &mut entries)?;

    // 5. Agent Persistent States (cached via `DOMAIN_CHAT_STATE`) & Terminal Agent Runs
    scan_agent_persistent_states_metadata(conn, include_path, &mut cache, &mut entries)?;
    scan_chat_agent_runs_metadata(conn, include_path, &mut cache, &mut entries)?;

    let (updates, stats, handoff_entries, handoff_bytes) = cache.into_parts();
    Ok((entries, updates, stats, handoff_entries, handoff_bytes))
}

fn scan_settings_core_metadata(
    conn: &Connection,
    cache: &mut ProjectionScanCache,
    entries: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    let core_ts: Option<i64> = query_optional(
        conn,
        "SELECT updated_at_ms FROM settings_sections WHERE section = 'core'",
        [],
        |r| r.get(0),
        "Scan settings_section core timestamp",
    )?;
    let v1_ts: Option<i64> = query_optional(
        conn,
        "SELECT updated_at_ms FROM native_settings WHERE key = ?1",
        [SqliteSettingsRepository::GLOBAL_VARIABLES_NATIVE_KEY],
        |r| r.get(0),
        "Scan native_settings global_variables_v1 timestamp",
    )?;
    let legacy_ts: Option<i64> = query_optional(
        conn,
        "SELECT updated_at_ms FROM native_settings WHERE key = 'template_global_vars'",
        [],
        |r| r.get(0),
        "Scan native_settings template_global_vars timestamp",
    )?;
    let tt_row: Option<(String, i64)> = query_optional(
        conn,
        "SELECT raw_json, updated_at_ms FROM native_settings WHERE key = 'tauritavern'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
        "Scan native_settings tauritavern metadata",
    )?;
    let stripped_tt: Option<(String, i64)> = match tt_row {
        Some((raw, ts)) => {
            strip_device_local_tauritavern_settings(&raw)?.map(|stripped| (stripped, ts))
        }
        None => None,
    };

    if core_ts.is_none() && v1_ts.is_none() && legacy_ts.is_none() && stripped_tt.is_none() {
        return Ok(());
    }

    // Legacy transition edge case where `global_variables_v1` is absent while both `core` and
    // `template_global_vars` exist: compute directly so `modified_ms` is always 100% exact.
    if v1_ts.is_none() && legacy_ts.is_some() && core_ts.is_some() {
        if let Some((bytes, modified_ms)) = build_settings_core_record(conn)? {
            let size_bytes = bytes.len() as u64;
            cache.record_handoff_only(PATH_SETTINGS_CORE.to_owned(), bytes, modified_ms);
            entries.push(SyncProjectedEntry {
                relative_path: PATH_SETTINGS_CORE.to_owned(),
                size_bytes,
                modified_ms,
            });
        }
        return Ok(());
    }

    let (tt_hash, tt_ts) = match &stripped_tt {
        Some((stripped, ts)) => (sha256_hex(stripped.as_bytes()), *ts),
        None => (String::new(), -1),
    };
    let effective_globals_ts = v1_ts.or(legacy_ts);
    let mut expected_ts = 0i64;
    if let Some(ts) = core_ts {
        expected_ts = expected_ts.max(ts);
    }
    if let Some(ts) = effective_globals_ts {
        expected_ts = expected_ts.max(ts);
    }
    if stripped_tt.is_some() {
        expected_ts = expected_ts.max(tt_ts);
    }

    let fingerprint = format!(
        "lrec:v2:settings_core:{}:{}:{}:{}:{}",
        core_ts.unwrap_or(-1),
        v1_ts.unwrap_or(-1),
        legacy_ts.unwrap_or(-1),
        tt_ts,
        tt_hash,
    );
    if let Some(hit) = cache.lookup(PATH_SETTINGS_CORE, &fingerprint) {
        if !hit.is_omitted {
            entries.push(SyncProjectedEntry {
                relative_path: PATH_SETTINGS_CORE.to_owned(),
                size_bytes: hit.projected_size,
                modified_ms: non_negative_ms(expected_ts),
            });
        }
        return Ok(());
    }
    if let Some((bytes, modified_ms)) = build_settings_core_record(conn)? {
        let len = bytes.len() as u64;
        cache.record_computed_with_handoff(
            PATH_SETTINGS_CORE.to_owned(),
            DOMAIN_SETTINGS_CORE,
            "core".to_owned(),
            fingerprint,
            bytes,
            modified_ms,
        );
        entries.push(SyncProjectedEntry {
            relative_path: PATH_SETTINGS_CORE.to_owned(),
            size_bytes: len,
            modified_ms,
        });
    }
    Ok(())
}

fn scan_chats_and_store_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    cache: &mut ProjectionScanCache,
    entries: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    // Uses covering index `idx_chats_sync_meta` + `sync_projection_meta_cache` (auto-invalidated
    // by `chats` and `chat_messages` triggers) so warm scans avoid reading `chat_messages`
    // overflow pages across the entire chat history.
    let mut chat_stmt = conn
        .prepare(
            "SELECT id, kind, owner_key, file_name, revision, message_count, updated_at_ms
             FROM chats
             ORDER BY kind ASC, owner_key ASC, file_name ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare scan chats metadata", e))?;
    let chat_rows = chat_stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query scan chats metadata", e))?;

    for row in chat_rows {
        let (chat_id, kind, owner_key, file_name, revision, message_count, updated_at_ms) =
            row.map_err(|e| map_sqlite_error("Read scan chat metadata row", e))?;
        if file_name.is_empty() || (kind == "character" && owner_key.is_empty()) {
            continue;
        }
        let rel_path = chat_record_path(&kind, &owner_key, &file_name);
        if !include_path(&rel_path) {
            continue;
        }
        let fingerprint =
            format!("lrec:v1:chat:{chat_id}:{revision}:{message_count}:{updated_at_ms}");
        let modified_ms = non_negative_ms(updated_at_ms);
        let size_bytes = if let Some(hit) = cache.lookup(&rel_path, &fingerprint) {
            hit.projected_size
        } else {
            let Some((bytes, computed_ms)) = build_chat_record_by_id(conn, chat_id)? else {
                continue;
            };
            let len = bytes.len() as u64;
            cache.record_computed_with_handoff(
                rel_path.clone(),
                DOMAIN_CHAT,
                chat_id.to_string(),
                fingerprint,
                bytes,
                computed_ms,
            );
            len
        };
        entries.push(SyncProjectedEntry {
            relative_path: rel_path,
            size_bytes,
            modified_ms,
        });
    }

    let mut kv_stmt = conn
        .prepare(
            "SELECT scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms
             FROM chat_store_kv
             ORDER BY scope_kind ASC, owner_key ASC, owner_identity ASC, namespace ASC, entry_key ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare scan chat_store_kv metadata", e))?;
    let kv_rows = kv_stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query scan chat_store_kv metadata", e))?;

    for row in kv_rows {
        let (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms) =
            row.map_err(|e| map_sqlite_error("Read scan chat_store_kv row", e))?;
        if owner_identity.is_empty()
            || namespace.is_empty()
            || entry_key.is_empty()
            || (scope_kind == "character" && owner_key.is_empty())
        {
            continue;
        }
        let rel_path = chat_store_record_path(
            &scope_kind,
            &owner_key,
            &owner_identity,
            &namespace,
            &entry_key,
        );
        if !include_path(&rel_path) {
            continue;
        }
        let payload = LumenRecordPayload::ChatStoreKv {
            schema_version: RECORD_SCHEMA_VERSION,
            scope_kind,
            owner_key,
            owner_identity,
            namespace,
            entry_key,
            raw_json,
            updated_at_ms,
        };
        let bytes = encode_record(&payload)?;
        let size_bytes = bytes.len() as u64;
        let modified_ms = non_negative_ms(updated_at_ms);
        cache.record_handoff_only(rel_path.clone(), bytes, modified_ms);
        entries.push(SyncProjectedEntry {
            relative_path: rel_path,
            size_bytes,
            modified_ms,
        });
    }
    Ok(())
}

fn scan_presets_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    cache: &mut ProjectionScanCache,
    entries: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    // Uses covering index `idx_presets_sync_meta` so warm scans never read `raw_json` overflow pages.
    let mut meta_stmt = conn
        .prepare(
            "SELECT name, revision, sha256, updated_at_ms
             FROM presets
             WHERE preset_type = ?1
             ORDER BY name ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare scan presets metadata", e))?;
    let mut raw_stmt = conn
        .prepare("SELECT raw_json FROM presets WHERE preset_type = ?1 AND name = ?2")
        .map_err(|e| map_sqlite_error("Prepare scan preset raw fallback", e))?;

    for bucket in ALL_SYNC_PRESET_BUCKETS {
        let Some(slug) = preset_slug_for_bucket(bucket) else {
            continue;
        };
        let mut seen_names = HashSet::<String>::new();
        for type_key in bucket.all_db_keys() {
            let rows = meta_stmt
                .query_map([type_key], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                })
                .map_err(|e| map_sqlite_error("Query scan presets metadata", e))?;
            for row in rows {
                let (name, revision, sha256, updated_at_ms) =
                    row.map_err(|e| map_sqlite_error("Read scan preset metadata row", e))?;
                if let Err(error) = validate_preset_name(&name) {
                    tracing::warn!(
                        preset_type = type_key,
                        preset_name = %name,
                        "Skipped invalid preset name during LREC sync metadata scan: {error}"
                    );
                    continue;
                }
                if !seen_names.insert(name.clone()) {
                    continue;
                }
                let rel_path = preset_record_path(slug, &name);
                if !include_path(&rel_path) {
                    continue;
                }
                let fingerprint = format!(
                    "lrec:v1:preset:{slug}:{type_key}:{name}:{revision}:{sha256}:{updated_at_ms}"
                );
                let modified_ms = non_negative_ms(updated_at_ms);
                let size_bytes = if let Some(hit) = cache.lookup(&rel_path, &fingerprint) {
                    hit.projected_size
                } else {
                    let raw_json: String = raw_stmt
                        .query_row(params![type_key, &name], |r| r.get(0))
                        .map_err(|e| map_sqlite_error("Read preset raw_json on cache miss", e))?;
                    let normalized = normalize_preset_sync_json(&name, raw_json);
                    let payload = LumenRecordPayload::Preset {
                        schema_version: RECORD_SCHEMA_VERSION,
                        preset_type: slug.to_owned(),
                        name: name.clone(),
                        raw_json: normalized,
                        updated_at_ms,
                    };
                    let bytes = encode_record(&payload)?;
                    let len = bytes.len() as u64;
                    cache.record_computed_with_handoff(
                        rel_path.clone(),
                        DOMAIN_PRESET,
                        name,
                        fingerprint,
                        bytes,
                        modified_ms,
                    );
                    len
                };
                entries.push(SyncProjectedEntry {
                    relative_path: rel_path,
                    size_bytes,
                    modified_ms,
                });
            }
        }
    }
    Ok(())
}

fn scan_named_json_domain_metadata(
    conn: &Connection,
    domain: &NamedJsonDomain,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    cache: &mut ProjectionScanCache,
    entries: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    let sql = format!(
        "SELECT {}, raw_json, updated_at_ms FROM {} ORDER BY {} ASC",
        domain.key_col, domain.table, domain.key_col
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| map_sqlite_error("Prepare scan named json domain", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query scan named json domain", e))?;
    for row in rows {
        let (key, raw_json, updated_at_ms) =
            row.map_err(|e| map_sqlite_error("Read scan named json row", e))?;
        if key.is_empty() {
            continue;
        }
        let rel_path = encode_record_path(domain.prefix, &[&key]);
        if !include_path(&rel_path) {
            continue;
        }
        let payload = named_json_payload(domain, key, raw_json, updated_at_ms);
        let bytes = encode_record(&payload)?;
        let size_bytes = bytes.len() as u64;
        let modified_ms = non_negative_ms(updated_at_ms);
        cache.record_handoff_only(rel_path.clone(), bytes, modified_ms);
        entries.push(SyncProjectedEntry {
            relative_path: rel_path,
            size_bytes,
            modified_ms,
        });
    }
    Ok(())
}

fn scan_mcp_servers_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    cache: &mut ProjectionScanCache,
    entries: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, raw_json, catalog_json, updated_at_ms
             FROM mcp_servers
             ORDER BY id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare scan mcp_servers metadata", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query scan mcp_servers metadata", e))?;
    for row in rows {
        let (id, raw_json, catalog_json, updated_at_ms) =
            row.map_err(|e| map_sqlite_error("Read scan mcp_server metadata", e))?;
        if id.is_empty() {
            continue;
        }
        let rel_path = encode_record_path(PREFIX_MCP, &[&id]);
        if !include_path(&rel_path) {
            continue;
        }
        let sanitized_raw_json = sanitize_mcp_registration_headers(&raw_json);
        let payload = LumenRecordPayload::McpServer {
            schema_version: RECORD_SCHEMA_VERSION,
            id,
            raw_json: sanitized_raw_json,
            catalog_json,
            updated_at_ms,
        };
        let bytes = encode_record(&payload)?;
        let size_bytes = bytes.len() as u64;
        let modified_ms = non_negative_ms(updated_at_ms);
        cache.record_handoff_only(rel_path.clone(), bytes, modified_ms);
        entries.push(SyncProjectedEntry {
            relative_path: rel_path,
            size_bytes,
            modified_ms,
        });
    }
    Ok(())
}

fn scan_extension_kv_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    cache: &mut ProjectionScanCache,
    entries: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT namespace, table_name, entry_key, raw_json, updated_at_ms
             FROM extension_kv
             ORDER BY namespace ASC, table_name ASC, entry_key ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare scan extension_kv metadata", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query scan extension_kv metadata", e))?;
    for row in rows {
        let (namespace, table_name, entry_key, raw_json, updated_at_ms) =
            row.map_err(|e| map_sqlite_error("Read scan extension_kv metadata", e))?;
        if namespace.is_empty() || table_name.is_empty() || entry_key.is_empty() {
            continue;
        }
        let rel_path =
            encode_record_path(PREFIX_EXTENSION_KV, &[&namespace, &table_name, &entry_key]);
        if !include_path(&rel_path) {
            continue;
        }
        let payload = LumenRecordPayload::ExtensionKv {
            schema_version: RECORD_SCHEMA_VERSION,
            namespace,
            table_name,
            entry_key,
            raw_json,
            updated_at_ms,
        };
        let bytes = encode_record(&payload)?;
        let size_bytes = bytes.len() as u64;
        let modified_ms = non_negative_ms(updated_at_ms);
        cache.record_handoff_only(rel_path.clone(), bytes, modified_ms);
        entries.push(SyncProjectedEntry {
            relative_path: rel_path,
            size_bytes,
            modified_ms,
        });
    }
    Ok(())
}

fn scan_chat_backups_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    cache: &mut ProjectionScanCache,
    entries: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT file_name, backup_kind, prefix, source_name, content_sig, format,
                    byte_size, compressed_size, message_count, last_message_preview,
                    last_message_date, created_at_ms, payload
             FROM chat_backups
             ORDER BY file_name ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare scan chat_backups metadata", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, String>(9)?,
                r.get::<_, String>(10)?,
                r.get::<_, i64>(11)?,
                r.get::<_, Vec<u8>>(12)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query scan chat_backups metadata", e))?;
    for row in rows {
        let (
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
            payload_bytes,
        ) = row.map_err(|e| map_sqlite_error("Read scan chat_backup metadata", e))?;
        if file_name.is_empty() {
            continue;
        }
        let rel_path = encode_record_path(PREFIX_CHAT_BACKUPS, &[&file_name]);
        if !include_path(&rel_path) {
            continue;
        }
        let payload = LumenRecordPayload::ChatBackup {
            schema_version: RECORD_SCHEMA_VERSION,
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
            payload_base64: URL_SAFE_NO_PAD.encode(&payload_bytes),
        };
        let bytes = encode_record(&payload)?;
        let size_bytes = bytes.len() as u64;
        let modified_ms = non_negative_ms(created_at_ms);
        cache.record_handoff_only(rel_path.clone(), bytes, modified_ms);
        entries.push(SyncProjectedEntry {
            relative_path: rel_path,
            size_bytes,
            modified_ms,
        });
    }
    Ok(())
}

fn scan_settings_snapshots_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    cache: &mut ProjectionScanCache,
    entries: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, created_at_ms, raw_json
             FROM settings_snapshots
             ORDER BY id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare scan settings_snapshots metadata", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query scan settings_snapshots metadata", e))?;
    for row in rows {
        let (id, created_at_ms, raw_json) =
            row.map_err(|e| map_sqlite_error("Read scan settings_snapshot metadata", e))?;
        if id.is_empty() {
            continue;
        }
        let rel_path = encode_record_path(PREFIX_SETTINGS_SNAPSHOTS, &[&id]);
        if !include_path(&rel_path) {
            continue;
        }
        let payload = LumenRecordPayload::SettingsSnapshot {
            schema_version: RECORD_SCHEMA_VERSION,
            id,
            created_at_ms,
            raw_json,
        };
        let bytes = encode_record(&payload)?;
        let size_bytes = bytes.len() as u64;
        let modified_ms = non_negative_ms(created_at_ms);
        cache.record_handoff_only(rel_path.clone(), bytes, modified_ms);
        entries.push(SyncProjectedEntry {
            relative_path: rel_path,
            size_bytes,
            modified_ms,
        });
    }
    Ok(())
}

// =========================================================================
// Single-file on-demand read (`read_projected_file_conn`)
// =========================================================================

pub(super) fn read_projected_file_conn(
    conn: &Connection,
    characters_dir: Option<&Path>,
    relative_path: &str,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    let Some(target) = parse_sync_target(relative_path) else {
        if is_reserved_lumen_records_path(relative_path) {
            return Err(DomainError::InvalidData(format!(
                "Invalid virtual record path: {relative_path}"
            )));
        }
        return Ok(None);
    };
    match target {
        SyncTarget::SettingsCore => Ok(build_settings_core_record(conn)?.map(
            |(bytes, modified_ms)| SyncProjectedFile {
                relative_path: relative_path.to_owned(),
                bytes,
                modified_ms,
            },
        )),
        SyncTarget::SettingsAppearance => Ok(build_settings_appearance_record(conn)?.map(
            |(bytes, modified_ms)| SyncProjectedFile {
                relative_path: relative_path.to_owned(),
                bytes,
                modified_ms,
            },
        )),
        SyncTarget::SettingsSection(section) => Ok(build_simple_settings_section_record(
            conn, section,
        )?
        .map(|(bytes, modified_ms)| SyncProjectedFile {
            relative_path: relative_path.to_owned(),
            bytes,
            modified_ms,
        })),
        SyncTarget::SecretsApiKeys => Ok(build_secrets_record(conn)?.map(
            |(bytes, modified_ms)| SyncProjectedFile {
                relative_path: relative_path.to_owned(),
                bytes,
                modified_ms,
            },
        )),
        SyncTarget::McpServerHeaders { id } => {
            let Some((raw_json, updated_at_ms, headers_updated_at_ms)) = query_optional(
                conn,
                "SELECT raw_json, updated_at_ms, headers_updated_at_ms FROM mcp_servers WHERE id = ?1",
                [&id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
                "Read projected mcp_server_headers",
            )?
            else {
                return Ok(None);
            };
            Ok(build_mcp_server_headers_record(
                id,
                &raw_json,
                updated_at_ms,
                headers_updated_at_ms,
            )?
            .map(|(bytes, modified_ms)| SyncProjectedFile {
                relative_path: relative_path.to_owned(),
                bytes,
                modified_ms,
            }))
        }
        SyncTarget::Character { avatar } => read_character_file(conn, &avatar),
        SyncTarget::CharacterAvatarPng { file_name, .. } => {
            read_character_avatar_png_file(characters_dir, &file_name)
        }
        SyncTarget::Chat {
            kind,
            owner_key,
            file_name,
        } => {
            let Some(chat_id) = query_optional(
                conn,
                "SELECT id FROM chats WHERE kind = ?1 AND owner_key = ?2 AND file_name = ?3",
                params![kind, owner_key, file_name],
                |r| r.get::<_, i64>(0),
                "Read projected chat id",
            )?
            else {
                return Ok(None);
            };
            Ok(
                build_chat_record_by_id(conn, chat_id)?.map(|(bytes, modified_ms)| {
                    SyncProjectedFile {
                        relative_path: relative_path.to_owned(),
                        bytes,
                        modified_ms,
                    }
                }),
            )
        }
        SyncTarget::ChatStore {
            scope_kind,
            owner_key,
            owner_identity,
            namespace,
            entry_key,
        } => {
            let Some((raw_json, updated_at_ms)) = query_optional(
                conn,
                "SELECT raw_json, updated_at_ms
                 FROM chat_store_kv
                 WHERE scope_kind = ?1 AND owner_key = ?2 AND owner_identity = ?3
                   AND namespace = ?4 AND entry_key = ?5",
                params![scope_kind, owner_key, owner_identity, namespace, entry_key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                "Read projected chat_store_kv",
            )?
            else {
                return Ok(None);
            };
            let payload = LumenRecordPayload::ChatStoreKv {
                schema_version: RECORD_SCHEMA_VERSION,
                scope_kind: scope_kind.to_owned(),
                owner_key,
                owner_identity,
                namespace,
                entry_key,
                raw_json,
                updated_at_ms,
            };
            Ok(Some(SyncProjectedFile {
                relative_path: relative_path.to_owned(),
                bytes: encode_record(&payload)?,
                modified_ms: non_negative_ms(updated_at_ms),
            }))
        }
        SyncTarget::WorldBook { book_name } => read_world_book_file(conn, &book_name),
        SyncTarget::WorldCompilerIr { book_name } => read_world_compiler_ir_file(conn, &book_name),
        SyncTarget::Preset { slug, bucket, name } => {
            read_preset_file(conn, relative_path, slug, bucket, &name)
        }
        SyncTarget::NamedJson { domain, key } => {
            let sql = format!(
                "SELECT raw_json, updated_at_ms FROM {} WHERE {} = ?1",
                domain.table, domain.key_col
            );
            let Some((raw_json, updated_at_ms)) = query_optional(
                conn,
                &sql,
                [&key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                &format!("Read projected {}", domain.label),
            )?
            else {
                return Ok(None);
            };
            let payload = named_json_payload(domain, key, raw_json, updated_at_ms);
            Ok(Some(SyncProjectedFile {
                relative_path: relative_path.to_owned(),
                bytes: encode_record(&payload)?,
                modified_ms: non_negative_ms(updated_at_ms),
            }))
        }
        SyncTarget::McpServer { id } => {
            let Some((raw_json, catalog_json, updated_at_ms)) = query_optional(
                conn,
                "SELECT raw_json, catalog_json, updated_at_ms FROM mcp_servers WHERE id = ?1",
                [&id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
                "Read projected mcp_server",
            )?
            else {
                return Ok(None);
            };
            let sanitized_raw_json = sanitize_mcp_registration_headers(&raw_json);
            let payload = LumenRecordPayload::McpServer {
                schema_version: RECORD_SCHEMA_VERSION,
                id,
                raw_json: sanitized_raw_json,
                catalog_json,
                updated_at_ms,
            };
            Ok(Some(SyncProjectedFile {
                relative_path: relative_path.to_owned(),
                bytes: encode_record(&payload)?,
                modified_ms: non_negative_ms(updated_at_ms),
            }))
        }
        SyncTarget::ExtensionKv {
            namespace,
            table_name,
            entry_key,
        } => {
            let Some((raw_json, updated_at_ms)) = query_optional(
                conn,
                "SELECT raw_json, updated_at_ms
                 FROM extension_kv
                 WHERE namespace = ?1 AND table_name = ?2 AND entry_key = ?3",
                params![namespace, table_name, entry_key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                "Read projected extension_kv",
            )?
            else {
                return Ok(None);
            };
            let payload = LumenRecordPayload::ExtensionKv {
                schema_version: RECORD_SCHEMA_VERSION,
                namespace,
                table_name,
                entry_key,
                raw_json,
                updated_at_ms,
            };
            Ok(Some(SyncProjectedFile {
                relative_path: relative_path.to_owned(),
                bytes: encode_record(&payload)?,
                modified_ms: non_negative_ms(updated_at_ms),
            }))
        }
        SyncTarget::ChatBackup { file_name } => {
            let Some((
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
                payload_bytes,
            )) = query_optional(
                conn,
                "SELECT backup_kind, prefix, source_name, content_sig, format,
                        byte_size, compressed_size, message_count, last_message_preview,
                        last_message_date, created_at_ms, payload
                 FROM chat_backups
                 WHERE file_name = ?1",
                [&file_name],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, String>(9)?,
                        r.get::<_, i64>(10)?,
                        r.get::<_, Vec<u8>>(11)?,
                    ))
                },
                "Read projected chat_backup",
            )?
            else {
                return Ok(None);
            };
            let payload = LumenRecordPayload::ChatBackup {
                schema_version: RECORD_SCHEMA_VERSION,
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
                payload_base64: URL_SAFE_NO_PAD.encode(&payload_bytes),
            };
            Ok(Some(SyncProjectedFile {
                relative_path: relative_path.to_owned(),
                bytes: encode_record(&payload)?,
                modified_ms: non_negative_ms(created_at_ms),
            }))
        }
        SyncTarget::SettingsSnapshot { id } => {
            let Some((created_at_ms, raw_json)) = query_optional(
                conn,
                "SELECT created_at_ms, raw_json FROM settings_snapshots WHERE id = ?1",
                [&id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
                "Read projected settings_snapshot",
            )?
            else {
                return Ok(None);
            };
            let payload = LumenRecordPayload::SettingsSnapshot {
                schema_version: RECORD_SCHEMA_VERSION,
                id,
                created_at_ms,
                raw_json,
            };
            Ok(Some(SyncProjectedFile {
                relative_path: relative_path.to_owned(),
                bytes: encode_record(&payload)?,
                modified_ms: non_negative_ms(created_at_ms),
            }))
        }
        SyncTarget::AgentPersistentState {
            workspace_key,
            state_id,
        } => read_agent_persistent_state_file(conn, &workspace_key, &state_id),
        SyncTarget::AgentRunJournal {
            workspace_key,
            run_id,
        } => read_agent_run_journal_file(conn, &workspace_key, &run_id),
        SyncTarget::AgentRunContext {
            workspace_key,
            run_id,
        } => read_agent_run_context_file(conn, &workspace_key, &run_id),
        SyncTarget::AgentRunTasks {
            workspace_key,
            run_id,
        } => read_agent_run_tasks_file(conn, &workspace_key, &run_id),
        SyncTarget::AgentRunCheckpoint {
            workspace_key,
            run_id,
        } => read_agent_run_checkpoint_file(conn, &workspace_key, &run_id),
    }
}

fn read_preset_file(
    conn: &Connection,
    relative_path: &str,
    slug: &str,
    bucket: &SyncPresetBucket,
    name: &str,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    if validate_preset_name(name).is_err() {
        return Ok(None);
    }
    for type_key in bucket.all_db_keys() {
        if let Some((raw_json, updated_at_ms)) = query_optional(
            conn,
            "SELECT raw_json, updated_at_ms FROM presets WHERE preset_type = ?1 AND name = ?2",
            params![type_key, name],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            "Read projected preset",
        )? {
            let normalized = normalize_preset_sync_json(name, raw_json);
            let payload = LumenRecordPayload::Preset {
                schema_version: RECORD_SCHEMA_VERSION,
                preset_type: slug.to_owned(),
                name: name.to_owned(),
                raw_json: normalized,
                updated_at_ms,
            };
            return Ok(Some(SyncProjectedFile {
                relative_path: relative_path.to_owned(),
                bytes: encode_record(&payload)?,
                modified_ms: non_negative_ms(updated_at_ms),
            }));
        }
    }
    Ok(None)
}
