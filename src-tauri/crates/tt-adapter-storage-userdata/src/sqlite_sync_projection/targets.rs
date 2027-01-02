use std::collections::BTreeMap;

use tt_adapter_storage_core::{ALL_SYNC_PRESET_BUCKETS, SyncPresetBucket};
use tt_contracts::client_asset_paths::validate_path_segment;
use tt_ports::sync::SyncProjectedMutation;

use crate::repositories::character_avatar_outbox::{
    canonical_character_avatar, strip_png_extension_ci,
};

use super::key_codec::{decode_record_key, encode_record_path};

pub(super) const PREFIX_CHARACTER_AVATAR_PNG: &str = "default-user/characters";

pub(super) const PATH_SETTINGS_CORE: &str = "_lumen/records/settings/core.lrec.zst";
pub(super) const PATH_SETTINGS_APPEARANCE: &str = "_lumen/records/settings/appearance.lrec.zst";
pub(super) const PATH_SETTINGS_PRESETS: &str = "_lumen/records/settings/presets.lrec.zst";
pub(super) const PATH_SETTINGS_LAYOUT: &str = "_lumen/records/settings/layout.lrec.zst";
pub(super) const PATH_SETTINGS_PERSONA_STATE: &str =
    "_lumen/records/settings/persona_state.lrec.zst";
pub(super) const PATH_SECRETS_API_KEYS: &str = "_lumen/records/secrets/api_keys.lrec.zst";
pub(super) const PREFIX_SECRETS_MCP_HEADERS: &str = "_lumen/records/secrets/mcp_headers";

pub(super) const PREFIX_CHARACTERS: &str = "_lumen/records/characters";
pub(super) const PREFIX_CHATS_CHARACTER: &str = "_lumen/records/chats/character";
pub(super) const PREFIX_CHAT_STORE_CHARACTER: &str = "_lumen/records/chat_store/character";
pub(super) const PREFIX_GROUPS: &str = "_lumen/records/groups";
pub(super) const PREFIX_CHATS_GROUP: &str = "_lumen/records/chats/group";
pub(super) const PREFIX_CHAT_STORE_GROUP: &str = "_lumen/records/chat_store/group";
pub(super) const PREFIX_WORLD_BOOKS: &str = "_lumen/records/world_books";
pub(super) const PREFIX_WORLD_COMPILER_IR: &str = "_lumen/records/world_compiler_ir";
pub(super) const PREFIX_PRESETS: &str = "_lumen/records/presets";
pub(super) const PREFIX_QUICK_REPLIES: &str = "_lumen/records/quick_replies";
pub(super) const PREFIX_THEMES: &str = "_lumen/records/themes";
pub(super) const PREFIX_MOVING_UI: &str = "_lumen/records/moving_ui";
pub(super) const PREFIX_MCP: &str = "_lumen/records/mcp";
pub(super) const PREFIX_EXTENSION_KV: &str = "_lumen/records/extension_kv";
pub(super) const PREFIX_CHAT_BACKUPS: &str = "_lumen/records/chat_backups";
pub(super) const PREFIX_SETTINGS_SNAPSHOTS: &str = "_lumen/records/settings_snapshots";
pub(super) const PREFIX_AGENT_PROFILES: &str = "_lumen/records/agent_profiles";
pub(super) const PREFIX_LLM_CONNECTIONS: &str = "_lumen/records/llm_connections";
pub(super) const PREFIX_AGENT_PERSISTENT_STATES: &str = "_lumen/records/agent_persistent_states";
pub(super) const PREFIX_AGENT_RUNS_JOURNAL: &str = "_lumen/records/agent_runs/journal";
pub(super) const PREFIX_AGENT_RUNS_CONTEXT: &str = "_lumen/records/agent_runs/context";
pub(super) const PREFIX_AGENT_RUNS_TASKS: &str = "_lumen/records/agent_runs/tasks";
pub(super) const PREFIX_AGENT_RUNS_CHECKPOINTS: &str = "_lumen/records/agent_runs/checkpoints";

