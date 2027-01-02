use std::sync::Arc;

use async_trait::async_trait;

use tt_adapter_storage_core::sqlite::SqliteLibrary;
use tt_adapter_storage_core::sqlite::world_compiler_sql::{
    check_books_ir_summary_conn, count_compiled_units_for_books_conn, delete_book_ir_in_tx,
    get_compiled_unit_conn, invalidate_book_scope_views_referencing_in_tx,
    list_all_book_scope_views_referencing_conn, list_book_graph_states_conn,
    list_book_manifests_for_books_conn, list_book_scope_views_conn,
    list_books_with_graph_scope_referencing_conn, list_candidate_dependencies_in_scope_conn,
    list_compiled_dependencies_for_books_conn, list_compiled_dependencies_for_sources_conn,
    list_compiled_dependencies_for_sources_in_scope_conn,
    list_compiled_dependencies_for_targets_conn, list_compiled_dependencies_in_scope_conn,
    list_compiled_entity_aliases_for_books_conn, list_compiled_entries_for_books_conn,
    list_compiled_entries_for_keys_conn, list_compiled_triples_for_books_conn,
    list_compiled_triples_for_entities_conn, list_compiled_triples_for_entries_conn,
    list_compiled_units_by_slots_conn, list_compiled_units_for_books_conn,
    list_compiled_units_for_entries_conn, prune_stale_book_ir_in_tx,
    publish_compiled_book_snapshot_in_tx, replace_book_scoped_semantic_graph_in_tx,
    replace_book_semantic_graph_in_tx, replace_book_semantic_graph_with_state_in_tx,
    search_compiled_units_fts_conn, search_source_units_fts_conn, touch_book_scope_views_in_tx,
    upsert_compiled_book_bundles_in_tx, upsert_compiled_entry_bundle_in_tx,
};
use tt_domain::errors::DomainError;
use tt_domain::models::world_info::compiler::{
    CompiledBookGraphState, CompiledBookManifest, CompiledBookScopeView, CompiledDependencyEdge,
    CompiledEntityAlias, CompiledEntryBundle, CompiledEntryRecord, CompiledTriple, CompiledUnit,
};
use tt_ports::repositories::world_compiler_repository::{
    BookIrFreshnessSummary, BookManifestUpdate, CompiledUnitFtsHit, ScopedSemanticGraphCas,
    WorldCompilerRepository,
};

pub struct SqliteWorldCompilerRepository {
    library: Arc<SqliteLibrary>,
}

impl SqliteWorldCompilerRepository {
    pub fn new(library: Arc<SqliteLibrary>) -> Self {
        Self { library }
    }
}

