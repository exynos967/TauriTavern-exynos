use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tt_adapter_storage_core::sqlite::migration::{
    import_chat_backup_bytes_in_tx, parse_chat_jsonl_records, sha256_hex, upsert_parsed_chat_in_tx,
};
use tt_adapter_storage_core::sqlite::rusqlite::{Connection, Params, Transaction, params};
use tt_adapter_storage_core::sqlite::world_info_sql::{
    list_world_books_meta_conn, read_world_entries_for_book,
};
use tt_adapter_storage_core::sqlite::{SqliteLibrary, exec, map_sqlite_error, query_optional};
use tt_contracts::settings::{
    APPEARANCE_FILE, CORE_FILE, LAYOUT_FILE, PERSONA_STATE_FILE, PRESETS_FILE,
};
use tt_domain::errors::DomainError;
use tt_domain::models::chat_state::{SceneWorkingSet, compute_chat_state_digest};
use tt_domain::models::world_info::codec::serialize_world_book_json;
use tt_domain::models::world_info::distill::build_l1_card;
use tt_ports::sync::{SyncPrimaryStorageProjection, SyncProjectedFile, SyncProjectedMutation};

use crate::sqlite_migration::{
    insert_agent_run_events_jsonl_in_tx, parse_agent_run_header_meta, upsert_world_info_in_tx,
};

const SETTINGS_SECTIONS: [(&str, &str); 5] = [
    ("core", CORE_FILE),
    ("appearance", APPEARANCE_FILE),
    ("presets", PRESETS_FILE),
    ("layout", LAYOUT_FILE),
    ("persona_state", PERSONA_STATE_FILE),
];

const NATIVE_SETTINGS: [(&str, &str); 2] = [
    ("tauritavern", "default-user/tauritavern-settings.json"),
    ("dynamic_theme", "default-user/settings/dynamic-theme.json"),
];

/// Projects dataset-selected records out of `SqliteLibrary` as canonical sync files
/// and atomically applies incoming dataset-scoped mutations back into SQLite.
///
/// Both LAN Sync and TT-Sync share this adapter via `TauriTavernSyncWorkspace`, ensuring
/// selected datasets transfer cleanly while unselected datasets (such as `secrets.api_keys`)
/// are never projected, transmitted, or overwritten.
pub struct SqliteSyncProjection {
    library: Arc<SqliteLibrary>,
}

impl SqliteSyncProjection {
    pub fn new(library: Arc<SqliteLibrary>) -> Self {
        Self { library }
    }
}

#[derive(Debug, Eq, PartialEq)]
struct NamedJsonTable {
    dir: &'static str,
    table: &'static str,
    key_col: &'static str,
    label: &'static str,
}

const WORLD_INFO_SYNC_DIR: &str = "default-user/worlds";
const WORLD_INFO_L1_OVERLAY_DIR: &str = "default-user/worlds/.tauritavern";
const PENDING_WORLD_L1_KEY_PREFIX: &str = "sync_pending_world_l1:";

fn pending_world_l1_key(book_name: &str) -> String {
    format!("{PENDING_WORLD_L1_KEY_PREFIX}{book_name}")
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncChatStateVersionDoc {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_state_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
    #[serde(default)]
    variables: serde_json::Map<String, serde_json::Value>,
    #[serde(default)]
    scene_working_set: SceneWorkingSet,
    #[serde(default)]
    created_at_ms: i64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorldInfoL1OverlayDoc {
    #[serde(default)]
    entries: BTreeMap<String, WorldInfoL1OverlayEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorldInfoL1OverlayEntry {
    l1_card: String,
    l1_source: String,
    #[serde(default)]
    l1_content_sha256: String,
}

fn has_non_empty_chat_state_payload(vars_json: &str, scene_json: &str) -> bool {
    let vars_non_empty =
        serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(vars_json)
            .map(|m| !m.is_empty())
            .unwrap_or_else(|_| vars_json.trim() != "{}");
    if vars_non_empty {
        return true;
    }
    serde_json::from_str::<SceneWorkingSet>(scene_json)
        .map(|s| s != SceneWorkingSet::default())
        .unwrap_or_else(|_| scene_json.trim() != "{}")
}

const NAMED_JSON_TABLES: [NamedJsonTable; 5] = [
    NamedJsonTable {
        dir: "default-user/groups",
        table: "groups",
        key_col: "id",
        label: "group",
    },
    NamedJsonTable {
        dir: "default-user/themes",
        table: "themes",
        key_col: "name",
        label: "theme",
    },
    NamedJsonTable {
        dir: "default-user/QuickReplies",
        table: "quick_replies",
        key_col: "name",
        label: "quick_reply",
    },
    NamedJsonTable {
        dir: "_tauritavern/agent-profiles/profiles",
        table: "agent_profiles",
        key_col: "id",
        label: "agent_profile",
    },
    NamedJsonTable {
        dir: "_tauritavern/llm-connections/connections",
        table: "llm_connections",
        key_col: "id",
        label: "llm_connection",
    },
];

#[derive(Debug, Eq, PartialEq)]
enum SyncTarget<'a> {
    SettingsSection(&'static str),
    NativeSetting(&'static str),
    Secrets,
    Chat {
        kind: &'static str,
        owner_key: &'a str,
        stem: &'a str,
    },
    ChatStore {
        scope_kind: &'static str,
        owner_key: &'a str,
        owner_identity: &'a str,
        namespace: &'a str,
        entry_key: &'a str,
    },
    WorldInfo {
        name: &'a str,
    },
    WorldInfoL1Overlay {
        name: &'a str,
    },
    NamedJson(&'static NamedJsonTable, &'a str),
    ChatBackup {
        file_name: &'a str,
    },
    SettingsSnapshot {
        id: &'a str,
    },
    McpRegistration {
        id: &'a str,
    },
    McpCatalog {
        id: &'a str,
    },
    ExtensionKv {
        namespace: &'a str,
        table_name: &'a str,
        entry_key: &'a str,
    },
    AgentRunIndex,
    AgentRunFile {
        workspace_key: &'a str,
        run_id: &'a str,
        kind: AgentRunFileKind<'a>,
    },
    AgentPersistentStateManifest {
        workspace_key: &'a str,
        state_id: &'a str,
    },
    AgentChatStateVersion {
        workspace_key: &'a str,
        state_id: &'a str,
    },
}

#[derive(Debug, Eq, PartialEq)]
enum AgentRunFileKind<'a> {
    RunJson,
    EventsJsonl,
    ManifestJson,
    CheckpointLatest,
    InputPrompt,
    InputProfile,
    InputPersist,
    Invocation(&'a str),
    Task(&'a str),
}

impl<'a> AgentRunFileKind<'a> {
    fn column(&self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::ManifestJson => Some(("manifest_json", "manifest")),
            Self::CheckpointLatest => Some(("checkpoint_json", "checkpoint")),
            Self::InputPrompt => Some(("input_prompt_json", "input prompt")),
            Self::InputProfile => Some(("input_profile_json", "input profile")),
            Self::InputPersist => Some(("input_persist_json", "input persist")),
            _ => None,
        }
    }

    fn child_table(&self) -> Option<(&'static str, &'static str, &'a str, &'static str)> {
        match self {
            Self::Invocation(id) => Some((
                "agent_run_invocations",
                "invocation_id",
                id,
                "agent_run_invocation",
            )),
            Self::Task(id) => Some(("agent_run_tasks", "task_id", id, "agent_run_task")),
            _ => None,
        }
    }
}

fn json_stem_under<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    let file = path.strip_prefix(prefix)?;
    if file.contains('/') {
        return None;
    }
    file.strip_suffix(".json").filter(|stem| !stem.is_empty())
}

fn parse_chat_or_store<'a>(
    kind: &'static str,
    owner_key: &'a str,
    tail: &[&'a str],
) -> Option<SyncTarget<'a>> {
    match tail {
        [file] => {
            let stem = file.strip_suffix(".jsonl").filter(|s| !s.is_empty())?;
            Some(SyncTarget::Chat {
                kind,
                owner_key,
                stem,
            })
        }
        [".tauritavern", owner_identity, namespace, file] => {
            let entry_key = file.strip_suffix(".json").filter(|s| !s.is_empty())?;
            Some(SyncTarget::ChatStore {
                scope_kind: kind,
                owner_key,
                owner_identity,
                namespace,
                entry_key,
            })
        }
        _ => None,
    }
}

fn parse_sync_target(relative_path: &str) -> Option<SyncTarget<'_>> {
    for (section, rel) in SETTINGS_SECTIONS {
        if relative_path
            .strip_prefix("default-user/")
            .is_some_and(|rest| rest == rel)
        {
            return Some(SyncTarget::SettingsSection(section));
        }
    }
    for (key, full_rel) in NATIVE_SETTINGS {
        if relative_path == full_rel {
            return Some(SyncTarget::NativeSetting(key));
        }
    }
    if relative_path == "default-user/secrets.json" {
        return Some(SyncTarget::Secrets);
    }

    if let Some(rest) = relative_path.strip_prefix("default-user/chats/") {
        let (owner_key, tail) = rest.split_once('/')?;
        if owner_key.starts_with('.') {
            return None;
        }
        let parts: Vec<&str> = tail.split('/').collect();
        return parse_chat_or_store("character", owner_key, &parts);
    }

    if let Some(rest) = relative_path.strip_prefix("default-user/group chats/") {
        let parts: Vec<&str> = rest.split('/').collect();
        return parse_chat_or_store("group", "", &parts);
    }

    if let Some(rest) = relative_path.strip_prefix("default-user/worlds/.tauritavern/")
        && !rest.contains('/')
        && let Some(name) = rest.strip_suffix(".l1.json").filter(|s| !s.is_empty())
    {
        return Some(SyncTarget::WorldInfoL1Overlay { name });
    }

    if let Some(name) = json_stem_under(relative_path, "default-user/worlds/") {
        return Some(SyncTarget::WorldInfo { name });
    }

    for table in &NAMED_JSON_TABLES {
        if let Some(rest) = relative_path.strip_prefix(table.dir)
            && let Some(key) = json_stem_under(rest, "/")
        {
            return Some(SyncTarget::NamedJson(table, key));
        }
    }

    if let Some(file) = relative_path.strip_prefix("default-user/backups/") {
        if file.contains('/') || file.starts_with(".tmp-") {
            return None;
        }
        if file.starts_with("settings_") && file.ends_with(".json") {
            return Some(SyncTarget::SettingsSnapshot { id: file });
        }
        if file.ends_with(".jsonl") || file.ends_with(".jsonl.zst") {
            return Some(SyncTarget::ChatBackup { file_name: file });
        }
        return None;
    }

    if let Some(file) = relative_path.strip_prefix("default-user/snapshots/") {
        if !file.contains('/') && file.ends_with(".json") {
            return Some(SyncTarget::SettingsSnapshot { id: file });
        }
        return None;
    }

    if let Some(id) = json_stem_under(relative_path, "_tauritavern/mcp/registrations/") {
        return Some(SyncTarget::McpRegistration { id });
    }

    if let Some(id) = json_stem_under(relative_path, "_tauritavern/mcp/catalogs/") {
        return Some(SyncTarget::McpCatalog { id });
    }

    if let Some(rest) = relative_path.strip_prefix("_tauritavern/extension-store/") {
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() == 4
            && parts[1] == "kv"
            && let Some(entry_key) = parts[3].strip_suffix(".json")
            && !entry_key.is_empty()
        {
            return Some(SyncTarget::ExtensionKv {
                namespace: parts[0],
                table_name: parts[2],
                entry_key,
            });
        }
        return None;
    }

    if json_stem_under(relative_path, "_tauritavern/agent-workspaces/index/runs/").is_some() {
        return Some(SyncTarget::AgentRunIndex);
    }

    if let Some(rest) = relative_path.strip_prefix("_tauritavern/agent-workspaces/chats/") {
        let parts: Vec<&str> = rest.split('/').collect();
        if let [workspace_key, "persistent-states", state_id, file_name] = parts.as_slice()
            && !workspace_key.is_empty()
            && !workspace_key.starts_with('.')
            && !state_id.is_empty()
            && !state_id.starts_with('.')
        {
            match *file_name {
                "manifest.json" => {
                    return Some(SyncTarget::AgentPersistentStateManifest {
                        workspace_key,
                        state_id,
                    });
                }
                "state.json" => {
                    return Some(SyncTarget::AgentChatStateVersion {
                        workspace_key,
                        state_id,
                    });
                }
                _ => {}
            }
        }
        if parts.len() >= 4 && parts[1] == "runs" {
            let workspace_key = parts[0];
            let run_id = parts[2];
            let kind = match &parts[3..] {
                ["run.json"] => AgentRunFileKind::RunJson,
                ["events.jsonl"] => AgentRunFileKind::EventsJsonl,
                ["manifest.json"] => AgentRunFileKind::ManifestJson,
                ["checkpoints", "latest.json"] => AgentRunFileKind::CheckpointLatest,
                ["input", "prompt_snapshot.json"] => AgentRunFileKind::InputPrompt,
                ["input", "resolved_profile.json"] => AgentRunFileKind::InputProfile,
                ["input", "persist_snapshot.json"] => AgentRunFileKind::InputPersist,
                ["invocations", file] => {
                    let inv_id = file.strip_suffix(".json")?;
                    AgentRunFileKind::Invocation(inv_id)
                }
                ["tasks", file] => {
                    let task_id = file.strip_suffix(".json")?;
                    AgentRunFileKind::Task(task_id)
                }
                _ => return None,
            };
            return Some(SyncTarget::AgentRunFile {
                workspace_key,
                run_id,
                kind,
            });
        }
    }

    None
}

fn non_negative_ms(value: i64) -> u64 {
    value.max(0) as u64
}

fn validate_utf8_json(path: &str, bytes: &[u8]) -> Result<String, DomainError> {
    let text = String::from_utf8(bytes.to_vec())
        .map_err(|e| DomainError::InvalidData(format!("Sync payload {path} is not UTF-8: {e}")))?;
    let _: serde::de::IgnoredAny = serde_json::from_str(&text).map_err(|e| {
        DomainError::InvalidData(format!("Invalid JSON in sync payload {path}: {e}"))
    })?;
    Ok(text)
}

fn logical_mutation_key(relative_path: &str) -> String {
    match parse_sync_target(relative_path) {
        Some(SyncTarget::ChatBackup { file_name }) => {
            let logical = file_name.strip_suffix(".zst").unwrap_or(file_name);
            format!("chat_backup:{logical}")
        }
        _ => format!("path:{relative_path}"),
    }
}

/// Coalesces mutations targeting the same logical SQLite record (notably `.jsonl`
/// and `.jsonl.zst` physical variants of the same `chat_backups` row during Mirror
/// sync) so an alternate-extension delete never wipes out a freshly received upsert.
fn coalesce_sync_mutations(mutations: &[SyncProjectedMutation]) -> Vec<usize> {
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct LogicalState<'a> {
        // Maps exact physical relative_path -> (batch_idx, modified_ms)
        active_upserts: BTreeMap<&'a str, (usize, u64)>,
        // Last delete index seen for this logical key
        last_delete_idx: Option<usize>,
    }

    let mut by_key = BTreeMap::<String, LogicalState<'_>>::new();
    for (idx, mutation) in mutations.iter().enumerate() {
        match mutation {
            SyncProjectedMutation::Upsert {
                relative_path,
                modified_ms,
                ..
            } => {
                let key = logical_mutation_key(relative_path);
                let state = by_key.entry(key).or_default();
                state
                    .active_upserts
                    .insert(relative_path.as_str(), (idx, *modified_ms));
            }
            SyncProjectedMutation::Delete { relative_path } => {
                let key = logical_mutation_key(relative_path);
                let state = by_key.entry(key).or_default();
                // Deleting the exact same physical path cancels an earlier upsert of that exact path,
                // while leaving any upsert of an alternate physical variant (e.g. .jsonl vs .jsonl.zst) intact.
                state.active_upserts.remove(relative_path.as_str());
                state.last_delete_idx = Some(idx);
            }
        }
    }

    let mut selected = Vec::<usize>::with_capacity(by_key.len());
    for state in by_key.into_values() {
        if !state.active_upserts.is_empty() {
            // Pick final authoritative source: newest modified_ms, preferring canonical `.zst` then later batch idx.
            let winner_idx = state
                .active_upserts
                .into_iter()
                .max_by_key(|(path, (idx, modified_ms))| {
                    (*modified_ms, path.ends_with(".zst"), *idx)
                })
                .map(|(_, (idx, _))| idx)
                .expect("non-empty active_upserts");
            selected.push(winner_idx);
        } else if let Some(del_idx) = state.last_delete_idx {
            selected.push(del_idx);
        }
    }

    // Apply parent rows (`agent_runs/run.json`, `world_books`) before child/overlay rows, then deletes.
    selected.sort_by_key(|&idx| {
        let priority = match &mutations[idx] {
            SyncProjectedMutation::Upsert { relative_path, .. } => {
                match parse_sync_target(relative_path) {
                    Some(
                        SyncTarget::AgentRunFile {
                            kind: AgentRunFileKind::RunJson,
                            ..
                        }
                        | SyncTarget::WorldInfo { .. },
                    ) => 0u8,
                    _ => 1u8,
                }
            }
            SyncProjectedMutation::Delete { .. } => 2u8,
        };
        (priority, idx)
    });
    selected
}

