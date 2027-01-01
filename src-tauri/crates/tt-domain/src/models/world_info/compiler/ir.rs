//! Typed Intermediate Representation (IR) models for compiled WorldInfo entries.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::models::world_info::distill::sha256_hex;

/// Schema version of the compiled WorldInfo IR persisted and consumed by the planner.
///
/// Version 2 incorporates UTF-8 BOM / SQL-cond / unclosed `<WORLD_...>` module splitting
/// and EJS control-flow stripping, automatically invalidating and recompiling stale v1
/// persisted IR without requiring source edits.
/// Version 3 introduces first-class `turn_contract` classification and expanded
/// RPG/gameplay/contract cues, automatically invalidating and recompiling stale v2
/// persisted IR without requiring source edits.
/// Version 4 adds compound Chinese key splitting, pure structural XML/HTML wrapper
/// filtering, and structured rule metadata (`rule_name`/`rule_key`/`tags`) trigger intent
/// extraction, automatically invalidating and recompiling stale v3 persisted IR.
/// Version 5 adds complete entry compilation fingerprinting (`input_fingerprint`), dynamic EJS
/// runtime evaluation flags (`requires_runtime_eval`), and safe non-contradictory conditional
/// EJS compaction, automatically invalidating and recompiling stale v4 persisted IR.
/// Version 6 invalidates and recompiles stale v5 persisted IR so cached guarded-branch dynamic
/// summaries from earlier compilations are cleanly regenerated without bumping SQLite schema.
/// Version 7 removes hardcoded book/genre cues in favor of domain-agnostic structural
/// classification and raises the long-entry split threshold to reduce over-fragmentation,
/// automatically invalidating and recompiling stale v6 persisted IR without bumping SQLite schema.
/// Version 8 invalidates and recompiles stale v7 persisted IR so book-level sensory propagation
/// remaps all triple `unit_id`s cleanly to `:sensory_rule` units and eliminates any historical
/// dangling triples without bumping SQLite schema.
/// Version 9 upgrades compile fingerprinting to header-isomorphic v2, introduces `EntryExecutionPolicy`
/// explicit overrides and derivation, removes card-circle hardcoded cues, and adds title-independent
/// compact behavioral turn-constraint detection without bumping SQLite schema.
/// Version 10 introduces unified entity identity, normalized alias indexing (`world_ir_entity_aliases`),
/// and resolved semantic dependency edges (`world_ir_dependencies`) persisted in SQLite schema v14,
/// automatically invalidating and recompiling stale v9 persisted IR without requiring source edits.
/// Version 11 upgrades entity aliases and semantic dependency edges to unit-to-unit precision
/// (`unit_id` / `target_unit_id`), adds dependency polarity and activation-condition semantics
/// (`polarity`, `activation_confidence`, `activation_condition`), and introduces multi-scope graph
/// views (`CompiledBookScopeView`) persisted in SQLite schema v15.
pub const WORLD_IR_VERSION: u32 = 11;

/// Minimum edge confidence considered high-confidence for automatic dependency closure.
pub const DEPENDENCY_CLOSURE_HIGH_CONFIDENCE: f32 = 0.72;

/// Minimum edge confidence retained as an uncertain/ambiguous candidate edge.
pub const DEPENDENCY_UNCERTAIN_MIN_CONFIDENCE: f32 = 0.54;

/// Maximum number of mounted multi-book scope views retained per book in SQLite before LRU eviction.
pub const MAX_CACHED_SCOPE_VIEWS_PER_BOOK: usize = 8;

/// Computes the canonical lowercase SHA-256 scope hash for a mounted set of book names.
///
/// Canonicalizes `scope_books` (trimmed, non-empty, sorted, deduplicated via [`BTreeSet`]),
/// joins with `"\n"`, and hashes with SHA-256. Returns `""` ONLY when the canonical scope list
/// is empty (representing the book-internal stable layer in SQLite); any non-empty canonical
/// scope list returns a deterministic 64-character lowercase hex digest.
pub fn compute_scope_hash(scope_books: &[String]) -> String {
    let canonical: BTreeSet<&str> = scope_books
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if canonical.is_empty() {
        return String::new();
    }
    let joined = canonical.into_iter().collect::<Vec<_>>().join("\n");
    sha256_hex(&joined)
}

/// Persisted `CompiledUnit::domain_slot` marker for `DeclarativeEntity` entries compiled under an
/// explicit [`EntryExecutionPolicy::DirectLore`] override (preserving SQLite schema v13).
pub const DIRECT_LORE_DOMAIN_SLOT: &str = "entity:direct_lore";

/// Execution policy governing how a compiled WorldInfo entry participates in planning and budget
/// allocation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryExecutionPolicy {
    /// Mandatory turn constraint pinned in `<mandatory_constraints>` and exempt from ordinary
    /// relevance eviction.
    MandatoryConstraint,
    /// Dynamic EJS / executable state rule requiring runtime evaluation.
    StateRule,
    /// Directly triggered foreground lore.
    DirectLore,
    /// Gameplay mechanics rule requiring intact dependency closure.
    MechanicsRule,
    /// Relevance-recalled background lore.
    #[default]
    BackgroundLore,
    /// On-demand prose or sensory style example.
    StyleExample,
    /// Asset component whose body is omitted from foreground context by default.
    AssetLibrary,
}

impl EntryExecutionPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MandatoryConstraint => "mandatory_constraint",
            Self::StateRule => "state_rule",
            Self::DirectLore => "direct_lore",
            Self::MechanicsRule => "mechanics_rule",
            Self::BackgroundLore => "background_lore",
            Self::StyleExample => "style_example",
            Self::AssetLibrary => "asset_library",
        }
    }

    pub fn try_parse_str(value: &str) -> Option<Self> {
        let normalized = value.trim().to_ascii_lowercase().replace('-', "_");
        match normalized.as_str() {
            "mandatory" | "mandatory_constraint" => Some(Self::MandatoryConstraint),
            "state" | "state_rule" => Some(Self::StateRule),
            "direct" | "direct_lore" => Some(Self::DirectLore),
            "mechanics" | "mechanics_rule" => Some(Self::MechanicsRule),
            "background" | "background_lore" => Some(Self::BackgroundLore),
            "style" | "style_example" => Some(Self::StyleExample),
            "asset" | "asset_library" => Some(Self::AssetLibrary),
            _ => None,
        }
    }

    pub fn parse_str(value: &str) -> Self {
        Self::try_parse_str(value).unwrap_or_default()
    }
}

