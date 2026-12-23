use std::collections::{HashMap, HashSet};
use std::path::Path;

use tt_adapter_storage_core::sqlite::rusqlite::{Connection, Params, params};
use tt_adapter_storage_core::sqlite::{map_sqlite_error, query_optional};
use tt_adapter_storage_core::{
    ALL_SYNC_PRESET_BUCKETS, SqliteSettingsRepository, SyncPresetBucket, validate_preset_name,
};
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_ports::sync::{SyncProjectedEntry, SyncProjectedFile};

use super::agent::{
    project_agent_persistent_state_manifests, project_chat_agent_runs, project_chat_state_versions,
    read_agent_persistent_state_manifest_file, read_agent_run_file, read_agent_run_index_file,
    read_chat_state_version_file, scan_agent_persistent_state_manifests_metadata,
    scan_chat_agent_runs_metadata, scan_chat_state_versions_metadata,
};
use super::characters::{project_characters, read_character_file, scan_characters_metadata};
use super::meta_cache::{
    DOMAIN_CHAT, DOMAIN_PRESET, DOMAIN_SETTINGS_CORE, ProjectionCacheUpdate, ProjectionScanCache,
    ProjectionScanStats, SessionHandoffEntry,
};
use super::non_negative_ms;
use super::targets::{
    MCP_LEGACY_SYNC_PREFIX, MCP_ZERO_FORK_SYNC_PREFIX, NAMED_JSON_TABLES, NATIVE_SETTINGS,
    NamedJsonTable, SETTINGS_SECTIONS, SyncTarget, parse_sync_target,
};
use super::world_info::{
    project_world_books, project_world_info_l1_overlays, read_world_book_file,
    read_world_info_l1_overlay_file, scan_world_books_metadata,
    scan_world_info_l1_overlays_metadata,
};

/// Keeps valid/omitted/blank-name preset payloads byte-identical so manifests stay
/// stable, while normalizing a conflicting non-empty embedded `"name"` field to match
/// the logical row name so receiving peers do not roll back the entire sync commit.
fn normalize_preset_sync_bytes(logical_name: &str, raw_json: String) -> Vec<u8> {
    let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(&raw_json) else {
        return raw_json.into_bytes();
    };
    let Some(map) = parsed.as_object_mut() else {
        return raw_json.into_bytes();
    };
    let conflicts = map
        .get("name")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|body_name| !body_name.trim().is_empty() && body_name != logical_name);
    if !conflicts {
        return raw_json.into_bytes();
    }
    map.insert(
        "name".to_owned(),
        serde_json::Value::String(logical_name.to_owned()),
    );
    serde_json::to_vec_pretty(&parsed).unwrap_or_else(|_| raw_json.into_bytes())
}

fn push_meta_if_included(
    entries: &mut Vec<SyncProjectedEntry>,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    relative_path: String,
    size_bytes: i64,
    modified_ms: i64,
) {
    if include_path(&relative_path) {
        entries.push(SyncProjectedEntry {
            relative_path,
            size_bytes: size_bytes.max(0) as u64,
            modified_ms: non_negative_ms(modified_ms),
        });
    }
}

fn any_agent_runs_included(include_path: &(dyn Fn(&str) -> bool + Sync)) -> bool {
    include_path("_tauritavern/agent-workspaces/chats/_w/runs/_r/run.json")
        || include_path("_tauritavern/agent-workspaces/chats/_w/runs/_r/events.jsonl")
        || include_path("_tauritavern/agent-workspaces/chats/_w/runs/_r/input/prompt_snapshot.json")
        || include_path("_tauritavern/agent-workspaces/chats/_w/runs/_r/invocations/_i.json")
        || include_path("_tauritavern/agent-workspaces/chats/_w/runs/_r/tasks/_t.json")
        || include_path("_tauritavern/agent-workspaces/chats/_w/runs/_r/checkpoints/latest.json")
        || include_path("_tauritavern/agent-workspaces/index/runs/_r.json")
}

pub(super) fn push_if_included(
    files: &mut Vec<SyncProjectedFile>,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    relative_path: String,
    bytes: Vec<u8>,
    modified_ms: i64,
) {
    if include_path(&relative_path) {
        files.push(SyncProjectedFile {
            relative_path,
            bytes,
            modified_ms: non_negative_ms(modified_ms),
        });
    }
}

