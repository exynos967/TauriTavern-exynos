//! Pure domain layer for the World Compiler (Plan A) architecture.
//!
//! Compiles heterogeneous WorldInfo entries into typed intermediate representations (IR),
//! detects ambiguous keys and executable/system roles, extracts structural spans and triples,
//! executes deterministic Personalized PageRank (PPR) associative recall, and synthesizes
//! budgeted `<scene_brief>` context packs.

pub mod ambiguity;
pub mod brief;
pub mod dependency_graph;
pub mod ir;
pub mod local_compiler;
pub mod ppr;

pub use ambiguity::{
    AcuSkillMeta, KeyQuality, classify_key, compute_entry_compile_fingerprint,
    detect_entry_role_and_audience, detect_guarded_external_predicate, has_dynamic_ejs_logic,
    is_compact_behavioral_turn_constraint, is_generic_everyday_term, is_plugin_blob_entry,
    parse_acu_skill_meta, parse_explicit_execution_policy, split_compound_world_key,
    strip_acu_meta_comment,
};
pub use brief::{
    BriefGuideLanguage, BriefItem, PlannedBriefSections, RenderedSceneBrief,
    detect_brief_guide_language, render_scene_brief,
};
pub use dependency_graph::{
    CandidateDependencyMention, InferredDependencySemantics,
    MAX_AMBIGUOUS_OUTBOUND_EDGES_PER_SOURCE_UNIT, MAX_DIRECT_SCAN_AMBIGUOUS_TARGETS,
    MAX_OUTBOUND_EDGES_PER_SOURCE_UNIT, bound_outbound_edges_per_source_unit,
    cjk_variant_similarity, extract_candidate_dependency_mentions, extract_entry_entity_aliases,
    infer_dependency_semantics, normalize_entity_token, resolve_dependency_edges_locally,
    strip_classical_particles,
};
pub use ir::{
    CompiledBookGraphState, CompiledBookManifest, CompiledBookScopeView, CompiledDependencyEdge,
    CompiledEntityAlias, CompiledEntryBundle, CompiledEntryRecord, CompiledTriple, CompiledUnit,
    CompilerSourceMode, ConditionalEdgeStatus, DEPENDENCY_CLOSURE_HIGH_CONFIDENCE,
    DEPENDENCY_UNCERTAIN_MIN_CONFIDENCE, DependencyPolarity, DependencyRelation,
    EdgeResolutionSource, EntryAudience, EntryExecutionPolicy, EntrySemanticRole,
    MAX_CACHED_SCOPE_VIEWS_PER_BOOK, SourceSpan, TripleViewKind, UnitKind, WORLD_IR_VERSION,
    compute_scope_hash,
};
pub use local_compiler::{
    BOOK_SENSORY_PROPAGATION_MIN_ENTRIES, BOOK_SENSORY_PROPAGATION_MIN_RATIO,
    apply_sensory_pack_propagation_to_bundle, build_book_manifest, compile_entry_locally,
    deduplicate_skill_units, is_sensory_craft_entry_bundle,
};
pub use ppr::{PprConfig, PprEdge, run_personalized_pagerank};
