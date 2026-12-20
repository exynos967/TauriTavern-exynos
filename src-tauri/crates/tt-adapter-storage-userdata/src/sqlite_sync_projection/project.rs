use tt_adapter_storage_core::sqlite::rusqlite::{Connection, Params};
use tt_adapter_storage_core::sqlite::{map_sqlite_error, query_optional};
use tt_adapter_storage_core::{ALL_PRESET_TYPES, preset_type_db_key, validate_preset_name};
use tt_domain::errors::DomainError;
use tt_domain::models::preset::PresetType;
use tt_ports::sync::SyncProjectedFile;

use super::agent::{
    project_agent_persistent_state_manifests, project_chat_agent_runs, project_chat_state_versions,
};
use super::non_negative_ms;
use super::targets::{NAMED_JSON_TABLES, NATIVE_SETTINGS, NamedJsonTable, SETTINGS_SECTIONS};
use super::world_info::{project_world_books, project_world_info_l1_overlays};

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
    include_path: &(dyn Fn(&str) -> bool + Sync),
) -> Result<Vec<SyncProjectedFile>, DomainError> {
    let mut files = Vec::<SyncProjectedFile>::new();

    // 1. Settings sections (each section independently selectable per Sync.md)
    for (section, rel) in SETTINGS_SECTIONS {
        let path = format!("default-user/{rel}");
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

    // 4. Character & Group Chats + per-chat `.tauritavern` KV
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
    let any_agent_runs = include_path("_tauritavern/agent-workspaces/chats/_w/runs/_r/run.json")
        || include_path("_tauritavern/agent-workspaces/chats/_w/runs/_r/events.jsonl")
        || include_path(
            "_tauritavern/agent-workspaces/chats/_w/runs/_r/input/prompt_snapshot.json",
        )
        || include_path("_tauritavern/agent-workspaces/chats/_w/runs/_r/invocations/_i.json")
        || include_path("_tauritavern/agent-workspaces/chats/_w/runs/_r/tasks/_t.json")
        || include_path("_tauritavern/agent-workspaces/chats/_w/runs/_r/checkpoints/latest.json")
        || include_path("_tauritavern/agent-workspaces/index/runs/_r.json");

    if any_agent_runs {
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
    let selected_types: Vec<&PresetType> = ALL_PRESET_TYPES
        .iter()
        .filter(|preset_type| {
            let probe = format!("default-user/{}/_probe.json", preset_type.directory_name());
            include_path(&probe)
        })
        .collect();
    if selected_types.is_empty() {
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

    for preset_type in selected_types {
        let type_key = preset_type_db_key(preset_type);
        let dir = preset_type.directory_name();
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
            push_if_included(
                files,
                include_path,
                format!("default-user/{dir}/{name}.json"),
                raw_json.into_bytes(),
                updated_at_ms,
            );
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

fn project_mcp_servers(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    if !include_path("_tauritavern/mcp/registrations/_probe.json")
        && !include_path("_tauritavern/mcp/catalogs/_probe.json")
    {
        return Ok(());
    }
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
            format!("_tauritavern/mcp/registrations/{id}.json"),
            raw.into_bytes(),
            mtime,
        );
        if let Some(cat) = catalog {
            push_if_included(
                files,
                include_path,
                format!("_tauritavern/mcp/catalogs/{id}.json"),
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
