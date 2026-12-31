//! Compile-on-Write incremental offline WorldInfo IR builder.
//!
//! Always runs deterministic Rust span extraction (`compile_entry_locally`) first so
//! every `CompiledUnit` preserves byte-accurate UTF-8 provenance spans (`byte_start..byte_end`),
//! and optionally enriches long foreground entries concurrently via `WorldCompilerLlmClient`.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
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
    BOOK_SENSORY_PROPAGATION_MIN_ENTRIES, BOOK_SENSORY_PROPAGATION_MIN_RATIO, CompiledEntryBundle,
    CompiledEntryRecord, CompiledTriple, CompiledUnit, CompilerSourceMode, EntryAudience,
    EntrySemanticRole, TripleViewKind, UnitKind, WORLD_IR_VERSION,
    apply_sensory_pack_propagation_to_bundle, build_book_manifest, compile_entry_locally,
    compute_entry_compile_fingerprint, is_sensory_craft_entry_bundle,
};
use tt_domain::models::world_info::distill::{
    estimate_tokens_fast, sha256_hex, truncate_to_token_budget,
};
use tt_ports::repositories::vector_repository::{
    LocalEmbeddingModel, VectorMetadata, VectorRecord, VectorScope,
};
use tt_ports::repositories::world_compiler_repository::BookManifestUpdate;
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

struct CompiledWorkItem {
    entry: Option<WorldEntry>,
    bundle: CompiledEntryBundle,
    used_llm: bool,
    prompt_tokens: usize,
    completion_tokens: usize,
    diagnostics: Vec<String>,
}