pub(super) fn project_selected_conn(
    conn: &Connection,
    characters_dir: Option<&Path>,
    include_path: &(dyn Fn(&str) -> bool + Sync),
) -> Result<Vec<SyncProjectedFile>, DomainError> {
    let mut files = Vec::<SyncProjectedFile>::new();

    // 1. Settings sections (each section independently selectable per Sync.md)
    for (section, rel) in SETTINGS_SECTIONS {
        let path = format!("default-user/{rel}");
        if section == "core" {
            if include_path(&path)
                && let Some((bytes, updated_at_ms)) = project_core_settings_for_sync(conn)?
            {
                files.push(SyncProjectedFile {
                    relative_path: path,
                    bytes,
                    modified_ms: non_negative_ms(updated_at_ms),
                });
            }
            continue;
        }
        project_single_json(
            conn,
            "SELECT raw_json, updated_at_ms FROM settings_sections WHERE section = ?1",
            [section],
            &path,
            "Project settings_section",
            include_path,
            &mut files,
        )?;
    }

    // 2. Native settings
    for (key, full_rel) in NATIVE_SETTINGS {
        project_single_json(
            conn,
            "SELECT raw_json, updated_at_ms FROM native_settings WHERE key = ?1",
            [key],
            full_rel,
            "Project native_settings",
            include_path,
            &mut files,
        )?;
    }

    // 3. Secrets — strictly opt-in; never queried unless explicitly included
    project_single_json(
        conn,
        "SELECT raw_json, updated_at_ms FROM secrets WHERE id = 1",
        [],
        "default-user/secrets.json",
        "Project secrets",
        include_path,
        &mut files,
    )?;

    // 4. Characters (SQLite metadata projected onto disk avatar PNGs),
    //    Character & Group Chats + per-chat `.tauritavern` KV
    project_characters(conn, characters_dir, include_path, &mut files)?;
    project_chats_and_store(conn, include_path, &mut files)?;

    // 5. Worlds (losslessly reconstructed from `world_books` + `world_entries` plus
    // optional `.tauritavern/<book>.l1.json` sidecars for manual/LLM L1 cards),
    // SQLite v8 Presets, Groups, Themes, QuickReplies, Agent Profiles, LLM Connections
    project_world_books(conn, include_path, &mut files)?;
    project_world_info_l1_overlays(conn, include_path, &mut files)?;
    project_presets(conn, include_path, &mut files)?;
    for table in &NAMED_JSON_TABLES {
        project_named_json_table(conn, table, include_path, &mut files)?;
    }

    // 6. Chat Backups & Settings Snapshots
    project_chat_backups(conn, include_path, &mut files)?;
    project_settings_snapshots(conn, include_path, &mut files)?;

    // 7. MCP servers & Extension KV
    project_mcp_servers(conn, include_path, &mut files)?;
    project_extension_kv(conn, include_path, &mut files)?;

    // 8. Chat-scoped Agent runs (session runs stay local per Sync.md)
    if any_agent_runs_included(include_path) {
        project_chat_agent_runs(conn, include_path, &mut files)?;
    }

    // 9. Chat-scoped Agent persistent state manifests & branch state versions
    if include_path("_tauritavern/agent-workspaces/chats/_w/persistent-states/_s/manifest.json") {
        project_agent_persistent_state_manifests(conn, include_path, &mut files)?;
    }
    if include_path("_tauritavern/agent-workspaces/chats/_w/persistent-states/_s/state.json") {
        project_chat_state_versions(conn, include_path, &mut files)?;
    }

    Ok(files)
}

/// Projects `default-user/settings.json` (`core` section) merged with the authoritative
/// global variables (following the unified 3-tier precedence across `global_variables_v1`,
/// legacy `settings_sections.core`, and `template_global_vars`) so `ttsync-server 2.6.0`
/// sees the exact SillyTavern `settings.json` wire format without protocol changes.
fn project_core_settings_for_sync(
    conn: &Connection,
) -> Result<Option<(Vec<u8>, i64)>, DomainError> {
    let core_row = query_optional(
        conn,
        "SELECT raw_json, updated_at_ms FROM settings_sections WHERE section = 'core'",
        [],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        "Project settings_section core",
    )?;
    let authoritative_globals =
        SqliteSettingsRepository::read_authoritative_global_variables_on_conn(conn)?;
    match (core_row, authoritative_globals) {
        (None, None) => Ok(None),
        (Some((raw, updated_at_ms)), None) => Ok(Some((raw.into_bytes(), updated_at_ms))),
        (None, Some((globals, globals_ts))) => {
            let mut doc = JsonDocument::default();
            SqliteSettingsRepository::merge_global_variables_into_doc(&mut doc, &globals)?;
            Ok(Some((doc.to_vec(), globals_ts)))
        }
        (Some((raw, core_ts)), Some((globals, globals_ts))) => {
            let mut doc = JsonDocument::parse(raw.as_bytes()).map_err(|e| {
                DomainError::InvalidData(format!("Invalid settings core JSON: {e}"))
            })?;
            SqliteSettingsRepository::merge_global_variables_into_doc(&mut doc, &globals)?;
            Ok(Some((doc.to_vec(), core_ts.max(globals_ts))))
        }
    }
}

fn project_single_json(
    conn: &Connection,
    sql: &str,
    params: impl Params,
    relative_path: &str,
    context: &str,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    if !include_path(relative_path) {
        return Ok(());
    }
    if let Some((raw, updated_at_ms)) = query_optional(
        conn,
        sql,
        params,
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        context,
    )? {
        files.push(SyncProjectedFile {
            relative_path: relative_path.to_owned(),
            bytes: raw.into_bytes(),
            modified_ms: non_negative_ms(updated_at_ms),
        });
    }
    Ok(())
}

fn project_named_json_table(
    conn: &Connection,
    table: &NamedJsonTable,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let probe = format!("{}/_probe.json", table.dir);
    if !include_path(&probe) {
        return Ok(());
    }
    let sql = format!(
        "SELECT {}, raw_json, updated_at_ms FROM {} ORDER BY {} ASC",
        table.key_col, table.table, table.key_col
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| map_sqlite_error("Prepare project named json table", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query project named json table", e))?;
    for row in rows {
        let (key, raw, updated_at_ms) =
            row.map_err(|e| map_sqlite_error("Read project named json row", e))?;
        push_if_included(
            files,
            include_path,
            format!("{}/{key}.json", table.dir),
            raw.into_bytes(),
            updated_at_ms,
        );
    }
    Ok(())
}

fn project_presets(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let selected_buckets: Vec<&'static SyncPresetBucket> = ALL_SYNC_PRESET_BUCKETS
        .iter()
        .filter(|bucket| {
            let probe = format!("default-user/{}/_probe.json", bucket.dir_name);
            include_path(&probe)
        })
        .collect();
    if selected_buckets.is_empty() {
        return Ok(());
    }

    let mut stmt = conn
        .prepare(
            "SELECT name, raw_json, updated_at_ms
             FROM presets
             WHERE preset_type = ?1
             ORDER BY name ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project presets", e))?;

    for bucket in selected_buckets {
        let dir = bucket.dir_name;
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
                        "Skipped invalid preset name during sync projection: {error}"
                    );
                    continue;
                }
                if !seen_names.insert(name.clone()) {
                    continue;
                }
                let bytes = normalize_preset_sync_bytes(&name, raw_json);
                push_if_included(
                    files,
                    include_path,
                    format!("default-user/{dir}/{name}.json"),
                    bytes,
                    updated_at_ms,
                );
            }
        }
    }
    Ok(())
}