impl SyncPrimaryStorageProjection for SqliteSyncProjection {
    fn owns_sync_path(&self, relative_path: &str) -> bool {
        parse_sync_target(relative_path).is_some()
    }

    fn project_selected(
        &self,
        include_path: &(dyn Fn(&str) -> bool + Sync),
        holds_exclusive_lease: bool,
    ) -> Result<Vec<SyncProjectedFile>, DomainError> {
        let _read_lease =
            (!holds_exclusive_lease).then(|| self.library.acquire_read_lease_blocking());
        self.library.with_read(|conn| {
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
            let include_char_chats = include_path("default-user/chats/_probe/_probe.jsonl");
            let include_group_chats = include_path("default-user/group chats/_probe.jsonl");
            if include_char_chats || include_group_chats {
                let mut chat_stmt = conn
                    .prepare(
                        "SELECT id, kind, owner_key, file_name, header_raw, updated_at_ms
                         FROM chats
                         ORDER BY kind ASC, owner_key ASC, file_name ASC",
                    )
                    .map_err(|e| map_sqlite_error("Prepare project chats", e))?;
                let mut msg_stmt = conn
                    .prepare(
                        "SELECT raw_json FROM chat_messages WHERE chat_id = ?1 ORDER BY msg_idx ASC",
                    )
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
                        let raw =
                            msg.map_err(|e| map_sqlite_error("Read project chat_message", e))?;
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
                    push_if_included(
                        &mut files,
                        include_path,
                        rel_path,
                        raw.into_bytes(),
                        mtime,
                    );
                }
            }

            // 5. Worlds (losslessly reconstructed from `world_books` + `world_entries` plus
            // optional `.tauritavern/<book>.l1.json` sidecars for manual/LLM L1 cards),
            // Groups, Themes, QuickReplies, Agent Profiles, LLM Connections
            project_world_books(conn, include_path, &mut files)?;
            project_world_info_l1_overlays(conn, include_path, &mut files)?;
            for table in &NAMED_JSON_TABLES {
                project_named_json_table(conn, table, include_path, &mut files)?;
            }

            // 6. Chat Backups & Settings Snapshots
            if include_path("default-user/backups/chat_probe.jsonl.zst") {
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
                    push_if_included(&mut files, include_path, rel_path, payload, created_at_ms);
                }
            }

            if include_path("default-user/backups/settings_probe.json")
                || include_path("default-user/snapshots/probe.json")
            {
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
                        &mut files,
                        include_path,
                        rel_path,
                        raw.into_bytes(),
                        created_at_ms,
                    );
                }
            }

            // 7. MCP servers & Extension KV
            if include_path("_tauritavern/mcp/registrations/_probe.json")
                || include_path("_tauritavern/mcp/catalogs/_probe.json")
            {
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
                        &mut files,
                        include_path,
                        format!("_tauritavern/mcp/registrations/{id}.json"),
                        raw.into_bytes(),
                        mtime,
                    );
                    if let Some(cat) = catalog {
                        push_if_included(
                            &mut files,
                            include_path,
                            format!("_tauritavern/mcp/catalogs/{id}.json"),
                            cat.into_bytes(),
                            mtime,
                        );
                    }
                }
            }

            if include_path("_tauritavern/extension-store/_ns/kv/_tbl/_k.json") {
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
                        &mut files,
                        include_path,
                        format!("_tauritavern/extension-store/{ns}/kv/{tbl}/{key}.json"),
                        raw.into_bytes(),
                        mtime,
                    );
                }
            }

            // 8. Chat-scoped Agent runs (session runs stay local per Sync.md)
            let any_agent_runs = include_path(
                "_tauritavern/agent-workspaces/chats/_w/runs/_r/run.json",
            ) || include_path(
                "_tauritavern/agent-workspaces/chats/_w/runs/_r/events.jsonl",
            ) || include_path(
                "_tauritavern/agent-workspaces/chats/_w/runs/_r/input/prompt_snapshot.json",
            ) || include_path(
                "_tauritavern/agent-workspaces/chats/_w/runs/_r/invocations/_i.json",
            ) || include_path(
                "_tauritavern/agent-workspaces/chats/_w/runs/_r/tasks/_t.json",
            ) || include_path(
                "_tauritavern/agent-workspaces/chats/_w/runs/_r/checkpoints/latest.json",
            ) || include_path("_tauritavern/agent-workspaces/index/runs/_r.json");

            if any_agent_runs {
                project_chat_agent_runs(conn, include_path, &mut files)?;
            }

            // 9. Chat-scoped Agent persistent state manifests & branch state versions
            if include_path(
                "_tauritavern/agent-workspaces/chats/_w/persistent-states/_s/manifest.json",
            ) {
                project_agent_persistent_state_manifests(conn, include_path, &mut files)?;
            }
            if include_path(
                "_tauritavern/agent-workspaces/chats/_w/persistent-states/_s/state.json",
            ) {
                project_chat_state_versions(conn, include_path, &mut files)?;
            }

            Ok(files)
        })
    }

    fn apply_mutations(
        &self,
        mutations: &[SyncProjectedMutation],
        holds_exclusive_lease: bool,
    ) -> Result<(), DomainError> {
        if mutations.is_empty() {
            return Ok(());
        }
        let _read_lease =
            (!holds_exclusive_lease).then(|| self.library.acquire_read_lease_blocking());

        let ordered_indices = coalesce_sync_mutations(mutations);

        self.library.with_tx(|tx| {
            for idx in ordered_indices {
                match &mutations[idx] {
                    SyncProjectedMutation::Upsert {
                        relative_path,
                        bytes,
                        modified_ms,
                    } => apply_upsert_in_tx(tx, relative_path, bytes, *modified_ms as i64)?,
                    SyncProjectedMutation::Delete { relative_path } => {
                        apply_delete_in_tx(tx, relative_path)?
                    }
                }
            }
            Ok(())
        })?;

        if let Err(error) = self.library.checkpoint_truncate(false) {
            tracing::warn!("Failed to checkpoint SQLite WAL after selective sync commit: {error}");
        }
        Ok(())
    }
}

