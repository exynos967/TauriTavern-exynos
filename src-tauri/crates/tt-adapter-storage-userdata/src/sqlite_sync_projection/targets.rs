use std::collections::BTreeMap;

use tt_adapter_storage_core::{ALL_PRESET_TYPES, validate_preset_name};
use tt_contracts::client_asset_paths::validate_path_segment;
use tt_contracts::settings::{
    APPEARANCE_FILE, CORE_FILE, LAYOUT_FILE, PERSONA_STATE_FILE, PRESETS_FILE,
};
use tt_domain::models::preset::PresetType;
use tt_domain::models::script::ScriptScopeKind;
use tt_ports::sync::SyncProjectedMutation;

use super::scripts::{SCRIPTS_SYNC_PREFIX, is_valid_owner_hash};
use crate::repositories::character_avatar_outbox::strip_png_extension_ci;

pub(super) const MCP_ZERO_FORK_SYNC_PREFIX: &str = "_tauritavern/extension-store/.tauritavern/mcp";
pub(super) const MCP_LEGACY_SYNC_PREFIX: &str = "_tauritavern/mcp";

pub(super) const SETTINGS_SECTIONS: [(&str, &str); 5] = [
    ("core", CORE_FILE),
    ("appearance", APPEARANCE_FILE),
    ("presets", PRESETS_FILE),
    ("layout", LAYOUT_FILE),
    ("persona_state", PERSONA_STATE_FILE),
];

pub(super) const NATIVE_SETTINGS: [(&str, &str); 2] = [
    ("tauritavern", "default-user/tauritavern-settings.json"),
    ("dynamic_theme", "default-user/settings/dynamic-theme.json"),
];

#[derive(Debug, Eq, PartialEq)]
pub(super) struct NamedJsonTable {
    pub(super) dir: &'static str,
    pub(super) table: &'static str,
    pub(super) key_col: &'static str,
    pub(super) label: &'static str,
}