fn project_chats_and_store(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let include_char_chats = include_path("default-user/chats/_probe/_probe.jsonl");
    let include_group_chats = include_path("default-user/group chats/_probe.jsonl");
    if !include_char_chats && !include_group_chats {
        return Ok(());
    }

    let mut chat_stmt = conn
        .prepare(
            "SELECT id, kind, owner_key, file_name, header_raw, updated_at_ms
             FROM chats
             ORDER BY kind ASC, owner_key ASC, file_name ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project chats", e))?;
    let mut msg_stmt = conn
        .prepare("SELECT raw_json FROM chat_messages WHERE chat_id = ?1 ORDER BY msg_idx ASC")
        .map_err(|e| map_sqlite_error("Prepare project chat_messages", e))?;
    let chat_rows = chat_stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query project chats", e))?;

    for row in chat_rows {
        let (chat_id, kind, owner_key, file_name, header_raw, updated_at_ms) =
            row.map_err(|e| map_sqlite_error("Read project chat row", e))?;
        let jsonl_name = if file_name.ends_with(".jsonl") {
            file_name
        } else {
            format!("{file_name}.jsonl")
        };
        let rel_path = if kind == "group" {
            format!("default-user/group chats/{jsonl_name}")
        } else {
            format!("default-user/chats/{owner_key}/{jsonl_name}")
        };
        if !include_path(&rel_path) {
            continue;
        }
        let mut out = String::with_capacity(header_raw.len() + 256);
        out.push_str(&header_raw);
        out.push('\n');
        let msgs = msg_stmt
            .query_map([chat_id], |r| r.get::<_, String>(0))
            .map_err(|e| map_sqlite_error("Query project chat_messages", e))?;
        for msg in msgs {
            let raw = msg.map_err(|e| map_sqlite_error("Read project chat_message", e))?;
            out.push_str(&raw);
            out.push('\n');
        }
        files.push(SyncProjectedFile {
            relative_path: rel_path,
            bytes: out.into_bytes(),
            modified_ms: non_negative_ms(updated_at_ms),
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
        let (scope_kind, owner_key, owner_identity, namespace, entry_key, raw, mtime) =
            row.map_err(|e| map_sqlite_error("Read project chat_store_kv", e))?;
        let rel_path = if scope_kind == "group" {
            format!(
                "default-user/group chats/.tauritavern/{owner_identity}/{namespace}/{entry_key}.json"
            )
        } else {
            format!(
                "default-user/chats/{owner_key}/.tauritavern/{owner_identity}/{namespace}/{entry_key}.json"
            )
        };
        push_if_included(files, include_path, rel_path, raw.into_bytes(), mtime);
    }

    Ok(())
}

fn project_chat_backups(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    if !include_path("default-user/backups/chat_probe.jsonl.zst") {
        return Ok(());
    }
    let mut stmt = conn
        .prepare(
            "SELECT file_name, format, created_at_ms, payload
             FROM chat_backups ORDER BY file_name ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project chat_backups", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Vec<u8>>(3)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query project chat_backups", e))?;
    for row in rows {
        let (file_name, format, created_at_ms, payload) =
            row.map_err(|e| map_sqlite_error("Read project chat_backup", e))?;
        let rel_path = if format == "zstd" && !file_name.ends_with(".zst") {
            format!("default-user/backups/{file_name}.zst")
        } else {
            format!("default-user/backups/{file_name}")
        };
        push_if_included(files, include_path, rel_path, payload, created_at_ms);
    }
    Ok(())
}

fn project_settings_snapshots(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    if !include_path("default-user/backups/settings_probe.json")
        && !include_path("default-user/snapshots/probe.json")
    {
        return Ok(());
    }
    let mut stmt = conn
        .prepare(
            "SELECT id, created_at_ms, raw_json
             FROM settings_snapshots ORDER BY id ASC",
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
        let (id, created_at_ms, raw) =
            row.map_err(|e| map_sqlite_error("Read project settings_snapshot", e))?;
        let rel_path = if id.starts_with("settings_") && id.ends_with(".json") {
            format!("default-user/backups/{id}")
        } else if id.ends_with(".json") {
            format!("default-user/snapshots/{id}")
        } else {
            format!("default-user/snapshots/{id}.json")
        };
        push_if_included(
            files,
            include_path,
            rel_path,
            raw.into_bytes(),
            created_at_ms,
        );
    }
    Ok(())
}

fn resolve_mcp_sync_prefix(include_path: &(dyn Fn(&str) -> bool + Sync)) -> Option<&'static str> {
    if include_path(&format!(
        "{MCP_ZERO_FORK_SYNC_PREFIX}/registrations/_probe.json"
    )) || include_path(&format!("{MCP_ZERO_FORK_SYNC_PREFIX}/catalogs/_probe.json"))
    {
        Some(MCP_ZERO_FORK_SYNC_PREFIX)
    } else if include_path(&format!(
        "{MCP_LEGACY_SYNC_PREFIX}/registrations/_probe.json"
    )) || include_path(&format!("{MCP_LEGACY_SYNC_PREFIX}/catalogs/_probe.json"))
    {
        Some(MCP_LEGACY_SYNC_PREFIX)
    } else {
        None
    }
}

fn project_mcp_servers(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let Some(mcp_prefix) = resolve_mcp_sync_prefix(include_path) else {
        return Ok(());
    };
    let mut stmt = conn
        .prepare(
            "SELECT id, raw_json, catalog_json, updated_at_ms
             FROM mcp_servers ORDER BY id ASC",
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
        let (id, raw, catalog, mtime) =
            row.map_err(|e| map_sqlite_error("Read project mcp_server", e))?;
        push_if_included(
            files,
            include_path,
            format!("{mcp_prefix}/registrations/{id}.json"),
            raw.into_bytes(),
            mtime,
        );
        if let Some(cat) = catalog {
            push_if_included(
                files,
                include_path,
                format!("{mcp_prefix}/catalogs/{id}.json"),
                cat.into_bytes(),
                mtime,
            );
        }
    }
    Ok(())
}

fn project_extension_kv(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    if !include_path("_tauritavern/extension-store/_ns/kv/_tbl/_k.json") {
        return Ok(());
    }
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
        let (ns, tbl, key, raw, mtime) =
            row.map_err(|e| map_sqlite_error("Read project extension_kv", e))?;
        push_if_included(
            files,
            include_path,
            format!("_tauritavern/extension-store/{ns}/kv/{tbl}/{key}.json"),
            raw.into_bytes(),
            mtime,
        );
    }
    Ok(())
}

