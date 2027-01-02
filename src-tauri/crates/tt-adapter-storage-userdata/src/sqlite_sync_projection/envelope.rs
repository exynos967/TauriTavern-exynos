use std::collections::BTreeMap;
use std::io::Read as _;

use serde::{Deserialize, Serialize};
use tt_domain::errors::DomainError;

pub(super) const LREC_MAGIC: &[u8; 4] = b"LREC";
pub(super) const LREC_FORMAT_VERSION: u16 = 1;
pub(super) const RECORD_SCHEMA_VERSION: u32 = 1;
pub(super) const LREC_ZSTD_LEVEL: i32 = 3;
pub const MAX_RECORD_UNCOMPRESSED_BYTES: usize = 256 * 1024 * 1024;
pub const MAX_RECORD_COMPRESSED_BYTES: usize = MAX_RECORD_UNCOMPRESSED_BYTES + 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct ChatMessageRecord {
    pub(super) msg_idx: i64,
    pub(super) role: String,
    pub(super) name: String,
    pub(super) send_date: String,
    pub(super) mes: String,
    pub(super) raw_json: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct WorldEntryRecord {
    pub(super) entry_key: String,
    pub(super) uid: i64,
    pub(super) display_order: i64,
    pub(super) comment: String,
    pub(super) content: String,
    pub(super) content_sha256: String,
    pub(super) token_count: i64,
    pub(super) l0_line: String,
    pub(super) l1_card: String,
    pub(super) l1_source: String,
    pub(super) l1_content_sha256: String,
    pub(super) disabled: i64,
    pub(super) constant: i64,
    pub(super) vectorized: i64,
    pub(super) selective: i64,
    pub(super) selective_logic: i64,
    pub(super) keys_json: String,
    pub(super) keys_text: String,
    pub(super) secondary_keys_json: String,
    pub(super) position: i64,
    pub(super) depth: i64,
    pub(super) role: i64,
    pub(super) outlet_name: String,
    pub(super) probability: i64,
    pub(super) use_probability: i64,
    pub(super) ignore_budget: i64,
    pub(super) scan_depth: Option<i64>,
    pub(super) case_sensitive: Option<i64>,
    pub(super) match_whole_words: Option<i64>,
    pub(super) exclude_recursion: i64,
    pub(super) prevent_recursion: i64,
    pub(super) delay_until_recursion: i64,
    pub(super) sticky: Option<i64>,
    pub(super) cooldown: Option<i64>,
    pub(super) delay: Option<i64>,
    pub(super) inclusion_group: String,
    pub(super) group_override: i64,
    pub(super) group_weight: i64,
    pub(super) use_group_scoring: Option<i64>,
    pub(super) triggers_json: String,
    pub(super) character_filter_json: Option<String>,
    pub(super) decorators_json: String,
    pub(super) match_sources_mask: i64,
    pub(super) extra_raw_json: String,
    pub(super) updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct WorldIrBookManifestRecord {
    pub(super) book_revision: i64,
    pub(super) book_role: String,
    pub(super) domain_summary: String,
    pub(super) skill_slots_json: String,
    pub(super) entity_count: i64,
    pub(super) compiled_entry_count: i64,
    pub(super) updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct WorldIrEntryRecord {
    pub(super) uid: i64,
    pub(super) content_sha256: String,
    pub(super) input_fingerprint: String,
    pub(super) ir_version: i64,
    pub(super) role_kind: String,
    pub(super) audience: String,
    pub(super) compiler_mode: String,
    pub(super) core_card: String,
    pub(super) disambiguation_hints_json: String,
    pub(super) guarded_external_predicate: Option<String>,
    pub(super) requires_runtime_eval: i64,
    pub(super) compiled_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct WorldIrUnitRecord {
    pub(super) unit_id: String,
    pub(super) uid: i64,
    pub(super) content_sha256: String,
    pub(super) unit_kind: String,
    pub(super) facet: String,
    pub(super) domain_slot: String,
    pub(super) exclusive_group: String,
    pub(super) title: String,
    pub(super) compact_text: String,
    pub(super) activation_condition: String,
    pub(super) termination_condition: String,
    pub(super) trigger_intents_json: String,
    pub(super) trigger_intents_text: String,
    pub(super) byte_start: i64,
    pub(super) byte_end: i64,
    pub(super) token_count: i64,
    pub(super) requires_runtime_eval: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct WorldIrTripleRecord {
    pub(super) uid: i64,
    pub(super) subject: String,
    pub(super) predicate: String,
    pub(super) object: String,
    pub(super) view_kind: String,
    pub(super) unit_id: String,
    pub(super) weight: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct WorldIrEntityAliasRecord {
    pub(super) uid: i64,
    pub(super) unit_id: String,
    pub(super) canonical_name: String,
    pub(super) alias_raw: String,
    pub(super) alias_norm: String,
    pub(super) alias_source: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct WorldIrDependencyRecord {
    pub(super) source_book: String,
    pub(super) source_uid: i64,
    pub(super) source_unit_id: String,
    pub(super) target_book: String,
    pub(super) target_uid: i64,
    pub(super) target_unit_id: String,
    pub(super) scope_hash: String,
    pub(super) relation: String,
    pub(super) polarity: String,
    pub(super) confidence: f64,
    pub(super) activation_confidence: f64,
    pub(super) activation_condition: String,
    pub(super) resolution_source: String,
    pub(super) matched_mention: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct WorldIrBookGraphStateRecord {
    pub(super) book_revision: i64,
    pub(super) graph_generation: i64,
    pub(super) graph_fingerprint: String,
    pub(super) scope_books_json: String,
    pub(super) vector_linked_model_profile: String,
    pub(super) completed_at_ms: i64,
    pub(super) scope_generation_seq: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct WorldIrBookScopeViewRecord {
    pub(super) scope_hash: String,
    pub(super) book_revision: i64,
    pub(super) graph_generation: i64,
    pub(super) graph_fingerprint: String,
    pub(super) scope_books_json: String,
    pub(super) vector_linked_model_profile: String,
    pub(super) completed_at_ms: i64,
    pub(super) last_used_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct AgentRunEventRecord {
    pub(super) seq: i64,
    pub(super) invocation_id: Option<String>,
    pub(super) raw_json: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct AgentRunInvocationRecord {
    pub(super) invocation_id: String,
    pub(super) raw_json: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct AgentRunTaskRecord {
    pub(super) task_id: String,
    pub(super) raw_json: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum LumenRecordPayload {
    SettingsCore {
        schema_version: u32,
        core_raw_json: Option<String>,
        global_variables_raw_json: Option<String>,
        tauritavern_raw_json: Option<String>,
    },
    SettingsAppearance {
        schema_version: u32,
        appearance_raw_json: Option<String>,
        dynamic_theme_raw_json: Option<String>,
    },
    SettingsSection {
        schema_version: u32,
        section: String,
        raw_json: String,
    },
    SecretsApiKeys {
        schema_version: u32,
        raw_json: String,
    },
    McpServerHeaders {
        schema_version: u32,
        id: String,
        endpoint: String,
        headers: BTreeMap<String, String>,
    },
    Character {
        schema_version: u32,
        avatar: String,
        name: String,
        chat_stem: Option<String>,
        shallow_json: String,
        full_card_json: String,
        png_ctime_ms: i64,
        updated_at_ms: i64,
    },
    Chat {
        schema_version: u32,
        chat_kind: String,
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
    },
    ChatStoreKv {
        schema_version: u32,
        scope_kind: String,
        owner_key: String,
        owner_identity: String,
        namespace: String,
        entry_key: String,
        raw_json: String,
        updated_at_ms: i64,
    },
    Group {
        schema_version: u32,
        id: String,
        raw_json: String,
        updated_at_ms: i64,
    },
    WorldBook {
        schema_version: u32,
        name: String,
        display_name: String,
        book_meta_raw: String,
        entry_key_order_json: String,
        updated_at_ms: i64,
        entries: Vec<WorldEntryRecord>,
    },
    WorldCompilerIr {
        schema_version: u32,
        book_name: String,
        #[serde(default)]
        book_content_sha256: Option<String>,
        manifest: Option<WorldIrBookManifestRecord>,
        entries: Vec<WorldIrEntryRecord>,
        units: Vec<WorldIrUnitRecord>,
        triples: Vec<WorldIrTripleRecord>,
        entity_aliases: Vec<WorldIrEntityAliasRecord>,
        dependencies: Vec<WorldIrDependencyRecord>,
        graph_state: Option<WorldIrBookGraphStateRecord>,
        scope_views: Vec<WorldIrBookScopeViewRecord>,
    },
    Preset {
        schema_version: u32,
        preset_type: String,
        name: String,
        raw_json: String,
        updated_at_ms: i64,
    },
    QuickReply {
        schema_version: u32,
        name: String,
        raw_json: String,
        updated_at_ms: i64,
    },
    Theme {
        schema_version: u32,
        name: String,
        raw_json: String,
        updated_at_ms: i64,
    },
    MovingUi {
        schema_version: u32,
        name: String,
        raw_json: String,
        updated_at_ms: i64,
    },
    McpServer {
        schema_version: u32,
        id: String,
        raw_json: String,
        catalog_json: Option<String>,
        updated_at_ms: i64,
    },
    ExtensionKv {
        schema_version: u32,
        namespace: String,
        table_name: String,
        entry_key: String,
        raw_json: String,
        updated_at_ms: i64,
    },
    ChatBackup {
        schema_version: u32,
        file_name: String,
        backup_kind: String,
        prefix: String,
        source_name: String,
        content_sig: String,
        format: String,
        byte_size: i64,
        compressed_size: i64,
        message_count: i64,
        last_message_preview: String,
        last_message_date: String,
        created_at_ms: i64,
        payload_base64: String,
    },
    SettingsSnapshot {
        schema_version: u32,
        id: String,
        created_at_ms: i64,
        raw_json: String,
    },
    AgentProfile {
        schema_version: u32,
        id: String,
        raw_json: String,
        updated_at_ms: i64,
    },
    LlmConnection {
        schema_version: u32,
        id: String,
        raw_json: String,
        updated_at_ms: i64,
    },
    AgentPersistentState {
        schema_version: u32,
        workspace_key: String,
        state_id: String,
        parent_state_id: Option<String>,
        run_id: Option<String>,
        variables_json: String,
        scene_working_set_json: String,
        persist_manifest_json: Option<String>,
        content_digest: String,
        created_at_ms: i64,
    },
    AgentRunJournal {
        schema_version: u32,
        workspace_key: String,
        run_id: String,
        status: String,
        created_at_ms: i64,
        updated_at_ms: i64,
        raw_json: String,
        summary_json: Option<String>,
        events: Vec<AgentRunEventRecord>,
    },
    AgentRunContext {
        schema_version: u32,
        workspace_key: String,
        run_id: String,
        manifest_json: Option<String>,
        input_prompt_json: Option<String>,
        input_profile_json: Option<String>,
        input_persist_json: Option<String>,
        invocations: Vec<AgentRunInvocationRecord>,
    },
    AgentRunTasks {
        schema_version: u32,
        workspace_key: String,
        run_id: String,
        tasks: Vec<AgentRunTaskRecord>,
    },
    AgentRunCheckpoint {
        schema_version: u32,
        workspace_key: String,
        run_id: String,
        checkpoint_json: String,
    },
}

impl LumenRecordPayload {
    pub(super) fn schema_version(&self) -> u32 {
        match self {
            Self::SettingsCore { schema_version, .. }
            | Self::SettingsAppearance { schema_version, .. }
            | Self::SettingsSection { schema_version, .. }
            | Self::SecretsApiKeys { schema_version, .. }
            | Self::McpServerHeaders { schema_version, .. }
            | Self::Character { schema_version, .. }
            | Self::Chat { schema_version, .. }
            | Self::ChatStoreKv { schema_version, .. }
            | Self::Group { schema_version, .. }
            | Self::WorldBook { schema_version, .. }
            | Self::WorldCompilerIr { schema_version, .. }
            | Self::Preset { schema_version, .. }
            | Self::QuickReply { schema_version, .. }
            | Self::Theme { schema_version, .. }
            | Self::MovingUi { schema_version, .. }
            | Self::McpServer { schema_version, .. }
            | Self::ExtensionKv { schema_version, .. }
            | Self::ChatBackup { schema_version, .. }
            | Self::SettingsSnapshot { schema_version, .. }
            | Self::AgentProfile { schema_version, .. }
            | Self::LlmConnection { schema_version, .. }
            | Self::AgentPersistentState { schema_version, .. }
            | Self::AgentRunJournal { schema_version, .. }
            | Self::AgentRunContext { schema_version, .. }
            | Self::AgentRunTasks { schema_version, .. }
            | Self::AgentRunCheckpoint { schema_version, .. } => *schema_version,
        }
    }
}

pub(super) fn encode_record(payload: &LumenRecordPayload) -> Result<Vec<u8>, DomainError> {
    encode_record_with_limit(payload, MAX_RECORD_UNCOMPRESSED_BYTES)
}

pub(super) fn encode_record_with_limit(
    payload: &LumenRecordPayload,
    max_uncompressed_bytes: usize,
) -> Result<Vec<u8>, DomainError> {
    let json = serde_json::to_vec(payload).map_err(|e| {
        DomainError::InternalError(format!("Failed to serialize LREC payload: {e}"))
    })?;
    if json.len() > max_uncompressed_bytes {
        return Err(DomainError::InvalidData(format!(
            "LREC serialized payload size {} bytes exceeds maximum allowed uncompressed size of {max_uncompressed_bytes} bytes",
            json.len()
        )));
    }
    let compressed = zstd::stream::encode_all(json.as_slice(), LREC_ZSTD_LEVEL).map_err(|e| {
        DomainError::InternalError(format!("Failed to zstd-compress LREC payload: {e}"))
    })?;
    let total_len = 6usize.saturating_add(compressed.len());
    if total_len > MAX_RECORD_COMPRESSED_BYTES {
        return Err(DomainError::InvalidData(format!(
            "LREC compressed envelope size {total_len} bytes exceeds maximum allowed size of {MAX_RECORD_COMPRESSED_BYTES} bytes"
        )));
    }
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(LREC_MAGIC);
    out.extend_from_slice(&LREC_FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&compressed);
    Ok(out)
}

pub(super) fn decode_record(bytes: &[u8]) -> Result<LumenRecordPayload, DomainError> {
    decode_record_with_limits(
        bytes,
        MAX_RECORD_COMPRESSED_BYTES,
        MAX_RECORD_UNCOMPRESSED_BYTES as u64,
    )
}

#[cfg(test)]
pub(super) fn decode_record_with_limit(
    bytes: &[u8],
    max_decompressed_bytes: u64,
) -> Result<LumenRecordPayload, DomainError> {
    decode_record_with_limits(bytes, MAX_RECORD_COMPRESSED_BYTES, max_decompressed_bytes)
}

pub(super) fn decode_record_with_limits(
    bytes: &[u8],
    max_compressed_bytes: usize,
    max_decompressed_bytes: u64,
) -> Result<LumenRecordPayload, DomainError> {
    if bytes.len() > max_compressed_bytes {
        return Err(DomainError::InvalidData(format!(
            "LREC compressed envelope size {} bytes exceeds maximum allowed size of {max_compressed_bytes} bytes",
            bytes.len()
        )));
    }
    if bytes.len() < 6 {
        return Err(DomainError::InvalidData(
            "Truncated LREC envelope (fewer than 6 header bytes)".to_owned(),
        ));
    }
    if &bytes[..4] != LREC_MAGIC {
        return Err(DomainError::InvalidData(
            "Invalid LREC envelope magic header".to_owned(),
        ));
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    if version != LREC_FORMAT_VERSION {
        return Err(DomainError::InvalidData(format!(
            "Unsupported LREC envelope format version {version} (expected {LREC_FORMAT_VERSION})"
        )));
    }

    let decoder = zstd::stream::Decoder::new(&bytes[6..])
        .map_err(|e| DomainError::InvalidData(format!("Invalid LREC zstd stream header: {e}")))?;
    let mut limited = decoder.take(max_decompressed_bytes.saturating_add(1));
    let mut decompressed = Vec::new();
    limited
        .read_to_end(&mut decompressed)
        .map_err(|e| DomainError::InvalidData(format!("Failed to decompress LREC body: {e}")))?;
    if (decompressed.len() as u64) > max_decompressed_bytes {
        return Err(DomainError::InvalidData(format!(
            "LREC decompressed payload exceeds maximum allowed size of {max_decompressed_bytes} bytes"
        )));
    }

    let payload: LumenRecordPayload = serde_json::from_slice(&decompressed)
        .map_err(|e| DomainError::InvalidData(format!("Invalid LREC JSON payload: {e}")))?;
    if payload.schema_version() != RECORD_SCHEMA_VERSION {
        return Err(DomainError::InvalidData(format!(
            "Unsupported LREC payload schema_version {} (expected {RECORD_SCHEMA_VERSION})",
            payload.schema_version()
        )));
    }
    Ok(payload)
}

pub(super) fn validate_json_str(context: &str, text: &str) -> Result<(), DomainError> {
    let _: serde::de::IgnoredAny = serde_json::from_str(text)
        .map_err(|e| DomainError::InvalidData(format!("Invalid JSON in {context}: {e}")))?;
    Ok(())
}
