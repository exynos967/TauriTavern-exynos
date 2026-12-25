use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::services::prompt_template_service::TemplateSession;
use tt_contracts::context_compiler::CompilationMode;
use tt_contracts::observability::{
    WorldInfoInjectedLevel, WorldInfoRecallSource, WorldInfoRetrievalTraceDto,
};
use tt_contracts::world_info::{WorldCatalogItemDto, WorldEntrySearchHitDto};
use tt_domain::models::chat_state::TimedWorldInfoState;
use tt_domain::models::regex_script::{JsRegexFallback, RegexScript};
use tt_domain::models::world_info::matcher::{GreenLightConfig, GreenLightScanContext};
use tt_domain::models::world_info::{WorldBookScope, WorldEntry};
use tt_ports::repositories::vector_repository::LocalEmbeddingModel;

/// Hard token cap for the L0 catalog injected into the frozen `StaticPrefix`.
pub const L0_CATALOG_HARD_TOKEN_CAP: usize = 2_000;
/// Above this entry count, L0 catalog aggregates by `(book, inclusion_group)` to stay within budget.
pub const L0_DIRECT_ENTRY_LIMIT: usize = 200;

pub const MAX_WORLDINFO_ENTRIES_PER_READ: usize = 20;
pub const MAX_WORLDINFO_ENTRY_READ_LINES: usize = 1_200;
pub const MAX_WORLDINFO_ENTRY_READ_CHARS: usize = 8_000;
pub const MAX_WORLDINFO_TOTAL_READ_CHARS: usize = 20_000;
pub const MAX_CATALOG_PAGE_LIMIT: usize = 100;
pub const MAX_SEARCH_TOP_K: usize = 20;

pub(super) const RRF_K: f32 = 60.0;
pub(super) const SAFETY_CONTEXT_CAP_RATIO: f64 = 0.50;
pub(super) const AGENT_LONG_L2_MAX_ENTRIES: usize = 3;
/// Minimum share of `effective_budget` protected for Local (`Chat` / `Persona` / `Character`)
/// entries when `CharacterFirst` competes against ordinary Global constants.
pub(super) const LOCAL_PRIORITY_FLOOR_PCT: usize = 60;
/// Minimum share of remaining budget protected for dynamic hits when ordinary Global constants
/// also compete for the same budget.
pub(super) const DYNAMIC_FLOOR_SHARE_PCT: usize = 40;
/// Maximum share of `effective_budget` that ordinary Global dynamic entries may occupy when
/// active Local (`Chat` / `Persona` / `Character`) books are also present.
pub(super) const GLOBAL_DYNAMIC_SHARE_PCT: usize = 40;

/// Optional transactional rendering context supplied by `ContextCompilerService` so WorldInfo
/// budget accounting measures real post-EJS / post-Macro / post-Regex rendered tokens while
/// rolling back variable side effects on dropped entries and isolating volatile constants from
/// the frozen `StaticPrefix` KV cache.
pub(crate) struct WorldInfoRenderContext<'a> {
    pub template_session: &'a TemplateSession,
    pub regex_scripts: &'a [RegexScript],
    pub js_regex_fallback: Option<&'a dyn JsRegexFallback>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldEntryReadSpec {
    #[serde(rename = "ref")]
    pub entry_ref: String,
    #[serde(default)]
    pub start_line: Option<usize>,
    #[serde(default)]
    pub line_count: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct WorldCatalogQuery<'a> {
    pub book: Option<&'a str>,
    pub active_books: Option<&'a [String]>,
    pub scope_all: bool,
    pub filter: &'a str,
    pub activated_refs: &'a HashSet<String>,
    pub offset: usize,
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldCatalogPage {
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
    pub items: Vec<WorldCatalogItemDto>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldSearchResult {
    pub query: String,
    pub hits: Vec<WorldEntrySearchHitDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct WorldInfoActivationRequest {
    pub scoped_books: Vec<(WorldBookScope, String)>,
    pub scan: GreenLightScanContext,
    pub green_light_config: GreenLightConfig,
    pub compilation_mode: CompilationMode,
    pub context_limit: usize,
    pub budget_pct: f64,
    pub hard_token_cap: usize,
    pub tokenizer_model: String,
    pub enable_fts: bool,
    pub enable_vector: bool,
    pub enable_graph: bool,
    pub vector_top_k: usize,
    pub vector_threshold: f32,
    pub graph_max_depth: usize,
    pub graph_min_edge_weight: f32,
    pub local_embedding_model: LocalEmbeddingModel,
}

impl Default for WorldInfoActivationRequest {
    fn default() -> Self {
        Self {
            scoped_books: Vec::new(),
            scan: GreenLightScanContext::default(),
            green_light_config: GreenLightConfig::default(),
            compilation_mode: CompilationMode::Standard,
            context_limit: 16_384,
            budget_pct: 0.25,
            hard_token_cap: 4_096,
            tokenizer_model: "gpt-4o".to_string(),
            enable_fts: true,
            enable_vector: true,
            enable_graph: true,
            vector_top_k: 12,
            vector_threshold: 0.35,
            graph_max_depth: 1,
            graph_min_edge_weight: 0.4,
            local_embedding_model: LocalEmbeddingModel::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct InjectedWorldEntry {
    pub entry: WorldEntry,
    pub scope: WorldBookScope,
    pub book_rank: usize,
    pub level: WorldInfoInjectedLevel,
    pub rendered_text: String,
    pub tokens: usize,
    pub tier: &'static str,
    pub sources: Vec<WorldInfoRecallSource>,
    /// True when `rendered_text` has already passed through `TemplateSession` (EJS + Macro)
    /// and `RegexService` (WorldInfo prompt placement) inside `WorldInfoEngineService`.
    pub pre_rendered: bool,
    /// True when rendering this entry read or mutated session-volatile state (e.g. `getvar`,
    /// `get_chat`, `{{roll}}`, `{{time}}`), meaning it must not be frozen inside `StaticPrefix`.
    pub accessed_volatile_state: bool,
}

#[derive(Debug, Clone, Default)]
pub struct WorldInfoActivationResult {
    /// Deterministic L0 catalog text for the frozen `StaticPrefix` (<= 2,000 tokens).
    pub l0_catalog_text: String,
    pub l0_catalog_tokens: usize,
    /// Constant (`constant = true`) entries placed in `StaticPrefix`.
    pub static_constant_entries: Vec<InjectedWorldEntry>,
    /// Dynamic recalled entries placed in `EphemeralTail` (never persisted to chat history),
    /// ordered from lower-priority earlier tail to highest-priority/atDepth closest to output.
    pub ephemeral_dynamic_entries: Vec<InjectedWorldEntry>,
    /// Named WorldInfo outlets (`position == 7`, `outlet_name` non-empty).
    pub outlets: HashMap<String, String>,
    /// Canonical `worldinfo:{book}#{uid}` refs activated in this turn.
    pub activated_refs: HashSet<String>,
    /// Updated timed WorldInfo state (`sticky`/`cooldown`) for commit to `ChatStateVersion`.
    pub next_timed_state: TimedWorldInfoState,
    /// Detailed retrieval & budget trace for RequestInspector Provenance.
    pub trace: WorldInfoRetrievalTraceDto,
}