/// Semantic role inferred or compiled for a WorldInfo entry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntrySemanticRole {
    Executable,
    #[default]
    DeclarativeEntity,
    ProceduralSkill,
    ReferenceKnowledge,
    AssetComponent,
}

impl EntrySemanticRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Executable => "executable",
            Self::DeclarativeEntity => "declarative_entity",
            Self::ProceduralSkill => "procedural_skill",
            Self::ReferenceKnowledge => "reference_knowledge",
            Self::AssetComponent => "asset_component",
        }
    }

    pub fn try_parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "executable" => Some(Self::Executable),
            "declarative_entity" => Some(Self::DeclarativeEntity),
            "procedural_skill" => Some(Self::ProceduralSkill),
            "reference_knowledge" => Some(Self::ReferenceKnowledge),
            "asset_component" => Some(Self::AssetComponent),
            _ => None,
        }
    }

    pub fn parse_str(value: &str) -> Self {
        Self::try_parse_str(value).unwrap_or_default()
    }
}

/// Runtime audience controlling whether an entry belongs in foreground context synthesis.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryAudience {
    #[default]
    Foreground,
    BackgroundUpdaterOnly,
    SystemOnly,
}

impl EntryAudience {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Foreground => "foreground",
            Self::BackgroundUpdaterOnly => "background_updater_only",
            Self::SystemOnly => "system_only",
        }
    }

    pub fn try_parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "foreground" => Some(Self::Foreground),
            "background_updater_only" => Some(Self::BackgroundUpdaterOnly),
            "system_only" => Some(Self::SystemOnly),
            _ => None,
        }
    }

    pub fn parse_str(value: &str) -> Self {
        Self::try_parse_str(value).unwrap_or_default()
    }
}

/// Provenance of how a compiled entry record was produced.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompilerSourceMode {
    #[default]
    LocalHeuristic,
    LlmCompiled,
    AcuImported,
}

impl CompilerSourceMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalHeuristic => "local_heuristic",
            Self::LlmCompiled => "llm_compiled",
            Self::AcuImported => "acu_imported",
        }
    }

    pub fn try_parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "local_heuristic" => Some(Self::LocalHeuristic),
            "llm_compiled" => Some(Self::LlmCompiled),
            "acu_imported" => Some(Self::AcuImported),
            _ => None,
        }
    }

    pub fn parse_str(value: &str) -> Self {
        Self::try_parse_str(value).unwrap_or_default()
    }
}

/// Granular kind of a compiled unit extracted from an entry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnitKind {
    #[default]
    EntityFacet,
    SkillDirective,
    ReferenceFact,
}

impl UnitKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EntityFacet => "entity_facet",
            Self::SkillDirective => "skill_directive",
            Self::ReferenceFact => "reference_fact",
        }
    }

    pub fn try_parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "entity_facet" => Some(Self::EntityFacet),
            "skill_directive" => Some(Self::SkillDirective),
            "reference_fact" => Some(Self::ReferenceFact),
            _ => None,
        }
    }

    pub fn parse_str(value: &str) -> Self {
        Self::try_parse_str(value).unwrap_or_default()
    }
}

/// Epistemic view attached to a compiled knowledge triple.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TripleViewKind {
    #[default]
    World,
    Belief,
    Development,
}

impl TripleViewKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::World => "world",
            Self::Belief => "belief",
            Self::Development => "development",
        }
    }

    pub fn try_parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "world" => Some(Self::World),
            "belief" => Some(Self::Belief),
            "development" => Some(Self::Development),
            _ => None,
        }
    }

    pub fn parse_str(value: &str) -> Self {
        Self::try_parse_str(value).unwrap_or_default()
    }
}

/// Directed semantic dependency relationship between two compiled WorldInfo entries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyRelation {
    Triggers,
    Requires,
    #[default]
    References,
    Supersedes,
}

impl DependencyRelation {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Triggers => "triggers",
            Self::Requires => "requires",
            Self::References => "references",
            Self::Supersedes => "supersedes",
        }
    }

    pub fn try_parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "triggers" => Some(Self::Triggers),
            "requires" => Some(Self::Requires),
            "references" => Some(Self::References),
            "supersedes" => Some(Self::Supersedes),
            _ => None,
        }
    }

    pub fn parse_str(value: &str) -> Self {
        Self::try_parse_str(value).unwrap_or_default()
    }
}

/// Semantic polarity of a directed dependency edge between compiled units/entries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyPolarity {
    #[default]
    Positive,
    Negated,
    DeprecatedOrSuperseded,
    Uncertain,
}

impl DependencyPolarity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Positive => "positive",
            Self::Negated => "negated",
            Self::DeprecatedOrSuperseded => "deprecated_or_superseded",
            Self::Uncertain => "uncertain",
        }
    }

    pub fn try_parse_str(value: &str) -> Option<Self> {
        let normalized = value.trim().to_ascii_lowercase().replace('-', "_");
        match normalized.as_str() {
            "positive" => Some(Self::Positive),
            "negated" => Some(Self::Negated),
            "deprecated_or_superseded" => Some(Self::DeprecatedOrSuperseded),
            "uncertain" => Some(Self::Uncertain),
            _ => None,
        }
    }

    pub fn parse_str(value: &str) -> Self {
        Self::try_parse_str(value).unwrap_or_default()
    }
}

/// Runtime evaluation status for a conditional positive dependency edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConditionalEdgeStatus {
    Satisfied,
    Unsatisfied,
    Unknown,
}

impl ConditionalEdgeStatus {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Satisfied => "satisfied",
            Self::Unsatisfied => "unsatisfied",
            Self::Unknown => "unknown",
        }
    }
}

/// Provenance indicating how a compiled dependency edge target was resolved.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeResolutionSource {
    #[default]
    ExactAlias,
    NormalizedAlias,
    FuzzyAlias,
    SemanticVector,
    LlmCompiled,
}

