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
use crate::services::embedding_service::EmbeddingSourceContext;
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
    build_book_manifest, cjk_variant_similarity, classify_key, compile_entry_locally,
    compute_entry_compile_fingerprint, compute_scope_hash, extract_entry_entity_aliases,
    is_generic_everyday_term, is_sensory_craft_entry_bundle, normalize_entity_token,
    resolve_dependency_edges_locally,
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

use super::llm_client::{
    CompilerLlmRequest, WorldCompilerLlmClient, sanitize_error_for_log, sanitize_text_for_log,
};
use super::{WorldCompilerService, extract_json_object_str, now_epoch_ms};

const LLM_UPGRADE_TOKEN_THRESHOLD: usize = 220;
const MAX_UNITS_PER_LLM_BATCH: usize = 6;
const LLM_BATCH_MAX_TOKENS: u32 = 2400;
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

#[derive(Debug, Deserialize)]
struct LlmCompileOutput {
    #[serde(default)]
    core_card: String,
    #[serde(default)]
    disambiguation_hints: Vec<String>,
    #[serde(default)]
    units: Vec<LlmCompiledUnitPatch>,
    #[serde(default)]
    triples: Vec<LlmCompiledTriple>,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    dependencies: Vec<LlmCompiledDependency>,
}

#[derive(Debug, Deserialize)]
struct LlmCompiledUnitPatch {
    #[serde(default)]
    unit_id: String,
    #[serde(default)]
    facet: String,
    #[serde(default)]
    domain_slot: String,
    #[serde(default)]
    exclusive_group: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    compact_text: String,
    #[serde(default)]
    activation_condition: String,
    #[serde(default)]
    trigger_intents: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct LlmCompiledTriple {
    #[serde(default)]
    subject: String,
    #[serde(default)]
    predicate: String,
    #[serde(default)]
    object: String,
    #[serde(default)]
    view_kind: String,
    #[serde(default)]
    unit_id: String,
}

#[derive(Debug, Deserialize)]
struct LlmCompiledDependency {
    #[serde(default)]
    target: String,
    #[serde(default)]
    relation: String,
    #[serde(default)]
    confidence: Option<f32>,
    #[serde(default)]
    unit_id: String,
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
}

#[derive(Debug, Clone, Default)]
struct LlmSemanticExtras {
    aliases: Vec<String>,
    dependencies: Vec<LlmExtractedDependency>,
}

struct CompiledWorkItem {
    entry: Option<WorldEntry>,
    bundle: CompiledEntryBundle,
    llm_semantic_extras: LlmSemanticExtras,
    used_llm: bool,
    prompt_tokens: usize,
    completion_tokens: usize,
    diagnostics: Vec<String>,
}

struct BookCompilePlan {
    live_entries: Vec<(i64, String)>,
    cached_bundles: Vec<CompiledEntryBundle>,
    loaded_cached_entries: HashMap<i64, WorldEntry>,
    to_compile: Vec<(WorldEntry, CompiledEntryBundle, bool)>,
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
    push_len_prefixed(&mut canonical, "book_graph_fp_v1");
    let _ = writeln!(canonical, "ir_version:{WORLD_IR_VERSION}");
    let _ = writeln!(canonical, "book_revision:{book_revision}");
    let _ = writeln!(canonical, "live_count:{}", sorted.len());
    for (uid, sha) in sorted {
        let _ = writeln!(canonical, "entry:{uid}");
        push_len_prefixed(&mut canonical, sha);
    }
    push_len_prefixed(&mut canonical, corpus_aliases_digest);
    sha256_hex(&canonical)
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
            EmbeddingSourceContext::local_default(options.local_embedding_model)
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

