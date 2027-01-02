use std::collections::{BTreeMap, BTreeSet, HashSet};

use async_trait::async_trait;

use tt_domain::errors::DomainError;
use tt_domain::models::world_info::compiler::{
    CompiledBookGraphState, CompiledBookManifest, CompiledBookScopeView, CompiledDependencyEdge,
    CompiledEntityAlias, CompiledEntryBundle, CompiledEntryRecord, CompiledTriple, CompiledUnit,
};

/// Compact per-book freshness summary computed from `world_ir_entries(book_name, ir_version)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookIrFreshnessSummary {
    pub book_name: String,
    pub entry_count: usize,
    pub min_ir_version: u32,
    pub max_ir_version: u32,
}

/// One lexical search match returned by `world_ir_units_fts` (or short-query `INSTR` fallback).
#[derive(Debug, Clone)]
pub struct CompiledUnitFtsHit {
    pub unit: CompiledUnit,
    pub rank: f32,
}

/// Controls how `world_ir_book_manifests` is updated during an atomic book snapshot publish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BookManifestUpdate {
    /// Leave any existing manifest row untouched.
    Keep,
    /// Insert or replace the manifest row for the book.
    Upsert(CompiledBookManifest),
    /// Explicitly delete any existing manifest row for the book (e.g., when source book was deleted).
    Delete,
}

/// Atomic transactional CAS preconditions verified inside the same SQLite write transaction
/// as `replace_book_scoped_semantic_graph` before any alias, intra-book edge, cross-book
/// edge, scope view, or active book graph state mutation occurs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScopedSemanticGraphCas {
    /// Expected live `world_books.revision` of `book_name` (`None` asserts absent).
    pub expected_book_revision: Option<i64>,
    /// Expected monotonic generation of `(book_name, scope_view.scope_hash)` (`Some(0)` asserts
    /// the scope row does not yet exist; `Some(g)` asserts exact generation `g`).
    pub expected_scope_generation: Option<i64>,
    /// Expected `world_ir_book_graph_state.graph_generation`: required whenever shared book state
    /// (`aliases`, `intra_dependencies`, or `book_graph_state`) is modified, and also verified
    /// atomically as a read-only precondition whenever supplied (`Some(g)`) on scope-only writes
    /// so cross-model concurrent transitions cannot slip past a pre-publish check.
    pub expected_book_graph_generation: Option<i64>,
    /// Optional expected active `scope_books` of `world_ir_book_graph_state` (canonicalized)
    /// verified inside the same write transaction when `book_graph_state.is_some()` so a
    /// stale background task can never revert an already-contracted active scope pointer.
    pub expected_active_scope_books: Option<Vec<String>>,
    /// Exact `(sibling_book_name, expected_revision)` snapshots for sibling books participating
    /// in cross-book resolution, verified atomically against `world_books.revision` inside
    /// the SAME SQLite write transaction (eliminates P1-01 TOCTOU!).
    pub expected_sibling_revisions: Vec<(String, Option<i64>)>,
}