fn push_if_included(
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

fn project_chat_agent_runs(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT run_id, scope_id, updated_at_ms, raw_json,
                    checkpoint_json, manifest_json, input_prompt_json,
                    input_profile_json, input_persist_json
             FROM agent_runs
             WHERE scope_kind = 'chat'
             ORDER BY scope_id ASC, run_id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project agent_runs", e))?;
    let mut events_stmt = conn
        .prepare("SELECT raw_json FROM agent_run_events WHERE run_id = ?1 ORDER BY seq ASC")
        .map_err(|e| map_sqlite_error("Prepare project agent_run_events", e))?;
    let mut inv_stmt = conn
        .prepare(
            "SELECT invocation_id, raw_json FROM agent_run_invocations WHERE run_id = ?1 ORDER BY invocation_id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project agent_run_invocations", e))?;
    let mut task_stmt = conn
        .prepare(
            "SELECT task_id, raw_json FROM agent_run_tasks WHERE run_id = ?1 ORDER BY task_id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project agent_run_tasks", e))?;

    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query project agent_runs", e))?;

    for row in rows {
        let (
            run_id,
            ws,
            updated_at_ms,
            raw_json,
            checkpoint_json,
            manifest_json,
            input_prompt_json,
            input_profile_json,
            input_persist_json,
        ) = row.map_err(|e| map_sqlite_error("Read project agent_run", e))?;
        let mtime = non_negative_ms(updated_at_ms);
        let run_prefix = format!("_tauritavern/agent-workspaces/chats/{ws}/runs/{run_id}");
        let run_path = format!("{run_prefix}/run.json");
        let index_path = format!("_tauritavern/agent-workspaces/index/runs/{run_id}.json");
        // Skip synthetic child-only placeholder rows (`{}`); otherwise project the canonical
        // `AgentRun` JSON to both `run.json` and `index/runs/{run_id}.json` (not `summary_json`).
        let (run_opt, index_opt) = if raw_json == "{}" {
            (None, None)
        } else {
            match (include_path(&run_path), include_path(&index_path)) {
                (true, true) => (Some(raw_json.clone()), Some(raw_json)),
                (true, false) => (Some(raw_json), None),
                (false, true) => (None, Some(raw_json)),
                (false, false) => (None, None),
            }
        };

        for (rel_path, opt_raw) in [
            (run_path, run_opt),
            (index_path, index_opt),
            (
                format!("{run_prefix}/checkpoints/latest.json"),
                checkpoint_json,
            ),
            (format!("{run_prefix}/manifest.json"), manifest_json),
            (
                format!("{run_prefix}/input/prompt_snapshot.json"),
                input_prompt_json,
            ),
            (
                format!("{run_prefix}/input/resolved_profile.json"),
                input_profile_json,
            ),
            (
                format!("{run_prefix}/input/persist_snapshot.json"),
                input_persist_json,
            ),
        ] {
            if let Some(raw) = opt_raw {
                push_if_included(
                    files,
                    include_path,
                    rel_path,
                    raw.into_bytes(),
                    updated_at_ms,
                );
            }
        }

        let events_path = format!("{run_prefix}/events.jsonl");
        if include_path(&events_path) {
            let mut out = String::new();
            let ev_rows = events_stmt
                .query_map([&run_id], |r| r.get::<_, String>(0))
                .map_err(|e| map_sqlite_error("Query project agent_run_events", e))?;
            for ev in ev_rows {
                let line = ev.map_err(|e| map_sqlite_error("Read project agent_run_event", e))?;
                out.push_str(&line);
                out.push('\n');
            }
            if !out.is_empty() {
                files.push(SyncProjectedFile {
                    relative_path: events_path,
                    bytes: out.into_bytes(),
                    modified_ms: mtime,
                });
            }
        }

        for (sub_dir, child_stmt, label) in [
            ("invocations", &mut inv_stmt, "agent_run_invocation"),
            ("tasks", &mut task_stmt, "agent_run_task"),
        ] {
            if !include_path(&format!("{run_prefix}/{sub_dir}/_probe.json")) {
                continue;
            }
            let child_rows = child_stmt
                .query_map([&run_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(|e| map_sqlite_error(&format!("Query project {label}s"), e))?;
            for child in child_rows {
                let (child_id, raw) =
                    child.map_err(|e| map_sqlite_error(&format!("Read project {label}"), e))?;
                push_if_included(
                    files,
                    include_path,
                    format!("{run_prefix}/{sub_dir}/{child_id}.json"),
                    raw.into_bytes(),
                    updated_at_ms,
                );
            }
        }
    }
    Ok(())
}

fn project_world_books(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    if !include_path(&format!("{WORLD_INFO_SYNC_DIR}/_probe.json")) {
        return Ok(());
    }
    let books = list_world_books_meta_conn(conn)?;
    for meta in books {
        let rel_path = format!("{WORLD_INFO_SYNC_DIR}/{}.json", meta.name);
        if !include_path(&rel_path) {
            continue;
        }
        let entries = read_world_entries_for_book(conn, &meta.name)?;
        let bytes = serialize_world_book_json(&meta, &entries)?;
        files.push(SyncProjectedFile {
            relative_path: rel_path,
            bytes,
            modified_ms: meta.updated_at_ms.max(0) as u64,
        });
    }
    Ok(())
}

fn project_world_info_l1_overlays(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    if !include_path(&format!("{WORLD_INFO_L1_OVERLAY_DIR}/_probe.l1.json")) {
        return Ok(());
    }
    let mut stmt = conn
        .prepare(
            "SELECT book_name, entry_key, l1_card, l1_source, l1_content_sha256, updated_at_ms
             FROM world_entries
             WHERE l1_source IN ('manual', 'llm')
             ORDER BY book_name ASC, entry_key ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project world_entries L1 overlays", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query project world_entries L1 overlays", e))?;

    let mut by_book = BTreeMap::<String, (WorldInfoL1OverlayDoc, i64)>::new();
    for row in rows {
        let (book_name, entry_key, l1_card, l1_source, l1_content_sha256, updated_at_ms) =
            row.map_err(|e| map_sqlite_error("Read project world_entries L1 overlay row", e))?;
        let entry = by_book.entry(book_name).or_insert_with(|| {
            (
                WorldInfoL1OverlayDoc {
                    entries: BTreeMap::new(),
                },
                0,
            )
        });
        entry.0.entries.insert(
            entry_key,
            WorldInfoL1OverlayEntry {
                l1_card,
                l1_source,
                l1_content_sha256,
            },
        );
        entry.1 = entry.1.max(updated_at_ms);
    }

    for (book_name, (doc, modified_ms)) in by_book {
        let rel_path = format!("{WORLD_INFO_L1_OVERLAY_DIR}/{book_name}.l1.json");
        if !include_path(&rel_path) {
            continue;
        }
        let bytes = serde_json::to_vec(&doc).map_err(|e| {
            DomainError::InternalError(format!("Serialize world info L1 overlay {book_name}: {e}"))
        })?;
        files.push(SyncProjectedFile {
            relative_path: rel_path,
            bytes,
            modified_ms: non_negative_ms(modified_ms),
        });
    }
    Ok(())
}

fn project_agent_persistent_state_manifests(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT workspace_key, state_id, persist_manifest_json, created_at_ms
             FROM chat_state_versions
             WHERE persist_manifest_json IS NOT NULL
             ORDER BY workspace_key ASC, state_id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project chat_state_versions manifests", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query project chat_state_versions manifests", e))?;
    for row in rows {
        let (workspace_key, state_id, raw_json, created_at_ms) =
            row.map_err(|e| map_sqlite_error("Read project chat_state_version manifest", e))?;
        push_if_included(
            files,
            include_path,
            format!(
                "_tauritavern/agent-workspaces/chats/{workspace_key}/persistent-states/{state_id}/manifest.json"
            ),
            raw_json.into_bytes(),
            created_at_ms,
        );
    }
    Ok(())
}

