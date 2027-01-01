use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use serde_json::Value;

use super::*;
use crate::services::world_compiler_service::planner::signals::build_query_signals;
use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
use tt_domain::models::secret::Secrets;
use tt_domain::models::world_info::WorldEntry;
use tt_domain::models::world_info::compiler::CompilerSourceMode;
use tt_ports::repositories::secret_repository::SecretRepository;
use tt_ports::repositories::vector_repository::{
    LocalEmbeddingRepository, LocalEmbeddingRequest, RemoteEmbeddingBatch, RemoteEmbeddingCatalog,
    RemoteEmbeddingRepository, RemoteEmbeddingRequest, VectorMatch, VectorMetadata, VectorRecord,
    VectorScope,
};

struct StubRemoteEmbed;
#[async_trait]
impl RemoteEmbeddingRepository for StubRemoteEmbed {
    async fn embed(
        &self,
        _req: RemoteEmbeddingRequest,
    ) -> Result<RemoteEmbeddingBatch, DomainError> {
        Err(DomainError::InternalError("unused".into()))
    }
    async fn list_models(
        &self,
        _catalog: RemoteEmbeddingCatalog,
    ) -> Result<Vec<Value>, DomainError> {
        Ok(Vec::new())
    }
}

struct StubSecrets;
#[async_trait]
impl SecretRepository for StubSecrets {
    async fn save(&self, _secrets: &Secrets) -> Result<(), DomainError> {
        Ok(())
    }
    async fn load(&self) -> Result<Secrets, DomainError> {
        Ok(Secrets::default())
    }
    async fn write_secret(
        &self,
        _key: &str,
        _value: &str,
        _label: &str,
    ) -> Result<String, DomainError> {
        Ok(String::new())
    }
    async fn read_secret(
        &self,
        _key: &str,
        _id: Option<&str>,
    ) -> Result<Option<String>, DomainError> {
        Ok(None)
    }
    async fn delete_secret(&self, _key: &str, _id: Option<&str>) -> Result<(), DomainError> {
        Ok(())
    }
    async fn rotate_secret(&self, _key: &str, _id: &str) -> Result<(), DomainError> {
        Ok(())
    }
    async fn rename_secret(&self, _key: &str, _id: &str, _label: &str) -> Result<(), DomainError> {
        Ok(())
    }
}

struct MockLocalEmbed {
    calls: Arc<AtomicUsize>,
    fail: bool,
}

#[async_trait]
impl LocalEmbeddingRepository for MockLocalEmbed {
    async fn embed(&self, req: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            return Err(DomainError::InternalError("local model unavailable".into()));
        }
        Ok(req.texts.iter().map(|_| vec![1.0_f32, 0.0_f32]).collect())
    }
}

struct MockVectorRepo {
    indexed_hashes: HashMap<String, Vec<i64>>,
    matches_by_collection: HashMap<String, Vec<VectorMatch>>,
}