pub(super) const SIMPLE_SETTINGS_SECTIONS: [(&str, &str); 3] = [
    ("presets", PATH_SETTINGS_PRESETS),
    ("layout", PATH_SETTINGS_LAYOUT),
    ("persona_state", PATH_SETTINGS_PERSONA_STATE),
];

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) struct NamedJsonDomain {
    pub(super) prefix: &'static str,
    pub(super) table: &'static str,
    pub(super) key_col: &'static str,
    pub(super) label: &'static str,
    pub(super) kind: NamedJsonKind,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) enum NamedJsonKind {
    Group,
    QuickReply,
    Theme,
    MovingUi,
    AgentProfile,
    LlmConnection,
}

pub(super) const NAMED_JSON_DOMAINS: [NamedJsonDomain; 6] = [
    NamedJsonDomain {
        prefix: PREFIX_GROUPS,
        table: "groups",
        key_col: "id",
        label: "group",
        kind: NamedJsonKind::Group,
    },
    NamedJsonDomain {
        prefix: PREFIX_QUICK_REPLIES,
        table: "quick_replies",
        key_col: "name",
        label: "quick_reply",
        kind: NamedJsonKind::QuickReply,
    },
    NamedJsonDomain {
        prefix: PREFIX_THEMES,
        table: "themes",
        key_col: "name",
        label: "theme",
        kind: NamedJsonKind::Theme,
    },
    NamedJsonDomain {
        prefix: PREFIX_MOVING_UI,
        table: "moving_ui_presets",
        key_col: "name",
        label: "moving_ui_preset",
        kind: NamedJsonKind::MovingUi,
    },
    NamedJsonDomain {
        prefix: PREFIX_AGENT_PROFILES,
        table: "agent_profiles",
        key_col: "id",
        label: "agent_profile",
        kind: NamedJsonKind::AgentProfile,
    },
    NamedJsonDomain {
        prefix: PREFIX_LLM_CONNECTIONS,
        table: "llm_connections",
        key_col: "id",
        label: "llm_connection",
        kind: NamedJsonKind::LlmConnection,
    },
];

pub(super) fn preset_slug_for_bucket(bucket: &SyncPresetBucket) -> Option<&'static str> {
    match bucket.db_type {
        "OpenAI Settings" => Some("openai"),
        "NovelAI Settings" => Some("novelai"),
        "TextGen Settings" => Some("textgen"),
        "KoboldAI Settings" => Some("kobold"),
        "instruct" => Some("instruct"),
        "context" => Some("context"),
        "sysprompt" => Some("sysprompt"),
        "reasoning" => Some("reasoning"),
        _ => None,
    }
}

pub(super) fn preset_bucket_for_slug(slug: &str) -> Option<&'static SyncPresetBucket> {
    ALL_SYNC_PRESET_BUCKETS
        .iter()
        .find(|bucket| preset_slug_for_bucket(bucket) == Some(slug))
}