/// Lightweight manifest metadata scan for SQLite-owned sync paths. Uses SQLite-side
/// `LENGTH(CAST(... AS BLOB))`, single aggregate queries, AND the trigger-invalidated /
/// fingerprint-verified `sync_projection_meta_cache` so steady-state Sync `Scanning` avoids
/// double full-payload serialization across worlds, presets, chat states, and characters.
pub(super) type MetadataScanOutput = (
    Vec<SyncProjectedEntry>,
    Vec<ProjectionCacheUpdate>,
    ProjectionScanStats,
    HashMap<String, SessionHandoffEntry>,
    usize,
);

pub(super) fn scan_selected_metadata_conn(
    conn: &Connection,
    characters_dir: Option<&Path>,
    include_path: &(dyn Fn(&str) -> bool + Sync),
) -> Result<MetadataScanOutput, DomainError> {
    let mut entries = Vec::<SyncProjectedEntry>::new();
    let mut cache = ProjectionScanCache::load(conn)?;

    for (section, rel) in SETTINGS_SECTIONS {
        let path = format!("default-user/{rel}");
        if section == "core" {
            if include_path(&path) {
                scan_core_settings_metadata(conn, &path, &mut cache, &mut entries)?;
            }
            continue;
        }
        scan_single_json_meta(
            conn,
            "SELECT LENGTH(CAST(raw_json AS BLOB)), updated_at_ms FROM settings_sections WHERE section = ?1",
            [section],
            &path,
            "Scan settings_section metadata",
            include_path,
            &mut entries,
        )?;
    }

    for (key, full_rel) in NATIVE_SETTINGS {
        scan_single_json_meta(
            conn,
            "SELECT LENGTH(CAST(raw_json AS BLOB)), updated_at_ms FROM native_settings WHERE key = ?1",
            [key],
            full_rel,
            "Scan native_settings metadata",
            include_path,
            &mut entries,
        )?;
    }

    scan_single_json_meta(
        conn,
        "SELECT LENGTH(CAST(raw_json AS BLOB)), updated_at_ms FROM secrets WHERE id = 1",
        [],
        "default-user/secrets.json",
        "Scan secrets metadata",
        include_path,
        &mut entries,
    )?;

    scan_characters_metadata(conn, characters_dir, include_path, &mut cache, &mut entries)?;
    scan_chats_and_store_metadata(conn, include_path, &mut cache, &mut entries)?;
    scan_world_books_metadata(conn, include_path, &mut cache, &mut entries)?;
    scan_world_info_l1_overlays_metadata(conn, include_path, &mut cache, &mut entries)?;
    scan_presets_metadata(conn, include_path, &mut cache, &mut entries)?;
    for table in &NAMED_JSON_TABLES {
        scan_named_json_table_metadata(conn, table, include_path, &mut entries)?;
    }
    scan_chat_backups_metadata(conn, include_path, &mut entries)?;
    scan_settings_snapshots_metadata(conn, include_path, &mut entries)?;
    scan_mcp_servers_metadata(conn, include_path, &mut entries)?;
    scan_extension_kv_metadata(conn, include_path, &mut entries)?;

    if any_agent_runs_included(include_path) {
        scan_chat_agent_runs_metadata(conn, include_path, &mut entries)?;
    }
    if include_path("_tauritavern/agent-workspaces/chats/_w/persistent-states/_s/manifest.json") {
        scan_agent_persistent_state_manifests_metadata(conn, include_path, &mut entries)?;
    }
    if include_path("_tauritavern/agent-workspaces/chats/_w/persistent-states/_s/state.json") {
        scan_chat_state_versions_metadata(conn, include_path, &mut cache, &mut entries)?;
    }

    let (updates, stats, handoff_entries, handoff_bytes) = cache.into_parts();
    Ok((entries, updates, stats, handoff_entries, handoff_bytes))
}

