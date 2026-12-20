use std::collections::HashMap;

use crate::errors::ApplicationError;
use tt_contracts::observability::WorldInfoRecallSource;
use tt_contracts::world_info::{
    WorldCatalogItemDto, WorldEntryReadResultDto, WorldEntrySearchHitDto, WorldInfoSearchMode,
};
use tt_ports::repositories::vector_repository::LocalEmbeddingModel;

use super::WorldInfoEngineService;
use super::helpers::{parse_worldinfo_ref, push_unique_source};
use super::types::{
    MAX_CATALOG_PAGE_LIMIT, MAX_SEARCH_TOP_K, MAX_WORLDINFO_ENTRIES_PER_READ,
    MAX_WORLDINFO_ENTRY_READ_CHARS, MAX_WORLDINFO_ENTRY_READ_LINES, MAX_WORLDINFO_TOTAL_READ_CHARS,
    RRF_K, WorldCatalogPage, WorldCatalogQuery, WorldEntryReadSpec, WorldSearchResult,
};

impl WorldInfoEngineService {
    // =========================================================================
    // Full-Book Agent Tools & Studio Query APIs
    // =========================================================================

    pub async fn list_catalog(
        &self,
        query: WorldCatalogQuery<'_>,
    ) -> Result<WorldCatalogPage, ApplicationError> {
        let WorldCatalogQuery {
            book,
            active_books,
            scope_all,
            filter,
            activated_refs,
            offset,
            limit,
        } = query;
        let clamped_limit = limit.clamp(1, MAX_CATALOG_PAGE_LIMIT);
        let books_to_load: Vec<String> = if let Some(b) = book.filter(|s| !s.trim().is_empty()) {
            vec![b.to_owned()]
        } else if !scope_all
            && let Some(active) = active_books
            && !active.is_empty()
        {
            active.to_vec()
        } else {
            self.world_info_repository.list_world_names().await?
        };

        let mut entries = self
            .world_info_repository
            .list_entries_for_books(&books_to_load)
            .await?;
        entries.sort_by(|a, b| {
            a.book_name
                .cmp(&b.book_name)
                .then_with(|| b.display_order.cmp(&a.display_order))
                .then_with(|| a.uid.cmp(&b.uid))
        });

        let filtered: Vec<WorldCatalogItemDto> = entries
            .into_iter()
            .filter(|e| !e.disabled)
            .filter(|e| match filter {
                "constant" => e.constant,
                "activated" => activated_refs.contains(&e.canonical_ref()),
                _ => true,
            })
            .map(|e| {
                let entry_ref = e.canonical_ref();
                let activated = activated_refs.contains(&entry_ref);
                WorldCatalogItemDto {
                    entry_ref,
                    book: e.book_name.clone(),
                    uid: e.uid,
                    comment: e.comment.clone(),
                    keys: e.keys.clone(),
                    constant: e.constant,
                    disabled: e.disabled,
                    token_count: e.token_count,
                    line_count: e.line_count(),
                    l0_line: e.l0_line.clone(),
                    l1_source: e.l1_source.as_str().to_string(),
                    l1_stale: e.is_l1_stale(),
                    activated_in_current_turn: activated,
                }
            })
            .collect();

        let total = filtered.len();
        let items = filtered
            .into_iter()
            .skip(offset)
            .take(clamped_limit)
            .collect();

        Ok(WorldCatalogPage {
            total,
            offset,
            limit: clamped_limit,
            items,
        })
    }

