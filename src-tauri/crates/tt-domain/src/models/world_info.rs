use std::ffi::OsStr;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::models::filename::sanitize_filename;

pub mod codec;
pub mod compiler;
pub mod distill;
pub mod graph;
pub mod inject;
pub mod matcher;

pub use graph::{
    WorldEdge, WorldEntryKeyRef, build_book_graph_edges, build_book_mention_edges_for_sources,
};

pub const WORLD_INFO_EXTENSION: &str = "json";

pub const MATCH_SOURCE_PERSONA_DESC: u32 = 1 << 0;
pub const MATCH_SOURCE_CHAR_DESC: u32 = 1 << 1;
pub const MATCH_SOURCE_CHAR_PERSONALITY: u32 = 1 << 2;
pub const MATCH_SOURCE_CHAR_DEPTH_PROMPT: u32 = 1 << 3;
pub const MATCH_SOURCE_SCENARIO: u32 = 1 << 4;
pub const MATCH_SOURCE_CREATOR_NOTES: u32 = 1 << 5;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorldEntryL1Source {
    #[default]
    Auto,
    Manual,
    Llm,
}

impl WorldEntryL1Source {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
            Self::Llm => "llm",
        }
    }

    pub fn parse_str(value: &str) -> Self {
        match value {
            "manual" => Self::Manual,
            "llm" => Self::Llm,
            _ => Self::Auto,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i32)]
pub enum SelectiveLogic {
    #[default]
    AndAny = 0,
    NotAll = 1,
    NotAny = 2,
    AndAll = 3,
}

impl SelectiveLogic {
    pub const fn from_i32(value: i32) -> Self {
        match value {
            1 => Self::NotAll,
            2 => Self::NotAny,
            3 => Self::AndAll,
            _ => Self::AndAny,
        }
    }