/// Scans `default-user/settings.json` (`core` section + authoritative globals) through
/// `sync_projection_meta_cache` so warm scans avoid parsing and re-serializing multi-megabyte
/// `settings_sections.core` JSON just to measure byte length. SQLite triggers on
/// `settings_sections` (`section = 'core'`) and `native_settings` (`global_variables_v1`,
/// `template_global_vars`) invalidate the cache row on any mutation.
fn scan_core_settings_metadata(
    conn: &Connection,
    relative_path: &str,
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
        "SELECT updated_at_ms FROM native_settings WHERE key = 'global_variables_v1'",
        [],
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
    if core_ts.is_none() && v1_ts.is_none() && legacy_ts.is_none() {
        return Ok(());
    }
    // When `global_variables_v1` is absent while both `core` and legacy `template_global_vars`
    // exist, `read_authoritative_global_variables_on_conn`'s timestamp depends on whether
    // `core`'s embedded `extension_settings.variables.global` map is non-empty; compute directly
    // in that rare legacy transition state so `modified_ms` is always 100% exact.
    if v1_ts.is_none() && legacy_ts.is_some() && core_ts.is_some() {
        if let Some((bytes, updated_at_ms)) = project_core_settings_for_sync(conn)? {
            entries.push(SyncProjectedEntry {
                relative_path: relative_path.to_owned(),
                size_bytes: bytes.len() as u64,
                modified_ms: non_negative_ms(updated_at_ms),
            });
        }
        return Ok(());
    }
    let effective_globals_ts = v1_ts.or(legacy_ts);
    let expected_ts = match (core_ts, effective_globals_ts) {
        (Some(a), Some(b)) => a.max(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return Ok(()),
    };
    let fingerprint = format!(
        "settings_core:v1:{}:{}:{}",
        core_ts.map_or(-1, |v| v),
        v1_ts.map_or(-1, |v| v),
        legacy_ts.map_or(-1, |v| v)
    );
    if let Some(hit) = cache.lookup(relative_path, &fingerprint) {
        if !hit.is_omitted {
            entries.push(SyncProjectedEntry {
                relative_path: relative_path.to_owned(),
                size_bytes: hit.projected_size,
                modified_ms: non_negative_ms(expected_ts),
            });
        }
        return Ok(());
    }
    if let Some((bytes, updated_at_ms)) = project_core_settings_for_sync(conn)? {
        let len = bytes.len() as u64;
        let modified_ms = non_negative_ms(updated_at_ms);
        cache.record_computed_with_handoff(
            relative_path.to_owned(),
            DOMAIN_SETTINGS_CORE,
            "core".to_owned(),
            fingerprint,
            bytes,
            modified_ms,
            None,
        );
        entries.push(SyncProjectedEntry {
            relative_path: relative_path.to_owned(),
            size_bytes: len,
            modified_ms,
        });
    } else {
        cache.record_omitted(
            relative_path.to_owned(),
            DOMAIN_SETTINGS_CORE,
            "core".to_owned(),
            fingerprint,
        );
    }
    Ok(())
}

fn scan_single_json_meta(
    conn: &Connection,
    sql: &str,
    params: impl Params,
    relative_path: &str,
    context: &str,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    entries: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    if !include_path(relative_path) {
        return Ok(());
    }
    if let Some((size_bytes, updated_at_ms)) = query_optional(
        conn,
        sql,
        params,
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        context,
    )? {
        entries.push(SyncProjectedEntry {
            relative_path: relative_path.to_owned(),
            size_bytes: size_bytes.max(0) as u64,
            modified_ms: non_negative_ms(updated_at_ms),
        });
    }
    Ok(())
}

fn scan_named_json_table_metadata(
    conn: &Connection,
    table: &NamedJsonTable,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    entries: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    let probe = format!("{}/_probe.json", table.dir);
    if !include_path(&probe) {
        return Ok(());
    }
    let sql = format!(
        "SELECT {}, LENGTH(CAST(raw_json AS BLOB)), updated_at_ms FROM {} ORDER BY {} ASC",
        table.key_col, table.table, table.key_col
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| map_sqlite_error("Prepare scan named json table metadata", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query scan named json table metadata", e))?;
    for row in rows {
        let (key, size_bytes, updated_at_ms) =
            row.map_err(|e| map_sqlite_error("Read scan named json row metadata", e))?;
        push_meta_if_included(
            entries,
            include_path,
            format!("{}/{key}.json", table.dir),
            size_bytes,
            updated_at_ms,
        );
    }
    Ok(())
}

fn scan_presets_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    cache: &mut ProjectionScanCache,
    entries: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    let selected_buckets: Vec<&'static SyncPresetBucket> = ALL_SYNC_PRESET_BUCKETS
        .iter()
        .filter(|bucket| {
            let probe = format!("default-user/{}/_probe.json", bucket.dir_name);
            include_path(&probe)
        })
        .collect();
    if selected_buckets.is_empty() {
        return Ok(());
    }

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

    for bucket in selected_buckets {
        let dir = bucket.dir_name;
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
                        "Skipped invalid preset name during sync metadata scan: {error}"
                    );
                    continue;
                }
                if !seen_names.insert(name.clone()) {
                    continue;
                }
                let rel_path = format!("default-user/{dir}/{name}.json");
                if !include_path(&rel_path) {
                    continue;
                }
                let fingerprint =
                    format!("preset:v2:{type_key}:{name}:{revision}:{sha256}:{updated_at_ms}");
                let modified_ms = non_negative_ms(updated_at_ms);
                let byte_len = if let Some(hit) = cache.lookup(&rel_path, &fingerprint) {
                    hit.projected_size
                } else {
                    let raw_json: String = raw_stmt
                        .query_row(params![type_key, &name], |r| r.get(0))
                        .map_err(|e| map_sqlite_error("Read preset raw_json on cache miss", e))?;
                    let bytes = normalize_preset_sync_bytes(&name, raw_json);
                    let len = bytes.len() as u64;
                    cache.record_computed_with_handoff(
                        rel_path.clone(),
                        DOMAIN_PRESET,
                        name,
                        fingerprint,
                        bytes,
                        modified_ms,
                        None,
                    );
                    len
                };
                entries.push(SyncProjectedEntry {
                    relative_path: rel_path,
                    size_bytes: byte_len,
                    modified_ms,
                });
            }
        }
    }
    Ok(())
}