    pub async fn search(
        &self,
        query: &str,
        books: Option<&[String]>,
        modes: Option<&[WorldInfoSearchMode]>,
        top_k: usize,
        local_model: LocalEmbeddingModel,
    ) -> Result<WorldSearchResult, ApplicationError> {
        let query = query.trim();
        if query.is_empty() {
            return Err(ApplicationError::ValidationError(
                "worldinfo.search requires a non-empty query".to_string(),
            ));
        }
        let top_k = top_k.clamp(1, MAX_SEARCH_TOP_K);
        let active_modes: Vec<WorldInfoSearchMode> = match modes {
            Some(m) if !m.is_empty() => m.to_vec(),
            _ => vec![
                WorldInfoSearchMode::Keyword,
                WorldInfoSearchMode::Fts,
                WorldInfoSearchMode::Vector,
                WorldInfoSearchMode::Graph,
            ],
        };

        let target_books: Vec<String> = match books {
            Some(list) if !list.is_empty() => list.to_vec(),
            _ => self.world_info_repository.list_world_names().await?,
        };
        if target_books.is_empty() {
            return Ok(WorldSearchResult {
                query: query.to_owned(),
                hits: Vec::new(),
                diagnostics: vec!["worldinfo: no target books available".to_string()],
            });
        }

        let entries = self
            .world_info_repository
            .list_entries_for_books(&target_books)
            .await?;
        if entries.is_empty() {
            return Ok(WorldSearchResult {
                query: query.to_owned(),
                hits: Vec::new(),
                diagnostics: vec![format!(
                    "worldinfo: no entries found in books [{}]",
                    target_books.join(", ")
                )],
            });
        }
        let by_key: HashMap<(String, i64), usize> = entries
            .iter()
            .enumerate()
            .map(|(i, e)| ((e.book_name.clone(), e.uid), i))
            .collect();

        let mut scores = HashMap::<usize, f32>::new();
        let mut sources = HashMap::<usize, Vec<WorldInfoRecallSource>>::new();
        let mut diagnostics = Vec::<String>::new();
        let mut seeds = Vec::<usize>::new();

        // 1. Keyword mode (exact key / comment / content match).
        if active_modes.contains(&WorldInfoSearchMode::Keyword) {
            let query_lower = query.to_lowercase();
            let mut kw_hits = Vec::<(usize, f32)>::new();
            for (idx, entry) in entries.iter().enumerate() {
                if entry.disabled {
                    continue;
                }
                let mut s = 0.0_f32;
                for k in &entry.keys {
                    let kl = k.to_lowercase();
                    if !kl.is_empty() && (kl.contains(&query_lower) || query_lower.contains(&kl)) {
                        s += 2.0;
                    }
                }
                if entry.comment.to_lowercase().contains(&query_lower) {
                    s += 1.5;
                }
                if entry.content.to_lowercase().contains(&query_lower) {
                    s += 1.0;
                }
                if s > 0.0 {
                    kw_hits.push((idx, s));
                }
            }
            kw_hits.sort_by(|a, b| b.1.total_cmp(&a.1));
            for (rank, (idx, _)) in kw_hits.into_iter().take(top_k * 2).enumerate() {
                *scores.entry(idx).or_insert(0.0) += 1.5 / (RRF_K + (rank + 1) as f32);
                push_unique_source(&mut sources, idx, WorldInfoRecallSource::GreenLight);
                if seeds.len() < 8 {
                    seeds.push(idx);
                }
            }
        } else {
            diagnostics.push("keyword: disabled".to_string());
        }

        // 2. FTS5 mode.
        if active_modes.contains(&WorldInfoSearchMode::Fts) {
            let hits = self
                .world_info_repository
                .search_entries_fts(query, Some(&target_books), false, top_k * 2)
                .await
                .map_err(|err| {
                    ApplicationError::InternalError(format!(
                        "WorldInfo FTS5 search failed for books {:?}: {err}",
                        target_books
                    ))
                })?;
            for (rank, h) in hits.into_iter().enumerate() {
                if let Some(&idx) = by_key.get(&(h.entry.book_name, h.entry.uid)) {
                    *scores.entry(idx).or_insert(0.0) += 1.2 / (RRF_K + (rank + 1) as f32);
                    push_unique_source(&mut sources, idx, WorldInfoRecallSource::Fts5);
                    if seeds.len() < 8 && !seeds.contains(&idx) {
                        seeds.push(idx);
                    }
                }
            }
        } else {
            diagnostics.push("fts: disabled".to_string());
        }

        // 3. Vector mode (`worldinfo-v1.redb`).
        if active_modes.contains(&WorldInfoSearchMode::Vector) {
            let vector_hits = self
                .query_vector_books(
                    &target_books,
                    local_model,
                    query,
                    top_k,
                    f32::NEG_INFINITY,
                    &mut diagnostics,
                )
                .await?;
            let mut matches = Vec::<(usize, f32)>::new();
            for (book, uid, score) in vector_hits {
                if let Some(&idx) = by_key.get(&(book, uid)) {
                    matches.push((idx, score));
                }
            }
            for (rank, (idx, _)) in matches.into_iter().take(top_k * 2).enumerate() {
                *scores.entry(idx).or_insert(0.0) += 1.2 / (RRF_K + (rank + 1) as f32);
                push_unique_source(&mut sources, idx, WorldInfoRecallSource::Vector);
                if seeds.len() < 8 && !seeds.contains(&idx) {
                    seeds.push(idx);
                }
            }
        } else {
            diagnostics.push("vector: disabled".to_string());
        }

        // 4. Graph expansion mode (SQLite `world_edges`).
        if active_modes.contains(&WorldInfoSearchMode::Graph) {
            let graph_seeds: Vec<(String, i64)> = seeds
                .iter()
                .map(|&seed_idx| {
                    let seed = &entries[seed_idx];
                    (seed.book_name.clone(), seed.uid)
                })
                .collect();
            let neighbor_weights = self
                .expand_graph_neighbors(
                    &graph_seeds,
                    &target_books,
                    1,
                    f32::NEG_INFINITY,
                    &mut diagnostics,
                )
                .await?;
            let mut graph_scores = HashMap::<usize, f32>::new();
            for ((book, uid), weight) in neighbor_weights {
                if let Some(&nidx) = by_key.get(&(book, uid))
                    && !entries[nidx].disabled
                {
                    *graph_scores.entry(nidx).or_insert(0.0) += weight;
                }
            }
            let mut ranked: Vec<(usize, f32)> = graph_scores.into_iter().collect();
            ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            for (rank, (idx, _)) in ranked.into_iter().take(top_k).enumerate() {
                *scores.entry(idx).or_insert(0.0) += 0.9 / (RRF_K + (rank + 1) as f32);
                push_unique_source(&mut sources, idx, WorldInfoRecallSource::Graph);
            }
        } else {
            diagnostics.push("graph: disabled".to_string());
        }

        let mut ranked: Vec<(usize, f32)> = scores.into_iter().collect();
        ranked.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then_with(|| entries[b.0].display_order.cmp(&entries[a.0].display_order))
        });

        let hits = ranked
            .into_iter()
            .take(top_k)
            .map(|(idx, score)| {
                let e = &entries[idx];
                WorldEntrySearchHitDto {
                    entry_ref: e.canonical_ref(),
                    book: e.book_name.clone(),
                    uid: e.uid,
                    comment: e.comment.clone(),
                    keys: e.keys.clone(),
                    score,
                    sources: sources.remove(&idx).unwrap_or_default(),
                    l1_card: if e.l1_card.is_empty() {
                        e.content.clone()
                    } else {
                        e.l1_card.clone()
                    },
                    token_count: e.token_count,
                    line_count: e.line_count(),
                }
            })
            .collect();

        Ok(WorldSearchResult {
            query: query.to_owned(),
            hits,
            diagnostics,
        })
    }

    /// Reads 1-based line slices of L2 content + full rule metadata for up to 20 entry refs
    /// (`worldinfo:{book}#{uid}`), enforcing strict line and character budgets.
    pub async fn read_entries(
        &self,
        specs: &[WorldEntryReadSpec],
    ) -> Result<Vec<WorldEntryReadResultDto>, ApplicationError> {
        if specs.is_empty() {
            return Err(ApplicationError::ValidationError(
                "worldinfo.read_entry requires at least one entry ref".to_string(),
            ));
        }
        if specs.len() > MAX_WORLDINFO_ENTRIES_PER_READ {
            return Err(ApplicationError::ValidationError(format!(
                "worldinfo.read_entry supports at most {MAX_WORLDINFO_ENTRIES_PER_READ} entries per call"
            )));
        }

        let mut total_chars = 0usize;
        let mut results = Vec::with_capacity(specs.len());

        for spec in specs {
            let (book, uid) = parse_worldinfo_ref(&spec.entry_ref)?;
            let entry = self
                .world_info_repository
                .get_entry(&book, uid)
                .await?
                .ok_or_else(|| {
                    ApplicationError::NotFound(format!(
                        "World entry '{}' not found",
                        spec.entry_ref
                    ))
                })?;

            let lines: Vec<&str> = if entry.content.is_empty() {
                Vec::new()
            } else {
                entry.content.lines().collect()
            };
            let total_lines = lines.len();
            let start_line = spec.start_line.unwrap_or(1).max(1);
            let requested_lines = spec
                .line_count
                .unwrap_or(MAX_WORLDINFO_ENTRY_READ_LINES)
                .clamp(1, MAX_WORLDINFO_ENTRY_READ_LINES);

            let remaining_total_chars = MAX_WORLDINFO_TOTAL_READ_CHARS.saturating_sub(total_chars);
            let entry_char_cap = MAX_WORLDINFO_ENTRY_READ_CHARS.min(remaining_total_chars);

            let mut out = String::new();
            let mut end_line = start_line.saturating_sub(1);
            let mut truncated = false;

            if start_line <= total_lines && entry_char_cap > 0 {
                let slice_end = (start_line - 1 + requested_lines).min(total_lines);
                for (offset, line) in lines[(start_line - 1)..slice_end].iter().enumerate() {
                    let line_num = start_line + offset;
                    let sep = if out.is_empty() { 0 } else { 1 };
                    let next_len = out.chars().count() + sep + line.chars().count();
                    if next_len > entry_char_cap && !out.is_empty() {
                        truncated = true;
                        break;
                    }
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    if line.chars().count() > entry_char_cap {
                        out.extend(line.chars().take(entry_char_cap));
                        end_line = line_num;
                        truncated = true;
                        break;
                    }
                    out.push_str(line);
                    end_line = line_num;
                }
                if end_line < total_lines {
                    truncated = true;
                }
            } else if start_line <= total_lines {
                truncated = true;
            }

            total_chars += out.chars().count();
            let next_start_line = if truncated && end_line < total_lines {
                Some(end_line + 1)
            } else {
                None
            };

            results.push(WorldEntryReadResultDto {
                entry_ref: entry.canonical_ref(),
                book: entry.book_name,
                uid: entry.uid,
                comment: entry.comment,
                keys: entry.keys,
                secondary_keys: entry.secondary_keys,
                constant: entry.constant,
                disabled: entry.disabled,
                display_order: entry.display_order,
                position: entry.position,
                depth: entry.depth,
                role: entry.role,
                inclusion_group: entry.inclusion_group,
                token_count: entry.token_count,
                total_lines,
                start_line,
                end_line,
                next_start_line,
                truncated,
                content: out,
            });
        }

        Ok(results)
    }
}
