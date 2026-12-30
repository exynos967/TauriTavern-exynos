//! Compile-on-Write incremental offline WorldInfo IR builder.
//!
//! Always runs deterministic Rust span extraction (`compile_entry_locally`) first so
//! every `CompiledUnit` preserves byte-accurate UTF-8 provenance spans (`byte_start..byte_end`),
//! and optionally enriches long foreground entries concurrently via `WorldCompilerLlmClient`.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use serde::Deserialize;
use serde_json::json;
use tokio::sync::Semaphore;

use crate::errors::ApplicationError;
use tt_domain::models::world_info::WorldEntry;
use tt_domain::models::world_info::compiler::{
    CompiledEntryBundle, CompiledEntryRecord, CompiledTriple, CompiledUnit, CompilerSourceMode,
    EntryAudience, EntrySemanticRole, TripleViewKind, UnitKind, WORLD_IR_VERSION,
    build_book_manifest, compile_entry_locally, detect_entry_role_and_audience,
};
use tt_domain::models::world_info::distill::{
    estimate_tokens_fast, sha256_hex, truncate_to_token_budget,
};
use tt_ports::repositories::world_compiler_repository::BookManifestUpdate;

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

/// Controls incremental caching, optional LLM semantic enrichment, and concurrency.
#[derive(Debug, Clone)]
pub struct CompileBooksOptions {
    pub use_llm: bool,
    pub force_recompile: bool,
    pub max_concurrency: usize,
}

