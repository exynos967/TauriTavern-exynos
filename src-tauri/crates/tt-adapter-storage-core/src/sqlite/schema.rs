use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use tt_domain::errors::DomainError;
use tt_domain::models::chat_state::compute_chat_state_digest;

use crate::chat_directory_identity::resolve_legacy_chat_dir_owner_map;

use super::world_info_sql::upsert_world_book_from_json_in_tx;
use super::{map_sqlite_error, now_epoch_ms};

pub const SCHEMA_VERSION: i64 = 17;

pub const WORLD_ENTRIES_FTS_TRIGGERS_SQL: &str = r#"
CREATE TRIGGER IF NOT EXISTS trg_world_entries_ai AFTER INSERT ON world_entries BEGIN
    INSERT INTO world_entries_fts(rowid, comment, keys_text, l1_card, content)
    VALUES (new.id, new.comment, new.keys_text, new.l1_card, new.content);
END;

CREATE TRIGGER IF NOT EXISTS trg_world_entries_ad AFTER DELETE ON world_entries BEGIN
    INSERT INTO world_entries_fts(world_entries_fts, rowid, comment, keys_text, l1_card, content)
    VALUES ('delete', old.id, old.comment, old.keys_text, old.l1_card, old.content);
END;

CREATE TRIGGER IF NOT EXISTS trg_world_entries_au AFTER UPDATE ON world_entries
WHEN old.comment IS NOT new.comment
  OR old.keys_text IS NOT new.keys_text
  OR old.l1_card IS NOT new.l1_card
  OR old.content IS NOT new.content BEGIN
    INSERT INTO world_entries_fts(world_entries_fts, rowid, comment, keys_text, l1_card, content)
    VALUES ('delete', old.id, old.comment, old.keys_text, old.l1_card, old.content);
    INSERT INTO world_entries_fts(rowid, comment, keys_text, l1_card, content)
    VALUES (new.id, new.comment, new.keys_text, new.l1_card, new.content);
END;
"#;

