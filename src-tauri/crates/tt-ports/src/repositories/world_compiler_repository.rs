use std::collections::{BTreeMap, BTreeSet, HashSet};

use async_trait::async_trait;

use tt_domain::errors::DomainError;
use tt_domain::models::world_info::compiler::{
    CompiledBookGraphState, CompiledBookManifest, CompiledDependencyEdge, CompiledEntityAlias,
    CompiledEntryBundle, CompiledEntryRecord, CompiledTriple, CompiledUnit,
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
}