impl Default for CompileBooksOptions {
    fn default() -> Self {
        Self {
            use_llm: false,
            force_recompile: false,
            max_concurrency: 4,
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
    bundle: CompiledEntryBundle,
    used_llm: bool,
    prompt_tokens: usize,
    completion_tokens: usize,
    diagnostics: Vec<String>,
}

impl WorldCompilerService {
    /// Incrementally compiles one or more WorldInfo books into typed IR bundles and manifests.
    pub async fn compile_books(
        &self,
        book_names: &[String],
        options: &CompileBooksOptions,
        llm: Option<&dyn WorldCompilerLlmClient>,
    ) -> Result<CompileBooksReport, ApplicationError> {
        let mut report = CompileBooksReport::default();
        let mut seen_books = HashSet::<String>::new();
        let concurrency = options.max_concurrency.clamp(1, 8);
        let now_ms = now_epoch_ms();

        for raw_book in book_names {
            let book_name = raw_book.trim();
            if book_name.is_empty() || !seen_books.insert(book_name.to_string()) {
                continue;
            }

            let book_slice = [book_name.to_string()];
            let meta = self
                .world_info_repository
                .get_world_book_meta(book_name)
                .await?;
            let entries = self.world_info_repository.list_entries(book_name).await?;
            let existing_entries = self
                .world_compiler_repository
                .list_compiled_entries(&book_slice)
                .await?;
            let existing_units = self
                .world_compiler_repository
                .list_compiled_units(&book_slice)
                .await?;
            let existing_manifests = self
                .world_compiler_repository
                .list_book_manifests(&book_slice)
                .await?;

            let existing_by_uid: HashMap<i64, CompiledEntryRecord> = existing_entries
                .into_iter()
                .map(|rec| (rec.uid, rec))
                .collect();
            let has_existing_units = !existing_units.is_empty();
            let mut existing_units_by_uid = HashMap::<i64, Vec<CompiledUnit>>::new();
            for unit in existing_units {
                existing_units_by_uid
                    .entry(unit.uid)
                    .or_default()
                    .push(unit);
            }

            let mut live_entries = Vec::<(i64, String)>::with_capacity(entries.len());
            let mut cached_bundles = Vec::<CompiledEntryBundle>::new();
            let mut to_compile = Vec::<(WorldEntry, CompiledEntryBundle, bool)>::new();

            for entry in entries {
                let entry_sha = effective_entry_sha256(&entry);
                let effective_tokens = effective_entry_tokens(&entry);
                let (live_role, live_audience, live_guarded) =
                    detect_entry_role_and_audience(&entry);
                live_entries.push((entry.uid, entry_sha.clone()));

                if let Some(existing) = existing_by_uid.get(&entry.uid) {
                    let existing_units_for_uid = existing_units_by_uid
                        .get(&entry.uid)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);

                    let needs_llm_upgrade = options.use_llm
                        && llm.is_some()
                        && existing.compiler_mode == CompilerSourceMode::LocalHeuristic
                        && live_audience == EntryAudience::Foreground
                        && live_role != EntrySemanticRole::AssetComponent
                        && live_guarded.is_none()
                        && effective_tokens > LLM_UPGRADE_TOKEN_THRESHOLD;

                    let is_fresh_cache = !options.force_recompile
                        && is_entry_ir_fresh(&entry, existing, existing_units_for_uid)
                        && !needs_llm_upgrade;

                    if is_fresh_cache {
                        report.entries_skipped_cached += 1;
                        let units = existing_units_by_uid.remove(&entry.uid).unwrap_or_default();
                        cached_bundles.push(CompiledEntryBundle {
                            entry: existing.clone(),
                            units,
                            triples: Vec::new(),
                        });
                        continue;
                    }
                }

                // Always extract Rust-verified UTF-8 byte spans first.
                let local_bundle = compile_entry_locally(&entry, now_ms);
                let eligible_for_llm = options.use_llm
                    && llm.is_some()
                    && local_bundle.entry.audience == EntryAudience::Foreground
                    && local_bundle.entry.guarded_external_predicate.is_none()
                    && effective_tokens > LLM_UPGRADE_TOKEN_THRESHOLD
                    && !local_bundle.units.is_empty();

                to_compile.push((entry, local_bundle, eligible_for_llm));
            }

            // Concurrently run optional LLM semantic enrichment bounded by semaphore.
            // All LLM network calls complete strictly outside any storage transaction.
            let semaphore = Arc::new(Semaphore::new(concurrency));
            let mut tasks = Vec::with_capacity(to_compile.len());
            for (entry, local_bundle, eligible_for_llm) in to_compile {
                let sem = Arc::clone(&semaphore);
                tasks.push(async move {
                    if !eligible_for_llm {
                        return CompiledWorkItem {
                            bundle: local_bundle,
                            used_llm: false,
                            prompt_tokens: 0,
                            completion_tokens: 0,
                            diagnostics: Vec::new(),
                        };
                    }
                    let Some(client) = llm else {
                        return CompiledWorkItem {
                            bundle: local_bundle,
                            used_llm: false,
                            prompt_tokens: 0,
                            completion_tokens: 0,
                            diagnostics: Vec::new(),
                        };
                    };
                    let _permit = sem.acquire_owned().await.ok();
                    enrich_bundle_with_llm(&entry, local_bundle, client).await
                });
            }

            let work_results = join_all_ordered(tasks).await;

            let mut newly_compiled_bundles =
                Vec::<CompiledEntryBundle>::with_capacity(work_results.len());
            for item in work_results {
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
            let expected_book_revision = meta.as_ref().map(|m| m.revision);
            let book_revision = expected_book_revision.unwrap_or(0);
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
                if !existing_by_uid.is_empty()
                    || has_existing_units
                    || !existing_manifests.is_empty()
                {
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
                }
            }

            report.books_processed += 1;
        }

        Ok(report)
    }
}

pub(super) fn effective_entry_sha256(entry: &WorldEntry) -> String {
    if entry.content_sha256.is_empty() {
        sha256_hex(&entry.content)
    } else {
        entry.content_sha256.clone()
    }
}

/// Validates whether a persisted `CompiledEntryRecord` and its units remain fresh for `entry`,
/// checking content hash, IR version, live role/audience/guarded predicate classification,
/// update timestamp, inclusion group consistency, and unit presence invariants.
pub(super) fn is_entry_ir_fresh(
    entry: &WorldEntry,
    existing: &CompiledEntryRecord,
    existing_units: &[CompiledUnit],
) -> bool {
    let entry_sha = effective_entry_sha256(entry);
    if existing.content_sha256 != entry_sha || existing.ir_version != WORLD_IR_VERSION {
        return false;
    }

    let (live_role, live_audience, live_guarded) = detect_entry_role_and_audience(entry);
    if existing.role_kind != live_role
        || existing.audience != live_audience
        || existing.guarded_external_predicate != live_guarded
    {
        return false;
    }

    if entry.updated_at_ms > existing.compiled_at_ms {
        return false;
    }

    let expects_units = live_audience == EntryAudience::Foreground
        && live_role != EntrySemanticRole::AssetComponent
        && live_guarded.is_none()
        && !entry.content.trim().is_empty();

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

    for (batch_idx, start) in (0..total_units).step_by(MAX_UNITS_PER_LLM_BATCH).enumerate() {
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
    if is_first_batch {
        if !output.core_card.trim().is_empty() {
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
    let mut patch_by_id = HashMap::<String, LlmCompiledUnitPatch>::with_capacity(output.units.len());
    for patch in output.units {
        let id = patch.unit_id.trim();
        if !id.is_empty() && allowed_batch_unit_ids.contains(id) {
            patch_by_id.insert(id.to_string(), patch);
        }
    }

    // Preserve every Rust-extracted unit and its immutable identity/span fields:
    // `unit_id`, `byte_start`, `byte_end`, `token_count`, and `unit_kind`.
    // Explicit source `inclusion_group` ALWAYS takes precedence over LLM output so
    // LLM patches never override user-authored exclusivity or invalidate `is_entry_ir_fresh`.
    let explicit_group = entry.inclusion_group.trim();
    for unit in &mut bundle.units {
        if !allowed_batch_unit_ids.contains(&unit.unit_id) {
            continue;
        }
        if !explicit_group.is_empty() {
            unit.exclusive_group = explicit_group.to_string();
        }
        let Some(patch) = patch_by_id.remove(&unit.unit_id) else {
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
            if !patch_slot.is_empty() {
                let slot_lower = patch_slot.to_ascii_lowercase();
                let forbidden_slot = slot_lower.starts_with("prose_")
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
                if unit.exclusive_group.to_ascii_lowercase().starts_with("skill:") {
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
                    if !matches!(group_lower.as_str(), "skill:prose_style" | "skill:sensory_craft") {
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
        if !patch.compact_text.trim().is_empty() {
            let max_tok = if is_mechanics_skill {
                COMPACT_TEXT_MECHANICS_MAX_TOKENS
            } else if is_entity_facet || is_sensory_skill {
                COMPACT_TEXT_CONCISE_MAX_TOKENS
            } else {
                COMPACT_TEXT_DEFAULT_MAX_TOKENS
            };
            unit.compact_text = truncate_to_token_budget(patch.compact_text.trim(), max_tok);
        }
        if !patch.activation_condition.trim().is_empty() {
            unit.activation_condition = truncate_to_token_budget(
                patch.activation_condition.trim(),
                ACTIVATION_CONDITION_MAX_TOKENS,
            );
        }
        if !patch.trigger_intents.is_empty() {
            let mut merged_intents = Vec::<String>::new();
            merge_unique_strings(&mut merged_intents, patch.trigger_intents, MAX_TRIGGER_INTENTS);
            merge_unique_strings(
                &mut merged_intents,
                std::mem::take(&mut unit.trigger_intents),
                MAX_TRIGGER_INTENTS,
            );
            unit.trigger_intents = merged_intents;
        }
    }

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
