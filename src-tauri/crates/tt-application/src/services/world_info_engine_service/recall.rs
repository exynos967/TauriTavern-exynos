use std::collections::{HashMap, HashSet};

use crate::errors::ApplicationError;
use tt_contracts::context_compiler::CompilationMode;
use tt_contracts::observability::{
    WorldInfoInjectedLevel, WorldInfoRecallSource, WorldInfoRetrievalEntryTraceDto,
    WorldInfoRetrievalTraceDto,
};
use tt_domain::macro_engine::MacroEngine;
use tt_domain::models::world_info::WorldEntry;
use tt_domain::models::world_info::distill::SHORT_ENTRY_TOKEN_THRESHOLD;
use tt_domain::models::world_info::matcher::{
    GreenLightCandidate, GreenLightHitReason, evaluate_green_light,
};

use super::WorldInfoEngineService;
use super::helpers::{
    build_l0_catalog, build_recent_query_text, build_trace_entry, entry_budget_cap,
    push_unique_source, record_outlet, render_entry_text, sort_ephemeral_dynamic_entries,
};
use super::types::{
    AGENT_LONG_L2_MAX_ENTRIES, InjectedWorldEntry, RRF_K, SAFETY_CONTEXT_CAP_RATIO,
    WorldInfoActivationRequest, WorldInfoActivationResult,
};

struct DynamicCandidate {
    idx: usize,
    tier: &'static str,
    tier_rank: u8,
    fused_score: f32,
}

impl WorldInfoEngineService {
    // =========================================================================
    // 4-Path Hybrid Recall + Hard Token Budget + Dual Anti-Laziness Insurance
    // =========================================================================

