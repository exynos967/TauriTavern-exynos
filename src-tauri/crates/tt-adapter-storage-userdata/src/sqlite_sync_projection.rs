use std::sync::Arc;

use serde_json::Value;
use tt_adapter_storage_core::sqlite::migration::{
    import_chat_backup_bytes_in_tx, parse_chat_jsonl_records, sha256_hex, upsert_parsed_chat_in_tx,
};
use tt_adapter_storage_core::sqlite::rusqlite::{OptionalExtension, Transaction, params};
use tt_adapter_storage_core::sqlite::{SqliteLibrary, map_sqlite_error};
use tt_contracts::settings::{
    APPEARANCE_FILE, CORE_FILE, LAYOUT_FILE, PERSONA_STATE_FILE, PRESETS_FILE,
};
use tt_domain::errors::DomainError;
use tt_ports::sync::{SyncPrimaryStorageProjection, SyncProjectedFile, SyncProjectedMutation};

use crate::sqlite_migration::upsert_world_info_in_tx;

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
enum SyncTarget<'a> {
    SettingsSection(&'static str),
    NativeSetting(&'static str),
    Secrets,
    CharacterChat {
        owner_key: &'a str,
        stem: &'a str,
    },
    CharacterChatStore {
        owner_key: &'a str,
        owner_identity: &'a str,
        namespace: &'a str,
        entry_key: &'a str,
    },
    GroupChat {
        stem: &'a str,
    },
    GroupChatStore {
        owner_identity: &'a str,
        namespace: &'a str,
        entry_key: &'a str,
    },
    WorldInfo {
        name: &'a str,
    },
    Group {
        id: &'a str,
    },
    Theme {
        name: &'a str,
    },
    QuickReply {
        name: &'a str,
    },
    ChatBackup {
        file_name: &'a str,
    },
    SettingsSnapshot {
        id: &'a str,
    },
    AgentProfile {
        id: &'a str,
    },
    LlmConnection {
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
    AgentRunSummary {
        run_id: &'a str,
    },
    AgentRunFile {
        workspace_key: &'a str,
        run_id: &'a str,
        kind: AgentRunFileKind<'a>,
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
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() == 2 && !parts[0].starts_with('.') {
            if let Some(stem) = parts[1].strip_suffix(".jsonl")
                && !stem.is_empty()
            {
                return Some(SyncTarget::CharacterChat {
                    owner_key: parts[0],
                    stem,
                });
            }
        } else if parts.len() == 5
            && !parts[0].starts_with('.')
            && parts[1] == ".tauritavern"
            && let Some(entry_key) = parts[4].strip_suffix(".json")
            && !entry_key.is_empty()
        {
            return Some(SyncTarget::CharacterChatStore {
                owner_key: parts[0],
                owner_identity: parts[2],
                namespace: parts[3],
                entry_key,
            });
        }
        return None;
    }

    if let Some(rest) = relative_path.strip_prefix("default-user/group chats/") {
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() == 1 {
            if let Some(stem) = parts[0].strip_suffix(".jsonl")
                && !stem.is_empty()
            {
                return Some(SyncTarget::GroupChat { stem });
            }
        } else if parts.len() == 4
            && parts[0] == ".tauritavern"
            && let Some(entry_key) = parts[3].strip_suffix(".json")
            && !entry_key.is_empty()
        {
            return Some(SyncTarget::GroupChatStore {
                owner_identity: parts[1],
                namespace: parts[2],
                entry_key,
            });
        }
        return None;
    }

    if let Some(file) = relative_path.strip_prefix("default-user/worlds/") {
        if !file.contains('/')
            && let Some(name) = file.strip_suffix(".json")
            && !name.is_empty()
        {
            return Some(SyncTarget::WorldInfo { name });
        }
        return None;
    }

    if let Some(file) = relative_path.strip_prefix("default-user/groups/") {
        if !file.contains('/')
            && let Some(id) = file.strip_suffix(".json")
            && !id.is_empty()
        {
            return Some(SyncTarget::Group { id });
        }
        return None;
    }

    if let Some(file) = relative_path.strip_prefix("default-user/themes/") {
        if !file.contains('/')
            && let Some(name) = file.strip_suffix(".json")
            && !name.is_empty()
        {
            return Some(SyncTarget::Theme { name });
        }
        return None;
    }

    if let Some(file) = relative_path.strip_prefix("default-user/QuickReplies/") {
        if !file.contains('/')
            && let Some(name) = file.strip_suffix(".json")
            && !name.is_empty()
        {
            return Some(SyncTarget::QuickReply { name });
        }
        return None;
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

    if let Some(file) = relative_path.strip_prefix("_tauritavern/agent-profiles/profiles/") {
        if !file.contains('/')
            && let Some(id) = file.strip_suffix(".json")
            && !id.is_empty()
        {
            return Some(SyncTarget::AgentProfile { id });
        }
        return None;
    }

    if let Some(file) = relative_path.strip_prefix("_tauritavern/llm-connections/connections/") {
        if !file.contains('/')
            && let Some(id) = file.strip_suffix(".json")
            && !id.is_empty()
        {
            return Some(SyncTarget::LlmConnection { id });
        }
        return None;
    }

    if let Some(file) = relative_path.strip_prefix("_tauritavern/mcp/registrations/") {
        if !file.contains('/')
            && let Some(id) = file.strip_suffix(".json")
            && !id.is_empty()
        {
            return Some(SyncTarget::McpRegistration { id });
        }
        return None;
    }

    if let Some(file) = relative_path.strip_prefix("_tauritavern/mcp/catalogs/") {
        if !file.contains('/')
            && let Some(id) = file.strip_suffix(".json")
            && !id.is_empty()
        {
            return Some(SyncTarget::McpCatalog { id });
        }
        return None;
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

    if let Some(file) = relative_path.strip_prefix("_tauritavern/agent-workspaces/index/runs/") {
        if !file.contains('/')
            && let Some(run_id) = file.strip_suffix(".json")
            && !run_id.is_empty()
        {
            return Some(SyncTarget::AgentRunSummary { run_id });
        }
        return None;
    }

    if let Some(rest) = relative_path.strip_prefix("_tauritavern/agent-workspaces/chats/") {
        let parts: Vec<&str> = rest.split('/').collect();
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

    // Apply `agent_runs/run.json` upserts before child rows (`events`, `invocations`, `tasks`), then deletes.
    selected.sort_by_key(|&idx| {
        let priority = match &mutations[idx] {
            SyncProjectedMutation::Upsert { relative_path, .. } => {
                match parse_sync_target(relative_path) {
                    Some(SyncTarget::AgentRunFile {
                        kind: AgentRunFileKind::RunJson,
                        ..
                    }) => 0u8,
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
                if !include_path(&path) {
                    continue;
                }
                if let Some((raw, updated_at_ms)) = conn
                    .query_row(
                        "SELECT raw_json, updated_at_ms FROM settings_sections WHERE section = ?1",
                        [section],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Project settings_section", e))?
                {
                    files.push(SyncProjectedFile {
                        relative_path: path,
                        bytes: raw.into_bytes(),
                        modified_ms: non_negative_ms(updated_at_ms),
                    });
                }
            }

            // 2. Native settings
            for (key, full_rel) in NATIVE_SETTINGS {
                if !include_path(full_rel) {
                    continue;
                }
                if let Some((raw, updated_at_ms)) = conn
                    .query_row(
                        "SELECT raw_json, updated_at_ms FROM native_settings WHERE key = ?1",
                        [key],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Project native_settings", e))?
                {
                    files.push(SyncProjectedFile {
                        relative_path: full_rel.to_owned(),
                        bytes: raw.into_bytes(),
                        modified_ms: non_negative_ms(updated_at_ms),
                    });
                }
            }

            // 3. Secrets — strictly opt-in; never queried unless explicitly included
            if include_path("default-user/secrets.json")
                && let Some((raw, updated_at_ms)) = conn
                    .query_row(
                        "SELECT raw_json, updated_at_ms FROM secrets WHERE id = 1",
                        [],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Project secrets", e))?
            {
                files.push(SyncProjectedFile {
                    relative_path: "default-user/secrets.json".to_owned(),
                    bytes: raw.into_bytes(),
                    modified_ms: non_negative_ms(updated_at_ms),
                });
            }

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
                    if !include_path(&rel_path) {
                        continue;
                    }
                    files.push(SyncProjectedFile {
                        relative_path: rel_path,
                        bytes: raw.into_bytes(),
                        modified_ms: non_negative_ms(mtime),
                    });
                }
            }

            // 5. Worlds, Groups, Themes, QuickReplies, Agent Profiles, LLM Connections
            project_named_json_table(
                conn,
                "SELECT name, raw_json, updated_at_ms FROM world_infos ORDER BY name ASC",
                "default-user/worlds",
                include_path,
                &mut files,
            )?;
            project_named_json_table(
                conn,
                "SELECT id, raw_json, updated_at_ms FROM groups ORDER BY id ASC",
                "default-user/groups",
                include_path,
                &mut files,
            )?;
            project_named_json_table(
                conn,
                "SELECT name, raw_json, updated_at_ms FROM themes ORDER BY name ASC",
                "default-user/themes",
                include_path,
                &mut files,
            )?;
            project_named_json_table(
                conn,
                "SELECT name, raw_json, updated_at_ms FROM quick_replies ORDER BY name ASC",
                "default-user/QuickReplies",
                include_path,
                &mut files,
            )?;
            project_named_json_table(
                conn,
                "SELECT id, raw_json, updated_at_ms FROM agent_profiles ORDER BY id ASC",
                "_tauritavern/agent-profiles/profiles",
                include_path,
                &mut files,
            )?;
            project_named_json_table(
                conn,
                "SELECT id, raw_json, updated_at_ms FROM llm_connections ORDER BY id ASC",
                "_tauritavern/llm-connections/connections",
                include_path,
                &mut files,
            )?;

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
                    if include_path(&rel_path) {
                        files.push(SyncProjectedFile {
                            relative_path: rel_path,
                            bytes: payload,
                            modified_ms: non_negative_ms(created_at_ms),
                        });
                    }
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
                    if include_path(&rel_path) {
                        files.push(SyncProjectedFile {
                            relative_path: rel_path,
                            bytes: raw.into_bytes(),
                            modified_ms: non_negative_ms(created_at_ms),
                        });
                    }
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
                    let reg_path = format!("_tauritavern/mcp/registrations/{id}.json");
                    if include_path(&reg_path) {
                        files.push(SyncProjectedFile {
                            relative_path: reg_path,
                            bytes: raw.into_bytes(),
                            modified_ms: non_negative_ms(mtime),
                        });
                    }
                    if let Some(cat) = catalog {
                        let cat_path = format!("_tauritavern/mcp/catalogs/{id}.json");
                        if include_path(&cat_path) {
                            files.push(SyncProjectedFile {
                                relative_path: cat_path,
                                bytes: cat.into_bytes(),
                                modified_ms: non_negative_ms(mtime),
                            });
                        }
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
                    let rel_path = format!("_tauritavern/extension-store/{ns}/kv/{tbl}/{key}.json");
                    if include_path(&rel_path) {
                        files.push(SyncProjectedFile {
                            relative_path: rel_path,
                            bytes: raw.into_bytes(),
                            modified_ms: non_negative_ms(mtime),
                        });
                    }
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

fn project_named_json_table(
    conn: &tt_adapter_storage_core::sqlite::rusqlite::Connection,
    sql: &str,
    dir_prefix: &str,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let probe = format!("{dir_prefix}/_probe.json");
    if !include_path(&probe) {
        return Ok(());
    }
    let mut stmt = conn
        .prepare(sql)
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
        let rel_path = format!("{dir_prefix}/{key}.json");
        if include_path(&rel_path) {
            files.push(SyncProjectedFile {
                relative_path: rel_path,
                bytes: raw.into_bytes(),
                modified_ms: non_negative_ms(updated_at_ms),
            });
        }
    }
    Ok(())
}

fn project_chat_agent_runs(
    conn: &tt_adapter_storage_core::sqlite::rusqlite::Connection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
    files: &mut Vec<SyncProjectedFile>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT run_id, scope_id, updated_at_ms, raw_json, summary_json,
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
                r.get::<_, Option<String>>(9)?,
            ))
        })
        .map_err(|e| map_sqlite_error("Query project agent_runs", e))?;

    for row in rows {
        let (
            run_id,
            ws,
            updated_at_ms,
            raw_json,
            summary_json,
            checkpoint_json,
            manifest_json,
            input_prompt_json,
            input_profile_json,
            input_persist_json,
        ) = row.map_err(|e| map_sqlite_error("Read project agent_run", e))?;
        let mtime = non_negative_ms(updated_at_ms);
        let run_prefix = format!("_tauritavern/agent-workspaces/chats/{ws}/runs/{run_id}");

        for (rel_path, opt_raw) in [
            (format!("{run_prefix}/run.json"), Some(raw_json)),
            (
                format!("_tauritavern/agent-workspaces/index/runs/{run_id}.json"),
                summary_json,
            ),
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
            if let Some(raw) = opt_raw
                && include_path(&rel_path)
            {
                files.push(SyncProjectedFile {
                    relative_path: rel_path,
                    bytes: raw.into_bytes(),
                    modified_ms: mtime,
                });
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

        if include_path(&format!("{run_prefix}/invocations/_probe.json")) {
            let inv_rows = inv_stmt
                .query_map([&run_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(|e| map_sqlite_error("Query project agent_run_invocations", e))?;
            for inv in inv_rows {
                let (inv_id, raw) =
                    inv.map_err(|e| map_sqlite_error("Read project agent_run_invocation", e))?;
                let rel_path = format!("{run_prefix}/invocations/{inv_id}.json");
                if include_path(&rel_path) {
                    files.push(SyncProjectedFile {
                        relative_path: rel_path,
                        bytes: raw.into_bytes(),
                        modified_ms: mtime,
                    });
                }
            }
        }

        if include_path(&format!("{run_prefix}/tasks/_probe.json")) {
            let task_rows = task_stmt
                .query_map([&run_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(|e| map_sqlite_error("Query project agent_run_tasks", e))?;
            for task in task_rows {
                let (task_id, raw) =
                    task.map_err(|e| map_sqlite_error("Read project agent_run_task", e))?;
                let rel_path = format!("{run_prefix}/tasks/{task_id}.json");
                if include_path(&rel_path) {
                    files.push(SyncProjectedFile {
                        relative_path: rel_path,
                        bytes: raw.into_bytes(),
                        modified_ms: mtime,
                    });
                }
            }
        }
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
        SyncTarget::CharacterChat { owner_key, stem } => {
            let parsed = parse_chat_jsonl_records(bytes)?;
            upsert_parsed_chat_in_tx(tx, "character", owner_key, stem, &parsed, mtime_ms)?;
        }
        SyncTarget::CharacterChatStore {
            owner_key,
            owner_identity,
            namespace,
            entry_key,
        } => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            tx.execute(
                "INSERT OR REPLACE INTO chat_store_kv
                    (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
                 VALUES ('character', ?1, ?2, ?3, ?4, ?5, ?6)",
                params![owner_key, owner_identity, namespace, entry_key, raw, mtime_ms],
            )
            .map_err(|e| map_sqlite_error("Apply sync character chat_store_kv", e))?;
        }
        SyncTarget::GroupChat { stem } => {
            let parsed = parse_chat_jsonl_records(bytes)?;
            upsert_parsed_chat_in_tx(tx, "group", "", stem, &parsed, mtime_ms)?;
        }
        SyncTarget::GroupChatStore {
            owner_identity,
            namespace,
            entry_key,
        } => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            tx.execute(
                "INSERT OR REPLACE INTO chat_store_kv
                    (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
                 VALUES ('group', '', ?1, ?2, ?3, ?4, ?5)",
                params![owner_identity, namespace, entry_key, raw, mtime_ms],
            )
            .map_err(|e| map_sqlite_error("Apply sync group chat_store_kv", e))?;
        }
        SyncTarget::WorldInfo { name } => {
            let _ = upsert_world_info_in_tx(tx, name, bytes, mtime_ms)?;
        }
        SyncTarget::Group { id } => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            tx.execute(
                "INSERT OR REPLACE INTO groups (id, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                params![id, raw, mtime_ms],
            )
            .map_err(|e| map_sqlite_error("Apply sync group", e))?;
        }
        SyncTarget::Theme { name } => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            tx.execute(
                "INSERT OR REPLACE INTO themes (name, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                params![name, raw, mtime_ms],
            )
            .map_err(|e| map_sqlite_error("Apply sync theme", e))?;
        }
        SyncTarget::QuickReply { name } => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            tx.execute(
                "INSERT OR REPLACE INTO quick_replies (name, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                params![name, raw, mtime_ms],
            )
            .map_err(|e| map_sqlite_error("Apply sync quick_reply", e))?;
        }
        SyncTarget::ChatBackup { file_name } => {
            let _ = import_chat_backup_bytes_in_tx(tx, file_name, bytes, mtime_ms)?;
        }
        SyncTarget::SettingsSnapshot { id } => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            tx.execute(
                "INSERT OR REPLACE INTO settings_snapshots (id, created_at_ms, raw_json)
                 VALUES (?1, ?2, ?3)",
                params![id, mtime_ms, raw],
            )
            .map_err(|e| map_sqlite_error("Apply sync settings_snapshot", e))?;
        }
        SyncTarget::AgentProfile { id } => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            tx.execute(
                "INSERT OR REPLACE INTO agent_profiles (id, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                params![id, raw, mtime_ms],
            )
            .map_err(|e| map_sqlite_error("Apply sync agent_profile", e))?;
        }
        SyncTarget::LlmConnection { id } => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            tx.execute(
                "INSERT OR REPLACE INTO llm_connections (id, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                params![id, raw, mtime_ms],
            )
            .map_err(|e| map_sqlite_error("Apply sync llm_connection", e))?;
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
        SyncTarget::AgentRunSummary { run_id } => {
            let raw = validate_utf8_json(relative_path, bytes)?;
            tx.execute(
                "UPDATE agent_runs SET summary_json = ?1, updated_at_ms = MAX(updated_at_ms, ?2) WHERE run_id = ?3",
                params![raw, mtime_ms, run_id],
            )
            .map_err(|e| map_sqlite_error("Apply sync agent_run summary", e))?;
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
            let parsed: Value = serde_json::from_str(&raw).map_err(|e| {
                DomainError::InvalidData(format!("Invalid agent run JSON {relative_path}: {e}"))
            })?;
            let status = parsed
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let created_at_ms = parsed
                .get("created_at_ms")
                .or_else(|| parsed.get("createdAtMs"))
                .and_then(|v| v.as_i64())
                .unwrap_or(mtime_ms);
            let updated_at_ms = parsed
                .get("updated_at_ms")
                .or_else(|| parsed.get("updatedAtMs"))
                .and_then(|v| v.as_i64())
                .unwrap_or(mtime_ms);
            tx.execute(
                "INSERT INTO agent_runs (
                    run_id, scope_kind, scope_id, session_id, status,
                    created_at_ms, updated_at_ms, raw_json
                 ) VALUES (?1, 'chat', ?2, NULL, ?3, ?4, ?5, ?6)
                 ON CONFLICT(run_id) DO UPDATE SET
                    scope_kind = 'chat',
                    scope_id = excluded.scope_id,
                    status = excluded.status,
                    updated_at_ms = excluded.updated_at_ms,
                    raw_json = excluded.raw_json",
                params![
                    run_id,
                    workspace_key,
                    status,
                    created_at_ms,
                    updated_at_ms,
                    raw
                ],
            )
            .map_err(|e| map_sqlite_error("Apply sync agent_run", e))?;
        }
        AgentRunFileKind::EventsJsonl => {
            ensure_agent_run_placeholder_in_tx(tx, workspace_key, run_id, mtime_ms)?;
            let text = String::from_utf8(bytes.to_vec()).map_err(|e| {
                DomainError::InvalidData(format!("Sync events {relative_path} not UTF-8: {e}"))
            })?;
            tx.execute("DELETE FROM agent_run_events WHERE run_id = ?1", [run_id])
                .map_err(|e| map_sqlite_error("Clear agent_run_events", e))?;
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO agent_run_events (run_id, seq, invocation_id, raw_json)
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .map_err(|e| map_sqlite_error("Prepare sync agent_run_events", e))?;
            let mut seq_counter = 0i64;
            for line in text.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let val: Value = serde_json::from_str(trimmed).map_err(|e| {
                    DomainError::InvalidData(format!("Invalid event JSON in {relative_path}: {e}"))
                })?;
                seq_counter += 1;
                let seq = val
                    .get("seq")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(seq_counter);
                let invocation_id = val
                    .get("invocation_id")
                    .or_else(|| val.get("invocationId"))
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                stmt.execute(params![run_id, seq, invocation_id, trimmed])
                    .map_err(|e| map_sqlite_error("Insert sync agent_run_event", e))?;
            }
        }
        AgentRunFileKind::ManifestJson => {
            ensure_agent_run_placeholder_in_tx(tx, workspace_key, run_id, mtime_ms)?;
            let raw = validate_utf8_json(relative_path, bytes)?;
            tx.execute(
                "UPDATE agent_runs SET manifest_json = ?1 WHERE run_id = ?2",
                params![raw, run_id],
            )
            .map_err(|e| map_sqlite_error("Apply sync agent_run manifest", e))?;
        }
        AgentRunFileKind::CheckpointLatest => {
            ensure_agent_run_placeholder_in_tx(tx, workspace_key, run_id, mtime_ms)?;
            let raw = validate_utf8_json(relative_path, bytes)?;
            tx.execute(
                "UPDATE agent_runs SET checkpoint_json = ?1 WHERE run_id = ?2",
                params![raw, run_id],
            )
            .map_err(|e| map_sqlite_error("Apply sync agent_run checkpoint", e))?;
        }
        AgentRunFileKind::InputPrompt => {
            ensure_agent_run_placeholder_in_tx(tx, workspace_key, run_id, mtime_ms)?;
            let raw = validate_utf8_json(relative_path, bytes)?;
            tx.execute(
                "UPDATE agent_runs SET input_prompt_json = ?1 WHERE run_id = ?2",
                params![raw, run_id],
            )
            .map_err(|e| map_sqlite_error("Apply sync agent_run input prompt", e))?;
        }
        AgentRunFileKind::InputProfile => {
            ensure_agent_run_placeholder_in_tx(tx, workspace_key, run_id, mtime_ms)?;
            let raw = validate_utf8_json(relative_path, bytes)?;
            tx.execute(
                "UPDATE agent_runs SET input_profile_json = ?1 WHERE run_id = ?2",
                params![raw, run_id],
            )
            .map_err(|e| map_sqlite_error("Apply sync agent_run input profile", e))?;
        }
        AgentRunFileKind::InputPersist => {
            ensure_agent_run_placeholder_in_tx(tx, workspace_key, run_id, mtime_ms)?;
            let raw = validate_utf8_json(relative_path, bytes)?;
            tx.execute(
                "UPDATE agent_runs SET input_persist_json = ?1 WHERE run_id = ?2",
                params![raw, run_id],
            )
            .map_err(|e| map_sqlite_error("Apply sync agent_run input persist", e))?;
        }
        AgentRunFileKind::Invocation(inv_id) => {
            ensure_agent_run_placeholder_in_tx(tx, workspace_key, run_id, mtime_ms)?;
            let raw = validate_utf8_json(relative_path, bytes)?;
            tx.execute(
                "INSERT OR REPLACE INTO agent_run_invocations (run_id, invocation_id, raw_json)
                 VALUES (?1, ?2, ?3)",
                params![run_id, inv_id, raw],
            )
            .map_err(|e| map_sqlite_error("Apply sync agent_run_invocation", e))?;
        }
        AgentRunFileKind::Task(task_id) => {
            ensure_agent_run_placeholder_in_tx(tx, workspace_key, run_id, mtime_ms)?;
            let raw = validate_utf8_json(relative_path, bytes)?;
            tx.execute(
                "INSERT OR REPLACE INTO agent_run_tasks (run_id, task_id, raw_json)
                 VALUES (?1, ?2, ?3)",
                params![run_id, task_id, raw],
            )
            .map_err(|e| map_sqlite_error("Apply sync agent_run_task", e))?;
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
        SyncTarget::CharacterChat { owner_key, stem } => {
            tx.execute(
                "DELETE FROM chats WHERE kind = 'character' AND owner_key = ?1 AND file_name = ?2",
                params![owner_key, stem],
            )
            .map_err(|e| map_sqlite_error("Delete sync character chat", e))?;
        }
        SyncTarget::CharacterChatStore {
            owner_key,
            owner_identity,
            namespace,
            entry_key,
        } => {
            tx.execute(
                "DELETE FROM chat_store_kv
                 WHERE scope_kind = 'character' AND owner_key = ?1 AND owner_identity = ?2
                   AND namespace = ?3 AND entry_key = ?4",
                params![owner_key, owner_identity, namespace, entry_key],
            )
            .map_err(|e| map_sqlite_error("Delete sync character chat_store_kv", e))?;
        }
        SyncTarget::GroupChat { stem } => {
            tx.execute(
                "DELETE FROM chats WHERE kind = 'group' AND owner_key = '' AND file_name = ?1",
                [stem],
            )
            .map_err(|e| map_sqlite_error("Delete sync group chat", e))?;
        }
        SyncTarget::GroupChatStore {
            owner_identity,
            namespace,
            entry_key,
        } => {
            tx.execute(
                "DELETE FROM chat_store_kv
                 WHERE scope_kind = 'group' AND owner_key = '' AND owner_identity = ?1
                   AND namespace = ?2 AND entry_key = ?3",
                params![owner_identity, namespace, entry_key],
            )
            .map_err(|e| map_sqlite_error("Delete sync group chat_store_kv", e))?;
        }
        SyncTarget::WorldInfo { name } => {
            tx.execute("DELETE FROM world_infos WHERE name = ?1", [name])
                .map_err(|e| map_sqlite_error("Delete sync world_info", e))?;
        }
        SyncTarget::Group { id } => {
            tx.execute("DELETE FROM groups WHERE id = ?1", [id])
                .map_err(|e| map_sqlite_error("Delete sync group", e))?;
        }
        SyncTarget::Theme { name } => {
            tx.execute("DELETE FROM themes WHERE name = ?1", [name])
                .map_err(|e| map_sqlite_error("Delete sync theme", e))?;
        }
        SyncTarget::QuickReply { name } => {
            tx.execute("DELETE FROM quick_replies WHERE name = ?1", [name])
                .map_err(|e| map_sqlite_error("Delete sync quick_reply", e))?;
        }
        SyncTarget::ChatBackup { file_name } => {
            let logical = file_name.strip_suffix(".zst").unwrap_or(file_name);
            tx.execute("DELETE FROM chat_backups WHERE file_name = ?1", [logical])
                .map_err(|e| map_sqlite_error("Delete sync chat_backup", e))?;
        }
        SyncTarget::SettingsSnapshot { id } => {
            tx.execute("DELETE FROM settings_snapshots WHERE id = ?1", [id])
                .map_err(|e| map_sqlite_error("Delete sync settings_snapshot", e))?;
        }
        SyncTarget::AgentProfile { id } => {
            tx.execute("DELETE FROM agent_profiles WHERE id = ?1", [id])
                .map_err(|e| map_sqlite_error("Delete sync agent_profile", e))?;
        }
        SyncTarget::LlmConnection { id } => {
            tx.execute("DELETE FROM llm_connections WHERE id = ?1", [id])
                .map_err(|e| map_sqlite_error("Delete sync llm_connection", e))?;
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
        SyncTarget::AgentRunSummary { run_id } => {
            tx.execute(
                "UPDATE agent_runs SET summary_json = NULL WHERE run_id = ?1",
                [run_id],
            )
            .map_err(|e| map_sqlite_error("Delete sync agent_run summary", e))?;
        }
        SyncTarget::AgentRunFile { run_id, kind, .. } => match kind {
            AgentRunFileKind::RunJson => {
                tx.execute("DELETE FROM agent_runs WHERE run_id = ?1", [run_id])
                    .map_err(|e| map_sqlite_error("Delete sync agent_run", e))?;
            }
            AgentRunFileKind::EventsJsonl => {
                tx.execute("DELETE FROM agent_run_events WHERE run_id = ?1", [run_id])
                    .map_err(|e| map_sqlite_error("Delete sync agent_run_events", e))?;
            }
            AgentRunFileKind::ManifestJson => {
                tx.execute(
                    "UPDATE agent_runs SET manifest_json = NULL WHERE run_id = ?1",
                    [run_id],
                )
                .map_err(|e| map_sqlite_error("Delete sync agent_run manifest", e))?;
            }
            AgentRunFileKind::CheckpointLatest => {
                tx.execute(
                    "UPDATE agent_runs SET checkpoint_json = NULL WHERE run_id = ?1",
                    [run_id],
                )
                .map_err(|e| map_sqlite_error("Delete sync agent_run checkpoint", e))?;
            }
            AgentRunFileKind::InputPrompt => {
                tx.execute(
                    "UPDATE agent_runs SET input_prompt_json = NULL WHERE run_id = ?1",
                    [run_id],
                )
                .map_err(|e| map_sqlite_error("Delete sync agent_run input prompt", e))?;
            }
            AgentRunFileKind::InputProfile => {
                tx.execute(
                    "UPDATE agent_runs SET input_profile_json = NULL WHERE run_id = ?1",
                    [run_id],
                )
                .map_err(|e| map_sqlite_error("Delete sync agent_run input profile", e))?;
            }
            AgentRunFileKind::InputPersist => {
                tx.execute(
                    "UPDATE agent_runs SET input_persist_json = NULL WHERE run_id = ?1",
                    [run_id],
                )
                .map_err(|e| map_sqlite_error("Delete sync agent_run input persist", e))?;
            }
            AgentRunFileKind::Invocation(inv_id) => {
                tx.execute(
                    "DELETE FROM agent_run_invocations WHERE run_id = ?1 AND invocation_id = ?2",
                    params![run_id, inv_id],
                )
                .map_err(|e| map_sqlite_error("Delete sync agent_run_invocation", e))?;
            }
            AgentRunFileKind::Task(task_id) => {
                tx.execute(
                    "DELETE FROM agent_run_tasks WHERE run_id = ?1 AND task_id = ?2",
                    params![run_id, task_id],
                )
                .map_err(|e| map_sqlite_error("Delete sync agent_run_task", e))?;
            }
        },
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
}