struct BookCompilePlan {
    live_entries: Vec<(i64, String)>,
    cached_bundles: Vec<CompiledEntryBundle>,
    to_compile: Vec<(WorldEntry, CompiledEntryBundle, bool)>,
    skipped_cached: usize,
    has_existing_units: bool,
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
        let mut report = CompileBooksReport::default();
        let mut seen_books = HashSet::<String>::new();
        let concurrency = options.max_concurrency.clamp(1, 8);
        let now_ms = now_epoch_ms();
        let vector_sync_enabled = options.sync_unit_vectors
            && self.vector_repository().is_some()
            && self.embedding_service().is_some();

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
                if vector_sync_enabled {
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
                report.entries_skipped_cached += headers.len();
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
                            entry: vector_sync_enabled.then_some(entry),
                            bundle: local_bundle,
                            used_llm: false,
                            prompt_tokens: 0,
                            completion_tokens: 0,
                            diagnostics: Vec::new(),
                        };
                    }
                    let Some(client) = llm else {
                        return CompiledWorkItem {
                            entry: vector_sync_enabled.then_some(entry),
                            bundle: local_bundle,
                            used_llm: false,
                            prompt_tokens: 0,
                            completion_tokens: 0,
                            diagnostics: Vec::new(),
                        };
                    };
                    let _permit = sem.acquire_owned().await.ok();
                    let mut item = enrich_bundle_with_llm(&entry, local_bundle, client).await;
                    if vector_sync_enabled {
                        item.entry = Some(entry);
                    }
                    item
                });
            }

            let work_results = join_all_ordered(tasks).await;

            let mut newly_compiled_bundles =
                Vec::<CompiledEntryBundle>::with_capacity(work_results.len());
            let mut prefetched_entries = HashMap::<i64, WorldEntry>::new();
            for item in work_results {
                if let Some(entry) = item.entry {
                    prefetched_entries.insert(entry.uid, entry);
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
                let manifest_matches = existing_manifests.first().is_some_and(|m| {
                    m.book_revision == book_revision
                        && m.compiled_entry_count == all_live_bundles.len()
                });
                let manifest_needs_update =
                    !newly_compiled_bundles.is_empty() || has_stale_entries || !manifest_matches;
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

                if !newly_compiled_bundles.is_empty()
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

                if vector_sync_enabled {
                    let mut compiled_by_uid =
                        HashMap::<i64, CompiledEntryRecord>::with_capacity(all_live_bundles.len());
                    let mut all_units = Vec::<CompiledUnit>::new();
                    for bundle in all_live_bundles {
                        compiled_by_uid.insert(bundle.entry.uid, bundle.entry);
                        all_units.extend(bundle.units);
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
            }

            report.books_processed += 1;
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
                &mut to_compile,
                &mut skipped_cached,
            );
        }

        Ok(Some(BookCompilePlan {
            live_entries,
            cached_bundles,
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
                &mut to_compile,
                &mut skipped_cached,
            );
        }

        Ok(BookCompilePlan {
            live_entries,
            cached_bundles,
            to_compile,
            skipped_cached,
            has_existing_units,
        })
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
            "JSON schema:\n",
            "{\"core_card\":\"...\",\"disambiguation_hints\":[\"...\"],\"units\":[{\"unit_id\":\"...\",\"facet\":\"...\",\"domain_slot\":\"...\",\"exclusive_group\":\"...\",\"title\":\"...\",\"compact_text\":\"...\",\"activation_condition\":\"...\",\"trigger_intents\":[\"...\"]}],\"triples\":[{\"subject\":\"...\",\"predicate\":\"...\",\"object\":\"...\",\"view_kind\":\"world\",\"unit_id\":\"...\"}]}"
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
            "JSON schema:\n",
            "{\"units\":[{\"unit_id\":\"...\",\"facet\":\"...\",\"domain_slot\":\"...\",\"exclusive_group\":\"...\",\"title\":\"...\",\"compact_text\":\"...\",\"activation_condition\":\"...\",\"trigger_intents\":[\"...\"]}],\"triples\":[{\"subject\":\"...\",\"predicate\":\"...\",\"object\":\"...\",\"view_kind\":\"world\",\"unit_id\":\"...\"}]}"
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
    }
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
    use std::collections::{HashMap, HashSet};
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
        CompiledBookManifest, CompiledEntryBundle, CompiledEntryRecord, CompiledTriple,
        CompiledUnit, EntrySemanticRole,
    };
    use tt_domain::models::world_info::distill::refresh_entry_derived_fields;
    use tt_domain::models::world_info::{WorldBookMeta, WorldEntry, WorldEntryL1Source};
    use tt_ports::repositories::world_compiler_repository::{
        BookManifestUpdate, CompiledUnitFtsHit, WorldCompilerRepository,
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
        list_compiled_units_calls: AtomicUsize,
        publish_calls: AtomicUsize,
    }

    impl CountingMemoryCompilerRepo {
        fn reset_counts(&self) {
            self.list_compiled_units_calls.store(0, Ordering::SeqCst);
            self.publish_calls.store(0, Ordering::SeqCst);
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
            let mut entries = self.entries.lock().await;
            let mut units = self.units.lock().await;
            let mut triples = self.triples.lock().await;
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
            units.retain(|_, u| !(u.book_name == book_name && stale_uids.contains(&u.uid)));
            triples.retain(|t| !(t.book_name == book_name && stale_uids.contains(&t.uid)));
            Ok(stale_uids.len())
        }
        async fn publish_compiled_book_snapshot(
            &self,
            book_name: &str,
            _expected_book_revision: Option<i64>,
            live_entries: &[(i64, String)],
            bundles: Vec<CompiledEntryBundle>,
            manifest: BookManifestUpdate,
        ) -> Result<usize, DomainError> {
            self.publish_calls.fetch_add(1, Ordering::SeqCst);
            let pruned = self.prune_stale_book_ir(book_name, live_entries).await?;
            let upsert_manifest = match manifest {
                BookManifestUpdate::Upsert(m) => Some(m),
                BookManifestUpdate::Delete => {
                    self.manifests.lock().await.remove(book_name);
                    None
                }
                BookManifestUpdate::Keep => None,
            };
            self.upsert_compiled_book_bundles(bundles, upsert_manifest)
                .await?;
            Ok(pruned)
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
}