#[async_trait]
impl VectorRepository for MockVectorRepo {
    async fn list_hashes(&self, scope: &VectorScope) -> Result<Vec<i64>, DomainError> {
        Ok(self
            .indexed_hashes
            .get(&scope.collection_id)
            .cloned()
            .unwrap_or_default())
    }
    async fn upsert(
        &self,
        _scope: &VectorScope,
        _records: Vec<VectorRecord>,
    ) -> Result<(), DomainError> {
        Ok(())
    }
    async fn delete_hashes(
        &self,
        _scope: &VectorScope,
        _hashes: &[i64],
    ) -> Result<(), DomainError> {
        Ok(())
    }
    async fn query(
        &self,
        scope: &VectorScope,
        _embedding: Vec<f32>,
        limit: usize,
    ) -> Result<Vec<VectorMatch>, DomainError> {
        Ok(self
            .matches_by_collection
            .get(&scope.collection_id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .take(limit)
            .collect())
    }
    async fn purge_collection(&self, _collection_id: &str) -> Result<(), DomainError> {
        Ok(())
    }
    async fn purge_all(&self) -> Result<(), DomainError> {
        Ok(())
    }
}

struct StubCompilerRepo {
    units: Vec<CompiledUnit>,
}

#[async_trait]
impl WorldCompilerRepository for StubCompilerRepo {
    async fn list_compiled_entries(
        &self,
        _book_names: &[String],
    ) -> Result<Vec<CompiledEntryRecord>, DomainError> {
        Ok(Vec::new())
    }
    async fn list_compiled_units(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledUnit>, DomainError> {
        let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
        Ok(self
            .units
            .iter()
            .filter(|u| allowed.contains(u.book_name.as_str()))
            .cloned()
            .collect())
    }
    async fn get_compiled_unit(&self, unit_id: &str) -> Result<Option<CompiledUnit>, DomainError> {
        Ok(self.units.iter().find(|u| u.unit_id == unit_id).cloned())
    }
    async fn list_compiled_triples(
        &self,
        _book_names: &[String],
    ) -> Result<Vec<CompiledTriple>, DomainError> {
        Ok(Vec::new())
    }
    async fn list_book_manifests(
        &self,
        _book_names: &[String],
    ) -> Result<Vec<CompiledBookManifest>, DomainError> {
        Ok(Vec::new())
    }
    async fn upsert_compiled_entry_bundle(
        &self,
        _bundle: tt_domain::models::world_info::compiler::CompiledEntryBundle,
    ) -> Result<(), DomainError> {
        Ok(())
    }
    async fn upsert_compiled_book_bundles(
        &self,
        _bundles: Vec<tt_domain::models::world_info::compiler::CompiledEntryBundle>,
        _manifest: Option<CompiledBookManifest>,
    ) -> Result<(), DomainError> {
        Ok(())
    }
    async fn prune_stale_book_ir(
        &self,
        _book_name: &str,
        _live_entries: &[(i64, String)],
    ) -> Result<usize, DomainError> {
        Ok(0)
    }
    async fn publish_compiled_book_snapshot(
        &self,
        _book_name: &str,
        _expected_book_revision: Option<i64>,
        _live_entries: &[(i64, String)],
        _bundles: Vec<tt_domain::models::world_info::compiler::CompiledEntryBundle>,
        _manifest: tt_ports::repositories::world_compiler_repository::BookManifestUpdate,
    ) -> Result<usize, DomainError> {
        Ok(0)
    }
    async fn delete_book_ir(&self, _book_name: &str) -> Result<(), DomainError> {
        Ok(())
    }
    async fn search_units_fts(
        &self,
        _query: &str,
        _book_names: &[String],
        _limit: usize,
    ) -> Result<
        Vec<tt_ports::repositories::world_compiler_repository::CompiledUnitFtsHit>,
        DomainError,
    > {
        Ok(Vec::new())
    }
}

fn make_header(book: &str, uid: i64, constant: bool) -> WorldEntryHeader {
    let mut entry = WorldEntry::new_default(book, uid, 0);
    entry.constant = constant;
    WorldEntryHeader::from_entry(&entry)
}

#[test]
fn native_header_gates_align_constant_delay_and_green_light_probability() {
    let mut blue_delayed = make_header("RuleBook", 1, true);
    blue_delayed.delay = Some(10);

    let mut green_delayed = make_header("RuleBook", 2, false);
    green_delayed.delay = Some(10);

    let mut green_zero_prob = make_header("RuleBook", 3, false);
    green_zero_prob.use_probability = true;
    green_zero_prob.probability = 0;

    let mut blue_zero_prob = make_header("RuleBook", 4, true);
    blue_zero_prob.use_probability = true;
    blue_zero_prob.probability = 0;

    let mut green_forced_zero_prob = make_header("RuleBook", 5, false);
    green_forced_zero_prob.use_probability = true;
    green_forced_zero_prob.probability = 0;

    let mut blue_dont_activate = make_header("RuleBook", 6, true);
    blue_dont_activate.decorators = vec!["@@dont_activate".to_string()];

    let mut req = PlannedWorldContextRequest {
        user_input: "hello".to_string(),
        ..Default::default()
    };
    req.forced_refs
        .insert(("RuleBook".to_string(), "5".to_string()));
    let native_ctx = NativeActivationContext::from_request(&req);
    let mut cache = HashMap::new();
    let mut diags = Vec::new();

    let res = evaluate_native_header_gates(
        &[
            blue_delayed,
            green_delayed,
            green_zero_prob,
            blue_zero_prob,
            green_forced_zero_prob,
            blue_dont_activate,
        ],
        &native_ctx,
        &req.excluded_entry_refs,
        &mut cache,
        &mut diags,
    );

    assert!(
        !res.ineligible_entries
            .contains(&("RuleBook".to_string(), 1)),
        "Bug A: constant blue-light entry with delay=10 must NOT be blocked"
    );
    assert!(
        res.ineligible_entries
            .contains(&("RuleBook".to_string(), 2)),
        "regular green-light entry with delay=10 must remain blocked on turn 1"
    );
    assert!(
        res.ineligible_entries
            .contains(&("RuleBook".to_string(), 3)),
        "Bug B: green-light entry with use_probability=true, probability=0 must be blocked"
    );
    assert!(
        !res.ineligible_entries
            .contains(&("RuleBook".to_string(), 4)),
        "Pass 0 constant entry must ignore probability roll"
    );
    assert!(
        res.mandatory_active_entries
            .contains(&("RuleBook".to_string(), 5))
            && !res
                .ineligible_entries
                .contains(&("RuleBook".to_string(), 5)),
        "Pass 0 forced entry must bypass probability roll"
    );
    assert!(
        res.ineligible_entries
            .contains(&("RuleBook".to_string(), 6)),
        "constant entry with @@dont_activate must still be blocked"
    );
}

#[test]
fn compact_global_turn_contracts_pin_while_oversized_and_non_contracts_do_not() {
    let scopes = HashMap::from([
        ("LocalBook".to_string(), WorldBookScope::Character),
        ("GlobalRuleBook".to_string(), WorldBookScope::Global),
    ]);
    let make_unit = |book: &str, domain_slot: &str, facet: &str, tokens: usize| CompiledUnit {
        unit_id: format!("{book}#1#u00"),
        book_name: book.to_string(),
        uid: 1,
        content_sha256: "sha".to_string(),
        unit_kind: UnitKind::SkillDirective,
        facet: facet.to_string(),
        domain_slot: domain_slot.to_string(),
        exclusive_group: String::new(),
        title: "旁白规则".to_string(),
        compact_text: "每次回复必须以【旅行日志】开头，并使用第二人称。".to_string(),
        activation_condition: String::new(),
        termination_condition: String::new(),
        trigger_intents: Vec::new(),
        byte_start: 0,
        byte_end: 60,
        token_count: tokens,
        requires_runtime_eval: false,
    };

    assert!(is_pinned_turn_contract(
        &make_unit("LocalBook", "turn_contract", "contract", 600),
        true,
        600,
        &scopes
    ));
    assert!(is_pinned_turn_contract(
        &make_unit("GlobalRuleBook", "turn_contract", "contract", 64),
        true,
        64,
        &scopes
    ));
    assert!(!is_pinned_turn_contract(
        &make_unit("GlobalRuleBook", "turn_contract", "contract", 400),
        true,
        400,
        &scopes
    ));
    // P1-03: A 200-token chunk belonging to a 1,200-token Global contract must NEVER pin.
    assert!(!is_pinned_turn_contract(
        &make_unit("GlobalRuleBook", "turn_contract", "contract", 200),
        true,
        1200,
        &scopes
    ));
    assert!(!is_pinned_turn_contract(
        &make_unit("GlobalRuleBook", "sensory_craft", "sensory_rule", 64),
        true,
        64,
        &scopes
    ));
    assert!(!is_pinned_turn_contract(
        &make_unit("GlobalRuleBook", "gameplay_mechanics", "mechanics", 64),
        true,
        64,
        &scopes
    ));
}

#[tokio::test]
async fn vector_recall_skips_unindexed_books_ranks_indexed_hits_and_degrades_gracefully() {
    let ios_policy =
        resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap();
    let embed_calls = Arc::new(AtomicUsize::new(0));
    let embed_service = EmbeddingService::new(
        Arc::new(StubRemoteEmbed),
        Arc::new(MockLocalEmbed {
            calls: Arc::clone(&embed_calls),
            fail: false,
        }),
        Arc::new(StubSecrets),
        ios_policy.clone(),
    );

    let make_hashed_header = |book: &str, uid: i64, sha: &str| {
        let mut h = make_header(book, uid, false);
        h.content_sha256 = sha.to_string();
        h
    };
    let header_by_key = HashMap::from([
        (
            ("LoreBook".to_string(), 10),
            make_hashed_header("LoreBook", 10, "sha-10-live"),
        ),
        (
            ("LoreBook".to_string(), 11),
            make_hashed_header("LoreBook", 11, "sha-11-live"),
        ),
        (
            ("LoreBook".to_string(), 12),
            make_hashed_header("LoreBook", 12, "sha-12-live"),
        ),
        (
            ("LoreBook".to_string(), 13),
            make_hashed_header("LoreBook", 13, "sha-13-live-topic-b"),
        ),
    ]);
    let h10 = entry_vector_hash(10, "sha-10-live");
    let h11 = entry_vector_hash(11, "sha-11-live");
    let h12 = entry_vector_hash(12, "sha-12-live");
    let h13_stale = entry_vector_hash(13, "sha-13-stale-topic-a");

    let empty_repo = MockVectorRepo {
        indexed_hashes: HashMap::new(),
        matches_by_collection: HashMap::new(),
    };
    let stub_compiler_repo = StubCompilerRepo { units: Vec::new() };
    let empty_ineligible = HashSet::new();
    let mut diags = Vec::new();
    let empty_hits = query_vector_recall_with_deps(
        &empty_repo,
        &embed_service,
        &stub_compiler_repo,
        None,
        &["UnindexedBook".to_string()],
        "semantic query",
        LocalEmbeddingModel::default(),
        16,
        VECTOR_RECALL_MIN_SCORE,
        false,
        false,
        &header_by_key,
        &empty_ineligible,
        &mut diags,
    )
    .await;
    assert!(empty_hits.hits.entry_hits.is_empty());
    assert!(empty_hits.hits.unit_hits.is_empty());
    assert_eq!(
        embed_calls.load(Ordering::SeqCst),
        0,
        "unindexed books must never invoke embed_local"
    );
    assert!(diags.iter().any(|d| d.contains("UnindexedBook")));

    let repo = MockVectorRepo {
        indexed_hashes: HashMap::from([(
            "wi:LoreBook".to_string(),
            vec![h10, h11, h12, h13_stale],
        )]),
        matches_by_collection: HashMap::from([(
            "wi:LoreBook".to_string(),
            vec![
                VectorMatch {
                    metadata: VectorMetadata {
                        hash: h10,
                        text: "10".to_string(),
                        index: 10,
                    },
                    score: 0.78,
                },
                VectorMatch {
                    metadata: VectorMetadata {
                        hash: h13_stale,
                        text: "13".to_string(),
                        index: 13,
                    },
                    score: 0.96,
                },
                VectorMatch {
                    metadata: VectorMetadata {
                        hash: h11,
                        text: "11".to_string(),
                        index: 11,
                    },
                    score: 0.42,
                },
                VectorMatch {
                    metadata: VectorMetadata {
                        hash: h12,
                        text: "12".to_string(),
                        index: 12,
                    },
                    score: 0.25,
                },
            ],
        )]),
    };
    let mut diags2 = Vec::new();
    let hits = query_vector_recall_with_deps(
        &repo,
        &embed_service,
        &stub_compiler_repo,
        None,
        &["LoreBook".to_string(), "UnindexedBook".to_string()],
        "神秘医生",
        LocalEmbeddingModel::default(),
        16,
        VECTOR_RECALL_MIN_SCORE,
        false,
        false,
        &header_by_key,
        &empty_ineligible,
        &mut diags2,
    )
    .await;
    assert_eq!(embed_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        hits.hits.entry_hits.len(),
        2,
        "scores < 0.35 and stale content-hash vector hits must be filtered out"
    );
    assert_eq!(
        hits.hits.entry_hits.get(&("LoreBook".to_string(), 10)),
        Some(&(0, 0.78))
    );
    assert_eq!(
        hits.hits.entry_hits.get(&("LoreBook".to_string(), 11)),
        Some(&(1, 0.42))
    );
    assert!(
        !hits
            .hits
            .entry_hits
            .contains_key(&("LoreBook".to_string(), 12))
    );
    assert!(
        !hits
            .hits
            .entry_hits
            .contains_key(&("LoreBook".to_string(), 13)),
        "stale vector hit with mismatched content_sha256 hash must be discarded"
    );
    assert!(
        diags2
            .iter()
            .any(|d| d.contains("vector: discarded 1 stale vector hit(s) (content hash mismatch)")),
        "expected stale vector diagnostic, got: {diags2:?}"
    );

    let failing_embed = EmbeddingService::new(
        Arc::new(StubRemoteEmbed),
        Arc::new(MockLocalEmbed {
            calls: Arc::new(AtomicUsize::new(0)),
            fail: true,
        }),
        Arc::new(StubSecrets),
        ios_policy,
    );
    let mut diags3 = Vec::new();
    let degraded = query_vector_recall_with_deps(
        &repo,
        &failing_embed,
        &stub_compiler_repo,
        None,
        &["LoreBook".to_string()],
        "神秘医生",
        LocalEmbeddingModel::default(),
        16,
        VECTOR_RECALL_MIN_SCORE,
        false,
        false,
        &header_by_key,
        &empty_ineligible,
        &mut diags3,
    )
    .await;
    assert!(degraded.hits.entry_hits.is_empty());
    assert!(degraded.hits.unit_hits.is_empty());
    assert!(diags3.iter().any(|d| d.contains("vector_embed_error")));
}

#[test]
fn vector_evidence_and_rrf_respect_global_skill_gate_and_enable_semantic_recall() {
    let req = PlannedWorldContextRequest {
        user_input: "神秘兜帽医生".to_string(),
        ..Default::default()
    };
    let signals = build_query_signals(&req);
    let empty_spec = SpecificKeyHitMap::new();
    let empty_amb = AmbiguousKeyHitMap::new();
    let empty_fts = HashMap::new();
    let empty_idf = ActiveCorpusTermIdf::default();
    let empty_books = HashSet::new();

    let lore_unit = CompiledUnit {
        unit_id: "LoreBook#10#u00:core".to_string(),
        book_name: "LoreBook".to_string(),
        uid: 10,
        content_sha256: "sha".to_string(),
        unit_kind: UnitKind::EntityFacet,
        facet: "core".to_string(),
        domain_slot: "entity:core".to_string(),
        exclusive_group: String::new(),
        title: "凯尔希".to_string(),
        compact_text: "罗德岛医疗部门负责人".to_string(),
        activation_condition: String::new(),
        termination_condition: String::new(),
        trigger_intents: Vec::new(),
        byte_start: 0,
        byte_end: 30,
        token_count: 15,
        requires_runtime_eval: false,
    };
    let lore_rec = CompiledEntryRecord {
        book_name: "LoreBook".to_string(),
        uid: 10,
        content_sha256: "sha".to_string(),
        input_fingerprint: String::new(),
        ir_version: WORLD_IR_VERSION,
        role_kind: EntrySemanticRole::DeclarativeEntity,
        audience: EntryAudience::Foreground,
        compiler_mode: CompilerSourceMode::LocalHeuristic,
        core_card: String::new(),
        disambiguation_hints: Vec::new(),
        guarded_external_predicate: None,
        requires_runtime_eval: false,
        compiled_at_ms: 0,
    };
    let strong_lore = evaluate_unit_candidate(
        &lore_unit,
        &lore_rec,
        Some(&make_header("LoreBook", 10, false)),
        false,
        false,
        false,
        false,
        15,
        false,
        &empty_spec,
        &empty_amb,
        &empty_fts,
        None,
        None,
        Some(ResolvedVectorHit {
            rank: 0,
            score: 0.72,
            is_direct_unit: false,
        }),
        VECTOR_RECALL_MIN_SCORE,
        &signals,
        &empty_idf,
        &empty_books,
        &empty_books,
    );
    assert!(strong_lore.has_reason(CandidateReason::VectorSemantic));
    assert!(has_turn_relevance_evidence(&strong_lore));
    assert!(strong_lore.lexical_evidence >= 0.9);
    assert!(strong_lore.has_strong_specific_lexical_evidence);

    let tail_unit = CompiledUnit {
        unit_id: "LoreBook#10#u04:detail".to_string(),
        facet: "detail".to_string(),
        domain_slot: "entity:detail".to_string(),
        ..lore_unit.clone()
    };
    let high_cosine_tail = evaluate_unit_candidate(
        &tail_unit,
        &lore_rec,
        Some(&make_header("LoreBook", 10, false)),
        false,
        false,
        false,
        false,
        15,
        false,
        &empty_spec,
        &empty_amb,
        &empty_fts,
        None,
        None,
        Some(ResolvedVectorHit {
            rank: 0,
            score: 0.85,
            is_direct_unit: true,
        }),
        VECTOR_RECALL_MIN_SCORE,
        &signals,
        &empty_idf,
        &empty_books,
        &empty_books,
    );
    let weak_neighbor = evaluate_unit_candidate(
        &lore_unit,
        &lore_rec,
        Some(&make_header("LoreBook", 10, false)),
        false,
        false,
        false,
        false,
        15,
        false,
        &empty_spec,
        &empty_amb,
        &empty_fts,
        None,
        None,
        Some(ResolvedVectorHit {
            rank: 1,
            score: 0.38,
            is_direct_unit: true,
        }),
        VECTOR_RECALL_MIN_SCORE,
        &signals,
        &empty_idf,
        &empty_books,
        &empty_books,
    );
    assert!(
        high_cosine_tail.score > weak_neighbor.score + 1.5,
        "direct unit-level 0.85 cosine tail unit must decisively outrank 0.38 neighbor: high={} weak={}",
        high_cosine_tail.score,
        weak_neighbor.score
    );

    let global_mech_unit = CompiledUnit {
        unit_id: "GlobalMech#1#u00:mechanics".to_string(),
        book_name: "GlobalMech".to_string(),
        uid: 1,
        unit_kind: UnitKind::SkillDirective,
        facet: "mechanics".to_string(),
        domain_slot: "gameplay_mechanics".to_string(),
        ..lore_unit.clone()
    };
    let global_mech_rec = CompiledEntryRecord {
        book_name: "GlobalMech".to_string(),
        uid: 1,
        role_kind: EntrySemanticRole::ProceduralSkill,
        ..lore_rec
    };
    let weak_global_mech = evaluate_unit_candidate(
        &global_mech_unit,
        &global_mech_rec,
        Some(&make_header("GlobalMech", 1, true)),
        false,
        false,
        false,
        true,
        30,
        false,
        &empty_spec,
        &empty_amb,
        &empty_fts,
        None,
        None,
        Some(ResolvedVectorHit {
            rank: 0,
            score: 0.60,
            is_direct_unit: true,
        }),
        VECTOR_RECALL_MIN_SCORE,
        &signals,
        &empty_idf,
        &empty_books,
        &empty_books,
    );
    assert!(
        !passes_global_non_contract_skill_gate(&weak_global_mech),
        "moderate cosine vector score (< 0.72) must never bypass Global non-contract skill gate"
    );

    assert_eq!(compute_rrf_fusion_bonus(None, Some(0), None), 0.0);
    assert!(compute_rrf_fusion_bonus(Some(0), Some(0), None) > 0.0);
    assert!(
        compute_rrf_fusion_bonus(Some(0), Some(0), Some(0))
            > compute_rrf_fusion_bonus(Some(0), Some(0), None)
    );
}

#[test]
fn morphological_everyday_filter_replaces_hardcoded_patch_list() {
    for mundane in [
        "运动鞋",
        "帆布鞋",
        "脱鞋",
        "穿鞋",
        "短靴",
        "靴子",
        "脚踝",
        "手腕",
        "深吸",
        "桌下",
        "换上",
        "旧皮鞋",
    ] {
        assert!(
            is_everyday_mundane_term(mundane),
            "expected `{mundane}` to be treated as everyday mundane term"
        );
    }
    for specific in [
        "半指手套",
        "新白棉袜",
        "袜底",
        "缎带袖口",
        "不可名状低语",
        "触手",
        "乳头",
        "拷问",
    ] {
        assert!(
            !is_everyday_mundane_term(specific),
            "expected `{specific}` to remain specific"
        );
    }
}

#[test]
fn resolve_unit_vector_hit_prevents_sibling_smearing_and_preserves_entry_fallback() {
    assert_eq!(build_stepped_vector_limits(32), vec![32, 96, 256]);
    assert_eq!(build_stepped_vector_limits(8), vec![8, 24, 64]);
    assert_eq!(build_stepped_vector_limits(128), vec![128, 256]);

    let make_unit = |book: &str, uid: i64, unit_id: &str| CompiledUnit {
        unit_id: unit_id.to_string(),
        book_name: book.to_string(),
        uid,
        content_sha256: "sha".to_string(),
        unit_kind: UnitKind::EntityFacet,
        facet: "detail".to_string(),
        domain_slot: "entity:detail".to_string(),
        exclusive_group: String::new(),
        title: "t".to_string(),
        compact_text: "c".to_string(),
        activation_condition: String::new(),
        termination_condition: String::new(),
        trigger_intents: Vec::new(),
        byte_start: 0,
        byte_end: 10,
        token_count: 5,
        requires_runtime_eval: false,
    };

    let head = make_unit("UnitBook", 10, "UnitBook#10#u00:core");
    let tail = make_unit("UnitBook", 10, "UnitBook#10#u04:detail");
    let legacy = make_unit("LegacyBook", 20, "LegacyBook#20#u00:core");

    let unit_hits = HashMap::from([("UnitBook#10#u04:detail".to_string(), (0usize, 0.85_f32))]);
    let entry_hits = HashMap::from([
        (("UnitBook".to_string(), 10), (0usize, 0.85_f32)),
        (("LegacyBook".to_string(), 20), (1usize, 0.72_f32)),
    ]);
    let unit_hit_entries = HashSet::from([("UnitBook".to_string(), 10)]);

    let tail_resolved = resolve_unit_vector_hit(
        &tail,
        &unit_hits,
        &entry_hits,
        Some(&unit_hit_entries),
        None,
    )
    .expect("tail unit must resolve directly");
    assert!(tail_resolved.is_direct_unit);
    assert_eq!(tail_resolved.score, 0.85);

    assert!(
        resolve_unit_vector_hit(
            &head,
            &unit_hits,
            &entry_hits,
            Some(&unit_hit_entries),
            None
        )
        .is_none(),
        "unrelated head unit must NOT inherit rolled-up entry score when entry matched at unit level"
    );
    assert!(
        resolve_unit_vector_hit(&head, &unit_hits, &entry_hits, None, None).is_none(),
        "prefix check without unit_hit_entries must also prevent sibling smearing"
    );

    let legacy_resolved = resolve_unit_vector_hit(
        &legacy,
        &unit_hits,
        &entry_hits,
        Some(&unit_hit_entries),
        None,
    )
    .expect("legacy entry-level fallback book must still resolve via entry_hits");
    assert!(!legacy_resolved.is_direct_unit);
    assert_eq!(legacy_resolved.score, 0.72);
}

#[tokio::test]
async fn unit_level_below_threshold_max_raw_vector_score_requires_fresh_hash() {
    struct CountingCompilerRepo {
        units: Vec<CompiledUnit>,
        loaded_keys: Arc<std::sync::Mutex<Vec<EntryKey>>>,
    }

    #[async_trait]
    impl WorldCompilerRepository for CountingCompilerRepo {
        async fn list_compiled_entries(
            &self,
            _book_names: &[String],
        ) -> Result<Vec<CompiledEntryRecord>, DomainError> {
            Ok(Vec::new())
        }
        async fn list_compiled_units(
            &self,
            book_names: &[String],
        ) -> Result<Vec<CompiledUnit>, DomainError> {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            Ok(self
                .units
                .iter()
                .filter(|u| allowed.contains(u.book_name.as_str()))
                .cloned()
                .collect())
        }
        async fn list_compiled_units_for_entries(
            &self,
            entry_keys: &[(String, i64)],
        ) -> Result<Vec<CompiledUnit>, DomainError> {
            self.loaded_keys
                .lock()
                .unwrap()
                .extend(entry_keys.iter().cloned());
            let wanted: HashSet<(&str, i64)> =
                entry_keys.iter().map(|(b, u)| (b.as_str(), *u)).collect();
            Ok(self
                .units
                .iter()
                .filter(|u| wanted.contains(&(u.book_name.as_str(), u.uid)))
                .cloned()
                .collect())
        }
        async fn get_compiled_unit(
            &self,
            unit_id: &str,
        ) -> Result<Option<CompiledUnit>, DomainError> {
            Ok(self.units.iter().find(|u| u.unit_id == unit_id).cloned())
        }
        async fn list_compiled_triples(
            &self,
            _book_names: &[String],
        ) -> Result<Vec<CompiledTriple>, DomainError> {
            Ok(Vec::new())
        }
        async fn list_book_manifests(
            &self,
            _book_names: &[String],
        ) -> Result<Vec<CompiledBookManifest>, DomainError> {
            Ok(Vec::new())
        }
        async fn upsert_compiled_entry_bundle(
            &self,
            _bundle: tt_domain::models::world_info::compiler::CompiledEntryBundle,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn upsert_compiled_book_bundles(
            &self,
            _bundles: Vec<tt_domain::models::world_info::compiler::CompiledEntryBundle>,
            _manifest: Option<CompiledBookManifest>,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn prune_stale_book_ir(
            &self,
            _book_name: &str,
            _live_entries: &[(i64, String)],
        ) -> Result<usize, DomainError> {
            Ok(0)
        }
        async fn publish_compiled_book_snapshot(
            &self,
            _book_name: &str,
            _expected_book_revision: Option<i64>,
            _live_entries: &[(i64, String)],
            _bundles: Vec<tt_domain::models::world_info::compiler::CompiledEntryBundle>,
            _manifest: tt_ports::repositories::world_compiler_repository::BookManifestUpdate,
        ) -> Result<usize, DomainError> {
            Ok(0)
        }
        async fn delete_book_ir(&self, _book_name: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn search_units_fts(
            &self,
            _query: &str,
            _book_names: &[String],
            _limit: usize,
        ) -> Result<
            Vec<tt_ports::repositories::world_compiler_repository::CompiledUnitFtsHit>,
            DomainError,
        > {
            Ok(Vec::new())
        }
    }

    let ios_policy =
        resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap();
    let embed_service = EmbeddingService::new(
        Arc::new(StubRemoteEmbed),
        Arc::new(MockLocalEmbed {
            calls: Arc::new(AtomicUsize::new(0)),
            fail: false,
        }),
        Arc::new(StubSecrets),
        ios_policy,
    );

    let book = "UnitRescueBook";
    let unit_collection = unit_vector_collection_id(book);
    let mut h1 = make_header(book, 1, false);
    h1.content_sha256 = "sha-1-live".to_string();
    let mut h2 = make_header(book, 2, false);
    h2.content_sha256 = "sha-2-live".to_string();
    let header_by_key = HashMap::from([
        ((book.to_string(), 1), h1.clone()),
        ((book.to_string(), 2), h2.clone()),
    ]);

    let make_unit = |uid: i64, unit_id: &str, sha: &str, title: &str| CompiledUnit {
        unit_id: unit_id.to_string(),
        book_name: book.to_string(),
        uid,
        content_sha256: sha.to_string(),
        unit_kind: UnitKind::EntityFacet,
        facet: "core".to_string(),
        domain_slot: "entity:core".to_string(),
        exclusive_group: String::new(),
        title: title.to_string(),
        compact_text: "unit body".to_string(),
        activation_condition: String::new(),
        termination_condition: String::new(),
        trigger_intents: Vec::new(),
        byte_start: 0,
        byte_end: 20,
        token_count: 10,
        requires_runtime_eval: false,
    };
    let u1 = make_unit(1, "UnitRescueBook#1#u00:core", "sha-1-live", "黑蚀泉眼");
    let u2 = make_unit(2, "UnitRescueBook#2#u00:core", "sha-2-live", "星轨罗盘");
    let u1_fresh_hash = compute_unit_vector_hash(&u1, &h1);
    let u1_stale_hash = u1_fresh_hash.wrapping_add(999);
    let u2_fresh_hash = compute_unit_vector_hash(&u2, &h2);
    let empty_ineligible = HashSet::new();

    // 1. Stale below-threshold unit vector (`score = 0.32`, outdated hash) must yield
    //    `max_raw_vector_score == 0.0` so ZeroHitRescue is NOT falsely awakened.
    let stale_repo = MockVectorRepo {
        indexed_hashes: HashMap::from([(unit_collection.clone(), vec![u1_stale_hash])]),
        matches_by_collection: HashMap::from([(
            unit_collection.clone(),
            vec![VectorMatch {
                metadata: VectorMetadata {
                    hash: u1_stale_hash,
                    text: u1.unit_id.clone(),
                    index: 1,
                },
                score: 0.32,
            }],
        )]),
    };
    let loaded_stale = Arc::new(std::sync::Mutex::new(Vec::new()));
    let compiler_stale = CountingCompilerRepo {
        units: vec![u1.clone(), u2.clone()],
        loaded_keys: Arc::clone(&loaded_stale),
    };
    let mut diags = Vec::new();
    let stale_out = query_vector_recall_with_deps(
        &stale_repo,
        &embed_service,
        &compiler_stale,
        None,
        &[book.to_string()],
        "雨夜窗外",
        LocalEmbeddingModel::default(),
        16,
        VECTOR_RECALL_MIN_SCORE,
        false,
        false,
        &header_by_key,
        &empty_ineligible,
        &mut diags,
    )
    .await;
    assert!(stale_out.hits.unit_hits.is_empty());
    assert_eq!(stale_out.max_raw_vector_score, 0.0);
    assert!(stale_out.max_raw_vector_score_by_book.is_empty());

    // 2. Below-rescue-floor match (`score = 0.18 < 0.20`) must skip immediately with ZERO
    //    extra unit loads.
    let below_floor_repo = MockVectorRepo {
        indexed_hashes: HashMap::from([(unit_collection.clone(), vec![u1_fresh_hash])]),
        matches_by_collection: HashMap::from([(
            unit_collection.clone(),
            vec![VectorMatch {
                metadata: VectorMetadata {
                    hash: u1_fresh_hash,
                    text: u1.unit_id.clone(),
                    index: 1,
                },
                score: 0.18,
            }],
        )]),
    };
    let loaded_floor = Arc::new(std::sync::Mutex::new(Vec::new()));
    let compiler_floor = CountingCompilerRepo {
        units: vec![u1.clone(), u2.clone()],
        loaded_keys: Arc::clone(&loaded_floor),
    };
    let floor_out = query_vector_recall_with_deps(
        &below_floor_repo,
        &embed_service,
        &compiler_floor,
        None,
        &[book.to_string()],
        "雨夜窗外",
        LocalEmbeddingModel::default(),
        16,
        VECTOR_RECALL_MIN_SCORE,
        false,
        false,
        &header_by_key,
        &empty_ineligible,
        &mut diags,
    )
    .await;
    assert_eq!(floor_out.max_raw_vector_score, 0.0);
    assert!(
        loaded_floor.lock().unwrap().is_empty(),
        "matches below ZERO_HIT_RESCUE_MIN_RAW_VECTOR_SCORE must perform zero unit reads"
    );

    // 3. Fresh hash-verified below-threshold unit vector (`score = 0.32`) DOES record
    //    `max_raw_vector_score == 0.32` while remaining excluded from `unit_hits`.
    let fresh_repo = MockVectorRepo {
        indexed_hashes: HashMap::from([(unit_collection.clone(), vec![u1_fresh_hash])]),
        matches_by_collection: HashMap::from([(
            unit_collection.clone(),
            vec![VectorMatch {
                metadata: VectorMetadata {
                    hash: u1_fresh_hash,
                    text: u1.unit_id.clone(),
                    index: 1,
                },
                score: 0.32,
            }],
        )]),
    };
    let loaded_fresh = Arc::new(std::sync::Mutex::new(Vec::new()));
    let compiler_fresh = CountingCompilerRepo {
        units: vec![u1.clone(), u2.clone()],
        loaded_keys: Arc::clone(&loaded_fresh),
    };
    let fresh_out = query_vector_recall_with_deps(
        &fresh_repo,
        &embed_service,
        &compiler_fresh,
        None,
        &[book.to_string()],
        "雨夜窗外",
        LocalEmbeddingModel::default(),
        16,
        VECTOR_RECALL_MIN_SCORE,
        false,
        false,
        &header_by_key,
        &empty_ineligible,
        &mut diags,
    )
    .await;
    assert!(fresh_out.hits.unit_hits.is_empty());
    assert_eq!(fresh_out.max_raw_vector_score, 0.32);
    assert_eq!(
        fresh_out.max_raw_vector_score_by_book.get(book).copied(),
        Some(0.32)
    );

    // 4. When an above-threshold verified hit (`0.72` on uid 2) already exceeds a
    //    below-threshold match (`0.32` on uid 1), uid 1 must NOT be loaded at all.
    let mixed_repo = MockVectorRepo {
        indexed_hashes: HashMap::from([(
            unit_collection.clone(),
            vec![u2_fresh_hash, u1_fresh_hash],
        )]),
        matches_by_collection: HashMap::from([(
            unit_collection,
            vec![
                VectorMatch {
                    metadata: VectorMetadata {
                        hash: u2_fresh_hash,
                        text: u2.unit_id.clone(),
                        index: 2,
                    },
                    score: 0.72,
                },
                VectorMatch {
                    metadata: VectorMetadata {
                        hash: u1_fresh_hash,
                        text: u1.unit_id.clone(),
                        index: 1,
                    },
                    score: 0.32,
                },
            ],
        )]),
    };
    let loaded_mixed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let compiler_mixed = CountingCompilerRepo {
        units: vec![u1, u2],
        loaded_keys: Arc::clone(&loaded_mixed),
    };
    let mixed_out = query_vector_recall_with_deps(
        &mixed_repo,
        &embed_service,
        &compiler_mixed,
        None,
        &[book.to_string()],
        "星轨罗盘",
        LocalEmbeddingModel::default(),
        16,
        VECTOR_RECALL_MIN_SCORE,
        false,
        false,
        &header_by_key,
        &empty_ineligible,
        &mut diags,
    )
    .await;
    assert_eq!(mixed_out.max_raw_vector_score, 0.72);
    assert_eq!(
        *loaded_mixed.lock().unwrap(),
        vec![(book.to_string(), 2)],
        "below-threshold candidate surpassed by verified hit must not trigger extra reads"
    );
}

#[tokio::test]
async fn batch_vector_recall_embeds_multi_query_agent_search_in_one_call_and_preserves_hits() {
    use std::sync::Mutex;

    type RecordedBatchLog = Arc<Mutex<Vec<(Vec<String>, bool)>>>;
    struct RecordingBatchLocalEmbed {
        recorded_batches: RecordedBatchLog,
        truncate_count: bool,
    }
    #[async_trait]
    impl LocalEmbeddingRepository for RecordingBatchLocalEmbed {
        async fn embed(
            &self,
            request: LocalEmbeddingRequest,
        ) -> Result<Vec<Vec<f32>>, DomainError> {
            self.recorded_batches
                .lock()
                .unwrap()
                .push((request.texts.clone(), request.is_query));
            let count = if self.truncate_count {
                request.texts.len().saturating_sub(1)
            } else {
                request.texts.len()
            };
            Ok((0..count)
                .map(|i| {
                    let mut v = vec![0.0_f32; 4];
                    v[i % 4] = 1.0;
                    v
                })
                .collect())
        }
    }

    struct BatchMockVectorRepo {
        indexed_hashes: HashMap<String, Vec<i64>>,
        matches_by_slot: Vec<VectorMatch>,
        list_hashes_calls: Arc<AtomicUsize>,
    }
    #[async_trait]
    impl VectorRepository for BatchMockVectorRepo {
        async fn list_hashes(&self, scope: &VectorScope) -> Result<Vec<i64>, DomainError> {
            self.list_hashes_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self
                .indexed_hashes
                .get(&scope.collection_id)
                .cloned()
                .unwrap_or_default())
        }
        async fn upsert(
            &self,
            _scope: &VectorScope,
            _records: Vec<VectorRecord>,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn delete_hashes(
            &self,
            _scope: &VectorScope,
            _hashes: &[i64],
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn query(
            &self,
            _scope: &VectorScope,
            embedding: Vec<f32>,
            limit: usize,
        ) -> Result<Vec<VectorMatch>, DomainError> {
            let slot = embedding
                .iter()
                .position(|&x| x > 0.5)
                .unwrap_or(0)
                .min(self.matches_by_slot.len().saturating_sub(1));
            Ok(vec![self.matches_by_slot[slot].clone()]
                .into_iter()
                .take(limit)
                .collect())
        }
        async fn purge_collection(&self, _collection_id: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn purge_all(&self) -> Result<(), DomainError> {
            Ok(())
        }
    }

    let book = "BatchSearchBook";
    let unit_collection = unit_vector_collection_id(book);
    let mut header_by_key = HashMap::new();
    let mut units = Vec::new();
    let mut hashes = Vec::new();
    let mut matches_by_slot = Vec::new();
    for idx in 1..=4_i64 {
        let mut hdr = make_header(book, idx, false);
        hdr.content_sha256 = format!("sha-batch-{idx}");
        let unit = CompiledUnit {
            unit_id: format!("{book}#{idx}#u00:core"),
            book_name: book.to_string(),
            uid: idx,
            content_sha256: hdr.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: "core".to_string(),
            domain_slot: "entity:core".to_string(),
            exclusive_group: String::new(),
            title: format!("派系条目{idx}"),
            compact_text: format!("正文内容{idx}"),
            activation_condition: String::new(),
            termination_condition: String::new(),
            trigger_intents: Vec::new(),
            byte_start: 0,
            byte_end: 24,
            token_count: 16,
            requires_runtime_eval: false,
        };
        let hash = compute_unit_vector_hash(&unit, &hdr);
        hashes.push(hash);
        matches_by_slot.push(VectorMatch {
            metadata: VectorMetadata {
                hash,
                text: unit.unit_id.clone(),
                index: idx,
            },
            score: 0.78,
        });
        header_by_key.insert((book.to_string(), idx), hdr);
        units.push(unit);
    }

    let recorded_batches = Arc::new(Mutex::new(Vec::new()));
    let ios_policy =
        resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap();
    let embed_service = EmbeddingService::new(
        Arc::new(StubRemoteEmbed),
        Arc::new(RecordingBatchLocalEmbed {
            recorded_batches: Arc::clone(&recorded_batches),
            truncate_count: false,
        }),
        Arc::new(StubSecrets),
        ios_policy.clone(),
    );
    let list_hashes_calls = Arc::new(AtomicUsize::new(0));
    let vector_repo = BatchMockVectorRepo {
        indexed_hashes: HashMap::from([(unit_collection, hashes)]),
        matches_by_slot,
        list_hashes_calls: Arc::clone(&list_hashes_calls),
    };
    struct CountingBatchCompilerRepo {
        units: Vec<CompiledUnit>,
        loaded_keys: Arc<Mutex<Vec<EntryKey>>>,
    }
    #[async_trait]
    impl WorldCompilerRepository for CountingBatchCompilerRepo {
        async fn list_compiled_entries(
            &self,
            _book_names: &[String],
        ) -> Result<Vec<CompiledEntryRecord>, DomainError> {
            Ok(Vec::new())
        }
        async fn list_compiled_units(
            &self,
            book_names: &[String],
        ) -> Result<Vec<CompiledUnit>, DomainError> {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            Ok(self
                .units
                .iter()
                .filter(|u| allowed.contains(u.book_name.as_str()))
                .cloned()
                .collect())
        }
        async fn list_compiled_units_for_entries(
            &self,
            entry_keys: &[(String, i64)],
        ) -> Result<Vec<CompiledUnit>, DomainError> {
            self.loaded_keys
                .lock()
                .unwrap()
                .extend(entry_keys.iter().cloned());
            let wanted: HashSet<(&str, i64)> =
                entry_keys.iter().map(|(b, u)| (b.as_str(), *u)).collect();
            Ok(self
                .units
                .iter()
                .filter(|u| wanted.contains(&(u.book_name.as_str(), u.uid)))
                .cloned()
                .collect())
        }
        async fn get_compiled_unit(
            &self,
            unit_id: &str,
        ) -> Result<Option<CompiledUnit>, DomainError> {
            Ok(self.units.iter().find(|u| u.unit_id == unit_id).cloned())
        }
        async fn list_compiled_triples(
            &self,
            _book_names: &[String],
        ) -> Result<Vec<CompiledTriple>, DomainError> {
            Ok(Vec::new())
        }
        async fn list_book_manifests(
            &self,
            _book_names: &[String],
        ) -> Result<Vec<CompiledBookManifest>, DomainError> {
            Ok(Vec::new())
        }
        async fn upsert_compiled_entry_bundle(
            &self,
            _bundle: tt_domain::models::world_info::compiler::CompiledEntryBundle,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn upsert_compiled_book_bundles(
            &self,
            _bundles: Vec<tt_domain::models::world_info::compiler::CompiledEntryBundle>,
            _manifest: Option<CompiledBookManifest>,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn prune_stale_book_ir(
            &self,
            _book_name: &str,
            _live_entries: &[(i64, String)],
        ) -> Result<usize, DomainError> {
            Ok(0)
        }
        async fn publish_compiled_book_snapshot(
            &self,
            _book_name: &str,
            _expected_book_revision: Option<i64>,
            _live_entries: &[(i64, String)],
            _bundles: Vec<tt_domain::models::world_info::compiler::CompiledEntryBundle>,
            _manifest: tt_ports::repositories::world_compiler_repository::BookManifestUpdate,
        ) -> Result<usize, DomainError> {
            Ok(0)
        }
        async fn delete_book_ir(&self, _book_name: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn search_units_fts(
            &self,
            _query: &str,
            _book_names: &[String],
            _limit: usize,
        ) -> Result<
            Vec<tt_ports::repositories::world_compiler_repository::CompiledUnitFtsHit>,
            DomainError,
        > {
            Ok(Vec::new())
        }
    }

    let loaded_keys = Arc::new(Mutex::new(Vec::new()));
    let compiler_repo = CountingBatchCompilerRepo {
        units: units.clone(),
        loaded_keys: Arc::clone(&loaded_keys),
    };

    let empty_ineligible = HashSet::new();
    let mut diags = Vec::new();
    // 5th non-empty query ("汐钟议会补充") wraps back to slot 0 (`uid=1`) to verify the
    // cross-query freshness cache loads `(book, 1)` only once across the batch.
    let queries = [
        "汐钟议会",
        " ",
        "灰帆互助会",
        "白灯修道院",
        "三大派系",
        "汐钟议会补充",
    ];
    let outputs = query_vector_recall_batch_with_deps_and_epochs(
        &vector_repo,
        &embed_service,
        &compiler_repo,
        None,
        &[book.to_string()],
        &queries,
        LocalEmbeddingModel::default(),
        16,
        VECTOR_RECALL_MIN_SCORE,
        false,
        false,
        None,
        &header_by_key,
        &empty_ineligible,
        &mut diags,
    )
    .await;

    assert_eq!(outputs.len(), queries.len());
    {
        let batches = recorded_batches.lock().unwrap();
        assert_eq!(
            batches.len(),
            1,
            "multi-query search must issue a single batched embed call"
        );
        assert_eq!(
            batches[0].0,
            vec![
                "汐钟议会",
                "灰帆互助会",
                "白灯修道院",
                "三大派系",
                "汐钟议会补充"
            ]
        );
        assert!(batches[0].1, "query embeddings must set is_query=true");
    }
    assert!(
        list_hashes_calls.load(Ordering::SeqCst) <= 2,
        "book index metadata must be scanned once per batch, not once per query"
    );
    assert!(outputs[0].hits.unit_hits.contains_key(&units[0].unit_id));
    assert!(
        outputs[1].hits.unit_hits.is_empty(),
        "blank query preserves empty slot"
    );
    assert!(outputs[2].hits.unit_hits.contains_key(&units[1].unit_id));
    assert!(outputs[3].hits.unit_hits.contains_key(&units[2].unit_id));
    assert!(outputs[4].hits.unit_hits.contains_key(&units[3].unit_id));
    assert!(outputs[5].hits.unit_hits.contains_key(&units[0].unit_id));
    {
        let loaded = loaded_keys.lock().unwrap();
        let entry1_loads = loaded
            .iter()
            .filter(|(b, uid)| b == book && *uid == 1)
            .count();
        assert_eq!(
            entry1_loads, 1,
            "shared batch freshness cache must load entry (book, 1) only once across overlapping queries"
        );
    }

    // When the provider returns fewer vectors than requested, EmbeddingService::normalize_embeddings
    // rejects the batch with an InternalError before any partial vector results can leak;
    // batch recall fails closed with empty hits and logs `planner vector_embed_error: ...`.
    let bad_embed_service = EmbeddingService::new(
        Arc::new(StubRemoteEmbed),
        Arc::new(RecordingBatchLocalEmbed {
            recorded_batches: Arc::new(Mutex::new(Vec::new())),
            truncate_count: true,
        }),
        Arc::new(StubSecrets),
        ios_policy,
    );
    let mut mismatch_diags = Vec::new();
    let mismatch_out = query_vector_recall_batch_with_deps_and_epochs(
        &vector_repo,
        &bad_embed_service,
        &compiler_repo,
        None,
        &[book.to_string()],
        &["q1", "q2"],
        LocalEmbeddingModel::default(),
        16,
        VECTOR_RECALL_MIN_SCORE,
        false,
        false,
        None,
        &header_by_key,
        &empty_ineligible,
        &mut mismatch_diags,
    )
    .await;
    assert_eq!(mismatch_out.len(), 2);
    assert!(mismatch_out.iter().all(|o| o.hits.unit_hits.is_empty()));
    assert!(
        mismatch_diags.iter().any(|d| {
            d.contains("planner vector_embed_error:")
                && d.contains("returned 1 vectors for 2 inputs")
        }),
        "expected fail-closed vector_embed_error diagnostic for truncated batch, got: {mismatch_diags:?}"
    );
}