fn unique_non_empty_books(book_names: &[String]) -> Vec<String> {
    book_names
        .iter()
        .filter(|name| !name.is_empty())
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[async_trait]
pub trait WorldCompilerRepository: Send + Sync {
    async fn list_compiled_entries(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledEntryRecord>, DomainError>;

    async fn list_compiled_units(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledUnit>, DomainError>;

    async fn get_compiled_unit(&self, unit_id: &str) -> Result<Option<CompiledUnit>, DomainError>;

    async fn list_compiled_triples(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledTriple>, DomainError>;

    async fn list_book_manifests(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledBookManifest>, DomainError>;

    async fn upsert_compiled_entry_bundle(
        &self,
        bundle: CompiledEntryBundle,
    ) -> Result<(), DomainError>;

    async fn upsert_compiled_book_bundles(
        &self,
        bundles: Vec<CompiledEntryBundle>,
        manifest: Option<CompiledBookManifest>,
    ) -> Result<(), DomainError>;

    async fn prune_stale_book_ir(
        &self,
        book_name: &str,
        live_entries: &[(i64, String)],
    ) -> Result<usize, DomainError>;

    /// Atomically verifies the live book revision against `expected_book_revision` (including
    /// `None` asserting the book is absent), prunes stale IR rows not in `live_entries`, upserts
    /// newly compiled bundles, and updates `world_ir_book_manifests` according to `manifest` in
    /// one transaction.
    async fn publish_compiled_book_snapshot(
        &self,
        book_name: &str,
        expected_book_revision: Option<i64>,
        live_entries: &[(i64, String)],
        bundles: Vec<CompiledEntryBundle>,
        manifest: BookManifestUpdate,
    ) -> Result<usize, DomainError>;

    async fn delete_book_ir(&self, book_name: &str) -> Result<(), DomainError>;

    async fn search_units_fts(
        &self,
        query: &str,
        book_names: &[String],
        limit: usize,
    ) -> Result<Vec<CompiledUnitFtsHit>, DomainError>;

    /// Searches original `world_entries.content` via the existing `world_entries_fts` trigram
    /// index using pre-extracted lexical `terms`, returning cloned valid static compiled units
    /// whose verified `source_span` contains at least one matched clue.
    ///
    /// Returned `rank` values are strictly positive and bounded in `(0.0, 1.0]`. Only this method
    /// may prepend a concise source excerpt window to a returned clone's `compact_text` when the
    /// original `compact_text` omits matched evidence; persisted rows, `unit_id`, and byte spans
    /// are never modified.
    async fn search_source_units_fts(
        &self,
        terms: &[String],
        book_names: &[String],
        limit: usize,
    ) -> Result<Vec<CompiledUnitFtsHit>, DomainError> {
        let _ = (terms, book_names, limit);
        Ok(Vec::new())
    }

    // =========================================================================
    // Storage v13 on-demand indexed retrieval operations
    // =========================================================================

    /// Returns per-book compiled entry counts and `ir_version` bounds for books present in
    /// `world_ir_entries`.
    async fn check_books_ir_summary(
        &self,
        book_names: &[String],
    ) -> Result<Vec<BookIrFreshnessSummary>, DomainError> {
        let unique_books = unique_non_empty_books(book_names);
        if unique_books.is_empty() {
            return Ok(Vec::new());
        }
        let entries = self.list_compiled_entries(&unique_books).await?;
        let mut grouped = BTreeMap::<String, (usize, u32, u32)>::new();
        for entry in entries {
            grouped
                .entry(entry.book_name)
                .and_modify(|(count, min_ver, max_ver)| {
                    *count += 1;
                    *min_ver = (*min_ver).min(entry.ir_version);
                    *max_ver = (*max_ver).max(entry.ir_version);
                })
                .or_insert((1, entry.ir_version, entry.ir_version));
        }
        Ok(grouped
            .into_iter()
            .map(
                |(book_name, (entry_count, min_ir_version, max_ir_version))| {
                    BookIrFreshnessSummary {
                        book_name,
                        entry_count,
                        min_ir_version,
                        max_ir_version,
                    }
                },
            )
            .collect())
    }

    /// Returns the total number of compiled units across the requested unique books.
    async fn count_compiled_units_for_books(
        &self,
        book_names: &[String],
    ) -> Result<usize, DomainError> {
        let unique_books = unique_non_empty_books(book_names);
        if unique_books.is_empty() {
            return Ok(0);
        }
        Ok(self.list_compiled_units(&unique_books).await?.len())
    }

    /// Loads compiled entry records only for the requested `(book_name, uid)` keys.
    async fn list_compiled_entries_for_keys(
        &self,
        keys: &[(String, i64)],
    ) -> Result<Vec<CompiledEntryRecord>, DomainError> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let key_set: HashSet<(&str, i64)> = keys
            .iter()
            .filter(|(book, _)| !book.is_empty())
            .map(|(book, uid)| (book.as_str(), *uid))
            .collect();
        if key_set.is_empty() {
            return Ok(Vec::new());
        }
        let books: Vec<String> = key_set
            .iter()
            .map(|(book, _)| (*book).to_owned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let entries = self.list_compiled_entries(&books).await?;
        Ok(entries
            .into_iter()
            .filter(|entry| key_set.contains(&(entry.book_name.as_str(), entry.uid)))
            .collect())
    }

    /// Loads compiled units only for the requested `(book_name, uid)` keys.
    async fn list_compiled_units_for_entries(
        &self,
        keys: &[(String, i64)],
    ) -> Result<Vec<CompiledUnit>, DomainError> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let key_set: HashSet<(&str, i64)> = keys
            .iter()
            .filter(|(book, _)| !book.is_empty())
            .map(|(book, uid)| (book.as_str(), *uid))
            .collect();
        if key_set.is_empty() {
            return Ok(Vec::new());
        }
        let books: Vec<String> = key_set
            .iter()
            .map(|(book, _)| (*book).to_owned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let units = self.list_compiled_units(&books).await?;
        Ok(units
            .into_iter()
            .filter(|unit| key_set.contains(&(unit.book_name.as_str(), unit.uid)))
            .collect())
    }

    /// Loads up to `limit_per_slot` compiled units per unique `domain_slot` across `book_names`.
    async fn list_compiled_units_by_slots(
        &self,
        book_names: &[String],
        domain_slots: &[&str],
        limit_per_slot: usize,
    ) -> Result<Vec<CompiledUnit>, DomainError> {
        let unique_books = unique_non_empty_books(book_names);
        if unique_books.is_empty() || domain_slots.is_empty() || limit_per_slot == 0 {
            return Ok(Vec::new());
        }
        let mut unique_slots = Vec::<&str>::new();
        let mut seen_slots = HashSet::<&str>::new();
        for &slot in domain_slots {
            if !slot.is_empty() && seen_slots.insert(slot) {
                unique_slots.push(slot);
            }
        }
        if unique_slots.is_empty() {
            return Ok(Vec::new());
        }
        let units = self.list_compiled_units(&unique_books).await?;
        let mut per_slot = BTreeMap::<&str, Vec<CompiledUnit>>::new();
        for unit in units {
            if let Some(&slot) = seen_slots.get(unit.domain_slot.as_str()) {
                let bucket = per_slot.entry(slot).or_default();
                if bucket.len() < limit_per_slot {
                    bucket.push(unit);
                }
            }
        }
        let mut results = Vec::new();
        for slot in unique_slots {
            if let Some(bucket) = per_slot.remove(slot) {
                results.extend(bucket);
            }
        }
        Ok(results)
    }

    /// Loads up to `limit` compiled triples belonging to the requested `(book_name, uid)` keys.
    async fn list_compiled_triples_for_entries(
        &self,
        keys: &[(String, i64)],
        limit: usize,
    ) -> Result<Vec<CompiledTriple>, DomainError> {
        if keys.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let key_set: HashSet<(&str, i64)> = keys
            .iter()
            .filter(|(book, _)| !book.is_empty())
            .map(|(book, uid)| (book.as_str(), *uid))
            .collect();
        if key_set.is_empty() {
            return Ok(Vec::new());
        }
        let books: Vec<String> = key_set
            .iter()
            .map(|(book, _)| (*book).to_owned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let triples = self.list_compiled_triples(&books).await?;
        Ok(triples
            .into_iter()
            .filter(|triple| key_set.contains(&(triple.book_name.as_str(), triple.uid)))
            .take(limit)
            .collect())
    }

    /// Loads up to `limit` deduplicated compiled triples in `book_names` whose `subject` or
    /// `object` matches any of `entities` case-insensitively, ordered by descending `weight`.
    async fn list_compiled_triples_for_entities(
        &self,
        book_names: &[String],
        entities: &[String],
        limit: usize,
    ) -> Result<Vec<CompiledTriple>, DomainError> {
        let unique_books = unique_non_empty_books(book_names);
        if unique_books.is_empty() || entities.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let entity_set: HashSet<String> = entities
            .iter()
            .map(|entity| entity.trim().to_lowercase())
            .filter(|entity| !entity.is_empty())
            .collect();
        if entity_set.is_empty() {
            return Ok(Vec::new());
        }
        let mut matched: Vec<CompiledTriple> = self
            .list_compiled_triples(&unique_books)
            .await?
            .into_iter()
            .filter(|triple| {
                entity_set.contains(&triple.subject.to_lowercase())
                    || entity_set.contains(&triple.object.to_lowercase())
            })
            .collect();
        matched.sort_by(|a, b| b.weight.total_cmp(&a.weight));
        let mut seen = HashSet::new();
        let mut deduped = Vec::with_capacity(limit.min(matched.len()));
        for triple in matched {
            let key = (
                triple.book_name.clone(),
                triple.uid,
                triple.unit_id.clone(),
                triple.subject.clone(),
                triple.predicate.clone(),
                triple.object.clone(),
                triple.view_kind.as_str(),
            );
            if seen.insert(key) {
                deduped.push(triple);
                if deduped.len() >= limit {
                    break;
                }
            }
        }
        Ok(deduped)
    }

    // =========================================================================
    // Storage v14 entity alias index & semantic dependency graph operations
    // =========================================================================

    /// Atomically replaces entity aliases and outbound semantic dependency edges for `book_name`
    /// after verifying `world_books.revision == expected_book_revision`.
    async fn replace_book_semantic_graph(
        &self,
        _book_name: &str,
        _expected_book_revision: Option<i64>,
        _aliases: Vec<CompiledEntityAlias>,
        _dependencies: Vec<CompiledDependencyEdge>,
    ) -> Result<(), DomainError> {
        Ok(())
    }

    /// Lists compiled entity aliases belonging to the requested unique books.
    async fn list_compiled_entity_aliases(
        &self,
        _book_names: &[String],
    ) -> Result<Vec<CompiledEntityAlias>, DomainError> {
        Ok(Vec::new())
    }

    /// Lists compiled outbound dependency edges whose `source_book` is in `book_names`.
    async fn list_compiled_dependencies(
        &self,
        _book_names: &[String],
    ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
        Ok(Vec::new())
    }

    /// Loads up to `limit` compiled outbound dependency edges for the requested
    /// `(source_book, source_uid)` keys, ordered by `confidence DESC, target_book ASC, target_uid ASC`.
    async fn list_compiled_dependencies_for_sources(
        &self,
        _source_keys: &[(String, i64)],
        _limit: usize,
    ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
        Ok(Vec::new())
    }

    /// Atomically verifies `expected_book_revision` and optional `expected_graph_generation`
    /// (graph-level CAS), replaces a book's aliases and outgoing dependencies, and records
    /// `graph_state` in `world_ir_book_graph_state` with a strictly monotonic `graph_generation`
    /// within one transaction. Returns the newly published monotonic `graph_generation`.
    async fn replace_book_semantic_graph_with_state(
        &self,
        book_name: &str,
        expected_book_revision: Option<i64>,
        expected_graph_generation: Option<i64>,
        aliases: Vec<CompiledEntityAlias>,
        dependencies: Vec<CompiledDependencyEdge>,
        graph_state: CompiledBookGraphState,
    ) -> Result<i64, DomainError> {
        let _ = (expected_graph_generation, graph_state);
        self.replace_book_semantic_graph(book_name, expected_book_revision, aliases, dependencies)
            .await?;
        Ok(1)
    }

    /// Lists persisted semantic-graph completion states for `book_names`.
    async fn list_book_graph_states(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledBookGraphState>, DomainError> {
        let _ = book_names;
        Ok(Vec::new())
    }

    /// Lists book names whose persisted `world_ir_book_graph_state.scope_books` includes any book
    /// in `referenced_books` (excluding books in `referenced_books` themselves), used so a
    /// single-book compile adding new aliases can discover co-scoped sibling books even when no
    /// prior dependency edge existed yet.
    async fn list_books_with_graph_scope_referencing(
        &self,
        referenced_books: &[String],
    ) -> Result<Vec<String>, DomainError> {
        let _ = referenced_books;
        Ok(Vec::new())
    }

    /// Lists inbound compiled dependency edges targeting any book in `target_books`
    /// (indexed via `idx_world_ir_dependencies_target`), used to invalidate/re-resolve
    /// cross-book source dependencies when a target book changes.
    async fn list_compiled_dependencies_for_targets(
        &self,
        target_books: &[String],
    ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
        let _ = target_books;
        Ok(Vec::new())
    }

    // =========================================================================
    // Storage v15 multi-scope graph views & unit-filtered dependency queries
    // =========================================================================

    /// Atomically verifies `cas` preconditions (source book revision, sibling book revisions,
    /// scope-view generation, and shared book graph state generation/active scope whenever
    /// shared book state is modified) inside a single SQLite write transaction, optionally
    /// replaces a book's entity aliases and intra-book (`scope_hash = ''`) dependencies,
    /// replaces cross-book dependencies for `scope_view.scope_hash`, upserts `scope_view` in
    /// `world_ir_book_scope_views` with strictly monotonic book-level `graph_generation`,
    /// optionally updates `world_ir_book_graph_state`, and enforces bounded LRU eviction per
    /// book. Returns the newly published monotonic `scope_view.graph_generation`.
    #[allow(clippy::too_many_arguments)]
    async fn replace_book_scoped_semantic_graph(
        &self,
        _book_name: &str,
        _cas: &ScopedSemanticGraphCas,
        _aliases: Option<Vec<CompiledEntityAlias>>,
        _intra_dependencies: Option<Vec<CompiledDependencyEdge>>,
        _cross_dependencies: Vec<CompiledDependencyEdge>,
        _scope_view: CompiledBookScopeView,
        _book_graph_state: Option<CompiledBookGraphState>,
    ) -> Result<i64, DomainError> {
        Ok(1)
    }

    /// Lists persisted scope views matching `scope_hash` for the unique requested `book_names`.
    async fn list_book_scope_views(
        &self,
        _book_names: &[String],
        _scope_hash: &str,
    ) -> Result<Vec<CompiledBookScopeView>, DomainError> {
        Ok(Vec::new())
    }

    /// Lists cached `(book_name, scope_hash)` views whose `scope_books` includes any book in
    /// `referenced_books`, excluding books in `referenced_books` themselves.
    async fn list_all_book_scope_views_referencing(
        &self,
        _referenced_books: &[String],
    ) -> Result<Vec<CompiledBookScopeView>, DomainError> {
        Ok(Vec::new())
    }

    /// Monotonically invalidates cached `(book_name, scope_hash)` views whose `scope_books`
    /// includes any book in `referenced_books` (excluding books in `referenced_books` themselves)
    /// by bumping `graph_generation += 1` and clearing completion fields while preserving
    /// `scope_books_json`. Returns the number of invalidated scope view rows.
    async fn invalidate_book_scope_views_referencing(
        &self,
        _referenced_books: &[String],
    ) -> Result<usize, DomainError> {
        Ok(0)
    }

    /// Updates `last_used_at_ms` monotonically on cached scope views matching
    /// `(book_name, scope_hash)` for LRU retention.
    async fn touch_book_scope_views(
        &self,
        _book_names: &[String],
        _scope_hash: &str,
        _now_ms: i64,
    ) -> Result<(), DomainError> {
        Ok(())
    }

    /// Lists compiled outbound dependency edges for `book_names` visible in `scope_hash`:
    /// intra-book edges (`scope_hash = ''`) UNION cross-book edges matching `scope_hash`.
    async fn list_compiled_dependencies_in_scope(
        &self,
        book_names: &[String],
        _scope_hash: &str,
    ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
        self.list_compiled_dependencies(book_names).await
    }

    /// Checks dependencies between directly grounded units and indirect candidates, including
    /// entry-wide edges. Backends without target filtering return the entire bounded outbound
    /// scan, so the caller still fails closed if it cannot establish completeness.
    async fn list_candidate_dependencies_in_scope(
        &self,
        source_units: &[(String, i64, String)],
        _target_units: &[(String, i64, String)],
        scope_hash: &str,
        limit: usize,
    ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
        let keys: Vec<_> = source_units
            .iter()
            .map(|(b, u, _)| (b.clone(), *u))
            .collect();
        self.list_compiled_dependencies_for_sources_in_scope(
            &keys,
            Some(source_units),
            scope_hash,
            limit,
        )
        .await
    }

    /// Loads up to `limit` compiled outbound dependency edges for `source_keys` visible in
    /// `scope_hash`, optionally restricting `source_unit_id` to `''` or a member of
    /// `source_unit_ids` BEFORE applying SQL `LIMIT`.
    /// Ordered by `confidence DESC, activation_confidence DESC, target_book ASC, target_uid ASC, target_unit_id ASC`.
    async fn list_compiled_dependencies_for_sources_in_scope(
        &self,
        source_keys: &[(String, i64)],
        source_unit_ids: Option<&[(String, i64, String)]>,
        _scope_hash: &str,
        limit: usize,
    ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
        if source_keys.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        if let Some(allowed) = source_unit_ids {
            if allowed.is_empty() {
                return Ok(Vec::new());
            }
            let allowed_set: HashSet<(&str, i64, &str)> = allowed
                .iter()
                .map(|(book, uid, unit_id)| (book.as_str(), *uid, unit_id.as_str()))
                .collect();
            let fetch_limit = limit.saturating_mul(8).max(1024);
            let mut edges = self
                .list_compiled_dependencies_for_sources(source_keys, fetch_limit)
                .await?;
            edges.retain(|edge| {
                edge.source_unit_id.is_empty()
                    || allowed_set.contains(&(
                        edge.source_book.as_str(),
                        edge.source_uid,
                        edge.source_unit_id.as_str(),
                    ))
            });
            edges.sort_by(|a, b| {
                b.confidence
                    .total_cmp(&a.confidence)
                    .then_with(|| b.activation_confidence.total_cmp(&a.activation_confidence))
                    .then_with(|| a.target_book.cmp(&b.target_book))
                    .then_with(|| a.target_uid.cmp(&b.target_uid))
                    .then_with(|| a.target_unit_id.cmp(&b.target_unit_id))
            });
            edges.truncate(limit);
            return Ok(edges);
        }
        self.list_compiled_dependencies_for_sources(source_keys, limit)
            .await
    }
}
