//! Pure domain layer for the World Compiler (Plan A) architecture.
//!
//! Compiles heterogeneous WorldInfo entries into typed intermediate representations (IR),
//! detects ambiguous keys and executable/system roles, extracts structural spans and triples,
//! executes deterministic Personalized PageRank (PPR) associative recall, and synthesizes
//! budgeted `<scene_brief>` context packs.

pub mod ambiguity;
pub mod brief;
pub mod ir;
pub mod local_compiler;
pub mod ppr;

pub use ambiguity::{
    AcuSkillMeta, KeyQuality, classify_key, detect_entry_role_and_audience,
    detect_guarded_external_predicate, is_plugin_blob_entry, parse_acu_skill_meta,
    split_compound_world_key, strip_acu_meta_comment,
};
pub use brief::{BriefItem, PlannedBriefSections, RenderedSceneBrief, render_scene_brief};
pub use ir::{
    CompiledBookManifest, CompiledEntryBundle, CompiledEntryRecord, CompiledTriple, CompiledUnit,
    CompilerSourceMode, EntryAudience, EntrySemanticRole, SourceSpan, TripleViewKind, UnitKind,
    WORLD_IR_VERSION,
};
pub use local_compiler::{build_book_manifest, compile_entry_locally, deduplicate_skill_units};
pub use ppr::{PprConfig, PprEdge, run_personalized_pagerank};