            for header in &headers {
                live_header_uids.insert(header.uid);
                let is_forced = book_forced_uids.is_some_and(|set| set.contains(&header.uid));
                if !is_forced && is_header_fresh(header, &existing_by_uid, options, llm.is_some()) {
                    unchanged_headers.push(header);
                } else {
                    dirty_headers.push(header);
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
                    let scope =
                        EmbeddingSourceContext::local_default(options.local_embedding_model)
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
                        self.build_full_book_plan(
                            book_name,
                            &book_slice,
                            book_revision,
                            &existing_by_uid,
                            book_forced_uids,
                            options,
                            llm.is_some(),
                            now_ms,
                            preloaded_units,
                        )
                        .await?
                    }
                }
            };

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
            for (entry, local_bundle, eligible_for_llm) in to_compile {
                let sem = Arc::clone(&semaphore);
                tasks.push(async move {
                    if !eligible_for_llm {
                        return CompiledWorkItem {
                            entry: Some(entry),
                            bundle: local_bundle,
                            llm_semantic_extras: LlmSemanticExtras::default(),
                            used_llm: false,
                            prompt_tokens: 0,
                            completion_tokens: 0,
                            diagnostics: Vec::new(),
                        };
                    }
                    let Some(client) = llm else {
                        return CompiledWorkItem {
                            entry: Some(entry),
                            bundle: local_bundle,
                            llm_semantic_extras: LlmSemanticExtras::default(),
                            used_llm: false,
                            prompt_tokens: 0,
                            completion_tokens: 0,
                            diagnostics: Vec::new(),
                        };
                    };
                    let _permit = sem.acquire_owned().await.ok();
                    let mut item = enrich_bundle_with_llm(&entry, local_bundle, client).await;
                    item.entry = Some(entry);
                    item
                });
            }

            let work_results = join_all_ordered(tasks).await;

            let mut newly_compiled_bundles =
                Vec::<CompiledEntryBundle>::with_capacity(work_results.len());
            let mut prefetched_entries = HashMap::<i64, WorldEntry>::new();
            let mut llm_extras_by_uid = HashMap::<i64, LlmSemanticExtras>::new();
            for item in work_results {
                let uid = item.bundle.entry.uid;
                if let Some(entry) = item.entry {
                    prefetched_entries.insert(entry.uid, entry);
                }
                if !item.llm_semantic_extras.aliases.is_empty()
                    || !item.llm_semantic_extras.dependencies.is_empty()
                {
                    llm_extras_by_uid.insert(uid, item.llm_semantic_extras);
                }
                report.diagnostics.extend(item.diagnostics);
                report.llm_prompt_tokens += item.prompt_tokens;
                report.llm_completion_tokens += item.completion_tokens;

                if item.bundle.entry.audience != EntryAudience::Foreground {
                    report.entries_filtered_non_foreground += 1;
                } else if item.used_llm {
                    report.entries_compiled_llm += 1;
                } else {
                    report.entries_compiled_local += 1;
                }

                newly_compiled_bundles.push(item.bundle);
            }

            // Persist full per-entry IR losslessly (cross-entry skill deduplication runs
            // dynamically in-memory during online planning so deleting one entry never leaves
            // another cached entry empty).
            for bundle in &newly_compiled_bundles {
                report.units_produced += bundle.units.len();
                report.triples_produced += bundle.triples.len();
            }

            // Build an accurate book manifest combining cached + newly compiled live bundles.
            let mut all_live_bundles = Vec::<CompiledEntryBundle>::with_capacity(
                cached_bundles.len() + newly_compiled_bundles.len(),
            );
            all_live_bundles.extend(cached_bundles);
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

        let ctx = EmbeddingSourceContext::local_default(local_model);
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

        let scope = EmbeddingSourceContext::local_default(local_model)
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

