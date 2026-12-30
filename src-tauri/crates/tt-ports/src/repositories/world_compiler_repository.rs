use async_trait::async_trait;

use tt_domain::errors::DomainError;
use tt_domain::models::world_info::compiler::{
    CompiledBookManifest, CompiledEntryBundle, CompiledEntryRecord, CompiledTriple, CompiledUnit,
};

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
}