fn scan_chats_and_store_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    cache: &mut ProjectionScanCache,
    entries: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    let include_char_chats = include_path("default-user/chats/_probe/_probe.jsonl");
    let include_group_chats = include_path("default-user/group chats/_probe.jsonl");
    if !include_char_chats && !include_group_chats {
        return Ok(());
    }

    // Uses covering index `idx_chats_sync_meta` + `sync_projection_meta_cache` (auto-invalidated
    // by `chats` and `chat_messages` triggers) so warm scans avoid reading `chat_messages.raw_json`
    // overflow pages across the entire chat history.
    let mut chat_stmt = conn
        .prepare(
            "SELECT id, kind, owner_key, file_name, revision, message_count, updated_at_ms
             FROM chats
             ORDER BY kind ASC, owner_key ASC, file_name ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare scan chats metadata", e))?;
    let mut chat_size_stmt = conn
        .prepare(
            "SELECT LENGTH(CAST(c.header_raw AS BLOB)) + 1 + COALESCE(
                 (SELECT SUM(LENGTH(CAST(raw_json AS BLOB)) + 1)
                  FROM chat_messages
                  WHERE chat_id = c.id),
                 0
             )
             FROM chats c
             WHERE c.id = ?1",
        )
        .map_err(|e| map_sqlite_error("Prepare scan single chat byte size", e))?;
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
        let jsonl_name = if file_name.ends_with(".jsonl") {
            file_name
        } else {
            format!("{file_name}.jsonl")
        };
        let rel_path = if kind == "group" {
            format!("default-user/group chats/{jsonl_name}")
        } else {
            format!("default-user/chats/{owner_key}/{jsonl_name}")
        };
        if !include_path(&rel_path) {
            continue;
        }
        let fingerprint = format!("chat:v1:{chat_id}:{revision}:{message_count}:{updated_at_ms}");
        let size_bytes = if let Some(hit) = cache.lookup(&rel_path, &fingerprint) {
            hit.projected_size
        } else {
            let computed_size: i64 = chat_size_stmt
                .query_row([chat_id], |r| r.get(0))
                .map_err(|e| map_sqlite_error("Query single chat projected byte size", e))?;
            let size_u64 = computed_size.max(0) as u64;
            cache.record_computed_size_only(
                rel_path.clone(),
                DOMAIN_CHAT,
                chat_id.to_string(),
                fingerprint,
                size_u64,
            );
            size_u64
        };
        entries.push(SyncProjectedEntry {
            relative_path: rel_path,
            size_bytes,
            modified_ms: non_negative_ms(updated_at_ms),
        });
    }

    let mut kv_stmt = conn
        .prepare(
            "SELECT scope_kind, owner_key, owner_identity, namespace, entry_key,
                    LENGTH(CAST(raw_json AS BLOB)), updated_at_ms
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
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query scan chat_store_kv metadata", e))?;
    for row in kv_rows {
        let (scope_kind, owner_key, owner_identity, namespace, entry_key, size_bytes, mtime) =
            row.map_err(|e| map_sqlite_error("Read scan chat_store_kv metadata", e))?;
        let rel_path = if scope_kind == "group" {
            format!(
                "default-user/group chats/.tauritavern/{owner_identity}/{namespace}/{entry_key}.json"
            )
        } else {
            format!(
                "default-user/chats/{owner_key}/.tauritavern/{owner_identity}/{namespace}/{entry_key}.json"
            )
        };
        push_meta_if_included(entries, include_path, rel_path, size_bytes, mtime);
    }
    Ok(())
}

fn scan_chat_backups_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    entries: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    if !include_path("default-user/backups/chat_probe.jsonl.zst") {
        return Ok(());
    }
    let mut stmt = conn
        .prepare(
            "SELECT file_name, format, created_at_ms, LENGTH(payload)
             FROM chat_backups ORDER BY file_name ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare scan chat_backups metadata", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query scan chat_backups metadata", e))?;
    for row in rows {
        let (file_name, format, created_at_ms, size_bytes) =
            row.map_err(|e| map_sqlite_error("Read scan chat_backup metadata", e))?;
        let rel_path = if format == "zstd" && !file_name.ends_with(".zst") {
            format!("default-user/backups/{file_name}.zst")
        } else {
            format!("default-user/backups/{file_name}")
        };
        push_meta_if_included(entries, include_path, rel_path, size_bytes, created_at_ms);
    }
    Ok(())
}

