use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::observability::WorldInfoRecallSource;

/// Serialized as one item of SillyTavern's `POST /api/worldinfo/list` response.
#[derive(Debug, Serialize)]
pub struct WorldInfoListItem {
    pub file_id: String,
    pub name: String,
    pub extensions: Box<RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorldInfoSearchMode {
    Keyword,
    Fts,
    Vector,
    Graph,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldBookSummaryDto {
    pub name: String,
    pub display_name: String,
    pub entry_count: usize,
    #[serde(default)]
    pub constant_tokens: usize,
    pub revision: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldCatalogItemDto {
    #[serde(rename = "ref")]
    pub entry_ref: String,
    pub book: String,
    pub uid: i64,
    pub comment: String,
    pub keys: Vec<String>,
    pub constant: bool,
    pub disabled: bool,
    pub token_count: usize,
    pub line_count: usize,
    pub l0_line: String,
    pub l1_source: String,
    pub l1_stale: bool,
    pub activated_in_current_turn: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldEntrySearchHitDto {
    #[serde(rename = "ref")]
    pub entry_ref: String,
    pub book: String,
    pub uid: i64,
    pub comment: String,
    pub keys: Vec<String>,
    pub score: f32,
    pub sources: Vec<WorldInfoRecallSource>,
    pub l1_card: String,
    pub token_count: usize,
    pub line_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldEntryReadResultDto {
    #[serde(rename = "ref")]
    pub entry_ref: String,
    pub book: String,
    pub uid: i64,
    pub comment: String,
    pub keys: Vec<String>,
    pub secondary_keys: Vec<String>,
    pub constant: bool,
    pub disabled: bool,
    pub display_order: i64,
    pub position: i32,
    pub depth: i32,
    pub role: i32,
    pub inclusion_group: String,
    pub token_count: usize,
    pub total_lines: usize,
    pub start_line: usize,
    pub end_line: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_start_line: Option<usize>,
    pub truncated: bool,
    pub content: String,
}