const WORLD_INFO_AND_CHAT_STATE_V5_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS world_books (
    name                TEXT PRIMARY KEY,
    display_name        TEXT NOT NULL,
    book_meta_raw       TEXT NOT NULL,
    entry_key_order_json TEXT NOT NULL,
    entry_count         INTEGER NOT NULL DEFAULT 0,
    revision            INTEGER NOT NULL DEFAULT 1,
    updated_at_ms       INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS world_entries (
    id                      INTEGER PRIMARY KEY AUTOINCREMENT,
    book_name               TEXT NOT NULL REFERENCES world_books(name) ON DELETE CASCADE,
    entry_key               TEXT NOT NULL,
    uid                     INTEGER NOT NULL,
    display_order           INTEGER NOT NULL DEFAULT 100,
    comment                 TEXT NOT NULL DEFAULT '',
    content                 TEXT NOT NULL DEFAULT '',
    content_sha256          TEXT NOT NULL,
    token_count             INTEGER NOT NULL DEFAULT 0,
    l0_line                 TEXT NOT NULL DEFAULT '',
    l1_card                 TEXT NOT NULL DEFAULT '',
    l1_source               TEXT NOT NULL DEFAULT 'auto'
                            CHECK(l1_source IN ('auto', 'manual', 'llm')),
    l1_content_sha256       TEXT NOT NULL DEFAULT '',
    disabled                INTEGER NOT NULL DEFAULT 0,
    constant                INTEGER NOT NULL DEFAULT 0,
    vectorized              INTEGER NOT NULL DEFAULT 0,
    selective               INTEGER NOT NULL DEFAULT 1,
    selective_logic         INTEGER NOT NULL DEFAULT 0,
    keys_json               TEXT NOT NULL DEFAULT '[]',
    keys_text               TEXT NOT NULL DEFAULT '',
    secondary_keys_json     TEXT NOT NULL DEFAULT '[]',
    position                INTEGER NOT NULL DEFAULT 0,
    depth                   INTEGER NOT NULL DEFAULT 4,
    role                    INTEGER NOT NULL DEFAULT 0,
    outlet_name             TEXT NOT NULL DEFAULT '',
    probability             INTEGER NOT NULL DEFAULT 100,
    use_probability         INTEGER NOT NULL DEFAULT 1,
    ignore_budget           INTEGER NOT NULL DEFAULT 0,
    scan_depth              INTEGER,
    case_sensitive          INTEGER,
    match_whole_words       INTEGER,
    exclude_recursion       INTEGER NOT NULL DEFAULT 0,
    prevent_recursion       INTEGER NOT NULL DEFAULT 0,
    delay_until_recursion   INTEGER NOT NULL DEFAULT 0,
    sticky                  INTEGER,
    cooldown                INTEGER,
    delay                   INTEGER,
    inclusion_group         TEXT NOT NULL DEFAULT '',
    group_override          INTEGER NOT NULL DEFAULT 0,
    group_weight            INTEGER NOT NULL DEFAULT 100,
    use_group_scoring       INTEGER,
    triggers_json           TEXT NOT NULL DEFAULT '[]',
    character_filter_json   TEXT,
    decorators_json         TEXT NOT NULL DEFAULT '[]',
    match_sources_mask      INTEGER NOT NULL DEFAULT 0,
    extra_raw_json          TEXT NOT NULL DEFAULT '{}',
    updated_at_ms           INTEGER NOT NULL,
    UNIQUE(book_name, entry_key)
);

CREATE INDEX IF NOT EXISTS idx_world_entries_book_uid
    ON world_entries(book_name, uid);
CREATE INDEX IF NOT EXISTS idx_world_entries_book_order
    ON world_entries(book_name, disabled, constant, display_order DESC);

CREATE VIRTUAL TABLE IF NOT EXISTS world_entries_fts USING fts5(
    comment,
    keys_text,
    l1_card,
    content,
    content='world_entries',
    content_rowid='id',
    tokenize='trigram'
);

CREATE TABLE IF NOT EXISTS chat_state_versions (
    workspace_key           TEXT NOT NULL,
    state_id                TEXT NOT NULL,
    parent_state_id         TEXT,
    run_id                  TEXT,
    variables_json          TEXT NOT NULL DEFAULT '{}',
    scene_working_set_json  TEXT NOT NULL DEFAULT '{}',
    persist_manifest_json   TEXT,
    content_digest          TEXT NOT NULL,
    created_at_ms           INTEGER NOT NULL,
    PRIMARY KEY (workspace_key, state_id)
);

CREATE INDEX IF NOT EXISTS idx_chat_state_versions_parent
    ON chat_state_versions(workspace_key, parent_state_id);
"#;

const CHAT_OUTPUT_SIDE_EFFECTS_V6_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS chat_output_side_effects (
    workspace_key    TEXT NOT NULL,
    idempotency_key  TEXT NOT NULL,
    state_id         TEXT NOT NULL,
    created_at_ms    INTEGER NOT NULL,
    pending_aux_json TEXT,
    PRIMARY KEY (workspace_key, idempotency_key)
);

CREATE INDEX IF NOT EXISTS idx_chat_output_side_effects_state
    ON chat_output_side_effects(workspace_key, state_id);
"#;

const PRESETS_AND_WORLD_EDGES_V8_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS presets (
    preset_type   TEXT NOT NULL,
    name          TEXT NOT NULL,
    raw_json      TEXT NOT NULL,
    sha256        TEXT NOT NULL,
    revision      INTEGER NOT NULL DEFAULT 1,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (preset_type, name)
);
CREATE INDEX IF NOT EXISTS idx_presets_type_updated
    ON presets(preset_type, updated_at_ms DESC);

CREATE TABLE IF NOT EXISTS world_edges (
    source_book   TEXT NOT NULL REFERENCES world_books(name) ON DELETE CASCADE,
    source_uid    INTEGER NOT NULL,
    target_book   TEXT NOT NULL REFERENCES world_books(name) ON DELETE CASCADE,
    target_uid    INTEGER NOT NULL,
    edge_kind     TEXT NOT NULL DEFAULT 'related',
    weight        REAL NOT NULL DEFAULT 1.0,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (source_book, source_uid, target_book, target_uid, edge_kind)
);
CREATE INDEX IF NOT EXISTS idx_world_edges_source
    ON world_edges(source_book, source_uid);
CREATE INDEX IF NOT EXISTS idx_world_edges_target
    ON world_edges(target_book, target_uid);
"#;

const MOVING_UI_V9_TABLES_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS moving_ui_presets (
    name TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS pending_character_avatar_ops (
    avatar                 TEXT PRIMARY KEY,
    op_seq                 INTEGER NOT NULL DEFAULT 0,
    op_kind                TEXT NOT NULL CHECK(op_kind IN ('write', 'delete')),
    avatar_bytes           BLOB,
    expected_source_sha256 TEXT,
    created_at_ms          INTEGER NOT NULL
);
"#;

const MOVING_UI_V9_INDEXES_DDL: &str = r#"
CREATE INDEX IF NOT EXISTS idx_pending_character_avatar_ops_seq
    ON pending_character_avatar_ops(op_seq ASC, avatar ASC);
"#;

const SYNC_PROJECTION_META_CACHE_V10_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS sync_projection_meta_cache (
    relative_path      TEXT PRIMARY KEY,
    domain             TEXT NOT NULL,
    scope_key          TEXT NOT NULL,
    source_fingerprint TEXT NOT NULL,
    projected_size     INTEGER NOT NULL,
    projected_sha256   TEXT NOT NULL,
    is_omitted         INTEGER NOT NULL DEFAULT 0,
    updated_at_ms      INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_sync_projection_meta_cache_domain_scope
    ON sync_projection_meta_cache(domain, scope_key);
"#;

pub const WORLD_IR_UNITS_FTS_TRIGGERS_SQL: &str = r#"
CREATE TRIGGER IF NOT EXISTS trg_world_ir_units_ai AFTER INSERT ON world_ir_units BEGIN
    INSERT INTO world_ir_units_fts(rowid, title, compact_text, activation_condition, trigger_intents_text)
    VALUES (new.id, new.title, new.compact_text, new.activation_condition, new.trigger_intents_text);
END;

CREATE TRIGGER IF NOT EXISTS trg_world_ir_units_ad AFTER DELETE ON world_ir_units BEGIN
    INSERT INTO world_ir_units_fts(world_ir_units_fts, rowid, title, compact_text, activation_condition, trigger_intents_text)
    VALUES ('delete', old.id, old.title, old.compact_text, old.activation_condition, old.trigger_intents_text);
END;

CREATE TRIGGER IF NOT EXISTS trg_world_ir_units_au AFTER UPDATE ON world_ir_units
WHEN old.title IS NOT new.title
  OR old.compact_text IS NOT new.compact_text
  OR old.activation_condition IS NOT new.activation_condition
  OR old.trigger_intents_text IS NOT new.trigger_intents_text BEGIN
    INSERT INTO world_ir_units_fts(world_ir_units_fts, rowid, title, compact_text, activation_condition, trigger_intents_text)
    VALUES ('delete', old.id, old.title, old.compact_text, old.activation_condition, old.trigger_intents_text);
    INSERT INTO world_ir_units_fts(rowid, title, compact_text, activation_condition, trigger_intents_text)
    VALUES (new.id, new.title, new.compact_text, new.activation_condition, new.trigger_intents_text);
END;
"#;

const WORLD_IR_V12_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS world_ir_entries (
    book_name                   TEXT NOT NULL,
    uid                         INTEGER NOT NULL,
    content_sha256              TEXT NOT NULL,
    input_fingerprint           TEXT NOT NULL DEFAULT '',
    ir_version                  INTEGER NOT NULL,
    role_kind                   TEXT NOT NULL,
    audience                    TEXT NOT NULL,
    compiler_mode               TEXT NOT NULL,
    core_card                   TEXT NOT NULL DEFAULT '',
    disambiguation_hints_json   TEXT NOT NULL DEFAULT '[]',
    guarded_external_predicate  TEXT,
    requires_runtime_eval       INTEGER NOT NULL DEFAULT 0,
    compiled_at_ms              INTEGER NOT NULL,
    PRIMARY KEY (book_name, uid)
);

CREATE TABLE IF NOT EXISTS world_ir_units (
    id                      INTEGER PRIMARY KEY AUTOINCREMENT,
    unit_id                 TEXT NOT NULL UNIQUE,
    book_name               TEXT NOT NULL,
    uid                     INTEGER NOT NULL,
    content_sha256          TEXT NOT NULL,
    unit_kind               TEXT NOT NULL,
    facet                   TEXT NOT NULL DEFAULT '',
    domain_slot             TEXT NOT NULL DEFAULT '',
    exclusive_group         TEXT NOT NULL DEFAULT '',
    title                   TEXT NOT NULL DEFAULT '',
    compact_text            TEXT NOT NULL DEFAULT '',
    activation_condition    TEXT NOT NULL DEFAULT '',
    termination_condition   TEXT NOT NULL DEFAULT '',
    trigger_intents_json    TEXT NOT NULL DEFAULT '[]',
    trigger_intents_text    TEXT NOT NULL DEFAULT '',
    byte_start              INTEGER NOT NULL DEFAULT 0,
    byte_end                INTEGER NOT NULL DEFAULT 0,
    token_count             INTEGER NOT NULL DEFAULT 0,
    requires_runtime_eval   INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_world_ir_units_book_uid
    ON world_ir_units(book_name, uid);
CREATE INDEX IF NOT EXISTS idx_world_ir_units_book_domain_slot
    ON world_ir_units(book_name, domain_slot);

CREATE VIRTUAL TABLE IF NOT EXISTS world_ir_units_fts USING fts5(
    title,
    compact_text,
    activation_condition,
    trigger_intents_text,
    content='world_ir_units',
    content_rowid='id',
    tokenize='trigram'
);

CREATE TABLE IF NOT EXISTS world_ir_triples (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    book_name   TEXT NOT NULL,
    uid         INTEGER NOT NULL,
    subject     TEXT NOT NULL,
    predicate   TEXT NOT NULL,
    object      TEXT NOT NULL,
    view_kind   TEXT NOT NULL DEFAULT 'world',
    unit_id     TEXT NOT NULL DEFAULT '',
    weight      REAL NOT NULL DEFAULT 1.0
);

CREATE INDEX IF NOT EXISTS idx_world_ir_triples_book_uid
    ON world_ir_triples(book_name, uid);
CREATE INDEX IF NOT EXISTS idx_world_ir_triples_book_subject
    ON world_ir_triples(book_name, subject);

CREATE TABLE IF NOT EXISTS world_ir_book_manifests (
    book_name            TEXT PRIMARY KEY,
    book_revision        INTEGER NOT NULL DEFAULT 1,
    book_role            TEXT NOT NULL DEFAULT '',
    domain_summary       TEXT NOT NULL DEFAULT '',
    skill_slots_json     TEXT NOT NULL DEFAULT '[]',
    entity_count         INTEGER NOT NULL DEFAULT 0,
    compiled_entry_count INTEGER NOT NULL DEFAULT 0,
    updated_at_ms        INTEGER NOT NULL
);
"#;

const WORLD_IR_V13_INDEXES_DDL: &str = r#"
CREATE INDEX IF NOT EXISTS idx_world_ir_entries_book_ver
    ON world_ir_entries(book_name, ir_version);
CREATE INDEX IF NOT EXISTS idx_world_ir_triples_book_subject_lower
    ON world_ir_triples(book_name, LOWER(subject));
CREATE INDEX IF NOT EXISTS idx_world_ir_triples_book_object_lower
    ON world_ir_triples(book_name, LOWER(object));
"#;

#[cfg(test)]
const WORLD_IR_V14_SEMANTIC_GRAPH_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS world_ir_entity_aliases (
    book_name      TEXT NOT NULL,
    uid            INTEGER NOT NULL,
    canonical_name TEXT NOT NULL DEFAULT '',
    alias_raw      TEXT NOT NULL,
    alias_norm     TEXT NOT NULL,
    alias_source   TEXT NOT NULL DEFAULT 'key',
    PRIMARY KEY (book_name, uid, alias_norm)
);

CREATE INDEX IF NOT EXISTS idx_world_ir_entity_aliases_norm
    ON world_ir_entity_aliases(alias_norm, book_name, uid);

CREATE TABLE IF NOT EXISTS world_ir_dependencies (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    source_book       TEXT NOT NULL,
    source_uid        INTEGER NOT NULL,
    source_unit_id    TEXT NOT NULL DEFAULT '',
    target_book       TEXT NOT NULL,
    target_uid        INTEGER NOT NULL,
    relation          TEXT NOT NULL DEFAULT 'references',
    confidence        REAL NOT NULL DEFAULT 0.0,
    resolution_source TEXT NOT NULL DEFAULT 'exact_alias',
    matched_mention   TEXT NOT NULL DEFAULT ''
);

CREATE INDEX IF NOT EXISTS idx_world_ir_dependencies_source
    ON world_ir_dependencies(source_book, source_uid, confidence DESC, target_book ASC, target_uid ASC);
CREATE INDEX IF NOT EXISTS idx_world_ir_dependencies_target
    ON world_ir_dependencies(target_book, target_uid);

CREATE TABLE IF NOT EXISTS world_ir_book_graph_state (
    book_name                   TEXT PRIMARY KEY,
    book_revision               INTEGER NOT NULL DEFAULT 0,
    graph_generation            INTEGER NOT NULL DEFAULT 0,
    graph_fingerprint           TEXT NOT NULL DEFAULT '',
    scope_books_json            TEXT NOT NULL DEFAULT '[]',
    vector_linked_model_profile TEXT NOT NULL DEFAULT '',
    completed_at_ms             INTEGER NOT NULL DEFAULT 0
);
"#;

const WORLD_IR_V15_TABLES_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS world_ir_entity_aliases (
    book_name      TEXT NOT NULL,
    uid            INTEGER NOT NULL,
    unit_id        TEXT NOT NULL DEFAULT '',
    canonical_name TEXT NOT NULL DEFAULT '',
    alias_raw      TEXT NOT NULL,
    alias_norm     TEXT NOT NULL,
    alias_source   TEXT NOT NULL DEFAULT 'key',
    PRIMARY KEY (book_name, uid, unit_id, alias_norm)
);

CREATE TABLE IF NOT EXISTS world_ir_dependencies (
    id                    INTEGER PRIMARY KEY AUTOINCREMENT,
    source_book           TEXT NOT NULL,
    source_uid            INTEGER NOT NULL,
    source_unit_id        TEXT NOT NULL DEFAULT '',
    target_book           TEXT NOT NULL,
    target_uid            INTEGER NOT NULL,
    target_unit_id        TEXT NOT NULL DEFAULT '',
    scope_hash            TEXT NOT NULL DEFAULT '',
    relation              TEXT NOT NULL DEFAULT 'references',
    polarity              TEXT NOT NULL DEFAULT 'positive',
    confidence            REAL NOT NULL DEFAULT 0.0,
    activation_confidence REAL NOT NULL DEFAULT 0.90,
    activation_condition  TEXT NOT NULL DEFAULT '',
    resolution_source     TEXT NOT NULL DEFAULT 'exact_alias',
    matched_mention       TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS world_ir_book_graph_state (
    book_name                   TEXT PRIMARY KEY,
    book_revision               INTEGER NOT NULL DEFAULT 0,
    graph_generation            INTEGER NOT NULL DEFAULT 0,
    graph_fingerprint           TEXT NOT NULL DEFAULT '',
    scope_books_json            TEXT NOT NULL DEFAULT '[]',
    vector_linked_model_profile TEXT NOT NULL DEFAULT '',
    completed_at_ms             INTEGER NOT NULL DEFAULT 0,
    scope_generation_seq        INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS world_ir_book_scope_views (
    book_name                   TEXT NOT NULL,
    scope_hash                  TEXT NOT NULL,
    book_revision               INTEGER NOT NULL DEFAULT 0,
    graph_generation            INTEGER NOT NULL DEFAULT 0,
    graph_fingerprint           TEXT NOT NULL DEFAULT '',
    scope_books_json            TEXT NOT NULL DEFAULT '[]',
    vector_linked_model_profile TEXT NOT NULL DEFAULT '',
    completed_at_ms             INTEGER NOT NULL DEFAULT 0,
    last_used_at_ms             INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (book_name, scope_hash)
);
"#;

const WORLD_IR_V15_INDEXES_DDL: &str = r#"
CREATE INDEX IF NOT EXISTS idx_world_ir_entity_aliases_norm
    ON world_ir_entity_aliases(alias_norm, book_name, uid, unit_id);
CREATE INDEX IF NOT EXISTS idx_world_ir_dependencies_source_unit_scope
    ON world_ir_dependencies(source_book, source_uid, source_unit_id, scope_hash);
CREATE INDEX IF NOT EXISTS idx_world_ir_dependencies_target
    ON world_ir_dependencies(target_book, target_uid);
CREATE INDEX IF NOT EXISTS idx_world_ir_book_scope_views_lru
    ON world_ir_book_scope_views(book_name, last_used_at_ms ASC, scope_hash ASC);
"#;

/// Covering / partial indexes that let warm `SqliteSyncProjection::scan_selected_metadata`
/// resolve metadata strictly from compact index B-trees without reading table leaf pages or
/// large JSON overflow chains (`full_card_json`, `content`, `extra_raw_json`, `raw_json`).
const SYNC_SCAN_INDEX_SETS: [(&str, &str, &str); 5] = [
    (
        "world_entries",
        "idx_world_entries_l1_custom",
        "CREATE INDEX IF NOT EXISTS idx_world_entries_l1_custom
         ON world_entries(book_name, entry_key)
         WHERE l1_source IN ('manual', 'llm');",
    ),
    (
        "characters",
        "idx_characters_sync_meta",
        "CREATE INDEX IF NOT EXISTS idx_characters_sync_meta
         ON characters(avatar, revision, png_size, png_mtime_ms, updated_at_ms);",
    ),
    (
        "world_books",
        "idx_world_books_sync_meta",
        "CREATE INDEX IF NOT EXISTS idx_world_books_sync_meta
         ON world_books(name, revision, entry_count, updated_at_ms);",
    ),
    (
        "chats",
        "idx_chats_sync_meta",
        "CREATE INDEX IF NOT EXISTS idx_chats_sync_meta
         ON chats(kind, owner_key, file_name, id, revision, message_count, updated_at_ms);",
    ),
    (
        "presets",
        "idx_presets_sync_meta",
        "CREATE INDEX IF NOT EXISTS idx_presets_sync_meta
         ON presets(preset_type, name, revision, sha256, updated_at_ms);",
    ),
];

const SYNC_CACHE_TRIGGER_SETS: [(&str, &[&str], [&str; 3], &str); 9] = [
    (
        "world_books",
        &["world_book", "world_l1"],
        [
            "trg_sync_cache_world_books_ai",
            "trg_sync_cache_world_books_au",
            "trg_sync_cache_world_books_ad",
        ],
        r#"
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_world_books_ai AFTER INSERT ON world_books BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain IN ('world_book', 'world_l1') AND scope_key = new.name;
END;
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_world_books_au AFTER UPDATE ON world_books BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain IN ('world_book', 'world_l1') AND scope_key IN (old.name, new.name);
END;
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_world_books_ad AFTER DELETE ON world_books BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain IN ('world_book', 'world_l1') AND scope_key = old.name;
END;
"#,
    ),
    (
        "world_entries",
        &["world_book", "world_l1"],
        [
            "trg_sync_cache_world_entries_ai",
            "trg_sync_cache_world_entries_au",
            "trg_sync_cache_world_entries_ad",
        ],
        r#"
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_world_entries_ai AFTER INSERT ON world_entries BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain IN ('world_book', 'world_l1') AND scope_key = new.book_name;
END;
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_world_entries_au AFTER UPDATE ON world_entries BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain IN ('world_book', 'world_l1') AND scope_key IN (old.book_name, new.book_name);
END;
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_world_entries_ad AFTER DELETE ON world_entries BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain IN ('world_book', 'world_l1') AND scope_key = old.book_name;
END;
"#,
    ),
    (
        "presets",
        &["preset"],
        [
            "trg_sync_cache_presets_ai",
            "trg_sync_cache_presets_au",
            "trg_sync_cache_presets_ad",
        ],
        r#"
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_presets_ai AFTER INSERT ON presets BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain = 'preset' AND scope_key = new.name;
END;
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_presets_au AFTER UPDATE ON presets BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain = 'preset' AND scope_key IN (old.name, new.name);
END;
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_presets_ad AFTER DELETE ON presets BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain = 'preset' AND scope_key = old.name;
END;
"#,
    ),
    (
        "chat_state_versions",
        &["chat_state"],
        [
            "trg_sync_cache_chat_state_ai",
            "trg_sync_cache_chat_state_au",
            "trg_sync_cache_chat_state_ad",
        ],
        r#"
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_chat_state_ai AFTER INSERT ON chat_state_versions BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain = 'chat_state' AND scope_key = new.workspace_key || '/' || new.state_id;
END;
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_chat_state_au AFTER UPDATE ON chat_state_versions BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain = 'chat_state'
      AND scope_key IN (old.workspace_key || '/' || old.state_id, new.workspace_key || '/' || new.state_id);
END;
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_chat_state_ad AFTER DELETE ON chat_state_versions BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain = 'chat_state' AND scope_key = old.workspace_key || '/' || old.state_id;
END;
"#,
    ),
    (
        "characters",
        &["character"],
        [
            "trg_sync_cache_characters_ai",
            "trg_sync_cache_characters_au",
            "trg_sync_cache_characters_ad",
        ],
        r#"
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_characters_ai AFTER INSERT ON characters BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain = 'character' AND scope_key = new.avatar;
END;
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_characters_au AFTER UPDATE ON characters BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain = 'character' AND scope_key IN (old.avatar, new.avatar);
END;
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_characters_ad AFTER DELETE ON characters BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain = 'character' AND scope_key = old.avatar;
END;
"#,
    ),
    (
        "chats",
        &["chat"],
        [
            "trg_sync_cache_chats_ai",
            "trg_sync_cache_chats_au",
            "trg_sync_cache_chats_ad",
        ],
        r#"
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_chats_ai AFTER INSERT ON chats BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain = 'chat' AND scope_key = CAST(new.id AS TEXT);
END;
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_chats_au AFTER UPDATE ON chats BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain = 'chat' AND scope_key IN (CAST(old.id AS TEXT), CAST(new.id AS TEXT));
END;
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_chats_ad AFTER DELETE ON chats BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain = 'chat' AND scope_key = CAST(old.id AS TEXT);
END;
"#,
    ),
    (
        "chat_messages",
        &["chat"],
        [
            "trg_sync_cache_chat_messages_ai",
            "trg_sync_cache_chat_messages_au",
            "trg_sync_cache_chat_messages_ad",
        ],
        r#"
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_chat_messages_ai AFTER INSERT ON chat_messages BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain = 'chat' AND scope_key = CAST(new.chat_id AS TEXT);
END;
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_chat_messages_au AFTER UPDATE ON chat_messages BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain = 'chat' AND scope_key IN (CAST(old.chat_id AS TEXT), CAST(new.chat_id AS TEXT));
END;
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_chat_messages_ad AFTER DELETE ON chat_messages BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain = 'chat' AND scope_key = CAST(old.chat_id AS TEXT);
END;
"#,
    ),
    (
        "settings_sections",
        &["settings_core"],
        [
            "trg_sync_cache_settings_sections_ai",
            "trg_sync_cache_settings_sections_au",
            "trg_sync_cache_settings_sections_ad",
        ],
        r#"
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_settings_sections_ai AFTER INSERT ON settings_sections
WHEN new.section = 'core' BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain = 'settings_core' AND scope_key = 'core';
END;
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_settings_sections_au AFTER UPDATE ON settings_sections
WHEN old.section = 'core' OR new.section = 'core' BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain = 'settings_core' AND scope_key = 'core';
END;
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_settings_sections_ad AFTER DELETE ON settings_sections
WHEN old.section = 'core' BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain = 'settings_core' AND scope_key = 'core';
END;
"#,
    ),
    (
        "native_settings",
        &["settings_core"],
        [
            "trg_sync_cache_native_settings_ai",
            "trg_sync_cache_native_settings_au",
            "trg_sync_cache_native_settings_ad",
        ],
        r#"
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_native_settings_ai AFTER INSERT ON native_settings
WHEN new.key IN ('global_variables_v1', 'template_global_vars') BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain = 'settings_core' AND scope_key = 'core';
END;
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_native_settings_au AFTER UPDATE ON native_settings
WHEN old.key IN ('global_variables_v1', 'template_global_vars')
  OR new.key IN ('global_variables_v1', 'template_global_vars') BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain = 'settings_core' AND scope_key = 'core';
END;
CREATE TRIGGER IF NOT EXISTS trg_sync_cache_native_settings_ad AFTER DELETE ON native_settings
WHEN old.key IN ('global_variables_v1', 'template_global_vars') BEGIN
    DELETE FROM sync_projection_meta_cache
    WHERE domain = 'settings_core' AND scope_key = 'core';
END;
"#,
    ),
];

pub const CHAT_MESSAGES_FTS_TRIGGERS_SQL: &str = r#"
CREATE TRIGGER IF NOT EXISTS trg_chat_messages_ai AFTER INSERT ON chat_messages BEGIN
    INSERT INTO chat_messages_fts(rowid, mes, name) VALUES (new.id, new.mes, new.name);
END;

CREATE TRIGGER IF NOT EXISTS trg_chat_messages_ad AFTER DELETE ON chat_messages BEGIN
    INSERT INTO chat_messages_fts(chat_messages_fts, rowid, mes, name)
    VALUES ('delete', old.id, old.mes, old.name);
END;

CREATE TRIGGER IF NOT EXISTS trg_chat_messages_au AFTER UPDATE ON chat_messages
WHEN old.mes IS NOT new.mes OR old.name IS NOT new.name BEGIN
    INSERT INTO chat_messages_fts(chat_messages_fts, rowid, mes, name)
    VALUES ('delete', old.id, old.mes, old.name);
    INSERT INTO chat_messages_fts(rowid, mes, name) VALUES (new.id, new.mes, new.name);
END;
"#;
pub const META_V1_KV_UPGRADE_CONFLICTS: &str = "chat_store_kv_v1_conflicts";

/// Preserved v1→v2 `chat_store_kv` collision that could not be provably
/// disambiguated (e.g., edited after migration or lacking a trusted local backup).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatStoreKvUpgradeConflict {
    pub owner_identity: String,
    pub namespace: String,
    pub entry_key: String,
    pub candidate_owners: Vec<String>,
    pub raw_json: String,
    pub updated_at_ms: i64,
    pub backup_candidates: Option<BTreeMap<String, String>>,
    pub reason: String,
    pub recorded_at_ms: i64,
}

const SCHEMA_V1_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS schema_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- =========================================================================
-- Chats & Backups
-- =========================================================================
CREATE TABLE IF NOT EXISTS chats (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL CHECK(kind IN ('character', 'group')),
    owner_key TEXT NOT NULL,
    file_name TEXT NOT NULL,
    integrity TEXT,
    chat_id_hash TEXT,
    header_raw TEXT NOT NULL,
    chat_metadata_raw TEXT,
    message_count INTEGER NOT NULL DEFAULT 0,
    last_message_preview TEXT NOT NULL DEFAULT '',
    last_message_full TEXT NOT NULL DEFAULT '',
    last_message_date TEXT NOT NULL DEFAULT '',
    last_message_epoch_ms INTEGER NOT NULL DEFAULT 0,
    byte_size INTEGER NOT NULL DEFAULT 0,
    revision INTEGER NOT NULL DEFAULT 1,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    UNIQUE(kind, owner_key, file_name)
);

CREATE INDEX IF NOT EXISTS idx_chats_kind_owner_updated
    ON chats(kind, owner_key, updated_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_chats_integrity
    ON chats(integrity) WHERE integrity IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_chats_updated
    ON chats(updated_at_ms DESC);

CREATE TABLE IF NOT EXISTS chat_messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id INTEGER NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    msg_idx INTEGER NOT NULL,
    role TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    send_date TEXT NOT NULL DEFAULT '',
    mes TEXT NOT NULL DEFAULT '',
    raw_json TEXT NOT NULL,
    UNIQUE(chat_id, msg_idx)
);

CREATE VIRTUAL TABLE IF NOT EXISTS chat_messages_fts USING fts5(
    mes,
    name,
    content='chat_messages',
    content_rowid='id',
    tokenize='trigram'
);

CREATE TABLE IF NOT EXISTS chat_store_kv (
    scope_kind TEXT NOT NULL CHECK(scope_kind IN ('character', 'group')),
    owner_key TEXT NOT NULL DEFAULT '',
    owner_identity TEXT NOT NULL,
    namespace TEXT NOT NULL,
    entry_key TEXT NOT NULL,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (scope_kind, owner_key, owner_identity, namespace, entry_key)
);

CREATE INDEX IF NOT EXISTS idx_chat_store_kv_owner
    ON chat_store_kv(scope_kind, owner_key, owner_identity);

CREATE TABLE IF NOT EXISTS chat_store_kv_v1_conflicts (
    owner_identity TEXT NOT NULL,
    namespace TEXT NOT NULL,
    entry_key TEXT NOT NULL,
    candidate_owners_json TEXT NOT NULL,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    backup_candidates_json TEXT,
    reason TEXT NOT NULL,
    recorded_at_ms INTEGER NOT NULL,
    PRIMARY KEY (owner_identity, namespace, entry_key)
);

CREATE TABLE IF NOT EXISTS chat_backups (
    file_name TEXT PRIMARY KEY,
    backup_kind TEXT NOT NULL,
    prefix TEXT NOT NULL,
    source_name TEXT NOT NULL,
    content_sig TEXT NOT NULL,
    format TEXT NOT NULL,
    byte_size INTEGER NOT NULL,
    compressed_size INTEGER NOT NULL,
    message_count INTEGER NOT NULL,
    last_message_preview TEXT NOT NULL DEFAULT '',
    last_message_date TEXT NOT NULL DEFAULT '',
    created_at_ms INTEGER NOT NULL,
    payload BLOB NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_chat_backups_prefix_created
    ON chat_backups(prefix, created_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_chat_backups_created
    ON chat_backups(created_at_ms DESC);

-- =========================================================================
-- Settings, Core Config & Extension Store KV
-- =========================================================================
CREATE TABLE IF NOT EXISTS settings_sections (
    section TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS native_settings (
    key TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS settings_snapshots (
    id TEXT PRIMARY KEY,
    created_at_ms INTEGER NOT NULL,
    raw_json TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_settings_snapshots_created
    ON settings_snapshots(created_at_ms DESC);

CREATE TABLE IF NOT EXISTS groups (
    id TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS themes (
    name TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS quick_replies (
    name TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS secrets (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS prompt_cache (
    cache_key TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS llm_connections (
    id TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS mcp_servers (
    id TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    catalog_json TEXT,
    updated_at_ms INTEGER NOT NULL,
    headers_updated_at_ms INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS extension_kv (
    namespace TEXT NOT NULL,
    table_name TEXT NOT NULL,
    entry_key TEXT NOT NULL,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (namespace, table_name, entry_key)
);

-- =========================================================================
-- Userdata: Characters Metadata, World Info, Agent Records
-- =========================================================================
CREATE TABLE IF NOT EXISTS characters (
    avatar TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    chat_stem TEXT,
    shallow_json TEXT NOT NULL,
    full_card_json TEXT NOT NULL,
    png_size INTEGER NOT NULL DEFAULT 0,
    png_mtime_ms INTEGER NOT NULL DEFAULT 0,
    png_ctime_ms INTEGER NOT NULL DEFAULT 0,
    updated_at_ms INTEGER NOT NULL,
    revision INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE IF NOT EXISTS agent_profiles (
    id TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS agent_sessions (
    session_id TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS agent_session_meta (
    key TEXT PRIMARY KEY,
    raw_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS agent_session_messages (
    session_id TEXT NOT NULL REFERENCES agent_sessions(session_id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    raw_json TEXT NOT NULL,
    PRIMARY KEY (session_id, seq)
);

CREATE TABLE IF NOT EXISTS agent_runs (
    run_id TEXT PRIMARY KEY,
    scope_kind TEXT NOT NULL,
    scope_id TEXT NOT NULL,
    session_id TEXT,
    status TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    raw_json TEXT NOT NULL,
    summary_json TEXT,
    checkpoint_json TEXT,
    manifest_json TEXT,
    input_prompt_json TEXT,
    input_profile_json TEXT,
    input_persist_json TEXT
);

CREATE INDEX IF NOT EXISTS idx_agent_runs_scope_updated
    ON agent_runs(scope_kind, scope_id, updated_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_agent_runs_session_updated
    ON agent_runs(session_id, updated_at_ms DESC) WHERE session_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS agent_run_events (
    run_id TEXT NOT NULL REFERENCES agent_runs(run_id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    invocation_id TEXT,
    raw_json TEXT NOT NULL,
    PRIMARY KEY (run_id, seq)
);

CREATE INDEX IF NOT EXISTS idx_agent_run_events_invocation
    ON agent_run_events(run_id, invocation_id, seq) WHERE invocation_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS agent_run_invocations (
    run_id TEXT NOT NULL REFERENCES agent_runs(run_id) ON DELETE CASCADE,
    invocation_id TEXT NOT NULL,
    raw_json TEXT NOT NULL,
    PRIMARY KEY (run_id, invocation_id)
);

CREATE TABLE IF NOT EXISTS agent_run_tasks (
    run_id TEXT NOT NULL REFERENCES agent_runs(run_id) ON DELETE CASCADE,
    task_id TEXT NOT NULL,
    raw_json TEXT NOT NULL,
    PRIMARY KEY (run_id, task_id)
);
"#;

/// Applies schema creation or upgrades. Returns `Ok(true)` when legacy tables were
/// dropped and the caller should compact the database with `VACUUM` outside the transaction.
pub(super) fn apply_migrations(
    conn: &mut Connection,
    db_path: &Path,
    on_stage: &dyn Fn(&str),
) -> Result<bool, DomainError> {
    let current_version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| map_sqlite_error("Failed to read SQLite user_version", error))?;

    if current_version > SCHEMA_VERSION {
        return Err(DomainError::InvalidData(format!(
            "Unsupported SQLite library schema version {} (runtime supports up to {})",
            current_version, SCHEMA_VERSION
        )));
    }

    if current_version == SCHEMA_VERSION {
        ensure_v7_output_side_effects_schema(conn)?;
        ensure_v9_schema(conn)?;
        let dropped_retired = ensure_v10_sync_projection_cache(conn)?;
        ensure_v12_world_ir_schema(conn)?;
        ensure_v13_world_ir_schema(conn)?;
        ensure_v15_world_ir_schema(conn)?;
        ensure_v16_mcp_headers_clock(conn)?;
        let v17_vacuum = ensure_v17_world_ir_dependency_indexes(conn)?;
        return Ok(dropped_retired || v17_vacuum);
    }

    let migration_started = std::time::Instant::now();
    if current_version >= 1 {
        tracing::info!(
            from_version = current_version,
            to_version = SCHEMA_VERSION,
            "Starting SQLite schema migration"
        );
    }

    if current_version >= 1 {
        on_stage("migrating_schema");
    }

    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| map_sqlite_error("Failed to begin schema migration transaction", error))?;

    if current_version < 1 {
        tx.execute_batch(SCHEMA_V1_SQL)
            .map_err(|error| map_sqlite_error("Failed to apply SQLite schema", error))?;
        tx.execute_batch(WORLD_INFO_AND_CHAT_STATE_V5_DDL)
            .map_err(|error| {
                map_sqlite_error("Failed to apply v5 world_books/chat_state schema", error)
            })?;
        tx.execute_batch(CHAT_OUTPUT_SIDE_EFFECTS_V6_DDL)
            .map_err(|error| {
                map_sqlite_error("Failed to apply v6 chat_output_side_effects schema", error)
            })?;
        tx.execute_batch(PRESETS_AND_WORLD_EDGES_V8_DDL)
            .map_err(|error| {
                map_sqlite_error("Failed to apply v8 presets/world_edges schema", error)
            })?;
        ensure_v9_schema_in_tx(&tx)?;
        let _ = ensure_v10_sync_projection_cache_in_tx(&tx)?;
        ensure_v12_world_ir_schema_in_tx(&tx)?;
        ensure_v13_world_ir_schema_in_tx(&tx)?;
        ensure_v15_world_ir_schema_in_tx(&tx)?;
        ensure_v16_mcp_headers_clock_in_tx(&tx)?;
        let _ = ensure_v17_world_ir_dependency_indexes_in_tx(&tx, false)?;
        tx.execute_batch(CHAT_MESSAGES_FTS_TRIGGERS_SQL)
            .map_err(|error| {
                map_sqlite_error("Failed to create chat_messages FTS triggers", error)
            })?;
        tx.execute_batch(WORLD_ENTRIES_FTS_TRIGGERS_SQL)
            .map_err(|error| {
                map_sqlite_error("Failed to create world_entries FTS triggers", error)
            })?;
    } else if current_version < 2 {
        migrate_v1_to_v2_in_tx(&tx, db_path)?;
    }

    if (1..3).contains(&current_version) {
        // Idempotently ensure `chat_store_kv_v1_conflicts` exists for legacy `user_version = 2`
        // databases created before that table was added (e.g. revision `33cac00e`).
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS chat_store_kv_v1_conflicts (
                owner_identity TEXT NOT NULL,
                namespace TEXT NOT NULL,
                entry_key TEXT NOT NULL,
                candidate_owners_json TEXT NOT NULL,
                raw_json TEXT NOT NULL,
                updated_at_ms INTEGER NOT NULL,
                backup_candidates_json TEXT,
                reason TEXT NOT NULL,
                recorded_at_ms INTEGER NOT NULL,
                PRIMARY KEY (owner_identity, namespace, entry_key)
            );",
        )
        .map_err(|error| {
            map_sqlite_error("Failed to ensure chat_store_kv_v1_conflicts table", error)
        })?;
    }

    let mut dropped_legacy_tables = false;
    if (1..4).contains(&current_version) {
        let had_table: bool = tx
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name IN ('world_info_entries', 'world_info_entries_fts') LIMIT 1",
                [],
                |_| Ok(true),
            )
            .optional()
            .map_err(|error| map_sqlite_error("Check legacy world_info_entries table", error))?
            .unwrap_or(false);
        tx.execute_batch(
            "DROP TRIGGER IF EXISTS trg_world_info_entries_ai;
             DROP TRIGGER IF EXISTS trg_world_info_entries_ad;
             DROP TRIGGER IF EXISTS trg_world_info_entries_au;
             DROP TABLE IF EXISTS world_info_entries_fts;
             DROP TABLE IF EXISTS world_info_entries;",
        )
        .map_err(|error| {
            map_sqlite_error("Failed to drop redundant world_info_entries tables", error)
        })?;
        dropped_legacy_tables |= had_table;
    }

    if (1..5).contains(&current_version) {
        let dropped_v4 = migrate_v4_to_v5_in_tx(&tx)?;
        dropped_legacy_tables |= dropped_v4;
    }

    if (1..6).contains(&current_version) {
        tx.execute_batch(CHAT_OUTPUT_SIDE_EFFECTS_V6_DDL)
            .map_err(|error| {
                map_sqlite_error(
                    "Failed to apply v6 chat_output_side_effects migration",
                    error,
                )
            })?;
    } else if (6..13).contains(&current_version) {
        ensure_v7_output_side_effects_schema_in_tx(&tx)?;
    }

    if (1..8).contains(&current_version) {
        tx.execute_batch(PRESETS_AND_WORLD_EDGES_V8_DDL)
            .map_err(|error| {
                map_sqlite_error("Failed to apply v8 presets/world_edges migration", error)
            })?;
    }

    if (1..12).contains(&current_version) {
        ensure_v9_schema_in_tx(&tx)?;
        dropped_legacy_tables |= ensure_v10_sync_projection_cache_in_tx(&tx)?;
        if (1..11).contains(&current_version) {
            dropped_legacy_tables |= drop_redundant_chat_messages_chat_idx_in_tx(&tx)?;
        }
    }

    if (1..13).contains(&current_version) {
        ensure_v12_world_ir_schema_in_tx(&tx)?;
        ensure_v13_world_ir_schema_in_tx(&tx)?;
    }

    if (1..15).contains(&current_version) {
        ensure_v15_world_ir_schema_in_tx(&tx)?;
    }

    if (1..16).contains(&current_version) {
        ensure_v16_mcp_headers_clock_in_tx(&tx)?;
    }

    if (1..17).contains(&current_version) {
        let v17_vacuum = ensure_v17_world_ir_dependency_indexes_in_tx(&tx, true)?;
        dropped_legacy_tables |= v17_vacuum;
    }

    tx.execute(
        "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('schema_version', ?1)",
        [SCHEMA_VERSION.to_string()],
    )
    .map_err(|error| map_sqlite_error("Failed to record SQLite schema_version", error))?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)
        .map_err(|error| map_sqlite_error("Failed to update SQLite user_version", error))?;

    tx.commit()
        .map_err(|error| map_sqlite_error("Failed to commit SQLite schema migration", error))?;

    if current_version >= 1 {
        tracing::info!(
            from_version = current_version,
            to_version = SCHEMA_VERSION,
            dropped_legacy_tables,
            elapsed_ms = migration_started.elapsed().as_millis(),
            "Completed SQLite schema migration"
        );
    }

    Ok(dropped_legacy_tables)
}

/// Drops the redundant explicit `idx_chat_messages_chat_idx` index on `chat_messages(chat_id, msg_idx)`
/// ONLY after confirming via SQLite catalog PRAGMAs that:
/// 1. `idx_chat_messages_chat_idx` is a non-unique, non-partial explicit (`origin = 'c'`) index
///    with key columns `[(chat_id, ASC, BINARY), (msg_idx, ASC, BINARY)]`, and
/// 2. Another unique, non-partial index on `chat_messages` (e.g., the `UNIQUE(chat_id, msg_idx)`
///    autoindex) covers the exact same key columns, sort directions, and collations.
fn drop_redundant_chat_messages_chat_idx_in_tx(tx: &Transaction<'_>) -> Result<bool, DomainError> {
    const TARGET_INDEX: &str = "idx_chat_messages_chat_idx";

    if !sqlite_object_exists(tx, "table", "chat_messages")? {
        return Ok(false);
    }

    struct IndexEntry {
        name: String,
        unique: i64,
        origin: String,
        partial: i64,
    }

    let indexes: Vec<IndexEntry> = {
        let mut stmt = tx
            .prepare(
                "SELECT name, \"unique\", origin, partial FROM pragma_index_list('chat_messages')",
            )
            .map_err(|e| map_sqlite_error("Prepare pragma_index_list(chat_messages)", e))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(IndexEntry {
                    name: r.get(0)?,
                    unique: r.get(1)?,
                    origin: r.get(2)?,
                    partial: r.get(3)?,
                })
            })
            .map_err(|e| map_sqlite_error("Query pragma_index_list(chat_messages)", e))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| map_sqlite_error("Read pragma_index_list(chat_messages)", e))?
    };

    let Some(target) = indexes.iter().find(|entry| entry.name == TARGET_INDEX) else {
        return Ok(false);
    };

    let read_key_columns =
        |index_name: &str| -> Result<Vec<(Option<String>, i64, String)>, DomainError> {
            let mut stmt = tx
                .prepare(
                    "SELECT name, \"desc\", coll
                 FROM pragma_index_xinfo(?1)
                 WHERE \"key\" = 1
                 ORDER BY seqno ASC",
                )
                .map_err(|e| map_sqlite_error("Prepare pragma_index_xinfo", e))?;
            let rows = stmt
                .query_map([index_name], |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .map_err(|e| map_sqlite_error("Query pragma_index_xinfo", e))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| map_sqlite_error("Read pragma_index_xinfo", e))
        };

    let is_chat_id_msg_idx_keys = |cols: &[(Option<String>, i64, String)]| -> bool {
        cols.len() == 2
            && cols[0].0.as_deref() == Some("chat_id")
            && cols[0].1 == 0
            && cols[0].2.eq_ignore_ascii_case("BINARY")
            && cols[1].0.as_deref() == Some("msg_idx")
            && cols[1].1 == 0
            && cols[1].2.eq_ignore_ascii_case("BINARY")
    };

    let target_keys = read_key_columns(&target.name)?;
    let target_is_expected = target.unique == 0
        && target.partial == 0
        && target.origin == "c"
        && is_chat_id_msg_idx_keys(&target_keys);
    if !target_is_expected {
        tracing::warn!(
            unique = target.unique,
            partial = target.partial,
            origin = %target.origin,
            keys = ?target_keys,
            "Keeping idx_chat_messages_chat_idx because its definition does not match the expected redundant index"
        );
        return Ok(false);
    }

    let mut has_equivalent_unique_index = false;
    for candidate in &indexes {
        if candidate.name == TARGET_INDEX || candidate.unique != 1 || candidate.partial != 0 {
            continue;
        }
        let candidate_keys = read_key_columns(&candidate.name)?;
        if is_chat_id_msg_idx_keys(&candidate_keys) {
            has_equivalent_unique_index = true;
            break;
        }
    }

    if !has_equivalent_unique_index {
        tracing::warn!(
            "Keeping idx_chat_messages_chat_idx because no covering unique non-partial index on chat_messages(chat_id, msg_idx) was found"
        );
        return Ok(false);
    }

    tx.execute_batch("DROP INDEX IF EXISTS idx_chat_messages_chat_idx;")
        .map_err(|e| map_sqlite_error("Drop redundant idx_chat_messages_chat_idx", e))?;
    Ok(true)
}

fn table_has_column(conn: &Connection, table: &str, col: &str) -> Result<bool, DomainError> {
    let sql = match table {
        "pending_character_avatar_ops" => {
            "SELECT 1 FROM pragma_table_info('pending_character_avatar_ops') WHERE name = ?1 LIMIT 1"
        }
        "characters" => "SELECT 1 FROM pragma_table_info('characters') WHERE name = ?1 LIMIT 1",
        "world_ir_entries" => {
            "SELECT 1 FROM pragma_table_info('world_ir_entries') WHERE name = ?1 LIMIT 1"
        }
        "world_ir_units" => {
            "SELECT 1 FROM pragma_table_info('world_ir_units') WHERE name = ?1 LIMIT 1"
        }
        "world_ir_book_graph_state" => {
            "SELECT 1 FROM pragma_table_info('world_ir_book_graph_state') WHERE name = ?1 LIMIT 1"
        }
        "world_ir_entity_aliases" => {
            "SELECT 1 FROM pragma_table_info('world_ir_entity_aliases') WHERE name = ?1 LIMIT 1"
        }
        "world_ir_dependencies" => {
            "SELECT 1 FROM pragma_table_info('world_ir_dependencies') WHERE name = ?1 LIMIT 1"
        }
        "world_ir_book_scope_views" => {
            "SELECT 1 FROM pragma_table_info('world_ir_book_scope_views') WHERE name = ?1 LIMIT 1"
        }
        "mcp_servers" => "SELECT 1 FROM pragma_table_info('mcp_servers') WHERE name = ?1 LIMIT 1",
        _ => {
            return Err(DomainError::InternalError(format!(
                "Unsupported table column inspection target: {table}"
            )));
        }
    };
    let found: bool = conn
        .query_row(sql, [col], |_| Ok(true))
        .optional()
        .map_err(|e| map_sqlite_error(&format!("Inspect {table}.{col} column"), e))?
        .unwrap_or(false);
    Ok(found)
}

fn sqlite_object_exists(
    conn: &Connection,
    object_type: &str,
    name: &str,
) -> Result<bool, DomainError> {
    let found: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = ?1 AND name = ?2 LIMIT 1",
            params![object_type, name],
            |_| Ok(true),
        )
        .optional()
        .map_err(|e| map_sqlite_error(&format!("Inspect sqlite_master for {name}"), e))?
        .unwrap_or(false);
    Ok(found)
}

fn v9_schema_healthy(conn: &Connection) -> Result<bool, DomainError> {
    let characters_ok = !sqlite_object_exists(conn, "table", "characters")?
        || table_has_column(conn, "characters", "revision")?;
    Ok(sqlite_object_exists(conn, "table", "moving_ui_presets")?
        && sqlite_object_exists(conn, "table", "pending_character_avatar_ops")?
        && sqlite_object_exists(conn, "index", "idx_pending_character_avatar_ops_seq")?
        && table_has_column(conn, "pending_character_avatar_ops", "op_seq")?
        && table_has_column(
            conn,
            "pending_character_avatar_ops",
            "expected_source_sha256",
        )?
        && characters_ok)
}

/// Applies v9 tables, self-heals any missing columns on early v9 / upgraded tables, and creates
/// dependent indexes strictly AFTER columns exist (R4-P1-01, R4-P1-03).
fn ensure_v9_schema_in_tx(conn: &Connection) -> Result<(), DomainError> {
    conn.execute_batch(MOVING_UI_V9_TABLES_DDL)
        .map_err(|error| {
            map_sqlite_error(
                "Failed to ensure v9 moving_ui_presets and pending_character_avatar_ops tables",
                error,
            )
        })?;

    for (table, col, alter_sql) in [
        (
            "pending_character_avatar_ops",
            "op_seq",
            "ALTER TABLE pending_character_avatar_ops ADD COLUMN op_seq INTEGER NOT NULL DEFAULT 0;",
        ),
        (
            "pending_character_avatar_ops",
            "expected_source_sha256",
            "ALTER TABLE pending_character_avatar_ops ADD COLUMN expected_source_sha256 TEXT;",
        ),
        (
            "characters",
            "revision",
            "ALTER TABLE characters ADD COLUMN revision INTEGER NOT NULL DEFAULT 1;",
        ),
    ] {
        if sqlite_object_exists(conn, "table", table)? && !table_has_column(conn, table, col)? {
            conn.execute_batch(alter_sql)
                .map_err(|e| map_sqlite_error(&format!("Add {col} column to {table}"), e))?;
        }
    }

    conn.execute_batch(MOVING_UI_V9_INDEXES_DDL)
        .map_err(|e| map_sqlite_error("Ensure idx_pending_character_avatar_ops_seq index", e))?;
    Ok(())
}

/// Self-heals early development v9 databases created before `pending_character_avatar_ops`
/// added `op_seq`, `expected_source_sha256`, `idx_pending_character_avatar_ops_seq`, or
/// `characters.revision`. Takes zero write locks when the schema is already healthy.
fn ensure_v9_schema(conn: &mut Connection) -> Result<(), DomainError> {
    if v9_schema_healthy(conn)? {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| map_sqlite_error("Begin v9 schema self-heal tx", e))?;
    ensure_v9_schema_in_tx(&tx)?;
    tx.commit()
        .map_err(|e| map_sqlite_error("Commit v9 schema self-heal tx", e))?;
    Ok(())
}

const RETIRED_SCRIPT_TABLES: &[&str] = &["scripts", "script_scope_seed_state"];
const RETIRED_SCRIPT_TRIGGERS: &[&str] = &[
    "trg_sync_cache_scripts_ai",
    "trg_sync_cache_scripts_au",
    "trg_sync_cache_scripts_ad",
    "trg_sync_cache_script_seed_ai",
    "trg_sync_cache_script_seed_au",
    "trg_sync_cache_script_seed_ad",
];

fn has_retired_scripts_artifacts(conn: &Connection) -> Result<bool, DomainError> {
    for table in RETIRED_SCRIPT_TABLES {
        if sqlite_object_exists(conn, "table", table)? {
            return Ok(true);
        }
    }
    for trigger in RETIRED_SCRIPT_TRIGGERS {
        if sqlite_object_exists(conn, "trigger", trigger)? {
            return Ok(true);
        }
    }
    let has_dead_cache_rows: bool = conn
        .query_row(
            "SELECT 1 FROM sync_projection_meta_cache WHERE domain = 'script_scope' LIMIT 1",
            [],
            |_| Ok(true),
        )
        .optional()
        .map_err(|e| {
            map_sqlite_error(
                "Check retired script_scope sync_projection_meta_cache rows",
                e,
            )
        })?
        .unwrap_or(false);
    Ok(has_dead_cache_rows)
}

/// Idempotently drops retired Native TavernHelper script tables/triggers and purges dead
/// `script_scope` rows from `sync_projection_meta_cache`. Returns `Ok(true)` when at least
/// one retired table was dropped (signaling optional post-migration compaction).
fn cleanup_retired_scripts_schema_in_tx(conn: &Connection) -> Result<bool, DomainError> {
    let mut dropped_table = false;
    for table in RETIRED_SCRIPT_TABLES {
        if sqlite_object_exists(conn, "table", table)? {
            dropped_table = true;
            break;
        }
    }
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS trg_sync_cache_scripts_ai;
         DROP TRIGGER IF EXISTS trg_sync_cache_scripts_au;
         DROP TRIGGER IF EXISTS trg_sync_cache_scripts_ad;
         DROP TRIGGER IF EXISTS trg_sync_cache_script_seed_ai;
         DROP TRIGGER IF EXISTS trg_sync_cache_script_seed_au;
         DROP TRIGGER IF EXISTS trg_sync_cache_script_seed_ad;
         DROP TABLE IF EXISTS scripts;
         DROP TABLE IF EXISTS script_scope_seed_state;",
    )
    .map_err(|e| map_sqlite_error("Drop retired scripts tables and triggers", e))?;
    conn.execute(
        "DELETE FROM sync_projection_meta_cache WHERE domain = 'script_scope'",
        [],
    )
    .map_err(|e| {
        map_sqlite_error(
            "Purge retired script_scope rows from sync_projection_meta_cache",
            e,
        )
    })?;
    Ok(dropped_table)
}

fn v10_schema_healthy(conn: &Connection) -> Result<bool, DomainError> {
    if !sqlite_object_exists(conn, "table", "sync_projection_meta_cache")?
        || !sqlite_object_exists(conn, "index", "idx_sync_projection_meta_cache_domain_scope")?
    {
        return Ok(false);
    }
    if has_retired_scripts_artifacts(conn)? {
        return Ok(false);
    }
    for (table, index_name, _) in SYNC_SCAN_INDEX_SETS {
        if !sqlite_object_exists(conn, "table", table)? {
            continue;
        }
        if !sqlite_object_exists(conn, "index", index_name)? {
            return Ok(false);
        }
    }
    for (table, _, trigger_names, _) in SYNC_CACHE_TRIGGER_SETS {
        if !sqlite_object_exists(conn, "table", table)? {
            continue;
        }
        for trigger_name in trigger_names {
            if !sqlite_object_exists(conn, "trigger", trigger_name)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Applies v10 `sync_projection_meta_cache` table, index, and per-table auto-invalidation
/// triggers (guarded on parent table existence for minimal legacy test schemas), and cleans up
/// retired Native TavernHelper script schema artifacts.
///
/// Whenever one or more invalidation triggers for a table are missing and have to be
/// recreated during self-heal (P2-01), all historical cache rows belonging to the affected
/// domains are purged inside the same transaction so edits that occurred while the trigger
/// was absent can never hit stale cached metadata.
fn ensure_v10_sync_projection_cache_in_tx(conn: &Connection) -> Result<bool, DomainError> {
    conn.execute_batch(SYNC_PROJECTION_META_CACHE_V10_DDL)
        .map_err(|e| {
            map_sqlite_error("Failed to ensure v10 sync_projection_meta_cache table", e)
        })?;
    let dropped_retired_tables = cleanup_retired_scripts_schema_in_tx(conn)?;
    for (table, index_name, index_sql) in SYNC_SCAN_INDEX_SETS {
        if !sqlite_object_exists(conn, "table", table)? {
            continue;
        }
        if !sqlite_object_exists(conn, "index", index_name)? {
            conn.execute_batch(index_sql).map_err(|e| {
                map_sqlite_error(
                    &format!("Failed to create sync scan index {index_name} on {table}"),
                    e,
                )
            })?;
        }
    }
    let mut domains_to_purge = BTreeSet::<&'static str>::new();
    for (table, affected_domains, trigger_names, trigger_sql) in SYNC_CACHE_TRIGGER_SETS {
        if !sqlite_object_exists(conn, "table", table)? {
            continue;
        }
        let mut any_missing = false;
        for trigger_name in trigger_names {
            if !sqlite_object_exists(conn, "trigger", trigger_name)? {
                any_missing = true;
                break;
            }
        }
        if any_missing {
            conn.execute_batch(trigger_sql).map_err(|e| {
                map_sqlite_error(
                    &format!("Failed to create sync_projection_meta_cache triggers for {table}"),
                    e,
                )
            })?;
            domains_to_purge.extend(affected_domains.iter().copied());
        }
    }
    for domain in domains_to_purge {
        conn.execute(
            "DELETE FROM sync_projection_meta_cache WHERE domain = ?1",
            [domain],
        )
        .map_err(|e| {
            map_sqlite_error(
                &format!("Purge stale sync_projection_meta_cache rows for healed domain {domain}"),
                e,
            )
        })?;
    }
    Ok(dropped_retired_tables)
}

fn ensure_v10_sync_projection_cache(conn: &mut Connection) -> Result<bool, DomainError> {
    if v10_schema_healthy(conn)? {
        return Ok(false);
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| map_sqlite_error("Begin v10 sync_projection_meta_cache self-heal tx", e))?;
    let dropped_retired_tables = ensure_v10_sync_projection_cache_in_tx(&tx)?;
    tx.commit()
        .map_err(|e| map_sqlite_error("Commit v10 sync_projection_meta_cache self-heal tx", e))?;
    Ok(dropped_retired_tables)
}

fn v12_world_ir_schema_healthy(conn: &Connection) -> Result<bool, DomainError> {
    for table in [
        "world_ir_entries",
        "world_ir_units",
        "world_ir_units_fts",
        "world_ir_triples",
        "world_ir_book_manifests",
    ] {
        if !sqlite_object_exists(conn, "table", table)? {
            return Ok(false);
        }
    }
    for index in [
        "idx_world_ir_units_book_uid",
        "idx_world_ir_units_book_domain_slot",
        "idx_world_ir_triples_book_uid",
        "idx_world_ir_triples_book_subject",
    ] {
        if !sqlite_object_exists(conn, "index", index)? {
            return Ok(false);
        }
    }
    for trigger in [
        "trg_world_ir_units_ai",
        "trg_world_ir_units_ad",
        "trg_world_ir_units_au",
    ] {
        if !sqlite_object_exists(conn, "trigger", trigger)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Applies v12 purely-derived World Compiler IR tables, indexes, and FTS5 triggers without
/// altering `world_books` or `world_entries`. Whenever `world_ir_units_fts` or any of its sync
/// triggers was missing, unconditionally rebuilds `world_ir_units_fts` inside the same
/// transaction so an emptied `world_ir_units` table cannot retain ghost FTS5 index entries.
fn ensure_v12_world_ir_schema_in_tx(conn: &Connection) -> Result<(), DomainError> {
    let fts_was_missing = !sqlite_object_exists(conn, "table", "world_ir_units_fts")?
        || !sqlite_object_exists(conn, "trigger", "trg_world_ir_units_ai")?
        || !sqlite_object_exists(conn, "trigger", "trg_world_ir_units_ad")?
        || !sqlite_object_exists(conn, "trigger", "trg_world_ir_units_au")?;

    conn.execute_batch(WORLD_IR_V12_DDL)
        .map_err(|error| map_sqlite_error("Failed to apply v12 world_ir tables schema", error))?;
    conn.execute_batch(WORLD_IR_UNITS_FTS_TRIGGERS_SQL)
        .map_err(|error| {
            map_sqlite_error("Failed to create v12 world_ir_units_fts triggers", error)
        })?;

    if fts_was_missing {
        conn.execute_batch("INSERT INTO world_ir_units_fts(world_ir_units_fts) VALUES('rebuild');")
            .map_err(|error| map_sqlite_error("Rebuild world_ir_units_fts", error))?;
    }

    Ok(())
}

fn ensure_v12_world_ir_schema(conn: &mut Connection) -> Result<(), DomainError> {
    if v12_world_ir_schema_healthy(conn)? {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| map_sqlite_error("Begin v12 world_ir schema self-heal tx", e))?;
    ensure_v12_world_ir_schema_in_tx(&tx)?;
    tx.commit()
        .map_err(|e| map_sqlite_error("Commit v12 world_ir schema self-heal tx", e))?;
    Ok(())
}

fn v13_world_ir_schema_healthy(conn: &Connection) -> Result<bool, DomainError> {
    if !sqlite_object_exists(conn, "table", "world_ir_entries")?
        || !sqlite_object_exists(conn, "table", "world_ir_units")?
        || !sqlite_object_exists(conn, "table", "world_ir_triples")?
    {
        return Ok(false);
    }
    if !table_has_column(conn, "world_ir_entries", "input_fingerprint")?
        || !table_has_column(conn, "world_ir_entries", "requires_runtime_eval")?
        || !table_has_column(conn, "world_ir_units", "requires_runtime_eval")?
    {
        return Ok(false);
    }
    for index in [
        "idx_world_ir_entries_book_ver",
        "idx_world_ir_triples_book_subject_lower",
        "idx_world_ir_triples_book_object_lower",
    ] {
        if !sqlite_object_exists(conn, "index", index)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Idempotently applies v13 World Compiler IR columns (`input_fingerprint`,
/// `requires_runtime_eval`) and indexed on-demand retrieval indexes.
fn ensure_v13_world_ir_schema_in_tx(conn: &Connection) -> Result<(), DomainError> {
    for (table, col, alter_sql) in [
        (
            "world_ir_entries",
            "input_fingerprint",
            "ALTER TABLE world_ir_entries ADD COLUMN input_fingerprint TEXT NOT NULL DEFAULT '';",
        ),
        (
            "world_ir_entries",
            "requires_runtime_eval",
            "ALTER TABLE world_ir_entries ADD COLUMN requires_runtime_eval INTEGER NOT NULL DEFAULT 0;",
        ),
        (
            "world_ir_units",
            "requires_runtime_eval",
            "ALTER TABLE world_ir_units ADD COLUMN requires_runtime_eval INTEGER NOT NULL DEFAULT 0;",
        ),
    ] {
        if sqlite_object_exists(conn, "table", table)? && !table_has_column(conn, table, col)? {
            conn.execute_batch(alter_sql)
                .map_err(|e| map_sqlite_error(&format!("Add {col} column to {table}"), e))?;
        }
    }

    conn.execute_batch(WORLD_IR_V13_INDEXES_DDL)
        .map_err(|error| map_sqlite_error("Failed to create v13 world_ir indexes", error))?;
    Ok(())
}

/// Self-heals v13 World Compiler IR columns and indexes with zero write locks when healthy.
fn ensure_v13_world_ir_schema(conn: &mut Connection) -> Result<(), DomainError> {
    if v13_world_ir_schema_healthy(conn)? {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| map_sqlite_error("Begin v13 world_ir schema self-heal tx", e))?;
    ensure_v13_world_ir_schema_in_tx(&tx)?;
    tx.commit()
        .map_err(|e| map_sqlite_error("Commit v13 world_ir schema self-heal tx", e))?;
    Ok(())
}

#[cfg(test)]
fn v14_world_ir_schema_healthy(conn: &Connection) -> Result<bool, DomainError> {
    for table in [
        "world_ir_entity_aliases",
        "world_ir_dependencies",
        "world_ir_book_graph_state",
    ] {
        if !sqlite_object_exists(conn, "table", table)? {
            return Ok(false);
        }
    }
    for col in ["graph_generation", "scope_books_json"] {
        if !table_has_column(conn, "world_ir_book_graph_state", col)? {
            return Ok(false);
        }
    }
    for index in [
        "idx_world_ir_entity_aliases_norm",
        "idx_world_ir_dependencies_source_unit_scope",
        "idx_world_ir_dependencies_target",
    ] {
        if !sqlite_object_exists(conn, "index", index)? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
fn ensure_v14_world_ir_schema_in_tx(conn: &Connection) -> Result<(), DomainError> {
    let missing_graph_data_table = !sqlite_object_exists(conn, "table", "world_ir_entity_aliases")?
        || !sqlite_object_exists(conn, "table", "world_ir_dependencies")?;

    conn.execute_batch(WORLD_IR_V14_SEMANTIC_GRAPH_DDL)
        .map_err(|error| {
            map_sqlite_error(
                "Failed to apply v14 world_ir entity aliases and dependencies schema",
                error,
            )
        })?;

    for (col, alter_sql) in [
        (
            "graph_generation",
            "ALTER TABLE world_ir_book_graph_state ADD COLUMN graph_generation INTEGER NOT NULL DEFAULT 0;",
        ),
        (
            "scope_books_json",
            "ALTER TABLE world_ir_book_graph_state ADD COLUMN scope_books_json TEXT NOT NULL DEFAULT '[]';",
        ),
    ] {
        if !table_has_column(conn, "world_ir_book_graph_state", col)? {
            conn.execute_batch(alter_sql).map_err(|error| {
                map_sqlite_error(
                    &format!("Add {col} column to world_ir_book_graph_state"),
                    error,
                )
            })?;
        }
    }

    if missing_graph_data_table {
        conn.execute(
            "UPDATE world_ir_book_graph_state
             SET graph_generation = graph_generation + 1,
                 graph_fingerprint = '',
                 vector_linked_model_profile = '',
                 completed_at_ms = 0",
            [],
        )
        .map_err(|error| {
            map_sqlite_error(
                "Failed to invalidate world_ir_book_graph_state after recreating v14 semantic graph tables",
                error,
            )
        })?;
    }
    Ok(())
}

fn entity_aliases_has_v15_primary_key(conn: &Connection) -> Result<bool, DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT name
             FROM pragma_table_info('world_ir_entity_aliases')
             WHERE pk > 0
             ORDER BY pk ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare inspect world_ir_entity_aliases PK", e))?;
    let pk_cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| map_sqlite_error("Query inspect world_ir_entity_aliases PK", e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| map_sqlite_error("Read inspect world_ir_entity_aliases PK", e))?;
    Ok(pk_cols == ["book_name", "uid", "unit_id", "alias_norm"])
}

fn entity_aliases_norm_index_has_v15_columns(conn: &Connection) -> Result<bool, DomainError> {
    if !sqlite_object_exists(conn, "index", "idx_world_ir_entity_aliases_norm")? {
        return Ok(false);
    }
    let mut stmt = conn
        .prepare(
            "SELECT name
             FROM pragma_index_xinfo('idx_world_ir_entity_aliases_norm')
             WHERE \"key\" = 1
             ORDER BY seqno ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare inspect idx_world_ir_entity_aliases_norm", e))?;
    let cols: Vec<Option<String>> = stmt
        .query_map([], |r| r.get::<_, Option<String>>(0))
        .map_err(|e| map_sqlite_error("Query inspect idx_world_ir_entity_aliases_norm", e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| map_sqlite_error("Read inspect idx_world_ir_entity_aliases_norm", e))?;
    let expected = [
        Some("alias_norm"),
        Some("book_name"),
        Some("uid"),
        Some("unit_id"),
    ];
    Ok(cols.len() == expected.len()
        && cols
            .iter()
            .zip(expected.iter())
            .all(|(actual, exp)| actual.as_deref() == *exp))
}

fn book_scope_views_has_v15_primary_key(conn: &Connection) -> Result<bool, DomainError> {
    let mut stmt = conn
        .prepare(
            "SELECT name
             FROM pragma_table_info('world_ir_book_scope_views')
             WHERE pk > 0
             ORDER BY pk ASC",
        )
        .map_err(|e| map_sqlite_error("Prepare inspect world_ir_book_scope_views PK", e))?;
    let pk_cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| map_sqlite_error("Query inspect world_ir_book_scope_views PK", e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| map_sqlite_error("Read inspect world_ir_book_scope_views PK", e))?;
    Ok(pk_cols == ["book_name", "scope_hash"])
}

fn v15_world_ir_schema_healthy(conn: &Connection) -> Result<bool, DomainError> {
    for table in [
        "world_ir_entity_aliases",
        "world_ir_dependencies",
        "world_ir_book_graph_state",
        "world_ir_book_scope_views",
    ] {
        if !sqlite_object_exists(conn, "table", table)? {
            return Ok(false);
        }
    }
    for col in [
        "book_name",
        "book_revision",
        "graph_generation",
        "graph_fingerprint",
        "scope_books_json",
        "vector_linked_model_profile",
        "completed_at_ms",
        "scope_generation_seq",
    ] {
        if !table_has_column(conn, "world_ir_book_graph_state", col)? {
            return Ok(false);
        }
    }
    if !table_has_column(conn, "world_ir_entity_aliases", "unit_id")?
        || !entity_aliases_has_v15_primary_key(conn)?
    {
        return Ok(false);
    }
    for col in [
        "target_unit_id",
        "scope_hash",
        "polarity",
        "activation_confidence",
        "activation_condition",
    ] {
        if !table_has_column(conn, "world_ir_dependencies", col)? {
            return Ok(false);
        }
    }
    for col in [
        "book_name",
        "scope_hash",
        "book_revision",
        "graph_generation",
        "graph_fingerprint",
        "scope_books_json",
        "vector_linked_model_profile",
        "completed_at_ms",
        "last_used_at_ms",
    ] {
        if !table_has_column(conn, "world_ir_book_scope_views", col)? {
            return Ok(false);
        }
    }
    if !book_scope_views_has_v15_primary_key(conn)? {
        return Ok(false);
    }
    if !entity_aliases_norm_index_has_v15_columns(conn)? {
        return Ok(false);
    }
    for index in [
        "idx_world_ir_dependencies_source_unit_scope",
        "idx_world_ir_dependencies_target",
        "idx_world_ir_book_scope_views_lru",
    ] {
        if !sqlite_object_exists(conn, "index", index)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Idempotently applies v15 World Compiler unit-to-unit entity aliases, polarity-aware scoped
/// dependencies, `world_ir_book_graph_state`, and multi-scope `world_ir_book_scope_views`.
///
/// Whenever any semantic-graph data table (`world_ir_entity_aliases`, `world_ir_dependencies`,
/// or `world_ir_book_scope_views`) was missing, or v14 -> v15 column/PK migration/self-heal had
/// to run on those tables, monotonically invalidates BOTH `world_ir_book_graph_state` and
/// `world_ir_book_scope_views` inside the same transaction (`graph_generation = graph_generation + 1`,
/// clearing completion fields while preserving `scope_books_json`) and syncs
/// `world_ir_book_graph_state.scope_generation_seq` so v11 IR rebuilds cleanly with zero ABA.
fn ensure_v15_world_ir_schema_in_tx(conn: &Connection) -> Result<(), DomainError> {
    let missing_aliases = !sqlite_object_exists(conn, "table", "world_ir_entity_aliases")?;
    let missing_deps = !sqlite_object_exists(conn, "table", "world_ir_dependencies")?;
    let missing_scope_views = !sqlite_object_exists(conn, "table", "world_ir_book_scope_views")?;

    conn.execute_batch(WORLD_IR_V15_TABLES_DDL)
        .map_err(|error| {
            map_sqlite_error(
                "Failed to apply v15 world_ir semantic graph tables schema",
                error,
            )
        })?;

    let mut added_graph_state_scope_seq = false;
    for (col, alter_sql) in [
        (
            "book_revision",
            "ALTER TABLE world_ir_book_graph_state ADD COLUMN book_revision INTEGER NOT NULL DEFAULT 0;",
        ),
        (
            "graph_generation",
            "ALTER TABLE world_ir_book_graph_state ADD COLUMN graph_generation INTEGER NOT NULL DEFAULT 0;",
        ),
        (
            "graph_fingerprint",
            "ALTER TABLE world_ir_book_graph_state ADD COLUMN graph_fingerprint TEXT NOT NULL DEFAULT '';",
        ),
        (
            "scope_books_json",
            "ALTER TABLE world_ir_book_graph_state ADD COLUMN scope_books_json TEXT NOT NULL DEFAULT '[]';",
        ),
        (
            "vector_linked_model_profile",
            "ALTER TABLE world_ir_book_graph_state ADD COLUMN vector_linked_model_profile TEXT NOT NULL DEFAULT '';",
        ),
        (
            "completed_at_ms",
            "ALTER TABLE world_ir_book_graph_state ADD COLUMN completed_at_ms INTEGER NOT NULL DEFAULT 0;",
        ),
        (
            "scope_generation_seq",
            "ALTER TABLE world_ir_book_graph_state ADD COLUMN scope_generation_seq INTEGER NOT NULL DEFAULT 0;",
        ),
    ] {
        if !table_has_column(conn, "world_ir_book_graph_state", col)? {
            conn.execute_batch(alter_sql).map_err(|error| {
                map_sqlite_error(
                    &format!("Add {col} column to world_ir_book_graph_state"),
                    error,
                )
            })?;
            if col == "scope_generation_seq" {
                added_graph_state_scope_seq = true;
            }
        }
    }

    let mut rebuilt_scope_views = false;
    let mut added_scope_view_column = false;
    let scope_views_pk_ok = table_has_column(conn, "world_ir_book_scope_views", "book_name")?
        && table_has_column(conn, "world_ir_book_scope_views", "scope_hash")?
        && book_scope_views_has_v15_primary_key(conn)?;
    if !scope_views_pk_ok {
        conn.execute_batch(
            "DROP TABLE world_ir_book_scope_views;
             CREATE TABLE world_ir_book_scope_views (
                 book_name                   TEXT NOT NULL,
                 scope_hash                  TEXT NOT NULL,
                 book_revision               INTEGER NOT NULL DEFAULT 0,
                 graph_generation            INTEGER NOT NULL DEFAULT 0,
                 graph_fingerprint           TEXT NOT NULL DEFAULT '',
                 scope_books_json            TEXT NOT NULL DEFAULT '[]',
                 vector_linked_model_profile TEXT NOT NULL DEFAULT '',
                 completed_at_ms             INTEGER NOT NULL DEFAULT 0,
                 last_used_at_ms             INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (book_name, scope_hash)
             );",
        )
        .map_err(|error| {
            map_sqlite_error(
                "Recreate world_ir_book_scope_views with v15 (book_name, scope_hash) PK",
                error,
            )
        })?;
        rebuilt_scope_views = true;
    } else {
        for (col, alter_sql) in [
            (
                "book_revision",
                "ALTER TABLE world_ir_book_scope_views ADD COLUMN book_revision INTEGER NOT NULL DEFAULT 0;",
            ),
            (
                "graph_generation",
                "ALTER TABLE world_ir_book_scope_views ADD COLUMN graph_generation INTEGER NOT NULL DEFAULT 0;",
            ),
            (
                "graph_fingerprint",
                "ALTER TABLE world_ir_book_scope_views ADD COLUMN graph_fingerprint TEXT NOT NULL DEFAULT '';",
            ),
            (
                "scope_books_json",
                "ALTER TABLE world_ir_book_scope_views ADD COLUMN scope_books_json TEXT NOT NULL DEFAULT '[]';",
            ),
            (
                "vector_linked_model_profile",
                "ALTER TABLE world_ir_book_scope_views ADD COLUMN vector_linked_model_profile TEXT NOT NULL DEFAULT '';",
            ),
            (
                "completed_at_ms",
                "ALTER TABLE world_ir_book_scope_views ADD COLUMN completed_at_ms INTEGER NOT NULL DEFAULT 0;",
            ),
            (
                "last_used_at_ms",
                "ALTER TABLE world_ir_book_scope_views ADD COLUMN last_used_at_ms INTEGER NOT NULL DEFAULT 0;",
            ),
        ] {
            if !table_has_column(conn, "world_ir_book_scope_views", col)? {
                conn.execute_batch(alter_sql).map_err(|error| {
                    map_sqlite_error(
                        &format!("Add {col} column to world_ir_book_scope_views"),
                        error,
                    )
                })?;
                added_scope_view_column = true;
            }
        }
    }

    let mut rebuilt_aliases = false;
    let aliases_has_unit_id = table_has_column(conn, "world_ir_entity_aliases", "unit_id")?;
    if !aliases_has_unit_id || !entity_aliases_has_v15_primary_key(conn)? {
        conn.execute_batch(
            "DROP TABLE IF EXISTS world_ir_entity_aliases_v15;
             CREATE TABLE world_ir_entity_aliases_v15 (
                 book_name      TEXT NOT NULL,
                 uid            INTEGER NOT NULL,
                 unit_id        TEXT NOT NULL DEFAULT '',
                 canonical_name TEXT NOT NULL DEFAULT '',
                 alias_raw      TEXT NOT NULL,
                 alias_norm     TEXT NOT NULL,
                 alias_source   TEXT NOT NULL DEFAULT 'key',
                 PRIMARY KEY (book_name, uid, unit_id, alias_norm)
             );",
        )
        .map_err(|error| {
            map_sqlite_error("Create staging world_ir_entity_aliases_v15 table", error)
        })?;

        let copy_sql = if aliases_has_unit_id {
            "INSERT OR REPLACE INTO world_ir_entity_aliases_v15 (
                 book_name, uid, unit_id, canonical_name, alias_raw, alias_norm, alias_source
             )
             SELECT book_name, uid, COALESCE(unit_id, ''), canonical_name, alias_raw, alias_norm, alias_source
             FROM world_ir_entity_aliases"
        } else {
            "INSERT OR REPLACE INTO world_ir_entity_aliases_v15 (
                 book_name, uid, unit_id, canonical_name, alias_raw, alias_norm, alias_source
             )
             SELECT book_name, uid, '', canonical_name, alias_raw, alias_norm, alias_source
             FROM world_ir_entity_aliases"
        };
        conn.execute(copy_sql, []).map_err(|error| {
            map_sqlite_error("Migrate rows into world_ir_entity_aliases_v15", error)
        })?;

        conn.execute_batch(
            "DROP TABLE world_ir_entity_aliases;
             ALTER TABLE world_ir_entity_aliases_v15 RENAME TO world_ir_entity_aliases;",
        )
        .map_err(|error| {
            map_sqlite_error("Swap world_ir_entity_aliases to v15 4-column PK", error)
        })?;
        rebuilt_aliases = true;
    }

    let mut added_dep_column = false;
    for (col, alter_sql) in [
        (
            "target_unit_id",
            "ALTER TABLE world_ir_dependencies ADD COLUMN target_unit_id TEXT NOT NULL DEFAULT '';",
        ),
        (
            "scope_hash",
            "ALTER TABLE world_ir_dependencies ADD COLUMN scope_hash TEXT NOT NULL DEFAULT '';",
        ),
        (
            "polarity",
            "ALTER TABLE world_ir_dependencies ADD COLUMN polarity TEXT NOT NULL DEFAULT 'positive';",
        ),
        (
            "activation_confidence",
            "ALTER TABLE world_ir_dependencies ADD COLUMN activation_confidence REAL NOT NULL DEFAULT 0.90;",
        ),
        (
            "activation_condition",
            "ALTER TABLE world_ir_dependencies ADD COLUMN activation_condition TEXT NOT NULL DEFAULT '';",
        ),
    ] {
        if !table_has_column(conn, "world_ir_dependencies", col)? {
            conn.execute_batch(alter_sql).map_err(|error| {
                map_sqlite_error(&format!("Add {col} column to world_ir_dependencies"), error)
            })?;
            added_dep_column = true;
        }
    }

    if sqlite_object_exists(conn, "index", "idx_world_ir_entity_aliases_norm")?
        && !entity_aliases_norm_index_has_v15_columns(conn)?
    {
        conn.execute_batch("DROP INDEX idx_world_ir_entity_aliases_norm;")
            .map_err(|error| {
                map_sqlite_error("Drop legacy v14 idx_world_ir_entity_aliases_norm", error)
            })?;
    }

    conn.execute_batch(WORLD_IR_V15_INDEXES_DDL)
        .map_err(|error| {
            map_sqlite_error(
                "Failed to create v15 world_ir semantic graph indexes",
                error,
            )
        })?;

    if (missing_scope_views || rebuilt_scope_views) && !missing_deps {
        conn.execute(
            "DELETE FROM world_ir_dependencies WHERE scope_hash != ''",
            [],
        )
        .map_err(|error| {
            map_sqlite_error(
                "Purge orphaned scoped world_ir_dependencies after recreating world_ir_book_scope_views",
                error,
            )
        })?;
    }

    let should_invalidate = missing_aliases
        || rebuilt_aliases
        || missing_deps
        || added_dep_column
        || missing_scope_views
        || rebuilt_scope_views
        || added_scope_view_column;
    if should_invalidate {
        conn.execute(
            "UPDATE world_ir_book_graph_state
             SET graph_generation = graph_generation + 1,
                 graph_fingerprint = '',
                 vector_linked_model_profile = '',
                 completed_at_ms = 0",
            [],
        )
        .map_err(|error| {
            map_sqlite_error(
                "Failed to invalidate world_ir_book_graph_state during v15 migration/self-heal",
                error,
            )
        })?;
        conn.execute(
            "UPDATE world_ir_book_scope_views
             SET graph_generation = graph_generation + 1,
                 graph_fingerprint = '',
                 vector_linked_model_profile = '',
                 completed_at_ms = 0",
            [],
        )
        .map_err(|error| {
            map_sqlite_error(
                "Failed to invalidate world_ir_book_scope_views during v15 migration/self-heal",
                error,
            )
        })?;
    }

    if added_graph_state_scope_seq || should_invalidate {
        conn.execute(
            "UPDATE world_ir_book_graph_state
             SET scope_generation_seq = MAX(
                 scope_generation_seq,
                 graph_generation,
                 COALESCE(
                     (SELECT MAX(v.graph_generation)
                      FROM world_ir_book_scope_views v
                      WHERE v.book_name = world_ir_book_graph_state.book_name),
                     0
                 )
             )",
            [],
        )
        .map_err(|error| {
            map_sqlite_error(
                "Failed to backfill world_ir_book_graph_state.scope_generation_seq",
                error,
            )
        })?;
    }

    if !v15_world_ir_schema_healthy(conn)? {
        return Err(DomainError::InternalError(
            "v15 world_ir schema remains unhealthy after migration/self-heal".to_string(),
        ));
    }
    Ok(())
}

/// Self-heals v15 World Compiler semantic graph tables, columns, and indexes with zero write
/// locks when healthy.
fn ensure_v15_world_ir_schema(conn: &mut Connection) -> Result<(), DomainError> {
    if v15_world_ir_schema_healthy(conn)? {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| map_sqlite_error("Begin v15 world_ir schema self-heal tx", e))?;
    ensure_v15_world_ir_schema_in_tx(&tx)?;
    tx.commit()
        .map_err(|e| map_sqlite_error("Commit v15 world_ir schema self-heal tx", e))?;
    Ok(())
}

/// Returns `true` when an MCP registration JSON string carries at least one string header entry.
pub(crate) fn mcp_raw_json_has_non_empty_headers(raw_json: &str) -> bool {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(raw_json) else {
        return false;
    };
    parsed
        .as_object()
        .and_then(|obj| obj.get("headers"))
        .and_then(serde_json::Value::as_object)
        .is_some_and(|headers| headers.values().any(|v| v.as_str().is_some()))
}

fn v16_mcp_headers_clock_healthy(conn: &Connection) -> Result<bool, DomainError> {
    Ok(sqlite_object_exists(conn, "table", "mcp_servers")?
        && table_has_column(conn, "mcp_servers", "headers_updated_at_ms")?)
}

/// Idempotently migrates `mcp_servers` to v16 by adding the independent `headers_updated_at_ms`
/// clock column and backfilling it from `updated_at_ms` for existing rows with non-empty headers.
fn ensure_v16_mcp_headers_clock_in_tx(conn: &Connection) -> Result<(), DomainError> {
    if !sqlite_object_exists(conn, "table", "mcp_servers")? {
        return Ok(());
    }
    if !table_has_column(conn, "mcp_servers", "headers_updated_at_ms")? {
        conn.execute_batch(
            "ALTER TABLE mcp_servers ADD COLUMN headers_updated_at_ms INTEGER NOT NULL DEFAULT 0;",
        )
        .map_err(|error| map_sqlite_error("Add mcp_servers.headers_updated_at_ms column", error))?;

        let rows: Vec<(String, String, i64)> = {
            let mut stmt = conn
                .prepare("SELECT id, raw_json, updated_at_ms FROM mcp_servers")
                .map_err(|error| {
                    map_sqlite_error("Prepare mcp_servers v16 headers clock backfill", error)
                })?;
            let mapped = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(|error| {
                    map_sqlite_error("Query mcp_servers v16 headers clock backfill", error)
                })?;
            mapped.collect::<Result<Vec<_>, _>>().map_err(|error| {
                map_sqlite_error("Read mcp_servers v16 headers clock backfill row", error)
            })?
        };

        for (id, raw_json, updated_at_ms) in rows {
            if mcp_raw_json_has_non_empty_headers(&raw_json) && updated_at_ms > 0 {
                conn.execute(
                    "UPDATE mcp_servers SET headers_updated_at_ms = ?1 WHERE id = ?2",
                    params![updated_at_ms, id],
                )
                .map_err(|error| {
                    map_sqlite_error("Backfill mcp_servers.headers_updated_at_ms", error)
                })?;
            }
        }
    }
    Ok(())
}

/// Self-heals v16 `mcp_servers.headers_updated_at_ms` with zero write locks when healthy.
fn ensure_v16_mcp_headers_clock(conn: &mut Connection) -> Result<(), DomainError> {
    if v16_mcp_headers_clock_healthy(conn)? {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| map_sqlite_error("Begin v16 mcp_servers headers clock self-heal tx", e))?;
    ensure_v16_mcp_headers_clock_in_tx(&tx)?;
    tx.commit()
        .map_err(|e| map_sqlite_error("Commit v16 mcp_servers headers clock self-heal tx", e))?;
    Ok(())
}

const V17_DEP_SOURCE_INDEX_COLS: [&str; 4] =
    ["source_book", "source_uid", "source_unit_id", "scope_hash"];
const V17_DEP_TARGET_INDEX_COLS: [&str; 2] = ["target_book", "target_uid"];

fn index_columns(conn: &Connection, index_name: &str) -> Result<Vec<String>, DomainError> {
    let mut stmt = conn
        .prepare("SELECT name FROM pragma_index_info(?1) ORDER BY seqno ASC")
        .map_err(|e| map_sqlite_error(&format!("Prepare pragma_index_info({index_name})"), e))?;
    let rows = stmt
        .query_map([index_name], |r| {
            Ok(r.get::<_, Option<String>>(0)?.unwrap_or_default())
        })
        .map_err(|e| map_sqlite_error(&format!("Query pragma_index_info({index_name})"), e))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| map_sqlite_error(&format!("Read pragma_index_info({index_name})"), e))
}

fn v17_world_ir_dependency_indexes_healthy(conn: &Connection) -> Result<bool, DomainError> {
    if !sqlite_object_exists(conn, "table", "world_ir_dependencies")? {
        return Ok(false);
    }
    if sqlite_object_exists(conn, "index", "idx_world_ir_dependencies_source")?
        || sqlite_object_exists(conn, "index", "idx_world_ir_dependencies_source_scope")?
    {
        return Ok(false);
    }
    if !sqlite_object_exists(conn, "index", "idx_world_ir_dependencies_source_unit_scope")?
        || index_columns(conn, "idx_world_ir_dependencies_source_unit_scope")?
            != V17_DEP_SOURCE_INDEX_COLS
    {
        return Ok(false);
    }
    if !sqlite_object_exists(conn, "index", "idx_world_ir_dependencies_target")?
        || index_columns(conn, "idx_world_ir_dependencies_target")? != V17_DEP_TARGET_INDEX_COLS
    {
        return Ok(false);
    }
    Ok(true)
}

/// Drops redundant wide v15/v16 `world_ir_dependencies` source indexes, optionally prunes excess
/// rows per `(source_book, source_uid, source_unit_id, scope_hash)` during the one-time v16 -> v17
/// upgrade using the 4-tier closure priority (Tier 0: explicit suppression `negated` /
/// `deprecated_or_superseded` / `supersedes`; Tier 1: other non-positive such as `uncertain`;
/// Tier 2: high-confidence positive `>= 0.72`; Tier 3: low-confidence positive ambiguous `< 0.72`
/// capped at `<= 8`, overall group capped at `<= 32`), and ensures only the 2 lean dependency
/// indexes exist. Returns `Ok(true)` when compaction should be evaluated (legacy/wide index
/// dropped or rebuilt, or excess rows pruned).
fn ensure_v17_world_ir_dependency_indexes_in_tx(
    conn: &Connection,
    prune_excess_rows: bool,
) -> Result<bool, DomainError> {
    if !sqlite_object_exists(conn, "table", "world_ir_dependencies")? {
        return Ok(false);
    }

    let mut dropped_or_rebuilt = false;

    for legacy_index in [
        "idx_world_ir_dependencies_source",
        "idx_world_ir_dependencies_source_scope",
    ] {
        if sqlite_object_exists(conn, "index", legacy_index)? {
            conn.execute_batch(&format!("DROP INDEX IF EXISTS {legacy_index};"))
                .map_err(|error| {
                    map_sqlite_error(&format!("Drop legacy {legacy_index} index"), error)
                })?;
            dropped_or_rebuilt = true;
        }
    }

    let source_unit_scope_exists =
        sqlite_object_exists(conn, "index", "idx_world_ir_dependencies_source_unit_scope")?;
    let source_unit_scope_needs_create = if source_unit_scope_exists {
        if index_columns(conn, "idx_world_ir_dependencies_source_unit_scope")?
            != V17_DEP_SOURCE_INDEX_COLS
        {
            conn.execute_batch("DROP INDEX idx_world_ir_dependencies_source_unit_scope;")
                .map_err(|error| {
                    map_sqlite_error(
                        "Drop wide idx_world_ir_dependencies_source_unit_scope index",
                        error,
                    )
                })?;
            dropped_or_rebuilt = true;
            true
        } else {
            false
        }
    } else {
        true
    };

    let target_exists = sqlite_object_exists(conn, "index", "idx_world_ir_dependencies_target")?;
    let target_needs_create = if target_exists {
        if index_columns(conn, "idx_world_ir_dependencies_target")? != V17_DEP_TARGET_INDEX_COLS {
            conn.execute_batch("DROP INDEX idx_world_ir_dependencies_target;")
                .map_err(|error| {
                    map_sqlite_error(
                        "Drop non-lean idx_world_ir_dependencies_target index",
                        error,
                    )
                })?;
            dropped_or_rebuilt = true;
            true
        } else {
            false
        }
    } else {
        true
    };

    let mut pruned_rows = 0usize;
    if prune_excess_rows {
        pruned_rows = conn
            .execute(
                "WITH classified AS (
                    SELECT
                        id,
                        source_book,
                        source_uid,
                        source_unit_id,
                        scope_hash,
                        confidence,
                        activation_confidence,
                        target_book,
                        target_uid,
                        target_unit_id,
                        CASE
                            WHEN polarity = 'positive'
                                AND relation != 'supersedes'
                                AND confidence < 0.72
                            THEN 1
                            ELSE 0
                        END AS is_ambiguous,
                        CASE
                            WHEN polarity IN ('negated', 'deprecated_or_superseded')
                                OR relation = 'supersedes'
                            THEN 0
                            WHEN polarity != 'positive' THEN 1
                            WHEN confidence >= 0.72 THEN 2
                            ELSE 3
                        END AS priority_tier
                    FROM world_ir_dependencies
                ),
                ranked AS (
                    SELECT
                        id,
                        is_ambiguous,
                        ROW_NUMBER() OVER (
                            PARTITION BY source_book, source_uid, source_unit_id, scope_hash
                            ORDER BY
                                priority_tier ASC,
                                confidence DESC,
                                activation_confidence DESC,
                                target_book ASC,
                                target_uid ASC,
                                target_unit_id ASC,
                                id ASC
                        ) AS total_rn,
                        ROW_NUMBER() OVER (
                            PARTITION BY
                                source_book,
                                source_uid,
                                source_unit_id,
                                scope_hash,
                                is_ambiguous
                            ORDER BY
                                priority_tier ASC,
                                confidence DESC,
                                activation_confidence DESC,
                                target_book ASC,
                                target_uid ASC,
                                target_unit_id ASC,
                                id ASC
                        ) AS bucket_rn
                    FROM classified
                )
                DELETE FROM world_ir_dependencies
                WHERE id IN (
                    SELECT id FROM ranked
                    WHERE total_rn > 32 OR (is_ambiguous = 1 AND bucket_rn > 8)
                )",
                [],
            )
            .map_err(|error| {
                map_sqlite_error("Prune excess v17 world_ir_dependencies rows", error)
            })?;
    }

    if source_unit_scope_needs_create {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_world_ir_dependencies_source_unit_scope
                ON world_ir_dependencies(source_book, source_uid, source_unit_id, scope_hash);",
        )
        .map_err(|error| {
            map_sqlite_error(
                "Create lean idx_world_ir_dependencies_source_unit_scope index",
                error,
            )
        })?;
    }

    if target_needs_create {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_world_ir_dependencies_target
                ON world_ir_dependencies(target_book, target_uid);",
        )
        .map_err(|error| {
            map_sqlite_error("Create lean idx_world_ir_dependencies_target index", error)
        })?;
    }

    if !v17_world_ir_dependency_indexes_healthy(conn)? {
        return Err(DomainError::InternalError(
            "v17 world_ir_dependencies indexes remain unhealthy after migration/self-heal"
                .to_string(),
        ));
    }

    Ok(dropped_or_rebuilt || pruned_rows > 0)
}

/// Self-heals v17 lean `world_ir_dependencies` indexes with zero write locks when healthy.
fn ensure_v17_world_ir_dependency_indexes(conn: &mut Connection) -> Result<bool, DomainError> {
    if v17_world_ir_dependency_indexes_healthy(conn)? {
        return Ok(false);
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| map_sqlite_error("Begin v17 world_ir_dependencies index self-heal tx", e))?;
    let needs_vacuum = ensure_v17_world_ir_dependency_indexes_in_tx(&tx, false)?;
    tx.commit()
        .map_err(|e| map_sqlite_error("Commit v17 world_ir_dependencies index self-heal tx", e))?;
    Ok(needs_vacuum)
}

/// Self-heals early development v6/v7 databases created before `chat_output_side_effects`
/// added the `pending_aux_json` column. Takes zero write locks when the schema is already healthy.
fn ensure_v7_output_side_effects_schema(conn: &mut Connection) -> Result<(), DomainError> {
    if v7_output_side_effects_schema_healthy(conn)? {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| map_sqlite_error("Begin chat_output_side_effects self-heal tx", e))?;
    ensure_v7_output_side_effects_schema_in_tx(&tx)?;
    tx.commit()
        .map_err(|e| map_sqlite_error("Commit chat_output_side_effects self-heal tx", e))?;
    Ok(())
}

fn v7_output_side_effects_schema_healthy(conn: &Connection) -> Result<bool, DomainError> {
    if !sqlite_object_exists(conn, "table", "chat_output_side_effects")? {
        return Ok(true);
    }
    let has_pending_aux_col: bool = conn
        .query_row(
            "SELECT 1 FROM pragma_table_info('chat_output_side_effects') WHERE name = 'pending_aux_json' LIMIT 1",
            [],
            |_| Ok(true),
        )
        .optional()
        .map_err(|e| {
            map_sqlite_error(
                "Inspect chat_output_side_effects pending_aux_json column",
                e,
            )
        })?
        .unwrap_or(false);
    Ok(has_pending_aux_col)
}

fn ensure_v7_output_side_effects_schema_in_tx(tx: &Transaction<'_>) -> Result<(), DomainError> {
    if v7_output_side_effects_schema_healthy(tx)? {
        return Ok(());
    }
    tx.execute(
        "ALTER TABLE chat_output_side_effects ADD COLUMN pending_aux_json TEXT",
        [],
    )
    .map_err(|e| map_sqlite_error("Add pending_aux_json column to chat_output_side_effects", e))?;
    Ok(())
}

/// Upgrades a v4 (or earlier) database to v5 atomically inside a single transaction:
/// 1. Migrates `world_infos` into `world_books` + `world_entries` + `world_entries_fts`,
///    verifying counts before dropping `world_infos`.
/// 2. Migrates `agent_persistent_state_manifests` into `chat_state_versions`,
///    verifying counts before dropping `agent_persistent_state_manifests`.
fn migrate_v4_to_v5_in_tx(tx: &Transaction<'_>) -> Result<bool, DomainError> {
    tx.execute_batch(WORLD_INFO_AND_CHAT_STATE_V5_DDL)
        .map_err(|error| {
            map_sqlite_error("Failed to create v5 world_books/chat_state tables", error)
        })?;

    let mut dropped_any = false;

    let has_world_infos: bool = tx
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'world_infos' LIMIT 1",
            [],
            |_| Ok(true),
        )
        .optional()
        .map_err(|e| map_sqlite_error("Check legacy world_infos table", e))?
        .unwrap_or(false);

    if has_world_infos {
        let legacy_rows: Vec<(String, String, i64)> = {
            let mut stmt = tx
                .prepare("SELECT name, raw_json, updated_at_ms FROM world_infos ORDER BY name ASC")
                .map_err(|e| map_sqlite_error("Prepare read legacy world_infos", e))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(|e| map_sqlite_error("Query legacy world_infos", e))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| map_sqlite_error("Decode legacy world_infos row", e))?);
            }
            out
        };

        let mut total_expected_entries = 0usize;
        for (name, raw_json, updated_at_ms) in &legacy_rows {
            let count =
                upsert_world_book_from_json_in_tx(tx, name, raw_json.as_bytes(), *updated_at_ms)?;
            total_expected_entries += count;
        }

        let migrated_books: i64 = tx
            .query_row("SELECT COUNT(*) FROM world_books", [], |r| r.get(0))
            .map_err(|e| map_sqlite_error("Count migrated world_books", e))?;
        let migrated_entries: i64 = tx
            .query_row("SELECT COUNT(*) FROM world_entries", [], |r| r.get(0))
            .map_err(|e| map_sqlite_error("Count migrated world_entries", e))?;
        if migrated_books as usize != legacy_rows.len()
            || migrated_entries as usize != total_expected_entries
        {
            return Err(DomainError::InvalidData(format!(
                "v4->v5 world info migration verification failed: expected {} books / {} entries, got {} / {}",
                legacy_rows.len(),
                total_expected_entries,
                migrated_books,
                migrated_entries
            )));
        }

        tx.execute_batch("DROP TABLE world_infos;")
            .map_err(|e| map_sqlite_error("Drop legacy world_infos table", e))?;
        dropped_any = true;
    }

    // Rebuild FTS5 index once in bulk, then attach sync triggers.
    tx.execute_batch("INSERT INTO world_entries_fts(world_entries_fts) VALUES('rebuild');")
        .map_err(|e| map_sqlite_error("Rebuild world_entries_fts", e))?;
    tx.execute_batch(WORLD_ENTRIES_FTS_TRIGGERS_SQL)
        .map_err(|e| map_sqlite_error("Create world_entries_fts triggers", e))?;

    let has_manifests: bool = tx
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'agent_persistent_state_manifests' LIMIT 1",
            [],
            |_| Ok(true),
        )
        .optional()
        .map_err(|e| map_sqlite_error("Check legacy agent_persistent_state_manifests table", e))?
        .unwrap_or(false);

    if has_manifests {
        let legacy_manifests: Vec<(String, String, String, i64)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT workspace_key, state_id, raw_json, updated_at_ms
                     FROM agent_persistent_state_manifests
                     ORDER BY workspace_key ASC, updated_at_ms ASC, state_id ASC",
                )
                .map_err(|e| map_sqlite_error("Prepare read legacy persistent manifests", e))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .map_err(|e| map_sqlite_error("Query legacy persistent manifests", e))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(
                    row.map_err(|e| map_sqlite_error("Decode legacy persistent manifest row", e))?,
                );
            }
            out
        };

        for (workspace_key, state_id, raw_json, updated_at_ms) in &legacy_manifests {
            let parsed: serde_json::Value = serde_json::from_str(raw_json).map_err(|e| {
                DomainError::InvalidData(format!(
                    "v4->v5 migration failed: invalid persistent manifest JSON for {workspace_key}/{state_id}: {e}"
                ))
            })?;
            let parent_state_id = parsed
                .get("baseStateId")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let run_id = parsed
                .get("runId")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let digest = compute_chat_state_digest("{}", "{}", Some(raw_json.as_str()));

            tx.execute(
                "INSERT OR REPLACE INTO chat_state_versions (
                    workspace_key, state_id, parent_state_id, run_id,
                    variables_json, scene_working_set_json, persist_manifest_json,
                    content_digest, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, '{}', '{}', ?5, ?6, ?7)",
                params![
                    workspace_key,
                    state_id,
                    parent_state_id,
                    run_id,
                    raw_json,
                    digest,
                    updated_at_ms,
                ],
            )
            .map_err(|e| map_sqlite_error("Insert migrated chat_state_version", e))?;
        }

        let migrated_states: i64 = tx
            .query_row("SELECT COUNT(*) FROM chat_state_versions", [], |r| r.get(0))
            .map_err(|e| map_sqlite_error("Count migrated chat_state_versions", e))?;
        if migrated_states as usize != legacy_manifests.len() {
            return Err(DomainError::InvalidData(format!(
                "v4->v5 chat_state_versions migration verification failed: expected {}, got {}",
                legacy_manifests.len(),
                migrated_states
            )));
        }

        tx.execute_batch("DROP TABLE agent_persistent_state_manifests;")
            .map_err(|e| map_sqlite_error("Drop legacy agent_persistent_state_manifests", e))?;
        dropped_any = true;
    }

    Ok(dropped_any)
}

struct LegacyV1KvRow {
    scope_kind: String,
    owner_identity: String,
    namespace: String,
    entry_key: String,
    raw_json: String,
    updated_at_ms: i64,
}

struct BackupKvEntry {
    raw_json: String,
    mtime_ms: i64,
}

type BackupKvKey = (String, String, String);
type BackupKvIndex = BTreeMap<BackupKvKey, BTreeMap<String, BackupKvEntry>>;

/// Upgrades a v1 database to v2:
/// - Adds `owner_key` to `chat_store_kv` primary key so character chat stores
///   are strictly isolated by `(owner_key, integrity)`.
/// - Non-colliding rows (`group` or character integrities owned by <=1 character)
///   ALWAYS treat the current v1 database as the sole source of truth and never
///   read or revert from legacy backups.
/// - Colliding character rows (`>=2` distinct characters sharing `integrity`)
///   are NEVER broadcast/copied across owners. Per-owner values are restored from
///   backup ONLY when a trusted local backup under `<data_root>/_tauritavern/legacy-flat-backup-*`
///   proves exact pre-collision provenance and no post-migration edit occurred.
///   Any ambiguous collision is preserved verbatim in `chat_store_kv_v1_conflicts`
///   and explicitly reported in `schema_meta[chat_store_kv_v1_conflicts]`.
fn migrate_v1_to_v2_in_tx(tx: &Transaction<'_>, db_path: &Path) -> Result<(), DomainError> {
    tx.execute_batch(
        "CREATE TABLE chat_store_kv_v2 (
             scope_kind TEXT NOT NULL CHECK(scope_kind IN ('character', 'group')),
             owner_key TEXT NOT NULL DEFAULT '',
             owner_identity TEXT NOT NULL,
             namespace TEXT NOT NULL,
             entry_key TEXT NOT NULL,
             raw_json TEXT NOT NULL,
             updated_at_ms INTEGER NOT NULL,
             PRIMARY KEY (scope_kind, owner_key, owner_identity, namespace, entry_key)
         );
         CREATE TABLE IF NOT EXISTS chat_store_kv_v1_conflicts (
             owner_identity TEXT NOT NULL,
             namespace TEXT NOT NULL,
             entry_key TEXT NOT NULL,
             candidate_owners_json TEXT NOT NULL,
             raw_json TEXT NOT NULL,
             updated_at_ms INTEGER NOT NULL,
             backup_candidates_json TEXT,
             reason TEXT NOT NULL,
             recorded_at_ms INTEGER NOT NULL,
             PRIMARY KEY (owner_identity, namespace, entry_key)
         );",
    )
    .map_err(|error| map_sqlite_error("Failed to prepare chat_store_kv v2 tables", error))?;

    // Map each character integrity to its sorted distinct owner keys in current `chats`.
    let mut owners_by_integrity = BTreeMap::<String, Vec<String>>::new();
    {
        let mut stmt = tx
            .prepare(
                "SELECT DISTINCT integrity, owner_key
                 FROM chats
                 WHERE kind = 'character' AND integrity IS NOT NULL AND integrity != ''
                 ORDER BY integrity ASC, owner_key ASC",
            )
            .map_err(|error| {
                map_sqlite_error("Failed to query character chat integrities", error)
            })?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| {
                map_sqlite_error("Failed to scan character chat integrities", error)
            })?;
        for row in rows {
            let (integrity, owner_key) = row.map_err(|error| {
                map_sqlite_error("Failed to read character chat integrity row", error)
            })?;
            owners_by_integrity
                .entry(integrity)
                .or_default()
                .push(owner_key);
        }
    }

    // Load all existing v1 chat_store_kv rows (current DB is truth for which keys exist).
    let mut legacy_rows = Vec::<LegacyV1KvRow>::new();
    {
        let mut stmt = tx
            .prepare(
                "SELECT scope_kind, owner_identity, namespace, entry_key, raw_json, updated_at_ms
                 FROM chat_store_kv
                 ORDER BY scope_kind ASC, owner_identity ASC, namespace ASC, entry_key ASC",
            )
            .map_err(|error| map_sqlite_error("Failed to read legacy v1 chat_store_kv", error))?;
        let rows = stmt
            .query_map([], |row| {
                Ok(LegacyV1KvRow {
                    scope_kind: row.get(0)?,
                    owner_identity: row.get(1)?,
                    namespace: row.get(2)?,
                    entry_key: row.get(3)?,
                    raw_json: row.get(4)?,
                    updated_at_ms: row.get(5)?,
                })
            })
            .map_err(|error| map_sqlite_error("Failed to scan legacy v1 chat_store_kv", error))?;
        for row in rows {
            legacy_rows.push(row.map_err(|error| {
                map_sqlite_error("Failed to decode legacy v1 chat_store_kv row", error)
            })?);
        }
    }

    // Only consult a trusted local backup if there is at least one colliding character row.
    let has_any_collision = legacy_rows.iter().any(|row| {
        row.scope_kind == "character"
            && owners_by_integrity
                .get(&row.owner_identity)
                .is_some_and(|owners| owners.len() > 1)
    });
    let trusted_backup_index = if has_any_collision {
        resolve_trusted_local_backup_dir(tx, db_path)?
            .and_then(|backup_root| load_backup_character_store_index(&backup_root).ok())
    } else {
        None
    };

    let mut conflicts = Vec::<ChatStoreKvUpgradeConflict>::new();
    let now_ms = now_epoch_ms();

    for row in legacy_rows {
        if row.scope_kind == "group" {
            tx.execute(
                "INSERT INTO chat_store_kv_v2
                    (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
                 VALUES ('group', '', ?1, ?2, ?3, ?4, ?5)",
                params![
                    row.owner_identity,
                    row.namespace,
                    row.entry_key,
                    row.raw_json,
                    row.updated_at_ms
                ],
            )
            .map_err(|error| map_sqlite_error("Failed to migrate group chat_store_kv row", error))?;
            continue;
        }

        let owners = owners_by_integrity
            .get(&row.owner_identity)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        if owners.len() <= 1 {
            // Non-colliding: current DB is the sole source of truth.
            let owner_key = owners.first().map(String::as_str).unwrap_or("");
            tx.execute(
                "INSERT INTO chat_store_kv_v2
                    (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
                 VALUES ('character', ?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    owner_key,
                    row.owner_identity,
                    row.namespace,
                    row.entry_key,
                    row.raw_json,
                    row.updated_at_ms
                ],
            )
            .map_err(|error| {
                map_sqlite_error("Failed to migrate non-colliding character chat_store_kv row", error)
            })?;
            continue;
        }

        // Colliding integrity across >= 2 characters: only recover when a trusted local
        // backup proves exact pre-collision provenance and no post-migration edit occurred.
        let owner_set: BTreeSet<&str> = owners.iter().map(String::as_str).collect();
        let backup_key = (
            row.owner_identity.clone(),
            row.namespace.clone(),
            row.entry_key.clone(),
        );
        let matching_backup_entries: Option<BTreeMap<String, &BackupKvEntry>> =
            trusted_backup_index.as_ref().and_then(|index| {
                let per_owner = index.get(&backup_key)?;
                let filtered: BTreeMap<String, &BackupKvEntry> = per_owner
                    .iter()
                    .filter(|(owner, _)| owner_set.contains(owner.as_str()))
                    .map(|(owner, entry)| (owner.clone(), entry))
                    .collect();
                if filtered.is_empty() {
                    None
                } else {
                    Some(filtered)
                }
            });

        let provably_unedited_from_backup =
            matching_backup_entries.as_ref().is_some_and(|entries| {
                entries.values().any(|entry| {
                    entry.raw_json == row.raw_json && row.updated_at_ms <= entry.mtime_ms
                })
            });

        if provably_unedited_from_backup && let Some(entries) = matching_backup_entries {
            for (owner_key, entry) in entries {
                tx.execute(
                    "INSERT INTO chat_store_kv_v2
                        (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
                     VALUES ('character', ?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        owner_key,
                        row.owner_identity,
                        row.namespace,
                        row.entry_key,
                        entry.raw_json,
                        entry.mtime_ms
                    ],
                )
                .map_err(|error| {
                    map_sqlite_error("Failed to recover disambiguated chat_store_kv row", error)
                })?;
            }
        } else {
            let (reason, backup_candidates) = match matching_backup_entries {
                Some(entries) => (
                    "post_migration_edit_ambiguous".to_string(),
                    Some(
                        entries
                            .into_iter()
                            .map(|(owner, entry)| (owner, entry.raw_json.clone()))
                            .collect::<BTreeMap<String, String>>(),
                    ),
                ),
                None => ("missing_or_untrusted_backup".to_string(), None),
            };
            let conflict = ChatStoreKvUpgradeConflict {
                owner_identity: row.owner_identity,
                namespace: row.namespace,
                entry_key: row.entry_key,
                candidate_owners: owners.to_vec(),
                raw_json: row.raw_json,
                updated_at_ms: row.updated_at_ms,
                backup_candidates,
                reason,
                recorded_at_ms: now_ms,
            };
            let owners_json = serde_json::to_string(&conflict.candidate_owners).map_err(|e| {
                DomainError::InternalError(format!("Failed to serialize conflict owners: {e}"))
            })?;
            let backup_json = conflict
                .backup_candidates
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(|e| {
                    DomainError::InternalError(format!(
                        "Failed to serialize conflict backup candidates: {e}"
                    ))
                })?;
            tx.execute(
                "INSERT OR REPLACE INTO chat_store_kv_v1_conflicts (
                    owner_identity, namespace, entry_key, candidate_owners_json,
                    raw_json, updated_at_ms, backup_candidates_json, reason, recorded_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    conflict.owner_identity,
                    conflict.namespace,
                    conflict.entry_key,
                    owners_json,
                    conflict.raw_json,
                    conflict.updated_at_ms,
                    backup_json,
                    conflict.reason,
                    conflict.recorded_at_ms,
                ],
            )
            .map_err(|error| {
                map_sqlite_error(
                    "Failed to preserve ambiguous v1 chat_store_kv conflict",
                    error,
                )
            })?;
            conflicts.push(conflict);
        }
    }

    if !conflicts.is_empty() {
        let summary_json = serde_json::to_string(&conflicts).map_err(|e| {
            DomainError::InternalError(format!("Failed to serialize v1 KV conflict report: {e}"))
        })?;
        tx.execute(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
            params![META_V1_KV_UPGRADE_CONFLICTS, summary_json],
        )
        .map_err(|error| map_sqlite_error("Failed to record v1 KV upgrade conflicts", error))?;
        tracing::error!(
            conflict_count = conflicts.len(),
            "Preserved {} ambiguous v1 chat_store_kv collision(s) in chat_store_kv_v1_conflicts instead of silently copying or overwriting",
            conflicts.len()
        );
    }

    tx.execute_batch(
        "DROP TABLE chat_store_kv;
         ALTER TABLE chat_store_kv_v2 RENAME TO chat_store_kv;
         CREATE INDEX IF NOT EXISTS idx_chat_store_kv_owner
             ON chat_store_kv(scope_kind, owner_key, owner_identity);",
    )
    .map_err(|error| map_sqlite_error("Failed to finalize chat_store_kv v2 table", error))?;

    Ok(())
}

/// Validates that `schema_meta[flat_migration_backup_dir]` points to an actual local
/// `legacy-flat-backup-*` directory directly inside THIS library's `_tauritavern/` root.
/// Rejects foreign absolute paths carried inside imported Data Archives.
fn resolve_trusted_local_backup_dir(
    tx: &Transaction<'_>,
    db_path: &Path,
) -> Result<Option<PathBuf>, DomainError> {
    let backup_dir: Option<String> = tx
        .query_row(
            "SELECT value FROM schema_meta WHERE key = 'flat_migration_backup_dir'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| map_sqlite_error("Failed to read migration backup dir", error))?;
    let Some(raw_dir) = backup_dir else {
        return Ok(None);
    };
    let Some(private_root) = db_path.parent() else {
        return Ok(None);
    };
    let Ok(canon_private) = fs::canonicalize(private_root) else {
        return Ok(None);
    };
    let Ok(canon_backup) = fs::canonicalize(Path::new(&raw_dir)) else {
        return Ok(None);
    };
    let is_direct_child = canon_backup.parent() == Some(canon_private.as_path());
    let has_expected_prefix = canon_backup
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("legacy-flat-backup-"));
    if !is_direct_child || !has_expected_prefix || !canon_backup.join("default-user/chats").is_dir()
    {
        return Ok(None);
    }
    Ok(Some(canon_backup))
}

fn load_backup_character_store_index(backup_root: &Path) -> Result<BackupKvIndex, DomainError> {
    let backup_chats_dir = backup_root.join("default-user").join("chats");
    let (dir_owner_map, _) = resolve_legacy_chat_dir_owner_map(backup_root)?;
    let mut index = BackupKvIndex::new();

    let entries = fs::read_dir(&backup_chats_dir).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to read backup chats directory {}: {}",
            backup_chats_dir.display(),
            error
        ))
    })?;
    for char_entry in entries {
        let char_entry = char_entry.map_err(|error| {
            DomainError::InternalError(format!("Failed to enumerate backup chat entry: {error}"))
        })?;
        let char_dir = char_entry.path();
        if !char_dir.is_dir() {
            continue;
        }
        let Some(raw_dir_name) = char_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if raw_dir_name.starts_with('.') {
            continue;
        }
        let owner_key = dir_owner_map
            .get(raw_dir_name)
            .map(String::as_str)
            .unwrap_or(raw_dir_name)
            .to_string();
        let store_root = char_dir.join(".tauritavern");
        if !store_root.is_dir() {
            continue;
        }
        for id_entry in fs::read_dir(&store_root).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read backup chat store {}: {}",
                store_root.display(),
                error
            ))
        })? {
            let id_entry = id_entry.map_err(|error| {
                DomainError::InternalError(format!("Failed to read backup store id: {error}"))
            })?;
            let id_path = id_entry.path();
            if !id_path.is_dir() {
                continue;
            }
            let Some(owner_identity) = id_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            for ns_entry in fs::read_dir(&id_path).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to read backup store namespace dir {}: {}",
                    id_path.display(),
                    error
                ))
            })? {
                let ns_entry = ns_entry.map_err(|error| {
                    DomainError::InternalError(format!("Failed to read backup store ns: {error}"))
                })?;
                let ns_path = ns_entry.path();
                if !ns_path.is_dir() {
                    continue;
                }
                let Some(namespace) = ns_path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                for kv_entry in fs::read_dir(&ns_path).map_err(|error| {
                    DomainError::InternalError(format!(
                        "Failed to read backup store kv dir {}: {}",
                        ns_path.display(),
                        error
                    ))
                })? {
                    let kv_entry = kv_entry.map_err(|error| {
                        DomainError::InternalError(format!(
                            "Failed to read backup store file entry: {error}"
                        ))
                    })?;
                    let kv_path = kv_entry.path();
                    if !kv_path.is_file()
                        || kv_path.extension().and_then(|e| e.to_str()) != Some("json")
                    {
                        continue;
                    }
                    let Some(entry_key) = kv_path.file_stem().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    let raw_json = fs::read_to_string(&kv_path).map_err(|error| {
                        DomainError::InternalError(format!(
                            "Failed to read backup store file {}: {}",
                            kv_path.display(),
                            error
                        ))
                    })?;
                    let _: serde::de::IgnoredAny =
                        serde_json::from_str(&raw_json).map_err(|error| {
                            DomainError::InvalidData(format!(
                                "Invalid JSON in backup store file {}: {}",
                                kv_path.display(),
                                error
                            ))
                        })?;
                    let mtime_ms = fs::metadata(&kv_path)
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0);
                    let key = (
                        owner_identity.to_string(),
                        namespace.to_string(),
                        entry_key.to_string(),
                    );
                    index
                        .entry(key)
                        .or_default()
                        .insert(owner_key.clone(), BackupKvEntry { raw_json, mtime_ms });
                }
            }
        }
    }
    Ok(index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlite::{SqliteLibrary, library_db_path};

    #[test]
    fn fresh_v8_schema_creates_presets_and_world_edges_with_cascade() {
        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open v8 library");

        library
            .with_tx(|tx| {
                let version: i64 = tx
                    .pragma_query_value(None, "user_version", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read user_version", e))?;
                assert_eq!(version, SCHEMA_VERSION);
                assert_eq!(SCHEMA_VERSION, 17);

                for (kind, name) in [
                    ("table", "presets"),
                    ("index", "idx_presets_type_updated"),
                    ("table", "world_edges"),
                    ("index", "idx_world_edges_source"),
                    ("index", "idx_world_edges_target"),
                    ("table", "moving_ui_presets"),
                    ("table", "sync_projection_meta_cache"),
                    ("index", "idx_sync_projection_meta_cache_domain_scope"),
                    ("table", "world_ir_entries"),
                    ("table", "world_ir_units"),
                    ("table", "world_ir_units_fts"),
                    ("table", "world_ir_triples"),
                    ("table", "world_ir_book_manifests"),
                    ("table", "world_ir_entity_aliases"),
                    ("table", "world_ir_dependencies"),
                    ("table", "world_ir_book_graph_state"),
                    ("table", "world_ir_book_scope_views"),
                    ("index", "idx_world_ir_entries_book_ver"),
                    ("index", "idx_world_ir_units_book_uid"),
                    ("index", "idx_world_ir_units_book_domain_slot"),
                    ("index", "idx_world_ir_triples_book_uid"),
                    ("index", "idx_world_ir_triples_book_subject"),
                    ("index", "idx_world_ir_triples_book_subject_lower"),
                    ("index", "idx_world_ir_triples_book_object_lower"),
                    ("index", "idx_world_ir_entity_aliases_norm"),
                    ("index", "idx_world_ir_dependencies_source_unit_scope"),
                    ("index", "idx_world_ir_dependencies_target"),
                    ("index", "idx_world_ir_book_scope_views_lru"),
                    ("trigger", "trg_world_ir_units_ai"),
                    ("trigger", "trg_world_ir_units_ad"),
                    ("trigger", "trg_world_ir_units_au"),
                ] {
                    let exists: Option<i64> = tx
                        .query_row(
                            "SELECT 1 FROM sqlite_master WHERE type = ?1 AND name = ?2",
                            params![kind, name],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(|e| map_sqlite_error("inspect sqlite_master", e))?;
                    assert!(exists.is_some(), "missing {kind} `{name}`");
                }

                // Verify world_edges foreign keys cascade on world_books deletion.
                let now = now_epoch_ms();
                for book in ["BookA", "BookB"] {
                    tx.execute(
                        "INSERT INTO world_books (name, display_name, book_meta_raw, entry_key_order_json, entry_count, revision, updated_at_ms)
                         VALUES (?1, ?1, '{}', '[]', 0, 1, ?2)",
                        params![book, now],
                    )
                    .map_err(|e| map_sqlite_error("insert world_book", e))?;
                }
                tx.execute(
                    "INSERT INTO world_edges (source_book, source_uid, target_book, target_uid, edge_kind, weight, updated_at_ms)
                     VALUES ('BookA', 1, 'BookB', 2, 'mentions', 1.0, ?1)",
                    [now],
                )
                .map_err(|e| map_sqlite_error("insert world_edge", e))?;

                tx.execute("DELETE FROM world_books WHERE name = 'BookB'", [])
                    .map_err(|e| map_sqlite_error("delete target world_book", e))?;

                let remaining_edges: i64 = tx
                    .query_row("SELECT COUNT(*) FROM world_edges", [], |r| r.get(0))
                    .map_err(|e| map_sqlite_error("count world_edges", e))?;
                assert_eq!(remaining_edges, 0);
                Ok(())
            })
            .expect("verify fresh v8 schema");
    }

    #[test]
    fn upgrades_v7_database_to_v8_preserving_data_and_adding_presets_and_world_edges() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = library_db_path(temp.path());
        fs::create_dir_all(db_path.parent().expect("db parent")).expect("create db dir");

        {
            let conn = Connection::open(&db_path).expect("open v7 seed db");
            conn.execute_batch(SCHEMA_V1_SQL).expect("apply v1");
            conn.execute_batch(WORLD_INFO_AND_CHAT_STATE_V5_DDL)
                .expect("apply v5");
            conn.execute_batch(CHAT_OUTPUT_SIDE_EFFECTS_V6_DDL)
                .expect("apply v6");
            conn.execute_batch(
                "INSERT INTO schema_meta (key, value) VALUES ('schema_version', '7');
                 INSERT INTO world_books (name, display_name, book_meta_raw, entry_key_order_json, entry_count, revision, updated_at_ms)
                 VALUES ('LegacyBook', 'LegacyBook', '{}', '[]', 0, 1, 100);
                 PRAGMA user_version = 7;",
            )
            .expect("seed v7 state");
        }

        let library = SqliteLibrary::open(temp.path()).expect("upgrade v7 to current schema");
        assert_eq!(
            library.get_meta("schema_version").expect("schema_version"),
            Some(SCHEMA_VERSION.to_string())
        );

        library
            .with_tx(|tx| {
                let version: i64 = tx
                    .pragma_query_value(None, "user_version", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read upgraded user_version", e))?;
                assert_eq!(version, SCHEMA_VERSION);

                // Pre-existing v7 book survived intact.
                let book_exists: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM world_books WHERE name = 'LegacyBook'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("check existing book", e))?;
                assert_eq!(book_exists, 1);

                // New v8 tables accept writes and enforce constraints.
                tx.execute(
                    "INSERT INTO presets (preset_type, name, raw_json, sha256, revision, updated_at_ms)
                     VALUES ('OpenAI Settings', 'Default', '{\"name\":\"Default\"}', 'abc', 1, 200)",
                    [],
                )
                .map_err(|e| map_sqlite_error("insert preset post-upgrade", e))?;
                tx.execute(
                    "INSERT INTO world_edges (source_book, source_uid, target_book, target_uid, edge_kind, weight, updated_at_ms)
                     VALUES ('LegacyBook', 1, 'LegacyBook', 2, 'related', 0.8, 200)",
                    [],
                )
                .map_err(|e| map_sqlite_error("insert world_edge post-upgrade", e))?;

                let preset_count: i64 = tx
                    .query_row("SELECT COUNT(*) FROM presets", [], |r| r.get(0))
                    .map_err(|e| map_sqlite_error("count presets", e))?;
                let edge_count: i64 = tx
                    .query_row("SELECT COUNT(*) FROM world_edges", [], |r| r.get(0))
                    .map_err(|e| map_sqlite_error("count world_edges", e))?;
                assert_eq!(preset_count, 1);
                assert_eq!(edge_count, 1);
                Ok(())
            })
            .expect("verify upgraded v8 schema");
    }

    #[test]
    fn upgrades_full_v6_database_to_v8_preserving_existing_data_and_creating_v7_v8_tables() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = library_db_path(temp.path());
        fs::create_dir_all(db_path.parent().expect("db parent")).expect("create db dir");

        {
            let conn = Connection::open(&db_path).expect("open v6 seed db");
            conn.execute_batch(SCHEMA_V1_SQL).expect("apply v1");
            conn.execute_batch(CHAT_MESSAGES_FTS_TRIGGERS_SQL)
                .expect("apply chat FTS triggers");
            conn.execute_batch(WORLD_INFO_AND_CHAT_STATE_V5_DDL)
                .expect("apply v5");
            conn.execute_batch(WORLD_ENTRIES_FTS_TRIGGERS_SQL)
                .expect("apply world FTS triggers");
            conn.execute_batch(CHAT_OUTPUT_SIDE_EFFECTS_V6_DDL)
                .expect("apply v6");
            conn.execute_batch(
                "INSERT INTO schema_meta (key, value) VALUES ('schema_version', '6');
                 INSERT INTO chats (
                    kind, owner_key, file_name, integrity, header_raw,
                    message_count, byte_size, revision, created_at_ms, updated_at_ms
                 ) VALUES (
                    'character', 'Alice', 'story1', 'integ-1',
                    '{\"chat_metadata\":{\"integrity\":\"integ-1\"}}',
                    1, 64, 3, 1000, 1500
                 );
                 INSERT INTO chat_messages (chat_id, msg_idx, role, name, send_date, mes, raw_json)
                 VALUES (
                    (SELECT id FROM chats WHERE owner_key = 'Alice' AND file_name = 'story1'),
                    0, 'assistant', 'Alice', '2026-01-01', 'Hello v6',
                    '{\"name\":\"Alice\",\"mes\":\"Hello v6\"}'
                 );
                 INSERT INTO world_books (
                    name, display_name, book_meta_raw, entry_key_order_json,
                    entry_count, revision, updated_at_ms
                 ) VALUES ('LoreV6', 'LoreV6', '{}', '[\"0\"]', 1, 2, 2000);
                 INSERT INTO world_entries (
                    book_name, entry_key, uid, comment, content, content_sha256, updated_at_ms
                 ) VALUES ('LoreV6', '0', 0, 'Castle', 'Ancient citadel', 'sha-castle', 2000);
                 INSERT INTO chat_state_versions (
                    workspace_key, state_id, parent_state_id, run_id,
                    variables_json, scene_working_set_json, persist_manifest_json,
                    content_digest, created_at_ms
                 ) VALUES (
                    'ws-alice', 'state-1', NULL, 'run-1',
                    '{\"gold\":50}', '{}', NULL, 'digest-1', 3000
                 );
                 INSERT INTO chat_output_side_effects (
                    workspace_key, idempotency_key, state_id, created_at_ms, pending_aux_json
                 ) VALUES ('ws-alice', 'idem-1', 'state-1', 3100, '{\"queued\":true}');
                 PRAGMA user_version = 6;",
            )
            .expect("seed full v6 rows");
        }

        let library = SqliteLibrary::open(temp.path()).expect("upgrade v6 to current schema");
        assert_eq!(
            library.get_meta("schema_version").expect("schema_version"),
            Some(SCHEMA_VERSION.to_string())
        );

        library
            .with_tx(|tx| {
                let version: i64 = tx
                    .pragma_query_value(None, "user_version", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read upgraded user_version", e))?;
                assert_eq!(version, SCHEMA_VERSION);

                // All preexisting v6 rows survived intact.
                let chat_mes: String = tx
                    .query_row(
                        "SELECT m.mes FROM chats c JOIN chat_messages m ON m.chat_id = c.id
                         WHERE c.owner_key = 'Alice' AND c.file_name = 'story1'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("verify v6 chat row", e))?;
                assert_eq!(chat_mes, "Hello v6");

                let book_rev: i64 = tx
                    .query_row(
                        "SELECT revision FROM world_books WHERE name = 'LoreV6'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("verify v6 world_book", e))?;
                assert_eq!(book_rev, 2);

                let entry_content: String = tx
                    .query_row(
                        "SELECT content FROM world_entries WHERE book_name = 'LoreV6' AND entry_key = '0'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("verify v6 world_entry", e))?;
                assert_eq!(entry_content, "Ancient citadel");

                let state_vars: String = tx
                    .query_row(
                        "SELECT variables_json FROM chat_state_versions
                         WHERE workspace_key = 'ws-alice' AND state_id = 'state-1'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("verify v6 chat_state_version", e))?;
                assert_eq!(state_vars, r#"{"gold":50}"#);

                let side_effect_aux: Option<String> = tx
                    .query_row(
                        "SELECT pending_aux_json FROM chat_output_side_effects
                         WHERE workspace_key = 'ws-alice' AND idempotency_key = 'idem-1'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("verify v6 chat_output_side_effects", e))?;
                assert_eq!(side_effect_aux.as_deref(), Some(r#"{"queued":true}"#));

                // All newly added v8 + v9 + v10 tables exist and accept writes.
                for table in [
                    "presets",
                    "world_edges",
                    "moving_ui_presets",
                    "pending_character_avatar_ops",
                    "sync_projection_meta_cache",
                ] {
                    let exists: Option<i64> = tx
                        .query_row(
                            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
                            [table],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(|e| map_sqlite_error("check migrated table", e))?;
                    assert!(exists.is_some(), "expected table `{table}` after v6->v10 upgrade");
                }

                tx.execute(
                    "INSERT INTO presets (preset_type, name, raw_json, sha256, revision, updated_at_ms)
                     VALUES ('OpenAI Settings', 'Creative', '{\"name\":\"Creative\"}', 'h1', 1, 4000)",
                    [],
                )
                .map_err(|e| map_sqlite_error("insert preset post v6->v10", e))?;
                tx.execute(
                    "INSERT INTO world_edges (source_book, source_uid, target_book, target_uid, edge_kind, weight, updated_at_ms)
                     VALUES ('LoreV6', 0, 'LoreV6', 0, 'related', 1.0, 4000)",
                    [],
                )
                .map_err(|e| map_sqlite_error("insert world_edge post v6->v10", e))?;
                Ok(())
            })
            .expect("verify v6 -> v10 upgrade");
    }

    #[test]
    fn heals_early_dev_v7_missing_pending_aux_json_on_upgrade() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = library_db_path(temp.path());
        fs::create_dir_all(db_path.parent().expect("db parent")).expect("create db dir");

        {
            let conn = Connection::open(&db_path).expect("open early dev v7 db");
            conn.execute_batch(SCHEMA_V1_SQL).expect("apply v1");
            conn.execute_batch(WORLD_INFO_AND_CHAT_STATE_V5_DDL)
                .expect("apply v5");
            // Early dev v6/v7 `chat_output_side_effects` lacked `pending_aux_json`.
            conn.execute_batch(
                "CREATE TABLE chat_output_side_effects (
                    workspace_key    TEXT NOT NULL,
                    idempotency_key  TEXT NOT NULL,
                    state_id         TEXT NOT NULL,
                    created_at_ms    INTEGER NOT NULL,
                    PRIMARY KEY (workspace_key, idempotency_key)
                );
                INSERT INTO schema_meta (key, value) VALUES ('schema_version', '7');
                INSERT INTO chat_output_side_effects (workspace_key, idempotency_key, state_id, created_at_ms)
                VALUES ('ws-dev', 'idem-dev', 'state-dev', 1200);
                PRAGMA user_version = 7;",
            )
            .expect("seed early dev v7 state");
        }

        let library =
            SqliteLibrary::open(temp.path()).expect("heal early dev v7 -> current schema");
        assert_eq!(
            library.get_meta("schema_version").expect("schema_version"),
            Some(SCHEMA_VERSION.to_string())
        );

        library
            .with_tx(|tx| {
                let version: i64 = tx
                    .pragma_query_value(None, "user_version", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read healed user_version", e))?;
                assert_eq!(version, SCHEMA_VERSION);

                // `chat_output_side_effects.pending_aux_json` column was added while preserving rows.
                let preexisting_aux: Option<String> = tx
                    .query_row(
                        "SELECT pending_aux_json FROM chat_output_side_effects
                         WHERE workspace_key = 'ws-dev' AND idempotency_key = 'idem-dev'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("read healed pending_aux_json", e))?;
                assert_eq!(preexisting_aux, None);
                tx.execute(
                    "UPDATE chat_output_side_effects SET pending_aux_json = '{\"ok\":1}'
                     WHERE workspace_key = 'ws-dev' AND idempotency_key = 'idem-dev'",
                    [],
                )
                .map_err(|e| map_sqlite_error("update healed pending_aux_json", e))?;
                Ok(())
            })
            .expect("verify early dev v7 healing on upgrade");
    }

    #[test]
    fn upgrades_v8_database_to_v9_preserving_data_and_adding_moving_ui_presets() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = library_db_path(temp.path());
        fs::create_dir_all(db_path.parent().expect("db parent")).expect("create db dir");

        {
            let conn = Connection::open(&db_path).expect("open v8 seed db");
            conn.execute_batch(SCHEMA_V1_SQL).expect("apply v1");
            conn.execute_batch(WORLD_INFO_AND_CHAT_STATE_V5_DDL)
                .expect("apply v5");
            conn.execute_batch(CHAT_OUTPUT_SIDE_EFFECTS_V6_DDL)
                .expect("apply v6");
            conn.execute_batch(PRESETS_AND_WORLD_EDGES_V8_DDL)
                .expect("apply v8");
            conn.execute_batch(
                "INSERT INTO schema_meta (key, value) VALUES ('schema_version', '8');
                 INSERT INTO presets (preset_type, name, raw_json, sha256, revision, updated_at_ms)
                 VALUES ('OpenAI Settings', 'ExistingV8', '{\"name\":\"ExistingV8\",\"temperature\":0.7}', 'sha-v8', 3, 5000);
                 INSERT INTO world_books (name, display_name, book_meta_raw, entry_key_order_json, entry_count, revision, updated_at_ms)
                 VALUES ('BookV8', 'BookV8', '{}', '[]', 0, 1, 5000);
                 INSERT INTO world_edges (source_book, source_uid, target_book, target_uid, edge_kind, weight, updated_at_ms)
                 VALUES ('BookV8', 1, 'BookV8', 2, 'related', 0.9, 5000);
                 PRAGMA user_version = 8;",
            )
            .expect("seed v8 state");
        }

        let library = SqliteLibrary::open(temp.path()).expect("upgrade v8 to current schema");
        assert_eq!(
            library.get_meta("schema_version").expect("schema_version"),
            Some(SCHEMA_VERSION.to_string())
        );

        library
            .with_tx(|tx| {
                let version: i64 = tx
                    .pragma_query_value(None, "user_version", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read upgraded user_version", e))?;
                assert_eq!(version, SCHEMA_VERSION);

                // Preexisting v8 rows remain intact.
                let preset_raw: String = tx
                    .query_row(
                        "SELECT raw_json FROM presets WHERE preset_type = 'OpenAI Settings' AND name = 'ExistingV8'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("verify v8 preset survived", e))?;
                assert_eq!(preset_raw, r#"{"name":"ExistingV8","temperature":0.7}"#);

                let edge_count: i64 = tx
                    .query_row("SELECT COUNT(*) FROM world_edges", [], |r| r.get(0))
                    .map_err(|e| map_sqlite_error("verify v8 world_edges survived", e))?;
                assert_eq!(edge_count, 1);

                // Newly added v9 `moving_ui_presets` table exists and accepts writes.
                tx.execute(
                    "INSERT INTO moving_ui_presets (name, raw_json, updated_at_ms)
                     VALUES ('Default', '{\"name\":\"Default\",\"movingUIState\":{}}', 6000)",
                    [],
                )
                .map_err(|e| map_sqlite_error("insert moving_ui_preset post v8->v9", e))?;

                let stored: String = tx
                    .query_row(
                        "SELECT raw_json FROM moving_ui_presets WHERE name = 'Default'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("read moving_ui_preset post v8->v9", e))?;
                assert_eq!(stored, r#"{"name":"Default","movingUIState":{}}"#);
                Ok(())
            })
            .expect("verify upgraded v9 schema");
    }

    /// D3-R5-01 (R4-P1-01): An early-v9 database whose `pending_character_avatar_ops` lacks
    /// BOTH `op_seq` and `expected_source_sha256` (and whose `characters` lacks `revision`) MUST
    /// open cleanly by adding missing columns BEFORE creating `idx_pending_character_avatar_ops_seq`,
    /// preserving all existing pending rows and character data.
    #[test]
    fn heals_early_v9_database_missing_pending_avatar_columns_before_creating_index() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = library_db_path(temp.path());
        fs::create_dir_all(db_path.parent().expect("db parent")).expect("create db dir");

        {
            let conn = Connection::open(&db_path).expect("open early v9 seed db");
            conn.execute_batch(
                "CREATE TABLE schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO schema_meta (key, value) VALUES ('schema_version', '9');
                 CREATE TABLE characters (
                     avatar TEXT PRIMARY KEY,
                     name TEXT NOT NULL,
                     chat_stem TEXT,
                     shallow_json TEXT NOT NULL,
                     full_card_json TEXT NOT NULL,
                     png_size INTEGER NOT NULL DEFAULT 0,
                     png_mtime_ms INTEGER NOT NULL DEFAULT 0,
                     png_ctime_ms INTEGER NOT NULL DEFAULT 0,
                     updated_at_ms INTEGER NOT NULL
                 );
                 INSERT INTO characters (
                     avatar, name, chat_stem, shallow_json, full_card_json,
                     png_size, png_mtime_ms, png_ctime_ms, updated_at_ms
                 ) VALUES (
                     'EarlyHero.png', 'EarlyHero', NULL, '{}', '{\"name\":\"EarlyHero\"}',
                     100, 1000, 1000, 1000
                 );
                 CREATE TABLE moving_ui_presets (
                     name TEXT PRIMARY KEY,
                     raw_json TEXT NOT NULL,
                     updated_at_ms INTEGER NOT NULL
                 );
                 CREATE TABLE pending_character_avatar_ops (
                     avatar TEXT PRIMARY KEY,
                     op_kind TEXT NOT NULL CHECK(op_kind IN ('write', 'delete')),
                     avatar_bytes BLOB,
                     created_at_ms INTEGER NOT NULL
                 );
                 INSERT INTO pending_character_avatar_ops (avatar, op_kind, avatar_bytes, created_at_ms)
                 VALUES ('EarlyHero.png', 'write', X'89504E470D0A1A0A', 12345);
                 PRAGMA user_version = 9;",
            )
            .expect("seed early v9 db lacking op_seq, expected_source_sha256, and characters.revision");
        }

        let library = SqliteLibrary::open(temp.path())
            .expect("early v9 db MUST self-heal missing columns before creating index");

        library
            .with_read(|conn| {
                // Existing pending row survived with healed columns populated by defaults.
                let (op_seq, op_kind, bytes, expected_sha, created_at_ms): (
                    i64,
                    String,
                    Option<Vec<u8>>,
                    Option<String>,
                    i64,
                ) = conn
                    .query_row(
                        "SELECT op_seq, op_kind, avatar_bytes, expected_source_sha256, created_at_ms
                         FROM pending_character_avatar_ops
                         WHERE avatar = 'EarlyHero.png'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .map_err(|e| map_sqlite_error("read healed pending op", e))?;
                assert_eq!(op_seq, 0);
                assert_eq!(op_kind, "write");
                assert_eq!(bytes.as_deref(), Some(&b"\x89PNG\r\n\x1a\n"[..]));
                assert_eq!(expected_sha, None);
                assert_eq!(created_at_ms, 12345);

                // `characters.revision` column was added while preserving the row.
                let rev: i64 = conn
                    .query_row(
                        "SELECT revision FROM characters WHERE avatar = 'EarlyHero.png'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("read healed characters.revision", e))?;
                assert_eq!(rev, 1);

                // Composite index exists and is used by the outbox streaming query plan.
                let mut stmt = conn
                    .prepare(
                        "EXPLAIN QUERY PLAN
                         SELECT avatar, op_seq, op_kind, avatar_bytes, expected_source_sha256
                         FROM pending_character_avatar_ops
                         ORDER BY op_seq ASC, avatar ASC
                         LIMIT 1",
                    )
                    .map_err(|e| map_sqlite_error("prepare explain", e))?;
                let plans: Vec<String> = stmt
                    .query_map([], |r| r.get::<_, String>(3))
                    .map_err(|e| map_sqlite_error("query explain", e))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| map_sqlite_error("read explain", e))?;
                assert!(
                    plans
                        .iter()
                        .any(|detail| detail.contains("idx_pending_character_avatar_ops_seq")),
                    "healed early v9 db MUST use idx_pending_character_avatar_ops_seq, got {plans:?}"
                );
                Ok(())
            })
            .expect("verify early v9 self-heal");
    }

    #[test]
    fn upgrades_v9_database_to_v10_and_triggers_invalidate_sync_projection_cache() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = library_db_path(temp.path());
        fs::create_dir_all(db_path.parent().expect("db parent")).expect("create db dir");

        {
            let conn = Connection::open(&db_path).expect("open v9 seed db");
            conn.execute_batch(SCHEMA_V1_SQL).expect("apply v1");
            conn.execute_batch(WORLD_INFO_AND_CHAT_STATE_V5_DDL)
                .expect("apply v5");
            conn.execute_batch(CHAT_OUTPUT_SIDE_EFFECTS_V6_DDL)
                .expect("apply v6");
            conn.execute_batch(PRESETS_AND_WORLD_EDGES_V8_DDL)
                .expect("apply v8");
            ensure_v9_schema_in_tx(&conn).expect("apply v9");
            conn.execute_batch(
                "INSERT INTO schema_meta (key, value) VALUES ('schema_version', '9');
                 INSERT INTO presets (preset_type, name, raw_json, sha256, revision, updated_at_ms)
                 VALUES ('OpenAI Settings', 'P1', '{\"name\":\"P1\"}', 'sha1', 1, 1000);
                 PRAGMA user_version = 9;",
            )
            .expect("seed v9 state");
        }

        let library = SqliteLibrary::open(temp.path()).expect("upgrade v9 to current schema");
        assert_eq!(
            library.get_meta("schema_version").expect("schema_version"),
            Some(SCHEMA_VERSION.to_string())
        );

        library
            .with_tx(|tx| {
                tx.execute(
                    "INSERT INTO sync_projection_meta_cache
                        (relative_path, domain, scope_key, source_fingerprint, projected_size, projected_sha256, is_omitted, updated_at_ms)
                     VALUES
                        ('default-user/OpenAI Settings/P1.json', 'preset', 'P1', 'fp1', 13, 'abc', 0, 1000)",
                    [],
                )
                .map_err(|e| map_sqlite_error("seed cache row", e))?;

                // Updating `presets` MUST fire trigger and purge the cached projection entry atomically.
                tx.execute(
                    "UPDATE presets SET raw_json = '{\"name\":\"P1\",\"t\":1}', revision = 2 WHERE preset_type = 'OpenAI Settings' AND name = 'P1'",
                    [],
                )
                .map_err(|e| map_sqlite_error("update preset", e))?;

                let remaining: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM sync_projection_meta_cache WHERE domain = 'preset' AND scope_key = 'P1'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("count cache rows after trigger", e))?;
                assert_eq!(
                    remaining, 0,
                    "presets UPDATE trigger must auto-invalidate cache row"
                );
                Ok(())
            })
            .expect("verify v10 cache trigger invalidation");
    }

    #[test]
    fn heals_missing_v10_trigger_and_purges_only_affected_domain_cache_rows() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = library_db_path(temp.path());

        // Initialize a healthy v10 database, seed cache entries across domains, then simulate a
        // dropped `world_entries` UPDATE trigger while stale world cache rows remain.
        {
            let library = SqliteLibrary::open(temp.path()).expect("open fresh v10");
            library
                .with_tx(|tx| {
                    tx.execute_batch(
                        "DROP TRIGGER trg_sync_cache_world_entries_au;
                         INSERT INTO sync_projection_meta_cache
                            (relative_path, domain, scope_key, source_fingerprint, projected_size, projected_sha256, is_omitted, updated_at_ms)
                         VALUES
                            ('default-user/worlds/B1.json', 'world_book', 'B1', 'fp-wb', 100, 'sha1', 0, 1000),
                            ('default-user/worlds/.tauritavern/B1.l1.json', 'world_l1', 'B1', 'fp-l1', 50, 'sha2', 0, 1000),
                            ('default-user/OpenAI Settings/P1.json', 'preset', 'P1', 'fp-p1', 80, 'sha3', 0, 1000);",
                    )
                    .map_err(|e| map_sqlite_error("drop trigger and seed cache rows", e))?;
                    Ok(())
                })
                .expect("prepare broken v10 trigger state");
        }
        assert!(db_path.is_file());

        // Reopening MUST self-heal the missing trigger AND purge affected `world_book`/`world_l1`
        // rows while leaving untouched `preset` cache intact.
        let reopened = SqliteLibrary::open(temp.path()).expect("reopen and self-heal v10");
        reopened
            .with_read(|conn| {
                assert!(sqlite_object_exists(
                    conn,
                    "trigger",
                    "trg_sync_cache_world_entries_au"
                )?);
                let mut stmt = conn
                    .prepare("SELECT domain FROM sync_projection_meta_cache ORDER BY domain ASC")
                    .map_err(|e| map_sqlite_error("read remaining cache domains", e))?;
                let domains: Vec<String> = stmt
                    .query_map([], |r| r.get(0))
                    .map_err(|e| map_sqlite_error("query remaining cache domains", e))?
                    .collect::<Result<_, _>>()
                    .map_err(|e| map_sqlite_error("collect remaining cache domains", e))?;
                assert_eq!(domains, vec!["preset".to_string()]);
                Ok(())
            })
            .expect("verify trigger self-heal and affected-domain cache purge");
    }

    #[test]
    fn self_heals_retired_script_tables_triggers_and_cache_rows_on_v10_open() {
        let temp = tempfile::tempdir().expect("tempdir");

        // Seed a v10 database that still carries legacy Native TavernHelper script tables,
        // triggers, and `script_scope` projection cache rows alongside an active `preset` row.
        {
            let library = SqliteLibrary::open(temp.path()).expect("open fresh v10");
            library
                .with_tx(|tx| {
                    tx.execute_batch(
                        "CREATE TABLE scripts (
                             scope_kind TEXT NOT NULL,
                             owner_id TEXT NOT NULL,
                             id TEXT NOT NULL,
                             data_json TEXT NOT NULL,
                             PRIMARY KEY (scope_kind, owner_id, id)
                         );
                         CREATE TABLE script_scope_seed_state (
                             scope_kind TEXT NOT NULL,
                             owner_id TEXT NOT NULL,
                             seeded_at_ms INTEGER NOT NULL,
                             PRIMARY KEY (scope_kind, owner_id)
                         );
                         CREATE TRIGGER trg_sync_cache_scripts_ai AFTER INSERT ON scripts BEGIN
                             DELETE FROM sync_projection_meta_cache WHERE domain = 'script_scope';
                         END;
                         CREATE TRIGGER trg_sync_cache_scripts_au AFTER UPDATE ON scripts BEGIN
                             DELETE FROM sync_projection_meta_cache WHERE domain = 'script_scope';
                         END;
                         CREATE TRIGGER trg_sync_cache_scripts_ad AFTER DELETE ON scripts BEGIN
                             DELETE FROM sync_projection_meta_cache WHERE domain = 'script_scope';
                         END;
                         CREATE TRIGGER trg_sync_cache_script_seed_ai AFTER INSERT ON script_scope_seed_state BEGIN
                             DELETE FROM sync_projection_meta_cache WHERE domain = 'script_scope';
                         END;
                         CREATE TRIGGER trg_sync_cache_script_seed_au AFTER UPDATE ON script_scope_seed_state BEGIN
                             DELETE FROM sync_projection_meta_cache WHERE domain = 'script_scope';
                         END;
                         CREATE TRIGGER trg_sync_cache_script_seed_ad AFTER DELETE ON script_scope_seed_state BEGIN
                             DELETE FROM sync_projection_meta_cache WHERE domain = 'script_scope';
                         END;
                         INSERT INTO scripts VALUES ('global', '', 's1', '{\"name\":\"legacy\"}');
                         INSERT INTO sync_projection_meta_cache
                            (relative_path, domain, scope_key, source_fingerprint, projected_size, projected_sha256, is_omitted, updated_at_ms)
                         VALUES
                            ('_tauritavern/extension-store/.tauritavern/scripts/global.json', 'script_scope', 'global', 'fp-s1', 20, 'sha-s1', 0, 1000),
                            ('default-user/OpenAI Settings/P1.json', 'preset', 'P1', 'fp-p1', 80, 'sha-p1', 0, 1000);",
                    )
                    .map_err(|e| map_sqlite_error("seed retired script artifacts", e))?;
                    Ok(())
                })
                .expect("prepare legacy v10 script artifacts");
        }

        // Reopening MUST drop both retired tables, all 6 triggers, and `script_scope` cache rows
        // without bumping user_version or touching active `preset` cache rows.
        let reopened = SqliteLibrary::open(temp.path()).expect("reopen and clean retired scripts");
        reopened
            .with_read(|conn| {
                let version: i64 = conn
                    .pragma_query_value(None, "user_version", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read user_version", e))?;
                assert_eq!(version, SCHEMA_VERSION);
                assert!(v10_schema_healthy(conn)?);
                for table in RETIRED_SCRIPT_TABLES {
                    assert!(!sqlite_object_exists(conn, "table", table)?);
                }
                for trigger in RETIRED_SCRIPT_TRIGGERS {
                    assert!(!sqlite_object_exists(conn, "trigger", trigger)?);
                }
                let mut stmt = conn
                    .prepare("SELECT domain FROM sync_projection_meta_cache ORDER BY domain ASC")
                    .map_err(|e| map_sqlite_error("read cache domains", e))?;
                let domains: Vec<String> = stmt
                    .query_map([], |r| r.get(0))
                    .map_err(|e| map_sqlite_error("query cache domains", e))?
                    .collect::<Result<_, _>>()
                    .map_err(|e| map_sqlite_error("collect cache domains", e))?;
                assert_eq!(domains, vec!["preset".to_string()]);
                Ok(())
            })
            .expect("verify retired script artifacts cleaned");
    }

    #[test]
    fn fresh_v11_schema_omits_redundant_chat_messages_idx_and_uses_unique_autoindex() {
        let temp = tempfile::tempdir().expect("tempdir");
        let library = SqliteLibrary::open(temp.path()).expect("open fresh v11 library");
        assert_eq!(
            library.get_meta("schema_version").expect("schema_version"),
            Some(SCHEMA_VERSION.to_string())
        );

        library
            .with_tx(|tx| {
                let version: i64 = tx
                    .pragma_query_value(None, "user_version", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read user_version", e))?;
                assert_eq!(version, SCHEMA_VERSION);

                assert!(!sqlite_object_exists(
                    tx,
                    "index",
                    "idx_chat_messages_chat_idx"
                )?);

                // Seed chat + message and confirm UNIQUE(chat_id, msg_idx) still enforces uniqueness.
                tx.execute(
                    "INSERT INTO chats (kind, owner_key, file_name, header_raw, created_at_ms, updated_at_ms)
                     VALUES ('character', 'Alice', 'c1', '{}', 1000, 1000)",
                    [],
                )
                .map_err(|e| map_sqlite_error("insert chat", e))?;
                let chat_id = tx.last_insert_rowid();
                tx.execute(
                    "INSERT INTO chat_messages (chat_id, msg_idx, role, name, send_date, mes, raw_json)
                     VALUES (?1, 0, 'user', 'You', '', 'hi', '{}')",
                    [chat_id],
                )
                .map_err(|e| map_sqlite_error("insert first chat_message", e))?;

                let dup = tx.execute(
                    "INSERT INTO chat_messages (chat_id, msg_idx, role, name, send_date, mes, raw_json)
                     VALUES (?1, 0, 'user', 'You', '', 'dup', '{}')",
                    [chat_id],
                );
                assert!(
                    dup.is_err(),
                    "UNIQUE(chat_id, msg_idx) must reject duplicate (chat_id, msg_idx)"
                );

                // Both forward range scans and reverse tail scans must use the UNIQUE autoindex.
                for query in [
                    "EXPLAIN QUERY PLAN SELECT raw_json FROM chat_messages WHERE chat_id = ?1 ORDER BY msg_idx ASC",
                    "EXPLAIN QUERY PLAN SELECT msg_idx, raw_json FROM chat_messages WHERE chat_id = ?1 ORDER BY msg_idx DESC LIMIT 20",
                ] {
                    let mut stmt = tx
                        .prepare(query)
                        .map_err(|e| map_sqlite_error("prepare explain", e))?;
                    let plans: Vec<String> = stmt
                        .query_map([chat_id], |r| r.get::<_, String>(3))
                        .map_err(|e| map_sqlite_error("query explain", e))?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|e| map_sqlite_error("read explain", e))?;
                    assert!(
                        plans
                            .iter()
                            .any(|detail| detail.contains("sqlite_autoindex_chat_messages_1")),
                        "expected sqlite_autoindex_chat_messages_1 for `{query}`, got {plans:?}"
                    );
                }

                let integrity: String = tx
                    .pragma_query_value(None, "integrity_check", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("integrity_check", e))?;
                assert_eq!(integrity, "ok");
                Ok(())
            })
            .expect("verify fresh v11 chat_messages index invariants");
    }

    #[test]
    fn upgrades_v10_database_to_v11_dropping_redundant_chat_messages_idx_safely() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = library_db_path(temp.path());
        fs::create_dir_all(db_path.parent().expect("db parent")).expect("create db dir");

        {
            let conn = Connection::open(&db_path).expect("open v10 seed db");
            conn.execute_batch(SCHEMA_V1_SQL).expect("apply v1");
            conn.execute_batch(
                "CREATE INDEX idx_chat_messages_chat_idx ON chat_messages(chat_id, msg_idx);",
            )
            .expect("create legacy redundant idx_chat_messages_chat_idx");
            conn.execute_batch(CHAT_MESSAGES_FTS_TRIGGERS_SQL)
                .expect("apply chat FTS triggers");
            conn.execute_batch(WORLD_INFO_AND_CHAT_STATE_V5_DDL)
                .expect("apply v5");
            conn.execute_batch(CHAT_OUTPUT_SIDE_EFFECTS_V6_DDL)
                .expect("apply v6");
            conn.execute_batch(PRESETS_AND_WORLD_EDGES_V8_DDL)
                .expect("apply v8");
            ensure_v9_schema_in_tx(&conn).expect("apply v9");
            ensure_v10_sync_projection_cache_in_tx(&conn).expect("apply v10");
            conn.execute_batch(
                "INSERT INTO schema_meta (key, value) VALUES ('schema_version', '10');
                 INSERT INTO chats (kind, owner_key, file_name, header_raw, message_count, created_at_ms, updated_at_ms)
                 VALUES ('character', 'Alice', 'legacy_v10', '{}', 2, 1000, 1000);
                 INSERT INTO chat_messages (chat_id, msg_idx, role, name, send_date, mes, raw_json)
                 VALUES
                    ((SELECT id FROM chats WHERE file_name = 'legacy_v10'), 0, 'user', 'You', '', 'first v10', '{}'),
                    ((SELECT id FROM chats WHERE file_name = 'legacy_v10'), 1, 'assistant', 'Alice', '', 'second v10', '{}');
                 PRAGMA user_version = 10;",
            )
            .expect("seed v10 db with redundant index");
        }

        let library = SqliteLibrary::open(temp.path()).expect("upgrade v10 to v11");
        assert_eq!(
            library.get_meta("schema_version").expect("schema_version"),
            Some(SCHEMA_VERSION.to_string())
        );

        library
            .with_tx(|tx| {
                let version: i64 = tx
                    .pragma_query_value(None, "user_version", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read user_version", e))?;
                assert_eq!(version, SCHEMA_VERSION);

                assert!(
                    !sqlite_object_exists(tx, "index", "idx_chat_messages_chat_idx")?,
                    "redundant idx_chat_messages_chat_idx must be dropped during v10->v11 migration"
                );

                // Preexisting rows survived intact and uniqueness is still enforced.
                let chat_id: i64 = tx
                    .query_row(
                        "SELECT id FROM chats WHERE owner_key = 'Alice' AND file_name = 'legacy_v10'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("read migrated chat_id", e))?;
                let count: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM chat_messages WHERE chat_id = ?1",
                        [chat_id],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("count migrated messages", e))?;
                assert_eq!(count, 2);

                let dup = tx.execute(
                    "INSERT INTO chat_messages (chat_id, msg_idx, role, name, send_date, mes, raw_json)
                     VALUES (?1, 0, 'user', 'You', '', 'dup', '{}')",
                    [chat_id],
                );
                assert!(dup.is_err(), "UNIQUE(chat_id, msg_idx) must remain active");

                let integrity: String = tx
                    .pragma_query_value(None, "integrity_check", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("integrity_check", e))?;
                assert_eq!(integrity, "ok");
                Ok(())
            })
            .expect("verify v10->v11 migration");
    }

    #[test]
    fn upgrades_v10_database_without_equivalent_unique_index_keeps_idx_chat_messages_chat_idx() {
        // Test both (a) no unique index at all, and (b) only a partial unique index (not equivalent).
        for add_partial_unique in [false, true] {
            let temp = tempfile::tempdir().expect("tempdir");
            let db_path = library_db_path(temp.path());
            fs::create_dir_all(db_path.parent().expect("db parent")).expect("create db dir");

            {
                let conn = Connection::open(&db_path).expect("open synthetic v10 db");
                conn.execute_batch(
                    "CREATE TABLE schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                     INSERT INTO schema_meta (key, value) VALUES ('schema_version', '10');
                     CREATE TABLE chats (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         kind TEXT NOT NULL,
                         owner_key TEXT NOT NULL,
                         file_name TEXT NOT NULL,
                         header_raw TEXT NOT NULL,
                         message_count INTEGER NOT NULL DEFAULT 0,
                         revision INTEGER NOT NULL DEFAULT 1,
                         created_at_ms INTEGER NOT NULL,
                         updated_at_ms INTEGER NOT NULL
                     );
                     CREATE TABLE chat_messages (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         chat_id INTEGER NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
                         msg_idx INTEGER NOT NULL,
                         role TEXT NOT NULL,
                         name TEXT NOT NULL DEFAULT '',
                         send_date TEXT NOT NULL DEFAULT '',
                         mes TEXT NOT NULL DEFAULT '',
                         raw_json TEXT NOT NULL
                     );
                     CREATE INDEX idx_chat_messages_chat_idx
                         ON chat_messages(chat_id, msg_idx);
                     PRAGMA user_version = 10;",
                )
                .expect("seed synthetic v10 db lacking UNIQUE(chat_id, msg_idx)");
                if add_partial_unique {
                    conn.execute_batch(
                        "CREATE UNIQUE INDEX uq_chat_messages_partial
                             ON chat_messages(chat_id, msg_idx)
                             WHERE msg_idx >= 0;",
                    )
                    .expect("add non-equivalent partial unique index");
                }
            }

            let library = SqliteLibrary::open(temp.path()).expect("upgrade synthetic v10 to v11");
            assert_eq!(
                library.get_meta("schema_version").expect("schema_version"),
                Some(SCHEMA_VERSION.to_string())
            );

            library
                .with_read(|conn| {
                    let version: i64 = conn
                        .pragma_query_value(None, "user_version", |r| r.get(0))
                        .map_err(|e| map_sqlite_error("read user_version", e))?;
                    assert_eq!(version, SCHEMA_VERSION);
                    assert!(
                        sqlite_object_exists(conn, "index", "idx_chat_messages_chat_idx")?,
                        "idx_chat_messages_chat_idx MUST NOT be dropped when no equivalent non-partial unique index exists (add_partial_unique={add_partial_unique})"
                    );
                    Ok(())
                })
                .expect("verify uncovered v10 preserves idx_chat_messages_chat_idx");
        }
    }

    #[test]
    fn upgrades_v11_database_to_v12_preserving_world_info_and_creating_derived_ir_tables() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = library_db_path(temp.path());
        fs::create_dir_all(db_path.parent().expect("db parent")).expect("create db dir");

        {
            let conn = Connection::open(&db_path).expect("open v11 seed db");
            conn.execute_batch(SCHEMA_V1_SQL).expect("apply v1");
            conn.execute_batch(CHAT_MESSAGES_FTS_TRIGGERS_SQL)
                .expect("apply chat FTS triggers");
            conn.execute_batch(WORLD_INFO_AND_CHAT_STATE_V5_DDL)
                .expect("apply v5");
            conn.execute_batch(WORLD_ENTRIES_FTS_TRIGGERS_SQL)
                .expect("apply world FTS triggers");
            conn.execute_batch(CHAT_OUTPUT_SIDE_EFFECTS_V6_DDL)
                .expect("apply v6");
            conn.execute_batch(PRESETS_AND_WORLD_EDGES_V8_DDL)
                .expect("apply v8");
            ensure_v9_schema_in_tx(&conn).expect("apply v9");
            ensure_v10_sync_projection_cache_in_tx(&conn).expect("apply v10");
            conn.execute_batch(
                "INSERT INTO schema_meta (key, value) VALUES ('schema_version', '11');
                 INSERT INTO world_books (
                    name, display_name, book_meta_raw, entry_key_order_json,
                    entry_count, revision, updated_at_ms
                 ) VALUES ('AzurLane', 'AzurLane', '{\"name\":\"AzurLane\"}', '[\"0\"]', 1, 4, 9000);
                 INSERT INTO world_entries (
                    book_name, entry_key, uid, comment, content, content_sha256, updated_at_ms
                 ) VALUES ('AzurLane', '0', 101, '拉菲', '白色长发与兔耳发饰', 'sha-laffey', 9000);
                 PRAGMA user_version = 11;",
            )
            .expect("seed v11 world_books and world_entries");
        }

        let library = SqliteLibrary::open(temp.path()).expect("upgrade v11 to current schema");
        assert_eq!(
            library.get_meta("schema_version").expect("schema_version"),
            Some(SCHEMA_VERSION.to_string())
        );

        library
            .with_tx(|tx| {
                let version: i64 = tx
                    .pragma_query_value(None, "user_version", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read upgraded user_version", e))?;
                assert_eq!(version, SCHEMA_VERSION);
                assert!(v12_world_ir_schema_healthy(tx)?);
                assert!(v13_world_ir_schema_healthy(tx)?);
                assert!(v14_world_ir_schema_healthy(tx)?);
                assert!(v15_world_ir_schema_healthy(tx)?);

                // Pre-existing `world_books` and `world_entries` survived untouched.
                let (book_rev, entry_comment, entry_content): (i64, String, String) = tx
                    .query_row(
                        "SELECT wb.revision, we.comment, we.content
                         FROM world_books wb
                         JOIN world_entries we ON we.book_name = wb.name
                         WHERE wb.name = 'AzurLane' AND we.uid = 101",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .map_err(|e| map_sqlite_error("verify v11 world info preserved", e))?;
                assert_eq!(book_rev, 4);
                assert_eq!(entry_comment, "拉菲");
                assert_eq!(entry_content, "白色长发与兔耳发饰");

                // All 5 derived IR tables/FTS + triggers work cleanly end-to-end.
                tx.execute(
                    "INSERT INTO world_ir_units (
                        unit_id, book_name, uid, content_sha256, unit_kind,
                        title, compact_text, activation_condition, trigger_intents_text
                     ) VALUES (
                        'AzurLane#101#u00:appearance', 'AzurLane', 101, 'sha-laffey', 'entity_facet',
                        '拉菲·外貌', '白色长发与兔耳发饰', '描写外貌时', '外貌 兔耳发饰'
                     )",
                    [],
                )
                .map_err(|e| map_sqlite_error("insert world_ir_units post v11->v12", e))?;

                let fts_hits: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM world_ir_units_fts WHERE world_ir_units_fts MATCH '\"兔耳发饰\"'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("query world_ir_units_fts after AI trigger", e))?;
                assert_eq!(fts_hits, 1);

                tx.execute(
                    "UPDATE world_ir_units SET compact_text = '银色发带与海军制服' WHERE unit_id = 'AzurLane#101#u00:appearance'",
                    [],
                )
                .map_err(|e| map_sqlite_error("update world_ir_units for AU trigger", e))?;
                let updated_hits: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM world_ir_units_fts WHERE world_ir_units_fts MATCH '\"海军制服\"'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("query world_ir_units_fts after AU trigger", e))?;
                assert_eq!(updated_hits, 1);

                tx.execute(
                    "DELETE FROM world_ir_units WHERE unit_id = 'AzurLane#101#u00:appearance'",
                    [],
                )
                .map_err(|e| map_sqlite_error("delete world_ir_units for AD trigger", e))?;
                let remaining_hits: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM world_ir_units_fts WHERE world_ir_units_fts MATCH '\"海军制服\"'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("query world_ir_units_fts after AD trigger", e))?;
                assert_eq!(remaining_hits, 0);

                let integrity: String = tx
                    .pragma_query_value(None, "integrity_check", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("integrity_check", e))?;
                assert_eq!(integrity, "ok");
                Ok(())
            })
            .expect("verify v11 -> v12 upgrade");
    }

    #[test]
    fn v12_self_heal_rebuilds_fts_unconditionally_purging_ghost_hits_from_emptied_table() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = library_db_path(temp.path());

        {
            let library = SqliteLibrary::open(temp.path()).expect("open fresh v12 db");
            library
                .with_tx(|tx| {
                    tx.execute(
                        "INSERT INTO world_ir_units (
                            unit_id, book_name, uid, content_sha256, unit_kind,
                            title, compact_text, activation_condition, trigger_intents_text
                         ) VALUES (
                            'GhostBook#1#u00:ghost', 'GhostBook', 1, 'sha-ghost', 'entity_facet',
                            '幽灵条目', '会被删除但残留在全文索引里的内容', '触发条件', '幽灵残影'
                         )",
                        [],
                    )
                    .map_err(|e| map_sqlite_error("seed world_ir_units row", e))?;
                    let initial_hits: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM world_ir_units_fts WHERE world_ir_units_fts MATCH '\"幽灵残影\"'",
                            [],
                            |r| r.get(0),
                        )
                        .map_err(|e| map_sqlite_error("verify initial FTS hit", e))?;
                    assert_eq!(initial_hits, 1);
                    Ok(())
                })
                .expect("seed unit row");
        }

        // Simulate missing AD trigger and deletion of the last remaining row, leaving
        // `world_ir_units` empty while `world_ir_units_fts` still holds a ghost entry.
        {
            let conn = Connection::open(&db_path).expect("reopen raw sqlite db");
            conn.execute_batch(
                "DROP TRIGGER trg_world_ir_units_ad;
                 DELETE FROM world_ir_units;",
            )
            .expect("drop delete trigger and empty world_ir_units");

            let unit_count: i64 = conn
                .query_row("SELECT COUNT(*) FROM world_ir_units", [], |r| r.get(0))
                .expect("count world_ir_units");
            assert_eq!(unit_count, 0);

            let ghost_hits: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM world_ir_units_fts WHERE world_ir_units_fts MATCH '\"幽灵残影\"'",
                    [],
                    |r| r.get(0),
                )
                .expect("confirm ghost hit before self-heal");
            assert_eq!(ghost_hits, 1);
        }

        // Re-opening runs `ensure_v12_world_ir_schema`, which must recreate the missing trigger
        // and unconditionally rebuild `world_ir_units_fts` even though `world_ir_units` is empty.
        let healed = SqliteLibrary::open(temp.path()).expect("reopen to run v12 self-heal");
        healed
            .with_tx(|tx| {
                assert!(v12_world_ir_schema_healthy(tx)?);
                let ghost_hits_after: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM world_ir_units_fts WHERE world_ir_units_fts MATCH '\"幽灵残影\"'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("query FTS after self-heal", e))?;
                assert_eq!(
                    ghost_hits_after, 0,
                    "self-heal must rebuild FTS even when world_ir_units is empty"
                );

                tx.execute(
                    "INSERT INTO world_ir_units_fts(world_ir_units_fts) VALUES('integrity-check')",
                    [],
                )
                .map_err(|e| map_sqlite_error("fts5 integrity-check", e))?;

                let integrity: String = tx
                    .pragma_query_value(None, "integrity_check", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("integrity_check", e))?;
                assert_eq!(integrity, "ok");
                Ok(())
            })
            .expect("verify healed FTS index");
    }

    #[test]
    fn upgrades_v12_database_to_v13_preserving_world_ir_and_adding_columns_and_indexes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = library_db_path(temp.path());
        fs::create_dir_all(db_path.parent().expect("db parent")).expect("create db dir");

        {
            let conn = Connection::open(&db_path).expect("open v12 seed db");
            conn.execute_batch(SCHEMA_V1_SQL).expect("apply v1");
            conn.execute_batch(CHAT_MESSAGES_FTS_TRIGGERS_SQL)
                .expect("apply chat FTS triggers");
            conn.execute_batch(WORLD_INFO_AND_CHAT_STATE_V5_DDL)
                .expect("apply v5");
            conn.execute_batch(WORLD_ENTRIES_FTS_TRIGGERS_SQL)
                .expect("apply world FTS triggers");
            conn.execute_batch(CHAT_OUTPUT_SIDE_EFFECTS_V6_DDL)
                .expect("apply v6");
            conn.execute_batch(PRESETS_AND_WORLD_EDGES_V8_DDL)
                .expect("apply v8");
            ensure_v9_schema_in_tx(&conn).expect("apply v9");
            ensure_v10_sync_projection_cache_in_tx(&conn).expect("apply v10");
            // Genuine pre-v13 World IR tables lacking `input_fingerprint`, `requires_runtime_eval`,
            // and the three v13 retrieval indexes.
            conn.execute_batch(
                "CREATE TABLE world_ir_entries (
                     book_name                   TEXT NOT NULL,
                     uid                         INTEGER NOT NULL,
                     content_sha256              TEXT NOT NULL,
                     ir_version                  INTEGER NOT NULL,
                     role_kind                   TEXT NOT NULL,
                     audience                    TEXT NOT NULL,
                     compiler_mode               TEXT NOT NULL,
                     core_card                   TEXT NOT NULL DEFAULT '',
                     disambiguation_hints_json   TEXT NOT NULL DEFAULT '[]',
                     guarded_external_predicate  TEXT,
                     compiled_at_ms              INTEGER NOT NULL,
                     PRIMARY KEY (book_name, uid)
                 );
                 CREATE TABLE world_ir_units (
                     id                      INTEGER PRIMARY KEY AUTOINCREMENT,
                     unit_id                 TEXT NOT NULL UNIQUE,
                     book_name               TEXT NOT NULL,
                     uid                     INTEGER NOT NULL,
                     content_sha256          TEXT NOT NULL,
                     unit_kind               TEXT NOT NULL,
                     facet                   TEXT NOT NULL DEFAULT '',
                     domain_slot             TEXT NOT NULL DEFAULT '',
                     exclusive_group         TEXT NOT NULL DEFAULT '',
                     title                   TEXT NOT NULL DEFAULT '',
                     compact_text            TEXT NOT NULL DEFAULT '',
                     activation_condition    TEXT NOT NULL DEFAULT '',
                     termination_condition   TEXT NOT NULL DEFAULT '',
                     trigger_intents_json    TEXT NOT NULL DEFAULT '[]',
                     trigger_intents_text    TEXT NOT NULL DEFAULT '',
                     byte_start              INTEGER NOT NULL DEFAULT 0,
                     byte_end                INTEGER NOT NULL DEFAULT 0,
                     token_count             INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE INDEX idx_world_ir_units_book_uid ON world_ir_units(book_name, uid);
                 CREATE INDEX idx_world_ir_units_book_domain_slot ON world_ir_units(book_name, domain_slot);
                 CREATE VIRTUAL TABLE world_ir_units_fts USING fts5(
                     title, compact_text, activation_condition, trigger_intents_text,
                     content='world_ir_units', content_rowid='id', tokenize='trigram'
                 );
                 CREATE TABLE world_ir_triples (
                     id          INTEGER PRIMARY KEY AUTOINCREMENT,
                     book_name   TEXT NOT NULL,
                     uid         INTEGER NOT NULL,
                     subject     TEXT NOT NULL,
                     predicate   TEXT NOT NULL,
                     object      TEXT NOT NULL,
                     view_kind   TEXT NOT NULL DEFAULT 'world',
                     unit_id     TEXT NOT NULL DEFAULT '',
                     weight      REAL NOT NULL DEFAULT 1.0
                 );
                 CREATE INDEX idx_world_ir_triples_book_uid ON world_ir_triples(book_name, uid);
                 CREATE INDEX idx_world_ir_triples_book_subject ON world_ir_triples(book_name, subject);
                 CREATE TABLE world_ir_book_manifests (
                     book_name            TEXT PRIMARY KEY,
                     book_revision        INTEGER NOT NULL DEFAULT 1,
                     book_role            TEXT NOT NULL DEFAULT '',
                     domain_summary       TEXT NOT NULL DEFAULT '',
                     skill_slots_json     TEXT NOT NULL DEFAULT '[]',
                     entity_count         INTEGER NOT NULL DEFAULT 0,
                     compiled_entry_count INTEGER NOT NULL DEFAULT 0,
                     updated_at_ms        INTEGER NOT NULL
                 );",
            )
            .expect("create genuine v12 world_ir tables");
            conn.execute_batch(WORLD_IR_UNITS_FTS_TRIGGERS_SQL)
                .expect("create v12 FTS triggers");
            conn.execute_batch(
                "INSERT INTO schema_meta (key, value) VALUES ('schema_version', '12');
                 INSERT INTO world_ir_entries (
                    book_name, uid, content_sha256, ir_version, role_kind, audience,
                    compiler_mode, core_card, disambiguation_hints_json,
                    guarded_external_predicate, compiled_at_ms
                 ) VALUES (
                    'LegacyIR', 42, 'sha-v12', 4, 'declarative_entity', 'foreground',
                    'local_heuristic', 'Legacy Card', '[\"hint\"]', NULL, 123456
                 );
                 INSERT INTO world_ir_units (
                    unit_id, book_name, uid, content_sha256, unit_kind, domain_slot,
                    title, compact_text, activation_condition, trigger_intents_text
                 ) VALUES (
                    'LegacyIR#42#u00', 'LegacyIR', 42, 'sha-v12', 'entity_facet', 'entity:core',
                    'Legacy Title', 'Legacy Compact Text', 'When needed', 'legacy'
                 );
                 INSERT INTO world_ir_triples (
                    book_name, uid, subject, predicate, object, view_kind, unit_id, weight
                 ) VALUES (
                    'LegacyIR', 42, 'Laffey', 'faction', 'EagleUnion', 'world', 'LegacyIR#42#u00', 0.9
                 );
                 PRAGMA user_version = 12;",
            )
            .expect("seed v12 IR rows");
        }

        let library = SqliteLibrary::open(temp.path()).expect("upgrade v12 to current schema");
        assert_eq!(
            library.get_meta("schema_version").expect("schema_version"),
            Some(SCHEMA_VERSION.to_string())
        );

        library
            .with_tx(|tx| {
                let version: i64 = tx
                    .pragma_query_value(None, "user_version", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read user_version", e))?;
                assert_eq!(version, SCHEMA_VERSION);
                assert!(v12_world_ir_schema_healthy(tx)?);
                assert!(v13_world_ir_schema_healthy(tx)?);
                assert!(v14_world_ir_schema_healthy(tx)?);
                assert!(v15_world_ir_schema_healthy(tx)?);

                // Pre-existing v12 rows survive intact with default v13 columns.
                let (fp, entry_eval, core_card): (String, i64, String) = tx
                    .query_row(
                        "SELECT input_fingerprint, requires_runtime_eval, core_card
                         FROM world_ir_entries
                         WHERE book_name = 'LegacyIR' AND uid = 42",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .map_err(|e| map_sqlite_error("read migrated world_ir_entries row", e))?;
                assert_eq!(fp, "");
                assert_eq!(entry_eval, 0);
                assert_eq!(core_card, "Legacy Card");

                let (unit_eval, title): (i64, String) = tx
                    .query_row(
                        "SELECT requires_runtime_eval, title
                         FROM world_ir_units
                         WHERE unit_id = 'LegacyIR#42#u00'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(|e| map_sqlite_error("read migrated world_ir_units row", e))?;
                assert_eq!(unit_eval, 0);
                assert_eq!(title, "Legacy Title");

                // All 3 v13 indexes exist and are chosen by SQLite query plans.
                for (query, expected_index) in [
                    (
                        "EXPLAIN QUERY PLAN
                         SELECT book_name, COUNT(*), COALESCE(MIN(ir_version), 0), COALESCE(MAX(ir_version), 0)
                         FROM world_ir_entries WHERE book_name = 'LegacyIR' GROUP BY book_name",
                        "idx_world_ir_entries_book_ver",
                    ),
                    (
                        "EXPLAIN QUERY PLAN
                         SELECT id FROM world_ir_triples
                         WHERE book_name = 'LegacyIR' AND LOWER(subject) = 'laffey'",
                        "idx_world_ir_triples_book_subject_lower",
                    ),
                    (
                        "EXPLAIN QUERY PLAN
                         SELECT id FROM world_ir_triples
                         WHERE book_name = 'LegacyIR' AND LOWER(object) = 'eagleunion'",
                        "idx_world_ir_triples_book_object_lower",
                    ),
                ] {
                    let mut stmt = tx
                        .prepare(query)
                        .map_err(|e| map_sqlite_error("prepare v13 explain", e))?;
                    let plans: Vec<String> = stmt
                        .query_map([], |r| r.get::<_, String>(3))
                        .map_err(|e| map_sqlite_error("query v13 explain", e))?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|e| map_sqlite_error("read v13 explain", e))?;
                    assert!(
                        plans.iter().any(|detail| detail.contains(expected_index)),
                        "expected `{expected_index}` in query plan, got {plans:?}"
                    );
                }

                // Re-running migration helper on an already upgraded v13 DB is idempotent.
                ensure_v13_world_ir_schema_in_tx(tx)?;

                let integrity: String = tx
                    .pragma_query_value(None, "integrity_check", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("integrity_check", e))?;
                assert_eq!(integrity, "ok");
                Ok(())
            })
            .expect("verify v12 -> v13 migration");

        // Re-opening after dropping one v13 index must self-heal cleanly.
        drop(library);
        {
            let conn = Connection::open(&db_path).expect("reopen raw v13 db");
            conn.execute_batch("DROP INDEX idx_world_ir_triples_book_object_lower;")
                .expect("drop one v13 index");
        }
        let healed = SqliteLibrary::open(temp.path()).expect("reopen and self-heal v13");
        healed
            .with_read(|conn| {
                assert!(v13_world_ir_schema_healthy(conn)?);
                Ok(())
            })
            .expect("verify v13 self-heal");
    }

    #[test]
    fn upgrades_v13_database_to_v14_preserving_world_ir_and_self_healing_semantic_graph() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = library_db_path(temp.path());
        fs::create_dir_all(db_path.parent().expect("db parent")).expect("create db dir");

        {
            let conn = Connection::open(&db_path).expect("open v13 seed db");
            conn.execute_batch(SCHEMA_V1_SQL).expect("apply v1");
            conn.execute_batch(CHAT_MESSAGES_FTS_TRIGGERS_SQL)
                .expect("apply chat FTS triggers");
            conn.execute_batch(WORLD_INFO_AND_CHAT_STATE_V5_DDL)
                .expect("apply v5");
            conn.execute_batch(WORLD_ENTRIES_FTS_TRIGGERS_SQL)
                .expect("apply world FTS triggers");
            conn.execute_batch(CHAT_OUTPUT_SIDE_EFFECTS_V6_DDL)
                .expect("apply v6");
            conn.execute_batch(PRESETS_AND_WORLD_EDGES_V8_DDL)
                .expect("apply v8");
            ensure_v9_schema_in_tx(&conn).expect("apply v9");
            ensure_v10_sync_projection_cache_in_tx(&conn).expect("apply v10");
            ensure_v12_world_ir_schema_in_tx(&conn).expect("apply v12");
            ensure_v13_world_ir_schema_in_tx(&conn).expect("apply v13");
            conn.execute_batch(
                "INSERT INTO schema_meta (key, value) VALUES ('schema_version', '13');
                 INSERT INTO world_ir_entries (
                    book_name, uid, content_sha256, input_fingerprint, ir_version, role_kind, audience,
                    compiler_mode, core_card, disambiguation_hints_json,
                    guarded_external_predicate, requires_runtime_eval, compiled_at_ms
                 ) VALUES (
                    'V13Book', 7, 'sha-v13', 'fp-v13', 9, 'declarative_entity', 'foreground',
                    'local_heuristic', 'V13 Card', '[]', NULL, 0, 555555
                 );
                 PRAGMA user_version = 13;",
            )
            .expect("seed v13 state");
        }

        let library = SqliteLibrary::open(temp.path()).expect("upgrade v13 to current schema");
        assert_eq!(
            library.get_meta("schema_version").expect("schema_version"),
            Some(SCHEMA_VERSION.to_string())
        );

        library
            .with_tx(|tx| {
                let version: i64 = tx
                    .pragma_query_value(None, "user_version", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read user_version", e))?;
                assert_eq!(version, SCHEMA_VERSION);
                assert!(v14_world_ir_schema_healthy(tx)?);
                assert!(v15_world_ir_schema_healthy(tx)?);

                // Pre-existing v13 IR row survives untouched.
                let card: String = tx
                    .query_row(
                        "SELECT core_card FROM world_ir_entries WHERE book_name = 'V13Book' AND uid = 7",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("read preserved v13 row", e))?;
                assert_eq!(card, "V13 Card");

                // v14 semantic graph tables accept writes and enforce index plans.
                tx.execute(
                    "INSERT INTO world_ir_entity_aliases (book_name, uid, canonical_name, alias_raw, alias_norm, alias_source)
                     VALUES ('V13Book', 7, '月蚀仪式', '月蚀仪式', '月蚀仪式', 'comment')",
                    [],
                )
                .map_err(|e| map_sqlite_error("insert v14 alias", e))?;
                tx.execute(
                    "INSERT INTO world_ir_dependencies (
                        source_book, source_uid, source_unit_id, target_book, target_uid,
                        relation, confidence, resolution_source, matched_mention
                     ) VALUES (
                        'V13Book', 7, 'V13Book#7#u00:core', 'V13Book', 8,
                        'triggers', 0.96, 'exact_alias', '月蚀仪式'
                     )",
                    [],
                )
                .map_err(|e| map_sqlite_error("insert v14 dependency", e))?;

                for (query, expected_index) in [
                    (
                        "EXPLAIN QUERY PLAN
                         SELECT book_name, uid FROM world_ir_entity_aliases
                         WHERE alias_norm = '月蚀仪式'",
                        "idx_world_ir_entity_aliases_norm",
                    ),
                    (
                        "EXPLAIN QUERY PLAN
                         SELECT target_book, target_uid FROM world_ir_dependencies
                         WHERE source_book = 'V13Book' AND source_uid = 7
                         ORDER BY confidence DESC, target_book ASC, target_uid ASC
                         LIMIT 10",
                        "idx_world_ir_dependencies_source_unit_scope",
                    ),
                    (
                        "EXPLAIN QUERY PLAN
                         SELECT source_book, source_uid FROM world_ir_dependencies
                         WHERE target_book = 'V13Book' AND target_uid = 8",
                        "idx_world_ir_dependencies_target",
                    ),
                ] {
                    let mut stmt = tx
                        .prepare(query)
                        .map_err(|e| map_sqlite_error("prepare v14 explain", e))?;
                    let plans: Vec<String> = stmt
                        .query_map([], |r| r.get::<_, String>(3))
                        .map_err(|e| map_sqlite_error("query v14 explain", e))?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|e| map_sqlite_error("read v14 explain", e))?;
                    assert!(
                        plans.iter().any(|detail| detail.contains(expected_index)),
                        "expected `{expected_index}` in v14 query plan, got {plans:?}"
                    );
                }

                // Dropping a v14 index must self-heal cleanly on reopen without clearing valid graph state.
                tx.execute(
                    "INSERT INTO world_ir_book_graph_state (
                        book_name, book_revision, graph_generation, graph_fingerprint,
                        scope_books_json, vector_linked_model_profile, completed_at_ms
                     ) VALUES (
                        'V13Book', 1, 1, 'fp-v13-graph',
                        '[\"SiblingBook\",\"V13Book\"]', 'model-a', 1700000000
                     )",
                    [],
                )
                .map_err(|e| map_sqlite_error("insert v14 book graph state", e))?;

                // Idempotent re-run on current schema.
                ensure_v15_world_ir_schema_in_tx(tx)?;
                let integrity: String = tx
                    .pragma_query_value(None, "integrity_check", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("integrity_check", e))?;
                assert_eq!(integrity, "ok");
                Ok(())
            })
            .expect("verify v13 -> current migration");

        // Dropping only a v14 index must self-heal cleanly on reopen while keeping graph state intact.
        drop(library);
        {
            let conn = Connection::open(&db_path).expect("reopen raw v14 db");
            conn.execute_batch("DROP INDEX idx_world_ir_dependencies_source_unit_scope;")
                .expect("drop one v14 index");
        }
        let healed = SqliteLibrary::open(temp.path()).expect("reopen and self-heal v14");
        healed
            .with_read(|conn| {
                assert!(v14_world_ir_schema_healthy(conn)?);
                let (generation, fp, scope, profile, completed): (
                    i64,
                    String,
                    String,
                    String,
                    i64,
                ) = conn
                    .query_row(
                        "SELECT graph_generation, graph_fingerprint, scope_books_json,
                                vector_linked_model_profile, completed_at_ms
                         FROM world_ir_book_graph_state WHERE book_name = 'V13Book'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .map_err(|e| map_sqlite_error("read graph state after index heal", e))?;
                assert_eq!(generation, 1);
                assert_eq!(fp, "fp-v13-graph");
                assert_eq!(scope, r#"["SiblingBook","V13Book"]"#);
                assert_eq!(profile, "model-a");
                assert_eq!(completed, 1_700_000_000);
                Ok(())
            })
            .expect("verify v14 index-only self-heal preserves graph state");

        // Dropping `world_ir_dependencies` while `world_ir_entity_aliases` and
        // `world_ir_book_graph_state` remain must recreate the table AND monotonically invalidate
        // graph state (incrementing `graph_generation`, clearing completion fields, keeping scope).
        drop(healed);
        {
            let conn = Connection::open(&db_path).expect("reopen raw v14 db to drop deps");
            conn.execute_batch("DROP TABLE world_ir_dependencies;")
                .expect("drop world_ir_dependencies");
        }
        let healed_deps = SqliteLibrary::open(temp.path())
            .expect("reopen and self-heal dropped world_ir_dependencies");
        healed_deps
            .with_tx(|tx| {
                assert!(v14_world_ir_schema_healthy(tx)?);
                let (generation, fp, scope, profile, completed): (
                    i64,
                    String,
                    String,
                    String,
                    i64,
                ) = tx
                    .query_row(
                        "SELECT graph_generation, graph_fingerprint, scope_books_json,
                                vector_linked_model_profile, completed_at_ms
                         FROM world_ir_book_graph_state WHERE book_name = 'V13Book'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .map_err(|e| map_sqlite_error("read graph state after deps drop", e))?;
                assert_eq!(
                    generation, 2,
                    "self-heal after missing world_ir_dependencies must increment graph_generation"
                );
                assert!(
                    fp.is_empty(),
                    "graph_fingerprint must be cleared on self-heal"
                );
                assert!(
                    profile.is_empty(),
                    "vector_linked_model_profile must be cleared on self-heal"
                );
                assert_eq!(completed, 0, "completed_at_ms must be cleared on self-heal");
                assert_eq!(
                    scope, r#"["SiblingBook","V13Book"]"#,
                    "scope_books_json must be preserved on self-heal"
                );

                // Re-publish completed state at generation 3 to verify dropping
                // `world_ir_entity_aliases` advances it to generation 4 and marks incomplete.
                tx.execute(
                    "INSERT OR REPLACE INTO world_ir_book_graph_state (
                        book_name, book_revision, graph_generation, graph_fingerprint,
                        scope_books_json, vector_linked_model_profile, completed_at_ms
                     ) VALUES (
                        'V13Book', 2, 3, 'fp-v13-graph-2',
                        '[\"SiblingBook\",\"V13Book\"]', 'model-b', 1700000001
                     )",
                    [],
                )
                .map_err(|e| map_sqlite_error("re-seed graph state", e))?;
                Ok(())
            })
            .expect("verify v14 deps self-heal invalidated graph state monotonically");

        drop(healed_deps);
        {
            let conn = Connection::open(&db_path).expect("reopen raw v14 db to drop aliases");
            conn.execute_batch("DROP TABLE world_ir_entity_aliases;")
                .expect("drop world_ir_entity_aliases");
        }
        let healed_aliases = SqliteLibrary::open(temp.path())
            .expect("reopen and self-heal dropped world_ir_entity_aliases");
        healed_aliases
            .with_read(|conn| {
                assert!(v14_world_ir_schema_healthy(conn)?);
                let (generation, fp, scope, profile, completed): (
                    i64,
                    String,
                    String,
                    String,
                    i64,
                ) = conn
                    .query_row(
                        "SELECT graph_generation, graph_fingerprint, scope_books_json,
                                vector_linked_model_profile, completed_at_ms
                         FROM world_ir_book_graph_state WHERE book_name = 'V13Book'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .map_err(|e| map_sqlite_error("read graph state after aliases drop", e))?;
                assert_eq!(
                    generation, 4,
                    "self-heal after missing world_ir_entity_aliases must increment graph_generation"
                );
                assert!(fp.is_empty());
                assert!(profile.is_empty());
                assert_eq!(completed, 0);
                assert_eq!(scope, r#"["SiblingBook","V13Book"]"#);
                Ok(())
            })
            .expect("verify v14 aliases self-heal invalidated graph state monotonically");

        // Upgrading an early local v14 dev DB missing `graph_generation` & `scope_books_json`
        // adds both columns via ALTER TABLE cleanly without losing existing rows.
        drop(healed_aliases);
        {
            let conn = Connection::open(&db_path).expect("reopen raw v14 db to simulate early v14");
            conn.execute_batch(
                "DROP TABLE world_ir_book_graph_state;
                 CREATE TABLE world_ir_book_graph_state (
                     book_name                   TEXT PRIMARY KEY,
                     book_revision               INTEGER NOT NULL DEFAULT 0,
                     graph_fingerprint           TEXT NOT NULL DEFAULT '',
                     vector_linked_model_profile TEXT NOT NULL DEFAULT '',
                     completed_at_ms             INTEGER NOT NULL DEFAULT 0
                 );
                 INSERT INTO world_ir_book_graph_state (
                     book_name, book_revision, graph_fingerprint,
                     vector_linked_model_profile, completed_at_ms
                 ) VALUES ('LegacyV14Book', 5, 'fp-early-v14', 'model-x', 1700000099);",
            )
            .expect("simulate early local v14 dev DB");
        }
        let upgraded_dev_v14 =
            SqliteLibrary::open(temp.path()).expect("reopen and upgrade early local v14 dev DB");
        upgraded_dev_v14
            .with_read(|conn| {
                assert!(v14_world_ir_schema_healthy(conn)?);
                let (rev, generation, fp, scope, profile, completed): (
                    i64,
                    i64,
                    String,
                    String,
                    String,
                    i64,
                ) = conn
                    .query_row(
                        "SELECT book_revision, graph_generation, graph_fingerprint,
                                scope_books_json, vector_linked_model_profile, completed_at_ms
                         FROM world_ir_book_graph_state WHERE book_name = 'LegacyV14Book'",
                        [],
                        |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                            ))
                        },
                    )
                    .map_err(|e| map_sqlite_error("read upgraded early v14 graph state", e))?;
                assert_eq!(rev, 5);
                assert_eq!(generation, 0);
                assert_eq!(fp, "fp-early-v14");
                assert_eq!(scope, "[]");
                assert_eq!(profile, "model-x");
                assert_eq!(completed, 1_700_000_099);
                Ok(())
            })
            .expect("verify early local v14 dev DB ALTER TABLE upgrade");
    }

    #[test]
    fn upgrades_v14_database_to_v15_and_self_heals_scope_views_dependencies_and_aliases_zero_aba() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = library_db_path(temp.path());
        fs::create_dir_all(db_path.parent().expect("db parent")).expect("create db dir");

        // 1. Seed a genuine v14 database with 3-col PK aliases, v14 dependencies, and completed graph state.
        {
            let conn = Connection::open(&db_path).expect("open v14 seed db");
            conn.execute_batch(SCHEMA_V1_SQL).expect("apply v1");
            conn.execute_batch(CHAT_MESSAGES_FTS_TRIGGERS_SQL)
                .expect("apply chat FTS triggers");
            conn.execute_batch(WORLD_INFO_AND_CHAT_STATE_V5_DDL)
                .expect("apply v5");
            conn.execute_batch(WORLD_ENTRIES_FTS_TRIGGERS_SQL)
                .expect("apply world FTS triggers");
            conn.execute_batch(CHAT_OUTPUT_SIDE_EFFECTS_V6_DDL)
                .expect("apply v6");
            conn.execute_batch(PRESETS_AND_WORLD_EDGES_V8_DDL)
                .expect("apply v8");
            ensure_v9_schema_in_tx(&conn).expect("apply v9");
            ensure_v10_sync_projection_cache_in_tx(&conn).expect("apply v10");
            ensure_v12_world_ir_schema_in_tx(&conn).expect("apply v12");
            ensure_v13_world_ir_schema_in_tx(&conn).expect("apply v13");
            ensure_v14_world_ir_schema_in_tx(&conn).expect("apply v14");
            conn.execute_batch(
                "INSERT INTO schema_meta (key, value) VALUES ('schema_version', '14');
                 INSERT INTO world_ir_entries (
                    book_name, uid, content_sha256, input_fingerprint, ir_version, role_kind, audience,
                    compiler_mode, core_card, disambiguation_hints_json,
                    guarded_external_predicate, requires_runtime_eval, compiled_at_ms
                 ) VALUES (
                    'V14Book', 11, 'sha-v14', 'fp-v14', 10, 'declarative_entity', 'foreground',
                    'local_heuristic', 'V14 Card', '[]', NULL, 0, 1700000100
                 );
                 INSERT INTO world_ir_entity_aliases (
                    book_name, uid, canonical_name, alias_raw, alias_norm, alias_source
                 ) VALUES (
                    'V14Book', 11, '月蚀仪式', '月蚀仪式', '月蚀仪式', 'comment'
                 );
                 INSERT INTO world_ir_dependencies (
                    source_book, source_uid, source_unit_id, target_book, target_uid,
                    relation, confidence, resolution_source, matched_mention
                 ) VALUES (
                    'V14Book', 11, 'V14Book#11#u00:core', 'V14Book', 12,
                    'triggers', 0.93, 'exact_alias', '月蚀仪式'
                 );
                 INSERT INTO world_ir_book_graph_state (
                    book_name, book_revision, graph_generation, graph_fingerprint,
                    scope_books_json, vector_linked_model_profile, completed_at_ms
                 ) VALUES (
                    'V14Book', 4, 1, 'fp-v14-graph',
                    '[\"SiblingBook\",\"V14Book\"]', 'bge-m3', 1700000200
                 );
                 PRAGMA user_version = 14;",
            )
            .expect("seed v14 state");
        }

        // 2. Opening migrates v14 -> latest cleanly.
        let library = SqliteLibrary::open(temp.path()).expect("upgrade v14 to latest");
        assert_eq!(SCHEMA_VERSION, 17);
        assert_eq!(
            library.get_meta("schema_version").expect("schema_version"),
            Some(SCHEMA_VERSION.to_string())
        );

        library
            .with_tx(|tx| {
                let version: i64 = tx
                    .pragma_query_value(None, "user_version", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read user_version", e))?;
                assert_eq!(version, SCHEMA_VERSION);
                assert!(v15_world_ir_schema_healthy(tx)?);
                assert!(entity_aliases_has_v15_primary_key(tx)?);
                assert!(entity_aliases_norm_index_has_v15_columns(tx)?);

                // Pre-existing IR entry survived untouched.
                let card: String = tx
                    .query_row(
                        "SELECT core_card FROM world_ir_entries WHERE book_name = 'V14Book' AND uid = 11",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("read preserved v14 entry", e))?;
                assert_eq!(card, "V14 Card");

                // Migrated alias row has unit_id = '' and 4-column PK allows distinct unit_id on same (book, uid, alias_norm).
                let migrated_unit_id: String = tx
                    .query_row(
                        "SELECT unit_id FROM world_ir_entity_aliases
                         WHERE book_name = 'V14Book' AND uid = 11 AND alias_norm = '月蚀仪式'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("read migrated alias unit_id", e))?;
                assert_eq!(migrated_unit_id, "");

                tx.execute(
                    "INSERT INTO world_ir_entity_aliases (
                        book_name, uid, unit_id, canonical_name, alias_raw, alias_norm, alias_source
                     ) VALUES (
                        'V14Book', 11, 'V14Book#11#u01:ritual', '月蚀仪式', '月蚀仪式', '月蚀仪式', 'unit_title'
                     )",
                    [],
                )
                .map_err(|e| map_sqlite_error("insert second unit_id alias on same uid", e))?;

                // Migrated dependency row received all 5 v15 default columns.
                let (target_unit_id, scope_hash, polarity, act_conf, act_cond): (
                    String,
                    String,
                    String,
                    f64,
                    String,
                ) = tx
                    .query_row(
                        "SELECT target_unit_id, scope_hash, polarity, activation_confidence, activation_condition
                         FROM world_ir_dependencies
                         WHERE source_book = 'V14Book' AND source_uid = 11",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .map_err(|e| map_sqlite_error("read migrated v15 dependency columns", e))?;
                assert_eq!(target_unit_id, "");
                assert_eq!(scope_hash, "");
                assert_eq!(polarity, "positive");
                assert!((act_conf - 0.90).abs() < 1e-6);
                assert_eq!(act_cond, "");

                // v14 -> v15 migration monotonically invalidated book graph state (gen 1 -> 2, preserving scope).
                let (generation, fp, scope, profile, completed): (
                    i64,
                    String,
                    String,
                    String,
                    i64,
                ) = tx
                    .query_row(
                        "SELECT graph_generation, graph_fingerprint, scope_books_json,
                                vector_linked_model_profile, completed_at_ms
                         FROM world_ir_book_graph_state WHERE book_name = 'V14Book'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .map_err(|e| map_sqlite_error("read invalidated graph state after v14->v15", e))?;
                assert_eq!(generation, 2);
                assert!(fp.is_empty());
                assert!(profile.is_empty());
                assert_eq!(completed, 0);
                assert_eq!(scope, r#"["SiblingBook","V14Book"]"#);

                // Re-running ensure_v15_world_ir_schema_in_tx is strictly idempotent (gen stays 2).
                ensure_v15_world_ir_schema_in_tx(tx)?;
                let gen_after_idem: i64 = tx
                    .query_row(
                        "SELECT graph_generation FROM world_ir_book_graph_state WHERE book_name = 'V14Book'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("read graph_generation after idempotent run", e))?;
                assert_eq!(gen_after_idem, 2);

                // Seed completed v15 graph state, scope view, and scoped cross-book edge, then verify EXPLAIN plans.
                tx.execute(
                    "UPDATE world_ir_book_graph_state
                     SET graph_generation = 3,
                         graph_fingerprint = 'fp-v15-ready',
                         vector_linked_model_profile = 'bge-m3',
                         completed_at_ms = 1700000300
                     WHERE book_name = 'V14Book'",
                    [],
                )
                .map_err(|e| map_sqlite_error("seed completed v15 graph state", e))?;
                tx.execute(
                    "INSERT INTO world_ir_book_scope_views (
                        book_name, scope_hash, book_revision, graph_generation, graph_fingerprint,
                        scope_books_json, vector_linked_model_profile, completed_at_ms, last_used_at_ms
                     ) VALUES (
                        'V14Book', 'scope-h1', 4, 1, 'fp-scope-h1',
                        '[\"SiblingBook\",\"V14Book\"]', 'bge-m3', 1700000300, 1700000300
                     )",
                    [],
                )
                .map_err(|e| map_sqlite_error("seed v15 scope view", e))?;
                tx.execute(
                    "INSERT INTO world_ir_dependencies (
                        source_book, source_uid, source_unit_id, target_book, target_uid, target_unit_id,
                        scope_hash, relation, polarity, confidence, activation_confidence, activation_condition,
                        resolution_source, matched_mention
                     ) VALUES (
                        'V14Book', 11, 'V14Book#11#u00:core', 'SiblingBook', 20, 'SiblingBook#20#u00:core',
                        'scope-h1', 'requires', 'positive', 0.95, 0.91, '满月时',
                        'exact_alias', '月光圣契'
                     )",
                    [],
                )
                .map_err(|e| map_sqlite_error("seed v15 scoped cross-book edge", e))?;

                for (query, expected_index) in [
                    (
                        "EXPLAIN QUERY PLAN
                         SELECT book_name, uid, unit_id FROM world_ir_entity_aliases
                         WHERE alias_norm = '月蚀仪式'",
                        "idx_world_ir_entity_aliases_norm",
                    ),
                    (
                        "EXPLAIN QUERY PLAN
                         SELECT target_book, target_uid, target_unit_id FROM world_ir_dependencies
                         WHERE source_book = 'V14Book' AND source_uid = 11 AND scope_hash IN ('', 'scope-h1')
                         ORDER BY confidence DESC, activation_confidence DESC, target_book ASC, target_uid ASC, target_unit_id ASC
                         LIMIT 5",
                        "idx_world_ir_dependencies_source_unit_scope",
                    ),
                    (
                        "EXPLAIN QUERY PLAN
                         SELECT target_book, target_uid FROM world_ir_dependencies
                         WHERE source_book = 'V14Book' AND source_uid = 11
                           AND source_unit_id IN ('', 'V14Book#11#u00:core')
                           AND scope_hash IN ('', 'scope-h1')
                         ORDER BY confidence DESC, activation_confidence DESC, target_book ASC, target_uid ASC, target_unit_id ASC
                         LIMIT 5",
                        "idx_world_ir_dependencies_source_unit_scope",
                    ),
                    (
                        "EXPLAIN QUERY PLAN
                         SELECT scope_hash FROM world_ir_book_scope_views
                         WHERE book_name = 'V14Book'
                         ORDER BY last_used_at_ms ASC, scope_hash ASC
                         LIMIT 1",
                        "idx_world_ir_book_scope_views_lru",
                    ),
                ] {
                    let mut stmt = tx
                        .prepare(query)
                        .map_err(|e| map_sqlite_error("prepare v15 explain", e))?;
                    let plans: Vec<String> = stmt
                        .query_map([], |r| r.get::<_, String>(3))
                        .map_err(|e| map_sqlite_error("query v15 explain", e))?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|e| map_sqlite_error("read v15 explain", e))?;
                    assert!(
                        plans.iter().any(|detail| detail.contains(expected_index)),
                        "expected `{expected_index}` in v15 query plan, got {plans:?}"
                    );
                }

                let integrity: String = tx
                    .pragma_query_value(None, "integrity_check", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("integrity_check", e))?;
                assert_eq!(integrity, "ok");
                Ok(())
            })
            .expect("verify v14 -> v15 upgrade");

        // 3. Index-only drop on v15 self-heals cleanly without invalidating graph state or scope views.
        drop(library);
        {
            let conn = Connection::open(&db_path).expect("reopen raw v15 db to drop indexes");
            conn.execute_batch(
                "DROP INDEX idx_world_ir_dependencies_source_unit_scope;
                 DROP INDEX idx_world_ir_book_scope_views_lru;",
            )
            .expect("drop two v15 indexes");
        }
        let healed_idx = SqliteLibrary::open(temp.path()).expect("self-heal dropped v15 indexes");
        healed_idx
            .with_read(|conn| {
                assert!(v15_world_ir_schema_healthy(conn)?);
                let (gs_gen, gs_fp): (i64, String) = conn
                    .query_row(
                        "SELECT graph_generation, graph_fingerprint FROM world_ir_book_graph_state WHERE book_name = 'V14Book'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(|e| map_sqlite_error("read graph state after v15 index heal", e))?;
                assert_eq!(gs_gen, 3);
                assert_eq!(gs_fp, "fp-v15-ready");
                let (sv_gen, sv_fp): (i64, String) = conn
                    .query_row(
                        "SELECT graph_generation, graph_fingerprint FROM world_ir_book_scope_views
                         WHERE book_name = 'V14Book' AND scope_hash = 'scope-h1'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(|e| map_sqlite_error("read scope view after v15 index heal", e))?;
                assert_eq!(sv_gen, 1);
                assert_eq!(sv_fp, "fp-scope-h1");
                Ok(())
            })
            .expect("verify v15 index-only self-heal preserves state");

        // 4. Dropping `world_ir_book_scope_views` recreates it, purges orphaned scoped cross-book edges
        // (preserving intra-book scope_hash = ''), and monotonically invalidates `world_ir_book_graph_state` (3 -> 4).
        drop(healed_idx);
        {
            let conn = Connection::open(&db_path).expect("reopen raw v15 db to drop scope views");
            conn.execute_batch("DROP TABLE world_ir_book_scope_views;")
                .expect("drop world_ir_book_scope_views");
        }
        let healed_sv =
            SqliteLibrary::open(temp.path()).expect("self-heal dropped world_ir_book_scope_views");
        healed_sv
            .with_tx(|tx| {
                assert!(v15_world_ir_schema_healthy(tx)?);
                let (gs_gen, gs_fp, gs_scope, gs_completed): (i64, String, String, i64) = tx
                    .query_row(
                        "SELECT graph_generation, graph_fingerprint, scope_books_json, completed_at_ms
                         FROM world_ir_book_graph_state WHERE book_name = 'V14Book'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .map_err(|e| map_sqlite_error("read graph state after scope views drop", e))?;
                assert_eq!(gs_gen, 4);
                assert!(gs_fp.is_empty());
                assert_eq!(gs_completed, 0);
                assert_eq!(gs_scope, r#"["SiblingBook","V14Book"]"#);

                let scoped_remaining: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM world_ir_dependencies WHERE scope_hash != ''",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("count orphaned scoped edges", e))?;
                assert_eq!(
                    scoped_remaining, 0,
                    "orphaned scoped cross-book edges must be purged when scope_views table is recreated"
                );
                let intra_remaining: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM world_ir_dependencies WHERE scope_hash = ''",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("count intra edges", e))?;
                assert_eq!(intra_remaining, 1);

                // Re-seed completed graph state (gen 5) and scope view (gen 1) before testing deps drop.
                tx.execute(
                    "UPDATE world_ir_book_graph_state
                     SET graph_generation = 5, graph_fingerprint = 'fp-v15-5', completed_at_ms = 1700000500
                     WHERE book_name = 'V14Book'",
                    [],
                )
                .map_err(|e| map_sqlite_error("reseed graph state gen 5", e))?;
                tx.execute(
                    "INSERT INTO world_ir_book_scope_views (
                        book_name, scope_hash, book_revision, graph_generation, graph_fingerprint,
                        scope_books_json, vector_linked_model_profile, completed_at_ms, last_used_at_ms
                     ) VALUES (
                        'V14Book', 'scope-h1', 4, 1, 'fp-sv-1',
                        '[\"SiblingBook\",\"V14Book\"]', 'bge-m3', 1700000500, 1700000500
                     )",
                    [],
                )
                .map_err(|e| map_sqlite_error("reseed scope view gen 1", e))?;
                Ok(())
            })
            .expect("verify dropped world_ir_book_scope_views self-heal");

        // 5. Dropping `world_ir_dependencies` monotonically invalidates BOTH `world_ir_book_graph_state`
        // (5 -> 6) AND `world_ir_book_scope_views` (1 -> 2), preserving `scope_books_json`.
        drop(healed_sv);
        {
            let conn = Connection::open(&db_path).expect("reopen raw v15 db to drop deps");
            conn.execute_batch("DROP TABLE world_ir_dependencies;")
                .expect("drop world_ir_dependencies");
        }
        let healed_deps =
            SqliteLibrary::open(temp.path()).expect("self-heal dropped world_ir_dependencies");
        healed_deps
            .with_tx(|tx| {
                assert!(v15_world_ir_schema_healthy(tx)?);
                let (gs_gen, gs_fp, gs_completed): (i64, String, i64) = tx
                    .query_row(
                        "SELECT graph_generation, graph_fingerprint, completed_at_ms
                         FROM world_ir_book_graph_state WHERE book_name = 'V14Book'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .map_err(|e| map_sqlite_error("read graph state after v15 deps drop", e))?;
                assert_eq!(gs_gen, 6);
                assert!(gs_fp.is_empty());
                assert_eq!(gs_completed, 0);

                let (sv_gen, sv_fp, sv_scope, sv_profile, sv_completed): (
                    i64,
                    String,
                    String,
                    String,
                    i64,
                ) = tx
                    .query_row(
                        "SELECT graph_generation, graph_fingerprint, scope_books_json,
                                vector_linked_model_profile, completed_at_ms
                         FROM world_ir_book_scope_views
                         WHERE book_name = 'V14Book' AND scope_hash = 'scope-h1'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .map_err(|e| map_sqlite_error("read scope view after v15 deps drop", e))?;
                assert_eq!(sv_gen, 2);
                assert!(sv_fp.is_empty());
                assert!(sv_profile.is_empty());
                assert_eq!(sv_completed, 0);
                assert_eq!(sv_scope, r#"["SiblingBook","V14Book"]"#);

                // Re-seed completed states (graph_state 7, scope_view 3) before testing aliases drop.
                tx.execute(
                    "UPDATE world_ir_book_graph_state
                     SET graph_generation = 7, graph_fingerprint = 'fp-v15-7', completed_at_ms = 1700000700
                     WHERE book_name = 'V14Book'",
                    [],
                )
                .map_err(|e| map_sqlite_error("reseed graph state gen 7", e))?;
                tx.execute(
                    "UPDATE world_ir_book_scope_views
                     SET graph_generation = 3, graph_fingerprint = 'fp-sv-3', completed_at_ms = 1700000700
                     WHERE book_name = 'V14Book' AND scope_hash = 'scope-h1'",
                    [],
                )
                .map_err(|e| map_sqlite_error("reseed scope view gen 3", e))?;
                Ok(())
            })
            .expect("verify dropped world_ir_dependencies self-heal");

        // 6. Dropping `world_ir_entity_aliases` recreates 4-col PK + 4-col index and monotonically
        // invalidates BOTH `world_ir_book_graph_state` (7 -> 8) AND `world_ir_book_scope_views` (3 -> 4).
        drop(healed_deps);
        {
            let conn = Connection::open(&db_path).expect("reopen raw v15 db to drop aliases");
            conn.execute_batch("DROP TABLE world_ir_entity_aliases;")
                .expect("drop world_ir_entity_aliases");
        }
        let healed_aliases =
            SqliteLibrary::open(temp.path()).expect("self-heal dropped world_ir_entity_aliases");
        healed_aliases
            .with_read(|conn| {
                assert!(v15_world_ir_schema_healthy(conn)?);
                assert!(entity_aliases_has_v15_primary_key(conn)?);
                assert!(entity_aliases_norm_index_has_v15_columns(conn)?);
                let (gs_gen, gs_fp, gs_completed): (i64, String, i64) = conn
                    .query_row(
                        "SELECT graph_generation, graph_fingerprint, completed_at_ms
                         FROM world_ir_book_graph_state WHERE book_name = 'V14Book'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .map_err(|e| map_sqlite_error("read graph state after v15 aliases drop", e))?;
                assert_eq!(gs_gen, 8);
                assert!(gs_fp.is_empty());
                assert_eq!(gs_completed, 0);

                let (sv_gen, sv_fp, sv_scope, sv_completed): (i64, String, String, i64) = conn
                    .query_row(
                        "SELECT graph_generation, graph_fingerprint, scope_books_json, completed_at_ms
                         FROM world_ir_book_scope_views
                         WHERE book_name = 'V14Book' AND scope_hash = 'scope-h1'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .map_err(|e| map_sqlite_error("read scope view after v15 aliases drop", e))?;
                assert_eq!(sv_gen, 4);
                assert!(sv_fp.is_empty());
                assert_eq!(sv_completed, 0);
                assert_eq!(sv_scope, r#"["SiblingBook","V14Book"]"#);
                Ok(())
            })
            .expect("verify dropped world_ir_entity_aliases self-heal");
    }

    #[test]
    fn codex_r1_p2_01_v15_scope_views_missing_columns_self_heal_and_reopen_idempotent() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = library_db_path(temp.path());

        // 1. Initialize a genuine v15 database, then simulate a corrupted/partial v15 DB whose
        // `world_ir_book_scope_views` is missing `last_used_at_ms` & `vector_linked_model_profile`
        // and whose `world_ir_book_graph_state` is missing `scope_generation_seq`.
        drop(SqliteLibrary::open(temp.path()).expect("init fresh v15 db"));
        {
            let conn = Connection::open(&db_path).expect("reopen raw v15 db");
            conn.execute_batch(
                "DROP INDEX IF EXISTS idx_world_ir_book_scope_views_lru;
                 DROP TABLE world_ir_book_scope_views;
                 CREATE TABLE world_ir_book_scope_views (
                     book_name         TEXT NOT NULL,
                     scope_hash        TEXT NOT NULL,
                     book_revision     INTEGER NOT NULL DEFAULT 0,
                     graph_generation  INTEGER NOT NULL DEFAULT 0,
                     graph_fingerprint TEXT NOT NULL DEFAULT '',
                     scope_books_json  TEXT NOT NULL DEFAULT '[]',
                     completed_at_ms   INTEGER NOT NULL DEFAULT 0,
                     PRIMARY KEY (book_name, scope_hash)
                 );
                 INSERT INTO world_ir_book_scope_views (
                     book_name, scope_hash, book_revision, graph_generation,
                     graph_fingerprint, scope_books_json, completed_at_ms
                 ) VALUES (
                     'HealBook', 'scope-h1', 4, 5,
                     'fp-stale-view', '[\"HealBook\",\"SiblingA\"]', 1700000500
                 );
                 DROP TABLE world_ir_book_graph_state;
                 CREATE TABLE world_ir_book_graph_state (
                     book_name                   TEXT PRIMARY KEY,
                     book_revision               INTEGER NOT NULL DEFAULT 0,
                     graph_generation            INTEGER NOT NULL DEFAULT 0,
                     graph_fingerprint           TEXT NOT NULL DEFAULT '',
                     scope_books_json            TEXT NOT NULL DEFAULT '[]',
                     vector_linked_model_profile TEXT NOT NULL DEFAULT '',
                     completed_at_ms             INTEGER NOT NULL DEFAULT 0
                 );
                 INSERT INTO world_ir_book_graph_state (
                     book_name, book_revision, graph_generation, graph_fingerprint,
                     scope_books_json, vector_linked_model_profile, completed_at_ms
                 ) VALUES (
                     'HealBook', 4, 3, 'fp-stale-book',
                     '[\"HealBook\",\"SiblingA\"]', 'bge-m3', 1700000500
                 );",
            )
            .expect("simulate v15 DB missing scope_views & scope_generation_seq columns");
            assert!(
                !v15_world_ir_schema_healthy(&conn).expect("check unhealthy"),
                "partial v15 DB missing columns must report unhealthy"
            );
        }

        // 2. First reopen self-heals missing columns, creates LRU index, monotonically invalidates
        // stale rows, and backfills `scope_generation_seq`.
        let healed = SqliteLibrary::open(temp.path()).expect("self-heal partial v15 DB");
        healed
            .with_read(|conn| {
                assert!(v15_world_ir_schema_healthy(conn)?);
                assert!(book_scope_views_has_v15_primary_key(conn)?);
                assert!(sqlite_object_exists(
                    conn,
                    "index",
                    "idx_world_ir_book_scope_views_lru"
                )?);

                let (gs_gen, gs_fp, gs_scope, gs_profile, gs_completed, gs_seq): (
                    i64,
                    String,
                    String,
                    String,
                    i64,
                    i64,
                ) = conn
                    .query_row(
                        "SELECT graph_generation, graph_fingerprint, scope_books_json,
                                vector_linked_model_profile, completed_at_ms, scope_generation_seq
                         FROM world_ir_book_graph_state WHERE book_name = 'HealBook'",
                        [],
                        |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                            ))
                        },
                    )
                    .map_err(|e| map_sqlite_error("read healed graph state", e))?;
                assert_eq!(gs_gen, 4, "book graph state must be invalidated (3 -> 4)");
                assert!(gs_fp.is_empty());
                assert!(gs_profile.is_empty());
                assert_eq!(gs_completed, 0);
                assert_eq!(gs_scope, r#"["HealBook","SiblingA"]"#);
                assert_eq!(
                    gs_seq, 6,
                    "scope_generation_seq must backfill to max(0, 4, 6) == 6"
                );

                let (sv_gen, sv_fp, sv_scope, sv_profile, sv_completed, sv_last_used): (
                    i64,
                    String,
                    String,
                    String,
                    i64,
                    i64,
                ) = conn
                    .query_row(
                        "SELECT graph_generation, graph_fingerprint, scope_books_json,
                                vector_linked_model_profile, completed_at_ms, last_used_at_ms
                         FROM world_ir_book_scope_views
                         WHERE book_name = 'HealBook' AND scope_hash = 'scope-h1'",
                        [],
                        |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                            ))
                        },
                    )
                    .map_err(|e| map_sqlite_error("read healed scope view", e))?;
                assert_eq!(sv_gen, 6, "scope view must be invalidated (5 -> 6)");
                assert!(sv_fp.is_empty());
                assert!(sv_profile.is_empty());
                assert_eq!(sv_completed, 0);
                assert_eq!(sv_last_used, 0);
                assert_eq!(sv_scope, r#"["HealBook","SiblingA"]"#);
                Ok(())
            })
            .expect("verify first self-heal pass");

        // 3. Second reopen is a strictly idempotent no-op (generations do not advance again).
        drop(healed);
        let reopened = SqliteLibrary::open(temp.path()).expect("idempotent second reopen");
        reopened
            .with_read(|conn| {
                assert!(v15_world_ir_schema_healthy(conn)?);
                let (gs_gen, gs_seq): (i64, i64) = conn
                    .query_row(
                        "SELECT graph_generation, scope_generation_seq
                         FROM world_ir_book_graph_state WHERE book_name = 'HealBook'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(|e| map_sqlite_error("read graph state on second reopen", e))?;
                assert_eq!(gs_gen, 4);
                assert_eq!(gs_seq, 6);

                let sv_gen: i64 = conn
                    .query_row(
                        "SELECT graph_generation FROM world_ir_book_scope_views
                         WHERE book_name = 'HealBook' AND scope_hash = 'scope-h1'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("read scope view on second reopen", e))?;
                assert_eq!(sv_gen, 6);
                Ok(())
            })
            .expect("verify second reopen is an idempotent no-op");

        // 4. Corrupt PK on `world_ir_book_scope_views` (missing `scope_hash` from PK) must drop &
        // recreate the table, purge orphaned `scope_hash != ''` dependencies while preserving
        // intra-book `scope_hash = ''`, and monotonically invalidate `world_ir_book_graph_state`.
        drop(reopened);
        {
            let conn = Connection::open(&db_path).expect("reopen raw v15 db for corrupt PK");
            conn.execute_batch(
                "DROP TABLE world_ir_book_scope_views;
                 CREATE TABLE world_ir_book_scope_views (
                     book_name                   TEXT PRIMARY KEY,
                     scope_hash                  TEXT NOT NULL DEFAULT '',
                     book_revision               INTEGER NOT NULL DEFAULT 0,
                     graph_generation            INTEGER NOT NULL DEFAULT 0,
                     graph_fingerprint           TEXT NOT NULL DEFAULT '',
                     scope_books_json            TEXT NOT NULL DEFAULT '[]',
                     vector_linked_model_profile TEXT NOT NULL DEFAULT '',
                     completed_at_ms             INTEGER NOT NULL DEFAULT 0,
                     last_used_at_ms             INTEGER NOT NULL DEFAULT 0
                 );
                 INSERT INTO world_ir_dependencies (
                     source_book, source_uid, source_unit_id, target_book, target_uid, target_unit_id,
                     scope_hash, relation, polarity, confidence, activation_confidence, activation_condition,
                     resolution_source, matched_mention
                 ) VALUES
                     ('HealBook', 1, '', 'HealBook', 2, '', '', 'requires', 'positive', 0.9, 0.9, '', 'exact_alias', 'intra'),
                     ('HealBook', 1, '', 'SiblingA', 3, '', 'orphan-scope', 'references', 'positive', 0.8, 0.9, '', 'exact_alias', 'cross');",
            )
            .expect("corrupt world_ir_book_scope_views PK");
            assert!(
                !v15_world_ir_schema_healthy(&conn).expect("check corrupt PK unhealthy"),
                "corrupt world_ir_book_scope_views PK must report unhealthy"
            );
        }

        let healed_pk = SqliteLibrary::open(temp.path()).expect("self-heal corrupt scope_views PK");
        healed_pk
            .with_read(|conn| {
                assert!(v15_world_ir_schema_healthy(conn)?);
                assert!(book_scope_views_has_v15_primary_key(conn)?);

                let (gs_gen, gs_seq): (i64, i64) = conn
                    .query_row(
                        "SELECT graph_generation, scope_generation_seq
                         FROM world_ir_book_graph_state WHERE book_name = 'HealBook'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(|e| map_sqlite_error("read graph state after PK heal", e))?;
                assert_eq!(
                    gs_gen, 5,
                    "corrupt PK rebuild must invalidate book graph state (4 -> 5)"
                );
                assert!(
                    gs_seq >= 6,
                    "scope_generation_seq must remain monotonic >= 6"
                );

                let intra_count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM world_ir_dependencies WHERE scope_hash = ''",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("count preserved intra edges", e))?;
                assert_eq!(
                    intra_count, 1,
                    "intra-book scope_hash='' edge must be preserved"
                );

                let orphan_cross_count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM world_ir_dependencies WHERE scope_hash != ''",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("count purged orphan cross edges", e))?;
                assert_eq!(
                    orphan_cross_count, 0,
                    "orphaned scoped cross-book edges must be purged"
                );
                Ok(())
            })
            .expect("verify corrupt PK self-heal");

        // Reopen again -> strictly idempotent.
        drop(healed_pk);
        let final_open = SqliteLibrary::open(temp.path()).expect("final idempotent reopen");
        final_open
            .with_read(|conn| {
                assert!(v15_world_ir_schema_healthy(conn)?);
                let gs_gen: i64 = conn
                    .query_row(
                        "SELECT graph_generation FROM world_ir_book_graph_state WHERE book_name = 'HealBook'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("read final graph_generation", e))?;
                assert_eq!(gs_gen, 5);
                Ok(())
            })
            .expect("verify final reopen idempotent");
    }

    #[test]
    fn v15_to_v16_migration_adds_and_backfills_mcp_headers_updated_at_ms() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = library_db_path(temp.path());
        std::fs::create_dir_all(db_path.parent().expect("db parent")).expect("mkdir");

        // 1. Construct an authentic v15 database whose `mcp_servers` table lacks `headers_updated_at_ms`.
        {
            let conn = Connection::open(&db_path).expect("open raw v15 db");
            conn.execute_batch(SCHEMA_V1_SQL).expect("apply v1");
            conn.execute_batch(CHAT_MESSAGES_FTS_TRIGGERS_SQL)
                .expect("apply chat FTS triggers");
            conn.execute_batch(WORLD_INFO_AND_CHAT_STATE_V5_DDL)
                .expect("apply v5");
            conn.execute_batch(WORLD_ENTRIES_FTS_TRIGGERS_SQL)
                .expect("apply world FTS triggers");
            conn.execute_batch(CHAT_OUTPUT_SIDE_EFFECTS_V6_DDL)
                .expect("apply v6");
            conn.execute_batch(PRESETS_AND_WORLD_EDGES_V8_DDL)
                .expect("apply v8");
            ensure_v9_schema_in_tx(&conn).expect("apply v9");
            ensure_v10_sync_projection_cache_in_tx(&conn).expect("apply v10");
            ensure_v12_world_ir_schema_in_tx(&conn).expect("apply v12");
            ensure_v13_world_ir_schema_in_tx(&conn).expect("apply v13");
            ensure_v15_world_ir_schema_in_tx(&conn).expect("apply v15");
            conn.execute_batch(
                "DROP TABLE mcp_servers;
                 CREATE TABLE mcp_servers (
                     id TEXT PRIMARY KEY,
                     raw_json TEXT NOT NULL,
                     catalog_json TEXT,
                     updated_at_ms INTEGER NOT NULL
                 );
                 INSERT INTO schema_meta (key, value) VALUES ('schema_version', '15');
                 INSERT INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms) VALUES
                     ('srv-with-headers', '{\"schemaVersion\":1,\"id\":\"srv-with-headers\",\"endpoint\":\"https://a.example/mcp\",\"headers\":{\"Authorization\":\"Bearer tok\"}}', NULL, 1700000111000),
                     ('srv-empty-headers', '{\"schemaVersion\":1,\"id\":\"srv-empty-headers\",\"endpoint\":\"https://b.example/mcp\",\"headers\":{}}', NULL, 1700000222000),
                     ('srv-no-headers-key', '{\"schemaVersion\":1,\"id\":\"srv-no-headers-key\",\"endpoint\":\"https://c.example/mcp\"}', NULL, 1700000333000);
                 PRAGMA user_version = 15;",
            )
            .expect("seed v15 mcp_servers rows");
            assert!(
                !table_has_column(&conn, "mcp_servers", "headers_updated_at_ms")
                    .expect("inspect pre-migration column")
            );
        }

        // 2. Opening migrates v15 -> v16 and backfills `headers_updated_at_ms` selectively.
        let library = SqliteLibrary::open(temp.path()).expect("migrate v15 to v16");
        assert_eq!(
            library.get_meta("schema_version").expect("schema_version"),
            Some(SCHEMA_VERSION.to_string())
        );

        library
            .with_tx(|tx| {
                let version: i64 = tx
                    .pragma_query_value(None, "user_version", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read user_version", e))?;
                assert_eq!(version, SCHEMA_VERSION);
                assert!(v16_mcp_headers_clock_healthy(tx)?);

                let read_clocks = |id: &str| -> Result<(i64, i64), DomainError> {
                    tx.query_row(
                        "SELECT updated_at_ms, headers_updated_at_ms FROM mcp_servers WHERE id = ?1",
                        [id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(|e| map_sqlite_error("read migrated mcp clocks", e))
                };

                assert_eq!(
                    read_clocks("srv-with-headers")?,
                    (1_700_000_111_000, 1_700_000_111_000),
                    "non-empty headers row must backfill headers_updated_at_ms = updated_at_ms"
                );
                assert_eq!(
                    read_clocks("srv-empty-headers")?,
                    (1_700_000_222_000, 0),
                    "empty headers row must leave headers_updated_at_ms = 0"
                );
                assert_eq!(
                    read_clocks("srv-no-headers-key")?,
                    (1_700_000_333_000, 0),
                    "missing headers key row must leave headers_updated_at_ms = 0"
                );

                // Re-running ensure_v16_mcp_headers_clock_in_tx is strictly idempotent.
                tx.execute(
                    "UPDATE mcp_servers SET headers_updated_at_ms = 1700000999000 WHERE id = 'srv-with-headers'",
                    [],
                )
                .map_err(|e| map_sqlite_error("advance headers_updated_at_ms", e))?;
                ensure_v16_mcp_headers_clock_in_tx(tx)?;
                assert_eq!(
                    read_clocks("srv-with-headers")?,
                    (1_700_000_111_000, 1_700_000_999_000),
                    "idempotent migration check must preserve already-backfilled clock"
                );
                Ok(())
            })
            .expect("verify v15 -> v16 migration");
    }

    #[test]
    fn v16_to_v17_migration_prunes_bloated_dependencies_rebuilds_lean_indexes_and_compacts() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = library_db_path(temp.path());
        std::fs::create_dir_all(db_path.parent().expect("db parent")).expect("mkdir");

        // 1. Construct an authentic v16 database with all 3 wide legacy source* indexes and
        //    60 bloated edges on one source unit (20 high-confidence + 40 ambiguous 0.60),
        //    plus a second group with 5 negative/suppression + 35 high-confidence edges.
        {
            let conn = Connection::open(&db_path).expect("open raw v16 db");
            conn.execute_batch(SCHEMA_V1_SQL).expect("apply v1");
            conn.execute_batch(CHAT_MESSAGES_FTS_TRIGGERS_SQL)
                .expect("apply chat FTS triggers");
            conn.execute_batch(WORLD_INFO_AND_CHAT_STATE_V5_DDL)
                .expect("apply v5");
            conn.execute_batch(WORLD_ENTRIES_FTS_TRIGGERS_SQL)
                .expect("apply world FTS triggers");
            conn.execute_batch(CHAT_OUTPUT_SIDE_EFFECTS_V6_DDL)
                .expect("apply v6");
            conn.execute_batch(PRESETS_AND_WORLD_EDGES_V8_DDL)
                .expect("apply v8");
            ensure_v9_schema_in_tx(&conn).expect("apply v9");
            ensure_v10_sync_projection_cache_in_tx(&conn).expect("apply v10");
            ensure_v12_world_ir_schema_in_tx(&conn).expect("apply v12");
            ensure_v13_world_ir_schema_in_tx(&conn).expect("apply v13");
            ensure_v15_world_ir_schema_in_tx(&conn).expect("apply v15");
            ensure_v16_mcp_headers_clock_in_tx(&conn).expect("apply v16");

            // Recreate exact v16 wide indexes on `world_ir_dependencies`.
            conn.execute_batch(
                "DROP INDEX IF EXISTS idx_world_ir_dependencies_source;
                 DROP INDEX IF EXISTS idx_world_ir_dependencies_source_scope;
                 DROP INDEX IF EXISTS idx_world_ir_dependencies_source_unit_scope;
                 CREATE INDEX idx_world_ir_dependencies_source
                     ON world_ir_dependencies(source_book, source_uid, confidence DESC, target_book ASC, target_uid ASC);
                 CREATE INDEX idx_world_ir_dependencies_source_scope
                     ON world_ir_dependencies(source_book, source_uid, scope_hash, confidence DESC, target_book ASC, target_uid ASC, target_unit_id ASC);
                 CREATE INDEX idx_world_ir_dependencies_source_unit_scope
                     ON world_ir_dependencies(source_book, source_uid, source_unit_id, scope_hash, confidence DESC, target_book ASC, target_uid ASC);
                 INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('schema_version', '16');
                 PRAGMA user_version = 16;",
            )
            .expect("seed v16 wide dependency indexes");

            // Group A: 20 high-confidence (>= 0.72) + 40 ambiguous (0.60) edges on one unit.
            for idx in 0..20_i64 {
                conn.execute(
                    "INSERT INTO world_ir_dependencies (
                        source_book, source_uid, source_unit_id, target_book, target_uid, target_unit_id,
                        scope_hash, relation, polarity, confidence, activation_confidence, activation_condition,
                        resolution_source, matched_mention
                     ) VALUES (
                        'BookA', 1, 'BookA#1#u00', 'TargetBook', ?1, ?2,
                        'scope-1', 'references', 'positive', ?3, 0.90, '',
                        'exact_alias', 'high-mention'
                     )",
                    params![
                        100 + idx,
                        format!("TargetBook#{}#u00", 100 + idx),
                        0.95 - (idx as f64) * 0.01,
                    ],
                )
                .expect("insert high-conf edge");
            }
            for idx in 0..40_i64 {
                conn.execute(
                    "INSERT INTO world_ir_dependencies (
                        source_book, source_uid, source_unit_id, target_book, target_uid, target_unit_id,
                        scope_hash, relation, polarity, confidence, activation_confidence, activation_condition,
                        resolution_source, matched_mention
                     ) VALUES (
                        'BookA', 1, 'BookA#1#u00', 'TargetBook', ?1, ?2,
                        'scope-1', 'references', 'positive', 0.60, 0.85, '',
                        'fuzzy_alias', 'ambig-mention'
                     )",
                    params![200 + idx, format!("TargetBook#{}#u00", 200 + idx)],
                )
                .expect("insert ambiguous edge");
            }

            // Group B: 5 negative/suppression edges + 35 high-confidence edges -> total capped at 32
            //          with all 5 negative edges preserved first.
            for idx in 0..5_i64 {
                conn.execute(
                    "INSERT INTO world_ir_dependencies (
                        source_book, source_uid, source_unit_id, target_book, target_uid, target_unit_id,
                        scope_hash, relation, polarity, confidence, activation_confidence, activation_condition,
                        resolution_source, matched_mention
                     ) VALUES (
                        'BookA', 2, 'BookA#2#u00', 'TargetBook', ?1, ?2,
                        '', 'suppresses', 'negative', 0.50, 0.90, '',
                        'exact_alias', 'neg-mention'
                     )",
                    params![300 + idx, format!("TargetBook#{}#u00", 300 + idx)],
                )
                .expect("insert negative edge");
            }
            for idx in 0..35_i64 {
                conn.execute(
                    "INSERT INTO world_ir_dependencies (
                        source_book, source_uid, source_unit_id, target_book, target_uid, target_unit_id,
                        scope_hash, relation, polarity, confidence, activation_confidence, activation_condition,
                        resolution_source, matched_mention
                     ) VALUES (
                        'BookA', 2, 'BookA#2#u00', 'TargetBook', ?1, ?2,
                        '', 'references', 'positive', 0.90, 0.90, '',
                        'exact_alias', 'high-b-mention'
                     )",
                    params![400 + idx, format!("TargetBook#{}#u00", 400 + idx)],
                )
                .expect("insert group B high-conf edge");
            }

            // Group C: 1 Tier-0 positive `supersedes` edge (confidence 0.60) + 20 Tier-2 high-conf
            //          edges + 40 Tier-3 ambiguous edges -> `supersedes` preserved as Tier 0 and
            //          must NOT consume the 8-edge ambiguous quota (total = 1 + 20 + 8 = 29).
            conn.execute(
                "INSERT INTO world_ir_dependencies (
                    source_book, source_uid, source_unit_id, target_book, target_uid, target_unit_id,
                    scope_hash, relation, polarity, confidence, activation_confidence, activation_condition,
                    resolution_source, matched_mention
                 ) VALUES (
                    'BookA', 3, 'BookA#3#u00', 'TargetBook', 600, 'TargetBook#600#u00',
                    'scope-1', 'supersedes', 'positive', 0.60, 0.90, '',
                    'exact_alias', 'supersedes-mention'
                 )",
                [],
            )
            .expect("insert group C supersedes edge");
            for idx in 0..20_i64 {
                conn.execute(
                    "INSERT INTO world_ir_dependencies (
                        source_book, source_uid, source_unit_id, target_book, target_uid, target_unit_id,
                        scope_hash, relation, polarity, confidence, activation_confidence, activation_condition,
                        resolution_source, matched_mention
                     ) VALUES (
                        'BookA', 3, 'BookA#3#u00', 'TargetBook', ?1, ?2,
                        'scope-1', 'references', 'positive', ?3, 0.90, '',
                        'exact_alias', 'group-c-high'
                     )",
                    params![
                        610 + idx,
                        format!("TargetBook#{}#u00", 610 + idx),
                        0.95 - (idx as f64) * 0.01,
                    ],
                )
                .expect("insert group C high-conf edge");
            }
            for idx in 0..40_i64 {
                conn.execute(
                    "INSERT INTO world_ir_dependencies (
                        source_book, source_uid, source_unit_id, target_book, target_uid, target_unit_id,
                        scope_hash, relation, polarity, confidence, activation_confidence, activation_condition,
                        resolution_source, matched_mention
                     ) VALUES (
                        'BookA', 3, 'BookA#3#u00', 'TargetBook', ?1, ?2,
                        'scope-1', 'references', 'positive', 0.60, 0.85, '',
                        'fuzzy_alias', 'group-c-ambig'
                     )",
                    params![700 + idx, format!("TargetBook#{}#u00", 700 + idx)],
                )
                .expect("insert group C ambiguous edge");
            }

            // Group D: 32 Tier-1 `uncertain` (0.96 / 0.58) + 1 Tier-0 `negated` (0.60 / 0.05) ->
            //          Tier-0 `negated` MUST beat Tier-1 `uncertain`, keeping total capped at 32.
            for idx in 0..32_i64 {
                conn.execute(
                    "INSERT INTO world_ir_dependencies (
                        source_book, source_uid, source_unit_id, target_book, target_uid, target_unit_id,
                        scope_hash, relation, polarity, confidence, activation_confidence, activation_condition,
                        resolution_source, matched_mention
                     ) VALUES (
                        'BookA', 4, 'BookA#4#u00', 'TargetBook', ?1, ?2,
                        'scope-1', 'references', 'uncertain', 0.96, 0.58, '',
                        'exact_alias', 'group-d-uncertain'
                     )",
                    params![800 + idx, format!("TargetBook#{}#u00", 800 + idx)],
                )
                .expect("insert group D uncertain edge");
            }
            conn.execute(
                "INSERT INTO world_ir_dependencies (
                    source_book, source_uid, source_unit_id, target_book, target_uid, target_unit_id,
                    scope_hash, relation, polarity, confidence, activation_confidence, activation_condition,
                    resolution_source, matched_mention
                 ) VALUES (
                    'BookA', 4, 'BookA#4#u00', 'TargetBook', 999, 'TargetBook#999#u00',
                    'scope-1', 'references', 'negated', 0.60, 0.05, '',
                    'exact_alias', 'group-d-negated'
                 )",
                [],
            )
            .expect("insert group D negated edge");

            assert!(
                !v17_world_ir_dependency_indexes_healthy(&conn).expect("check v16 unhealthy"),
                "v16 DB with wide indexes must report unhealthy for v17"
            );
        }

        // 2. Opening migrates v16 -> v17, prunes excess rows, rebuilds lean indexes, and triggers compaction.
        let stages = std::sync::Mutex::new(Vec::<String>::new());
        let library = SqliteLibrary::open_with_progress(temp.path(), &|stage| {
            stages.lock().unwrap().push(stage.to_string());
        })
        .expect("migrate v16 to v17");

        let recorded_stages = stages.lock().unwrap().clone();
        assert_eq!(
            recorded_stages,
            vec!["migrating_schema", "migrating_compact"],
            "v16 -> v17 migration with pruned rows & dropped indexes must trigger compaction"
        );
        assert_eq!(
            library.get_meta("schema_version").expect("schema_version"),
            Some(SCHEMA_VERSION.to_string())
        );

        library
            .with_read(|conn| {
                let version: i64 = conn
                    .pragma_query_value(None, "user_version", |r| r.get(0))
                    .map_err(|e| map_sqlite_error("read user_version", e))?;
                assert_eq!(version, 17);
                assert!(v15_world_ir_schema_healthy(conn)?);
                assert!(v17_world_ir_dependency_indexes_healthy(conn)?);

                // Legacy wide indexes must be gone; lean indexes must have exact expected columns.
                assert!(!sqlite_object_exists(
                    conn,
                    "index",
                    "idx_world_ir_dependencies_source"
                )?);
                assert!(!sqlite_object_exists(
                    conn,
                    "index",
                    "idx_world_ir_dependencies_source_scope"
                )?);
                assert_eq!(
                    index_columns(conn, "idx_world_ir_dependencies_source_unit_scope")?,
                    vec!["source_book", "source_uid", "source_unit_id", "scope_hash"]
                );
                assert_eq!(
                    index_columns(conn, "idx_world_ir_dependencies_target")?,
                    vec!["target_book", "target_uid"]
                );

                // Group A: 20 high-conf preserved + 8 ambiguous kept = 28 total.
                let (group_a_total, group_a_high, group_a_ambig): (i64, i64, i64) = conn
                    .query_row(
                        "SELECT COUNT(*),
                                COALESCE(SUM(CASE WHEN confidence >= 0.72 THEN 1 ELSE 0 END), 0),
                                COALESCE(SUM(CASE WHEN polarity = 'positive' AND confidence < 0.72 THEN 1 ELSE 0 END), 0)
                         FROM world_ir_dependencies
                         WHERE source_book = 'BookA' AND source_uid = 1 AND source_unit_id = 'BookA#1#u00' AND scope_hash = 'scope-1'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .map_err(|e| map_sqlite_error("count group A edges", e))?;
                assert_eq!(group_a_high, 20, "all 20 high-conf edges must survive");
                assert_eq!(group_a_ambig, 8, "ambiguous edges must be capped at 8");
                assert_eq!(group_a_total, 28, "group A total must be 28 <= 32");

                // Group B: all 5 negative edges preserved + top 27 high-conf = 32 total.
                let (group_b_total, group_b_neg, group_b_pos): (i64, i64, i64) = conn
                    .query_row(
                        "SELECT COUNT(*),
                                COALESCE(SUM(CASE WHEN polarity != 'positive' THEN 1 ELSE 0 END), 0),
                                COALESCE(SUM(CASE WHEN polarity = 'positive' THEN 1 ELSE 0 END), 0)
                         FROM world_ir_dependencies
                         WHERE source_book = 'BookA' AND source_uid = 2 AND source_unit_id = 'BookA#2#u00' AND scope_hash = ''",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .map_err(|e| map_sqlite_error("count group B edges", e))?;
                assert_eq!(group_b_neg, 5, "all 5 negative edges must be prioritized");
                assert_eq!(group_b_pos, 27);
                assert_eq!(group_b_total, 32, "group B total must be capped at 32");

                // Group C: Tier-0 positive `supersedes` (0.60) is preserved and does NOT consume
                // the 8-edge ambiguous quota -> 1 supersedes + 20 high-conf + 8 ambiguous = 29.
                let (group_c_total, group_c_supersedes, group_c_high, group_c_ambig): (
                    i64,
                    i64,
                    i64,
                    i64,
                ) = conn
                    .query_row(
                        "SELECT COUNT(*),
                                COALESCE(SUM(CASE WHEN polarity = 'positive' AND relation = 'supersedes' THEN 1 ELSE 0 END), 0),
                                COALESCE(SUM(CASE WHEN polarity = 'positive' AND relation != 'supersedes' AND confidence >= 0.72 THEN 1 ELSE 0 END), 0),
                                COALESCE(SUM(CASE WHEN polarity = 'positive' AND relation != 'supersedes' AND confidence < 0.72 THEN 1 ELSE 0 END), 0)
                         FROM world_ir_dependencies
                         WHERE source_book = 'BookA' AND source_uid = 3 AND source_unit_id = 'BookA#3#u00' AND scope_hash = 'scope-1'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .map_err(|e| map_sqlite_error("count group C edges", e))?;
                assert_eq!(
                    group_c_supersedes, 1,
                    "positive supersedes edge must be preserved in Tier 0"
                );
                assert_eq!(group_c_high, 20, "all 20 high-conf edges must survive");
                assert_eq!(
                    group_c_ambig, 8,
                    "supersedes edge must NOT consume the 8-edge ambiguous quota"
                );
                assert_eq!(group_c_total, 29, "group C total must be 29");

                // Group D: Tier-0 `negated` (0.60 / 0.05) MUST beat Tier-1 `uncertain` (0.96 / 0.58)
                // while total remains capped at 32 (1 negated + 31 uncertain).
                let (group_d_total, group_d_negated, group_d_uncertain): (i64, i64, i64) = conn
                    .query_row(
                        "SELECT COUNT(*),
                                COALESCE(SUM(CASE WHEN polarity = 'negated' THEN 1 ELSE 0 END), 0),
                                COALESCE(SUM(CASE WHEN polarity = 'uncertain' THEN 1 ELSE 0 END), 0)
                         FROM world_ir_dependencies
                         WHERE source_book = 'BookA' AND source_uid = 4 AND source_unit_id = 'BookA#4#u00' AND scope_hash = 'scope-1'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .map_err(|e| map_sqlite_error("count group D edges", e))?;
                assert_eq!(
                    group_d_negated, 1,
                    "Tier-0 negated edge must NEVER be displaced by Tier-1 uncertain edges"
                );
                assert_eq!(group_d_uncertain, 31, "31 uncertain edges remain");
                assert_eq!(group_d_total, 32, "group D total must stay capped at 32");

                // 3. EXPLAIN QUERY PLAN for ALL 4 query shapes must use index SEARCH with ZERO full-table SCAN.
                for (label, query, expected_index) in [
                    (
                        "source_book only",
                        "EXPLAIN QUERY PLAN
                         SELECT target_book, target_uid FROM world_ir_dependencies
                         WHERE source_book = 'BookA'",
                        "idx_world_ir_dependencies_source_unit_scope",
                    ),
                    (
                        "source_book + source_uid IN",
                        "EXPLAIN QUERY PLAN
                         SELECT target_book, target_uid FROM world_ir_dependencies
                         WHERE source_book = 'BookA' AND source_uid IN (1, 2)
                         ORDER BY confidence DESC, target_book ASC, target_uid ASC
                         LIMIT 10",
                        "idx_world_ir_dependencies_source_unit_scope",
                    ),
                    (
                        "source_book + source_uid + source_unit_id IN + scope_hash IN",
                        "EXPLAIN QUERY PLAN
                         SELECT target_book, target_uid FROM world_ir_dependencies
                         WHERE source_book = 'BookA'
                           AND source_uid = 1
                           AND source_unit_id IN ('', 'BookA#1#u00')
                           AND scope_hash IN ('', 'scope-1')
                         ORDER BY confidence DESC, activation_confidence DESC, target_book ASC, target_uid ASC
                         LIMIT 10",
                        "idx_world_ir_dependencies_source_unit_scope",
                    ),
                    (
                        "target_book",
                        "EXPLAIN QUERY PLAN
                         SELECT source_book, source_uid FROM world_ir_dependencies
                         WHERE target_book = 'TargetBook'",
                        "idx_world_ir_dependencies_target",
                    ),
                ] {
                    let mut stmt = conn
                        .prepare(query)
                        .map_err(|e| map_sqlite_error(&format!("prepare explain {label}"), e))?;
                    let plans: Vec<String> = stmt
                        .query_map([], |r| r.get::<_, String>(3))
                        .map_err(|e| map_sqlite_error(&format!("query explain {label}"), e))?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|e| map_sqlite_error(&format!("read explain {label}"), e))?;
                    assert!(
                        plans.iter().any(|detail| {
                            detail.starts_with("SEARCH world_ir_dependencies")
                                && detail.contains(expected_index)
                        }),
                        "query `{label}` must SEARCH using `{expected_index}`, got {plans:?}"
                    );
                    assert!(
                        !plans
                            .iter()
                            .any(|detail| detail.starts_with("SCAN world_ir_dependencies")),
                        "query `{label}` must not full-scan world_ir_dependencies, got {plans:?}"
                    );
                }

                Ok(())
            })
            .expect("verify v16 -> v17 migration and query plans");

        // 4. Steady-state v17 self-heal drops re-introduced legacy index WITHOUT pruning rows.
        drop(library);
        {
            let conn = Connection::open(&db_path).expect("reopen raw v17 db");
            conn.execute_batch(
                "CREATE INDEX idx_world_ir_dependencies_source
                     ON world_ir_dependencies(source_book, source_uid, confidence DESC);",
            )
            .expect("inject legacy index on v17 db");
            for idx in 0..15_i64 {
                conn.execute(
                    "INSERT INTO world_ir_dependencies (
                        source_book, source_uid, source_unit_id, target_book, target_uid, target_unit_id,
                        scope_hash, relation, polarity, confidence, activation_confidence, activation_condition,
                        resolution_source, matched_mention
                     ) VALUES (
                        'BookSelfHeal', 9, 'BookSelfHeal#9#u00', 'TargetBook', ?1, '',
                        '', 'references', 'positive', 0.60, 0.80, '',
                        'fuzzy_alias', 'self-heal-ambig'
                     )",
                    [500 + idx],
                )
                .expect("insert 15 ambiguous rows on v17");
            }
        }
        let healed = SqliteLibrary::open(temp.path()).expect("self-heal v17 indexes");
        healed
            .with_read(|conn| {
                assert!(v17_world_ir_dependency_indexes_healthy(conn)?);
                let count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM world_ir_dependencies WHERE source_book = 'BookSelfHeal'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("count BookSelfHeal rows", e))?;
                assert_eq!(
                    count, 15,
                    "steady-state v17 self-heal must NOT prune existing rows"
                );
                Ok(())
            })
            .expect("verify steady-state v17 self-heal");
    }
}