pub(super) fn preset_record_path(slug: &str, name: &str) -> String {
    let prefix = format!("{PREFIX_PRESETS}/{slug}");
    encode_record_path(&prefix, &[name])
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(super) enum SyncTarget {
    SettingsCore,
    SettingsAppearance,
    SettingsSection(&'static str),
    SecretsApiKeys,
    McpServerHeaders {
        id: String,
    },
    Character {
        avatar: String,
    },
    CharacterAvatarPng {
        avatar: String,
        file_name: String,
    },
    Chat {
        kind: &'static str,
        owner_key: String,
        file_name: String,
    },
    ChatStore {
        scope_kind: &'static str,
        owner_key: String,
        owner_identity: String,
        namespace: String,
        entry_key: String,
    },
    WorldBook {
        book_name: String,
    },
    WorldCompilerIr {
        book_name: String,
    },
    Preset {
        slug: &'static str,
        bucket: &'static SyncPresetBucket,
        name: String,
    },
    NamedJson {
        domain: &'static NamedJsonDomain,
        key: String,
    },
    McpServer {
        id: String,
    },
    ExtensionKv {
        namespace: String,
        table_name: String,
        entry_key: String,
    },
    ChatBackup {
        file_name: String,
    },
    SettingsSnapshot {
        id: String,
    },
    AgentPersistentState {
        workspace_key: String,
        state_id: String,
    },
    AgentRunJournal {
        workspace_key: String,
        run_id: String,
    },
    AgentRunContext {
        workspace_key: String,
        run_id: String,
    },
    AgentRunTasks {
        workspace_key: String,
        run_id: String,
    },
    AgentRunCheckpoint {
        workspace_key: String,
        run_id: String,
    },
}

pub(super) fn is_reserved_lumen_records_path(relative_path: &str) -> bool {
    relative_path == "_lumen/records" || relative_path.starts_with("_lumen/records/")
}

fn strip_domain<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = path.strip_prefix(prefix)?;
    rest.strip_prefix('/')
}

pub(super) fn parse_sync_target(relative_path: &str) -> Option<SyncTarget> {
    if let Some(file_name) = strip_domain(relative_path, PREFIX_CHARACTER_AVATAR_PNG) {
        if file_name.contains('/') || file_name.contains('\\') {
            return None;
        }
        let stem = strip_png_extension_ci(file_name)?;
        if stem.is_empty() || !validate_path_segment(stem) || !validate_path_segment(file_name) {
            return None;
        }
        return Some(SyncTarget::CharacterAvatarPng {
            avatar: canonical_character_avatar(stem),
            file_name: file_name.to_owned(),
        });
    }

    match relative_path {
        PATH_SETTINGS_CORE => return Some(SyncTarget::SettingsCore),
        PATH_SETTINGS_APPEARANCE => return Some(SyncTarget::SettingsAppearance),
        PATH_SETTINGS_PRESETS => return Some(SyncTarget::SettingsSection("presets")),
        PATH_SETTINGS_LAYOUT => return Some(SyncTarget::SettingsSection("layout")),
        PATH_SETTINGS_PERSONA_STATE => return Some(SyncTarget::SettingsSection("persona_state")),
        PATH_SECRETS_API_KEYS => return Some(SyncTarget::SecretsApiKeys),
        _ => {}
    }

    if !relative_path.starts_with("_lumen/records/") {
        return None;
    }

    if let Some(rest) = strip_domain(relative_path, PREFIX_SECRETS_MCP_HEADERS) {
        let [id] = decode_record_key::<1>(rest)?;
        if id.is_empty() {
            return None;
        }
        return Some(SyncTarget::McpServerHeaders { id });
    }

    if let Some(rest) = strip_domain(relative_path, PREFIX_CHARACTERS) {
        let [avatar] = decode_record_key::<1>(rest)?;
        if avatar.is_empty() {
            return None;
        }
        return Some(SyncTarget::Character { avatar });
    }

    if let Some(rest) = strip_domain(relative_path, PREFIX_CHATS_CHARACTER) {
        let [owner_key, file_name] = decode_record_key::<2>(rest)?;
        if owner_key.is_empty() || file_name.is_empty() {
            return None;
        }
        return Some(SyncTarget::Chat {
            kind: "character",
            owner_key,
            file_name,
        });
    }

    if let Some(rest) = strip_domain(relative_path, PREFIX_CHATS_GROUP) {
        let [file_name] = decode_record_key::<1>(rest)?;
        if file_name.is_empty() {
            return None;
        }
        return Some(SyncTarget::Chat {
            kind: "group",
            owner_key: String::new(),
            file_name,
        });
    }

    if let Some(rest) = strip_domain(relative_path, PREFIX_CHAT_STORE_CHARACTER) {
        let [owner_key, owner_identity, namespace, entry_key] = decode_record_key::<4>(rest)?;
        if owner_key.is_empty()
            || owner_identity.is_empty()
            || namespace.is_empty()
            || entry_key.is_empty()
        {
            return None;
        }
        return Some(SyncTarget::ChatStore {
            scope_kind: "character",
            owner_key,
            owner_identity,
            namespace,
            entry_key,
        });
    }

    if let Some(rest) = strip_domain(relative_path, PREFIX_CHAT_STORE_GROUP) {
        let [owner_identity, namespace, entry_key] = decode_record_key::<3>(rest)?;
        if owner_identity.is_empty() || namespace.is_empty() || entry_key.is_empty() {
            return None;
        }
        return Some(SyncTarget::ChatStore {
            scope_kind: "group",
            owner_key: String::new(),
            owner_identity,
            namespace,
            entry_key,
        });
    }

    if let Some(rest) = strip_domain(relative_path, PREFIX_WORLD_BOOKS) {
        let [book_name] = decode_record_key::<1>(rest)?;
        if book_name.is_empty() {
            return None;
        }
        return Some(SyncTarget::WorldBook { book_name });
    }

    if let Some(rest) = strip_domain(relative_path, PREFIX_WORLD_COMPILER_IR) {
        let [book_name] = decode_record_key::<1>(rest)?;
        if book_name.is_empty() {
            return None;
        }
        return Some(SyncTarget::WorldCompilerIr { book_name });
    }

    if let Some(presets_rest) = strip_domain(relative_path, PREFIX_PRESETS) {
        let (slug_raw, key_rest) = presets_rest.split_once('/')?;
        let bucket = preset_bucket_for_slug(slug_raw)?;
        let slug = preset_slug_for_bucket(bucket)?;
        let [name] = decode_record_key::<1>(key_rest)?;
        if name.is_empty() {
            return None;
        }
        return Some(SyncTarget::Preset { slug, bucket, name });
    }

    for domain in &NAMED_JSON_DOMAINS {
        if let Some(rest) = strip_domain(relative_path, domain.prefix) {
            let [key] = decode_record_key::<1>(rest)?;
            if key.is_empty() {
                return None;
            }
            return Some(SyncTarget::NamedJson { domain, key });
        }
    }

    if let Some(rest) = strip_domain(relative_path, PREFIX_MCP) {
        let [id] = decode_record_key::<1>(rest)?;
        if id.is_empty() {
            return None;
        }
        return Some(SyncTarget::McpServer { id });
    }

    if let Some(rest) = strip_domain(relative_path, PREFIX_EXTENSION_KV) {
        let [namespace, table_name, entry_key] = decode_record_key::<3>(rest)?;
        if namespace.is_empty() || table_name.is_empty() || entry_key.is_empty() {
            return None;
        }
        return Some(SyncTarget::ExtensionKv {
            namespace,
            table_name,
            entry_key,
        });
    }

    if let Some(rest) = strip_domain(relative_path, PREFIX_CHAT_BACKUPS) {
        let [file_name] = decode_record_key::<1>(rest)?;
        if file_name.is_empty() {
            return None;
        }
        return Some(SyncTarget::ChatBackup { file_name });
    }

    if let Some(rest) = strip_domain(relative_path, PREFIX_SETTINGS_SNAPSHOTS) {
        let [id] = decode_record_key::<1>(rest)?;
        if id.is_empty() {
            return None;
        }
        return Some(SyncTarget::SettingsSnapshot { id });
    }

    if let Some(rest) = strip_domain(relative_path, PREFIX_AGENT_PERSISTENT_STATES) {
        let [workspace_key, state_id] = decode_record_key::<2>(rest)?;
        if workspace_key.is_empty() || state_id.is_empty() {
            return None;
        }
        return Some(SyncTarget::AgentPersistentState {
            workspace_key,
            state_id,
        });
    }

    if let Some(rest) = strip_domain(relative_path, PREFIX_AGENT_RUNS_JOURNAL) {
        let [workspace_key, run_id] = decode_record_key::<2>(rest)?;
        if workspace_key.is_empty() || run_id.is_empty() {
            return None;
        }
        return Some(SyncTarget::AgentRunJournal {
            workspace_key,
            run_id,
        });
    }

    if let Some(rest) = strip_domain(relative_path, PREFIX_AGENT_RUNS_CONTEXT) {
        let [workspace_key, run_id] = decode_record_key::<2>(rest)?;
        if workspace_key.is_empty() || run_id.is_empty() {
            return None;
        }
        return Some(SyncTarget::AgentRunContext {
            workspace_key,
            run_id,
        });
    }

    if let Some(rest) = strip_domain(relative_path, PREFIX_AGENT_RUNS_TASKS) {
        let [workspace_key, run_id] = decode_record_key::<2>(rest)?;
        if workspace_key.is_empty() || run_id.is_empty() {
            return None;
        }
        return Some(SyncTarget::AgentRunTasks {
            workspace_key,
            run_id,
        });
    }

    if let Some(rest) = strip_domain(relative_path, PREFIX_AGENT_RUNS_CHECKPOINTS) {
        let [workspace_key, run_id] = decode_record_key::<2>(rest)?;
        if workspace_key.is_empty() || run_id.is_empty() {
            return None;
        }
        return Some(SyncTarget::AgentRunCheckpoint {
            workspace_key,
            run_id,
        });
    }

    None
}

/// Coalesces duplicate mutations targeting the same canonical path
/// (last mutation wins per path) and orders execution:
/// - Priority 0: parent upserts (`Character`, `WorldBook`, `McpServer`, `SecretsApiKeys`, `AgentRunJournal`, `SettingsCore`, etc.)
/// - Priority 1: dependent upserts (`CharacterAvatarPng`, `WorldCompilerIr`, `McpServerHeaders`, `AgentRunContext`, `AgentRunTasks`, `AgentRunCheckpoint`)
/// - Priority 2: dependent deletes (`CharacterAvatarPng`, `WorldCompilerIr`, `McpServerHeaders`, `SecretsApiKeys`, `AgentRunContext`, `AgentRunTasks`, `AgentRunCheckpoint`)
/// - Priority 3: parent/general deletes (`Character`, `WorldBook`, `McpServer`, `AgentRunJournal`, etc.)
pub(super) fn coalesce_sync_mutations(mutations: &[SyncProjectedMutation]) -> Vec<usize> {
    let mut latest_by_path = BTreeMap::<&str, usize>::new();
    for (idx, mutation) in mutations.iter().enumerate() {
        latest_by_path.insert(mutation.relative_path(), idx);
    }

    let mut selected: Vec<usize> = latest_by_path.into_values().collect();
    selected.sort_by_key(|&idx| {
        let priority = match &mutations[idx] {
            SyncProjectedMutation::Upsert { relative_path, .. }
            | SyncProjectedMutation::UpsertStaged { relative_path, .. } => {
                match parse_sync_target(relative_path) {
                    Some(
                        SyncTarget::CharacterAvatarPng { .. }
                        | SyncTarget::WorldCompilerIr { .. }
                        | SyncTarget::McpServerHeaders { .. }
                        | SyncTarget::AgentRunContext { .. }
                        | SyncTarget::AgentRunTasks { .. }
                        | SyncTarget::AgentRunCheckpoint { .. },
                    ) => 1u8,
                    _ => 0u8,
                }
            }
            SyncProjectedMutation::Delete { relative_path } => {
                match parse_sync_target(relative_path) {
                    Some(
                        SyncTarget::CharacterAvatarPng { .. }
                        | SyncTarget::WorldCompilerIr { .. }
                        | SyncTarget::McpServerHeaders { .. }
                        | SyncTarget::SecretsApiKeys
                        | SyncTarget::AgentRunContext { .. }
                        | SyncTarget::AgentRunTasks { .. }
                        | SyncTarget::AgentRunCheckpoint { .. },
                    ) => 2u8,
                    _ => 3u8,
                }
            }
        };
        (priority, idx)
    });
    selected
}
