//! Compile-on-Write incremental offline WorldInfo IR builder.
//!
//! Always runs deterministic Rust span extraction (`compile_entry_locally`) first so
//! every `CompiledUnit` preserves byte-accurate UTF-8 provenance spans (`byte_start..byte_end`),
//! and optionally enriches long foreground entries concurrently via `WorldCompilerLlmClient`.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use serde::Deserialize;
use serde_json::json;
use tokio::sync::Semaphore;

use crate::errors::ApplicationError;
use tt_domain::errors::DomainError;
use tt_domain::models::world_info::WorldEntry;
use tt_domain::models::world_info::compiler::ir::DIRECT_LORE_DOMAIN_SLOT;
use tt_domain::models::world_info::compiler::local_compiler::compile_book_locally;
use tt_domain::models::world_info::compiler::{
    BOOK_SENSORY_PROPAGATION_MIN_ENTRIES, BOOK_SENSORY_PROPAGATION_MIN_RATIO,
    CandidateDependencyMention, CompiledBookGraphState, CompiledBookScopeView,
    CompiledDependencyEdge, CompiledEntityAlias, CompiledEntryBundle, CompiledEntryRecord,
    CompiledTriple, CompiledUnit, CompilerSourceMode, DEPENDENCY_CLOSURE_HIGH_CONFIDENCE,
    DEPENDENCY_UNCERTAIN_MIN_CONFIDENCE, DependencyPolarity, DependencyRelation,
    EdgeResolutionSource, EntryAudience, EntryExecutionPolicy, EntrySemanticRole, KeyQuality,
    TripleViewKind, UnitKind, WORLD_IR_VERSION, apply_sensory_pack_propagation_to_bundle,
    bound_outbound_edges_per_source_unit, build_book_manifest, cjk_variant_similarity,
    classify_key, compile_entry_locally, compute_entry_compile_fingerprint, compute_scope_hash,
    extract_entry_entity_aliases, is_generic_everyday_term, is_sensory_craft_entry_bundle,
    normalize_entity_token, resolve_dependency_edges_locally,
};
use tt_domain::models::world_info::distill::{
    estimate_tokens_fast, sha256_hex, truncate_to_token_budget,
};
use tt_ports::repositories::vector_repository::{
    LocalEmbeddingModel, VectorMetadata, VectorRecord, VectorScope,
};
use tt_ports::repositories::world_compiler_repository::{
    BookManifestUpdate, ScopedSemanticGraphCas,
};
use tt_ports::repositories::world_info_repository::WorldEntryHeader;

use super::background_llm_governance::{
    BackgroundBudgetDeferral, BackgroundEntryGate, BackgroundEntryKey, BackgroundRunGovernance,
    BatchSuccessCacheKey, compute_batch_request_sha256,
};
use super::llm_client::{
    CompilerLlmRequest, WorldCompilerLlmClient, sanitize_error_for_log, sanitize_text_for_log,
};
use super::{WorldCompilerService, extract_json_object_str, now_epoch_ms};

const LLM_UPGRADE_TOKEN_THRESHOLD: usize = 220;
const MAX_UNITS_PER_LLM_BATCH: usize = 6;
pub(super) const LLM_BATCH_MAX_TOKENS: u32 = 2400;
const UNIT_EXCERPT_MAX_CHARS: usize = 600;
const MECHANICS_UNIT_EXCERPT_MAX_CHARS: usize = 1200;
const TOTAL_PROMPT_EXCERPT_MAX_CHARS: usize = 8_000;
const CORE_CARD_MAX_TOKENS: usize = 140;
const COMPACT_TEXT_CONCISE_MAX_TOKENS: usize = 110;
const COMPACT_TEXT_DEFAULT_MAX_TOKENS: usize = 140;
const COMPACT_TEXT_MECHANICS_MAX_TOKENS: usize = 180;
const ACTIVATION_CONDITION_MAX_TOKENS: usize = 60;
const MAX_TRIGGER_INTENTS: usize = 8;
const MAX_DISAMBIGUATION_HINTS: usize = 8;
const MAX_TRIPLES_FIRST_BATCH: usize = 6;
const MAX_TRIPLES_FOLLOWUP_BATCH: usize = 4;
const MAX_LLM_ALIASES: usize = 12;
const MAX_LLM_DEPENDENCIES_PER_BATCH: usize = 8;
const DEFAULT_LLM_DEPENDENCY_CONFIDENCE: f32 = 0.85;
const LLM_UNCERTAIN_ACTIVATION_CONFIDENCE: f32 = 0.58;
const LLM_FUZZY_MATCH_MIN_SCORE: f32 = 0.74;
const LLM_FUZZY_MATCH_MIN_MARGIN: f32 = 0.08;
const LLM_FUZZY_CONFIDENCE_CAP: f32 = 0.86;
const LLM_ACTIVATION_CONDITION_MAX_CHARS: usize = 80;
const SEMANTIC_LINK_TARGET_EXCERPT_MAX_CHARS: usize = 320;
const SEMANTIC_LINK_EMBED_BATCH_SIZE: usize = 32;
const SEMANTIC_LINK_HIGH_CONF_MIN_MARGIN: f32 = 0.05;
const MAX_REBUILD_GRAPH_CAS_RETRIES: usize = 2;
const MAX_EXTERNAL_REFRESH_CAS_ATTEMPTS: usize = 3;
const DIAGNOSTIC_PREVIEW_MAX_CHARS: usize = 80;
const UNIT_VECTOR_EMBED_BATCH_SIZE: usize = 32;
const BACKGROUND_UNIT_VECTOR_EMBED_BATCH_SIZE: usize = 4;
const UNIT_EMBEDDING_VERBATIM_MAX_CHARS: usize = 2_400;

/// Collection prefix isolating compiled unit-level vectors from legacy entry-level `wi:` vectors.
pub const UNIT_VECTOR_COLLECTION_PREFIX: &str = "wi_units:";

/// Returns the vector collection ID for unit-level embeddings belonging to `book_name`.
pub fn unit_vector_collection_id(book_name: &str) -> String {
    format!("{UNIT_VECTOR_COLLECTION_PREFIX}{book_name}")
}

/// Computes a cross-platform deterministic freshness hash for a `(CompiledUnit, WorldEntryHeader)`
/// pair without reading the source entry body.
///
/// Editing `header.comment`, `header.keys`, `header.secondary_keys`, entry body content
/// (`content_sha256`), or any unit structural metadata changes this hash.
pub fn compute_unit_vector_hash(unit: &CompiledUnit, header: &WorldEntryHeader) -> i64 {
    let mut canonical = String::with_capacity(256);
    push_len_prefixed(&mut canonical, "unit_vec_v1");
    push_len_prefixed(&mut canonical, &unit.unit_id);
    push_len_prefixed(&mut canonical, &unit.content_sha256);
    push_len_prefixed(&mut canonical, &header.content_sha256);
    push_len_prefixed(&mut canonical, &header.comment);
    push_len_prefixed_slice(&mut canonical, &header.keys);
    push_len_prefixed_slice(&mut canonical, &header.secondary_keys);
    push_len_prefixed(&mut canonical, &unit.title);
    push_len_prefixed(&mut canonical, &unit.facet);
    push_len_prefixed(&mut canonical, &unit.domain_slot);
    push_len_prefixed(&mut canonical, &unit.activation_condition);
    push_len_prefixed_slice(&mut canonical, &unit.trigger_intents);
    push_len_prefixed(&mut canonical, &unit.compact_text);
    let _ = writeln!(
        canonical,
        "span:{}:{}",
        unit.byte_start as u64, unit.byte_end as u64
    );

    let digest_hex = sha256_hex(&canonical);
    let hex_bytes = digest_hex.as_bytes();
    let mut le_bytes = [0u8; 8];
    for (idx, slot) in le_bytes.iter_mut().enumerate() {
        let hi = hex_nibble(hex_bytes.get(idx * 2).copied().unwrap_or(b'0'));
        let lo = hex_nibble(hex_bytes.get(idx * 2 + 1).copied().unwrap_or(b'0'));
        *slot = (hi << 4) | lo;
    }
    let raw = i64::from_le_bytes(le_bytes);
    if raw == 0 { 1 } else { raw }
}

/// Builds the indexing-stage `K = V + fact` embedding text for a single compiled unit.
///
/// Combines entry header metadata, unit structural metadata, optional compact summary, and
/// the UTF-8 byte-safe verbatim source span (capped at `2_400` Unicode chars) so every unit—
/// including tail units of long unsectioned or sectioned entries—retains its concrete facts
/// inside the dense vector.
pub fn build_unit_embedding_text(unit: &CompiledUnit, entry: &WorldEntry) -> String {
    let mut lines = Vec::<String>::with_capacity(4);

    let mut header_parts = Vec::<String>::with_capacity(4);
    let book = if !entry.book_name.trim().is_empty() {
        entry.book_name.trim()
    } else {
        unit.book_name.trim()
    };
    if !book.is_empty() {
        header_parts.push(format!("Book: {book}"));
    }
    let comment = entry.comment.trim();
    if !comment.is_empty() {
        header_parts.push(comment.to_string());
    }
    let primary_keys = join_non_empty_trimmed(&entry.keys, ", ");
    if !primary_keys.is_empty() {
        header_parts.push(format!("Keys: {primary_keys}"));
    }
    let secondary_keys = join_non_empty_trimmed(&entry.secondary_keys, ", ");
    if !secondary_keys.is_empty() {
        header_parts.push(format!("Secondary: {secondary_keys}"));
    }
    if !header_parts.is_empty() {
        lines.push(header_parts.join(" | "));
    }

    let mut unit_meta_parts = Vec::<String>::with_capacity(5);
    let title = unit.title.trim();
    if !title.is_empty() {
        unit_meta_parts.push(title.to_string());
    }
    let facet = unit.facet.trim();
    if !facet.is_empty() {
        unit_meta_parts.push(format!("facet={facet}"));
    }
    let domain_slot = unit.domain_slot.trim();
    if !domain_slot.is_empty() {
        unit_meta_parts.push(format!("slot={domain_slot}"));
    }
    let activation = unit.activation_condition.trim();
    if !activation.is_empty() {
        unit_meta_parts.push(format!("when={activation}"));
    }
    let intents = join_non_empty_trimmed(&unit.trigger_intents, ", ");
    if !intents.is_empty() {
        unit_meta_parts.push(format!("intents={intents}"));
    }
    if !unit_meta_parts.is_empty() {
        lines.push(unit_meta_parts.join(" | "));
    }

    let raw_slice = unit
        .source_span()
        .extract_slice(&entry.content)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| entry.content.trim());
    let verbatim_body = truncate_chars_utf8(raw_slice, UNIT_EMBEDDING_VERBATIM_MAX_CHARS);

    let compact = unit.compact_text.trim();
    if !compact.is_empty() && compact != raw_slice && compact != verbatim_body {
        lines.push(compact.to_string());
    }

    if !verbatim_body.is_empty() {
        lines.push(verbatim_body.to_string());
    }

    lines.join("\n")
}

/// Controls incremental caching, optional LLM semantic enrichment, concurrency, and automatic
/// unit-level dense vector synchronization.
#[derive(Debug, Clone)]
pub struct CompileBooksOptions {
    pub use_llm: bool,
    pub force_recompile: bool,
    pub max_concurrency: usize,
    pub sync_unit_vectors: bool,
    pub local_embedding_model: LocalEmbeddingModel,
}

impl Default for CompileBooksOptions {
    fn default() -> Self {
        Self {
            use_llm: false,
            force_recompile: false,
            max_concurrency: 4,
            sync_unit_vectors: true,
            local_embedding_model: LocalEmbeddingModel::default(),
        }
    }
}

/// Summary accounting and diagnostics returned by `WorldCompilerService::compile_books`.
#[derive(Debug, Clone, Default)]
pub struct CompileBooksReport {
    pub books_processed: usize,
    pub entries_skipped_cached: usize,
    pub entries_compiled_local: usize,
    pub entries_compiled_llm: usize,
    pub entries_filtered_non_foreground: usize,
    pub units_produced: usize,
    pub triples_produced: usize,
    pub unit_vectors_synced: usize,
    pub llm_prompt_tokens: usize,
    pub llm_completion_tokens: usize,
    pub diagnostics: Vec<String>,
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct LlmCompileOutput {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) core_card: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) disambiguation_hints: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) units: Vec<LlmCompiledUnitPatch>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) triples: Vec<LlmCompiledTriple>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) aliases: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) dependencies: Vec<LlmCompiledDependency>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct LlmCompiledUnitPatch {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) unit_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) facet: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) domain_slot: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) exclusive_group: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) title: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) compact_text: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) activation_condition: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) trigger_intents: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct LlmCompiledTriple {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) subject: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) predicate: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) object: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) view_kind: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) unit_id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct LlmCompiledDependency {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) target: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) relation: String,
    #[serde(default)]
    pub(super) confidence: Option<f32>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) unit_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) source_unit_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) target_unit_id: String,
    #[serde(default)]
    pub(super) polarity: Option<String>,
    #[serde(default)]
    pub(super) activation_confidence: Option<f32>,
    #[serde(default)]
    pub(super) activation_condition: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct LlmExtractedDependency {
    target_raw: String,
    relation: DependencyRelation,
    confidence: f32,
    #[serde(default)]
    source_unit_id: String,
    #[serde(default)]
    target_unit_id: String,
    #[serde(default)]
    polarity: Option<String>,
    #[serde(default)]
    activation_confidence: Option<f32>,
    #[serde(default)]
    activation_condition: Option<String>,
    #[serde(default)]
    polarity_valid: bool,
    #[serde(default)]
    activation_confidence_provided: bool,
    #[serde(default)]
    activation_condition_provided: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct LlmEdgeSemanticProvenance {
    polarity_valid: bool,
    activation_confidence_provided: bool,
    activation_condition_provided: bool,
}

impl LlmEdgeSemanticProvenance {
    fn complete() -> Self {
        Self {
            polarity_valid: true,
            activation_confidence_provided: true,
            activation_condition_provided: true,
        }
    }
}

#[derive(Debug, Clone)]
struct CandidateCompiledEdge {
    edge: CompiledDependencyEdge,
    llm_provenance: Option<LlmEdgeSemanticProvenance>,
}

impl CandidateCompiledEdge {
    fn local(edge: CompiledDependencyEdge) -> Self {
        Self {
            edge,
            llm_provenance: None,
        }
    }

    fn llm(edge: CompiledDependencyEdge, provenance: LlmEdgeSemanticProvenance) -> Self {
        Self {
            edge,
            llm_provenance: Some(provenance),
        }
    }

    fn from_edge(edge: CompiledDependencyEdge) -> Self {
        let llm_provenance = (edge.resolution_source == EdgeResolutionSource::LlmCompiled)
            .then(LlmEdgeSemanticProvenance::complete);
        Self {
            edge,
            llm_provenance,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct LlmSemanticExtras {
    aliases: Vec<String>,
    dependencies: Vec<LlmExtractedDependency>,
}

const MAX_BG_BUDGET_DEFERRED_DIAG_SAMPLES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackgroundEntryCompileOutcome {
    Succeeded,
    Failed,
    BudgetDeferred,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeaderFreshness {
    Fresh,
    NeedsCompile,
    BudgetDeferred(BackgroundBudgetDeferral),
}

struct PlannedCompileEntry {
    entry: WorldEntry,
    local_bundle: CompiledEntryBundle,
    eligible_for_llm: bool,
    /// `true` strictly when `is_entry_ir_fresh` verified that persisted SQLite IR (including
    /// units, exclusive groups, sensory propagation, and direct-lore slots) is already current
    /// and the SOLE reason this entry entered `to_compile` is an optional LLM semantic upgrade.
    upgrade_only: bool,
}

struct CompiledWorkItem {
    entry: Option<WorldEntry>,
    bundle: CompiledEntryBundle,
    llm_semantic_extras: LlmSemanticExtras,
    used_llm: bool,
    /// `true` when at least one LLM batch (live or replayed from batch cache) modified `bundle`.
    applied_any_enrichment: bool,
    upgrade_only: bool,
    prompt_tokens: usize,
    completion_tokens: usize,
    diagnostics: Vec<String>,
    governance_outcome: Option<(BackgroundEntryKey, BackgroundEntryCompileOutcome)>,
    budget_deferral_detail: Option<String>,
    budget_deferral_reason: Option<String>,
}

struct BookCompilePlan {
    live_entries: Vec<(i64, String)>,
    cached_bundles: Vec<CompiledEntryBundle>,
    loaded_cached_entries: HashMap<i64, WorldEntry>,
    to_compile: Vec<PlannedCompileEntry>,
    skipped_cached: usize,
    has_existing_units: bool,
}

enum BookGraphCandidate {
    Warm {
        book_name: String,
        book_revision: i64,
        expected_book_revision: Option<i64>,
        headers: Vec<WorldEntryHeader>,
        existing_by_uid: HashMap<i64, CompiledEntryRecord>,
        book_is_sensory_pack: bool,
    },
    Mutated {
        book_name: String,
        book_revision: i64,
        expected_book_revision: Option<i64>,
        headers: Vec<WorldEntryHeader>,
        all_live_bundles: Vec<CompiledEntryBundle>,
        loaded_entries: HashMap<i64, WorldEntry>,
        /// UIDs actually recompiled in Stage 3 (`to_compile` / `work_results`), excluding
        /// unchanged entries whose bodies were only loaded for cache verification.
        recompiled_uids: HashSet<i64>,
        llm_extras_by_uid: HashMap<i64, LlmSemanticExtras>,
        /// True when IR changed or `force_recompile` was set (must rebuild); false when Stage 3
        /// ran only to verify unchanged entries (e.g. `extra_raw_json` policy check).
        must_rebuild: bool,
    },
}

struct SemanticLinkTarget {
    book_name: String,
    uid: i64,
    unit_id: String,
    descriptor: String,
}

struct BookUnitVectorReadinessInput<'a> {
    book_name: &'a str,
    headers: &'a [WorldEntryHeader],
    compiled_by_uid: &'a HashMap<i64, CompiledEntryRecord>,
    units: &'a [CompiledUnit],
}

enum SingleBookGraphScopeMode<'a> {
    /// Use the explicit scoped books list when retrying a CAS conflict from
    /// `rebuild_semantic_graphs_for_books`, preserving body-extracted aliases/LLM deps for entries
    /// loaded in that compile.
    ExplicitScope {
        scoped_live_books: &'a [String],
        scoped_book_names: &'a HashSet<String>,
        preserved_local_aliases: &'a HashMap<i64, (String, Vec<CompiledEntityAlias>)>,
        preserved_local_llm_deps: &'a HashMap<i64, Vec<LlmExtractedDependency>>,
    },
    /// Target a specific cached `(source_book, scope_books)` view discovered from
    /// `list_all_book_scope_views_referencing` so refreshing a background/non-active cached scope
    /// never flips `source_book`'s active `world_ir_book_graph_state` pointer.
    PinnedScopeView { target_scope_books: &'a [String] },
    /// Fallback: derive target books dynamically on each attempt from persisted
    /// `existing_state.scope_books` and `existing_deps` (for legacy mocks or active states not yet
    /// mirrored into `world_ir_book_scope_views`).
    PersistedTargets,
}

/// Computes a deterministic SHA-256 hex digest over sorted `(book_name, uid, unit_id, alias_norm,
/// content_sha256)` tuples across all scoped books so any entry- or unit-level alias edit, new
/// alias, or same-UID content mutation invalidates sibling books' semantic-graph fingerprints.
pub(super) fn compute_corpus_aliases_digest(entries: &[(&str, i64, &str, &str, &str)]) -> String {
    let mut sorted: Vec<(&str, i64, &str, &str, &str)> = entries.to_vec();
    sorted.sort_unstable();
    sorted.dedup();

    let mut canonical = String::with_capacity(64 + sorted.len() * 64);
    push_len_prefixed(&mut canonical, "corpus_aliases_v2");
    let _ = writeln!(canonical, "count:{}", sorted.len());
    for (book_name, uid, unit_id, alias_norm, content_sha256) in sorted {
        push_len_prefixed(&mut canonical, book_name);
        let _ = writeln!(canonical, "uid:{uid}");
        push_len_prefixed(&mut canonical, unit_id);
        push_len_prefixed(&mut canonical, alias_norm);
        push_len_prefixed(&mut canonical, content_sha256);
    }
    sha256_hex(&canonical)
}

const BOOK_GRAPH_FP_VERSION: &str = "book_graph_fp_v2";
const BOOK_GRAPH_FP_PREFIX: &str = "book_graph_fp_v2:";

fn is_current_book_graph_fingerprint_version(fingerprint: &str) -> bool {
    fingerprint.starts_with(BOOK_GRAPH_FP_PREFIX)
}

/// Computes a deterministic SHA-256 hex fingerprint representing a book's complete semantic-graph
/// inputs (`WORLD_IR_VERSION`, `book_revision`, sorted live non-disabled `(uid, content_sha256)`,
/// and `corpus_aliases_digest`).
pub(super) fn compute_book_graph_fingerprint(
    book_revision: i64,
    live_entry_hashes: &[(i64, &str)],
    corpus_aliases_digest: &str,
) -> String {
    let mut sorted: Vec<(i64, &str)> = live_entry_hashes.to_vec();
    sorted.sort_unstable();
    sorted.dedup();

    let mut canonical = String::with_capacity(128 + sorted.len() * 40);
    push_len_prefixed(&mut canonical, BOOK_GRAPH_FP_VERSION);
    let _ = writeln!(canonical, "ir_version:{WORLD_IR_VERSION}");
    let _ = writeln!(canonical, "book_revision:{book_revision}");
    let _ = writeln!(canonical, "live_count:{}", sorted.len());
    for (uid, sha) in sorted {
        let _ = writeln!(canonical, "entry:{uid}");
        push_len_prefixed(&mut canonical, sha);
    }
    push_len_prefixed(&mut canonical, corpus_aliases_digest);
    format!("{BOOK_GRAPH_FP_PREFIX}{}", sha256_hex(&canonical))
}

fn canonical_scope_books<I, S>(book_name: &str, scope_books: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut set = BTreeSet::<String>::new();
    let trimmed_self = book_name.trim();
    if !trimmed_self.is_empty() {
        set.insert(trimmed_self.to_string());
    }
    for raw in scope_books {
        let trimmed = raw.as_ref().trim();
        if !trimmed.is_empty() {
            set.insert(trimmed.to_string());
        }
    }
    set.into_iter().collect()
}

fn collect_live_non_disabled_hashes<'a>(
    headers: &'a [WorldEntryHeader],
    sha_by_uid: &'a HashMap<i64, String>,
) -> Vec<(i64, &'a str)> {
    let mut hashes = Vec::<(i64, &'a str)>::with_capacity(headers.len());
    for header in headers {
        if header.disabled {
            continue;
        }
        let sha = sha_by_uid
            .get(&header.uid)
            .map(String::as_str)
            .unwrap_or(header.content_sha256.as_str());
        hashes.push((header.uid, sha));
    }
    hashes.sort_unstable();
    hashes.dedup();
    hashes
}

impl WorldCompilerService {
    /// Incrementally compiles one or more WorldInfo books into typed IR bundles and manifests.
    ///
    /// Executes a 3-stage pipeline per book:
    /// 1. Zero-body header & IR metadata scan (`get_world_book_meta`,
    ///    `list_entry_headers_for_books`, `list_compiled_entries`, `list_book_manifests`).
    /// 2. Entry-level dirty classification via v2 header-isomorphic compile fingerprints with a
    ///    zero-body, zero-unit, zero-write warm no-op fast path.
    /// 3. Entry-level incremental hydration (`get_entries_by_keys` + `compile_entry_locally`) when
    ///    the book's sensory-pack propagation state stays invariant, automatically falling back to
    ///    full-book `list_entries` + `compile_book_locally` whenever propagation thresholds cross
    ///    or no trusted book baseline exists.
    pub async fn compile_books(
        &self,
        book_names: &[String],
        options: &CompileBooksOptions,
        llm: Option<&dyn WorldCompilerLlmClient>,
    ) -> Result<CompileBooksReport, ApplicationError> {
        self.compile_books_with_forced_uids(book_names, options, &HashMap::new(), llm)
            .await
    }

    /// Incrementally compiles one or more WorldInfo books, forcing targeted recompilation of any
    /// UIDs listed in `forced_recompile_uids` (for example after online structural drift detection)
    /// without forcing full-book body reads for untouched entries.
    pub async fn compile_books_with_forced_uids(
        &self,
        book_names: &[String],
        options: &CompileBooksOptions,
        forced_recompile_uids: &HashMap<String, HashSet<i64>>,
        llm: Option<&dyn WorldCompilerLlmClient>,
    ) -> Result<CompileBooksReport, ApplicationError> {
        self.compile_books_with_forced_uids_and_epochs(
            book_names,
            options,
            forced_recompile_uids,
            None,
            llm,
        )
        .await
    }

    /// Epoch-aware variant of [`Self::compile_books_with_forced_uids`].
    ///
    /// - Standalone callers pass `inherited_model_epochs = None` and claim fresh foreground
    ///   embedding-model ownership when `vector_sync_enabled` is true.
    /// - Nested foreground callers (such as Step 0 `ensure_books_fresh_indexed` and online drift
    ///   recovery in `planner/retrieval.rs`) pass `inherited_model_epochs = Some(&claimed)` so an
    ///   older inline request can NEVER re-claim a larger epoch after a newer foreground request
    ///   has already taken ownership of a shared global book.
    pub(super) async fn compile_books_with_forced_uids_and_epochs(
        &self,
        book_names: &[String],
        options: &CompileBooksOptions,
        forced_recompile_uids: &HashMap<String, HashSet<i64>>,
        inherited_model_epochs: Option<&HashMap<String, u64>>,
        llm: Option<&dyn WorldCompilerLlmClient>,
    ) -> Result<CompileBooksReport, ApplicationError> {
        self.compile_books_with_governance(
            book_names,
            options,
            forced_recompile_uids,
            inherited_model_epochs,
            llm,
            None,
        )
        .await
    }

    pub(super) async fn compile_books_with_governance(
        &self,
        book_names: &[String],
        options: &CompileBooksOptions,
        forced_recompile_uids: &HashMap<String, HashSet<i64>>,
        inherited_model_epochs: Option<&HashMap<String, u64>>,
        llm: Option<&dyn WorldCompilerLlmClient>,
        background_governance: Option<BackgroundRunGovernance>,
    ) -> Result<CompileBooksReport, ApplicationError> {
        let mut report = CompileBooksReport::default();
        let mut seen_books = HashSet::<String>::new();
        let mut graph_candidates = Vec::<BookGraphCandidate>::new();
        let mut changed_books = Vec::<String>::new();
        let concurrency = options.max_concurrency.clamp(1, 8);
        let now_ms = now_epoch_ms();
        let vector_sync_enabled = options.sync_unit_vectors
            && self.vector_repository().is_some()
            && self.embedding_service().is_some();
        let requested_model_profile = self.embedding_service().map(|_| {
            self.embedding_context(options.local_embedding_model)
                .scope("")
                .profile
        });
        let effective_model_epochs: Option<HashMap<String, u64>> =
            if let Some(inherited) = inherited_model_epochs {
                Some(inherited.clone())
            } else if vector_sync_enabled {
                Some(
                    self.claim_foreground_embedding_model_for_books(
                        book_names,
                        options.local_embedding_model,
                    )
                    .await,
                )
            } else {
                None
            };
        let is_book_epoch_superseded = |book_name: &str| -> bool {
            match (
                requested_model_profile.as_deref(),
                effective_model_epochs
                    .as_ref()
                    .and_then(|epochs| epochs.get(book_name).copied()),
            ) {
                (Some(profile), Some(epoch)) => {
                    self.is_background_model_superseded_for_epoch(book_name, profile, Some(epoch))
                }
                _ => false,
            }
        };

        for raw_book in book_names {
            let book_name = raw_book.trim();
            if book_name.is_empty() || !seen_books.insert(book_name.to_string()) {
                continue;
            }

            let book_slice = [book_name.to_string()];
            let book_forced_uids = forced_recompile_uids.get(book_name);

            // Stage 1: Zero-body lightweight metadata & header scan.
            let meta = self
                .world_info_repository
                .get_world_book_meta(book_name)
                .await?;
            let headers = self
                .world_info_repository
                .list_entry_headers_for_books(&book_slice)
                .await?;
            let existing_entries = self
                .world_compiler_repository
                .list_compiled_entries(&book_slice)
                .await?;
            let existing_manifests = self
                .world_compiler_repository
                .list_book_manifests(&book_slice)
                .await?;

            let existing_by_uid: HashMap<i64, CompiledEntryRecord> = existing_entries
                .into_iter()
                .map(|rec| (rec.uid, rec))
                .collect();

            // Deleted / absent empty book: atomically prune any leftover IR, manifest, and
            // unit vectors without loading entry bodies.
            if meta.is_none() && headers.is_empty() {
                let needs_cleanup = !existing_by_uid.is_empty()
                    || !existing_manifests.is_empty()
                    || self
                        .world_compiler_repository
                        .count_compiled_units_for_books(&book_slice)
                        .await?
                        > 0;
                if needs_cleanup {
                    self.world_compiler_repository
                        .publish_compiled_book_snapshot(
                            book_name,
                            None,
                            &[],
                            Vec::new(),
                            BookManifestUpdate::Delete,
                        )
                        .await?;
                    changed_books.push(book_name.to_string());
                }
                self.invalidate_unit_vector_sync_cache_for_book(book_name);
                if vector_sync_enabled {
                    self.purge_unit_vectors_for_book(
                        book_name,
                        options.local_embedding_model,
                        needs_cleanup,
                        &mut report.diagnostics,
                    )
                    .await;
                }
                report.books_processed += 1;
                continue;
            }

            let expected_book_revision = meta.as_ref().map(|m| m.revision);
            let book_revision = expected_book_revision.unwrap_or(0);
            let existing_manifest = existing_manifests.first();

            // Stage 2: Entry-level dirty classification from headers only.
            let mut unchanged_headers = Vec::<&WorldEntryHeader>::with_capacity(headers.len());
            let mut dirty_headers = Vec::<&WorldEntryHeader>::new();
            let mut live_header_uids = HashSet::<i64>::with_capacity(headers.len());
            let mut header_deferred_uids = HashSet::<i64>::new();
            let mut header_budget_deferral_reason: Option<String> = None;

            for header in &headers {
                live_header_uids.insert(header.uid);
                let is_forced = book_forced_uids.is_some_and(|set| set.contains(&header.uid));
                if is_forced {
                    dirty_headers.push(header);
                    continue;
                }
                match classify_header_freshness_with_governance(
                    header,
                    &existing_by_uid,
                    options,
                    llm.is_some(),
                    background_governance.as_ref(),
                ) {
                    HeaderFreshness::Fresh => unchanged_headers.push(header),
                    HeaderFreshness::NeedsCompile => dirty_headers.push(header),
                    HeaderFreshness::BudgetDeferred(deferral) => {
                        // Entry already has up-to-date local IR in SQLite and the background
                        // run/window budget cannot issue another LLM call: treat as clean so
                        // subsequent large books take the zero-IO Warm No-Op fast path.
                        // Deferred counts & summary diagnostics are settled once per book below
                        // (either on Warm No-Op return or merged with task outcomes) to prevent
                        // double-counting if incremental planning falls back to full-book compile.
                        unchanged_headers.push(header);
                        header_deferred_uids.insert(header.uid);
                        if header_budget_deferral_reason.is_none() {
                            header_budget_deferral_reason = Some(deferral.safe_reason());
                        }
                    }
                }
            }

            let deleted_uids: Vec<i64> = existing_by_uid
                .keys()
                .copied()
                .filter(|uid| !live_header_uids.contains(uid))
                .collect();

            let manifest_matches_headers = existing_manifest.is_some_and(|m| {
                m.book_revision == book_revision && m.compiled_entry_count == headers.len()
            });

            // Warm No-Op fast path: zero body reads, zero local compiles, zero IR writes.
            // When unit-vector sync is enabled, check the completeness cache (verifying stored
            // vector hash count via `list_hashes` / `list_hashes_for_dimension` without SQLite
            // unit/body reads or embedding calls) and lazily backfill any missing/stale unit
            // vectors (e.g. after switching embedding model, partial failure, or edits while
            // auto-sync was off) with zero body reads when all hashes already match.
            if dirty_headers.is_empty() && deleted_uids.is_empty() && manifest_matches_headers {
                if vector_sync_enabled && !is_book_epoch_superseded(book_name) {
                    let scope = self
                        .embedding_context(options.local_embedding_model)
                        .scope(&unit_vector_collection_id(book_name));
                    if !self
                        .is_unit_vector_sync_cache_valid_on_store(
                            book_name,
                            &scope,
                            book_revision,
                            headers.len(),
                            &mut report.diagnostics,
                        )
                        .await
                    {
                        let synced = self
                            .sync_unit_vectors_for_book_loaded(
                                book_name,
                                book_revision,
                                &headers,
                                &existing_by_uid,
                                None,
                                &HashMap::new(),
                                options.local_embedding_model,
                                None,
                                false,
                                &mut report.diagnostics,
                            )
                            .await?;
                        report.unit_vectors_synced += synced;
                    }
                }
                if !header_deferred_uids.is_empty()
                    && let Some(gov) = background_governance.as_ref()
                {
                    let deferred_count = header_deferred_uids.len();
                    gov.record_budget_deferred_entries_and_batches(deferred_count);
                    report.diagnostics.push(format!(
                        "offline_compiler bg_budget_deferred_summary [book={book_name} total_deferred={deferred_count} reason={}]",
                        header_budget_deferral_reason
                            .as_deref()
                            .unwrap_or("budget_cap")
                    ));
                }
                let skipped_count = headers.len();
                let book_is_sensory_pack =
                    existing_manifest.is_some_and(|m| m.book_role == "sensory_craft_pack");
                graph_candidates.push(BookGraphCandidate::Warm {
                    book_name: book_name.to_string(),
                    book_revision,
                    expected_book_revision,
                    headers,
                    existing_by_uid,
                    book_is_sensory_pack,
                });
                report.entries_skipped_cached += skipped_count;
                report.books_processed += 1;
                continue;
            }

            // Stage 3: Incremental entry-level path vs. full-book cold/fallback path.
            let mut preloaded_units: Option<(HashMap<i64, Vec<CompiledUnit>>, bool)> = None;
            let mut used_full_book_plan = false;

            let plan = if headers.is_empty() {
                // Live empty book (e.g. all entries deleted or manifest revision drifted).
                BookCompilePlan {
                    live_entries: Vec::new(),
                    cached_bundles: Vec::new(),
                    loaded_cached_entries: HashMap::new(),
                    to_compile: Vec::new(),
                    skipped_cached: 0,
                    has_existing_units: false,
                }
            } else {
                let can_try_incremental = !options.force_recompile
                    && existing_manifest.is_some()
                    && !unchanged_headers.is_empty()
                    && dirty_headers.len() < headers.len();

                let incremental_plan = if can_try_incremental {
                    self.try_build_incremental_book_plan(
                        book_name,
                        &book_slice,
                        &unchanged_headers,
                        &dirty_headers,
                        &deleted_uids,
                        &existing_by_uid,
                        book_forced_uids,
                        options,
                        llm.is_some(),
                        background_governance.as_ref(),
                        now_ms,
                        &mut preloaded_units,
                    )
                    .await?
                } else {
                    None
                };

                match incremental_plan {
                    Some(plan) => plan,
                    None => {
                        used_full_book_plan = true;
                        self.build_full_book_plan(
                            book_name,
                            &book_slice,
                            book_revision,
                            &existing_by_uid,
                            book_forced_uids,
                            options,
                            llm.is_some(),
                            background_governance.as_ref(),
                            now_ms,
                            preloaded_units,
                        )
                        .await?
                    }
                }
            };
            if used_full_book_plan {
                // Full-book planning re-classified every live entry from scratch, so any
                // preliminary header-stage deferrals will be settled authoritatively from task
                // outcomes below without double-counting.
                header_deferred_uids.clear();
            }

            report.entries_skipped_cached += plan.skipped_cached;
            let BookCompilePlan {
                live_entries,
                cached_bundles,
                loaded_cached_entries,
                to_compile,
                has_existing_units,
                ..
            } = plan;

            // Concurrently run optional LLM semantic enrichment bounded by semaphore.
            // All LLM network calls complete strictly outside any storage transaction.
            let semaphore = Arc::new(Semaphore::new(concurrency));
            let mut tasks = Vec::with_capacity(to_compile.len());
            for PlannedCompileEntry {
                entry,
                local_bundle,
                eligible_for_llm,
                upgrade_only,
            } in to_compile
            {
                let sem = Arc::clone(&semaphore);
                let run_gov = background_governance.clone();
                tasks.push(async move {
                    if !eligible_for_llm {
                        return CompiledWorkItem {
                            entry: Some(entry),
                            bundle: local_bundle,
                            llm_semantic_extras: LlmSemanticExtras::default(),
                            used_llm: false,
                            applied_any_enrichment: false,
                            upgrade_only,
                            prompt_tokens: 0,
                            completion_tokens: 0,
                            diagnostics: Vec::new(),
                            governance_outcome: None,
                            budget_deferral_detail: None,
                            budget_deferral_reason: None,
                        };
                    }
                    let Some(client) = llm else {
                        return CompiledWorkItem {
                            entry: Some(entry),
                            bundle: local_bundle,
                            llm_semantic_extras: LlmSemanticExtras::default(),
                            used_llm: false,
                            applied_any_enrichment: false,
                            upgrade_only,
                            prompt_tokens: 0,
                            completion_tokens: 0,
                            diagnostics: Vec::new(),
                            governance_outcome: None,
                            budget_deferral_detail: None,
                            budget_deferral_reason: None,
                        };
                    };
                    if let Some(gov) = run_gov.as_ref() {
                        let entry_key = gov.entry_key_for_bundle(&entry, &local_bundle);
                        let gate = gov.check_entry_gate(&entry_key);
                        if gate != BackgroundEntryGate::Allow {
                            gov.record_skipped_gate(&entry_key, gate);
                            return CompiledWorkItem {
                                entry: Some(entry),
                                bundle: local_bundle,
                                llm_semantic_extras: LlmSemanticExtras::default(),
                                used_llm: false,
                                applied_any_enrichment: false,
                                upgrade_only,
                                prompt_tokens: 0,
                                completion_tokens: 0,
                                diagnostics: Vec::new(),
                                governance_outcome: None,
                                budget_deferral_detail: None,
                                budget_deferral_reason: None,
                            };
                        }
                    }
                    let _permit = sem.acquire_owned().await.ok();
                    let mut item = enrich_bundle_with_llm(
                        &entry,
                        local_bundle,
                        client,
                        run_gov.as_ref(),
                        upgrade_only,
                    )
                    .await;
                    item.entry = Some(entry);
                    item
                });
            }

            let work_results = join_all_ordered(tasks).await;

            let mut newly_compiled_bundles =
                Vec::<CompiledEntryBundle>::with_capacity(work_results.len());
            let mut unchanged_deferred_bundles = Vec::<CompiledEntryBundle>::new();
            let mut prefetched_entries = HashMap::<i64, WorldEntry>::new();
            let mut recompiled_uids = HashSet::<i64>::with_capacity(work_results.len());
            let mut llm_extras_by_uid = HashMap::<i64, LlmSemanticExtras>::new();
            let mut succeeded_governance_keys = Vec::<BackgroundEntryKey>::new();
            let mut manual_upgraded_uids = Vec::<i64>::new();
            let mut task_deferred_uids = HashSet::<i64>::new();
            let mut deferred_diag_samples = Vec::<String>::new();
            let mut first_task_deferral_reason: Option<String> = None;
            for item in work_results {
                let uid = item.bundle.entry.uid;
                header_deferred_uids.remove(&uid);
                if let Some(entry) = item.entry {
                    prefetched_entries.insert(entry.uid, entry);
                }
                if !item.llm_semantic_extras.aliases.is_empty()
                    || !item.llm_semantic_extras.dependencies.is_empty()
                {
                    llm_extras_by_uid.insert(uid, item.llm_semantic_extras);
                }
                report.diagnostics.extend(item.diagnostics);
                if let Some(detail) = item.budget_deferral_detail
                    && deferred_diag_samples.len() < MAX_BG_BUDGET_DEFERRED_DIAG_SAMPLES
                {
                    deferred_diag_samples.push(detail);
                }
                if first_task_deferral_reason.is_none()
                    && let Some(reason) = item.budget_deferral_reason
                {
                    first_task_deferral_reason = Some(reason);
                }
                report.llm_prompt_tokens += item.prompt_tokens;
                report.llm_completion_tokens += item.completion_tokens;

                let mut is_budget_deferred = false;
                if let (Some(gov), Some((entry_key, outcome))) =
                    (background_governance.as_ref(), item.governance_outcome)
                {
                    match outcome {
                        BackgroundEntryCompileOutcome::Succeeded => {
                            succeeded_governance_keys.push(entry_key);
                        }
                        BackgroundEntryCompileOutcome::Failed => {
                            let (failures, quarantined, backoff_ms) =
                                gov.record_entry_failure(&entry_key);
                            report.diagnostics.push(format!(
                                "offline_compiler bg_failure_isolated [{}#{} failures={failures} quarantined={quarantined} retry_after_ms={backoff_ms}]",
                                entry_key.book_name, entry_key.uid
                            ));
                        }
                        BackgroundEntryCompileOutcome::BudgetDeferred => {
                            is_budget_deferred = true;
                            task_deferred_uids.insert(uid);
                        }
                    }
                } else if background_governance.is_none() && item.used_llm {
                    manual_upgraded_uids.push(uid);
                }

                // Only skip SQLite persistence when `classify_entry_into_plan` proved via full
                // `is_entry_ir_fresh` that this was a pure LLM-upgrade task (`upgrade_only`) AND
                // no batch (live or cached) mutated the bundle (`!applied_any_enrichment`).
                // Entries with stale/propagated local IR or partial batch enrichment MUST persist.
                let unchanged_deferred_local = is_budget_deferred
                    && item.upgrade_only
                    && !item.used_llm
                    && !item.applied_any_enrichment;

                if unchanged_deferred_local {
                    report.entries_skipped_cached += 1;
                    unchanged_deferred_bundles.push(item.bundle);
                } else {
                    recompiled_uids.insert(uid);
                    if item.bundle.entry.audience != EntryAudience::Foreground {
                        report.entries_filtered_non_foreground += 1;
                    } else if item.used_llm {
                        report.entries_compiled_llm += 1;
                    } else {
                        report.entries_compiled_local += 1;
                    }
                    newly_compiled_bundles.push(item.bundle);
                }
            }
            let total_book_deferred = header_deferred_uids.len() + task_deferred_uids.len();
            if total_book_deferred > 0
                && let Some(gov) = background_governance.as_ref()
            {
                gov.record_budget_deferred_entries_and_batches(total_book_deferred);
                let emitted_samples = deferred_diag_samples.len();
                for detail in deferred_diag_samples {
                    report
                        .diagnostics
                        .push(format!("offline_compiler bg_budget_deferred [{detail}]"));
                }
                if total_book_deferred > emitted_samples {
                    let omitted = total_book_deferred.saturating_sub(emitted_samples);
                    let reason = first_task_deferral_reason
                        .as_deref()
                        .or(header_budget_deferral_reason.as_deref())
                        .unwrap_or("budget_cap");
                    report.diagnostics.push(format!(
                        "offline_compiler bg_budget_deferred_summary [book={book_name} total_deferred={total_book_deferred} omitted={omitted} reason={reason}]"
                    ));
                }
            }

            // Persist full per-entry IR losslessly (cross-entry skill deduplication runs
            // dynamically in-memory during online planning so deleting one entry never leaves
            // another cached entry empty).
            for bundle in &newly_compiled_bundles {
                report.units_produced += bundle.units.len();
                report.triples_produced += bundle.triples.len();
            }

            // Build an accurate book manifest combining cached + unchanged-deferred + newly compiled live bundles.
            let mut all_live_bundles = Vec::<CompiledEntryBundle>::with_capacity(
                cached_bundles.len()
                    + unchanged_deferred_bundles.len()
                    + newly_compiled_bundles.len(),
            );
            all_live_bundles.extend(cached_bundles);
            all_live_bundles.extend(unchanged_deferred_bundles);
            all_live_bundles.extend(newly_compiled_bundles.iter().cloned());

            let live_sha_by_uid: HashMap<i64, &str> = live_entries
                .iter()
                .map(|(uid, sha)| (*uid, sha.as_str()))
                .collect();
            let has_stale_entries = existing_by_uid.len() != live_entries.len()
                || existing_by_uid.iter().any(|(uid, rec)| {
                    live_sha_by_uid
                        .get(uid)
                        .is_none_or(|sha| *sha != rec.content_sha256.as_str())
                });

            if meta.is_none() && all_live_bundles.is_empty() {
                let needs_cleanup = !existing_by_uid.is_empty()
                    || has_existing_units
                    || !existing_manifests.is_empty();
                if needs_cleanup {
                    self.world_compiler_repository
                        .publish_compiled_book_snapshot(
                            book_name,
                            None,
                            &[],
                            Vec::new(),
                            BookManifestUpdate::Delete,
                        )
                        .await?;
                    changed_books.push(book_name.to_string());
                }
                self.invalidate_unit_vector_sync_cache_for_book(book_name);
                if vector_sync_enabled {
                    self.purge_unit_vectors_for_book(
                        book_name,
                        options.local_embedding_model,
                        needs_cleanup,
                        &mut report.diagnostics,
                    )
                    .await;
                }
            } else {
                let compiled_any_entries = !newly_compiled_bundles.is_empty();
                let manifest_matches = existing_manifests.first().is_some_and(|m| {
                    m.book_revision == book_revision
                        && m.compiled_entry_count == all_live_bundles.len()
                });
                let manifest_needs_update =
                    compiled_any_entries || has_stale_entries || !manifest_matches;
                let manifest_update = if manifest_needs_update {
                    BookManifestUpdate::Upsert(build_book_manifest(
                        book_name,
                        book_revision,
                        &all_live_bundles,
                        now_ms,
                    ))
                } else {
                    BookManifestUpdate::Keep
                };

                if compiled_any_entries
                    || has_stale_entries
                    || !matches!(manifest_update, BookManifestUpdate::Keep)
                {
                    self.world_compiler_repository
                        .publish_compiled_book_snapshot(
                            book_name,
                            expected_book_revision,
                            &live_entries,
                            newly_compiled_bundles,
                            manifest_update,
                        )
                        .await?;
                    self.invalidate_unit_vector_sync_cache_for_book(book_name);
                }

                // Only release succeeded batch caches & stale failure state AFTER storage
                // persistence succeeds, so transient storage errors never re-bill completed
                // batches.
                if let Some(gov) = background_governance.as_ref() {
                    for key in succeeded_governance_keys {
                        gov.record_entry_success(&key);
                    }
                } else {
                    for uid in manual_upgraded_uids {
                        self.background_llm_governance
                            .clear_entry_state_for_book_uid(book_name, uid);
                    }
                }

                if vector_sync_enabled && !is_book_epoch_superseded(book_name) {
                    let mut compiled_by_uid =
                        HashMap::<i64, CompiledEntryRecord>::with_capacity(all_live_bundles.len());
                    let mut all_units = Vec::<CompiledUnit>::new();
                    for bundle in &all_live_bundles {
                        compiled_by_uid.insert(bundle.entry.uid, bundle.entry.clone());
                        all_units.extend(bundle.units.iter().cloned());
                    }
                    let synced = self
                        .sync_unit_vectors_for_book_loaded(
                            book_name,
                            book_revision,
                            &headers,
                            &compiled_by_uid,
                            Some(&all_units),
                            &prefetched_entries,
                            options.local_embedding_model,
                            None,
                            false,
                            &mut report.diagnostics,
                        )
                        .await?;
                    report.unit_vectors_synced += synced;
                }

                let mut loaded_entries = loaded_cached_entries;
                loaded_entries.extend(prefetched_entries);

                let book_mutated =
                    compiled_any_entries || has_stale_entries || options.force_recompile;
                if book_mutated {
                    changed_books.push(book_name.to_string());
                }
                graph_candidates.push(BookGraphCandidate::Mutated {
                    book_name: book_name.to_string(),
                    book_revision,
                    expected_book_revision,
                    headers,
                    all_live_bundles,
                    loaded_entries,
                    recompiled_uids,
                    llm_extras_by_uid,
                    must_rebuild: book_mutated,
                });
            }

            report.books_processed += 1;
        }

        // Selective cross-scope invalidation BEFORE rebuilding the current scope's semantic
        // graphs so any cached `(other_book, other_scope_hash)` view referencing a mutated or
        // deleted book is monotonically invalidated without touching unrelated scopes or
        // invalidating views we are about to publish for the current scope.
        if !changed_books.is_empty() {
            self.world_compiler_repository
                .invalidate_book_scope_views_referencing(&changed_books)
                .await?;
        }

        let mut current_compile_scope_hash = String::new();
        if !graph_candidates.is_empty() {
            let live_scope_for_compile: Vec<String> = graph_candidates
                .iter()
                .filter_map(|c| match c {
                    BookGraphCandidate::Warm {
                        book_name, headers, ..
                    }
                    | BookGraphCandidate::Mutated {
                        book_name, headers, ..
                    } if !headers.is_empty() => {
                        let trimmed = book_name.trim();
                        (!trimmed.is_empty()).then(|| trimmed.to_string())
                    }
                    _ => None,
                })
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            current_compile_scope_hash = compute_scope_hash(&live_scope_for_compile);

            let rebuilt_alias_books = self
                .rebuild_semantic_graphs_for_books(
                    graph_candidates,
                    options.sync_unit_vectors,
                    options.local_embedding_model,
                    effective_model_epochs.as_ref(),
                    &mut report.diagnostics,
                )
                .await?;
            let mut newly_recovered_alias_books = Vec::<String>::new();
            for book in rebuilt_alias_books {
                if !changed_books.contains(&book) {
                    changed_books.push(book.clone());
                    newly_recovered_alias_books.push(book);
                }
            }
            if !newly_recovered_alias_books.is_empty() && seen_books.len() == 1 {
                self.world_compiler_repository
                    .invalidate_book_scope_views_referencing(&newly_recovered_alias_books)
                    .await?;
            }
        }

        if !changed_books.is_empty() {
            self.refresh_external_dependent_books_for_changed_targets(
                &changed_books,
                &seen_books,
                &current_compile_scope_hash,
                options.sync_unit_vectors,
                options.local_embedding_model,
                &mut report.diagnostics,
            )
            .await?;
        }

        Ok(report)
    }

    /// Incrementally synchronizes compiled unit-level dense vectors (`wi_units:{book}`) for one
    /// or more WorldInfo books using `local_model`.
    ///
    /// Returns immediately with `Ok(0)` when vector recall is not wired. Unchanged books perform
    /// zero entry-body reads and zero embedding calls; vector/embedder failures degrade gracefully
    /// into `diagnostics` without aborting compilation.
    pub async fn sync_unit_vectors_for_books(
        &self,
        book_names: &[String],
        local_model: LocalEmbeddingModel,
        diagnostics: &mut Vec<String>,
    ) -> Result<usize, ApplicationError> {
        self.sync_unit_vectors_for_books_with_dimension(book_names, local_model, None, diagnostics)
            .await
    }

    /// Incrementally synchronizes compiled unit-level dense vectors (`wi_units:{book}`) for one
    /// or more WorldInfo books using `local_model`, optionally targeting an exact embedding
    /// dimension partition (`target_dimension = Some(dim)`).
    ///
    /// When `target_dimension` is `Some(dim)`, completeness is verified specifically against
    /// `list_hashes_for_dimension(&scope, dim)`, automatically backfilling the `dim` partition
    /// even when all desired hashes already exist under an older dimension with zero book edits.
    pub async fn sync_unit_vectors_for_books_with_dimension(
        &self,
        book_names: &[String],
        local_model: LocalEmbeddingModel,
        target_dimension: Option<usize>,
        diagnostics: &mut Vec<String>,
    ) -> Result<usize, ApplicationError> {
        self.sync_unit_vectors_for_books_with_mode(
            book_names,
            local_model,
            target_dimension,
            false,
            diagnostics,
        )
        .await
    }

    pub(super) async fn sync_unit_vectors_for_books_with_mode(
        &self,
        book_names: &[String],
        local_model: LocalEmbeddingModel,
        target_dimension: Option<usize>,
        is_background: bool,
        diagnostics: &mut Vec<String>,
    ) -> Result<usize, ApplicationError> {
        if self.vector_repository().is_none() || self.embedding_service().is_none() {
            return Ok(0);
        }

        let mut total_synced = 0usize;
        let mut seen_books = HashSet::<String>::new();

        for raw_book in book_names {
            let book_name = raw_book.trim();
            if book_name.is_empty() || !seen_books.insert(book_name.to_string()) {
                continue;
            }
            total_synced += self
                .sync_unit_vectors_for_book(
                    book_name,
                    local_model,
                    target_dimension,
                    is_background,
                    diagnostics,
                )
                .await?;
        }

        Ok(total_synced)
    }

    /// Ensures IR-warm books have 100% complete, zero-stale `wi_units:{book}` indices for
    /// `local_model`. Uses the in-memory completeness cache (cross-checked against the vector
    /// store's hash count) to skip already-verified books with zero SQLite unit reads, zero body
    /// reads, and zero embedding calls, while automatically backfilling exact missing deltas after
    /// partial sync failures, edits made while auto-sync was off, or round-trip model switches.
    pub(super) async fn ensure_unit_vectors_complete_for_books(
        &self,
        books_with_revisions: &[(String, i64, usize)],
        local_model: LocalEmbeddingModel,
        diagnostics: &mut Vec<String>,
    ) -> Result<usize, ApplicationError> {
        if self.vector_repository().is_none() || self.embedding_service().is_none() {
            return Ok(0);
        }

        let ctx = self.embedding_context(local_model);
        let mut total_synced = 0usize;
        let mut seen_books = HashSet::<String>::new();

        for (raw_book, book_revision, header_count) in books_with_revisions {
            let book_name = raw_book.trim();
            if book_name.is_empty() || !seen_books.insert(book_name.to_string()) {
                continue;
            }
            let scope = ctx.scope(&unit_vector_collection_id(book_name));
            if self
                .is_unit_vector_sync_cache_valid_on_store(
                    book_name,
                    &scope,
                    *book_revision,
                    *header_count,
                    diagnostics,
                )
                .await
            {
                continue;
            }
            total_synced += self
                .sync_unit_vectors_for_book(book_name, local_model, None, false, diagnostics)
                .await?;
        }

        Ok(total_synced)
    }

    pub(super) async fn is_unit_vector_sync_cache_valid_on_store(
        &self,
        book_name: &str,
        scope: &VectorScope,
        book_revision: i64,
        header_count: usize,
        diagnostics: &mut Vec<String>,
    ) -> bool {
        let Some(vector_repo) = self.vector_repository() else {
            return false;
        };
        let Some(cached) =
            self.is_unit_vector_sync_cached(book_name, &scope.profile, book_revision, header_count)
        else {
            return false;
        };

        let store_hashes = match cached.verified_dimension {
            Some(dim) if cached.expected_unit_count > 0 => {
                vector_repo.list_hashes_for_dimension(scope, dim).await
            }
            _ => vector_repo.list_hashes(scope).await,
        };

        match store_hashes {
            Ok(hashes) => {
                let unique_count = hashes.into_iter().collect::<HashSet<i64>>().len();
                let valid = unique_count == cached.expected_unit_count;
                if !valid {
                    self.invalidate_unit_vector_sync_cache(book_name, &scope.profile);
                }
                valid
            }
            Err(DomainError::NotFound(_)) => {
                let valid = cached.expected_unit_count == 0;
                if !valid {
                    self.invalidate_unit_vector_sync_cache(book_name, &scope.profile);
                }
                valid
            }
            Err(err) => {
                self.invalidate_unit_vector_sync_cache(book_name, &scope.profile);
                push_unit_vector_degraded(diagnostics, book_name, &ApplicationError::from(err));
                true
            }
        }
    }

    async fn sync_unit_vectors_for_book(
        &self,
        book_name: &str,
        local_model: LocalEmbeddingModel,
        target_dimension: Option<usize>,
        is_background: bool,
        diagnostics: &mut Vec<String>,
    ) -> Result<usize, ApplicationError> {
        if self.vector_repository().is_none() || self.embedding_service().is_none() {
            return Ok(0);
        }

        let book_slice = [book_name.to_string()];
        let meta = self
            .world_info_repository
            .get_world_book_meta(book_name)
            .await?;
        let headers = self
            .world_info_repository
            .list_entry_headers_for_books(&book_slice)
            .await?;

        if meta.is_none() && headers.is_empty() {
            self.purge_unit_vectors_for_book(book_name, local_model, false, diagnostics)
                .await;
            return Ok(0);
        }

        let book_revision = meta.as_ref().map(|m| m.revision).unwrap_or(0);
        let compiled_by_uid: HashMap<i64, CompiledEntryRecord> = if headers.is_empty() {
            HashMap::new()
        } else {
            self.world_compiler_repository
                .list_compiled_entries(&book_slice)
                .await?
                .into_iter()
                .map(|rec| (rec.uid, rec))
                .collect()
        };

        self.sync_unit_vectors_for_book_loaded(
            book_name,
            book_revision,
            &headers,
            &compiled_by_uid,
            None,
            &HashMap::new(),
            local_model,
            target_dimension,
            is_background,
            diagnostics,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn sync_unit_vectors_for_book_loaded(
        &self,
        book_name: &str,
        book_revision: i64,
        headers: &[WorldEntryHeader],
        compiled_by_uid: &HashMap<i64, CompiledEntryRecord>,
        preloaded_units: Option<&[CompiledUnit]>,
        prefetched_entries: &HashMap<i64, WorldEntry>,
        local_model: LocalEmbeddingModel,
        target_dimension: Option<usize>,
        is_background: bool,
        diagnostics: &mut Vec<String>,
    ) -> Result<usize, ApplicationError> {
        let (Some(vector_repo), Some(embedding_service)) =
            (self.vector_repository(), self.embedding_service())
        else {
            return Ok(0);
        };

        let scope = self
            .embedding_context(local_model)
            .scope(&unit_vector_collection_id(book_name));
        let any_existing_hashes: HashSet<i64> = match vector_repo.list_hashes(&scope).await {
            Ok(hashes) => hashes.into_iter().collect(),
            Err(DomainError::NotFound(_)) => HashSet::new(),
            Err(err) => {
                self.invalidate_unit_vector_sync_cache(book_name, &scope.profile);
                push_unit_vector_degraded(diagnostics, book_name, &ApplicationError::from(err));
                return Ok(0);
            }
        };

        let mut eligible_headers_by_uid =
            HashMap::<i64, &WorldEntryHeader>::with_capacity(headers.len());
        for header in headers {
            if let Some(rec) = compiled_by_uid.get(&header.uid)
                && is_entry_eligible_for_unit_vector(header, rec)
            {
                eligible_headers_by_uid.insert(header.uid, header);
            }
        }

        if eligible_headers_by_uid.is_empty() {
            if !any_existing_hashes.is_empty() {
                if !self
                    .verify_background_revision_before_delete(
                        book_name,
                        book_revision,
                        &scope.profile,
                        is_background,
                        diagnostics,
                    )
                    .await
                {
                    return Ok(0);
                }
                let stale: Vec<i64> = any_existing_hashes.into_iter().collect();
                if let Err(err) = vector_repo.delete_hashes(&scope, &stale).await {
                    self.invalidate_unit_vector_sync_cache(book_name, &scope.profile);
                    push_unit_vector_degraded(diagnostics, book_name, &ApplicationError::from(err));
                    return Ok(0);
                }
            }
            self.maybe_mark_unit_vector_sync_complete(
                book_name,
                &scope.profile,
                book_revision,
                headers.len(),
                0,
                target_dimension,
                is_background,
                diagnostics,
            )
            .await;
            return Ok(0);
        }

        let units_cow: Cow<'_, [CompiledUnit]> = match preloaded_units {
            Some(units) => Cow::Borrowed(units),
            None => Cow::Owned(
                self.world_compiler_repository
                    .list_compiled_units(&[book_name.to_string()])
                    .await?,
            ),
        };

        let mut candidate_units: Vec<(&CompiledUnit, &WorldEntryHeader)> = units_cow
            .iter()
            .filter_map(|unit| {
                if unit.book_name != book_name {
                    return None;
                }
                let header = *eligible_headers_by_uid.get(&unit.uid)?;
                let rec = compiled_by_uid.get(&unit.uid)?;
                is_unit_eligible_for_unit_vector(unit, header, rec).then_some((unit, header))
            })
            .collect();
        candidate_units
            .sort_by(|(a, _), (b, _)| a.uid.cmp(&b.uid).then_with(|| a.unit_id.cmp(&b.unit_id)));

        let mut desired_units =
            Vec::<(i64, CompiledUnit, &WorldEntryHeader)>::with_capacity(candidate_units.len());
        let mut desired_hashes = HashSet::<i64>::with_capacity(candidate_units.len());
        for (unit, header) in candidate_units {
            let hash = compute_unit_vector_hash(unit, header);
            if desired_hashes.insert(hash) {
                desired_units.push((hash, unit.clone(), header));
            }
        }

        let stale: Vec<i64> = any_existing_hashes
            .iter()
            .copied()
            .filter(|h| !desired_hashes.contains(h))
            .collect();
        if !stale.is_empty() {
            if !self
                .verify_background_revision_before_delete(
                    book_name,
                    book_revision,
                    &scope.profile,
                    is_background,
                    diagnostics,
                )
                .await
            {
                return Ok(0);
            }
            if let Err(err) = vector_repo.delete_hashes(&scope, &stale).await {
                self.invalidate_unit_vector_sync_cache(book_name, &scope.profile);
                push_unit_vector_degraded(diagnostics, book_name, &ApplicationError::from(err));
                return Ok(0);
            }
        }

        if desired_units.is_empty() {
            self.maybe_mark_unit_vector_sync_complete(
                book_name,
                &scope.profile,
                book_revision,
                headers.len(),
                0,
                target_dimension,
                is_background,
                diagnostics,
            )
            .await;
            return Ok(0);
        }

        let already_synced_hashes: Cow<'_, HashSet<i64>> = match target_dimension {
            Some(dim) => match vector_repo.list_hashes_for_dimension(&scope, dim).await {
                Ok(hashes) => Cow::Owned(hashes.into_iter().collect()),
                Err(DomainError::NotFound(_)) => Cow::Owned(HashSet::new()),
                Err(err) => {
                    self.invalidate_unit_vector_sync_cache(book_name, &scope.profile);
                    push_unit_vector_degraded(diagnostics, book_name, &ApplicationError::from(err));
                    return Ok(0);
                }
            },
            None => Cow::Borrowed(&any_existing_hashes),
        };

        let mut pending_indices = Vec::<usize>::new();
        let mut queued = HashSet::<usize>::new();
        for (idx, (hash, _, _)) in desired_units.iter().enumerate() {
            if !already_synced_hashes.contains(hash) && queued.insert(idx) {
                pending_indices.push(idx);
            }
        }

        // Warm No-Op fast path: every live desired unit hash is already indexed (in
        // `target_dimension` if specified) -> zero body reads and zero local embedding calls.
        if pending_indices.is_empty() {
            self.maybe_mark_unit_vector_sync_complete(
                book_name,
                &scope.profile,
                book_revision,
                headers.len(),
                desired_units.len(),
                target_dimension,
                is_background,
                diagnostics,
            )
            .await;
            return Ok(0);
        }

        let mut fetched_entries = HashMap::<i64, WorldEntry>::new();
        let initial_missing_keys = collect_unloaded_unit_keys(
            book_name,
            &pending_indices,
            &desired_units,
            prefetched_entries,
            &fetched_entries,
        );
        if !initial_missing_keys.is_empty() {
            let loaded = self
                .world_info_repository
                .get_entries_by_keys(&initial_missing_keys)
                .await?;
            for entry in loaded {
                fetched_entries.insert(entry.uid, entry);
            }
        }

        // When `target_dimension` is `None` and prior vectors existed in this scope, probe
        // `list_hashes_for_dimension(&scope, active_dim)` after the first successful batch so
        // write-time dimension switches also self-heal all untouched desired units.
        let mut dim_checked = target_dimension.is_some() || any_existing_hashes.is_empty();
        let mut synced_total = 0usize;
        let mut observed_dim: Option<usize> = None;
        let mut had_error = false;
        let mut skipped_missing_entry = false;
        let mut aborted_stale = false;
        let mut skipped_empty_text = 0usize;
        let mut cursor = 0usize;
        let batch_size = if is_background {
            BACKGROUND_UNIT_VECTOR_EMBED_BATCH_SIZE
        } else {
            UNIT_VECTOR_EMBED_BATCH_SIZE
        };

        while cursor < pending_indices.len() {
            if is_background {
                tokio::task::yield_now().await;
                self.wait_for_foreground_idle().await;
                if cursor > 0 {
                    match self
                        .verify_background_book_revision_fresh(
                            book_name,
                            book_revision,
                            &scope.profile,
                            diagnostics,
                        )
                        .await
                    {
                        Ok(true) => {}
                        Ok(false) => {
                            aborted_stale = true;
                            break;
                        }
                        Err(err) => {
                            had_error = true;
                            push_unit_vector_degraded(diagnostics, book_name, &err);
                            break;
                        }
                    }
                }
            }

            let batch_end = (cursor + batch_size).min(pending_indices.len());
            let mut batch_meta = Vec::<(i64, String, i64)>::with_capacity(batch_end - cursor);
            let mut batch_texts = Vec::<String>::with_capacity(batch_end - cursor);

            for &idx in &pending_indices[cursor..batch_end] {
                let (hash, ref unit, _) = desired_units[idx];
                let Some(entry) = prefetched_entries
                    .get(&unit.uid)
                    .or_else(|| fetched_entries.get(&unit.uid))
                else {
                    skipped_missing_entry = true;
                    continue;
                };
                let text = build_unit_embedding_text(unit, entry);
                if text.trim().is_empty() {
                    skipped_empty_text += 1;
                    continue;
                }
                batch_meta.push((hash, unit.unit_id.clone(), unit.uid));
                batch_texts.push(text);
            }
            cursor = batch_end;

            if batch_texts.is_empty() {
                continue;
            }

            let embeddings = match self
                .embed_units(embedding_service, local_model, batch_texts, false)
                .await
            {
                Ok(vecs) => vecs,
                Err(err) => {
                    had_error = true;
                    push_unit_vector_degraded(diagnostics, book_name, &err);
                    break;
                }
            };

            // Check revision after embedding and before upserting (plus before marking sync
            // complete) to close the single-batch and final-batch stale-revision window.
            // Strict linearizability against concurrent writes would require versioned
            // conditional upserts at the vector storage layer.
            if is_background {
                match self
                    .verify_background_book_revision_fresh(
                        book_name,
                        book_revision,
                        &scope.profile,
                        diagnostics,
                    )
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        aborted_stale = true;
                        break;
                    }
                    Err(err) => {
                        had_error = true;
                        push_unit_vector_degraded(diagnostics, book_name, &err);
                        break;
                    }
                }
            }

            if embeddings.len() != batch_meta.len() {
                had_error = true;
                push_unit_vector_degraded(
                    diagnostics,
                    book_name,
                    &ApplicationError::InternalError(format!(
                        "embedding batch count mismatch: expected {}, got {}",
                        batch_meta.len(),
                        embeddings.len()
                    )),
                );
                break;
            }

            let Some(active_dim) = embeddings.first().map(Vec::len).filter(|&d| d > 0) else {
                had_error = true;
                push_unit_vector_degraded(
                    diagnostics,
                    book_name,
                    &ApplicationError::InternalError(
                        "embedder returned empty vector dimension".to_string(),
                    ),
                );
                break;
            };
            observed_dim = Some(active_dim);
            if target_dimension.is_some_and(|td| td != active_dim) {
                dim_checked = false;
            }

            let records: Vec<VectorRecord> = batch_meta
                .into_iter()
                .zip(embeddings)
                .map(|((hash, unit_id, uid), embedding)| VectorRecord {
                    metadata: VectorMetadata {
                        hash,
                        text: unit_id,
                        index: uid,
                    },
                    embedding,
                })
                .collect();
            let batch_count = records.len();

            if let Err(err) = vector_repo.upsert(&scope, records).await {
                had_error = true;
                push_unit_vector_degraded(diagnostics, book_name, &ApplicationError::from(err));
                break;
            }
            synced_total += batch_count;

            if !dim_checked {
                dim_checked = true;
                let dim_hashes: HashSet<i64> = match vector_repo
                    .list_hashes_for_dimension(&scope, active_dim)
                    .await
                {
                    Ok(hashes) => hashes.into_iter().collect(),
                    Err(DomainError::NotFound(_)) => HashSet::new(),
                    Err(err) => {
                        had_error = true;
                        push_unit_vector_degraded(
                            diagnostics,
                            book_name,
                            &ApplicationError::from(err),
                        );
                        break;
                    }
                };

                let mut extra_indices = Vec::<usize>::new();
                for (idx, (hash, _, _)) in desired_units.iter().enumerate() {
                    if !queued.contains(&idx) && !dim_hashes.contains(hash) && queued.insert(idx) {
                        extra_indices.push(idx);
                    }
                }
                if !extra_indices.is_empty() {
                    let extra_keys = collect_unloaded_unit_keys(
                        book_name,
                        &extra_indices,
                        &desired_units,
                        prefetched_entries,
                        &fetched_entries,
                    );
                    if !extra_keys.is_empty() {
                        let loaded = self
                            .world_info_repository
                            .get_entries_by_keys(&extra_keys)
                            .await?;
                        for entry in loaded {
                            fetched_entries.insert(entry.uid, entry);
                        }
                    }
                    pending_indices.extend(extra_indices);
                }
            }
        }

        if had_error || skipped_missing_entry || aborted_stale {
            self.invalidate_unit_vector_sync_cache(book_name, &scope.profile);
        } else {
            let verified_dim = observed_dim.or(target_dimension);
            let expected_count = desired_units.len().saturating_sub(skipped_empty_text);
            self.maybe_mark_unit_vector_sync_complete(
                book_name,
                &scope.profile,
                book_revision,
                headers.len(),
                expected_count,
                verified_dim,
                is_background,
                diagnostics,
            )
            .await;
        }

        Ok(synced_total)
    }

    async fn verify_background_revision_before_delete(
        &self,
        book_name: &str,
        start_revision: i64,
        scope_profile: &str,
        is_background: bool,
        diagnostics: &mut Vec<String>,
    ) -> bool {
        if !is_background {
            return true;
        }
        match self
            .verify_background_book_revision_fresh(
                book_name,
                start_revision,
                scope_profile,
                diagnostics,
            )
            .await
        {
            Ok(true) => true,
            Ok(false) => false,
            Err(err) => {
                self.invalidate_unit_vector_sync_cache(book_name, scope_profile);
                push_unit_vector_degraded(diagnostics, book_name, &err);
                false
            }
        }
    }

    async fn verify_background_book_revision_fresh(
        &self,
        book_name: &str,
        start_revision: i64,
        scope_profile: &str,
        diagnostics: &mut Vec<String>,
    ) -> Result<bool, ApplicationError> {
        match self
            .world_info_repository
            .get_world_book_meta(book_name)
            .await
        {
            Ok(Some(latest_meta)) if latest_meta.revision == start_revision => Ok(true),
            Ok(latest_meta) => {
                let latest_rev = latest_meta.map(|m| m.revision);
                diagnostics.push(format!(
                    "vector: background_sync_aborted_stale[{book_name}] (start_rev={start_revision}, latest_rev={latest_rev:?})"
                ));
                self.invalidate_unit_vector_sync_cache(book_name, scope_profile);
                Ok(false)
            }
            Err(err) => Err(ApplicationError::from(err)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn maybe_mark_unit_vector_sync_complete(
        &self,
        book_name: &str,
        scope_profile: &str,
        book_revision: i64,
        header_count: usize,
        expected_unit_count: usize,
        verified_dimension: Option<usize>,
        is_background: bool,
        diagnostics: &mut Vec<String>,
    ) {
        if is_background {
            match self
                .verify_background_book_revision_fresh(
                    book_name,
                    book_revision,
                    scope_profile,
                    diagnostics,
                )
                .await
            {
                Ok(true) => {}
                Ok(false) => return,
                Err(err) => {
                    self.invalidate_unit_vector_sync_cache(book_name, scope_profile);
                    push_unit_vector_degraded(diagnostics, book_name, &err);
                    return;
                }
            }
        }
        self.mark_unit_vector_sync_complete(
            book_name,
            scope_profile,
            book_revision,
            header_count,
            expected_unit_count,
            verified_dimension,
        );
    }

    async fn purge_unit_vectors_for_book(
        &self,
        book_name: &str,
        local_model: LocalEmbeddingModel,
        force_purge: bool,
        diagnostics: &mut Vec<String>,
    ) {
        self.invalidate_unit_vector_sync_cache_for_book(book_name);
        let Some(vector_repo) = self.vector_repository() else {
            return;
        };
        if self.embedding_service().is_none() {
            return;
        }
        let collection_id = unit_vector_collection_id(book_name);
        let should_purge = if force_purge {
            true
        } else {
            let scope = self.embedding_context(local_model).scope(&collection_id);
            match vector_repo.list_hashes(&scope).await {
                Ok(hashes) => !hashes.is_empty(),
                Err(err) => {
                    push_unit_vector_degraded(diagnostics, book_name, &ApplicationError::from(err));
                    return;
                }
            }
        };
        if should_purge && let Err(err) = vector_repo.purge_collection(&collection_id).await {
            push_unit_vector_degraded(diagnostics, book_name, &ApplicationError::from(err));
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn try_build_incremental_book_plan(
        &self,
        book_name: &str,
        book_slice: &[String; 1],
        unchanged_headers: &[&WorldEntryHeader],
        dirty_headers: &[&WorldEntryHeader],
        deleted_uids: &[i64],
        existing_by_uid: &HashMap<i64, CompiledEntryRecord>,
        forced_uids: Option<&HashSet<i64>>,
        options: &CompileBooksOptions,
        has_llm: bool,
        background_governance: Option<&BackgroundRunGovernance>,
        now_ms: i64,
        preloaded_units: &mut Option<(HashMap<i64, Vec<CompiledUnit>>, bool)>,
    ) -> Result<Option<BookCompilePlan>, ApplicationError> {
        let existing_units = self
            .world_compiler_repository
            .list_compiled_units(book_slice)
            .await?;
        let has_existing_units = !existing_units.is_empty();
        let mut existing_units_by_uid = HashMap::<i64, Vec<CompiledUnit>>::new();
        for unit in existing_units {
            existing_units_by_uid
                .entry(unit.uid)
                .or_default()
                .push(unit);
        }

        // Verify persisted units of unchanged entries stay structurally consistent with headers.
        for header in unchanged_headers {
            let Some(existing) = existing_by_uid.get(&header.uid) else {
                *preloaded_units = Some((existing_units_by_uid, has_existing_units));
                return Ok(None);
            };
            let units = existing_units_by_uid
                .get(&header.uid)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if !is_unchanged_cached_units_consistent(header, existing, units) {
                *preloaded_units = Some((existing_units_by_uid, has_existing_units));
                return Ok(None);
            }
        }

        let book_has_sensory_title = book_has_sensory_title_cue(book_name);

        // Compute the previous snapshot's exact sensory-pack propagation state without reading
        // any unchanged entry bodies.
        let mut old_fg_total = 0usize;
        let mut old_sensory_count = 0usize;
        let mut old_sensory_by_uid = HashMap::<i64, bool>::with_capacity(existing_by_uid.len());
        for (uid, rec) in existing_by_uid {
            let units = existing_units_by_uid.remove(uid).unwrap_or_default();
            let (is_sensory, units) = is_record_sensory_craft(rec, units);
            if !units.is_empty() {
                existing_units_by_uid.insert(*uid, units);
            }
            old_sensory_by_uid.insert(*uid, is_sensory);
            if is_foreground_countable(rec) {
                old_fg_total += 1;
                if is_sensory {
                    old_sensory_count += 1;
                }
            }
        }
        let was_propagated =
            should_propagate_sensory_pack(book_has_sensory_title, old_fg_total, old_sensory_count);

        // Deleting any entry from an already-propagated sensory pack could drop its native sensory
        // ratio below the 60% threshold or count below minimum; fall back before fetching bodies.
        if was_propagated && !deleted_uids.is_empty() {
            *preloaded_units = Some((existing_units_by_uid, has_existing_units));
            return Ok(None);
        }

        // Batch-load ONLY dirty entries' full bodies.
        let dirty_entries: Vec<WorldEntry> = if dirty_headers.is_empty() {
            Vec::new()
        } else {
            let dirty_keys: Vec<(String, i64)> = dirty_headers
                .iter()
                .map(|h| (book_name.to_string(), h.uid))
                .collect();
            let fetched = self
                .world_info_repository
                .get_entries_by_keys(&dirty_keys)
                .await?;
            let mut by_uid: HashMap<i64, WorldEntry> =
                fetched.into_iter().map(|e| (e.uid, e)).collect();
            let mut ordered = Vec::with_capacity(dirty_headers.len());
            for header in dirty_headers {
                let Some(entry) = by_uid.remove(&header.uid) else {
                    // Concurrent deletion between header scan and body load; fall back cleanly.
                    *preloaded_units = Some((existing_units_by_uid, has_existing_units));
                    return Ok(None);
                };
                ordered.push(entry);
            }
            ordered
        };

        let mut dirty_pairs: Vec<(WorldEntry, CompiledEntryBundle)> = dirty_entries
            .into_iter()
            .map(|entry| {
                let bundle = compile_entry_locally(&entry, now_ms);
                (entry, bundle)
            })
            .collect();

        // Book-level sensory-pack propagation consistency guard (guarantees zero drift from
        // `compile_book_locally`).
        if was_propagated {
            let safe_to_keep_propagated = dirty_pairs.iter().all(|(entry, local_bundle)| {
                let old_rec = existing_by_uid.get(&entry.uid);
                let was_fg = old_rec.is_some_and(is_foreground_countable);
                let was_sensory = old_sensory_by_uid.get(&entry.uid).copied().unwrap_or(false);
                let now_fg = is_foreground_countable(&local_bundle.entry);
                let now_sensory = is_sensory_craft_entry_bundle(local_bundle);
                now_sensory || (!was_fg && !now_fg) || (was_fg && !was_sensory && now_fg)
            });
            if !safe_to_keep_propagated {
                *preloaded_units = Some((existing_units_by_uid, has_existing_units));
                return Ok(None);
            }
            for (entry, local_bundle) in &mut dirty_pairs {
                apply_sensory_pack_propagation_to_bundle(entry, local_bundle);
            }
        } else {
            let mut new_fg_total = 0usize;
            let mut new_sensory_count = 0usize;
            for header in unchanged_headers {
                if let Some(rec) = existing_by_uid.get(&header.uid)
                    && is_foreground_countable(rec)
                {
                    new_fg_total += 1;
                    if old_sensory_by_uid
                        .get(&header.uid)
                        .copied()
                        .unwrap_or(false)
                    {
                        new_sensory_count += 1;
                    }
                }
            }
            for (_, local_bundle) in &dirty_pairs {
                if is_foreground_countable(&local_bundle.entry) {
                    new_fg_total += 1;
                    if is_sensory_craft_entry_bundle(local_bundle) {
                        new_sensory_count += 1;
                    }
                }
            }
            if should_propagate_sensory_pack(
                book_has_sensory_title,
                new_fg_total,
                new_sensory_count,
            ) {
                // Book just crossed into sensory-pack propagation: fall back to full-book compile
                // so previously cached ambiguous entries receive `:sensory_rule` propagation too.
                *preloaded_units = Some((existing_units_by_uid, has_existing_units));
                return Ok(None);
            }
        }

        let total_live = unchanged_headers.len() + dirty_pairs.len();
        let mut live_entries = Vec::<(i64, String)>::with_capacity(total_live);
        let mut cached_bundles = Vec::<CompiledEntryBundle>::with_capacity(unchanged_headers.len());
        let mut loaded_cached_entries = HashMap::<i64, WorldEntry>::new();
        let mut to_compile = Vec::<PlannedCompileEntry>::with_capacity(dirty_pairs.len());
        let mut skipped_cached = 0usize;

        for header in unchanged_headers {
            let existing = existing_by_uid
                .get(&header.uid)
                .expect("unchanged header must exist in existing_by_uid");
            live_entries.push((existing.uid, existing.content_sha256.clone()));
            let units = existing_units_by_uid
                .remove(&header.uid)
                .unwrap_or_default();
            cached_bundles.push(CompiledEntryBundle {
                entry: existing.clone(),
                units,
                triples: Vec::new(),
            });
            skipped_cached += 1;
        }

        for (entry, local_bundle) in dirty_pairs {
            classify_entry_into_plan(
                entry,
                local_bundle,
                existing_by_uid,
                &mut existing_units_by_uid,
                forced_uids,
                options,
                has_llm,
                background_governance,
                &mut live_entries,
                &mut cached_bundles,
                &mut loaded_cached_entries,
                &mut to_compile,
                &mut skipped_cached,
            );
        }

        Ok(Some(BookCompilePlan {
            live_entries,
            cached_bundles,
            loaded_cached_entries,
            to_compile,
            skipped_cached,
            has_existing_units,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    async fn build_full_book_plan(
        &self,
        book_name: &str,
        book_slice: &[String; 1],
        book_revision: i64,
        existing_by_uid: &HashMap<i64, CompiledEntryRecord>,
        forced_uids: Option<&HashSet<i64>>,
        options: &CompileBooksOptions,
        has_llm: bool,
        background_governance: Option<&BackgroundRunGovernance>,
        now_ms: i64,
        preloaded_units: Option<(HashMap<i64, Vec<CompiledUnit>>, bool)>,
    ) -> Result<BookCompilePlan, ApplicationError> {
        let entries = self.world_info_repository.list_entries(book_name).await?;
        let (mut existing_units_by_uid, has_existing_units) = match preloaded_units {
            Some(loaded) => loaded,
            None => {
                let existing_units = self
                    .world_compiler_repository
                    .list_compiled_units(book_slice)
                    .await?;
                let has_any = !existing_units.is_empty();
                let mut grouped = HashMap::<i64, Vec<CompiledUnit>>::new();
                for unit in existing_units {
                    grouped.entry(unit.uid).or_default().push(unit);
                }
                (grouped, has_any)
            }
        };

        let (local_bundles, _) = compile_book_locally(book_name, book_revision, &entries, now_ms);

        let mut live_entries = Vec::<(i64, String)>::with_capacity(entries.len());
        let mut cached_bundles = Vec::<CompiledEntryBundle>::new();
        let mut loaded_cached_entries = HashMap::<i64, WorldEntry>::new();
        let mut to_compile = Vec::<PlannedCompileEntry>::new();
        let mut skipped_cached = 0usize;

        for (entry, local_bundle) in entries.into_iter().zip(local_bundles) {
            classify_entry_into_plan(
                entry,
                local_bundle,
                existing_by_uid,
                &mut existing_units_by_uid,
                forced_uids,
                options,
                has_llm,
                background_governance,
                &mut live_entries,
                &mut cached_bundles,
                &mut loaded_cached_entries,
                &mut to_compile,
                &mut skipped_cached,
            );
        }

        Ok(BookCompilePlan {
            live_entries,
            cached_bundles,
            loaded_cached_entries,
            to_compile,
            skipped_cached,
            has_existing_units,
        })
    }

    /// Rebuilds semantic graphs (entity aliases, intra-book stable edges, multi-scope cross-book
    /// views, and atomic completion states) for all books in `candidates` that mutated, lack a
    /// valid persisted `CompiledBookScopeView` for the mounted scope, drifted in
    /// `corpus_aliases_digest`, or need inline vector linking under `local_embedding_model`.
    ///
    /// Returns the list of book names whose entity aliases were rebuilt or recovered during this
    /// pass (pure cross-scope warm switches reuse intact aliases/intra-book graphs without
    /// invalidating sibling scopes).
    async fn rebuild_semantic_graphs_for_books(
        &self,
        candidates: Vec<BookGraphCandidate>,
        allow_inline_vector_linking: bool,
        local_embedding_model: LocalEmbeddingModel,
        expected_model_epochs: Option<&HashMap<String, u64>>,
        diagnostics: &mut Vec<String>,
    ) -> Result<Vec<String>, ApplicationError> {
        struct PreparedGraphEntry {
            entry: WorldEntry,
            bundle: CompiledEntryBundle,
            canonical_name: String,
            aliases: Vec<CompiledEntityAlias>,
            llm_dependencies: Vec<LlmExtractedDependency>,
            was_recompiled_this_pass: bool,
            has_body_aliases: bool,
        }

        struct PreparedGraphBook {
            book_name: String,
            book_revision: i64,
            expected_book_revision: Option<i64>,
            expected_book_graph_generation: i64,
            expected_scope_generation: i64,
            expected_scope_books: Vec<String>,
            expected_scope_hash: String,
            reuse_aliases: bool,
            reuse_intra_edges: bool,
            preserved_intra_vector_profile: String,
            headers: Vec<WorldEntryHeader>,
            sha_by_uid: HashMap<i64, String>,
            entries: Vec<PreparedGraphEntry>,
            prior_llm_edges: Vec<CompiledDependencyEdge>,
        }

        enum DeferredIntactCandidate {
            Warm {
                book_name: String,
                book_revision: i64,
                expected_book_revision: Option<i64>,
                headers: Vec<WorldEntryHeader>,
                existing_by_uid: HashMap<i64, CompiledEntryRecord>,
                sha_by_uid: HashMap<i64, String>,
                existing_aliases: Vec<CompiledEntityAlias>,
                existing_graph_state: Option<CompiledBookGraphState>,
                existing_scope_view: Option<CompiledBookScopeView>,
            },
            UnchangedMutated {
                book_name: String,
                book_revision: i64,
                expected_book_revision: Option<i64>,
                headers: Vec<WorldEntryHeader>,
                all_live_bundles: Vec<CompiledEntryBundle>,
                loaded_entries: HashMap<i64, WorldEntry>,
                llm_extras_by_uid: HashMap<i64, LlmSemanticExtras>,
                sha_by_uid: HashMap<i64, String>,
                existing_aliases: Vec<CompiledEntityAlias>,
                existing_graph_state: Option<CompiledBookGraphState>,
                existing_scope_view: Option<CompiledBookScopeView>,
            },
        }

        if candidates.is_empty() {
            return Ok(Vec::new());
        }

        let requested_model_profile = self.embedding_service().map(|_| {
            self.embedding_context(local_embedding_model)
                .scope("")
                .profile
        });
        let current_model_profile = if allow_inline_vector_linking {
            requested_model_profile.clone()
        } else {
            None
        };

        let scoped_book_names: HashSet<String> = candidates
            .iter()
            .map(|c| match c {
                BookGraphCandidate::Warm { book_name, .. }
                | BookGraphCandidate::Mutated { book_name, .. } => book_name.clone(),
            })
            .collect();
        let snapshot_revisions_by_book: HashMap<String, Option<i64>> = candidates
            .iter()
            .map(|c| match c {
                BookGraphCandidate::Warm {
                    book_name,
                    expected_book_revision,
                    ..
                }
                | BookGraphCandidate::Mutated {
                    book_name,
                    expected_book_revision,
                    ..
                } => (book_name.clone(), *expected_book_revision),
            })
            .collect();
        let live_scope_books: Vec<String> = candidates
            .iter()
            .filter_map(|c| match c {
                BookGraphCandidate::Warm {
                    book_name, headers, ..
                }
                | BookGraphCandidate::Mutated {
                    book_name, headers, ..
                } if !headers.is_empty() => {
                    let trimmed = book_name.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_string())
                }
                _ => None,
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let live_scope_hash = compute_scope_hash(&live_scope_books);

        // Snapshot-before-read CAS: batch-load BOTH `world_ir_book_graph_state` AND
        // `world_ir_book_scope_views` for ALL candidate books BEFORE reading any aliases, units,
        // or dependencies so every publish executes under monotonic scope-view generation CAS.
        let all_candidate_books: Vec<String> = candidates
            .iter()
            .map(|c| match c {
                BookGraphCandidate::Warm { book_name, .. }
                | BookGraphCandidate::Mutated { book_name, .. } => book_name.clone(),
            })
            .collect();
        let mut graph_state_by_book = HashMap::<String, CompiledBookGraphState>::new();
        if !all_candidate_books.is_empty() {
            for state in self
                .world_compiler_repository
                .list_book_graph_states(&all_candidate_books)
                .await?
            {
                graph_state_by_book.insert(state.book_name.clone(), state);
            }
        }

        let mut non_empty_candidate_books = Vec::<String>::new();
        let mut empty_candidate_books = Vec::<String>::new();
        for c in &candidates {
            match c {
                BookGraphCandidate::Warm {
                    book_name, headers, ..
                }
                | BookGraphCandidate::Mutated {
                    book_name, headers, ..
                } => {
                    if headers.is_empty() {
                        empty_candidate_books.push(book_name.clone());
                    } else {
                        non_empty_candidate_books.push(book_name.clone());
                    }
                }
            }
        }
        let mut scope_view_by_book = HashMap::<String, CompiledBookScopeView>::new();
        if !non_empty_candidate_books.is_empty() && !live_scope_hash.is_empty() {
            for view in self
                .world_compiler_repository
                .list_book_scope_views(&non_empty_candidate_books, &live_scope_hash)
                .await?
            {
                scope_view_by_book.insert(view.book_name.clone(), view);
            }
        }
        for empty_book in &empty_candidate_books {
            let empty_scope = canonical_scope_books(empty_book, &[] as &[String]);
            let empty_hash = compute_scope_hash(&empty_scope);
            if !empty_hash.is_empty() {
                for view in self
                    .world_compiler_repository
                    .list_book_scope_views(std::slice::from_ref(empty_book), &empty_hash)
                    .await?
                {
                    scope_view_by_book.insert(view.book_name.clone(), view);
                }
            }
        }

        // Batch-load persisted entity aliases for all warm books and any mutated books with
        // unchanged (non-recompiled) entries so persisted `alias_source == "llm"` aliases survive
        // even when unchanged entry bodies were loaded for cache verification.
        let alias_preload_books: Vec<String> = candidates
            .iter()
            .filter_map(|c| match c {
                BookGraphCandidate::Warm { book_name, .. } => Some(book_name.clone()),
                BookGraphCandidate::Mutated {
                    book_name,
                    must_rebuild,
                    all_live_bundles,
                    recompiled_uids,
                    ..
                } => {
                    let needs_persisted = !must_rebuild
                        || all_live_bundles
                            .iter()
                            .any(|b| !recompiled_uids.contains(&b.entry.uid));
                    needs_persisted.then(|| book_name.clone())
                }
            })
            .collect();
        let mut preloaded_aliases_by_book = HashMap::<String, Vec<CompiledEntityAlias>>::new();
        if !alias_preload_books.is_empty() {
            for alias in self
                .world_compiler_repository
                .list_compiled_entity_aliases(&alias_preload_books)
                .await?
            {
                preloaded_aliases_by_book
                    .entry(alias.book_name.clone())
                    .or_default()
                    .push(alias);
            }
        }

        // Pass 1: Prepare all books whose own aliases may have changed or whose persisted
        // completion state is missing/revision-stale (full recovery / mutated books).
        // Intact warm books are deferred to Pass 2 once the final corpus alias digest is known.
        let mut prepared_books = Vec::<PreparedGraphBook>::new();
        let mut deferred_intact = Vec::<DeferredIntactCandidate>::new();

        for candidate in candidates {
            match candidate {
                BookGraphCandidate::Warm {
                    book_name,
                    book_revision,
                    expected_book_revision,
                    headers,
                    existing_by_uid,
                    book_is_sensory_pack,
                } => {
                    let existing_aliases = deduplicate_and_sort_aliases(
                        preloaded_aliases_by_book
                            .remove(&book_name)
                            .unwrap_or_default(),
                    );
                    let existing_graph_state = graph_state_by_book.remove(&book_name);
                    let existing_scope_view = scope_view_by_book.remove(&book_name);
                    let expected_scope_generation = existing_scope_view
                        .as_ref()
                        .map(|v| v.graph_generation)
                        .unwrap_or(0);
                    let expected_scope_books = if headers.is_empty() {
                        canonical_scope_books(&book_name, &[] as &[String])
                    } else {
                        canonical_scope_books(&book_name, &live_scope_books)
                    };
                    let expected_scope_hash = compute_scope_hash(&expected_scope_books);
                    let sha_by_uid: HashMap<i64, String> = existing_by_uid
                        .iter()
                        .map(|(uid, rec)| (*uid, rec.content_sha256.clone()))
                        .collect();

                    let has_potentially_eligible = !book_is_sensory_pack
                        && headers.iter().any(|header| {
                            !header.disabled
                                && existing_by_uid
                                    .get(&header.uid)
                                    .is_some_and(is_record_eligible_for_semantic_graph_header_only)
                        });
                    let book_state_intact = existing_graph_state.as_ref().is_some_and(|state| {
                        state.is_complete() && state.book_revision == book_revision
                    });
                    let scope_view_intact = existing_scope_view.as_ref().is_some_and(|view| {
                        view.is_complete() && view.book_revision == book_revision
                    });
                    let self_state_intact = book_state_intact || scope_view_intact;
                    let aliases_intact = !has_potentially_eligible || !existing_aliases.is_empty();

                    if self_state_intact && aliases_intact {
                        deferred_intact.push(DeferredIntactCandidate::Warm {
                            book_name,
                            book_revision,
                            expected_book_revision,
                            headers,
                            existing_by_uid,
                            sha_by_uid,
                            existing_aliases,
                            existing_graph_state,
                            existing_scope_view,
                        });
                        continue;
                    }

                    // Full Warm Recovery (`WarmBackfill`): missing/stale completion state or wiped
                    // aliases (e.g. crash after IR publish or v15 self-heal). Re-extracts all
                    // eligible entries' aliases from bodies so inline & unit aliases are never lost.
                    let book_slice = [book_name.clone()];
                    let units = self
                        .world_compiler_repository
                        .list_compiled_units(&book_slice)
                        .await?;
                    let mut units_by_uid = HashMap::<i64, Vec<CompiledUnit>>::new();
                    for unit in units {
                        units_by_uid.entry(unit.uid).or_default().push(unit);
                    }
                    let prior_deps = if existing_scope_view.is_some() {
                        self.world_compiler_repository
                            .list_compiled_dependencies_in_scope(&book_slice, &expected_scope_hash)
                            .await?
                    } else {
                        self.world_compiler_repository
                            .list_compiled_dependencies(&book_slice)
                            .await?
                    };
                    let prior_llm_edges: Vec<CompiledDependencyEdge> = prior_deps
                        .into_iter()
                        .filter(|e| e.resolution_source == EdgeResolutionSource::LlmCompiled)
                        .collect();

                    let mut eligible_bundles = Vec::<CompiledEntryBundle>::new();
                    let mut eligible_keys = Vec::<(String, i64)>::new();
                    for header in &headers {
                        if header.disabled {
                            continue;
                        }
                        let Some(rec) = existing_by_uid.get(&header.uid) else {
                            continue;
                        };
                        let mut entry_units = units_by_uid.remove(&header.uid).unwrap_or_default();
                        entry_units.sort_by(|a, b| a.unit_id.cmp(&b.unit_id));
                        let bundle = CompiledEntryBundle {
                            entry: rec.clone(),
                            units: entry_units,
                            triples: Vec::new(),
                        };
                        if is_bundle_eligible_for_semantic_graph(false, &bundle) {
                            eligible_keys.push((book_name.clone(), header.uid));
                            eligible_bundles.push(bundle);
                        }
                    }

                    let mut fetched_by_uid = HashMap::<i64, WorldEntry>::new();
                    if !eligible_keys.is_empty() {
                        let fetched = self
                            .world_info_repository
                            .get_entries_by_keys(&eligible_keys)
                            .await?;
                        for entry in fetched {
                            fetched_by_uid.insert(entry.uid, entry);
                        }
                    }

                    let header_by_uid: HashMap<i64, &WorldEntryHeader> =
                        headers.iter().map(|h| (h.uid, h)).collect();
                    let mut prior_llm_aliases_by_uid = HashMap::<i64, Vec<String>>::new();
                    for alias in existing_aliases {
                        if alias.alias_source == "llm" {
                            prior_llm_aliases_by_uid
                                .entry(alias.uid)
                                .or_default()
                                .push(alias.alias_raw);
                        }
                    }

                    let mut prepared_entries =
                        Vec::<PreparedGraphEntry>::with_capacity(eligible_bundles.len());
                    for bundle in eligible_bundles {
                        let uid = bundle.entry.uid;
                        let (entry, has_body_aliases) =
                            if let Some(full_entry) = fetched_by_uid.remove(&uid) {
                                (full_entry, true)
                            } else if let Some(header) = header_by_uid.get(&uid) {
                                (header.to_matcher_stub(), false)
                            } else {
                                continue;
                            };
                        let (canonical_name, mut aliases) =
                            extract_entry_entity_aliases(&entry, &bundle.units);
                        if let Some(llm_aliases) = prior_llm_aliases_by_uid.remove(&uid) {
                            merge_llm_entity_aliases(
                                &entry,
                                &canonical_name,
                                &mut aliases,
                                llm_aliases,
                            );
                        }
                        aliases = deduplicate_and_sort_aliases(aliases);
                        prepared_entries.push(PreparedGraphEntry {
                            entry,
                            bundle,
                            canonical_name,
                            aliases,
                            llm_dependencies: Vec::new(),
                            was_recompiled_this_pass: false,
                            has_body_aliases,
                        });
                    }

                    let expected_book_graph_generation = existing_graph_state
                        .as_ref()
                        .map(|s| s.graph_generation)
                        .unwrap_or(0);
                    prepared_books.push(PreparedGraphBook {
                        book_name,
                        book_revision,
                        expected_book_revision,
                        expected_book_graph_generation,
                        expected_scope_generation,
                        expected_scope_books,
                        expected_scope_hash,
                        reuse_aliases: false,
                        reuse_intra_edges: false,
                        preserved_intra_vector_profile: String::new(),
                        headers,
                        sha_by_uid,
                        entries: prepared_entries,
                        prior_llm_edges,
                    });
                }
                BookGraphCandidate::Mutated {
                    book_name,
                    book_revision,
                    expected_book_revision,
                    headers,
                    all_live_bundles,
                    mut loaded_entries,
                    recompiled_uids,
                    mut llm_extras_by_uid,
                    must_rebuild,
                } => {
                    let sha_by_uid: HashMap<i64, String> = all_live_bundles
                        .iter()
                        .map(|b| (b.entry.uid, b.entry.content_sha256.clone()))
                        .collect();
                    let persisted_book_aliases = deduplicate_and_sort_aliases(
                        preloaded_aliases_by_book
                            .remove(&book_name)
                            .unwrap_or_default(),
                    );
                    let existing_graph_state = graph_state_by_book.remove(&book_name);
                    let existing_scope_view = scope_view_by_book.remove(&book_name);
                    let expected_scope_generation = existing_scope_view
                        .as_ref()
                        .map(|v| v.graph_generation)
                        .unwrap_or(0);
                    let expected_scope_books = if headers.is_empty() {
                        canonical_scope_books(&book_name, &[] as &[String])
                    } else {
                        canonical_scope_books(&book_name, &live_scope_books)
                    };
                    let expected_scope_hash = compute_scope_hash(&expected_scope_books);

                    if !must_rebuild {
                        let disabled_by_uid: HashMap<i64, bool> =
                            headers.iter().map(|h| (h.uid, h.disabled)).collect();
                        let has_eligible = all_live_bundles.iter().any(|bundle| {
                            let disabled = disabled_by_uid
                                .get(&bundle.entry.uid)
                                .copied()
                                .unwrap_or(true);
                            is_bundle_eligible_for_semantic_graph(disabled, bundle)
                        });
                        let book_state_intact =
                            existing_graph_state.as_ref().is_some_and(|state| {
                                state.is_complete() && state.book_revision == book_revision
                            });
                        let scope_view_intact = existing_scope_view.as_ref().is_some_and(|view| {
                            view.is_complete() && view.book_revision == book_revision
                        });
                        let self_state_intact = book_state_intact || scope_view_intact;
                        let aliases_intact = !has_eligible || !persisted_book_aliases.is_empty();

                        if self_state_intact && aliases_intact {
                            deferred_intact.push(DeferredIntactCandidate::UnchangedMutated {
                                book_name,
                                book_revision,
                                expected_book_revision,
                                headers,
                                all_live_bundles,
                                loaded_entries,
                                llm_extras_by_uid,
                                sha_by_uid,
                                existing_aliases: persisted_book_aliases,
                                existing_graph_state,
                                existing_scope_view,
                            });
                            continue;
                        }
                    }

                    let header_by_uid: HashMap<i64, &WorldEntryHeader> =
                        headers.iter().map(|h| (h.uid, h)).collect();

                    let mut eligible_bundles = Vec::<CompiledEntryBundle>::new();
                    let mut has_unchanged_not_recompiled = false;
                    for mut bundle in all_live_bundles {
                        let uid = bundle.entry.uid;
                        let Some(header) = header_by_uid.get(&uid) else {
                            continue;
                        };
                        if !is_bundle_eligible_for_semantic_graph(header.disabled, &bundle) {
                            continue;
                        }
                        bundle.units.sort_by(|a, b| a.unit_id.cmp(&b.unit_id));
                        if !recompiled_uids.contains(&uid) {
                            has_unchanged_not_recompiled = true;
                        }
                        eligible_bundles.push(bundle);
                    }

                    let mut prior_aliases_by_uid = HashMap::<i64, Vec<CompiledEntityAlias>>::new();
                    for alias in persisted_book_aliases {
                        prior_aliases_by_uid
                            .entry(alias.uid)
                            .or_default()
                            .push(alias);
                    }
                    let prior_llm_edges: Vec<CompiledDependencyEdge> =
                        if has_unchanged_not_recompiled {
                            let prior_deps = if existing_scope_view.is_some() {
                                self.world_compiler_repository
                                    .list_compiled_dependencies_in_scope(
                                        std::slice::from_ref(&book_name),
                                        &expected_scope_hash,
                                    )
                                    .await?
                            } else {
                                self.world_compiler_repository
                                    .list_compiled_dependencies(std::slice::from_ref(&book_name))
                                    .await?
                            };
                            prior_deps
                                .into_iter()
                                .filter(|e| {
                                    e.resolution_source == EdgeResolutionSource::LlmCompiled
                                })
                                .collect()
                        } else {
                            Vec::new()
                        };

                    let mut prepared_entries =
                        Vec::<PreparedGraphEntry>::with_capacity(eligible_bundles.len());
                    for bundle in eligible_bundles {
                        let uid = bundle.entry.uid;
                        let was_recompiled_this_pass = recompiled_uids.contains(&uid);
                        let extras = llm_extras_by_uid.remove(&uid).unwrap_or_default();
                        let (entry, canonical_name, mut aliases, has_body_aliases) =
                            if let Some(full_entry) = loaded_entries.remove(&uid) {
                                let (canonical, mut extracted) =
                                    extract_entry_entity_aliases(&full_entry, &bundle.units);
                                if !was_recompiled_this_pass
                                    && let Some(persisted) = prior_aliases_by_uid.remove(&uid)
                                {
                                    let persisted_llm_aliases: Vec<String> = persisted
                                        .into_iter()
                                        .filter(|a| a.alias_source == "llm")
                                        .map(|a| a.alias_raw)
                                        .collect();
                                    merge_llm_entity_aliases(
                                        &full_entry,
                                        &canonical,
                                        &mut extracted,
                                        persisted_llm_aliases,
                                    );
                                }
                                merge_llm_entity_aliases(
                                    &full_entry,
                                    &canonical,
                                    &mut extracted,
                                    extras.aliases,
                                );
                                (full_entry, canonical, extracted, true)
                            } else {
                                let Some(header) = header_by_uid.get(&uid) else {
                                    continue;
                                };
                                let stub = header.to_matcher_stub();
                                if let Some(persisted) = prior_aliases_by_uid.remove(&uid)
                                    && !persisted.is_empty()
                                {
                                    let canonical = persisted[0].canonical_name.clone();
                                    (stub, canonical, persisted, false)
                                } else {
                                    let (canonical, extracted) =
                                        extract_entry_entity_aliases(&stub, &bundle.units);
                                    (stub, canonical, extracted, false)
                                }
                            };
                        aliases = deduplicate_and_sort_aliases(aliases);
                        prepared_entries.push(PreparedGraphEntry {
                            entry,
                            bundle,
                            canonical_name,
                            aliases,
                            llm_dependencies: extras.dependencies,
                            was_recompiled_this_pass,
                            has_body_aliases,
                        });
                    }

                    let expected_book_graph_generation = existing_graph_state
                        .as_ref()
                        .map(|s| s.graph_generation)
                        .unwrap_or(0);
                    prepared_books.push(PreparedGraphBook {
                        book_name,
                        book_revision,
                        expected_book_revision,
                        expected_book_graph_generation,
                        expected_scope_generation,
                        expected_scope_books,
                        expected_scope_hash,
                        reuse_aliases: false,
                        reuse_intra_edges: false,
                        preserved_intra_vector_profile: String::new(),
                        headers,
                        sha_by_uid,
                        entries: prepared_entries,
                        prior_llm_edges,
                    });
                }
            }
        }

        // Compute the unified scoped `corpus_aliases_digest` ONCE across ALL final aliases
        // (including `alias.unit_id`) and live non-disabled entry content hashes (mutated /
        // recovered + intact warm books). Pass 2 only promotes intact warm books to Unit-Only
        // Cross-Book Re-Resolution (which never changes aliases), so this digest is invariant.
        let mut digest_tuples = Vec::<(&str, i64, &str, &str, &str)>::new();
        for book in &prepared_books {
            for header in &book.headers {
                if header.disabled {
                    continue;
                }
                let sha = book
                    .sha_by_uid
                    .get(&header.uid)
                    .map(String::as_str)
                    .unwrap_or(header.content_sha256.as_str());
                digest_tuples.push((book.book_name.as_str(), header.uid, "", "", sha));
            }
            for item in &book.entries {
                let sha = book
                    .sha_by_uid
                    .get(&item.entry.uid)
                    .map(String::as_str)
                    .unwrap_or(item.bundle.entry.content_sha256.as_str());
                for alias in &item.aliases {
                    digest_tuples.push((
                        alias.book_name.as_str(),
                        alias.uid,
                        alias.unit_id.as_str(),
                        alias.alias_norm.as_str(),
                        sha,
                    ));
                }
            }
        }
        for intact in &deferred_intact {
            let (book_name, headers, sha_by_uid, aliases) = match intact {
                DeferredIntactCandidate::Warm {
                    book_name,
                    headers,
                    sha_by_uid,
                    existing_aliases,
                    ..
                }
                | DeferredIntactCandidate::UnchangedMutated {
                    book_name,
                    headers,
                    sha_by_uid,
                    existing_aliases,
                    ..
                } => (
                    book_name.as_str(),
                    headers.as_slice(),
                    sha_by_uid,
                    existing_aliases.as_slice(),
                ),
            };
            for header in headers {
                if header.disabled {
                    continue;
                }
                let sha = sha_by_uid
                    .get(&header.uid)
                    .map(String::as_str)
                    .unwrap_or(header.content_sha256.as_str());
                digest_tuples.push((book_name, header.uid, "", "", sha));
            }
            for alias in aliases {
                let sha = sha_by_uid.get(&alias.uid).map(String::as_str).unwrap_or("");
                digest_tuples.push((
                    alias.book_name.as_str(),
                    alias.uid,
                    alias.unit_id.as_str(),
                    alias.alias_norm.as_str(),
                    sha,
                ));
            }
        }
        let corpus_aliases_digest = compute_corpus_aliases_digest(&digest_tuples);

        // Pass 2: Evaluate each intact warm candidate against its persisted `CompiledBookScopeView`
        // for `(book_name, expected_scope_hash)` FIRST (falling back to `CompiledBookGraphState`
        // only for legacy mocks whose `list_book_scope_views` returns empty). Matching books skip
        // completely with ZERO unit reads, ZERO body reads, and ZERO edge writes (batch-touching
        // LRU timestamps via `touch_book_scope_views`). Mismatched books whose book-level
        // intra-book state is already complete at `book_revision` reuse persisted aliases and
        // `scope_hash = ''` intra-book edges, computing ONLY cross-book edges for the new scope!
        let mut warm_sibling_aliases = Vec::<CompiledEntityAlias>::new();
        let mut warm_hit_books_by_scope_hash = BTreeMap::<String, Vec<String>>::new();

        for intact in deferred_intact {
            match intact {
                DeferredIntactCandidate::Warm {
                    book_name,
                    book_revision,
                    expected_book_revision,
                    headers,
                    existing_by_uid,
                    sha_by_uid,
                    existing_aliases,
                    existing_graph_state,
                    existing_scope_view,
                } => {
                    let live_hashes = collect_live_non_disabled_hashes(&headers, &sha_by_uid);
                    let expected_fp = compute_book_graph_fingerprint(
                        book_revision,
                        &live_hashes,
                        &corpus_aliases_digest,
                    );
                    let expected_scope = if headers.is_empty() {
                        canonical_scope_books(&book_name, &[] as &[String])
                    } else {
                        canonical_scope_books(&book_name, &live_scope_books)
                    };
                    let expected_scope_hash = compute_scope_hash(&expected_scope);

                    let scope_view_hit = existing_scope_view.as_ref().is_some_and(|view| {
                        let profile_matches = match current_model_profile.as_deref() {
                            Some(profile) => view.vector_linked_model_profile == profile,
                            None => true,
                        };
                        let shared_intra_matches =
                            existing_graph_state.as_ref().is_none_or(|state| {
                                state.is_complete()
                                    && state.book_revision == book_revision
                                    && (view.vector_linked_model_profile.is_empty()
                                        || state.vector_linked_model_profile
                                            == view.vector_linked_model_profile)
                                    && match current_model_profile.as_deref() {
                                        Some(profile) => {
                                            state.vector_linked_model_profile == profile
                                        }
                                        None => requested_model_profile.as_deref().is_none_or(
                                            |req_prof| {
                                                state.scope_books == expected_scope
                                                    || state.vector_linked_model_profile.is_empty()
                                                    || state.vector_linked_model_profile == req_prof
                                            },
                                        ),
                                    }
                            });
                        view.is_complete()
                            && view.book_revision == book_revision
                            && view.scope_books == expected_scope
                            && view.graph_fingerprint == expected_fp
                            && profile_matches
                            && shared_intra_matches
                    });
                    let legacy_graph_state_hit = existing_scope_view.is_none()
                        && existing_graph_state.as_ref().is_some_and(|state| {
                            let profile_matches = match current_model_profile.as_deref() {
                                Some(profile) => state.vector_linked_model_profile == profile,
                                None => true,
                            };
                            state.is_complete()
                                && state.book_revision == book_revision
                                && state.scope_books == expected_scope
                                && state.graph_fingerprint == expected_fp
                                && profile_matches
                        });
                    if scope_view_hit || legacy_graph_state_hit {
                        if scope_view_hit {
                            warm_hit_books_by_scope_hash
                                .entry(expected_scope_hash)
                                .or_default()
                                .push(book_name);
                        }
                        warm_sibling_aliases.extend(existing_aliases);
                        continue;
                    }

                    // Unit-Only Cross-Book Re-Resolution: zero entry-body reads!
                    let expected_scope_generation = existing_scope_view
                        .as_ref()
                        .map(|v| v.graph_generation)
                        .unwrap_or(0);
                    let intra_book_state_valid =
                        existing_graph_state.as_ref().is_some_and(|state| {
                            state.is_complete() && state.book_revision == book_revision
                        });
                    let intra_graph_version_valid =
                        existing_graph_state.as_ref().is_some_and(|state| {
                            is_current_book_graph_fingerprint_version(&state.graph_fingerprint)
                        });
                    let intra_vector_profile_valid = match current_model_profile.as_deref() {
                        Some(profile) => existing_graph_state
                            .as_ref()
                            .is_some_and(|state| state.vector_linked_model_profile == profile),
                        None => true,
                    };

                    let book_slice = [book_name.clone()];
                    let units = self
                        .world_compiler_repository
                        .list_compiled_units(&book_slice)
                        .await?;
                    let mut units_by_uid = HashMap::<i64, Vec<CompiledUnit>>::new();
                    for unit in units {
                        units_by_uid.entry(unit.uid).or_default().push(unit);
                    }
                    let prior_deps = if existing_scope_view.is_some() {
                        self.world_compiler_repository
                            .list_compiled_dependencies_in_scope(&book_slice, &expected_scope_hash)
                            .await?
                    } else {
                        self.world_compiler_repository
                            .list_compiled_dependencies(&book_slice)
                            .await?
                    };
                    let prior_llm_edges: Vec<CompiledDependencyEdge> = prior_deps
                        .into_iter()
                        .filter(|e| e.resolution_source == EdgeResolutionSource::LlmCompiled)
                        .collect();

                    let mut aliases_by_uid = HashMap::<i64, Vec<CompiledEntityAlias>>::new();
                    for alias in existing_aliases {
                        aliases_by_uid.entry(alias.uid).or_default().push(alias);
                    }

                    let mut any_alias_synthesized = false;
                    let mut prepared_entries = Vec::<PreparedGraphEntry>::new();
                    for header in &headers {
                        if header.disabled {
                            continue;
                        }
                        let Some(rec) = existing_by_uid.get(&header.uid) else {
                            continue;
                        };
                        let mut entry_units = units_by_uid.remove(&header.uid).unwrap_or_default();
                        entry_units.sort_by(|a, b| a.unit_id.cmp(&b.unit_id));
                        let bundle = CompiledEntryBundle {
                            entry: rec.clone(),
                            units: entry_units,
                            triples: Vec::new(),
                        };
                        if !is_bundle_eligible_for_semantic_graph(false, &bundle) {
                            continue;
                        }
                        let stub = header.to_matcher_stub();
                        let (canonical_name, aliases) = if let Some(persisted) =
                            aliases_by_uid.remove(&header.uid)
                            && !persisted.is_empty()
                        {
                            let canonical = persisted[0].canonical_name.clone();
                            (canonical, deduplicate_and_sort_aliases(persisted))
                        } else {
                            let (canonical, extracted) =
                                extract_entry_entity_aliases(&stub, &bundle.units);
                            if !extracted.is_empty() {
                                any_alias_synthesized = true;
                            }
                            (canonical, deduplicate_and_sort_aliases(extracted))
                        };
                        prepared_entries.push(PreparedGraphEntry {
                            entry: stub,
                            bundle,
                            canonical_name,
                            aliases,
                            llm_dependencies: Vec::new(),
                            was_recompiled_this_pass: false,
                            has_body_aliases: false,
                        });
                    }

                    let reuse_aliases = intra_book_state_valid && !any_alias_synthesized;
                    let reuse_intra_edges =
                        reuse_aliases && intra_vector_profile_valid && intra_graph_version_valid;
                    let expected_book_graph_generation = existing_graph_state
                        .as_ref()
                        .map(|s| s.graph_generation)
                        .unwrap_or(0);
                    let preserved_intra_vector_profile =
                        if reuse_intra_edges && current_model_profile.is_none() {
                            existing_graph_state
                                .as_ref()
                                .map(|s| s.vector_linked_model_profile.clone())
                                .unwrap_or_default()
                        } else {
                            String::new()
                        };

                    prepared_books.push(PreparedGraphBook {
                        book_name,
                        book_revision,
                        expected_book_revision,
                        expected_book_graph_generation,
                        expected_scope_generation,
                        expected_scope_books: expected_scope,
                        expected_scope_hash,
                        reuse_aliases,
                        reuse_intra_edges,
                        preserved_intra_vector_profile,
                        headers,
                        sha_by_uid,
                        entries: prepared_entries,
                        prior_llm_edges,
                    });
                }
                DeferredIntactCandidate::UnchangedMutated {
                    book_name,
                    book_revision,
                    expected_book_revision,
                    headers,
                    all_live_bundles,
                    mut loaded_entries,
                    mut llm_extras_by_uid,
                    sha_by_uid,
                    existing_aliases,
                    existing_graph_state,
                    existing_scope_view,
                } => {
                    let live_hashes = collect_live_non_disabled_hashes(&headers, &sha_by_uid);
                    let expected_fp = compute_book_graph_fingerprint(
                        book_revision,
                        &live_hashes,
                        &corpus_aliases_digest,
                    );
                    let expected_scope = if headers.is_empty() {
                        canonical_scope_books(&book_name, &[] as &[String])
                    } else {
                        canonical_scope_books(&book_name, &live_scope_books)
                    };
                    let expected_scope_hash = compute_scope_hash(&expected_scope);

                    let scope_view_hit = existing_scope_view.as_ref().is_some_and(|view| {
                        let profile_matches = match current_model_profile.as_deref() {
                            Some(profile) => view.vector_linked_model_profile == profile,
                            None => true,
                        };
                        let shared_intra_matches =
                            existing_graph_state.as_ref().is_none_or(|state| {
                                state.is_complete()
                                    && state.book_revision == book_revision
                                    && (view.vector_linked_model_profile.is_empty()
                                        || state.vector_linked_model_profile
                                            == view.vector_linked_model_profile)
                                    && match current_model_profile.as_deref() {
                                        Some(profile) => {
                                            state.vector_linked_model_profile == profile
                                        }
                                        None => requested_model_profile.as_deref().is_none_or(
                                            |req_prof| {
                                                state.scope_books == expected_scope
                                                    || state.vector_linked_model_profile.is_empty()
                                                    || state.vector_linked_model_profile == req_prof
                                            },
                                        ),
                                    }
                            });
                        view.is_complete()
                            && view.book_revision == book_revision
                            && view.scope_books == expected_scope
                            && view.graph_fingerprint == expected_fp
                            && profile_matches
                            && shared_intra_matches
                    });
                    let legacy_graph_state_hit = existing_scope_view.is_none()
                        && existing_graph_state.as_ref().is_some_and(|state| {
                            let profile_matches = match current_model_profile.as_deref() {
                                Some(profile) => state.vector_linked_model_profile == profile,
                                None => true,
                            };
                            state.is_complete()
                                && state.book_revision == book_revision
                                && state.scope_books == expected_scope
                                && state.graph_fingerprint == expected_fp
                                && profile_matches
                        });
                    if scope_view_hit || legacy_graph_state_hit {
                        if scope_view_hit {
                            warm_hit_books_by_scope_hash
                                .entry(expected_scope_hash)
                                .or_default()
                                .push(book_name);
                        }
                        warm_sibling_aliases.extend(existing_aliases);
                        continue;
                    }

                    let expected_scope_generation = existing_scope_view
                        .as_ref()
                        .map(|v| v.graph_generation)
                        .unwrap_or(0);
                    let intra_book_state_valid =
                        existing_graph_state.as_ref().is_some_and(|state| {
                            state.is_complete() && state.book_revision == book_revision
                        });
                    let intra_graph_version_valid =
                        existing_graph_state.as_ref().is_some_and(|state| {
                            is_current_book_graph_fingerprint_version(&state.graph_fingerprint)
                        });
                    let intra_vector_profile_valid = match current_model_profile.as_deref() {
                        Some(profile) => existing_graph_state
                            .as_ref()
                            .is_some_and(|state| state.vector_linked_model_profile == profile),
                        None => true,
                    };

                    let prior_deps = if existing_scope_view.is_some() {
                        self.world_compiler_repository
                            .list_compiled_dependencies_in_scope(
                                std::slice::from_ref(&book_name),
                                &expected_scope_hash,
                            )
                            .await?
                    } else {
                        self.world_compiler_repository
                            .list_compiled_dependencies(std::slice::from_ref(&book_name))
                            .await?
                    };
                    let prior_llm_edges: Vec<CompiledDependencyEdge> = prior_deps
                        .into_iter()
                        .filter(|e| e.resolution_source == EdgeResolutionSource::LlmCompiled)
                        .collect();
                    let header_by_uid: HashMap<i64, &WorldEntryHeader> =
                        headers.iter().map(|h| (h.uid, h)).collect();
                    let mut aliases_by_uid = HashMap::<i64, Vec<CompiledEntityAlias>>::new();
                    for alias in existing_aliases {
                        aliases_by_uid.entry(alias.uid).or_default().push(alias);
                    }

                    let mut any_alias_synthesized = false;
                    let mut prepared_entries = Vec::<PreparedGraphEntry>::new();
                    for mut bundle in all_live_bundles {
                        let uid = bundle.entry.uid;
                        let Some(header) = header_by_uid.get(&uid) else {
                            continue;
                        };
                        if !is_bundle_eligible_for_semantic_graph(header.disabled, &bundle) {
                            continue;
                        }
                        bundle.units.sort_by(|a, b| a.unit_id.cmp(&b.unit_id));
                        let extras = llm_extras_by_uid.remove(&uid).unwrap_or_default();
                        let entry = loaded_entries
                            .remove(&uid)
                            .unwrap_or_else(|| header.to_matcher_stub());
                        let (canonical_name, aliases) = if let Some(persisted) =
                            aliases_by_uid.remove(&uid)
                            && !persisted.is_empty()
                        {
                            let canonical = persisted[0].canonical_name.clone();
                            (canonical, deduplicate_and_sort_aliases(persisted))
                        } else {
                            let (canonical, extracted) =
                                extract_entry_entity_aliases(&entry, &bundle.units);
                            if !extracted.is_empty() {
                                any_alias_synthesized = true;
                            }
                            (canonical, deduplicate_and_sort_aliases(extracted))
                        };
                        prepared_entries.push(PreparedGraphEntry {
                            entry,
                            bundle,
                            canonical_name,
                            aliases,
                            llm_dependencies: extras.dependencies,
                            was_recompiled_this_pass: false,
                            has_body_aliases: false,
                        });
                    }

                    let reuse_aliases = intra_book_state_valid && !any_alias_synthesized;
                    let reuse_intra_edges =
                        reuse_aliases && intra_vector_profile_valid && intra_graph_version_valid;
                    let expected_book_graph_generation = existing_graph_state
                        .as_ref()
                        .map(|s| s.graph_generation)
                        .unwrap_or(0);
                    let preserved_intra_vector_profile =
                        if reuse_intra_edges && current_model_profile.is_none() {
                            existing_graph_state
                                .as_ref()
                                .map(|s| s.vector_linked_model_profile.clone())
                                .unwrap_or_default()
                        } else {
                            String::new()
                        };

                    prepared_books.push(PreparedGraphBook {
                        book_name,
                        book_revision,
                        expected_book_revision,
                        expected_book_graph_generation,
                        expected_scope_generation,
                        expected_scope_books: expected_scope,
                        expected_scope_hash,
                        reuse_aliases,
                        reuse_intra_edges,
                        preserved_intra_vector_profile,
                        headers,
                        sha_by_uid,
                        entries: prepared_entries,
                        prior_llm_edges,
                    });
                }
            }
        }

        // Batch-update LRU timestamps on all warm scope-view hits before returning or rebuilding.
        if !warm_hit_books_by_scope_hash.is_empty() {
            let touch_now_ms = now_epoch_ms();
            for (sh, books) in warm_hit_books_by_scope_hash {
                if !books.is_empty() && !sh.is_empty() {
                    self.world_compiler_repository
                        .touch_book_scope_views(&books, &sh, touch_now_ms)
                        .await?;
                }
            }
        }

        if prepared_books.is_empty() {
            return Ok(Vec::new());
        }

        let rebuilt_book_names: HashSet<String> =
            prepared_books.iter().map(|b| b.book_name.clone()).collect();

        // Build unified corpus alias list combining freshly extracted/preserved aliases of rebuilt
        // books plus persisted aliases of unchanged warm sibling books in `book_names`.
        let mut all_aliases = Vec::<CompiledEntityAlias>::new();
        for book in &prepared_books {
            for item in &book.entries {
                all_aliases.extend(item.aliases.iter().cloned());
            }
        }
        for alias in &warm_sibling_aliases {
            if !rebuilt_book_names.contains(&alias.book_name) {
                all_aliases.push(alias.clone());
            }
        }
        all_aliases = deduplicate_and_sort_aliases(all_aliases);

        // Step 1: Deterministic local alias + fuzzy CJK resolution across all rebuilt entries.
        let mut resolve_inputs = Vec::<(&WorldEntry, &[CompiledUnit])>::new();
        for book in &prepared_books {
            for item in &book.entries {
                resolve_inputs.push((&item.entry, item.bundle.units.as_slice()));
            }
        }
        let (local_edges, unresolved_mentions) =
            resolve_and_filter_local_edges(&resolve_inputs, &all_aliases);
        let mut resolved_edges: Vec<CandidateCompiledEdge> = local_edges
            .into_iter()
            .map(CandidateCompiledEdge::local)
            .collect();

        // Step 2: Resolve LLM-compiled dependency targets against `all_aliases`, and re-validate
        // previously persisted LLM edges for unchanged source entries within `scoped_book_names`
        // (never leaking out-of-scope historical targets into this scope view).
        let mut llm_dependency_inputs = Vec::<(&str, i64, &[LlmExtractedDependency])>::new();
        for book in &prepared_books {
            for item in &book.entries {
                if !item.llm_dependencies.is_empty() {
                    llm_dependency_inputs.push((
                        book.book_name.as_str(),
                        item.entry.uid,
                        item.llm_dependencies.as_slice(),
                    ));
                }
            }
        }
        if !llm_dependency_inputs.is_empty() {
            resolved_edges.extend(resolve_llm_dependencies_with_provenance(
                &llm_dependency_inputs,
                &all_aliases,
            ));
        }

        let mut prior_llm_recheck_owned = Vec::<(String, i64, Vec<LlmExtractedDependency>)>::new();
        for book in &prepared_books {
            if book.prior_llm_edges.is_empty() {
                continue;
            }
            let unchanged_source_uids: HashSet<i64> = book
                .entries
                .iter()
                .filter(|item| !item.was_recompiled_this_pass)
                .map(|item| item.entry.uid)
                .collect();
            let mut per_source = BTreeMap::<i64, Vec<LlmExtractedDependency>>::new();
            for edge in &book.prior_llm_edges {
                if !unchanged_source_uids.contains(&edge.source_uid) {
                    continue;
                }
                if scoped_book_names.contains(&edge.target_book) {
                    per_source
                        .entry(edge.source_uid)
                        .or_default()
                        .push(llm_extracted_dependency_from_edge(edge));
                }
            }
            for (uid, deps) in per_source {
                prior_llm_recheck_owned.push((book.book_name.clone(), uid, deps));
            }
        }
        if !prior_llm_recheck_owned.is_empty() {
            let recheck_refs: Vec<(&str, i64, &[LlmExtractedDependency])> = prior_llm_recheck_owned
                .iter()
                .map(|(b, u, deps)| (b.as_str(), *u, deps.as_slice()))
                .collect();
            resolved_edges.extend(resolve_llm_dependencies_with_provenance(
                &recheck_refs,
                &all_aliases,
            ));
        }

        // Step 3: Compile-time dense vector semantic linking for unresolved paraphrases.
        // Skip opaque `SCREAMING_SNAKE_CASE` tokens, explicitly negated/deprecated/supersedes
        // mentions, and books whose claimed model epoch has already been superseded by a newer
        // foreground request (avoiding wasted embedding inference before Step 4 aborts publish).
        let is_book_expected_epoch_superseded = |book_name: &str| -> bool {
            match (
                requested_model_profile.as_deref(),
                expected_model_epochs.and_then(|epochs| epochs.get(book_name).copied()),
            ) {
                (Some(profile), Some(epoch)) => {
                    self.is_background_model_superseded_for_epoch(book_name, profile, Some(epoch))
                }
                _ => false,
            }
        };
        let vector_link_mentions: Vec<(String, i64, CandidateDependencyMention)> =
            if current_model_profile.is_some() {
                unresolved_mentions
                    .into_iter()
                    .filter(|(src_book, _, m)| {
                        !is_opaque_code_identifier(&m.mention_raw)
                            && !is_mention_suppressed_for_vector_linking(m)
                            && !is_book_expected_epoch_superseded(src_book)
                    })
                    .collect()
            } else {
                Vec::new()
            };
        let mut vector_linking_complete = current_model_profile.is_some();
        if !vector_link_mentions.is_empty() {
            let mut targets_by_key = BTreeMap::<(String, i64, String), SemanticLinkTarget>::new();
            for book in &prepared_books {
                for item in &book.entries {
                    push_semantic_link_targets_for_entry(
                        &mut targets_by_key,
                        &book.book_name,
                        item.entry.uid,
                        &item.canonical_name,
                        &item.aliases,
                        &item.bundle.entry.core_card,
                        &item.bundle.units,
                    );
                }
            }

            let mut sibling_aliases_by_key =
                BTreeMap::<(String, i64), (String, Vec<CompiledEntityAlias>)>::new();
            for alias in &warm_sibling_aliases {
                if rebuilt_book_names.contains(&alias.book_name) {
                    continue;
                }
                let entry = sibling_aliases_by_key
                    .entry((alias.book_name.clone(), alias.uid))
                    .or_insert_with(|| (alias.canonical_name.clone(), Vec::new()));
                entry.1.push(alias.clone());
            }
            if !sibling_aliases_by_key.is_empty() {
                let sibling_keys: Vec<(String, i64)> =
                    sibling_aliases_by_key.keys().cloned().collect();
                let sibling_core_cards: HashMap<(String, i64), String> = self
                    .world_compiler_repository
                    .list_compiled_entries_for_keys(&sibling_keys)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .map(|rec| ((rec.book_name, rec.uid), rec.core_card))
                    .collect();
                let sibling_multi_unit_keys: Vec<(String, i64)> = sibling_aliases_by_key
                    .iter()
                    .filter(|(_, (_, aliases))| aliases.iter().any(|a| !a.unit_id.is_empty()))
                    .map(|(k, _)| k.clone())
                    .collect();
                let mut sibling_units_by_key = HashMap::<(String, i64), Vec<CompiledUnit>>::new();
                if !sibling_multi_unit_keys.is_empty() {
                    for unit in self
                        .world_compiler_repository
                        .list_compiled_units_for_entries(&sibling_multi_unit_keys)
                        .await
                        .unwrap_or_default()
                    {
                        sibling_units_by_key
                            .entry((unit.book_name.clone(), unit.uid))
                            .or_default()
                            .push(unit);
                    }
                    for units in sibling_units_by_key.values_mut() {
                        units.sort_by(|a, b| a.unit_id.cmp(&b.unit_id));
                    }
                }
                for ((book_name, uid), (canonical, entry_aliases)) in sibling_aliases_by_key {
                    let key = (book_name.clone(), uid);
                    let core_card = sibling_core_cards
                        .get(&key)
                        .map(String::as_str)
                        .unwrap_or("");
                    let units = sibling_units_by_key
                        .get(&key)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    push_semantic_link_targets_for_entry(
                        &mut targets_by_key,
                        &book_name,
                        uid,
                        &canonical,
                        &entry_aliases,
                        core_card,
                        units,
                    );
                }
            }

            let unique_targets: Vec<SemanticLinkTarget> = targets_by_key.into_values().collect();
            if has_linkable_vector_target_pair(&vector_link_mentions, &unique_targets) {
                let (vector_edges, succeeded) = self
                    .link_unresolved_mentions_via_vectors_with_mode(
                        &unique_targets,
                        &vector_link_mentions,
                        local_embedding_model,
                        false,
                        None,
                        diagnostics,
                    )
                    .await;
                if succeeded {
                    extend_vector_candidate_edges_without_shadowing_explicit(
                        &mut resolved_edges,
                        vector_edges,
                    );
                } else {
                    vector_linking_complete = false;
                }
            }
        }

        // Step 4: Group, deduplicate, partition intra/cross edges, and atomically persist per
        // rebuilt book via `replace_book_scoped_semantic_graph` under scope-view generation CAS.
        let mut edges_by_book = HashMap::<String, Vec<CandidateCompiledEdge>>::new();
        for candidate in resolved_edges {
            edges_by_book
                .entry(candidate.edge.source_book.clone())
                .or_default()
                .push(candidate);
        }

        let persisted_vector_profile = if vector_linking_complete {
            current_model_profile.clone().unwrap_or_default()
        } else {
            String::new()
        };

        // Pre-publish concurrency guard for brand-new (`gen = 0`) and existing scopes: snapshot
        // live active `book_graph_state` generations and sibling book revisions right before Step 4
        // so a mid-flight sibling mutation (e.g. during Step 3 embedding) can never slip past a
        // brand-new scope's `expected_scope_generation = Some(0)` CAS check.
        let prepared_book_names: Vec<String> =
            prepared_books.iter().map(|b| b.book_name.clone()).collect();
        let live_book_graph_gen_by_book: HashMap<String, i64> = self
            .world_compiler_repository
            .list_book_graph_states(&prepared_book_names)
            .await?
            .into_iter()
            .map(|s| (s.book_name, s.graph_generation))
            .collect();
        let mut sibling_books_to_verify = BTreeSet::<String>::new();
        for book in &prepared_books {
            for sib in &book.expected_scope_books {
                if sib != &book.book_name {
                    sibling_books_to_verify.insert(sib.clone());
                }
            }
        }
        let mut live_sibling_rev_by_book =
            HashMap::<String, Option<i64>>::with_capacity(sibling_books_to_verify.len());
        for sib in sibling_books_to_verify {
            let live_rev = self
                .world_info_repository
                .get_world_book_meta(&sib)
                .await?
                .map(|m| m.revision);
            live_sibling_rev_by_book.insert(sib, live_rev);
        }

        let completed_at_ms = now_epoch_ms();
        let mut persisted_alias_changed_books = Vec::<String>::with_capacity(prepared_books.len());

        for book in prepared_books {
            let live_hashes = collect_live_non_disabled_hashes(&book.headers, &book.sha_by_uid);
            let graph_fingerprint = compute_book_graph_fingerprint(
                book.book_revision,
                &live_hashes,
                &corpus_aliases_digest,
            );
            let aliases_arg = if book.reuse_aliases {
                None
            } else {
                let mut raw_book_aliases = Vec::<CompiledEntityAlias>::new();
                for item in &book.entries {
                    raw_book_aliases.extend(item.aliases.iter().cloned());
                }
                Some(deduplicate_and_sort_aliases(raw_book_aliases))
            };
            let (intra_edges, cross_edges) = split_book_candidate_edges_intra_cross(
                &book.book_name,
                edges_by_book.remove(&book.book_name).unwrap_or_default(),
            );
            let intra_arg = if book.reuse_intra_edges {
                None
            } else {
                Some(intra_edges)
            };
            let active_vector_profile = if book.reuse_intra_edges && current_model_profile.is_none()
            {
                book.preserved_intra_vector_profile
            } else {
                persisted_vector_profile.clone()
            };
            let live_book_graph_gen = live_book_graph_gen_by_book
                .get(&book.book_name)
                .copied()
                .unwrap_or(0);
            let mut pre_publish_conflict: Option<String> = if live_book_graph_gen
                != book.expected_book_graph_generation
            {
                Some(format!(
                    "active book_graph_state generation changed concurrently (expected {}, current {live_book_graph_gen})",
                    book.expected_book_graph_generation
                ))
            } else {
                None
            };
            if pre_publish_conflict.is_none() {
                for sib in &book.expected_scope_books {
                    if sib == &book.book_name {
                        continue;
                    }
                    let expected_sib_rev = snapshot_revisions_by_book.get(sib).copied().flatten();
                    let live_sib_rev = live_sibling_rev_by_book.get(sib).copied().flatten();
                    if live_sib_rev != expected_sib_rev {
                        pre_publish_conflict = Some(format!(
                            "sibling `{sib}` revision changed concurrently (expected {expected_sib_rev:?}, current {live_sib_rev:?})"
                        ));
                        break;
                    }
                }
            }
            let expected_sibling_revisions: Vec<(String, Option<i64>)> = book
                .expected_scope_books
                .iter()
                .filter(|sib| sib.as_str() != book.book_name.as_str())
                .map(|sib| {
                    (
                        sib.clone(),
                        snapshot_revisions_by_book.get(sib).copied().flatten(),
                    )
                })
                .collect();
            let cas = ScopedSemanticGraphCas {
                expected_book_revision: book.expected_book_revision,
                expected_scope_generation: Some(book.expected_scope_generation),
                expected_book_graph_generation: Some(book.expected_book_graph_generation),
                expected_active_scope_books: None,
                expected_sibling_revisions,
            };
            let scope_view = CompiledBookScopeView {
                book_name: book.book_name.clone(),
                scope_hash: book.expected_scope_hash.clone(),
                book_revision: book.book_revision,
                graph_generation: 0,
                graph_fingerprint: graph_fingerprint.clone(),
                scope_books: book.expected_scope_books.clone(),
                vector_linked_model_profile: persisted_vector_profile.clone(),
                completed_at_ms,
                last_used_at_ms: completed_at_ms,
            };
            let active_graph_state = CompiledBookGraphState {
                book_name: book.book_name.clone(),
                book_revision: book.book_revision,
                graph_generation: 0,
                graph_fingerprint,
                scope_books: book.expected_scope_books,
                vector_linked_model_profile: active_vector_profile,
                completed_at_ms,
            };

            let publish_lock = self.book_publish_lock(&book.book_name);
            let publish_guard = publish_lock.lock().await;
            let book_expected_epoch =
                expected_model_epochs.and_then(|epochs| epochs.get(&book.book_name).copied());
            if let Some(req_profile) = requested_model_profile.as_deref()
                && let Some(expected_epoch) = book_expected_epoch
                && self.is_background_model_superseded_for_epoch(
                    &book.book_name,
                    req_profile,
                    Some(expected_epoch),
                )
            {
                drop(publish_guard);
                diagnostics.push(format!(
                    "semantic_graph_compile_superseded_model[{}]: requested_model={req_profile}",
                    book.book_name
                ));
                continue;
            }

            let publish_result = if let Some(conflict_msg) = pre_publish_conflict {
                Err(DomainError::Conflict(conflict_msg))
            } else {
                self.world_compiler_repository
                    .replace_book_scoped_semantic_graph(
                        &book.book_name,
                        &cas,
                        aliases_arg,
                        intra_arg,
                        cross_edges,
                        scope_view,
                        Some(active_graph_state),
                    )
                    .await
            };
            // Release per-book publish lock BEFORE any CAS retry path to avoid re-entrant locking.
            drop(publish_guard);

            match publish_result {
                Ok(_next_gen) => {
                    if !book.reuse_aliases {
                        persisted_alias_changed_books.push(book.book_name);
                    }
                }
                Err(DomainError::Conflict(msg)) => {
                    diagnostics.push(format!(
                        "semantic_graph_cas_conflict[{}]: {}",
                        book.book_name,
                        sanitize_text_for_log(&msg)
                    ));
                    // Distinguish a revision/deletion conflict (abort cleanly — never overwrite a
                    // newer source revision) from a same-revision scope-view generation CAS
                    // conflict (re-read fresh inputs & fresh generation in bounded retries).
                    let live_rev = self
                        .world_info_repository
                        .get_world_book_meta(&book.book_name)
                        .await?
                        .map(|m| m.revision);
                    if live_rev == book.expected_book_revision {
                        let mut preserved_local_aliases =
                            HashMap::<i64, (String, Vec<CompiledEntityAlias>)>::new();
                        let mut preserved_local_llm_deps =
                            HashMap::<i64, Vec<LlmExtractedDependency>>::new();
                        for item in book.entries {
                            if item.has_body_aliases {
                                preserved_local_aliases.insert(
                                    item.entry.uid,
                                    (item.bundle.entry.content_sha256, item.aliases),
                                );
                            }
                            if item.was_recompiled_this_pass {
                                preserved_local_llm_deps
                                    .insert(item.entry.uid, item.llm_dependencies);
                            }
                        }
                        if self
                            .refresh_single_book_semantic_graph_with_cas_retry(
                                &book.book_name,
                                Some(book.expected_book_revision),
                                SingleBookGraphScopeMode::ExplicitScope {
                                    scoped_live_books: &live_scope_books,
                                    scoped_book_names: &scoped_book_names,
                                    preserved_local_aliases: &preserved_local_aliases,
                                    preserved_local_llm_deps: &preserved_local_llm_deps,
                                },
                                MAX_REBUILD_GRAPH_CAS_RETRIES,
                                "semantic_graph_cas_conflict",
                                allow_inline_vector_linking,
                                local_embedding_model,
                                book_expected_epoch,
                                diagnostics,
                            )
                            .await?
                            && !book.reuse_aliases
                        {
                            persisted_alias_changed_books.push(book.book_name);
                        }
                    }
                }
                Err(err) => return Err(ApplicationError::from(err)),
            }
        }

        Ok(persisted_alias_changed_books)
    }

    /// Re-reads fresh inputs (`world_info_repository`, `world_compiler_repository`, fresh
    /// `scope_view` / `book_graph_state` generations, and fresh live sibling books), recomputes
    /// local + LLM + optional vector edges from scratch, and publishes under scope-view
    /// `expected_scope_generation` CAS with bounded same-revision retries. Never re-sends stale
    /// computed edges, never overwrites a newer source revision, and never flips `source_book`'s
    /// active `world_ir_book_graph_state` when refreshing a non-active cached scope view.
    #[allow(clippy::too_many_arguments)]
    async fn refresh_single_book_semantic_graph_with_cas_retry(
        &self,
        source_book: &str,
        locked_expected_book_revision: Option<Option<i64>>,
        scope_mode: SingleBookGraphScopeMode<'_>,
        max_attempts: usize,
        conflict_diag_prefix: &str,
        allow_inline_vector_linking: bool,
        local_embedding_model: LocalEmbeddingModel,
        expected_model_epoch: Option<u64>,
        diagnostics: &mut Vec<String>,
    ) -> Result<bool, ApplicationError> {
        let requested_model_profile = self.embedding_service().map(|_| {
            self.embedding_context(local_embedding_model)
                .scope("")
                .profile
        });
        let current_model_profile = if allow_inline_vector_linking {
            requested_model_profile.clone()
        } else {
            None
        };
        let source_slice = [source_book.to_string()];
        let mut pinned_expected_book_revision = locked_expected_book_revision;

        for attempt in 0..max_attempts {
            let meta = self
                .world_info_repository
                .get_world_book_meta(source_book)
                .await?;
            let headers = self
                .world_info_repository
                .list_entry_headers_for_books(&source_slice)
                .await?;
            if meta.is_none() && headers.is_empty() {
                return Ok(false);
            }
            let expected_book_revision = meta.as_ref().map(|m| m.revision);
            if let Some(pinned) = pinned_expected_book_revision {
                if expected_book_revision != pinned {
                    return Ok(false);
                }
            } else {
                pinned_expected_book_revision = Some(expected_book_revision);
            }
            let book_revision = expected_book_revision.unwrap_or(0);

            // Snapshot-before-read CAS Step A: capture `existing_book_state` BEFORE reading any
            // compiled entries, units, aliases, or dependencies.
            let existing_book_state = self
                .world_compiler_repository
                .list_book_graph_states(&source_slice)
                .await?
                .into_iter()
                .find(|s| s.book_name == source_book);
            let snapshot_book_generation = existing_book_state
                .as_ref()
                .map(|s| s.graph_generation)
                .unwrap_or(0);

            // Determine candidate target books (and active-scope books so we can check live
            // active-scope membership in the same header batch read).
            let mut candidate_target_set = BTreeSet::<String>::new();
            let mut active_scope_probe_set = BTreeSet::<String>::new();
            if let Some(ref state) = existing_book_state {
                for book in &state.scope_books {
                    let trimmed = book.trim();
                    if !trimmed.is_empty() && trimmed != source_book {
                        active_scope_probe_set.insert(trimmed.to_string());
                    }
                }
            }
            if !headers.is_empty() {
                match scope_mode {
                    SingleBookGraphScopeMode::ExplicitScope {
                        scoped_live_books, ..
                    } => {
                        for book in scoped_live_books {
                            let trimmed = book.trim();
                            if !trimmed.is_empty() && trimmed != source_book {
                                candidate_target_set.insert(trimmed.to_string());
                            }
                        }
                    }
                    SingleBookGraphScopeMode::PinnedScopeView { target_scope_books } => {
                        for book in target_scope_books {
                            let trimmed = book.trim();
                            if !trimmed.is_empty() && trimmed != source_book {
                                candidate_target_set.insert(trimmed.to_string());
                            }
                        }
                    }
                    SingleBookGraphScopeMode::PersistedTargets => {
                        candidate_target_set.extend(active_scope_probe_set.iter().cloned());
                    }
                }
            }

            let mut all_probe_targets = candidate_target_set.clone();
            all_probe_targets.extend(active_scope_probe_set.iter().cloned());
            let all_probe_vec: Vec<String> = all_probe_targets.into_iter().collect();
            let raw_probe_headers = if all_probe_vec.is_empty() {
                Vec::new()
            } else {
                self.world_info_repository
                    .list_entry_headers_for_books(&all_probe_vec)
                    .await?
            };
            let live_probe_books: HashSet<&str> = raw_probe_headers
                .iter()
                .map(|h| h.book_name.as_str())
                .collect();

            let mut live_target_books: Vec<String> = candidate_target_set
                .iter()
                .filter(|cand| live_probe_books.contains(cand.as_str()))
                .cloned()
                .collect();
            let mut canonical_scope = if headers.is_empty() {
                canonical_scope_books(source_book, &[] as &[String])
            } else {
                canonical_scope_books(source_book, &live_target_books)
            };
            let mut target_scope_hash = compute_scope_hash(&canonical_scope);

            let live_active_siblings: Vec<String> = active_scope_probe_set
                .iter()
                .filter(|cand| live_probe_books.contains(cand.as_str()))
                .cloned()
                .collect();
            let live_active_scope = canonical_scope_books(source_book, &live_active_siblings);

            // Snapshot-before-read CAS Step B: capture `existing_scope_view` for
            // `(source_book, target_scope_hash)` BEFORE reading compiled entries, units, aliases,
            // or dependencies!
            let mut existing_scope_view = self
                .world_compiler_repository
                .list_book_scope_views(&source_slice, &target_scope_hash)
                .await?
                .into_iter()
                .find(|v| v.book_name == source_book && v.scope_hash == target_scope_hash);
            let mut expected_scope_generation = existing_scope_view
                .as_ref()
                .map(|v| v.graph_generation)
                .unwrap_or(0);

            let compiled_entries = self
                .world_compiler_repository
                .list_compiled_entries(&source_slice)
                .await?;
            if compiled_entries.is_empty() && !headers.is_empty() {
                return Ok(false);
            }
            let existing_by_uid: HashMap<i64, CompiledEntryRecord> = compiled_entries
                .into_iter()
                .map(|rec| (rec.uid, rec))
                .collect();
            let sha_by_uid: HashMap<i64, String> = existing_by_uid
                .iter()
                .map(|(uid, rec)| (*uid, rec.content_sha256.clone()))
                .collect();

            let mut units_by_uid = HashMap::<i64, Vec<CompiledUnit>>::new();
            for unit in self
                .world_compiler_repository
                .list_compiled_units(&source_slice)
                .await?
            {
                units_by_uid.entry(unit.uid).or_default().push(unit);
            }
            let persisted_aliases = deduplicate_and_sort_aliases(
                self.world_compiler_repository
                    .list_compiled_entity_aliases(&source_slice)
                    .await?,
            );
            let existing_deps = self
                .world_compiler_repository
                .list_compiled_dependencies_in_scope(&source_slice, &target_scope_hash)
                .await?;

            // Fallback for `PersistedTargets` when `existing_book_state` had empty/missing
            // `scope_books` yet historical edges targeted other live books.
            let mut target_headers: Vec<WorldEntryHeader> =
                if matches!(scope_mode, SingleBookGraphScopeMode::PersistedTargets)
                    && !headers.is_empty()
                {
                    let mut extra_targets = BTreeSet::<String>::new();
                    for edge in &existing_deps {
                        let trimmed = edge.target_book.trim();
                        if !trimmed.is_empty()
                            && trimmed != source_book
                            && !candidate_target_set.contains(trimmed)
                        {
                            extra_targets.insert(trimmed.to_string());
                        }
                    }
                    if !extra_targets.is_empty() {
                        let extra_vec: Vec<String> = extra_targets.into_iter().collect();
                        let extra_headers = self
                            .world_info_repository
                            .list_entry_headers_for_books(&extra_vec)
                            .await?;
                        let extra_live: HashSet<&str> =
                            extra_headers.iter().map(|h| h.book_name.as_str()).collect();
                        for cand in &extra_vec {
                            if extra_live.contains(cand.as_str())
                                && !live_target_books.contains(cand)
                            {
                                live_target_books.push(cand.clone());
                            }
                        }
                        live_target_books.sort();
                        live_target_books.dedup();
                        canonical_scope = canonical_scope_books(source_book, &live_target_books);
                        let updated_hash = compute_scope_hash(&canonical_scope);
                        if updated_hash != target_scope_hash {
                            target_scope_hash = updated_hash;
                            existing_scope_view = self
                                .world_compiler_repository
                                .list_book_scope_views(&source_slice, &target_scope_hash)
                                .await?
                                .into_iter()
                                .find(|v| {
                                    v.book_name == source_book && v.scope_hash == target_scope_hash
                                });
                            expected_scope_generation = existing_scope_view
                                .as_ref()
                                .map(|v| v.graph_generation)
                                .unwrap_or(0);
                        }
                        let live_target_set: HashSet<&str> =
                            live_target_books.iter().map(String::as_str).collect();
                        raw_probe_headers
                            .into_iter()
                            .chain(extra_headers)
                            .filter(|h| live_target_set.contains(h.book_name.as_str()))
                            .collect()
                    } else {
                        let live_target_set: HashSet<&str> =
                            live_target_books.iter().map(String::as_str).collect();
                        raw_probe_headers
                            .into_iter()
                            .filter(|h| live_target_set.contains(h.book_name.as_str()))
                            .collect()
                    }
                } else {
                    let live_target_set: HashSet<&str> =
                        live_target_books.iter().map(String::as_str).collect();
                    raw_probe_headers
                        .into_iter()
                        .filter(|h| live_target_set.contains(h.book_name.as_str()))
                        .collect()
                };
            target_headers.sort_by(|a, b| {
                a.book_name
                    .cmp(&b.book_name)
                    .then_with(|| a.uid.cmp(&b.uid))
            });
            let canonical_scope_set: HashSet<&str> =
                canonical_scope.iter().map(String::as_str).collect();

            // Snapshot sibling revisions BEFORE reading target aliases/IR or embedding so a
            // mid-flight sibling edit cannot race past a brand-new (`gen = 0`) scope CAS check.
            let mut snapshot_sibling_revisions = BTreeMap::<String, Option<i64>>::new();
            for sib in &live_target_books {
                let sib_rev = self
                    .world_info_repository
                    .get_world_book_meta(sib)
                    .await?
                    .map(|m| m.revision);
                snapshot_sibling_revisions.insert(sib.clone(), sib_rev);
            }

            let target_aliases = if live_target_books.is_empty() {
                Vec::new()
            } else {
                deduplicate_and_sort_aliases(
                    self.world_compiler_repository
                        .list_compiled_entity_aliases(&live_target_books)
                        .await?,
                )
            };
            let target_compiled_by_key: HashMap<(String, i64), CompiledEntryRecord> =
                if live_target_books.is_empty() {
                    HashMap::new()
                } else {
                    self.world_compiler_repository
                        .list_compiled_entries(&live_target_books)
                        .await?
                        .into_iter()
                        .map(|rec| ((rec.book_name.clone(), rec.uid), rec))
                        .collect()
                };

            let mut aliases_by_uid = HashMap::<i64, Vec<CompiledEntityAlias>>::new();
            for alias in persisted_aliases {
                aliases_by_uid.entry(alias.uid).or_default().push(alias);
            }

            let mut any_alias_synthesized = false;
            let mut prepared_entries = Vec::<(
                WorldEntry,
                CompiledEntryBundle,
                String,
                Vec<CompiledEntityAlias>,
            )>::new();
            let mut source_book_aliases = Vec::<CompiledEntityAlias>::new();
            for header in &headers {
                if header.disabled {
                    continue;
                }
                let Some(rec) = existing_by_uid.get(&header.uid) else {
                    continue;
                };
                let mut entry_units = units_by_uid.remove(&header.uid).unwrap_or_default();
                entry_units.sort_by(|a, b| a.unit_id.cmp(&b.unit_id));
                let bundle = CompiledEntryBundle {
                    entry: rec.clone(),
                    units: entry_units,
                    triples: Vec::new(),
                };
                if !is_bundle_eligible_for_semantic_graph(false, &bundle) {
                    continue;
                }
                let stub = header.to_matcher_stub();
                let persisted_for_uid = aliases_by_uid.remove(&header.uid).unwrap_or_default();
                let preserved_for_uid = match scope_mode {
                    SingleBookGraphScopeMode::ExplicitScope {
                        preserved_local_aliases,
                        ..
                    } => preserved_local_aliases
                        .get(&header.uid)
                        .filter(|(sha, aliases)| *sha == rec.content_sha256 && !aliases.is_empty())
                        .map(|(_, aliases)| aliases),
                    SingleBookGraphScopeMode::PinnedScopeView { .. }
                    | SingleBookGraphScopeMode::PersistedTargets => None,
                };
                let (canonical, entry_aliases) = if let Some(preserved) = preserved_for_uid {
                    let canonical = preserved[0].canonical_name.clone();
                    let mut combined = preserved.clone();
                    for alias in persisted_for_uid {
                        if alias.alias_source == "llm" {
                            combined.push(alias);
                        }
                    }
                    (canonical, deduplicate_and_sort_aliases(combined))
                } else if !persisted_for_uid.is_empty() {
                    let canonical = persisted_for_uid[0].canonical_name.clone();
                    (canonical, deduplicate_and_sort_aliases(persisted_for_uid))
                } else {
                    let (canonical, extracted) = extract_entry_entity_aliases(&stub, &bundle.units);
                    if !extracted.is_empty() {
                        any_alias_synthesized = true;
                    }
                    (canonical, deduplicate_and_sort_aliases(extracted))
                };
                source_book_aliases.extend(entry_aliases.iter().cloned());
                prepared_entries.push((stub, bundle, canonical, entry_aliases));
            }
            source_book_aliases = deduplicate_and_sort_aliases(source_book_aliases);

            let mut all_aliases = source_book_aliases.clone();
            all_aliases.extend(target_aliases.iter().cloned());
            all_aliases = deduplicate_and_sort_aliases(all_aliases);

            let resolve_inputs: Vec<(&WorldEntry, &[CompiledUnit])> = prepared_entries
                .iter()
                .map(|(entry, bundle, _, _)| (entry, bundle.units.as_slice()))
                .collect();
            let (local_edges, unresolved_mentions) =
                resolve_and_filter_local_edges(&resolve_inputs, &all_aliases);
            let mut resolved_edges: Vec<CandidateCompiledEdge> = local_edges
                .into_iter()
                .map(CandidateCompiledEdge::local)
                .collect();

            // Re-validate any prior LLM-compiled edges for live source entries targeting books in
            // `canonical_scope` so stale LLM edges targeting mutated UIDs are removed and
            // out-of-scope targets never leak into this scope view.
            let live_source_uids: HashSet<i64> = prepared_entries
                .iter()
                .map(|(entry, _, _, _)| entry.uid)
                .collect();
            let mut llm_recheck_by_uid = BTreeMap::<i64, Vec<LlmExtractedDependency>>::new();
            let mut overridden_llm_uids = HashSet::<i64>::new();
            if let SingleBookGraphScopeMode::ExplicitScope {
                preserved_local_llm_deps,
                ..
            } = scope_mode
            {
                for (uid, deps) in preserved_local_llm_deps {
                    if live_source_uids.contains(uid) {
                        overridden_llm_uids.insert(*uid);
                        if !deps.is_empty() {
                            llm_recheck_by_uid
                                .entry(*uid)
                                .or_default()
                                .extend(deps.iter().cloned());
                        }
                    }
                }
            }
            for edge in &existing_deps {
                if edge.resolution_source == EdgeResolutionSource::LlmCompiled
                    && live_source_uids.contains(&edge.source_uid)
                    && !overridden_llm_uids.contains(&edge.source_uid)
                {
                    let in_scope = match scope_mode {
                        SingleBookGraphScopeMode::ExplicitScope {
                            scoped_book_names, ..
                        } => scoped_book_names.contains(&edge.target_book),
                        SingleBookGraphScopeMode::PinnedScopeView { .. }
                        | SingleBookGraphScopeMode::PersistedTargets => {
                            canonical_scope_set.contains(edge.target_book.as_str())
                        }
                    };
                    if in_scope {
                        llm_recheck_by_uid
                            .entry(edge.source_uid)
                            .or_default()
                            .push(llm_extracted_dependency_from_edge(edge));
                    }
                }
            }
            if !llm_recheck_by_uid.is_empty() {
                let recheck_owned: Vec<(i64, Vec<LlmExtractedDependency>)> =
                    llm_recheck_by_uid.into_iter().collect();
                let recheck_refs: Vec<(&str, i64, &[LlmExtractedDependency])> = recheck_owned
                    .iter()
                    .map(|(uid, deps)| (source_book, *uid, deps.as_slice()))
                    .collect();
                resolved_edges.extend(resolve_llm_dependencies_with_provenance(
                    &recheck_refs,
                    &all_aliases,
                ));
            }

            let vector_link_mentions: Vec<(String, i64, CandidateDependencyMention)> =
                if current_model_profile.is_some() {
                    unresolved_mentions
                        .into_iter()
                        .filter(|(_, _, m)| {
                            !is_opaque_code_identifier(&m.mention_raw)
                                && !is_mention_suppressed_for_vector_linking(m)
                        })
                        .collect()
                } else {
                    Vec::new()
                };
            let mut vector_linking_complete = current_model_profile.is_some();
            if !vector_link_mentions.is_empty() {
                let mut target_units_by_key = HashMap::<(String, i64), Vec<CompiledUnit>>::new();
                if !live_target_books.is_empty() {
                    for unit in self
                        .world_compiler_repository
                        .list_compiled_units(&live_target_books)
                        .await?
                    {
                        target_units_by_key
                            .entry((unit.book_name.clone(), unit.uid))
                            .or_default()
                            .push(unit);
                    }
                    for units in target_units_by_key.values_mut() {
                        units.sort_by(|a, b| a.unit_id.cmp(&b.unit_id));
                    }
                }

                let mut targets_by_key =
                    BTreeMap::<(String, i64, String), SemanticLinkTarget>::new();
                for (entry, bundle, canonical, entry_aliases) in &prepared_entries {
                    push_semantic_link_targets_for_entry(
                        &mut targets_by_key,
                        source_book,
                        entry.uid,
                        canonical,
                        entry_aliases,
                        &bundle.entry.core_card,
                        &bundle.units,
                    );
                }
                let mut target_aliases_by_key =
                    BTreeMap::<(String, i64), (String, Vec<CompiledEntityAlias>)>::new();
                for alias in &target_aliases {
                    let slot = target_aliases_by_key
                        .entry((alias.book_name.clone(), alias.uid))
                        .or_insert_with(|| (alias.canonical_name.clone(), Vec::new()));
                    slot.1.push(alias.clone());
                }
                for ((t_book, t_uid), (canonical, entry_aliases)) in target_aliases_by_key {
                    let key = (t_book.clone(), t_uid);
                    let core_card = target_compiled_by_key
                        .get(&key)
                        .map(|r| r.core_card.as_str())
                        .unwrap_or("");
                    let units = target_units_by_key
                        .get(&key)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    push_semantic_link_targets_for_entry(
                        &mut targets_by_key,
                        &t_book,
                        t_uid,
                        &canonical,
                        &entry_aliases,
                        core_card,
                        units,
                    );
                }

                let unique_targets: Vec<SemanticLinkTarget> =
                    targets_by_key.into_values().collect();
                if has_linkable_vector_target_pair(&vector_link_mentions, &unique_targets) {
                    let (vector_edges, succeeded) = self
                        .link_unresolved_mentions_via_vectors_with_mode(
                            &unique_targets,
                            &vector_link_mentions,
                            local_embedding_model,
                            false,
                            None,
                            diagnostics,
                        )
                        .await;
                    if succeeded {
                        extend_vector_candidate_edges_without_shadowing_explicit(
                            &mut resolved_edges,
                            vector_edges,
                        );
                    } else {
                        vector_linking_complete = false;
                    }
                }
            }

            // Compute corpus digest matching `canonical_scope` (`{source_book} U live_target_books`)
            // including `alias.unit_id` so subsequent scoped compiles recognize this scope view.
            let mut digest_tuples = Vec::<(&str, i64, &str, &str, &str)>::new();
            for header in &headers {
                if header.disabled {
                    continue;
                }
                let sha = sha_by_uid
                    .get(&header.uid)
                    .map(String::as_str)
                    .unwrap_or(header.content_sha256.as_str());
                digest_tuples.push((source_book, header.uid, "", "", sha));
            }
            for alias in &source_book_aliases {
                let sha = sha_by_uid.get(&alias.uid).map(String::as_str).unwrap_or("");
                digest_tuples.push((
                    alias.book_name.as_str(),
                    alias.uid,
                    alias.unit_id.as_str(),
                    alias.alias_norm.as_str(),
                    sha,
                ));
            }
            for header in &target_headers {
                if header.disabled {
                    continue;
                }
                let sha = target_compiled_by_key
                    .get(&(header.book_name.clone(), header.uid))
                    .map(|r| r.content_sha256.as_str())
                    .unwrap_or(header.content_sha256.as_str());
                digest_tuples.push((header.book_name.as_str(), header.uid, "", "", sha));
            }
            for alias in &target_aliases {
                let sha = target_compiled_by_key
                    .get(&(alias.book_name.clone(), alias.uid))
                    .map(|r| r.content_sha256.as_str())
                    .unwrap_or("");
                digest_tuples.push((
                    alias.book_name.as_str(),
                    alias.uid,
                    alias.unit_id.as_str(),
                    alias.alias_norm.as_str(),
                    sha,
                ));
            }
            let corpus_aliases_digest = compute_corpus_aliases_digest(&digest_tuples);
            let live_hashes = collect_live_non_disabled_hashes(&headers, &sha_by_uid);
            let graph_fingerprint =
                compute_book_graph_fingerprint(book_revision, &live_hashes, &corpus_aliases_digest);
            let persisted_vector_profile = if vector_linking_complete {
                current_model_profile.clone().unwrap_or_default()
            } else {
                String::new()
            };

            let (intra_edges, cross_edges) = split_book_candidate_edges_intra_cross(
                source_book,
                resolved_edges
                    .into_iter()
                    .filter(|c| c.edge.source_book == source_book)
                    .collect(),
            );

            let is_external_refresh = matches!(
                scope_mode,
                SingleBookGraphScopeMode::PinnedScopeView { .. }
                    | SingleBookGraphScopeMode::PersistedTargets
            );
            let intra_state_complete = existing_book_state
                .as_ref()
                .is_some_and(|s| s.is_complete() && s.book_revision == book_revision)
                || existing_scope_view
                    .as_ref()
                    .is_some_and(|v| v.is_complete() && v.book_revision == book_revision);
            let intra_vector_profile_valid = match current_model_profile.as_deref() {
                Some(profile) => existing_book_state
                    .as_ref()
                    .is_some_and(|s| s.vector_linked_model_profile == profile),
                None => true,
            };
            let snapshot_matches_active_scope = match scope_mode {
                SingleBookGraphScopeMode::ExplicitScope { .. }
                | SingleBookGraphScopeMode::PersistedTargets => true,
                SingleBookGraphScopeMode::PinnedScopeView { .. } => {
                    existing_book_state.as_ref().is_some_and(|s| {
                        !s.scope_books.is_empty() && live_active_scope == canonical_scope
                    })
                }
            };
            // Never allow an inactive `PinnedScopeView` refresh (`book_graph_state_update = None`)
            // to overwrite shared `scope_hash = ''` intra-book edges, which must remain locked to
            // `world_ir_book_graph_state.vector_linked_model_profile`.
            let allow_shared_intra_mutation =
                snapshot_matches_active_scope || existing_book_state.is_none();

            let intra_graph_version_valid = existing_book_state
                .as_ref()
                .is_some_and(|s| is_current_book_graph_fingerprint_version(&s.graph_fingerprint));

            let reuse_aliases =
                is_external_refresh && intra_state_complete && !any_alias_synthesized;
            let reuse_intra_edges =
                reuse_aliases && intra_vector_profile_valid && intra_graph_version_valid;

            let aliases_arg = if reuse_aliases {
                None
            } else {
                Some(source_book_aliases)
            };
            let intra_arg = if reuse_intra_edges || !allow_shared_intra_mutation {
                None
            } else {
                Some(intra_edges)
            };

            // Guard active-scope updates and sibling book revisions right before publish:
            // - If a concurrent foreground compile rotated or advanced `source_book`'s active
            //   `world_ir_book_graph_state` during our read/embed window, retry from a fresh
            //   snapshot so we never flip active scope or overwrite newer state.
            // - If any sibling book in `live_target_books` advanced revision mid-flight, retry so
            //   a brand-new (`gen = 0`) scope view never publishes stale cross-book edges.
            let mut pre_publish_conflict: Option<String> = None;
            if snapshot_matches_active_scope {
                let live_book_state = self
                    .world_compiler_repository
                    .list_book_graph_states(&source_slice)
                    .await?
                    .into_iter()
                    .find(|s| s.book_name == source_book);
                let live_book_gen = live_book_state
                    .as_ref()
                    .map(|s| s.graph_generation)
                    .unwrap_or(0);
                if live_book_gen != snapshot_book_generation {
                    pre_publish_conflict = Some(format!(
                        "active book_graph_state changed concurrently (expected gen {snapshot_book_generation}, current {live_book_gen})"
                    ));
                }
            }
            if pre_publish_conflict.is_none() {
                for (sib, snap_rev) in &snapshot_sibling_revisions {
                    let live_sib_rev = self
                        .world_info_repository
                        .get_world_book_meta(sib)
                        .await?
                        .map(|m| m.revision);
                    if live_sib_rev != *snap_rev {
                        pre_publish_conflict = Some(format!(
                            "sibling `{sib}` revision changed concurrently (expected {snap_rev:?}, current {live_sib_rev:?})"
                        ));
                        break;
                    }
                }
            }

            let active_vector_profile = if reuse_intra_edges && current_model_profile.is_none() {
                existing_book_state
                    .as_ref()
                    .map(|s| s.vector_linked_model_profile.clone())
                    .unwrap_or_default()
            } else {
                persisted_vector_profile.clone()
            };
            let scope_view_vector_profile =
                if !allow_shared_intra_mutation && !intra_vector_profile_valid {
                    String::new()
                } else {
                    persisted_vector_profile
                };

            let completed_at_ms = now_epoch_ms();
            let scope_view = CompiledBookScopeView {
                book_name: source_book.to_string(),
                scope_hash: target_scope_hash,
                book_revision,
                graph_generation: 0,
                graph_fingerprint: graph_fingerprint.clone(),
                scope_books: canonical_scope.clone(),
                vector_linked_model_profile: scope_view_vector_profile,
                completed_at_ms,
                last_used_at_ms: completed_at_ms,
            };
            let book_graph_state_update =
                snapshot_matches_active_scope.then(|| CompiledBookGraphState {
                    book_name: source_book.to_string(),
                    book_revision,
                    graph_generation: 0,
                    graph_fingerprint,
                    scope_books: canonical_scope,
                    vector_linked_model_profile: active_vector_profile,
                    completed_at_ms,
                });

            let mutates_shared_graph =
                aliases_arg.is_some() || intra_arg.is_some() || book_graph_state_update.is_some();
            let guard_shared_graph_gen = mutates_shared_graph
                || (!allow_shared_intra_mutation
                    && !scope_view.vector_linked_model_profile.is_empty());
            let expected_active_scope_books = if book_graph_state_update.is_some()
                && matches!(
                    scope_mode,
                    SingleBookGraphScopeMode::PersistedTargets
                        | SingleBookGraphScopeMode::PinnedScopeView { .. }
                ) {
                existing_book_state.as_ref().map(|s| s.scope_books.clone())
            } else {
                None
            };
            let expected_sibling_revisions: Vec<(String, Option<i64>)> = snapshot_sibling_revisions
                .iter()
                .map(|(sib, rev)| (sib.clone(), *rev))
                .collect();
            let cas = ScopedSemanticGraphCas {
                expected_book_revision,
                expected_scope_generation: Some(expected_scope_generation),
                expected_book_graph_generation: guard_shared_graph_gen
                    .then_some(snapshot_book_generation),
                expected_active_scope_books,
                expected_sibling_revisions,
            };

            let publish_result = if let Some(conflict_msg) = pre_publish_conflict {
                Err(DomainError::Conflict(conflict_msg))
            } else {
                let publish_lock = self.book_publish_lock(source_book);
                let publish_guard = publish_lock.lock().await;
                if let Some(req_profile) = requested_model_profile.as_deref()
                    && (expected_model_epoch.is_some()
                        || (mutates_shared_graph && current_model_profile.is_some()))
                    && self.is_background_model_superseded_for_epoch(
                        source_book,
                        req_profile,
                        expected_model_epoch,
                    )
                {
                    drop(publish_guard);
                    diagnostics.push(format!(
                        "semantic_graph_compile_superseded_model[{source_book}]: requested_model={req_profile}"
                    ));
                    return Ok(false);
                }
                let res = self
                    .world_compiler_repository
                    .replace_book_scoped_semantic_graph(
                        source_book,
                        &cas,
                        aliases_arg,
                        intra_arg,
                        cross_edges,
                        scope_view,
                        book_graph_state_update,
                    )
                    .await;
                drop(publish_guard);
                res
            };

            match publish_result {
                Ok(_next_gen) => return Ok(true),
                Err(DomainError::Conflict(msg)) => {
                    diagnostics.push(format!(
                        "{conflict_diag_prefix}[{source_book}]: {}",
                        sanitize_text_for_log(&msg)
                    ));
                    let live_rev = self
                        .world_info_repository
                        .get_world_book_meta(source_book)
                        .await?
                        .map(|m| m.revision);
                    if live_rev != expected_book_revision {
                        return Ok(false);
                    }
                    if attempt + 1 < max_attempts {
                        continue;
                    }
                    return Ok(false);
                }
                Err(err) => return Err(ApplicationError::from(err)),
            }
        }

        Ok(false)
    }

    /// Re-resolves persisted cross-book dependencies for any external `(source_book, scope_books)`
    /// views referencing `changed_books` (excluding books already freshly rebuilt for
    /// `current_compile_scope_hash`), using persisted units and aliases with zero entry-body reads
    /// on `source_book` and without touching unrelated cached scopes or flipping non-active
    /// `world_ir_book_graph_state` pointers.
    async fn refresh_external_dependent_books_for_changed_targets(
        &self,
        changed_books: &[String],
        scoped_books: &HashSet<String>,
        current_compile_scope_hash: &str,
        allow_inline_vector_linking: bool,
        local_embedding_model: LocalEmbeddingModel,
        diagnostics: &mut Vec<String>,
    ) -> Result<(), ApplicationError> {
        enum ExternalRefreshTarget {
            PinnedView {
                source_book: String,
                scope_books: Vec<String>,
            },
            PersistedTargets {
                source_book: String,
            },
        }

        if changed_books.is_empty() {
            return Ok(());
        }

        let changed_set: HashSet<&str> = changed_books
            .iter()
            .map(String::as_str)
            .filter(|b| !b.is_empty())
            .collect();

        let referencing_scope_views = self
            .world_compiler_repository
            .list_all_book_scope_views_referencing(changed_books)
            .await?;
        let inbound_edges = self
            .world_compiler_repository
            .list_compiled_dependencies_for_targets(changed_books)
            .await?;
        let scope_referencing_books = self
            .world_compiler_repository
            .list_books_with_graph_scope_referencing(changed_books)
            .await?;

        let mut seen_targets = HashSet::<(String, String)>::new();
        let mut books_with_scope_views = HashSet::<String>::new();
        let mut refresh_targets = Vec::<ExternalRefreshTarget>::new();

        for view in referencing_scope_views {
            if view.book_name.is_empty() || changed_set.contains(view.book_name.as_str()) {
                continue;
            }
            let canonical_scope = canonical_scope_books(&view.book_name, &view.scope_books);
            let view_scope_hash = compute_scope_hash(&canonical_scope);
            if scoped_books.contains(&view.book_name)
                && !current_compile_scope_hash.is_empty()
                && view_scope_hash == current_compile_scope_hash
            {
                continue;
            }
            if seen_targets.insert((view.book_name.clone(), view_scope_hash)) {
                books_with_scope_views.insert(view.book_name.clone());
                refresh_targets.push(ExternalRefreshTarget::PinnedView {
                    source_book: view.book_name,
                    scope_books: canonical_scope,
                });
            }
        }

        // Fallback discovery for legacy repos or active `world_ir_book_graph_state` rows not yet
        // represented in `world_ir_book_scope_views`.
        let mut fallback_source_set = BTreeSet::<String>::new();
        for edge in inbound_edges {
            if !edge.source_book.is_empty()
                && !scoped_books.contains(&edge.source_book)
                && !changed_set.contains(edge.source_book.as_str())
            {
                fallback_source_set.insert(edge.source_book);
            }
        }
        for book in scope_referencing_books {
            if !book.is_empty()
                && !scoped_books.contains(&book)
                && !changed_set.contains(book.as_str())
            {
                fallback_source_set.insert(book);
            }
        }
        let fallback_books: Vec<String> = fallback_source_set.into_iter().collect();
        if !fallback_books.is_empty() {
            let fallback_states: HashMap<String, CompiledBookGraphState> = self
                .world_compiler_repository
                .list_book_graph_states(&fallback_books)
                .await?
                .into_iter()
                .map(|s| (s.book_name.clone(), s))
                .collect();
            for source_book in fallback_books {
                if let Some(state) = fallback_states.get(&source_book) {
                    let state_references_changed = state
                        .scope_books
                        .iter()
                        .any(|b| changed_set.contains(b.as_str()))
                        || (state.scope_books.is_empty()
                            && !books_with_scope_views.contains(&source_book));
                    if !state_references_changed {
                        continue;
                    }
                    let canonical = canonical_scope_books(&source_book, &state.scope_books);
                    let sh = compute_scope_hash(&canonical);
                    if seen_targets.contains(&(source_book.clone(), sh.clone())) {
                        continue;
                    }
                    seen_targets.insert((source_book.clone(), sh));
                    refresh_targets.push(ExternalRefreshTarget::PersistedTargets { source_book });
                } else if !books_with_scope_views.contains(&source_book) {
                    refresh_targets.push(ExternalRefreshTarget::PersistedTargets { source_book });
                }
            }
        }

        for target in refresh_targets {
            match target {
                ExternalRefreshTarget::PinnedView {
                    source_book,
                    scope_books,
                } => {
                    self.refresh_single_book_semantic_graph_with_cas_retry(
                        &source_book,
                        None,
                        SingleBookGraphScopeMode::PinnedScopeView {
                            target_scope_books: &scope_books,
                        },
                        MAX_EXTERNAL_REFRESH_CAS_ATTEMPTS,
                        "semantic_graph_external_refresh_cas_conflict",
                        allow_inline_vector_linking,
                        local_embedding_model,
                        None,
                        diagnostics,
                    )
                    .await?;
                }
                ExternalRefreshTarget::PersistedTargets { source_book } => {
                    self.refresh_single_book_semantic_graph_with_cas_retry(
                        &source_book,
                        None,
                        SingleBookGraphScopeMode::PersistedTargets,
                        MAX_EXTERNAL_REFRESH_CAS_ATTEMPTS,
                        "semantic_graph_external_refresh_cas_conflict",
                        allow_inline_vector_linking,
                        local_embedding_model,
                        None,
                        diagnostics,
                    )
                    .await?;
                }
            }
        }

        Ok(())
    }

    async fn are_scope_unit_vectors_synced(
        &self,
        scope_books_data: &[BookUnitVectorReadinessInput<'_>],
        local_model: LocalEmbeddingModel,
    ) -> bool {
        let Some(vector_repo) = self.vector_repository() else {
            return true;
        };
        let ctx = self.embedding_context(local_model);

        for item in scope_books_data {
            if item.headers.iter().any(|h| !h.disabled) && item.compiled_by_uid.is_empty() {
                return false;
            }
            let mut eligible_headers = HashMap::<i64, &WorldEntryHeader>::new();
            for header in item.headers {
                if let Some(rec) = item.compiled_by_uid.get(&header.uid)
                    && is_entry_eligible_for_unit_vector(header, rec)
                {
                    eligible_headers.insert(header.uid, header);
                }
            }
            let mut desired_hashes = HashSet::<i64>::new();
            for unit in item.units {
                if unit.book_name != item.book_name {
                    continue;
                }
                if let Some(header) = eligible_headers.get(&unit.uid)
                    && let Some(rec) = item.compiled_by_uid.get(&unit.uid)
                    && is_unit_eligible_for_unit_vector(unit, header, rec)
                {
                    desired_hashes.insert(compute_unit_vector_hash(unit, header));
                }
            }
            if desired_hashes.is_empty() {
                continue;
            }
            let scope = ctx.scope(&unit_vector_collection_id(item.book_name));
            match vector_repo.list_hashes(&scope).await {
                Ok(stored) => {
                    let stored_set: HashSet<i64> = stored.into_iter().collect();
                    if !desired_hashes.iter().all(|h| stored_set.contains(h)) {
                        return false;
                    }
                }
                Err(_) => return false,
            }
        }

        true
    }

    /// Completes full-scope semantic vector linking (`EdgeResolutionSource::SemanticVector`) for a
    /// single book inside the non-blocking background worker after unit-vector sync finishes,
    /// achieving exact cross-book vector-edge parity with offline
    /// `compile_books(..., sync_unit_vectors: true)`.
    ///
    /// Uses zero entry-body reads (persisted compiled units + persisted aliases + header stubs),
    /// embeds in micro-batches (`BACKGROUND_UNIT_VECTOR_EMBED_BATCH_SIZE = 4`) while yielding to
    /// foreground queries, verifies cross-book unit-vector readiness before stamping
    /// `vector_linked_model_profile`, and publishes under scope-view generation CAS
    /// (`expected_scope_generation = Some(snapshot_scope_gen)`) so stale background tasks can
    /// never overwrite same-revision newer graph generations or flip the active-scope pointer.
    /// Returns `Ok(true)` if vector linking published a fresh scope view, or `Ok(false)` when
    /// already up to date / skipped / aborted stale / CAS conflicted.
    #[cfg(test)]
    pub(super) async fn complete_background_semantic_vector_linking_for_book(
        &self,
        book_name: &str,
        scope_books: &[String],
        local_model: LocalEmbeddingModel,
        diagnostics: &mut Vec<String>,
    ) -> Result<bool, ApplicationError> {
        self.complete_background_semantic_vector_linking_for_book_with_epoch(
            book_name,
            scope_books,
            local_model,
            None,
            diagnostics,
        )
        .await
    }

    pub(super) async fn complete_background_semantic_vector_linking_for_book_with_epoch(
        &self,
        book_name: &str,
        scope_books: &[String],
        local_model: LocalEmbeddingModel,
        expected_model_epoch: Option<u64>,
        diagnostics: &mut Vec<String>,
    ) -> Result<bool, ApplicationError> {
        let book_name = book_name.trim();
        if book_name.is_empty() || self.embedding_service().is_none() {
            return Ok(false);
        }

        let scope_profile = self.embedding_context(local_model).scope("").profile;

        // Fast-path model-ownership guard before any I/O or embedding: if a newer foreground
        // request has already claimed this book under another model or later epoch, abort.
        if self.is_background_model_superseded_for_epoch(
            book_name,
            &scope_profile,
            expected_model_epoch,
        ) {
            self.invalidate_unit_vector_sync_cache(book_name, &scope_profile);
            diagnostics.push(format!(
                "semantic_graph_background_superseded_model[{book_name}]: requested_model={scope_profile}"
            ));
            return Ok(false);
        }
        let book_slice = [book_name.to_string()];

        let Some(meta) = self
            .world_info_repository
            .get_world_book_meta(book_name)
            .await?
        else {
            return Ok(false);
        };
        let snapshot_revision = meta.revision;

        // Snapshot-before-read CAS Step A: capture `existing_book_state` BEFORE any
        // entry/unit/alias/dep loading or embedding.
        let Some(existing_book_state) = self
            .world_compiler_repository
            .list_book_graph_states(&book_slice)
            .await?
            .into_iter()
            .find(|s| s.book_name == book_name)
        else {
            return Ok(false);
        };
        if !existing_book_state.is_complete()
            || existing_book_state.book_revision != snapshot_revision
        {
            return Ok(false);
        }
        let snapshot_book_generation = existing_book_state.graph_generation;

        // Do not link against stale/uncompiled IR if the book advanced without recompiling yet.
        let manifests = self
            .world_compiler_repository
            .list_book_manifests(&book_slice)
            .await?;
        if let Some(manifest) = manifests.first()
            && manifest.book_revision != snapshot_revision
        {
            return Ok(false);
        }

        // Load `book_name`'s live headers first; empty books have no entries/units to link and
        // are excluded from `live_scope_books` / Step 0's `live_non_empty_scope`.
        let headers = self
            .world_info_repository
            .list_entry_headers_for_books(&book_slice)
            .await?;
        if headers.is_empty() {
            return Ok(false);
        }

        // Foreground `compile_books` / Step 0 is the sole authoritative owner of `scope_books`.
        // - Empty caller `scope_books` (used by background worker / sibling finalization): follow
        //   the book's own persisted `existing_book_state.scope_books` filtered to live non-empty
        //   books.
        // - Non-empty caller `scope_books`: verify its live non-empty canonical scope matches
        //   `existing_book_state.scope_books` OR an existing complete `CompiledBookScopeView` at
        //   `snapshot_revision`; otherwise abort with `semantic_graph_background_scope_stale` so
        //   a stale background task can never widen or revert `scope_books`.
        let has_explicit_scope = scope_books.iter().any(|raw| !raw.trim().is_empty());
        let mut candidate_sibling_set = BTreeSet::<String>::new();
        for raw in existing_book_state
            .scope_books
            .iter()
            .chain(scope_books.iter())
        {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && trimmed != book_name {
                candidate_sibling_set.insert(trimmed.to_string());
            }
        }
        let all_candidate_siblings: Vec<String> = candidate_sibling_set.into_iter().collect();
        let raw_candidate_headers = if all_candidate_siblings.is_empty() {
            Vec::new()
        } else {
            self.world_info_repository
                .list_entry_headers_for_books(&all_candidate_siblings)
                .await?
        };
        let live_non_empty_candidates: HashSet<&str> = raw_candidate_headers
            .iter()
            .map(|h| h.book_name.as_str())
            .collect();

        let live_persisted_siblings: Vec<String> = existing_book_state
            .scope_books
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty() && *s != book_name && live_non_empty_candidates.contains(*s))
            .map(str::to_string)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let live_persisted_scope = canonical_scope_books(book_name, &live_persisted_siblings);

        // Snapshot-before-read CAS Step B: resolve `effective_scope_books` & capture
        // `existing_scope_view` (`snapshot_scope_gen`) BEFORE reading entries, units, aliases, or
        // dependencies!
        let (live_sibling_books, effective_scope_books, effective_scope_hash, existing_scope_view) =
            if has_explicit_scope {
                let live_requested_siblings: Vec<String> = scope_books
                    .iter()
                    .map(|s| s.trim())
                    .filter(|s| {
                        !s.is_empty() && *s != book_name && live_non_empty_candidates.contains(*s)
                    })
                    .map(str::to_string)
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                let live_requested_scope =
                    canonical_scope_books(book_name, &live_requested_siblings);
                let requested_scope_hash = compute_scope_hash(&live_requested_scope);
                let requested_scope_view = self
                    .world_compiler_repository
                    .list_book_scope_views(&book_slice, &requested_scope_hash)
                    .await?
                    .into_iter()
                    .find(|v| v.book_name == book_name && v.scope_hash == requested_scope_hash);

                let matches_active_book_state = existing_book_state.scope_books.is_empty()
                    || live_requested_scope == live_persisted_scope;
                let matches_cached_scope_view = requested_scope_view.as_ref().is_some_and(|v| {
                    v.is_complete()
                        && v.book_revision == snapshot_revision
                        && v.scope_books == live_requested_scope
                });
                if !matches_active_book_state && !matches_cached_scope_view {
                    diagnostics.push(format!(
                        "semantic_graph_background_scope_stale[{book_name}]: requested={live_requested_scope:?} persisted={live_persisted_scope:?}"
                    ));
                    return Ok(false);
                }
                (
                    live_requested_siblings,
                    live_requested_scope,
                    requested_scope_hash,
                    requested_scope_view,
                )
            } else {
                let eff_siblings = if !existing_book_state.scope_books.is_empty() {
                    live_persisted_siblings.clone()
                } else {
                    Vec::new()
                };
                let eff_scope = canonical_scope_books(book_name, &eff_siblings);
                let eff_hash = compute_scope_hash(&eff_scope);
                let view = self
                    .world_compiler_repository
                    .list_book_scope_views(&book_slice, &eff_hash)
                    .await?
                    .into_iter()
                    .find(|v| v.book_name == book_name && v.scope_hash == eff_hash);
                (eff_siblings, eff_scope, eff_hash, view)
            };

        let snapshot_scope_gen = existing_scope_view
            .as_ref()
            .map(|v| v.graph_generation)
            .unwrap_or(0);
        let is_active_scope = !existing_book_state.scope_books.is_empty()
            && live_persisted_scope == effective_scope_books;

        // Shared intra-book edges (`scope_hash = ''`) are owned exclusively by the active scope
        // and locked to `world_ir_book_graph_state.vector_linked_model_profile`. An inactive
        // cached scope running under a different embedding model MUST NOT replace shared
        // intra-book edges or stamp a mismatched scope view as complete.
        if !is_active_scope && existing_book_state.vector_linked_model_profile != scope_profile {
            self.invalidate_unit_vector_sync_cache(book_name, &scope_profile);
            diagnostics.push(format!(
                "semantic_graph_background_deferred_shared_intra_model[{book_name}]: active_model={} requested_model={scope_profile}",
                existing_book_state.vector_linked_model_profile
            ));
            return Ok(false);
        }

        let live_sibling_set: HashSet<&str> =
            live_sibling_books.iter().map(String::as_str).collect();
        let sibling_headers: Vec<WorldEntryHeader> = raw_candidate_headers
            .into_iter()
            .filter(|h| live_sibling_set.contains(h.book_name.as_str()))
            .collect();
        let effective_scope_set: HashSet<&str> =
            effective_scope_books.iter().map(String::as_str).collect();

        // Snapshot sibling revisions BEFORE reading sibling IR/aliases or embedding so a
        // mid-flight sibling mutation can never slip past a brand-new (`gen = 0`) scope view.
        let mut snapshot_sibling_revisions = BTreeMap::<String, Option<i64>>::new();
        for sib in &live_sibling_books {
            let sib_rev = self
                .world_info_repository
                .get_world_book_meta(sib)
                .await?
                .map(|m| m.revision);
            snapshot_sibling_revisions.insert(sib.clone(), sib_rev);
        }

        // Load persisted IR + aliases + units across `effective_scope_books` (0 body reads).
        let compiled_entries = self
            .world_compiler_repository
            .list_compiled_entries(&book_slice)
            .await?;
        if compiled_entries.is_empty() && !headers.is_empty() {
            return Ok(false);
        }

        let existing_by_uid: HashMap<i64, CompiledEntryRecord> = compiled_entries
            .into_iter()
            .map(|rec| (rec.uid, rec))
            .collect();
        let sha_by_uid: HashMap<i64, String> = existing_by_uid
            .iter()
            .map(|(uid, rec)| (*uid, rec.content_sha256.clone()))
            .collect();

        let self_units = self
            .world_compiler_repository
            .list_compiled_units(&book_slice)
            .await?;
        let mut units_by_uid = HashMap::<i64, Vec<CompiledUnit>>::new();
        for unit in &self_units {
            units_by_uid.entry(unit.uid).or_default().push(unit.clone());
        }

        let persisted_aliases = deduplicate_and_sort_aliases(
            self.world_compiler_repository
                .list_compiled_entity_aliases(&book_slice)
                .await?,
        );
        let sibling_compiled_entries = if live_sibling_books.is_empty() {
            Vec::new()
        } else {
            self.world_compiler_repository
                .list_compiled_entries(&live_sibling_books)
                .await?
        };
        let sibling_units = if live_sibling_books.is_empty() {
            Vec::new()
        } else {
            self.world_compiler_repository
                .list_compiled_units(&live_sibling_books)
                .await?
        };
        let sibling_aliases = if live_sibling_books.is_empty() {
            Vec::new()
        } else {
            deduplicate_and_sort_aliases(
                self.world_compiler_repository
                    .list_compiled_entity_aliases(&live_sibling_books)
                    .await?,
            )
        };

        let mut sibling_headers_by_book = HashMap::<String, Vec<WorldEntryHeader>>::new();
        for header in &sibling_headers {
            sibling_headers_by_book
                .entry(header.book_name.clone())
                .or_default()
                .push(header.clone());
        }
        let mut sibling_compiled_by_book =
            HashMap::<String, HashMap<i64, CompiledEntryRecord>>::new();
        let mut sibling_compiled_by_key = HashMap::<(String, i64), CompiledEntryRecord>::new();
        for rec in sibling_compiled_entries {
            sibling_compiled_by_book
                .entry(rec.book_name.clone())
                .or_default()
                .insert(rec.uid, rec.clone());
            sibling_compiled_by_key.insert((rec.book_name.clone(), rec.uid), rec);
        }
        let mut sibling_units_by_book = HashMap::<String, Vec<CompiledUnit>>::new();
        let mut sibling_units_by_key = HashMap::<(String, i64), Vec<CompiledUnit>>::new();
        for unit in sibling_units {
            sibling_units_by_key
                .entry((unit.book_name.clone(), unit.uid))
                .or_default()
                .push(unit.clone());
            sibling_units_by_book
                .entry(unit.book_name.clone())
                .or_default()
                .push(unit);
        }
        for units in sibling_units_by_key.values_mut() {
            units.sort_by(|a, b| a.unit_id.cmp(&b.unit_id));
        }

        let mut aliases_by_uid = HashMap::<i64, Vec<CompiledEntityAlias>>::new();
        for alias in persisted_aliases {
            aliases_by_uid.entry(alias.uid).or_default().push(alias);
        }

        let mut prepared_entries = Vec::<(
            WorldEntry,
            CompiledEntryBundle,
            String,
            Vec<CompiledEntityAlias>,
        )>::new();
        let mut book_aliases = Vec::<CompiledEntityAlias>::new();
        for header in &headers {
            if header.disabled {
                continue;
            }
            let Some(rec) = existing_by_uid.get(&header.uid) else {
                continue;
            };
            let mut entry_units = units_by_uid.remove(&header.uid).unwrap_or_default();
            entry_units.sort_by(|a, b| a.unit_id.cmp(&b.unit_id));
            let bundle = CompiledEntryBundle {
                entry: rec.clone(),
                units: entry_units,
                triples: Vec::new(),
            };
            if !is_bundle_eligible_for_semantic_graph(false, &bundle) {
                continue;
            }
            let stub = header.to_matcher_stub();
            let (canonical, entry_aliases) = if let Some(persisted) =
                aliases_by_uid.remove(&header.uid)
                && !persisted.is_empty()
            {
                let canonical = persisted[0].canonical_name.clone();
                (canonical, deduplicate_and_sort_aliases(persisted))
            } else {
                let (canonical, extracted) = extract_entry_entity_aliases(&stub, &bundle.units);
                (canonical, deduplicate_and_sort_aliases(extracted))
            };
            book_aliases.extend(entry_aliases.iter().cloned());
            prepared_entries.push((stub, bundle, canonical, entry_aliases));
        }
        book_aliases = deduplicate_and_sort_aliases(book_aliases);

        // Compute `expected_graph_fingerprint` over ALL `effective_scope_books` using the exact
        // same formula (including `alias.unit_id`) as `rebuild_semantic_graphs_for_books`.
        let mut digest_tuples = Vec::<(&str, i64, &str, &str, &str)>::new();
        for header in &headers {
            if header.disabled {
                continue;
            }
            let sha = sha_by_uid
                .get(&header.uid)
                .map(String::as_str)
                .unwrap_or(header.content_sha256.as_str());
            digest_tuples.push((book_name, header.uid, "", "", sha));
        }
        for alias in &book_aliases {
            let sha = sha_by_uid.get(&alias.uid).map(String::as_str).unwrap_or("");
            digest_tuples.push((
                alias.book_name.as_str(),
                alias.uid,
                alias.unit_id.as_str(),
                alias.alias_norm.as_str(),
                sha,
            ));
        }
        for header in &sibling_headers {
            if header.disabled {
                continue;
            }
            let sha = sibling_compiled_by_key
                .get(&(header.book_name.clone(), header.uid))
                .map(|r| r.content_sha256.as_str())
                .unwrap_or(header.content_sha256.as_str());
            digest_tuples.push((header.book_name.as_str(), header.uid, "", "", sha));
        }
        for alias in &sibling_aliases {
            let sha = sibling_compiled_by_key
                .get(&(alias.book_name.clone(), alias.uid))
                .map(|r| r.content_sha256.as_str())
                .unwrap_or("");
            digest_tuples.push((
                alias.book_name.as_str(),
                alias.uid,
                alias.unit_id.as_str(),
                alias.alias_norm.as_str(),
                sha,
            ));
        }
        let corpus_aliases_digest = compute_corpus_aliases_digest(&digest_tuples);
        let live_hashes = collect_live_non_disabled_hashes(&headers, &sha_by_uid);
        let expected_graph_fingerprint =
            compute_book_graph_fingerprint(snapshot_revision, &live_hashes, &corpus_aliases_digest);

        // Fast-path skip when persisted scope view (or `existing_book_state` fallback for legacy
        // mocks) is already complete for `(snapshot_revision, scope_profile,
        // expected_graph_fingerprint, effective_scope_books)`.
        let already_complete = match existing_scope_view.as_ref() {
            Some(view) => {
                view.is_complete()
                    && view.book_revision == snapshot_revision
                    && view.vector_linked_model_profile == scope_profile
                    && view.graph_fingerprint == expected_graph_fingerprint
                    && view.scope_books == effective_scope_books
                    && existing_book_state.is_complete()
                    && existing_book_state.book_revision == snapshot_revision
                    && existing_book_state.vector_linked_model_profile == scope_profile
            }
            None => {
                existing_book_state.is_complete()
                    && existing_book_state.book_revision == snapshot_revision
                    && existing_book_state.vector_linked_model_profile == scope_profile
                    && existing_book_state.graph_fingerprint == expected_graph_fingerprint
                    && existing_book_state.scope_books == effective_scope_books
            }
        };
        if already_complete {
            return Ok(false);
        }

        // Yield cooperatively to foreground queries and verify revision freshness before embedding.
        tokio::task::yield_now().await;
        self.wait_for_foreground_idle().await;
        if !self
            .verify_background_book_revision_fresh(
                book_name,
                snapshot_revision,
                &scope_profile,
                diagnostics,
            )
            .await?
        {
            return Ok(false);
        }

        let existing_edges = self
            .world_compiler_repository
            .list_compiled_dependencies_in_scope(&book_slice, &effective_scope_hash)
            .await?;

        let mut all_aliases = book_aliases.clone();
        all_aliases.extend(sibling_aliases.iter().cloned());
        all_aliases = deduplicate_and_sort_aliases(all_aliases);

        // Re-run deterministic local resolution across ALL `effective_scope_books` to recover
        // exact `unresolved_mentions` (and any newly discoverable cross-book local/fuzzy edges
        // when scope expanded), then preserve valid persisted `LlmCompiled` edges.
        let resolve_inputs: Vec<(&WorldEntry, &[CompiledUnit])> = prepared_entries
            .iter()
            .map(|(entry, bundle, _, _)| (entry, bundle.units.as_slice()))
            .collect();
        let (mut resolved_edges, unresolved_mentions) =
            resolve_and_filter_local_edges(&resolve_inputs, &all_aliases);

        let live_source_uids: HashSet<i64> = prepared_entries
            .iter()
            .map(|(entry, _, _, _)| entry.uid)
            .collect();
        for edge in existing_edges {
            if edge.resolution_source == EdgeResolutionSource::LlmCompiled
                && edge.source_book == book_name
                && live_source_uids.contains(&edge.source_uid)
                && effective_scope_set.contains(edge.target_book.as_str())
            {
                resolved_edges.push(edge);
            }
        }

        let vector_link_mentions: Vec<(String, i64, CandidateDependencyMention)> =
            unresolved_mentions
                .into_iter()
                .filter(|(_, _, m)| {
                    !is_opaque_code_identifier(&m.mention_raw)
                        && !is_mention_suppressed_for_vector_linking(m)
                })
                .collect();

        if !vector_link_mentions.is_empty() {
            let mut targets_by_key = BTreeMap::<(String, i64, String), SemanticLinkTarget>::new();
            for (entry, bundle, canonical, entry_aliases) in &prepared_entries {
                push_semantic_link_targets_for_entry(
                    &mut targets_by_key,
                    book_name,
                    entry.uid,
                    canonical,
                    entry_aliases,
                    &bundle.entry.core_card,
                    &bundle.units,
                );
            }

            let mut sibling_aliases_by_key =
                BTreeMap::<(String, i64), (String, Vec<CompiledEntityAlias>)>::new();
            for alias in &sibling_aliases {
                let slot = sibling_aliases_by_key
                    .entry((alias.book_name.clone(), alias.uid))
                    .or_insert_with(|| (alias.canonical_name.clone(), Vec::new()));
                slot.1.push(alias.clone());
            }
            for ((t_book, t_uid), (canonical, entry_aliases)) in sibling_aliases_by_key {
                let key = (t_book.clone(), t_uid);
                let core_card = sibling_compiled_by_key
                    .get(&key)
                    .map(|r| r.core_card.as_str())
                    .unwrap_or("");
                let units = sibling_units_by_key
                    .get(&key)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                push_semantic_link_targets_for_entry(
                    &mut targets_by_key,
                    &t_book,
                    t_uid,
                    &canonical,
                    &entry_aliases,
                    core_card,
                    units,
                );
            }

            let unique_targets: Vec<SemanticLinkTarget> = targets_by_key.into_values().collect();
            if has_linkable_vector_target_pair(&vector_link_mentions, &unique_targets) {
                let (vector_edges, succeeded) = self
                    .link_unresolved_mentions_via_vectors_with_mode(
                        &unique_targets,
                        &vector_link_mentions,
                        local_model,
                        true,
                        Some((book_name, snapshot_revision, scope_profile.as_str())),
                        diagnostics,
                    )
                    .await;
                if !succeeded {
                    // Never claim completion when vector linking failed or aborted stale;
                    // also invalidate the unit-vector sync cache so the next turn retries.
                    self.invalidate_unit_vector_sync_cache(book_name, &scope_profile);
                    return Ok(false);
                }
                extend_vector_edges_without_shadowing_explicit(&mut resolved_edges, vector_edges);
            }
        }

        // Re-verify own book revision AND sibling revisions right before publishing so stale
        // cross-book edges can never overwrite or race past a brand-new (`gen = 0`) scope view.
        if !self
            .verify_background_book_revision_fresh(
                book_name,
                snapshot_revision,
                &scope_profile,
                diagnostics,
            )
            .await?
        {
            return Ok(false);
        }
        for (sib, snap_rev) in &snapshot_sibling_revisions {
            let live_sib_rev = self
                .world_info_repository
                .get_world_book_meta(sib)
                .await?
                .map(|m| m.revision);
            if live_sib_rev != *snap_rev {
                self.invalidate_unit_vector_sync_cache(book_name, &scope_profile);
                diagnostics.push(format!(
                    "semantic_graph_background_cas_conflict[{book_name}]: sibling `{sib}` revision changed concurrently (expected {snap_rev:?}, current {live_sib_rev:?})"
                ));
                return Ok(false);
            }
        }

        // Cross-book unit-vector readiness check: only stamp `vector_linked_model_profile` once
        // EVERY live book in `effective_scope_books` has all its eligible compiled unit vectors
        // synced in `vector_repo`, preventing parallel `[A, B]` background syncs from prematurely
        // stamping completion before sibling unit vectors finish indexing.
        let empty_headers: [WorldEntryHeader; 0] = [];
        let empty_compiled = HashMap::<i64, CompiledEntryRecord>::new();
        let empty_units: [CompiledUnit; 0] = [];
        let mut scope_readiness_inputs =
            Vec::<BookUnitVectorReadinessInput<'_>>::with_capacity(effective_scope_books.len());
        scope_readiness_inputs.push(BookUnitVectorReadinessInput {
            book_name,
            headers: &headers,
            compiled_by_uid: &existing_by_uid,
            units: &self_units,
        });
        for sib in &live_sibling_books {
            let sib_hdrs = sibling_headers_by_book
                .get(sib)
                .map(Vec::as_slice)
                .unwrap_or(&empty_headers);
            let sib_comp = sibling_compiled_by_book.get(sib).unwrap_or(&empty_compiled);
            let sib_u = sibling_units_by_book
                .get(sib)
                .map(Vec::as_slice)
                .unwrap_or(&empty_units);
            scope_readiness_inputs.push(BookUnitVectorReadinessInput {
                book_name: sib.as_str(),
                headers: sib_hdrs,
                compiled_by_uid: sib_comp,
                units: sib_u,
            });
        }

        let persisted_vector_profile = if self
            .are_scope_unit_vectors_synced(&scope_readiness_inputs, local_model)
            .await
        {
            scope_profile.clone()
        } else {
            diagnostics.push(format!(
                "semantic_graph_vector_link_deferred_sibling_vectors[{book_name}]"
            ));
            String::new()
        };

        let (intra_edges, cross_edges) = split_book_edges_intra_cross(
            book_name,
            resolved_edges
                .into_iter()
                .filter(|e| e.source_book == book_name)
                .collect(),
        );

        // Linearize the final ownership check + live DB re-check + transactional publish under
        // this book's async publish lock (never a `std::sync::Mutex` across `.await`):
        // - If a concurrent foreground model reclaim (`claim_foreground_embedding_model_for_books`)
        //   acquired the lock first, we observe the newer owner/epoch here and abort with 0 writes;
        // - If we acquired the lock first, foreground waits until our commit finishes before
        //   reading SQLite, so it never mistakes a newly committed M2 graph for warm M1.
        let publish_lock = self.book_publish_lock(book_name);
        let _publish_guard = publish_lock.lock().await;

        if self.is_background_model_superseded_for_epoch(
            book_name,
            &scope_profile,
            expected_model_epoch,
        ) {
            self.invalidate_unit_vector_sync_cache(book_name, &scope_profile);
            diagnostics.push(format!(
                "semantic_graph_background_superseded_model[{book_name}]: requested_model={scope_profile}"
            ));
            return Ok(false);
        }
        let Some(live_book_state) = self
            .world_compiler_repository
            .list_book_graph_states(&book_slice)
            .await?
            .into_iter()
            .find(|s| s.book_name == book_name)
        else {
            return Ok(false);
        };
        if live_book_state.book_revision != snapshot_revision {
            return Ok(false);
        }

        let completed_at_ms = now_epoch_ms();
        let mut active_book_state_opt: Option<CompiledBookGraphState> = None;
        if is_active_scope {
            if live_book_state.graph_generation != snapshot_book_generation {
                if live_book_state.scope_books == effective_scope_books {
                    self.invalidate_unit_vector_sync_cache(book_name, &scope_profile);
                    diagnostics.push(format!(
                        "semantic_graph_background_cas_conflict[{book_name}]: active book_graph_state advanced (expected gen {snapshot_book_generation}, current {})",
                        live_book_state.graph_generation
                    ));
                    return Ok(false);
                }
            } else if live_book_state.scope_books == effective_scope_books {
                let intra_already_linked =
                    live_book_state.vector_linked_model_profile == scope_profile;
                let active_vector_profile = if intra_already_linked {
                    scope_profile.clone()
                } else {
                    persisted_vector_profile.clone()
                };
                active_book_state_opt = Some(CompiledBookGraphState {
                    book_name: book_name.to_string(),
                    book_revision: snapshot_revision,
                    graph_generation: 0,
                    graph_fingerprint: expected_graph_fingerprint.clone(),
                    scope_books: effective_scope_books.clone(),
                    vector_linked_model_profile: active_vector_profile,
                    completed_at_ms,
                });
            }
        }

        let (intra_opt, expected_book_graph_generation) = if active_book_state_opt.is_some() {
            let intra = if live_book_state.vector_linked_model_profile == scope_profile {
                None
            } else {
                Some(intra_edges)
            };
            (intra, Some(snapshot_book_generation))
        } else {
            // Inactive cached scope (either initially inactive or superseded by a foreground
            // scope switch during embedding): NEVER overwrite shared intra-book edges, and defer
            // completely if the shared intra-book graph belongs to another embedding model.
            if live_book_state.vector_linked_model_profile != scope_profile {
                self.invalidate_unit_vector_sync_cache(book_name, &scope_profile);
                diagnostics.push(format!(
                    "semantic_graph_background_deferred_shared_intra_model[{book_name}]: active_model={} requested_model={scope_profile}",
                    live_book_state.vector_linked_model_profile
                ));
                return Ok(false);
            }
            // Guard `live_book_state.graph_generation` inside the SQLite write transaction so a
            // concurrent active-model switch cannot land between our pre-check and this publish.
            (None, Some(live_book_state.graph_generation))
        };

        let expected_active_scope_books = active_book_state_opt
            .as_ref()
            .map(|_| effective_scope_books.clone());
        let expected_sibling_revisions: Vec<(String, Option<i64>)> = snapshot_sibling_revisions
            .iter()
            .map(|(sib, rev)| (sib.clone(), *rev))
            .collect();
        let cas = ScopedSemanticGraphCas {
            expected_book_revision: Some(snapshot_revision),
            expected_scope_generation: Some(snapshot_scope_gen),
            expected_book_graph_generation,
            expected_active_scope_books,
            expected_sibling_revisions,
        };

        let next_scope_view = CompiledBookScopeView {
            book_name: book_name.to_string(),
            scope_hash: effective_scope_hash,
            book_revision: snapshot_revision,
            graph_generation: 0,
            graph_fingerprint: expected_graph_fingerprint,
            scope_books: effective_scope_books,
            vector_linked_model_profile: persisted_vector_profile,
            completed_at_ms,
            last_used_at_ms: completed_at_ms,
        };

        match self
            .world_compiler_repository
            .replace_book_scoped_semantic_graph(
                book_name,
                &cas,
                None,
                intra_opt,
                cross_edges,
                next_scope_view,
                active_book_state_opt,
            )
            .await
        {
            Ok(_next_gen) => Ok(true),
            Err(DomainError::Conflict(msg)) => {
                self.invalidate_unit_vector_sync_cache(book_name, &scope_profile);
                diagnostics.push(format!(
                    "semantic_graph_background_cas_conflict[{book_name}]: {}",
                    sanitize_text_for_log(&msg)
                ));
                Ok(false)
            }
            Err(err) => {
                self.invalidate_unit_vector_sync_cache(book_name, &scope_profile);
                diagnostics.push(format!(
                    "semantic_graph_vector_link_degraded[{book_name}]: {}",
                    sanitize_error_for_log(&ApplicationError::from(err))
                ));
                Ok(false)
            }
        }
    }

    async fn link_unresolved_mentions_via_vectors_with_mode(
        &self,
        targets: &[SemanticLinkTarget],
        unresolved_mentions: &[(String, i64, CandidateDependencyMention)],
        local_embedding_model: LocalEmbeddingModel,
        is_background: bool,
        background_revision_guard: Option<(&str, i64, &str)>,
        diagnostics: &mut Vec<String>,
    ) -> (Vec<CompiledDependencyEdge>, bool) {
        let Some(embedding_service) = self.embedding_service() else {
            return (Vec::new(), false);
        };
        let active_mentions: Vec<&(String, i64, CandidateDependencyMention)> = unresolved_mentions
            .iter()
            .filter(|(_, _, mention)| !is_mention_suppressed_for_vector_linking(mention))
            .collect();
        if targets.is_empty() || active_mentions.is_empty() {
            return (Vec::new(), true);
        }

        let batch_size = if is_background {
            BACKGROUND_UNIT_VECTOR_EMBED_BATCH_SIZE
        } else {
            SEMANTIC_LINK_EMBED_BATCH_SIZE
        };

        let mut target_vectors = Vec::<Vec<f32>>::with_capacity(targets.len());
        for chunk in targets.chunks(batch_size) {
            if is_background {
                tokio::task::yield_now().await;
                self.wait_for_foreground_idle().await;
                if let Some((book_name, start_rev, scope_profile)) = background_revision_guard {
                    match self
                        .verify_background_book_revision_fresh(
                            book_name,
                            start_rev,
                            scope_profile,
                            diagnostics,
                        )
                        .await
                    {
                        Ok(true) => {}
                        Ok(false) => return (Vec::new(), false),
                        Err(err) => {
                            diagnostics.push(format!(
                                "semantic_graph_vector_link_degraded: {}",
                                sanitize_error_for_log(&err)
                            ));
                            return (Vec::new(), false);
                        }
                    }
                }
            }
            let texts: Vec<String> = chunk.iter().map(|t| t.descriptor.clone()).collect();
            match self
                .embed_units(embedding_service, local_embedding_model, texts, false)
                .await
            {
                Ok(vecs) if vecs.len() == chunk.len() => target_vectors.extend(vecs),
                Ok(vecs) => {
                    diagnostics.push(format!(
                        "semantic_graph_vector_link_degraded: target embedding batch count mismatch (expected {}, got {})",
                        chunk.len(),
                        vecs.len()
                    ));
                    return (Vec::new(), false);
                }
                Err(err) => {
                    diagnostics.push(format!(
                        "semantic_graph_vector_link_degraded: {}",
                        sanitize_error_for_log(&err)
                    ));
                    return (Vec::new(), false);
                }
            }
        }

        // Deduplicate mention query strings before embedding to avoid redundant local inference.
        let mut unique_queries = Vec::<String>::new();
        let mut query_idx_by_text = HashMap::<String, usize>::new();
        let mut mention_query_indices = Vec::<usize>::with_capacity(active_mentions.len());
        for (_, _, mention) in &active_mentions {
            let query = build_unresolved_mention_query(mention);
            let idx = if let Some(&existing) = query_idx_by_text.get(&query) {
                existing
            } else {
                let next_idx = unique_queries.len();
                query_idx_by_text.insert(query.clone(), next_idx);
                unique_queries.push(query);
                next_idx
            };
            mention_query_indices.push(idx);
        }

        let mut query_vectors = Vec::<Vec<f32>>::with_capacity(unique_queries.len());
        for chunk in unique_queries.chunks(batch_size) {
            if is_background {
                tokio::task::yield_now().await;
                self.wait_for_foreground_idle().await;
                if let Some((book_name, start_rev, scope_profile)) = background_revision_guard {
                    match self
                        .verify_background_book_revision_fresh(
                            book_name,
                            start_rev,
                            scope_profile,
                            diagnostics,
                        )
                        .await
                    {
                        Ok(true) => {}
                        Ok(false) => return (Vec::new(), false),
                        Err(err) => {
                            diagnostics.push(format!(
                                "semantic_graph_vector_link_degraded: {}",
                                sanitize_error_for_log(&err)
                            ));
                            return (Vec::new(), false);
                        }
                    }
                }
            }
            match self
                .embed_units(
                    embedding_service,
                    local_embedding_model,
                    chunk.to_vec(),
                    true,
                )
                .await
            {
                Ok(vecs) if vecs.len() == chunk.len() => query_vectors.extend(vecs),
                Ok(vecs) => {
                    diagnostics.push(format!(
                        "semantic_graph_vector_link_degraded: mention embedding batch count mismatch (expected {}, got {})",
                        chunk.len(),
                        vecs.len()
                    ));
                    return (Vec::new(), false);
                }
                Err(err) => {
                    diagnostics.push(format!(
                        "semantic_graph_vector_link_degraded: {}",
                        sanitize_error_for_log(&err)
                    ));
                    return (Vec::new(), false);
                }
            }
        }

        #[derive(Default)]
        struct EntryVectorScore<'a> {
            best_overall_sim: f32,
            entry_level_sim: f32,
            best_unit: Option<(&'a str, f32)>,
            runner_up_unit_sim: f32,
        }

        let mut edges = Vec::<CompiledDependencyEdge>::new();
        for ((source_book, source_uid, mention), query_idx) in
            active_mentions.iter().zip(mention_query_indices)
        {
            let Some(mention_vec) = query_vectors.get(query_idx) else {
                continue;
            };

            // Same-book lexical scope precedence: prefer a semantic vector match inside
            // `source_book` first so homonyms in unrelated sibling books never collapse the margin.
            // Aggregates per target entry `(book_name, uid)` so an entry's own entry-level target
            // (`unit_id == ""`) never collapses the confidence margin of its own winning unit,
            // while selecting exact `target_unit_id` whenever a specific unit clearly wins!
            let find_best_in_scope =
                |same_book_only: bool| -> Option<(&str, i64, String, f32, f32)> {
                    let mut per_entry = HashMap::<(&str, i64), EntryVectorScore<'_>>::new();

                    for (target, target_vec) in targets.iter().zip(target_vectors.iter()) {
                        if same_book_only && target.book_name != *source_book {
                            continue;
                        }
                        if !same_book_only && target.book_name == *source_book {
                            continue;
                        }
                        let is_same_entry =
                            target.book_name == *source_book && target.uid == *source_uid;
                        if is_same_entry
                            && (mention.source_unit_id.is_empty()
                                || target.unit_id.is_empty()
                                || target.unit_id == mention.source_unit_id)
                        {
                            continue;
                        }

                        let sim = dot_product_cosine(mention_vec, target_vec);
                        let score = per_entry
                            .entry((target.book_name.as_str(), target.uid))
                            .or_default();
                        if sim > score.best_overall_sim {
                            score.best_overall_sim = sim;
                        }
                        if target.unit_id.is_empty() {
                            if sim > score.entry_level_sim {
                                score.entry_level_sim = sim;
                            }
                        } else {
                            match score.best_unit {
                                Some((_, best_u_sim)) if sim > best_u_sim => {
                                    score.runner_up_unit_sim = best_u_sim;
                                    score.best_unit = Some((target.unit_id.as_str(), sim));
                                }
                                Some(_) if sim > score.runner_up_unit_sim => {
                                    score.runner_up_unit_sim = sim;
                                }
                                None => {
                                    score.best_unit = Some((target.unit_id.as_str(), sim));
                                }
                                _ => {}
                            }
                        }
                    }

                    let mut best_entry: Option<((&str, i64), EntryVectorScore<'_>)> = None;
                    let mut runner_up_entry_sim = 0.0_f32;
                    for (entry_key, score) in per_entry {
                        let beats_best = best_entry.as_ref().is_none_or(|(best_k, best_s)| {
                            score.best_overall_sim > best_s.best_overall_sim
                                || ((score.best_overall_sim - best_s.best_overall_sim).abs()
                                    <= 1e-6
                                    && entry_key < *best_k)
                        });
                        if beats_best {
                            if let Some((_, prev_best)) = best_entry.replace((entry_key, score))
                                && prev_best.best_overall_sim > runner_up_entry_sim
                            {
                                runner_up_entry_sim = prev_best.best_overall_sim;
                            }
                        } else if score.best_overall_sim > runner_up_entry_sim {
                            runner_up_entry_sim = score.best_overall_sim;
                        }
                    }

                    let ((t_book, t_uid), best_score) = best_entry?;
                    if best_score.best_overall_sim < DEPENDENCY_UNCERTAIN_MIN_CONFIDENCE {
                        return None;
                    }

                    let is_same_entry = t_book == *source_book && t_uid == *source_uid;
                    let (target_unit_id, effective_runner_up) = if is_same_entry {
                        let (u_id, _) = best_score.best_unit?;
                        (
                            u_id.to_string(),
                            runner_up_entry_sim.max(best_score.runner_up_unit_sim),
                        )
                    } else if let Some((u_id, u_sim)) = best_score.best_unit
                        && u_sim + 1e-6 >= best_score.entry_level_sim
                        && (u_sim - best_score.runner_up_unit_sim)
                            >= SEMANTIC_LINK_HIGH_CONF_MIN_MARGIN
                    {
                        (u_id.to_string(), runner_up_entry_sim)
                    } else {
                        (String::new(), runner_up_entry_sim)
                    };

                    Some((
                        t_book,
                        t_uid,
                        target_unit_id,
                        best_score.best_overall_sim,
                        effective_runner_up,
                    ))
                };

            let Some((target_book, target_uid, target_unit_id, best_sim, runner_up_sim)) =
                find_best_in_scope(true).or_else(|| find_best_in_scope(false))
            else {
                continue;
            };

            let emitted_confidence = if best_sim >= DEPENDENCY_CLOSURE_HIGH_CONFIDENCE
                && (best_sim - runner_up_sim) >= SEMANTIC_LINK_HIGH_CONF_MIN_MARGIN
            {
                Some(best_sim)
            } else if best_sim >= DEPENDENCY_UNCERTAIN_MIN_CONFIDENCE {
                Some(best_sim.min(DEPENDENCY_CLOSURE_HIGH_CONFIDENCE - 0.01))
            } else {
                None
            };

            if let Some(confidence) = emitted_confidence {
                edges.push(CompiledDependencyEdge {
                    source_book: source_book.clone(),
                    source_uid: *source_uid,
                    source_unit_id: mention.source_unit_id.clone(),
                    target_book: target_book.to_string(),
                    target_uid,
                    target_unit_id,
                    relation: mention.relation,
                    polarity: mention.polarity,
                    confidence,
                    activation_confidence: mention.activation_confidence,
                    activation_condition: mention.activation_condition.clone(),
                    resolution_source: EdgeResolutionSource::SemanticVector,
                    matched_mention: mention.mention_raw.clone(),
                });
            }
        }

        (edges, true)
    }
}

#[allow(clippy::too_many_arguments)]
fn classify_entry_into_plan(
    entry: WorldEntry,
    local_bundle: CompiledEntryBundle,
    existing_by_uid: &HashMap<i64, CompiledEntryRecord>,
    existing_units_by_uid: &mut HashMap<i64, Vec<CompiledUnit>>,
    forced_uids: Option<&HashSet<i64>>,
    options: &CompileBooksOptions,
    has_llm: bool,
    background_governance: Option<&BackgroundRunGovernance>,
    live_entries: &mut Vec<(i64, String)>,
    cached_bundles: &mut Vec<CompiledEntryBundle>,
    loaded_cached_entries: &mut HashMap<i64, WorldEntry>,
    to_compile: &mut Vec<PlannedCompileEntry>,
    skipped_cached: &mut usize,
) {
    let entry_sha = local_bundle.entry.content_sha256.clone();
    let effective_tokens = effective_entry_tokens(&entry);
    live_entries.push((entry.uid, entry_sha));

    let is_forced = forced_uids.is_some_and(|set| set.contains(&entry.uid));

    let raw_llm_eligible = options.use_llm
        && has_llm
        && local_bundle.entry.audience == EntryAudience::Foreground
        && local_bundle.entry.role_kind != EntrySemanticRole::AssetComponent
        && local_bundle.entry.guarded_external_predicate.is_none()
        && effective_tokens > LLM_UPGRADE_TOKEN_THRESHOLD
        && !local_bundle.units.is_empty();

    let blocked_by_bg_gate = if raw_llm_eligible && let Some(gov) = background_governance {
        let key = gov.entry_key_for_bundle(&entry, &local_bundle);
        let gate = gov.check_entry_gate(&key);
        if gate != BackgroundEntryGate::Allow {
            gov.record_skipped_gate(&key, gate);
            true
        } else {
            false
        }
    } else {
        false
    };

    let mut upgrade_only = false;
    if !is_forced && let Some(existing) = existing_by_uid.get(&entry.uid) {
        let existing_units_for_uid = existing_units_by_uid
            .get(&entry.uid)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let needs_llm_upgrade = raw_llm_eligible
            && !blocked_by_bg_gate
            && existing.compiler_mode == CompilerSourceMode::LocalHeuristic;

        let local_ir_fresh = !options.force_recompile
            && is_entry_ir_fresh(&entry, &local_bundle, existing, existing_units_for_uid);

        if local_ir_fresh && !needs_llm_upgrade {
            *skipped_cached += 1;
            let units = existing_units_by_uid.remove(&entry.uid).unwrap_or_default();
            loaded_cached_entries.insert(entry.uid, entry);
            cached_bundles.push(CompiledEntryBundle {
                entry: existing.clone(),
                units,
                triples: Vec::new(),
            });
            return;
        }
        upgrade_only = local_ir_fresh && needs_llm_upgrade;
    }

    let eligible_for_llm = raw_llm_eligible && !blocked_by_bg_gate;

    to_compile.push(PlannedCompileEntry {
        entry,
        local_bundle,
        eligible_for_llm,
        upgrade_only,
    });
}

/// Fast zero-body freshness check using `WorldEntryHeader` and v2 header-isomorphic compile
/// fingerprints. Returns `true` only when the entry is guaranteed clean without loading its body.
///
/// When running under automatic `background_governance`, an entry whose local IR is already
/// fresh and whose ONLY reason to recompile is an automatic LLM upgrade is kept cached whenever
/// its `(book, uid, content_fingerprint, model_route)` is currently in failure backoff or
/// quarantined—preventing sibling-entry scheduling in the same book from bypassing isolation.
/// Returns `true` when a persisted `CompiledEntryRecord` is still fresh with respect to
/// `header` using only header metadata (IR version, non-empty SHA-256, timestamp, and
/// header-isomorphic compile fingerprint).
pub(super) fn is_header_record_fresh(
    header: &WorldEntryHeader,
    existing: &CompiledEntryRecord,
) -> bool {
    if header.content_sha256.is_empty() {
        return false;
    }

    if existing.ir_version != WORLD_IR_VERSION
        || existing.content_sha256 != header.content_sha256
        || header.updated_at_ms > existing.compiled_at_ms
    {
        return false;
    }

    compute_entry_compile_fingerprint(&header.to_matcher_stub()) == existing.input_fingerprint
}

fn fresh_local_entry_record<'a>(
    header: &WorldEntryHeader,
    existing_by_uid: &'a HashMap<i64, CompiledEntryRecord>,
    options: &CompileBooksOptions,
) -> Option<&'a CompiledEntryRecord> {
    if options.force_recompile {
        return None;
    }

    let existing = existing_by_uid.get(&header.uid)?;
    is_header_record_fresh(header, existing).then_some(existing)
}

fn classify_header_freshness_with_governance(
    header: &WorldEntryHeader,
    existing_by_uid: &HashMap<i64, CompiledEntryRecord>,
    options: &CompileBooksOptions,
    has_llm: bool,
    background_governance: Option<&BackgroundRunGovernance>,
) -> HeaderFreshness {
    let Some(existing) = fresh_local_entry_record(header, existing_by_uid, options) else {
        return HeaderFreshness::NeedsCompile;
    };

    let needs_llm_upgrade = options.use_llm
        && has_llm
        && existing.compiler_mode == CompilerSourceMode::LocalHeuristic
        && existing.audience == EntryAudience::Foreground
        && existing.role_kind != EntrySemanticRole::AssetComponent
        && existing.guarded_external_predicate.is_none()
        && header.token_count > LLM_UPGRADE_TOKEN_THRESHOLD;
    if needs_llm_upgrade {
        if let Some(gov) = background_governance {
            let key = gov.entry_key_for_header(header, Some(existing));
            let gate = gov.check_entry_gate(&key);
            if gate != BackgroundEntryGate::Allow {
                gov.record_skipped_gate(&key, gate);
                return HeaderFreshness::Fresh;
            }
            if !gov.has_cached_batches_for_entry(&key)
                && let Some(deferral) = gov.check_call_cap_exhausted(LLM_BATCH_MAX_TOKENS as usize)
            {
                return HeaderFreshness::BudgetDeferred(deferral);
            }
        }
        return HeaderFreshness::NeedsCompile;
    }

    HeaderFreshness::Fresh
}

fn is_foreground_countable(record: &CompiledEntryRecord) -> bool {
    record.audience == EntryAudience::Foreground
        && record.role_kind != EntrySemanticRole::AssetComponent
}

fn is_record_sensory_craft(
    record: &CompiledEntryRecord,
    units: Vec<CompiledUnit>,
) -> (bool, Vec<CompiledUnit>) {
    if record.audience != EntryAudience::Foreground
        || record.role_kind != EntrySemanticRole::ProceduralSkill
        || units.is_empty()
    {
        return (false, units);
    }
    let bundle = CompiledEntryBundle {
        entry: record.clone(),
        units,
        triples: Vec::new(),
    };
    let result = is_sensory_craft_entry_bundle(&bundle);
    (result, bundle.units)
}

/// Delegates to `build_book_manifest` with a minimal single-skill probe bundle so book-title
/// sensory cue detection stays in lockstep with `tt_domain`'s private `SENSORY_BOOK_CUES` table.
fn book_has_sensory_title_cue(book_name: &str) -> bool {
    let probe = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: book_name.to_string(),
            uid: 0,
            content_sha256: String::new(),
            input_fingerprint: String::new(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: String::new(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
            compiled_at_ms: 0,
        },
        units: Vec::new(),
        triples: Vec::new(),
    };
    build_book_manifest(book_name, 0, &[probe], 0).book_role == "sensory_craft_pack"
}

fn should_propagate_sensory_pack(
    book_has_sensory_title: bool,
    fg_total: usize,
    sensory_fg_count: usize,
) -> bool {
    let sensory_majority = fg_total >= BOOK_SENSORY_PROPAGATION_MIN_ENTRIES
        && (sensory_fg_count as f32 / fg_total as f32) >= BOOK_SENSORY_PROPAGATION_MIN_RATIO;
    let sensory_book_meta = book_has_sensory_title && fg_total > 0 && sensory_fg_count > 0;
    sensory_majority || sensory_book_meta
}

fn is_unchanged_cached_units_consistent(
    header: &WorldEntryHeader,
    existing: &CompiledEntryRecord,
    units: &[CompiledUnit],
) -> bool {
    let expects_empty = matches!(
        existing.audience,
        EntryAudience::SystemOnly | EntryAudience::BackgroundUpdaterOnly
    ) || existing.role_kind == EntrySemanticRole::AssetComponent
        || existing.guarded_external_predicate.is_some();
    if expects_empty {
        return units.is_empty();
    }
    let trimmed_group = header.inclusion_group.trim();
    if !trimmed_group.is_empty() && units.iter().any(|u| u.exclusive_group != trimmed_group) {
        return false;
    }
    true
}

pub(super) fn effective_entry_sha256(entry: &WorldEntry) -> String {
    if entry.content_sha256.is_empty() {
        sha256_hex(&entry.content)
    } else {
        entry.content_sha256.clone()
    }
}

/// Validates whether a persisted `CompiledEntryRecord` and its units remain fresh against
/// the authoritative book-level local compilation (`expected_bundle`), checking IR version,
/// content hash, input compilation fingerprint, book-propagated role/audience/guarded predicate,
/// update timestamp, inclusion group consistency, and sensory-propagation unit alignment.
fn is_entry_ir_fresh(
    entry: &WorldEntry,
    expected_bundle: &CompiledEntryBundle,
    existing: &CompiledEntryRecord,
    existing_units: &[CompiledUnit],
) -> bool {
    let expected = &expected_bundle.entry;
    if existing.ir_version != WORLD_IR_VERSION
        || existing.content_sha256 != expected.content_sha256
        || existing.input_fingerprint != expected.input_fingerprint
    {
        return false;
    }

    if existing.role_kind != expected.role_kind
        || existing.audience != expected.audience
        || existing.guarded_external_predicate != expected.guarded_external_predicate
    {
        return false;
    }

    if entry.updated_at_ms > existing.compiled_at_ms {
        return false;
    }

    let expects_units = !expected_bundle.units.is_empty();

    if expects_units {
        if existing_units.is_empty() {
            return false;
        }
        let trimmed_group = entry.inclusion_group.trim();
        if !trimmed_group.is_empty()
            && existing_units
                .iter()
                .any(|u| u.exclusive_group != trimmed_group)
        {
            return false;
        }
        let expected_all_sensory = expected_bundle.units.iter().all(is_sensory_skill_unit);
        if expected_all_sensory && !existing_units.iter().all(is_sensory_skill_unit) {
            return false;
        }
        let expected_direct_lore = expected_bundle
            .units
            .iter()
            .any(|u| u.domain_slot == DIRECT_LORE_DOMAIN_SLOT);
        let existing_direct_lore = existing_units
            .iter()
            .any(|u| u.domain_slot == DIRECT_LORE_DOMAIN_SLOT);
        if expected_direct_lore != existing_direct_lore {
            return false;
        }
    } else if !existing_units.is_empty() {
        return false;
    }

    true
}

fn effective_entry_tokens(entry: &WorldEntry) -> usize {
    if entry.token_count > 0 {
        entry.token_count
    } else {
        estimate_tokens_fast(&entry.content)
    }
}

async fn enrich_bundle_with_llm(
    entry: &WorldEntry,
    mut bundle: CompiledEntryBundle,
    llm: &dyn WorldCompilerLlmClient,
    background_governance: Option<&BackgroundRunGovernance>,
    upgrade_only: bool,
) -> CompiledWorkItem {
    let total_units = bundle.units.len();
    if total_units == 0 {
        return CompiledWorkItem {
            entry: None,
            bundle,
            llm_semantic_extras: LlmSemanticExtras::default(),
            used_llm: false,
            applied_any_enrichment: false,
            upgrade_only,
            prompt_tokens: 0,
            completion_tokens: 0,
            diagnostics: Vec::new(),
            governance_outcome: None,
            budget_deferral_detail: None,
            budget_deferral_reason: None,
        };
    }

    let entry_key = background_governance.map(|gov| gov.entry_key_for_bundle(entry, &bundle));
    let total_batches = total_units.div_ceil(MAX_UNITS_PER_LLM_BATCH);

    // Fast-path: if this background run/window has already exhausted its call or minimum-token
    // budget and this entry has no cached partial batches to finish, short-circuit BEFORE
    // constructing LLM prompts, hashing requests, or estimating prompt tokens.
    if let (Some(gov), Some(ek)) = (background_governance, entry_key.as_ref())
        && !gov.has_cached_batches_for_entry(ek)
        && let Some(deferral) = gov.check_call_cap_exhausted(LLM_BATCH_MAX_TOKENS as usize)
    {
        let reason = deferral.safe_reason();
        return CompiledWorkItem {
            entry: None,
            bundle,
            llm_semantic_extras: LlmSemanticExtras::default(),
            used_llm: false,
            applied_any_enrichment: false,
            upgrade_only,
            prompt_tokens: 0,
            completion_tokens: 0,
            diagnostics: Vec::new(),
            governance_outcome: Some((ek.clone(), BackgroundEntryCompileOutcome::BudgetDeferred)),
            budget_deferral_detail: Some(format!(
                "{}#{} batch=0/{total_batches} reason={reason}",
                entry.book_name, entry.uid
            )),
            budget_deferral_reason: Some(reason),
        };
    }

    let mut total_prompt_tokens = 0usize;
    let mut total_completion_tokens = 0usize;
    let mut succeeded_batches = 0usize;
    let mut failed_batches = 0usize;
    let mut budget_deferred = false;
    let mut budget_deferral_detail: Option<String> = None;
    let mut budget_deferral_reason: Option<String> = None;
    let mut llm_semantic_extras = LlmSemanticExtras::default();
    let mut diagnostics = Vec::<String>::new();

    for (batch_idx, start) in (0..total_units)
        .step_by(MAX_UNITS_PER_LLM_BATCH)
        .enumerate()
    {
        let end = (start + MAX_UNITS_PER_LLM_BATCH).min(total_units);
        let batch_units = &bundle.units[start..end];
        let allowed_batch_unit_ids: HashSet<String> =
            batch_units.iter().map(|u| u.unit_id.clone()).collect();
        let default_batch_unit_id = batch_units.first().map(|u| u.unit_id.clone());
        let request =
            build_compiler_llm_request(entry, &bundle.entry, batch_units, batch_idx, total_batches);

        let cache_key = entry_key.as_ref().map(|ek| BatchSuccessCacheKey {
            entry_key: ek.clone(),
            batch_index: batch_idx,
            total_batches,
            request_sha256: compute_batch_request_sha256(
                &request.system_prompt,
                &request.user_prompt,
                request.max_tokens,
            ),
        });

        // Bounded in-memory reuse of already-succeeded batches (strictly for automatic
        // background runs) prevents re-billing completed batches after partial failure or
        // budget deferral.
        if let (Some(gov), Some(ck)) = (background_governance, cache_key.as_ref())
            && let Some(cached_output) = gov.lookup_cached_batch(ck)
        {
            let applied = merge_llm_enrichment(
                entry,
                &mut bundle,
                &mut llm_semantic_extras,
                cached_output,
                batch_idx == 0,
                &allowed_batch_unit_ids,
                default_batch_unit_id.as_deref(),
            );
            if applied {
                succeeded_batches += 1;
                diagnostics.push(format!(
                    "offline_compiler bg_batch_cache_hit [{}#{} batch={batch_idx}/{total_batches}]",
                    entry.book_name, entry.uid
                ));
                continue;
            }
        }

        let estimated_prompt_tokens = estimate_tokens_fast(&request.system_prompt)
            .saturating_add(estimate_tokens_fast(&request.user_prompt));
        let budget_permit = if let Some(gov) = background_governance {
            match gov.try_reserve_batch_call(estimated_prompt_tokens, request.max_tokens) {
                Ok(permit) => Some(permit),
                Err(deferral) => {
                    budget_deferred = true;
                    let reason = deferral.safe_reason();
                    budget_deferral_detail = Some(format!(
                        "{}#{} batch={batch_idx}/{total_batches} reason={reason} est_prompt_tokens={estimated_prompt_tokens}",
                        entry.book_name, entry.uid
                    ));
                    budget_deferral_reason = Some(reason);
                    break;
                }
            }
        } else {
            None
        };

        let response = match llm.complete(request).await {
            Ok(resp) => resp,
            Err(err) => {
                if let Some(permit) = budget_permit {
                    permit.commit(0, 0, estimated_prompt_tokens, 0);
                }
                failed_batches += 1;
                let safe_err = sanitize_error_for_log(&err);
                diagnostics.push(format!(
                    "offline_compiler llm_error [{}#{} batch={batch_idx}/{total_batches}]: {safe_err}; kept local spans for batch",
                    entry.book_name, entry.uid
                ));
                continue;
            }
        };

        let (reported_prompt, est_prompt) = if response.prompt_tokens > 0 {
            (response.prompt_tokens, 0)
        } else {
            (0, estimated_prompt_tokens)
        };
        let (reported_completion, est_completion) = if response.completion_tokens > 0 {
            (response.completion_tokens, 0)
        } else if !response.text.is_empty() {
            (0, estimate_tokens_fast(&response.text))
        } else {
            (0, 0)
        };
        if let Some(permit) = budget_permit {
            permit.commit(
                reported_prompt,
                reported_completion,
                est_prompt,
                est_completion,
            );
        }

        total_prompt_tokens += response.prompt_tokens;
        total_completion_tokens += response.completion_tokens;

        let parsed = extract_json_object_str(&response.text)
            .ok_or_else(|| "missing JSON object in LLM response".to_string())
            .and_then(|json_str| {
                serde_json::from_str::<LlmCompileOutput>(json_str).map_err(|err| {
                    format!(
                        "invalid JSON schema: {}",
                        sanitize_text_for_log(&err.to_string())
                    )
                })
            });

        match parsed {
            Ok(output) => {
                let output_for_cache = background_governance.is_some().then(|| output.clone());
                let applied = merge_llm_enrichment(
                    entry,
                    &mut bundle,
                    &mut llm_semantic_extras,
                    output,
                    batch_idx == 0,
                    &allowed_batch_unit_ids,
                    default_batch_unit_id.as_deref(),
                );
                if applied {
                    succeeded_batches += 1;
                    if let (Some(gov), Some(ck), Some(cached_out)) =
                        (background_governance, cache_key, output_for_cache)
                    {
                        gov.store_cached_batch(ck, cached_out);
                    }
                } else {
                    failed_batches += 1;
                    diagnostics.push(format!(
                        "offline_compiler empty_enrichment [{}#{} batch={batch_idx}/{total_batches}]: parsed JSON had no usable semantic fields; keeping LocalHeuristic for retry",
                        entry.book_name, entry.uid
                    ));
                }
            }
            Err(err) => {
                failed_batches += 1;
                if background_governance.is_some() {
                    // Safe background diagnostic: never record response body previews or secrets.
                    diagnostics.push(format!(
                        "offline_compiler parse_error [{}#{} batch={batch_idx}/{total_batches} completion_tokens={reported_completion} est_completion_tokens={est_completion} response_chars={}]: {err}",
                        entry.book_name,
                        entry.uid,
                        response.text.chars().count()
                    ));
                } else {
                    let preview =
                        safe_response_preview(&response.text, DIAGNOSTIC_PREVIEW_MAX_CHARS);
                    diagnostics.push(format!(
                        "offline_compiler parse_error [{}#{} batch={batch_idx}/{total_batches} completion_tokens={}]: {err}; preview=\"{preview}\"",
                        entry.book_name, entry.uid, response.completion_tokens
                    ));
                }
            }
        }
    }

    let used_llm = failed_batches == 0
        && !budget_deferred
        && succeeded_batches == total_batches
        && total_batches > 0;
    if used_llm {
        bundle.entry.compiler_mode = CompilerSourceMode::LlmCompiled;
    } else if succeeded_batches > 0 && (failed_batches > 0 || budget_deferred) {
        bundle.entry.compiler_mode = CompilerSourceMode::LocalHeuristic;
        diagnostics.push(format!(
            "offline_compiler partial_llm_compile [{}#{}]: {succeeded_batches}/{total_batches} batches succeeded (failed={failed_batches}, budget_deferred={budget_deferred})",
            entry.book_name, entry.uid
        ));
    }

    let governance_outcome = entry_key.map(|ek| {
        let outcome = if used_llm {
            BackgroundEntryCompileOutcome::Succeeded
        } else if failed_batches > 0 {
            BackgroundEntryCompileOutcome::Failed
        } else {
            BackgroundEntryCompileOutcome::BudgetDeferred
        };
        (ek, outcome)
    });

    CompiledWorkItem {
        entry: None,
        bundle,
        llm_semantic_extras,
        used_llm,
        applied_any_enrichment: succeeded_batches > 0,
        upgrade_only,
        prompt_tokens: total_prompt_tokens,
        completion_tokens: total_completion_tokens,
        diagnostics,
        governance_outcome,
        budget_deferral_detail,
        budget_deferral_reason,
    }
}

fn build_compiler_llm_request(
    entry: &WorldEntry,
    entry_record: &CompiledEntryRecord,
    batch_units: &[CompiledUnit],
    batch_idx: usize,
    total_batches: usize,
) -> CompilerLlmRequest {
    let system_prompt = if batch_idx == 0 {
        concat!(
            "You are an offline WorldInfo IR compiler. Distill a WorldInfo entry batch into compact JSON for downstream scene planning and associative recall.\n",
            "Rules:\n",
            "1. Output ONLY compact single-line or minimal JSON with zero prose or markdown outside { ... }.\n",
            "2. core_card (<=140 tokens): keep canonical names, speech quirks, anti-common-sense rules, signature weapons/items, and faction ties.\n",
            "3. disambiguation_hints: 2-6 entity-specific cues (aliases, factions, signature items/roles). Do NOT include generic everyday words or the book name.\n",
            "4. units (<=6; keep EVERY input unit_id verbatim; do NOT invent or drop unit_ids; respect each unit's structural unit_kind):\n",
            "   - Do NOT assign style_rule/sensory_rule/mechanics facets, prose_*/sensory_*/game*/skill* domain_slots, or skill:* exclusive_groups to entity_facet units.\n",
            "   - compact_text: for entity_facet and sensory_craft MUST be concise (<=85 tokens / ~100 Chinese chars) preserving proper nouns, codes, quirks, weapons, and concrete anchor facts (full verbatim details are fetched on-demand via 1-hop RLM). For gameplay_mechanics/game_mechanics MAY be up to 180 tokens and MUST preserve every anti-common-sense prohibition, named item, exact oath/incantation, penalty, and duration verbatim.\n",
            "   - activation_condition: <=30 Chinese chars describing situational/intent condition without requiring literal keywords.\n",
            "   - trigger_intents: 3-5 concise situational phrases or metaphors.\n",
            "5. triples (<=6): relational knowledge triples {subject, predicate, object, view_kind(world|belief|development), unit_id}.\n",
            "6. aliases (optional): distinct alternate names/titles referring to THIS entry.\n",
            "7. dependencies (optional, <=8): directed semantic links to OTHER entries/sections [{target, source_unit_id, target_unit_id, relation, polarity, confidence, activation_confidence, activation_condition}]:\n",
            "   - target: canonical name or alias of target entry/unit; source_unit_id: exact input unit_id from this batch; target_unit_id: optional target unit/section id (or \"\" if entry-level).\n",
            "   - relation: triggers | requires | references | supersedes.\n",
            "   - polarity: positive | uncertain | negated | deprecated_or_superseded.\n",
            "   - confidence (0.54..1.0): entity resolution confidence.\n",
            "   - activation_confidence (0.0..1.0): >=0.85 ONLY for clear affirmative triggers/requirements; 0.45..0.70 for uncertain/speculative; <=0.15 for negated or deprecated_or_superseded.\n",
            "   - activation_condition: concise prerequisite or player-action trigger condition (e.g. \"只有在满月之夜\", \"将鲜血滴入银匕凹槽时\", \"战斗状态下\"), or \"\" ONLY when truly unconditional (always applies once source is active). Distinguish unconditional inherent links (\"\") from conditional or action-gated triggers (extract exact condition/action).\n",
            "   - Parse Chinese/English contrast clauses accurately even without commas (e.g. \"不会触发A而是会触发B\" -> A is polarity=\"negated\" activation_confidence<=0.15, B is polarity=\"positive\" activation_confidence>=0.85).\n",
            "   - Mark obsolete/replaced rules as polarity=\"deprecated_or_superseded\" (activation_confidence<=0.15).\n",
            "JSON schema:\n",
            "{\"core_card\":\"...\",\"disambiguation_hints\":[\"...\"],\"aliases\":[\"...\"],\"units\":[{\"unit_id\":\"...\",\"facet\":\"...\",\"domain_slot\":\"...\",\"exclusive_group\":\"...\",\"title\":\"...\",\"compact_text\":\"...\",\"activation_condition\":\"...\",\"trigger_intents\":[\"...\"]}],\"triples\":[{\"subject\":\"...\",\"predicate\":\"...\",\"object\":\"...\",\"view_kind\":\"world\",\"unit_id\":\"...\"}],\"dependencies\":[{\"target\":\"...\",\"source_unit_id\":\"...\",\"target_unit_id\":\"\",\"relation\":\"triggers\",\"polarity\":\"positive\",\"confidence\":0.9,\"activation_confidence\":0.9,\"activation_condition\":\"\"}]}"
        )
    } else {
        concat!(
            "You are an offline WorldInfo IR compiler continuing a multi-batch entry. Omit core_card and disambiguation_hints.\n",
            "Rules:\n",
            "1. Output ONLY compact single-line or minimal JSON with zero prose or markdown outside { ... }.\n",
            "2. units (<=6; keep EVERY input unit_id verbatim; do NOT invent or drop unit_ids; respect each unit's structural unit_kind):\n",
            "   - Do NOT assign style_rule/sensory_rule/mechanics facets, prose_*/sensory_*/game*/skill* domain_slots, or skill:* exclusive_groups to entity_facet units.\n",
            "   - compact_text: for entity_facet and sensory_craft MUST be concise (<=85 tokens / ~100 Chinese chars) preserving proper nouns, codes, quirks, weapons, and concrete anchor facts (full verbatim details are fetched on-demand via 1-hop RLM). For gameplay_mechanics/game_mechanics MAY be up to 180 tokens and MUST preserve every anti-common-sense prohibition, named item, exact oath/incantation, penalty, and duration verbatim.\n",
            "   - activation_condition: <=30 Chinese chars describing situational/intent condition without requiring literal keywords.\n",
            "   - trigger_intents: 3-5 concise situational phrases or metaphors.\n",
            "3. triples (<=4): relational knowledge triples {subject, predicate, object, view_kind(world|belief|development), unit_id}.\n",
            "4. dependencies (optional, <=8): directed semantic links to OTHER entries/sections [{target, source_unit_id, target_unit_id, relation, polarity, confidence, activation_confidence, activation_condition}]:\n",
            "   - target: canonical name or alias of target entry/unit; source_unit_id: exact input unit_id from this batch; target_unit_id: optional target unit/section id (or \"\" if entry-level).\n",
            "   - relation: triggers | requires | references | supersedes.\n",
            "   - polarity: positive | uncertain | negated | deprecated_or_superseded.\n",
            "   - confidence (0.54..1.0): entity resolution confidence.\n",
            "   - activation_confidence (0.0..1.0): >=0.85 ONLY for clear affirmative triggers/requirements; 0.45..0.70 for uncertain/speculative; <=0.15 for negated or deprecated_or_superseded.\n",
            "   - activation_condition: concise prerequisite or player-action trigger condition (e.g. \"只有在满月之夜\", \"将鲜血滴入银匕凹槽时\", \"战斗状态下\"), or \"\" ONLY when truly unconditional (always applies once source is active). Distinguish unconditional inherent links (\"\") from conditional or action-gated triggers (extract exact condition/action).\n",
            "   - Parse Chinese/English contrast clauses accurately even without commas (e.g. \"不会触发A而是会触发B\" -> A is polarity=\"negated\" activation_confidence<=0.15, B is polarity=\"positive\" activation_confidence>=0.85).\n",
            "   - Mark obsolete/replaced rules as polarity=\"deprecated_or_superseded\" (activation_confidence<=0.15).\n",
            "JSON schema:\n",
            "{\"units\":[{\"unit_id\":\"...\",\"facet\":\"...\",\"domain_slot\":\"...\",\"exclusive_group\":\"...\",\"title\":\"...\",\"compact_text\":\"...\",\"activation_condition\":\"...\",\"trigger_intents\":[\"...\"]}],\"triples\":[{\"subject\":\"...\",\"predicate\":\"...\",\"object\":\"...\",\"view_kind\":\"world\",\"unit_id\":\"...\"}],\"dependencies\":[{\"target\":\"...\",\"source_unit_id\":\"...\",\"target_unit_id\":\"\",\"relation\":\"triggers\",\"polarity\":\"positive\",\"confidence\":0.9,\"activation_confidence\":0.9,\"activation_condition\":\"\"}]}"
        )
    };

    let mut remaining_chars = TOTAL_PROMPT_EXCERPT_MAX_CHARS;
    let mut unit_payloads = Vec::with_capacity(batch_units.len());

    for unit in batch_units {
        let raw_slice = unit
            .source_span()
            .extract_slice(&entry.content)
            .unwrap_or(unit.compact_text.as_str());
        let unit_cap = if is_gameplay_mechanics_unit(unit) {
            MECHANICS_UNIT_EXCERPT_MAX_CHARS
        } else {
            UNIT_EXCERPT_MAX_CHARS
        };
        let allowed = remaining_chars.min(unit_cap);
        let excerpt = if allowed > 0 {
            let clipped = clip_chars_utf8(raw_slice.trim(), allowed);
            remaining_chars = remaining_chars.saturating_sub(clipped.chars().count());
            clipped
        } else {
            clip_chars_utf8(unit.compact_text.trim(), 160)
        };
        unit_payloads.push(json!({
            "unit_id": unit.unit_id,
            "unit_kind": unit.unit_kind.as_str(),
            "facet": unit.facet,
            "domain_slot": unit.domain_slot,
            "exclusive_group": unit.exclusive_group,
            "title": unit.title,
            "excerpt": excerpt,
        }));
    }

    let user_payload = json!({
        "book_name": entry.book_name,
        "uid": entry.uid,
        "comment": entry.comment,
        "keys": entry.keys,
        "constant": entry.constant,
        "role_kind": entry_record.role_kind.as_str(),
        "batch_index": batch_idx,
        "total_batches": total_batches,
        "units": unit_payloads,
    });

    CompilerLlmRequest {
        system_prompt: system_prompt.to_string(),
        user_prompt: serde_json::to_string(&user_payload)
            .unwrap_or_else(|_| user_payload.to_string()),
        followup_messages: Vec::new(),
        max_tokens: LLM_BATCH_MAX_TOKENS,
        temperature: 0.0,
        json_mode: true,
    }
}

fn is_sensory_skill_unit(unit: &CompiledUnit) -> bool {
    unit.unit_kind == UnitKind::SkillDirective
        && (unit.domain_slot == "sensory_craft" || unit.facet == "sensory_rule")
}

fn is_gameplay_mechanics_unit(unit: &CompiledUnit) -> bool {
    unit.unit_kind == UnitKind::SkillDirective
        && (matches!(
            unit.domain_slot.as_str(),
            "gameplay_mechanics" | "game_mechanics"
        ) || unit.facet == "mechanics")
}

fn merge_llm_enrichment(
    entry: &WorldEntry,
    bundle: &mut CompiledEntryBundle,
    llm_semantic_extras: &mut LlmSemanticExtras,
    output: LlmCompileOutput,
    is_first_batch: bool,
    allowed_batch_unit_ids: &HashSet<String>,
    default_batch_unit_id: Option<&str>,
) -> bool {
    let orig_input_fingerprint = bundle.entry.input_fingerprint.clone();
    let orig_entry_requires_runtime_eval = bundle.entry.requires_runtime_eval;
    let mut applied_any = false;

    if is_first_batch {
        if !output.core_card.trim().is_empty() && !orig_entry_requires_runtime_eval {
            bundle.entry.core_card =
                truncate_to_token_budget(output.core_card.trim(), CORE_CARD_MAX_TOKENS);
            applied_any = true;
        }

        let book_lower = entry.book_name.trim().to_lowercase();
        let filtered_hints: Vec<String> = output
            .disambiguation_hints
            .into_iter()
            .filter(|hint| {
                let trimmed = hint.trim();
                if trimmed.chars().count() < 2 {
                    return false;
                }
                let lower = trimmed.to_lowercase();
                book_lower.is_empty() || lower != book_lower
            })
            .collect();
        if !filtered_hints.is_empty() {
            applied_any = true;
        }
        merge_unique_strings(
            &mut bundle.entry.disambiguation_hints,
            filtered_hints,
            MAX_DISAMBIGUATION_HINTS,
        );
        if output.aliases.iter().any(|raw| {
            let cleaned = raw.trim();
            let norm = normalize_entity_token(cleaned);
            is_valid_llm_entity_alias(cleaned, &norm, &entry.book_name)
        }) {
            applied_any = true;
        }
        merge_unique_strings(
            &mut llm_semantic_extras.aliases,
            output.aliases,
            MAX_LLM_ALIASES,
        );
    }

    // Strict batch isolation: ignore any patch whose `unit_id` does not belong to this batch.
    let mut patch_by_id =
        HashMap::<String, LlmCompiledUnitPatch>::with_capacity(output.units.len());
    for patch in output.units {
        let id = patch.unit_id.trim();
        if !id.is_empty() && allowed_batch_unit_ids.contains(id) {
            patch_by_id.insert(id.to_string(), patch);
        }
    }

    // Preserve every Rust-extracted unit and its immutable identity/span/runtime-eval fields:
    // `unit_id`, `byte_start`, `byte_end`, `token_count`, `unit_kind`, and `requires_runtime_eval`.
    // Explicit source `inclusion_group` ALWAYS takes precedence over LLM output so
    // LLM patches never override user-authored exclusivity or invalidate `is_entry_ir_fresh`.
    let explicit_group = entry.inclusion_group.trim();
    for unit in &mut bundle.units {
        let orig_unit_requires_runtime_eval = unit.requires_runtime_eval;
        if !allowed_batch_unit_ids.contains(&unit.unit_id) {
            continue;
        }
        if !explicit_group.is_empty() {
            unit.exclusive_group = explicit_group.to_string();
        }
        let Some(patch) = patch_by_id.remove(&unit.unit_id) else {
            unit.requires_runtime_eval = orig_unit_requires_runtime_eval;
            continue;
        };

        let is_entity_facet = unit.unit_kind == UnitKind::EntityFacet;
        let is_sensory_skill = is_sensory_skill_unit(unit);
        let is_mechanics_skill = is_gameplay_mechanics_unit(unit);

        let patch_facet = patch.facet.trim();
        let patch_slot = patch.domain_slot.trim();
        let patch_group = patch.exclusive_group.trim();
        let mut unit_updated = false;

        if is_entity_facet {
            if !patch_facet.is_empty() {
                let facet_lower = patch_facet.to_ascii_lowercase();
                if !matches!(
                    facet_lower.as_str(),
                    "style_rule" | "sensory_rule" | "mechanics"
                ) {
                    unit.facet = patch_facet.to_string();
                    unit_updated = true;
                }
            }
            if unit.domain_slot == DIRECT_LORE_DOMAIN_SLOT {
                // Preserve explicit `@@policy:direct` domain slot marker across LLM enrichment.
            } else if !patch_slot.is_empty() {
                let slot_lower = patch_slot.to_ascii_lowercase();
                let forbidden_slot = slot_lower == DIRECT_LORE_DOMAIN_SLOT
                    || slot_lower.starts_with("prose_")
                    || slot_lower.starts_with("sensory_")
                    || slot_lower.starts_with("game")
                    || slot_lower.starts_with("skill");
                if !forbidden_slot {
                    unit.domain_slot = patch_slot.to_string();
                    unit_updated = true;
                }
            }
            if explicit_group.is_empty() {
                if !patch_group.is_empty() {
                    let group_lower = patch_group.to_ascii_lowercase();
                    if !group_lower.starts_with("skill:") {
                        unit.exclusive_group = patch_group.to_string();
                        unit_updated = true;
                    }
                }
                if unit
                    .exclusive_group
                    .to_ascii_lowercase()
                    .starts_with("skill:")
                {
                    unit.exclusive_group.clear();
                }
            } else {
                unit.exclusive_group = explicit_group.to_string();
            }
        } else if is_sensory_skill {
            // Preserve Rust-verified sensory_craft structural identity and mutual exclusion.
            unit.facet = "sensory_rule".to_string();
            unit.domain_slot = "sensory_craft".to_string();
            if explicit_group.is_empty() {
                if unit.exclusive_group.trim().is_empty() {
                    let group_lower = patch_group.to_ascii_lowercase();
                    if !patch_group.is_empty() && group_lower != "skill:prose_style" {
                        unit.exclusive_group = patch_group.to_string();
                        unit_updated = true;
                    } else {
                        unit.exclusive_group = "skill:sensory_craft".to_string();
                    }
                }
            } else {
                unit.exclusive_group = explicit_group.to_string();
            }
        } else if is_mechanics_skill {
            // Normalize gameplay_mechanics slot and protect from prose/sensory mutual exclusion.
            unit.domain_slot = "gameplay_mechanics".to_string();
            if !patch_facet.is_empty() {
                let facet_lower = patch_facet.to_ascii_lowercase();
                if !matches!(facet_lower.as_str(), "style_rule" | "sensory_rule") {
                    unit.facet = patch_facet.to_string();
                    unit_updated = true;
                }
            }
            if explicit_group.is_empty() {
                if !patch_group.is_empty() {
                    let group_lower = patch_group.to_ascii_lowercase();
                    if !matches!(
                        group_lower.as_str(),
                        "skill:prose_style" | "skill:sensory_craft"
                    ) {
                        unit.exclusive_group = patch_group.to_string();
                        unit_updated = true;
                    }
                }
                if matches!(
                    unit.exclusive_group.to_ascii_lowercase().as_str(),
                    "skill:prose_style" | "skill:sensory_craft"
                ) {
                    unit.exclusive_group.clear();
                }
            } else {
                unit.exclusive_group = explicit_group.to_string();
            }
        } else {
            if !patch_facet.is_empty() {
                unit.facet = patch_facet.to_string();
                unit_updated = true;
            }
            if !patch_slot.is_empty() {
                unit.domain_slot = patch_slot.to_string();
                unit_updated = true;
            }
            if explicit_group.is_empty() {
                if !patch_group.is_empty() {
                    let allow_group = unit.unit_kind == UnitKind::SkillDirective
                        || !patch_group.to_ascii_lowercase().starts_with("skill:");
                    if allow_group {
                        unit.exclusive_group = patch_group.to_string();
                        unit_updated = true;
                    }
                }
            } else {
                unit.exclusive_group = explicit_group.to_string();
            }
        }

        if !patch.title.trim().is_empty() {
            unit.title = patch.title.trim().to_string();
            unit_updated = true;
        }
        // NEVER overwrite `compact_text` of a dynamic-EJS unit so LLM enrichment can never
        // flatten mutually exclusive runtime branches into contradictory static text.
        if !patch.compact_text.trim().is_empty() && !orig_unit_requires_runtime_eval {
            let max_tok = if is_mechanics_skill {
                COMPACT_TEXT_MECHANICS_MAX_TOKENS
            } else if is_entity_facet || is_sensory_skill {
                COMPACT_TEXT_CONCISE_MAX_TOKENS
            } else {
                COMPACT_TEXT_DEFAULT_MAX_TOKENS
            };
            unit.compact_text = truncate_to_token_budget(patch.compact_text.trim(), max_tok);
            unit_updated = true;
        }
        unit.requires_runtime_eval = orig_unit_requires_runtime_eval;
        if !patch.activation_condition.trim().is_empty() {
            unit.activation_condition = truncate_to_token_budget(
                patch.activation_condition.trim(),
                ACTIVATION_CONDITION_MAX_TOKENS,
            );
            unit_updated = true;
        }
        if patch.trigger_intents.iter().any(|s| !s.trim().is_empty()) {
            let mut merged_intents = Vec::<String>::new();
            merge_unique_strings(
                &mut merged_intents,
                patch.trigger_intents,
                MAX_TRIGGER_INTENTS,
            );
            merge_unique_strings(
                &mut merged_intents,
                std::mem::take(&mut unit.trigger_intents),
                MAX_TRIGGER_INTENTS,
            );
            unit.trigger_intents = merged_intents;
            unit_updated = true;
        }
        if unit_updated {
            applied_any = true;
        }
    }

    bundle.entry.input_fingerprint = orig_input_fingerprint;
    bundle.entry.requires_runtime_eval = orig_entry_requires_runtime_eval;

    // Merge LLM-extracted relational triples strictly scoped to this batch's units.
    let fallback_unit_id = default_batch_unit_id
        .filter(|id| allowed_batch_unit_ids.contains(*id))
        .map(ToString::to_string);

    if let Some(default_unit_id) = fallback_unit_id {
        let max_new_triples = if is_first_batch {
            MAX_TRIPLES_FIRST_BATCH
        } else {
            MAX_TRIPLES_FOLLOWUP_BATCH
        };
        let mut added_triples = 0usize;
        let mut seen_triples: HashSet<(String, String, String, TripleViewKind)> = bundle
            .triples
            .iter()
            .map(|t| {
                (
                    t.subject.to_lowercase(),
                    t.predicate.to_lowercase(),
                    t.object.to_lowercase(),
                    t.view_kind,
                )
            })
            .collect();

        for raw in output.triples {
            if added_triples >= max_new_triples {
                break;
            }
            let subject = raw.subject.trim();
            let predicate = raw.predicate.trim();
            let object = raw.object.trim();
            if subject.is_empty()
                || predicate.is_empty()
                || object.is_empty()
                || subject.eq_ignore_ascii_case(object)
            {
                continue;
            }
            let view_kind = TripleViewKind::parse_str(&raw.view_kind);
            let dedup_key = (
                subject.to_lowercase(),
                predicate.to_lowercase(),
                object.to_lowercase(),
                view_kind,
            );
            if !seen_triples.insert(dedup_key) {
                continue;
            }
            let unit_id = if allowed_batch_unit_ids.contains(raw.unit_id.trim()) {
                raw.unit_id.trim().to_string()
            } else {
                default_unit_id.clone()
            };
            bundle.triples.push(CompiledTriple {
                book_name: entry.book_name.clone(),
                uid: entry.uid,
                subject: subject.to_string(),
                predicate: predicate.to_string(),
                object: object.to_string(),
                view_kind,
                unit_id,
                weight: 0.9,
            });
            added_triples += 1;
        }
        if added_triples > 0 {
            applied_any = true;
        }

        let mut added_deps = 0usize;
        for raw_dep in output.dependencies {
            if added_deps >= MAX_LLM_DEPENDENCIES_PER_BATCH {
                break;
            }
            let target_raw = raw_dep.target.trim();
            if target_raw.is_empty() {
                continue;
            }
            let confidence = match raw_dep.confidence {
                Some(c) if c.is_finite() => c.clamp(0.0, 1.0),
                _ => DEFAULT_LLM_DEPENDENCY_CONFIDENCE,
            };
            if confidence < DEPENDENCY_UNCERTAIN_MIN_CONFIDENCE {
                continue;
            }
            let relation = DependencyRelation::parse_str(&raw_dep.relation);
            let raw_source_unit = if !raw_dep.source_unit_id.trim().is_empty() {
                raw_dep.source_unit_id.trim()
            } else {
                raw_dep.unit_id.trim()
            };
            let source_unit_id = if allowed_batch_unit_ids.contains(raw_source_unit) {
                raw_source_unit.to_string()
            } else {
                default_unit_id.clone()
            };
            let parsed_polarity =
                parse_llm_dependency_polarity_details(raw_dep.polarity.as_deref(), relation);
            let activation_confidence = sanitize_llm_activation_confidence(
                raw_dep.activation_confidence,
                parsed_polarity.polarity,
                relation,
                parsed_polarity.unrecognized_non_empty,
            );
            let activation_confidence_provided =
                raw_dep.activation_confidence.is_some_and(f32::is_finite);
            let activation_condition_provided = raw_dep.activation_condition.is_some();
            let activation_condition =
                sanitize_llm_activation_condition(raw_dep.activation_condition.as_deref());
            llm_semantic_extras
                .dependencies
                .push(LlmExtractedDependency {
                    target_raw: target_raw.to_string(),
                    relation,
                    confidence,
                    source_unit_id,
                    target_unit_id: raw_dep.target_unit_id.trim().to_string(),
                    polarity: Some(parsed_polarity.polarity.as_str().to_string()),
                    activation_confidence: Some(activation_confidence),
                    activation_condition: (!activation_condition.is_empty())
                        .then_some(activation_condition),
                    polarity_valid: parsed_polarity.valid,
                    activation_confidence_provided,
                    activation_condition_provided,
                });
            added_deps += 1;
        }
        if added_deps > 0 {
            applied_any = true;
        }
    }

    applied_any
}

fn is_record_eligible_for_semantic_graph_header_only(rec: &CompiledEntryRecord) -> bool {
    rec.audience == EntryAudience::Foreground
        && rec.role_kind != EntrySemanticRole::AssetComponent
        && rec.guarded_external_predicate.is_none()
}

fn is_bundle_eligible_for_semantic_graph(disabled: bool, bundle: &CompiledEntryBundle) -> bool {
    !disabled
        && is_record_eligible_for_semantic_graph_header_only(&bundle.entry)
        && !is_sensory_craft_entry_bundle(bundle)
        && bundle.entry.effective_execution_policy(&bundle.units)
            != EntryExecutionPolicy::MandatoryConstraint
}

fn is_opaque_code_identifier(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.contains('_')
        && trimmed.chars().any(|c| c.is_ascii_uppercase())
        && trimmed
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || matches!(c, '_' | '-'))
}

/// Runs deterministic local dependency resolution and strips shorter-alias false positives
/// masked inside strictly longer corpus aliases.
#[allow(clippy::type_complexity)]
fn resolve_and_filter_local_edges(
    resolve_inputs: &[(&WorldEntry, &[CompiledUnit])],
    all_aliases: &[CompiledEntityAlias],
) -> (
    Vec<CompiledDependencyEdge>,
    Vec<(String, i64, CandidateDependencyMention)>,
) {
    if resolve_inputs.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let (local_edges, unresolved) = resolve_dependency_edges_locally(resolve_inputs, all_aliases);
    let mut unit_norm_by_id = HashMap::<String, String>::new();
    for &(_, units) in resolve_inputs {
        for unit in units {
            let combined = if unit.title.is_empty() {
                unit.compact_text.clone()
            } else if unit.compact_text.is_empty() {
                unit.title.clone()
            } else {
                format!("{}\n{}", unit.title, unit.compact_text)
            };
            unit_norm_by_id.insert(unit.unit_id.clone(), normalize_entity_token(&combined));
        }
    }
    let filtered_edges =
        filter_longest_alias_masked_edges(local_edges, all_aliases, &unit_norm_by_id);
    (filtered_edges, unresolved)
}

/// Drops false-positive `ExactAlias` / `NormalizedAlias` edges whose shorter `matched_mention`
/// only occurs inside a strictly longer corpus alias (for example, `角色:青岚` inside entry
/// `[角色]:青岚雪`'s own title or `角色:青山` inside `[角色]:青山和也`), while preserving genuine
/// independent occurrences of the shorter alias outside any longer covering alias.
fn filter_longest_alias_masked_edges(
    edges: Vec<CompiledDependencyEdge>,
    all_aliases: &[CompiledEntityAlias],
    unit_norm_by_id: &HashMap<String, String>,
) -> Vec<CompiledDependencyEdge> {
    if edges.is_empty() || all_aliases.is_empty() {
        return edges;
    }

    let mut unique_norms: Vec<&str> = all_aliases
        .iter()
        .map(|a| a.alias_norm.as_str())
        .filter(|s| !s.is_empty())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    // Longer aliases first so masking removes maximal covering tokens cleanly.
    unique_norms.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

    let mut covering_cache = HashMap::<String, Vec<&str>>::new();
    let mut out = Vec::with_capacity(edges.len());

    for edge in edges {
        if !matches!(
            edge.resolution_source,
            EdgeResolutionSource::ExactAlias | EdgeResolutionSource::NormalizedAlias
        ) {
            out.push(edge);
            continue;
        }
        let Some(unit_norm) = unit_norm_by_id.get(&edge.source_unit_id) else {
            out.push(edge);
            continue;
        };
        let mention_norm = normalize_entity_token(&edge.matched_mention);
        if mention_norm.is_empty() {
            out.push(edge);
            continue;
        }

        let covering: &Vec<&str> =
            covering_cache
                .entry(mention_norm.clone())
                .or_insert_with(|| {
                    unique_norms
                        .iter()
                        .copied()
                        .filter(|cand| {
                            cand.len() > mention_norm.len() && cand.contains(&mention_norm)
                        })
                        .collect()
                });

        if covering.is_empty() {
            out.push(edge);
            continue;
        }

        let mut masked = unit_norm.clone();
        let mut any_masked = false;
        for &longer in covering {
            if masked.contains(longer) {
                masked = masked.replace(longer, "\0");
                any_masked = true;
            }
        }

        if !any_masked || masked.contains(&mention_norm) {
            out.push(edge);
        }
    }

    out
}

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{3040}'..='\u{309F}'
            | '\u{30A0}'..='\u{30FF}'
            | '\u{AC00}'..='\u{D7AF}'
    )
}

fn is_valid_llm_entity_alias(raw: &str, norm: &str, book_name: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || norm.is_empty() || norm.chars().count() > 40 {
        return false;
    }
    if trimmed.contains('｜') || trimmed.contains('|') || trimmed.contains('=') {
        return false;
    }
    if norm.chars().all(|ch| ch.is_ascii_digit()) {
        return false;
    }
    let cjk_count = norm.chars().filter(|&ch| is_cjk_char(ch)).count();
    let meets_len = if cjk_count > 0 {
        cjk_count >= 2
    } else {
        norm.chars().filter(|ch| ch.is_ascii_alphanumeric()).count() >= 4
    };
    if !meets_len {
        return false;
    }
    let book_norm = normalize_entity_token(book_name);
    if !book_norm.is_empty() && norm == book_norm {
        return false;
    }
    if is_generic_everyday_term(trimmed) || is_generic_everyday_term(norm) {
        return false;
    }
    classify_key(trimmed, 0, 0) == KeyQuality::Specific
        && classify_key(norm, 0, 0) == KeyQuality::Specific
}

fn is_mention_suppressed_for_vector_linking(mention: &CandidateDependencyMention) -> bool {
    matches!(
        mention.polarity,
        DependencyPolarity::Negated | DependencyPolarity::DeprecatedOrSuperseded
    ) || matches!(mention.relation, DependencyRelation::Supersedes)
}

fn llm_extracted_dependency_from_edge(edge: &CompiledDependencyEdge) -> LlmExtractedDependency {
    LlmExtractedDependency {
        target_raw: edge.matched_mention.clone(),
        relation: edge.relation,
        confidence: edge.confidence,
        source_unit_id: edge.source_unit_id.clone(),
        target_unit_id: edge.target_unit_id.clone(),
        polarity: Some(edge.polarity.as_str().to_string()),
        activation_confidence: Some(edge.activation_confidence),
        activation_condition: (!edge.activation_condition.is_empty())
            .then(|| edge.activation_condition.clone()),
        polarity_valid: true,
        activation_confidence_provided: true,
        activation_condition_provided: true,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedLlmPolarity {
    polarity: DependencyPolarity,
    valid: bool,
    unrecognized_non_empty: bool,
}

fn parse_llm_dependency_polarity_details(
    raw: Option<&str>,
    relation: DependencyRelation,
) -> ParsedLlmPolarity {
    if let Some(value) = raw {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            if let Some(parsed) = DependencyPolarity::try_parse_str(trimmed) {
                return ParsedLlmPolarity {
                    polarity: parsed,
                    valid: true,
                    unrecognized_non_empty: false,
                };
            }
            let normalized = trimmed.to_ascii_lowercase().replace(['-', ' '], "_");
            match normalized.as_str() {
                "negative" | "false" | "deny" | "denied" => {
                    return ParsedLlmPolarity {
                        polarity: DependencyPolarity::Negated,
                        valid: true,
                        unrecognized_non_empty: false,
                    };
                }
                "deprecated" | "superseded" | "obsolete" | "replaced" => {
                    return ParsedLlmPolarity {
                        polarity: DependencyPolarity::DeprecatedOrSuperseded,
                        valid: true,
                        unrecognized_non_empty: false,
                    };
                }
                "speculative" | "conditional_uncertain" => {
                    return ParsedLlmPolarity {
                        polarity: DependencyPolarity::Uncertain,
                        valid: true,
                        unrecognized_non_empty: false,
                    };
                }
                _ => {
                    return ParsedLlmPolarity {
                        polarity: DependencyPolarity::Uncertain,
                        valid: false,
                        unrecognized_non_empty: true,
                    };
                }
            }
        }
    }
    if relation == DependencyRelation::Supersedes {
        ParsedLlmPolarity {
            polarity: DependencyPolarity::DeprecatedOrSuperseded,
            valid: true,
            unrecognized_non_empty: false,
        }
    } else {
        ParsedLlmPolarity {
            polarity: DependencyPolarity::Positive,
            valid: false,
            unrecognized_non_empty: false,
        }
    }
}

fn sanitize_llm_activation_confidence(
    raw: Option<f32>,
    polarity: DependencyPolarity,
    relation: DependencyRelation,
    cap_uncertain: bool,
) -> f32 {
    let is_suppressed = matches!(
        polarity,
        DependencyPolarity::Negated | DependencyPolarity::DeprecatedOrSuperseded
    ) || relation == DependencyRelation::Supersedes;
    let default_activation_confidence = if is_suppressed {
        0.05
    } else {
        match polarity {
            DependencyPolarity::Positive => 0.92,
            DependencyPolarity::Uncertain => LLM_UNCERTAIN_ACTIVATION_CONFIDENCE,
            DependencyPolarity::Negated | DependencyPolarity::DeprecatedOrSuperseded => 0.05,
        }
    };
    match raw {
        Some(c) if c.is_finite() => {
            if is_suppressed {
                c.clamp(0.0, 0.15)
            } else if cap_uncertain {
                c.clamp(0.0, LLM_UNCERTAIN_ACTIVATION_CONFIDENCE)
            } else {
                c.clamp(0.0, 1.0)
            }
        }
        _ => default_activation_confidence,
    }
}

fn sanitize_llm_activation_condition(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return String::new();
    };
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "none" | "null" | "n/a" | "na" | "unconditional" | "always"
    ) || matches!(trimmed, "无" | "无条件")
    {
        return String::new();
    }
    truncate_chars_utf8(trimmed, LLM_ACTIVATION_CONDITION_MAX_CHARS).to_string()
}

fn resolve_llm_dependency_semantics(
    dep: &LlmExtractedDependency,
) -> (DependencyPolarity, f32, String, LlmEdgeSemanticProvenance) {
    let parsed = parse_llm_dependency_polarity_details(dep.polarity.as_deref(), dep.relation);
    let polarity_valid = dep.polarity_valid && parsed.valid;
    let cap_uncertain = parsed.unrecognized_non_empty
        || (parsed.polarity == DependencyPolarity::Uncertain && !polarity_valid);
    let activation_confidence = sanitize_llm_activation_confidence(
        dep.activation_confidence,
        parsed.polarity,
        dep.relation,
        cap_uncertain,
    );
    let activation_condition =
        sanitize_llm_activation_condition(dep.activation_condition.as_deref());
    let provenance = LlmEdgeSemanticProvenance {
        polarity_valid,
        activation_confidence_provided: dep.activation_confidence_provided,
        activation_condition_provided: dep.activation_condition_provided
            || !activation_condition.is_empty(),
    };
    (
        parsed.polarity,
        activation_confidence,
        activation_condition,
        provenance,
    )
}

fn push_semantic_link_targets_for_entry(
    targets: &mut BTreeMap<(String, i64, String), SemanticLinkTarget>,
    book_name: &str,
    uid: i64,
    canonical_name: &str,
    aliases: &[CompiledEntityAlias],
    core_card: &str,
    units: &[CompiledUnit],
) {
    let mut entry_alias_raws = Vec::<String>::new();
    let mut all_alias_raws = Vec::<String>::new();
    let mut unit_aliases_by_id = BTreeMap::<String, Vec<String>>::new();
    for alias in aliases {
        if !all_alias_raws.contains(&alias.alias_raw) {
            all_alias_raws.push(alias.alias_raw.clone());
        }
        let unit_id = alias.unit_id.trim();
        if unit_id.is_empty() {
            if !entry_alias_raws.contains(&alias.alias_raw) {
                entry_alias_raws.push(alias.alias_raw.clone());
            }
        } else {
            let slot = unit_aliases_by_id.entry(unit_id.to_string()).or_default();
            if !slot.contains(&alias.alias_raw) {
                slot.push(alias.alias_raw.clone());
            }
        }
    }

    let first_unit_text = units.first().map(|u| u.compact_text.as_str()).unwrap_or("");
    let entry_raws = if entry_alias_raws.is_empty() {
        &all_alias_raws
    } else {
        &entry_alias_raws
    };
    let entry_descriptor = build_semantic_link_target_descriptor(
        canonical_name,
        entry_raws,
        core_card,
        first_unit_text,
    );
    if !entry_descriptor.is_empty() {
        targets.insert(
            (book_name.to_string(), uid, String::new()),
            SemanticLinkTarget {
                book_name: book_name.to_string(),
                uid,
                unit_id: String::new(),
                descriptor: entry_descriptor,
            },
        );
    }

    // For multi-unit entries (`units.len() > 1`, or persisted warm siblings carrying unit-scoped
    // aliases), emit unit-specific targets so vector semantic linking can resolve exact
    // `target_unit_id` when a specific unit clearly wins!
    if !unit_aliases_by_id.is_empty() && (units.len() > 1 || units.is_empty()) {
        let unit_by_id: HashMap<&str, &CompiledUnit> =
            units.iter().map(|u| (u.unit_id.as_str(), u)).collect();
        for (unit_id, unit_raws) in unit_aliases_by_id {
            let unit_opt = unit_by_id.get(unit_id.as_str()).copied();
            let unit_title = unit_opt
                .map(|u| u.title.as_str())
                .filter(|t| !t.trim().is_empty())
                .unwrap_or(canonical_name);
            let unit_text = unit_opt.map(|u| u.compact_text.as_str()).unwrap_or("");
            let descriptor =
                build_semantic_link_target_descriptor(unit_title, &unit_raws, unit_text, core_card);
            if !descriptor.is_empty() {
                targets.insert(
                    (book_name.to_string(), uid, unit_id.clone()),
                    SemanticLinkTarget {
                        book_name: book_name.to_string(),
                        uid,
                        unit_id,
                        descriptor,
                    },
                );
            }
        }
    }
}

fn has_linkable_vector_target_pair(
    mentions: &[(String, i64, CandidateDependencyMention)],
    targets: &[SemanticLinkTarget],
) -> bool {
    mentions.iter().any(|(sb, su, m)| {
        targets.iter().any(|t| {
            (&t.book_name != sb || t.uid != *su)
                || (!m.source_unit_id.is_empty()
                    && !t.unit_id.is_empty()
                    && t.unit_id != m.source_unit_id)
        })
    })
}

fn split_book_edges_intra_cross(
    book_name: &str,
    edges: Vec<CompiledDependencyEdge>,
) -> (Vec<CompiledDependencyEdge>, Vec<CompiledDependencyEdge>) {
    let candidates: Vec<CandidateCompiledEdge> = edges
        .into_iter()
        .map(CandidateCompiledEdge::from_edge)
        .collect();
    split_book_candidate_edges_intra_cross(book_name, candidates)
}

fn split_book_candidate_edges_intra_cross(
    book_name: &str,
    edges: Vec<CandidateCompiledEdge>,
) -> (Vec<CompiledDependencyEdge>, Vec<CompiledDependencyEdge>) {
    let deduped = deduplicate_and_sort_candidate_edges(edges);
    let mut intra = Vec::new();
    let mut cross = Vec::new();
    for edge in deduped {
        if edge.source_book != book_name {
            continue;
        }
        if edge.target_book == book_name {
            intra.push(edge);
        } else {
            cross.push(edge);
        }
    }
    (intra, cross)
}

fn merge_llm_entity_aliases(
    entry: &WorldEntry,
    canonical_name: &str,
    aliases: &mut Vec<CompiledEntityAlias>,
    llm_aliases: Vec<String>,
) {
    if llm_aliases.is_empty() {
        return;
    }
    let mut seen_norms: HashSet<String> = aliases.iter().map(|a| a.alias_norm.clone()).collect();
    for raw in llm_aliases {
        let cleaned = raw.trim();
        let norm = normalize_entity_token(cleaned);
        if !is_valid_llm_entity_alias(cleaned, &norm, &entry.book_name) {
            continue;
        }
        if seen_norms.insert(norm.clone()) {
            aliases.push(CompiledEntityAlias {
                book_name: entry.book_name.clone(),
                uid: entry.uid,
                unit_id: String::new(),
                canonical_name: canonical_name.to_string(),
                alias_raw: cleaned.to_string(),
                alias_norm: norm,
                alias_source: "llm".to_string(),
            });
        }
    }
}

#[cfg(test)]
fn resolve_llm_dependencies_against_aliases(
    sources: &[(&str, i64, &[LlmExtractedDependency])],
    all_aliases: &[CompiledEntityAlias],
) -> Vec<CompiledDependencyEdge> {
    resolve_llm_dependencies_with_provenance(sources, all_aliases)
        .into_iter()
        .map(|candidate| candidate.edge)
        .collect()
}

fn resolve_llm_dependencies_with_provenance(
    sources: &[(&str, i64, &[LlmExtractedDependency])],
    all_aliases: &[CompiledEntityAlias],
) -> Vec<CandidateCompiledEdge> {
    let mut exact_index = HashMap::<String, BTreeMap<(String, i64), Vec<String>>>::new();
    let mut fuzzy_targets_map = BTreeMap::<(String, i64), Vec<(String, String)>>::new();
    let mut self_entry_aliases = HashMap::<(String, i64), HashSet<String>>::new();
    let mut self_unit_aliases = HashMap::<(String, i64, String), HashSet<String>>::new();

    for alias in all_aliases {
        if alias.book_name.is_empty() || alias.alias_norm.is_empty() {
            continue;
        }
        let target_key = (alias.book_name.clone(), alias.uid);
        let unit_id = alias.unit_id.trim();
        if unit_id.is_empty() {
            self_entry_aliases
                .entry(target_key.clone())
                .or_default()
                .insert(alias.alias_norm.clone());
        } else {
            self_unit_aliases
                .entry((alias.book_name.clone(), alias.uid, unit_id.to_string()))
                .or_default()
                .insert(alias.alias_norm.clone());
        }
        let unit_list = exact_index
            .entry(alias.alias_norm.clone())
            .or_default()
            .entry(target_key.clone())
            .or_default();
        if !unit_id.is_empty() && !unit_list.iter().any(|u| u == unit_id) {
            unit_list.push(unit_id.to_string());
        }
        if alias.alias_norm.chars().filter(|&c| is_cjk_char(c)).count() >= 2 {
            let list = fuzzy_targets_map.entry(target_key).or_default();
            let pair = (unit_id.to_string(), alias.alias_norm.clone());
            if !list.contains(&pair) {
                list.push(pair);
            }
        }
    }

    type LlmFuzzyTargetEntry = ((String, i64), Vec<(String, String)>);
    let fuzzy_targets: Vec<LlmFuzzyTargetEntry> = fuzzy_targets_map.into_iter().collect();
    let mut out = Vec::<CandidateCompiledEdge>::new();

    for &(source_book, source_uid, deps) in sources {
        let source_key = (source_book.to_string(), source_uid);
        let entry_self_norms = self_entry_aliases.get(&source_key);

        for dep in deps {
            let target_norm = normalize_entity_token(&dep.target_raw);
            if target_norm.is_empty() {
                continue;
            }
            let (polarity, activation_confidence, activation_condition, provenance) =
                resolve_llm_dependency_semantics(dep);
            let explicit_target_unit = dep.target_unit_id.trim();

            if let Some(target_map) = exact_index.get(&target_norm) {
                let mut resolved_targets = Vec::<(&str, i64, String)>::new();
                for ((tb, tu), unit_ids) in target_map {
                    let is_same_entry = tb == source_book && *tu == source_uid;
                    if is_same_entry {
                        if dep.source_unit_id.is_empty() {
                            continue;
                        }
                        if !explicit_target_unit.is_empty()
                            && explicit_target_unit != dep.source_unit_id
                        {
                            resolved_targets.push((
                                tb.as_str(),
                                *tu,
                                explicit_target_unit.to_string(),
                            ));
                        } else {
                            let other_units: Vec<&String> = unit_ids
                                .iter()
                                .filter(|u| u.as_str() != dep.source_unit_id)
                                .collect();
                            for u_id in other_units {
                                resolved_targets.push((tb.as_str(), *tu, u_id.clone()));
                            }
                        }
                    } else {
                        let resolved_unit = if !explicit_target_unit.is_empty() {
                            explicit_target_unit.to_string()
                        } else if unit_ids.len() == 1 {
                            unit_ids[0].clone()
                        } else {
                            String::new()
                        };
                        resolved_targets.push((tb.as_str(), *tu, resolved_unit));
                    }
                }
                if !resolved_targets.is_empty() {
                    let conf = if resolved_targets.len() == 1 {
                        dep.confidence
                    } else {
                        dep.confidence
                            .min(DEPENDENCY_CLOSURE_HIGH_CONFIDENCE - 0.01)
                    };
                    for (target_book, target_uid, target_unit_id) in resolved_targets {
                        out.push(CandidateCompiledEdge::llm(
                            CompiledDependencyEdge {
                                source_book: source_book.to_string(),
                                source_uid,
                                source_unit_id: dep.source_unit_id.clone(),
                                target_book: target_book.to_string(),
                                target_uid,
                                target_unit_id,
                                relation: dep.relation,
                                polarity,
                                confidence: conf,
                                activation_confidence,
                                activation_condition: activation_condition.clone(),
                                resolution_source: EdgeResolutionSource::LlmCompiled,
                                matched_mention: dep.target_raw.clone(),
                            },
                            provenance,
                        ));
                    }
                    continue;
                }
            }

            let is_self_alias = entry_self_norms.is_some_and(|set| set.contains(&target_norm))
                || (!dep.source_unit_id.is_empty()
                    && self_unit_aliases
                        .get(&(
                            source_book.to_string(),
                            source_uid,
                            dep.source_unit_id.clone(),
                        ))
                        .is_some_and(|set| set.contains(&target_norm)));
            if is_self_alias {
                continue;
            }

            if target_norm.chars().filter(|&c| is_cjk_char(c)).count() >= 2 {
                let mut top1_score = 0.0_f32;
                let mut top1_target: Option<(&(String, i64), String)> = None;
                let mut top2_score = 0.0_f32;
                for (target_key, unit_alias_pairs) in &fuzzy_targets {
                    let is_same_entry = target_key.0 == source_book && target_key.1 == source_uid;
                    if is_same_entry && dep.source_unit_id.is_empty() {
                        continue;
                    }
                    let mut best = 0.0_f32;
                    let mut winning_units = Vec::<String>::new();
                    for (u_id, candidate_norm) in unit_alias_pairs {
                        if is_same_entry && (u_id.is_empty() || u_id == &dep.source_unit_id) {
                            continue;
                        }
                        let score = cjk_variant_similarity(&target_norm, candidate_norm);
                        if score > best + 1e-5 {
                            best = score;
                            winning_units.clear();
                            if !u_id.is_empty() {
                                winning_units.push(u_id.clone());
                            }
                        } else if score > 0.0
                            && (score - best).abs() <= 1e-5
                            && !u_id.is_empty()
                            && !winning_units.contains(u_id)
                        {
                            winning_units.push(u_id.clone());
                        }
                    }
                    if best <= 0.0 {
                        continue;
                    }
                    let resolved_unit = if !explicit_target_unit.is_empty()
                        && (!is_same_entry || explicit_target_unit != dep.source_unit_id)
                    {
                        explicit_target_unit.to_string()
                    } else if winning_units.len() == 1 {
                        winning_units[0].clone()
                    } else {
                        String::new()
                    };
                    if is_same_entry && resolved_unit.is_empty() {
                        continue;
                    }
                    if best > top1_score {
                        top2_score = top1_score;
                        top1_score = best;
                        top1_target = Some((target_key, resolved_unit));
                    } else if best > top2_score {
                        top2_score = best;
                    }
                }
                if let Some(((target_book, target_uid), target_unit_id)) = top1_target
                    && top1_score >= LLM_FUZZY_MATCH_MIN_SCORE
                    && (top1_score - top2_score) >= LLM_FUZZY_MATCH_MIN_MARGIN
                {
                    out.push(CandidateCompiledEdge::llm(
                        CompiledDependencyEdge {
                            source_book: source_book.to_string(),
                            source_uid,
                            source_unit_id: dep.source_unit_id.clone(),
                            target_book: target_book.clone(),
                            target_uid: *target_uid,
                            target_unit_id,
                            relation: dep.relation,
                            polarity,
                            confidence: dep.confidence.min(LLM_FUZZY_CONFIDENCE_CAP),
                            activation_confidence,
                            activation_condition,
                            resolution_source: EdgeResolutionSource::LlmCompiled,
                            matched_mention: dep.target_raw.clone(),
                        },
                        provenance,
                    ));
                }
            }
        }
    }

    out
}

fn build_semantic_link_target_descriptor(
    canonical_name: &str,
    aliases: &[String],
    core_card: &str,
    first_unit_text: &str,
) -> String {
    let mut parts = Vec::<String>::with_capacity(3);
    let canonical = canonical_name.trim();
    if !canonical.is_empty() {
        parts.push(canonical.to_string());
    }
    let extra_aliases: Vec<&str> = aliases
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|a| !a.is_empty() && *a != canonical)
        .take(8)
        .collect();
    if !extra_aliases.is_empty() {
        parts.push(extra_aliases.join(", "));
    }
    let card_trimmed = core_card.trim();
    let unit_trimmed = first_unit_text.trim();
    let raw_excerpt = if !card_trimmed.is_empty() && card_trimmed != canonical {
        card_trimmed
    } else if !unit_trimmed.is_empty() {
        unit_trimmed
    } else {
        card_trimmed
    };
    let excerpt = truncate_chars_utf8(raw_excerpt, SEMANTIC_LINK_TARGET_EXCERPT_MAX_CHARS);
    if !excerpt.is_empty() {
        parts.push(excerpt.to_string());
    }
    parts.join(" | ")
}

fn build_unresolved_mention_query(mention: &CandidateDependencyMention) -> String {
    let raw = mention.mention_raw.trim();
    let ctx = mention.context_snippet.trim();
    if ctx.is_empty() {
        raw.to_string()
    } else {
        format!("{raw} | {ctx}")
    }
}

fn dot_product_cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    if dot.is_finite() {
        dot.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

fn edge_resolution_source_rank(src: EdgeResolutionSource) -> u8 {
    match src {
        EdgeResolutionSource::LlmCompiled => 5,
        EdgeResolutionSource::ExactAlias => 4,
        EdgeResolutionSource::NormalizedAlias => 3,
        EdgeResolutionSource::FuzzyAlias => 2,
        EdgeResolutionSource::SemanticVector => 1,
    }
}

fn edge_relation_rank(rel: DependencyRelation) -> u8 {
    match rel {
        DependencyRelation::Triggers => 4,
        DependencyRelation::Requires => 3,
        DependencyRelation::Supersedes => 2,
        DependencyRelation::References => 1,
    }
}

fn edge_semantic_tier(edge: &CompiledDependencyEdge) -> u8 {
    if edge.polarity == DependencyPolarity::Positive
        && !edge.is_suppressed_in_closure()
        && edge.activation_confidence >= 0.88 - 1e-4
    {
        4
    } else if edge.is_suppressed_in_closure() {
        3
    } else if edge.polarity == DependencyPolarity::Positive
        && edge.activation_confidence >= DEPENDENCY_CLOSURE_HIGH_CONFIDENCE
    {
        2
    } else {
        1
    }
}

fn llm_semantic_completeness_rank(candidate: &CandidateCompiledEdge) -> (bool, bool) {
    if candidate.edge.resolution_source != EdgeResolutionSource::LlmCompiled {
        return (false, false);
    }
    let prov = candidate
        .llm_provenance
        .unwrap_or_else(LlmEdgeSemanticProvenance::complete);
    (
        prov.polarity_valid,
        prov.activation_condition_provided || candidate.edge.is_suppressed_in_closure(),
    )
}

/// Strict total order among same-kind (`local` vs `local`, or `llm` vs `llm`) candidates sharing
/// an `EdgeKey`. Used by `EdgeKeySlot` so folding is associative and invariant to input order.
fn cmp_same_kind_candidate_edge(
    a: &CandidateCompiledEdge,
    b: &CandidateCompiledEdge,
) -> std::cmp::Ordering {
    llm_semantic_completeness_rank(a)
        .cmp(&llm_semantic_completeness_rank(b))
        .then_with(|| edge_semantic_tier(&a.edge).cmp(&edge_semantic_tier(&b.edge)))
        .then_with(|| a.edge.confidence.total_cmp(&b.edge.confidence))
        .then_with(|| {
            a.edge
                .activation_confidence
                .total_cmp(&b.edge.activation_confidence)
        })
        .then_with(|| edge_relation_rank(a.edge.relation).cmp(&edge_relation_rank(b.edge.relation)))
        .then_with(|| {
            edge_resolution_source_rank(a.edge.resolution_source)
                .cmp(&edge_resolution_source_rank(b.edge.resolution_source))
        })
        .then_with(|| {
            a.edge
                .has_activation_condition()
                .cmp(&b.edge.has_activation_condition())
        })
        .then_with(|| {
            a.edge
                .is_suppressed_in_closure()
                .cmp(&b.edge.is_suppressed_in_closure())
        })
        .then_with(|| {
            let a_conf_provided = a
                .llm_provenance
                .map(|p| p.activation_confidence_provided)
                .unwrap_or(false);
            let b_conf_provided = b
                .llm_provenance
                .map(|p| p.activation_confidence_provided)
                .unwrap_or(false);
            a_conf_provided.cmp(&b_conf_provided)
        })
        .then_with(|| a.edge.relation.as_str().cmp(b.edge.relation.as_str()))
        .then_with(|| a.edge.polarity.as_str().cmp(b.edge.polarity.as_str()))
        .then_with(|| {
            a.edge
                .activation_condition
                .cmp(&b.edge.activation_condition)
        })
        .then_with(|| a.edge.matched_mention.cmp(&b.edge.matched_mention))
}

fn merge_llm_and_local_edge(
    local: CandidateCompiledEdge,
    mut llm: CandidateCompiledEdge,
) -> CandidateCompiledEdge {
    let prov = llm
        .llm_provenance
        .unwrap_or_else(LlmEdgeSemanticProvenance::complete);

    // Protect stricter local suppression (`Negated`, `DeprecatedOrSuperseded`, `Supersedes`):
    // an incomplete or invalid-polarity LLM edge must never unsuppress it.
    if local.edge.is_suppressed_in_closure() {
        let llm_validly_suppressed = llm.edge.is_suppressed_in_closure() && prov.polarity_valid;
        let llm_complete_explicit = prov.polarity_valid && prov.activation_condition_provided;
        if !llm_validly_suppressed && !llm_complete_explicit {
            return local;
        }
    }

    // Protect local `Uncertain` edges from omitted-polarity LLM defaults silently promoting
    // them to `Positive`.
    if local.edge.polarity == DependencyPolarity::Uncertain
        && !prov.polarity_valid
        && llm.edge.polarity == DependencyPolarity::Positive
    {
        return local;
    }

    // Protect local `activation_condition`: when the LLM omitted `activation_condition` (or
    // returned `null`) OR provided an invalid/omitted `polarity` without supplying its own
    // condition, retain the local condition rather than flattening to unconditional.
    if local.edge.has_activation_condition()
        && !llm.edge.has_activation_condition()
        && !(llm.edge.is_suppressed_in_closure() && prov.polarity_valid)
        && (!prov.polarity_valid || !prov.activation_condition_provided)
    {
        llm.edge.activation_condition = local.edge.activation_condition;
        if !prov.activation_confidence_provided {
            llm.edge.activation_confidence = llm
                .edge
                .activation_confidence
                .min(local.edge.activation_confidence);
        }
    }

    llm
}

#[derive(Default)]
struct EdgeKeySlot {
    best_local: Option<CandidateCompiledEdge>,
    best_llm: Option<CandidateCompiledEdge>,
}

impl EdgeKeySlot {
    fn insert(&mut self, candidate: CandidateCompiledEdge) {
        let slot = if candidate.edge.resolution_source == EdgeResolutionSource::LlmCompiled {
            &mut self.best_llm
        } else {
            &mut self.best_local
        };
        match slot {
            Some(existing) => {
                if cmp_same_kind_candidate_edge(&candidate, existing).is_gt() {
                    *existing = candidate;
                }
            }
            None => {
                *slot = Some(candidate);
            }
        }
    }

    fn finalize(self) -> Option<CandidateCompiledEdge> {
        match (self.best_local, self.best_llm) {
            (Some(local), Some(llm)) => Some(merge_llm_and_local_edge(local, llm)),
            (Some(local), None) => Some(local),
            (None, Some(llm)) => Some(llm),
            (None, None) => None,
        }
    }
}

fn deduplicate_and_sort_aliases(aliases: Vec<CompiledEntityAlias>) -> Vec<CompiledEntityAlias> {
    let mut map = HashMap::<(String, i64, String, String), CompiledEntityAlias>::new();
    for alias in aliases {
        if alias.book_name.is_empty() || alias.alias_norm.is_empty() {
            continue;
        }
        let key = (
            alias.book_name.clone(),
            alias.uid,
            alias.unit_id.clone(),
            alias.alias_norm.clone(),
        );
        map.entry(key).or_insert(alias);
    }
    let mut out: Vec<CompiledEntityAlias> = map.into_values().collect();
    out.sort_by(|a, b| {
        a.book_name
            .cmp(&b.book_name)
            .then_with(|| a.uid.cmp(&b.uid))
            .then_with(|| a.unit_id.cmp(&b.unit_id))
            .then_with(|| a.alias_norm.cmp(&b.alias_norm))
    });
    out
}

/// Appends `vector_edges` into `resolved_edges`, skipping any weaker `SemanticVector` edge whose
/// `(source_book, source_uid, source_unit_id, target_book, target_uid)` already has an explicit
/// (`ExactAlias`, `NormalizedAlias`, or `LlmCompiled`) edge (either entry-level or targeting the
/// exact same `target_unit_id`). Prevents compile-time cosine guesses on unrelated mentions from
/// bypassing explicit conditional or suppressed edges between the same source and target.
fn extend_vector_edges_without_shadowing_explicit(
    resolved_edges: &mut Vec<CompiledDependencyEdge>,
    vector_edges: Vec<CompiledDependencyEdge>,
) {
    if vector_edges.is_empty() {
        return;
    }
    let explicit_pairs: HashSet<(String, i64, String, String, i64, String)> = resolved_edges
        .iter()
        .filter(|e| {
            matches!(
                e.resolution_source,
                EdgeResolutionSource::ExactAlias
                    | EdgeResolutionSource::NormalizedAlias
                    | EdgeResolutionSource::LlmCompiled
            )
        })
        .map(|e| {
            (
                e.source_book.clone(),
                e.source_uid,
                e.source_unit_id.clone(),
                e.target_book.clone(),
                e.target_uid,
                e.target_unit_id.clone(),
            )
        })
        .collect();
    for edge in vector_edges {
        let shadowed_entry_level = explicit_pairs.contains(&(
            edge.source_book.clone(),
            edge.source_uid,
            edge.source_unit_id.clone(),
            edge.target_book.clone(),
            edge.target_uid,
            String::new(),
        ));
        let shadowed_exact_unit = !edge.target_unit_id.is_empty()
            && explicit_pairs.contains(&(
                edge.source_book.clone(),
                edge.source_uid,
                edge.source_unit_id.clone(),
                edge.target_book.clone(),
                edge.target_uid,
                edge.target_unit_id.clone(),
            ));
        if !shadowed_entry_level && !shadowed_exact_unit {
            resolved_edges.push(edge);
        }
    }
}

fn extend_vector_candidate_edges_without_shadowing_explicit(
    resolved_edges: &mut Vec<CandidateCompiledEdge>,
    vector_edges: Vec<CompiledDependencyEdge>,
) {
    if vector_edges.is_empty() {
        return;
    }
    let explicit_pairs: HashSet<(String, i64, String, String, i64, String)> = resolved_edges
        .iter()
        .map(|c| &c.edge)
        .filter(|e| {
            matches!(
                e.resolution_source,
                EdgeResolutionSource::ExactAlias
                    | EdgeResolutionSource::NormalizedAlias
                    | EdgeResolutionSource::LlmCompiled
            )
        })
        .map(|e| {
            (
                e.source_book.clone(),
                e.source_uid,
                e.source_unit_id.clone(),
                e.target_book.clone(),
                e.target_uid,
                e.target_unit_id.clone(),
            )
        })
        .collect();
    for edge in vector_edges {
        let shadowed_entry_level = explicit_pairs.contains(&(
            edge.source_book.clone(),
            edge.source_uid,
            edge.source_unit_id.clone(),
            edge.target_book.clone(),
            edge.target_uid,
            String::new(),
        ));
        let shadowed_exact_unit = !edge.target_unit_id.is_empty()
            && explicit_pairs.contains(&(
                edge.source_book.clone(),
                edge.source_uid,
                edge.source_unit_id.clone(),
                edge.target_book.clone(),
                edge.target_uid,
                edge.target_unit_id.clone(),
            ));
        if !shadowed_entry_level && !shadowed_exact_unit {
            resolved_edges.push(CandidateCompiledEdge::local(edge));
        }
    }
}

#[cfg(test)]
fn deduplicate_and_sort_edges(edges: Vec<CompiledDependencyEdge>) -> Vec<CompiledDependencyEdge> {
    let candidates: Vec<CandidateCompiledEdge> = edges
        .into_iter()
        .map(CandidateCompiledEdge::from_edge)
        .collect();
    deduplicate_and_sort_candidate_edges(candidates)
}

fn deduplicate_and_sort_candidate_edges(
    edges: Vec<CandidateCompiledEdge>,
) -> Vec<CompiledDependencyEdge> {
    type EdgeKey = (String, i64, String, String, i64, String);
    let mut map = HashMap::<EdgeKey, EdgeKeySlot>::new();
    for candidate in edges {
        let edge = &candidate.edge;
        if edge.source_book.is_empty()
            || edge.target_book.is_empty()
            || !edge.confidence.is_finite()
            || !edge.activation_confidence.is_finite()
        {
            continue;
        }
        if edge.source_book == edge.target_book
            && edge.source_uid == edge.target_uid
            && (edge.source_unit_id.is_empty()
                || edge.target_unit_id.is_empty()
                || edge.source_unit_id == edge.target_unit_id)
        {
            continue;
        }
        let key = (
            edge.source_book.clone(),
            edge.source_uid,
            edge.source_unit_id.clone(),
            edge.target_book.clone(),
            edge.target_uid,
            edge.target_unit_id.clone(),
        );
        map.entry(key).or_default().insert(candidate);
    }
    let mut out: Vec<CompiledDependencyEdge> = bound_outbound_edges_per_source_unit(
        map.into_values()
            .filter_map(EdgeKeySlot::finalize)
            .map(|c| c.edge)
            .collect(),
    );
    out.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then_with(|| b.activation_confidence.total_cmp(&a.activation_confidence))
            .then_with(|| a.target_book.cmp(&b.target_book))
            .then_with(|| a.target_uid.cmp(&b.target_uid))
            .then_with(|| a.target_unit_id.cmp(&b.target_unit_id))
            .then_with(|| a.source_book.cmp(&b.source_book))
            .then_with(|| a.source_uid.cmp(&b.source_uid))
            .then_with(|| a.source_unit_id.cmp(&b.source_unit_id))
            .then_with(|| a.relation.as_str().cmp(b.relation.as_str()))
            .then_with(|| a.polarity.as_str().cmp(b.polarity.as_str()))
    });
    out
}

fn safe_response_preview(raw: &str, max_chars: usize) -> String {
    let sanitized = sanitize_text_for_log(raw);
    clip_chars_utf8(&sanitized, max_chars)
}

fn merge_unique_strings(target: &mut Vec<String>, incoming: Vec<String>, cap: usize) {
    let mut seen: HashSet<String> = target.iter().map(|s| s.to_lowercase()).collect();
    for item in incoming {
        let trimmed = item.trim();
        if trimmed.is_empty() || target.len() >= cap {
            continue;
        }
        if seen.insert(trimmed.to_lowercase()) {
            target.push(trimmed.to_string());
        }
    }
}

fn clip_chars_utf8(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn truncate_chars_utf8(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &text[..byte_idx],
        None => text,
    }
}

fn join_non_empty_trimmed(items: &[String], sep: &str) -> String {
    let mut out = String::new();
    for item in items {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str(sep);
        }
        out.push_str(trimmed);
    }
    out
}

fn push_len_prefixed(buf: &mut String, value: &str) {
    let _ = writeln!(buf, "{}:{value}", value.len());
}

fn push_len_prefixed_slice(buf: &mut String, items: &[String]) {
    let _ = writeln!(buf, "{}[", items.len());
    for item in items {
        push_len_prefixed(buf, item);
    }
    buf.push_str("]\n");
}

fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
}

fn is_entry_eligible_for_unit_vector(header: &WorldEntryHeader, rec: &CompiledEntryRecord) -> bool {
    !header.disabled
        && rec.audience == EntryAudience::Foreground
        && rec.role_kind != EntrySemanticRole::AssetComponent
        && rec.guarded_external_predicate.is_none()
        && rec.ir_version == WORLD_IR_VERSION
        && (header.content_sha256.is_empty() || rec.content_sha256 == header.content_sha256)
}

pub(super) fn is_unit_eligible_for_unit_vector(
    unit: &CompiledUnit,
    header: &WorldEntryHeader,
    rec: &CompiledEntryRecord,
) -> bool {
    is_entry_eligible_for_unit_vector(header, rec)
        && (header.content_sha256.is_empty() || unit.content_sha256 == header.content_sha256)
}

fn collect_unloaded_unit_keys(
    book_name: &str,
    indices: &[usize],
    desired_units: &[(i64, CompiledUnit, &WorldEntryHeader)],
    prefetched_entries: &HashMap<i64, WorldEntry>,
    fetched_entries: &HashMap<i64, WorldEntry>,
) -> Vec<(String, i64)> {
    let mut seen_uids = HashSet::<i64>::new();
    let mut keys = Vec::<(String, i64)>::new();
    for &idx in indices {
        let uid = desired_units[idx].1.uid;
        if !prefetched_entries.contains_key(&uid)
            && !fetched_entries.contains_key(&uid)
            && seen_uids.insert(uid)
        {
            keys.push((book_name.to_string(), uid));
        }
    }
    keys
}

fn push_unit_vector_degraded(
    diagnostics: &mut Vec<String>,
    book_name: &str,
    err: &ApplicationError,
) {
    let safe_err = sanitize_error_for_log(err);
    diagnostics.push(format!(
        "unit_vector_sync_degraded[{book_name}]: {safe_err}"
    ));
}

/// Polls a batch of non-`'static` futures concurrently to completion, preserving input order.
async fn join_all_ordered<F>(futures: Vec<F>) -> Vec<F::Output>
where
    F: Future,
    F::Output: Unpin,
{
    struct JoinAll<F: Future>
    where
        F::Output: Unpin,
    {
        items: Vec<Option<Pin<Box<F>>>>,
        outputs: Vec<Option<F::Output>>,
        remaining: usize,
    }

    impl<F: Future> Future for JoinAll<F>
    where
        F::Output: Unpin,
    {
        type Output = Vec<F::Output>;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let this = self.as_mut().get_mut();
            for idx in 0..this.items.len() {
                if let Some(fut) = this.items[idx].as_mut()
                    && let Poll::Ready(val) = fut.as_mut().poll(cx)
                {
                    this.items[idx] = None;
                    this.outputs[idx] = Some(val);
                    this.remaining -= 1;
                }
            }
            if this.remaining == 0 {
                let results = this
                    .outputs
                    .iter_mut()
                    .map(|slot| slot.take().expect("completed future output must exist"))
                    .collect();
                Poll::Ready(results)
            } else {
                Poll::Pending
            }
        }
    }

    let len = futures.len();
    JoinAll {
        items: futures.into_iter().map(|f| Some(Box::pin(f))).collect(),
        outputs: (0..len).map(|_| None).collect(),
        remaining: len,
    }
    .await
}

#[cfg(test)]
mod incremental_tests {
    use std::collections::{BTreeSet, HashMap, HashSet};
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use tokio::sync::Mutex;

    use super::{CompileBooksOptions, WorldCompilerService};
    use tt_contracts::byte_commit::CommitBegin;
    use tt_contracts::world_info::WorldInfoListItem;
    use tt_domain::errors::DomainError;
    use tt_domain::models::world_info::compiler::{
        CompiledBookGraphState, CompiledBookManifest, CompiledBookScopeView,
        CompiledDependencyEdge, CompiledEntityAlias, CompiledEntryBundle, CompiledEntryRecord,
        CompiledTriple, CompiledUnit, DEPENDENCY_CLOSURE_HIGH_CONFIDENCE,
        DEPENDENCY_UNCERTAIN_MIN_CONFIDENCE, DependencyPolarity, DependencyRelation,
        EdgeResolutionSource, EntrySemanticRole, MAX_CACHED_SCOPE_VIEWS_PER_BOOK,
        compute_scope_hash,
    };
    use tt_domain::models::world_info::distill::refresh_entry_derived_fields;
    use tt_domain::models::world_info::{WorldBookMeta, WorldEntry, WorldEntryL1Source};
    use tt_ports::repositories::world_compiler_repository::{
        BookManifestUpdate, CompiledUnitFtsHit, ScopedSemanticGraphCas, WorldCompilerRepository,
    };
    use tt_ports::repositories::world_info_repository::{
        WorldBookReplaceMode, WorldEntryFtsHit, WorldEntryHeader, WorldInfoRepository,
    };

    #[derive(Default)]
    struct CountingWorldInfoRepo {
        books: Mutex<HashMap<String, (WorldBookMeta, Vec<WorldEntry>)>>,
        list_entries_calls: AtomicUsize,
        list_entry_headers_calls: AtomicUsize,
        get_entries_by_keys_calls: AtomicUsize,
        get_entries_by_keys_total_keys: AtomicUsize,
    }

    impl CountingWorldInfoRepo {
        async fn put_book(&self, book_name: &str, revision: i64, entries: Vec<WorldEntry>) {
            let meta = WorldBookMeta {
                name: book_name.to_string(),
                display_name: book_name.to_string(),
                book_meta_raw: "{}".to_string(),
                entry_key_order: entries.iter().map(|e| e.entry_key.clone()).collect(),
                entry_count: entries.len(),
                constant_tokens: entries
                    .iter()
                    .filter(|e| e.constant && !e.disabled)
                    .map(|e| e.token_count)
                    .sum(),
                revision,
                updated_at_ms: 1_700_000_000_000,
            };
            self.books
                .lock()
                .await
                .insert(book_name.to_string(), (meta, entries));
        }

        fn reset_counts(&self) {
            self.list_entries_calls.store(0, Ordering::SeqCst);
            self.list_entry_headers_calls.store(0, Ordering::SeqCst);
            self.get_entries_by_keys_calls.store(0, Ordering::SeqCst);
            self.get_entries_by_keys_total_keys
                .store(0, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl WorldInfoRepository for CountingWorldInfoRepo {
        async fn read_world_info_json(&self, _: &str) -> Result<Option<Vec<u8>>, DomainError> {
            Ok(None)
        }
        async fn write_world_info_json(&self, _: &str, _: Vec<u8>) -> Result<(), DomainError> {
            Ok(())
        }
        async fn begin_commit(&self) -> Result<CommitBegin, DomainError> {
            unimplemented!()
        }
        async fn append_commit(&self, _: &str, _: u64, _: &[u8]) -> Result<u64, DomainError> {
            unimplemented!()
        }
        async fn finish_commit(&self, _: &str, _: u64) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn abort_commit(&self, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn delete_world_info(&self, name: &str) -> Result<(), DomainError> {
            self.books.lock().await.remove(name);
            Ok(())
        }
        async fn import_world_info(
            &self,
            _: &Path,
            _: &str,
            _: Option<&str>,
        ) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn list_world_names(&self) -> Result<Vec<String>, DomainError> {
            Ok(self.books.lock().await.keys().cloned().collect())
        }
        async fn list_world_info(&self) -> Result<Vec<WorldInfoListItem>, DomainError> {
            Ok(Vec::new())
        }
        async fn get_world_book_meta(
            &self,
            name: &str,
        ) -> Result<Option<WorldBookMeta>, DomainError> {
            Ok(self.books.lock().await.get(name).map(|(m, _)| m.clone()))
        }
        async fn list_world_books_meta(&self) -> Result<Vec<WorldBookMeta>, DomainError> {
            Ok(self
                .books
                .lock()
                .await
                .values()
                .map(|(m, _)| m.clone())
                .collect())
        }
        async fn list_entries(&self, book_name: &str) -> Result<Vec<WorldEntry>, DomainError> {
            self.list_entries_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self
                .books
                .lock()
                .await
                .get(book_name)
                .map(|(_, entries)| entries.clone())
                .unwrap_or_default())
        }
        async fn list_entries_for_books(
            &self,
            book_names: &[String],
        ) -> Result<Vec<WorldEntry>, DomainError> {
            let books = self.books.lock().await;
            let mut out = Vec::new();
            for name in book_names {
                if let Some((_, entries)) = books.get(name) {
                    out.extend(entries.iter().cloned());
                }
            }
            Ok(out)
        }
        async fn list_entry_headers_for_books(
            &self,
            book_names: &[String],
        ) -> Result<Vec<WorldEntryHeader>, DomainError> {
            self.list_entry_headers_calls.fetch_add(1, Ordering::SeqCst);
            let books = self.books.lock().await;
            let mut out = Vec::new();
            let mut seen = HashSet::<&str>::new();
            for name in book_names {
                if !name.is_empty()
                    && seen.insert(name.as_str())
                    && let Some((_, entries)) = books.get(name)
                {
                    out.extend(entries.iter().map(WorldEntryHeader::from_entry));
                }
            }
            Ok(out)
        }
        async fn get_entry(
            &self,
            book_name: &str,
            uid: i64,
        ) -> Result<Option<WorldEntry>, DomainError> {
            Ok(self
                .books
                .lock()
                .await
                .get(book_name)
                .and_then(|(_, entries)| entries.iter().find(|e| e.uid == uid).cloned()))
        }
        async fn get_entries_by_keys(
            &self,
            keys: &[(String, i64)],
        ) -> Result<Vec<WorldEntry>, DomainError> {
            self.get_entries_by_keys_calls
                .fetch_add(1, Ordering::SeqCst);
            self.get_entries_by_keys_total_keys
                .fetch_add(keys.len(), Ordering::SeqCst);
            let books = self.books.lock().await;
            let mut seen = HashSet::<(&str, i64)>::new();
            let mut out = Vec::new();
            for (book_name, uid) in keys {
                if !book_name.is_empty()
                    && seen.insert((book_name.as_str(), *uid))
                    && let Some((_, entries)) = books.get(book_name)
                    && let Some(entry) = entries.iter().find(|e| e.uid == *uid)
                {
                    out.push(entry.clone());
                }
            }
            Ok(out)
        }
        async fn upsert_entry(
            &self,
            _: &str,
            entry: WorldEntry,
        ) -> Result<WorldEntry, DomainError> {
            Ok(entry)
        }
        async fn upsert_entries_batch(
            &self,
            _: &str,
            entries: Vec<WorldEntry>,
        ) -> Result<Vec<WorldEntry>, DomainError> {
            Ok(entries)
        }
        async fn replace_book_entries(
            &self,
            book_name: &str,
            entries: Vec<WorldEntry>,
            _: WorldBookReplaceMode,
        ) -> Result<Vec<WorldEntry>, DomainError> {
            self.put_book(book_name, 1, entries.clone()).await;
            Ok(entries)
        }
        async fn delete_entries(&self, _: &str, _: &[i64]) -> Result<usize, DomainError> {
            Ok(0)
        }
        async fn update_entry_l1(
            &self,
            _: &str,
            _: i64,
            _: String,
            _: WorldEntryL1Source,
            _: String,
        ) -> Result<WorldEntry, DomainError> {
            unimplemented!()
        }
        async fn search_entries_fts(
            &self,
            _: &str,
            _: Option<&[String]>,
            _: bool,
            _: usize,
        ) -> Result<Vec<WorldEntryFtsHit>, DomainError> {
            Ok(Vec::new())
        }
        async fn export_world_info_png(
            &self,
            _: &str,
            _: Option<&[u8]>,
        ) -> Result<Vec<u8>, DomainError> {
            unimplemented!()
        }
    }

    #[derive(Default)]
    struct CountingMemoryCompilerRepo {
        entries: Mutex<HashMap<(String, i64), CompiledEntryRecord>>,
        units: Mutex<HashMap<String, CompiledUnit>>,
        triples: Mutex<Vec<CompiledTriple>>,
        manifests: Mutex<HashMap<String, CompiledBookManifest>>,
        entity_aliases: Mutex<Vec<CompiledEntityAlias>>,
        /// Stored as `(scope_hash, edge)` where `scope_hash == ""` denotes intra-book edges and
        /// non-empty `scope_hash` denotes mounted multi-scope cross-book edges.
        dependencies: Mutex<Vec<(String, CompiledDependencyEdge)>>,
        book_graph_states: Mutex<HashMap<String, CompiledBookGraphState>>,
        scope_views: Mutex<HashMap<(String, String), CompiledBookScopeView>>,
        scope_generation_seqs: Mutex<HashMap<String, i64>>,
        list_compiled_units_calls: AtomicUsize,
        publish_calls: AtomicUsize,
        alias_writes: AtomicUsize,
        intra_dep_writes: AtomicUsize,
        replace_scoped_calls: AtomicUsize,
        touch_scope_views_calls: AtomicUsize,
        invalidate_scope_views_calls: AtomicUsize,
    }

    impl CountingMemoryCompilerRepo {
        fn reset_counts(&self) {
            self.list_compiled_units_calls.store(0, Ordering::SeqCst);
            self.publish_calls.store(0, Ordering::SeqCst);
            self.alias_writes.store(0, Ordering::SeqCst);
            self.intra_dep_writes.store(0, Ordering::SeqCst);
            self.replace_scoped_calls.store(0, Ordering::SeqCst);
            self.touch_scope_views_calls.store(0, Ordering::SeqCst);
            self.invalidate_scope_views_calls.store(0, Ordering::SeqCst);
        }

        fn allocate_next_scope_gen_locked(
            seqs: &mut HashMap<String, i64>,
            scope_views: &HashMap<(String, String), CompiledBookScopeView>,
            book_name: &str,
            current_scope_gen: i64,
        ) -> i64 {
            let seq = seqs.get(book_name).copied().unwrap_or(0);
            let max_existing = scope_views
                .values()
                .filter(|v| v.book_name == book_name)
                .map(|v| v.graph_generation)
                .max()
                .unwrap_or(0);
            let next_gen = seq
                .max(max_existing)
                .max(current_scope_gen)
                .saturating_add(1);
            seqs.insert(book_name.to_string(), next_gen);
            next_gen
        }

        fn invalidate_graph_state_only_locked(
            graph_states: &mut HashMap<String, CompiledBookGraphState>,
            book_name: &str,
        ) {
            if let Some(state) = graph_states.get_mut(book_name) {
                state.graph_generation = state.graph_generation.saturating_add(1);
                state.graph_fingerprint.clear();
                state.vector_linked_model_profile.clear();
                state.completed_at_ms = 0;
            }
        }

        fn invalidate_graph_state_if_referencing_locked(
            graph_states: &mut HashMap<String, CompiledBookGraphState>,
            source_book: &str,
            target_book: &str,
        ) {
            let should_invalidate = graph_states.get(source_book).is_some_and(|state| {
                state.scope_books.is_empty() || state.scope_books.iter().any(|b| b == target_book)
            });
            if should_invalidate {
                Self::invalidate_graph_state_only_locked(graph_states, source_book);
            }
        }

        fn invalidate_specific_scope_view_locked(
            scope_views: &mut HashMap<(String, String), CompiledBookScopeView>,
            seqs: &mut HashMap<String, i64>,
            book_name: &str,
            scope_hash: &str,
        ) {
            let key = (book_name.to_string(), scope_hash.to_string());
            if let Some(current_gen) = scope_views.get(&key).map(|v| v.graph_generation) {
                let next_gen =
                    Self::allocate_next_scope_gen_locked(seqs, scope_views, book_name, current_gen);
                if let Some(view) = scope_views.get_mut(&key) {
                    view.graph_generation = next_gen;
                    view.graph_fingerprint.clear();
                    view.vector_linked_model_profile.clear();
                    view.completed_at_ms = 0;
                }
            }
        }

        fn invalidate_graph_state_and_views_locked(
            graph_states: &mut HashMap<String, CompiledBookGraphState>,
            scope_views: &mut HashMap<(String, String), CompiledBookScopeView>,
            seqs: &mut HashMap<String, i64>,
            book_name: &str,
        ) {
            Self::invalidate_graph_state_only_locked(graph_states, book_name);
            let mut keys: Vec<(String, String)> = scope_views
                .keys()
                .filter(|(b, _)| b == book_name)
                .cloned()
                .collect();
            keys.sort();
            for key in keys {
                Self::invalidate_specific_scope_view_locked(scope_views, seqs, &key.0, &key.1);
            }
        }

        fn enforce_scope_view_lru_locked(
            scope_views: &mut HashMap<(String, String), CompiledBookScopeView>,
            deps: &mut Vec<(String, CompiledDependencyEdge)>,
            book_name: &str,
            protected_scope_hash: &str,
        ) {
            let mut candidates: Vec<(i64, String)> = scope_views
                .values()
                .filter(|v| v.book_name == book_name)
                .map(|v| (v.last_used_at_ms, v.scope_hash.clone()))
                .collect();
            if candidates.len() <= MAX_CACHED_SCOPE_VIEWS_PER_BOOK {
                return;
            }
            let excess = candidates.len() - MAX_CACHED_SCOPE_VIEWS_PER_BOOK;
            candidates.retain(|(_, sh)| sh != protected_scope_hash);
            candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            for (_, evicted_hash) in candidates.into_iter().take(excess) {
                scope_views.remove(&(book_name.to_string(), evicted_hash.clone()));
                if !evicted_hash.is_empty() {
                    deps.retain(|(sh, d)| !(d.source_book == book_name && sh == &evicted_hash));
                }
            }
        }

        fn active_scope_hash_for_book_locked(
            graph_states: &HashMap<String, CompiledBookGraphState>,
            book_name: &str,
        ) -> Option<String> {
            let state = graph_states.get(book_name)?;
            let canonical = super::canonical_scope_books(book_name, &state.scope_books);
            let hash = compute_scope_hash(&canonical);
            (!hash.is_empty()).then_some(hash)
        }

        async fn replace_book_semantic_graph_core(
            &self,
            book_name: &str,
            _expected_book_revision: Option<i64>,
            expected_graph_generation: Option<i64>,
            aliases: Vec<CompiledEntityAlias>,
            dependencies: Vec<CompiledDependencyEdge>,
            graph_state: Option<CompiledBookGraphState>,
        ) -> Result<i64, DomainError> {
            if let Some(ref state) = graph_state
                && state.book_name != book_name
            {
                return Err(DomainError::InvalidData(format!(
                    "CompiledBookGraphState.book_name (`{}`) does not match target book `{book_name}`",
                    state.book_name
                )));
            }

            let mut graph_states = self.book_graph_states.lock().await;
            let mut scope_views = self.scope_views.lock().await;
            let mut seqs = self.scope_generation_seqs.lock().await;
            let current_gen = graph_states
                .get(book_name)
                .map_or(0, |s| s.graph_generation);
            if let Some(expected_gen) = expected_graph_generation
                && current_gen != expected_gen
            {
                return Err(DomainError::Conflict(format!(
                    "world_ir_book_graph_state generation conflict for '{book_name}': expected {expected_gen}, current {current_gen}"
                )));
            }
            let next_gen = current_gen.saturating_add(1);

            let mut stored_aliases = self.entity_aliases.lock().await;
            stored_aliases.retain(|a| a.book_name != book_name);
            stored_aliases.extend(super::deduplicate_and_sort_aliases(aliases));
            self.alias_writes.fetch_add(1, Ordering::SeqCst);

            let (intra, cross) = super::split_book_edges_intra_cross(book_name, dependencies);
            let mut stored_deps = self.dependencies.lock().await;
            self.intra_dep_writes.fetch_add(1, Ordering::SeqCst);

            if let Some(mut state) = graph_state {
                let canonical_scope = super::canonical_scope_books(book_name, &state.scope_books);
                let scope_hash = compute_scope_hash(&canonical_scope);
                stored_deps.retain(|(sh, d)| {
                    !(d.source_book == book_name && (sh.is_empty() || sh == &scope_hash))
                });
                for edge in intra {
                    stored_deps.push((String::new(), edge));
                }
                for edge in cross {
                    stored_deps.push((scope_hash.clone(), edge));
                }

                state.graph_generation = next_gen;
                state.scope_books = canonical_scope.clone();
                let view_key = (book_name.to_string(), scope_hash.clone());
                let current_scope_gen =
                    scope_views.get(&view_key).map_or(0, |v| v.graph_generation);
                let next_scope_gen = Self::allocate_next_scope_gen_locked(
                    &mut seqs,
                    &scope_views,
                    book_name,
                    current_scope_gen,
                );
                let last_used_at_ms = state.completed_at_ms.max(super::now_epoch_ms());
                scope_views.insert(
                    view_key,
                    CompiledBookScopeView {
                        book_name: book_name.to_string(),
                        scope_hash: scope_hash.clone(),
                        book_revision: state.book_revision,
                        graph_generation: next_scope_gen,
                        graph_fingerprint: state.graph_fingerprint.clone(),
                        scope_books: canonical_scope,
                        vector_linked_model_profile: state.vector_linked_model_profile.clone(),
                        completed_at_ms: state.completed_at_ms,
                        last_used_at_ms,
                    },
                );
                graph_states.insert(book_name.to_string(), state);
                Self::enforce_scope_view_lru_locked(
                    &mut scope_views,
                    &mut stored_deps,
                    book_name,
                    &scope_hash,
                );
            } else {
                stored_deps.retain(|(_, d)| d.source_book != book_name);
                for edge in intra {
                    stored_deps.push((String::new(), edge));
                }
                if !cross.is_empty() {
                    let mut inferred = vec![book_name.to_string()];
                    inferred.extend(cross.iter().map(|e| e.target_book.clone()));
                    let sh = compute_scope_hash(&inferred);
                    for edge in cross {
                        stored_deps.push((sh.clone(), edge));
                    }
                }
                Self::invalidate_graph_state_and_views_locked(
                    &mut graph_states,
                    &mut scope_views,
                    &mut seqs,
                    book_name,
                );
            }
            Ok(next_gen)
        }
    }

    #[async_trait]
    impl WorldCompilerRepository for CountingMemoryCompilerRepo {
        async fn list_compiled_entries(
            &self,
            book_names: &[String],
        ) -> Result<Vec<CompiledEntryRecord>, DomainError> {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            let entries = self.entries.lock().await;
            Ok(entries
                .values()
                .filter(|rec| allowed.contains(rec.book_name.as_str()))
                .cloned()
                .collect())
        }
        async fn list_compiled_units(
            &self,
            book_names: &[String],
        ) -> Result<Vec<CompiledUnit>, DomainError> {
            self.list_compiled_units_calls
                .fetch_add(1, Ordering::SeqCst);
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            let units = self.units.lock().await;
            let mut out: Vec<CompiledUnit> = units
                .values()
                .filter(|u| allowed.contains(u.book_name.as_str()))
                .cloned()
                .collect();
            out.sort_by(|a, b| a.unit_id.cmp(&b.unit_id));
            Ok(out)
        }
        async fn get_compiled_unit(
            &self,
            unit_id: &str,
        ) -> Result<Option<CompiledUnit>, DomainError> {
            Ok(self.units.lock().await.get(unit_id).cloned())
        }
        async fn list_compiled_triples(
            &self,
            book_names: &[String],
        ) -> Result<Vec<CompiledTriple>, DomainError> {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            let triples = self.triples.lock().await;
            Ok(triples
                .iter()
                .filter(|t| allowed.contains(t.book_name.as_str()))
                .cloned()
                .collect())
        }
        async fn list_book_manifests(
            &self,
            book_names: &[String],
        ) -> Result<Vec<CompiledBookManifest>, DomainError> {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            let manifests = self.manifests.lock().await;
            Ok(manifests
                .values()
                .filter(|m| allowed.contains(m.book_name.as_str()))
                .cloned()
                .collect())
        }
        async fn upsert_compiled_entry_bundle(
            &self,
            bundle: CompiledEntryBundle,
        ) -> Result<(), DomainError> {
            self.upsert_compiled_book_bundles(vec![bundle], None).await
        }
        async fn upsert_compiled_book_bundles(
            &self,
            bundles: Vec<CompiledEntryBundle>,
            manifest: Option<CompiledBookManifest>,
        ) -> Result<(), DomainError> {
            let mut entries = self.entries.lock().await;
            let mut units = self.units.lock().await;
            let mut triples = self.triples.lock().await;
            let mut graph_states = self.book_graph_states.lock().await;
            let mut scope_views = self.scope_views.lock().await;
            let mut seqs = self.scope_generation_seqs.lock().await;
            let mut invalidated_books = BTreeSet::<String>::new();
            for bundle in bundles {
                let book = bundle.entry.book_name.clone();
                let uid = bundle.entry.uid;
                invalidated_books.insert(book.clone());
                entries.insert((book.clone(), uid), bundle.entry);
                units.retain(|_, u| !(u.book_name == book && u.uid == uid));
                for unit in bundle.units {
                    units.insert(unit.unit_id.clone(), unit);
                }
                triples.retain(|t| !(t.book_name == book && t.uid == uid));
                triples.extend(bundle.triples);
            }
            for book in invalidated_books {
                Self::invalidate_graph_state_and_views_locked(
                    &mut graph_states,
                    &mut scope_views,
                    &mut seqs,
                    &book,
                );
            }
            drop(seqs);
            drop(scope_views);
            drop(graph_states);
            if let Some(m) = manifest {
                self.manifests.lock().await.insert(m.book_name.clone(), m);
            }
            Ok(())
        }
        async fn prune_stale_book_ir(
            &self,
            book_name: &str,
            live_entries: &[(i64, String)],
        ) -> Result<usize, DomainError> {
            let live: HashMap<i64, &str> = live_entries
                .iter()
                .map(|(uid, sha)| (*uid, sha.as_str()))
                .collect();
            let live_uids: HashSet<i64> = live_entries.iter().map(|(uid, _)| *uid).collect();
            let mut entries = self.entries.lock().await;
            let mut units = self.units.lock().await;
            let mut triples = self.triples.lock().await;
            let mut aliases = self.entity_aliases.lock().await;
            let mut deps = self.dependencies.lock().await;
            let mut graph_states = self.book_graph_states.lock().await;
            let mut scope_views = self.scope_views.lock().await;
            let mut seqs = self.scope_generation_seqs.lock().await;
            let stale_uids: HashSet<i64> = entries
                .iter()
                .filter_map(|((b, uid), rec)| {
                    if b != book_name {
                        return None;
                    }
                    let keep = live
                        .get(uid)
                        .is_some_and(|sha| *sha == rec.content_sha256.as_str());
                    (!keep).then_some(*uid)
                })
                .collect();
            for uid in &stale_uids {
                entries.remove(&(book_name.to_string(), *uid));
            }
            let prev_units = units.len();
            let prev_triples = triples.len();
            let prev_aliases = aliases.len();
            let prev_deps = deps.len();
            units.retain(|_, u| !(u.book_name == book_name && stale_uids.contains(&u.uid)));
            triples.retain(|t| !(t.book_name == book_name && stale_uids.contains(&t.uid)));
            aliases.retain(|a| {
                !(a.book_name == book_name
                    && (stale_uids.contains(&a.uid)
                        || !entries.contains_key(&(a.book_name.clone(), a.uid))))
            });
            let mut inbound_sources = BTreeSet::<String>::new();
            let mut inbound_views = BTreeSet::<(String, String)>::new();
            for (sh, d) in deps.iter() {
                if d.target_book == book_name
                    && !live_uids.contains(&d.target_uid)
                    && d.source_book != book_name
                {
                    inbound_sources.insert(d.source_book.clone());
                    if !sh.is_empty() {
                        inbound_views.insert((d.source_book.clone(), sh.clone()));
                    }
                }
            }
            for source_book in inbound_sources {
                Self::invalidate_graph_state_if_referencing_locked(
                    &mut graph_states,
                    &source_book,
                    book_name,
                );
            }
            for (source_book, sh) in inbound_views {
                Self::invalidate_specific_scope_view_locked(
                    &mut scope_views,
                    &mut seqs,
                    &source_book,
                    &sh,
                );
            }
            deps.retain(|(_, d)| {
                let stale_source = d.source_book == book_name
                    && (stale_uids.contains(&d.source_uid)
                        || !entries.contains_key(&(d.source_book.clone(), d.source_uid)));
                let deleted_target =
                    d.target_book == book_name && !live_uids.contains(&d.target_uid);
                !stale_source && !deleted_target
            });
            if !stale_uids.is_empty()
                || units.len() != prev_units
                || triples.len() != prev_triples
                || aliases.len() != prev_aliases
                || deps.len() != prev_deps
            {
                Self::invalidate_graph_state_and_views_locked(
                    &mut graph_states,
                    &mut scope_views,
                    &mut seqs,
                    book_name,
                );
            }
            Ok(stale_uids.len())
        }
        async fn publish_compiled_book_snapshot(
            &self,
            book_name: &str,
            expected_book_revision: Option<i64>,
            live_entries: &[(i64, String)],
            bundles: Vec<CompiledEntryBundle>,
            manifest: BookManifestUpdate,
        ) -> Result<usize, DomainError> {
            self.publish_calls.fetch_add(1, Ordering::SeqCst);
            let live: HashMap<i64, &str> = live_entries
                .iter()
                .map(|(uid, sha)| (*uid, sha.as_str()))
                .collect();
            let live_uids: HashSet<i64> = live_entries.iter().map(|(uid, _)| *uid).collect();
            let mut entries = self.entries.lock().await;
            let mut units = self.units.lock().await;
            let mut triples = self.triples.lock().await;
            let mut manifests = self.manifests.lock().await;
            let mut aliases = self.entity_aliases.lock().await;
            let mut deps = self.dependencies.lock().await;
            let mut graph_states = self.book_graph_states.lock().await;
            let mut scope_views = self.scope_views.lock().await;
            let mut seqs = self.scope_generation_seqs.lock().await;

            let stale_uids: HashSet<i64> = entries
                .iter()
                .filter_map(|((b, uid), rec)| {
                    if b != book_name {
                        return None;
                    }
                    let keep = live
                        .get(uid)
                        .is_some_and(|sha| *sha == rec.content_sha256.as_str());
                    (!keep).then_some(*uid)
                })
                .collect();
            for uid in &stale_uids {
                entries.remove(&(book_name.to_string(), *uid));
            }
            let prev_units = units.len();
            let prev_triples = triples.len();
            let prev_aliases = aliases.len();
            let prev_deps = deps.len();
            units.retain(|_, u| !(u.book_name == book_name && stale_uids.contains(&u.uid)));
            triples.retain(|t| !(t.book_name == book_name && stale_uids.contains(&t.uid)));
            aliases.retain(|a| {
                !(a.book_name == book_name
                    && (stale_uids.contains(&a.uid)
                        || !entries.contains_key(&(a.book_name.clone(), a.uid))))
            });
            let mut inbound_sources = BTreeSet::<String>::new();
            let mut inbound_views = BTreeSet::<(String, String)>::new();
            for (sh, d) in deps.iter() {
                if d.target_book == book_name
                    && !live_uids.contains(&d.target_uid)
                    && d.source_book != book_name
                {
                    inbound_sources.insert(d.source_book.clone());
                    if !sh.is_empty() {
                        inbound_views.insert((d.source_book.clone(), sh.clone()));
                    }
                }
            }
            for source_book in inbound_sources {
                Self::invalidate_graph_state_if_referencing_locked(
                    &mut graph_states,
                    &source_book,
                    book_name,
                );
            }
            for (source_book, sh) in inbound_views {
                Self::invalidate_specific_scope_view_locked(
                    &mut scope_views,
                    &mut seqs,
                    &source_book,
                    &sh,
                );
            }
            deps.retain(|(_, d)| {
                let stale_source = d.source_book == book_name
                    && (stale_uids.contains(&d.source_uid)
                        || !entries.contains_key(&(d.source_book.clone(), d.source_uid)));
                let deleted_target =
                    d.target_book == book_name && !live_uids.contains(&d.target_uid);
                !stale_source && !deleted_target
            });
            let mutated_self = !stale_uids.is_empty()
                || units.len() != prev_units
                || triples.len() != prev_triples
                || aliases.len() != prev_aliases
                || deps.len() != prev_deps;

            let has_bundles = !bundles.is_empty();
            for bundle in bundles {
                let book = bundle.entry.book_name.clone();
                let uid = bundle.entry.uid;
                entries.insert((book.clone(), uid), bundle.entry);
                units.retain(|_, u| !(u.book_name == book && u.uid == uid));
                for unit in bundle.units {
                    units.insert(unit.unit_id.clone(), unit);
                }
                triples.retain(|t| !(t.book_name == book && t.uid == uid));
                triples.extend(bundle.triples);
            }

            let is_delete_manifest = matches!(manifest, BookManifestUpdate::Delete);
            match manifest {
                BookManifestUpdate::Upsert(m) => {
                    manifests.insert(m.book_name.clone(), m);
                }
                BookManifestUpdate::Delete => {
                    manifests.remove(book_name);
                }
                BookManifestUpdate::Keep => {
                    if expected_book_revision.is_none() {
                        manifests.remove(book_name);
                    }
                }
            }

            if mutated_self || has_bundles || is_delete_manifest || expected_book_revision.is_none()
            {
                Self::invalidate_graph_state_and_views_locked(
                    &mut graph_states,
                    &mut scope_views,
                    &mut seqs,
                    book_name,
                );
            }
            Ok(stale_uids.len())
        }
        async fn delete_book_ir(&self, book_name: &str) -> Result<(), DomainError> {
            self.entries.lock().await.retain(|(b, _), _| b != book_name);
            self.units
                .lock()
                .await
                .retain(|_, u| u.book_name != book_name);
            self.triples
                .lock()
                .await
                .retain(|t| t.book_name != book_name);
            self.entity_aliases
                .lock()
                .await
                .retain(|a| a.book_name != book_name);
            let mut deps = self.dependencies.lock().await;
            let mut graph_states = self.book_graph_states.lock().await;
            let mut scope_views = self.scope_views.lock().await;
            let mut seqs = self.scope_generation_seqs.lock().await;
            let mut inbound_sources = BTreeSet::<String>::new();
            let mut inbound_views = BTreeSet::<(String, String)>::new();
            for (sh, d) in deps.iter() {
                if d.target_book == book_name && d.source_book != book_name {
                    inbound_sources.insert(d.source_book.clone());
                    if !sh.is_empty() {
                        inbound_views.insert((d.source_book.clone(), sh.clone()));
                    }
                }
            }
            for ((b, sh), view) in scope_views.iter() {
                if b != book_name && view.scope_books.iter().any(|s| s == book_name) {
                    inbound_views.insert((b.clone(), sh.clone()));
                }
            }
            for source_book in inbound_sources {
                Self::invalidate_graph_state_if_referencing_locked(
                    &mut graph_states,
                    &source_book,
                    book_name,
                );
            }
            for (source_book, sh) in inbound_views {
                Self::invalidate_specific_scope_view_locked(
                    &mut scope_views,
                    &mut seqs,
                    &source_book,
                    &sh,
                );
            }
            deps.retain(|(_, d)| d.source_book != book_name && d.target_book != book_name);
            graph_states.remove(book_name);
            scope_views.retain(|(b, _), _| b != book_name);
            seqs.remove(book_name);
            drop(seqs);
            drop(scope_views);
            drop(graph_states);
            drop(deps);
            self.manifests.lock().await.remove(book_name);
            Ok(())
        }
        async fn search_units_fts(
            &self,
            _: &str,
            _: &[String],
            _: usize,
        ) -> Result<Vec<CompiledUnitFtsHit>, DomainError> {
            Ok(Vec::new())
        }
        async fn replace_book_semantic_graph(
            &self,
            book_name: &str,
            expected_book_revision: Option<i64>,
            aliases: Vec<CompiledEntityAlias>,
            dependencies: Vec<CompiledDependencyEdge>,
        ) -> Result<(), DomainError> {
            self.replace_book_semantic_graph_core(
                book_name,
                expected_book_revision,
                None,
                aliases,
                dependencies,
                None,
            )
            .await?;
            Ok(())
        }
        async fn replace_book_semantic_graph_with_state(
            &self,
            book_name: &str,
            expected_book_revision: Option<i64>,
            expected_graph_generation: Option<i64>,
            aliases: Vec<CompiledEntityAlias>,
            dependencies: Vec<CompiledDependencyEdge>,
            graph_state: CompiledBookGraphState,
        ) -> Result<i64, DomainError> {
            self.replace_book_semantic_graph_core(
                book_name,
                expected_book_revision,
                expected_graph_generation,
                aliases,
                dependencies,
                Some(graph_state),
            )
            .await
        }
        async fn list_book_graph_states(
            &self,
            book_names: &[String],
        ) -> Result<Vec<CompiledBookGraphState>, DomainError> {
            let allowed: HashSet<&str> = book_names
                .iter()
                .map(String::as_str)
                .filter(|b| !b.is_empty())
                .collect();
            let states = self.book_graph_states.lock().await;
            let mut out: Vec<CompiledBookGraphState> = states
                .values()
                .filter(|s| allowed.contains(s.book_name.as_str()))
                .cloned()
                .collect();
            out.sort_by(|a, b| a.book_name.cmp(&b.book_name));
            Ok(out)
        }
        async fn list_books_with_graph_scope_referencing(
            &self,
            referenced_books: &[String],
        ) -> Result<Vec<String>, DomainError> {
            let referenced_set: HashSet<&str> = referenced_books
                .iter()
                .map(String::as_str)
                .filter(|b| !b.is_empty())
                .collect();
            if referenced_set.is_empty() {
                return Ok(Vec::new());
            }
            let states = self.book_graph_states.lock().await;
            let views = self.scope_views.lock().await;
            let mut matched = BTreeSet::<String>::new();
            for state in states.values() {
                if state.book_name.is_empty() || referenced_set.contains(state.book_name.as_str()) {
                    continue;
                }
                if state
                    .scope_books
                    .iter()
                    .any(|b| referenced_set.contains(b.as_str()))
                {
                    matched.insert(state.book_name.clone());
                }
            }
            for view in views.values() {
                if view.book_name.is_empty() || referenced_set.contains(view.book_name.as_str()) {
                    continue;
                }
                if view
                    .scope_books
                    .iter()
                    .any(|b| referenced_set.contains(b.as_str()))
                {
                    matched.insert(view.book_name.clone());
                }
            }
            Ok(matched.into_iter().collect())
        }
        async fn list_compiled_dependencies_for_targets(
            &self,
            target_books: &[String],
        ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
            let allowed: HashSet<&str> = target_books
                .iter()
                .map(String::as_str)
                .filter(|b| !b.is_empty())
                .collect();
            if allowed.is_empty() {
                return Ok(Vec::new());
            }
            let mut out: Vec<CompiledDependencyEdge> = self
                .dependencies
                .lock()
                .await
                .iter()
                .filter(|(_, d)| allowed.contains(d.target_book.as_str()))
                .map(|(_, d)| d.clone())
                .collect();
            out.sort_by(|a, b| {
                a.source_book
                    .cmp(&b.source_book)
                    .then_with(|| a.source_uid.cmp(&b.source_uid))
                    .then_with(|| b.confidence.total_cmp(&a.confidence))
                    .then_with(|| b.activation_confidence.total_cmp(&a.activation_confidence))
                    .then_with(|| a.target_book.cmp(&b.target_book))
                    .then_with(|| a.target_uid.cmp(&b.target_uid))
                    .then_with(|| a.target_unit_id.cmp(&b.target_unit_id))
                    .then_with(|| a.source_unit_id.cmp(&b.source_unit_id))
                    .then_with(|| a.relation.as_str().cmp(b.relation.as_str()))
            });
            Ok(out)
        }
        async fn list_compiled_entity_aliases(
            &self,
            book_names: &[String],
        ) -> Result<Vec<CompiledEntityAlias>, DomainError> {
            let allowed: HashSet<&str> = book_names
                .iter()
                .map(String::as_str)
                .filter(|b| !b.is_empty())
                .collect();
            let mut out: Vec<CompiledEntityAlias> = self
                .entity_aliases
                .lock()
                .await
                .iter()
                .filter(|a| allowed.contains(a.book_name.as_str()))
                .cloned()
                .collect();
            out.sort_by(|a, b| {
                a.book_name
                    .cmp(&b.book_name)
                    .then_with(|| a.uid.cmp(&b.uid))
                    .then_with(|| a.unit_id.cmp(&b.unit_id))
                    .then_with(|| a.alias_norm.cmp(&b.alias_norm))
            });
            Ok(out)
        }
        async fn list_compiled_dependencies(
            &self,
            book_names: &[String],
        ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
            let allowed: HashSet<&str> = book_names
                .iter()
                .map(String::as_str)
                .filter(|b| !b.is_empty())
                .collect();
            let states = self.book_graph_states.lock().await;
            let active_hashes: HashMap<&str, Option<String>> = allowed
                .iter()
                .map(|&book| (book, Self::active_scope_hash_for_book_locked(&states, book)))
                .collect();
            let mut out: Vec<CompiledDependencyEdge> = self
                .dependencies
                .lock()
                .await
                .iter()
                .filter(|(sh, d)| {
                    let Some(active) = active_hashes.get(d.source_book.as_str()) else {
                        return false;
                    };
                    match active {
                        Some(active_hash) => sh.is_empty() || sh == active_hash,
                        None => true,
                    }
                })
                .map(|(_, d)| d.clone())
                .collect();
            out.sort_by(|a, b| {
                a.source_book
                    .cmp(&b.source_book)
                    .then_with(|| a.source_uid.cmp(&b.source_uid))
                    .then_with(|| b.confidence.total_cmp(&a.confidence))
                    .then_with(|| b.activation_confidence.total_cmp(&a.activation_confidence))
                    .then_with(|| a.target_book.cmp(&b.target_book))
                    .then_with(|| a.target_uid.cmp(&b.target_uid))
                    .then_with(|| a.target_unit_id.cmp(&b.target_unit_id))
            });
            Ok(out)
        }
        async fn list_compiled_dependencies_for_sources(
            &self,
            source_keys: &[(String, i64)],
            limit: usize,
        ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
            self.list_compiled_dependencies_for_sources_in_scope(source_keys, None, "", limit)
                .await
        }
        async fn replace_book_scoped_semantic_graph(
            &self,
            book_name: &str,
            cas: &ScopedSemanticGraphCas,
            aliases: Option<Vec<CompiledEntityAlias>>,
            intra_dependencies: Option<Vec<CompiledDependencyEdge>>,
            cross_dependencies: Vec<CompiledDependencyEdge>,
            mut scope_view: CompiledBookScopeView,
            book_graph_state: Option<CompiledBookGraphState>,
        ) -> Result<i64, DomainError> {
            self.replace_scoped_calls.fetch_add(1, Ordering::SeqCst);
            if book_name.trim().is_empty() {
                return Err(DomainError::InvalidData(
                    "replace_book_scoped_semantic_graph book_name must not be empty".to_string(),
                ));
            }
            if scope_view.book_name != book_name {
                return Err(DomainError::InvalidData(format!(
                    "CompiledBookScopeView.book_name (`{}`) does not match target book `{book_name}`",
                    scope_view.book_name
                )));
            }
            let canonical_scope = super::canonical_scope_books(book_name, &scope_view.scope_books);
            let expected_hash = compute_scope_hash(&canonical_scope);
            if scope_view.scope_hash.is_empty() || scope_view.scope_hash != expected_hash {
                return Err(DomainError::InvalidData(format!(
                    "CompiledBookScopeView.scope_hash (`{}`) does not match canonical hash (`{expected_hash}`)",
                    scope_view.scope_hash
                )));
            }
            if let Some(ref gs) = book_graph_state
                && gs.book_name != book_name
            {
                return Err(DomainError::InvalidData(format!(
                    "CompiledBookGraphState.book_name (`{}`) does not match target book `{book_name}`",
                    gs.book_name
                )));
            }
            let mutates_shared_graph =
                aliases.is_some() || intra_dependencies.is_some() || book_graph_state.is_some();
            if mutates_shared_graph && cas.expected_book_graph_generation.is_none() {
                return Err(DomainError::InvalidData(
                    "expected_book_graph_generation is required when mutating shared aliases, intra-book edges, or book_graph_state".to_string(),
                ));
            }
            if cas
                .expected_sibling_revisions
                .iter()
                .any(|(sib, _)| sib.trim().is_empty())
            {
                return Err(DomainError::InvalidData(
                    "expected_sibling_revisions contains empty sibling book name".to_string(),
                ));
            }
            if let Some(ref intra) = intra_dependencies
                && intra
                    .iter()
                    .any(|e| e.source_book != book_name || e.target_book != book_name)
            {
                return Err(DomainError::InvalidData(
                    "intra_dependencies must have source_book == target_book == book_name"
                        .to_string(),
                ));
            }
            if cross_dependencies
                .iter()
                .any(|e| e.source_book != book_name || e.target_book == book_name)
            {
                return Err(DomainError::InvalidData(
                    "cross_dependencies must have source_book == book_name && target_book != book_name"
                        .to_string(),
                ));
            }

            let mut graph_states = self.book_graph_states.lock().await;
            let mut scope_views = self.scope_views.lock().await;
            let mut seqs = self.scope_generation_seqs.lock().await;
            let view_key = (book_name.to_string(), scope_view.scope_hash.clone());
            let current_scope_gen = scope_views.get(&view_key).map_or(0, |v| v.graph_generation);
            if let Some(expected_gen) = cas.expected_scope_generation
                && current_scope_gen != expected_gen
            {
                return Err(DomainError::Conflict(format!(
                    "world_ir_book_scope_views generation conflict for ('{book_name}', '{}'): expected {expected_gen}, current {current_scope_gen}",
                    scope_view.scope_hash
                )));
            }
            let current_book_gen = graph_states
                .get(book_name)
                .map_or(0, |s| s.graph_generation);
            if let Some(expected_book_gen) = cas.expected_book_graph_generation
                && current_book_gen != expected_book_gen
            {
                return Err(DomainError::Conflict(format!(
                    "world_ir_book_graph_state generation conflict for '{book_name}': expected {expected_book_gen}, current {current_book_gen}"
                )));
            }
            if book_graph_state.is_some()
                && let Some(ref exp_active_scope) = cas.expected_active_scope_books
            {
                let expected_canonical = if exp_active_scope.iter().any(|n| !n.trim().is_empty()) {
                    super::canonical_scope_books(book_name, exp_active_scope)
                } else {
                    Vec::new()
                };
                let current_canonical = graph_states
                    .get(book_name)
                    .map(|s| {
                        if s.scope_books.iter().any(|n| !n.trim().is_empty()) {
                            super::canonical_scope_books(book_name, &s.scope_books)
                        } else {
                            Vec::new()
                        }
                    })
                    .unwrap_or_default();
                if current_canonical != expected_canonical {
                    return Err(DomainError::Conflict(format!(
                        "world_ir_book_graph_state active scope_books conflict for '{book_name}': expected {expected_canonical:?}, current {current_canonical:?}"
                    )));
                }
            }

            let next_scope_gen = Self::allocate_next_scope_gen_locked(
                &mut seqs,
                &scope_views,
                book_name,
                current_scope_gen,
            );

            if let Some(alias_rows) = aliases {
                let mut stored_aliases = self.entity_aliases.lock().await;
                stored_aliases.retain(|a| a.book_name != book_name);
                stored_aliases.extend(super::deduplicate_and_sort_aliases(alias_rows));
                self.alias_writes.fetch_add(1, Ordering::SeqCst);
            }

            let mut stored_deps = self.dependencies.lock().await;
            if let Some(intra_rows) = intra_dependencies {
                stored_deps.retain(|(sh, d)| !(d.source_book == book_name && sh.is_empty()));
                for edge in super::deduplicate_and_sort_edges(intra_rows) {
                    stored_deps.push((String::new(), edge));
                }
                self.intra_dep_writes.fetch_add(1, Ordering::SeqCst);
            }
            stored_deps
                .retain(|(sh, d)| !(d.source_book == book_name && sh == &scope_view.scope_hash));
            for edge in super::deduplicate_and_sort_edges(cross_dependencies) {
                stored_deps.push((scope_view.scope_hash.clone(), edge));
            }

            let protected_hash = scope_view.scope_hash.clone();
            scope_view.graph_generation = next_scope_gen;
            scope_view.scope_books = canonical_scope;
            scope_view.last_used_at_ms = scope_view.last_used_at_ms.max(super::now_epoch_ms());
            scope_views.insert(view_key, scope_view);

            if mutates_shared_graph {
                let next_book_gen = current_book_gen.saturating_add(1);
                if let Some(mut gs) = book_graph_state {
                    gs.graph_generation = next_book_gen;
                    gs.scope_books = super::canonical_scope_books(book_name, &gs.scope_books);
                    graph_states.insert(book_name.to_string(), gs);
                } else if let Some(existing) = graph_states.get_mut(book_name) {
                    existing.graph_generation = next_book_gen;
                }
            }

            Self::enforce_scope_view_lru_locked(
                &mut scope_views,
                &mut stored_deps,
                book_name,
                &protected_hash,
            );

            Ok(next_scope_gen)
        }
        async fn list_book_scope_views(
            &self,
            book_names: &[String],
            scope_hash: &str,
        ) -> Result<Vec<CompiledBookScopeView>, DomainError> {
            if scope_hash.is_empty() {
                return Ok(Vec::new());
            }
            let allowed: HashSet<&str> = book_names
                .iter()
                .map(String::as_str)
                .filter(|b| !b.is_empty())
                .collect();
            let views = self.scope_views.lock().await;
            let mut out: Vec<CompiledBookScopeView> = views
                .values()
                .filter(|v| allowed.contains(v.book_name.as_str()) && v.scope_hash == scope_hash)
                .cloned()
                .collect();
            out.sort_by(|a, b| a.book_name.cmp(&b.book_name));
            Ok(out)
        }
        async fn list_all_book_scope_views_referencing(
            &self,
            referenced_books: &[String],
        ) -> Result<Vec<CompiledBookScopeView>, DomainError> {
            let referenced_set: HashSet<&str> = referenced_books
                .iter()
                .map(String::as_str)
                .filter(|b| !b.is_empty())
                .collect();
            if referenced_set.is_empty() {
                return Ok(Vec::new());
            }
            let views = self.scope_views.lock().await;
            let mut out: Vec<CompiledBookScopeView> = views
                .values()
                .filter(|v| {
                    !v.book_name.is_empty()
                        && !referenced_set.contains(v.book_name.as_str())
                        && v.scope_books
                            .iter()
                            .any(|s| referenced_set.contains(s.as_str()))
                })
                .cloned()
                .collect();
            out.sort_by(|a, b| {
                a.book_name
                    .cmp(&b.book_name)
                    .then_with(|| a.scope_hash.cmp(&b.scope_hash))
            });
            Ok(out)
        }
        async fn invalidate_book_scope_views_referencing(
            &self,
            referenced_books: &[String],
        ) -> Result<usize, DomainError> {
            self.invalidate_scope_views_calls
                .fetch_add(1, Ordering::SeqCst);
            let referenced_set: HashSet<&str> = referenced_books
                .iter()
                .map(String::as_str)
                .filter(|b| !b.is_empty())
                .collect();
            if referenced_set.is_empty() {
                return Ok(0);
            }
            let mut views = self.scope_views.lock().await;
            let mut seqs = self.scope_generation_seqs.lock().await;
            let mut matching_keys: Vec<(String, String)> = views
                .iter()
                .filter(|(_, view)| {
                    !view.book_name.is_empty()
                        && !referenced_set.contains(view.book_name.as_str())
                        && view
                            .scope_books
                            .iter()
                            .any(|s| referenced_set.contains(s.as_str()))
                })
                .map(|(k, _)| k.clone())
                .collect();
            matching_keys.sort();
            let updated = matching_keys.len();
            for (book, sh) in matching_keys {
                Self::invalidate_specific_scope_view_locked(&mut views, &mut seqs, &book, &sh);
            }
            Ok(updated)
        }
        async fn touch_book_scope_views(
            &self,
            book_names: &[String],
            scope_hash: &str,
            now_ms: i64,
        ) -> Result<(), DomainError> {
            if scope_hash.is_empty() || book_names.is_empty() {
                return Ok(());
            }
            self.touch_scope_views_calls.fetch_add(1, Ordering::SeqCst);
            let mut views = self.scope_views.lock().await;
            for book in book_names {
                if let Some(view) = views.get_mut(&(book.clone(), scope_hash.to_string())) {
                    view.last_used_at_ms = view.last_used_at_ms.max(now_ms);
                }
            }
            Ok(())
        }
        async fn list_compiled_dependencies_in_scope(
            &self,
            book_names: &[String],
            scope_hash: &str,
        ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
            let allowed: HashSet<&str> = book_names
                .iter()
                .map(String::as_str)
                .filter(|b| !b.is_empty())
                .collect();
            let mut out: Vec<CompiledDependencyEdge> = self
                .dependencies
                .lock()
                .await
                .iter()
                .filter(|(sh, d)| {
                    allowed.contains(d.source_book.as_str())
                        && (sh.is_empty() || (!scope_hash.is_empty() && sh == scope_hash))
                })
                .map(|(_, d)| d.clone())
                .collect();
            out.sort_by(|a, b| {
                a.source_book
                    .cmp(&b.source_book)
                    .then_with(|| a.source_uid.cmp(&b.source_uid))
                    .then_with(|| b.confidence.total_cmp(&a.confidence))
                    .then_with(|| b.activation_confidence.total_cmp(&a.activation_confidence))
                    .then_with(|| a.target_book.cmp(&b.target_book))
                    .then_with(|| a.target_uid.cmp(&b.target_uid))
                    .then_with(|| a.target_unit_id.cmp(&b.target_unit_id))
            });
            Ok(out)
        }
        async fn list_compiled_dependencies_for_sources_in_scope(
            &self,
            source_keys: &[(String, i64)],
            source_unit_ids: Option<&[(String, i64, String)]>,
            scope_hash: &str,
            limit: usize,
        ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
            if source_keys.is_empty() || limit == 0 {
                return Ok(Vec::new());
            }
            if matches!(source_unit_ids, Some([])) {
                return Ok(Vec::new());
            }
            let key_set: HashSet<(&str, i64)> = source_keys
                .iter()
                .filter(|(b, _)| !b.is_empty())
                .map(|(b, u)| (b.as_str(), *u))
                .collect();
            let unit_set: Option<HashSet<(&str, i64, &str)>> = source_unit_ids.map(|units| {
                units
                    .iter()
                    .map(|(b, u, uid)| (b.as_str(), *u, uid.as_str()))
                    .collect()
            });
            let states = self.book_graph_states.lock().await;
            let active_hashes: HashMap<&str, Option<String>> = if scope_hash.is_empty() {
                key_set
                    .iter()
                    .map(|&(b, _)| (b, Self::active_scope_hash_for_book_locked(&states, b)))
                    .collect()
            } else {
                HashMap::new()
            };
            let mut out: Vec<CompiledDependencyEdge> = self
                .dependencies
                .lock()
                .await
                .iter()
                .filter(|(sh, d)| {
                    if !key_set.contains(&(d.source_book.as_str(), d.source_uid)) {
                        return false;
                    }
                    let scope_ok = if !scope_hash.is_empty() {
                        sh.is_empty() || sh == scope_hash
                    } else if let Some(Some(active)) = active_hashes.get(d.source_book.as_str()) {
                        sh.is_empty() || sh == active
                    } else {
                        true
                    };
                    if !scope_ok {
                        return false;
                    }
                    if let Some(ref allowed_units) = unit_set {
                        d.source_unit_id.is_empty()
                            || allowed_units.contains(&(
                                d.source_book.as_str(),
                                d.source_uid,
                                d.source_unit_id.as_str(),
                            ))
                    } else {
                        true
                    }
                })
                .map(|(_, d)| d.clone())
                .collect();
            out.sort_by(|a, b| {
                b.confidence
                    .total_cmp(&a.confidence)
                    .then_with(|| b.activation_confidence.total_cmp(&a.activation_confidence))
                    .then_with(|| a.target_book.cmp(&b.target_book))
                    .then_with(|| a.target_uid.cmp(&b.target_uid))
                    .then_with(|| a.target_unit_id.cmp(&b.target_unit_id))
            });
            out.truncate(limit);
            Ok(out)
        }
    }

    fn make_test_entry(
        book: &str,
        uid: i64,
        comment: &str,
        keys: &[&str],
        content: &str,
        constant: bool,
    ) -> WorldEntry {
        let mut entry = WorldEntry::new_default(book, uid, 1_700_000_000_000);
        entry.comment = comment.to_string();
        entry.keys = keys.iter().map(|s| (*s).to_string()).collect();
        entry.content = content.to_string();
        entry.constant = constant;
        refresh_entry_derived_fields(&mut entry, false);
        entry
    }

    #[tokio::test]
    async fn warm_noop_compile_reads_zero_entry_bodies() {
        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let book = "增量热跳过书";

        let entries: Vec<WorldEntry> = (1..=20)
            .map(|uid| {
                make_test_entry(
                    book,
                    uid,
                    &format!("角色档案#{uid}"),
                    &[&format!("干员{uid}")],
                    &format!("干员{uid}隶属罗德岛后勤分队，擅长源石工程维护与野外补给。"),
                    false,
                )
            })
            .collect();
        wi_repo.put_book(book, 1, entries).await;

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());
        let cold = service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("cold compile succeeds");
        assert_eq!(cold.books_processed, 1);
        assert_eq!(cold.entries_compiled_local, 20);
        assert_eq!(cold.entries_skipped_cached, 0);

        wi_repo.reset_counts();
        compiler_repo.reset_counts();

        let warm = service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("warm no-op compile succeeds");
        assert_eq!(warm.books_processed, 1);
        assert_eq!(warm.entries_skipped_cached, 20);
        assert_eq!(warm.entries_compiled_local, 0);
        assert_eq!(wi_repo.list_entry_headers_calls.load(Ordering::SeqCst), 1);
        assert_eq!(wi_repo.list_entries_calls.load(Ordering::SeqCst), 0);
        assert_eq!(wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            wi_repo
                .get_entries_by_keys_total_keys
                .load(Ordering::SeqCst),
            0
        );
        assert_eq!(
            compiler_repo
                .list_compiled_units_calls
                .load(Ordering::SeqCst),
            0
        );
        assert_eq!(compiler_repo.publish_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn single_entry_edit_in_50_entry_book_reads_and_compiles_only_one_entry() {
        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let book = "五十条大书";

        let mut entries: Vec<WorldEntry> = (1..=50)
            .map(|uid| {
                make_test_entry(
                    book,
                    uid,
                    &format!("城邦志#{uid:02}"),
                    &[&format!("城邦{uid:02}")],
                    &format!("城邦{uid:02}坐落于北境峡谷，以秘银铸造与商队驿站闻名。"),
                    false,
                )
            })
            .collect();
        wi_repo.put_book(book, 1, entries.clone()).await;

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());
        let cold = service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("cold compile succeeds");
        assert_eq!(cold.entries_compiled_local, 50);

        // Mutate ONLY entry #27's content and bump revision.
        entries[26].content =
            "城邦27现已迁都至星穹高原，改建为浮空天文观测站与星辉铸造港。".to_string();
        refresh_entry_derived_fields(&mut entries[26], false);
        wi_repo.put_book(book, 2, entries).await;

        wi_repo.reset_counts();
        compiler_repo.reset_counts();

        let inc = service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("single-entry incremental compile succeeds");

        assert_eq!(inc.books_processed, 1);
        assert_eq!(inc.entries_skipped_cached, 49);
        assert_eq!(inc.entries_compiled_local, 1);
        assert_eq!(wi_repo.list_entry_headers_calls.load(Ordering::SeqCst), 1);
        assert_eq!(wi_repo.list_entries_calls.load(Ordering::SeqCst), 0);
        assert_eq!(wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            wi_repo
                .get_entries_by_keys_total_keys
                .load(Ordering::SeqCst),
            1
        );
        assert_eq!(compiler_repo.publish_calls.load(Ordering::SeqCst), 1);

        // All 50 entries and their units must remain persisted, with #27 updated cleanly.
        let stored_entries = compiler_repo
            .list_compiled_entries(&[book.to_string()])
            .await
            .unwrap();
        assert_eq!(stored_entries.len(), 50);
        let stored_units = compiler_repo
            .list_compiled_units(&[book.to_string()])
            .await
            .unwrap();
        assert_eq!(stored_units.len(), 50);
        let edited_unit = stored_units
            .iter()
            .find(|u| u.uid == 27)
            .expect("edited entry #27 persisted");
        assert!(edited_unit.compact_text.contains("星穹高原"));
        let manifests = compiler_repo
            .list_book_manifests(&[book.to_string()])
            .await
            .unwrap();
        assert_eq!(manifests.len(), 1);
        assert_eq!(manifests[0].book_revision, 2);
        assert_eq!(manifests[0].compiled_entry_count, 50);
    }

    #[tokio::test]
    async fn same_ms_metadata_and_policy_decorator_edit_invalidates_only_edited_entry() {
        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let book = "同毫秒装饰器书";

        let mut entries: Vec<WorldEntry> = (1..=10)
            .map(|uid| {
                let mut e = make_test_entry(
                    book,
                    uid,
                    &format!("旧词条#{uid}"),
                    &[&format!("旧词{uid}")],
                    &format!("旧词条#{uid}记录宫廷星轨推演与秘银结界维护细节。"),
                    false,
                );
                if uid == 4 {
                    e.inclusion_group = "mage_group".to_string();
                }
                e
            })
            .collect();
        wi_repo.put_book(book, 1, entries.clone()).await;

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());
        service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("cold compile succeeds");

        let compiled_at_ms = compiler_repo
            .list_compiled_entries(&[book.to_string()])
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.uid == 4)
            .expect("entry #4 compiled")
            .compiled_at_ms;

        // Mutate ONLY entry #4 at the EXACT SAME millisecond (`updated_at_ms == compiled_at_ms`)
        // with unchanged content/SHA: edit comment, clear inclusion_group, add @@policy:mandatory.
        entries[3].comment = "新标题：每回合强制铁律".to_string();
        entries[3].inclusion_group.clear();
        entries[3].decorators.push("@@policy:mandatory".to_string());
        entries[3].updated_at_ms = compiled_at_ms;
        wi_repo.put_book(book, 2, entries).await;

        wi_repo.reset_counts();
        compiler_repo.reset_counts();

        let inc = service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("same-ms incremental compile succeeds");

        assert_eq!(inc.entries_skipped_cached, 9);
        assert_eq!(inc.entries_compiled_local, 1);
        assert_eq!(wi_repo.list_entries_calls.load(Ordering::SeqCst), 0);
        assert_eq!(wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            wi_repo
                .get_entries_by_keys_total_keys
                .load(Ordering::SeqCst),
            1
        );

        let stored_units = compiler_repo
            .list_compiled_units(&[book.to_string()])
            .await
            .unwrap();
        let unit4 = stored_units
            .iter()
            .find(|u| u.uid == 4)
            .expect("recompiled unit #4 present");
        assert_eq!(unit4.domain_slot, "turn_contract");
        assert_eq!(unit4.exclusive_group, "");
        assert!(unit4.title.contains("新标题：每回合强制铁律"));

        // Follow-up compile hits warm no-op with 0 body reads.
        wi_repo.reset_counts();
        compiler_repo.reset_counts();
        let warm = service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("warm re-compile succeeds");
        assert_eq!(warm.entries_skipped_cached, 10);
        assert_eq!(warm.entries_compiled_local, 0);
        assert_eq!(wi_repo.list_entries_calls.load(Ordering::SeqCst), 0);
        assert_eq!(wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 0);
        assert_eq!(compiler_repo.publish_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn crossing_sensory_pack_threshold_triggers_full_book_propagation_fallback() {
        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        // Neutral book name (no sensory title cues) so propagation depends purely on the 60% ratio.
        let book = "雾夜手札合集";

        let mut entries = vec![
            make_test_entry(
                book,
                1,
                "光影与视觉特写模板",
                &["逆光轮廓", "霜纹冷光"],
                "重点刻画逆光轮廓、霜纹冷光层次与空气尘埃漂浮的视觉质感。",
                false,
            ),
            make_test_entry(
                book,
                2,
                "空气气味与嗅觉描写",
                &["潮湿石壁", "松脂余烟"],
                "通过潮湿石壁、旧纸张与松脂余烟的嗅觉层次渲染场景氛围。",
                false,
            ),
            make_test_entry(
                book,
                3,
                "港口档案室记录",
                &["港口档案室"],
                "旧港档案室存放着过去二十年的潮汐航道登记册与货船清单。",
                false,
            ),
            make_test_entry(
                book,
                4,
                "雨夜长廊慢镜头素材",
                &["雨夜长廊", "霜灯钟楼"],
                "阵营：雾影剧团\n关联：霜灯钟楼\n水滴顺着廊檐滑落，脚步在湿润石板上激起轻响。",
                false,
            ),
            make_test_entry(
                book,
                5,
                "雾港旧阶场记素材",
                &["雾港旧阶", "白银巡夜人"],
                "阵营：雾影剧团\n宿敌：白银巡夜人\n海雾缠绕着旧石阶，远处灯塔光束缓慢掠过水面。",
                false,
            ),
        ];
        wi_repo.put_book(book, 1, entries.clone()).await;

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());
        service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("initial 2/5 compile succeeds");

        // Before crossing 60% (2/5 = 40%): not a sensory_craft_pack; entries #4 & #5 are not `:sensory_rule`.
        let initial_manifest = compiler_repo
            .list_book_manifests(&[book.to_string()])
            .await
            .unwrap()
            .pop()
            .expect("initial manifest present");
        assert_ne!(initial_manifest.book_role, "sensory_craft_pack");
        let initial_units = compiler_repo
            .list_compiled_units(&[book.to_string()])
            .await
            .unwrap();
        assert!(
            initial_units
                .iter()
                .filter(|u| matches!(u.uid, 4 | 5))
                .all(|u| !u.unit_id.ends_with(":sensory_rule"))
        );

        // Edit entry #3 into a sensory craft entry -> 3/5 = 60% crosses propagation threshold!
        entries[2] = make_test_entry(
            book,
            3,
            "温度与触觉细节描写",
            &["指尖微凉", "粗呢织物"],
            "聚焦指尖微凉、粗呢织物纹理与呼吸温差等细微触觉变化。",
            false,
        );
        wi_repo.put_book(book, 2, entries.clone()).await;

        wi_repo.reset_counts();
        compiler_repo.reset_counts();

        service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("threshold-crossing fallback compile succeeds");

        // Full-book fallback must have run (`list_entries_calls == 1`).
        assert_eq!(wi_repo.list_entries_calls.load(Ordering::SeqCst), 1);

        let propagated_manifest = compiler_repo
            .list_book_manifests(&[book.to_string()])
            .await
            .unwrap()
            .pop()
            .expect("propagated manifest present");
        assert_eq!(propagated_manifest.book_role, "sensory_craft_pack");

        let persisted_units = compiler_repo
            .list_compiled_units(&[book.to_string()])
            .await
            .unwrap();
        let persisted_triples = compiler_repo
            .list_compiled_triples(&[book.to_string()])
            .await
            .unwrap();
        let valid_unit_ids: HashSet<&str> =
            persisted_units.iter().map(|u| u.unit_id.as_str()).collect();

        // Ambiguous entries #4 and #5 must both have converged to `:sensory_rule`.
        for uid in [4_i64, 5_i64] {
            let entry_units: Vec<&CompiledUnit> =
                persisted_units.iter().filter(|u| u.uid == uid).collect();
            assert!(!entry_units.is_empty());
            for unit in &entry_units {
                assert_eq!(unit.facet, "sensory_rule");
                assert_eq!(unit.domain_slot, "sensory_craft");
                assert!(unit.unit_id.ends_with(":sensory_rule"));
            }
            let entry_triples: Vec<&CompiledTriple> =
                persisted_triples.iter().filter(|t| t.uid == uid).collect();
            assert!(
                !entry_triples.is_empty(),
                "propagated entry #{uid} must retain triples"
            );
        }

        // Zero dangling triples across the entire book!
        for triple in &persisted_triples {
            assert!(
                valid_unit_ids.contains(triple.unit_id.as_str()),
                "dangling triple unit_id `{}` not in {:?}",
                triple.unit_id,
                valid_unit_ids
            );
        }

        // Editing a native sensory entry while staying a sensory pack must stay incremental
        // (0 full-book list_entries reads, only 1 dirty entry fetched and compiled).
        entries[0] = make_test_entry(
            book,
            1,
            "光影与视觉特写模板",
            &["逆光轮廓", "银灰晨光"],
            "重点刻画逆光轮廓、银灰晨光层次与薄雾悬浮微粒的视觉质感。",
            false,
        );
        wi_repo.put_book(book, 3, entries.clone()).await;

        wi_repo.reset_counts();
        let in_pack_inc = service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("in-pack native sensory edit stays incremental");
        assert_eq!(in_pack_inc.entries_skipped_cached, 4);
        assert_eq!(in_pack_inc.entries_compiled_local, 1);
        assert_eq!(wi_repo.list_entries_calls.load(Ordering::SeqCst), 0);
        assert_eq!(wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            wi_repo
                .get_entries_by_keys_total_keys
                .load(Ordering::SeqCst),
            1
        );

        // Dropping back below 60% (3/5 -> 2/5) must also fall back and cleanly un-propagate #4 & #5.
        entries[2] = make_test_entry(
            book,
            3,
            "港口档案室记录",
            &["港口档案室"],
            "旧港档案室存放着过去二十年的潮汐航道登记册与货船清单。",
            false,
        );
        wi_repo.put_book(book, 4, entries).await;

        wi_repo.reset_counts();
        service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("drop-below-threshold fallback compile succeeds");

        assert_eq!(wi_repo.list_entries_calls.load(Ordering::SeqCst), 1);
        let reverted_entries = compiler_repo
            .list_compiled_entries(&[book.to_string()])
            .await
            .unwrap();
        for uid in [4_i64, 5_i64] {
            let rec = reverted_entries.iter().find(|r| r.uid == uid).unwrap();
            assert_eq!(rec.role_kind, EntrySemanticRole::DeclarativeEntity);
        }
        let reverted_units = compiler_repo
            .list_compiled_units(&[book.to_string()])
            .await
            .unwrap();
        let reverted_valid_ids: HashSet<&str> =
            reverted_units.iter().map(|u| u.unit_id.as_str()).collect();
        let reverted_triples = compiler_repo
            .list_compiled_triples(&[book.to_string()])
            .await
            .unwrap();
        for triple in &reverted_triples {
            assert!(reverted_valid_ids.contains(triple.unit_id.as_str()));
        }
    }

    #[tokio::test]
    async fn extra_raw_json_policy_unchanged_rechecks_incrementally_without_rewrite() {
        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let book = "额外策略书";

        let mut entries: Vec<WorldEntry> = (1..=8)
            .map(|uid| {
                make_test_entry(
                    book,
                    uid,
                    &format!("普通条目#{uid}"),
                    &[&format!("关键词{uid}")],
                    &format!("条目#{uid}记载北境商队的日常行军路线。"),
                    false,
                )
            })
            .collect();
        entries[0].extra_raw_json = r#"{"world_compiler_policy":"mandatory"}"#.to_string();
        wi_repo.put_book(book, 1, entries).await;

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());
        let cold = service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("cold compile succeeds");
        assert_eq!(cold.entries_compiled_local, 8);

        wi_repo.reset_counts();
        compiler_repo.reset_counts();

        // Entry #1 has `extra_raw_json` policy, so header scan conservatively loads ONLY entry #1,
        // verifies full fingerprint match, skips recompilation, and performs zero writes.
        let warm = service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("extra_raw_json warm recheck succeeds");
        assert_eq!(warm.entries_skipped_cached, 8);
        assert_eq!(warm.entries_compiled_local, 0);
        assert_eq!(wi_repo.list_entries_calls.load(Ordering::SeqCst), 0);
        assert_eq!(wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            wi_repo
                .get_entries_by_keys_total_keys
                .load(Ordering::SeqCst),
            1
        );
        assert_eq!(compiler_repo.publish_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn targeted_forced_uid_repairs_unit_exclusive_group_drift_without_full_book_read() {
        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let book = "定向漂移自愈书";

        let entries: Vec<WorldEntry> = (1..=20)
            .map(|uid| {
                let mut entry = make_test_entry(
                    book,
                    uid,
                    &format!("军团条目#{uid:02}"),
                    &[&format!("军团{uid:02}")],
                    &format!("军团{uid:02}驻扎于霜铁要塞，负责北境防线的物资调拨与巡逻任务。"),
                    false,
                );
                if uid == 7 {
                    entry.inclusion_group = "fortress_garrison_group".to_string();
                }
                entry
            })
            .collect();
        wi_repo.put_book(book, 1, entries).await;

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());
        let cold = service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("cold compile succeeds");
        assert_eq!(cold.books_processed, 1);
        assert_eq!(cold.entries_compiled_local, 20);
        assert_eq!(cold.entries_skipped_cached, 0);

        // Sanity check: persisted unit for uid=7 initially matches header inclusion_group.
        {
            let units = compiler_repo.units.lock().await;
            let u7 = units
                .values()
                .find(|u| u.book_name == book && u.uid == 7)
                .expect("persisted unit #7 must exist");
            assert_eq!(u7.exclusive_group, "fortress_garrison_group");
        }

        // Tamper ONLY persisted unit #7's `exclusive_group` in storage while leaving Header,
        // `CompiledEntryRecord::input_fingerprint`, and `CompiledBookManifest` completely intact.
        {
            let mut units = compiler_repo.units.lock().await;
            for unit in units
                .values_mut()
                .filter(|u| u.book_name == book && u.uid == 7)
            {
                unit.exclusive_group = "drifted_wrong_group".to_string();
            }
        }

        wi_repo.reset_counts();
        compiler_repo.reset_counts();

        // Ordinary `compile_books` takes the Warm No-Op fast path with zero body/unit reads.
        let warm = service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("warm no-op compile succeeds");
        assert_eq!(warm.books_processed, 1);
        assert_eq!(warm.entries_skipped_cached, 20);
        assert_eq!(warm.entries_compiled_local, 0);
        assert_eq!(wi_repo.list_entries_calls.load(Ordering::SeqCst), 0);
        assert_eq!(wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            wi_repo
                .get_entries_by_keys_total_keys
                .load(Ordering::SeqCst),
            0
        );
        assert_eq!(
            compiler_repo
                .list_compiled_units_calls
                .load(Ordering::SeqCst),
            0
        );
        assert_eq!(compiler_repo.publish_calls.load(Ordering::SeqCst), 0);

        // Targeted repair via `compile_books_with_forced_uids` reads & recompiles ONLY uid=7.
        wi_repo.reset_counts();
        compiler_repo.reset_counts();

        let forced_uids = HashMap::from([(book.to_string(), HashSet::from([7_i64]))]);
        let repaired = service
            .compile_books_with_forced_uids(
                &[book.to_string()],
                &CompileBooksOptions::default(),
                &forced_uids,
                None,
            )
            .await
            .expect("targeted forced-uid repair succeeds");

        assert_eq!(repaired.books_processed, 1);
        assert_eq!(repaired.entries_skipped_cached, 19);
        assert_eq!(repaired.entries_compiled_local, 1);
        assert_eq!(wi_repo.list_entries_calls.load(Ordering::SeqCst), 0);
        assert_eq!(wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            wi_repo
                .get_entries_by_keys_total_keys
                .load(Ordering::SeqCst),
            1
        );
        assert_eq!(compiler_repo.publish_calls.load(Ordering::SeqCst), 1);

        let stored_units = compiler_repo
            .list_compiled_units(&[book.to_string()])
            .await
            .unwrap();
        assert_eq!(stored_units.len(), 20);
        let repaired_u7 = stored_units
            .iter()
            .find(|u| u.uid == 7)
            .expect("repaired unit #7 must exist");
        assert_eq!(repaired_u7.exclusive_group, "fortress_garrison_group");

        // Also verify ghost-group drift on an entry whose Header has an empty `inclusion_group`
        // (where `is_entry_ir_fresh` alone would otherwise keep cache) is still forcibly repaired.
        {
            let mut units = compiler_repo.units.lock().await;
            for unit in units
                .values_mut()
                .filter(|u| u.book_name == book && u.uid == 12)
            {
                unit.exclusive_group = "ghost_stale_group".to_string();
            }
        }

        wi_repo.reset_counts();
        compiler_repo.reset_counts();

        let forced_ghost = HashMap::from([(book.to_string(), HashSet::from([12_i64]))]);
        let ghost_repaired = service
            .compile_books_with_forced_uids(
                &[book.to_string()],
                &CompileBooksOptions::default(),
                &forced_ghost,
                None,
            )
            .await
            .expect("targeted forced-uid ghost-group repair succeeds");

        assert_eq!(ghost_repaired.books_processed, 1);
        assert_eq!(ghost_repaired.entries_skipped_cached, 19);
        assert_eq!(ghost_repaired.entries_compiled_local, 1);
        assert_eq!(wi_repo.list_entries_calls.load(Ordering::SeqCst), 0);
        assert_eq!(wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            wi_repo
                .get_entries_by_keys_total_keys
                .load(Ordering::SeqCst),
            1
        );
        assert_eq!(compiler_repo.publish_calls.load(Ordering::SeqCst), 1);

        let stored_units_after_ghost = compiler_repo
            .list_compiled_units(&[book.to_string()])
            .await
            .unwrap();
        let repaired_u12 = stored_units_after_ghost
            .iter()
            .find(|u| u.uid == 12)
            .expect("repaired unit #12 must exist");
        assert_eq!(repaired_u12.exclusive_group, "");
    }

    type ScopeKey = (String, String, String);
    type ScopeDimensionStore =
        HashMap<usize, HashMap<i64, tt_ports::repositories::vector_repository::VectorRecord>>;

    #[derive(Default)]
    struct CountingVectorRepo {
        /// `scope_key -> dimension -> hash -> VectorRecord`
        stores: Mutex<HashMap<ScopeKey, ScopeDimensionStore>>,
        list_hashes_calls: AtomicUsize,
        list_hashes_for_dim_calls: AtomicUsize,
        upsert_calls: AtomicUsize,
        delete_hashes_calls: AtomicUsize,
        purge_collection_calls: AtomicUsize,
        deleted_hashes: Mutex<Vec<i64>>,
    }

    impl CountingVectorRepo {
        fn scope_key(scope: &tt_ports::repositories::vector_repository::VectorScope) -> ScopeKey {
            (
                scope.collection_id.clone(),
                scope.source.clone(),
                scope.profile.clone(),
            )
        }

        fn reset_counts(&self) {
            self.list_hashes_calls.store(0, Ordering::SeqCst);
            self.list_hashes_for_dim_calls.store(0, Ordering::SeqCst);
            self.upsert_calls.store(0, Ordering::SeqCst);
            self.delete_hashes_calls.store(0, Ordering::SeqCst);
            self.purge_collection_calls.store(0, Ordering::SeqCst);
        }

        async fn clear_deleted_log(&self) {
            self.deleted_hashes.lock().await.clear();
        }

        async fn records_in_scope(
            &self,
            scope: &tt_ports::repositories::vector_repository::VectorScope,
        ) -> Vec<tt_ports::repositories::vector_repository::VectorRecord> {
            let stores = self.stores.lock().await;
            let Some(by_dim) = stores.get(&Self::scope_key(scope)) else {
                return Vec::new();
            };
            by_dim
                .values()
                .flat_map(|bucket| bucket.values().cloned())
                .collect()
        }

        async fn records_in_scope_dim(
            &self,
            scope: &tt_ports::repositories::vector_repository::VectorScope,
            dim: usize,
        ) -> Vec<tt_ports::repositories::vector_repository::VectorRecord> {
            let stores = self.stores.lock().await;
            stores
                .get(&Self::scope_key(scope))
                .and_then(|by_dim| by_dim.get(&dim))
                .map(|bucket| bucket.values().cloned().collect())
                .unwrap_or_default()
        }
    }

    #[async_trait]
    impl tt_ports::repositories::vector_repository::VectorRepository for CountingVectorRepo {
        async fn list_hashes(
            &self,
            scope: &tt_ports::repositories::vector_repository::VectorScope,
        ) -> Result<Vec<i64>, DomainError> {
            self.list_hashes_calls.fetch_add(1, Ordering::SeqCst);
            let stores = self.stores.lock().await;
            let Some(by_dim) = stores.get(&Self::scope_key(scope)) else {
                return Ok(Vec::new());
            };
            let mut hashes = HashSet::<i64>::new();
            for bucket in by_dim.values() {
                hashes.extend(bucket.keys().copied());
            }
            Ok(hashes.into_iter().collect())
        }

        async fn list_hashes_for_dimension(
            &self,
            scope: &tt_ports::repositories::vector_repository::VectorScope,
            dimension: usize,
        ) -> Result<Vec<i64>, DomainError> {
            self.list_hashes_for_dim_calls
                .fetch_add(1, Ordering::SeqCst);
            let stores = self.stores.lock().await;
            Ok(stores
                .get(&Self::scope_key(scope))
                .and_then(|by_dim| by_dim.get(&dimension))
                .map(|bucket| bucket.keys().copied().collect())
                .unwrap_or_default())
        }

        async fn upsert(
            &self,
            scope: &tt_ports::repositories::vector_repository::VectorScope,
            records: Vec<tt_ports::repositories::vector_repository::VectorRecord>,
        ) -> Result<(), DomainError> {
            self.upsert_calls.fetch_add(1, Ordering::SeqCst);
            let mut stores = self.stores.lock().await;
            let by_dim = stores.entry(Self::scope_key(scope)).or_default();
            for rec in records {
                let dim = rec.embedding.len();
                by_dim
                    .entry(dim)
                    .or_default()
                    .insert(rec.metadata.hash, rec);
            }
            Ok(())
        }

        async fn delete_hashes(
            &self,
            scope: &tt_ports::repositories::vector_repository::VectorScope,
            hashes: &[i64],
        ) -> Result<(), DomainError> {
            self.delete_hashes_calls.fetch_add(1, Ordering::SeqCst);
            self.deleted_hashes.lock().await.extend_from_slice(hashes);
            let mut stores = self.stores.lock().await;
            if let Some(by_dim) = stores.get_mut(&Self::scope_key(scope)) {
                for bucket in by_dim.values_mut() {
                    for h in hashes {
                        bucket.remove(h);
                    }
                }
            }
            Ok(())
        }

        async fn query(
            &self,
            _scope: &tt_ports::repositories::vector_repository::VectorScope,
            _embedding: Vec<f32>,
            _limit: usize,
        ) -> Result<Vec<tt_ports::repositories::vector_repository::VectorMatch>, DomainError>
        {
            Ok(Vec::new())
        }

        async fn purge_collection(&self, collection_id: &str) -> Result<(), DomainError> {
            self.purge_collection_calls.fetch_add(1, Ordering::SeqCst);
            self.stores
                .lock()
                .await
                .retain(|(col, _, _), _| col != collection_id);
            Ok(())
        }

        async fn purge_all(&self) -> Result<(), DomainError> {
            self.stores.lock().await.clear();
            Ok(())
        }
    }

    struct StubRemoteEmbedder;

    #[async_trait]
    impl tt_ports::repositories::vector_repository::RemoteEmbeddingRepository for StubRemoteEmbedder {
        async fn embed(
            &self,
            _request: tt_ports::repositories::vector_repository::RemoteEmbeddingRequest,
        ) -> Result<tt_ports::repositories::vector_repository::RemoteEmbeddingBatch, DomainError>
        {
            Err(DomainError::InternalError("unused in unit test".into()))
        }

        async fn list_models(
            &self,
            _catalog: tt_ports::repositories::vector_repository::RemoteEmbeddingCatalog,
        ) -> Result<Vec<serde_json::Value>, DomainError> {
            Ok(Vec::new())
        }
    }

    struct ConfigurableLocalEmbedder {
        dimension: AtomicUsize,
        embed_calls: AtomicUsize,
        embedded_batches: Mutex<
            Vec<(
                tt_ports::repositories::vector_repository::LocalEmbeddingModel,
                Vec<String>,
            )>,
        >,
        fail_message: Mutex<Option<String>>,
        /// Optional 1-based call index on which `embed` fails (allows simulating mid-sync batch-2 failures).
        fail_on_call: AtomicUsize,
    }

    impl ConfigurableLocalEmbedder {
        fn new(dimension: usize) -> Self {
            Self {
                dimension: AtomicUsize::new(dimension),
                embed_calls: AtomicUsize::new(0),
                embedded_batches: Mutex::new(Vec::new()),
                fail_message: Mutex::new(None),
                fail_on_call: AtomicUsize::new(0),
            }
        }

        async fn reset(&self) {
            self.embed_calls.store(0, Ordering::SeqCst);
            self.embedded_batches.lock().await.clear();
        }
    }

    #[async_trait]
    impl tt_ports::repositories::vector_repository::LocalEmbeddingRepository
        for ConfigurableLocalEmbedder
    {
        async fn embed(
            &self,
            request: tt_ports::repositories::vector_repository::LocalEmbeddingRequest,
        ) -> Result<Vec<Vec<f32>>, DomainError> {
            let call_idx = self.embed_calls.fetch_add(1, Ordering::SeqCst) + 1;
            let fail_target = self.fail_on_call.load(Ordering::SeqCst);
            if fail_target > 0 && call_idx == fail_target {
                return Err(DomainError::InternalError(format!(
                    "simulated transient failure on batch #{call_idx}"
                )));
            }
            if let Some(msg) = self.fail_message.lock().await.clone() {
                return Err(DomainError::InternalError(msg));
            }
            self.embedded_batches
                .lock()
                .await
                .push((request.model, request.texts.clone()));
            let dim = self.dimension.load(Ordering::SeqCst).max(2);
            let vectors = request
                .texts
                .iter()
                .map(|text| {
                    let mut v = vec![0.0_f32; dim];
                    v[0] = 1.0;
                    for (idx, byte) in text.bytes().enumerate() {
                        v[idx % dim] += f32::from(byte) / 255.0;
                    }
                    v
                })
                .collect();
            Ok(vectors)
        }
    }

    fn make_test_embedding_service(
        local: Arc<ConfigurableLocalEmbedder>,
    ) -> Arc<crate::services::embedding_service::EmbeddingService> {
        let ios_policy = tt_domain::ios_policy::resolve_ios_policy_activation_report(
            tt_domain::ios_policy::IosPolicyScope::Ignored,
            None,
            None,
        )
        .expect("ios policy resolves");
        Arc::new(crate::services::embedding_service::EmbeddingService::new(
            Arc::new(StubRemoteEmbedder),
            local,
            Arc::new(crate::test_support::TestSecretRepository::with_entries(&[])),
            ios_policy,
        ))
    }

    #[test]
    fn unit_vector_hash_changes_on_header_metadata_and_content_edits() {
        use super::{
            UNIT_VECTOR_COLLECTION_PREFIX, compute_unit_vector_hash, unit_vector_collection_id,
        };
        use tt_domain::models::world_info::compiler::compile_entry_locally;

        assert_eq!(UNIT_VECTOR_COLLECTION_PREFIX, "wi_units:");
        assert_eq!(unit_vector_collection_id("星港档案"), "wi_units:星港档案");

        let mut entry = make_test_entry(
            "星港档案",
            10,
            "深渊观测台",
            &["观测台", "星象仪"],
            "深渊观测台建于霜岩峭壁之上，每日子夜校准赤道铜环。",
            false,
        );
        entry.secondary_keys = vec!["旧历星图".to_string()];
        refresh_entry_derived_fields(&mut entry, false);

        let bundle = compile_entry_locally(&entry, 1_700_000_000_000);
        let unit = bundle.units.first().expect("compiled unit must exist");
        let base_header = WorldEntryHeader::from_entry(&entry);

        let base_hash = compute_unit_vector_hash(unit, &base_header);
        assert_ne!(base_hash, 0);
        assert_eq!(base_hash, compute_unit_vector_hash(unit, &base_header));

        // 1. Editing `header.comment` must change the hash.
        let mut comment_header = base_header.clone();
        comment_header.comment = "深渊观测台（修订版）".to_string();
        assert_ne!(base_hash, compute_unit_vector_hash(unit, &comment_header));

        // 2. Editing `header.keys` must change the hash.
        let mut keys_header = base_header.clone();
        keys_header.keys.push("赤道铜环".to_string());
        assert_ne!(base_hash, compute_unit_vector_hash(unit, &keys_header));

        // 3. Editing `header.secondary_keys` must change the hash.
        let mut sec_header = base_header.clone();
        sec_header.secondary_keys = vec!["北境航标".to_string()];
        assert_ne!(base_hash, compute_unit_vector_hash(unit, &sec_header));

        // 4. Editing body content (`content_sha256`) must change the hash.
        let mut edited_entry = entry.clone();
        edited_entry.content =
            "深渊观测台建于霜岩峭壁之上，现已改用秘银透镜校准南十字星轨。".to_string();
        refresh_entry_derived_fields(&mut edited_entry, false);
        let edited_header = WorldEntryHeader::from_entry(&edited_entry);
        let edited_bundle = compile_entry_locally(&edited_entry, 1_700_000_000_000);
        let edited_unit = edited_bundle.units.first().expect("edited unit exists");
        assert_ne!(
            base_hash,
            compute_unit_vector_hash(edited_unit, &edited_header)
        );
    }

    #[test]
    fn build_unit_embedding_text_includes_metadata_compact_and_verbatim_tail_of_long_unsectioned_entry()
     {
        use super::{UNIT_EMBEDDING_VERBATIM_MAX_CHARS, build_unit_embedding_text};
        use tt_domain::models::world_info::compiler::compile_entry_locally;

        // Build a >3,500-char unsectioned multi-paragraph entry with a concrete secret fact in the tail.
        let mut paragraphs = Vec::<String>::new();
        for idx in 1..=50 {
            paragraphs.push(format!(
                "第{idx:02}段编年记录：白银星港的北境航道在霜降季开启，商队携带秘银灯油、星辉罗盘与耐寒补给穿过冰雾海峡，沿途向旧历哨塔登记货单与水手名录，避免迷失在暗礁潮汐之间。"
            ));
        }
        let tail_secret =
            "尾部绝密事实：寒霜古钟在午夜敲响七次后会开启底层秘银密库，口令为『潮汐七重奏』。";
        paragraphs.push(format!(
            "最终补记：守塔人在铁盒内封存了最后一份交接记录。{tail_secret}未持双钥者踏入密库将被星辉结界驱离。"
        ));
        let full_content = paragraphs.join("\n\n");
        assert!(
            full_content.chars().count() > 3_500,
            "entry must exceed 3,500 chars, got {}",
            full_content.chars().count()
        );

        let mut entry = make_test_entry(
            "北境航道全志",
            42,
            "白银星港编年史",
            &["白银星港", "冰雾海峡"],
            &full_content,
            false,
        );
        entry.secondary_keys = vec!["旧历哨塔".to_string()];
        refresh_entry_derived_fields(&mut entry, false);

        let bundle = compile_entry_locally(&entry, 1_700_000_000_000);
        assert!(
            bundle.units.len() >= 2,
            "3,500+ char unsectioned entry must compile into multiple units, got {}",
            bundle.units.len()
        );

        let mut tail_unit = bundle.units.last().expect("tail unit exists").clone();
        tail_unit.compact_text = "守塔人铁盒与寒霜古钟密库摘要".to_string();
        tail_unit.activation_condition = "当角色调查白银星港守塔人铁盒时".to_string();
        tail_unit.trigger_intents = vec!["调查守塔人铁盒".to_string(), "开启底层密库".to_string()];

        let text = build_unit_embedding_text(&tail_unit, &entry);
        assert!(text.contains("北境航道全志"));
        assert!(text.contains("白银星港编年史"));
        assert!(text.contains("白银星港"));
        assert!(text.contains("旧历哨塔"));
        assert!(text.contains(&tail_unit.title));
        assert!(text.contains(&tail_unit.facet));
        assert!(text.contains(&tail_unit.domain_slot));
        assert!(text.contains("当角色调查白银星港守塔人铁盒时"));
        assert!(text.contains("调查守塔人铁盒"));
        assert!(text.contains("守塔人铁盒与寒霜古钟密库摘要"));
        assert!(
            text.contains(tail_secret),
            "tail unit embedding text must preserve verbatim tail fact:\n{text}"
        );

        // Out-of-bounds / invalid UTF-8 char-boundary span falls back safely to capped `entry.content`.
        let mut bad_span_unit = tail_unit.clone();
        bad_span_unit.byte_start = 1; // mid-char of leading 3-byte CJK character
        bad_span_unit.byte_end = full_content.len() + 99;
        let fallback_text = build_unit_embedding_text(&bad_span_unit, &entry);
        assert!(fallback_text.contains("第01段编年记录"));

        // Verify exact 2,400-char UTF-8 boundary cap on a single long CJK line without panicking.
        let long_cjk_line = "星".repeat(3_000);
        let long_entry = make_test_entry("单行书", 43, "超长单行", &["星"], &long_cjk_line, false);
        let mut single_unit = tail_unit.clone();
        single_unit.byte_start = 0;
        single_unit.byte_end = long_cjk_line.len();
        single_unit.compact_text = "单行摘要".to_string();
        let capped = build_unit_embedding_text(&single_unit, &long_entry);
        let verbatim_line = capped.lines().last().unwrap_or_default();
        assert_eq!(
            verbatim_line.chars().count(),
            UNIT_EMBEDDING_VERBATIM_MAX_CHARS
        );
    }

    #[tokio::test]
    async fn world_compiler_remote_embeddings_bind_index_and_query_to_one_profile() {
        use crate::services::embedding_service::EmbeddingService;
        use crate::services::world_compiler_service::planner::PlannedWorldContextRequest;
        use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
        use tt_domain::models::settings::WorldCompilerEmbeddingSource::{
            Local, Remote as RemoteSource,
        };
        use tt_domain::models::{settings::WorldCompilerApi, world_info::WorldBookScope};
        use tt_ports::repositories::vector_repository::{
            RemoteEmbeddingBatch, RemoteEmbeddingCatalog, RemoteEmbeddingProtocol,
            RemoteEmbeddingRepository, RemoteEmbeddingRequest,
        };

        #[derive(Default)]
        struct Remote(Mutex<Vec<bool>>);
        #[async_trait]
        impl RemoteEmbeddingRepository for Remote {
            async fn embed(
                &self,
                req: RemoteEmbeddingRequest,
            ) -> Result<RemoteEmbeddingBatch, DomainError> {
                let RemoteEmbeddingProtocol::OpenAi {
                    model,
                    base_url,
                    api_key,
                    user_configured_endpoint,
                    ..
                } = req.protocol
                else {
                    panic!("expected OpenAI-compatible transport");
                };
                assert!(user_configured_endpoint);
                assert_eq!(base_url, "https://side.example/custom/v1");
                assert_eq!(api_key, "scoped-key");
                assert_eq!(model, "embed-model");
                self.0.lock().await.push(req.is_query);
                Ok(RemoteEmbeddingBatch {
                    embeddings: vec![vec![3.0, 4.0]; req.texts.len()],
                    reported_model: None,
                })
            }
            async fn list_models(
                &self,
                _: RemoteEmbeddingCatalog,
            ) -> Result<Vec<serde_json::Value>, DomainError> {
                unreachable!()
            }
        }

        let api = WorldCompilerApi {
            model: "chat-model".into(),
            embedding_model: Some("embed-model".into()),
            base_url: "https://side.example/custom/v1".into(),
            secret_id: "side-id".into(),
        };
        let remote = Arc::new(Remote::default());
        let local = Arc::new(ConfigurableLocalEmbedder::new(2));
        let embeddings = Arc::new(EmbeddingService::new(
            remote.clone(),
            local.clone(),
            Arc::new(crate::test_support::TestSecretRepository::with_entries(&[
                (&api.secret_slot(), Some("side-id"), "scoped-key"),
            ])),
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap(),
        ));
        let book = "港口记录";
        let wi = Arc::new(CountingWorldInfoRepo::default());
        wi.put_book(
            book,
            1,
            vec![make_test_entry(
                book,
                1,
                "海雾灯塔",
                &["海雾灯塔"],
                "海雾灯塔位于北面的岬角。",
                false,
            )],
        )
        .await;
        let vectors = Arc::new(CountingVectorRepo::default());
        let service =
            WorldCompilerService::new(wi, Arc::new(CountingMemoryCompilerRepo::default()))
                .with_vector_recall(vectors.clone(), embeddings);
        let scoped = service.for_embedding_source(RemoteSource, Some(&api), false);
        scoped
            .compile_books(&[book.to_owned()], &CompileBooksOptions::default(), None)
            .await
            .unwrap();
        let request = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.into())],
            user_input: "前往海雾灯塔。".into(),
            token_budget: 3000,
            ..Default::default()
        };
        scoped.plan_world_context(&request, None).await.unwrap();
        let calls = remote.0.lock().await.clone();
        assert!(calls.contains(&false) && calls.contains(&true), "{calls:?}");
        assert_eq!(local.embed_calls.load(Ordering::SeqCst), 0);
        let profile = scoped.embedding_context(Default::default()).profile;
        assert!(
            vectors
                .stores
                .lock()
                .await
                .keys()
                .any(|(_, _, p)| p == &profile)
        );
        assert_ne!(
            profile,
            service.embedding_context(Default::default()).profile
        );
        let mut other = api.clone();
        other.base_url = "https://different.example/v1".into();
        assert_ne!(
            profile,
            service
                .for_embedding_source(RemoteSource, Some(&other), false)
                .embedding_context(Default::default())
                .profile
        );
        let mut missing_model = api.clone();
        missing_model.embedding_model = None;
        for (route, preview) in [
            (Some(&api), true),
            (None, false),
            (Some(&missing_model), false),
        ] {
            let inactive = service.for_embedding_source(Default::default(), route, preview);
            let result = inactive.plan_world_context(&request, None).await.unwrap();
            assert!(result.brief.text.contains("海雾灯塔"));
            assert!(result.trace.background_vector_sync_queued.is_empty());
        }
        assert_eq!(local.embed_calls.load(Ordering::SeqCst), 0);
        let on_device = service.for_embedding_source(Local, Some(&api), false);
        on_device.plan_world_context(&request, None).await.unwrap();
        let before = local.embed_calls.load(Ordering::SeqCst);
        assert!(before > 0);
        let queued = on_device.clone();
        service.invalidate_embedding_route();
        queued.plan_world_context(&request, None).await.unwrap();
        assert_eq!(local.embed_calls.load(Ordering::SeqCst), before);
        assert_eq!(*remote.0.lock().await, calls);
    }

    #[tokio::test]
    async fn automatic_incremental_unit_vector_sync_covers_cold_warm_edit_model_switch_and_degradation()
     {
        use super::{compute_unit_vector_hash, unit_vector_collection_id};
        use crate::services::embedding_service::EmbeddingSourceContext;
        use tt_domain::models::world_info::compiler::EntryAudience;
        use tt_ports::repositories::vector_repository::LocalEmbeddingModel;

        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let vector_repo = Arc::new(CountingVectorRepo::default());
        let embedder = Arc::new(ConfigurableLocalEmbedder::new(4));
        let embedding_service = make_test_embedding_service(embedder.clone());

        let book = "自动向量增量书";
        let e1 = make_test_entry(
            book,
            1,
            "霜铁要塞档案",
            &["霜铁要塞"],
            "霜铁要塞坐落于北境冰川隘口，驻守着第七重装步兵团与星辉炮台。",
            false,
        );
        let e2 = make_test_entry(
            book,
            2,
            "琉璃炼金工坊",
            &["琉璃工坊"],
            "琉璃炼金工坊专精恒温秘银坩埚，负责为远征队调制抗寒药剂。",
            false,
        );
        let e3 = make_test_entry(
            book,
            3,
            "雾港潮汐钟楼",
            &["潮汐钟楼"],
            "雾港潮汐钟楼每逢大潮鸣响青铜钟，引导商船避开外海暗礁群。",
            false,
        );
        let mut e4_disabled = make_test_entry(
            book,
            4,
            "已禁用草稿条目",
            &["禁用词"],
            "此条目已禁用，绝不应该出现在 unit vector 索引中。",
            false,
        );
        e4_disabled.disabled = true;

        // Background updater entry (`[mvu_update]` -> BackgroundUpdaterOnly) -> must NOT be indexed.
        let e5_background = make_test_entry(
            book,
            5,
            "[mvu_update] 后台变量更新指令",
            &["mvu_update"],
            "请后台静默维护状态表，不要在前台正文输出。",
            false,
        );

        // Explicit asset component entry -> must NOT be indexed.
        let mut e6_asset = make_test_entry(
            book,
            6,
            "立绘资源清单",
            &["立绘资源"],
            "avatar_01.png\navatar_02.png\n背景图层索引表",
            false,
        );
        e6_asset.decorators.push("@@policy:asset".to_string());
        refresh_entry_derived_fields(&mut e6_asset, false);

        let mut entries = vec![e1, e2, e3, e4_disabled, e5_background, e6_asset];
        wi_repo.put_book(book, 1, entries.clone()).await;

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
            .with_vector_recall(vector_repo.clone(), embedding_service);

        let qwen_scope =
            EmbeddingSourceContext::local_default(LocalEmbeddingModel::Qwen3Embedding06B)
                .scope(&unit_vector_collection_id(book));
        let harrier_scope =
            EmbeddingSourceContext::local_default(LocalEmbeddingModel::HarrierOss270M)
                .scope(&unit_vector_collection_id(book));

        // 1. Cold compile: embeds ONLY foreground enabled non-asset units (uids 1, 2, 3).
        let cold = service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("cold compile with vector sync succeeds");
        assert!(
            cold.diagnostics.is_empty(),
            "unexpected diagnostics: {:?}",
            cold.diagnostics
        );

        let compiled_entries = compiler_repo
            .list_compiled_entries(&[book.to_string()])
            .await
            .unwrap();
        let rec5 = compiled_entries.iter().find(|r| r.uid == 5).unwrap();
        assert_ne!(
            rec5.audience,
            EntryAudience::Foreground,
            "entry #5 must be non-foreground for test coverage"
        );
        let rec6 = compiled_entries.iter().find(|r| r.uid == 6).unwrap();
        assert_eq!(rec6.role_kind, EntrySemanticRole::AssetComponent);

        let stored_units = compiler_repo
            .list_compiled_units(&[book.to_string()])
            .await
            .unwrap();
        let fg_units: Vec<&CompiledUnit> = stored_units
            .iter()
            .filter(|u| matches!(u.uid, 1..=3))
            .collect();
        assert_eq!(fg_units.len(), 3);
        assert_eq!(cold.unit_vectors_synced, fg_units.len());

        let qwen_records = vector_repo.records_in_scope(&qwen_scope).await;
        assert_eq!(qwen_records.len(), 3);
        let indexed_uids: HashSet<i64> = qwen_records.iter().map(|r| r.metadata.index).collect();
        assert_eq!(indexed_uids, HashSet::from([1_i64, 2_i64, 3_i64]));
        for unit in &fg_units {
            let entry = entries.iter().find(|e| e.uid == unit.uid).unwrap();
            let header = WorldEntryHeader::from_entry(entry);
            let expected_hash = compute_unit_vector_hash(unit, &header);
            let rec = qwen_records
                .iter()
                .find(|r| r.metadata.hash == expected_hash)
                .expect("unit vector record must exist with exact freshness hash");
            assert_eq!(rec.metadata.text, unit.unit_id);
            assert_eq!(rec.metadata.index, unit.uid);
        }

        // 2. Second compile (Warm No-Op): 0 embed calls and 0 get_entries_by_keys calls.
        wi_repo.reset_counts();
        compiler_repo.reset_counts();
        vector_repo.reset_counts();
        embedder.reset().await;

        let warm = service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("warm no-op compile succeeds");
        assert_eq!(warm.unit_vectors_synced, 0);
        assert_eq!(warm.entries_skipped_cached, 6);
        assert_eq!(embedder.embed_calls.load(Ordering::SeqCst), 0);
        assert_eq!(wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 0);
        assert_eq!(wi_repo.list_entries_calls.load(Ordering::SeqCst), 0);
        assert_eq!(vector_repo.upsert_calls.load(Ordering::SeqCst), 0);
        assert_eq!(vector_repo.delete_hashes_calls.load(Ordering::SeqCst), 0);

        // 3. Edit ONLY entry #2's `comment` and `keys` (leaving `content` unchanged!).
        let old_qwen_by_uid: HashMap<i64, i64> = qwen_records
            .iter()
            .map(|r| (r.metadata.index, r.metadata.hash))
            .collect();
        entries[1].comment = "琉璃炼金工坊（极光扩建版）".to_string();
        entries[1].keys.push("极光蒸馏塔".to_string());
        wi_repo.put_book(book, 2, entries.clone()).await;

        wi_repo.reset_counts();
        compiler_repo.reset_counts();
        vector_repo.reset_counts();
        vector_repo.clear_deleted_log().await;
        embedder.reset().await;

        let meta_edit = service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("metadata-only edit compile succeeds");
        assert_eq!(meta_edit.entries_compiled_local, 1);
        assert_eq!(meta_edit.unit_vectors_synced, 1);
        assert_eq!(wi_repo.list_entries_calls.load(Ordering::SeqCst), 0);
        assert_eq!(wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            wi_repo
                .get_entries_by_keys_total_keys
                .load(Ordering::SeqCst),
            1
        );
        assert_eq!(embedder.embed_calls.load(Ordering::SeqCst), 1);

        let batches = embedder.embedded_batches.lock().await;
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].1.len(), 1);
        assert!(batches[0].1[0].contains("琉璃炼金工坊（极光扩建版）"));
        assert!(batches[0].1[0].contains("极光蒸馏塔"));
        drop(batches);

        // Old stale hash for uid=2 must have been deleted; uid=1 and uid=3 hashes stay intact.
        let deleted = vector_repo.deleted_hashes.lock().await.clone();
        assert_eq!(deleted, vec![old_qwen_by_uid[&2]]);

        let qwen_after_edit = vector_repo.records_in_scope(&qwen_scope).await;
        assert_eq!(qwen_after_edit.len(), 3);
        let qwen_hashes_after_edit: HashSet<i64> =
            qwen_after_edit.iter().map(|r| r.metadata.hash).collect();
        assert!(qwen_hashes_after_edit.contains(&old_qwen_by_uid[&1]));
        assert!(qwen_hashes_after_edit.contains(&old_qwen_by_uid[&3]));
        assert!(!qwen_hashes_after_edit.contains(&old_qwen_by_uid[&2]));

        // 4. Switch `local_embedding_model` from Qwen to Harrier on warm IR:
        //    lazily backfills Harrier's isolated scope without touching Qwen's vectors.
        wi_repo.reset_counts();
        compiler_repo.reset_counts();
        vector_repo.reset_counts();
        embedder.reset().await;

        let harrier_opts = CompileBooksOptions {
            local_embedding_model: LocalEmbeddingModel::HarrierOss270M,
            ..Default::default()
        };
        let harrier_sync = service
            .compile_books(&[book.to_string()], &harrier_opts, None)
            .await
            .expect("model-switch warm backfill succeeds");
        assert_eq!(harrier_sync.entries_compiled_local, 0);
        assert_eq!(harrier_sync.entries_skipped_cached, 6);
        assert_eq!(harrier_sync.unit_vectors_synced, 3);
        assert_eq!(wi_repo.list_entries_calls.load(Ordering::SeqCst), 0);
        assert_eq!(wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            wi_repo
                .get_entries_by_keys_total_keys
                .load(Ordering::SeqCst),
            3
        );
        assert_eq!(embedder.embed_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            embedder.embedded_batches.lock().await[0].0,
            LocalEmbeddingModel::HarrierOss270M
        );

        let harrier_records = vector_repo.records_in_scope(&harrier_scope).await;
        assert_eq!(harrier_records.len(), 3);
        // Qwen vectors remain untouched!
        let qwen_still_intact: HashSet<i64> = vector_repo
            .records_in_scope(&qwen_scope)
            .await
            .into_iter()
            .map(|r| r.metadata.hash)
            .collect();
        assert_eq!(qwen_still_intact, qwen_hashes_after_edit);

        // 5. Dimension switch under the SAME `LocalEmbeddingModel` self-heals all units on write.
        embedder.dimension.store(8, Ordering::SeqCst);
        entries[0].comment = "霜铁要塞档案（维度升级版）".to_string();
        wi_repo.put_book(book, 3, entries.clone()).await;

        let dim_heal = service
            .compile_books(&[book.to_string()], &harrier_opts, None)
            .await
            .expect("dimension self-heal succeeds");
        assert_eq!(dim_heal.unit_vectors_synced, 3);
        let harrier_dim8 = vector_repo.records_in_scope_dim(&harrier_scope, 8).await;
        assert_eq!(harrier_dim8.len(), 3);

        // 6. Embedder returning error degrades gracefully with diagnostic and does NOT fail compile.
        *embedder.fail_message.lock().await =
            Some("local Candle model weights not downloaded".to_string());
        entries[2].content =
            "雾港潮汐钟楼现已改建为双层青铜雾笛塔，负责全天候监测外海漩涡。".to_string();
        refresh_entry_derived_fields(&mut entries[2], false);
        wi_repo.put_book(book, 4, entries.clone()).await;

        let degraded = service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("compile_books must degrade gracefully when embedder fails");
        assert_eq!(degraded.entries_compiled_local, 1);
        assert_eq!(degraded.unit_vectors_synced, 0);
        assert!(
            degraded
                .diagnostics
                .iter()
                .any(|d| d.contains(&format!("unit_vector_sync_degraded[{book}]"))),
            "expected graceful degradation diagnostic, got {:?}",
            degraded.diagnostics
        );
        // IR update for uid=3 must still have persisted cleanly despite vector failure.
        let units_after_degraded = compiler_repo
            .list_compiled_units(&[book.to_string()])
            .await
            .unwrap();
        let u3 = units_after_degraded
            .iter()
            .find(|u| u.uid == 3)
            .expect("edited unit #3 persisted");
        assert!(u3.compact_text.contains("双层青铜雾笛塔"));

        // 7. Deleting the book purges unit vectors across ALL model scopes (zero ghost vectors).
        *embedder.fail_message.lock().await = None;
        wi_repo.delete_world_info(book).await.unwrap();
        service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("deleted book cleanup succeeds");
        assert!(vector_repo.records_in_scope(&qwen_scope).await.is_empty());
        assert!(
            vector_repo
                .records_in_scope(&harrier_scope)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn partial_batch_failure_invalidates_cache_backfills_exact_delta_and_targets_new_dimension()
     {
        use super::unit_vector_collection_id;
        use crate::services::embedding_service::EmbeddingSourceContext;
        use tt_ports::repositories::vector_repository::{LocalEmbeddingModel, VectorRepository};

        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let vector_repo = Arc::new(CountingVectorRepo::default());
        let embedder = Arc::new(ConfigurableLocalEmbedder::new(4));
        let embedding_service = make_test_embedding_service(embedder.clone());

        let book = "分批容错与维度自愈书";
        let mut entries = Vec::with_capacity(36);
        for uid in 1..=36_i64 {
            entries.push(make_test_entry(
                book,
                uid,
                &format!("北境档案条目#{uid:02}"),
                &[&format!("档案词{uid:02}")],
                &format!("第 {uid:02} 号驻地观测站记录：星轨偏角与寒潮补给清册完好保存。"),
                false,
            ));
        }
        wi_repo.put_book(book, 1, entries).await;

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
            .with_vector_recall(vector_repo.clone(), embedding_service);

        let model = LocalEmbeddingModel::Qwen3Embedding06B;
        let scope =
            EmbeddingSourceContext::local_default(model).scope(&unit_vector_collection_id(book));

        // 1. Fail batch #2 (units 33..=36) while batch #1 (units 1..=32) succeeds.
        embedder.fail_on_call.store(2, Ordering::SeqCst);
        let first = service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("partial vector batch failure must degrade gracefully");
        assert_eq!(first.unit_vectors_synced, 32);
        assert_eq!(vector_repo.list_hashes(&scope).await.unwrap().len(), 32);
        assert!(
            first
                .diagnostics
                .iter()
                .any(|d| d.contains(&format!("unit_vector_sync_degraded[{book}]"))),
            "expected partial failure diagnostic, got: {:?}",
            first.diagnostics
        );

        // 2. Embedder recovers; do NOT modify the book! Warm compile / completeness check must
        //    detect cache miss and backfill ONLY the 4 missing units (NOT re-embedding the 32).
        embedder.fail_on_call.store(0, Ordering::SeqCst);
        wi_repo.reset_counts();
        compiler_repo.reset_counts();
        vector_repo.reset_counts();
        embedder.reset().await;

        let mut diags = Vec::new();
        let backfilled = service
            .ensure_unit_vectors_complete_for_books(&[(book.to_string(), 1, 36)], model, &mut diags)
            .await
            .expect("completeness delta backfill succeeds");
        assert!(diags.is_empty(), "unexpected diagnostics: {diags:?}");
        assert_eq!(backfilled, 4);
        assert_eq!(wi_repo.list_entries_calls.load(Ordering::SeqCst), 0);
        assert_eq!(wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            wi_repo
                .get_entries_by_keys_total_keys
                .load(Ordering::SeqCst),
            4
        );
        assert_eq!(embedder.embed_calls.load(Ordering::SeqCst), 1);
        assert_eq!(embedder.embedded_batches.lock().await[0].1.len(), 4);
        assert_eq!(
            vector_repo
                .list_hashes_for_dimension(&scope, 4)
                .await
                .unwrap()
                .len(),
            36
        );

        // 3. Subsequent warm call hits completeness cache: 0 unit reads, 0 body reads, 0 embeds!
        wi_repo.reset_counts();
        compiler_repo.reset_counts();
        vector_repo.reset_counts();
        embedder.reset().await;

        let warm_synced = service
            .ensure_unit_vectors_complete_for_books(&[(book.to_string(), 1, 36)], model, &mut diags)
            .await
            .expect("warm completeness check succeeds");
        assert_eq!(warm_synced, 0);
        assert_eq!(
            compiler_repo
                .list_compiled_units_calls
                .load(Ordering::SeqCst),
            0
        );
        assert_eq!(wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 0);
        assert_eq!(wi_repo.list_entries_calls.load(Ordering::SeqCst), 0);
        assert_eq!(embedder.embed_calls.load(Ordering::SeqCst), 0);

        // 4. Dimension switch under the SAME model with ZERO book edits: targeting `Some(8)`
        //    rebuilds all 36 units into the `dim = 8` partition cleanly.
        embedder.dimension.store(8, Ordering::SeqCst);
        wi_repo.reset_counts();
        compiler_repo.reset_counts();
        vector_repo.reset_counts();
        embedder.reset().await;

        let dim8_synced = service
            .sync_unit_vectors_for_books_with_dimension(
                &[book.to_string()],
                model,
                Some(8),
                &mut diags,
            )
            .await
            .expect("dimension-targeted sync succeeds");
        assert!(diags.is_empty(), "unexpected diagnostics: {diags:?}");
        assert_eq!(dim8_synced, 36);
        assert_eq!(
            vector_repo
                .list_hashes_for_dimension(&scope, 8)
                .await
                .unwrap()
                .len(),
            36
        );

        // 5. Re-checking warm completeness at `dim = 8` is back to a zero-body/zero-embed Warm No-Op!
        wi_repo.reset_counts();
        compiler_repo.reset_counts();
        embedder.reset().await;
        let warm_dim8 = service
            .ensure_unit_vectors_complete_for_books(&[(book.to_string(), 1, 36)], model, &mut diags)
            .await
            .expect("warm dim=8 completeness check succeeds");
        assert_eq!(warm_dim8, 0);
        assert_eq!(
            compiler_repo
                .list_compiled_units_calls
                .load(Ordering::SeqCst),
            0
        );
        assert_eq!(wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 0);
        assert_eq!(embedder.embed_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn compile_books_persists_exact_whitespace_inline_and_fuzzy_dependency_edges() {
        // Case 1: Exact, whitespace-normalized, and classical-particle fuzzy variants all resolve
        // cleanly to the exact target UID without any hardcoded alias list.
        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let book = "语义依赖图谱书";

        let target = make_test_entry(
            book,
            101,
            "月蚀仪式",
            &["月蚀仪式"],
            "血月高悬时举行的禁忌仪式，需要三枚秘银圣徽与午夜祈祷。",
            false,
        );
        let src_exact = make_test_entry(
            book,
            201,
            "红月祭坛规则",
            &["红月祭坛"],
            "当祭坛浸满献血时，会立即触发【月蚀仪式】并封锁周边圣殿。",
            false,
        );
        let src_whitespace = make_test_entry(
            book,
            202,
            "古碑抄本",
            &["古碑抄本"],
            "碑文末尾记载：祭司必须进行【月蚀 仪式】方可开启地宫石门。",
            false,
        );
        let src_fuzzy = make_test_entry(
            book,
            203,
            "守夜人手记",
            &["守夜人手记"],
            "若星轨偏移超出三度，详见【月蚀之仪】以核对灾厄反噬条款。",
            false,
        );
        wi_repo
            .put_book(book, 1, vec![target, src_exact, src_whitespace, src_fuzzy])
            .await;

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());
        service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("semantic graph compile succeeds");

        let deps = compiler_repo
            .list_compiled_dependencies(&[book.to_string()])
            .await
            .unwrap();

        let exact_edge = deps
            .iter()
            .find(|e| e.source_uid == 201 && e.target_uid == 101)
            .expect("exact alias edge 201 -> 101 must be persisted");
        assert_eq!(
            exact_edge.resolution_source,
            EdgeResolutionSource::ExactAlias
        );
        assert_eq!(exact_edge.relation, DependencyRelation::Triggers);
        assert!(exact_edge.confidence >= DEPENDENCY_CLOSURE_HIGH_CONFIDENCE);

        let norm_edge = deps
            .iter()
            .find(|e| e.source_uid == 202 && e.target_uid == 101)
            .expect("whitespace-normalized edge 202 -> 101 must be persisted");
        assert_eq!(
            norm_edge.resolution_source,
            EdgeResolutionSource::NormalizedAlias
        );
        assert_eq!(norm_edge.relation, DependencyRelation::Requires);
        assert!(norm_edge.confidence >= DEPENDENCY_CLOSURE_HIGH_CONFIDENCE);

        let fuzzy_edge = deps
            .iter()
            .find(|e| e.source_uid == 203 && e.target_uid == 101)
            .expect("classical fuzzy variant edge 203 -> 101 must be persisted");
        assert_eq!(
            fuzzy_edge.resolution_source,
            EdgeResolutionSource::FuzzyAlias
        );
        assert_eq!(fuzzy_edge.relation, DependencyRelation::References);
        assert!(
            fuzzy_edge.confidence >= DEPENDENCY_CLOSURE_HIGH_CONFIDENCE,
            "fuzzy variant confidence must meet high-confidence threshold, got {}",
            fuzzy_edge.confidence
        );

        // Case 2: Inline parenthetical alias `（又称月蚀之仪）` is indexed and resolves directly
        // to the target UID via exact alias matching.
        let inline_book = "内联别名图谱书";
        let inline_target = make_test_entry(
            inline_book,
            301,
            "猩红祈典",
            &["猩红祈典"],
            "猩红祈典（又称月蚀之仪）是黑塔教团在晦朔之夜主持的秘仪。",
            false,
        );
        let inline_source = make_test_entry(
            inline_book,
            302,
            "黑塔戒律",
            &["黑塔戒律"],
            "凡私自触碰星陨石者，立即触发【月蚀之仪】的惩罚结算。",
            false,
        );
        wi_repo
            .put_book(inline_book, 1, vec![inline_target, inline_source])
            .await;

        service
            .compile_books(
                &[inline_book.to_string()],
                &CompileBooksOptions::default(),
                None,
            )
            .await
            .expect("inline alias compile succeeds");

        let inline_aliases = compiler_repo
            .list_compiled_entity_aliases(&[inline_book.to_string()])
            .await
            .unwrap();
        assert!(
            inline_aliases.iter().any(|a| a.uid == 301
                && a.alias_norm == "月蚀之仪"
                && a.alias_source == "inline_alias"),
            "expected inline_alias `月蚀之仪` for uid=301, got {inline_aliases:?}"
        );

        let inline_deps = compiler_repo
            .list_compiled_dependencies_for_sources(&[(inline_book.to_string(), 302)], 16)
            .await
            .unwrap();
        let inline_edge = inline_deps
            .iter()
            .find(|e| e.source_uid == 302 && e.target_uid == 301)
            .expect("inline alias edge 302 -> 301 must be persisted");
        assert_eq!(
            inline_edge.resolution_source,
            EdgeResolutionSource::ExactAlias
        );
        assert_eq!(inline_edge.relation, DependencyRelation::Triggers);
        assert!(inline_edge.confidence >= DEPENDENCY_CLOSURE_HIGH_CONFIDENCE);
    }

    #[tokio::test]
    async fn compile_books_links_pure_paraphrase_via_dense_vector_semantic_edge() {
        struct SemanticParaphraseMockEmbedder;

        #[async_trait]
        impl tt_ports::repositories::vector_repository::LocalEmbeddingRepository
            for SemanticParaphraseMockEmbedder
        {
            async fn embed(
                &self,
                request: tt_ports::repositories::vector_repository::LocalEmbeddingRequest,
            ) -> Result<Vec<Vec<f32>>, DomainError> {
                let mut out = Vec::with_capacity(request.texts.len());
                for text in &request.texts {
                    let v = if request.is_query {
                        let mention_head = text.split(" | ").next().unwrap_or(text);
                        if mention_head.contains("古老的血月祭典") {
                            // cos(v, 月蚀仪式=[1,0,0]) = 0.86, cos(v, decoy=[0,1,0]) = 0.12
                            let z = (1.0_f32 - 0.86_f32 * 0.86 - 0.12 * 0.12).sqrt();
                            vec![0.86, 0.12, z]
                        } else if mention_head.contains("模糊的星象旧约") {
                            // cos(v, 月蚀仪式=[1,0,0]) = 0.62 -> uncertain edge (< 0.72, >= 0.54)
                            let z = (1.0_f32 - 0.62_f32 * 0.62 - 0.10 * 0.10).sqrt();
                            vec![0.62, 0.10, z]
                        } else {
                            // Low similarity (< 0.54) -> no edge emitted
                            vec![0.20, 0.20, (1.0_f32 - 0.08).sqrt()]
                        }
                    } else if text.contains("月蚀仪式") {
                        vec![1.0, 0.0, 0.0]
                    } else {
                        vec![0.0, 1.0, 0.0]
                    };
                    out.push(v);
                }
                Ok(out)
            }
        }

        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let vector_repo = Arc::new(CountingVectorRepo::default());
        let ios_policy = tt_domain::ios_policy::resolve_ios_policy_activation_report(
            tt_domain::ios_policy::IosPolicyScope::Ignored,
            None,
            None,
        )
        .expect("ios policy resolves");
        let embedding_service =
            Arc::new(crate::services::embedding_service::EmbeddingService::new(
                Arc::new(StubRemoteEmbedder),
                Arc::new(SemanticParaphraseMockEmbedder),
                Arc::new(crate::test_support::TestSecretRepository::with_entries(&[])),
                ios_policy,
            ));

        let book = "纯意译向量语义链接书";
        let target_ritual = make_test_entry(
            book,
            1,
            "月蚀仪式",
            &["月蚀仪式"],
            "血月高悬时以秘银圣徽启封的古老仪式，会彻底改变圣殿魔力潮汐。",
            false,
        );
        let decoy_tax = make_test_entry(
            book,
            2,
            "港口商税法",
            &["港口商税法"],
            "凡入港货轮均须向海务官申报铁矿与香料吨位并缴纳关税。",
            false,
        );
        let src_high_conf = make_test_entry(
            book,
            10,
            "绯红圣杯密录",
            &["绯红圣杯"],
            "打破圣杯封印会直接触发【古老的血月祭典】，使全城钟楼同时自鸣。",
            false,
        );
        let src_uncertain = make_test_entry(
            book,
            11,
            "占星师残卷",
            &["占星师残卷"],
            "若见双星交汇，参见【模糊的星象旧约】并留意【完全无关的杂谈】。",
            false,
        );
        wi_repo
            .put_book(
                book,
                1,
                vec![target_ritual, decoy_tax, src_high_conf, src_uncertain],
            )
            .await;

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
            .with_vector_recall(vector_repo, embedding_service);

        let report = service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("semantic vector linking compile succeeds");
        assert!(
            report.diagnostics.is_empty(),
            "unexpected diagnostics: {:?}",
            report.diagnostics
        );

        let deps = compiler_repo
            .list_compiled_dependencies(&[book.to_string()])
            .await
            .unwrap();

        let high_edge = deps
            .iter()
            .find(|e| e.source_uid == 10 && e.target_uid == 1)
            .expect("high-confidence paraphrase edge 10 -> 1 must be persisted");
        assert_eq!(
            high_edge.resolution_source,
            EdgeResolutionSource::SemanticVector
        );
        assert_eq!(high_edge.relation, DependencyRelation::Triggers);
        assert_eq!(high_edge.matched_mention, "古老的血月祭典");
        assert!(
            high_edge.confidence >= DEPENDENCY_CLOSURE_HIGH_CONFIDENCE
                && (high_edge.confidence - 0.86).abs() < 0.01,
            "expected ~0.86 high-confidence edge, got {}",
            high_edge.confidence
        );

        let uncertain_edge = deps
            .iter()
            .find(|e| e.source_uid == 11 && e.target_uid == 1)
            .expect("uncertain paraphrase edge 11 -> 1 must be persisted");
        assert_eq!(
            uncertain_edge.resolution_source,
            EdgeResolutionSource::SemanticVector
        );
        assert_eq!(uncertain_edge.relation, DependencyRelation::References);
        assert_eq!(uncertain_edge.matched_mention, "模糊的星象旧约");
        assert!(
            uncertain_edge.confidence >= DEPENDENCY_UNCERTAIN_MIN_CONFIDENCE
                && uncertain_edge.confidence < DEPENDENCY_CLOSURE_HIGH_CONFIDENCE,
            "expected uncertain confidence in [0.54, 0.72), got {}",
            uncertain_edge.confidence
        );

        // Low-similarity mention (`完全无关的杂谈`) must NOT emit any edge.
        assert!(
            !deps
                .iter()
                .any(|e| e.matched_mention.contains("完全无关的杂谈")),
            "low-similarity mention should not emit an edge: {deps:?}"
        );
        assert_eq!(high_edge.polarity, DependencyPolarity::Positive);
        assert!(high_edge.activation_confidence >= DEPENDENCY_CLOSURE_HIGH_CONFIDENCE);
    }

    #[tokio::test]
    async fn multi_scope_character_switch_reuses_intra_book_graph_and_hits_cached_scope_views_with_selective_invalidation()
     {
        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());

        let global = "全局世界观书";
        let char_a = "角色卡A书";
        let char_b = "角色卡B书";

        wi_repo
            .put_book(
                global,
                1,
                vec![
                    make_test_entry(
                        global,
                        1,
                        "星辉圣殿",
                        &["星辉圣殿"],
                        "圣殿内封存着【秘银封印】，同时记录了【霜狼徽记】与【赤焰法阵】的共鸣协议。",
                        false,
                    ),
                    make_test_entry(
                        global,
                        2,
                        "秘银封印",
                        &["秘银封印"],
                        "星辉圣殿的核心防护结界，非持钥者不可开启。",
                        false,
                    ),
                ],
            )
            .await;
        wi_repo
            .put_book(
                char_a,
                1,
                vec![make_test_entry(
                    char_a,
                    10,
                    "霜狼徽记",
                    &["霜狼徽记"],
                    "角色A独有的北境血脉徽记，触发【星辉圣殿】的寒霜共鸣。",
                    false,
                )],
            )
            .await;
        wi_repo
            .put_book(
                char_b,
                1,
                vec![make_test_entry(
                    char_b,
                    20,
                    "赤焰法阵",
                    &["赤焰法阵"],
                    "角色B独有的火山秘术法阵，触发【星辉圣殿】的炽炎共鸣。",
                    false,
                )],
            )
            .await;

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());
        let opts = CompileBooksOptions {
            sync_unit_vectors: false,
            ..Default::default()
        };

        // 1. Mount Scope A: [global, char_a]
        let scope_a = vec![global.to_string(), char_a.to_string()];
        let hash_a = compute_scope_hash(&scope_a);
        service
            .compile_books(&scope_a, &opts, None)
            .await
            .expect("compile scope A succeeds");

        let deps_a = compiler_repo
            .list_compiled_dependencies_in_scope(&[global.to_string()], &hash_a)
            .await
            .unwrap();
        assert!(
            deps_a
                .iter()
                .any(|e| e.target_book == global && e.target_uid == 2)
        );
        assert!(
            deps_a
                .iter()
                .any(|e| e.target_book == char_a && e.target_uid == 10)
        );

        // 2. Switch to Scope B: [global, char_b] -> `global` MUST reuse its intact aliases and
        //    intra-book (`scope_hash = ''`) edges, writing aliases/intra ONLY for cold `char_b`!
        wi_repo.reset_counts();
        compiler_repo.reset_counts();
        let scope_b = vec![global.to_string(), char_b.to_string()];
        let hash_b = compute_scope_hash(&scope_b);
        service
            .compile_books(&scope_b, &opts, None)
            .await
            .expect("switch to scope B succeeds");

        assert_eq!(
            compiler_repo.alias_writes.load(Ordering::SeqCst),
            1,
            "only cold char_b should rewrite aliases; warm global must pass aliases: None"
        );
        assert_eq!(
            compiler_repo.intra_dep_writes.load(Ordering::SeqCst),
            1,
            "only cold char_b should rewrite intra-book deps; warm global must pass intra_dependencies: None"
        );
        let deps_b = compiler_repo
            .list_compiled_dependencies_in_scope(&[global.to_string()], &hash_b)
            .await
            .unwrap();
        assert!(
            deps_b
                .iter()
                .any(|e| e.target_book == global && e.target_uid == 2)
        );
        assert!(
            deps_b
                .iter()
                .any(|e| e.target_book == char_b && e.target_uid == 20)
        );
        assert!(
            !deps_b.iter().any(|e| e.target_book == char_a),
            "Scope B must not contain Scope A cross edges: {deps_b:?}"
        );

        // 3. Switch BACK to Scope A: [global, char_a] -> 100% Warm Scope-View Hit!
        //    ZERO body reads, ZERO unit reads, ZERO scoped graph writes, and LRU touched!
        wi_repo.reset_counts();
        compiler_repo.reset_counts();
        service
            .compile_books(&scope_a, &opts, None)
            .await
            .expect("switch back to scope A succeeds");
        assert_eq!(wi_repo.list_entries_calls.load(Ordering::SeqCst), 0);
        assert_eq!(wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            compiler_repo
                .list_compiled_units_calls
                .load(Ordering::SeqCst),
            0
        );
        assert_eq!(compiler_repo.replace_scoped_calls.load(Ordering::SeqCst), 0);
        assert!(
            compiler_repo.touch_scope_views_calls.load(Ordering::SeqCst) >= 1,
            "warm scope-view hit must touch LRU timestamps"
        );

        // 4. Mutate `char_a` alone -> selective invalidation invalidates `(global, hash_a)` and
        //    refreshes it while leaving `(global, hash_b)` completely untouched (same generation)!
        let view_b_before = compiler_repo
            .list_book_scope_views(&[global.to_string()], &hash_b)
            .await
            .unwrap()
            .pop()
            .expect("global Scope B view exists");

        wi_repo
            .put_book(
                char_a,
                2,
                vec![make_test_entry(
                    char_a,
                    11,
                    "霜狼徽记",
                    &["霜狼徽记"],
                    "新版霜狼徽记（迁至 uid=11），触发【星辉圣殿】的寒霜共鸣。",
                    false,
                )],
            )
            .await;

        compiler_repo.reset_counts();
        service
            .compile_books(&[char_a.to_string()], &opts, None)
            .await
            .expect("single-book mutate char_a succeeds");

        let view_b_after = compiler_repo
            .list_book_scope_views(&[global.to_string()], &hash_b)
            .await
            .unwrap()
            .pop()
            .expect("global Scope B view still exists");
        assert_eq!(
            view_b_after.graph_generation, view_b_before.graph_generation,
            "mutating char_a must NOT invalidate unrelated Scope B view"
        );
        assert!(view_b_after.is_complete());

        let deps_a_after = compiler_repo
            .list_compiled_dependencies_in_scope(&[global.to_string()], &hash_a)
            .await
            .unwrap();
        assert!(
            deps_a_after
                .iter()
                .any(|e| e.target_book == char_a && e.target_uid == 11),
            "Scope A must be refreshed to point to char_a#11: {deps_a_after:?}"
        );
        assert!(
            !deps_a_after
                .iter()
                .any(|e| e.target_book == char_a && e.target_uid == 10),
            "stale char_a#10 edge must be removed: {deps_a_after:?}"
        );
    }

    #[tokio::test]
    async fn vector_linking_skips_suppressed_mentions_and_resolves_unit_to_unit_targets() {
        struct UnitTargetMockEmbedder {
            seen_queries: Mutex<Vec<String>>,
        }

        #[async_trait]
        impl tt_ports::repositories::vector_repository::LocalEmbeddingRepository
            for UnitTargetMockEmbedder
        {
            async fn embed(
                &self,
                request: tt_ports::repositories::vector_repository::LocalEmbeddingRequest,
            ) -> Result<Vec<Vec<f32>>, DomainError> {
                if request.is_query {
                    self.seen_queries
                        .lock()
                        .await
                        .extend(request.texts.iter().cloned());
                }
                let mut out = Vec::with_capacity(request.texts.len());
                for text in &request.texts {
                    let v = if request.is_query {
                        if text.contains("暗影毒瘴阶段") {
                            vec![0.95, 0.10, (1.0_f32 - 0.95 * 0.95 - 0.01).sqrt()]
                        } else {
                            vec![0.10, 0.10, (1.0_f32 - 0.02).sqrt()]
                        }
                    } else if text.contains("腐蚀毒雾") {
                        vec![1.0, 0.0, 0.0]
                    } else if text.contains("雷霆风暴") {
                        vec![0.0, 1.0, 0.0]
                    } else {
                        vec![0.2, 0.2, (1.0_f32 - 0.08).sqrt()]
                    };
                    out.push(v);
                }
                Ok(out)
            }
        }

        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let vector_repo = Arc::new(CountingVectorRepo::default());
        let mock_embedder = Arc::new(UnitTargetMockEmbedder {
            seen_queries: Mutex::new(Vec::new()),
        });
        let ios_policy = tt_domain::ios_policy::resolve_ios_policy_activation_report(
            tt_domain::ios_policy::IosPolicyScope::Ignored,
            None,
            None,
        )
        .expect("ios policy resolves");
        let embedding_service =
            Arc::new(crate::services::embedding_service::EmbeddingService::new(
                Arc::new(StubRemoteEmbedder),
                mock_embedder.clone(),
                Arc::new(crate::test_support::TestSecretRepository::with_entries(&[])),
                ios_policy,
            ));

        let book = "单元级向量语义链接书";
        let poison_body = "腐蚀毒雾会持续侵蚀护甲并削弱治疗效果，所有近战单位必须撤离中心祭坛，并在外环石柱后方交替净化毒素残留。".repeat(10);
        let storm_body = "雷霆风暴将在场地四周落下连锁闪电，迫使小队分散站位、及时打断咏唱，并利用避雷符文阵分摊高压电弧冲击。".repeat(10);
        let multi_unit_content = format!("## 毒雾姿态\n{poison_body}\n\n## 雷暴姿态\n{storm_body}");
        let multi_unit_target = make_test_entry(
            book,
            1,
            "深渊首领机制",
            &["深渊首领"],
            &multi_unit_content,
            false,
        );
        let source_entry = make_test_entry(
            book,
            2,
            "秘境战术手册",
            &["秘境战术"],
            "当血量跌破半数时，会立刻触发【暗影毒瘴阶段】；但绝不会触发【被废止的旧式狂暴】。",
            false,
        );
        wi_repo
            .put_book(book, 1, vec![multi_unit_target, source_entry])
            .await;

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
            .with_vector_recall(vector_repo, embedding_service);

        service
            .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
            .await
            .expect("unit-to-unit vector linking compile succeeds");

        let target_units: Vec<CompiledUnit> = compiler_repo
            .list_compiled_units(&[book.to_string()])
            .await
            .unwrap()
            .into_iter()
            .filter(|u| u.uid == 1)
            .collect();
        assert!(
            target_units.len() >= 2,
            "multi-section >650-token target must compile into >= 2 units, got {}",
            target_units.len()
        );
        let poison_unit = target_units
            .iter()
            .find(|u| u.title.contains("毒雾姿态"))
            .expect("poison stance unit must exist");

        // Explicitly negated mention (`绝不会触发【被废止的旧式狂暴】`) must NEVER be embedded!
        let queries = mock_embedder.seen_queries.lock().await;
        assert_eq!(
            queries.len(),
            1,
            "only the positive unresolved mention should be embedded: {queries:?}"
        );
        let mention_heads: Vec<&str> = queries
            .iter()
            .map(|q| q.split(" | ").next().unwrap_or(q.as_str()))
            .collect();
        assert!(
            !mention_heads.iter().any(|h| h.contains("被废止的旧式狂暴")),
            "suppressed negated mention must skip vector embedding: {queries:?}"
        );
        assert!(
            mention_heads.iter().any(|h| h.contains("暗影毒瘴阶段")),
            "positive unresolved mention must be embedded: {queries:?}"
        );
        drop(queries);

        let deps = compiler_repo
            .list_compiled_dependencies(&[book.to_string()])
            .await
            .unwrap();
        let unit_edge = deps
            .iter()
            .find(|e| {
                e.source_uid == 2
                    && e.target_uid == 1
                    && e.resolution_source == EdgeResolutionSource::SemanticVector
            })
            .expect("unit-to-unit SemanticVector edge 2 -> 1 must be persisted");
        assert_eq!(
            unit_edge.target_unit_id, poison_unit.unit_id,
            "winning unit target must populate exact poison target_unit_id: {unit_edge:?}"
        );
        assert_eq!(unit_edge.polarity, DependencyPolarity::Positive);
        assert!(unit_edge.activation_confidence >= DEPENDENCY_CLOSURE_HIGH_CONFIDENCE);
        assert!(
            unit_edge.activation_condition.contains("血量跌破半数"),
            "activation_condition must propagate from mention: {unit_edge:?}"
        );
    }

    #[test]
    fn llm_extracted_dependency_resolves_polarity_activation_and_target_unit_id() {
        let aliases = vec![
            CompiledEntityAlias {
                book_name: "BookA".to_string(),
                uid: 1,
                unit_id: "BookA#1#u01".to_string(),
                canonical_name: "深渊仪式".to_string(),
                alias_raw: "毒雾姿态".to_string(),
                alias_norm: "毒雾姿态".to_string(),
                alias_source: "unit_title".to_string(),
            },
            CompiledEntityAlias {
                book_name: "BookA".to_string(),
                uid: 2,
                unit_id: String::new(),
                canonical_name: "旧式契约".to_string(),
                alias_raw: "旧式契约".to_string(),
                alias_norm: "旧式契约".to_string(),
                alias_source: "comment".to_string(),
            },
        ];

        let deps = vec![
            super::LlmExtractedDependency {
                target_raw: "毒雾姿态".to_string(),
                relation: DependencyRelation::Triggers,
                confidence: 0.90,
                source_unit_id: "BookA#9#u00".to_string(),
                target_unit_id: String::new(),
                polarity: None,
                activation_confidence: None,
                activation_condition: Some("  满月之夜  ".to_string()),
                polarity_valid: false,
                activation_confidence_provided: false,
                activation_condition_provided: true,
            },
            super::LlmExtractedDependency {
                target_raw: "旧式契约".to_string(),
                relation: DependencyRelation::References,
                confidence: 0.88,
                source_unit_id: "BookA#9#u00".to_string(),
                target_unit_id: "BookA#2#u03".to_string(),
                polarity: Some("negated".to_string()),
                activation_confidence: None,
                activation_condition: None,
                polarity_valid: true,
                activation_confidence_provided: false,
                activation_condition_provided: false,
            },
            super::LlmExtractedDependency {
                target_raw: "旧式契约".to_string(),
                relation: DependencyRelation::Requires,
                confidence: 0.80,
                source_unit_id: "BookA#9#u01".to_string(),
                target_unit_id: String::new(),
                polarity: Some("uncertain".to_string()),
                activation_confidence: Some(1.5),
                activation_condition: Some("除非持钥者许可".to_string()),
                polarity_valid: true,
                activation_confidence_provided: true,
                activation_condition_provided: true,
            },
        ];

        let edges = super::resolve_llm_dependencies_against_aliases(
            &[("BookA", 9, deps.as_slice())],
            &aliases,
        );
        assert_eq!(edges.len(), 3);

        let e_pos = edges
            .iter()
            .find(|e| e.target_uid == 1)
            .expect("positive unit edge present");
        assert_eq!(e_pos.target_unit_id, "BookA#1#u01");
        assert_eq!(e_pos.polarity, DependencyPolarity::Positive);
        assert!((e_pos.activation_confidence - 0.92).abs() < 1e-5);
        assert_eq!(e_pos.activation_condition, "满月之夜");

        let e_neg = edges
            .iter()
            .find(|e| e.target_uid == 2 && e.source_unit_id == "BookA#9#u00")
            .expect("negated edge present");
        assert_eq!(e_neg.target_unit_id, "BookA#2#u03");
        assert_eq!(e_neg.polarity, DependencyPolarity::Negated);
        assert!((e_neg.activation_confidence - 0.05).abs() < 1e-5);
        assert!(e_neg.activation_condition.is_empty());

        let e_unc = edges
            .iter()
            .find(|e| e.target_uid == 2 && e.source_unit_id == "BookA#9#u01")
            .expect("uncertain edge present");
        assert_eq!(e_unc.polarity, DependencyPolarity::Uncertain);
        assert!((e_unc.activation_confidence - 1.0).abs() < 1e-5);
        assert_eq!(e_unc.activation_condition, "除非持钥者许可");
    }

    #[test]
    fn compiler_llm_request_includes_vnext13_dependency_schema_and_rules() {
        let entry = make_test_entry(
            "BookSchema",
            1,
            "银匕",
            &["银匕"],
            "将鲜血滴入银匕凹槽时不会触发暗影仪式而是会触发血月之誓。旧式契约已废止。",
            false,
        );
        let bundle = tt_domain::models::world_info::compiler::compile_entry_locally(
            &entry,
            1_700_000_000_000,
        );

        let req_first =
            super::build_compiler_llm_request(&entry, &bundle.entry, &bundle.units, 0, 2);
        let req_cont =
            super::build_compiler_llm_request(&entry, &bundle.entry, &bundle.units, 1, 2);

        assert!(req_first.system_prompt.contains("\"core_card\""));
        assert!(!req_cont.system_prompt.contains("\"core_card\""));

        for req in [&req_first, &req_cont] {
            assert!(req.system_prompt.contains("source_unit_id"));
            assert!(req.system_prompt.contains("target_unit_id"));
            assert!(req.system_prompt.contains("polarity"));
            assert!(req.system_prompt.contains("activation_confidence"));
            assert!(req.system_prompt.contains("activation_condition"));
            assert!(req.system_prompt.contains("deprecated_or_superseded"));
            assert!(req.system_prompt.contains("不会触发A而是会触发B"));
            assert!(req.system_prompt.contains("将鲜血滴入银匕凹槽时"));
            assert!(req.system_prompt.contains("unconditional"));
        }
    }

    #[test]
    fn merge_llm_enrichment_parses_vnext13_dependency_semantics_nulls_and_legacy_fallback() {
        let entry = make_test_entry(
            "BookMerge",
            10,
            "银匕规则",
            &["银匕"],
            &"银匕仪式与血月规则的详细说明文本。".repeat(30),
            false,
        );
        let mut bundle = tt_domain::models::world_info::compiler::compile_entry_locally(
            &entry,
            1_700_000_000_000,
        );
        let unit_id = bundle.units[0].unit_id.clone();
        let allowed: HashSet<String> = [unit_id.clone()].into_iter().collect();

        // Includes explicit JSON `null`s, sentinel unconditional strings ("无"), negated
        // contrast edge with over-high activation_confidence (must be capped <=0.15),
        // deprecated_or_superseded edge, and a legacy mock dependency omitting new fields.
        let raw_json = serde_json::json!({
            "core_card": "银匕仪式核心规则",
            "disambiguation_hints": ["银匕", "血月"],
            "aliases": null,
            "units": [{
                "unit_id": unit_id,
                "title": "银匕仪式",
                "compact_text": "银匕触发血月之誓而非暗影仪式"
            }],
            "triples": null,
            "dependencies": [
                {
                    "target": "暗影仪式",
                    "source_unit_id": unit_id,
                    "target_unit_id": null,
                    "relation": "triggers",
                    "polarity": "negated",
                    "confidence": 0.92,
                    "activation_confidence": 0.95,
                    "activation_condition": null
                },
                {
                    "target": "血月之誓",
                    "source_unit_id": unit_id,
                    "target_unit_id": "BookMerge#2#u01",
                    "relation": "triggers",
                    "polarity": "positive",
                    "confidence": 0.91,
                    "activation_confidence": 0.90,
                    "activation_condition": "  将鲜血滴入\n银匕凹槽时  "
                },
                {
                    "target": "旧式血契",
                    "source_unit_id": unit_id,
                    "target_unit_id": "",
                    "relation": "supersedes",
                    "confidence": 0.88,
                    "activation_condition": "无"
                },
                {
                    "target": "血月圣殿",
                    "relation": "references",
                    "confidence": 0.86
                }
            ]
        });

        let parsed: super::LlmCompileOutput =
            serde_json::from_value(raw_json).expect("vNext.13 + null + legacy JSON parses");
        let mut extras = super::LlmSemanticExtras::default();
        let applied = super::merge_llm_enrichment(
            &entry,
            &mut bundle,
            &mut extras,
            parsed,
            true,
            &allowed,
            Some(unit_id.as_str()),
        );
        assert!(applied);

        assert_eq!(extras.dependencies.len(), 4);

        let neg = &extras.dependencies[0];
        assert_eq!(neg.target_raw, "暗影仪式");
        assert_eq!(neg.polarity.as_deref(), Some("negated"));
        assert!(neg.polarity_valid);
        assert!(neg.activation_confidence_provided);
        assert!(!neg.activation_condition_provided);
        assert!(neg.activation_confidence.unwrap() <= 0.15);
        assert!(neg.target_unit_id.is_empty());
        assert!(neg.activation_condition.is_none());

        let pos = &extras.dependencies[1];
        assert_eq!(pos.target_raw, "血月之誓");
        assert_eq!(pos.polarity.as_deref(), Some("positive"));
        assert!(pos.polarity_valid);
        assert!(pos.activation_confidence_provided);
        assert!(pos.activation_condition_provided);
        assert_eq!(pos.target_unit_id, "BookMerge#2#u01");
        assert_eq!(
            pos.activation_condition.as_deref(),
            Some("将鲜血滴入 银匕凹槽时")
        );

        let dep_old = &extras.dependencies[2];
        assert_eq!(dep_old.target_raw, "旧式血契");
        assert_eq!(dep_old.relation, DependencyRelation::Supersedes);
        assert_eq!(
            dep_old.polarity.as_deref(),
            Some("deprecated_or_superseded")
        );
        assert!(dep_old.polarity_valid);
        assert!(!dep_old.activation_confidence_provided);
        assert!(dep_old.activation_condition_provided);
        assert!(dep_old.activation_confidence.unwrap() <= 0.15);
        assert!(
            dep_old.activation_condition.is_none(),
            "sentinel '无' must sanitize to unconditional empty condition"
        );

        let legacy = &extras.dependencies[3];
        assert_eq!(legacy.target_raw, "血月圣殿");
        assert_eq!(legacy.source_unit_id, unit_id);
        assert_eq!(legacy.polarity.as_deref(), Some("positive"));
        assert!(!legacy.polarity_valid);
        assert!(!legacy.activation_confidence_provided);
        assert!(!legacy.activation_condition_provided);
        assert!((legacy.activation_confidence.unwrap() - 0.92).abs() < 1e-5);
        assert!(legacy.activation_condition.is_none());
    }

    type InlineMockLlmHandler = dyn Fn(
            &super::super::CompilerLlmRequest,
        ) -> Result<super::super::CompilerLlmResponse, crate::errors::ApplicationError>
        + Send
        + Sync;

    struct InlineMockCompilerLlm {
        calls: AtomicUsize,
        gate: Option<Arc<tokio::sync::Notify>>,
        entered: Option<Arc<tokio::sync::Notify>>,
        fail_always: bool,
        handler: Arc<InlineMockLlmHandler>,
    }

    #[async_trait]
    impl super::super::WorldCompilerLlmClient for InlineMockCompilerLlm {
        async fn complete(
            &self,
            request: super::super::CompilerLlmRequest,
        ) -> Result<super::super::CompilerLlmResponse, crate::errors::ApplicationError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(entered) = &self.entered {
                entered.notify_one();
            }
            if let Some(gate) = &self.gate {
                gate.notified().await;
            }
            if self.fail_always {
                return Err(crate::errors::ApplicationError::Transient(
                    "mock llm failure".to_string(),
                ));
            }
            (self.handler)(&request)
        }
    }

    #[tokio::test]
    async fn llm_compiled_edge_overrides_local_heuristic_edge_and_freshness_prevents_redundant_llm_calls()
     {
        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let book = "离线LLM语义升级书";

        let target_a = make_test_entry(
            book,
            1,
            "暗影仪式",
            &["暗影仪式"],
            "暗影仪式是旧纪元的禁忌术式。",
            false,
        );
        let target_b = make_test_entry(
            book,
            2,
            "血月之誓",
            &["血月之誓"],
            "血月之誓在满月鲜血献祭时激活。",
            false,
        );
        let long_source_text = format!(
            "银匕本身铭刻着古老契约：注意它绝不会触发【暗影仪式】而是会在将鲜血滴入银匕凹槽时唤醒【血月之誓】。\n{}",
            "关于银匕的锻造细节、守望团传承与秘银纹路记录在教会档案库中，供守夜人查阅。".repeat(16)
        );
        let source = make_test_entry(book, 3, "银匕", &["银匕"], &long_source_text, false);
        assert!(source.token_count > super::LLM_UPGRADE_TOKEN_THRESHOLD);

        wi_repo
            .put_book(book, 1, vec![target_a, target_b, source])
            .await;
        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());

        // Step 1: Local-only compile stores `LocalHeuristic`.
        service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    use_llm: false,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("local compile succeeds");
        let after_local = compiler_repo
            .list_compiled_entries(&[book.to_string()])
            .await
            .unwrap();
        let src_local = after_local.iter().find(|r| r.uid == 3).unwrap();
        assert_eq!(
            src_local.compiler_mode,
            tt_domain::models::world_info::compiler::CompilerSourceMode::LocalHeuristic
        );

        // Step 2: Upgrade compile with LLM upgrades `LocalHeuristic` -> `LlmCompiled` and
        // persists LLM-authoritative negated + conditional edges over local heuristic edges.
        let llm = Arc::new(InlineMockCompilerLlm {
            calls: AtomicUsize::new(0),
            gate: None,
            entered: None,
            fail_always: false,
            handler: Arc::new(|req| {
                let parsed: serde_json::Value = serde_json::from_str(&req.user_prompt).unwrap();
                let unit_id = parsed["units"][0]["unit_id"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                let resp = serde_json::json!({
                    "core_card": "银匕通过鲜血激活血月之誓，不触发暗影仪式。",
                    "disambiguation_hints": ["银匕", "血月之誓"],
                    "units": [{
                        "unit_id": unit_id,
                        "title": "银匕 · 触发规则",
                        "compact_text": "滴血入槽触发血月之誓，不触发暗影仪式。"
                    }],
                    "triples": [],
                    "dependencies": [
                        {
                            "target": "暗影仪式",
                            "source_unit_id": unit_id,
                            "target_unit_id": "",
                            "relation": "triggers",
                            "polarity": "negated",
                            "confidence": 0.90,
                            "activation_confidence": 0.05,
                            "activation_condition": ""
                        },
                        {
                            "target": "血月之誓",
                            "source_unit_id": unit_id,
                            "target_unit_id": "",
                            "relation": "triggers",
                            "polarity": "positive",
                            "confidence": 0.90,
                            "activation_confidence": 0.91,
                            "activation_condition": "将鲜血滴入银匕凹槽时"
                        }
                    ]
                });
                Ok(super::super::CompilerLlmResponse {
                    text: resp.to_string(),
                    prompt_tokens: 180,
                    completion_tokens: 90,
                })
            }),
        });

        let upgrade_report = service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    use_llm: true,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                Some(llm.as_ref()),
            )
            .await
            .expect("LLM upgrade compile succeeds");
        assert_eq!(upgrade_report.entries_compiled_llm, 1);
        assert_eq!(llm.calls.load(Ordering::SeqCst), 1);

        let after_llm = compiler_repo
            .list_compiled_entries(&[book.to_string()])
            .await
            .unwrap();
        let src_llm = after_llm.iter().find(|r| r.uid == 3).unwrap();
        assert_eq!(
            src_llm.compiler_mode,
            tt_domain::models::world_info::compiler::CompilerSourceMode::LlmCompiled
        );

        let deps = compiler_repo
            .list_compiled_dependencies(&[book.to_string()])
            .await
            .unwrap();
        let edge_a = deps
            .iter()
            .find(|e| e.source_uid == 3 && e.target_uid == 1)
            .expect("edge to 暗影仪式 present");
        assert_eq!(edge_a.resolution_source, EdgeResolutionSource::LlmCompiled);
        assert_eq!(edge_a.polarity, DependencyPolarity::Negated);
        assert!(edge_a.activation_confidence <= 0.15);

        let edge_b = deps
            .iter()
            .find(|e| e.source_uid == 3 && e.target_uid == 2)
            .expect("edge to 血月之誓 present");
        assert_eq!(edge_b.resolution_source, EdgeResolutionSource::LlmCompiled);
        assert_eq!(edge_b.polarity, DependencyPolarity::Positive);
        assert_eq!(edge_b.activation_condition, "将鲜血滴入银匕凹槽时");

        // Step 3: Subsequent compile with unchanged content treats `LlmCompiled` as fresh
        // (zero redundant LLM calls!).
        let repeat_report = service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    use_llm: true,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                Some(llm.as_ref()),
            )
            .await
            .expect("repeat compile succeeds");
        assert_eq!(repeat_report.entries_compiled_llm, 0);
        assert_eq!(repeat_report.entries_skipped_cached, 3);
        assert_eq!(
            llm.calls.load(Ordering::SeqCst),
            1,
            "unchanged LlmCompiled entry must incur zero redundant LLM calls"
        );
    }

    #[test]
    fn background_llm_compile_queue_skips_gracefully_without_tokio_runtime() {
        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let service = WorldCompilerService::new(wi_repo, compiler_repo);

        let llm: Arc<dyn super::super::WorldCompilerLlmClient> = Arc::new(InlineMockCompilerLlm {
            calls: AtomicUsize::new(0),
            gate: None,
            entered: None,
            fail_always: false,
            handler: Arc::new(|_| unreachable!("must not execute without tokio runtime")),
        });

        let mut diags = Vec::new();
        let queued = service.schedule_background_llm_compile(
            &["NoRuntimeBook".to_string()],
            tt_ports::repositories::vector_repository::LocalEmbeddingModel::default(),
            llm,
            &mut diags,
        );
        assert!(queued.is_empty());
        assert!(
            diags
                .iter()
                .any(|d| d == "background_llm_compile_skipped: no_tokio_runtime"),
            "expected no_tokio_runtime diagnostic, got {diags:?}"
        );
        assert!(
            !service.has_in_flight_background_llm_compile(),
            "RAII guard must release in-flight slot immediately when no runtime exists"
        );
    }

    #[tokio::test]
    async fn background_llm_compile_queue_dedups_upgrades_releases_guard_and_preserves_model_ownership()
     {
        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let book = "后台LLM升级队列书";

        let long_entry = make_test_entry(
            book,
            1,
            "星环档案",
            &["星环"],
            &"星环观测塔记录着历代星象异变与守望团行动准则，详情保存在地底石室中。".repeat(20),
            false,
        );
        assert!(long_entry.token_count > super::LLM_UPGRADE_TOKEN_THRESHOLD);
        wi_repo.put_book(book, 1, vec![long_entry]).await;

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());
        let local_model = tt_ports::repositories::vector_repository::LocalEmbeddingModel::default();

        // Seed foreground model ownership before scheduling background LLM compile.
        let claimed = service
            .claim_foreground_embedding_model_for_books(&[book.to_string()], local_model)
            .await;
        assert!(claimed.contains_key(book));
        let ownership_before = service.latest_model_ownership_snapshot(book);
        assert!(ownership_before.is_some());

        // Pre-compile locally first.
        service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    use_llm: false,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();

        let entered = Arc::new(tokio::sync::Notify::new());
        let gate = Arc::new(tokio::sync::Notify::new());
        let llm_impl = Arc::new(InlineMockCompilerLlm {
            calls: AtomicUsize::new(0),
            gate: Some(Arc::clone(&gate)),
            entered: Some(Arc::clone(&entered)),
            fail_always: false,
            handler: Arc::new(|req| {
                let parsed: serde_json::Value = serde_json::from_str(&req.user_prompt).unwrap();
                let unit_id = parsed["units"][0]["unit_id"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                Ok(super::super::CompilerLlmResponse {
                    text: serde_json::json!({
                        "core_card": "星环观测塔核心摘要",
                        "units": [{
                            "unit_id": unit_id,
                            "title": "星环观测塔",
                            "compact_text": "记录星象异变与守望团准则。"
                        }],
                        "triples": [],
                        "dependencies": []
                    })
                    .to_string(),
                    prompt_tokens: 100,
                    completion_tokens: 40,
                })
            }),
        });
        let llm: Arc<dyn super::super::WorldCompilerLlmClient> = llm_impl.clone();

        let mut diags1 = Vec::new();
        let q1 = service.schedule_background_llm_compile(
            &[book.to_string(), format!(" {book} ")],
            local_model,
            Arc::clone(&llm),
            &mut diags1,
        );
        assert_eq!(q1, vec![book.to_string()]);
        assert!(service.has_in_flight_background_llm_compile());

        // Wait until the background task actually enters the LLM call.
        entered.notified().await;

        // Second concurrent call for the same book must deduplicate without spawning!
        let mut diags2 = Vec::new();
        let q2 = service.schedule_background_llm_compile(
            &[book.to_string()],
            local_model,
            Arc::clone(&llm),
            &mut diags2,
        );
        assert!(q2.is_empty());

        // Release gate and wait for background task completion.
        gate.notify_one();
        for _ in 0..100 {
            if !service.has_in_flight_background_llm_compile() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!service.has_in_flight_background_llm_compile());
        assert_eq!(llm_impl.calls.load(Ordering::SeqCst), 1);

        // Verify entry upgraded to `LlmCompiled` and model ownership was NEVER disturbed.
        let entries = compiler_repo
            .list_compiled_entries(&[book.to_string()])
            .await
            .unwrap();
        assert_eq!(
            entries[0].compiler_mode,
            tt_domain::models::world_info::compiler::CompilerSourceMode::LlmCompiled
        );
        assert_eq!(
            service.latest_model_ownership_snapshot(book),
            ownership_before,
            "background LLM compile must never disturb latest_model_ownership_by_book"
        );

        // Verify RAII guard also cleans up when a failing LLM runs on another book.
        let err_book = "后台LLM失败清理书";
        let err_entry = make_test_entry(
            err_book,
            9,
            "失败清理条",
            &["失败清理"],
            &"用于验证后台离线编译失败后 RAII 守卫立即释放队列占用的长条目文本。".repeat(20),
            false,
        );
        wi_repo.put_book(err_book, 1, vec![err_entry]).await;
        let failing_llm: Arc<dyn super::super::WorldCompilerLlmClient> =
            Arc::new(InlineMockCompilerLlm {
                calls: AtomicUsize::new(0),
                gate: None,
                entered: None,
                fail_always: true,
                handler: Arc::new(|_| unreachable!()),
            });
        let mut diags3 = Vec::new();
        let q3 = service.schedule_background_llm_compile(
            &[err_book.to_string()],
            local_model,
            failing_llm,
            &mut diags3,
        );
        assert_eq!(q3, vec![err_book.to_string()]);
        for _ in 0..100 {
            if !service.has_in_flight_background_llm_compile() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            !service.has_in_flight_background_llm_compile(),
            "RAII guard must release in-flight book after LLM failure"
        );
    }

    #[tokio::test]
    async fn offline_llm_missing_or_invalid_semantics_never_overwrite_local_conditional_or_suppressed_edges()
     {
        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let book = "LLM缺失或非法语义保护书";

        let target_eclipse = make_test_entry(
            book,
            1,
            "月蚀仪式",
            &["月蚀仪式"],
            "月蚀仪式是满月时降临的禁术。",
            false,
        );
        let target_shadow = make_test_entry(
            book,
            2,
            "暗影仪式",
            &["暗影仪式"],
            "暗影仪式已被教会列为禁忌。",
            false,
        );
        let target_abyss = make_test_entry(
            book,
            3,
            "星渊法阵",
            &["星渊法阵"],
            "星渊法阵用于远古星象占卜。",
            false,
        );
        let target_blood = make_test_entry(
            book,
            4,
            "血月仪式",
            &["血月仪式"],
            "血月仪式需在红月升起时主持。",
            false,
        );

        // Source 10: tests invalid `"unknown"` polarity on conditional, negated, and LLM-only edges.
        let src_unknown_text = format!(
            "银月短刃铭刻着誓约：只有在满月之夜才会触发【月蚀仪式】；并且它绝不会触发【暗影仪式】。\n{}",
            "这把短刃由守望团历代锻造师以秘银与星辉石反复淬炼而成，收藏于银钟塔秘库中。".repeat(18)
        );
        let src_unknown = make_test_entry(
            book,
            10,
            "银月短刃",
            &["银月短刃"],
            &src_unknown_text,
            false,
        );
        assert!(src_unknown.token_count > super::LLM_UPGRADE_TOKEN_THRESHOLD);

        // Source 11: tests omitted `activation_condition` and JSON `null` `activation_condition`
        // against local conditional and local negated edges.
        let src_missing_cond_text = format!(
            "苍白圣杯的铭文记载：只有在满月之夜才会触发【月蚀仪式】；只有献上红月结晶时才会触发【血月仪式】；它绝不会触发【暗影仪式】。\n{}",
            "圣杯由古教廷仪轨师打造，平时封存于钟楼地下密室，供守夜人长老团保管与考证。".repeat(18)
        );
        let src_missing_cond = make_test_entry(
            book,
            11,
            "苍白圣杯",
            &["苍白圣杯"],
            &src_missing_cond_text,
            false,
        );
        assert!(src_missing_cond.token_count > super::LLM_UPGRADE_TOKEN_THRESHOLD);

        // Source 12: verifies explicit valid `polarity: "positive"` + explicit `activation_condition: ""`
        // still retains authoritative override over a local conditional edge.
        let src_explicit_text = format!(
            "白昼权杖铭文称：只有在满月之夜才会触发【月蚀仪式】。\n{}",
            "权杖的镶嵌宝石记录着古代太阳神殿的历法与祭祀序列，供高阶司祭研究使用。".repeat(18)
        );
        let src_explicit = make_test_entry(
            book,
            12,
            "白昼权杖",
            &["白昼权杖"],
            &src_explicit_text,
            false,
        );
        assert!(src_explicit.token_count > super::LLM_UPGRADE_TOKEN_THRESHOLD);

        wi_repo
            .put_book(
                book,
                1,
                vec![
                    target_eclipse,
                    target_shadow,
                    target_abyss,
                    target_blood,
                    src_unknown,
                    src_missing_cond,
                    src_explicit,
                ],
            )
            .await;

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());

        let llm = InlineMockCompilerLlm {
            calls: AtomicUsize::new(0),
            gate: None,
            entered: None,
            fail_always: false,
            handler: Arc::new(|req| {
                let parsed: serde_json::Value = serde_json::from_str(&req.user_prompt).unwrap();
                let unit_id = parsed["units"][0]["unit_id"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                let uid = parsed["uid"].as_i64().unwrap_or(0);
                let resp = match uid {
                    10 => serde_json::json!({
                        "core_card": "银月短刃触发规则摘要",
                        "units": [{ "unit_id": unit_id, "title": "银月短刃" }],
                        "dependencies": [
                            {
                                "target": "月蚀仪式",
                                "relation": "triggers",
                                "confidence": 0.95,
                                "polarity": "unknown"
                            },
                            {
                                "target": "暗影仪式",
                                "relation": "triggers",
                                "confidence": 0.95,
                                "polarity": "unknown"
                            },
                            {
                                "target": "星渊法阵",
                                "relation": "triggers",
                                "confidence": 0.95,
                                "polarity": "unknown",
                                "activation_confidence": 0.95
                            }
                        ]
                    }),
                    11 => serde_json::json!({
                        "core_card": "苍白圣杯触发规则摘要",
                        "units": [{ "unit_id": unit_id, "title": "苍白圣杯" }],
                        "dependencies": [
                            {
                                "target": "月蚀仪式",
                                "relation": "triggers",
                                "confidence": 0.95,
                                "polarity": "positive"
                            },
                            {
                                "target": "血月仪式",
                                "relation": "triggers",
                                "confidence": 0.95,
                                "polarity": "positive",
                                "activation_condition": null
                            },
                            {
                                "target": "暗影仪式",
                                "relation": "triggers",
                                "confidence": 0.95,
                                "polarity": "positive",
                                "activation_condition": null
                            }
                        ]
                    }),
                    12 => serde_json::json!({
                        "core_card": "白昼权杖无条件触发月蚀仪式",
                        "units": [{ "unit_id": unit_id, "title": "白昼权杖" }],
                        "dependencies": [
                            {
                                "target": "月蚀仪式",
                                "relation": "triggers",
                                "confidence": 0.95,
                                "polarity": "positive",
                                "activation_confidence": 0.94,
                                "activation_condition": ""
                            }
                        ]
                    }),
                    _ => unreachable!("unexpected uid {uid}"),
                };
                Ok(super::super::CompilerLlmResponse {
                    text: resp.to_string(),
                    prompt_tokens: 120,
                    completion_tokens: 60,
                })
            }),
        };

        let report = service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    use_llm: true,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                Some(&llm),
            )
            .await
            .expect("compile with LLM succeeds");
        assert_eq!(report.entries_compiled_llm, 3);

        let deps = compiler_repo
            .list_compiled_dependencies(&[book.to_string()])
            .await
            .unwrap();

        // Source 10 -> 月蚀仪式: unrecognized `"unknown"` polarity must degrade to Uncertain (<= 0.58),
        // preserve local `"只有在满月之夜"` condition, and NEVER be auto-expandable!
        let e10_eclipse = deps
            .iter()
            .find(|e| e.source_uid == 10 && e.target_uid == 1)
            .expect("edge 10 -> 月蚀仪式 present");
        assert_eq!(e10_eclipse.polarity, DependencyPolarity::Uncertain);
        assert!(
            e10_eclipse.activation_confidence <= super::LLM_UNCERTAIN_ACTIVATION_CONFIDENCE + 1e-5
        );
        assert!(
            e10_eclipse.activation_condition.contains("满月之夜"),
            "local condition must be preserved: {e10_eclipse:?}"
        );
        assert!(!e10_eclipse.is_auto_expandable_in_closure());

        // Source 10 -> 暗影仪式: local Negated edge must NEVER be unsuppressed by `"unknown"` polarity.
        let e10_shadow = deps
            .iter()
            .find(|e| e.source_uid == 10 && e.target_uid == 2)
            .expect("edge 10 -> 暗影仪式 present");
        assert_eq!(e10_shadow.polarity, DependencyPolarity::Negated);
        assert!(e10_shadow.is_suppressed_in_closure());
        assert!(!e10_shadow.is_auto_expandable_in_closure());

        // Source 10 -> 星渊法阵 (no local edge): invalid `"unknown"` polarity must still become
        // Uncertain with activation_confidence capped <= 0.58 and NEVER auto-expandable!
        let e10_abyss = deps
            .iter()
            .find(|e| e.source_uid == 10 && e.target_uid == 3)
            .expect("edge 10 -> 星渊法阵 present");
        assert_eq!(e10_abyss.polarity, DependencyPolarity::Uncertain);
        assert!(
            e10_abyss.activation_confidence <= super::LLM_UNCERTAIN_ACTIVATION_CONFIDENCE + 1e-5
        );
        assert!(!e10_abyss.is_auto_expandable_in_closure());

        // Source 11 -> 月蚀仪式 (omitted activation_condition) & 血月仪式 (null activation_condition):
        // local activation conditions MUST be preserved and NEVER flattened to auto-expandable!
        let e11_eclipse = deps
            .iter()
            .find(|e| e.source_uid == 11 && e.target_uid == 1)
            .expect("edge 11 -> 月蚀仪式 present");
        assert!(
            e11_eclipse.activation_condition.contains("满月之夜"),
            "omitted activation_condition must preserve local condition: {e11_eclipse:?}"
        );
        assert!(!e11_eclipse.is_auto_expandable_in_closure());

        let e11_blood = deps
            .iter()
            .find(|e| e.source_uid == 11 && e.target_uid == 4)
            .expect("edge 11 -> 血月仪式 present");
        assert!(
            e11_blood.has_activation_condition(),
            "null activation_condition must preserve local condition: {e11_blood:?}"
        );
        assert!(!e11_blood.is_auto_expandable_in_closure());

        // Source 11 -> 暗影仪式: null activation_condition must NEVER unsuppress local Negated edge!
        let e11_shadow = deps
            .iter()
            .find(|e| e.source_uid == 11 && e.target_uid == 2)
            .expect("edge 11 -> 暗影仪式 present");
        assert_eq!(e11_shadow.polarity, DependencyPolarity::Negated);
        assert!(e11_shadow.is_suppressed_in_closure());
        assert!(!e11_shadow.is_auto_expandable_in_closure());

        // Source 12 -> 月蚀仪式: explicit valid `polarity: "positive"` + explicit `activation_condition: ""`
        // still retains authoritative override as unconditional auto-expandable LlmCompiled edge.
        let e12_eclipse = deps
            .iter()
            .find(|e| e.source_uid == 12 && e.target_uid == 1)
            .expect("edge 12 -> 月蚀仪式 present");
        assert_eq!(
            e12_eclipse.resolution_source,
            EdgeResolutionSource::LlmCompiled
        );
        assert_eq!(e12_eclipse.polarity, DependencyPolarity::Positive);
        assert!(!e12_eclipse.has_activation_condition());
        assert!(e12_eclipse.is_auto_expandable_in_closure());
    }

    #[tokio::test]
    async fn incremental_rebuild_preserves_cached_llm_aliases_and_deps_when_body_loaded_for_cache_verification()
     {
        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let book = "缓存校验保留LLM别名与边书";

        // Entry A (uid=1): long foreground entry compiled by LLM with an LLM-only alias ("星环密教")
        // and an LLM-only dependency edge targeting Entry C ("秘银圣殿", NOT mentioned in A's prose).
        // `extra_raw_json` ("direct" policy) keeps Entry A eligible for semantic graph while
        // forcing Stage 3 to load Entry A's body for cache verification (`loaded_cached_entries`).
        let entry_a_content = format!(
            "苍穹议会是负责观测星轨与维持旧世界秩序的古老组织。\n{}",
            "议会成员长年驻守在高原天文台，以星盘推演季节与潮汐变化，并向各地学派发布历法公告。"
                .repeat(18)
        );
        let mut entry_a =
            make_test_entry(book, 1, "苍穹议会", &["苍穹议会"], &entry_a_content, false);
        entry_a.extra_raw_json = r#"{"world_compiler_policy":"direct"}"#.to_string();
        assert!(entry_a.token_count > super::LLM_UPGRADE_TOKEN_THRESHOLD);

        let entry_b = make_test_entry(
            book,
            2,
            "白塔学徒",
            &["白塔学徒"],
            "白塔学徒负责抄录议会的日常观星记录。",
            false,
        );
        let entry_c = make_test_entry(
            book,
            3,
            "秘银圣殿",
            &["秘银圣殿"],
            "秘银圣殿位于雪山之巅，封存着失落的星辰典籍。",
            false,
        );

        wi_repo
            .put_book(
                book,
                1,
                vec![entry_a.clone(), entry_b.clone(), entry_c.clone()],
            )
            .await;

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());

        let llm = InlineMockCompilerLlm {
            calls: AtomicUsize::new(0),
            gate: None,
            entered: None,
            fail_always: false,
            handler: Arc::new(|req| {
                let parsed: serde_json::Value = serde_json::from_str(&req.user_prompt).unwrap();
                let unit_id = parsed["units"][0]["unit_id"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                let resp = serde_json::json!({
                    "core_card": "苍穹议会（星环密教）观测星轨并关联秘银圣殿。",
                    "disambiguation_hints": ["苍穹议会", "星环密教"],
                    "aliases": ["星环密教"],
                    "units": [{
                        "unit_id": unit_id,
                        "title": "苍穹议会 · 组织概览",
                        "compact_text": "苍穹议会负责观星并秘密维护秘银圣殿。"
                    }],
                    "triples": [],
                    "dependencies": [{
                        "target": "秘银圣殿",
                        "source_unit_id": unit_id,
                        "relation": "requires",
                        "polarity": "positive",
                        "confidence": 0.91,
                        "activation_confidence": 0.90,
                        "activation_condition": ""
                    }]
                });
                Ok(super::super::CompilerLlmResponse {
                    text: resp.to_string(),
                    prompt_tokens: 150,
                    completion_tokens: 75,
                })
            }),
        };

        // Step 1: Initial compile upgrades Entry A via LLM and persists LLM alias + LLM edge.
        let r1 = service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    use_llm: true,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                Some(&llm),
            )
            .await
            .expect("initial LLM compile succeeds");
        assert_eq!(r1.entries_compiled_llm, 1);
        assert_eq!(llm.calls.load(Ordering::SeqCst), 1);

        let aliases_initial = compiler_repo
            .list_compiled_entity_aliases(&[book.to_string()])
            .await
            .unwrap();
        assert!(
            aliases_initial
                .iter()
                .any(|a| a.uid == 1 && a.alias_source == "llm" && a.alias_raw == "星环密教"),
            "initial compile must persist Entry A's LLM alias: {aliases_initial:?}"
        );
        let deps_initial = compiler_repo
            .list_compiled_dependencies(&[book.to_string()])
            .await
            .unwrap();
        assert!(
            deps_initial.iter().any(|d| d.source_uid == 1
                && d.target_uid == 3
                && d.resolution_source == EdgeResolutionSource::LlmCompiled),
            "initial compile must persist Entry A's LlmCompiled edge: {deps_initial:?}"
        );

        // Step 2: Mutate sibling Entry B while leaving Entry A untouched. Because Entry A carries
        // `extra_raw_json`, `is_header_fresh` is conservative and Stage 3 loads Entry A's body
        // for cache verification (`loaded_cached_entries`), while Entry C stays header-fresh
        // (exercising the incremental `try_build_incremental_book_plan` path).
        let entry_b_mutated = make_test_entry(
            book,
            2,
            "白塔学徒",
            &["白塔学徒"],
            "白塔学徒现已升任观星记录员，负责整理高原天文台档案。",
            false,
        );
        wi_repo.reset_counts();
        wi_repo
            .put_book(
                book,
                2,
                vec![entry_a.clone(), entry_b_mutated, entry_c.clone()],
            )
            .await;

        let r2 = service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    use_llm: true,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                Some(&llm),
            )
            .await
            .expect("incremental rebuild succeeds");
        assert_eq!(r2.entries_compiled_llm, 0);
        assert_eq!(r2.entries_skipped_cached, 2);
        assert_eq!(
            llm.calls.load(Ordering::SeqCst),
            1,
            "Entry A must NOT be recompiled with LLM when its content is unchanged"
        );
        assert!(
            wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst) > 0,
            "incremental path must have loaded Entry A's body for cache verification"
        );
        assert!(
            wi_repo
                .get_entries_by_keys_total_keys
                .load(Ordering::SeqCst)
                >= 2,
            "incremental path must have fetched both Entry A (cache verify) and Entry B (mutated)"
        );

        let aliases_after_inc = compiler_repo
            .list_compiled_entity_aliases(&[book.to_string()])
            .await
            .unwrap();
        assert!(
            aliases_after_inc
                .iter()
                .any(|a| a.uid == 1 && a.alias_source == "llm" && a.alias_raw == "星环密教"),
            "incremental rebuild with cache-verified loaded body must preserve Entry A's LLM alias: {aliases_after_inc:?}"
        );
        let deps_after_inc = compiler_repo
            .list_compiled_dependencies(&[book.to_string()])
            .await
            .unwrap();
        assert!(
            deps_after_inc.iter().any(|d| d.source_uid == 1
                && d.target_uid == 3
                && d.resolution_source == EdgeResolutionSource::LlmCompiled),
            "incremental rebuild with cache-verified loaded body must preserve Entry A's LlmCompiled edge: {deps_after_inc:?}"
        );

        // Step 3: Force full-book fallback (`dirty_headers.len() == headers.len()`) by mutating
        // both Entry B and Entry C while Entry A remains unchanged — EVERY entry body is loaded
        // via `build_full_book_plan`, yet Entry A is still cached (`loaded_cached_entries`) and
        // NOT recompiled.
        let entry_b_mutated_2 = make_test_entry(
            book,
            2,
            "白塔学徒",
            &["白塔学徒"],
            "白塔学徒调任星盘校准员，协助校准南塔观测仪。",
            false,
        );
        let entry_c_mutated = make_test_entry(
            book,
            3,
            "秘银圣殿",
            &["秘银圣殿"],
            "秘银圣殿位于雪山之巅，新增了冬季冰封期的防卫铭文。",
            false,
        );
        wi_repo.reset_counts();
        wi_repo
            .put_book(book, 3, vec![entry_a, entry_b_mutated_2, entry_c_mutated])
            .await;

        let r3 = service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    use_llm: true,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                Some(&llm),
            )
            .await
            .expect("full-book fallback rebuild succeeds");
        assert_eq!(r3.entries_compiled_llm, 0);
        assert_eq!(r3.entries_skipped_cached, 1);
        assert_eq!(llm.calls.load(Ordering::SeqCst), 1);
        assert!(
            wi_repo.list_entries_calls.load(Ordering::SeqCst) > 0,
            "full-book fallback must have loaded all entry bodies"
        );

        let aliases_after_full = compiler_repo
            .list_compiled_entity_aliases(&[book.to_string()])
            .await
            .unwrap();
        assert!(
            aliases_after_full
                .iter()
                .any(|a| a.uid == 1 && a.alias_source == "llm" && a.alias_raw == "星环密教"),
            "full-book fallback rebuild must preserve Entry A's LLM alias: {aliases_after_full:?}"
        );
        let deps_after_full = compiler_repo
            .list_compiled_dependencies(&[book.to_string()])
            .await
            .unwrap();
        assert!(
            deps_after_full.iter().any(|d| d.source_uid == 1
                && d.target_uid == 3
                && d.resolution_source == EdgeResolutionSource::LlmCompiled),
            "full-book fallback rebuild must preserve Entry A's LlmCompiled edge: {deps_after_full:?}"
        );
    }

    #[tokio::test]
    async fn empty_llm_json_stays_local_heuristic_and_retries_cleanly() {
        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let book = "空JSON不升级重试书";

        let long_entry = make_test_entry(
            book,
            1,
            "风暴灯塔",
            &["风暴灯塔"],
            &"风暴灯塔矗立在北海断崖之上，以共鸣水晶指引航船穿越暗礁与风暴群岛，由守灯人世代值守。"
                .repeat(18),
            false,
        );
        assert!(long_entry.token_count > super::LLM_UPGRADE_TOKEN_THRESHOLD);
        wi_repo.put_book(book, 1, vec![long_entry]).await;

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());

        // Attempt 1: LLM returns `{}` — must NOT upgrade to `LlmCompiled`.
        let empty_obj_llm = InlineMockCompilerLlm {
            calls: AtomicUsize::new(0),
            gate: None,
            entered: None,
            fail_always: false,
            handler: Arc::new(|_| {
                Ok(super::super::CompilerLlmResponse {
                    text: "{}".to_string(),
                    prompt_tokens: 80,
                    completion_tokens: 2,
                })
            }),
        };
        let r1 = service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    use_llm: true,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                Some(&empty_obj_llm),
            )
            .await
            .expect("empty {} compile does not crash");
        assert_eq!(r1.entries_compiled_llm, 0);
        assert_eq!(r1.entries_compiled_local, 1);
        assert!(
            r1.diagnostics
                .iter()
                .any(|d| d.contains("empty_enrichment")),
            "expected empty_enrichment diagnostic, got {:?}",
            r1.diagnostics
        );
        let after_r1 = compiler_repo
            .list_compiled_entries(&[book.to_string()])
            .await
            .unwrap();
        assert_eq!(
            after_r1[0].compiler_mode,
            tt_domain::models::world_info::compiler::CompilerSourceMode::LocalHeuristic
        );

        // Attempt 2: LLM returns `{"units":[],"triples":[],"dependencies":[]}` — must retry and
        // still stay `LocalHeuristic` with `empty_enrichment` diagnostic.
        let empty_arrays_llm = InlineMockCompilerLlm {
            calls: AtomicUsize::new(0),
            gate: None,
            entered: None,
            fail_always: false,
            handler: Arc::new(|_| {
                Ok(super::super::CompilerLlmResponse {
                    text: r#"{"units":[],"triples":[],"dependencies":[]}"#.to_string(),
                    prompt_tokens: 85,
                    completion_tokens: 10,
                })
            }),
        };
        let r2 = service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    use_llm: true,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                Some(&empty_arrays_llm),
            )
            .await
            .expect("empty arrays retry compile does not crash");
        assert_eq!(empty_arrays_llm.calls.load(Ordering::SeqCst), 1);
        assert_eq!(r2.entries_compiled_llm, 0);
        assert!(
            r2.diagnostics
                .iter()
                .any(|d| d.contains("empty_enrichment")),
            "expected empty_enrichment diagnostic on empty arrays, got {:?}",
            r2.diagnostics
        );
        let after_r2 = compiler_repo
            .list_compiled_entries(&[book.to_string()])
            .await
            .unwrap();
        assert_eq!(
            after_r2[0].compiler_mode,
            tt_domain::models::world_info::compiler::CompilerSourceMode::LocalHeuristic
        );

        // Attempt 3: Subsequent compile with usable semantic enrichment retries and upgrades cleanly!
        let valid_llm = InlineMockCompilerLlm {
            calls: AtomicUsize::new(0),
            gate: None,
            entered: None,
            fail_always: false,
            handler: Arc::new(|req| {
                let parsed: serde_json::Value = serde_json::from_str(&req.user_prompt).unwrap();
                let unit_id = parsed["units"][0]["unit_id"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                Ok(super::super::CompilerLlmResponse {
                    text: serde_json::json!({
                        "core_card": "风暴灯塔以共鸣水晶指引北海航船。",
                        "disambiguation_hints": ["风暴灯塔", "共鸣水晶"],
                        "units": [{
                            "unit_id": unit_id,
                            "title": "风暴灯塔 · 导航机制",
                            "compact_text": "共鸣水晶指引航船穿越北海暗礁。"
                        }],
                        "triples": [],
                        "dependencies": []
                    })
                    .to_string(),
                    prompt_tokens: 110,
                    completion_tokens: 48,
                })
            }),
        };
        let r3 = service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    use_llm: true,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                Some(&valid_llm),
            )
            .await
            .expect("valid retry compile succeeds");
        assert_eq!(valid_llm.calls.load(Ordering::SeqCst), 1);
        assert_eq!(r3.entries_compiled_llm, 1);
        let after_r3 = compiler_repo
            .list_compiled_entries(&[book.to_string()])
            .await
            .unwrap();
        assert_eq!(
            after_r3[0].compiler_mode,
            tt_domain::models::world_info::compiler::CompilerSourceMode::LlmCompiled
        );
    }

    #[test]
    fn deduplicate_and_sort_candidate_edges_is_order_invariant_across_multi_llm_and_local_candidates()
     {
        use super::{
            CandidateCompiledEdge, LlmEdgeSemanticProvenance, deduplicate_and_sort_candidate_edges,
        };
        use tt_domain::models::world_info::compiler::{
            CompiledDependencyEdge, DependencyPolarity, DependencyRelation, EdgeResolutionSource,
        };

        let make_edge = |polarity: DependencyPolarity,
                         confidence: f32,
                         activation_confidence: f32,
                         activation_condition: &str,
                         resolution_source: EdgeResolutionSource,
                         matched_mention: &str| {
            CompiledDependencyEdge {
                source_book: "BookOrder".to_string(),
                source_uid: 10,
                source_unit_id: "BookOrder#10#u01".to_string(),
                target_book: "BookOrder".to_string(),
                target_uid: 1,
                target_unit_id: "BookOrder#1#u01".to_string(),
                relation: DependencyRelation::Triggers,
                polarity,
                confidence,
                activation_confidence,
                activation_condition: activation_condition.to_string(),
                resolution_source,
                matched_mention: matched_mention.to_string(),
            }
        };

        // Case 1: One local conditional edge + TWO LLM edges on the same 6-tuple key that BOTH
        // omit `activation_condition` (confidence 0.90 vs 0.99). ALL 6 permutations must produce
        // the exact same edge: confidence 0.99, preserved local condition, NOT auto-expandable!
        let local_cond = CandidateCompiledEdge::local(make_edge(
            DependencyPolarity::Positive,
            0.90,
            0.72,
            "只有在满月之夜",
            EdgeResolutionSource::ExactAlias,
            "月蚀仪式",
        ));
        let omitted_prov = LlmEdgeSemanticProvenance {
            polarity_valid: true,
            activation_confidence_provided: false,
            activation_condition_provided: false,
        };
        let llm_low = CandidateCompiledEdge::llm(
            make_edge(
                DependencyPolarity::Positive,
                0.90,
                0.90,
                "",
                EdgeResolutionSource::LlmCompiled,
                "月蚀仪式",
            ),
            omitted_prov,
        );
        let llm_high = CandidateCompiledEdge::llm(
            make_edge(
                DependencyPolarity::Positive,
                0.99,
                0.99,
                "",
                EdgeResolutionSource::LlmCompiled,
                "月蚀",
            ),
            omitted_prov,
        );

        let permutations = [
            vec![local_cond.clone(), llm_low.clone(), llm_high.clone()],
            vec![local_cond.clone(), llm_high.clone(), llm_low.clone()],
            vec![llm_low.clone(), llm_high.clone(), local_cond.clone()],
            vec![llm_high.clone(), llm_low.clone(), local_cond.clone()],
            vec![llm_low.clone(), local_cond.clone(), llm_high.clone()],
            vec![llm_high.clone(), local_cond.clone(), llm_low.clone()],
        ];
        let mut baseline: Option<CompiledDependencyEdge> = None;
        for (idx, perm) in permutations.into_iter().enumerate() {
            let deduped = deduplicate_and_sort_candidate_edges(perm);
            assert_eq!(deduped.len(), 1, "perm {idx} should fold to 1 edge");
            let edge = &deduped[0];
            assert_eq!(edge.resolution_source, EdgeResolutionSource::LlmCompiled);
            assert_eq!(edge.polarity, DependencyPolarity::Positive);
            assert!(
                (edge.confidence - 0.99).abs() < 1e-5,
                "perm {idx} expected conf 0.99, got {edge:?}"
            );
            assert!(
                edge.activation_condition.contains("满月之夜"),
                "perm {idx} dropped local condition: {edge:?}"
            );
            assert!(
                edge.activation_confidence <= 0.72 + 1e-5,
                "perm {idx} should inherit capped local activation_confidence: {edge:?}"
            );
            assert!(
                !edge.is_auto_expandable_in_closure(),
                "perm {idx} must NOT flatten conditional edge to auto-expandable: {edge:?}"
            );
            if let Some(ref expected) = baseline {
                assert_eq!(
                    edge, expected,
                    "perm {idx} diverged from permutation 0 baseline"
                );
            } else {
                baseline = Some(edge.clone());
            }
        }

        // Case 2: Semantically complete explicit conditional LLM edge (0.86) vs higher-confidence
        // omitted-condition LLM edge (0.99) — complete explicit semantics must win in BOTH orders
        // even without a local edge.
        let llm_explicit_cond = CandidateCompiledEdge::llm(
            make_edge(
                DependencyPolarity::Positive,
                0.86,
                0.72,
                "仅在血月升起时",
                EdgeResolutionSource::LlmCompiled,
                "月蚀仪式",
            ),
            LlmEdgeSemanticProvenance::complete(),
        );
        let fwd =
            deduplicate_and_sort_candidate_edges(vec![llm_explicit_cond.clone(), llm_high.clone()]);
        let rev =
            deduplicate_and_sort_candidate_edges(vec![llm_high.clone(), llm_explicit_cond.clone()]);
        assert_eq!(fwd, rev);
        assert_eq!(fwd.len(), 1);
        assert_eq!(fwd[0].activation_condition, "仅在血月升起时");
        assert!(!fwd[0].is_auto_expandable_in_closure());

        // Case 3: Local Negated suppression + TWO incomplete LLM edges (0.90 and 0.99) — local
        // suppression must stay intact in BOTH orders.
        let local_neg = CandidateCompiledEdge::local(make_edge(
            DependencyPolarity::Negated,
            0.90,
            0.05,
            "",
            EdgeResolutionSource::ExactAlias,
            "月蚀仪式",
        ));
        let neg_fwd = deduplicate_and_sort_candidate_edges(vec![
            local_neg.clone(),
            llm_low.clone(),
            llm_high.clone(),
        ]);
        let neg_rev = deduplicate_and_sort_candidate_edges(vec![
            llm_high.clone(),
            llm_low.clone(),
            local_neg.clone(),
        ]);
        assert_eq!(neg_fwd, neg_rev);
        assert_eq!(neg_fwd.len(), 1);
        assert_eq!(neg_fwd[0].polarity, DependencyPolarity::Negated);
        assert!(neg_fwd[0].is_suppressed_in_closure());
    }

    #[tokio::test]
    async fn compile_books_multi_llm_omitted_condition_edges_preserve_local_condition_in_both_orders()
     {
        use tt_domain::models::world_info::compiler::{DependencyPolarity, EdgeResolutionSource};

        async fn run_with_order(
            first: (&'static str, f32),
            second: (&'static str, f32),
        ) -> CompiledDependencyEdge {
            let wi_repo = Arc::new(CountingWorldInfoRepo::default());
            let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
            let book = "多LLM同键顺序无关书";
            let padding =
                "仪轨档案由古老星象学派保管，用于记录每次星辰交汇的细节与禁忌。".repeat(16);

            let target_eclipse = make_test_entry(
                book,
                1,
                "月蚀仪式",
                &["月蚀仪式", "月蚀"],
                "月蚀仪式会召来深红潮汐。",
                false,
            );
            let source_entry = make_test_entry(
                book,
                10,
                "银匕规则",
                &["银匕"],
                &format!("只有在满月之夜，银匕才会触发月蚀仪式。{padding}"),
                false,
            );
            wi_repo
                .put_book(book, 1, vec![target_eclipse, source_entry])
                .await;

            let llm = InlineMockCompilerLlm {
                calls: AtomicUsize::new(0),
                gate: None,
                entered: None,
                fail_always: false,
                handler: Arc::new(move |req| {
                    let parsed: serde_json::Value = serde_json::from_str(&req.user_prompt).unwrap();
                    let unit_id = parsed["units"][0]["unit_id"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    Ok(super::super::CompilerLlmResponse {
                        text: serde_json::json!({
                            "core_card": "银匕与月蚀仪式的关联规则",
                            "units": [{
                                "unit_id": unit_id,
                                "title": "银匕触发",
                                "compact_text": "只有在满月之夜，银匕才会触发月蚀仪式。"
                            }],
                            "dependencies": [
                                {
                                    "target": first.0,
                                    "source_unit_id": unit_id,
                                    "relation": "triggers",
                                    "polarity": "positive",
                                    "confidence": first.1
                                },
                                {
                                    "target": second.0,
                                    "source_unit_id": unit_id,
                                    "relation": "triggers",
                                    "polarity": "positive",
                                    "confidence": second.1
                                }
                            ]
                        })
                        .to_string(),
                        prompt_tokens: 120,
                        completion_tokens: 70,
                    })
                }),
            };

            let service = WorldCompilerService::new(wi_repo, compiler_repo.clone());
            service
                .compile_books(
                    &[book.to_string()],
                    &CompileBooksOptions {
                        use_llm: true,
                        sync_unit_vectors: false,
                        ..Default::default()
                    },
                    Some(&llm),
                )
                .await
                .expect("compile succeeds");

            let deps = compiler_repo
                .list_compiled_dependencies(&[book.to_string()])
                .await
                .unwrap();
            deps.into_iter()
                .find(|e| e.source_uid == 10 && e.target_uid == 1)
                .expect("edge 10 -> 月蚀仪式 present")
        }

        let dep_low = ("月蚀仪式", 0.90);
        let dep_high = ("月蚀", 0.99);
        let forward = run_with_order(dep_low, dep_high).await;
        let reverse = run_with_order(dep_high, dep_low).await;

        assert_eq!(forward.resolution_source, EdgeResolutionSource::LlmCompiled);
        assert_eq!(forward.polarity, DependencyPolarity::Positive);
        assert!(
            (forward.confidence - 0.99).abs() < 1e-5,
            "forward={forward:?}"
        );
        assert!(
            forward.activation_condition.contains("满月之夜"),
            "forward dropped local condition: {forward:?}"
        );
        assert!(!forward.is_auto_expandable_in_closure());
        assert_eq!(
            forward, reverse,
            "forward [0.90, 0.99] and reverse [0.99, 0.90] MUST yield identical edge"
        );
    }

    struct RoutedMockCompilerLlm {
        route: String,
        calls: AtomicUsize,
        calls_by_uid: std::sync::Mutex<HashMap<i64, usize>>,
        calls_by_batch: std::sync::Mutex<HashMap<(i64, usize), usize>>,
        handler: Arc<InlineMockLlmHandler>,
    }

    impl RoutedMockCompilerLlm {
        fn new(route: &str, handler: Arc<InlineMockLlmHandler>) -> Self {
            Self {
                route: route.to_string(),
                calls: AtomicUsize::new(0),
                calls_by_uid: std::sync::Mutex::new(HashMap::new()),
                calls_by_batch: std::sync::Mutex::new(HashMap::new()),
                handler,
            }
        }

        fn uid_calls(&self, uid: i64) -> usize {
            *self.calls_by_uid.lock().unwrap().get(&uid).unwrap_or(&0)
        }

        fn batch_calls(&self, uid: i64, batch_idx: usize) -> usize {
            *self
                .calls_by_batch
                .lock()
                .unwrap()
                .get(&(uid, batch_idx))
                .unwrap_or(&0)
        }
    }

    #[async_trait]
    impl super::super::WorldCompilerLlmClient for RoutedMockCompilerLlm {
        async fn complete(
            &self,
            request: super::super::CompilerLlmRequest,
        ) -> Result<super::super::CompilerLlmResponse, crate::errors::ApplicationError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&request.user_prompt) {
                let uid = parsed["uid"].as_i64().unwrap_or(-1);
                let batch_idx = parsed["batch_index"].as_u64().unwrap_or(0) as usize;
                *self.calls_by_uid.lock().unwrap().entry(uid).or_default() += 1;
                *self
                    .calls_by_batch
                    .lock()
                    .unwrap()
                    .entry((uid, batch_idx))
                    .or_default() += 1;
            }
            (self.handler)(&request)
        }

        async fn route_identity(&self) -> String {
            self.route.clone()
        }
    }

    #[tokio::test]
    async fn background_llm_invalid_json_backoff_quarantine_sibling_isolation_recovery_and_manual_bypass()
     {
        use super::super::BackgroundLlmGovernanceConfig;
        use std::sync::atomic::AtomicI64;

        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let clock_ms = Arc::new(AtomicI64::new(1_000_000));
        let clock_clone = Arc::clone(&clock_ms);

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
            .with_background_llm_governance_and_clock(
                BackgroundLlmGovernanceConfig {
                    max_entry_attempts: 3,
                    base_backoff_ms: 60_000,
                    max_backoff_ms: 300_000,
                    ..Default::default()
                },
                Arc::new(move || clock_clone.load(Ordering::SeqCst)),
            );
        let local_model = tt_ports::repositories::vector_repository::LocalEmbeddingModel::default();

        // Book A: failing ~506-token entry (uid=1) returning `invalid-json`.
        let book_fail = "后台失败隔离书";
        let failing_body = "未触发的长前景世界书条目，记载银钟塔古老仪轨与星象观察规范，确保超过五百 token 阈值以便稳定触发后台语义编译升级。".repeat(16);
        let entry_fail = make_test_entry(
            book_fail,
            1,
            "银钟塔密档",
            &["银钟塔"],
            &failing_body,
            false,
        );
        assert!(
            entry_fail.token_count >= 400,
            "expected ~500-token entry, got {}",
            entry_fail.token_count
        );
        wi_repo
            .put_book(book_fail, 1, vec![entry_fail.clone()])
            .await;

        // Book B: healthy control ~506-token entry (uid=1) returning valid JSON.
        let book_ok = "后台成功对照书";
        let entry_ok = make_test_entry(book_ok, 1, "翡翠法典", &["翡翠法典"], &failing_body, false);
        wi_repo.put_book(book_ok, 1, vec![entry_ok]).await;

        // Seed initial LocalHeuristic IR (matching chat Step 0).
        service
            .compile_books(
                &[book_fail.to_string(), book_ok.to_string()],
                &CompileBooksOptions {
                    use_llm: false,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();

        let invalid_llm = Arc::new(RoutedMockCompilerLlm::new(
            "route-a",
            Arc::new(|_| {
                Ok(super::super::CompilerLlmResponse {
                    text:
                        "invalid-json-not-a-brace SECRET_LORE_SHOULD_NOT_APPEAR sk-fake-secret-999"
                            .to_string(),
                    prompt_tokens: 420,
                    completion_tokens: 24,
                })
            }),
        ));
        let ok_llm = Arc::new(RoutedMockCompilerLlm::new(
            "route-a",
            Arc::new(|req| {
                let parsed: serde_json::Value = serde_json::from_str(&req.user_prompt).unwrap();
                let uid = parsed["uid"].as_i64().unwrap_or(0);
                let unit_id = parsed["units"][0]["unit_id"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                Ok(super::super::CompilerLlmResponse {
                    text: serde_json::json!({
                        "core_card": format!("条目#{uid}核心摘要"),
                        "units": [{
                            "unit_id": unit_id,
                            "title": format!("条目#{uid}"),
                            "compact_text": "已成功语义编译。"
                        }],
                        "triples": [],
                        "dependencies": []
                    })
                    .to_string(),
                    prompt_tokens: 410,
                    completion_tokens: 45,
                })
            }),
        ));

        // 1) Three consecutive chat turns (5s apart): failing entry MUST be 1/0/0 (not 1/1/1),
        // matching the success control 1/0/0!
        let mut fail_turn_deltas = Vec::new();
        let mut ok_turn_deltas = Vec::new();
        for turn in 0..3 {
            clock_ms.store(1_000_000 + turn * 5_000, Ordering::SeqCst);
            let before_fail = invalid_llm.calls.load(Ordering::SeqCst);
            let mut diags_f = Vec::new();
            let _ = service
                .maybe_schedule_background_llm_compile(
                    &[book_fail.to_string()],
                    local_model,
                    invalid_llm.clone(),
                    &mut diags_f,
                )
                .await;
            service.wait_for_background_llm_compiles().await;
            fail_turn_deltas.push(invalid_llm.calls.load(Ordering::SeqCst) - before_fail);
            for d in &diags_f {
                assert!(
                    !d.contains("SECRET_LORE_SHOULD_NOT_APPEAR") && !d.contains("sk-fake-secret"),
                    "diagnostics leaked secret/body: {d}"
                );
            }

            let before_ok = ok_llm.calls.load(Ordering::SeqCst);
            let mut diags_ok = Vec::new();
            let _ = service
                .maybe_schedule_background_llm_compile(
                    &[book_ok.to_string()],
                    local_model,
                    ok_llm.clone(),
                    &mut diags_ok,
                )
                .await;
            service.wait_for_background_llm_compiles().await;
            ok_turn_deltas.push(ok_llm.calls.load(Ordering::SeqCst) - before_ok);
        }
        assert_eq!(
            fail_turn_deltas,
            vec![1, 0, 0],
            "failing entry must back off 1/0/0"
        );
        assert_eq!(
            ok_turn_deltas,
            vec![1, 0, 0],
            "success control must cache 1/0/0"
        );

        // 2) Same-book sibling scheduling MUST NOT bypass uid=1 isolation!
        // Add sibling uid=2 to `book_fail` and run Step 0 local compile.
        let sibling_entry = make_test_entry(
            book_fail,
            2,
            "白塔契约",
            &["白塔契约"],
            &format!("白塔契约独立条款。{failing_body}"),
            false,
        );
        wi_repo
            .put_book(
                book_fail,
                2,
                vec![entry_fail.clone(), sibling_entry.clone()],
            )
            .await;
        service
            .compile_books(
                &[book_fail.to_string()],
                &CompileBooksOptions {
                    use_llm: false,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();

        // Schedule `book_fail` with `route-a` while uid=1 is still in cooldown:
        // uid=2 MUST upgrade to LlmCompiled, while uid=1 MUST incur ZERO extra LLM calls!
        let mixed_route_a = Arc::new(RoutedMockCompilerLlm::new(
            "route-a",
            Arc::new(|req| {
                let parsed: serde_json::Value = serde_json::from_str(&req.user_prompt).unwrap();
                let uid = parsed["uid"].as_i64().unwrap_or(0);
                if uid == 1 {
                    panic!("sibling scheduling in same book bypassed uid=1 cooldown!");
                }
                let unit_id = parsed["units"][0]["unit_id"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                Ok(super::super::CompilerLlmResponse {
                    text: serde_json::json!({
                        "core_card": "白塔契约摘要",
                        "units": [{
                            "unit_id": unit_id,
                            "title": "白塔契约",
                            "compact_text": "白塔契约已升级。"
                        }],
                        "triples": [],
                        "dependencies": []
                    })
                    .to_string(),
                    prompt_tokens: 390,
                    completion_tokens: 35,
                })
            }),
        ));
        let mut diags_sib = Vec::new();
        let queued_sib = service
            .maybe_schedule_background_llm_compile(
                &[book_fail.to_string()],
                local_model,
                mixed_route_a.clone(),
                &mut diags_sib,
            )
            .await;
        assert_eq!(queued_sib, vec![book_fail.to_string()]);
        service.wait_for_background_llm_compiles().await;
        assert_eq!(mixed_route_a.uid_calls(1), 0, "uid=1 must NOT be called");
        assert_eq!(
            mixed_route_a.uid_calls(2),
            1,
            "sibling uid=2 must be upgraded"
        );
        let entries_after_sib = compiler_repo
            .list_compiled_entries(&[book_fail.to_string()])
            .await
            .unwrap();
        assert_eq!(
            entries_after_sib
                .iter()
                .find(|e| e.uid == 2)
                .unwrap()
                .compiler_mode,
            tt_domain::models::world_info::compiler::CompilerSourceMode::LlmCompiled
        );
        assert_eq!(
            entries_after_sib
                .iter()
                .find(|e| e.uid == 1)
                .unwrap()
                .compiler_mode,
            tt_domain::models::world_info::compiler::CompilerSourceMode::LocalHeuristic
        );

        // Even direct `schedule_background_llm_compile` on `book_fail` MUST NOT bypass uid=1!
        let mut direct_diags = Vec::new();
        let _ = service.schedule_background_llm_compile(
            &[book_fail.to_string()],
            local_model,
            mixed_route_a.clone(),
            &mut direct_diags,
        );
        service.wait_for_background_llm_compiles().await;
        assert_eq!(mixed_route_a.uid_calls(1), 0);

        // 3) Exhaust remaining retries (attempt 2 after +60s, attempt 3 after +120s) -> quarantine!
        clock_ms.store(1_000_000 + 61_000, Ordering::SeqCst);
        let mut diags_a2 = Vec::new();
        service
            .maybe_schedule_background_llm_compile(
                &[book_fail.to_string()],
                local_model,
                invalid_llm.clone(),
                &mut diags_a2,
            )
            .await;
        service.wait_for_background_llm_compiles().await;
        assert_eq!(
            invalid_llm.uid_calls(1),
            2,
            "attempt 2 should run after 60s backoff"
        );

        // Still inside 120s backoff at +61s + 60s = +121s -> skipped.
        clock_ms.store(1_000_000 + 121_000, Ordering::SeqCst);
        let mut diags_mid = Vec::new();
        let q_mid = service
            .maybe_schedule_background_llm_compile(
                &[book_fail.to_string()],
                local_model,
                invalid_llm.clone(),
                &mut diags_mid,
            )
            .await;
        assert!(
            q_mid.is_empty(),
            "attempt 2 backoff is 120s, must still skip at +60s"
        );
        assert_eq!(invalid_llm.uid_calls(1), 2);

        // After 120s backoff expires -> attempt 3 runs, fails, and quarantines uid=1!
        clock_ms.store(1_000_000 + 182_000, Ordering::SeqCst);
        let mut diags_a3 = Vec::new();
        service
            .maybe_schedule_background_llm_compile(
                &[book_fail.to_string()],
                local_model,
                invalid_llm.clone(),
                &mut diags_a3,
            )
            .await;
        service.wait_for_background_llm_compiles().await;
        assert_eq!(
            invalid_llm.uid_calls(1),
            3,
            "attempt 3 should run and quarantine"
        );

        // Even 24 hours later on same content & route-a, quarantined entry MUST stay skipped!
        clock_ms.store(1_000_000 + 86_400_000, Ordering::SeqCst);
        let mut diags_q = Vec::new();
        let q_after_day = service
            .maybe_schedule_background_llm_compile(
                &[book_fail.to_string()],
                local_model,
                invalid_llm.clone(),
                &mut diags_q,
            )
            .await;
        assert!(q_after_day.is_empty());
        assert!(
            diags_q.iter().any(|d| d.contains("quarantined=1")),
            "expected quarantined diagnostic, got {diags_q:?}"
        );
        assert_eq!(invalid_llm.uid_calls(1), 3);

        // 4) Switching model route (`route-a` -> `route-b`) immediately recovers even while
        // `route-a` is quarantined!
        let route_b_fail = Arc::new(RoutedMockCompilerLlm::new(
            "route-b",
            Arc::new(|_| {
                Ok(super::super::CompilerLlmResponse {
                    text: "still-bad-on-route-b".to_string(),
                    prompt_tokens: 300,
                    completion_tokens: 10,
                })
            }),
        ));
        let mut diags_rb = Vec::new();
        let q_rb = service
            .maybe_schedule_background_llm_compile(
                &[book_fail.to_string()],
                local_model,
                route_b_fail.clone(),
                &mut diags_rb,
            )
            .await;
        assert_eq!(q_rb, vec![book_fail.to_string()]);
        service.wait_for_background_llm_compiles().await;
        assert_eq!(
            route_b_fail.uid_calls(1),
            1,
            "switching model route must recover immediately"
        );

        // 5) Editing content fingerprint immediately recovers on `route-a` too!
        let edited_entry_1 = make_test_entry(
            book_fail,
            1,
            "银钟塔密档",
            &["银钟塔"],
            &format!("修订版正文触发新指纹。{failing_body}"),
            false,
        );
        wi_repo
            .put_book(book_fail, 3, vec![edited_entry_1, sibling_entry.clone()])
            .await;
        service
            .compile_books(
                &[book_fail.to_string()],
                &CompileBooksOptions {
                    use_llm: false,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        let mut diags_edit = Vec::new();
        let q_edit = service
            .maybe_schedule_background_llm_compile(
                &[book_fail.to_string()],
                local_model,
                ok_llm.clone(),
                &mut diags_edit,
            )
            .await;
        assert_eq!(q_edit, vec![book_fail.to_string()]);
        service.wait_for_background_llm_compiles().await;
        assert_eq!(
            ok_llm.uid_calls(1),
            2,
            "edited content must recover on route-a (book_ok uid=1 was 1, book_fail uid=1 is 2)"
        );
        let final_entries = compiler_repo
            .list_compiled_entries(&[book_fail.to_string()])
            .await
            .unwrap();
        assert_eq!(
            final_entries
                .iter()
                .find(|e| e.uid == 1)
                .unwrap()
                .compiler_mode,
            tt_domain::models::world_info::compiler::CompilerSourceMode::LlmCompiled
        );

        // 6) Manual `compile_books(use_llm: true)` MUST NEVER be blocked by automatic quarantine!
        let manual_book = "手动重编不受限书";
        let manual_entry =
            make_test_entry(manual_book, 7, "手动条", &["手动条"], &failing_body, false);
        wi_repo.put_book(manual_book, 1, vec![manual_entry]).await;
        service
            .compile_books(
                &[manual_book.to_string()],
                &CompileBooksOptions {
                    use_llm: false,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        // Trigger 1 automatic failure so manual_book#7 enters cooldown on route-a.
        let mut d_man = Vec::new();
        service
            .maybe_schedule_background_llm_compile(
                &[manual_book.to_string()],
                local_model,
                invalid_llm.clone(),
                &mut d_man,
            )
            .await;
        service.wait_for_background_llm_compiles().await;
        assert_eq!(invalid_llm.uid_calls(7), 1);

        // Manual `compile_books` immediately bypasses automatic cooldown and upgrades to LlmCompiled!
        let manual_report = service
            .compile_books(
                &[manual_book.to_string()],
                &CompileBooksOptions {
                    use_llm: true,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                Some(ok_llm.as_ref()),
            )
            .await
            .expect("manual compile succeeds");
        assert_eq!(manual_report.entries_compiled_llm, 1);
        assert_eq!(ok_llm.uid_calls(7), 1);

        // Subsequent automatic check sees persisted LlmCompiled cache -> 0 calls!
        let mut d_after_man = Vec::new();
        let q_after_man = service
            .maybe_schedule_background_llm_compile(
                &[manual_book.to_string()],
                local_model,
                ok_llm.clone(),
                &mut d_after_man,
            )
            .await;
        assert!(q_after_man.is_empty());
        assert_eq!(ok_llm.uid_calls(7), 1);
    }

    #[tokio::test]
    async fn background_llm_multi_batch_partial_failure_reuses_succeeded_batch_with_bounded_cache()
    {
        use super::super::BackgroundLlmGovernanceConfig;
        use std::sync::atomic::AtomicI64;

        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let clock_ms = Arc::new(AtomicI64::new(5_000_000));
        let clock_clone = Arc::clone(&clock_ms);

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
            .with_background_llm_governance_and_clock(
                BackgroundLlmGovernanceConfig {
                    max_entry_attempts: 3,
                    base_backoff_ms: 30_000,
                    max_cached_batches: 2,
                    ..Default::default()
                },
                Arc::new(move || clock_clone.load(Ordering::SeqCst)),
            );
        let local_model = tt_ports::repositories::vector_repository::LocalEmbeddingModel::default();

        // Build a structured entry with 8 distinct sections (>650 tokens total, >40 tokens/section)
        // so `compile_entry_locally` deterministically splits into > MAX_UNITS_PER_LLM_BATCH (6)
        // units -> 2 LLM batches.
        let mut multi_batch_body = String::new();
        for idx in 1..=8 {
            multi_batch_body.push_str(&format!(
                "## 第{idx}章·星塔秘录\n星塔第{idx}层保存着独立的秘银观测装置、星轨日志、守夜轮班表与古代誓约条款，供高阶守望学者按编号归档查阅。{}",
                format!("第{idx}层档案编号 STAR_TOWER_SEC_{idx:02} 详述历代星象异变记录、校准仪器维护规程与秘库封印清点明细，不与其他楼层混编。").repeat(3)
            ));
            multi_batch_body.push_str("\n\n");
        }
        let book = "多批次缓存复用书";
        let entry = make_test_entry(
            book,
            10,
            "星塔全录",
            &["星塔全录"],
            &multi_batch_body,
            false,
        );
        let probe_bundle =
            tt_domain::models::world_info::compiler::compile_entry_locally(&entry, 1);
        assert!(
            probe_bundle.units.len() > super::MAX_UNITS_PER_LLM_BATCH,
            "fixture must produce >1 LLM batch, got {} units",
            probe_bundle.units.len()
        );
        wi_repo.put_book(book, 1, vec![entry]).await;
        service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    use_llm: false,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();

        // Attempt 1: batch 0 succeeds, batch 1 returns invalid-json.
        let fail_batch_1 = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let fail_flag = Arc::clone(&fail_batch_1);
        let llm = Arc::new(RoutedMockCompilerLlm::new(
            "route-multi",
            Arc::new(move |req| {
                let parsed: serde_json::Value = serde_json::from_str(&req.user_prompt).unwrap();
                let batch_idx = parsed["batch_index"].as_u64().unwrap_or(0);
                if batch_idx == 1 && fail_flag.load(Ordering::SeqCst) {
                    return Ok(super::super::CompilerLlmResponse {
                        text: "broken-json-on-batch-1".to_string(),
                        prompt_tokens: 300,
                        completion_tokens: 15,
                    });
                }
                let units: Vec<serde_json::Value> = parsed["units"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|u| {
                        let uid_str = u["unit_id"].as_str().unwrap_or("").to_string();
                        serde_json::json!({
                            "unit_id": uid_str,
                            "title": format!("已升级批次{batch_idx}"),
                            "compact_text": format!("批次{batch_idx}已由离线LLM蒸馏。")
                        })
                    })
                    .collect();
                Ok(super::super::CompilerLlmResponse {
                    text: serde_json::json!({
                        "core_card": "星塔全录总览",
                        "units": units,
                        "triples": [],
                        "dependencies": []
                    })
                    .to_string(),
                    prompt_tokens: 350,
                    completion_tokens: 90,
                })
            }),
        ));

        let mut diags1 = Vec::new();
        service
            .maybe_schedule_background_llm_compile(
                &[book.to_string()],
                local_model,
                llm.clone(),
                &mut diags1,
            )
            .await;
        service.wait_for_background_llm_compiles().await;
        assert_eq!(llm.batch_calls(10, 0), 1);
        assert_eq!(llm.batch_calls(10, 1), 1);
        let snap1 = service.background_llm_governance_snapshot();
        assert_eq!(snap1.total_failed_entries, 1);
        assert_eq!(
            snap1.active_batch_cache_entries, 1,
            "succeeded batch 0 must remain cached for retry"
        );

        // Attempt 2 after backoff expires: batch 0 MUST reuse bounded memory cache (0 LLM calls!),
        // only batch 1 runs and upgrades the full entry to LlmCompiled, then clears batch cache!
        fail_batch_1.store(false, Ordering::SeqCst);
        clock_ms.store(5_000_000 + 31_000, Ordering::SeqCst);
        let mut diags2 = Vec::new();
        service
            .maybe_schedule_background_llm_compile(
                &[book.to_string()],
                local_model,
                llm.clone(),
                &mut diags2,
            )
            .await;
        service.wait_for_background_llm_compiles().await;

        assert_eq!(
            llm.batch_calls(10, 0),
            1,
            "batch 0 MUST NOT be re-billed on retry"
        );
        assert_eq!(llm.batch_calls(10, 1), 2, "only batch 1 should be retried");

        let snap2 = service.background_llm_governance_snapshot();
        assert_eq!(snap2.total_batch_cache_hits, 1);
        assert_eq!(snap2.total_succeeded_entries, 1);
        assert_eq!(
            snap2.active_batch_cache_entries, 0,
            "persisted LlmCompiled entry must release its temporary batch cache"
        );
        let persisted = compiler_repo
            .list_compiled_entries(&[book.to_string()])
            .await
            .unwrap();
        assert_eq!(
            persisted[0].compiler_mode,
            tt_domain::models::world_info::compiler::CompilerSourceMode::LlmCompiled
        );

        // Verify bounded cache eviction when `max_cached_batches = 2` is exceeded by 3 partial entries.
        let mut entries_bound = Vec::new();
        for uid in 21..=23 {
            entries_bound.push(make_test_entry(
                "缓存有界书",
                uid,
                &format!("长条{uid}"),
                &[&format!("长条{uid}")],
                &multi_batch_body,
                false,
            ));
        }
        wi_repo.put_book("缓存有界书", 1, entries_bound).await;
        service
            .compile_books(
                &["缓存有界书".to_string()],
                &CompileBooksOptions {
                    use_llm: false,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        fail_batch_1.store(true, Ordering::SeqCst);
        let mut diags_bound = Vec::new();
        service
            .maybe_schedule_background_llm_compile(
                &["缓存有界书".to_string()],
                local_model,
                llm.clone(),
                &mut diags_bound,
            )
            .await;
        service.wait_for_background_llm_compiles().await;
        let snap_bound = service.background_llm_governance_snapshot();
        assert!(
            snap_bound.active_batch_cache_entries <= 2,
            "batch cache MUST respect max_cached_batches=2, got {}",
            snap_bound.active_batch_cache_entries
        );
    }

    #[tokio::test]
    async fn background_llm_independent_budget_defers_without_failure_penalty_and_tracks_estimates_safely()
     {
        use super::super::BackgroundLlmGovernanceConfig;
        use std::sync::atomic::AtomicI64;

        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let clock_ms = Arc::new(AtomicI64::new(9_000_000));
        let clock_clone = Arc::clone(&clock_ms);

        // Tight independent background budgets: 1 call per run, 2 calls per 10-min window.
        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
            .with_background_llm_governance_and_clock(
                BackgroundLlmGovernanceConfig {
                    max_calls_per_run: 1,
                    max_tokens_per_run: 20_000,
                    window_ms: 600_000,
                    max_calls_per_window: 2,
                    max_tokens_per_window: 40_000,
                    ..Default::default()
                },
                Arc::new(move || clock_clone.load(Ordering::SeqCst)),
            );
        let local_model = tt_ports::repositories::vector_repository::LocalEmbeddingModel::default();
        let book = "后台独立预算书";
        let body = "记录独立后台预算治理验证的长世界书正文片段，确保超过升级阈值。".repeat(18);
        wi_repo
            .put_book(
                book,
                1,
                vec![
                    make_test_entry(book, 1, "预算条甲", &["预算条甲"], &body, false),
                    make_test_entry(book, 2, "预算条乙", &["预算条乙"], &body, false),
                    make_test_entry(book, 3, "预算条丙", &["预算条丙"], &body, false),
                ],
            )
            .await;
        service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    use_llm: false,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();

        // Provider omits usage (`prompt_tokens=0, completion_tokens=0`) to verify estimated fallback
        // accounting is explicitly flagged (`accounting_has_estimates == true`).
        let llm = Arc::new(RoutedMockCompilerLlm::new(
            "route-budget",
            Arc::new(|req| {
                let parsed: serde_json::Value = serde_json::from_str(&req.user_prompt).unwrap();
                let unit_id = parsed["units"][0]["unit_id"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                Ok(super::super::CompilerLlmResponse {
                    text: serde_json::json!({
                        "core_card": "预算条目摘要",
                        "units": [{
                            "unit_id": unit_id,
                            "title": "预算条目",
                            "compact_text": "预算条蒸馏文本。"
                        }],
                        "triples": [],
                        "dependencies": []
                    })
                    .to_string(),
                    prompt_tokens: 0,
                    completion_tokens: 0,
                })
            }),
        ));

        // Run 1: per-run cap = 1 -> upgrades 1 entry, defers remaining 2 WITHOUT recording failures!
        let mut d1 = Vec::new();
        let q1 = service
            .maybe_schedule_background_llm_compile(
                &[book.to_string()],
                local_model,
                llm.clone(),
                &mut d1,
            )
            .await;
        assert_eq!(q1, vec![book.to_string()]);
        service.wait_for_background_llm_compiles().await;
        assert_eq!(llm.calls.load(Ordering::SeqCst), 1);

        let snap1 = service.background_llm_governance_snapshot();
        assert_eq!(snap1.total_llm_calls, 1);
        assert_eq!(snap1.total_succeeded_entries, 1);
        assert_eq!(
            snap1.total_failed_entries, 0,
            "budget deferral MUST NOT count as failure"
        );
        assert_eq!(
            snap1.active_failure_entries, 0,
            "budget deferral MUST NOT trigger backoff"
        );
        assert!(snap1.total_deferred_budget_entries >= 2);
        assert_eq!(snap1.reported_prompt_tokens, 0);
        assert_eq!(snap1.reported_completion_tokens, 0);
        assert!(snap1.estimated_prompt_tokens > 0);
        assert!(snap1.estimated_completion_tokens > 0);
        assert!(snap1.accounting_has_estimates);
        assert_eq!(
            snap1.total_budget_tokens_charged,
            snap1.estimated_prompt_tokens + snap1.estimated_completion_tokens
        );

        // Run 2 (immediately, same timestamp): deferred entries were NOT backed off, so 2nd entry upgrades!
        let mut d2 = Vec::new();
        let q2 = service
            .maybe_schedule_background_llm_compile(
                &[book.to_string()],
                local_model,
                llm.clone(),
                &mut d2,
            )
            .await;
        assert_eq!(q2, vec![book.to_string()]);
        service.wait_for_background_llm_compiles().await;
        assert_eq!(llm.calls.load(Ordering::SeqCst), 2);
        let snap2 = service.background_llm_governance_snapshot();
        assert_eq!(snap2.total_succeeded_entries, 2);
        assert_eq!(snap2.total_failed_entries, 0);
        assert_eq!(snap2.window_calls_used, 2);

        // Run 3 (still inside window): window call cap (2/2) defers BEFORE spawning -> 0 calls, 0 failures!
        let mut d3 = Vec::new();
        let q3 = service
            .maybe_schedule_background_llm_compile(
                &[book.to_string()],
                local_model,
                llm.clone(),
                &mut d3,
            )
            .await;
        assert!(q3.is_empty(), "window cap exhausted must defer scheduling");
        assert!(
            d3.iter()
                .any(|d| d.contains("background_llm_compile_deferred")
                    && d.contains("window_calls_cap")),
            "expected window_calls_cap deferral diagnostic, got {d3:?}"
        );
        assert!(
            d3.iter()
                .any(|d| d.contains("background_llm_usage:") && d.contains("est_used=true")),
            "expected safe usage diagnostic marking estimates, got {d3:?}"
        );
        assert_eq!(llm.calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            service
                .background_llm_governance_snapshot()
                .total_failed_entries,
            0
        );

        // Run 4 (after rolling window expires): 3rd entry automatically resumes and completes!
        clock_ms.store(9_000_000 + 601_000, Ordering::SeqCst);
        let mut d4 = Vec::new();
        let q4 = service
            .maybe_schedule_background_llm_compile(
                &[book.to_string()],
                local_model,
                llm.clone(),
                &mut d4,
            )
            .await;
        assert_eq!(q4, vec![book.to_string()]);
        service.wait_for_background_llm_compiles().await;
        assert_eq!(llm.calls.load(Ordering::SeqCst), 3);
        let snap4 = service.background_llm_governance_snapshot();
        assert_eq!(snap4.total_succeeded_entries, 3);
        assert_eq!(snap4.total_failed_entries, 0);
    }

    #[tokio::test]
    async fn background_llm_budget_reservation_covers_full_request_max_tokens_and_defers_cleanly_at_2550()
     {
        use super::super::BackgroundLlmGovernanceConfig;
        use std::sync::atomic::AtomicI64;

        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let clock_ms = Arc::new(AtomicI64::new(12_000_000));
        let clock_clone = Arc::clone(&clock_ms);

        let book = "预占全额MaxTokens预算书";
        let body = "银月秘录详载星象观测仪式与古老法典条目，用以构造约五百 token 的长世界书条目，结合系统提示词使预估输入约一千四百余 token。".repeat(14);
        let entry = make_test_entry(book, 1, "银月秘录", &["银月秘录"], &body, false);
        wi_repo.put_book(book, 1, vec![entry]).await;

        // Seed LocalHeuristic IR first.
        let seed_service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());
        seed_service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    use_llm: false,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();

        // Case 1: Reproduce exact tight budget `max_tokens_per_run = max_tokens_per_window = 2550`
        // where `estimated_prompt_tokens (~1428) + request.max_tokens (2400) > 2550`.
        // Must clean-defer with ZERO LLM calls and ZERO failure/quarantine penalty (never admit
        // on a 600-token under-reservation only to settle at 3428!).
        let service_tight = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
            .with_background_llm_governance_and_clock(
                BackgroundLlmGovernanceConfig {
                    max_calls_per_run: 4,
                    max_tokens_per_run: 2_550,
                    max_calls_per_window: 8,
                    max_tokens_per_window: 2_550,
                    ..Default::default()
                },
                Arc::new(move || clock_clone.load(Ordering::SeqCst)),
            );
        let local_model = tt_ports::repositories::vector_repository::LocalEmbeddingModel::default();

        let large_completion_llm = Arc::new(RoutedMockCompilerLlm::new(
            "route-2550",
            Arc::new(|req| {
                let parsed: serde_json::Value = serde_json::from_str(&req.user_prompt).unwrap();
                let unit_id = parsed["units"][0]["unit_id"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                Ok(super::super::CompilerLlmResponse {
                    text: serde_json::json!({
                        "core_card": "银月秘录核心摘要",
                        "units": [{
                            "unit_id": unit_id,
                            "title": "银月秘录",
                            "compact_text": "星象观测仪式与古老法典规范。"
                        }],
                        "triples": [],
                        "dependencies": []
                    })
                    .to_string(),
                    prompt_tokens: 1_428,
                    completion_tokens: 2_000,
                })
            }),
        ));

        let mut d_tight = Vec::new();
        let _ = service_tight
            .maybe_schedule_background_llm_compile(
                &[book.to_string()],
                local_model,
                large_completion_llm.clone(),
                &mut d_tight,
            )
            .await;
        service_tight.wait_for_background_llm_compiles().await;

        assert_eq!(
            large_completion_llm.calls.load(Ordering::SeqCst),
            0,
            "2550 token budget cannot fit est_prompt + request.max_tokens(2400); must clean-defer with 0 LLM calls"
        );
        let snap_tight = service_tight.background_llm_governance_snapshot();
        assert_eq!(snap_tight.total_llm_calls, 0);
        assert_eq!(snap_tight.total_budget_tokens_charged, 0);
        assert_eq!(
            snap_tight.total_failed_entries, 0,
            "budget deferral MUST NOT be counted as failure"
        );
        assert_eq!(
            snap_tight.active_failure_entries, 0,
            "budget deferral MUST NOT trigger failure backoff/quarantine"
        );
        assert_eq!(snap_tight.total_deferred_budget_entries, 1);
        assert_eq!(snap_tight.total_deferred_budget_batches, 1);

        // Case 2: When budget covers `estimated_prompt_tokens + request.max_tokens (2400)`,
        // the request is admitted and settles within budget even with a 2000-token completion!
        let clock_ok = Arc::new(AtomicI64::new(12_000_000));
        let clock_ok_clone = Arc::clone(&clock_ok);
        let service_fit = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
            .with_background_llm_governance_and_clock(
                BackgroundLlmGovernanceConfig {
                    max_calls_per_run: 4,
                    max_tokens_per_run: 4_500,
                    max_calls_per_window: 8,
                    max_tokens_per_window: 4_500,
                    ..Default::default()
                },
                Arc::new(move || clock_ok_clone.load(Ordering::SeqCst)),
            );

        let mut d_fit = Vec::new();
        let q_fit = service_fit
            .maybe_schedule_background_llm_compile(
                &[book.to_string()],
                local_model,
                large_completion_llm.clone(),
                &mut d_fit,
            )
            .await;
        assert_eq!(q_fit, vec![book.to_string()]);
        service_fit.wait_for_background_llm_compiles().await;

        assert_eq!(large_completion_llm.calls.load(Ordering::SeqCst), 1);
        let snap_fit = service_fit.background_llm_governance_snapshot();
        assert_eq!(snap_fit.total_llm_calls, 1);
        assert_eq!(snap_fit.total_succeeded_entries, 1);
        assert_eq!(snap_fit.total_failed_entries, 0);
        assert_eq!(snap_fit.reported_prompt_tokens, 1_428);
        assert_eq!(snap_fit.reported_completion_tokens, 2_000);
        assert_eq!(snap_fit.total_budget_tokens_charged, 3_428);
        assert!(snap_fit.total_budget_tokens_charged <= 4_500);
        assert!(!snap_fit.accounting_has_estimates);
    }

    #[tokio::test]
    async fn background_llm_run_cap_short_circuits_subsequent_books_and_bounds_deferral_diagnostics()
     {
        use super::super::BackgroundLlmGovernanceConfig;
        use std::sync::atomic::AtomicI64;

        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let clock_ms = Arc::new(AtomicI64::new(15_000_000));
        let clock_clone = Arc::clone(&clock_ms);

        let book_a = "背景短路主书A";
        let book_b = "背景短路大词典B";
        let long_body = "古老档案详述各域法则、仪轨脉络、城邦谱系与器物工艺细节，用于确保条目长度超过后台语义升级阈值。".repeat(16);

        let entries_a: Vec<WorldEntry> = (1..=10_i64)
            .map(|uid| {
                make_test_entry(
                    book_a,
                    uid,
                    &format!("主书档案{uid}"),
                    &[&format!("主书键{uid}")],
                    &format!("{long_body} [A#{uid}]"),
                    false,
                )
            })
            .collect();
        let entries_b: Vec<WorldEntry> = (1..=30_i64)
            .map(|uid| {
                make_test_entry(
                    book_b,
                    uid,
                    &format!("词典条目{uid}"),
                    &[&format!("词典键{uid}")],
                    &format!("{long_body} [B#{uid}]"),
                    false,
                )
            })
            .collect();

        wi_repo.put_book(book_a, 1, entries_a).await;
        wi_repo.put_book(book_b, 1, entries_b).await;

        let books = vec![book_a.to_string(), book_b.to_string()];

        // Seed fresh LocalHeuristic IR for both books first.
        let seed_service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());
        seed_service
            .compile_books(
                &books,
                &CompileBooksOptions {
                    use_llm: false,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();

        // Reset I/O & write counters before the governed background run.
        wi_repo.list_entries_calls.store(0, Ordering::SeqCst);
        wi_repo.get_entries_by_keys_calls.store(0, Ordering::SeqCst);
        compiler_repo.publish_calls.store(0, Ordering::SeqCst);

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
            .with_background_llm_governance_and_clock(
                BackgroundLlmGovernanceConfig {
                    max_calls_per_run: 2,
                    max_tokens_per_run: 32_000,
                    max_calls_per_window: 16,
                    max_tokens_per_window: 96_000,
                    ..Default::default()
                },
                Arc::new(move || clock_clone.load(Ordering::SeqCst)),
            );

        let llm = Arc::new(RoutedMockCompilerLlm::new(
            "route-short-circuit",
            Arc::new(|req| {
                let parsed: serde_json::Value = serde_json::from_str(&req.user_prompt).unwrap();
                let unit_id = parsed["units"][0]["unit_id"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                Ok(super::super::CompilerLlmResponse {
                    text: serde_json::json!({
                        "core_card": "短路回归测试摘要",
                        "units": [{
                            "unit_id": unit_id,
                            "title": "短路回归条目",
                            "compact_text": "短路回归蒸馏文本。"
                        }],
                        "triples": [],
                        "dependencies": []
                    })
                    .to_string(),
                    prompt_tokens: 1_200,
                    completion_tokens: 400,
                })
            }),
        ));

        let run_gov = service
            .background_llm_governance
            .begin_run("route-short-circuit".to_string());
        let report = service
            .compile_books_with_governance(
                &books,
                &CompileBooksOptions {
                    use_llm: true,
                    force_recompile: false,
                    max_concurrency: 2,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                &HashMap::new(),
                None,
                Some(llm.as_ref()),
                Some(run_gov),
            )
            .await
            .unwrap();

        assert_eq!(llm.calls.load(Ordering::SeqCst), 2);
        assert_eq!(report.entries_compiled_llm, 2);
        assert_eq!(
            report.entries_compiled_local, 0,
            "budget-deferred entries with fresh local IR must not be recompiled locally"
        );
        assert_eq!(
            wi_repo.list_entries_calls.load(Ordering::SeqCst),
            1,
            "BookB must short-circuit on Warm No-Op header scan without reading entry bodies"
        );
        assert_eq!(
            compiler_repo.publish_calls.load(Ordering::SeqCst),
            1,
            "only BookA (which upgraded 2 entries) should publish to SQLite; BookB must do 0 writes"
        );

        let sample_diags = report
            .diagnostics
            .iter()
            .filter(|d| d.starts_with("offline_compiler bg_budget_deferred ["))
            .count();
        assert!(
            sample_diags <= super::MAX_BG_BUDGET_DEFERRED_DIAG_SAMPLES,
            "per-entry bg_budget_deferred diagnostics must be bounded to <= {}, got {sample_diags}: {:?}",
            super::MAX_BG_BUDGET_DEFERRED_DIAG_SAMPLES,
            report.diagnostics
        );
        assert!(
            report.diagnostics.iter().any(|d| {
                d.contains("bg_budget_deferred_summary")
                    && d.contains(book_a)
                    && d.contains("total_deferred=8")
            }),
            "expected BookA deferred summary diagnostic, got {:?}",
            report.diagnostics
        );
        assert!(
            report.diagnostics.iter().any(|d| {
                d.contains("bg_budget_deferred_summary")
                    && d.contains(book_b)
                    && d.contains("total_deferred=30")
                    && d.contains("run_calls_cap(2/2)")
            }),
            "expected BookB warm-short-circuit deferred summary diagnostic, got {:?}",
            report.diagnostics
        );
        assert!(
            report.diagnostics.len() <= 8,
            "total diagnostics must stay tightly bounded (no log flood), got {}: {:?}",
            report.diagnostics.len(),
            report.diagnostics
        );

        let snap = service.background_llm_governance_snapshot();
        assert_eq!(snap.total_llm_calls, 2);
        assert_eq!(snap.total_succeeded_entries, 2);
        assert_eq!(snap.total_deferred_budget_entries, 38);
        assert_eq!(snap.total_deferred_budget_batches, 38);
        assert_eq!(snap.total_failed_entries, 0);
        assert_eq!(snap.active_failure_entries, 0);
    }

    #[tokio::test]
    async fn background_llm_sensory_propagation_fallback_under_exhausted_budget_persists_propagated_ir_and_deduplicates_deferrals()
     {
        use super::super::BackgroundLlmGovernanceConfig;
        use std::sync::atomic::AtomicI64;

        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let clock_ms = Arc::new(AtomicI64::new(16_000_000));
        let clock_clone = Arc::clone(&clock_ms);

        let book_a = "预算消耗书A";
        let book_sensory = "雾夜手札传播书";
        let long_pad = "详细记录了海港建筑结构、材质触感、人物习惯动作与过往档案细节，用于超过后台语义升级阈值。".repeat(14);

        wi_repo
            .put_book(
                book_a,
                1,
                vec![make_test_entry(
                    book_a,
                    1,
                    "主书消耗条目",
                    &["主书消耗键"],
                    &long_pad,
                    false,
                )],
            )
            .await;

        // Seed 5 entries in `book_sensory`: only 2 sensory (< 60%), so entries 3..=5 compile
        // initially as non-sensory `LocalHeuristic` records.
        let mut sensory_entries = vec![
            make_test_entry(
                book_sensory,
                1,
                "光影与视觉特写模板",
                &["逆光轮廓", "霜纹冷光"],
                &format!("重点刻画逆光轮廓、霜纹冷光层次与空气尘埃漂浮的视觉质感。{long_pad}"),
                false,
            ),
            make_test_entry(
                book_sensory,
                2,
                "空气气味与嗅觉描写",
                &["潮湿石壁", "松脂余烟"],
                &format!("通过潮湿石壁、旧纸张与松脂余烟的嗅觉层次渲染场景氛围。{long_pad}"),
                false,
            ),
            make_test_entry(
                book_sensory,
                3,
                "港口档案室记录",
                &["港口档案室"],
                &format!("旧港档案室存放着过去二十年的潮汐航道登记册与货船清单。{long_pad}"),
                false,
            ),
            make_test_entry(
                book_sensory,
                4,
                "雨夜长廊慢镜头素材",
                &["雨夜长廊"],
                &format!("水滴顺着廊檐滑落，脚步在湿润石板上激起轻响。{long_pad}"),
                false,
            ),
            make_test_entry(
                book_sensory,
                5,
                "雾港旧阶场记素材",
                &["雾港旧阶"],
                &format!("海雾缠绕着旧石阶，远处灯塔光束缓慢掠过水面。{long_pad}"),
                false,
            ),
        ];
        wi_repo
            .put_book(book_sensory, 1, sensory_entries.clone())
            .await;

        let books = vec![book_a.to_string(), book_sensory.to_string()];
        let seed_service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());
        seed_service
            .compile_books(
                &books,
                &CompileBooksOptions {
                    use_llm: false,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();

        // Confirm entry 4 is NOT yet sensory before threshold crossing.
        let before_units: Vec<CompiledUnit> = compiler_repo
            .units
            .lock()
            .await
            .values()
            .filter(|u| u.book_name == book_sensory && u.uid == 4)
            .cloned()
            .collect();
        assert!(!before_units.is_empty());
        assert!(
            !before_units.iter().all(super::is_sensory_skill_unit),
            "entry 4 should start non-sensory before sensory-pack threshold crossing"
        );

        // Mutate entry 3 into a 3rd sensory entry (3/5 = 60% >= threshold), forcing
        // `try_build_incremental_book_plan` -> `Ok(None)` -> `build_full_book_plan` fallback!
        sensory_entries[2] = make_test_entry(
            book_sensory,
            3,
            "触感与温度质感描写",
            &["冰冷铁栏", "湿润石面"],
            &format!("刻画指尖触碰冰冷铁栏、湿润石面与微风拂面时的触觉质感描写。{long_pad}"),
            false,
        );
        sensory_entries[2].updated_at_ms = 16_000_001;
        wi_repo.put_book(book_sensory, 2, sensory_entries).await;

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
            .with_background_llm_governance_and_clock(
                BackgroundLlmGovernanceConfig {
                    max_calls_per_run: 1,
                    max_tokens_per_run: 32_000,
                    max_calls_per_window: 8,
                    max_tokens_per_window: 96_000,
                    ..Default::default()
                },
                Arc::new(move || clock_clone.load(Ordering::SeqCst)),
            );

        let llm = Arc::new(RoutedMockCompilerLlm::new(
            "route-sensory-fallback",
            Arc::new(|req| {
                let parsed: serde_json::Value = serde_json::from_str(&req.user_prompt).unwrap();
                let unit_id = parsed["units"][0]["unit_id"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                Ok(super::super::CompilerLlmResponse {
                    text: serde_json::json!({
                        "core_card": "主书升级摘要",
                        "units": [{
                            "unit_id": unit_id,
                            "title": "主书升级条目",
                            "compact_text": "主书蒸馏文本。"
                        }],
                        "triples": [],
                        "dependencies": []
                    })
                    .to_string(),
                    prompt_tokens: 1_100,
                    completion_tokens: 300,
                })
            }),
        ));

        let run_gov = service
            .background_llm_governance
            .begin_run("route-sensory-fallback".to_string());
        let report = service
            .compile_books_with_governance(
                &books,
                &CompileBooksOptions {
                    use_llm: true,
                    force_recompile: false,
                    max_concurrency: 2,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                &HashMap::new(),
                None,
                Some(llm.as_ref()),
                Some(run_gov),
            )
            .await
            .unwrap();

        assert_eq!(llm.calls.load(Ordering::SeqCst), 1);

        // P1-01: Entry 4 & 5 had untouched content/headers, but sensory-pack propagation changed
        // their compiled units -> `upgrade_only` MUST be false -> SQLite MUST persist their
        // propagated sensory units even though the run budget was already exhausted!
        for uid in [4_i64, 5_i64] {
            let after_units: Vec<CompiledUnit> = compiler_repo
                .units
                .lock()
                .await
                .values()
                .filter(|u| u.book_name == book_sensory && u.uid == uid)
                .cloned()
                .collect();
            assert!(
                !after_units.is_empty() && after_units.iter().all(super::is_sensory_skill_unit),
                "propagated sensory units for uid={uid} must be persisted to SQLite despite budget deferral; got {after_units:?}"
            );
        }

        // P2-01: Fallback from incremental to full-book must NOT double-count deferred UIDs and
        // must emit at most ONE `bg_budget_deferred_summary` for `book_sensory`.
        let snap = service.background_llm_governance_snapshot();
        assert_eq!(
            snap.total_deferred_budget_entries, 5,
            "all 5 entries of book_sensory deferred exactly once (zero fallback double-counting)"
        );
        assert_eq!(snap.total_deferred_budget_batches, 5);
        let summary_count_sensory = report
            .diagnostics
            .iter()
            .filter(|d| d.contains("bg_budget_deferred_summary") && d.contains(book_sensory))
            .count();
        assert_eq!(
            summary_count_sensory, 1,
            "book_sensory must emit exactly 1 unified summary diagnostic, got {:?}",
            report.diagnostics
        );
    }

    #[tokio::test]
    async fn background_llm_partial_batch_enrichment_before_budget_deferral_persists_and_resumes_from_cache()
     {
        use super::super::BackgroundLlmGovernanceConfig;
        use std::sync::atomic::AtomicI64;

        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let clock_ms = Arc::new(AtomicI64::new(17_000_000));
        let clock_clone = Arc::clone(&clock_ms);

        let book = "多批次部分持久化书";
        // Construct 8 sizable markdown sections so local compiler splits this entry into >6 units (2 LLM batches).
        let section_body = "本节详述汐钟议会港口税契、潮汐水闸调度细则、违约罚则、巡夜人交接规程与海图校准步骤，内容独立成段且包含完整细节与历史沿革。".repeat(6);
        let mut body = String::new();
        for idx in 1..=8 {
            body.push_str(&format!(
                "## 第{idx}章 汐钟秘仪条款{idx}\n第{idx}号条目：{section_body}\n\n"
            ));
        }
        let entry = make_test_entry(book, 1, "汐钟秘仪全卷", &["汐钟秘仪"], &body, false);
        wi_repo.put_book(book, 1, vec![entry]).await;

        let seed_service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());
        seed_service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    use_llm: false,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();

        let seeded_units = compiler_repo
            .units
            .lock()
            .await
            .values()
            .filter(|u| u.book_name == book && u.uid == 1)
            .count();
        assert!(
            seeded_units > super::MAX_UNITS_PER_LLM_BATCH,
            "fixture must produce >{} units to span >=2 batches, got {seeded_units}",
            super::MAX_UNITS_PER_LLM_BATCH
        );

        compiler_repo.publish_calls.store(0, Ordering::SeqCst);

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
            .with_background_llm_governance_and_clock(
                BackgroundLlmGovernanceConfig {
                    max_calls_per_run: 1,
                    max_tokens_per_run: 32_000,
                    max_calls_per_window: 8,
                    max_tokens_per_window: 96_000,
                    ..Default::default()
                },
                Arc::new(move || clock_clone.load(Ordering::SeqCst)),
            );

        let llm = Arc::new(RoutedMockCompilerLlm::new(
            "route-multi-batch",
            Arc::new(|req| {
                let parsed: serde_json::Value = serde_json::from_str(&req.user_prompt).unwrap();
                let units_json: Vec<serde_json::Value> = parsed["units"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|u| {
                        serde_json::json!({
                            "unit_id": u["unit_id"].as_str().unwrap(),
                            "title": u["title"].as_str().unwrap_or("章节"),
                            "compact_text": "已精炼的汐钟秘仪条款摘要。"
                        })
                    })
                    .collect();
                Ok(super::super::CompilerLlmResponse {
                    text: serde_json::json!({
                        "core_card": "第一批已精炼核心卡",
                        "units": units_json,
                        "triples": [],
                        "dependencies": []
                    })
                    .to_string(),
                    prompt_tokens: 1_300,
                    completion_tokens: 500,
                })
            }),
        ));

        // Run 1: batch 0 succeeds (mutating `core_card` + units), batch 1 hits `run_calls_cap(1/1)`.
        let run1 = service
            .background_llm_governance
            .begin_run("route-multi-batch".to_string());
        let r1 = service
            .compile_books_with_governance(
                &[book.to_string()],
                &CompileBooksOptions {
                    use_llm: true,
                    force_recompile: false,
                    max_concurrency: 1,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                &HashMap::new(),
                None,
                Some(llm.as_ref()),
                Some(run1),
            )
            .await
            .unwrap();
        assert_eq!(llm.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            compiler_repo.publish_calls.load(Ordering::SeqCst),
            1,
            "P1-02: partial batch enrichment must persist to SQLite (never dropped as unchanged)"
        );
        let persisted_after_r1 = compiler_repo
            .entries
            .lock()
            .await
            .get(&(book.to_string(), 1))
            .cloned()
            .expect("entry persisted");
        assert_eq!(persisted_after_r1.core_card, "第一批已精炼核心卡");
        assert_eq!(
            persisted_after_r1.compiler_mode,
            super::CompilerSourceMode::LocalHeuristic
        );
        assert!(
            r1.diagnostics
                .iter()
                .any(|d| d.contains("partial_llm_compile")),
            "expected partial_llm_compile diagnostic, got {:?}",
            r1.diagnostics
        );

        // Run 2: batch 0 replays from bounded cache (0 re-bill), batch 1 runs live -> LlmCompiled!
        let run2 = service
            .background_llm_governance
            .begin_run("route-multi-batch".to_string());
        let r2 = service
            .compile_books_with_governance(
                &[book.to_string()],
                &CompileBooksOptions {
                    use_llm: true,
                    force_recompile: false,
                    max_concurrency: 1,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                &HashMap::new(),
                None,
                Some(llm.as_ref()),
                Some(run2),
            )
            .await
            .unwrap();
        assert_eq!(
            llm.calls.load(Ordering::SeqCst),
            2,
            "batch 0 must replay from cache; only batch 1 should call LLM"
        );
        assert_eq!(r2.entries_compiled_llm, 1);
        let snap2 = service.background_llm_governance_snapshot();
        assert_eq!(snap2.total_batch_cache_hits, 1);
        assert_eq!(snap2.total_succeeded_entries, 1);
        let persisted_after_r2 = compiler_repo
            .entries
            .lock()
            .await
            .get(&(book.to_string(), 1))
            .cloned()
            .expect("entry persisted");
        assert_eq!(
            persisted_after_r2.compiler_mode,
            super::CompilerSourceMode::LlmCompiled
        );
    }

    #[tokio::test]
    async fn background_llm_mixed_incremental_book_settles_header_and_task_deferrals_in_one_summary()
     {
        use super::super::BackgroundLlmGovernanceConfig;
        use std::sync::atomic::AtomicI64;

        let wi_repo = Arc::new(CountingWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingMemoryCompilerRepo::default());
        let clock_ms = Arc::new(AtomicI64::new(18_000_000));
        let clock_clone = Arc::clone(&clock_ms);

        let book_a = "混合增量前置书A";
        let book_mixed = "混合冷热增量书B";
        let long_body = "城邦秘史记录了各派系契约、航道律法、仪轨禁忌与器物纹章，确保长度超过后台语义升级阈值。".repeat(16);

        wi_repo
            .put_book(
                book_a,
                1,
                vec![make_test_entry(
                    book_a,
                    1,
                    "前置升级条目",
                    &["前置键"],
                    &long_body,
                    false,
                )],
            )
            .await;

        let mut mixed_entries: Vec<WorldEntry> = (1..=6_i64)
            .map(|uid| {
                make_test_entry(
                    book_mixed,
                    uid,
                    &format!("旧热条目{uid}"),
                    &[&format!("旧热键{uid}")],
                    &format!("{long_body} [warm#{uid}]"),
                    false,
                )
            })
            .collect();
        wi_repo.put_book(book_mixed, 1, mixed_entries.clone()).await;

        let books = vec![book_a.to_string(), book_mixed.to_string()];
        let seed_service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());
        seed_service
            .compile_books(
                &books,
                &CompileBooksOptions {
                    use_llm: false,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();

        // Add 1 brand-new cold entry (uid=7) to `book_mixed` so incremental planning runs
        // (uid=1..=6 deferred at header stage, uid=7 deferred at task stage).
        let mut cold_entry = make_test_entry(
            book_mixed,
            7,
            "新增冷条目7",
            &["新增冷键7"],
            &format!("{long_body} [cold#7]"),
            false,
        );
        cold_entry.updated_at_ms = 18_000_001;
        mixed_entries.push(cold_entry);
        wi_repo.put_book(book_mixed, 2, mixed_entries).await;

        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
            .with_background_llm_governance_and_clock(
                BackgroundLlmGovernanceConfig {
                    max_calls_per_run: 1,
                    max_tokens_per_run: 32_000,
                    max_calls_per_window: 8,
                    max_tokens_per_window: 96_000,
                    ..Default::default()
                },
                Arc::new(move || clock_clone.load(Ordering::SeqCst)),
            );

        let llm = Arc::new(RoutedMockCompilerLlm::new(
            "route-mixed-incremental",
            Arc::new(|req| {
                let parsed: serde_json::Value = serde_json::from_str(&req.user_prompt).unwrap();
                let unit_id = parsed["units"][0]["unit_id"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                Ok(super::super::CompilerLlmResponse {
                    text: serde_json::json!({
                        "core_card": "前置书精炼摘要",
                        "units": [{
                            "unit_id": unit_id,
                            "title": "前置升级条目",
                            "compact_text": "前置书蒸馏文本。"
                        }],
                        "triples": [],
                        "dependencies": []
                    })
                    .to_string(),
                    prompt_tokens: 1_100,
                    completion_tokens: 300,
                })
            }),
        ));

        let run_gov = service
            .background_llm_governance
            .begin_run("route-mixed-incremental".to_string());
        let report = service
            .compile_books_with_governance(
                &books,
                &CompileBooksOptions {
                    use_llm: true,
                    force_recompile: false,
                    max_concurrency: 2,
                    sync_unit_vectors: false,
                    ..Default::default()
                },
                &HashMap::new(),
                None,
                Some(llm.as_ref()),
                Some(run_gov),
            )
            .await
            .unwrap();

        assert_eq!(llm.calls.load(Ordering::SeqCst), 1);

        // Cold entry uid=7 (`upgrade_only == false`) MUST still be persisted locally to SQLite!
        assert!(
            compiler_repo
                .entries
                .lock()
                .await
                .contains_key(&(book_mixed.to_string(), 7)),
            "cold entry uid=7 must persist LocalHeuristic IR even when budget-deferred"
        );

        // P2-01: 6 header-deferred + 1 task-deferred = 7 exact unique UIDs, 1 unified summary!
        let snap = service.background_llm_governance_snapshot();
        assert_eq!(snap.total_deferred_budget_entries, 7);
        assert_eq!(snap.total_deferred_budget_batches, 7);

        let mixed_summaries: Vec<&String> = report
            .diagnostics
            .iter()
            .filter(|d| d.contains("bg_budget_deferred_summary") && d.contains(book_mixed))
            .collect();
        assert_eq!(
            mixed_summaries.len(),
            1,
            "mixed incremental book must emit exactly 1 unified summary, got {:?}",
            report.diagnostics
        );
        assert!(
            mixed_summaries[0].contains("total_deferred=7")
                && mixed_summaries[0].contains("omitted=6"),
            "expected total_deferred=7 omitted=6 (1 sample for uid=7), got {:?}",
            mixed_summaries[0]
        );
    }

    #[test]
    fn book_graph_fingerprint_v2_and_merged_edge_fanout_bounding() {
        use super::{
            CandidateCompiledEdge, LlmEdgeSemanticProvenance, compute_book_graph_fingerprint,
            is_current_book_graph_fingerprint_version, split_book_candidate_edges_intra_cross,
        };

        let fp = compute_book_graph_fingerprint(3, &[(1, "sha-a")], "corpus-digest");
        assert!(
            fp.starts_with("book_graph_fp_v2:"),
            "fingerprint must carry v2 version prefix so v1 intra graphs rebuild cleanly: {fp}"
        );
        assert!(is_current_book_graph_fingerprint_version(&fp));
        assert!(!is_current_book_graph_fingerprint_version(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        ));

        let mut candidates = Vec::new();
        for uid in 1..=20_i64 {
            candidates.push(CandidateCompiledEdge::llm(
                CompiledDependencyEdge {
                    source_book: "BookA".to_string(),
                    source_uid: 999,
                    source_unit_id: "u00:core".to_string(),
                    target_book: if uid <= 10 { "BookA" } else { "BookB" }.to_string(),
                    target_uid: uid,
                    target_unit_id: String::new(),
                    relation: DependencyRelation::Triggers,
                    polarity: DependencyPolarity::Positive,
                    confidence: 0.85,
                    activation_confidence: 0.85,
                    activation_condition: String::new(),
                    resolution_source: EdgeResolutionSource::LlmCompiled,
                    matched_mention: format!("Target{uid}"),
                },
                LlmEdgeSemanticProvenance::complete(),
            ));
        }
        for uid in 101..=104_i64 {
            candidates.push(CandidateCompiledEdge::local(CompiledDependencyEdge {
                source_book: "BookA".to_string(),
                source_uid: 999,
                source_unit_id: "u00:core".to_string(),
                target_book: "BookA".to_string(),
                target_uid: uid,
                target_unit_id: String::new(),
                relation: DependencyRelation::Triggers,
                polarity: DependencyPolarity::Negated,
                confidence: 0.60,
                activation_confidence: 0.05,
                activation_condition: String::new(),
                resolution_source: EdgeResolutionSource::ExactAlias,
                matched_mention: format!("Neg{uid}"),
            }));
        }
        for uid in 201..=220_i64 {
            candidates.push(CandidateCompiledEdge::local(CompiledDependencyEdge {
                source_book: "BookA".to_string(),
                source_uid: 999,
                source_unit_id: "u00:core".to_string(),
                target_book: if uid <= 210 { "BookA" } else { "BookB" }.to_string(),
                target_uid: uid,
                target_unit_id: String::new(),
                relation: DependencyRelation::References,
                polarity: DependencyPolarity::Positive,
                confidence: 0.60,
                activation_confidence: 0.60,
                activation_condition: String::new(),
                resolution_source: EdgeResolutionSource::ExactAlias,
                matched_mention: format!("Ambig{uid}"),
            }));
        }

        let (intra, cross) = split_book_candidate_edges_intra_cross("BookA", candidates);
        // Intra-book and cross-book partitions are bounded independently (<= 32 total / <= 8
        // ambiguous each) so mounting/unmounting sibling books never perturbs intra-book edges.
        assert_eq!(
            intra.len(),
            22,
            "intra partition retains 4 negated + 10 LLM + 8 ambiguous (of 10)"
        );
        assert_eq!(
            intra
                .iter()
                .filter(|e| e.polarity == DependencyPolarity::Negated)
                .count(),
            4
        );
        assert_eq!(
            intra
                .iter()
                .filter(|e| e.resolution_source == EdgeResolutionSource::LlmCompiled)
                .count(),
            10
        );
        assert_eq!(
            intra
                .iter()
                .filter(|e| e.polarity == DependencyPolarity::Positive
                    && e.confidence < DEPENDENCY_CLOSURE_HIGH_CONFIDENCE)
                .count(),
            8
        );

        assert_eq!(
            cross.len(),
            18,
            "cross partition independently retains 10 LLM + 8 ambiguous (of 10)"
        );
        assert_eq!(
            cross
                .iter()
                .filter(|e| e.resolution_source == EdgeResolutionSource::LlmCompiled)
                .count(),
            10
        );
        assert_eq!(
            cross
                .iter()
                .filter(|e| e.polarity == DependencyPolarity::Positive
                    && e.confidence < DEPENDENCY_CLOSURE_HIGH_CONFIDENCE)
                .count(),
            8
        );
    }

    #[tokio::test]
    async fn scope_switch_a_to_ab_to_a_preserves_identical_intra_and_cross_edges() {
        let book_a = "MainLoreBookA";
        let book_b = "AddonLoreBookB";

        let mut entries_a = Vec::new();
        let mut intra_pos_names = Vec::new();
        let mut intra_neg_names = Vec::new();
        // 30 intra-book unique targets + 4 intra-book negated targets (34 > 32 cap),
        // all compact enough to fit inside a single CompiledUnit's `compact_text`.
        for idx in 1..=30_i64 {
            let name = format!("ArcA{idx:02}");
            entries_a.push(make_test_entry(
                book_a,
                idx,
                &name,
                &[&name],
                "Intra lore entry.",
                false,
            ));
            intra_pos_names.push(name);
        }
        for idx in 1..=4_i64 {
            let name = format!("BanA{idx:02}");
            entries_a.push(make_test_entry(
                book_a,
                100 + idx,
                &name,
                &[&name],
                "Intra forbidden entry.",
                false,
            ));
            intra_neg_names.push(name);
        }

        // Cross-book targets living in Book B (12 positive + 4 negated = 16 cross targets).
        let mut entries_b = Vec::new();
        let mut cross_pos_names = Vec::new();
        let mut cross_neg_names = Vec::new();
        for idx in 1..=12_i64 {
            let name = format!("ArcB{idx:02}");
            entries_b.push(make_test_entry(
                book_b,
                idx,
                &name,
                &[&name],
                "Cross lore entry.",
                false,
            ));
            cross_pos_names.push(name);
        }
        for idx in 1..=4_i64 {
            let name = format!("BanB{idx:02}");
            entries_b.push(make_test_entry(
                book_b,
                100 + idx,
                &name,
                &[&name],
                "Cross forbidden entry.",
                false,
            ));
            cross_neg_names.push(name);
        }

        let hub_body = format!(
            "Triggers {}. Never triggers {} {}. Never triggers {} {}. Triggers {}. Never triggers {} {}. Never triggers {} {}.",
            intra_pos_names.join(" "),
            intra_neg_names[0],
            intra_neg_names[1],
            intra_neg_names[2],
            intra_neg_names[3],
            cross_pos_names.join(" "),
            cross_neg_names[0],
            cross_neg_names[1],
            cross_neg_names[2],
            cross_neg_names[3],
        );
        entries_a.push(make_test_entry(
            book_a,
            999,
            "CentralHubNode",
            &["CentralHubNode"],
            &hub_body,
            false,
        ));

        let opts = CompileBooksOptions {
            sync_unit_vectors: false,
            ..Default::default()
        };
        let scope_a = vec![book_a.to_string()];
        let scope_ab = vec![book_a.to_string(), book_b.to_string()];
        let hash_a = compute_scope_hash(&scope_a);
        let hash_ab = compute_scope_hash(&scope_ab);

        // History-dependent sequence: compile A -> compile A+B (reuses A intra edges) -> compile A.
        let wi_seq = Arc::new(CountingWorldInfoRepo::default());
        let comp_seq = Arc::new(CountingMemoryCompilerRepo::default());
        wi_seq.put_book(book_a, 1, entries_a.clone()).await;
        wi_seq.put_book(book_b, 1, entries_b.clone()).await;
        let svc_seq = WorldCompilerService::new(wi_seq.clone(), comp_seq.clone());

        svc_seq
            .compile_books(&scope_a, &opts, None)
            .await
            .expect("initial compile A");
        let seq_a_initial = comp_seq
            .list_compiled_dependencies_in_scope(&[book_a.to_string()], &hash_a)
            .await
            .unwrap();

        comp_seq.reset_counts();
        svc_seq
            .compile_books(&scope_ab, &opts, None)
            .await
            .expect("incremental compile A+B");
        assert_eq!(
            comp_seq.intra_dep_writes.load(Ordering::SeqCst),
            1,
            "only cold Book B should write intra-book deps; warm Book A must reuse intra edges"
        );
        let seq_ab = comp_seq
            .list_compiled_dependencies_in_scope(&[book_a.to_string()], &hash_ab)
            .await
            .unwrap();

        comp_seq.reset_counts();
        svc_seq
            .compile_books(&scope_a, &opts, None)
            .await
            .expect("switch back to A");
        assert_eq!(
            comp_seq.replace_scoped_calls.load(Ordering::SeqCst),
            0,
            "switching back to A must hit warm cached scope view"
        );
        let seq_a_after = comp_seq
            .list_compiled_dependencies_in_scope(&[book_a.to_string()], &hash_a)
            .await
            .unwrap();

        // Fresh compile of A alone.
        let wi_fresh_a = Arc::new(CountingWorldInfoRepo::default());
        let comp_fresh_a = Arc::new(CountingMemoryCompilerRepo::default());
        wi_fresh_a.put_book(book_a, 1, entries_a.clone()).await;
        let svc_fresh_a = WorldCompilerService::new(wi_fresh_a, comp_fresh_a.clone());
        svc_fresh_a
            .compile_books(&scope_a, &opts, None)
            .await
            .expect("fresh compile A");
        let fresh_a = comp_fresh_a
            .list_compiled_dependencies_in_scope(&[book_a.to_string()], &hash_a)
            .await
            .unwrap();

        // Fresh compile of A+B from scratch.
        let wi_fresh_ab = Arc::new(CountingWorldInfoRepo::default());
        let comp_fresh_ab = Arc::new(CountingMemoryCompilerRepo::default());
        wi_fresh_ab.put_book(book_a, 1, entries_a).await;
        wi_fresh_ab.put_book(book_b, 1, entries_b).await;
        let svc_fresh_ab = WorldCompilerService::new(wi_fresh_ab, comp_fresh_ab.clone());
        svc_fresh_ab
            .compile_books(&scope_ab, &opts, None)
            .await
            .expect("fresh compile A+B");
        let fresh_ab = comp_fresh_ab
            .list_compiled_dependencies_in_scope(&[book_a.to_string()], &hash_ab)
            .await
            .unwrap();

        let split_intra_cross = |edges: &[CompiledDependencyEdge]| {
            let mut intra: Vec<CompiledDependencyEdge> = edges
                .iter()
                .filter(|e| e.source_book == book_a && e.target_book == book_a)
                .cloned()
                .collect();
            let mut cross: Vec<CompiledDependencyEdge> = edges
                .iter()
                .filter(|e| e.source_book == book_a && e.target_book == book_b)
                .cloned()
                .collect();
            let sort_key = |e: &CompiledDependencyEdge| {
                (
                    e.source_uid,
                    e.source_unit_id.clone(),
                    e.target_book.clone(),
                    e.target_uid,
                    e.target_unit_id.clone(),
                    e.relation.as_str().to_string(),
                    e.polarity.as_str().to_string(),
                )
            };
            intra.sort_by_key(sort_key);
            cross.sort_by_key(sort_key);
            (intra, cross)
        };

        let (seq_a_init_intra, seq_a_init_cross) = split_intra_cross(&seq_a_initial);
        let (seq_a_after_intra, seq_a_after_cross) = split_intra_cross(&seq_a_after);
        let (fresh_a_intra, fresh_a_cross) = split_intra_cross(&fresh_a);
        let (seq_ab_intra, seq_ab_cross) = split_intra_cross(&seq_ab);
        let (fresh_ab_intra, fresh_ab_cross) = split_intra_cross(&fresh_ab);

        assert_eq!(seq_a_init_intra.len(), 32);
        assert!(seq_a_init_cross.is_empty());
        assert_eq!(seq_a_after_intra, fresh_a_intra);
        assert_eq!(seq_a_after_cross, fresh_a_cross);
        assert_eq!(seq_a_init_intra, fresh_a_intra);

        assert_eq!(seq_ab_intra.len(), 32);
        assert_eq!(seq_ab_cross.len(), 16);
        assert_eq!(
            seq_ab_intra, fresh_ab_intra,
            "A+B intra-book edges must match fresh A+B and remain 100% invariant to Book B"
        );
        assert_eq!(
            seq_ab_intra, fresh_a_intra,
            "mounting Book B must never evict or alter Book A's intra-book edges"
        );
        assert_eq!(
            seq_ab_cross, fresh_ab_cross,
            "A+B cross-book edges must be identical between incremental A->A+B and fresh A+B"
        );
    }

    #[tokio::test]
    async fn dense_intra_edges_competing_with_high_priority_cross_edges_match_incremental_and_fresh()
     {
        let book_a = "DenseIntraBookA";
        let book_b = "HighPriorityCrossBookB";

        let mut entries_a = Vec::new();
        let mut intra_pos_names = Vec::new();
        let mut intra_neg_names = Vec::new();
        // Book A has 36 intra-book targets (34 unique positive + 2 negated -> capped at 32 intra),
        // compact enough to stay in a single CompiledUnit without compact_text truncation.
        for idx in 1..=34_i64 {
            let name = format!("ArcA{idx:02}");
            entries_a.push(make_test_entry(
                book_a,
                idx,
                &name,
                &[&name],
                "Intra target body.",
                false,
            ));
            intra_pos_names.push(name);
        }
        for idx in 1..=2_i64 {
            let name = format!("BanA{idx:02}");
            entries_a.push(make_test_entry(
                book_a,
                200 + idx,
                &name,
                &[&name],
                "Intra negated body.",
                false,
            ));
            intra_neg_names.push(name);
        }

        // Book B adds 36 high-priority cross-book targets (34 unique positive + 2 negated -> capped at 32 cross).
        let mut entries_b = Vec::new();
        let mut cross_pos_names = Vec::new();
        let mut cross_neg_names = Vec::new();
        for idx in 1..=34_i64 {
            let name = format!("ArcB{idx:02}");
            entries_b.push(make_test_entry(
                book_b,
                idx,
                &name,
                &[&name],
                "Cross target body.",
                false,
            ));
            cross_pos_names.push(name);
        }
        for idx in 1..=2_i64 {
            let name = format!("BanB{idx:02}");
            entries_b.push(make_test_entry(
                book_b,
                200 + idx,
                &name,
                &[&name],
                "Cross negated body.",
                false,
            ));
            cross_neg_names.push(name);
        }

        let hub_body = format!(
            "Triggers {}. Never triggers {} {}. Triggers {}. Never triggers {} {}.",
            intra_pos_names.join(" "),
            intra_neg_names[0],
            intra_neg_names[1],
            cross_pos_names.join(" "),
            cross_neg_names[0],
            cross_neg_names[1],
        );
        entries_a.push(make_test_entry(
            book_a,
            999,
            "CrossDomainHub",
            &["CrossDomainHub"],
            &hub_body,
            false,
        ));

        let opts = CompileBooksOptions {
            sync_unit_vectors: false,
            ..Default::default()
        };
        let scope_a = vec![book_a.to_string()];
        let scope_ab = vec![book_a.to_string(), book_b.to_string()];
        let hash_ab = compute_scope_hash(&scope_ab);

        // Path 1: Incremental A -> A+B (triggers `reuse_intra_edges = true` for Book A).
        let wi_inc = Arc::new(CountingWorldInfoRepo::default());
        let comp_inc = Arc::new(CountingMemoryCompilerRepo::default());
        wi_inc.put_book(book_a, 1, entries_a.clone()).await;
        wi_inc.put_book(book_b, 1, entries_b.clone()).await;
        let svc_inc = WorldCompilerService::new(wi_inc, comp_inc.clone());

        svc_inc
            .compile_books(&scope_a, &opts, None)
            .await
            .expect("compile A alone");
        comp_inc.reset_counts();
        svc_inc
            .compile_books(&scope_ab, &opts, None)
            .await
            .expect("incremental compile A+B");
        assert_eq!(
            comp_inc.intra_dep_writes.load(Ordering::SeqCst),
            1,
            "Book A must reuse cached intra-book edges when mounting Book B"
        );
        let inc_ab = comp_inc
            .list_compiled_dependencies_in_scope(&[book_a.to_string()], &hash_ab)
            .await
            .unwrap();

        // Path 2: Fresh A+B from scratch.
        let wi_fresh = Arc::new(CountingWorldInfoRepo::default());
        let comp_fresh = Arc::new(CountingMemoryCompilerRepo::default());
        wi_fresh.put_book(book_a, 1, entries_a).await;
        wi_fresh.put_book(book_b, 1, entries_b).await;
        let svc_fresh = WorldCompilerService::new(wi_fresh, comp_fresh.clone());
        svc_fresh
            .compile_books(&scope_ab, &opts, None)
            .await
            .expect("fresh compile A+B");
        let fresh_ab = comp_fresh
            .list_compiled_dependencies_in_scope(&[book_a.to_string()], &hash_ab)
            .await
            .unwrap();

        let normalize = |mut edges: Vec<CompiledDependencyEdge>| {
            edges.sort_by(|a, b| {
                a.source_book
                    .cmp(&b.source_book)
                    .then_with(|| a.source_uid.cmp(&b.source_uid))
                    .then_with(|| a.source_unit_id.cmp(&b.source_unit_id))
                    .then_with(|| a.target_book.cmp(&b.target_book))
                    .then_with(|| a.target_uid.cmp(&b.target_uid))
                    .then_with(|| a.target_unit_id.cmp(&b.target_unit_id))
                    .then_with(|| a.relation.as_str().cmp(b.relation.as_str()))
                    .then_with(|| a.polarity.as_str().cmp(b.polarity.as_str()))
            });
            edges
        };

        let inc_sorted = normalize(inc_ab);
        let fresh_sorted = normalize(fresh_ab);

        let inc_intra: Vec<_> = inc_sorted
            .iter()
            .filter(|e| e.target_book == book_a)
            .collect();
        let inc_cross: Vec<_> = inc_sorted
            .iter()
            .filter(|e| e.target_book == book_b)
            .collect();
        assert_eq!(
            inc_intra.len(),
            32,
            "intra partition must keep full 32 edges"
        );
        assert_eq!(
            inc_cross.len(),
            32,
            "cross partition must keep full 32 edges"
        );
        assert_eq!(
            inc_intra
                .iter()
                .filter(|e| e.polarity == DependencyPolarity::Negated)
                .count(),
            2,
            "all intra negated suppression edges must survive"
        );
        assert_eq!(
            inc_cross
                .iter()
                .filter(|e| e.polarity == DependencyPolarity::Negated)
                .count(),
            2,
            "all cross negated suppression edges must survive"
        );
        assert_eq!(
            inc_sorted, fresh_sorted,
            "incremental A->A+B (with reuse_intra_edges) and fresh A+B must yield identical edges"
        );
    }
}