#[async_trait]
impl WorldCompilerRepository for SqliteWorldCompilerRepository {
    async fn list_compiled_entries(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledEntryRecord>, DomainError> {
        if book_names.is_empty() {
            return Ok(Vec::new());
        }
        let books = book_names.to_vec();
        self.library
            .read_async(move |conn| list_compiled_entries_for_books_conn(conn, &books))
            .await
    }

    async fn list_compiled_units(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledUnit>, DomainError> {
        if book_names.is_empty() {
            return Ok(Vec::new());
        }
        let books = book_names.to_vec();
        self.library
            .read_async(move |conn| list_compiled_units_for_books_conn(conn, &books))
            .await
    }

    async fn get_compiled_unit(&self, unit_id: &str) -> Result<Option<CompiledUnit>, DomainError> {
        if unit_id.is_empty() {
            return Ok(None);
        }
        let unit_id = unit_id.to_owned();
        self.library
            .read_async(move |conn| get_compiled_unit_conn(conn, &unit_id))
            .await
    }

    async fn list_compiled_triples(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledTriple>, DomainError> {
        if book_names.is_empty() {
            return Ok(Vec::new());
        }
        let books = book_names.to_vec();
        self.library
            .read_async(move |conn| list_compiled_triples_for_books_conn(conn, &books))
            .await
    }

    async fn list_book_manifests(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledBookManifest>, DomainError> {
        if book_names.is_empty() {
            return Ok(Vec::new());
        }
        let books = book_names.to_vec();
        self.library
            .read_async(move |conn| list_book_manifests_for_books_conn(conn, &books))
            .await
    }

    async fn upsert_compiled_entry_bundle(
        &self,
        bundle: CompiledEntryBundle,
    ) -> Result<(), DomainError> {
        self.library
            .tx_async(move |tx| upsert_compiled_entry_bundle_in_tx(tx, &bundle))
            .await
    }

    async fn upsert_compiled_book_bundles(
        &self,
        bundles: Vec<CompiledEntryBundle>,
        manifest: Option<CompiledBookManifest>,
    ) -> Result<(), DomainError> {
        if bundles.is_empty() && manifest.is_none() {
            return Ok(());
        }
        self.library
            .tx_async(move |tx| upsert_compiled_book_bundles_in_tx(tx, &bundles, manifest.as_ref()))
            .await
    }

    async fn prune_stale_book_ir(
        &self,
        book_name: &str,
        live_entries: &[(i64, String)],
    ) -> Result<usize, DomainError> {
        if book_name.is_empty() {
            return Ok(0);
        }
        let book_name = book_name.to_owned();
        let live_entries = live_entries.to_vec();
        self.library
            .tx_async(move |tx| prune_stale_book_ir_in_tx(tx, &book_name, &live_entries))
            .await
    }

    async fn publish_compiled_book_snapshot(
        &self,
        book_name: &str,
        expected_book_revision: Option<i64>,
        live_entries: &[(i64, String)],
        bundles: Vec<CompiledEntryBundle>,
        manifest: BookManifestUpdate,
    ) -> Result<usize, DomainError> {
        let book_name = book_name.to_owned();
        let live_entries = live_entries.to_vec();
        self.library
            .tx_async(move |tx| {
                publish_compiled_book_snapshot_in_tx(
                    tx,
                    &book_name,
                    expected_book_revision,
                    &live_entries,
                    &bundles,
                    &manifest,
                )
            })
            .await
    }

    async fn delete_book_ir(&self, book_name: &str) -> Result<(), DomainError> {
        if book_name.is_empty() {
            return Ok(());
        }
        let book_name = book_name.to_owned();
        self.library
            .tx_async(move |tx| delete_book_ir_in_tx(tx, &book_name))
            .await
    }

    async fn search_units_fts(
        &self,
        query: &str,
        book_names: &[String],
        limit: usize,
    ) -> Result<Vec<CompiledUnitFtsHit>, DomainError> {
        if limit == 0 || book_names.is_empty() || query.trim().is_empty() {
            return Ok(Vec::new());
        }
        let query = query.to_owned();
        let books = book_names.to_vec();
        self.library
            .read_async(move |conn| search_compiled_units_fts_conn(conn, &query, &books, limit))
            .await
    }

    async fn search_source_units_fts(
        &self,
        terms: &[String],
        book_names: &[String],
        limit: usize,
    ) -> Result<Vec<CompiledUnitFtsHit>, DomainError> {
        if limit == 0 || book_names.is_empty() || terms.is_empty() {
            return Ok(Vec::new());
        }
        let terms = terms.to_vec();
        let books = book_names.to_vec();
        self.library
            .read_async(move |conn| search_source_units_fts_conn(conn, &terms, &books, limit))
            .await
    }

    async fn check_books_ir_summary(
        &self,
        book_names: &[String],
    ) -> Result<Vec<BookIrFreshnessSummary>, DomainError> {
        if book_names.is_empty() {
            return Ok(Vec::new());
        }
        let books = book_names.to_vec();
        self.library
            .read_async(move |conn| check_books_ir_summary_conn(conn, &books))
            .await
    }

    async fn count_compiled_units_for_books(
        &self,
        book_names: &[String],
    ) -> Result<usize, DomainError> {
        if book_names.is_empty() {
            return Ok(0);
        }
        let books = book_names.to_vec();
        self.library
            .read_async(move |conn| count_compiled_units_for_books_conn(conn, &books))
            .await
    }

    async fn list_compiled_entries_for_keys(
        &self,
        keys: &[(String, i64)],
    ) -> Result<Vec<CompiledEntryRecord>, DomainError> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let keys = keys.to_vec();
        self.library
            .read_async(move |conn| list_compiled_entries_for_keys_conn(conn, &keys))
            .await
    }

    async fn list_compiled_units_for_entries(
        &self,
        keys: &[(String, i64)],
    ) -> Result<Vec<CompiledUnit>, DomainError> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let keys = keys.to_vec();
        self.library
            .read_async(move |conn| list_compiled_units_for_entries_conn(conn, &keys))
            .await
    }

    async fn list_compiled_units_by_slots(
        &self,
        book_names: &[String],
        domain_slots: &[&str],
        limit_per_slot: usize,
    ) -> Result<Vec<CompiledUnit>, DomainError> {
        if book_names.is_empty() || domain_slots.is_empty() || limit_per_slot == 0 {
            return Ok(Vec::new());
        }
        let books = book_names.to_vec();
        let slots: Vec<String> = domain_slots.iter().map(|s| (*s).to_owned()).collect();
        self.library
            .read_async(move |conn| {
                let slot_refs: Vec<&str> = slots.iter().map(String::as_str).collect();
                list_compiled_units_by_slots_conn(conn, &books, &slot_refs, limit_per_slot)
            })
            .await
    }

    async fn list_compiled_triples_for_entries(
        &self,
        keys: &[(String, i64)],
        limit: usize,
    ) -> Result<Vec<CompiledTriple>, DomainError> {
        if keys.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let keys = keys.to_vec();
        self.library
            .read_async(move |conn| list_compiled_triples_for_entries_conn(conn, &keys, limit))
            .await
    }

    async fn list_compiled_triples_for_entities(
        &self,
        book_names: &[String],
        entities: &[String],
        limit: usize,
    ) -> Result<Vec<CompiledTriple>, DomainError> {
        if book_names.is_empty() || entities.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let books = book_names.to_vec();
        let entities = entities.to_vec();
        self.library
            .read_async(move |conn| {
                list_compiled_triples_for_entities_conn(conn, &books, &entities, limit)
            })
            .await
    }

    async fn replace_book_semantic_graph(
        &self,
        book_name: &str,
        expected_book_revision: Option<i64>,
        aliases: Vec<CompiledEntityAlias>,
        dependencies: Vec<CompiledDependencyEdge>,
    ) -> Result<(), DomainError> {
        let book_name = book_name.to_owned();
        self.library
            .tx_async(move |tx| {
                replace_book_semantic_graph_in_tx(
                    tx,
                    &book_name,
                    expected_book_revision,
                    &aliases,
                    &dependencies,
                )
            })
            .await
    }

    async fn list_compiled_entity_aliases(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledEntityAlias>, DomainError> {
        if book_names.is_empty() {
            return Ok(Vec::new());
        }
        let books = book_names.to_vec();
        self.library
            .read_async(move |conn| list_compiled_entity_aliases_for_books_conn(conn, &books))
            .await
    }

    async fn list_compiled_dependencies(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
        if book_names.is_empty() {
            return Ok(Vec::new());
        }
        let books = book_names.to_vec();
        self.library
            .read_async(move |conn| list_compiled_dependencies_for_books_conn(conn, &books))
            .await
    }

    async fn list_compiled_dependencies_for_sources(
        &self,
        source_keys: &[(String, i64)],
        limit: usize,
    ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
        if source_keys.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let source_keys = source_keys.to_vec();
        self.library
            .read_async(move |conn| {
                list_compiled_dependencies_for_sources_conn(conn, &source_keys, limit)
            })
            .await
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
        let book_name = book_name.to_owned();
        self.library
            .tx_async(move |tx| {
                replace_book_semantic_graph_with_state_in_tx(
                    tx,
                    &book_name,
                    expected_book_revision,
                    expected_graph_generation,
                    &aliases,
                    &dependencies,
                    &graph_state,
                )
            })
            .await
    }

    async fn list_book_graph_states(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledBookGraphState>, DomainError> {
        if book_names.is_empty() {
            return Ok(Vec::new());
        }
        let books = book_names.to_vec();
        self.library
            .read_async(move |conn| list_book_graph_states_conn(conn, &books))
            .await
    }

    async fn list_books_with_graph_scope_referencing(
        &self,
        referenced_books: &[String],
    ) -> Result<Vec<String>, DomainError> {
        if referenced_books.is_empty() {
            return Ok(Vec::new());
        }
        let referenced = referenced_books.to_vec();
        self.library
            .read_async(move |conn| list_books_with_graph_scope_referencing_conn(conn, &referenced))
            .await
    }

    async fn list_compiled_dependencies_for_targets(
        &self,
        target_books: &[String],
    ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
        if target_books.is_empty() {
            return Ok(Vec::new());
        }
        let targets = target_books.to_vec();
        self.library
            .read_async(move |conn| list_compiled_dependencies_for_targets_conn(conn, &targets))
            .await
    }

    async fn replace_book_scoped_semantic_graph(
        &self,
        book_name: &str,
        cas: &ScopedSemanticGraphCas,
        aliases: Option<Vec<CompiledEntityAlias>>,
        intra_dependencies: Option<Vec<CompiledDependencyEdge>>,
        cross_dependencies: Vec<CompiledDependencyEdge>,
        scope_view: CompiledBookScopeView,
        book_graph_state: Option<CompiledBookGraphState>,
    ) -> Result<i64, DomainError> {
        let book_name = book_name.to_owned();
        let cas = cas.clone();
        self.library
            .tx_async(move |tx| {
                replace_book_scoped_semantic_graph_in_tx(
                    tx,
                    &book_name,
                    &cas,
                    aliases.as_deref(),
                    intra_dependencies.as_deref(),
                    &cross_dependencies,
                    &scope_view,
                    book_graph_state.as_ref(),
                )
            })
            .await
    }

    async fn list_book_scope_views(
        &self,
        book_names: &[String],
        scope_hash: &str,
    ) -> Result<Vec<CompiledBookScopeView>, DomainError> {
        if book_names.is_empty() || scope_hash.is_empty() {
            return Ok(Vec::new());
        }
        let books = book_names.to_vec();
        let scope_hash = scope_hash.to_owned();
        self.library
            .read_async(move |conn| list_book_scope_views_conn(conn, &books, &scope_hash))
            .await
    }

    async fn list_all_book_scope_views_referencing(
        &self,
        referenced_books: &[String],
    ) -> Result<Vec<CompiledBookScopeView>, DomainError> {
        if referenced_books.is_empty() {
            return Ok(Vec::new());
        }
        let referenced = referenced_books.to_vec();
        self.library
            .read_async(move |conn| list_all_book_scope_views_referencing_conn(conn, &referenced))
            .await
    }

    async fn invalidate_book_scope_views_referencing(
        &self,
        referenced_books: &[String],
    ) -> Result<usize, DomainError> {
        if referenced_books.is_empty() {
            return Ok(0);
        }
        let referenced = referenced_books.to_vec();
        self.library
            .tx_async(move |tx| invalidate_book_scope_views_referencing_in_tx(tx, &referenced))
            .await
    }

    async fn touch_book_scope_views(
        &self,
        book_names: &[String],
        scope_hash: &str,
        now_ms: i64,
    ) -> Result<(), DomainError> {
        if book_names.is_empty() || scope_hash.is_empty() {
            return Ok(());
        }
        let books = book_names.to_vec();
        let scope_hash = scope_hash.to_owned();
        self.library
            .tx_async(move |tx| touch_book_scope_views_in_tx(tx, &books, &scope_hash, now_ms))
            .await
    }

    async fn list_compiled_dependencies_in_scope(
        &self,
        book_names: &[String],
        scope_hash: &str,
    ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
        if book_names.is_empty() {
            return Ok(Vec::new());
        }
        let books = book_names.to_vec();
        let scope_hash = scope_hash.to_owned();
        self.library
            .read_async(move |conn| {
                list_compiled_dependencies_in_scope_conn(conn, &books, &scope_hash)
            })
            .await
    }

    async fn list_candidate_dependencies_in_scope(
        &self,
        source_units: &[(String, i64, String)],
        target_units: &[(String, i64, String)],
        scope_hash: &str,
        limit: usize,
    ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
        let sources = source_units.to_vec();
        let targets = target_units.to_vec();
        let scope = scope_hash.to_owned();
        self.library
            .read_async(move |conn| {
                list_candidate_dependencies_in_scope_conn(conn, &sources, &targets, &scope, limit)
            })
            .await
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
        let source_keys = source_keys.to_vec();
        let source_unit_ids = source_unit_ids.map(|units| units.to_vec());
        let scope_hash = scope_hash.to_owned();
        self.library
            .read_async(move |conn| {
                list_compiled_dependencies_for_sources_in_scope_conn(
                    conn,
                    &source_keys,
                    source_unit_ids.as_deref(),
                    &scope_hash,
                    limit,
                )
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;
    use std::sync::Arc;

    use tt_adapter_storage_core::sqlite::rusqlite::{Connection, OptionalExtension, params};
    use tt_adapter_storage_core::sqlite::schema::SCHEMA_VERSION;
    use tt_adapter_storage_core::sqlite::{
        SqliteLibrary, library_db_path, map_sqlite_error, now_epoch_ms,
    };
    use tt_domain::errors::DomainError;
    use tt_domain::models::world_info::compiler::ir::DIRECT_LORE_DOMAIN_SLOT;
    use tt_domain::models::world_info::compiler::local_compiler::{
        compile_book_locally, compile_entry_locally,
    };
    use tt_domain::models::world_info::compiler::{
        CompiledBookGraphState, CompiledBookManifest, CompiledBookScopeView,
        CompiledDependencyEdge, CompiledEntityAlias, CompiledEntryBundle, CompiledEntryRecord,
        CompiledTriple, CompiledUnit, CompilerSourceMode, DependencyPolarity, DependencyRelation,
        EdgeResolutionSource, EntryAudience, EntryExecutionPolicy, EntrySemanticRole,
        MAX_CACHED_SCOPE_VIEWS_PER_BOOK, TripleViewKind, UnitKind, WORLD_IR_VERSION,
        compute_scope_hash,
    };
    use tt_ports::repositories::world_compiler_repository::{
        BookIrFreshnessSummary, BookManifestUpdate, ScopedSemanticGraphCas, WorldCompilerRepository,
    };
    use tt_ports::repositories::world_info_repository::WorldInfoRepository;

    use super::SqliteWorldCompilerRepository;
    use crate::repositories::SqliteWorldInfoRepository;

    fn make_entry_record(book: &str, uid: i64, sha: &str) -> CompiledEntryRecord {
        CompiledEntryRecord {
            book_name: book.to_string(),
            uid,
            content_sha256: sha.to_string(),
            input_fingerprint: format!("fp-{book}-{uid}-{sha}"),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: format!("Core card for {book}#{uid}"),
            disambiguation_hints: vec!["hint-a".to_string(), "hint-b".to_string()],
            guarded_external_predicate: None,
            requires_runtime_eval: false,
            compiled_at_ms: 1_700_000_000_000 + uid,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn make_unit(
        book: &str,
        uid: i64,
        sha: &str,
        suffix: &str,
        title: &str,
        compact_text: &str,
        activation_condition: &str,
        trigger_intents: &[&str],
    ) -> CompiledUnit {
        CompiledUnit {
            unit_id: format!("{book}#{uid}#{suffix}"),
            book_name: book.to_string(),
            uid,
            content_sha256: sha.to_string(),
            unit_kind: UnitKind::EntityFacet,
            facet: suffix.to_string(),
            domain_slot: "character_profile".to_string(),
            exclusive_group: String::new(),
            title: title.to_string(),
            compact_text: compact_text.to_string(),
            activation_condition: activation_condition.to_string(),
            termination_condition: String::new(),
            trigger_intents: trigger_intents.iter().map(|s| (*s).to_string()).collect(),
            byte_start: 12,
            byte_end: 84,
            token_count: 36,
            requires_runtime_eval: false,
        }
    }

    fn make_triple(
        book: &str,
        uid: i64,
        subject: &str,
        predicate: &str,
        object: &str,
        unit_id: &str,
        weight: f32,
    ) -> CompiledTriple {
        CompiledTriple {
            book_name: book.to_string(),
            uid,
            subject: subject.to_string(),
            predicate: predicate.to_string(),
            object: object.to_string(),
            view_kind: TripleViewKind::World,
            unit_id: unit_id.to_string(),
            weight,
        }
    }

    #[tokio::test]
    async fn v11_to_v12_migration_preserves_world_info_and_creates_all_five_derived_ir_objects() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = library_db_path(temp.path());
        fs::create_dir_all(db_path.parent().expect("db parent")).expect("create db dir");

        // Build a realistic v11 database by creating a fresh DB, seeding `world_books` and
        // `world_entries`, then stripping v12 IR tables and rewinding version markers to v11.
        {
            let lib = SqliteLibrary::open(temp.path()).expect("init base db");
            let wi_repo =
                SqliteWorldInfoRepository::new(Arc::clone(&lib), Arc::default(), 4 * 1024 * 1024);
            let raw_book = r#"{
                "name": "LegacyWorld",
                "entries": {
                    "0": {
                        "uid": 7,
                        "key": ["拉菲", "白鹰"],
                        "comment": "拉菲",
                        "content": "拉菲有着白色长发与兔耳发饰，是白鹰驱逐舰。"
                    }
                }
            }"#;
            wi_repo
                .write_world_info_json("LegacyWorld", raw_book.as_bytes().to_vec())
                .await
                .expect("seed v11 world book");
        }

        {
            let conn = Connection::open(&db_path).expect("reopen raw sqlite to simulate v11");
            conn.execute_batch(
                "DROP TRIGGER IF EXISTS trg_world_ir_units_ai;
                 DROP TRIGGER IF EXISTS trg_world_ir_units_ad;
                 DROP TRIGGER IF EXISTS trg_world_ir_units_au;
                 DROP TABLE IF EXISTS world_ir_units_fts;
                 DROP TABLE IF EXISTS world_ir_units;
                 DROP TABLE IF EXISTS world_ir_entries;
                 DROP TABLE IF EXISTS world_ir_triples;
                 DROP TABLE IF EXISTS world_ir_book_manifests;
                 INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('schema_version', '11');
                 PRAGMA user_version = 11;",
            )
            .expect("rewind db to v11 state");
        }

        // Opening via SqliteLibrary must migrate v11 -> current schema automatically.
        let lib = SqliteLibrary::open(temp.path()).expect("migrate v11 -> current schema");
        assert_eq!(SCHEMA_VERSION, 16);
        assert_eq!(
            lib.get_meta("schema_version").expect("schema_version"),
            Some(SCHEMA_VERSION.to_string())
        );

        lib.with_read(|conn| {
            let user_version: i64 = conn
                .pragma_query_value(None, "user_version", |r| r.get(0))
                .map_err(|e| map_sqlite_error("read user_version", e))?;
            assert_eq!(user_version, SCHEMA_VERSION);

            for (kind, name) in [
                ("table", "world_ir_entries"),
                ("table", "world_ir_units"),
                ("table", "world_ir_units_fts"),
                ("table", "world_ir_triples"),
                ("table", "world_ir_book_manifests"),
                ("table", "world_ir_entity_aliases"),
                ("table", "world_ir_dependencies"),
                ("table", "world_ir_book_graph_state"),
                ("table", "world_ir_book_scope_views"),
                ("index", "idx_world_ir_entries_book_ver"),
                ("index", "idx_world_ir_units_book_uid"),
                ("index", "idx_world_ir_units_book_domain_slot"),
                ("index", "idx_world_ir_triples_book_uid"),
                ("index", "idx_world_ir_triples_book_subject"),
                ("index", "idx_world_ir_triples_book_subject_lower"),
                ("index", "idx_world_ir_triples_book_object_lower"),
                ("index", "idx_world_ir_entity_aliases_norm"),
                ("index", "idx_world_ir_dependencies_source"),
                ("index", "idx_world_ir_dependencies_source_scope"),
                ("index", "idx_world_ir_dependencies_source_unit_scope"),
                ("index", "idx_world_ir_dependencies_target"),
                ("index", "idx_world_ir_book_scope_views_lru"),
                ("trigger", "trg_world_ir_units_ai"),
                ("trigger", "trg_world_ir_units_ad"),
                ("trigger", "trg_world_ir_units_au"),
            ] {
                let exists: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM sqlite_master WHERE type = ?1 AND name = ?2",
                        params![kind, name],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("check migrated IR object", e))?;
                assert!(exists.is_some(), "missing {kind} `{name}` after v11->v12");
            }
            Ok(())
        })
        .expect("verify v12 catalog objects");

        // Pre-existing `world_books` & `world_entries` remain completely intact.
        let wi_repo =
            SqliteWorldInfoRepository::new(Arc::clone(&lib), Arc::default(), 4 * 1024 * 1024);
        let entry = wi_repo
            .get_entry("LegacyWorld", 7)
            .await
            .expect("read preserved world_entry")
            .expect("LegacyWorld#7 must survive v11->v12");
        assert_eq!(entry.comment, "拉菲");
        assert!(entry.content.contains("兔耳发饰"));

        // New derived IR repository works cleanly on the upgraded database.
        let compiler_repo = SqliteWorldCompilerRepository::new(Arc::clone(&lib));
        let unit = make_unit(
            "LegacyWorld",
            7,
            &entry.content_sha256,
            "u00:appearance",
            "拉菲·外貌",
            "白色长发与兔耳发饰",
            "描写外貌时",
            &["外貌", "兔耳"],
        );
        compiler_repo
            .upsert_compiled_entry_bundle(CompiledEntryBundle {
                entry: make_entry_record("LegacyWorld", 7, &entry.content_sha256),
                units: vec![unit.clone()],
                triples: vec![make_triple(
                    "LegacyWorld",
                    7,
                    "拉菲",
                    "隶属",
                    "白鹰",
                    &unit.unit_id,
                    0.95,
                )],
            })
            .await
            .expect("upsert bundle after v11->v12 migration");

        let hits = compiler_repo
            .search_units_fts("兔耳发饰", &["LegacyWorld".to_string()], 5)
            .await
            .expect("fts after migration");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].unit.unit_id, unit.unit_id);
    }

    #[tokio::test]
    async fn upsert_and_reupsert_replaces_units_triples_and_keeps_fts_consistent() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo = SqliteWorldCompilerRepository::new(Arc::clone(&lib));

        let mut entry_v1 = make_entry_record("AzurLane", 10, "sha-v1");
        entry_v1.role_kind = EntrySemanticRole::ProceduralSkill;
        entry_v1.audience = EntryAudience::BackgroundUpdaterOnly;
        entry_v1.compiler_mode = CompilerSourceMode::LlmCompiled;
        entry_v1.guarded_external_predicate = Some("sql:world_state.flag = 1".to_string());

        let u1 = make_unit(
            "AzurLane",
            10,
            "sha-v1",
            "u00:old_alpha",
            "旧版规则·星际航线",
            "旧版星际跃迁燃料消耗公式",
            "进入跃迁状态时",
            &["星际跃迁", "legacy_warp"],
        );
        let u2 = make_unit(
            "AzurLane",
            10,
            "sha-v1",
            "u01:old_beta",
            "旧版补充",
            "过时护盾充能协议",
            "护盾受损时",
            &["旧护盾"],
        );
        let t1 = make_triple("AzurLane", 10, "跃迁", "消耗", "旧燃料", &u1.unit_id, 0.8);
        let t2 = make_triple("AzurLane", 10, "护盾", "使用", "旧协议", &u2.unit_id, 0.6);

        repo.upsert_compiled_entry_bundle(CompiledEntryBundle {
            entry: entry_v1.clone(),
            units: vec![u1.clone(), u2.clone()],
            triples: vec![t1, t2],
        })
        .await
        .expect("initial upsert");

        let books = vec!["AzurLane".to_string()];
        let stored_entries = repo.list_compiled_entries(&books).await.unwrap();
        assert_eq!(stored_entries, vec![entry_v1]);
        assert_eq!(repo.list_compiled_units(&books).await.unwrap().len(), 2);
        assert_eq!(repo.list_compiled_triples(&books).await.unwrap().len(), 2);
        assert_eq!(
            repo.get_compiled_unit(&u1.unit_id).await.unwrap(),
            Some(u1.clone())
        );
        assert_eq!(
            repo.search_units_fts("星际跃迁", &books, 10)
                .await
                .unwrap()
                .len(),
            1
        );

        // Re-upsert same (book_name, uid) with completely replaced units & triples.
        let mut entry_v2 = make_entry_record("AzurLane", 10, "sha-v2");
        entry_v2.compiler_mode = CompilerSourceMode::AcuImported;
        let mut u_new = make_unit(
            "AzurLane",
            10,
            "sha-v2",
            "u00:new_protocol",
            "新版规则·深海声呐",
            "新版深海声呐侦测距离与静音航行规则",
            "潜艇接近时",
            &["深海声呐", "stealth_sonar"],
        );
        u_new.unit_kind = UnitKind::SkillDirective;
        u_new.exclusive_group = "sonar_rules".to_string();
        u_new.termination_condition = "脱离潜航状态".to_string();

        let mut t_new = make_triple(
            "AzurLane",
            10,
            "驱逐舰",
            "装备",
            "深海声呐",
            &u_new.unit_id,
            0.92,
        );
        t_new.view_kind = TripleViewKind::Development;

        let manifest = CompiledBookManifest {
            book_name: "AzurLane".to_string(),
            book_revision: 5,
            book_role: "setting_lore".to_string(),
            domain_summary: "碧蓝航线港区与舰娘设定".to_string(),
            skill_slots: vec!["combat".to_string(), "sonar".to_string()],
            entity_count: 1,
            compiled_entry_count: 1,
            updated_at_ms: 1_700_000_099_000,
        };

        repo.upsert_compiled_book_bundles(
            vec![CompiledEntryBundle {
                entry: entry_v2.clone(),
                units: vec![u_new.clone()],
                triples: vec![t_new.clone()],
            }],
            Some(manifest.clone()),
        )
        .await
        .expect("re-upsert bundle with manifest");

        // Zero stale units or triples survive.
        assert_eq!(
            repo.list_compiled_entries(&books).await.unwrap(),
            vec![entry_v2]
        );
        assert_eq!(
            repo.list_compiled_units(&books).await.unwrap(),
            vec![u_new.clone()]
        );
        assert_eq!(
            repo.list_compiled_triples(&books).await.unwrap(),
            vec![t_new]
        );
        assert_eq!(
            repo.list_book_manifests(&books).await.unwrap(),
            vec![manifest]
        );
        assert_eq!(repo.get_compiled_unit(&u1.unit_id).await.unwrap(), None);
        assert_eq!(repo.get_compiled_unit(&u2.unit_id).await.unwrap(), None);
        assert_eq!(
            repo.get_compiled_unit(&u_new.unit_id).await.unwrap(),
            Some(u_new.clone())
        );

        // FTS index no longer matches removed v1 units and matches the new v2 unit.
        assert!(
            repo.search_units_fts("星际跃迁", &books, 10)
                .await
                .unwrap()
                .is_empty(),
            "old removed unit text must be purged from FTS5"
        );
        assert!(
            repo.search_units_fts("旧护盾", &books, 10)
                .await
                .unwrap()
                .is_empty(),
            "second old removed unit must be purged from FTS5"
        );
        let new_hits = repo.search_units_fts("深海声呐", &books, 10).await.unwrap();
        assert_eq!(new_hits.len(), 1);
        assert_eq!(new_hits[0].unit.unit_id, u_new.unit_id);
        assert!(new_hits[0].rank > 0.0);
    }

    #[tokio::test]
    async fn search_units_fts_supports_cjk_short_trigram_mixed_and_strict_book_scoping() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo = SqliteWorldCompilerRepository::new(Arc::clone(&lib));

        let azur_u1 = make_unit(
            "碧蓝航线",
            1,
            "sha-a1",
            "u00:appearance",
            "拉菲·外貌",
            "白色长发，兔耳发饰，慵懒的红瞳，白鹰驱逐舰",
            "描写外貌或服饰",
            &["外观", "兔耳", "Destroyer"],
        );
        let azur_u2 = make_unit(
            "碧蓝航线",
            1,
            "sha-a1",
            "u01:combat",
            "拉菲·战斗",
            "歼灭模式开启后火力大幅提升，White Rabbit Destroyer",
            "进入海战",
            &["战斗", "firepower"],
        );
        let ark_u1 = make_unit(
            "明日方舟",
            1,
            "sha-k1",
            "u00:appearance",
            "阿米娅·外貌",
            "与拉菲相似的兔耳发饰，黑色长发，罗德岛领袖，Destroyer",
            "描写外貌",
            &["兔耳", "Destroyer"],
        );

        repo.upsert_compiled_book_bundles(
            vec![
                CompiledEntryBundle {
                    entry: make_entry_record("碧蓝航线", 1, "sha-a1"),
                    units: vec![azur_u1.clone(), azur_u2.clone()],
                    triples: Vec::new(),
                },
                CompiledEntryBundle {
                    entry: make_entry_record("明日方舟", 1, "sha-k1"),
                    units: vec![ark_u1.clone()],
                    triples: Vec::new(),
                },
            ],
            None,
        )
        .await
        .expect("seed two books");

        let azur = vec!["碧蓝航线".to_string()];
        let arknights = vec!["明日方舟".to_string()];

        // 1. Empty book_names or empty query or limit == 0 always returns empty.
        assert!(
            repo.search_units_fts("拉菲", &[], 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            repo.search_units_fts("   ", &azur, 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            repo.search_units_fts("拉菲", &azur, 0)
                .await
                .unwrap()
                .is_empty()
        );

        // 2. CJK 2-char short query (< 3 chars, INSTR fallback) scoped strictly to `碧蓝航线`.
        let short2 = repo.search_units_fts("拉菲", &azur, 10).await.unwrap();
        assert_eq!(short2.len(), 2);
        assert!(short2.iter().all(|hit| hit.unit.book_name == "碧蓝航线"));

        // 3. CJK 1-char short query (< 3 chars, INSTR fallback) scoped strictly to `碧蓝航线`.
        let short1 = repo.search_units_fts("舰", &azur, 10).await.unwrap();
        assert_eq!(short1.len(), 1);
        assert_eq!(short1[0].unit.unit_id, azur_u1.unit_id);

        // 4. CJK >= 3-char trigram query (`兔耳发饰`) strictly scoped per book.
        let trigram_azur = repo.search_units_fts("兔耳发饰", &azur, 10).await.unwrap();
        assert_eq!(trigram_azur.len(), 1);
        assert_eq!(trigram_azur[0].unit.unit_id, azur_u1.unit_id);

        let trigram_ark = repo
            .search_units_fts("兔耳发饰", &arknights, 10)
            .await
            .unwrap();
        assert_eq!(trigram_ark.len(), 1);
        assert_eq!(trigram_ark[0].unit.unit_id, ark_u1.unit_id);

        // 5. Case-insensitive English trigram query (`destroyer`) scoped strictly to `碧蓝航线`.
        let en_hits = repo.search_units_fts("destroyer", &azur, 10).await.unwrap();
        assert_eq!(en_hits.len(), 2);
        assert!(en_hits.iter().all(|hit| hit.unit.book_name == "碧蓝航线"));

        // 6. Mixed CJK (<3) + English (>=3) multi-term conjunction narrows to exact match.
        let mixed_and = repo
            .search_units_fts("拉菲 firepower", &azur, 10)
            .await
            .unwrap();
        assert_eq!(mixed_and.len(), 1);
        assert_eq!(mixed_and[0].unit.unit_id, azur_u2.unit_id);

        // 7. Multi-term partial fallback ranks higher term-coverage strictly first.
        let partial = repo
            .search_units_fts("拉菲 兔耳发饰 未收录词", &azur, 10)
            .await
            .unwrap();
        assert_eq!(partial.len(), 2);
        assert_eq!(partial[0].unit.unit_id, azur_u1.unit_id);
        assert_eq!(partial[1].unit.unit_id, azur_u2.unit_id);
        assert!(partial[0].rank > partial[1].rank);

        // 8. Limit cap respected and duplicate book_names do not duplicate list results.
        let limited = repo.search_units_fts("拉菲", &azur, 1).await.unwrap();
        assert_eq!(limited.len(), 1);
        let dup_books = vec!["碧蓝航线".to_string(), "碧蓝航线".to_string()];
        assert_eq!(
            repo.list_compiled_entries(&dup_books).await.unwrap().len(),
            1
        );
        assert_eq!(repo.list_compiled_units(&dup_books).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn prune_stale_book_ir_deletes_removed_and_sha_changed_entries_preserving_matching() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo = SqliteWorldCompilerRepository::new(Arc::clone(&lib));

        let b1 = CompiledEntryBundle {
            entry: make_entry_record("BookA", 1, "sha-keep"),
            units: vec![make_unit(
                "BookA",
                1,
                "sha-keep",
                "u00:keep",
                "保留条目",
                "保持不变的设定内容",
                "",
                &["保留"],
            )],
            triples: vec![make_triple(
                "BookA",
                1,
                "保留",
                "状态",
                "有效",
                "BookA#1#u00:keep",
                1.0,
            )],
        };
        let b2 = CompiledEntryBundle {
            entry: make_entry_record("BookA", 2, "sha-old"),
            units: vec![make_unit(
                "BookA",
                2,
                "sha-old",
                "u00:modified",
                "待更新条目",
                "旧版本哈希已过期内容",
                "",
                &["旧哈希"],
            )],
            triples: vec![make_triple(
                "BookA",
                2,
                "旧条目",
                "状态",
                "过期",
                "BookA#2#u00:modified",
                0.7,
            )],
        };
        let b3 = CompiledEntryBundle {
            entry: make_entry_record("BookA", 3, "sha-removed"),
            units: vec![make_unit(
                "BookA",
                3,
                "sha-removed",
                "u00:removed",
                "已删除条目",
                "来源条目已经被用户移除",
                "",
                &["已移除"],
            )],
            triples: vec![make_triple(
                "BookA",
                3,
                "已删除",
                "状态",
                "移除",
                "BookA#3#u00:removed",
                0.5,
            )],
        };
        let other_book = CompiledEntryBundle {
            entry: make_entry_record("BookB", 1, "sha-b1"),
            units: vec![make_unit(
                "BookB",
                1,
                "sha-b1",
                "u00:other",
                "另一本书",
                "不应该受到BookA清理影响",
                "",
                &["独立"],
            )],
            triples: vec![make_triple(
                "BookB",
                1,
                "BookB",
                "状态",
                "独立",
                "BookB#1#u00:other",
                1.0,
            )],
        };

        repo.upsert_compiled_book_bundles(vec![b1.clone(), b2, b3, other_book.clone()], None)
            .await
            .expect("seed entries for prune");

        // uid 1 matches sha; uid 2 has new sha (stale); uid 3 missing (removed).
        let pruned = repo
            .prune_stale_book_ir(
                "BookA",
                &[(1, "sha-keep".to_string()), (2, "sha-new".to_string())],
            )
            .await
            .expect("prune stale book IR");
        assert_eq!(pruned, 2);

        let book_a = vec!["BookA".to_string()];
        let book_b = vec!["BookB".to_string()];

        assert_eq!(
            repo.list_compiled_entries(&book_a).await.unwrap(),
            vec![b1.entry]
        );
        assert_eq!(repo.list_compiled_units(&book_a).await.unwrap(), b1.units);
        assert_eq!(
            repo.list_compiled_triples(&book_a).await.unwrap(),
            b1.triples
        );

        // Stale units are also purged from FTS5, while surviving unit stays searchable.
        assert!(
            repo.search_units_fts("哈希已过期", &book_a, 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            repo.search_units_fts("用户移除", &book_a, 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            repo.search_units_fts("保持不变", &book_a, 10)
                .await
                .unwrap()
                .len(),
            1
        );

        // BookB must be completely untouched.
        assert_eq!(
            repo.list_compiled_entries(&book_b).await.unwrap(),
            vec![other_book.entry]
        );
        assert_eq!(
            repo.list_compiled_units(&book_b).await.unwrap(),
            other_book.units
        );
        assert_eq!(
            repo.list_compiled_triples(&book_b).await.unwrap(),
            other_book.triples
        );
    }

    #[tokio::test]
    async fn delete_book_ir_and_atomic_rollback_behave_cleanly() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo = SqliteWorldCompilerRepository::new(Arc::clone(&lib));

        let book_a_bundle = CompiledEntryBundle {
            entry: make_entry_record("BookA", 1, "sha-a1"),
            units: vec![make_unit(
                "BookA",
                1,
                "sha-a1",
                "u00:card",
                "甲书卡片",
                "甲书的唯一内容",
                "",
                &["甲书"],
            )],
            triples: vec![make_triple(
                "BookA",
                1,
                "甲",
                "属于",
                "BookA",
                "BookA#1#u00:card",
                1.0,
            )],
        };
        let book_a_manifest = CompiledBookManifest {
            book_name: "BookA".to_string(),
            book_revision: 1,
            book_role: "lore".to_string(),
            domain_summary: "BookA summary".to_string(),
            skill_slots: vec!["s1".to_string()],
            entity_count: 1,
            compiled_entry_count: 1,
            updated_at_ms: 1000,
        };
        let book_b_bundle = CompiledEntryBundle {
            entry: make_entry_record("BookB", 2, "sha-b2"),
            units: vec![make_unit(
                "BookB",
                2,
                "sha-b2",
                "u00:card",
                "乙书卡片",
                "乙书的保留内容",
                "",
                &["乙书"],
            )],
            triples: Vec::new(),
        };
        let book_b_manifest = CompiledBookManifest {
            book_name: "BookB".to_string(),
            book_revision: 2,
            book_role: "lore".to_string(),
            domain_summary: "BookB summary".to_string(),
            skill_slots: Vec::new(),
            entity_count: 1,
            compiled_entry_count: 1,
            updated_at_ms: 2000,
        };

        repo.upsert_compiled_book_bundles(vec![book_a_bundle], Some(book_a_manifest))
            .await
            .expect("seed BookA");
        repo.upsert_compiled_book_bundles(
            vec![book_b_bundle.clone()],
            Some(book_b_manifest.clone()),
        )
        .await
        .expect("seed BookB");

        // Atomicity check: invalid second bundle rolls back the entire batch transaction.
        let valid_new = CompiledEntryBundle {
            entry: make_entry_record("BookA", 99, "sha-99"),
            units: Vec::new(),
            triples: Vec::new(),
        };
        let invalid_bundle = CompiledEntryBundle {
            entry: make_entry_record("BookA", 100, "sha-100"),
            units: vec![make_unit(
                "BookA",
                999, // mismatched uid!
                "sha-100",
                "u00:bad",
                "Bad",
                "Bad",
                "",
                &[],
            )],
            triples: Vec::new(),
        };
        let err = repo
            .upsert_compiled_book_bundles(vec![valid_new, invalid_bundle], None)
            .await
            .expect_err("mismatched unit uid must fail batch");
        assert!(matches!(err, DomainError::InvalidData(_)));

        let book_a = vec!["BookA".to_string()];
        let book_b = vec!["BookB".to_string()];
        assert_eq!(
            repo.list_compiled_entries(&book_a)
                .await
                .unwrap()
                .iter()
                .map(|e| e.uid)
                .collect::<Vec<_>>(),
            vec![1],
            "rolled-back batch must not persist BookA#99"
        );

        // `delete_book_ir` wipes BookA cleanly without touching BookB.
        repo.delete_book_ir("BookA").await.expect("delete BookA IR");
        assert!(
            repo.list_compiled_entries(&book_a)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(repo.list_compiled_units(&book_a).await.unwrap().is_empty());
        assert!(
            repo.list_compiled_triples(&book_a)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(repo.list_book_manifests(&book_a).await.unwrap().is_empty());
        assert!(
            repo.search_units_fts("甲书", &book_a, 10)
                .await
                .unwrap()
                .is_empty()
        );

        assert_eq!(
            repo.list_compiled_entries(&book_b).await.unwrap(),
            vec![book_b_bundle.entry]
        );
        assert_eq!(
            repo.list_book_manifests(&book_b).await.unwrap(),
            vec![book_b_manifest]
        );
    }

    #[tokio::test]
    async fn publish_compiled_book_snapshot_enforces_revision_and_atomic_tx() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let wi_repo =
            SqliteWorldInfoRepository::new(Arc::clone(&lib), Arc::default(), 4 * 1024 * 1024);
        let compiler_repo = SqliteWorldCompilerRepository::new(Arc::clone(&lib));

        let raw_v1 = r#"{
            "name": "AtomicBook",
            "entries": {
                "0": { "uid": 1, "key": ["k1"], "comment": "Entry1", "content": "Alpha content" },
                "1": { "uid": 2, "key": ["k2"], "comment": "Entry2", "content": "Beta content" }
            }
        }"#;
        wi_repo
            .write_world_info_json("AtomicBook", raw_v1.as_bytes().to_vec())
            .await
            .expect("seed AtomicBook v1");
        let rev1 = wi_repo
            .get_world_book_meta("AtomicBook")
            .await
            .unwrap()
            .expect("book meta v1")
            .revision;

        let b1 = CompiledEntryBundle {
            entry: make_entry_record("AtomicBook", 1, "sha-1"),
            units: vec![make_unit(
                "AtomicBook",
                1,
                "sha-1",
                "u00:one",
                "一号设定",
                "星际港口一号泊位规章",
                "",
                &["一号泊位"],
            )],
            triples: vec![make_triple(
                "AtomicBook",
                1,
                "港口",
                "包含",
                "一号泊位",
                "AtomicBook#1#u00:one",
                0.9,
            )],
        };
        let b2 = CompiledEntryBundle {
            entry: make_entry_record("AtomicBook", 2, "sha-2"),
            units: vec![make_unit(
                "AtomicBook",
                2,
                "sha-2",
                "u00:two",
                "二号设定",
                "旧版蒸汽机车维护规范",
                "",
                &["蒸汽机车"],
            )],
            triples: vec![make_triple(
                "AtomicBook",
                2,
                "机车",
                "使用",
                "蒸汽",
                "AtomicBook#2#u00:two",
                0.8,
            )],
        };
        let manifest1 = CompiledBookManifest {
            book_name: "AtomicBook".to_string(),
            book_revision: rev1,
            book_role: "lore".to_string(),
            domain_summary: "v1".to_string(),
            skill_slots: vec!["s1".to_string()],
            entity_count: 2,
            compiled_entry_count: 2,
            updated_at_ms: 1000,
        };

        let pruned0 = compiler_repo
            .publish_compiled_book_snapshot(
                "AtomicBook",
                Some(rev1),
                &[(1, "sha-1".to_string()), (2, "sha-2".to_string())],
                vec![b1.clone(), b2.clone()],
                BookManifestUpdate::Upsert(manifest1.clone()),
            )
            .await
            .expect("initial snapshot publish");
        assert_eq!(pruned0, 0);

        // Concurrent edit bumps world_books.revision.
        let raw_v2 = r#"{
            "name": "AtomicBook",
            "entries": {
                "0": { "uid": 1, "key": ["k1"], "comment": "Entry1", "content": "Alpha content" },
                "2": { "uid": 3, "key": ["k3"], "comment": "Entry3", "content": "Gamma content" }
            }
        }"#;
        wi_repo
            .write_world_info_json("AtomicBook", raw_v2.as_bytes().to_vec())
            .await
            .expect("update AtomicBook to v2");
        let rev2 = wi_repo
            .get_world_book_meta("AtomicBook")
            .await
            .unwrap()
            .expect("book meta v2")
            .revision;
        assert!(rev2 > rev1);

        let b3 = CompiledEntryBundle {
            entry: make_entry_record("AtomicBook", 3, "sha-3"),
            units: vec![make_unit(
                "AtomicBook",
                3,
                "sha-3",
                "u00:three",
                "三号设定",
                "反重力电梯紧急制动流程",
                "",
                &["反重力电梯"],
            )],
            triples: vec![make_triple(
                "AtomicBook",
                3,
                "电梯",
                "驱动",
                "反重力",
                "AtomicBook#3#u00:three",
                0.95,
            )],
        };
        let manifest2 = CompiledBookManifest {
            book_name: "AtomicBook".to_string(),
            book_revision: rev2,
            book_role: "lore".to_string(),
            domain_summary: "v2".to_string(),
            skill_slots: vec!["s2".to_string()],
            entity_count: 2,
            compiled_entry_count: 2,
            updated_at_ms: 2000,
        };

        // Publishing with stale rev1 fails with Conflict and leaves v1 IR + manifest intact.
        let conflict = compiler_repo
            .publish_compiled_book_snapshot(
                "AtomicBook",
                Some(rev1),
                &[(1, "sha-1".to_string()), (3, "sha-3".to_string())],
                vec![b3.clone()],
                BookManifestUpdate::Upsert(manifest2.clone()),
            )
            .await
            .expect_err("stale revision must return Conflict");
        assert!(matches!(conflict, DomainError::Conflict(_)));

        let books = vec!["AtomicBook".to_string()];
        assert_eq!(
            compiler_repo.list_compiled_entries(&books).await.unwrap(),
            vec![b1.entry.clone(), b2.entry.clone()]
        );
        assert_eq!(
            compiler_repo.list_book_manifests(&books).await.unwrap(),
            vec![manifest1.clone()]
        );
        assert_eq!(
            compiler_repo
                .search_units_fts("蒸汽机车", &books, 10)
                .await
                .unwrap()
                .len(),
            1
        );

        // Publishing with expected_book_revision = None while the book is live must return
        // Conflict and leave all live IR and manifest rows intact.
        let absent_vs_live_conflict = compiler_repo
            .publish_compiled_book_snapshot(
                "AtomicBook",
                None,
                &[],
                Vec::new(),
                BookManifestUpdate::Delete,
            )
            .await
            .expect_err("expected_book_revision=None against live book must conflict");
        assert!(matches!(
            &absent_vs_live_conflict,
            DomainError::Conflict(msg) if msg.contains("created concurrently")
        ));
        assert_eq!(
            compiler_repo.list_compiled_entries(&books).await.unwrap(),
            vec![b1.entry.clone(), b2.entry.clone()]
        );
        assert_eq!(
            compiler_repo.list_book_manifests(&books).await.unwrap(),
            vec![manifest1.clone()]
        );

        // Publishing with fresh rev2 atomically prunes uid 2, adds uid 3, and updates manifest.
        let pruned = compiler_repo
            .publish_compiled_book_snapshot(
                "AtomicBook",
                Some(rev2),
                &[(1, "sha-1".to_string()), (3, "sha-3".to_string())],
                vec![b3.clone()],
                BookManifestUpdate::Upsert(manifest2.clone()),
            )
            .await
            .expect("publish with fresh revision");
        assert_eq!(pruned, 1);

        assert_eq!(
            compiler_repo.list_compiled_entries(&books).await.unwrap(),
            vec![b1.entry.clone(), b3.entry.clone()]
        );
        assert_eq!(
            compiler_repo.list_book_manifests(&books).await.unwrap(),
            vec![manifest2.clone()]
        );
        assert!(
            compiler_repo
                .search_units_fts("蒸汽机车", &books, 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            compiler_repo
                .search_units_fts("反重力电梯", &books, 10)
                .await
                .unwrap()
                .len(),
            1
        );

        // Deleting the live world book causes subsequent publish expecting rev2 to conflict and
        // roll back without deleting entries, units, triples, or manifest.
        wi_repo
            .delete_world_info("AtomicBook")
            .await
            .expect("delete live AtomicBook");
        let deleted_conflict = compiler_repo
            .publish_compiled_book_snapshot(
                "AtomicBook",
                Some(rev2),
                &[],
                Vec::new(),
                BookManifestUpdate::Delete,
            )
            .await
            .expect_err("deleted book must conflict when expected_book_revision is Some");
        assert!(matches!(
            &deleted_conflict,
            DomainError::Conflict(msg) if msg.contains("deleted concurrently")
        ));
        assert_eq!(
            compiler_repo
                .list_compiled_entries(&books)
                .await
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            compiler_repo
                .list_compiled_units(&books)
                .await
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            compiler_repo
                .list_compiled_triples(&books)
                .await
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            compiler_repo.list_book_manifests(&books).await.unwrap(),
            vec![manifest2]
        );

        // Cleanup publish with expected_book_revision = None and BookManifestUpdate::Delete
        // atomically removes all stale entries, units, FTS rows, triples, AND the stale manifest.
        let cleaned = compiler_repo
            .publish_compiled_book_snapshot(
                "AtomicBook",
                None,
                &[],
                Vec::new(),
                BookManifestUpdate::Delete,
            )
            .await
            .expect("cleanup of deleted book with expected_book_revision=None must succeed");
        assert_eq!(cleaned, 2);
        assert!(
            compiler_repo
                .list_compiled_entries(&books)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            compiler_repo
                .list_compiled_units(&books)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            compiler_repo
                .list_compiled_triples(&books)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            compiler_repo
                .list_book_manifests(&books)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            compiler_repo
                .search_units_fts("反重力电梯", &books, 10)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn search_units_fts_ranks_stronger_bm25_match_ahead_of_weaker_match() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo = SqliteWorldCompilerRepository::new(Arc::clone(&lib));

        let strong = make_unit(
            "RankBook",
            1,
            "sha-1",
            "u00:strong",
            "星尘引擎规范",
            "星尘引擎启动序列与星尘引擎过载保护。",
            "操控星尘引擎时",
            &["星尘引擎", "引擎过载"],
        );
        let weak = make_unit(
            "RankBook",
            2,
            "sha-2",
            "u00:weak",
            "港区后勤杂记",
            "仓库库存盘点、食堂采购计划、宿舍水电维修、码头吊车保养、气象播报存档、\
             值班人员排班表与例行安全检查附注中顺带提及星尘引擎备案。",
            "整理日常文档",
            &["后勤", "库存"],
        );

        let mut bundles = vec![
            CompiledEntryBundle {
                entry: make_entry_record("RankBook", 1, "sha-1"),
                units: vec![strong.clone()],
                triples: Vec::new(),
            },
            CompiledEntryBundle {
                entry: make_entry_record("RankBook", 2, "sha-2"),
                units: vec![weak.clone()],
                triples: Vec::new(),
            },
        ];
        for idx in 3..=7 {
            let sha = format!("sha-{idx}");
            bundles.push(CompiledEntryBundle {
                entry: make_entry_record("RankBook", idx, &sha),
                units: vec![make_unit(
                    "RankBook",
                    idx,
                    &sha,
                    "u00:filler",
                    &format!("航海日志第{idx}卷"),
                    &format!("记录第{idx}次远洋气象观测、海图测绘与补给舰队航线。"),
                    "查阅历史",
                    &["海图", "气象"],
                )],
                triples: Vec::new(),
            });
        }

        repo.upsert_compiled_book_bundles(bundles, None)
            .await
            .expect("seed BM25 ranking corpus");

        let hits = repo
            .search_units_fts("星尘引擎", &["RankBook".to_string()], 10)
            .await
            .expect("search BM25 ranking");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].unit.unit_id, strong.unit_id);
        assert_eq!(hits[1].unit.unit_id, weak.unit_id);
        assert!(
            hits[0].rank > hits[1].rank,
            "stronger BM25 match must rank strictly higher: {} vs {}",
            hits[0].rank,
            hits[1].rank
        );
    }

    #[tokio::test]
    async fn v13_on_demand_indexed_queries_and_field_roundtrip_work_end_to_end() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo = SqliteWorldCompilerRepository::new(Arc::clone(&lib));

        let mut entry_a1 = make_entry_record("BookA", 1, "sha-a1");
        entry_a1.ir_version = 4;
        entry_a1.input_fingerprint = "fp-a1-v13".to_string();
        entry_a1.requires_runtime_eval = true;
        let mut unit_a1 = make_unit(
            "BookA",
            1,
            "sha-a1",
            "u00:rule",
            "动态规则·星环协议",
            "根据好感度动态展开星环协议说明",
            "触发星环协议时",
            &["星环协议"],
        );
        unit_a1.domain_slot = "turn_contract".to_string();
        unit_a1.requires_runtime_eval = true;

        let mut entry_a2 = make_entry_record("BookA", 2, "sha-a2");
        entry_a2.ir_version = WORLD_IR_VERSION;
        entry_a2.input_fingerprint = "fp-a2-v13".to_string();
        entry_a2.requires_runtime_eval = false;
        let mut unit_a2_contract = make_unit(
            "BookA",
            2,
            "sha-a2",
            "u00:contract",
            "协议补充",
            "星环协议补充约束",
            "",
            &["约束"],
        );
        unit_a2_contract.domain_slot = "turn_contract".to_string();
        let mut unit_a2_sensory = make_unit(
            "BookA",
            2,
            "sha-a2",
            "u01:sensory",
            "感官描写",
            "环境光影与声音细节",
            "",
            &["光影"],
        );
        unit_a2_sensory.domain_slot = "sensory_craft".to_string();

        let entry_b1 = make_entry_record("BookB", 5, "sha-b5");
        let mut unit_b1 = make_unit(
            "BookB",
            5,
            "sha-b5",
            "u00:contract",
            "乙书协议",
            "乙书的回合约束",
            "",
            &["回合"],
        );
        unit_b1.domain_slot = "turn_contract".to_string();

        let t_a1 = make_triple(
            "BookA",
            1,
            "Laffey",
            "member_of",
            "EagleUnion",
            &unit_a1.unit_id,
            0.95,
        );
        let t_a2_dup_candidate = make_triple(
            "BookA",
            2,
            "Ayanami",
            "rival_of",
            "laffey",
            &unit_a2_contract.unit_id,
            0.85,
        );
        let t_a2_other = make_triple(
            "BookA",
            2,
            "Akashi",
            "runs",
            "Shop",
            &unit_a2_sensory.unit_id,
            0.99,
        );
        let t_b1 = make_triple("BookB", 5, "LAFFEY", "likes", "Nap", &unit_b1.unit_id, 0.90);

        repo.upsert_compiled_book_bundles(
            vec![
                CompiledEntryBundle {
                    entry: entry_a1.clone(),
                    units: vec![unit_a1.clone()],
                    triples: vec![t_a1.clone()],
                },
                CompiledEntryBundle {
                    entry: entry_a2.clone(),
                    units: vec![unit_a2_contract.clone(), unit_a2_sensory.clone()],
                    triples: vec![t_a2_dup_candidate.clone(), t_a2_other.clone()],
                },
                CompiledEntryBundle {
                    entry: entry_b1.clone(),
                    units: vec![unit_b1.clone()],
                    triples: vec![t_b1.clone()],
                },
            ],
            None,
        )
        .await
        .expect("seed v13 bundles");

        let books = vec![
            "BookA".to_string(),
            "BookB".to_string(),
            "EmptyBook".to_string(),
        ];

        // 1. check_books_ir_summary
        assert_eq!(
            repo.check_books_ir_summary(&books).await.unwrap(),
            vec![
                BookIrFreshnessSummary {
                    book_name: "BookA".to_string(),
                    entry_count: 2,
                    min_ir_version: 4,
                    max_ir_version: WORLD_IR_VERSION,
                },
                BookIrFreshnessSummary {
                    book_name: "BookB".to_string(),
                    entry_count: 1,
                    min_ir_version: WORLD_IR_VERSION,
                    max_ir_version: WORLD_IR_VERSION,
                },
            ]
        );

        // 2. count_compiled_units_for_books
        assert_eq!(
            repo.count_compiled_units_for_books(&books).await.unwrap(),
            4
        );

        // 3. list_compiled_entries_for_keys & round-trip of input_fingerprint / requires_runtime_eval
        let entries_subset = repo
            .list_compiled_entries_for_keys(&[
                ("BookB".to_string(), 5),
                ("BookA".to_string(), 1),
                ("BookA".to_string(), 404),
            ])
            .await
            .unwrap();
        assert_eq!(entries_subset, vec![entry_a1.clone(), entry_b1.clone()]);
        assert_eq!(entries_subset[0].input_fingerprint, "fp-a1-v13");
        assert!(entries_subset[0].requires_runtime_eval);

        // 4. list_compiled_units_for_entries + get_compiled_unit + search_units_fts round-trip
        let units_subset = repo
            .list_compiled_units_for_entries(&[("BookA".to_string(), 1)])
            .await
            .unwrap();
        assert_eq!(units_subset, vec![unit_a1.clone()]);
        assert_eq!(
            repo.get_compiled_unit(&unit_a1.unit_id).await.unwrap(),
            Some(unit_a1.clone())
        );
        let fts_hits = repo
            .search_units_fts("星环协议", &["BookA".to_string()], 5)
            .await
            .unwrap();
        assert!(fts_hits.iter().any(|h| h.unit == unit_a1));

        // 5. list_compiled_units_by_slots
        let slot_units = repo
            .list_compiled_units_by_slots(&books, &["turn_contract", "sensory_craft"], 2)
            .await
            .unwrap();
        assert_eq!(slot_units, vec![unit_a1, unit_a2_contract, unit_a2_sensory]);

        // 6. list_compiled_triples_for_entries
        let entry_triples = repo
            .list_compiled_triples_for_entries(
                &[("BookA".to_string(), 2), ("BookB".to_string(), 5)],
                2,
            )
            .await
            .unwrap();
        assert_eq!(entry_triples, vec![t_a2_dup_candidate.clone(), t_a2_other]);

        // 7. list_compiled_triples_for_entities (case-insensitive across subject & object, weight DESC, capped)
        let entity_triples = repo
            .list_compiled_triples_for_entities(&books, &["Laffey".to_string()], 2)
            .await
            .unwrap();
        assert_eq!(entity_triples, vec![t_a1, t_b1]);

        // 8. Verify default trait implementations on `WorldCompilerRepository` match SQLite overrides.
        struct DefaultFallbackWrapper(SqliteWorldCompilerRepository);

        #[async_trait::async_trait]
        impl WorldCompilerRepository for DefaultFallbackWrapper {
            async fn list_compiled_entries(
                &self,
                book_names: &[String],
            ) -> Result<Vec<CompiledEntryRecord>, DomainError> {
                self.0.list_compiled_entries(book_names).await
            }
            async fn list_compiled_units(
                &self,
                book_names: &[String],
            ) -> Result<Vec<CompiledUnit>, DomainError> {
                self.0.list_compiled_units(book_names).await
            }
            async fn get_compiled_unit(
                &self,
                unit_id: &str,
            ) -> Result<Option<CompiledUnit>, DomainError> {
                self.0.get_compiled_unit(unit_id).await
            }
            async fn list_compiled_triples(
                &self,
                book_names: &[String],
            ) -> Result<Vec<CompiledTriple>, DomainError> {
                self.0.list_compiled_triples(book_names).await
            }
            async fn list_book_manifests(
                &self,
                book_names: &[String],
            ) -> Result<Vec<CompiledBookManifest>, DomainError> {
                self.0.list_book_manifests(book_names).await
            }
            async fn upsert_compiled_entry_bundle(
                &self,
                bundle: CompiledEntryBundle,
            ) -> Result<(), DomainError> {
                self.0.upsert_compiled_entry_bundle(bundle).await
            }
            async fn upsert_compiled_book_bundles(
                &self,
                bundles: Vec<CompiledEntryBundle>,
                manifest: Option<CompiledBookManifest>,
            ) -> Result<(), DomainError> {
                self.0.upsert_compiled_book_bundles(bundles, manifest).await
            }
            async fn prune_stale_book_ir(
                &self,
                book_name: &str,
                live_entries: &[(i64, String)],
            ) -> Result<usize, DomainError> {
                self.0.prune_stale_book_ir(book_name, live_entries).await
            }
            async fn publish_compiled_book_snapshot(
                &self,
                book_name: &str,
                expected_book_revision: Option<i64>,
                live_entries: &[(i64, String)],
                bundles: Vec<CompiledEntryBundle>,
                manifest: BookManifestUpdate,
            ) -> Result<usize, DomainError> {
                self.0
                    .publish_compiled_book_snapshot(
                        book_name,
                        expected_book_revision,
                        live_entries,
                        bundles,
                        manifest,
                    )
                    .await
            }
            async fn delete_book_ir(&self, book_name: &str) -> Result<(), DomainError> {
                self.0.delete_book_ir(book_name).await
            }
            async fn search_units_fts(
                &self,
                query: &str,
                book_names: &[String],
                limit: usize,
            ) -> Result<
                Vec<tt_ports::repositories::world_compiler_repository::CompiledUnitFtsHit>,
                DomainError,
            > {
                self.0.search_units_fts(query, book_names, limit).await
            }
        }

        let fallback = DefaultFallbackWrapper(SqliteWorldCompilerRepository::new(Arc::clone(&lib)));
        let keys = vec![("BookB".to_string(), 5), ("BookA".to_string(), 1)];
        assert_eq!(
            fallback.check_books_ir_summary(&books).await.unwrap(),
            repo.check_books_ir_summary(&books).await.unwrap()
        );
        assert_eq!(
            fallback
                .count_compiled_units_for_books(&books)
                .await
                .unwrap(),
            repo.count_compiled_units_for_books(&books).await.unwrap()
        );
        assert_eq!(
            fallback
                .list_compiled_entries_for_keys(&keys)
                .await
                .unwrap(),
            repo.list_compiled_entries_for_keys(&keys).await.unwrap()
        );
        assert_eq!(
            fallback
                .list_compiled_units_for_entries(&keys)
                .await
                .unwrap(),
            repo.list_compiled_units_for_entries(&keys).await.unwrap()
        );
        assert_eq!(
            fallback
                .list_compiled_units_by_slots(&books, &["turn_contract", "sensory_craft"], 2)
                .await
                .unwrap(),
            repo.list_compiled_units_by_slots(&books, &["turn_contract", "sensory_craft"], 2)
                .await
                .unwrap()
        );
        assert_eq!(
            fallback
                .list_compiled_triples_for_entries(&keys, 2)
                .await
                .unwrap(),
            repo.list_compiled_triples_for_entries(&keys, 2)
                .await
                .unwrap()
        );
        assert_eq!(
            fallback
                .list_compiled_triples_for_entities(&books, &["Laffey".to_string()], 2)
                .await
                .unwrap(),
            repo.list_compiled_triples_for_entities(&books, &["Laffey".to_string()], 2)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn book_propagation_triples_roundtrip_through_real_sqlite_with_valid_unit_ids() {
        assert_eq!(WORLD_IR_VERSION, 11);

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open isolated sqlite");
        let wi_repo =
            SqliteWorldInfoRepository::new(Arc::clone(&lib), Arc::default(), 4 * 1024 * 1024);
        let compiler_repo = SqliteWorldCompilerRepository::new(Arc::clone(&lib));

        let book_name = "个人素材整理集";
        // 4 sensory craft entries + 1 ambiguous declarative entry with extractable triples
        // (4 / 5 = 80% > 60%) triggers book-level sensory propagation.
        let raw_book = r#"{
            "name": "个人素材整理集",
            "entries": {
                "0": {
                    "uid": 101,
                    "key": ["光影"],
                    "comment": "光影与视觉氛围描写",
                    "content": "重点描写逆光剪影、暖色折射与暗部层次的视觉质感。"
                },
                "1": {
                    "uid": 102,
                    "key": ["气味"],
                    "comment": "空气与气味细节描写",
                    "content": "通过潮湿石阶、海盐气息与旧羊皮纸气味构建嗅觉氛围。"
                },
                "2": {
                    "uid": 103,
                    "key": ["触觉"],
                    "comment": "温度与触觉层次描写",
                    "content": "细写指尖微凉、微风拂面与布料粗糙摩擦的触觉反馈。"
                },
                "3": {
                    "uid": 104,
                    "key": ["回响"],
                    "comment": "听觉与空间回响描写",
                    "content": "通过远近脚步声、金属轻颤与雨滴落点节奏层次营造沉浸听觉。"
                },
                "4": {
                    "uid": 105,
                    "key": ["雨夜长廊", "雾港回廊"],
                    "comment": "雨夜长廊慢镜头素材",
                    "content": "阵营：白银港\n地点：雾港钟楼\n水滴顺着廊檐滑落，脚步在湿润石板上激起轻响，雾气缓缓漫过石阶。"
                }
            }
        }"#;
        wi_repo
            .write_world_info_json(book_name, raw_book.as_bytes().to_vec())
            .await
            .expect("seed world book into isolated sqlite");

        let meta = wi_repo
            .get_world_book_meta(book_name)
            .await
            .expect("query book meta")
            .expect("seeded book meta must exist");
        let entries = wi_repo
            .list_entries(book_name)
            .await
            .expect("load seeded world entries");
        assert_eq!(entries.len(), 5);

        // Sanity baseline: before book-level propagation, entry #105 compiles as DeclarativeEntity
        // with extractable triples whose unit_id is NOT `:sensory_rule`.
        let ambiguous_entry = entries
            .iter()
            .find(|e| e.uid == 105)
            .expect("ambiguous entry #105 present");
        let pre_bundle = compile_entry_locally(ambiguous_entry, 1_700_000_999_000);
        assert_eq!(
            pre_bundle.entry.role_kind,
            EntrySemanticRole::DeclarativeEntity
        );
        assert!(
            !pre_bundle.triples.is_empty(),
            "ambiguous entry #105 must produce extractable triples"
        );
        assert!(
            pre_bundle
                .units
                .iter()
                .all(|u| !u.unit_id.ends_with(":sensory_rule")),
            "pre-propagation units should not yet be :sensory_rule"
        );

        // Execute book-level statistical propagation and persist through the real SQLite publisher.
        let (bundles, manifest) =
            compile_book_locally(book_name, meta.revision, &entries, 1_700_000_999_000);
        assert_eq!(manifest.book_role, "sensory_craft_pack");

        let live_entries: Vec<(i64, String)> = entries
            .iter()
            .map(|e| (e.uid, e.content_sha256.clone()))
            .collect();
        let pruned = compiler_repo
            .publish_compiled_book_snapshot(
                book_name,
                Some(meta.revision),
                &live_entries,
                bundles,
                BookManifestUpdate::Upsert(manifest),
            )
            .await
            .expect("publish propagated book snapshot to isolated sqlite");
        assert_eq!(pruned, 0);

        // 1. Read back compiled entries and verify `ir_version == WORLD_IR_VERSION` (9) everywhere.
        let book_list = vec![book_name.to_string()];
        let stored_entries = compiler_repo
            .list_compiled_entries(&book_list)
            .await
            .expect("read back compiled entries");
        assert_eq!(stored_entries.len(), 5);
        assert!(
            stored_entries
                .iter()
                .all(|entry| entry.ir_version == WORLD_IR_VERSION),
            "all persisted entries must carry WORLD_IR_VERSION ({WORLD_IR_VERSION}): {stored_entries:?}"
        );
        let propagated_record = stored_entries
            .iter()
            .find(|e| e.uid == 105)
            .expect("persisted record #105");
        assert_eq!(
            propagated_record.role_kind,
            EntrySemanticRole::ProceduralSkill
        );

        let freshness = compiler_repo
            .check_books_ir_summary(&book_list)
            .await
            .expect("check freshness summary");
        assert_eq!(
            freshness,
            vec![BookIrFreshnessSummary {
                book_name: book_name.to_string(),
                entry_count: 5,
                min_ir_version: WORLD_IR_VERSION,
                max_ir_version: WORLD_IR_VERSION,
            }]
        );

        // 2. Read back propagated entry #105 units & triples via `list_compiled_units_for_entries`
        //    and `list_compiled_triples_for_entries` and verify strict `:sensory_rule` & zero dangling.
        let propagated_key = vec![(book_name.to_string(), 105)];
        let propagated_units = compiler_repo
            .list_compiled_units_for_entries(&propagated_key)
            .await
            .expect("read back propagated units from sqlite");
        assert!(
            !propagated_units.is_empty(),
            "propagated entry #105 must have persisted units"
        );
        assert!(
            propagated_units
                .iter()
                .all(|u| u.unit_id.ends_with(":sensory_rule") && u.facet == "sensory_rule"),
            "all propagated units must have `:sensory_rule` unit_id and facet: {propagated_units:?}"
        );
        let propagated_unit_ids: HashSet<&str> = propagated_units
            .iter()
            .map(|u| u.unit_id.as_str())
            .collect();

        let propagated_triples = compiler_repo
            .list_compiled_triples_for_entries(&propagated_key, 100)
            .await
            .expect("read back propagated triples from sqlite");
        assert!(
            !propagated_triples.is_empty(),
            "propagated entry #105 must round-trip non-empty triples through sqlite"
        );
        assert_eq!(propagated_triples.len(), pre_bundle.triples.len());
        for triple in &propagated_triples {
            assert!(
                !triple.unit_id.is_empty() && propagated_unit_ids.contains(triple.unit_id.as_str()),
                "dangling triple unit_id `{}` not in persisted units {:?}",
                triple.unit_id,
                propagated_unit_ids
            );
            assert!(
                triple.unit_id.ends_with(":sensory_rule"),
                "propagated triple must point to `:sensory_rule` unit, got `{}`",
                triple.unit_id
            );
            assert!(
                compiler_repo
                    .get_compiled_unit(&triple.unit_id)
                    .await
                    .expect("lookup triple target unit")
                    .is_some(),
                "persisted triple target `{}` must resolve via get_compiled_unit",
                triple.unit_id
            );
        }

        // 3. Also verify book-wide round-trip integrity across all 5 entries (zero dangling triples).
        let all_keys: Vec<(String, i64)> = entries
            .iter()
            .map(|e| (book_name.to_string(), e.uid))
            .collect();
        let all_units = compiler_repo
            .list_compiled_units_for_entries(&all_keys)
            .await
            .expect("read back all book units");
        let all_unit_ids: HashSet<&str> = all_units.iter().map(|u| u.unit_id.as_str()).collect();
        let all_triples = compiler_repo
            .list_compiled_triples_for_entries(&all_keys, 200)
            .await
            .expect("read back all book triples");
        assert!(!all_triples.is_empty());
        assert!(
            all_triples
                .iter()
                .all(|t| !t.unit_id.is_empty() && all_unit_ids.contains(t.unit_id.as_str())),
            "every round-tripped book triple must reference an existing persisted unit_id"
        );
    }

    #[tokio::test]
    async fn explicit_direct_lore_policy_roundtrips_through_real_sqlite() {
        assert_eq!(SCHEMA_VERSION, 16);

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open isolated sqlite");
        let wi_repo =
            SqliteWorldInfoRepository::new(Arc::clone(&lib), Arc::default(), 4 * 1024 * 1024);
        let compiler_repo = SqliteWorldCompilerRepository::new(Arc::clone(&lib));

        let book_name = "直触策略持久化书";
        // Include 3 sensory entries (out of 5 = 60%) so book-level sensory propagation is active
        // and also verified not to clobber explicit `@@policy:direct` or `@@policy:background`.
        let raw_book = r#"{
            "name": "直触策略持久化书",
            "entries": {
                "0": {
                    "uid": 201,
                    "key": ["白银灯塔"],
                    "comment": "白银灯塔档案 @@policy:direct",
                    "content": "白银灯塔矗立在北岬礁石之上，每逢大雾都会燃起淡蓝色海盐信号火引导航船。"
                },
                "1": {
                    "uid": 202,
                    "key": ["港口旧志"],
                    "comment": "港口旧志 @@policy:background",
                    "content": "旧港商道在三百年前以盐铁贸易起家，如今仍保留着古老的石砌栈桥与仓库。"
                },
                "2": {
                    "uid": 203,
                    "key": ["光影"],
                    "comment": "光影与视觉氛围描写",
                    "content": "重点刻画逆光轮廓、折射光斑与暗部层次的视觉质感。"
                },
                "3": {
                    "uid": 204,
                    "key": ["气味"],
                    "comment": "空气气味与嗅觉描写",
                    "content": "通过潮湿石阶、海盐气息与松木余烟构建嗅觉氛围。"
                },
                "4": {
                    "uid": 205,
                    "key": ["触觉"],
                    "comment": "温度与触觉细节描写",
                    "content": "细写指尖微凉、微风拂面与布料粗糙摩擦的触觉反馈。"
                }
            }
        }"#;
        wi_repo
            .write_world_info_json(book_name, raw_book.as_bytes().to_vec())
            .await
            .expect("seed world book into isolated sqlite");

        let meta = wi_repo
            .get_world_book_meta(book_name)
            .await
            .expect("query book meta")
            .expect("seeded book meta must exist");
        let entries = wi_repo
            .list_entries(book_name)
            .await
            .expect("load seeded entries");
        assert_eq!(entries.len(), 5);

        let (bundles, manifest) =
            compile_book_locally(book_name, meta.revision, &entries, 1_700_001_000_000);
        let live_entries: Vec<(i64, String)> = entries
            .iter()
            .map(|e| (e.uid, e.content_sha256.clone()))
            .collect();

        compiler_repo
            .publish_compiled_book_snapshot(
                book_name,
                Some(meta.revision),
                &live_entries,
                bundles,
                BookManifestUpdate::Upsert(manifest),
            )
            .await
            .expect("publish compiled book snapshot");

        let stored_entries = compiler_repo
            .list_compiled_entries(&[book_name.to_string()])
            .await
            .expect("list compiled entries");
        let direct_rec = stored_entries
            .iter()
            .find(|r| r.uid == 201)
            .expect("direct lore entry #201 persisted");
        let background_rec = stored_entries
            .iter()
            .find(|r| r.uid == 202)
            .expect("background lore entry #202 persisted");

        let direct_units = compiler_repo
            .list_compiled_units_for_entries(&[(book_name.to_string(), 201)])
            .await
            .expect("list direct lore units");
        let background_units = compiler_repo
            .list_compiled_units_for_entries(&[(book_name.to_string(), 202)])
            .await
            .expect("list background lore units");

        assert_eq!(direct_rec.role_kind, EntrySemanticRole::DeclarativeEntity);
        assert!(!direct_units.is_empty());
        assert!(direct_units.iter().all(|u| {
            u.unit_kind == UnitKind::EntityFacet && u.domain_slot == DIRECT_LORE_DOMAIN_SLOT
        }));
        assert_eq!(
            direct_rec.effective_execution_policy(&direct_units),
            EntryExecutionPolicy::DirectLore
        );

        assert_eq!(
            background_rec.role_kind,
            EntrySemanticRole::DeclarativeEntity
        );
        assert!(!background_units.is_empty());
        assert!(background_units.iter().all(|u| {
            u.unit_kind == UnitKind::EntityFacet && u.domain_slot != DIRECT_LORE_DOMAIN_SLOT
        }));
        assert_eq!(
            background_rec.effective_execution_policy(&background_units),
            EntryExecutionPolicy::BackgroundLore
        );
    }

    #[tokio::test]
    async fn v14_migration_cas_conflict_and_dependency_index_plan_end_to_end() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = library_db_path(temp.path());
        fs::create_dir_all(db_path.parent().expect("db parent")).expect("create db dir");

        // 1. Seed a database and rewind it to v13 (dropping v14 semantic graph tables).
        {
            let lib = SqliteLibrary::open(temp.path()).expect("init db");
            let wi_repo =
                SqliteWorldInfoRepository::new(Arc::clone(&lib), Arc::default(), 4 * 1024 * 1024);
            let raw_book = r#"{
                "name": "GraphBook",
                "entries": {
                    "0": { "uid": 1, "key": ["月蚀仪式"], "comment": "月蚀仪式", "content": "禁忌仪式的详细规程。" },
                    "1": { "uid": 2, "key": ["血石祭坛"], "comment": "血石祭坛", "content": "触碰血石祭坛会唤醒月蚀仪式。" }
                }
            }"#;
            wi_repo
                .write_world_info_json("GraphBook", raw_book.as_bytes().to_vec())
                .await
                .expect("seed GraphBook");
        }
        {
            let conn = Connection::open(&db_path).expect("reopen raw sqlite to simulate v13");
            conn.execute_batch(
                "DROP TABLE IF EXISTS world_ir_entity_aliases;
                 DROP TABLE IF EXISTS world_ir_dependencies;
                 DROP TABLE IF EXISTS world_ir_book_graph_state;
                 DROP TABLE IF EXISTS world_ir_book_scope_views;
                 INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('schema_version', '13');
                 PRAGMA user_version = 13;",
            )
            .expect("rewind db to v13");
        }

        // 2. Reopening migrates v13 -> current schema automatically.
        let lib = SqliteLibrary::open(temp.path()).expect("migrate v13 -> current schema");
        assert_eq!(SCHEMA_VERSION, 16);
        assert_eq!(
            lib.get_meta("schema_version").expect("schema_version"),
            Some(SCHEMA_VERSION.to_string())
        );

        let wi_repo =
            SqliteWorldInfoRepository::new(Arc::clone(&lib), Arc::default(), 4 * 1024 * 1024);
        let compiler_repo = SqliteWorldCompilerRepository::new(Arc::clone(&lib));
        let rev1 = wi_repo
            .get_world_book_meta("GraphBook")
            .await
            .unwrap()
            .expect("GraphBook meta")
            .revision;

        let aliases = vec![
            CompiledEntityAlias {
                book_name: "GraphBook".to_string(),
                uid: 1,
                unit_id: String::new(),
                canonical_name: "月蚀仪式".to_string(),
                alias_raw: "月蚀仪式".to_string(),
                alias_norm: "月蚀仪式".to_string(),
                alias_source: "comment".to_string(),
            },
            CompiledEntityAlias {
                book_name: "GraphBook".to_string(),
                uid: 2,
                unit_id: String::new(),
                canonical_name: "血石祭坛".to_string(),
                alias_raw: "血石祭坛".to_string(),
                alias_norm: "血石祭坛".to_string(),
                alias_source: "comment".to_string(),
            },
        ];
        let deps = vec![
            CompiledDependencyEdge {
                source_book: "GraphBook".to_string(),
                source_uid: 2,
                source_unit_id: "GraphBook#2#u00:core".to_string(),
                target_book: "GraphBook".to_string(),
                target_uid: 1,
                target_unit_id: String::new(),
                relation: DependencyRelation::Triggers,
                polarity: DependencyPolarity::Positive,
                confidence: 0.96,
                activation_confidence: 0.90,
                activation_condition: String::new(),
                resolution_source: EdgeResolutionSource::ExactAlias,
                matched_mention: "月蚀仪式".to_string(),
            },
            CompiledDependencyEdge {
                source_book: "GraphBook".to_string(),
                source_uid: 2,
                source_unit_id: "GraphBook#2#u00:core".to_string(),
                target_book: "GraphBook".to_string(),
                target_uid: 1,
                target_unit_id: String::new(),
                relation: DependencyRelation::References,
                polarity: DependencyPolarity::Positive,
                confidence: 0.75,
                activation_confidence: 0.90,
                activation_condition: String::new(),
                resolution_source: EdgeResolutionSource::FuzzyAlias,
                matched_mention: "月蚀之仪".to_string(),
            },
        ];

        // 3. Stale revision CAS check fails with DomainError::Conflict and leaves DB untouched.
        let conflict = compiler_repo
            .replace_book_semantic_graph(
                "GraphBook",
                Some(rev1 + 99),
                aliases.clone(),
                deps.clone(),
            )
            .await
            .expect_err("mismatched revision must conflict");
        assert!(matches!(conflict, DomainError::Conflict(_)));
        assert!(
            compiler_repo
                .list_compiled_entity_aliases(&["GraphBook".to_string()])
                .await
                .unwrap()
                .is_empty()
        );

        // 4. Matching revision commits atomically and round-trips via repository methods.
        compiler_repo
            .replace_book_semantic_graph("GraphBook", Some(rev1), aliases.clone(), deps.clone())
            .await
            .expect("replace semantic graph with matching revision");

        assert_eq!(
            compiler_repo
                .list_compiled_entity_aliases(&["GraphBook".to_string()])
                .await
                .unwrap(),
            aliases
        );
        assert_eq!(
            compiler_repo
                .list_compiled_dependencies(&["GraphBook".to_string()])
                .await
                .unwrap(),
            deps
        );

        let top1 = compiler_repo
            .list_compiled_dependencies_for_sources(&[("GraphBook".to_string(), 2)], 1)
            .await
            .unwrap();
        assert_eq!(top1, vec![deps[0].clone()]);

        // 5. EXPLAIN QUERY PLAN proves zero full-table scan on `world_ir_dependencies`.
        lib.with_read(|conn| {
            let mut stmt = conn
                .prepare(
                    "EXPLAIN QUERY PLAN
                     SELECT source_book, source_uid, source_unit_id, target_book, target_uid,
                            relation, confidence, resolution_source, matched_mention
                     FROM world_ir_dependencies
                     WHERE source_book = ?1 AND source_uid IN (?2)
                     ORDER BY confidence DESC, target_book ASC, target_uid ASC
                     LIMIT ?3",
                )
                .map_err(|e| map_sqlite_error("prepare explain", e))?;
            let plans: Vec<String> = stmt
                .query_map(params!["GraphBook", 2_i64, 5_i64], |r| {
                    r.get::<_, String>(3)
                })
                .map_err(|e| map_sqlite_error("query explain", e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| map_sqlite_error("read explain", e))?;
            assert!(
                plans
                    .iter()
                    .any(|detail| detail.contains("idx_world_ir_dependencies_source")),
                "expected idx_world_ir_dependencies_source in plan, got {plans:?}"
            );
            assert!(
                !plans
                    .iter()
                    .any(|detail| detail.starts_with("SCAN world_ir_dependencies")),
                "must not full-scan world_ir_dependencies, got {plans:?}"
            );
            Ok(())
        })
        .expect("verify EXPLAIN QUERY PLAN");

        // 6. Concurrent edit bumps revision -> old revision now fails with Conflict.
        let raw_v2 = r#"{
            "name": "GraphBook",
            "entries": {
                "0": { "uid": 1, "key": ["月蚀仪式"], "comment": "月蚀仪式", "content": "更新后的规程。" }
            }
        }"#;
        wi_repo
            .write_world_info_json("GraphBook", raw_v2.as_bytes().to_vec())
            .await
            .expect("bump GraphBook revision");
        let stale_err = compiler_repo
            .replace_book_semantic_graph("GraphBook", Some(rev1), Vec::new(), Vec::new())
            .await
            .expect_err("stale rev1 after update must conflict");
        assert!(matches!(stale_err, DomainError::Conflict(_)));

        // 7. `delete_book_ir` clears v14 entity aliases and dependency edges cleanly.
        compiler_repo
            .delete_book_ir("GraphBook")
            .await
            .expect("delete GraphBook IR");
        assert!(
            compiler_repo
                .list_compiled_entity_aliases(&["GraphBook".to_string()])
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            compiler_repo
                .list_compiled_dependencies(&["GraphBook".to_string()])
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn repository_book_graph_state_cas_invalidation_and_target_dependencies() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open v14 sqlite");
        let wi_repo =
            SqliteWorldInfoRepository::new(Arc::clone(&lib), Arc::default(), 4 * 1024 * 1024);
        let compiler_repo = SqliteWorldCompilerRepository::new(Arc::clone(&lib));

        for (name, uid, key, content) in [
            ("TargetBook", 1, "月蚀仪式", "禁忌仪式的核心条款。"),
            ("SourceBook", 2, "血石祭坛", "血石祭坛会触发月蚀仪式。"),
            ("UnrelatedBook", 3, "风车磨坊", "谷物加工设施。"),
        ] {
            let raw = format!(
                r#"{{"name":"{name}","entries":{{"0":{{"uid":{uid},"key":["{key}"],"comment":"{key}","content":"{content}"}}}}}}"#
            );
            wi_repo
                .write_world_info_json(name, raw.into_bytes())
                .await
                .expect("seed world book");
        }

        let target_rev = wi_repo
            .get_world_book_meta("TargetBook")
            .await
            .unwrap()
            .unwrap()
            .revision;
        let source_rev = wi_repo
            .get_world_book_meta("SourceBook")
            .await
            .unwrap()
            .unwrap()
            .revision;
        let unrelated_rev = wi_repo
            .get_world_book_meta("UnrelatedBook")
            .await
            .unwrap()
            .unwrap()
            .revision;

        let target_state = CompiledBookGraphState {
            book_name: "TargetBook".to_string(),
            book_revision: target_rev,
            graph_generation: 0,
            graph_fingerprint: "fp-target-v1".to_string(),
            scope_books: vec!["TargetBook".to_string(), "SourceBook".to_string()],
            vector_linked_model_profile: "profile-v1".to_string(),
            completed_at_ms: 1_700_000_100,
        };
        let source_state = CompiledBookGraphState {
            book_name: "SourceBook".to_string(),
            book_revision: source_rev,
            graph_generation: 0,
            graph_fingerprint: "fp-source-v1".to_string(),
            scope_books: vec!["SourceBook".to_string(), "TargetBook".to_string()],
            vector_linked_model_profile: "profile-v1".to_string(),
            completed_at_ms: 1_700_000_200,
        };
        let unrelated_state = CompiledBookGraphState {
            book_name: "UnrelatedBook".to_string(),
            book_revision: unrelated_rev,
            graph_generation: 0,
            graph_fingerprint: "fp-unrelated-v1".to_string(),
            scope_books: vec!["UnrelatedBook".to_string()],
            vector_linked_model_profile: String::new(),
            completed_at_ms: 1_700_000_300,
        };

        let inbound_edge = CompiledDependencyEdge {
            source_book: "SourceBook".to_string(),
            source_uid: 2,
            source_unit_id: "SourceBook#2#u00:core".to_string(),
            target_book: "TargetBook".to_string(),
            target_uid: 1,
            target_unit_id: String::new(),
            relation: DependencyRelation::Triggers,
            polarity: DependencyPolarity::Positive,
            confidence: 0.95,
            activation_confidence: 0.90,
            activation_condition: String::new(),
            resolution_source: EdgeResolutionSource::ExactAlias,
            matched_mention: "月蚀仪式".to_string(),
        };

        // 1. Atomic write with state round-trips cleanly with monotonic generation 1 & canonical scope.
        let target_gen1 = compiler_repo
            .replace_book_semantic_graph_with_state(
                "TargetBook",
                Some(target_rev),
                Some(0),
                Vec::new(),
                Vec::new(),
                target_state.clone(),
            )
            .await
            .expect("write TargetBook graph state");
        assert_eq!(target_gen1, 1);
        let source_gen1 = compiler_repo
            .replace_book_semantic_graph_with_state(
                "SourceBook",
                Some(source_rev),
                Some(0),
                Vec::new(),
                vec![inbound_edge.clone()],
                source_state.clone(),
            )
            .await
            .expect("write SourceBook graph state");
        assert_eq!(source_gen1, 1);
        let unrelated_gen1 = compiler_repo
            .replace_book_semantic_graph_with_state(
                "UnrelatedBook",
                Some(unrelated_rev),
                Some(0),
                Vec::new(),
                Vec::new(),
                unrelated_state.clone(),
            )
            .await
            .expect("write UnrelatedBook graph state");
        assert_eq!(unrelated_gen1, 1);

        let expected_target = CompiledBookGraphState {
            graph_generation: 1,
            scope_books: vec!["SourceBook".to_string(), "TargetBook".to_string()],
            ..target_state.clone()
        };
        let expected_source = CompiledBookGraphState {
            graph_generation: 1,
            scope_books: vec!["SourceBook".to_string(), "TargetBook".to_string()],
            ..source_state.clone()
        };
        let expected_unrelated = CompiledBookGraphState {
            graph_generation: 1,
            scope_books: vec!["UnrelatedBook".to_string()],
            ..unrelated_state.clone()
        };

        let states = compiler_repo
            .list_book_graph_states(&[
                "UnrelatedBook".to_string(),
                "TargetBook".to_string(),
                "SourceBook".to_string(),
            ])
            .await
            .expect("list book graph states");
        assert_eq!(
            states,
            vec![
                expected_source.clone(),
                expected_target.clone(),
                expected_unrelated.clone(),
            ]
        );

        // 2. Revision CAS conflict leaves prior state untouched.
        let conflict = compiler_repo
            .replace_book_semantic_graph_with_state(
                "TargetBook",
                Some(target_rev + 42),
                Some(1),
                Vec::new(),
                Vec::new(),
                CompiledBookGraphState {
                    graph_fingerprint: "fp-rejected".to_string(),
                    ..target_state.clone()
                },
            )
            .await
            .expect_err("mismatched revision must conflict");
        assert!(matches!(conflict, DomainError::Conflict(_)));
        assert_eq!(
            compiler_repo
                .list_book_graph_states(&["TargetBook".to_string()])
                .await
                .unwrap(),
            vec![expected_target.clone()]
        );

        // 3. `list_compiled_dependencies_for_targets` retrieves inbound edges via target index.
        let inbound = compiler_repo
            .list_compiled_dependencies_for_targets(&["TargetBook".to_string()])
            .await
            .expect("list inbound deps for TargetBook");
        assert_eq!(inbound, vec![inbound_edge.clone()]);

        // Verify EXPLAIN QUERY PLAN uses `idx_world_ir_dependencies_target` with zero full scan.
        lib.with_read(|conn| {
            let mut stmt = conn
                .prepare(
                    "EXPLAIN QUERY PLAN
                     SELECT source_book, source_uid, source_unit_id, target_book, target_uid,
                            relation, confidence, resolution_source, matched_mention
                     FROM world_ir_dependencies
                     WHERE target_book IN (?1)
                     ORDER BY +source_book ASC, source_uid ASC, confidence DESC, target_book ASC, target_uid ASC, id ASC",
                )
                .map_err(|e| map_sqlite_error("prepare target explain", e))?;
            let plans: Vec<String> = stmt
                .query_map(params!["TargetBook"], |r| r.get::<_, String>(3))
                .map_err(|e| map_sqlite_error("query target explain", e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| map_sqlite_error("read target explain", e))?;
            assert!(
                plans
                    .iter()
                    .any(|detail| detail.contains("idx_world_ir_dependencies_target")),
                "expected idx_world_ir_dependencies_target in plan, got {plans:?}"
            );
            assert!(
                !plans
                    .iter()
                    .any(|detail| detail.starts_with("SCAN world_ir_dependencies")),
                "must not full-scan world_ir_dependencies, got {plans:?}"
            );
            Ok(())
        })
        .expect("verify target index EXPLAIN QUERY PLAN");

        // 4. `publish_compiled_book_snapshot` monotonically invalidates TargetBook (gen 1 -> 2),
        // marking incomplete while preserving `scope_books` so co-scoped discovery still works.
        compiler_repo
            .publish_compiled_book_snapshot(
                "TargetBook",
                Some(target_rev),
                &[(1, "sha-new".to_string())],
                vec![CompiledEntryBundle {
                    entry: make_entry_record("TargetBook", 1, "sha-new"),
                    units: Vec::new(),
                    triples: Vec::new(),
                }],
                BookManifestUpdate::Keep,
            )
            .await
            .expect("publish TargetBook snapshot");
        let after_pub_target = compiler_repo
            .list_book_graph_states(&["TargetBook".to_string()])
            .await
            .unwrap();
        assert_eq!(after_pub_target.len(), 1);
        assert_eq!(after_pub_target[0].graph_generation, 2);
        assert!(!after_pub_target[0].is_complete());
        assert_eq!(
            after_pub_target[0].scope_books,
            vec!["SourceBook".to_string(), "TargetBook".to_string()]
        );
        assert_eq!(
            compiler_repo
                .list_book_graph_states(&["SourceBook".to_string()])
                .await
                .unwrap(),
            vec![expected_source]
        );

        // Co-scoped sibling discovery finds invalidated TargetBook when querying [SourceBook].
        assert_eq!(
            compiler_repo
                .list_books_with_graph_scope_referencing(&["SourceBook".to_string()])
                .await
                .unwrap(),
            vec!["TargetBook".to_string()]
        );

        // 5. Re-publish TargetBook (gen 2 -> 3), then `delete_book_ir("TargetBook")` deletes
        // TargetBook's own row AND monotonically invalidates inbound SourceBook (gen 1 -> 2) while
        // leaving UnrelatedBook intact at gen 1.
        let target_gen3 = compiler_repo
            .replace_book_semantic_graph_with_state(
                "TargetBook",
                Some(target_rev),
                Some(2),
                Vec::new(),
                Vec::new(),
                target_state,
            )
            .await
            .expect("re-publish TargetBook state from gen 2 to gen 3");
        assert_eq!(target_gen3, 3);
        compiler_repo
            .delete_book_ir("TargetBook")
            .await
            .expect("delete TargetBook IR");
        assert!(
            compiler_repo
                .list_book_graph_states(&["TargetBook".to_string()])
                .await
                .unwrap()
                .is_empty(),
            "deleting TargetBook must remove TargetBook's own graph state row"
        );
        let after_del_source = compiler_repo
            .list_book_graph_states(&["SourceBook".to_string()])
            .await
            .unwrap();
        assert_eq!(after_del_source.len(), 1);
        assert_eq!(after_del_source[0].graph_generation, 2);
        assert!(!after_del_source[0].is_complete());
        assert_eq!(
            after_del_source[0].scope_books,
            vec!["SourceBook".to_string(), "TargetBook".to_string()]
        );
        assert_eq!(
            compiler_repo
                .list_book_graph_states(&["UnrelatedBook".to_string()])
                .await
                .unwrap(),
            vec![expected_unrelated]
        );
        assert!(
            compiler_repo
                .list_compiled_dependencies_for_targets(&["TargetBook".to_string()])
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn repository_graph_generation_cas_same_revision_and_zero_edge_scope_discovery() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open v14 sqlite");
        let wi_repo =
            SqliteWorldInfoRepository::new(Arc::clone(&lib), Arc::default(), 4 * 1024 * 1024);
        let compiler_repo = SqliteWorldCompilerRepository::new(Arc::clone(&lib));

        for (name, uid, key, content) in [
            ("BookA", 1, "曙光圣殿", "圣殿的古老誓言。"),
            ("BookB", 2, "霜月骑士", "骑士团的巡逻路线。"),
        ] {
            let raw = format!(
                r#"{{"name":"{name}","entries":{{"0":{{"uid":{uid},"key":["{key}"],"comment":"{key}","content":"{content}"}}}}}}"#
            );
            wi_repo
                .write_world_info_json(name, raw.into_bytes())
                .await
                .expect("seed book");
        }

        let rev_a = wi_repo
            .get_world_book_meta("BookA")
            .await
            .unwrap()
            .unwrap()
            .revision;
        let rev_b = wi_repo
            .get_world_book_meta("BookB")
            .await
            .unwrap()
            .unwrap()
            .revision;

        let alias_gen1 = CompiledEntityAlias {
            book_name: "BookA".to_string(),
            uid: 1,
            unit_id: String::new(),
            canonical_name: "曙光圣殿".to_string(),
            alias_raw: "曙光圣殿".to_string(),
            alias_norm: "曙光圣殿".to_string(),
            alias_source: "comment".to_string(),
        };
        let alias_gen2 = CompiledEntityAlias {
            book_name: "BookA".to_string(),
            uid: 1,
            unit_id: String::new(),
            canonical_name: "曙光圣殿·新".to_string(),
            alias_raw: "曙光圣殿·新".to_string(),
            alias_norm: "曙光圣殿新".to_string(),
            alias_source: "comment".to_string(),
        };
        let edge_gen2 = CompiledDependencyEdge {
            source_book: "BookA".to_string(),
            source_uid: 1,
            source_unit_id: "BookA#1#u00:core".to_string(),
            target_book: "BookA".to_string(),
            target_uid: 9,
            target_unit_id: String::new(),
            relation: DependencyRelation::References,
            polarity: DependencyPolarity::Positive,
            confidence: 0.89,
            activation_confidence: 0.90,
            activation_condition: String::new(),
            resolution_source: EdgeResolutionSource::ExactAlias,
            matched_mention: "曙光誓言".to_string(),
        };

        // Publish gen 1 for BookA with scope [BookA, BookB] and ZERO edges to BookB.
        let gen1 = compiler_repo
            .replace_book_semantic_graph_with_state(
                "BookA",
                Some(rev_a),
                Some(0),
                vec![alias_gen1.clone()],
                Vec::new(),
                CompiledBookGraphState {
                    book_name: "BookA".to_string(),
                    book_revision: rev_a,
                    graph_generation: 0,
                    graph_fingerprint: "fp-a-1".to_string(),
                    scope_books: vec!["BookB".to_string(), "BookA".to_string()],
                    vector_linked_model_profile: String::new(),
                    completed_at_ms: 1_700_000_001,
                },
            )
            .await
            .expect("publish BookA gen 1");
        assert_eq!(gen1, 1);

        // Publish gen 1 for BookB (only scoped to itself, zero edges).
        let gen_b1 = compiler_repo
            .replace_book_semantic_graph_with_state(
                "BookB",
                Some(rev_b),
                Some(0),
                Vec::new(),
                Vec::new(),
                CompiledBookGraphState {
                    book_name: "BookB".to_string(),
                    book_revision: rev_b,
                    graph_generation: 0,
                    graph_fingerprint: "fp-b-1".to_string(),
                    scope_books: vec!["BookB".to_string()],
                    vector_linked_model_profile: String::new(),
                    completed_at_ms: 1_700_000_002,
                },
            )
            .await
            .expect("publish BookB gen 1");
        assert_eq!(gen_b1, 1);

        // Querying co-scoped siblings referencing [BookB] returns [BookA] despite 0 edges.
        assert_eq!(
            compiler_repo
                .list_books_with_graph_scope_referencing(&["BookB".to_string()])
                .await
                .unwrap(),
            vec!["BookA".to_string()]
        );

        // Publish gen 2 at the EXACT SAME `book_revision` (`rev_a`).
        let gen2 = compiler_repo
            .replace_book_semantic_graph_with_state(
                "BookA",
                Some(rev_a),
                Some(1),
                vec![alias_gen2.clone()],
                vec![edge_gen2.clone()],
                CompiledBookGraphState {
                    book_name: "BookA".to_string(),
                    book_revision: rev_a,
                    graph_generation: 0,
                    graph_fingerprint: "fp-a-2".to_string(),
                    scope_books: vec!["BookA".to_string(), "BookB".to_string()],
                    vector_linked_model_profile: "bge-m3".to_string(),
                    completed_at_ms: 1_700_000_003,
                },
            )
            .await
            .expect("publish BookA gen 2 at same book_revision");
        assert_eq!(gen2, 2);

        // Stale writer with `expected_graph_generation = Some(1)` at the EXACT SAME `book_revision`
        // MUST fail with Conflict and keep gen 2's aliases, edges, and fingerprint 100% intact.
        let conflict = compiler_repo
            .replace_book_semantic_graph_with_state(
                "BookA",
                Some(rev_a),
                Some(1),
                vec![alias_gen1],
                Vec::new(),
                CompiledBookGraphState {
                    book_name: "BookA".to_string(),
                    book_revision: rev_a,
                    graph_generation: 0,
                    graph_fingerprint: "fp-stale-gen1".to_string(),
                    scope_books: vec!["BookA".to_string()],
                    vector_linked_model_profile: String::new(),
                    completed_at_ms: 1_700_000_999,
                },
            )
            .await
            .expect_err("stale expected_graph_generation=Some(1) must conflict");
        assert!(matches!(conflict, DomainError::Conflict(_)));

        assert_eq!(
            compiler_repo
                .list_compiled_entity_aliases(&["BookA".to_string()])
                .await
                .unwrap(),
            vec![alias_gen2]
        );
        assert_eq!(
            compiler_repo
                .list_compiled_dependencies(&["BookA".to_string()])
                .await
                .unwrap(),
            vec![edge_gen2]
        );
        let stored_a = compiler_repo
            .list_book_graph_states(&["BookA".to_string()])
            .await
            .unwrap();
        assert_eq!(stored_a.len(), 1);
        assert_eq!(stored_a[0].graph_generation, 2);
        assert_eq!(stored_a[0].graph_fingerprint, "fp-a-2");
        assert_eq!(
            stored_a[0].scope_books,
            vec!["BookA".to_string(), "BookB".to_string()]
        );
        assert!(stored_a[0].is_complete());
    }

    #[tokio::test]
    async fn repository_v15_multi_scope_caching_lru_cas_invalidation_and_unit_filtered_sources() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open v15 sqlite");
        let wi_repo =
            SqliteWorldInfoRepository::new(Arc::clone(&lib), Arc::default(), 4 * 1024 * 1024);
        let compiler_repo = SqliteWorldCompilerRepository::new(Arc::clone(&lib));

        for (name, uid, key, content) in [
            ("CoreLore", 1, "以太核心", "以太核心的规则条目。"),
            ("Arknights", 10, "罗德岛", "罗德岛制药公司设定。"),
            ("Genshin", 20, "神之眼", "提瓦特元素神之眼设定。"),
        ] {
            let raw = format!(
                r#"{{"name":"{name}","entries":{{"0":{{"uid":{uid},"key":["{key}"],"comment":"{key}","content":"{content}"}}}}}}"#
            );
            wi_repo
                .write_world_info_json(name, raw.into_bytes())
                .await
                .expect("seed world book");
        }

        let rev_core = wi_repo
            .get_world_book_meta("CoreLore")
            .await
            .unwrap()
            .unwrap()
            .revision;

        let scope_ark = vec!["Arknights".to_string(), "CoreLore".to_string()];
        let h_ark = compute_scope_hash(&scope_ark);
        let scope_gen = vec!["CoreLore".to_string(), "Genshin".to_string()];
        let h_gen = compute_scope_hash(&scope_gen);

        let unit_aliases = vec![
            CompiledEntityAlias {
                book_name: "CoreLore".to_string(),
                uid: 1,
                unit_id: "CoreLore#1#u00:core".to_string(),
                canonical_name: "以太核心".to_string(),
                alias_raw: "以太核心".to_string(),
                alias_norm: "以太核心".to_string(),
                alias_source: "unit_title".to_string(),
            },
            CompiledEntityAlias {
                book_name: "CoreLore".to_string(),
                uid: 1,
                unit_id: "CoreLore#1#u01:overload".to_string(),
                canonical_name: "以太核心".to_string(),
                alias_raw: "以太核心".to_string(),
                alias_norm: "以太核心".to_string(),
                alias_source: "unit_title".to_string(),
            },
        ];

        let mut intra_edges = vec![CompiledDependencyEdge {
            source_book: "CoreLore".to_string(),
            source_uid: 1,
            source_unit_id: "CoreLore#1#u00:core".to_string(),
            target_book: "CoreLore".to_string(),
            target_uid: 2,
            target_unit_id: "CoreLore#2#u00:rule".to_string(),
            relation: DependencyRelation::Requires,
            polarity: DependencyPolarity::Positive,
            confidence: 0.85,
            activation_confidence: 0.93,
            activation_condition: "核心启动时".to_string(),
            resolution_source: EdgeResolutionSource::ExactAlias,
            matched_mention: "稳态法则".to_string(),
        }];
        for i in 0..20_i64 {
            intra_edges.push(CompiledDependencyEdge {
                source_book: "CoreLore".to_string(),
                source_uid: 1,
                source_unit_id: "CoreLore#1#u14:unadmitted".to_string(),
                target_book: "CoreLore".to_string(),
                target_uid: 300 + i,
                target_unit_id: format!("CoreLore#{}#u00", 300 + i),
                relation: DependencyRelation::References,
                polarity: DependencyPolarity::Positive,
                confidence: 0.99,
                activation_confidence: 0.99,
                activation_condition: String::new(),
                resolution_source: EdgeResolutionSource::ExactAlias,
                matched_mention: format!("noise-{i}"),
            });
        }

        let ark_cross = vec![CompiledDependencyEdge {
            source_book: "CoreLore".to_string(),
            source_uid: 1,
            source_unit_id: "CoreLore#1#u00:core".to_string(),
            target_book: "Arknights".to_string(),
            target_uid: 10,
            target_unit_id: "Arknights#10#u00:rhodes".to_string(),
            relation: DependencyRelation::Triggers,
            polarity: DependencyPolarity::Negated,
            confidence: 0.91,
            activation_confidence: 0.15,
            activation_condition: "非战斗场景不触发".to_string(),
            resolution_source: EdgeResolutionSource::ExactAlias,
            matched_mention: "罗德岛".to_string(),
        }];
        let gen_cross = vec![CompiledDependencyEdge {
            source_book: "CoreLore".to_string(),
            source_uid: 1,
            source_unit_id: "CoreLore#1#u00:core".to_string(),
            target_book: "Genshin".to_string(),
            target_uid: 20,
            target_unit_id: "Genshin#20#u00:vision".to_string(),
            relation: DependencyRelation::References,
            polarity: DependencyPolarity::Uncertain,
            confidence: 0.87,
            activation_confidence: 0.50,
            activation_condition: "疑似神之眼".to_string(),
            resolution_source: EdgeResolutionSource::SemanticVector,
            matched_mention: "神之眼".to_string(),
        }];

        let base_ms = now_epoch_ms() + 100_000;
        let view_ark = CompiledBookScopeView {
            book_name: "CoreLore".to_string(),
            scope_hash: h_ark.clone(),
            book_revision: rev_core,
            graph_generation: 0,
            graph_fingerprint: "fp-ark".to_string(),
            scope_books: scope_ark.clone(),
            vector_linked_model_profile: "bge-m3".to_string(),
            completed_at_ms: base_ms,
            last_used_at_ms: base_ms + 1_000,
        };
        let view_gen = CompiledBookScopeView {
            book_name: "CoreLore".to_string(),
            scope_hash: h_gen.clone(),
            book_revision: rev_core,
            graph_generation: 0,
            graph_fingerprint: "fp-gen".to_string(),
            scope_books: scope_gen.clone(),
            vector_linked_model_profile: "bge-m3".to_string(),
            completed_at_ms: base_ms + 500,
            last_used_at_ms: base_ms + 2_000,
        };
        let gs_ark = CompiledBookGraphState {
            book_name: "CoreLore".to_string(),
            book_revision: rev_core,
            graph_generation: 0,
            graph_fingerprint: "fp-ark".to_string(),
            scope_books: scope_ark.clone(),
            vector_linked_model_profile: "bge-m3".to_string(),
            completed_at_ms: base_ms,
        };

        // 1. Publish Arknights and Genshin scopes side-by-side through trait methods.
        let ark_g1 = compiler_repo
            .replace_book_scoped_semantic_graph(
                "CoreLore",
                &ScopedSemanticGraphCas {
                    expected_book_revision: Some(rev_core),
                    expected_scope_generation: Some(0),
                    expected_book_graph_generation: Some(0),
                    ..Default::default()
                },
                Some(unit_aliases.clone()),
                Some(intra_edges.clone()),
                ark_cross.clone(),
                view_ark.clone(),
                Some(gs_ark),
            )
            .await
            .expect("publish Arknights scoped graph");
        assert_eq!(ark_g1, 1);

        let gen_g1 = compiler_repo
            .replace_book_scoped_semantic_graph(
                "CoreLore",
                &ScopedSemanticGraphCas {
                    expected_book_revision: Some(rev_core),
                    expected_scope_generation: Some(0),
                    ..Default::default()
                },
                None,
                None,
                gen_cross.clone(),
                view_gen.clone(),
                None,
            )
            .await
            .expect("publish Genshin scoped graph");
        assert_eq!(gen_g1, 2);

        // Aliases round-trip with distinct unit_ids under the same (book, uid, alias_norm).
        assert_eq!(
            compiler_repo
                .list_compiled_entity_aliases(&["CoreLore".to_string()])
                .await
                .unwrap(),
            unit_aliases
        );

        // 2. Unit-filtered SQL query BEFORE LIMIT: 20 edges on u14 @ 0.99 must NOT starve u00 @ 0.85!
        let filtered_ark = compiler_repo
            .list_compiled_dependencies_for_sources_in_scope(
                &[("CoreLore".to_string(), 1)],
                Some(&[("CoreLore".to_string(), 1, "CoreLore#1#u00:core".to_string())]),
                &h_ark,
                5,
            )
            .await
            .unwrap();
        assert_eq!(
            filtered_ark,
            vec![ark_cross[0].clone(), intra_edges[0].clone()]
        );

        let filtered_gen = compiler_repo
            .list_compiled_dependencies_for_sources_in_scope(
                &[("CoreLore".to_string(), 1)],
                Some(&[("CoreLore".to_string(), 1, "CoreLore#1#u00:core".to_string())]),
                &h_gen,
                5,
            )
            .await
            .unwrap();
        assert_eq!(
            filtered_gen,
            vec![gen_cross[0].clone(), intra_edges[0].clone()]
        );

        // Active-scope `list_compiled_dependencies` sees Arknights and NOT Genshin.
        let active_deps = compiler_repo
            .list_compiled_dependencies(&["CoreLore".to_string()])
            .await
            .unwrap();
        assert!(active_deps.contains(&ark_cross[0]));
        assert!(!active_deps.contains(&gen_cross[0]));

        // 3. Stale scope CAS fails with Conflict without mutating Genshin scope.
        let cas_err = compiler_repo
            .replace_book_scoped_semantic_graph(
                "CoreLore",
                &ScopedSemanticGraphCas {
                    expected_book_revision: Some(rev_core),
                    expected_scope_generation: Some(0),
                    ..Default::default()
                },
                None,
                None,
                Vec::new(),
                CompiledBookScopeView {
                    graph_fingerprint: "fp-should-not-write".to_string(),
                    ..view_gen.clone()
                },
                None,
            )
            .await
            .expect_err("stale scope generation must conflict");
        assert!(matches!(cas_err, DomainError::Conflict(_)));

        // 4. Selective invalidation via `invalidate_book_scope_views_referencing` invalidates ONLY Genshin.
        let ref_views = compiler_repo
            .list_all_book_scope_views_referencing(&["Genshin".to_string()])
            .await
            .unwrap();
        assert_eq!(ref_views.len(), 1);
        assert_eq!(ref_views[0].scope_hash, h_gen);

        let inv_count = compiler_repo
            .invalidate_book_scope_views_referencing(&["Genshin".to_string()])
            .await
            .unwrap();
        assert_eq!(inv_count, 1);

        let gen_views = compiler_repo
            .list_book_scope_views(&["CoreLore".to_string()], &h_gen)
            .await
            .unwrap();
        assert_eq!(gen_views[0].graph_generation, 3);
        assert!(!gen_views[0].is_complete());
        let ark_views = compiler_repo
            .list_book_scope_views(&["CoreLore".to_string()], &h_ark)
            .await
            .unwrap();
        assert_eq!(ark_views[0].graph_generation, 1);
        assert!(ark_views[0].is_complete());

        // 5. Touch Arknights, then add 7 more scopes -> 9th scope evicts untouched Genshin, keeping Arknights & intra!
        compiler_repo
            .touch_book_scope_views(&["CoreLore".to_string()], &h_ark, base_ms + 80_000)
            .await
            .unwrap();
        for idx in 3..=(MAX_CACHED_SCOPE_VIEWS_PER_BOOK + 1) {
            let sibling = format!("SideBook{idx}");
            let s_books = vec!["CoreLore".to_string(), sibling.clone()];
            let s_hash = compute_scope_hash(&s_books);
            let s_view = CompiledBookScopeView {
                book_name: "CoreLore".to_string(),
                scope_hash: s_hash,
                book_revision: rev_core,
                graph_generation: 0,
                graph_fingerprint: format!("fp-side-{idx}"),
                scope_books: s_books,
                vector_linked_model_profile: String::new(),
                completed_at_ms: base_ms + (idx as i64) * 1_000,
                last_used_at_ms: base_ms + (idx as i64) * 1_000,
            };
            compiler_repo
                .replace_book_scoped_semantic_graph(
                    "CoreLore",
                    &ScopedSemanticGraphCas {
                        expected_book_revision: Some(rev_core),
                        expected_scope_generation: Some(0),
                        ..Default::default()
                    },
                    None,
                    None,
                    Vec::new(),
                    s_view,
                    None,
                )
                .await
                .expect("publish side scope");
        }

        assert!(
            compiler_repo
                .list_book_scope_views(&["CoreLore".to_string()], &h_gen)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            compiler_repo
                .list_book_scope_views(&["CoreLore".to_string()], &h_ark)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(
            compiler_repo
                .list_compiled_dependencies_in_scope(&["CoreLore".to_string()], &h_ark)
                .await
                .unwrap()
                .contains(&intra_edges[0])
        );
        assert!(
            !compiler_repo
                .list_compiled_dependencies_in_scope(&["CoreLore".to_string()], &h_gen)
                .await
                .unwrap()
                .contains(&gen_cross[0])
        );
    }

    #[tokio::test]
    async fn codex_r1_repository_transactional_cas_and_monotonic_scope_generation_e2e() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("init v15 db");
        let wi_repo =
            SqliteWorldInfoRepository::new(Arc::clone(&lib), Arc::default(), 4 * 1024 * 1024);
        let compiler_repo = SqliteWorldCompilerRepository::new(Arc::clone(&lib));

        for name in ["BookA", "BookB", "BookC"] {
            let raw = format!(r#"{{"name":"{name}","entries":{{}}}}"#);
            wi_repo
                .write_world_info_json(name, raw.into_bytes())
                .await
                .expect("seed world book");
        }
        let rev_a = wi_repo
            .get_world_book_meta("BookA")
            .await
            .unwrap()
            .unwrap()
            .revision;
        let rev_b_v1 = wi_repo
            .get_world_book_meta("BookB")
            .await
            .unwrap()
            .unwrap()
            .revision;
        // Bump BookB revision before BookA publishes gen=0 scope [A, B].
        wi_repo
            .write_world_info_json("BookB", br#"{"name":"BookB","entries":{}}"#.to_vec())
            .await
            .expect("bump BookB revision");
        let rev_b_v2 = wi_repo
            .get_world_book_meta("BookB")
            .await
            .unwrap()
            .unwrap()
            .revision;
        assert_ne!(rev_b_v1, rev_b_v2);

        let scope_ab = vec!["BookA".to_string(), "BookB".to_string()];
        let scope_abc = vec![
            "BookA".to_string(),
            "BookB".to_string(),
            "BookC".to_string(),
        ];
        let h_ab = compute_scope_hash(&scope_ab);
        let h_abc = compute_scope_hash(&scope_abc);
        let base_ms = now_epoch_ms() + 100_000;

        let view_ab = CompiledBookScopeView {
            book_name: "BookA".to_string(),
            scope_hash: h_ab.clone(),
            book_revision: rev_a,
            graph_generation: 0,
            graph_fingerprint: "fp-ab".to_string(),
            scope_books: scope_ab.clone(),
            vector_linked_model_profile: String::new(),
            completed_at_ms: base_ms,
            last_used_at_ms: base_ms + 1_000,
        };
        let gs_ab = CompiledBookGraphState {
            book_name: "BookA".to_string(),
            book_revision: rev_a,
            graph_generation: 0,
            graph_fingerprint: "fp-ab".to_string(),
            scope_books: scope_ab.clone(),
            vector_linked_model_profile: String::new(),
            completed_at_ms: base_ms,
        };

        // R1 via trait: stale sibling BookB revision fails atomically.
        let r1_err = compiler_repo
            .replace_book_scoped_semantic_graph(
                "BookA",
                &ScopedSemanticGraphCas {
                    expected_book_revision: Some(rev_a),
                    expected_scope_generation: Some(0),
                    expected_book_graph_generation: Some(0),
                    expected_sibling_revisions: vec![("BookB".to_string(), Some(rev_b_v1))],
                    ..Default::default()
                },
                None,
                None,
                Vec::new(),
                view_ab.clone(),
                Some(gs_ab.clone()),
            )
            .await
            .expect_err("stale sibling revision must conflict");
        assert!(matches!(r1_err, DomainError::Conflict(_)));
        assert!(
            compiler_repo
                .list_book_scope_views(&["BookA".to_string()], &h_ab)
                .await
                .unwrap()
                .is_empty()
        );

        // Publish [A, B, C] as active scope, then contract to [A, B].
        let view_abc = CompiledBookScopeView {
            book_name: "BookA".to_string(),
            scope_hash: h_abc.clone(),
            book_revision: rev_a,
            graph_generation: 0,
            graph_fingerprint: "fp-abc".to_string(),
            scope_books: scope_abc.clone(),
            vector_linked_model_profile: String::new(),
            completed_at_ms: base_ms,
            last_used_at_ms: base_ms + 500,
        };
        let gs_abc = CompiledBookGraphState {
            book_name: "BookA".to_string(),
            book_revision: rev_a,
            graph_generation: 0,
            graph_fingerprint: "fp-abc".to_string(),
            scope_books: scope_abc.clone(),
            vector_linked_model_profile: String::new(),
            completed_at_ms: base_ms,
        };
        let gen_abc_1 = compiler_repo
            .replace_book_scoped_semantic_graph(
                "BookA",
                &ScopedSemanticGraphCas {
                    expected_book_revision: Some(rev_a),
                    expected_scope_generation: Some(0),
                    expected_book_graph_generation: Some(0),
                    expected_sibling_revisions: vec![("BookB".to_string(), Some(rev_b_v2))],
                    ..Default::default()
                },
                None,
                None,
                Vec::new(),
                view_abc.clone(),
                Some(gs_abc.clone()),
            )
            .await
            .expect("publish active [A, B, C]");
        assert_eq!(gen_abc_1, 1);

        let gen_ab = compiler_repo
            .replace_book_scoped_semantic_graph(
                "BookA",
                &ScopedSemanticGraphCas {
                    expected_book_revision: Some(rev_a),
                    expected_scope_generation: Some(0),
                    expected_book_graph_generation: Some(1),
                    expected_active_scope_books: Some(scope_abc.clone()),
                    expected_sibling_revisions: vec![("BookB".to_string(), Some(rev_b_v2))],
                },
                None,
                None,
                Vec::new(),
                view_ab,
                Some(gs_ab),
            )
            .await
            .expect("contract active scope to [A, B]");
        assert_eq!(gen_ab, 2);

        // R2 via trait: stale [A, B, C] active pointer update rejected.
        let r2_err = compiler_repo
            .replace_book_scoped_semantic_graph(
                "BookA",
                &ScopedSemanticGraphCas {
                    expected_book_revision: Some(rev_a),
                    expected_scope_generation: Some(gen_abc_1),
                    expected_book_graph_generation: Some(2),
                    expected_active_scope_books: Some(scope_abc.clone()),
                    ..Default::default()
                },
                None,
                None,
                Vec::new(),
                view_abc.clone(),
                Some(gs_abc),
            )
            .await
            .expect_err("stale active scope pointer must conflict");
        assert!(matches!(r2_err, DomainError::Conflict(_)));

        // R4 via trait: evict [A, B, C] via 8 newer scopes, recreate it, assert gen > 10 & stale gen=1 rejected.
        for idx in 1..=MAX_CACHED_SCOPE_VIEWS_PER_BOOK {
            let s_books = vec!["BookA".to_string(), format!("Extra{idx}")];
            let s_view = CompiledBookScopeView {
                book_name: "BookA".to_string(),
                scope_hash: compute_scope_hash(&s_books),
                book_revision: rev_a,
                graph_generation: 0,
                graph_fingerprint: format!("fp-e-{idx}"),
                scope_books: s_books,
                vector_linked_model_profile: String::new(),
                completed_at_ms: base_ms + (idx as i64 + 2) * 1_000,
                last_used_at_ms: base_ms + (idx as i64 + 2) * 1_000,
            };
            compiler_repo
                .replace_book_scoped_semantic_graph(
                    "BookA",
                    &ScopedSemanticGraphCas {
                        expected_book_revision: Some(rev_a),
                        expected_scope_generation: Some(0),
                        ..Default::default()
                    },
                    None,
                    None,
                    Vec::new(),
                    s_view,
                    None,
                )
                .await
                .expect("publish extra scope");
        }
        assert!(
            compiler_repo
                .list_book_scope_views(&["BookA".to_string()], &h_abc)
                .await
                .unwrap()
                .is_empty()
        );
        let recreated_gen = compiler_repo
            .replace_book_scoped_semantic_graph(
                "BookA",
                &ScopedSemanticGraphCas {
                    expected_book_revision: Some(rev_a),
                    expected_scope_generation: Some(0),
                    ..Default::default()
                },
                None,
                None,
                Vec::new(),
                CompiledBookScopeView {
                    graph_fingerprint: "fp-abc-recreated".to_string(),
                    last_used_at_ms: base_ms + 50_000,
                    ..view_abc.clone()
                },
                None,
            )
            .await
            .expect("recreate evicted [A, B, C]");
        assert!(recreated_gen >= 11 && recreated_gen > gen_abc_1);

        let aba_err = compiler_repo
            .replace_book_scoped_semantic_graph(
                "BookA",
                &ScopedSemanticGraphCas {
                    expected_book_revision: Some(rev_a),
                    expected_scope_generation: Some(gen_abc_1),
                    ..Default::default()
                },
                None,
                None,
                Vec::new(),
                CompiledBookScopeView {
                    graph_fingerprint: "fp-abc-aba".to_string(),
                    ..view_abc
                },
                None,
            )
            .await
            .expect_err("stale pre-eviction generation must conflict");
        assert!(matches!(aba_err, DomainError::Conflict(_)));
    }

    #[tokio::test]
    async fn search_source_units_fts_trait_returns_augmented_static_clones_without_mutating_db() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite library");
        let wi_repo =
            SqliteWorldInfoRepository::new(Arc::clone(&lib), Arc::default(), 4 * 1024 * 1024);
        let compiler_repo = SqliteWorldCompilerRepository::new(Arc::clone(&lib));

        let original_content = format!(
            "{}在青石渡口旧画中，旅人以赤铜风铃破除幻阵。{}",
            "前情记述：山谷风雪连绵。".repeat(8),
            "后记：卷宗已封存归档。".repeat(8)
        );
        let raw_book = serde_json::json!({
            "name": "SourceFtsBook",
            "entries": {
                "0": {
                    "uid": 185,
                    "key": ["青石渡口"],
                    "comment": "渡口卷宗",
                    "content": original_content
                }
            }
        });
        wi_repo
            .write_world_info_json(
                "SourceFtsBook",
                serde_json::to_vec(&raw_book).expect("serialize world book"),
            )
            .await
            .expect("seed world book");

        let entry = wi_repo
            .get_entry("SourceFtsBook", 185)
            .await
            .expect("get entry")
            .expect("entry 185 exists");
        let mut unit = make_unit(
            "SourceFtsBook",
            185,
            &entry.content_sha256,
            "u00:archive",
            "渡口卷宗",
            "山谷风雪事件摘要。",
            "",
            &[],
        );
        unit.byte_start = 0;
        unit.byte_end = entry.content.len();

        compiler_repo
            .upsert_compiled_entry_bundle(CompiledEntryBundle {
                entry: make_entry_record("SourceFtsBook", 185, &entry.content_sha256),
                units: vec![unit.clone()],
                triples: Vec::new(),
            })
            .await
            .expect("upsert compiled bundle");

        let hits = compiler_repo
            .search_source_units_fts(&["青石渡口".to_string()], &["SourceFtsBook".to_string()], 5)
            .await
            .expect("search_source_units_fts");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].unit.unit_id, unit.unit_id);
        assert_eq!(hits[0].unit.byte_start, unit.byte_start);
        assert_eq!(hits[0].unit.byte_end, unit.byte_end);
        assert!(hits[0].rank > 0.0 && hits[0].rank <= 1.0);
        assert!(hits[0].unit.compact_text.starts_with("[原文摘录] "));
        assert!(hits[0].unit.compact_text.contains("青石渡口"));
        assert!(hits[0].unit.compact_text.contains("赤铜风铃"));
        assert!(hits[0].unit.compact_text.ends_with("山谷风雪事件摘要。"));

        // Verify read-only immutability of both compiled unit and original book entry.
        let persisted_unit = compiler_repo
            .get_compiled_unit(&unit.unit_id)
            .await
            .expect("read persisted unit")
            .expect("persisted unit exists");
        assert_eq!(persisted_unit.compact_text, "山谷风雪事件摘要。");
        let persisted_entry = wi_repo
            .get_entry("SourceFtsBook", 185)
            .await
            .expect("read persisted entry")
            .expect("persisted entry exists");
        assert_eq!(persisted_entry.content, entry.content);
    }
}