fn scan_settings_snapshots_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    entries: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    if !include_path("default-user/backups/settings_probe.json")
        && !include_path("default-user/snapshots/probe.json")
    {
        return Ok(());
    }
    let mut stmt = conn
        .prepare(
            "SELECT id, created_at_ms, LENGTH(CAST(raw_json AS BLOB))
             FROM settings_snapshots ORDER BY id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare scan settings_snapshots metadata", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query scan settings_snapshots metadata", e))?;
    for row in rows {
        let (id, created_at_ms, size_bytes) =
            row.map_err(|e| map_sqlite_error("Read scan settings_snapshot metadata", e))?;
        let rel_path = if id.starts_with("settings_") && id.ends_with(".json") {
            format!("default-user/backups/{id}")
        } else if id.ends_with(".json") {
            format!("default-user/snapshots/{id}")
        } else {
            format!("default-user/snapshots/{id}.json")
        };
        push_meta_if_included(entries, include_path, rel_path, size_bytes, created_at_ms);
    }
    Ok(())
}

fn scan_mcp_servers_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    entries: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    let Some(mcp_prefix) = resolve_mcp_sync_prefix(include_path) else {
        return Ok(());
    };
    let mut stmt = conn
        .prepare(
            "SELECT id, LENGTH(CAST(raw_json AS BLOB)), LENGTH(CAST(catalog_json AS BLOB)), updated_at_ms
             FROM mcp_servers ORDER BY id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare scan mcp_servers metadata", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query scan mcp_servers metadata", e))?;
    for row in rows {
        let (id, raw_len, catalog_len, mtime) =
            row.map_err(|e| map_sqlite_error("Read scan mcp_server metadata", e))?;
        push_meta_if_included(
            entries,
            include_path,
            format!("{mcp_prefix}/registrations/{id}.json"),
            raw_len,
            mtime,
        );
        if let Some(cat_len) = catalog_len {
            push_meta_if_included(
                entries,
                include_path,
                format!("{mcp_prefix}/catalogs/{id}.json"),
                cat_len,
                mtime,
            );
        }
    }
    Ok(())
}