fn project_chat_state_versions(
    conn: &Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT workspace_key, state_id, parent_state_id, run_id,
                    variables_json, scene_working_set_json, persist_manifest_json, created_at_ms
             FROM chat_state_versions
             ORDER BY workspace_key ASC, state_id ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare project chat_state_versions state", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, i64>(7)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query project chat_state_versions state", e))?;
    for row in rows {
        let (
            workspace_key,
            state_id,
            parent_state_id,
            run_id,
            variables_json,
            scene_working_set_json,
            persist_manifest_json,
            created_at_ms,
        ) = row.map_err(|e| map_sqlite_error("Read project chat_state_version state", e))?;
        if persist_manifest_json.is_some()
            && !has_non_empty_chat_state_payload(&variables_json, &scene_working_set_json)
        {
            continue;
        }
        let rel_path = format!(
            "_tauritavern/agent-workspaces/chats/{workspace_key}/persistent-states/{state_id}/state.json"
        );
        if !include_path(&rel_path) {
            continue;
        }
        let variables: serde_json::Map<String, serde_json::Value> = serde_json::from_str(
            &variables_json,
        )
        .map_err(|e| {
            DomainError::InvalidData(format!(
                "Invalid variables_json in chat_state_versions ({workspace_key}/{state_id}): {e}"
            ))
        })?;
        let scene_working_set: SceneWorkingSet =
            serde_json::from_str(&scene_working_set_json).map_err(|e| {
                DomainError::InvalidData(format!(
                    "Invalid scene_working_set_json in chat_state_versions ({workspace_key}/{state_id}): {e}"
                ))
            })?;
        let doc = SyncChatStateVersionDoc {
            parent_state_id,
            run_id,
            variables,
            scene_working_set,
            created_at_ms,
        };
        let bytes = serde_json::to_vec(&doc).map_err(|e| {
            DomainError::InternalError(format!(
                "Serialize chat_state_version {workspace_key}/{state_id}: {e}"
            ))
        })?;
        files.push(SyncProjectedFile {
            relative_path: rel_path,
            bytes,
            modified_ms: non_negative_ms(created_at_ms),
        });
    }
    Ok(())
}

fn apply_upsert_in_tx(
    tx: &Transaction<'_>,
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
            let _ = upsert_world_info_in_tx(tx, name, bytes, mtime_ms)?;
            let pending_key = pending_world_l1_key(name);
            if let Some((pending_raw, pending_mtime)) = query_optional(
                tx,
                "SELECT raw_json, updated_at_ms FROM native_settings WHERE key = ?1",
                [&pending_key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                "Read pending world L1 overlay during world book sync",
            )? {
                let overlay_path = format!("{WORLD_INFO_L1_OVERLAY_DIR}/{name}.l1.json");
                apply_world_info_l1_overlay_upsert_in_tx(
                    tx,
                    &overlay_path,
                    name,
                    pending_raw.as_bytes(),
                    pending_mtime,
                    false,
                )?;
            }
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
        SyncTarget::AgentRunIndex => {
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
        } => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            let parsed: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
                DomainError::InvalidData(format!("Invalid sync persistent manifest: {e}"))
            })?;
            let manifest_parent = parsed
                .get("baseStateId")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let manifest_run_id = parsed
                .get("runId")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            struct ExistingChatStateRow {
                parent_state_id: Option<String>,
                run_id: Option<String>,
                variables_json: String,
                scene_working_set_json: String,
                created_at_ms: i64,
            }
            let existing = query_optional(
                tx,
                "SELECT parent_state_id, run_id, variables_json, scene_working_set_json, created_at_ms
                 FROM chat_state_versions
                 WHERE workspace_key = ?1 AND state_id = ?2",
                params![workspace_key, state_id],
                |r| {
                    Ok(ExistingChatStateRow {
                        parent_state_id: r.get(0)?,
                        run_id: r.get(1)?,
                        variables_json: r.get(2)?,
                        scene_working_set_json: r.get(3)?,
                        created_at_ms: r.get(4)?,
                    })
                },
                "Read existing chat_state_version during sync",
            )?;
            let (existing_parent, existing_run, vars_json, scene_json, created_at_ms) =
                match existing {
                    Some(row) => (
                        row.parent_state_id,
                        row.run_id,
                        row.variables_json,
                        row.scene_working_set_json,
                        row.created_at_ms,
                    ),
                    None => (None, None, "{}".to_string(), "{}".to_string(), mtime_ms),
                };
            let parent_state_id = manifest_parent.or(existing_parent);
            let run_id = manifest_run_id.or(existing_run);
            let digest = compute_chat_state_digest(&vars_json, &scene_json, Some(&raw));
            exec(
                tx,
                "INSERT OR REPLACE INTO chat_state_versions
                    (workspace_key, state_id, parent_state_id, run_id,
                     variables_json, scene_working_set_json, persist_manifest_json,
                     content_digest, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    workspace_key,
                    state_id,
                    parent_state_id,
                    run_id,
                    vars_json,
                    scene_json,
                    raw,
                    digest,
                    created_at_ms
                ],
                "Apply sync chat_state_version manifest",
            )?;
        }
        SyncTarget::AgentChatStateVersion {
            workspace_key,
            state_id,
        } => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            let doc: SyncChatStateVersionDoc = serde_json::from_str(&raw).map_err(|e| {
                DomainError::InvalidData(format!("Invalid sync chat state version: {e}"))
            })?;
            let vars_json = serde_json::to_string(&doc.variables).map_err(|e| {
                DomainError::InternalError(format!("Serialize sync chat state variables: {e}"))
            })?;
            let scene_json = serde_json::to_string(&doc.scene_working_set).map_err(|e| {
                DomainError::InternalError(format!("Serialize sync scene working set: {e}"))
            })?;
            let existing: Option<(Option<String>, Option<String>, Option<String>)> =
                query_optional(
                    tx,
                    "SELECT parent_state_id, run_id, persist_manifest_json
                     FROM chat_state_versions
                     WHERE workspace_key = ?1 AND state_id = ?2",
                    params![workspace_key, state_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    "Read existing chat_state_version manifest during state sync",
                )?;
            let (existing_parent, existing_run, existing_manifest) =
                existing.unwrap_or((None, None, None));
            let parent_state_id = doc
                .parent_state_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or(existing_parent);
            let run_id = doc
                .run_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or(existing_run);
            let created_at_ms = if doc.created_at_ms > 0 {
                doc.created_at_ms
            } else {
                mtime_ms
            };
            let digest =
                compute_chat_state_digest(&vars_json, &scene_json, existing_manifest.as_deref());
            exec(
                tx,
                "INSERT OR REPLACE INTO chat_state_versions
                    (workspace_key, state_id, parent_state_id, run_id,
                     variables_json, scene_working_set_json, persist_manifest_json,
                     content_digest, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    workspace_key,
                    state_id,
                    parent_state_id,
                    run_id,
                    vars_json,
                    scene_json,
                    existing_manifest,
                    digest,
                    created_at_ms
                ],
                "Apply sync chat_state_version state",
            )?;
        }
    }
    Ok(())
}

fn apply_world_info_l1_overlay_upsert_in_tx(
    tx: &Transaction<'_>,
    relative_path: &str,
    book_name: &str,
    bytes: &[u8],
    mtime_ms: i64,
    stage_unmatched: bool,
) -> Result<(), DomainError> {
    let raw = validate_utf8_json(relative_path, bytes)?;
    let doc: WorldInfoL1OverlayDoc = serde_json::from_str(&raw).map_err(|e| {
        DomainError::InvalidData(format!("Invalid sync world info L1 overlay: {e}"))
    })?;
    for (entry_key, entry) in &doc.entries {
        if !matches!(entry.l1_source.as_str(), "manual" | "llm") {
            return Err(DomainError::InvalidData(format!(
                "Unsupported sync L1 source '{}' for {book_name}/{entry_key}",
                entry.l1_source
            )));
        }
        if entry.l1_card.trim().is_empty() {
            return Err(DomainError::InvalidData(format!(
                "Empty sync L1 card for {book_name}/{entry_key}"
            )));
        }
    }

    let book_exists: Option<i64> = query_optional(
        tx,
        "SELECT 1 FROM world_books WHERE name = ?1",
        [book_name],
        |r| r.get(0),
        "Check world_book existence for L1 overlay",
    )?;
    let pending_key = pending_world_l1_key(book_name);
    if book_exists.is_none() {
        if stage_unmatched {
            // Sidecar arrived in an earlier sync batch before `<book>.json`; stage it until the book lands.
            exec(
                tx,
                "INSERT OR REPLACE INTO native_settings (key, raw_json, updated_at_ms)
                 VALUES (?1, ?2, ?3)",
                params![pending_key, raw, mtime_ms],
                "Stage pending world L1 overlay",
            )?;
        }
        return Ok(());
    }
    exec(
        tx,
        "DELETE FROM native_settings WHERE key = ?1",
        [&pending_key],
        "Clear applied pending world L1 overlay",
    )?;

    let rows: Vec<(String, String, String, String, i64, String, String)> = {
        let mut stmt = tx
            .prepare(
                "SELECT entry_key, comment, keys_json, content, token_count, content_sha256, l1_source
                 FROM world_entries
                 WHERE book_name = ?1",
            )
            .map_err(|e| map_sqlite_error("Prepare read world_entries for L1 overlay", e))?;
        let mapped = stmt
            .query_map([book_name], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                ))
            })
            .map_err(|e| map_sqlite_error("Query world_entries for L1 overlay", e))?;
        mapped
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| map_sqlite_error("Read world_entry row for L1 overlay", e))?
    };

    let mut matched_keys = std::collections::HashSet::<String>::with_capacity(rows.len());
    for (entry_key, comment, keys_json, content, token_count, content_sha256, current_source) in
        rows
    {
        if let Some(overlay) = doc.entries.get(&entry_key)
            && (overlay.l1_content_sha256.is_empty() || overlay.l1_content_sha256 == content_sha256)
        {
            matched_keys.insert(entry_key.clone());
            exec(
                tx,
                "UPDATE world_entries
                 SET l1_card = ?1, l1_source = ?2, l1_content_sha256 = ?3, updated_at_ms = ?4
                 WHERE book_name = ?5 AND entry_key = ?6",
                params![
                    overlay.l1_card,
                    overlay.l1_source,
                    content_sha256,
                    mtime_ms,
                    book_name,
                    entry_key
                ],
                "Apply sync world_entry L1 overlay",
            )?;
        } else if current_source != "auto" {
            let keys: Vec<String> = serde_json::from_str(&keys_json).unwrap_or_default();
            let auto_l1 = build_l1_card(&comment, &keys, &content, token_count.max(0) as usize);
            exec(
                tx,
                "UPDATE world_entries
                 SET l1_card = ?1, l1_source = 'auto', l1_content_sha256 = ?2, updated_at_ms = ?3
                 WHERE book_name = ?4 AND entry_key = ?5",
                params![auto_l1, content_sha256, mtime_ms, book_name, entry_key],
                "Revert removed sync world_entry L1 overlay to auto",
            )?;
        }
    }
    if stage_unmatched {
        let unmatched: BTreeMap<String, WorldInfoL1OverlayEntry> = doc
            .entries
            .into_iter()
            .filter(|(k, _)| !matched_keys.contains(k))
            .collect();
        if !unmatched.is_empty() {
            let pending_doc = WorldInfoL1OverlayDoc { entries: unmatched };
            let pending_raw = serde_json::to_string(&pending_doc).map_err(|e| {
                DomainError::InternalError(format!("Serialize pending world L1 overlay: {e}"))
            })?;
            exec(
                tx,
                "INSERT OR REPLACE INTO native_settings (key, raw_json, updated_at_ms)
                 VALUES (?1, ?2, ?3)",
                params![pending_key, pending_raw, mtime_ms],
                "Stage unmatched world L1 overlay entries",
            )?;
        }
    }
    Ok(())
}