            let embeddings = match embedding_service
                .embed_local(local_model, batch_texts, false)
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
            let scope = EmbeddingSourceContext::local_default(local_model).scope(&collection_id);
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
        let mut to_compile =
            Vec::<(WorldEntry, CompiledEntryBundle, bool)>::with_capacity(dirty_pairs.len());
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
        let mut to_compile = Vec::<(WorldEntry, CompiledEntryBundle, bool)>::new();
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
            was_recompiled_or_loaded: bool,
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
            EmbeddingSourceContext::local_default(local_embedding_model)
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
        // unloaded unchanged entries (zero unit reads, zero body reads).
        let alias_preload_books: Vec<String> = candidates
            .iter()
            .filter_map(|c| match c {
                BookGraphCandidate::Warm { book_name, .. } => Some(book_name.clone()),
                BookGraphCandidate::Mutated {
                    book_name,
                    must_rebuild,
                    all_live_bundles,
                    loaded_entries,
                    ..
                } => {
                    let needs_persisted = !must_rebuild
                        || all_live_bundles
                            .iter()
                            .any(|b| !loaded_entries.contains_key(&b.entry.uid));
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
                            was_recompiled_or_loaded: false,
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
                    let mut has_unloaded_unchanged = false;
                    for mut bundle in all_live_bundles {
                        let uid = bundle.entry.uid;
                        let Some(header) = header_by_uid.get(&uid) else {
                            continue;
                        };
                        if !is_bundle_eligible_for_semantic_graph(header.disabled, &bundle) {
                            continue;
                        }
                        bundle.units.sort_by(|a, b| a.unit_id.cmp(&b.unit_id));
                        if !loaded_entries.contains_key(&uid) {
                            has_unloaded_unchanged = true;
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
                    let prior_llm_edges: Vec<CompiledDependencyEdge> = if has_unloaded_unchanged {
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
                            .filter(|e| e.resolution_source == EdgeResolutionSource::LlmCompiled)
                            .collect()
                    } else {
                        Vec::new()
                    };

                    let mut prepared_entries =
                        Vec::<PreparedGraphEntry>::with_capacity(eligible_bundles.len());
                    for bundle in eligible_bundles {
                        let uid = bundle.entry.uid;
                        let extras = llm_extras_by_uid.remove(&uid).unwrap_or_default();
                        let (entry, canonical_name, mut aliases, was_recompiled_or_loaded) =
                            if let Some(full_entry) = loaded_entries.remove(&uid) {
                                let (canonical, mut extracted) =
                                    extract_entry_entity_aliases(&full_entry, &bundle.units);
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
                            was_recompiled_or_loaded,
                            has_body_aliases: was_recompiled_or_loaded,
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
                            was_recompiled_or_loaded: false,
                            has_body_aliases: false,
                        });
                    }

                    let reuse_aliases = intra_book_state_valid && !any_alias_synthesized;
                    let reuse_intra_edges = reuse_aliases && intra_vector_profile_valid;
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
                            was_recompiled_or_loaded: false,
                            has_body_aliases: false,
                        });
                    }

                    let reuse_aliases = intra_book_state_valid && !any_alias_synthesized;
                    let reuse_intra_edges = reuse_aliases && intra_vector_profile_valid;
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
        let (mut resolved_edges, unresolved_mentions) =
            resolve_and_filter_local_edges(&resolve_inputs, &all_aliases);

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
            resolved_edges.extend(resolve_llm_dependencies_against_aliases(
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
                .filter(|item| !item.was_recompiled_or_loaded)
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
            resolved_edges.extend(resolve_llm_dependencies_against_aliases(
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
                    resolved_edges.extend(vector_edges);
                } else {
                    vector_linking_complete = false;
                }
            }
        }

        // Step 4: Group, deduplicate, partition intra/cross edges, and atomically persist per
        // rebuilt book via `replace_book_scoped_semantic_graph` under scope-view generation CAS.
        let mut edges_by_book = HashMap::<String, Vec<CompiledDependencyEdge>>::new();
        for edge in resolved_edges {
            edges_by_book
                .entry(edge.source_book.clone())
                .or_default()
                .push(edge);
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
            let (intra_edges, cross_edges) = split_book_edges_intra_cross(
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
                            if item.was_recompiled_or_loaded {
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
            EmbeddingSourceContext::local_default(local_embedding_model)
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
            let (mut resolved_edges, unresolved_mentions) =
                resolve_and_filter_local_edges(&resolve_inputs, &all_aliases);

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
                resolved_edges.extend(resolve_llm_dependencies_against_aliases(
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
                        resolved_edges.extend(vector_edges);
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

            let (intra_edges, cross_edges) = split_book_edges_intra_cross(
                source_book,
                resolved_edges
                    .into_iter()
                    .filter(|e| e.source_book == source_book)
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

            let reuse_aliases =
                is_external_refresh && intra_state_complete && !any_alias_synthesized;
            let reuse_intra_edges = reuse_aliases && intra_vector_profile_valid;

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
        let ctx = EmbeddingSourceContext::local_default(local_model);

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

        let scope_profile = EmbeddingSourceContext::local_default(local_model)
            .scope("")
            .profile;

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
                resolved_edges.extend(vector_edges);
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
            match embedding_service
                .embed_local(local_embedding_model, texts, false)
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
            match embedding_service
                .embed_local(local_embedding_model, chunk.to_vec(), true)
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
    live_entries: &mut Vec<(i64, String)>,
    cached_bundles: &mut Vec<CompiledEntryBundle>,
    loaded_cached_entries: &mut HashMap<i64, WorldEntry>,
    to_compile: &mut Vec<(WorldEntry, CompiledEntryBundle, bool)>,
    skipped_cached: &mut usize,
) {
    let entry_sha = local_bundle.entry.content_sha256.clone();
    let effective_tokens = effective_entry_tokens(&entry);
    live_entries.push((entry.uid, entry_sha));

    let is_forced = forced_uids.is_some_and(|set| set.contains(&entry.uid));

    if !is_forced && let Some(existing) = existing_by_uid.get(&entry.uid) {
        let existing_units_for_uid = existing_units_by_uid
            .get(&entry.uid)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let needs_llm_upgrade = options.use_llm
            && has_llm
            && existing.compiler_mode == CompilerSourceMode::LocalHeuristic
            && local_bundle.entry.audience == EntryAudience::Foreground
            && local_bundle.entry.role_kind != EntrySemanticRole::AssetComponent
            && local_bundle.entry.guarded_external_predicate.is_none()
            && effective_tokens > LLM_UPGRADE_TOKEN_THRESHOLD;

        let is_fresh_cache = !options.force_recompile
            && is_entry_ir_fresh(&entry, &local_bundle, existing, existing_units_for_uid)
            && !needs_llm_upgrade;

        if is_fresh_cache {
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
    }

    let eligible_for_llm = options.use_llm
        && has_llm
        && local_bundle.entry.audience == EntryAudience::Foreground
        && local_bundle.entry.guarded_external_predicate.is_none()
        && effective_tokens > LLM_UPGRADE_TOKEN_THRESHOLD
        && !local_bundle.units.is_empty();

    to_compile.push((entry, local_bundle, eligible_for_llm));
}

/// Fast zero-body freshness check using `WorldEntryHeader` and v2 header-isomorphic compile
/// fingerprints. Returns `true` only when the entry is guaranteed clean without loading its body.
fn is_header_fresh(
    header: &WorldEntryHeader,
    existing_by_uid: &HashMap<i64, CompiledEntryRecord>,
    options: &CompileBooksOptions,
    has_llm: bool,
) -> bool {
    if options.force_recompile || header.content_sha256.is_empty() {
        return false;
    }

    let Some(existing) = existing_by_uid.get(&header.uid) else {
        return false;
    };

    if existing.ir_version != WORLD_IR_VERSION
        || existing.content_sha256 != header.content_sha256
        || header.updated_at_ms > existing.compiled_at_ms
    {
        return false;
    }

    let needs_llm_upgrade = options.use_llm
        && has_llm
        && existing.compiler_mode == CompilerSourceMode::LocalHeuristic
        && existing.audience == EntryAudience::Foreground
        && existing.role_kind != EntrySemanticRole::AssetComponent
        && existing.guarded_external_predicate.is_none()
        && header.token_count > LLM_UPGRADE_TOKEN_THRESHOLD;
    if needs_llm_upgrade {
        return false;
    }

    compute_entry_compile_fingerprint(&header.to_matcher_stub()) == existing.input_fingerprint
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
) -> CompiledWorkItem {
    let total_units = bundle.units.len();
    if total_units == 0 {
        return CompiledWorkItem {
            entry: None,
            bundle,
            llm_semantic_extras: LlmSemanticExtras::default(),
            used_llm: false,
            prompt_tokens: 0,
            completion_tokens: 0,
            diagnostics: Vec::new(),
        };
    }

    let total_batches = total_units.div_ceil(MAX_UNITS_PER_LLM_BATCH);
    let mut total_prompt_tokens = 0usize;
    let mut total_completion_tokens = 0usize;
    let mut succeeded_batches = 0usize;
    let mut failed_batches = 0usize;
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

        let response = match llm.complete(request).await {
            Ok(resp) => resp,
            Err(err) => {
                failed_batches += 1;
                let safe_err = sanitize_error_for_log(&err);
                diagnostics.push(format!(
                    "offline_compiler llm_error [{}#{} batch={batch_idx}/{total_batches}]: {safe_err}; kept local spans for batch",
                    entry.book_name, entry.uid
                ));
                continue;
            }
        };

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
                merge_llm_enrichment(
                    entry,
                    &mut bundle,
                    &mut llm_semantic_extras,
                    output,
                    batch_idx == 0,
                    &allowed_batch_unit_ids,
                    default_batch_unit_id.as_deref(),
                );
                succeeded_batches += 1;
            }
            Err(err) => {
                failed_batches += 1;
                let preview = safe_response_preview(&response.text, DIAGNOSTIC_PREVIEW_MAX_CHARS);
                diagnostics.push(format!(
                    "offline_compiler parse_error [{}#{} batch={batch_idx}/{total_batches} completion_tokens={}]: {err}; preview=\"{preview}\"",
                    entry.book_name, entry.uid, response.completion_tokens
                ));
            }
        }
    }

    let used_llm = failed_batches == 0 && succeeded_batches == total_batches && total_batches > 0;
    if used_llm {
        bundle.entry.compiler_mode = CompilerSourceMode::LlmCompiled;
    } else if succeeded_batches > 0 && failed_batches > 0 {
        bundle.entry.compiler_mode = CompilerSourceMode::LocalHeuristic;
        diagnostics.push(format!(
            "offline_compiler partial_llm_compile [{}#{}]: {succeeded_batches}/{total_batches} batches succeeded",
            entry.book_name, entry.uid
        ));
    }

    CompiledWorkItem {
        entry: None,
        bundle,
        llm_semantic_extras,
        used_llm,
        prompt_tokens: total_prompt_tokens,
        completion_tokens: total_completion_tokens,
        diagnostics,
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
            "7. dependencies (optional, <=8): directed links to OTHER entries [{target, relation(triggers|requires|references|supersedes), confidence(0.54..1.0)}].\n",
            "JSON schema:\n",
            "{\"core_card\":\"...\",\"disambiguation_hints\":[\"...\"],\"aliases\":[\"...\"],\"units\":[{\"unit_id\":\"...\",\"facet\":\"...\",\"domain_slot\":\"...\",\"exclusive_group\":\"...\",\"title\":\"...\",\"compact_text\":\"...\",\"activation_condition\":\"...\",\"trigger_intents\":[\"...\"]}],\"triples\":[{\"subject\":\"...\",\"predicate\":\"...\",\"object\":\"...\",\"view_kind\":\"world\",\"unit_id\":\"...\"}],\"dependencies\":[{\"target\":\"...\",\"relation\":\"triggers\",\"confidence\":0.85}]}"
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
            "4. dependencies (optional, <=8): directed links to OTHER entries [{target, relation(triggers|requires|references|supersedes), confidence(0.54..1.0)}].\n",
            "JSON schema:\n",
            "{\"units\":[{\"unit_id\":\"...\",\"facet\":\"...\",\"domain_slot\":\"...\",\"exclusive_group\":\"...\",\"title\":\"...\",\"compact_text\":\"...\",\"activation_condition\":\"...\",\"trigger_intents\":[\"...\"]}],\"triples\":[{\"subject\":\"...\",\"predicate\":\"...\",\"object\":\"...\",\"view_kind\":\"world\",\"unit_id\":\"...\"}],\"dependencies\":[{\"target\":\"...\",\"relation\":\"triggers\",\"confidence\":0.85}]}"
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
) {
    let orig_input_fingerprint = bundle.entry.input_fingerprint.clone();
    let orig_entry_requires_runtime_eval = bundle.entry.requires_runtime_eval;

    if is_first_batch {
        if !output.core_card.trim().is_empty() && !orig_entry_requires_runtime_eval {
            bundle.entry.core_card =
                truncate_to_token_budget(output.core_card.trim(), CORE_CARD_MAX_TOKENS);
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
        merge_unique_strings(
            &mut bundle.entry.disambiguation_hints,
            filtered_hints,
            MAX_DISAMBIGUATION_HINTS,
        );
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

        if is_entity_facet {
            if !patch_facet.is_empty() {
                let facet_lower = patch_facet.to_ascii_lowercase();
                if !matches!(
                    facet_lower.as_str(),
                    "style_rule" | "sensory_rule" | "mechanics"
                ) {
                    unit.facet = patch_facet.to_string();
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
                }
            }
            if explicit_group.is_empty() {
                if !patch_group.is_empty() {
                    let group_lower = patch_group.to_ascii_lowercase();
                    if !group_lower.starts_with("skill:") {
                        unit.exclusive_group = patch_group.to_string();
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
            }
            if !patch_slot.is_empty() {
                unit.domain_slot = patch_slot.to_string();
            }
            if explicit_group.is_empty() {
                if !patch_group.is_empty() {
                    let allow_group = unit.unit_kind == UnitKind::SkillDirective
                        || !patch_group.to_ascii_lowercase().starts_with("skill:");
                    if allow_group {
                        unit.exclusive_group = patch_group.to_string();
                    }
                }
            } else {
                unit.exclusive_group = explicit_group.to_string();
            }
        }

        if !patch.title.trim().is_empty() {
            unit.title = patch.title.trim().to_string();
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
        }
        unit.requires_runtime_eval = orig_unit_requires_runtime_eval;
        if !patch.activation_condition.trim().is_empty() {
            unit.activation_condition = truncate_to_token_budget(
                patch.activation_condition.trim(),
                ACTIVATION_CONDITION_MAX_TOKENS,
            );
        }
        if !patch.trigger_intents.is_empty() {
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
            llm_semantic_extras
                .dependencies
                .push(LlmExtractedDependency {
                    target_raw: target_raw.to_string(),
                    relation,
                    confidence,
                    source_unit_id,
                    target_unit_id: raw_dep.target_unit_id.trim().to_string(),
                    polarity: raw_dep.polarity,
                    activation_confidence: raw_dep.activation_confidence,
                    activation_condition: raw_dep.activation_condition,
                });
            added_deps += 1;
        }
    }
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
    }
}

fn resolve_llm_dependency_semantics(
    dep: &LlmExtractedDependency,
) -> (DependencyPolarity, f32, String) {
    let polarity = dep
        .polarity
        .as_deref()
        .and_then(DependencyPolarity::try_parse_str)
        .unwrap_or(DependencyPolarity::Positive);
    let default_activation_confidence = match polarity {
        DependencyPolarity::Positive => 0.92,
        DependencyPolarity::Negated | DependencyPolarity::DeprecatedOrSuperseded => 0.05,
        DependencyPolarity::Uncertain => 0.58,
    };
    let activation_confidence = match dep.activation_confidence {
        Some(c) if c.is_finite() => c.clamp(0.0, 1.0),
        _ => default_activation_confidence,
    };
    let activation_condition = dep
        .activation_condition
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars_utf8(s, LLM_ACTIVATION_CONDITION_MAX_CHARS).to_string())
        .unwrap_or_default();
    (polarity, activation_confidence, activation_condition)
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
    let deduped = deduplicate_and_sort_edges(edges);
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

fn resolve_llm_dependencies_against_aliases(
    sources: &[(&str, i64, &[LlmExtractedDependency])],
    all_aliases: &[CompiledEntityAlias],
) -> Vec<CompiledDependencyEdge> {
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
    let mut out = Vec::<CompiledDependencyEdge>::new();

    for &(source_book, source_uid, deps) in sources {
        let source_key = (source_book.to_string(), source_uid);
        let entry_self_norms = self_entry_aliases.get(&source_key);

        for dep in deps {
            let target_norm = normalize_entity_token(&dep.target_raw);
            if target_norm.is_empty() {
                continue;
            }
            let (polarity, activation_confidence, activation_condition) =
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
                        out.push(CompiledDependencyEdge {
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
                        });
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
                    out.push(CompiledDependencyEdge {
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
                    });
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
        EdgeResolutionSource::ExactAlias => 5,
        EdgeResolutionSource::NormalizedAlias => 4,
        EdgeResolutionSource::FuzzyAlias => 3,
        EdgeResolutionSource::LlmCompiled => 2,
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

fn should_replace_compiled_edge(
    existing: &CompiledDependencyEdge,
    candidate: &CompiledDependencyEdge,
) -> bool {
    let existing_tier = edge_semantic_tier(existing);
    let candidate_tier = edge_semantic_tier(candidate);
    if candidate_tier != existing_tier {
        return candidate_tier > existing_tier;
    }
    if (candidate.confidence - existing.confidence).abs() > 1e-5 {
        return candidate.confidence > existing.confidence;
    }
    if (candidate.activation_confidence - existing.activation_confidence).abs() > 1e-5 {
        return candidate.activation_confidence > existing.activation_confidence;
    }
    let cand_rel = edge_relation_rank(candidate.relation);
    let exist_rel = edge_relation_rank(existing.relation);
    if cand_rel != exist_rel {
        return cand_rel > exist_rel;
    }
    edge_resolution_source_rank(candidate.resolution_source)
        > edge_resolution_source_rank(existing.resolution_source)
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

fn deduplicate_and_sort_edges(edges: Vec<CompiledDependencyEdge>) -> Vec<CompiledDependencyEdge> {
    type EdgeKey = (String, i64, String, String, i64, String);
    let mut map = HashMap::<EdgeKey, CompiledDependencyEdge>::new();
    for edge in edges {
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
        map.entry(key)
            .and_modify(|existing| {
                if should_replace_compiled_edge(existing, &edge) {
                    *existing = edge.clone();
                }
            })
            .or_insert(edge);
    }
    let mut out: Vec<CompiledDependencyEdge> = map.into_values().collect();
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

fn is_unit_eligible_for_unit_vector(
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
}