pub(super) const NAMED_JSON_TABLES: [NamedJsonTable; 6] = [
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
        dir: "default-user/movingUI",
        table: "moving_ui_presets",
        key_col: "name",
        label: "moving_ui_preset",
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
pub(super) enum SyncTarget<'a> {
    SettingsSection(&'static str),
    NativeSetting(&'static str),
    Secrets,
    Character {
        stem: &'a str,
    },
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
    Preset {
        preset_type: PresetType,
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
    ScriptScope {
        scope_kind: ScriptScopeKind,
        owner_hash: Option<&'a str>,
    },
    ExtensionKv {
        namespace: &'a str,
        table_name: &'a str,
        entry_key: &'a str,
    },
    AgentRunIndex {
        run_id: &'a str,
    },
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
pub(super) enum AgentRunFileKind<'a> {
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
    pub(super) fn column(&self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::ManifestJson => Some(("manifest_json", "manifest")),
            Self::CheckpointLatest => Some(("checkpoint_json", "checkpoint")),
            Self::InputPrompt => Some(("input_prompt_json", "input prompt")),
            Self::InputProfile => Some(("input_profile_json", "input profile")),
            Self::InputPersist => Some(("input_persist_json", "input persist")),
            _ => None,
        }
    }

    pub(super) fn child_table(
        &self,
    ) -> Option<(&'static str, &'static str, &'a str, &'static str)> {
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

pub(super) fn parse_sync_target(relative_path: &str) -> Option<SyncTarget<'_>> {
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

    if let Some(file) = relative_path.strip_prefix("default-user/characters/")
        && !file.contains('/')
        && let Some(stem) = strip_png_extension_ci(file)
        && !stem.is_empty()
        && validate_path_segment(stem)
    {
        return Some(SyncTarget::Character { stem });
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

    if let Some(user_rest) = relative_path.strip_prefix("default-user/") {
        for preset_type in &ALL_PRESET_TYPES {
            if let Some(dir_rest) = user_rest.strip_prefix(preset_type.directory_name())
                && let Some(name) = json_stem_under(dir_rest, "/")
                && validate_preset_name(name).is_ok()
            {
                return Some(SyncTarget::Preset {
                    preset_type: preset_type.clone(),
                    name,
                });
            }
        }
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

    for mcp_prefix in [MCP_ZERO_FORK_SYNC_PREFIX, MCP_LEGACY_SYNC_PREFIX] {
        let reg_prefix = format!("{mcp_prefix}/registrations/");
        if let Some(id) = json_stem_under(relative_path, &reg_prefix) {
            return Some(SyncTarget::McpRegistration { id });
        }
        let cat_prefix = format!("{mcp_prefix}/catalogs/");
        if let Some(id) = json_stem_under(relative_path, &cat_prefix) {
            return Some(SyncTarget::McpCatalog { id });
        }
    }

    if let Some(rest) = relative_path.strip_prefix(&format!("{SCRIPTS_SYNC_PREFIX}/")) {
        if rest == "global.json" {
            return Some(SyncTarget::ScriptScope {
                scope_kind: ScriptScopeKind::Global,
                owner_hash: None,
            });
        }
        if let Some(hash) = json_stem_under(rest, "preset/")
            && is_valid_owner_hash(hash)
        {
            return Some(SyncTarget::ScriptScope {
                scope_kind: ScriptScopeKind::Preset,
                owner_hash: Some(hash),
            });
        }
        if let Some(hash) = json_stem_under(rest, "character/")
            && is_valid_owner_hash(hash)
        {
            return Some(SyncTarget::ScriptScope {
                scope_kind: ScriptScopeKind::Character,
                owner_hash: Some(hash),
            });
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

    if let Some(run_id) =
        json_stem_under(relative_path, "_tauritavern/agent-workspaces/index/runs/")
    {
        return Some(SyncTarget::AgentRunIndex { run_id });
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

fn logical_mutation_key(relative_path: &str) -> String {
    match parse_sync_target(relative_path) {
        Some(SyncTarget::Character { stem }) => format!("character:{stem}"),
        Some(SyncTarget::ChatBackup { file_name }) => {
            let logical = file_name.strip_suffix(".zst").unwrap_or(file_name);
            format!("chat_backup:{logical}")
        }
        Some(SyncTarget::McpRegistration { id }) => format!("mcp_registration:{id}"),
        Some(SyncTarget::McpCatalog { id }) => format!("mcp_catalog:{id}"),
        _ => format!("path:{relative_path}"),
    }
}

fn is_canonical_variant_path(path: &str) -> bool {
    path.ends_with(".zst")
        || path.starts_with(MCP_ZERO_FORK_SYNC_PREFIX)
        || (path.starts_with("default-user/characters/") && path.ends_with(".png"))
}

/// Coalesces mutations targeting the same logical SQLite record (notably `.jsonl`
/// and `.jsonl.zst` physical variants of the same `chat_backups` row, or legacy
/// `_tauritavern/mcp/...` and canonical zero-fork MCP paths during Mirror sync)
/// so an alternate-path delete never wipes out a freshly received upsert.
pub(super) fn coalesce_sync_mutations(mutations: &[SyncProjectedMutation]) -> Vec<usize> {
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
            }
            | SyncProjectedMutation::UpsertStaged {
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
            // Pick final authoritative source: newest modified_ms, preferring canonical physical
            // variants (`.zst` for backups, zero-fork prefix for MCP), then later batch idx.
            let winner_idx = state
                .active_upserts
                .into_iter()
                .max_by_key(|(path, (idx, modified_ms))| {
                    (*modified_ms, is_canonical_variant_path(path), *idx)
                })
                .map(|(_, (idx, _))| idx)
                .expect("non-empty active_upserts");
            selected.push(winner_idx);
        } else if let Some(del_idx) = state.last_delete_idx {
            selected.push(del_idx);
        }
    }

    // Apply parent rows (`characters`, `agent_runs/run.json`, `world_books`, `mcp_servers`
    // registrations) before child/overlay rows (notably `ScriptScope` so a same-batch
    // character upsert wipes prior ownership FIRST and then imports fresh synced scripts
    // without inheriting old device-local approvals), then deletes.
    selected.sort_by_key(|&idx| {
        let priority = match &mutations[idx] {
            SyncProjectedMutation::Upsert { relative_path, .. }
            | SyncProjectedMutation::UpsertStaged { relative_path, .. } => {
                match parse_sync_target(relative_path) {
                    Some(
                        SyncTarget::Character { .. }
                        | SyncTarget::AgentRunFile {
                            kind: AgentRunFileKind::RunJson,
                            ..
                        }
                        | SyncTarget::WorldInfo { .. }
                        | SyncTarget::McpRegistration { .. },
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