    pub const fn as_i32(self) -> i32 {
        self as i32
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorldBookScope {
    Chat,
    Persona,
    Character,
    #[default]
    Global,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorldInfoInsertionStrategy {
    #[default]
    Evenly,
    CharacterFirst,
    GlobalFirst,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldEntryCharacterFilter {
    #[serde(default)]
    pub is_exclude: bool,
    #[serde(default)]
    pub names: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Book-level metadata and lossless container shell (`world_books` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldBookMeta {
    pub name: String,
    pub display_name: String,
    /// Top-level JSON object excluding `entries`, preserving unknown keys, `extensions`,
    /// `originalData`, number spellings, and key order.
    pub book_meta_raw: String,
    /// Ordered list of original `entries` keys for lossless export.
    pub entry_key_order: Vec<String>,
    pub entry_count: usize,
    #[serde(default)]
    pub constant_tokens: usize,
    pub revision: i64,
    pub updated_at_ms: i64,
}

/// Canonical single-entry WorldInfo domain model (`world_entries` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    pub book_name: String,
    pub entry_key: String,
    pub uid: i64,
    pub display_order: i64,
    pub comment: String,
    /// L2 full original entry content.
    pub content: String,
    pub content_sha256: String,
    pub token_count: usize,
    /// L0 compact catalog line (<= 24 tokens).
    pub l0_line: String,
    /// L1 summary card (equals `content` when `token_count <= 250`, otherwise <= 180 tokens).
    pub l1_card: String,
    pub l1_source: WorldEntryL1Source,
    pub l1_content_sha256: String,
    pub disabled: bool,
    pub constant: bool,
    pub vectorized: bool,
    pub selective: bool,
    pub selective_logic: SelectiveLogic,
    pub keys: Vec<String>,
    pub keys_text: String,
    pub secondary_keys: Vec<String>,
    pub position: i32,
    pub depth: i32,
    pub role: i32,
    pub outlet_name: String,
    pub probability: i32,
    pub use_probability: bool,
    pub ignore_budget: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_depth: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_sensitive: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_whole_words: Option<bool>,
    pub exclude_recursion: bool,
    pub prevent_recursion: bool,
    pub delay_until_recursion: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticky: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay: Option<i32>,
    pub inclusion_group: String,
    pub group_override: bool,
    pub group_weight: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_group_scoring: Option<bool>,
    pub triggers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub character_filter: Option<WorldEntryCharacterFilter>,
    pub decorators: Vec<String>,
    pub match_sources_mask: u32,
    /// Original raw JSON object of this entry for lossless ST roundtrip.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub extra_raw_json: String,
    pub updated_at_ms: i64,
}

impl WorldEntry {
    pub fn canonical_ref(&self) -> String {
        format!("worldinfo:{}#{}", self.book_name, self.uid)
    }

    pub fn timed_key(&self) -> String {
        format!("{}#{}", self.book_name, self.uid)
    }

    pub fn is_short(&self) -> bool {
        self.token_count <= distill::SHORT_ENTRY_TOKEN_THRESHOLD
    }

    pub fn is_l1_stale(&self) -> bool {
        !self.is_short() && self.l1_content_sha256 != self.content_sha256
    }

    pub fn line_count(&self) -> usize {
        if self.content.is_empty() {
            0
        } else {
            self.content.lines().count().max(1)
        }
    }

    pub fn new_default(book_name: impl Into<String>, uid: i64, updated_at_ms: i64) -> Self {
        let mut entry = Self {
            id: None,
            book_name: book_name.into(),
            entry_key: uid.to_string(),
            uid,
            display_order: 100,
            comment: String::new(),
            content: String::new(),
            content_sha256: String::new(),
            token_count: 0,
            l0_line: String::new(),
            l1_card: String::new(),
            l1_source: WorldEntryL1Source::Auto,
            l1_content_sha256: String::new(),
            disabled: false,
            constant: false,
            vectorized: false,
            selective: true,
            selective_logic: SelectiveLogic::AndAny,
            keys: Vec::new(),
            keys_text: String::new(),
            secondary_keys: Vec::new(),
            position: 0,
            depth: 4,
            role: 0,
            outlet_name: String::new(),
            probability: 100,
            use_probability: true,
            ignore_budget: false,
            scan_depth: None,
            case_sensitive: None,
            match_whole_words: None,
            exclude_recursion: false,
            prevent_recursion: false,
            delay_until_recursion: 0,
            sticky: None,
            cooldown: None,
            delay: None,
            inclusion_group: String::new(),
            group_override: false,
            group_weight: 100,
            use_group_scoring: None,
            triggers: Vec::new(),
            character_filter: None,
            decorators: Vec::new(),
            match_sources_mask: 0,
            extra_raw_json: "{}".to_string(),
            updated_at_ms,
        };
        distill::refresh_entry_derived_fields(&mut entry, false);
        entry
    }
}

/// Sanitize a world info logical name as SillyTavern does: sanitize the full
/// filename (`name.json`), then expose the filename stem as the logical name.
pub fn sanitize_world_info_name(name: &str) -> String {
    let filename = sanitize_world_info_file_name(name);
    if Path::new(&filename)
        .extension()
        .and_then(OsStr::to_str)
        .is_none_or(|ext| !ext.eq_ignore_ascii_case(WORLD_INFO_EXTENSION))
    {
        return String::new();
    }

    Path::new(&filename)
        .file_stem()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
        .to_string()
}

/// Sanitize a world info logical name into the on-disk JSON filename.
pub fn sanitize_world_info_file_name(name: &str) -> String {
    sanitize_filename(&format!("{name}.{WORLD_INFO_EXTENSION}"))
}

/// Sanitize an imported world info original filename into the committed logical name.
pub fn sanitize_world_info_import_name(original_filename: &str) -> String {
    let sanitized_filename = sanitize_filename(original_filename);
    let file_stem = Path::new(&sanitized_filename)
        .file_stem()
        .and_then(OsStr::to_str)
        .unwrap_or_default();

    sanitize_world_info_name(file_stem)
}

#[cfg(test)]
mod tests {
    use super::{
        sanitize_world_info_file_name, sanitize_world_info_import_name, sanitize_world_info_name,
    };

    #[test]
    fn sanitize_world_info_name_preserves_upstream_significant_whitespace_and_dots() {
        assert_eq!(sanitize_world_info_name(" Lore"), " Lore");
        assert_eq!(sanitize_world_info_name("Lore "), "Lore ");
        assert_eq!(sanitize_world_info_name(".Lore"), ".Lore");
        assert_eq!(sanitize_world_info_name("Lore."), "Lore.");
        assert_eq!(sanitize_world_info_name("  "), "  ");
    }

    #[test]
    fn sanitize_world_info_name_matches_upstream_full_filename_sanitization() {
        assert_eq!(sanitize_world_info_file_name("a:b*c?"), "abc.json");
        assert_eq!(sanitize_world_info_name("a:b*c?"), "abc");
        assert_eq!(sanitize_world_info_name("CON"), "");
        assert_eq!(sanitize_world_info_name("CON "), "CON ");
    }

    #[test]
    fn sanitize_world_info_import_name_uses_original_filename_contract() {
        assert_eq!(sanitize_world_info_import_name(" Lore.json"), " Lore");
        assert_eq!(sanitize_world_info_import_name("Lore .json"), "Lore ");
        assert_eq!(sanitize_world_info_import_name("a:b*c?.json"), "abc");
        assert_eq!(
            sanitize_world_info_import_name("file.name.with.dots.json"),
            "file.name.with.dots"
        );
    }
}