fn revert_world_info_l1_to_auto_in_tx(
    tx: &Transaction<'_>,
    book_name: &str,
    mtime_ms: Option<i64>,
) -> Result<(), DomainError> {
    let rows: Vec<(String, String, String, String, i64, String, i64)> = {
        let mut stmt = tx
            .prepare(
                "SELECT entry_key, comment, keys_json, content, token_count, content_sha256, updated_at_ms
                 FROM world_entries
                 WHERE book_name = ?1 AND l1_source != 'auto'",
            )
            .map_err(|e| map_sqlite_error("Prepare read manual world_entries for L1 delete", e))?;
        let mapped = stmt
            .query_map([book_name], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, i64>(6)?,
                ))
            })
            .map_err(|e| map_sqlite_error("Query manual world_entries for L1 delete", e))?;
        mapped
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| map_sqlite_error("Read manual world_entry row for L1 delete", e))?
    };

    for (entry_key, comment, keys_json, content, token_count, content_sha256, existing_mtime) in
        rows
    {
        let keys: Vec<String> = serde_json::from_str(&keys_json).unwrap_or_default();
        let auto_l1 = build_l1_card(&comment, &keys, &content, token_count.max(0) as usize);
        exec(
            tx,
            "UPDATE world_entries
             SET l1_card = ?1, l1_source = 'auto', l1_content_sha256 = ?2, updated_at_ms = ?3
             WHERE book_name = ?4 AND entry_key = ?5",
            params![
                auto_l1,
                content_sha256,
                mtime_ms.unwrap_or(existing_mtime),
                book_name,
                entry_key
            ],
            "Revert deleted sync world_entry L1 overlay to auto",
        )?;
    }
    Ok(())
}

fn ensure_agent_run_placeholder_in_tx(
    tx: &Transaction<'_>,
    workspace_key: &str,
    run_id: &str,
    mtime_ms: i64,
) -> Result<(), DomainError> {
    tx.execute(
        "INSERT OR IGNORE INTO agent_runs (
            run_id, scope_kind, scope_id, session_id, status,
            created_at_ms, updated_at_ms, raw_json
         ) VALUES (?1, 'chat', ?2, NULL, 'unknown', ?3, ?3, '{}')",
        params![run_id, workspace_key, mtime_ms],
    )
    .map_err(|e| map_sqlite_error("Ensure agent_run placeholder", e))?;
    Ok(())
}

fn apply_agent_run_upsert_in_tx(
    tx: &Transaction<'_>,
    relative_path: &str,
    workspace_key: &str,
    run_id: &str,
    kind: AgentRunFileKind<'_>,
    bytes: &[u8],
    mtime_ms: i64,
) -> Result<(), DomainError> {
    match kind {
        AgentRunFileKind::RunJson => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            let (status, created_at_ms, updated_at_ms) =
                parse_agent_run_header_meta(&raw, mtime_ms, relative_path)?;
            exec(
                tx,
                "INSERT INTO agent_runs (
                    run_id, scope_kind, scope_id, session_id, status,
                    created_at_ms, updated_at_ms, raw_json
                 ) VALUES (?1, 'chat', ?2, NULL, ?3, ?4, ?5, ?6)
                 ON CONFLICT(run_id) DO UPDATE SET
                    scope_kind = 'chat',
                    scope_id = excluded.scope_id,
                    status = excluded.status,
                    created_at_ms = CASE
                        WHEN agent_runs.raw_json = '{}' THEN excluded.created_at_ms
                        ELSE agent_runs.created_at_ms
                    END,
                    updated_at_ms = excluded.updated_at_ms,
                    raw_json = excluded.raw_json,
                    summary_json = NULL",
                params![
                    run_id,
                    workspace_key,
                    status,
                    created_at_ms,
                    updated_at_ms,
                    raw
                ],
                "Apply sync agent_run",
            )?;
        }
        AgentRunFileKind::EventsJsonl => {
            ensure_agent_run_placeholder_in_tx(tx, workspace_key, run_id, mtime_ms)?;
            let text = std::str::from_utf8(bytes).map_err(|e| {
                DomainError::InvalidData(format!("Sync events {relative_path} not UTF-8: {e}"))
            })?;
            exec(
                tx,
                "DELETE FROM agent_run_events WHERE run_id = ?1",
                [run_id],
                "Clear agent_run_events",
            )?;
            let _ = insert_agent_run_events_jsonl_in_tx(tx, run_id, text, relative_path)?;
            exec(
                tx,
                "UPDATE agent_runs SET summary_json = NULL WHERE run_id = ?1",
                [run_id],
                "Clear stale agent_run summary_json",
            )?;
        }
        other @ (AgentRunFileKind::ManifestJson
        | AgentRunFileKind::CheckpointLatest
        | AgentRunFileKind::InputPrompt
        | AgentRunFileKind::InputProfile
        | AgentRunFileKind::InputPersist
        | AgentRunFileKind::Invocation(_)
        | AgentRunFileKind::Task(_)) => {
            ensure_agent_run_placeholder_in_tx(tx, workspace_key, run_id, mtime_ms)?;
            let raw = validate_utf8_json(relative_path, bytes)?;
            if let Some((col, label)) = other.column() {
                exec(
                    tx,
                    &format!("UPDATE agent_runs SET {col} = ?1 WHERE run_id = ?2"),
                    params![raw, run_id],
                    &format!("Apply sync agent_run {label}"),
                )?;
            } else if let Some((table, id_col, child_id, label)) = other.child_table() {
                exec(
                    tx,
                    &format!(
                        "INSERT OR REPLACE INTO {table} (run_id, {id_col}, raw_json) VALUES (?1, ?2, ?3)"
                    ),
                    params![run_id, child_id, raw],
                    &format!("Apply sync {label}"),
                )?;
            }
        }
    }
    Ok(())
}