impl EdgeResolutionSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExactAlias => "exact_alias",
            Self::NormalizedAlias => "normalized_alias",
            Self::FuzzyAlias => "fuzzy_alias",
            Self::SemanticVector => "semantic_vector",
            Self::LlmCompiled => "llm_compiled",
        }
    }

    pub fn try_parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "exact_alias" => Some(Self::ExactAlias),
            "normalized_alias" => Some(Self::NormalizedAlias),
            "fuzzy_alias" => Some(Self::FuzzyAlias),
            "semantic_vector" => Some(Self::SemanticVector),
            "llm_compiled" => Some(Self::LlmCompiled),
            _ => None,
        }
    }

    pub fn parse_str(value: &str) -> Self {
        Self::try_parse_str(value).unwrap_or_default()
    }
}

fn default_activation_confidence() -> f32 {
    0.90
}

/// Normalized entity alias belonging to a compiled WorldInfo entry or unit (`world_ir_entity_aliases`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledEntityAlias {
    pub book_name: String,
    pub uid: i64,
    #[serde(default)]
    pub unit_id: String,
    pub canonical_name: String,
    pub alias_raw: String,
    pub alias_norm: String,
    pub alias_source: String,
}

/// Resolved directed semantic dependency edge between compiled units/entries (`world_ir_dependencies`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledDependencyEdge {
    pub source_book: String,
    pub source_uid: i64,
    pub source_unit_id: String,
    pub target_book: String,
    pub target_uid: i64,
    #[serde(default)]
    pub target_unit_id: String,
    pub relation: DependencyRelation,
    #[serde(default)]
    pub polarity: DependencyPolarity,
    pub confidence: f32,
    #[serde(default = "default_activation_confidence")]
    pub activation_confidence: f32,
    #[serde(default)]
    pub activation_condition: String,
    pub resolution_source: EdgeResolutionSource,
    pub matched_mention: String,
}

impl CompiledDependencyEdge {
    /// Combined entity-resolution and activation-semantics confidence for closure gating.
    pub fn effective_closure_confidence(&self) -> f32 {
        self.confidence.min(self.activation_confidence)
    }

    /// Returns `true` when this edge is explicitly negated, deprecated/obsolete, or supersedes
    /// the target and must never be auto-expanded in dependency closure.
    pub fn is_suppressed_in_closure(&self) -> bool {
        matches!(
            self.polarity,
            DependencyPolarity::Negated | DependencyPolarity::DeprecatedOrSuperseded
        ) || matches!(self.relation, DependencyRelation::Supersedes)
    }

    /// Returns `true` when this edge carries a non-empty activation condition that must be
    /// evaluated against runtime scene state before expanding the target.
    pub fn has_activation_condition(&self) -> bool {
        !self.activation_condition.trim().is_empty()
    }

    /// Returns `true` when this edge is a high-confidence positive dependency gated by a
    /// non-empty activation condition rather than eligible for unconditional closure expansion.
    pub fn is_conditional_positive(&self) -> bool {
        !self.is_suppressed_in_closure()
            && self.polarity == DependencyPolarity::Positive
            && self.has_activation_condition()
            && self.confidence >= DEPENDENCY_CLOSURE_HIGH_CONFIDENCE
            && self.activation_confidence >= DEPENDENCY_CLOSURE_HIGH_CONFIDENCE
    }

    /// Returns `true` when this edge qualifies for deterministic unconditional automatic closure
    /// expansion. Any edge with a non-empty `activation_condition` is never auto-expanded
    /// unconditionally and instead routes to runtime condition evaluation / the Agent.
    pub fn is_auto_expandable_in_closure(&self) -> bool {
        !self.is_suppressed_in_closure()
            && self.polarity == DependencyPolarity::Positive
            && !self.has_activation_condition()
            && self.confidence >= DEPENDENCY_CLOSURE_HIGH_CONFIDENCE
            && self.activation_confidence >= DEPENDENCY_CLOSURE_HIGH_CONFIDENCE
    }

    /// Returns `true` when this edge is neither suppressed nor auto-expanded, yet has sufficient
    /// entity-resolution confidence to surface as an uncertain candidate hint for the Agent.
    pub fn is_uncertain_for_agent(&self) -> bool {
        !self.is_suppressed_in_closure()
            && !self.is_auto_expandable_in_closure()
            && self.confidence >= DEPENDENCY_UNCERTAIN_MIN_CONFIDENCE
    }
}

/// Cached multi-book mounted scope graph view (`world_ir_book_scope_views`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledBookScopeView {
    pub book_name: String,
    pub scope_hash: String,
    pub book_revision: i64,
    #[serde(default)]
    pub graph_generation: i64,
    pub graph_fingerprint: String,
    #[serde(default)]
    pub scope_books: Vec<String>,
    pub vector_linked_model_profile: String,
    pub completed_at_ms: i64,
    #[serde(default)]
    pub last_used_at_ms: i64,
}

impl CompiledBookScopeView {
    /// Returns `true` when this cached scope view represents a completed semantic graph.
    pub fn is_complete(&self) -> bool {
        !self.graph_fingerprint.is_empty() && self.completed_at_ms > 0
    }
}

/// Explicit completion state for a book's compiled semantic graph (`world_ir_book_graph_state`).
/// Atomically invalidated (by advancing `graph_generation` and clearing completion fields while
/// preserving `scope_books`) when IR rows change, and published atomically with semantic graph
/// replacement under graph-level CAS so partial failures, crashes, concurrent stale writers, or
/// v14 self-heal drops are always detected and recovered without ABA collisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledBookGraphState {
    pub book_name: String,
    pub book_revision: i64,
    #[serde(default)]
    pub graph_generation: i64,
    pub graph_fingerprint: String,
    #[serde(default)]
    pub scope_books: Vec<String>,
    pub vector_linked_model_profile: String,
    pub completed_at_ms: i64,
}

impl CompiledBookGraphState {
    /// Returns `true` when this state represents a completed semantic graph (as opposed to an
    /// invalidated tombstoned generation whose `graph_fingerprint` was cleared on IR mutation).
    pub fn is_complete(&self) -> bool {
        !self.graph_fingerprint.is_empty() && self.completed_at_ms > 0
    }
}