    pub async fn activate_for_context(
        &self,
        request: &WorldInfoActivationRequest,
        macros: &MacroEngine,
    ) -> Result<WorldInfoActivationResult, ApplicationError> {
        if request.scoped_books.is_empty() {
            return Ok(WorldInfoActivationResult {
                next_timed_state: request.scan.timed_state.clone(),
                ..Default::default()
            });
        }

        // Load all entries across scoped books while preserving scope and book rank.
        let mut seen_books = HashSet::<String>::new();
        let mut unique_book_names = Vec::<String>::new();
        let mut candidates = Vec::<GreenLightCandidate>::new();

        for (rank, (scope, book_name)) in request.scoped_books.iter().enumerate() {
            if book_name.trim().is_empty() || !seen_books.insert(book_name.clone()) {
                continue;
            }
            unique_book_names.push(book_name.clone());
            let entries = self.world_info_repository.list_entries(book_name).await?;
            for entry in entries {
                candidates.push(GreenLightCandidate {
                    scope: *scope,
                    book_rank: rank,
                    entry,
                });
            }
        }

        if candidates.is_empty() {
            return Ok(WorldInfoActivationResult {
                next_timed_state: request.scan.timed_state.clone(),
                ..Default::default()
            });
        }

        let enabled_entries: Vec<&WorldEntry> = candidates
            .iter()
            .map(|c| &c.entry)
            .filter(|e| !e.disabled)
            .collect();
        let (l0_catalog_text, l0_catalog_tokens) = build_l0_catalog(&enabled_entries);

        let mut diagnostics = Vec::<String>::new();
        let index_by_key: HashMap<(String, i64), usize> = candidates
            .iter()
            .enumerate()
            .map(|(idx, c)| ((c.entry.book_name.clone(), c.entry.uid), idx))
            .collect();

        // ---------------------------------------------------------------------
        // Path 1: ST Deterministic Green-Light
        // ---------------------------------------------------------------------
        let green_out = evaluate_green_light(
            &candidates,
            &request.scan,
            &request.green_light_config,
            macros,
        );
        diagnostics.extend(green_out.diagnostics);

        let mut constant_indices = Vec::<usize>::new();
        let mut tier_a_dynamic = Vec::<(usize, WorldInfoRecallSource, f32)>::new();
        let mut tier_b_green = Vec::<(usize, f32)>::new();
        let mut sources_by_idx = HashMap::<usize, Vec<WorldInfoRecallSource>>::new();
        let mut raw_score_by_idx = HashMap::<usize, f32>::new();
        let mut seed_indices = Vec::<usize>::new();

        for hit in &green_out.hits {
            let idx = hit.candidate_index;
            let src = match hit.reason {
                GreenLightHitReason::Constant => {
                    constant_indices.push(idx);
                    WorldInfoRecallSource::Constant
                }
                GreenLightHitReason::Sticky => {
                    tier_a_dynamic.push((idx, WorldInfoRecallSource::Sticky, 100.0));
                    seed_indices.push(idx);
                    WorldInfoRecallSource::Sticky
                }
                GreenLightHitReason::DecoratorActivate => {
                    tier_a_dynamic.push((idx, WorldInfoRecallSource::Decorator, 100.0));
                    seed_indices.push(idx);
                    WorldInfoRecallSource::Decorator
                }
                GreenLightHitReason::ForcedActivate => {
                    tier_a_dynamic.push((idx, WorldInfoRecallSource::GreenLight, 100.0));
                    seed_indices.push(idx);
                    WorldInfoRecallSource::GreenLight
                }
                GreenLightHitReason::KeywordDirect | GreenLightHitReason::KeywordRecursive => {
                    let s = hit.match_score as f32;
                    tier_b_green.push((idx, s));
                    seed_indices.push(idx);
                    WorldInfoRecallSource::GreenLight
                }
            };
            push_unique_source(&mut sources_by_idx, idx, src);
            raw_score_by_idx
                .entry(idx)
                .or_insert(hit.match_score as f32);
        }

        let query_text = build_recent_query_text(&request.scan.messages, 2);

        // ---------------------------------------------------------------------
        // Path 2: SQLite FTS5 Trigram (+ short-query INSTR fallback)
        // ---------------------------------------------------------------------
        let mut rrf_scores = HashMap::<usize, f32>::new();
        if !request.enable_fts {
            diagnostics.push("fts: disabled".to_string());
        } else if query_text.is_empty() {
            diagnostics.push("fts: skipped (empty query text)".to_string());
        } else {
            let fts_hits = self
                .world_info_repository
                .search_entries_fts(&query_text, Some(&unique_book_names), false, 30)
                .await
                .map_err(|err| {
                    ApplicationError::InternalError(format!(
                        "WorldInfo FTS5 recall failed for books {:?}: {err}",
                        unique_book_names
                    ))
                })?;
            for (rank, hit) in fts_hits.into_iter().enumerate() {
                if let Some(&idx) = index_by_key.get(&(hit.entry.book_name.clone(), hit.entry.uid))
                {
                    *rrf_scores.entry(idx).or_insert(0.0) += 1.0 / (RRF_K + (rank + 1) as f32);
                    push_unique_source(&mut sources_by_idx, idx, WorldInfoRecallSource::Fts5);
                    raw_score_by_idx
                        .entry(idx)
                        .and_modify(|s| *s = s.max(hit.rank))
                        .or_insert(hit.rank);
                    if seed_indices.len() < 12 && !seed_indices.contains(&idx) {
                        seed_indices.push(idx);
                    }
                }
            }
        }

        // ---------------------------------------------------------------------
        // Path 3: Isolated Vector Semantic Search (`worldinfo-v1.redb`)
        // ---------------------------------------------------------------------
        if !request.enable_vector {
            diagnostics.push("vector: disabled".to_string());
        } else if query_text.is_empty() {
            diagnostics.push("vector: skipped (empty query text)".to_string());
        } else if request.vector_top_k == 0 {
            diagnostics.push("vector: skipped (vector_top_k=0)".to_string());
        } else {
            let vector_hits = self
                .query_vector_books(
                    &unique_book_names,
                    request.local_embedding_model,
                    &query_text,
                    request.vector_top_k,
                    request.vector_threshold,
                    &mut diagnostics,
                )
                .await?;
            let mut all_matches = Vec::<(usize, f32)>::new();
            for (book, uid, score) in vector_hits {
                if let Some(&idx) = index_by_key.get(&(book, uid)) {
                    all_matches.push((idx, score));
                }
            }
            for (rank, (idx, score)) in all_matches.into_iter().enumerate() {
                *rrf_scores.entry(idx).or_insert(0.0) += 1.2 / (RRF_K + (rank + 1) as f32);
                push_unique_source(&mut sources_by_idx, idx, WorldInfoRecallSource::Vector);
                raw_score_by_idx
                    .entry(idx)
                    .and_modify(|s| *s = s.max(score))
                    .or_insert(score);
                if seed_indices.len() < 12 && !seed_indices.contains(&idx) {
                    seed_indices.push(idx);
                }
            }
        }

        // ---------------------------------------------------------------------
        // Path 4: SQLite `world_edges` Multi-Hop Entity-Relation Expansion
        // ---------------------------------------------------------------------
        if !request.enable_graph {
            diagnostics.push("graph: disabled".to_string());
        } else if request.graph_max_depth == 0 {
            diagnostics.push("graph: skipped (graph_max_depth=0)".to_string());
        } else {
            let graph_seeds: Vec<(String, i64)> = seed_indices
                .iter()
                .take(8)
                .map(|&seed_idx| {
                    let seed_entry = &candidates[seed_idx].entry;
                    (seed_entry.book_name.clone(), seed_entry.uid)
                })
                .collect();
            let neighbor_weights = self
                .expand_graph_neighbors(
                    &graph_seeds,
                    &unique_book_names,
                    request.graph_max_depth.clamp(1, 2),
                    request.graph_min_edge_weight,
                    &mut diagnostics,
                )
                .await?;
            let mut graph_scores = HashMap::<usize, f32>::new();
            for ((book, uid), weight) in neighbor_weights {
                if let Some(&nbr_idx) = index_by_key.get(&(book, uid))
                    && !candidates[nbr_idx].entry.disabled
                {
                    *graph_scores.entry(nbr_idx).or_insert(0.0) += weight;
                }
            }
            let mut graph_ranked: Vec<(usize, f32)> = graph_scores.into_iter().collect();
            graph_ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            for (rank, (idx, score)) in graph_ranked.into_iter().take(20).enumerate() {
                *rrf_scores.entry(idx).or_insert(0.0) += 0.9 / (RRF_K + (rank + 1) as f32);
                push_unique_source(&mut sources_by_idx, idx, WorldInfoRecallSource::Graph);
                raw_score_by_idx
                    .entry(idx)
                    .and_modify(|s| *s = s.max(score))
                    .or_insert(score);
            }
        }

        // ---------------------------------------------------------------------
        // 3-Tier Fusion + Hard Token Budget + Dual Anti-Laziness L2/L1 Assembly
        // ---------------------------------------------------------------------
        let pct_cap =
            ((request.context_limit as f64) * request.budget_pct.clamp(0.0, 1.0)).floor() as usize;
        let effective_budget = if request.hard_token_cap > 0 {
            pct_cap.min(request.hard_token_cap)
        } else {
            pct_cap
        };
        let safety_ceiling =
            ((request.context_limit as f64) * SAFETY_CONTEXT_CAP_RATIO).floor() as usize;

        let mut static_constant_entries = Vec::<InjectedWorldEntry>::new();
        let mut ephemeral_dynamic_entries = Vec::<InjectedWorldEntry>::new();
        let mut outlets = HashMap::<String, String>::new();
        let mut activated_refs = HashSet::<String>::new();
        let mut trace_entries = Vec::<WorldInfoRetrievalEntryTraceDto>::new();
        let mut consumed = HashSet::<usize>::new();
        let mut used_tokens = 0usize;

        // 1. Constant (Blue-Light) entries -> StaticPrefix (deterministic order by book, uid).
        // Ordinary constant entries share `effective_budget` with dynamic entries so static
        // prefix entries (including short ones) can never bypass `hard_token_cap`. Only entries
        // explicitly flagged `ignore_budget` may use the auditable `safety_ceiling` relaxation.
        constant_indices.sort_by(|&a, &b| {
            candidates[a]
                .entry
                .book_name
                .cmp(&candidates[b].entry.book_name)
                .then_with(|| candidates[a].entry.uid.cmp(&candidates[b].entry.uid))
        });
        for idx in constant_indices {
            if !consumed.insert(idx) {
                continue;
            }
            let entry = &candidates[idx].entry;
            let rendered = render_entry_text(&entry.content, macros);
            let tokens = self
                .count_tokens_cached(&request.tokenizer_model, &rendered, entry)
                .await;
            let (budget_cap, drop_reason) =
                entry_budget_cap(entry.ignore_budget, effective_budget, safety_ceiling);
            if used_tokens + tokens <= budget_cap {
                used_tokens += tokens;
                record_outlet(&mut outlets, entry, &rendered);
                activated_refs.insert(entry.canonical_ref());
                static_constant_entries.push(InjectedWorldEntry {
                    entry: entry.clone(),
                    level: WorldInfoInjectedLevel::L2,
                    rendered_text: rendered,
                    tokens,
                    tier: "tier_a_constant",
                    sources: vec![WorldInfoRecallSource::Constant],
                });
                trace_entries.push(build_trace_entry(
                    entry,
                    "tier_a_constant",
                    vec![WorldInfoRecallSource::Constant],
                    1.0,
                    100.0,
                    WorldInfoInjectedLevel::L2,
                    tokens,
                    None,
                ));
            } else {
                trace_entries.push(build_trace_entry(
                    entry,
                    "tier_a_constant",
                    vec![WorldInfoRecallSource::Constant],
                    1.0,
                    100.0,
                    WorldInfoInjectedLevel::Dropped,
                    tokens,
                    Some(drop_reason),
                ));
            }
        }

        // 2. Dynamic prioritized queue: Tier A (sticky/@@activate) > Tier B (exact green-light) > Tier C (RRF).
        let mut dynamic_queue = Vec::<DynamicCandidate>::new();
        for (idx, _, score) in tier_a_dynamic {
            if consumed.insert(idx) {
                dynamic_queue.push(DynamicCandidate {
                    idx,
                    tier: "tier_a",
                    tier_rank: 0,
                    fused_score: score,
                });
            }
        }
        for (idx, score) in tier_b_green {
            if consumed.insert(idx) {
                dynamic_queue.push(DynamicCandidate {
                    idx,
                    tier: "tier_b",
                    tier_rank: 1,
                    fused_score: 50.0 + score + rrf_scores.get(&idx).copied().unwrap_or(0.0),
                });
            }
        }
        let mut tier_c_items: Vec<(usize, f32)> = rrf_scores
            .into_iter()
            .filter(|(idx, _)| !consumed.contains(idx) && !candidates[*idx].entry.disabled)
            .collect();
        tier_c_items.sort_by(|a, b| b.1.total_cmp(&a.1));
        for (idx, score) in tier_c_items {
            if consumed.insert(idx) {
                dynamic_queue.push(DynamicCandidate {
                    idx,
                    tier: "tier_c",
                    tier_rank: 2,
                    fused_score: score,
                });
            }
        }
        dynamic_queue.sort_by(|a, b| {
            a.tier_rank
                .cmp(&b.tier_rank)
                .then_with(|| b.fused_score.total_cmp(&a.fused_score))
                .then_with(|| {
                    candidates[b.idx]
                        .entry
                        .display_order
                        .cmp(&candidates[a.idx].entry.display_order)
                })
        });

        let agent_l2_quota = (effective_budget * 40) / 100;
        let mut agent_long_l2_used = 0usize;
        let mut agent_long_l2_count = 0usize;

        for item in dynamic_queue {
            let entry = &candidates[item.idx].entry;
            let sources = sources_by_idx.remove(&item.idx).unwrap_or_default();
            let raw_score = raw_score_by_idx.get(&item.idx).copied().unwrap_or(0.0);

            let l2_rendered = render_entry_text(&entry.content, macros);
            let l2_tokens = self
                .count_tokens_cached(&request.tokenizer_model, &l2_rendered, entry)
                .await;

            let (max_budget, drop_reason) =
                entry_budget_cap(entry.ignore_budget, effective_budget, safety_ceiling);

            // Dual anti-laziness policy:
            // - Short entries (<= 250 tokens) prefer L2 directly when within budget.
            // - Standard mode prefers L2, gracefully downgrading to L1 when L2 exceeds budget.
            // - Agent mode pushes top exact hits (Tier A/B) as L2 within quota, and remaining
            //   long entries as L1 cards with `[ref: worldinfo:{book}#{uid}, N lines]`.
            let prefer_l2 = if l2_tokens <= SHORT_ENTRY_TOKEN_THRESHOLD {
                true
            } else {
                match request.compilation_mode {
                    CompilationMode::Standard => true,
                    CompilationMode::Agent => {
                        item.tier_rank <= 1
                            && agent_long_l2_count < AGENT_LONG_L2_MAX_ENTRIES
                            && agent_long_l2_used + l2_tokens <= agent_l2_quota
                    }
                }
            };

            if prefer_l2 && used_tokens + l2_tokens <= max_budget {
                used_tokens += l2_tokens;
                if l2_tokens > SHORT_ENTRY_TOKEN_THRESHOLD {
                    agent_long_l2_used += l2_tokens;
                    agent_long_l2_count += 1;
                }
                record_outlet(&mut outlets, entry, &l2_rendered);
                activated_refs.insert(entry.canonical_ref());
                ephemeral_dynamic_entries.push(InjectedWorldEntry {
                    entry: entry.clone(),
                    level: WorldInfoInjectedLevel::L2,
                    rendered_text: l2_rendered,
                    tokens: l2_tokens,
                    tier: item.tier,
                    sources: sources.clone(),
                });
                trace_entries.push(build_trace_entry(
                    entry,
                    item.tier,
                    sources,
                    raw_score,
                    item.fused_score,
                    WorldInfoInjectedLevel::L2,
                    l2_tokens,
                    None,
                ));
                continue;
            }

            // Try L1 summary card fallback (or primary L1 card in Agent mode).
            let l1_base = if entry.l1_card.trim().is_empty() {
                &entry.content
            } else {
                &entry.l1_card
            };
            let mut l1_rendered = render_entry_text(l1_base, macros);
            if request.compilation_mode == CompilationMode::Agent {
                l1_rendered = format!(
                    "{l1_rendered}\n[ref: {}, {} lines]",
                    entry.canonical_ref(),
                    entry.line_count()
                );
            }
            let l1_tokens = self
                .count_tokens_exact(&request.tokenizer_model, &l1_rendered)
                .await;

            if used_tokens + l1_tokens <= max_budget {
                used_tokens += l1_tokens;
                record_outlet(&mut outlets, entry, &l1_rendered);
                activated_refs.insert(entry.canonical_ref());
                ephemeral_dynamic_entries.push(InjectedWorldEntry {
                    entry: entry.clone(),
                    level: WorldInfoInjectedLevel::L1,
                    rendered_text: l1_rendered,
                    tokens: l1_tokens,
                    tier: item.tier,
                    sources: sources.clone(),
                });
                trace_entries.push(build_trace_entry(
                    entry,
                    item.tier,
                    sources,
                    raw_score,
                    item.fused_score,
                    WorldInfoInjectedLevel::L1,
                    l1_tokens,
                    None,
                ));
            } else {
                trace_entries.push(build_trace_entry(
                    entry,
                    item.tier,
                    sources,
                    raw_score,
                    item.fused_score,
                    WorldInfoInjectedLevel::Dropped,
                    l1_tokens.min(l2_tokens),
                    Some(drop_reason),
                ));
            }
        }

        sort_ephemeral_dynamic_entries(&mut ephemeral_dynamic_entries);

        Ok(WorldInfoActivationResult {
            l0_catalog_text,
            l0_catalog_tokens,
            static_constant_entries,
            ephemeral_dynamic_entries,
            outlets,
            activated_refs,
            next_timed_state: green_out.next_timed_state,
            trace: WorldInfoRetrievalTraceDto {
                effective_token_budget: effective_budget,
                used_tokens,
                l0_tokens: l0_catalog_tokens,
                entries: trace_entries,
                diagnostics,
            },
        })
    }
}