fn scan_extension_kv_metadata(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    entries: &mut Vec<SyncProjectedEntry>,
) -> Result<(), DomainError> {
    if !include_path("_tauritavern/extension-store/_ns/kv/_tbl/_k.json") {
        return Ok(());
    }
    let mut stmt = conn
        .prepare(
            "SELECT namespace, table_name, entry_key, LENGTH(CAST(raw_json AS BLOB)), updated_at_ms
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
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query scan extension_kv metadata", e))?;
    for row in rows {
        let (ns, tbl, key, size_bytes, mtime) =
            row.map_err(|e| map_sqlite_error("Read scan extension_kv metadata", e))?;
        push_meta_if_included(
            entries,
            include_path,
            format!("_tauritavern/extension-store/{ns}/kv/{tbl}/{key}.json"),
            size_bytes,
            mtime,
        );
    }
    Ok(())
}

/// Reads the exact projected payload bytes for a single SQLite-owned sync path on demand.
pub(super) fn read_projected_file_conn(
    conn: &Connection,
    characters_dir: Option<&Path>,
    relative_path: &str,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    let Some(target) = parse_sync_target(relative_path) else {
        return Ok(None);
    };
    match target {
        SyncTarget::SettingsSection("core") => Ok(project_core_settings_for_sync(conn)?.map(
            |(bytes, updated_at_ms)| SyncProjectedFile {
                relative_path: relative_path.to_owned(),
                bytes,
                modified_ms: non_negative_ms(updated_at_ms),
            },
        )),
        SyncTarget::SettingsSection(section) => read_single_json_file(
            conn,
            "SELECT raw_json, updated_at_ms FROM settings_sections WHERE section = ?1",
            [section],
            relative_path,
            "Read projected settings_section",
        ),
        SyncTarget::NativeSetting(key) => read_single_json_file(
            conn,
            "SELECT raw_json, updated_at_ms FROM native_settings WHERE key = ?1",
            [key],
            relative_path,
            "Read projected native_settings",
        ),
        SyncTarget::Secrets => read_single_json_file(
            conn,
            "SELECT raw_json, updated_at_ms FROM secrets WHERE id = 1",
            [],
            relative_path,
            "Read projected secrets",
        ),
        SyncTarget::Character { stem } => read_character_file(conn, characters_dir, stem),
        SyncTarget::Chat {
            kind,
            owner_key,
            stem,
        } => {
            let with_ext = format!("{stem}.jsonl");
            let Some((chat_id, header_raw, updated_at_ms)) = query_optional(
                conn,
                "SELECT id, header_raw, updated_at_ms
                 FROM chats
                 WHERE kind = ?1 AND owner_key = ?2 AND (file_name = ?3 OR file_name = ?4)
                 LIMIT 1",
                params![kind, owner_key, stem, with_ext],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
                "Read projected chat header",
            )?
            else {
                return Ok(None);
            };
            let mut out = String::with_capacity(header_raw.len() + 256);
            out.push_str(&header_raw);
            out.push('\n');
            let mut msg_stmt = conn
                .prepare("SELECT raw_json FROM chat_messages WHERE chat_id = ?1 ORDER BY msg_idx ASC")
                .map_err(|e| map_sqlite_error("Prepare read projected chat_messages", e))?;
            let msgs = msg_stmt
                .query_map([chat_id], |r| r.get::<_, String>(0))
                .map_err(|e| map_sqlite_error("Query read projected chat_messages", e))?;
            for msg in msgs {
                let raw = msg.map_err(|e| map_sqlite_error("Read projected chat_message", e))?;
                out.push_str(&raw);
                out.push('\n');
            }
            Ok(Some(SyncProjectedFile {
                relative_path: relative_path.to_owned(),
                bytes: out.into_bytes(),
                modified_ms: non_negative_ms(updated_at_ms),
            }))
        }
        SyncTarget::ChatStore {
            scope_kind,
            owner_key,
            owner_identity,
            namespace,
            entry_key,
        } => read_single_json_file(
            conn,
            "SELECT raw_json, updated_at_ms
             FROM chat_store_kv
             WHERE scope_kind = ?1 AND owner_key = ?2 AND owner_identity = ?3
               AND namespace = ?4 AND entry_key = ?5",
            params![scope_kind, owner_key, owner_identity, namespace, entry_key],
            relative_path,
            "Read projected chat_store_kv",
        ),
        SyncTarget::WorldInfo { name } => read_world_book_file(conn, name),
        SyncTarget::WorldInfoL1Overlay { name } => read_world_info_l1_overlay_file(conn, name),
        SyncTarget::Preset { bucket, name } => {
            for type_key in bucket.all_db_keys() {
                if let Some((raw_json, updated_at_ms)) = query_optional(
                    conn,
                    "SELECT raw_json, updated_at_ms FROM presets WHERE preset_type = ?1 AND name = ?2",
                    params![type_key, name],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                    "Read projected preset",
                )? {
                    return Ok(Some(SyncProjectedFile {
                        relative_path: relative_path.to_owned(),
                        bytes: normalize_preset_sync_bytes(name, raw_json),
                        modified_ms: non_negative_ms(updated_at_ms),
                    }));
                }
            }
            Ok(None)
        }
        SyncTarget::NamedJson(table, key) => {
            let sql = format!(
                "SELECT raw_json, updated_at_ms FROM {} WHERE {} = ?1",
                table.table, table.key_col
            );
            read_single_json_file(
                conn,
                &sql,
                [key],
                relative_path,
                &format!("Read projected {}", table.label),
            )
        }
        SyncTarget::ChatBackup { file_name } => {
            let logical = file_name.strip_suffix(".zst").unwrap_or(file_name);
            let Some((stored_name, format, created_at_ms, payload)) = query_optional(
                conn,
                "SELECT file_name, format, created_at_ms, payload
                 FROM chat_backups
                 WHERE file_name = ?1 OR file_name = ?2
                 LIMIT 1",
                params![file_name, logical],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, Vec<u8>>(3)?,
                    ))
                },
                "Read projected chat_backup",
            )?
            else {
                return Ok(None);
            };
            let canonical = if format == "zstd" && !stored_name.ends_with(".zst") {
                format!("default-user/backups/{stored_name}.zst")
            } else {
                format!("default-user/backups/{stored_name}")
            };
            if canonical != relative_path {
                return Ok(None);
            }
            Ok(Some(SyncProjectedFile {
                relative_path: canonical,
                bytes: payload,
                modified_ms: non_negative_ms(created_at_ms),
            }))
        }
        SyncTarget::SettingsSnapshot { id } => {
            let stem = id.strip_suffix(".json").unwrap_or(id);
            read_single_json_file(
                conn,
                "SELECT raw_json, created_at_ms
                 FROM settings_snapshots
                 WHERE id = ?1 OR id = ?2
                 LIMIT 1",
                params![id, stem],
                relative_path,
                "Read projected settings_snapshot",
            )
        }
        SyncTarget::McpRegistration { id } => read_single_json_file(
            conn,
            "SELECT raw_json, updated_at_ms FROM mcp_servers WHERE id = ?1",
            [id],
            relative_path,
            "Read projected mcp registration",
        ),
        SyncTarget::McpCatalog { id } => Ok(query_optional(
            conn,
            "SELECT catalog_json, updated_at_ms FROM mcp_servers WHERE id = ?1 AND catalog_json IS NOT NULL",
            [id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            "Read projected mcp catalog",
        )?
        .map(|(raw, mtime)| SyncProjectedFile {
            relative_path: relative_path.to_owned(),
            bytes: raw.into_bytes(),
            modified_ms: non_negative_ms(mtime),
        })),
        SyncTarget::ExtensionKv {
            namespace,
            table_name,
            entry_key,
        } => read_single_json_file(
            conn,
            "SELECT raw_json, updated_at_ms
             FROM extension_kv
             WHERE namespace = ?1 AND table_name = ?2 AND entry_key = ?3",
            params![namespace, table_name, entry_key],
            relative_path,
            "Read projected extension_kv",
        ),
        SyncTarget::AgentRunIndex { run_id } => read_agent_run_index_file(conn, run_id),
        SyncTarget::AgentRunFile {
            workspace_key,
            run_id,
            kind,
        } => read_agent_run_file(conn, relative_path, workspace_key, run_id, &kind),
        SyncTarget::AgentPersistentStateManifest {
            workspace_key,
            state_id,
        } => read_agent_persistent_state_manifest_file(conn, workspace_key, state_id),
        SyncTarget::AgentChatStateVersion {
            workspace_key,
            state_id,
        } => read_chat_state_version_file(conn, workspace_key, state_id),
    }
}

fn read_single_json_file(
    conn: &Connection,
    sql: &str,
    params: impl Params,
    relative_path: &str,
    context: &str,
) -> Result<Option<SyncProjectedFile>, DomainError> {
    Ok(query_optional(
        conn,
        sql,
        params,
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        context,
    )?
    .map(|(raw, updated_at_ms)| SyncProjectedFile {
        relative_path: relative_path.to_owned(),
        bytes: raw.into_bytes(),
        modified_ms: non_negative_ms(updated_at_ms),
    }))
}