/// Byte-accurate provenance pointer back into a WorldInfo entry's UTF-8 `content`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceSpan {
    pub book_name: String,
    pub uid: i64,
    pub byte_start: usize,
    pub byte_end: usize,
}

impl SourceSpan {
    /// Extracts the referenced slice from `content`, returning `None` if offsets are
    /// out of bounds, inverted, or do not lie on valid UTF-8 character boundaries.
    pub fn extract_slice<'a>(&self, content: &'a str) -> Option<&'a str> {
        if self.byte_start > self.byte_end || self.byte_end > content.len() {
            return None;
        }
        if !content.is_char_boundary(self.byte_start) || !content.is_char_boundary(self.byte_end) {
            return None;
        }
        content.get(self.byte_start..self.byte_end)
    }
}

/// Entry-level compiled IR metadata (`world_compiled_entries`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledEntryRecord {
    pub book_name: String,
    pub uid: i64,
    pub content_sha256: String,
    #[serde(default)]
    pub input_fingerprint: String,
    pub ir_version: u32,
    pub role_kind: EntrySemanticRole,
    pub audience: EntryAudience,
    pub compiler_mode: CompilerSourceMode,
    pub core_card: String,
    #[serde(default)]
    pub disambiguation_hints: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guarded_external_predicate: Option<String>,
    #[serde(default)]
    pub requires_runtime_eval: bool,
    pub compiled_at_ms: i64,
}

impl CompiledEntryRecord {
    /// Derives the effective [`EntryExecutionPolicy`] from persisted IR fields and compiled units
    /// without requiring additional SQLite schema columns.
    pub fn effective_execution_policy(&self, units: &[CompiledUnit]) -> EntryExecutionPolicy {
        if self.role_kind == EntrySemanticRole::AssetComponent {
            return EntryExecutionPolicy::AssetLibrary;
        }

        let has_turn_contract = self.role_kind == EntrySemanticRole::ProceduralSkill
            && units
                .iter()
                .any(|u| u.domain_slot == "turn_contract" || u.facet == "contract");
        if has_turn_contract {
            return EntryExecutionPolicy::MandatoryConstraint;
        }

        if self.role_kind == EntrySemanticRole::Executable
            || self.requires_runtime_eval
            || self.guarded_external_predicate.is_some()
            || units.iter().any(|u| u.requires_runtime_eval)
        {
            return EntryExecutionPolicy::StateRule;
        }

        match self.role_kind {
            EntrySemanticRole::ProceduralSkill => {
                if units
                    .iter()
                    .any(|u| u.domain_slot == "gameplay_mechanics" || u.facet == "mechanics")
                {
                    EntryExecutionPolicy::MechanicsRule
                } else {
                    EntryExecutionPolicy::StyleExample
                }
            }
            EntrySemanticRole::ReferenceKnowledge => {
                if units
                    .iter()
                    .any(|u| u.domain_slot == "gameplay_mechanics" || u.facet == "mechanics")
                {
                    EntryExecutionPolicy::MechanicsRule
                } else {
                    EntryExecutionPolicy::BackgroundLore
                }
            }
            EntrySemanticRole::DeclarativeEntity => {
                if units
                    .iter()
                    .any(|u| u.domain_slot == DIRECT_LORE_DOMAIN_SLOT)
                {
                    EntryExecutionPolicy::DirectLore
                } else {
                    EntryExecutionPolicy::BackgroundLore
                }
            }
            EntrySemanticRole::Executable => EntryExecutionPolicy::StateRule,
            EntrySemanticRole::AssetComponent => EntryExecutionPolicy::AssetLibrary,
        }
    }
}

/// Structural unit compiled from a WorldInfo entry (`world_compiled_units`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledUnit {
    pub unit_id: String,
    pub book_name: String,
    pub uid: i64,
    pub content_sha256: String,
    pub unit_kind: UnitKind,
    pub facet: String,
    pub domain_slot: String,
    #[serde(default)]
    pub exclusive_group: String,
    pub title: String,
    pub compact_text: String,
    pub activation_condition: String,
    pub termination_condition: String,
    #[serde(default)]
    pub trigger_intents: Vec<String>,
    pub byte_start: usize,
    pub byte_end: usize,
    pub token_count: usize,
    #[serde(default)]
    pub requires_runtime_eval: bool,
}

impl CompiledUnit {
    /// Returns the byte-accurate `SourceSpan` pointing back into the source entry's content.
    pub fn source_span(&self) -> SourceSpan {
        SourceSpan {
            book_name: self.book_name.clone(),
            uid: self.uid,
            byte_start: self.byte_start,
            byte_end: self.byte_end,
        }
    }
}

/// Weighted relational triple extracted during compilation (`world_compiled_triples`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledTriple {
    pub book_name: String,
    pub uid: i64,
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub view_kind: TripleViewKind,
    pub unit_id: String,
    pub weight: f32,
}

/// Book-level compiled manifest summarizing domain coverage and skill slots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledBookManifest {
    pub book_name: String,
    pub book_revision: i64,
    pub book_role: String,
    pub domain_summary: String,
    #[serde(default)]
    pub skill_slots: Vec<String>,
    pub entity_count: usize,
    pub compiled_entry_count: usize,
    pub updated_at_ms: i64,
}