fn apply_delete_in_tx(tx: &Transaction<'_>, relative_path: &str) -> Result<(), DomainError> {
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
        }
        SyncTarget::NativeSetting(key) => {
            tx.execute("DELETE FROM native_settings WHERE key = ?1", [key])
                .map_err(|e| map_sqlite_error("Delete sync native_settings", e))?;
        }
        SyncTarget::Secrets => {
            tx.execute("DELETE FROM secrets WHERE id = 1", [])
                .map_err(|e| map_sqlite_error("Delete sync secrets", e))?;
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
            exec(
                tx,
                "DELETE FROM world_books WHERE name = ?1",
                [name],
                "Delete sync world_book",
            )?;
            exec(
                tx,
                "DELETE FROM native_settings WHERE key = ?1",
                [pending_world_l1_key(name)],
                "Delete pending world L1 overlay for deleted book",
            )?;
        }
        SyncTarget::WorldInfoL1Overlay { name } => {
            exec(
                tx,
                "DELETE FROM native_settings WHERE key = ?1",
                [pending_world_l1_key(name)],
                "Delete pending world L1 overlay",
            )?;
            revert_world_info_l1_to_auto_in_tx(tx, name, None)?;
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
        SyncTarget::AgentRunIndex => {}
        SyncTarget::AgentRunFile { run_id, kind, .. } => match kind {
            AgentRunFileKind::RunJson => {
                tx.execute("DELETE FROM agent_runs WHERE run_id = ?1", [run_id])
                    .map_err(|e| map_sqlite_error("Delete sync agent_run", e))?;
            }
            AgentRunFileKind::EventsJsonl => {
                tx.execute("DELETE FROM agent_run_events WHERE run_id = ?1", [run_id])
                    .map_err(|e| map_sqlite_error("Delete sync agent_run_events", e))?;
                exec(
                    tx,
                    "UPDATE agent_runs SET summary_json = NULL WHERE run_id = ?1",
                    [run_id],
                    "Clear stale agent_run summary_json",
                )?;
            }
            other @ (AgentRunFileKind::ManifestJson
            | AgentRunFileKind::CheckpointLatest
            | AgentRunFileKind::InputPrompt
            | AgentRunFileKind::InputProfile
            | AgentRunFileKind::InputPersist
            | AgentRunFileKind::Invocation(_)
            | AgentRunFileKind::Task(_)) => {
                if let Some((col, label)) = other.column() {
                    exec(
                        tx,
                        &format!("UPDATE agent_runs SET {col} = NULL WHERE run_id = ?1"),
                        [run_id],
                        &format!("Delete sync agent_run {label}"),
                    )?;
                } else if let Some((table, id_col, child_id, label)) = other.child_table() {
                    exec(
                        tx,
                        &format!("DELETE FROM {table} WHERE run_id = ?1 AND {id_col} = ?2"),
                        params![run_id, child_id],
                        &format!("Delete sync {label}"),
                    )?;
                }
            }
        },
        SyncTarget::AgentPersistentStateManifest {
            workspace_key,
            state_id,
        } => {
            let existing: Option<(String, String)> = query_optional(
                tx,
                "SELECT variables_json, scene_working_set_json
                 FROM chat_state_versions
                 WHERE workspace_key = ?1 AND state_id = ?2",
                params![workspace_key, state_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
                "Read chat_state_version before deleting manifest",
            )?;
            if let Some((vars_json, scene_json)) = existing {
                if has_non_empty_chat_state_payload(&vars_json, &scene_json) {
                    let digest = compute_chat_state_digest(&vars_json, &scene_json, None);
                    exec(
                        tx,
                        "UPDATE chat_state_versions
                         SET persist_manifest_json = NULL, content_digest = ?3
                         WHERE workspace_key = ?1 AND state_id = ?2",
                        params![workspace_key, state_id, digest],
                        "Clear sync chat_state_version manifest",
                    )?;
                } else {
                    exec(
                        tx,
                        "DELETE FROM chat_state_versions
                         WHERE workspace_key = ?1 AND state_id = ?2",
                        params![workspace_key, state_id],
                        "Delete sync chat_state_version",
                    )?;
                }
            }
        }
        SyncTarget::AgentChatStateVersion {
            workspace_key,
            state_id,
        } => {
            let existing_manifest: Option<Option<String>> = query_optional(
                tx,
                "SELECT persist_manifest_json
                 FROM chat_state_versions
                 WHERE workspace_key = ?1 AND state_id = ?2",
                params![workspace_key, state_id],
                |r| r.get(0),
                "Read chat_state_version before deleting state",
            )?;
            if let Some(Some(manifest)) = existing_manifest {
                let digest = compute_chat_state_digest("{}", "{}", Some(&manifest));
                exec(
                    tx,
                    "UPDATE chat_state_versions
                     SET variables_json = '{}', scene_working_set_json = '{}', content_digest = ?3
                     WHERE workspace_key = ?1 AND state_id = ?2",
                    params![workspace_key, state_id, digest],
                    "Clear sync chat_state_version state payload",
                )?;
            } else {
                exec(
                    tx,
                    "DELETE FROM chat_state_versions
                     WHERE workspace_key = ?1 AND state_id = ?2",
                    params![workspace_key, state_id],
                    "Delete sync chat_state_version",
                )?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use tt_adapter_storage_core::commit_stage::PageGeneration;
    use tt_adapter_storage_core::repositories::SqliteChatRepository;
    use tt_adapter_storage_core::sqlite::SqliteLibrary;
    use tt_domain::errors::DomainError;
    use tt_domain::models::settings::ChatBackupSettings;
    use tt_ports::repositories::chat_commit_repository::{
        ChatCommitOperation, ChatCommitRepository, ChatCommitTarget,
    };
    use tt_ports::repositories::chat_repository::ChatRepository;
    use tt_ports::repositories::group_chat_repository::GroupChatRepository;
    use tt_ports::sync::{SyncPrimaryStorageProjection, SyncProjectedMutation};

    use super::SqliteSyncProjection;
    use crate::sqlite_migration::import_flat_directory_overlay;

    async fn commit_payload(repo: &SqliteChatRepository, target: ChatCommitTarget, bytes: &[u8]) {
        let begin = repo
            .begin(
                target,
                ChatCommitOperation::Payload {
                    force: false,
                    cold_source: None,
                },
            )
            .await
            .unwrap();
        repo.append(&begin.session_id, 0, bytes).await.unwrap();
        repo.finish(&begin.session_id, bytes.len() as u64)
            .await
            .unwrap();
    }

    fn read_revision(lib: &SqliteLibrary, kind: &str, owner: &str, stem: &str) -> i64 {
        lib.with_read(|conn| {
            conn.query_row(
                "SELECT revision FROM chats WHERE kind = ?1 AND owner_key = ?2 AND file_name = ?3",
                tt_adapter_storage_core::sqlite::rusqlite::params![kind, owner, stem],
                |r| r.get(0),
            )
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("read rev", e))
        })
        .expect("read rev")
    }

    #[tokio::test]
    async fn shared_chat_upsert_bumps_revision_once_and_invalidates_same_size_cursors() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo = SqliteChatRepository::new(
            Arc::clone(&lib),
            ChatBackupSettings::default(),
            Arc::new(PageGeneration::default()),
            1024 * 1024,
        );
        let projection = SqliteSyncProjection::new(Arc::clone(&lib));

        // Exact equal-byte-length JSONL payloads (same byte_size!) for both character & group chats.
        let v1 = "{\"chat_metadata\":{\"integrity\":\"id-1\"}}\n{\"name\":\"A\",\"mes\":\"msg-1111\"}\n{\"name\":\"A\",\"mes\":\"msg-2222\"}\n{\"name\":\"A\",\"mes\":\"msg-3333\"}\n";
        let v2 = "{\"chat_metadata\":{\"integrity\":\"id-1\"}}\n{\"name\":\"A\",\"mes\":\"msg-AAAA\"}\n{\"name\":\"A\",\"mes\":\"msg-BBBB\"}\n{\"name\":\"A\",\"mes\":\"msg-CCCC\"}\n";
        let v3 = "{\"chat_metadata\":{\"integrity\":\"id-1\"}}\n{\"name\":\"A\",\"mes\":\"msg-XXXX\"}\n{\"name\":\"A\",\"mes\":\"msg-YYYY\"}\n{\"name\":\"A\",\"mes\":\"msg-ZZZZ\"}\n";
        let v4 = "{\"chat_metadata\":{\"integrity\":\"id-1\"}}\n{\"name\":\"A\",\"mes\":\"msg-9999\"}\n{\"name\":\"A\",\"mes\":\"msg-8888\"}\n{\"name\":\"A\",\"mes\":\"msg-7777\"}\n";
        assert_eq!(v1.len(), v2.len());
        assert_eq!(v1.len(), v3.len());
        assert_eq!(v1.len(), v4.len());

        // 1. Character chat: normal save increments revision by exact +1 (1 -> 2, NOT 3).
        let char_target = ChatCommitTarget::Character {
            character_id: "Alice".to_string(),
            file_name: "story".to_string(),
        };
        commit_payload(&repo, char_target.clone(), v1.as_bytes()).await;
        assert_eq!(read_revision(&lib, "character", "Alice", "story"), 1);
        commit_payload(&repo, char_target, v2.as_bytes()).await;
        assert_eq!(read_revision(&lib, "character", "Alice", "story"), 2);

        // Tail cursor issued at rev 2; same-size sync upsert bumps rev -> 3 and MUST invalidate cursor.
        let char_tail = repo
            .get_chat_payload_tail_lines("Alice", "story", 1)
            .await
            .unwrap();
        projection
            .apply_mutations(
                &[SyncProjectedMutation::Upsert {
                    relative_path: "default-user/chats/Alice/story.jsonl".to_string(),
                    bytes: v3.as_bytes().to_vec(),
                    modified_ms: 2_000,
                }],
                true,
            )
            .unwrap();
        assert_eq!(read_revision(&lib, "character", "Alice", "story"), 3);
        let char_sync_err = repo
            .get_chat_payload_before_lines("Alice", "story", char_tail.cursor, 1)
            .await
            .unwrap_err();
        assert!(matches!(char_sync_err, DomainError::InvalidData(_)));

        // Same-size archive overlay import bumps rev -> 4 and MUST invalidate fresh rev-3 cursor.
        let char_tail_3 = repo
            .get_chat_payload_tail_lines("Alice", "story", 1)
            .await
            .unwrap();
        let overlay = tempfile::tempdir().unwrap();
        fs::create_dir_all(overlay.path().join("default-user/chats/Alice")).unwrap();
        fs::write(
            overlay.path().join("default-user/chats/Alice/story.jsonl"),
            v4,
        )
        .unwrap();
        import_flat_directory_overlay(&lib, overlay.path()).unwrap();
        assert_eq!(read_revision(&lib, "character", "Alice", "story"), 4);
        let char_overlay_err = repo
            .get_chat_payload_before_lines("Alice", "story", char_tail_3.cursor, 1)
            .await
            .unwrap_err();
        assert!(matches!(char_overlay_err, DomainError::InvalidData(_)));

        // 2. Group chat: normal save (1 -> 2), same-size sync (2 -> 3), same-size overlay (3 -> 4).
        let group_target = ChatCommitTarget::Group {
            chat_id: "party".to_string(),
        };
        commit_payload(&repo, group_target.clone(), v1.as_bytes()).await;
        assert_eq!(read_revision(&lib, "group", "", "party"), 1);
        commit_payload(&repo, group_target, v2.as_bytes()).await;
        assert_eq!(read_revision(&lib, "group", "", "party"), 2);

        let group_tail = repo
            .get_group_chat_payload_tail_lines("party", 1)
            .await
            .unwrap();
        projection
            .apply_mutations(
                &[SyncProjectedMutation::Upsert {
                    relative_path: "default-user/group chats/party.jsonl".to_string(),
                    bytes: v3.as_bytes().to_vec(),
                    modified_ms: 2_000,
                }],
                true,
            )
            .unwrap();
        assert_eq!(read_revision(&lib, "group", "", "party"), 3);
        let group_sync_err = repo
            .get_group_chat_payload_before_lines("party", group_tail.cursor, 1)
            .await
            .unwrap_err();
        assert!(matches!(group_sync_err, DomainError::InvalidData(_)));

        let group_tail_3 = repo
            .get_group_chat_payload_tail_lines("party", 1)
            .await
            .unwrap();
        let overlay2 = tempfile::tempdir().unwrap();
        fs::create_dir_all(overlay2.path().join("default-user/group chats")).unwrap();
        fs::write(
            overlay2.path().join("default-user/group chats/party.jsonl"),
            v4,
        )
        .unwrap();
        import_flat_directory_overlay(&lib, overlay2.path()).unwrap();
        assert_eq!(read_revision(&lib, "group", "", "party"), 4);
        let group_overlay_err = repo
            .get_group_chat_payload_before_lines("party", group_tail_3.cursor, 1)
            .await
            .unwrap_err();
        assert!(matches!(group_overlay_err, DomainError::InvalidData(_)));
    }

    #[test]
    fn mirror_chat_backup_coalesces_physical_extensions_and_is_idempotent() {
        use tt_adapter_storage_core::sqlite::migration::sha256_hex;
        use tt_adapter_storage_core::sqlite::rusqlite::OptionalExtension;

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let projection = SqliteSyncProjection::new(Arc::clone(&lib));

        let read_backup_meta = |name: &str| -> Option<(String, String)> {
            lib.with_read(|conn| {
                conn.query_row(
                    "SELECT content_sig, last_message_preview FROM chat_backups WHERE file_name = ?1",
                    [name],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()
                .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("read backup", e))
            })
            .expect("query backup")
        };

        let v1 = "{\"chat_metadata\":{}}\n{\"name\":\"Alice\",\"mes\":\"backup-v1\"}\n";
        let v2 = "{\"chat_metadata\":{}}\n{\"name\":\"Alice\",\"mes\":\"backup-v2-plain\"}\n";
        let v3 = "{\"chat_metadata\":{}}\n{\"name\":\"Alice\",\"mes\":\"backup-v3-zst\"}\n";

        // Produce authentic `.jsonl.zst` payload for v3 via SQLite projection on a staging DB.
        let staging = tempfile::tempdir().expect("staging");
        let staging_lib = SqliteLibrary::open(staging.path()).expect("open staging");
        let staging_proj = SqliteSyncProjection::new(Arc::clone(&staging_lib));
        staging_proj
            .apply_mutations(
                &[SyncProjectedMutation::Upsert {
                    relative_path: "default-user/backups/chat_Alice_2026.jsonl".to_string(),
                    bytes: v3.as_bytes().to_vec(),
                    modified_ms: 3_000,
                }],
                true,
            )
            .unwrap();
        let v3_zst = staging_proj
            .project_selected(&|rel| rel.starts_with("default-user/backups/"), true)
            .unwrap()
            .into_iter()
            .find(|f| f.relative_path == "default-user/backups/chat_Alice_2026.jsonl.zst")
            .expect("projected zst")
            .bytes;

        // Seed initial backup in SQLite (stored compressed and projected as `.jsonl.zst`).
        projection
            .apply_mutations(
                &[SyncProjectedMutation::Upsert {
                    relative_path: "default-user/backups/chat_Alice_2026.jsonl".to_string(),
                    bytes: v1.as_bytes().to_vec(),
                    modified_ms: 1_000,
                }],
                true,
            )
            .unwrap();
        assert_eq!(
            read_backup_meta("chat_Alice_2026.jsonl"),
            Some((sha256_hex(v1.as_bytes()), "backup-v1".to_string()))
        );

        // 1. Mirror from legacy peer: sends `.jsonl` AND deletes `.jsonl.zst` in the same batch.
        let mirror_to_plain = vec![
            SyncProjectedMutation::Upsert {
                relative_path: "default-user/backups/chat_Alice_2026.jsonl".to_string(),
                bytes: v2.as_bytes().to_vec(),
                modified_ms: 2_000,
            },
            SyncProjectedMutation::Delete {
                relative_path: "default-user/backups/chat_Alice_2026.jsonl.zst".to_string(),
            },
        ];
        projection.apply_mutations(&mirror_to_plain, true).unwrap();
        assert_eq!(
            read_backup_meta("chat_Alice_2026.jsonl"),
            Some((sha256_hex(v2.as_bytes()), "backup-v2-plain".to_string())),
            "mirror delete of .jsonl.zst must not wipe freshly upserted .jsonl backup"
        );

        // Repeat identical Mirror batch -> idempotent, backup still intact.
        projection.apply_mutations(&mirror_to_plain, true).unwrap();
        assert_eq!(
            read_backup_meta("chat_Alice_2026.jsonl"),
            Some((sha256_hex(v2.as_bytes()), "backup-v2-plain".to_string()))
        );

        // 2. Mirror back in opposite direction: sends `.jsonl.zst` AND deletes `.jsonl`.
        let mirror_to_zst = vec![
            SyncProjectedMutation::Delete {
                relative_path: "default-user/backups/chat_Alice_2026.jsonl".to_string(),
            },
            SyncProjectedMutation::Upsert {
                relative_path: "default-user/backups/chat_Alice_2026.jsonl.zst".to_string(),
                bytes: v3_zst,
                modified_ms: 3_000,
            },
        ];
        projection.apply_mutations(&mirror_to_zst, true).unwrap();
        assert_eq!(
            read_backup_meta("chat_Alice_2026.jsonl"),
            Some((sha256_hex(v3.as_bytes()), "backup-v3-zst".to_string()))
        );

        // 3. Pure delete with no upsert removes the logical backup cleanly.
        projection
            .apply_mutations(
                &[SyncProjectedMutation::Delete {
                    relative_path: "default-user/backups/chat_Alice_2026.jsonl.zst".to_string(),
                }],
                true,
            )
            .unwrap();
        assert_eq!(read_backup_meta("chat_Alice_2026.jsonl"), None);
    }

    #[test]
    fn agent_run_index_projects_canonical_run_and_preserves_summary_cache() {
        use std::collections::BTreeMap;

        use tt_adapter_storage_core::sqlite::rusqlite::{OptionalExtension, params};

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let projection = SqliteSyncProjection::new(Arc::clone(&lib));

        let run_1 = r#"{"id":"run-1","workspaceId":"ws-1","status":"completed"}"#;
        let run_2 = r#"{"id":"run-2","workspaceId":"ws-1","status":"completed"}"#;
        let summary_2 = r#"{"schemaVersion":1,"runId":"run-2","sourceRunUpdatedAt":"2026-01-01T00:00:00Z","commitCount":1}"#;
        let index_path_1 = "_tauritavern/agent-workspaces/index/runs/run-1.json";
        let index_path_2 = "_tauritavern/agent-workspaces/index/runs/run-2.json";
        let run_path_1 = "_tauritavern/agent-workspaces/chats/ws-1/runs/run-1/run.json";
        let run_path_2 = "_tauritavern/agent-workspaces/chats/ws-1/runs/run-2/run.json";
        let events_path_2 = "_tauritavern/agent-workspaces/chats/ws-1/runs/run-2/events.jsonl";
        assert!(projection.owns_sync_path(index_path_1));

        lib.with_tx(|tx| {
            tx.execute(
                "INSERT INTO agent_runs
                    (run_id, scope_kind, scope_id, status, created_at_ms, updated_at_ms, raw_json, summary_json)
                 VALUES (?1, 'chat', 'ws-1', 'completed', 100, 1000, ?2, NULL),
                        (?3, 'chat', 'ws-1', 'completed', 200, 2000, ?4, ?5)",
                params!["run-1", run_1, "run-2", run_2, summary_2],
            )
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("seed runs", e))?;
            Ok(())
        })
        .unwrap();

        // Child-only sync creates a `{}` placeholder row that must not be projected as a run.
        projection
            .apply_mutations(
                &[SyncProjectedMutation::Upsert {
                    relative_path:
                        "_tauritavern/agent-workspaces/chats/ws-1/runs/run-ghost/manifest.json"
                            .to_string(),
                    bytes: br#"{"roots":[]}"#.to_vec(),
                    modified_ms: 500,
                }],
                true,
            )
            .unwrap();

        let is_journal = |rel: &str| {
            rel.starts_with("_tauritavern/agent-workspaces/index/runs/")
                || rel.ends_with("/run.json")
                || rel.ends_with("/events.jsonl")
        };
        let projected: BTreeMap<String, Vec<u8>> = projection
            .project_selected(&is_journal, true)
            .unwrap()
            .into_iter()
            .map(|f| (f.relative_path, f.bytes))
            .collect();
        assert_eq!(
            projected.get(run_path_1).map(Vec::as_slice),
            Some(run_1.as_bytes())
        );
        assert_eq!(
            projected.get(index_path_1).map(Vec::as_slice),
            Some(run_1.as_bytes())
        );
        assert_eq!(
            projected.get(run_path_2).map(Vec::as_slice),
            Some(run_2.as_bytes())
        );
        assert_eq!(
            projected.get(index_path_2).map(Vec::as_slice),
            Some(run_2.as_bytes()),
            "index/runs must project canonical AgentRun JSON instead of summary_json"
        );
        assert!(
            !projected
                .contains_key("_tauritavern/agent-workspaces/chats/ws-1/runs/run-ghost/run.json")
        );
        assert!(!projected.contains_key("_tauritavern/agent-workspaces/index/runs/run-ghost.json"));

        let read_run = |id: &str| -> Option<(String, Option<String>, i64)> {
            lib.with_read(|conn| {
                conn.query_row(
                    "SELECT raw_json, summary_json, created_at_ms FROM agent_runs WHERE run_id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("read run", e))
            })
            .unwrap()
        };

        // Incoming index upsert (canonical AgentRun) and index-only delete leave summary_json & row intact.
        projection
            .apply_mutations(
                &[SyncProjectedMutation::Upsert {
                    relative_path: index_path_2.to_string(),
                    bytes: run_2.as_bytes().to_vec(),
                    modified_ms: 2_500,
                }],
                true,
            )
            .unwrap();
        assert_eq!(
            read_run("run-2").and_then(|r| r.1),
            Some(summary_2.to_string())
        );

        projection
            .apply_mutations(
                &[SyncProjectedMutation::Delete {
                    relative_path: index_path_2.to_string(),
                }],
                true,
            )
            .unwrap();
        assert_eq!(
            read_run("run-2").and_then(|r| r.1),
            Some(summary_2.to_string())
        );

        // Invalid JSON in index/runs still fails fast.
        assert!(matches!(
            projection.apply_mutations(
                &[SyncProjectedMutation::Upsert {
                    relative_path: index_path_2.to_string(),
                    bytes: b"{bad".to_vec(),
                    modified_ms: 2_600,
                }],
                true,
            ),
            Err(DomainError::InvalidData(_))
        ));

        // Upserting events.jsonl invalidates the derived summary_json cache.
        projection
            .apply_mutations(
                &[SyncProjectedMutation::Upsert {
                    relative_path: events_path_2.to_string(),
                    bytes: b"{\"seq\":1,\"eventType\":\"done\"}\n".to_vec(),
                    modified_ms: 2_700,
                }],
                true,
            )
            .unwrap();
        assert_eq!(read_run("run-2").and_then(|r| r.1), None);

        // Re-seed stale summary_json, then upsert run.json: clears summary_json and keeps original
        // created_at_ms on real rows while replacing created_at_ms on `{}` placeholder rows.
        lib.with_tx(|tx| {
            tx.execute(
                "UPDATE agent_runs SET summary_json = ?1 WHERE run_id = 'run-2'",
                [summary_2],
            )
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("reseed summary", e))?;
            Ok(())
        })
        .unwrap();
        let run_2_updated = r#"{"id":"run-2","workspaceId":"ws-1","status":"failed"}"#;
        let run_ghost_real = r#"{"id":"run-ghost","workspaceId":"ws-1","status":"completed"}"#;
        projection
            .apply_mutations(
                &[
                    SyncProjectedMutation::Upsert {
                        relative_path: run_path_2.to_string(),
                        bytes: run_2_updated.as_bytes().to_vec(),
                        modified_ms: 3_000,
                    },
                    SyncProjectedMutation::Upsert {
                        relative_path:
                            "_tauritavern/agent-workspaces/chats/ws-1/runs/run-ghost/run.json"
                                .to_string(),
                        bytes: run_ghost_real.as_bytes().to_vec(),
                        modified_ms: 3_500,
                    },
                ],
                true,
            )
            .unwrap();
        assert_eq!(
            read_run("run-2"),
            Some((run_2_updated.to_string(), None, 200))
        );
        assert_eq!(
            read_run("run-ghost"),
            Some((run_ghost_real.to_string(), None, 3_500))
        );

        // Deleting run.json deletes the canonical agent_runs row.
        projection
            .apply_mutations(
                &[SyncProjectedMutation::Delete {
                    relative_path: run_path_1.to_string(),
                }],
                true,
            )
            .unwrap();
        assert_eq!(read_run("run-1"), None);
    }

    #[tokio::test]
    async fn agent_persistent_state_manifest_round_trips_and_validates_empty_vs_missing_files() {
        use tt_ports::repositories::workspace_repository::WorkspaceRepository;

        use crate::repositories::SqliteAgentRepository;

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let projection = SqliteSyncProjection::new(Arc::clone(&lib));
        let repo = SqliteAgentRepository::new(
            Arc::clone(&lib),
            temp.path().join("_tauritavern/agent-workspaces"),
        );

        let empty_path =
            "_tauritavern/agent-workspaces/chats/ws-1/persistent-states/state-empty/manifest.json";
        let files_path =
            "_tauritavern/agent-workspaces/chats/ws-1/persistent-states/state-files/manifest.json";
        assert!(projection.owns_sync_path(empty_path));
        assert!(!projection.owns_sync_path(
            "_tauritavern/agent-workspaces/chats/ws-1/persistent-states/state-empty/persist/note.md"
        ));
        assert!(!projection.owns_sync_path(
            "_tauritavern/agent-workspaces/chats/ws-1/persistent-states/state-empty/persist/manifest.json"
        ));
        assert!(!projection.owns_sync_path(
            "_tauritavern/agent-workspaces/chats/ws-1/persistent-states/.state-empty.tmp-1/manifest.json"
        ));

        let empty_manifest = r#"{"version":2,"stateId":"state-empty","runId":"run-1","createdAt":"2026-01-01T00:00:00Z","files":[],"directories":[],"changes":[]}"#;
        let files_manifest = r#"{"version":2,"stateId":"state-files","runId":"run-2","createdAt":"2026-01-01T00:00:00Z","files":[{"path":"persist/a.txt","sha256":"abc","bytes":3}],"directories":[],"changes":[]}"#;
        projection
            .apply_mutations(
                &[
                    SyncProjectedMutation::Upsert {
                        relative_path: empty_path.to_string(),
                        bytes: empty_manifest.as_bytes().to_vec(),
                        modified_ms: 4_000,
                    },
                    SyncProjectedMutation::Upsert {
                        relative_path: files_path.to_string(),
                        bytes: files_manifest.as_bytes().to_vec(),
                        modified_ms: 4_500,
                    },
                ],
                true,
            )
            .unwrap();

        let is_persist = |rel: &str| rel.contains("/persistent-states/");
        let projected = projection.project_selected(&is_persist, true).unwrap();
        assert_eq!(projected.len(), 2);
        assert_eq!(projected[0].relative_path, empty_path);
        assert_eq!(projected[0].bytes, empty_manifest.as_bytes());
        assert_eq!(projected[0].modified_ms, 4_000);
        assert!(
            projection
                .project_selected(&|_| false, true)
                .unwrap()
                .is_empty()
        );

        // Empty persistent state has no payload files, so it stays valid without an on-disk dir.
        repo.validate_persistent_state("ws-1", "state-empty")
            .await
            .unwrap();

        // Non-empty persistent state still fails fast when its payload directory is absent.
        let missing_err = repo
            .validate_persistent_state("ws-1", "state-files")
            .await
            .unwrap_err();
        assert!(
            missing_err
                .to_string()
                .contains("agent.persistent_state_not_found")
        );

        // Deleting the manifest removes it from SQLite and projection.
        projection
            .apply_mutations(
                &[SyncProjectedMutation::Delete {
                    relative_path: empty_path.to_string(),
                }],
                true,
            )
            .unwrap();
        assert!(
            repo.validate_persistent_state("ws-1", "state-empty")
                .await
                .unwrap_err()
                .to_string()
                .contains("agent.persistent_state_not_found")
        );
        assert_eq!(
            projection
                .project_selected(&is_persist, true)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn chat_state_versions_and_manifest_sync_round_trip_in_either_order() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let projection = SqliteSyncProjection::new(Arc::clone(&lib));

        let state_path =
            "_tauritavern/agent-workspaces/chats/ws-chat/persistent-states/state-v2/state.json";
        let manifest_path =
            "_tauritavern/agent-workspaces/chats/ws-chat/persistent-states/state-v2/manifest.json";
        assert!(projection.owns_sync_path(state_path));
        assert!(projection.owns_sync_path(manifest_path));

        let state_json = br#"{"parentStateId":"state-v1","runId":"run-9","variables":{"gold":42,"mood":"happy"},"sceneWorkingSet":{"timedWorldInfo":{"sticky":{"lore#1":3},"cooldown":{}},"activeAnchors":["tavern"],"persistentInjects":[]},"createdAtMs":7000}"#;
        let manifest_json = br#"{"version":2,"stateId":"state-v2","baseStateId":"state-v1","runId":"run-9","createdAt":"2026-01-01T00:00:00Z","files":[],"directories":[],"changes":[]}"#;

        // Apply state.json first, then manifest.json (must preserve variables & scene_working_set).
        projection
            .apply_mutations(
                &[SyncProjectedMutation::Upsert {
                    relative_path: state_path.to_string(),
                    bytes: state_json.to_vec(),
                    modified_ms: 7_000,
                }],
                true,
            )
            .unwrap();
        projection
            .apply_mutations(
                &[SyncProjectedMutation::Upsert {
                    relative_path: manifest_path.to_string(),
                    bytes: manifest_json.to_vec(),
                    modified_ms: 7_100,
                }],
                true,
            )
            .unwrap();

        let is_persist = |rel: &str| rel.contains("/persistent-states/");
        let projected = projection.project_selected(&is_persist, true).unwrap();
        assert_eq!(projected.len(), 2);
        let projected_state = projected
            .iter()
            .find(|f| f.relative_path == state_path)
            .expect("projected state.json");
        let parsed_state: serde_json::Value =
            serde_json::from_slice(&projected_state.bytes).unwrap();
        assert_eq!(parsed_state["parentStateId"], "state-v1");
        assert_eq!(parsed_state["variables"]["gold"], 42);
        assert_eq!(
            parsed_state["sceneWorkingSet"]["timedWorldInfo"]["sticky"]["lore#1"],
            3
        );
        assert_eq!(
            parsed_state["sceneWorkingSet"]["activeAnchors"][0],
            "tavern"
        );

        // Deleting manifest.json must keep the state payload intact; deleting state.json then removes the row.
        projection
            .apply_mutations(
                &[SyncProjectedMutation::Delete {
                    relative_path: manifest_path.to_string(),
                }],
                true,
            )
            .unwrap();
        let after_manifest_del = projection.project_selected(&is_persist, true).unwrap();
        assert_eq!(after_manifest_del.len(), 1);
        assert_eq!(after_manifest_del[0].relative_path, state_path);

        projection
            .apply_mutations(
                &[SyncProjectedMutation::Delete {
                    relative_path: state_path.to_string(),
                }],
                true,
            )
            .unwrap();
        assert!(
            projection
                .project_selected(&is_persist, true)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn world_info_l1_overlay_round_trips_applies_after_book_and_reverts_on_delete() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let projection = SqliteSyncProjection::new(Arc::clone(&lib));

        let book_path = "default-user/worlds/lore.json";
        let overlay_path = "default-user/worlds/.tauritavern/lore.l1.json";
        assert!(projection.owns_sync_path(book_path));
        assert!(projection.owns_sync_path(overlay_path));

        let long_content = "Ancient kingdom chronicle. ".repeat(60);
        let book_json = serde_json::json!({
            "entries": {
                "0": {
                    "uid": 0,
                    "key": ["kingdom"],
                    "comment": "Kingdom",
                    "content": long_content,
                    "constant": false,
                    "selective": true,
                    "disable": false,
                    "order": 100
                }
            }
        });
        let book_bytes = serde_json::to_vec(&book_json).unwrap();
        let overlay_bytes = serde_json::to_vec(&serde_json::json!({
            "entries": {
                "0": {
                    "l1Card": "Custom concise summary of the ancient kingdom",
                    "l1Source": "manual"
                }
            }
        }))
        .unwrap();

        // Feed overlay BEFORE book in the mutation batch; coalesce must apply book first.
        projection
            .apply_mutations(
                &[
                    SyncProjectedMutation::Upsert {
                        relative_path: overlay_path.to_string(),
                        bytes: overlay_bytes,
                        modified_ms: 8_500,
                    },
                    SyncProjectedMutation::Upsert {
                        relative_path: book_path.to_string(),
                        bytes: book_bytes,
                        modified_ms: 8_000,
                    },
                ],
                true,
            )
            .unwrap();

        let is_world = |rel: &str| rel.starts_with("default-user/worlds/");
        let projected = projection.project_selected(&is_world, true).unwrap();
        assert_eq!(projected.len(), 2);
        let overlay_file = projected
            .iter()
            .find(|f| f.relative_path == overlay_path)
            .expect("projected L1 overlay");
        let parsed_overlay: serde_json::Value =
            serde_json::from_slice(&overlay_file.bytes).unwrap();
        assert_eq!(
            parsed_overlay["entries"]["0"]["l1Card"],
            "Custom concise summary of the ancient kingdom"
        );
        assert_eq!(parsed_overlay["entries"]["0"]["l1Source"], "manual");

        // Deleting the overlay reverts the entry back to `auto` and stops emitting the sidecar.
        projection
            .apply_mutations(
                &[SyncProjectedMutation::Delete {
                    relative_path: overlay_path.to_string(),
                }],
                true,
            )
            .unwrap();
        let after_del = projection.project_selected(&is_world, true).unwrap();
        assert_eq!(after_del.len(), 1);
        assert_eq!(after_del[0].relative_path, book_path);

        let l1_source: String = lib
            .with_read(|conn| {
                conn.query_row(
                    "SELECT l1_source FROM world_entries WHERE book_name = 'lore' AND entry_key = '0'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| DomainError::InternalError(e.to_string()))
            })
            .unwrap();
        assert_eq!(l1_source, "auto");

        // Cross-batch out-of-order: overlay arrives in batch 1 before book arrives in batch 2.
        let cross_book_path = "default-user/worlds/chronicle.json";
        let cross_overlay_path = "default-user/worlds/.tauritavern/chronicle.l1.json";
        let cross_overlay_bytes = serde_json::to_vec(&serde_json::json!({
            "entries": {
                "0": {
                    "l1Card": "Staged L1 applied once book lands",
                    "l1Source": "llm"
                }
            }
        }))
        .unwrap();
        projection
            .apply_mutations(
                &[SyncProjectedMutation::Upsert {
                    relative_path: cross_overlay_path.to_string(),
                    bytes: cross_overlay_bytes,
                    modified_ms: 9_000,
                }],
                true,
            )
            .unwrap();
        projection
            .apply_mutations(
                &[SyncProjectedMutation::Upsert {
                    relative_path: cross_book_path.to_string(),
                    bytes: serde_json::to_vec(&book_json).unwrap(),
                    modified_ms: 9_100,
                }],
                true,
            )
            .unwrap();

        let (cross_src, cross_l1, pending_left): (String, String, i64) = lib
            .with_read(|conn| {
                let (src, card): (String, String) = conn
                    .query_row(
                        "SELECT l1_source, l1_card FROM world_entries WHERE book_name = 'chronicle' AND entry_key = '0'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(|e| DomainError::InternalError(e.to_string()))?;
                let pending: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM native_settings WHERE key = 'sync_pending_world_l1:chronicle'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| DomainError::InternalError(e.to_string()))?;
                Ok((src, card, pending))
            })
            .unwrap();
        assert_eq!(cross_src, "llm");
        assert_eq!(cross_l1, "Staged L1 applied once book lands");
        assert_eq!(pending_left, 0);
    }
}