/// Complete compiled output for a single WorldInfo entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledEntryBundle {
    pub entry: CompiledEntryRecord,
    #[serde(default)]
    pub units: Vec<CompiledUnit>,
    #[serde(default)]
    pub triples: Vec<CompiledTriple>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enum_str_roundtrips_and_defaults_are_stable() {
        for role in [
            EntrySemanticRole::Executable,
            EntrySemanticRole::DeclarativeEntity,
            EntrySemanticRole::ProceduralSkill,
            EntrySemanticRole::ReferenceKnowledge,
            EntrySemanticRole::AssetComponent,
        ] {
            assert_eq!(EntrySemanticRole::parse_str(role.as_str()), role);
            assert_eq!(EntrySemanticRole::try_parse_str(role.as_str()), Some(role));
        }
        assert_eq!(
            EntrySemanticRole::parse_str("unknown"),
            EntrySemanticRole::DeclarativeEntity
        );

        for audience in [
            EntryAudience::Foreground,
            EntryAudience::BackgroundUpdaterOnly,
            EntryAudience::SystemOnly,
        ] {
            assert_eq!(EntryAudience::parse_str(audience.as_str()), audience);
        }

        for mode in [
            CompilerSourceMode::LocalHeuristic,
            CompilerSourceMode::LlmCompiled,
            CompilerSourceMode::AcuImported,
        ] {
            assert_eq!(CompilerSourceMode::parse_str(mode.as_str()), mode);
        }

        for kind in [
            UnitKind::EntityFacet,
            UnitKind::SkillDirective,
            UnitKind::ReferenceFact,
        ] {
            assert_eq!(UnitKind::parse_str(kind.as_str()), kind);
        }

        for view in [
            TripleViewKind::World,
            TripleViewKind::Belief,
            TripleViewKind::Development,
        ] {
            assert_eq!(TripleViewKind::parse_str(view.as_str()), view);
        }
    }

    #[test]
    fn source_span_extract_slice_validates_cjk_utf8_boundaries() {
        let content = "<外貌>拉菲有着白色长发与兔耳发饰。</外貌>";
        let start = content.find("拉菲").expect("substring present");
        let end = content.find("</外貌>").expect("closing tag present");

        let valid = SourceSpan {
            book_name: "碧蓝航线".to_string(),
            uid: 1,
            byte_start: start,
            byte_end: end,
        };
        assert_eq!(
            valid.extract_slice(content),
            Some("拉菲有着白色长发与兔耳发饰。")
        );

        // Mid-character UTF-8 byte boundary must fail safely without panicking.
        let invalid_boundary = SourceSpan {
            book_name: "碧蓝航线".to_string(),
            uid: 1,
            byte_start: start + 1,
            byte_end: end,
        };
        assert_eq!(invalid_boundary.extract_slice(content), None);

        // Inverted or out-of-bounds offsets must return None.
        let inverted = SourceSpan {
            book_name: "碧蓝航线".to_string(),
            uid: 1,
            byte_start: end,
            byte_end: start,
        };
        assert_eq!(inverted.extract_slice(content), None);

        let oob = SourceSpan {
            book_name: "碧蓝航线".to_string(),
            uid: 1,
            byte_start: 0,
            byte_end: content.len() + 1,
        };
        assert_eq!(oob.extract_slice(content), None);
    }

    #[test]
    fn ir_v5_fields_default_cleanly_from_legacy_json() {
        assert_eq!(WORLD_IR_VERSION, 11);

        let legacy_entry_json = serde_json::json!({
            "bookName": "测试书",
            "uid": 1,
            "contentSha256": "abc",
            "irVersion": 4,
            "roleKind": "declarative_entity",
            "audience": "foreground",
            "compilerMode": "local_heuristic",
            "coreCard": "card",
            "compiledAtMs": 123
        });
        let entry: CompiledEntryRecord =
            serde_json::from_value(legacy_entry_json).expect("legacy entry deserializes");
        assert!(entry.input_fingerprint.is_empty());
        assert!(!entry.requires_runtime_eval);

        let legacy_unit_json = serde_json::json!({
            "unitId": "测试书#1#u00:core",
            "bookName": "测试书",
            "uid": 1,
            "contentSha256": "abc",
            "unitKind": "entity_facet",
            "facet": "core",
            "domainSlot": "entity:core",
            "title": "标题",
            "compactText": "摘要",
            "activationCondition": "always",
            "terminationCondition": "never",
            "byteStart": 0,
            "byteEnd": 6,
            "tokenCount": 3
        });
        let unit: CompiledUnit =
            serde_json::from_value(legacy_unit_json).expect("legacy unit deserializes");
        assert!(!unit.requires_runtime_eval);
    }

    #[test]
    fn entry_execution_policy_roundtrips_aliases_and_derives_from_ir() {
        assert_eq!(
            EntryExecutionPolicy::default(),
            EntryExecutionPolicy::BackgroundLore
        );

        for (policy, aliases) in [
            (
                EntryExecutionPolicy::MandatoryConstraint,
                ["mandatory", "mandatory_constraint", "MANDATORY-CONSTRAINT"].as_slice(),
            ),
            (
                EntryExecutionPolicy::StateRule,
                ["state", "state_rule"].as_slice(),
            ),
            (
                EntryExecutionPolicy::DirectLore,
                ["direct", "direct_lore"].as_slice(),
            ),
            (
                EntryExecutionPolicy::MechanicsRule,
                ["mechanics", "mechanics_rule"].as_slice(),
            ),
            (
                EntryExecutionPolicy::BackgroundLore,
                ["background", "background_lore"].as_slice(),
            ),
            (
                EntryExecutionPolicy::StyleExample,
                ["style", "style_example"].as_slice(),
            ),
            (
                EntryExecutionPolicy::AssetLibrary,
                ["asset", "asset_library"].as_slice(),
            ),
        ] {
            assert_eq!(
                EntryExecutionPolicy::try_parse_str(policy.as_str()),
                Some(policy)
            );
            assert_eq!(EntryExecutionPolicy::parse_str(policy.as_str()), policy);
            for alias in aliases {
                assert_eq!(
                    EntryExecutionPolicy::try_parse_str(alias),
                    Some(policy),
                    "alias `{alias}` should parse to {policy:?}"
                );
            }
            let serialized = serde_json::to_string(&policy).expect("serialize policy");
            let deserialized: EntryExecutionPolicy =
                serde_json::from_str(&serialized).expect("deserialize policy");
            assert_eq!(deserialized, policy);
        }
        assert_eq!(EntryExecutionPolicy::try_parse_str("unknown"), None);
        assert_eq!(
            EntryExecutionPolicy::parse_str("unknown"),
            EntryExecutionPolicy::BackgroundLore
        );

        let make_rec =
            |role_kind: EntrySemanticRole, requires_runtime_eval: bool| CompiledEntryRecord {
                book_name: "Book".to_string(),
                uid: 1,
                content_sha256: "sha".to_string(),
                input_fingerprint: "fp".to_string(),
                ir_version: WORLD_IR_VERSION,
                role_kind,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: "card".to_string(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                requires_runtime_eval,
                compiled_at_ms: 1,
            };
        let make_unit = |unit_kind: UnitKind, facet: &str, domain_slot: &str| CompiledUnit {
            unit_id: format!("Book#1#u00:{facet}"),
            book_name: "Book".to_string(),
            uid: 1,
            content_sha256: "sha".to_string(),
            unit_kind,
            facet: facet.to_string(),
            domain_slot: domain_slot.to_string(),
            exclusive_group: String::new(),
            title: "t".to_string(),
            compact_text: "c".to_string(),
            activation_condition: String::new(),
            termination_condition: String::new(),
            trigger_intents: Vec::new(),
            byte_start: 0,
            byte_end: 1,
            token_count: 1,
            requires_runtime_eval: false,
        };

        assert_eq!(
            make_rec(EntrySemanticRole::AssetComponent, false).effective_execution_policy(&[]),
            EntryExecutionPolicy::AssetLibrary
        );
        assert_eq!(
            make_rec(EntrySemanticRole::Executable, false).effective_execution_policy(&[]),
            EntryExecutionPolicy::StateRule
        );
        assert_eq!(
            make_rec(EntrySemanticRole::DeclarativeEntity, true).effective_execution_policy(&[]),
            EntryExecutionPolicy::StateRule
        );
        assert_eq!(
            make_rec(EntrySemanticRole::DeclarativeEntity, false).effective_execution_policy(&[
                make_unit(UnitKind::EntityFacet, "core", "entity:core")
            ]),
            EntryExecutionPolicy::BackgroundLore
        );
        assert_eq!(
            make_rec(EntrySemanticRole::DeclarativeEntity, false).effective_execution_policy(&[
                make_unit(UnitKind::EntityFacet, "core", DIRECT_LORE_DOMAIN_SLOT)
            ]),
            EntryExecutionPolicy::DirectLore
        );
        assert_eq!(
            make_rec(EntrySemanticRole::DeclarativeEntity, true).effective_execution_policy(&[
                make_unit(UnitKind::EntityFacet, "core", DIRECT_LORE_DOMAIN_SLOT)
            ]),
            EntryExecutionPolicy::StateRule
        );
        assert_eq!(
            make_rec(EntrySemanticRole::ProceduralSkill, false).effective_execution_policy(&[
                make_unit(UnitKind::SkillDirective, "contract", "turn_contract")
            ]),
            EntryExecutionPolicy::MandatoryConstraint
        );
        assert_eq!(
            make_rec(EntrySemanticRole::ProceduralSkill, false).effective_execution_policy(&[
                make_unit(UnitKind::SkillDirective, "mechanics", "gameplay_mechanics")
            ]),
            EntryExecutionPolicy::MechanicsRule
        );
        assert_eq!(
            make_rec(EntrySemanticRole::ProceduralSkill, false).effective_execution_policy(&[
                make_unit(UnitKind::SkillDirective, "style_rule", "prose_style")
            ]),
            EntryExecutionPolicy::StyleExample
        );
        assert_eq!(
            make_rec(EntrySemanticRole::ProceduralSkill, false).effective_execution_policy(&[
                make_unit(UnitKind::SkillDirective, "sensory_rule", "sensory_craft")
            ]),
            EntryExecutionPolicy::StyleExample
        );
    }

    #[test]
    fn dependency_relation_and_resolution_source_roundtrip_and_default_cleanly() {
        assert_eq!(
            DependencyRelation::default(),
            DependencyRelation::References
        );
        for rel in [
            DependencyRelation::Triggers,
            DependencyRelation::Requires,
            DependencyRelation::References,
            DependencyRelation::Supersedes,
        ] {
            assert_eq!(DependencyRelation::try_parse_str(rel.as_str()), Some(rel));
            assert_eq!(DependencyRelation::parse_str(rel.as_str()), rel);
            let serialized = serde_json::to_string(&rel).expect("serialize relation");
            let deserialized: DependencyRelation =
                serde_json::from_str(&serialized).expect("deserialize relation");
            assert_eq!(deserialized, rel);
        }
        assert_eq!(DependencyRelation::try_parse_str("invalid"), None);
        assert_eq!(
            DependencyRelation::parse_str("invalid"),
            DependencyRelation::References
        );

        assert_eq!(
            EdgeResolutionSource::default(),
            EdgeResolutionSource::ExactAlias
        );
        for src in [
            EdgeResolutionSource::ExactAlias,
            EdgeResolutionSource::NormalizedAlias,
            EdgeResolutionSource::FuzzyAlias,
            EdgeResolutionSource::SemanticVector,
            EdgeResolutionSource::LlmCompiled,
        ] {
            assert_eq!(EdgeResolutionSource::try_parse_str(src.as_str()), Some(src));
            assert_eq!(EdgeResolutionSource::parse_str(src.as_str()), src);
            let serialized = serde_json::to_string(&src).expect("serialize source");
            let deserialized: EdgeResolutionSource =
                serde_json::from_str(&serialized).expect("deserialize source");
            assert_eq!(deserialized, src);
        }
        assert_eq!(EdgeResolutionSource::try_parse_str("unknown"), None);
        assert_eq!(
            EdgeResolutionSource::parse_str("unknown"),
            EdgeResolutionSource::ExactAlias
        );

        const {
            assert!(DEPENDENCY_CLOSURE_HIGH_CONFIDENCE > DEPENDENCY_UNCERTAIN_MIN_CONFIDENCE);
        }
    }

    #[test]
    fn compiled_book_graph_state_camel_case_json_roundtrips() {
        let state = CompiledBookGraphState {
            book_name: "GraphBook".to_string(),
            book_revision: 7,
            graph_generation: 3,
            graph_fingerprint: "fp-sha256-graph".to_string(),
            scope_books: vec!["GraphBook".to_string(), "SiblingBook".to_string()],
            vector_linked_model_profile: "bge-m3:1024".to_string(),
            completed_at_ms: 1_700_000_123_456,
        };
        assert!(state.is_complete());

        let value = serde_json::to_value(&state).expect("serialize CompiledBookGraphState");
        assert_eq!(value["bookName"], "GraphBook");
        assert_eq!(value["bookRevision"], 7);
        assert_eq!(value["graphGeneration"], 3);
        assert_eq!(value["graphFingerprint"], "fp-sha256-graph");
        assert_eq!(
            value["scopeBooks"],
            serde_json::json!(["GraphBook", "SiblingBook"])
        );
        assert_eq!(value["vectorLinkedModelProfile"], "bge-m3:1024");
        assert_eq!(value["completedAtMs"], 1_700_000_123_456_i64);

        let decoded: CompiledBookGraphState =
            serde_json::from_value(value).expect("deserialize CompiledBookGraphState");
        assert_eq!(decoded, state);

        // Tombstoned state reports incomplete.
        let invalidated = CompiledBookGraphState {
            graph_generation: 4,
            graph_fingerprint: String::new(),
            vector_linked_model_profile: String::new(),
            completed_at_ms: 0,
            ..state.clone()
        };
        assert!(!invalidated.is_complete());
        assert!(
            !(CompiledBookGraphState {
                completed_at_ms: 0,
                ..state.clone()
            })
            .is_complete()
        );

        // Legacy JSON missing `graphGeneration` and `scopeBooks` defaults cleanly.
        let legacy_json = serde_json::json!({
            "bookName": "GraphBook",
            "bookRevision": 7,
            "graphFingerprint": "fp-legacy",
            "vectorLinkedModelProfile": "bge-m3:1024",
            "completedAtMs": 1_700_000_123_456_i64
        });
        let legacy: CompiledBookGraphState =
            serde_json::from_value(legacy_json).expect("deserialize legacy CompiledBookGraphState");
        assert_eq!(legacy.graph_generation, 0);
        assert!(legacy.scope_books.is_empty());
        assert!(legacy.is_complete());
    }

    #[test]
    fn dependency_polarity_roundtrips_and_defaults_cleanly() {
        assert_eq!(DependencyPolarity::default(), DependencyPolarity::Positive);
        for polarity in [
            DependencyPolarity::Positive,
            DependencyPolarity::Negated,
            DependencyPolarity::DeprecatedOrSuperseded,
            DependencyPolarity::Uncertain,
        ] {
            assert_eq!(
                DependencyPolarity::try_parse_str(polarity.as_str()),
                Some(polarity)
            );
            assert_eq!(DependencyPolarity::parse_str(polarity.as_str()), polarity);
            let serialized = serde_json::to_string(&polarity).expect("serialize polarity");
            let deserialized: DependencyPolarity =
                serde_json::from_str(&serialized).expect("deserialize polarity");
            assert_eq!(deserialized, polarity);
        }
        assert_eq!(
            DependencyPolarity::try_parse_str("DEPRECATED-OR-SUPERSEDED"),
            Some(DependencyPolarity::DeprecatedOrSuperseded)
        );
        assert_eq!(DependencyPolarity::try_parse_str("invalid"), None);
        assert_eq!(
            DependencyPolarity::parse_str("invalid"),
            DependencyPolarity::Positive
        );
    }

    #[test]
    fn compute_scope_hash_is_deterministic_order_invariant_and_empty_for_empty_scope() {
        assert_eq!(MAX_CACHED_SCOPE_VIEWS_PER_BOOK, 8);
        assert_eq!(compute_scope_hash(&[]), "");
        assert_eq!(compute_scope_hash(&["".to_string(), "   ".to_string()]), "");

        let single = compute_scope_hash(&["秘仪录".to_string()]);
        assert_eq!(single.len(), 64);
        assert!(
            single
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert_eq!(single, sha256_hex("秘仪录"));

        let h1 = compute_scope_hash(&[
            "BookB".to_string(),
            " BookA ".to_string(),
            "BookB".to_string(),
            "  ".to_string(),
        ]);
        let h2 = compute_scope_hash(&["BookA".to_string(), "BookB".to_string()]);
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 64);
        assert_eq!(h1, sha256_hex("BookA\nBookB"));
        assert_ne!(h1, single);
    }

    #[test]
    fn compiled_book_scope_view_camel_case_json_roundtrips() {
        let view = CompiledBookScopeView {
            book_name: "GraphBook".to_string(),
            scope_hash: compute_scope_hash(&["GraphBook".to_string(), "SiblingBook".to_string()]),
            book_revision: 12,
            graph_generation: 5,
            graph_fingerprint: "fp-sha256-scope".to_string(),
            scope_books: vec!["GraphBook".to_string(), "SiblingBook".to_string()],
            vector_linked_model_profile: "bge-m3:1024".to_string(),
            completed_at_ms: 1_700_000_555_000,
            last_used_at_ms: 1_700_000_999_000,
        };
        assert!(view.is_complete());

        let value = serde_json::to_value(&view).expect("serialize CompiledBookScopeView");
        assert_eq!(value["bookName"], "GraphBook");
        assert_eq!(value["scopeHash"], view.scope_hash);
        assert_eq!(value["bookRevision"], 12);
        assert_eq!(value["graphGeneration"], 5);
        assert_eq!(value["graphFingerprint"], "fp-sha256-scope");
        assert_eq!(
            value["scopeBooks"],
            serde_json::json!(["GraphBook", "SiblingBook"])
        );
        assert_eq!(value["vectorLinkedModelProfile"], "bge-m3:1024");
        assert_eq!(value["completedAtMs"], 1_700_000_555_000_i64);
        assert_eq!(value["lastUsedAtMs"], 1_700_000_999_000_i64);

        let decoded: CompiledBookScopeView =
            serde_json::from_value(value).expect("deserialize CompiledBookScopeView");
        assert_eq!(decoded, view);

        let incomplete = CompiledBookScopeView {
            graph_fingerprint: String::new(),
            ..view.clone()
        };
        assert!(!incomplete.is_complete());
        assert!(
            !(CompiledBookScopeView {
                completed_at_ms: 0,
                ..view.clone()
            })
            .is_complete()
        );

        let minimal_json = serde_json::json!({
            "bookName": "GraphBook",
            "scopeHash": "abc",
            "bookRevision": 1,
            "graphFingerprint": "fp",
            "vectorLinkedModelProfile": "",
            "completedAtMs": 100
        });
        let minimal: CompiledBookScopeView =
            serde_json::from_value(minimal_json).expect("deserialize minimal scope view");
        assert_eq!(minimal.graph_generation, 0);
        assert!(minimal.scope_books.is_empty());
        assert_eq!(minimal.last_used_at_ms, 0);
        assert!(minimal.is_complete());
    }

    #[test]
    fn legacy_alias_and_dependency_edge_json_default_and_closure_helpers_behave_correctly() {
        let legacy_alias_json = serde_json::json!({
            "bookName": "秘仪录",
            "uid": 1,
            "canonicalName": "月蚀仪式",
            "aliasRaw": "月蚀仪式",
            "aliasNorm": "月蚀仪式",
            "aliasSource": "comment"
        });
        let alias: CompiledEntityAlias =
            serde_json::from_value(legacy_alias_json).expect("legacy alias deserializes");
        assert!(alias.unit_id.is_empty());

        let legacy_edge_json = serde_json::json!({
            "sourceBook": "秘仪录",
            "sourceUid": 10,
            "sourceUnitId": "秘仪录#10#u00:core",
            "targetBook": "秘仪录",
            "targetUid": 20,
            "relation": "triggers",
            "confidence": 0.96,
            "resolutionSource": "exact_alias",
            "matchedMention": "月蚀仪式"
        });
        let edge: CompiledDependencyEdge =
            serde_json::from_value(legacy_edge_json).expect("legacy edge deserializes");
        assert!(edge.target_unit_id.is_empty());
        assert_eq!(edge.polarity, DependencyPolarity::Positive);
        assert!((edge.activation_confidence - 0.90).abs() < 1e-6);
        assert!(edge.activation_condition.is_empty());
        assert!((edge.effective_closure_confidence() - 0.90).abs() < 1e-6);
        assert!(!edge.is_suppressed_in_closure());
        assert!(edge.is_auto_expandable_in_closure());
        assert!(!edge.is_uncertain_for_agent());

        let negated = CompiledDependencyEdge {
            polarity: DependencyPolarity::Negated,
            activation_confidence: 0.05,
            ..edge.clone()
        };
        assert!(negated.is_suppressed_in_closure());
        assert!(!negated.is_auto_expandable_in_closure());
        assert!(!negated.is_uncertain_for_agent());

        let deprecated = CompiledDependencyEdge {
            relation: DependencyRelation::Supersedes,
            polarity: DependencyPolarity::DeprecatedOrSuperseded,
            activation_confidence: 0.05,
            ..edge.clone()
        };
        assert!(deprecated.is_suppressed_in_closure());
        assert!(!deprecated.is_auto_expandable_in_closure());
        assert!(!deprecated.is_uncertain_for_agent());

        // Supersedes relation suppresses closure even if polarity was left positive.
        let supersedes_positive = CompiledDependencyEdge {
            relation: DependencyRelation::Supersedes,
            polarity: DependencyPolarity::Positive,
            activation_confidence: 0.95,
            ..edge.clone()
        };
        assert!(supersedes_positive.is_suppressed_in_closure());
        assert!(!supersedes_positive.is_auto_expandable_in_closure());
        assert!(!supersedes_positive.is_uncertain_for_agent());

        let uncertain = CompiledDependencyEdge {
            polarity: DependencyPolarity::Uncertain,
            activation_confidence: 0.58,
            activation_condition: "传闻百年前或许有人提及过".to_string(),
            ..edge.clone()
        };
        assert!(!uncertain.is_suppressed_in_closure());
        assert!(!uncertain.is_auto_expandable_in_closure());
        assert!(uncertain.is_uncertain_for_agent());
        assert!((uncertain.effective_closure_confidence() - 0.58).abs() < 1e-6);

        let bare_prose = CompiledDependencyEdge {
            polarity: DependencyPolarity::Positive,
            activation_confidence: 0.60,
            ..edge.clone()
        };
        assert!(!bare_prose.is_suppressed_in_closure());
        assert!(!bare_prose.is_auto_expandable_in_closure());
        assert!(!bare_prose.is_conditional_positive());
        assert!(bare_prose.is_uncertain_for_agent());

        // Conditional high-confidence positive edge must NEVER auto-expand unconditionally;
        // it is flagged as `is_conditional_positive()` and routes to runtime evaluation / Agent.
        let conditional_positive = CompiledDependencyEdge {
            polarity: DependencyPolarity::Positive,
            activation_confidence: 0.95,
            activation_condition: "只有在满月之夜".to_string(),
            ..edge.clone()
        };
        assert!(conditional_positive.has_activation_condition());
        assert!(!conditional_positive.is_suppressed_in_closure());
        assert!(!conditional_positive.is_auto_expandable_in_closure());
        assert!(conditional_positive.is_conditional_positive());
        assert!(conditional_positive.is_uncertain_for_agent());

        // Whitespace-only activation condition is treated as unconditional.
        let whitespace_cond = CompiledDependencyEdge {
            activation_condition: "   \t ".to_string(),
            ..edge.clone()
        };
        assert!(!whitespace_cond.has_activation_condition());
        assert!(whitespace_cond.is_auto_expandable_in_closure());
        assert!(!whitespace_cond.is_conditional_positive());

        let below_min = CompiledDependencyEdge {
            confidence: 0.40,
            activation_confidence: 0.60,
            ..edge
        };
        assert!(!below_min.is_suppressed_in_closure());
        assert!(!below_min.is_auto_expandable_in_closure());
        assert!(!below_min.is_conditional_positive());
        assert!(!below_min.is_uncertain_for_agent());
    }

    #[test]
    fn conditional_edge_status_roundtrips_snake_case_and_as_str() {
        for (status, expected) in [
            (ConditionalEdgeStatus::Satisfied, "satisfied"),
            (ConditionalEdgeStatus::Unsatisfied, "unsatisfied"),
            (ConditionalEdgeStatus::Unknown, "unknown"),
        ] {
            assert_eq!(status.as_str(), expected);
            let serialized = serde_json::to_string(&status).expect("serialize status");
            assert_eq!(serialized, format!("\"{expected}\""));
            let deserialized: ConditionalEdgeStatus =
                serde_json::from_str(&serialized).expect("deserialize status");
            assert_eq!(deserialized, status);
        }
    }
}
