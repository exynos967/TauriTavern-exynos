//! Storage-side on-demand indexed retrieval, native SillyTavern activation guards,
//! `/regex/flags` & selective secondary-key matching, active-corpus IDF semantic scoring,
//! multi-facet convergence, local PPR associative recall, and candidate slate assembly.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::errors::ApplicationError;
use crate::services::embedding_service::{EmbeddingService, EmbeddingSourceContext};
use crate::services::world_info_engine_service::entry_vector_hash;
use tt_domain::errors::DomainError;
use tt_domain::macro_engine::{MAX_EXPANDED_TEXT_BYTES, MacroEngine};
use tt_domain::models::world_info::compiler::local_compiler::PROSE_PROFILE_CUES;
use tt_domain::models::world_info::compiler::{
    CompiledBookGraphState, CompiledBookManifest, CompiledBookScopeView, CompiledDependencyEdge,
    CompiledEntityAlias, CompiledEntryRecord, CompiledTriple, CompiledUnit, EntryAudience,
    EntrySemanticRole, KeyQuality, PprConfig, PprEdge, UnitKind, WORLD_IR_VERSION, classify_key,
    compute_scope_hash, deduplicate_skill_units, has_dynamic_ejs_logic, is_generic_everyday_term,
    run_personalized_pagerank, split_compound_world_key, strip_acu_meta_comment,
};
use tt_domain::models::world_info::matcher::{
    GreenLightConfig, GreenLightScanContext, build_native_entry_scan_haystack,
    entry_has_activate_decorator, entry_passes_constant_activation_guards,
    entry_passes_native_activation_guards, entry_passes_probability_roll,
    entry_passes_secondary_selective_gate, match_single_world_key, resolve_native_entry_scan_depth,
};
use tt_domain::models::world_info::{SelectiveLogic, WorldBookMeta, WorldBookScope};
use tt_ports::repositories::vector_repository::{
    LocalEmbeddingModel, VectorRepository, VectorScope,
};
use tt_ports::repositories::world_compiler_repository::{
    BookIrFreshnessSummary, CompiledUnitFtsHit, WorldCompilerRepository,
};
use tt_ports::repositories::world_info_repository::WorldEntryHeader;

use super::super::llm_client::sanitize_error_for_log;
use super::super::offline_compiler::{
    CompileBooksOptions, compute_unit_vector_hash, unit_vector_collection_id,
};
use super::super::{WorldCompilerService, now_epoch_ms};
use super::admission::{
    DYNAMIC_EJS_RUNTIME_MARKER, ReconstructionPlan, is_candidate_admissible, is_character_unit,
    is_compressed_unit,
};
use super::signals::{
    ASCII_STOP_WORDS, CJK_STOP_NGRAMS, QuerySignals, SYNTHETIC_FACET_INTENT_LABELS,
    TurnContinuityMode, build_source_fts_terms, build_source_fts_terms_for_turn,
    contains_any_boundary_cue, contains_any_cue, contains_cjk, extract_meaningful_terms,
    is_cjk_char, is_cjk_hard_function_char, is_pure_minimal_continuation_ack,
    is_verbatim_detail_question, split_cjk_content_chunks,
};
use super::{PlannedWorldContextRequest, WorldCompilerTurnTrace};

pub(super) const DEFAULT_SENSORY_EXCLUSIVE_GROUP: &str = "skill:sensory_craft";
pub(super) const LARGE_CONSTANT_ENCYCLOPEDIA_TOKEN_THRESHOLD: usize = 450;
pub(super) const COARSE_PREFILTER_UNIT_THRESHOLD: usize = 250;
pub(super) const FTS_SEARCH_LIMIT: usize = 60;
const SOURCE_FTS_SEARCH_LIMIT: usize = 24;
pub(super) const BASELINE_SLOT_LIMIT_PER_SLOT: usize = 64;
pub(super) const GIANT_ENTRY_UNIT_THRESHOLD: usize = 24;
pub(super) const GIANT_ENTRY_INITIAL_UNITS: usize = 16;
pub(super) const GIANT_ENTRY_MATCHED_UNITS_CAP: usize = 16;
pub(super) const COARSE_FTS_HYDRATE_MAX_ENTRIES: usize = 20;
pub(super) const COARSE_FTS_HYDRATE_SCAN_UNITS_PER_ENTRY: usize = 40;
pub(super) const COARSE_FTS_HYDRATE_MAX_SIBLINGS_PER_ENTRY: usize = 3;
pub(super) const COARSE_MAX_PINNED_TURN_CONTRACT_UNITS: usize = 24;
pub(super) const COARSE_MAX_MECHANICS_ENTRIES: usize = 30;
pub(super) const COARSE_MAX_QUARANTINED_ENTRIES: usize = 40;
pub(super) const COARSE_MAX_CONSTANT_UNITS: usize = 40;
pub(super) const COARSE_MAX_SENSORY_CONSTANT_UNITS: usize = 12;
pub(super) const COARSE_MAX_SENSORY_UNITS_ORDINARY: usize = 4;
pub(super) const COARSE_MAX_SENSORY_UNITS_FOCUSED: usize = 36;
pub(super) const COARSE_MAX_EXACT_SENSORY_UNITS_PER_ENTRY: usize = 4;
pub(super) const COARSE_MAX_ANCHOR_UNITS: usize = 60;
pub(super) const COARSE_MAX_TRIPLE_EXPANSION_UNITS: usize = 60;
pub(super) const LOCAL_PPR_MAX_ACTIVE_TRIPLES: usize = 2000;
pub(super) const LOCAL_PPR_MAX_BRIDGE_TRIPLES: usize = 500;
const COARSE_HYDRATE_MAX_EXACT_NON_SENSORY: usize = 80;
const COARSE_HYDRATE_MAX_EXACT_SENSORY: usize = 40;
const COARSE_HYDRATE_MAX_ANCHOR_ENTRIES: usize = 40;
const COARSE_HYDRATE_MAX_VECTOR_ENTRIES: usize = 32;
pub(super) const MAX_CONTRACT_CROSS_REF_ENTRIES: usize = 16;
const GLOBAL_COMPACT_TURN_CONTRACT_MAX_TOKENS: usize = 320;
const VECTOR_RECALL_MIN_SCORE: f32 = 0.35;
pub(super) const ZERO_HIT_RESCUE_MIN_RAW_VECTOR_SCORE: f32 = 0.30;
const VECTOR_RECALL_STRONG_SCORE: f32 = 0.55;
const VECTOR_RECALL_GLOBAL_SKILL_SCORE: f32 = 0.72;
const VECTOR_STEPPED_EXPANSION_CAP: usize = 256;
const RRF_K: f32 = 60.0;
const RRF_SCORE_SCALE: f32 = 9.0;

#[derive(Debug, Clone, Default)]
pub(super) struct HybridVectorHits {
    pub(super) unit_hits: HashMap<String, (usize, f32)>,
    pub(super) entry_hits: HashMap<EntryKey, (usize, f32)>,
}

#[derive(Debug, Clone)]
pub(super) struct AgentHybridUnitHit {
    pub(super) unit: CompiledUnit,
    pub(super) score: f32,
    pub(super) via_fts: bool,
    pub(super) via_vector: bool,
    pub(super) has_source_window: bool,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ResolvedVectorHit {
    pub(super) rank: usize,
    pub(super) score: f32,
    pub(super) is_direct_unit: bool,
}

#[derive(Debug, Clone, Default)]
struct HybridVectorRecallOutput {
    hits: HybridVectorHits,
    unit_hit_entries: HashSet<EntryKey>,
    unit_to_entry: HashMap<String, EntryKey>,
    loaded_units: HashMap<String, CompiledUnit>,
    background_vector_sync_queued: Vec<String>,
    max_raw_vector_score: f32,
    max_raw_vector_score_by_book: HashMap<String, f32>,
}

impl HybridVectorRecallOutput {
    fn retain_eligible(&mut self, ineligible_entries: &HashSet<EntryKey>) {
        if ineligible_entries.is_empty() {
            return;
        }
        self.hits
            .entry_hits
            .retain(|key, _| !ineligible_entries.contains(key));
        self.unit_hit_entries
            .retain(|key| !ineligible_entries.contains(key));
        let unit_to_entry = &self.unit_to_entry;
        self.hits.unit_hits.retain(|unit_id, _| {
            unit_to_entry
                .get(unit_id)
                .is_none_or(|key| !ineligible_entries.contains(key))
        });
        self.unit_to_entry
            .retain(|_, key| !ineligible_entries.contains(key));
        self.loaded_units
            .retain(|_, unit| !ineligible_entries.contains(&(unit.book_name.clone(), unit.uid)));
    }
}

fn clamp_vector_top_k(top_k: usize) -> usize {
    top_k.clamp(8, 128)
}

fn clamp_vector_min_score(min_score: f32) -> f32 {
    if min_score.is_finite() {
        min_score.clamp(0.10, 0.90)
    } else {
        VECTOR_RECALL_MIN_SCORE
    }
}

const HEADER_SENSORY_CUES: &[&str] = &[
    "感官",
    "五感",
    "描写",
    "nsfw",
    "sensory",
    "tactile",
    "atmosphere",
];

// Pure document-structure metadata words excluded from book-local co-occurrence vocabularies
// so generic section headings never falsely trigger a sensory book.
const GENERIC_BOOK_STRUCTURAL_TERMS: &[&str] = &[
    "总纲", "细则", "模块", "指南", "法则", "模板", "说明", "触发", "通用", "基础", "进阶", "附注",
    "前言", "目录", "概览", "规范", "要求", "原则", "参考", "示例", "核心", "正文", "条目",
    "overview", "guide", "module", "template", "general", "basic", "section", "notes",
];

const GENERIC_DISMISSAL_BACKREF_CUES: &[&str] = &[
    "刚才", "刚刚", "那个", "这个", "上面", "前面", "之前", "earlier", "previous", "that",
];

// Pure natural-language everyday Chinese locative suffixes (`<noun> + <locative>` like `"桌下"`,
// `"门后"`, `"屋里"`) that form ordinary spatial phrases rather than domain-specific terms.
const CJK_LOCATIVE_SUFFIXES: &[char] =
    &['上', '下', '里', '内', '外', '中', '前', '后', '旁', '边'];

// Single-character generic Chinese footwear head roots (`<mod/verb> + 鞋/靴` in 2-3 char compounds
// such as `"运动鞋"`, `"帆布鞋"`, `"脱鞋"`, `"短靴"`), neutral limb roots (`手X`/`脚X` 2-char
// compounds such as `"手腕"`, `"脚踝"`), and everyday degree+breath 2-char verbs (e.g. `"深吸"`).
const CJK_EVERYDAY_FOOTWEAR_SUFFIXES: &[char] = &['鞋', '靴'];
const CJK_EVERYDAY_LIMB_PREFIXES: &[char] = &['手', '脚'];
const CJK_EVERYDAY_BREATH_MODIFIERS: &[char] = &['深', '轻', '缓', '重', '大', '长'];
const CJK_EVERYDAY_BREATH_VERBS: &[char] = &['吸', '呼', '喘'];

// Domain-agnostic sensory/descriptive focus cues (avoiding bare `"闻"` which false-matches
// `"听闻"`/`"新闻"`/`"传闻"`).
const GENERIC_SENSORY_FOCUS_CUES_CJK: &[&str] = &[
    "气味",
    "轻嗅",
    "细嗅",
    "嗅着",
    "嗅到",
    "嗅觉",
    "轻闻",
    "细闻",
    "深闻",
    "嗅闻",
    "闻着",
    "闻到",
    "闻了",
    "闻一",
    "闻味",
    "闻气",
    "凑近闻",
    "描写",
    "细描",
    "特写",
    "微距",
    "感官",
    "五感",
    "触感",
    "质感",
];

const GENERIC_SENSORY_FOCUS_CUES_ASCII: &[&str] = &["sensory", "scent", "smell", "tactile"];

pub(super) const BASE_CANDIDATE_SLATE_CAP: usize = 26;
const BASE_CORE_SKILL_SLOTS: usize = 10;
const BASE_TURN_CONTRACT_RESERVED: usize = 6;
const BASE_MECHANICS_RESERVED: usize = 6;
const BASE_SENSORY_FOCUSED_SLOTS: usize = 6;

/// Budget-adaptive candidate slate limits replacing rigid global caps so large context windows
/// scale candidate capacity smoothly while compact budgets stay tightly focused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::services::world_compiler_service) struct AdaptiveSlateLimits {
    pub(in crate::services::world_compiler_service) candidate_slate: usize,
    pub(in crate::services::world_compiler_service) core_skill_slots: usize,
    pub(in crate::services::world_compiler_service) turn_contract_reserved: usize,
    pub(in crate::services::world_compiler_service) mechanics_reserved: usize,
    pub(in crate::services::world_compiler_service) sensory_focused_slots: usize,
    pub(in crate::services::world_compiler_service) sensory_ordinary_slots: usize,
    pub(in crate::services::world_compiler_service) default_exact_key_per_entry: usize,
}

impl AdaptiveSlateLimits {
    pub(in crate::services::world_compiler_service) fn for_budget(budget: usize) -> Self {
        if budget <= 4_000 {
            Self {
                candidate_slate: BASE_CANDIDATE_SLATE_CAP,
                core_skill_slots: BASE_CORE_SKILL_SLOTS,
                turn_contract_reserved: BASE_TURN_CONTRACT_RESERVED,
                mechanics_reserved: BASE_MECHANICS_RESERVED,
                sensory_focused_slots: BASE_SENSORY_FOCUSED_SLOTS,
                sensory_ordinary_slots: 2,
                default_exact_key_per_entry: 4,
            }
        } else {
            let candidate_slate = (budget / 140).clamp(BASE_CANDIDATE_SLATE_CAP, 256);
            let scale = |base: usize, cap: usize| -> usize {
                base.saturating_mul(candidate_slate)
                    .div_ceil(BASE_CANDIDATE_SLATE_CAP)
                    .clamp(base, cap)
            };
            Self {
                candidate_slate,
                core_skill_slots: scale(BASE_CORE_SKILL_SLOTS, 64),
                turn_contract_reserved: scale(BASE_TURN_CONTRACT_RESERVED, 24),
                mechanics_reserved: scale(BASE_MECHANICS_RESERVED, 32),
                sensory_focused_slots: scale(BASE_SENSORY_FOCUSED_SLOTS, 32),
                sensory_ordinary_slots: 2,
                default_exact_key_per_entry: scale(4, 24),
            }
        }
    }
}

pub(super) type EntryKey = (String, i64);
pub(super) type SpecificKeyHitMap = HashMap<EntryKey, SpecificKeyMatch>;
pub(super) type AmbiguousKeyHitMap = HashMap<EntryKey, Vec<String>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum CandidateReason {
    ExactKey,
    AmbiguousKey,
    LexicalFts,
    VectorSemantic,
    IntentOverlap,
    PprGraph,
    DependencyClosure,
    BookSkill,
    ConstantPrior,
}

impl CandidateReason {
    pub(super) const fn tag(self) -> &'static str {
        match self {
            Self::ExactKey => "EXACT_KEY",
            Self::AmbiguousKey => "AMBIGUOUS_KEY_QUARANTINED",
            Self::LexicalFts => "LEXICAL_FTS",
            Self::VectorSemantic => "VECTOR_SEMANTIC",
            Self::IntentOverlap => "INTENT_OVERLAP",
            Self::PprGraph => "PPR_GRAPH",
            Self::DependencyClosure => "DEPENDENCY_CLOSURE",
            Self::BookSkill => "BOOK_SKILL",
            Self::ConstantPrior => "CONSTANT_PRIOR",
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct CandidateEval {
    pub(super) unit: CompiledUnit,
    pub(super) entry: CompiledEntryRecord,
    pub(super) source_constant: bool,
    pub(super) source_mandatory_active: bool,
    pub(super) source_contract_referenced: bool,
    pub(super) source_positive_selective_passed: bool,
    pub(super) source_is_global_scope: bool,
    pub(super) procedural_supplement: bool,
    pub(super) entry_total_tokens: usize,
    pub(super) has_anchor_overlap: bool,
    pub(super) reasons: Vec<CandidateReason>,
    pub(super) matched_specific_keys: Vec<String>,
    pub(super) matched_current_user_keys: Vec<String>,
    pub(super) matched_cont_prev_user_keys: Vec<String>,
    pub(super) matched_ambiguous_keys: Vec<String>,
    pub(super) score: f32,
    pub(super) lexical_evidence: f32,
    pub(super) has_strong_specific_lexical_evidence: bool,
    pub(super) ppr_score: f32,
    pub(super) corroborating_hint_hits: usize,
    pub(super) multi_facet_converged: bool,
}

impl CandidateEval {
    pub(super) fn has_reason(&self, target: CandidateReason) -> bool {
        self.reasons.contains(&target)
    }

    pub(super) fn push_reason(&mut self, reason: CandidateReason) {
        if !self.reasons.contains(&reason) {
            self.reasons.push(reason);
        }
    }

    pub(super) fn is_quarantined_ambiguous(&self) -> bool {
        self.has_reason(CandidateReason::AmbiguousKey)
            && !self.has_reason(CandidateReason::ExactKey)
            && !self.source_mandatory_active
    }

    /// Returns `true` when this quarantined candidate matched at least one inherently specific
    /// keyword (`classify_key(key, 1, 1) == KeyQuality::Specific`) that was only downgraded to
    /// `AmbiguousKey` because multiple corpus entries share that keyword (high document
    /// frequency), as opposed to intrinsically ambiguous single-char or everyday generic
    /// stop-word bombs (`黑`, `手`, `风`, `night`, etc.).
    pub(super) fn is_shared_specific_ambiguous(&self) -> bool {
        self.is_quarantined_ambiguous()
            && self
                .matched_ambiguous_keys
                .iter()
                .any(|k| classify_key(k, 1, 1) == KeyQuality::Specific)
    }

    pub(super) fn is_sensory_skill(&self) -> bool {
        is_sensory_skill_unit(&self.unit)
    }

    pub(super) fn is_core_book_skill(&self) -> bool {
        is_gameplay_mechanics_unit(&self.unit)
            || is_turn_contract_unit(&self.unit)
            || is_style_rule_unit(&self.unit)
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct SpecificKeyMatch {
    pub(super) keys: Vec<String>,
    pub(super) current_user_keys: Vec<String>,
    pub(super) cont_prev_user_keys: Vec<String>,
    pub(super) weight: f32,
}

/// Stored IR uses prose_style as a catch-all for otherwise unclassified procedures.
/// Only named style profiles compete by default; an author's group always takes precedence.
pub(super) fn effective_exclusive_group<'a>(
    unit: &'a CompiledUnit,
    header: Option<&WorldEntryHeader>,
) -> &'a str {
    if unit.exclusive_group == "skill:prose_style"
        && is_style_rule_unit(unit)
        && let Some(header) = header
        && header.inclusion_group.trim().is_empty()
    {
        // A mixed book's name is not evidence that every named entry is a style alternative.
        let comment = strip_acu_meta_comment(&header.comment);
        let label = if comment.trim().is_empty() {
            &unit.book_name
        } else {
            &comment
        };
        if !contains_any_boundary_cue(&label.to_lowercase(), PROSE_PROFILE_CUES) {
            return "";
        }
    }
    &unit.exclusive_group
}

pub(super) struct AuthoritativeExclusivityIndex {
    pub(super) entry_groups: HashMap<EntryKey, Vec<String>>,
    pub(super) default_sensory_slot_entries: HashSet<EntryKey>,
}

impl AuthoritativeExclusivityIndex {
    pub(super) fn from_raw_units(
        raw_fg_units: &[CompiledUnit],
        header_by_key: &HashMap<EntryKey, WorldEntryHeader>,
    ) -> Self {
        let mut index = Self {
            entry_groups: HashMap::new(),
            default_sensory_slot_entries: HashSet::new(),
        };
        index.ingest_units(raw_fg_units, header_by_key);
        index
    }

    pub(super) fn ingest_units(
        &mut self,
        units: &[CompiledUnit],
        header_by_key: &HashMap<EntryKey, WorldEntryHeader>,
    ) {
        let mut non_default_sensory_slot_entries = HashSet::<EntryKey>::new();
        for unit in units {
            if unit.exclusive_group.is_empty() {
                continue;
            }
            let entry_key = (unit.book_name.clone(), unit.uid);
            let group = effective_exclusive_group(unit, header_by_key.get(&entry_key));
            if group.is_empty() {
                continue;
            }
            let groups = self.entry_groups.entry(entry_key.clone()).or_default();
            if !groups.iter().any(|g| g == group) {
                groups.push(group.to_string());
                groups.sort();
            }
            if group == DEFAULT_SENSORY_EXCLUSIVE_GROUP {
                let has_no_explicit_group = header_by_key
                    .get(&entry_key)
                    .is_some_and(|hdr| hdr.inclusion_group.trim().is_empty());
                if has_no_explicit_group && is_sensory_skill_unit(unit) {
                    self.default_sensory_slot_entries.insert(entry_key);
                } else {
                    non_default_sensory_slot_entries.insert(entry_key);
                }
            }
        }
        for key in non_default_sensory_slot_entries {
            self.default_sensory_slot_entries.remove(&key);
        }
    }

    pub(super) fn conflicts(&self, group: &str, winner: &EntryKey, candidate: &EntryKey) -> bool {
        if group == DEFAULT_SENSORY_EXCLUSIVE_GROUP
            && self.default_sensory_slot_entries.contains(winner)
            && self.default_sensory_slot_entries.contains(candidate)
        {
            winner.0 != candidate.0
        } else {
            winner != candidate
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct ActiveCorpusTermIdf {
    total_active_entries: usize,
    entry_df: HashMap<String, usize>,
}

impl ActiveCorpusTermIdf {
    pub(super) fn weight(&self, term_lower: &str) -> f32 {
        if self.total_active_entries < 6 {
            return 1.0;
        }
        let Some(&df) = self.entry_df.get(term_lower) else {
            return 1.0;
        };
        if df == 0 {
            return 1.0;
        }
        let n = self.total_active_entries as f32;
        let df_f = df.min(self.total_active_entries) as f32;
        let ratio = df_f / n;
        if ratio >= 0.40 || (df >= 10 && ratio >= 0.25) {
            return 0.12;
        }
        let raw_idf = ((n + 1.0) / (df_f + 0.5)).ln();
        let max_idf = ((n + 1.0) / 1.5).ln().max(1.0);
        let normalized = (raw_idf / max_idf).clamp(0.0, 1.0);
        (0.18 + 1.10 * normalized * normalized).clamp(0.15, 1.28)
    }
}

#[derive(Default)]
pub(super) struct NativeActivationContext {
    pub(super) config: GreenLightConfig,
    pub(super) scan: GreenLightScanContext,
    pub(super) macros: MacroEngine,
}

impl NativeActivationContext {
    pub(super) fn from_request(req: &PlannedWorldContextRequest) -> Self {
        let mut config = req
            .green_light_config
            .clone()
            .unwrap_or_else(|| GreenLightConfig {
                case_sensitive: false,
                match_whole_words: false,
                ..Default::default()
            });
        for forced in &req.forced_refs {
            config.forced_refs.insert(forced.clone());
        }

        let scan = req.scan_context.clone().unwrap_or_else(|| {
            let mut messages: Vec<String> = req
                .chat_history
                .iter()
                .map(|(_, content)| content.clone())
                .collect();
            if !req.user_input.is_empty() {
                messages.push(req.user_input.clone());
            }
            GreenLightScanContext {
                total_chat_messages: req.chat_history.len() + 1,
                messages,
                ..Default::default()
            }
        });

        let macros = req.macro_engine.clone().unwrap_or_default();
        Self {
            config,
            scan,
            macros,
        }
    }
}

pub(super) struct NativeHeaderGateResult {
    pub(super) ineligible_entries: HashSet<EntryKey>,
    pub(super) mandatory_active_entries: HashSet<EntryKey>,
    pub(super) contract_referenced_entries: HashSet<EntryKey>,
    pub(super) selective_passed_entries: HashSet<EntryKey>,
    pub(super) header_background_keys: HashSet<EntryKey>,
    pub(super) header_system_keys: HashSet<EntryKey>,
}

#[derive(Debug, Clone)]
pub(super) struct UncertainDependencyHint {
    pub(super) edge: CompiledDependencyEdge,
    pub(super) reason: &'static str,
}

pub(super) struct IndexedRetrievalState {
    pub(super) manifests: Vec<CompiledBookManifest>,
    pub(super) use_coarse_prefilter: bool,
    pub(super) native_ctx: NativeActivationContext,
    pub(super) live_headers: Vec<WorldEntryHeader>,
    pub(super) header_by_key: HashMap<EntryKey, WorldEntryHeader>,
    pub(super) book_scope_by_name: HashMap<String, WorldBookScope>,
    pub(super) ineligible_entries: HashSet<EntryKey>,
    pub(super) mandatory_active_entries: HashSet<EntryKey>,
    pub(super) contract_referenced_entries: HashSet<EntryKey>,
    pub(super) selective_passed_entries: HashSet<EntryKey>,
    pub(super) focused_sensory_books: HashSet<String>,
    pub(super) broadly_focused_sensory_books: HashSet<String>,
    pub(super) matched_sensory_keys_by_book: HashMap<String, Vec<String>>,
    pub(super) corpus_df: HashMap<String, usize>,
    pub(super) total_fg_entries: usize,
    pub(super) entry_total_tokens_by_key: HashMap<EntryKey, usize>,
    pub(super) anchor_lowers: Vec<String>,
    pub(super) fg_entries: HashMap<EntryKey, CompiledEntryRecord>,
    pub(super) raw_fg_units: Vec<CompiledUnit>,
    pub(super) raw_units_by_entry: HashMap<EntryKey, Vec<usize>>,
    pub(super) exclusivity_index: AuthoritativeExclusivityIndex,
    pub(super) entry_specific_keys: SpecificKeyHitMap,
    pub(super) entry_ambiguous_keys: AmbiguousKeyHitMap,
    pub(super) fts_scores: HashMap<String, f32>,
    pub(super) unit_vector_hits: HashMap<String, (usize, f32)>,
    pub(super) vector_hits: HashMap<EntryKey, (usize, f32)>,
    pub(super) exact_key_ranks: HashMap<EntryKey, usize>,
    pub(super) fts_unit_ranks: HashMap<String, usize>,
    pub(super) active_term_idf: ActiveCorpusTermIdf,
    pub(super) candidates_by_id: HashMap<String, CandidateEval>,
    pub(super) unit_ids_by_entry: HashMap<EntryKey, Vec<String>>,
    pub(super) candidate_slate: Vec<CandidateEval>,
    // Optional, turn-local choices. Never part of the deterministic slate or cached prefix.
    pub(super) turn_offers: Vec<(super::agent::OfferSource, CandidateEval)>,
    pub(super) outgoing_triple_targets_by_entry: HashMap<EntryKey, Vec<String>>,
    pub(super) max_raw_vector_score: f32,
    pub(super) max_active_turn_raw_vector_score: f32,
    pub(super) compiled_aliases: Vec<CompiledEntityAlias>,
    pub(super) closure_added_entries: HashSet<EntryKey>,
    pub(super) closure_truncated: bool,
    pub(super) uncertain_dependency_hints: Vec<UncertainDependencyHint>,
    pub(super) resolved_closure_mentions: HashMap<(EntryKey, String), EntryKey>,
    pub(super) suppressed_closure_mentions: HashSet<(String, i64, String, String)>,
}

pub(super) fn is_large_constant_non_contract(cand: &CandidateEval) -> bool {
    cand.source_constant
        && !cand.source_mandatory_active
        && !is_turn_contract_unit(&cand.unit)
        && cand.unit.unit_kind != UnitKind::SkillDirective
        && cand.entry_total_tokens > LARGE_CONSTANT_ENCYCLOPEDIA_TOKEN_THRESHOLD
}

pub(super) fn has_turn_relevance_evidence(cand: &CandidateEval) -> bool {
    cand.lexical_evidence > 0.0
        || cand.ppr_score >= 0.015
        || cand.has_reason(CandidateReason::ExactKey)
        || cand.has_reason(CandidateReason::DependencyClosure)
        || cand.has_anchor_overlap
        || (cand.source_contract_referenced && !cand.is_quarantined_ambiguous())
}

pub(super) fn is_sensory_skill_unit(unit: &CompiledUnit) -> bool {
    unit.unit_kind == UnitKind::SkillDirective
        && (unit.domain_slot == "sensory_craft" || unit.facet == "sensory_rule")
}

pub(super) fn is_turn_contract_unit(unit: &CompiledUnit) -> bool {
    unit.unit_kind == UnitKind::SkillDirective
        && (unit.domain_slot == "turn_contract" || unit.facet == "contract")
}

fn entry_total_tokens_for_units(
    header_tokens: usize,
    units_token_sum: usize,
    unit_tokens: usize,
) -> usize {
    header_tokens.max(units_token_sum).max(unit_tokens)
}

fn build_entry_total_tokens_map(
    units: &[CompiledUnit],
    header_by_key: &HashMap<EntryKey, WorldEntryHeader>,
) -> HashMap<EntryKey, usize> {
    let mut map = HashMap::<EntryKey, usize>::new();
    for unit in units {
        *map.entry((unit.book_name.clone(), unit.uid)).or_insert(0) += unit.token_count;
    }
    for (entry_key, header) in header_by_key {
        if header.token_count > 0 {
            map.entry(entry_key.clone())
                .and_modify(|tot| *tot = (*tot).max(header.token_count))
                .or_insert(header.token_count);
        }
    }
    map
}

pub(super) fn is_pinned_turn_contract(
    unit: &CompiledUnit,
    source_constant: bool,
    entry_total_tokens: usize,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
) -> bool {
    book_scope_by_name
        .get(&unit.book_name)
        .is_some_and(|scope| {
            is_pinned_in_scope(
                unit,
                source_constant,
                entry_total_tokens,
                *scope == WorldBookScope::Global,
            )
        })
}

pub(super) fn is_pinned_in_scope(
    unit: &CompiledUnit,
    source_constant: bool,
    entry_total_tokens: usize,
    global: bool,
) -> bool {
    source_constant
        && is_turn_contract_unit(unit)
        && (!global
            || entry_total_tokens.max(unit.token_count) <= GLOBAL_COMPACT_TURN_CONTRACT_MAX_TOKENS)
}

pub(super) fn is_gameplay_mechanics_unit(unit: &CompiledUnit) -> bool {
    unit.unit_kind == UnitKind::SkillDirective
        && (matches!(
            unit.domain_slot.as_str(),
            "gameplay_mechanics" | "game_mechanics"
        ) || unit.facet == "mechanics")
}

pub(super) fn is_style_rule_unit(unit: &CompiledUnit) -> bool {
    unit.unit_kind == UnitKind::SkillDirective
        && !is_turn_contract_unit(unit)
        && !is_sensory_skill_unit(unit)
        && (matches!(unit.domain_slot.as_str(), "prose_backbone" | "prose_style")
            || unit.facet == "style_rule")
}

/// Similarity and synthesis both lose literal distinctions. Only short, self-contained
/// prose advice can opt in; never infer paraphrase safety from the style slot alone.
pub(super) fn is_abstract_style_advice(unit: &CompiledUnit) -> bool {
    let text = unit.compact_text.trim();
    if !is_style_rule_unit(unit)
        || unit.requires_runtime_eval
        || text.is_empty()
        || unit.byte_end.checked_sub(unit.byte_start) != Some(text.len())
        || text.trim_end_matches(['。', '.']).contains(|ch: char| {
            !(ch.is_alphabetic() || matches!(ch, ' ' | ',' | '，' | '、' | '-'))
        })
    {
        return false;
    }
    let lower = format!("{} {}", unit.title, text).to_lowercase();
    !contains_any_cue(
        &lower,
        &[
            "视角",
            "人称",
            "标点",
            "句法",
            "句式",
            "格式",
            "例句",
            "示例",
            "范文",
            "原文",
            "禁",
            "不得",
            "必须",
            "pov",
            "perspective",
            "person",
            "punctuation",
            "syntax",
            "format",
            "example",
            "verbatim",
            "never",
            "must",
            "forbid",
            "banned",
        ],
    ) && contains_any_cue(
        &text.to_lowercase(),
        &[
            "保持",
            "注重",
            "偏向",
            "侧重",
            "突出",
            "穿插",
            "倾向",
            "prefer ",
            "emphasize ",
            "favor ",
            "keep ",
        ],
    )
}

// A local always-on style charter can put its constraints after the opening examples.
// Only offer the extra sections to the planner; this never grants them admission.
fn can_offer_style_sections(
    unit: &CompiledUnit,
    constant: bool,
    global: bool,
    entry_tokens: usize,
    full_entry_allowance: usize,
) -> bool {
    constant
        && !global
        && entry_tokens <= full_entry_allowance
        && is_style_rule_unit(unit)
        && !unit.requires_runtime_eval
}

/// Returns `true` when `cand` is a non-contract `gameplay_mechanics` or `style_rule` unit from a
/// `WorldBookScope::Global` book that must prove explicit strong current-turn relevance before
/// entering the candidate slate or admission plan.
pub(super) fn is_global_gated_non_contract_skill(cand: &CandidateEval) -> bool {
    cand.source_is_global_scope
        && !is_turn_contract_unit(&cand.unit)
        && !cand.is_sensory_skill()
        && (is_gameplay_mechanics_unit(&cand.unit) || is_style_rule_unit(&cand.unit))
}

/// Domain-agnostic relevance gate for `WorldBookScope::Global` non-contract `gameplay_mechanics`
/// and `style_rule` directives. Local (`Chat` / `Persona` / `Character`) books bypass this gate.
pub(super) fn passes_global_non_contract_skill_gate(cand: &CandidateEval) -> bool {
    if !is_global_gated_non_contract_skill(cand) {
        return true;
    }
    if cand.source_mandatory_active || cand.has_reason(CandidateReason::DependencyClosure) {
        return true;
    }
    let has_primary_key_hit =
        cand.has_reason(CandidateReason::ExactKey) || !cand.matched_ambiguous_keys.is_empty();
    if cand.source_positive_selective_passed && has_primary_key_hit {
        return true;
    }
    let has_non_mundane_exact_key = cand.has_reason(CandidateReason::ExactKey)
        && cand
            .matched_specific_keys
            .iter()
            .any(|k| !is_everyday_mundane_term(k));
    if has_non_mundane_exact_key {
        return true;
    }
    cand.lexical_evidence >= 1.2 && cand.has_strong_specific_lexical_evidence
}

pub(super) fn scope_priority(scope: WorldBookScope) -> u8 {
    match scope {
        WorldBookScope::Chat => 0,
        WorldBookScope::Persona => 1,
        WorldBookScope::Character => 2,
        WorldBookScope::Global => 3,
    }
}

pub(super) fn book_scope_priority(
    book_name: &str,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
) -> u8 {
    book_scope_by_name
        .get(book_name)
        .map_or(u8::MAX, |scope| scope_priority(*scope))
}

pub(super) fn build_book_scope_by_name(
    scoped_books: &[(WorldBookScope, String)],
) -> HashMap<String, WorldBookScope> {
    let mut out = HashMap::<String, WorldBookScope>::new();
    for (scope, name) in scoped_books {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            continue;
        }
        out.entry(trimmed.to_string())
            .and_modify(|existing| {
                if scope_priority(*scope) < scope_priority(*existing) {
                    *existing = *scope;
                }
            })
            .or_insert(*scope);
    }
    out
}

pub(super) fn ordered_unique_book_names(scoped_books: &[(WorldBookScope, String)]) -> Vec<String> {
    let mut ranked: Vec<(u8, usize, &str)> = scoped_books
        .iter()
        .enumerate()
        .filter_map(|(idx, (scope, name))| {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return None;
            }
            Some((scope_priority(*scope), idx, trimmed))
        })
        .collect();
    ranked.sort_by_key(|&(priority, idx, _)| (priority, idx));

    let mut seen = HashSet::<String>::new();
    let mut out = Vec::new();
    for (_, _, name) in ranked {
        if seen.insert(name.to_string()) {
            out.push(name.to_string());
        }
    }
    out
}

fn header_is_background_only(header: &WorldEntryHeader) -> bool {
    header.comment.to_ascii_lowercase().contains("[mvu_update]")
}

fn header_is_system_only(header: &WorldEntryHeader) -> bool {
    if header.disabled {
        return true;
    }
    let comment_lower = header.comment.to_ascii_lowercase();
    comment_lower.contains("[mvu_code]")
        || comment_lower.contains("[initvar]")
        || header.comment.contains("__ACU_TEMPLATE_DATA__")
        || header.comment.contains("TavernDB-ACU-")
        || header.keys.iter().any(|k| k.contains("TavernDB-ACU-"))
}

pub(super) fn header_looks_sensory(
    header: &WorldEntryHeader,
    sensory_manifest_books: &HashSet<String>,
) -> bool {
    if sensory_manifest_books.contains(&header.book_name) {
        return true;
    }
    let combined = format!("{} {}", header.book_name, header.comment).to_lowercase();
    contains_any_cue(&combined, HEADER_SENSORY_CUES)
}

/// Returns `true` if `term` is a generic high-frequency everyday term (via `tt_domain`'s
/// `is_generic_everyday_term`) or a compact morphological everyday Chinese compound:
/// - 2-char `<cjk> + <locative>` spatial/action phrase (e.g. `"桌下"`, `"换上"`),
/// - 2-char neutral limb compound `<手|脚> + <cjk>` (e.g. `"手腕"`, `"脚踝"`),
/// - 2-3 char footwear compound ending in `鞋`/`靴` or `"靴子"`.
fn is_everyday_mundane_term(term: &str) -> bool {
    if is_generic_everyday_term(term) {
        return true;
    }
    let normalized = term.trim().to_lowercase();
    let chars: Vec<char> = normalized.chars().collect();
    if chars.len() == 2 && chars.iter().all(|&c| is_cjk_char(c)) {
        if CJK_LOCATIVE_SUFFIXES.contains(&chars[1])
            || CJK_EVERYDAY_LIMB_PREFIXES.contains(&chars[0])
            || CJK_EVERYDAY_FOOTWEAR_SUFFIXES.contains(&chars[1])
            || (chars[0] == '靴' && chars[1] == '子')
            || (CJK_EVERYDAY_BREATH_MODIFIERS.contains(&chars[0])
                && CJK_EVERYDAY_BREATH_VERBS.contains(&chars[1]))
        {
            return true;
        }
    } else if chars.len() == 3
        && chars.iter().all(|&c| is_cjk_char(c))
        && CJK_EVERYDAY_FOOTWEAR_SUFFIXES.contains(&chars[2])
    {
        return true;
    }
    false
}

/// Evaluates whether a trigger key meets the domain-agnostic high-specificity bar required to
/// wake a sensory craft book in isolation: non-empty, non-single-char, non-stopword,
/// `classify_key == Specific`, NOT an everyday mundane term (`!is_everyday_mundane_term`), low
/// cross-book DF, and either >= 2 CJK characters, a multi-word ASCII phrase with at least one
/// non-everyday word, an ASCII token >= 6 chars, or a non-broad JS regex literal.
pub(in crate::services::world_compiler_service) fn is_high_specificity_sensory_key(
    key: &str,
    df: usize,
    total_entries: usize,
) -> bool {
    let trimmed = key.trim();
    if trimmed.is_empty() || trimmed.chars().count() < 2 {
        return false;
    }
    if is_js_regex_key(trimmed) {
        return classify_key(trimmed, 1, total_entries) == KeyQuality::Specific;
    }
    if is_everyday_mundane_term(trimmed) {
        return false;
    }
    if classify_key(trimmed, df, total_entries) != KeyQuality::Specific {
        return false;
    }
    let low_df =
        df <= 2 || (total_entries >= 20 && df <= 4 && df.saturating_mul(10) <= total_entries);
    if !low_df {
        return false;
    }
    let lower = trimmed.to_lowercase();
    if CJK_STOP_NGRAMS.contains(&lower.as_str())
        || ASCII_STOP_WORDS.contains(&lower.as_str())
        || GENERIC_BOOK_STRUCTURAL_TERMS.contains(&lower.as_str())
        || is_generic_sensory_focus_term(&lower)
    {
        return false;
    }
    if contains_cjk(trimmed) {
        trimmed.chars().filter(|&c| is_cjk_char(c)).count() >= 2
    } else {
        let words: Vec<&str> = lower.split_whitespace().filter(|w| !w.is_empty()).collect();
        if words.len() >= 2 {
            let meaningful_words = words
                .iter()
                .filter(|w| {
                    w.len() >= 2 && !ASCII_STOP_WORDS.contains(*w) && !is_everyday_mundane_term(w)
                })
                .count();
            let alnum_len = lower.chars().filter(|c| c.is_ascii_alphanumeric()).count();
            meaningful_words >= 1 && alnum_len >= 5
        } else {
            lower.chars().filter(|c| c.is_ascii_alphanumeric()).count() >= 6
        }
    }
}

fn is_valid_book_vocab_term(
    term_lower: &str,
    from_key: bool,
    book_lower: &str,
    corpus_df: &HashMap<String, usize>,
    total_entries: usize,
) -> bool {
    let trimmed = term_lower.trim();
    if trimmed.is_empty()
        || (!book_lower.is_empty() && trimmed == book_lower)
        || CJK_STOP_NGRAMS.contains(&trimmed)
        || ASCII_STOP_WORDS.contains(&trimmed)
        || GENERIC_BOOK_STRUCTURAL_TERMS.contains(&trimmed)
        || SYNTHETIC_FACET_INTENT_LABELS
            .iter()
            .any(|label| label.eq_ignore_ascii_case(trimmed))
    {
        return false;
    }
    let df = corpus_df.get(trimmed).copied().unwrap_or(1);
    if total_entries >= 10 && df.saturating_mul(10) >= total_entries.saturating_mul(3) {
        return false;
    }
    if from_key {
        if contains_cjk(trimmed) {
            return trimmed.chars().count() >= 2;
        }
        let alnum_len = trimmed
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .count();
        return trimmed.chars().count() >= 2
            && alnum_len >= 3
            && !trimmed.chars().all(|c| c.is_ascii_digit());
    }
    if classify_key(trimmed, df, total_entries) != KeyQuality::Specific {
        return false;
    }
    if contains_cjk(trimmed) {
        let chars: Vec<char> = trimmed.chars().collect();
        chars.len() >= 2
            && !chars
                .first()
                .copied()
                .is_some_and(is_cjk_hard_function_char)
            && !chars.last().copied().is_some_and(is_cjk_hard_function_char)
    } else {
        let alnum_len = trimmed
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .count();
        alnum_len >= 3 && !trimmed.chars().all(|c| c.is_ascii_digit())
    }
}

fn strip_bracketed_prefixes(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut bracket_depth = 0usize;
    for ch in raw.chars() {
        match ch {
            '[' | '【' => {
                bracket_depth += 1;
                out.push(' ');
            }
            ']' | '】' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                out.push(' ');
            }
            _ if bracket_depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

fn collect_book_semantic_terms(
    raw: &str,
    from_key: bool,
    book_lower: &str,
    corpus_df: &HashMap<String, usize>,
    total_entries: usize,
    out: &mut HashSet<String>,
) {
    let cleaned = if from_key {
        raw.trim().to_string()
    } else {
        strip_bracketed_prefixes(&strip_acu_meta_comment(raw))
    };
    if cleaned.is_empty() {
        return;
    }

    let mut try_insert = |candidate: &str, candidate_from_key: bool| {
        let lower = candidate.trim().to_lowercase();
        if is_valid_book_vocab_term(
            &lower,
            candidate_from_key,
            book_lower,
            corpus_df,
            total_entries,
        ) {
            out.insert(lower);
        }
    };

    if from_key {
        try_insert(&cleaned, true);
        let cjk_only: Vec<char> = cleaned.chars().filter(|&c| is_cjk_char(c)).collect();
        if cjk_only.len() == 4 && cjk_only.len() == cleaned.chars().count() {
            let head: String = cjk_only[..2].iter().collect();
            let tail: String = cjk_only[2..].iter().collect();
            try_insert(&head, false);
            try_insert(&tail, false);
        }
        return;
    }

    let mut try_insert_derived = |candidate: &str| try_insert(candidate, false);
    let mut ascii_buf = String::new();
    let mut cjk_buf = Vec::<char>::new();
    let flush_ascii = |buf: &mut String, try_insert: &mut dyn FnMut(&str)| {
        if buf.len() >= 3 {
            try_insert(buf);
        }
        buf.clear();
    };
    let flush_cjk = |buf: &mut Vec<char>, try_insert: &mut dyn FnMut(&str)| {
        if buf.len() >= 2 {
            for chunk in split_cjk_content_chunks(buf) {
                match chunk.len() {
                    2 | 3 => {
                        let word: String = chunk.iter().collect();
                        try_insert(&word);
                    }
                    4 => {
                        let whole: String = chunk.iter().collect();
                        let head: String = chunk[..2].iter().collect();
                        let tail: String = chunk[2..].iter().collect();
                        try_insert(&whole);
                        try_insert(&head);
                        try_insert(&tail);
                    }
                    5..=6 => {
                        let whole: String = chunk.iter().collect();
                        let head: String = chunk[..2].iter().collect();
                        let tail: String = chunk[chunk.len() - 2..].iter().collect();
                        try_insert(&whole);
                        try_insert(&head);
                        try_insert(&tail);
                    }
                    _ => {
                        let head: String = chunk[..2].iter().collect();
                        let tail: String = chunk[chunk.len() - 2..].iter().collect();
                        try_insert(&head);
                        try_insert(&tail);
                    }
                }
            }
        }
        buf.clear();
    };

    for ch in cleaned.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            flush_cjk(&mut cjk_buf, &mut try_insert_derived);
            ascii_buf.push(ch);
        } else if is_cjk_char(ch) {
            flush_ascii(&mut ascii_buf, &mut try_insert_derived);
            cjk_buf.push(ch);
        } else {
            flush_ascii(&mut ascii_buf, &mut try_insert_derived);
            flush_cjk(&mut cjk_buf, &mut try_insert_derived);
        }
    }
    flush_ascii(&mut ascii_buf, &mut try_insert_derived);
    flush_cjk(&mut cjk_buf, &mut try_insert_derived);
}

fn find_term_match_span(
    text_lower: &str,
    needle: &str,
    search_from: usize,
) -> Option<(usize, usize)> {
    let tail = text_lower.get(search_from..)?;
    if contains_cjk(needle) {
        let rel = tail.find(needle)?;
        let start = search_from + rel;
        return Some((start, start + needle.len()));
    }
    let mut offset = search_from;
    while let Some(rel) = text_lower.get(offset..)?.find(needle) {
        let start = offset + rel;
        let end = start + needle.len();
        let left_ok = text_lower[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
        let right_ok = text_lower[end..]
            .chars()
            .next()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
        if left_ok && right_ok {
            return Some((start, end));
        }
        offset = end;
    }
    None
}

/// Finds greedy longest-first, mutually non-overlapping spans of distinct book vocabulary terms
/// present in `text_lower`.
fn find_non_overlapping_vocab_hits<'a>(
    text_lower: &str,
    sorted_vocab: &'a [String],
) -> Vec<(usize, usize, &'a str)> {
    let mut chosen = Vec::<(usize, usize, &'a str)>::new();
    let mut seen_terms = HashSet::<&'a str>::new();
    for term in sorted_vocab {
        if term.is_empty() || seen_terms.contains(term.as_str()) {
            continue;
        }
        let mut cursor = 0usize;
        while let Some((start, end)) = find_term_match_span(text_lower, term, cursor) {
            let overlaps = chosen.iter().any(|&(s, e, _)| start < e && s < end);
            if !overlaps {
                chosen.push((start, end, term.as_str()));
                seen_terms.insert(term.as_str());
                break;
            }
            let next_step = text_lower[start..].chars().next().map_or(1, char::len_utf8);
            cursor = start + next_step;
        }
    }
    chosen.sort_by_key(|&(start, end, _)| (start, end));
    chosen
}

fn min_char_gap_between_hits(text_lower: &str, hits: &[(usize, usize, &str)]) -> usize {
    if hits.len() < 2 {
        return usize::MAX;
    }
    let mut min_gap = usize::MAX;
    for pair in hits.windows(2) {
        let between = text_lower.get(pair[0].1..pair[1].0).unwrap_or("");
        let gap = between.chars().count();
        min_gap = min_gap.min(gap);
    }
    min_gap
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BookCooccurrenceMatch {
    None,
    /// `>= 2` non-overlapping vocab hits with `<= 1` non-everyday hit and no explicit sensory
    /// focus cue, keeping sibling non-constant everyday keys isolated.
    Narrow,
    /// `>= 2` non-overlapping vocab hits with `<= 1` non-everyday hit (or only generic sensory
    /// focus words without a domain-specific co-occurring term), promoted to broad only via a
    /// generic sensory focus cue; suppressed if a rival Global sensory book has direct high-
    /// specificity or `selective` activation.
    CuePromotedWeak,
    /// `>= 2` non-overlapping vocab hits backed by `>= 2` distinct domain-specific non-everyday
    /// terms (excluding generic sensory focus cues like `"触感"` / `"微距"` / `"特写"`).
    StrongBroad,
}

impl BookCooccurrenceMatch {
    fn is_broad(self) -> bool {
        matches!(self, Self::CuePromotedWeak | Self::StrongBroad)
    }
}

#[derive(Debug, Default)]
struct SensoryBookFocusState {
    focused_books: HashSet<String>,
    broadly_focused_books: HashSet<String>,
    matched_specific_keys_by_book: HashMap<String, Vec<String>>,
}

fn is_generic_sensory_focus_term(term_lower: &str) -> bool {
    GENERIC_SENSORY_FOCUS_CUES_CJK.contains(&term_lower)
        || GENERIC_SENSORY_FOCUS_CUES_ASCII.contains(&term_lower)
}

fn text_has_generic_sensory_focus_cue(text_lower: &str) -> bool {
    if text_lower.contains('嗅')
        || GENERIC_SENSORY_FOCUS_CUES_CJK
            .iter()
            .any(|cue| text_lower.contains(cue))
    {
        return true;
    }
    GENERIC_SENSORY_FOCUS_CUES_ASCII
        .iter()
        .any(|cue| find_term_match_span(text_lower, cue, 0).is_some())
}

fn text_has_book_cooccurrence(
    text_lower: &str,
    sorted_vocab: &[String],
    strict_assistant_mode: bool,
) -> BookCooccurrenceMatch {
    if text_lower.trim().is_empty() || sorted_vocab.is_empty() {
        return BookCooccurrenceMatch::None;
    }
    let hits = find_non_overlapping_vocab_hits(text_lower, sorted_vocab);
    if hits.len() < 2 {
        return BookCooccurrenceMatch::None;
    }
    let non_everyday_hits = hits
        .iter()
        .filter(|&&(_, _, term)| !is_everyday_mundane_term(term))
        .count();
    let domain_specific_non_everyday_hits = hits
        .iter()
        .filter(|&&(_, _, term)| {
            !is_everyday_mundane_term(term) && !is_generic_sensory_focus_term(term)
        })
        .count();
    let has_sensory_focus_cue =
        !strict_assistant_mode && text_has_generic_sensory_focus_cue(text_lower);
    if non_everyday_hits == 0 && !has_sensory_focus_cue {
        return BookCooccurrenceMatch::None;
    }
    let min_gap = min_char_gap_between_hits(text_lower, &hits);
    let passes_proximity = if strict_assistant_mode {
        (hits.len() >= 3 && min_gap <= 80) || min_gap <= 32
    } else if hits.len() >= 3 {
        true
    } else {
        let any_rich_term = hits.iter().any(|&(_, _, term)| {
            if contains_cjk(term) {
                term.chars().filter(|&c| is_cjk_char(c)).count() >= 3
            } else {
                term.chars().filter(|c| c.is_ascii_alphanumeric()).count() >= 5
            }
        });
        any_rich_term || min_gap <= 40
    };
    if !passes_proximity {
        return BookCooccurrenceMatch::None;
    }
    if domain_specific_non_everyday_hits >= 2 {
        BookCooccurrenceMatch::StrongBroad
    } else if has_sensory_focus_cue {
        BookCooccurrenceMatch::CuePromotedWeak
    } else {
        BookCooccurrenceMatch::Narrow
    }
}

/// Returns `true` when `key` appears in `haystack_lower` ONLY inside spans already covered by
/// strictly longer matched specific keys of the same book (e.g. `"手套"` inside `"半指手套"`).
fn is_key_masked_by_longer_specific_keys(
    key: &str,
    haystack_lower: &str,
    matched_specific_keys: &[String],
) -> bool {
    if matched_specific_keys.is_empty() || is_js_regex_key(key) {
        return false;
    }
    let key_lower = key.trim().to_lowercase();
    if key_lower.is_empty() {
        return false;
    }
    let covering_specs: Vec<&str> = matched_specific_keys
        .iter()
        .map(String::as_str)
        .filter(|spec| spec.len() > key_lower.len() && spec.contains(key_lower.as_str()))
        .collect();
    if covering_specs.is_empty() {
        return false;
    }

    let mut covered_spans = Vec::<(usize, usize)>::new();
    for spec in covering_specs {
        let mut cursor = 0usize;
        while let Some((start, end)) = find_term_match_span(haystack_lower, spec, cursor) {
            covered_spans.push((start, end));
            let next_step = haystack_lower[start..]
                .chars()
                .next()
                .map_or(1, char::len_utf8);
            cursor = start + next_step;
        }
    }
    if covered_spans.is_empty() {
        return false;
    }

    let mut cursor = 0usize;
    while let Some((start, end)) = find_term_match_span(haystack_lower, &key_lower, cursor) {
        let inside_longer = covered_spans
            .iter()
            .any(|&(cs, ce)| start >= cs && end <= ce);
        if !inside_longer {
            return false;
        }
        let next_step = haystack_lower[start..]
            .chars()
            .next()
            .map_or(1, char::len_utf8);
        cursor = start + next_step;
    }
    true
}

fn dismissed_clause_excludes_book(dismissed_lower: &str, sorted_vocab: &[String]) -> bool {
    if dismissed_lower.trim().is_empty() {
        return false;
    }
    if contains_any_cue(dismissed_lower, GENERIC_DISMISSAL_BACKREF_CUES) {
        return true;
    }
    !find_non_overlapping_vocab_hits(dismissed_lower, sorted_vocab).is_empty()
}

/// Pure data-driven, domain-agnostic sensory book focus gate replacing hardcoded sensual lexicons.
///
/// Determines which sensory craft books are genuinely focused in the active turn using four
/// universal statistical/structural signals:
/// 1. Explicit/native activation (`mandatory_active` or primary+`selective` gate pass);
/// 2. High-specificity trigger key hit in the active (negation-stripped) user input;
/// 3. Book-local multi-term co-occurrence (>= 2 non-overlapping distinct non-stopword semantic
///    terms drawn from the book's own entries' keys/titles/trigger_intents);
/// 4. Multi-turn continuation carryover (`TurnContinuityMode::Continuation`, blocked by
///    `TopicPivot` or matching dismissal negation clauses).
#[allow(clippy::too_many_arguments)]
fn detect_focused_sensory_books<F>(
    eligible_headers: &HashMap<EntryKey, &WorldEntryHeader>,
    hydrated_units: Option<&[CompiledUnit]>,
    sensory_manifest_books: &HashSet<String>,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    mandatory_active_entries: &HashSet<EntryKey>,
    selective_passed_entries: &HashSet<EntryKey>,
    corpus_df: &HashMap<String, usize>,
    total_fg_entries: usize,
    query_signals: &QuerySignals,
    native_ctx: &NativeActivationContext,
    native_haystack_cache: &mut HashMap<(usize, u32), (String, String)>,
    match_key: &mut F,
    diagnostics: &mut Vec<String>,
) -> SensoryBookFocusState
where
    F: FnMut(&str, &str, &str, bool, bool, &mut Vec<String>) -> bool,
{
    let mut sensory_entries_by_book = HashMap::<String, Vec<&WorldEntryHeader>>::new();
    let mut sensory_units_by_book = HashMap::<String, Vec<&CompiledUnit>>::new();
    let mut seen_entry_keys = HashSet::<EntryKey>::new();

    if let Some(units) = hydrated_units {
        for unit in units {
            if !is_sensory_skill_unit(unit) {
                continue;
            }
            sensory_units_by_book
                .entry(unit.book_name.clone())
                .or_default()
                .push(unit);
            let entry_key = (unit.book_name.clone(), unit.uid);
            if seen_entry_keys.insert(entry_key.clone())
                && let Some(header) = eligible_headers.get(&entry_key)
            {
                sensory_entries_by_book
                    .entry(unit.book_name.clone())
                    .or_default()
                    .push(header);
            }
        }
    }

    for (entry_key, header) in eligible_headers {
        let include = sensory_manifest_books.contains(&header.book_name)
            || header_looks_sensory(header, sensory_manifest_books);
        if !include || !seen_entry_keys.insert(entry_key.clone()) {
            continue;
        }
        sensory_entries_by_book
            .entry(entry_key.0.clone())
            .or_default()
            .push(header);
    }

    let mut state = SensoryBookFocusState::default();
    let mut strong_direct_focus_books = HashSet::<String>::new();
    let mut strong_broad_cooccur_books = HashSet::<String>::new();

    for (book_name, headers) in sensory_entries_by_book {
        let units = sensory_units_by_book
            .get(&book_name)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        // Helper collecting all high-specificity trigger key hits on a given `(text, lower)`.
        let mut matched_specific_keys = HashSet::<String>::new();
        let collect_high_specificity_key_hits = |text: &str,
                                                 text_lower: &str,
                                                 hits_out: &mut HashSet<String>,
                                                 match_key: &mut F,
                                                 diagnostics: &mut Vec<String>|
         -> bool {
            if text.trim().is_empty() {
                return false;
            }
            let mut any_hit = false;
            for header in &headers {
                if header.constant {
                    continue;
                }
                let case_sensitive = header
                    .case_sensitive
                    .unwrap_or(native_ctx.config.case_sensitive);
                let whole_words = header
                    .match_whole_words
                    .unwrap_or(native_ctx.config.match_whole_words);
                for raw_key in &header.keys {
                    let expanded = expand_world_key(raw_key, &native_ctx.macros);
                    for key in split_compound_world_key(expanded.as_ref()) {
                        let df = if is_js_regex_key(key) {
                            1
                        } else {
                            corpus_df.get(&key.to_lowercase()).copied().unwrap_or(1)
                        };
                        if !is_high_specificity_sensory_key(key, df, total_fg_entries) {
                            continue;
                        }
                        if match_key(
                            key,
                            text,
                            text_lower,
                            case_sensitive,
                            whole_words,
                            diagnostics,
                        ) {
                            any_hit = true;
                            if !is_js_regex_key(key) {
                                let lower = key.trim().to_lowercase();
                                if !lower.is_empty() {
                                    hits_out.insert(lower);
                                }
                            }
                        }
                    }
                }
            }
            any_hit
        };

        let active_high_spec_hit = collect_high_specificity_key_hits(
            &query_signals.active_user_text,
            &query_signals.user_lower,
            &mut matched_specific_keys,
            match_key,
            diagnostics,
        );

        let finalize_matched_keys =
            |keys: &mut HashSet<String>, map: &mut HashMap<String, Vec<String>>, name: &str| {
                if !keys.is_empty() {
                    let mut sorted: Vec<String> = keys.drain().collect();
                    sorted.sort_by(|a, b| {
                        b.chars()
                            .count()
                            .cmp(&a.chars().count())
                            .then_with(|| b.len().cmp(&a.len()))
                            .then_with(|| a.cmp(b))
                    });
                    map.insert(name.to_string(), sorted);
                }
            };

        // Rule 1a: Explicit mandatory activation (`forced_refs` / `sticky` / `@@activate`).
        let has_mandatory = headers
            .iter()
            .any(|h| mandatory_active_entries.contains(&(h.book_name.clone(), h.uid)));
        if has_mandatory {
            finalize_matched_keys(
                &mut matched_specific_keys,
                &mut state.matched_specific_keys_by_book,
                &book_name,
            );
            strong_direct_focus_books.insert(book_name.clone());
            state.broadly_focused_books.insert(book_name.clone());
            state.focused_books.insert(book_name);
            continue;
        }

        // Rule 1b: Native `selective` secondary-key gate passed with a matching primary key.
        let mut passed_selective_activation = false;
        for header in &headers {
            let entry_key = (header.book_name.clone(), header.uid);
            if !selective_passed_entries.contains(&entry_key) {
                continue;
            }
            let case_sensitive = header
                .case_sensitive
                .unwrap_or(native_ctx.config.case_sensitive);
            let whole_words = header
                .match_whole_words
                .unwrap_or(native_ctx.config.match_whole_words);
            let (scan_h, scan_hl) = if query_signals.turn_mode == TurnContinuityMode::TopicPivot {
                (
                    query_signals.active_user_text.as_str(),
                    query_signals.user_lower.as_str(),
                )
            } else {
                let (nh, nhl) =
                    get_or_build_native_entry_haystack(header, native_ctx, native_haystack_cache);
                (nh.as_str(), nhl.as_str())
            };
            let is_positive_selective = matches!(
                header.selective_logic,
                SelectiveLogic::AndAny | SelectiveLogic::AndAll
            );
            for raw_key in &header.keys {
                let expanded = expand_world_key(raw_key, &native_ctx.macros);
                for key in split_compound_world_key(expanded.as_ref()) {
                    if !match_key(
                        key,
                        scan_h,
                        scan_hl,
                        case_sensitive,
                        whole_words,
                        diagnostics,
                    ) {
                        continue;
                    }
                    if is_positive_selective {
                        passed_selective_activation = true;
                        break;
                    }
                    let df = if is_js_regex_key(key) {
                        1
                    } else {
                        corpus_df.get(&key.to_lowercase()).copied().unwrap_or(1)
                    };
                    if classify_key(key, df, total_fg_entries) == KeyQuality::Specific
                        && key.chars().count() >= 2
                    {
                        passed_selective_activation = true;
                        break;
                    }
                }
                if passed_selective_activation {
                    break;
                }
            }
            if passed_selective_activation {
                break;
            }
        }
        if passed_selective_activation {
            finalize_matched_keys(
                &mut matched_specific_keys,
                &mut state.matched_specific_keys_by_book,
                &book_name,
            );
            strong_direct_focus_books.insert(book_name.clone());
            state.broadly_focused_books.insert(book_name.clone());
            state.focused_books.insert(book_name);
            continue;
        }

        // Build book-local semantic vocabulary from this book's own entries/units.
        let book_lower = book_name.trim().to_lowercase();
        let mut vocab_set = HashSet::<String>::new();
        for header in &headers {
            for raw_key in &header.keys {
                let expanded = expand_world_key(raw_key, &native_ctx.macros);
                for key in split_compound_world_key(expanded.as_ref()) {
                    if !is_js_regex_key(key) {
                        collect_book_semantic_terms(
                            key,
                            true,
                            &book_lower,
                            corpus_df,
                            total_fg_entries,
                            &mut vocab_set,
                        );
                    }
                }
            }
            collect_book_semantic_terms(
                &header.comment,
                false,
                &book_lower,
                corpus_df,
                total_fg_entries,
                &mut vocab_set,
            );
        }
        for unit in units {
            collect_book_semantic_terms(
                &unit.title,
                false,
                &book_lower,
                corpus_df,
                total_fg_entries,
                &mut vocab_set,
            );
            for intent in &unit.trigger_intents {
                collect_book_semantic_terms(
                    intent,
                    false,
                    &book_lower,
                    corpus_df,
                    total_fg_entries,
                    &mut vocab_set,
                );
            }
        }
        let mut sorted_vocab: Vec<String> = vocab_set.into_iter().collect();
        sorted_vocab.sort_by(|a, b| {
            b.chars()
                .count()
                .cmp(&a.chars().count())
                .then_with(|| b.len().cmp(&a.len()))
                .then_with(|| a.cmp(b))
        });

        // Rule 2 (high-specificity trigger key hit) & Rule 3 (book-local multi-term
        // co-occurrence) on active (negation-stripped) user input.
        let active_cooccur =
            text_has_book_cooccurrence(&query_signals.user_lower, &sorted_vocab, false);
        if active_high_spec_hit || active_cooccur != BookCooccurrenceMatch::None {
            finalize_matched_keys(
                &mut matched_specific_keys,
                &mut state.matched_specific_keys_by_book,
                &book_name,
            );
            if active_high_spec_hit {
                strong_direct_focus_books.insert(book_name.clone());
            }
            if active_cooccur == BookCooccurrenceMatch::StrongBroad {
                strong_broad_cooccur_books.insert(book_name.clone());
            }
            if active_cooccur.is_broad() {
                state.broadly_focused_books.insert(book_name.clone());
            }
            state.focused_books.insert(book_name);
            continue;
        }

        // Rule 4: Multi-turn continuation carryover (`Continuation`, non-pivot, not dismissed).
        if query_signals.turn_mode == TurnContinuityMode::Continuation
            && !dismissed_clause_excludes_book(&query_signals.dismissed_clause_lower, &sorted_vocab)
        {
            let mut continued = false;
            let mut continued_high_spec = false;
            let mut continued_cooccur = BookCooccurrenceMatch::None;
            for (prior_text, prior_lower) in &query_signals.continuation_prior_users {
                let prior_high_spec = collect_high_specificity_key_hits(
                    prior_text,
                    prior_lower,
                    &mut matched_specific_keys,
                    match_key,
                    diagnostics,
                );
                let prior_cooccur = text_has_book_cooccurrence(prior_lower, &sorted_vocab, false);
                if prior_high_spec || prior_cooccur != BookCooccurrenceMatch::None {
                    continued = true;
                    continued_high_spec = prior_high_spec;
                    continued_cooccur = prior_cooccur;
                    break;
                }
            }
            if !continued && query_signals.allow_continuation_assistant_carryover {
                let assist_high_spec = collect_high_specificity_key_hits(
                    &query_signals.last_assistant_text,
                    &query_signals.last_assistant_lower,
                    &mut matched_specific_keys,
                    match_key,
                    diagnostics,
                );
                let assist_cooccur = text_has_book_cooccurrence(
                    &query_signals.last_assistant_lower,
                    &sorted_vocab,
                    true,
                );
                if assist_high_spec || assist_cooccur != BookCooccurrenceMatch::None {
                    continued = true;
                    continued_high_spec = assist_high_spec;
                    continued_cooccur = assist_cooccur;
                }
            }
            if continued {
                finalize_matched_keys(
                    &mut matched_specific_keys,
                    &mut state.matched_specific_keys_by_book,
                    &book_name,
                );
                if continued_high_spec {
                    strong_direct_focus_books.insert(book_name.clone());
                }
                if continued_cooccur == BookCooccurrenceMatch::StrongBroad {
                    strong_broad_cooccur_books.insert(book_name.clone());
                }
                if continued_cooccur.is_broad() {
                    state.broadly_focused_books.insert(book_name.clone());
                }
                state.focused_books.insert(book_name);
            }
        }
    }

    // Cross-book single-focus hygiene: when at least one sensory book is anchored by a direct
    // high-specificity key hit, native `selective` gate, or mandatory activation, evict rival
    // Global sensory books that only grazed in via weak `Narrow` / generic-sensory-cue
    // co-occurrence without any high-specificity key hit.
    if !strong_direct_focus_books.is_empty() {
        let suppressed_rivals: Vec<String> = state
            .focused_books
            .iter()
            .filter(|book| {
                book_scope_by_name.get(*book) == Some(&WorldBookScope::Global)
                    && !strong_direct_focus_books.contains(*book)
                    && !strong_broad_cooccur_books.contains(*book)
            })
            .cloned()
            .collect();
        for rival in suppressed_rivals {
            state.focused_books.remove(&rival);
            state.broadly_focused_books.remove(&rival);
            state.matched_specific_keys_by_book.remove(&rival);
        }
    }

    state
}

// CJK connectors / particles / structural function chars permitted immediately after a CJK
// target name in `[类别]:目标...` contract references (e.g. `[角色]:青岚雪中的信息`,
// `[角色]:青岚雪为准`, `[角色]:青岚雪的档案`) without allowing arbitrary content-character
// prefix collisions (e.g. `[角色]:青岚` must never match `[角色]:青岚雪`).
const CJK_CONTRACT_REF_RIGHT_BOUNDARY_CHARS: &[char] = &[
    '中', '的', '里', '内', '外', '上', '下', '前', '后', '间', '处', '为', '是', '在', '有', '和',
    '与', '及', '或', '等', '之', '所', '对', '向', '从', '到', '以', '按', '依', '据', '把', '被',
    '给', '让', '并', '且', '而', '就', '都', '也', '还', '仅', '只', '须', '需', '应', '可', '时',
    '若', '则', '了', '着', '过', '不', '勿', '非',
];

fn is_cjk_contract_ref_right_boundary(ch: char) -> bool {
    ch.is_whitespace()
        || ch.is_ascii_punctuation()
        || matches!(
            ch,
            '，' | '。'
                | '、'
                | '；'
                | '：'
                | '！'
                | '？'
                | '（'
                | '）'
                | '【'
                | '】'
                | '《'
                | '》'
                | '「'
                | '」'
                | '『'
                | '』'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '—'
                | '–'
                | '…'
                | '～'
                | '·'
                | '　'
        )
        || CJK_CONTRACT_REF_RIGHT_BOUNDARY_CHARS.contains(&ch)
}

fn contract_target_right_boundary_ok(target_lower: &str, after_target: &str) -> bool {
    let Some(next_ch) = after_target.chars().next() else {
        return true;
    };
    if target_lower.chars().next_back().is_some_and(is_cjk_char) {
        is_cjk_contract_ref_right_boundary(next_ch)
    } else {
        !(next_ch.is_ascii_alphanumeric() || next_ch == '_')
    }
}

/// Parses a LEADING declarative `[Category]:Target` (or `【Category】：Target`) header tag from an
/// entry comment, returning `(category_lower, full_target_lower, optional_first_token_alias_lower)`.
/// Non-leading bracket tags buried inside free-form comments are intentionally ignored.
fn parse_header_bracket_tag(comment: &str) -> Option<(String, String, Option<String>)> {
    let cleaned = strip_acu_meta_comment(comment);
    let trimmed = cleaned.trim_start();
    let open_ch = trimmed.chars().next()?;
    if !matches!(open_ch, '[' | '【') {
        return None;
    }
    let close_ch = if open_ch == '[' { ']' } else { '】' };
    let after_open = open_ch.len_utf8();
    let close_rel = trimmed[after_open..].find(close_ch)?;
    let category = trimmed[after_open..after_open + close_rel].trim();
    let cat_chars = category.chars().count();
    if !(1..=8).contains(&cat_chars)
        || category
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '[' | ']' | '【' | '】'))
    {
        return None;
    }

    let after_close = after_open + close_rel + close_ch.len_utf8();
    let rest = trimmed[after_close..].trim_start();
    let after_colon = rest
        .strip_prefix(':')
        .or_else(|| rest.strip_prefix('：'))
        .map(str::trim_start)?;

    let target_end = after_colon
        .find(|c: char| {
            matches!(
                c,
                '\n' | '\r'
                    | '，'
                    | ','
                    | '。'
                    | '！'
                    | '!'
                    | '？'
                    | '?'
                    | '；'
                    | ';'
                    | '('
                    | '（'
                    | ')'
                    | '）'
                    | '['
                    | '【'
                    | ']'
                    | '】'
                    | '|'
                    | '/'
            )
        })
        .unwrap_or(after_colon.len());
    let target = after_colon[..target_end]
        .trim()
        .trim_end_matches(['-', '–', '—', '·'])
        .trim();
    let target_chars = target.chars().count();
    if !(2..=32).contains(&target_chars) {
        return None;
    }

    let full_target_lower = target.to_lowercase();
    let first_token_alias_lower = target
        .split_whitespace()
        .next()
        .filter(|first| first.len() < target.len() && first.chars().count() >= 2)
        .map(str::to_lowercase);
    Some((
        category.to_lowercase(),
        full_target_lower,
        first_token_alias_lower,
    ))
}

#[derive(Debug, Clone)]
struct IndexedBracketTarget {
    target_lower: String,
    target_chars: usize,
    entry_keys: Vec<EntryKey>,
}

fn find_target_match_span_with_boundaries(
    text_lower: &str,
    target_lower: &str,
    search_from: usize,
) -> Option<(usize, usize)> {
    let requires_left_ascii = target_lower
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    let requires_right_ascii = target_lower
        .chars()
        .next_back()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    let mut offset = search_from;
    while let Some(rel) = text_lower.get(offset..)?.find(target_lower) {
        let start = offset + rel;
        let end = start + target_lower.len();
        let left_ok = !requires_left_ascii
            || text_lower[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
        let right_ok = !requires_right_ascii
            || text_lower[end..]
                .chars()
                .next()
                .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
        if left_ok && right_ok {
            return Some((start, end));
        }
        let step = text_lower[start..].chars().next().map_or(1, char::len_utf8);
        offset = start + step;
    }
    None
}

fn collect_all_target_match_spans(text_lower: &str, target_lower: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    if text_lower.is_empty() || target_lower.is_empty() {
        return spans;
    }
    let mut cursor = 0usize;
    while let Some((start, end)) =
        find_target_match_span_with_boundaries(text_lower, target_lower, cursor)
    {
        spans.push((start, end));
        let step = text_lower[start..].chars().next().map_or(1, char::len_utf8);
        cursor = start + step;
    }
    spans
}

fn scan_contract_text_for_bracket_refs(
    text_lower: &str,
    source_entry_key: &EntryKey,
    targets_by_category: &HashMap<String, HashMap<char, Vec<IndexedBracketTarget>>>,
    matched_targets: &mut HashMap<(String, String), Option<EntryKey>>,
) {
    let mut cursor = 0usize;
    while let Some(open_rel) = text_lower[cursor..].find(['[', '【']) {
        let open_pos = cursor + open_rel;
        let Some(open_ch) = text_lower[open_pos..].chars().next() else {
            break;
        };
        let close_ch = if open_ch == '[' { ']' } else { '】' };
        let after_open = open_pos + open_ch.len_utf8();
        let Some(close_rel) = text_lower[after_open..].find(close_ch) else {
            cursor = after_open;
            continue;
        };
        let inner = &text_lower[after_open..after_open + close_rel];
        let has_nested_open = inner.contains(['[', '【']);
        let after_close = after_open + close_rel + close_ch.len_utf8();
        let next_cursor = if has_nested_open {
            after_open
        } else {
            after_close
        };

        let category_lower = inner.trim();
        let cat_chars = category_lower.chars().count();
        if !has_nested_open
            && (1..=8).contains(&cat_chars)
            && !category_lower.chars().any(char::is_whitespace)
            && let Some(by_first_char) = targets_by_category.get(category_lower)
        {
            let rest = text_lower[after_close..].trim_start();
            if let Some(tail) = rest
                .strip_prefix(':')
                .or_else(|| rest.strip_prefix('：'))
                .map(str::trim_start)
                && let Some(first_ch) = tail.chars().next()
                && let Some(candidates) = by_first_char.get(&first_ch)
            {
                // `candidates` is pre-sorted strictly longest-first. A real longer CJK-ending
                // indexed target matching as a prefix of `tail` always takes precedence over
                // truncating at a CJK connector char (e.g. `[角色]:青山和也档案` must never fall
                // back to `[角色]:青山`).
                let mut best: Option<&IndexedBracketTarget> = None;
                for cand in candidates {
                    let Some(after) = tail.strip_prefix(&cand.target_lower) else {
                        continue;
                    };
                    if contract_target_right_boundary_ok(&cand.target_lower, after) {
                        best = Some(cand);
                        break;
                    }
                    if cand
                        .target_lower
                        .chars()
                        .next_back()
                        .is_some_and(is_cjk_char)
                    {
                        break;
                    }
                }
                if let Some(best) = best {
                    if best.entry_keys.len() == 1 {
                        let target_key = &best.entry_keys[0];
                        if target_key != source_entry_key {
                            matched_targets.insert(
                                (category_lower.to_string(), best.target_lower.clone()),
                                Some(target_key.clone()),
                            );
                        }
                    } else if best.entry_keys.len() > 1 {
                        // Ambiguous duplicate `(category, target)` headers: never boost,
                        // but preserve the longer target for dialogue substring masking.
                        matched_targets
                            .entry((category_lower.to_string(), best.target_lower.clone()))
                            .or_insert(None);
                    }
                }
            }
        }

        cursor = next_cursor;
    }
}

fn index_eligible_bracket_targets(
    live_headers: &[WorldEntryHeader],
    ineligible_entries: &HashSet<EntryKey>,
) -> HashMap<String, HashMap<char, Vec<IndexedBracketTarget>>> {
    let mut exact_entries = HashMap::<(String, String), Vec<EntryKey>>::new();
    let mut alias_entries = HashMap::<(String, String), Vec<EntryKey>>::new();
    let mut seen_indexed_headers = HashSet::<EntryKey>::new();

    for header in live_headers {
        if header.disabled {
            continue;
        }
        let entry_key = (header.book_name.clone(), header.uid);
        if ineligible_entries.contains(&entry_key)
            || !seen_indexed_headers.insert(entry_key.clone())
        {
            continue;
        }
        let Some((cat_lower, full_target_lower, first_token_alias_lower)) =
            parse_header_bracket_tag(&header.comment)
        else {
            continue;
        };
        exact_entries
            .entry((cat_lower.clone(), full_target_lower))
            .or_default()
            .push(entry_key.clone());
        if let Some(alias_lower) = first_token_alias_lower {
            alias_entries
                .entry((cat_lower, alias_lower))
                .or_default()
                .push(entry_key);
        }
    }

    if exact_entries.is_empty() {
        return HashMap::new();
    }

    let mut targets_by_category =
        HashMap::<String, HashMap<char, Vec<IndexedBracketTarget>>>::new();
    let mut insert_indexed_target =
        |cat_lower: String, target_lower: String, entry_keys: Vec<EntryKey>| {
            let Some(first_ch) = target_lower.chars().next() else {
                return;
            };
            let target_chars = target_lower.chars().count();
            targets_by_category
                .entry(cat_lower)
                .or_default()
                .entry(first_ch)
                .or_default()
                .push(IndexedBracketTarget {
                    target_lower,
                    target_chars,
                    entry_keys,
                });
        };

    for ((cat_lower, target_lower), entry_keys) in &exact_entries {
        insert_indexed_target(cat_lower.clone(), target_lower.clone(), entry_keys.clone());
    }
    for ((cat_lower, alias_lower), entry_keys) in alias_entries {
        if !exact_entries.contains_key(&(cat_lower.clone(), alias_lower.clone())) {
            insert_indexed_target(cat_lower, alias_lower, entry_keys);
        }
    }

    for by_first_char in targets_by_category.values_mut() {
        for list in by_first_char.values_mut() {
            list.sort_by(|a, b| {
                b.target_chars
                    .cmp(&a.target_chars)
                    .then_with(|| b.target_lower.len().cmp(&a.target_lower.len()))
                    .then_with(|| a.target_lower.cmp(&b.target_lower))
            });
        }
    }

    targets_by_category
}

fn mask_target_occurrences_in_text(text_lower: &str, targets_desc: &[String]) -> String {
    if text_lower.is_empty() || targets_desc.is_empty() {
        return text_lower.to_string();
    }
    let mut masked = text_lower.to_string();
    for target in targets_desc {
        if target.is_empty() {
            continue;
        }
        let spans = collect_all_target_match_spans(&masked, target);
        if spans.is_empty() {
            continue;
        }
        // Merge overlapping/adjacent spans and replace each covered span with a single space so
        // surrounding CJK characters never fuse into spurious n-grams.
        let mut merged = Vec::<(usize, usize)>::new();
        for (start, end) in spans {
            if let Some(last) = merged.last_mut()
                && start <= last.1
            {
                last.1 = last.1.max(end);
            } else {
                merged.push((start, end));
            }
        }
        let mut out = String::with_capacity(masked.len());
        let mut cursor = 0usize;
        for (start, end) in merged {
            out.push_str(&masked[cursor..start]);
            out.push(' ');
            cursor = end;
        }
        out.push_str(&masked[cursor..]);
        masked = out;
    }
    masked
}

/// Identifies eligible leading `[Category]:Target` entries whose target name appears in the active
/// dialogue window ONLY inside strictly longer real same-category sibling targets (e.g.
/// `[角色]:青山` appearing exclusively inside `[角色]:青山和也`), returning:
/// - `shadowed_entries`: covering longer targets (longest-first) per shadowed `EntryKey`, used to
///   mask spurious target-substring grazes out of lexical/FTS scoring while preserving independent
///   body/hint evidence.
/// - `shadowed_ppr_entities`: shorter target strings shadowed in every category where they
///   appeared, so `build_ppr_seeds` does not falsely seed `e:<shorter_target>`.
fn find_shadowed_shorter_bracket_entries(
    live_headers: &[WorldEntryHeader],
    ineligible_entries: &HashSet<EntryKey>,
    query_signals: &QuerySignals,
) -> (HashMap<EntryKey, Vec<String>>, HashSet<String>) {
    let mention_haystack_lower = if query_signals.turn_mode == TurnContinuityMode::TopicPivot {
        query_signals.user_lower.as_str()
    } else {
        query_signals.recent_scan_lower.as_str()
    };
    if mention_haystack_lower.trim().is_empty() {
        return (HashMap::new(), HashSet::new());
    }

    let targets_by_category = index_eligible_bracket_targets(live_headers, ineligible_entries);
    if targets_by_category.is_empty() {
        return (HashMap::new(), HashSet::new());
    }

    let mut shadowed_entries = HashMap::<EntryKey, Vec<String>>::new();
    let mut shadowed_targets = HashSet::<String>::new();
    let mut unshadowed_targets = HashSet::<String>::new();

    for by_first_char in targets_by_category.values() {
        let mut present: Vec<(&IndexedBracketTarget, Vec<(usize, usize)>)> = Vec::new();
        for target in by_first_char.values().flatten() {
            let spans =
                collect_all_target_match_spans(mention_haystack_lower, &target.target_lower);
            if !spans.is_empty() {
                present.push((target, spans));
            }
        }
        if present.len() < 2 {
            for (target, _) in present {
                unshadowed_targets.insert(target.target_lower.clone());
            }
            continue;
        }

        for (short_idx, (short, short_spans)) in present.iter().enumerate() {
            let mut covering_longer_targets = Vec::<String>::new();
            let mut covering_spans = Vec::<(usize, usize)>::new();
            let mut longer_entry_keys = HashSet::<&EntryKey>::new();

            for (long_idx, (long, long_spans)) in present.iter().enumerate() {
                if short_idx == long_idx
                    || long.target_chars <= short.target_chars
                    || !long.target_lower.contains(&short.target_lower)
                {
                    continue;
                }
                if short.entry_keys.len() == 1
                    && long.entry_keys.len() == 1
                    && long.entry_keys[0] == short.entry_keys[0]
                {
                    continue;
                }
                covering_longer_targets.push(long.target_lower.clone());
                covering_spans.extend(long_spans.iter().copied());
                longer_entry_keys.extend(long.entry_keys.iter());
            }

            if covering_spans.is_empty() {
                unshadowed_targets.insert(short.target_lower.clone());
                continue;
            }

            let all_masked = short_spans.iter().all(|&(start, end)| {
                covering_spans
                    .iter()
                    .any(|&(cs, ce)| start >= cs && end <= ce && (ce - cs) > (end - start))
            });
            if !all_masked {
                unshadowed_targets.insert(short.target_lower.clone());
                continue;
            }

            covering_longer_targets.sort_by(|a, b| {
                b.chars()
                    .count()
                    .cmp(&a.chars().count())
                    .then_with(|| b.len().cmp(&a.len()))
                    .then_with(|| a.cmp(b))
            });
            covering_longer_targets.dedup();

            shadowed_targets.insert(short.target_lower.clone());
            for key in &short.entry_keys {
                if longer_entry_keys.contains(key) {
                    continue;
                }
                let entry = shadowed_entries.entry(key.clone()).or_default();
                for lt in &covering_longer_targets {
                    if !entry.contains(lt) {
                        entry.push(lt.clone());
                    }
                }
            }
        }
    }

    for targets in shadowed_entries.values_mut() {
        targets.sort_by(|a, b| {
            b.chars()
                .count()
                .cmp(&a.chars().count())
                .then_with(|| b.len().cmp(&a.len()))
                .then_with(|| a.cmp(b))
        });
        targets.dedup();
    }

    shadowed_targets.retain(|t| !unshadowed_targets.contains(t));
    (shadowed_entries, shadowed_targets)
}

/// Resolves declarative `[Category]:Target` explicit entry references (e.g. `[角色]:Mon3tr`,
/// `[角色]:青岚雪`, `[角色]:青山和也`) from active `turn_contract` texts:
/// - Indexes eligible headers with leading `[Category]:Target` / `【Category】：Target` tags in a
///   single pass and buckets them by `(category, first_char)` sorted longest-first.
/// - Scans active contract slices via `(category, first_char)` bucket lookup, picking the longest
///   boundary-valid real indexed target at each `[Category]:` position (so a real longer target
///   takes precedence over CJK connector-char truncation).
/// - Skips ambiguous targets resolving to `> 1` distinct eligible entries.
/// - Adds all strictly longer same-category real indexed sibling targets containing a matched
///   target (regardless of CJK connector chars such as `'和'`, `'之'`, `'中'`) as mask-only
///   entries, then matches dialogue mentions longest-first with strictly-longer span masking so a
///   shorter target only fires when mentioned independently outside longer target spans.
/// - Caps final returned / on-demand hydrated entries with `MAX_CONTRACT_CROSS_REF_ENTRIES`.
fn resolve_turn_contract_explicit_references(
    active_contract_units: &[&CompiledUnit],
    fg_entries: &HashMap<EntryKey, CompiledEntryRecord>,
    live_headers: &[WorldEntryHeader],
    ineligible_entries: &HashSet<EntryKey>,
    query_signals: &QuerySignals,
) -> Vec<EntryKey> {
    if active_contract_units.is_empty() {
        return Vec::new();
    }

    let mention_haystack_lower = if query_signals.turn_mode == TurnContinuityMode::TopicPivot {
        query_signals.user_lower.as_str()
    } else {
        query_signals.recent_scan_lower.as_str()
    };
    if mention_haystack_lower.trim().is_empty() {
        return Vec::new();
    }

    // Collect only active contract text slices that actually contain bracket delimiters.
    let mut contract_slices = Vec::<(EntryKey, &str)>::new();
    let mut seen_entry_cards = HashSet::<EntryKey>::new();
    for unit in active_contract_units {
        let source_key = (unit.book_name.clone(), unit.uid);
        for slice in [
            unit.title.as_str(),
            unit.compact_text.as_str(),
            unit.activation_condition.as_str(),
        ] {
            if slice.contains(['[', '【']) {
                contract_slices.push((source_key.clone(), slice));
            }
        }
        if seen_entry_cards.insert(source_key.clone())
            && let Some(rec) = fg_entries.get(&source_key)
            && rec.core_card.contains(['[', '【'])
        {
            contract_slices.push((source_key, rec.core_card.as_str()));
        }
    }
    if contract_slices.is_empty() {
        return Vec::new();
    }

    // Index eligible headers with leading `[Category]:Target` / `【Category】：Target` comments
    // in a single pass before bucketing by `(category, first_char)`.
    let targets_by_category = index_eligible_bracket_targets(live_headers, ineligible_entries);
    if targets_by_category.is_empty() {
        return Vec::new();
    }

    // Scan each active contract text slice via `(category, first_char)` bucket lookup.
    let mut matched_contract_targets = HashMap::<(String, String), Option<EntryKey>>::new();
    for (source_key, slice) in contract_slices {
        let slice_lower = slice.to_lowercase();
        scan_contract_text_for_bracket_refs(
            &slice_lower,
            &source_key,
            &targets_by_category,
            &mut matched_contract_targets,
        );
    }

    if matched_contract_targets.is_empty() {
        return Vec::new();
    }

    // Include ALL strictly longer same-category real indexed sibling targets containing any
    // matched target (e.g. `[角色]:青山和也` or `[角色]:青岚雪` masking `[角色]:青山` /
    // `[角色]:青岚` regardless of CJK connector chars like `'和'`, `'之'`, `'中'`, even when only
    // the shorter target was cited in the contract) as mask-only entries so dialogue mentioning
    // a real longer name never false-triggers the embedded shorter target.
    let unique_targets_snapshot: Vec<(String, String, EntryKey)> = matched_contract_targets
        .iter()
        .filter_map(|((cat, target), maybe_key)| {
            maybe_key
                .as_ref()
                .map(|k| (cat.clone(), target.clone(), k.clone()))
        })
        .collect();
    for (cat_lower, target_lower, entry_key) in unique_targets_snapshot {
        let target_chars = target_lower.chars().count();
        let Some(by_first_char) = targets_by_category.get(&cat_lower) else {
            continue;
        };
        for sibling in by_first_char.values().flatten() {
            if sibling.target_chars <= target_chars {
                continue;
            }
            if sibling.entry_keys.len() == 1 && sibling.entry_keys[0] == entry_key {
                continue;
            }
            if sibling.target_lower.contains(&target_lower) {
                matched_contract_targets
                    .entry((cat_lower.clone(), sibling.target_lower.clone()))
                    .or_insert(None);
            }
        }
    }

    // Process resolved targets in descending length order so longer matched target spans in
    // `mention_haystack_lower` mask shorter embedded substrings.
    let mut dialogue_candidates: Vec<(usize, String, String, Option<EntryKey>)> =
        matched_contract_targets
            .into_iter()
            .map(|((cat_lower, target_lower), maybe_key)| {
                let target_chars = target_lower.chars().count();
                (target_chars, target_lower, cat_lower, maybe_key)
            })
            .collect();
    dialogue_candidates.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.len().cmp(&a.1.len()))
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.3.cmp(&b.3))
    });

    let mut covered_spans = Vec::<(usize, usize)>::new();
    let mut linked = Vec::<EntryKey>::new();
    let mut seen_linked = HashSet::<EntryKey>::new();

    for (_, target_lower, _, maybe_key) in dialogue_candidates {
        let spans = collect_all_target_match_spans(mention_haystack_lower, &target_lower);
        if spans.is_empty() {
            continue;
        }
        let mut unmasked_spans = Vec::<(usize, usize)>::new();
        for (start, end) in spans {
            let masked_by_strictly_longer = covered_spans
                .iter()
                .any(|&(cs, ce)| start >= cs && end <= ce && (ce - cs) > (end - start));
            if !masked_by_strictly_longer {
                unmasked_spans.push((start, end));
            }
        }
        if unmasked_spans.is_empty() {
            continue;
        }
        covered_spans.extend(unmasked_spans);

        if let Some(entry_key) = maybe_key
            && seen_linked.insert(entry_key.clone())
        {
            linked.push(entry_key);
            if linked.len() >= MAX_CONTRACT_CROSS_REF_ENTRIES {
                break;
            }
        }
    }

    linked
}

fn expand_world_key<'a>(raw_key: &'a str, macros: &MacroEngine) -> Cow<'a, str> {
    match macros.render(raw_key, MAX_EXPANDED_TEXT_BYTES) {
        Ok(Cow::Borrowed(text)) => Cow::Borrowed(text.trim()),
        Ok(Cow::Owned(text)) => {
            let trimmed = text.trim();
            if trimmed.len() == text.len() {
                Cow::Owned(text)
            } else {
                Cow::Owned(trimmed.to_owned())
            }
        }
        Err(_) => Cow::Borrowed(raw_key.trim()),
    }
}

pub(super) fn is_js_regex_key(key: &str) -> bool {
    let Some(rest) = key.strip_prefix('/') else {
        return false;
    };
    let Some(last_slash) = rest.rfind('/') else {
        return false;
    };
    if last_slash == 0 {
        return false;
    }
    let flags = &rest[last_slash + 1..];
    flags
        .chars()
        .all(|c| matches!(c, 'i' | 'm' | 's' | 'u' | 'g'))
}

fn get_or_build_native_entry_haystack<'a>(
    header: &WorldEntryHeader,
    native_ctx: &NativeActivationContext,
    cache: &'a mut HashMap<(usize, u32), (String, String)>,
) -> &'a (String, String) {
    let effective_depth = resolve_native_entry_scan_depth(
        header.scan_depth,
        &native_ctx.config,
        native_ctx.scan.messages.len(),
        0,
    );
    cache
        .entry((effective_depth, header.match_sources_mask))
        .or_insert_with(|| {
            build_native_entry_scan_haystack(
                effective_depth,
                header.match_sources_mask,
                &native_ctx.scan,
            )
        })
}

/// Propagates dynamic EJS runtime-eval protection across whole entries so legacy or partially
/// flagged cached slices can never leak static sibling units of a dynamic EJS entry.
pub(super) fn propagate_entry_dynamic_ejs_flags(
    fg_entries: &mut HashMap<EntryKey, CompiledEntryRecord>,
    raw_fg_units: &mut [CompiledUnit],
) {
    let mut dynamic_entries = HashSet::<EntryKey>::new();
    for (key, rec) in fg_entries.iter() {
        if rec.requires_runtime_eval {
            dynamic_entries.insert(key.clone());
        }
    }
    for unit in raw_fg_units.iter() {
        if unit.requires_runtime_eval || unit.compact_text.contains(DYNAMIC_EJS_RUNTIME_MARKER) {
            dynamic_entries.insert((unit.book_name.clone(), unit.uid));
        }
    }
    if dynamic_entries.is_empty() {
        return;
    }
    for key in &dynamic_entries {
        if let Some(rec) = fg_entries.get_mut(key) {
            rec.requires_runtime_eval = true;
        }
    }
    for unit in raw_fg_units.iter_mut() {
        if dynamic_entries.contains(&(unit.book_name.clone(), unit.uid)) {
            unit.requires_runtime_eval = true;
        }
    }
}

/// Evaluates native SillyTavern activation guards (`disabled`, `@@dont_activate`, `triggers`,
/// `character_filter`, `delay`, `cooldown`), external stage hard-exclusions (`excluded_entry_refs`),
/// mandatory triggers (`forced_refs`, `@@activate`, active `sticky`), and `selective` secondary-key
/// gates across lightweight `WorldEntryHeader`s strictly using the native SillyTavern scan window
/// (`scan_depth` + `match_sources_mask`).
fn evaluate_native_header_gates(
    live_headers: &[WorldEntryHeader],
    native_ctx: &NativeActivationContext,
    excluded_entry_refs: &HashSet<String>,
    native_haystack_cache: &mut HashMap<(usize, u32), (String, String)>,
    diagnostics: &mut Vec<String>,
) -> NativeHeaderGateResult {
    let mut regex_cache = HashMap::new();
    let mut ineligible_entries = HashSet::<EntryKey>::new();
    let mut mandatory_active_entries = HashSet::<EntryKey>::new();
    let mut selective_passed_entries = HashSet::<EntryKey>::new();
    let mut header_background_keys = HashSet::<EntryKey>::new();
    let mut header_system_keys = HashSet::<EntryKey>::new();

    for header in live_headers {
        let key = (header.book_name.clone(), header.uid);
        if header_is_background_only(header) {
            header_background_keys.insert(key.clone());
            ineligible_entries.insert(key);
            continue;
        }
        if header_is_system_only(header) {
            header_system_keys.insert(key.clone());
            ineligible_entries.insert(key);
            continue;
        }
        // Named `position == 7` outlets are consumed exclusively via `{{outlet::name}}`
        // and must never duplicate into `<scene_brief>`.
        if header.position == 7 && !header.outlet_name.trim().is_empty() {
            ineligible_entries.insert(key);
            continue;
        }
        // Entries already executed & injected by another prompt stage (e.g. enabled
        // `[GENERATE:BEFORE]` / `[GENERATE:AFTER]` shortcuts) are hard-excluded before any
        // `forced_refs` / `sticky` / `@@activate` / `constant` admission path.
        if !excluded_entry_refs.is_empty()
            && excluded_entry_refs
                .contains(&format!("worldinfo:{}#{}", header.book_name, header.uid))
        {
            ineligible_entries.insert(key);
            continue;
        }

        let stub = header.to_matcher_stub();
        let is_forced = !native_ctx.config.forced_refs.is_empty()
            && native_ctx
                .config
                .forced_refs
                .contains(&(header.book_name.clone(), header.uid.to_string()));
        let timed_key = stub.timed_key();
        let is_sticky = native_ctx
            .scan
            .timed_state
            .sticky
            .get(&timed_key)
            .copied()
            .unwrap_or(0)
            > 0;
        let is_decorator_activate = entry_has_activate_decorator(&stub);
        let is_mandatory = is_forced || is_sticky || is_decorator_activate;

        // Align strictly with `matcher.rs` Pass 0 vs Pass 1:
        // - Constant (blue-light) & Pass-0 mandatory entries use `entry_passes_constant_activation_guards`
        //   (checks `disabled`, `@@dont_activate`, and non-forced `triggers`/`character_filter`;
        //   never applies `delay`/`cooldown`).
        // - Regular green-light entries use `entry_passes_native_activation_guards` (also enforces
        //   `delay`/`cooldown`) plus deterministic `entry_passes_probability_roll`.
        let passes_guards = if header.constant || is_mandatory {
            entry_passes_constant_activation_guards(
                &stub,
                &native_ctx.scan,
                &native_ctx.config,
                is_forced,
            )
        } else {
            entry_passes_native_activation_guards(
                &stub,
                &native_ctx.scan,
                &native_ctx.config,
                is_forced,
            )
        };
        if !passes_guards {
            ineligible_entries.insert(key);
            continue;
        }

        if is_mandatory {
            mandatory_active_entries.insert(key);
            continue;
        }

        if !header.constant && !entry_passes_probability_roll(&stub, &native_ctx.config) {
            ineligible_entries.insert(key);
            continue;
        }

        if !header.constant && header.selective && !header.secondary_keys.is_empty() {
            let (sel_haystack, sel_haystack_lower) =
                get_or_build_native_entry_haystack(header, native_ctx, native_haystack_cache);
            let passes_selective = entry_passes_secondary_selective_gate(
                &stub,
                sel_haystack,
                sel_haystack_lower,
                &native_ctx.config,
                &native_ctx.macros,
                &mut regex_cache,
                diagnostics,
            );
            if !passes_selective {
                ineligible_entries.insert(key);
            } else {
                selective_passed_entries.insert(key);
            }
        }
    }

    NativeHeaderGateResult {
        ineligible_entries,
        mandatory_active_entries,
        contract_referenced_entries: HashSet::new(),
        selective_passed_entries,
        header_background_keys,
        header_system_keys,
    }
}

/// Step 0: O(B) Warm Freshness Check using header-only + manifest + IR summary queries.
/// Reuses `preloaded_headers` on the hot path and only re-queries storage if stale books
fn extend_unique_books(target: &mut Vec<String>, books: &[String]) {
    for book in books {
        if !target.iter().any(|existing| existing == book) {
            target.push(book.clone());
        }
    }
}

/// actually trigger offline recompilation.
async fn ensure_books_fresh_indexed(
    service: &WorldCompilerService,
    book_names: &[String],
    preloaded_headers: Option<&[WorldEntryHeader]>,
    compile_options: &CompileBooksOptions,
    auto_vector_index_enabled: bool,
    sync_unit_vectors_inline: bool,
    trace: &mut WorldCompilerTurnTrace,
) -> Result<
    (
        Vec<WorldEntryHeader>,
        Vec<CompiledBookManifest>,
        HashSet<String>,
        HashMap<String, u64>,
    ),
    ApplicationError,
> {
    // Claim foreground embedding-model ownership BEFORE reading persisted `graph_states` /
    // `scope_views` so any concurrent background publish under an older model is strictly
    // linearized either before our SQLite read (we observe it cleanly) or after our claim (it
    // observes our newer epoch inside its per-book publish lock and aborts with 0 writes).
    let claimed_model_epochs = if auto_vector_index_enabled
        && service.vector_repository().is_some()
        && service.embedding_service().is_some()
    {
        service
            .claim_foreground_embedding_model_for_books(
                book_names,
                compile_options.local_embedding_model,
            )
            .await
    } else {
        HashMap::new()
    };

    let mut live_headers = match preloaded_headers {
        Some(headers) => {
            let allowed_books: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            headers
                .iter()
                .filter(|h| allowed_books.contains(h.book_name.as_str()))
                .cloned()
                .collect()
        }
        None => {
            service
                .world_info_repository()
                .list_entry_headers_for_books(book_names)
                .await?
        }
    };
    let mut manifests = service
        .world_compiler_repository()
        .list_book_manifests(book_names)
        .await?;
    let summaries = service
        .world_compiler_repository()
        .check_books_ir_summary(book_names)
        .await?;
    let mut graph_states = service
        .world_compiler_repository()
        .list_book_graph_states(book_names)
        .await?;

    let mut meta_by_book = HashMap::<String, WorldBookMeta>::with_capacity(book_names.len());
    for book_name in book_names {
        if let Some(meta) = service
            .world_info_repository()
            .get_world_book_meta(book_name)
            .await?
        {
            meta_by_book.insert(book_name.clone(), meta);
        }
    }

    let mut headers_by_book = HashMap::<&str, Vec<&WorldEntryHeader>>::new();
    for header in &live_headers {
        headers_by_book
            .entry(header.book_name.as_str())
            .or_default()
            .push(header);
    }
    let live_non_empty_scope: Vec<String> = book_names
        .iter()
        .filter(|name| {
            headers_by_book
                .get(name.as_str())
                .is_some_and(|h| !h.is_empty())
        })
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let active_scope_hash = compute_scope_hash(&live_non_empty_scope);
    let mut scope_views = if !active_scope_hash.is_empty() {
        service
            .world_compiler_repository()
            .list_book_scope_views(book_names, &active_scope_hash)
            .await?
    } else {
        Vec::new()
    };
    let manifests_by_book: HashMap<&str, &CompiledBookManifest> = manifests
        .iter()
        .map(|m| (m.book_name.as_str(), m))
        .collect();
    let summaries_by_book: HashMap<&str, &BookIrFreshnessSummary> = summaries
        .iter()
        .map(|s| (s.book_name.as_str(), s))
        .collect();
    let graph_states_by_book: HashMap<&str, &CompiledBookGraphState> = graph_states
        .iter()
        .map(|g| (g.book_name.as_str(), g))
        .collect();
    let scope_views_by_book: HashMap<&str, &CompiledBookScopeView> = scope_views
        .iter()
        .map(|v| (v.book_name.as_str(), v))
        .collect();

    let mut stale_books = Vec::<String>::new();
    let mut live_book_names = HashSet::<String>::new();
    for book_name in book_names {
        let meta = meta_by_book.get(book_name);
        let headers = headers_by_book
            .get(book_name.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if meta.is_some() || !headers.is_empty() {
            live_book_names.insert(book_name.clone());
        }
        let summary = summaries_by_book.get(book_name.as_str()).copied();
        let manifest = manifests_by_book.get(book_name.as_str()).copied();
        let graph_state = graph_states_by_book.get(book_name.as_str()).copied();
        let scope_view = scope_views_by_book.get(book_name.as_str()).copied();

        let is_deleted_book_with_orphans = meta.is_none()
            && headers.is_empty()
            && (summary.is_some_and(|s| s.entry_count > 0) || manifest.is_some());

        let is_emptied_book_with_orphans = meta.is_some()
            && headers.is_empty()
            && (summary.is_some_and(|s| s.entry_count > 0)
                || manifest.is_some_and(|m| {
                    m.compiled_entry_count > 0
                        || meta.is_some_and(|bm| bm.revision != m.book_revision)
                }));

        let requested_vector_profile = (auto_vector_index_enabled
            && service.vector_repository().is_some()
            && service.embedding_service().is_some())
        .then(|| {
            service
                .embedding_context(compile_options.local_embedding_model)
                .scope(&unit_vector_collection_id(book_name))
                .profile
        });

        let is_graph_state_stale = if let Some(view) = scope_view {
            let shared_intra_model_drift = graph_state.is_some_and(|state| {
                !state.is_complete()
                    || meta.is_some_and(|m| m.revision != state.book_revision)
                    || (!view.vector_linked_model_profile.is_empty()
                        && state.vector_linked_model_profile != view.vector_linked_model_profile)
                    || requested_vector_profile.as_deref().is_some_and(|req_prof| {
                        state.scope_books != live_non_empty_scope
                            && state.vector_linked_model_profile != req_prof
                    })
            });
            !view.is_complete()
                || meta.is_some_and(|m| m.revision != view.book_revision)
                || view.scope_books != live_non_empty_scope
                || shared_intra_model_drift
        } else {
            graph_state.is_none_or(|state| {
                !state.is_complete()
                    || meta.is_some_and(|m| m.revision != state.book_revision)
                    || state.scope_books != live_non_empty_scope
            })
        };

        let is_live_book_stale = !headers.is_empty()
            && (manifest.is_none()
                || meta
                    .is_some_and(|m| manifest.is_none_or(|man| m.revision != man.book_revision))
                || summary.is_none_or(|s| {
                    s.entry_count != headers.len()
                        || s.min_ir_version != WORLD_IR_VERSION
                        || s.max_ir_version != WORLD_IR_VERSION
                })
                || manifest.is_some_and(|man| {
                    headers.iter().any(|h| h.updated_at_ms > man.updated_at_ms)
                })
                || is_graph_state_stale);

        if is_deleted_book_with_orphans || is_emptied_book_with_orphans || is_live_book_stale {
            stale_books.push(book_name.clone());
        }
    }

    let mut refreshed_books = HashSet::<String>::new();
    if stale_books.is_empty() {
        if !live_non_empty_scope.is_empty() && !scope_views.is_empty() {
            let _ = service
                .world_compiler_repository()
                .touch_book_scope_views(&live_non_empty_scope, &active_scope_hash, now_epoch_ms())
                .await;
        }
    } else {
        // Compile against the full mounted `book_names` scope so stale books resolve cross-book
        // edges against already-warm siblings (which take 0 entry-body reads) and previously
        // isolated warm books expand their persisted `scope_books` cleanly on first joint plan.
        // Pass inherited `claimed_model_epochs` so a stale foreground request can NEVER re-claim
        // a newer model epoch or overwrite a newer foreground request's shared graph.
        let inherited_epochs = (!claimed_model_epochs.is_empty()).then_some(&claimed_model_epochs);
        let compile_report = service
            .compile_books_with_forced_uids_and_epochs(
                book_names,
                compile_options,
                &HashMap::new(),
                inherited_epochs,
                None,
            )
            .await?;
        trace.diagnostics.extend(compile_report.diagnostics);
        refreshed_books.extend(stale_books);

        live_headers = service
            .world_info_repository()
            .list_entry_headers_for_books(book_names)
            .await?;
        manifests = service
            .world_compiler_repository()
            .list_book_manifests(book_names)
            .await?;
        graph_states = service
            .world_compiler_repository()
            .list_book_graph_states(book_names)
            .await?;
        let post_live_books: HashSet<&str> = live_headers
            .iter()
            .map(|header| header.book_name.as_str())
            .collect();
        let live_non_empty_scope_refreshed: Vec<String> = book_names
            .iter()
            .filter(|name| post_live_books.contains(name.as_str()))
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let active_scope_hash_post = compute_scope_hash(&live_non_empty_scope_refreshed);
        scope_views = if !active_scope_hash_post.is_empty() {
            service
                .world_compiler_repository()
                .list_book_scope_views(book_names, &active_scope_hash_post)
                .await?
        } else {
            Vec::new()
        };
        for header in &live_headers {
            live_book_names.insert(header.book_name.clone());
        }
    }

    // Even when IR is already warm (no recompile needed), ensure unit-level vectors
    // (`wi_units:{book}`) are complete and stale-free for `local_embedding_model`.
    // Books already confirmed synced for `(book, model, revision, header_count)` hit the
    // completeness cache (verifying stored vector hash counts with zero SQLite unit reads,
    // zero body reads, and zero embedding calls).
    // When `sync_unit_vectors_inline == true` (offline/deterministic tests), missing/stale deltas
    // are backfilled inline; when `false` (live chat hot path), missing/stale books are queued
    // onto a deduplicated non-blocking background sync task so chat TTFT never stalls.
    if auto_vector_index_enabled
        && service.vector_repository().is_some()
        && service.embedding_service().is_some()
    {
        let mut live_header_counts = HashMap::<&str, usize>::new();
        for header in &live_headers {
            *live_header_counts
                .entry(header.book_name.as_str())
                .or_insert(0) += 1;
        }
        let manifest_rev_by_book: HashMap<&str, i64> = manifests
            .iter()
            .map(|m| (m.book_name.as_str(), m.book_revision))
            .collect();

        if sync_unit_vectors_inline {
            let inline_req_profile = service
                .embedding_context(compile_options.local_embedding_model)
                .scope("")
                .profile;
            let mut warm_books = Vec::<(String, i64, usize)>::new();
            for book_name in book_names {
                if !live_book_names.contains(book_name) || refreshed_books.contains(book_name) {
                    continue;
                }
                if let Some(&expected_epoch) = claimed_model_epochs.get(book_name)
                    && service.is_background_model_superseded_for_epoch(
                        book_name,
                        &inline_req_profile,
                        Some(expected_epoch),
                    )
                {
                    continue;
                }
                let header_count = live_header_counts
                    .get(book_name.as_str())
                    .copied()
                    .unwrap_or(0);
                let book_revision = meta_by_book
                    .get(book_name)
                    .map(|m| m.revision)
                    .or_else(|| manifest_rev_by_book.get(book_name.as_str()).copied())
                    .unwrap_or(0);
                warm_books.push((book_name.clone(), book_revision, header_count));
            }
            if !warm_books.is_empty()
                && let Err(err) = service
                    .ensure_unit_vectors_complete_for_books(
                        &warm_books,
                        compile_options.local_embedding_model,
                        &mut trace.diagnostics,
                    )
                    .await
            {
                let safe_err = sanitize_error_for_log(&err);
                trace.diagnostics.push(format!(
                    "planner step0_unit_vector_backfill_error: {safe_err}"
                ));
            }
        } else {
            let ctx = service.embedding_context(compile_options.local_embedding_model);
            let live_non_empty_scope_post: Vec<String> = book_names
                .iter()
                .filter(|name| live_header_counts.get(name.as_str()).copied().unwrap_or(0) > 0)
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let scope_views_by_book_post: HashMap<&str, &CompiledBookScopeView> = scope_views
                .iter()
                .map(|v| (v.book_name.as_str(), v))
                .collect();
            let graph_states_by_book_post: HashMap<&str, &CompiledBookGraphState> = graph_states
                .iter()
                .map(|g| (g.book_name.as_str(), g))
                .collect();
            let mut books_needing_sync = Vec::<String>::new();
            let mut seen_sync_books = HashSet::<&str>::new();
            for book_name in book_names {
                if !seen_sync_books.insert(book_name.as_str()) {
                    continue;
                }
                if refreshed_books.contains(book_name) {
                    books_needing_sync.push(book_name.clone());
                    continue;
                }
                if !live_book_names.contains(book_name) {
                    continue;
                }
                let header_count = live_header_counts
                    .get(book_name.as_str())
                    .copied()
                    .unwrap_or(0);
                let book_revision = meta_by_book
                    .get(book_name)
                    .map(|m| m.revision)
                    .or_else(|| manifest_rev_by_book.get(book_name.as_str()).copied())
                    .unwrap_or(0);
                let scope = ctx.scope(&unit_vector_collection_id(book_name));
                let graph_vector_link_missing = header_count > 0
                    && if let Some(view) = scope_views_by_book_post.get(book_name.as_str()).copied()
                    {
                        let shared_intra_profile_missing = graph_states_by_book_post
                            .get(book_name.as_str())
                            .is_some_and(|state| {
                                !state.is_complete()
                                    || state.vector_linked_model_profile != scope.profile
                            });
                        !view.is_complete()
                            || view.scope_books != live_non_empty_scope_post
                            || view.vector_linked_model_profile != scope.profile
                            || shared_intra_profile_missing
                    } else {
                        graph_states_by_book_post
                            .get(book_name.as_str())
                            .is_none_or(|state| {
                                !state.is_complete()
                                    || state.scope_books != live_non_empty_scope_post
                                    || state.vector_linked_model_profile != scope.profile
                            })
                    };
                if graph_vector_link_missing
                    || !service
                        .is_unit_vector_sync_cache_valid_on_store(
                            book_name,
                            &scope,
                            book_revision,
                            header_count,
                            &mut trace.diagnostics,
                        )
                        .await
                {
                    books_needing_sync.push(book_name.clone());
                }
            }
            if !books_needing_sync.is_empty() {
                let queued = service.schedule_background_unit_vector_sync_with_epochs(
                    &books_needing_sync,
                    book_names,
                    compile_options.local_embedding_model,
                    None,
                    Some(&claimed_model_epochs),
                    &mut trace.diagnostics,
                );
                extend_unique_books(&mut trace.background_vector_sync_queued, &queued);
            }
        }
    }

    let filtered_manifests: Vec<CompiledBookManifest> = manifests
        .into_iter()
        .filter(|m| live_book_names.contains(&m.book_name))
        .collect();

    Ok((
        live_headers,
        filtered_manifests,
        refreshed_books,
        claimed_model_epochs,
    ))
}

fn detect_hydrated_entry_drift(
    expected_keys: &[EntryKey],
    header_by_key: &HashMap<EntryKey, WorldEntryHeader>,
    compiled_by_key: &HashMap<EntryKey, CompiledEntryRecord>,
    units_by_key: &HashMap<EntryKey, Vec<CompiledUnit>>,
    already_refreshed: &HashSet<String>,
) -> (Vec<String>, HashMap<String, HashSet<i64>>) {
    let mut drifted_books = Vec::<String>::new();
    let mut seen_books = HashSet::<String>::new();
    let mut forced_uids = HashMap::<String, HashSet<i64>>::new();

    for key in expected_keys {
        if already_refreshed.contains(&key.0) {
            continue;
        }
        let Some(header) = header_by_key.get(key) else {
            continue;
        };
        let Some(rec) = compiled_by_key.get(key) else {
            if seen_books.insert(key.0.clone()) {
                drifted_books.push(key.0.clone());
            }
            forced_uids.entry(key.0.clone()).or_default().insert(key.1);
            continue;
        };

        let sha_drifted =
            !header.content_sha256.is_empty() && rec.content_sha256 != header.content_sha256;
        let version_drifted = rec.ir_version != WORLD_IR_VERSION;
        let audience_drifted = (header_is_background_only(header)
            && rec.audience != EntryAudience::BackgroundUpdaterOnly)
            || (header_is_system_only(header) && rec.audience != EntryAudience::SystemOnly);
        let unit_sha_drifted = !header.content_sha256.is_empty()
            && units_by_key.get(key).is_some_and(|units| {
                units
                    .iter()
                    .any(|u| u.content_sha256 != header.content_sha256)
            });
        let is_named_outlet = header.position == 7 && !header.outlet_name.trim().is_empty();
        let missing_units_drifted = !header.disabled
            && !is_named_outlet
            && header.token_count > 0
            && rec.audience == EntryAudience::Foreground
            && rec.role_kind != EntrySemanticRole::AssetComponent
            && rec.guarded_external_predicate.is_none()
            && units_by_key.get(key).is_none_or(|units| units.is_empty());
        let group_drifted = {
            let trimmed_group = header.inclusion_group.trim();
            !trimmed_group.is_empty()
                && units_by_key
                    .get(key)
                    .is_some_and(|units| units.iter().any(|u| u.exclusive_group != trimmed_group))
        };

        if sha_drifted
            || version_drifted
            || audience_drifted
            || unit_sha_drifted
            || missing_units_drifted
            || group_drifted
        {
            if seen_books.insert(key.0.clone()) {
                drifted_books.push(key.0.clone());
            }
            forced_uids.entry(key.0.clone()).or_default().insert(key.1);
        }
    }

    (drifted_books, forced_uids)
}

/// Runs Step 0 (O(B) warm freshness check) and Step 1 (TRUE storage-side on-demand indexed
/// retrieval, native activation guards, scoring, convergence, local PPR, and slate assembly).
///
/// On warm turns, makes ZERO calls to `list_entries_for_books`, `list_compiled_entries`,
/// `list_compiled_units`, or `list_compiled_triples`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn retrieve_and_score_candidates(
    service: &WorldCompilerService,
    req: &PlannedWorldContextRequest,
    book_names: &[String],
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    query_signals: &QuerySignals,
    budget: usize,
    has_runtime_agent: bool,
    trace: &mut WorldCompilerTurnTrace,
) -> Result<Option<IndexedRetrievalState>, ApplicationError> {
    let compile_options = CompileBooksOptions {
        sync_unit_vectors: req.auto_vector_index_enabled && req.sync_unit_vectors_inline,
        local_embedding_model: req.local_embedding_model,
        ..Default::default()
    };
    let vector_top_k = clamp_vector_top_k(req.vector_top_k);
    let vector_min_score = clamp_vector_min_score(req.vector_min_score);

    let (mut live_headers, mut manifests, mut refreshed_books, claimed_model_epochs) =
        ensure_books_fresh_indexed(
            service,
            book_names,
            req.preloaded_headers.as_deref().map(Vec::as_slice),
            &compile_options,
            req.auto_vector_index_enabled,
            req.sync_unit_vectors_inline,
            trace,
        )
        .await?;
    trace.total_source_entries = live_headers.len();

    if live_headers.is_empty() {
        return Ok(None);
    }

    let mut total_compiled_units = service
        .world_compiler_repository()
        .count_compiled_units_for_books(book_names)
        .await?;

    let native_ctx = NativeActivationContext::from_request(req);
    let mut regex_cache = HashMap::new();
    let mut native_haystack_cache = HashMap::<(usize, u32), (String, String)>::new();

    let mut gate_result = evaluate_native_header_gates(
        &live_headers,
        &native_ctx,
        &req.excluded_entry_refs,
        &mut native_haystack_cache,
        &mut trace.diagnostics,
    );

    let mut header_by_key: HashMap<EntryKey, WorldEntryHeader> = live_headers
        .iter()
        .map(|h| ((h.book_name.clone(), h.uid), h.clone()))
        .collect();

    let use_small_corpus_exact = total_compiled_units <= COARSE_PREFILTER_UNIT_THRESHOLD
        && live_headers.len() <= COARSE_PREFILTER_UNIT_THRESHOLD;

    // Fetch FTS hits (compact + source FTS5) and unit-level dense vector semantic hits
    // concurrently, then extend diagnostics in deterministic (FTS -> vector) order.
    let (vector_query_text, vector_query_used_history) = build_vector_query_text(query_signals);
    let mut fts_diags = Vec::<String>::new();
    let mut vec_diags = Vec::<String>::new();
    let (
        (mut fts_hits, mut fts_scores, mut fts_ordered_ids, mut source_compact_overrides),
        mut hybrid_vector_out,
    ) = tokio::join!(
        run_indexed_fts_search(
            service,
            query_signals,
            &req.active_anchors,
            book_names,
            &header_by_key,
            &gate_result.ineligible_entries,
            &mut fts_diags,
        ),
        query_vector_recall_hybrid_internal(
            service,
            book_names,
            &vector_query_text,
            req.local_embedding_model,
            vector_top_k,
            vector_min_score,
            req.auto_vector_index_enabled,
            req.sync_unit_vectors_inline,
            Some(&claimed_model_epochs),
            &header_by_key,
            &gate_result.ineligible_entries,
            &mut vec_diags,
        ),
    );
    trace.diagnostics.extend(fts_diags);
    trace.diagnostics.extend(vec_diags);
    extend_unique_books(
        &mut trace.background_vector_sync_queued,
        &hybrid_vector_out.background_vector_sync_queued,
    );
    trace.unit_vector_hits_count = hybrid_vector_out.hits.unit_hits.len();

    let (
        fg_entries,
        raw_fg_units,
        raw_units_by_entry,
        exclusivity_index,
        active_units,
        entry_specific_keys,
        entry_ambiguous_keys,
        focused_sensory_books,
        broadly_focused_sensory_books,
        matched_sensory_keys_by_book,
        corpus_df,
        total_fg_entries,
        local_ppr_triples,
        use_coarse_prefilter,
    ) = if use_small_corpus_exact {
        let mut all_keys: Vec<EntryKey> = live_headers
            .iter()
            .map(|h| (h.book_name.clone(), h.uid))
            .collect();
        let mut compiled_entries = service
            .world_compiler_repository()
            .list_compiled_entries_for_keys(&all_keys)
            .await?;
        let mut compiled_by_key: HashMap<EntryKey, CompiledEntryRecord> = compiled_entries
            .drain(..)
            .map(|rec| ((rec.book_name.clone(), rec.uid), rec))
            .collect();
        let mut hydrated_units = service
            .world_compiler_repository()
            .list_compiled_units_for_entries(&all_keys)
            .await?;
        let mut units_by_key = group_units_by_key(&hydrated_units);

        // Defense-in-depth drift check for synthetic in-memory mutations or persisted unit
        // structural drift without revision bump: target only drifted UIDs to bypass Warm No-Op
        // without forcing full-book body reads for untouched entries.
        let (drifted_books, forced_uids) = detect_hydrated_entry_drift(
            &all_keys,
            &header_by_key,
            &compiled_by_key,
            &units_by_key,
            &refreshed_books,
        );
        if !drifted_books.is_empty() {
            let prev_header_sigs: HashMap<EntryKey, (String, String, Vec<String>, Vec<String>)> =
                header_by_key
                    .iter()
                    .map(|(k, h)| {
                        (
                            k.clone(),
                            (
                                h.content_sha256.clone(),
                                h.comment.clone(),
                                h.keys.clone(),
                                h.secondary_keys.clone(),
                            ),
                        )
                    })
                    .collect();
            let inherited_epochs =
                (!claimed_model_epochs.is_empty()).then_some(&claimed_model_epochs);
            let report = service
                .compile_books_with_forced_uids_and_epochs(
                    &drifted_books,
                    &compile_options,
                    &forced_uids,
                    inherited_epochs,
                    None,
                )
                .await?;
            let vectors_synced_on_drift = report.unit_vectors_synced;
            trace.diagnostics.extend(report.diagnostics);
            if req.auto_vector_index_enabled && !req.sync_unit_vectors_inline {
                let queued = service.schedule_background_unit_vector_sync_with_epochs(
                    &drifted_books,
                    book_names,
                    req.local_embedding_model,
                    None,
                    Some(&claimed_model_epochs),
                    &mut trace.diagnostics,
                );
                extend_unique_books(&mut trace.background_vector_sync_queued, &queued);
            }
            refreshed_books.extend(drifted_books);

            live_headers = service
                .world_info_repository()
                .list_entry_headers_for_books(book_names)
                .await?;
            manifests = service
                .world_compiler_repository()
                .list_book_manifests(book_names)
                .await?;
            let live_set: HashSet<&str> =
                live_headers.iter().map(|h| h.book_name.as_str()).collect();
            manifests.retain(|m| live_set.contains(m.book_name.as_str()));
            trace.total_source_entries = live_headers.len();
            header_by_key = live_headers
                .iter()
                .map(|h| ((h.book_name.clone(), h.uid), h.clone()))
                .collect();
            gate_result = evaluate_native_header_gates(
                &live_headers,
                &native_ctx,
                &req.excluded_entry_refs,
                &mut native_haystack_cache,
                &mut trace.diagnostics,
            );
            // The original search correctly skipped stale hashes. Re-query after repair so the
            // edited units can compete in this turn, even without a book revision bump.
            let headers_vector_changed = prev_header_sigs.len() != header_by_key.len()
                || header_by_key.iter().any(|(k, h)| {
                    prev_header_sigs
                        .get(k)
                        .is_none_or(|(sha, comment, keys, sec)| {
                            sha != &h.content_sha256
                                || comment != &h.comment
                                || keys != &h.keys
                                || sec != &h.secondary_keys
                        })
                });
            if headers_vector_changed || vectors_synced_on_drift > 0 {
                let mut repair_fts_diags = Vec::<String>::new();
                let mut repair_vec_diags = Vec::<String>::new();
                let ((_, next_fts_scores, next_fts_ordered_ids, next_source_overrides), next_vec) = tokio::join!(
                    run_indexed_fts_search(
                        service,
                        query_signals,
                        &req.active_anchors,
                        book_names,
                        &header_by_key,
                        &gate_result.ineligible_entries,
                        &mut repair_fts_diags,
                    ),
                    query_vector_recall_hybrid_internal(
                        service,
                        book_names,
                        &vector_query_text,
                        req.local_embedding_model,
                        vector_top_k,
                        vector_min_score,
                        req.auto_vector_index_enabled,
                        req.sync_unit_vectors_inline,
                        Some(&claimed_model_epochs),
                        &header_by_key,
                        &gate_result.ineligible_entries,
                        &mut repair_vec_diags,
                    ),
                );
                fts_scores = next_fts_scores;
                fts_ordered_ids = next_fts_ordered_ids;
                source_compact_overrides = next_source_overrides;
                hybrid_vector_out = next_vec;
                trace.diagnostics.extend(repair_fts_diags);
                trace.diagnostics.extend(repair_vec_diags);
                extend_unique_books(
                    &mut trace.background_vector_sync_queued,
                    &hybrid_vector_out.background_vector_sync_queued,
                );
            } else {
                (_, fts_scores, fts_ordered_ids, source_compact_overrides) =
                    run_indexed_fts_search(
                        service,
                        query_signals,
                        &req.active_anchors,
                        book_names,
                        &header_by_key,
                        &gate_result.ineligible_entries,
                        &mut trace.diagnostics,
                    )
                    .await;
                hybrid_vector_out.retain_eligible(&gate_result.ineligible_entries);
            }
            trace.unit_vector_hits_count = hybrid_vector_out.hits.unit_hits.len();
            all_keys = live_headers
                .iter()
                .map(|h| (h.book_name.clone(), h.uid))
                .collect();
            compiled_by_key = service
                .world_compiler_repository()
                .list_compiled_entries_for_keys(&all_keys)
                .await?
                .into_iter()
                .map(|rec| ((rec.book_name.clone(), rec.uid), rec))
                .collect();
            hydrated_units = service
                .world_compiler_repository()
                .list_compiled_units_for_entries(&all_keys)
                .await?;
            units_by_key = group_units_by_key(&hydrated_units);
        }
        let _ = units_by_key;

        let sensory_manifest_books: HashSet<String> = manifests
            .iter()
            .filter(|m| m.book_role == "sensory_craft_pack")
            .map(|m| m.book_name.clone())
            .collect();

        let mut fg_entries = HashMap::<EntryKey, CompiledEntryRecord>::new();
        for key in &all_keys {
            let Some(header) = header_by_key.get(key) else {
                continue;
            };
            let Some(rec) = compiled_by_key.remove(key) else {
                continue;
            };
            match rec.audience {
                EntryAudience::BackgroundUpdaterOnly => {
                    trace.filtered_background_only_count += 1;
                }
                EntryAudience::SystemOnly => {
                    trace.filtered_system_only_count += 1;
                }
                EntryAudience::Foreground => {
                    if let Some(ref reason) = rec.guarded_external_predicate {
                        trace
                            .blocked_guarded_predicates
                            .push(format!("{}#{}: {reason}", rec.book_name, rec.uid));
                    } else if rec.role_kind == EntrySemanticRole::AssetComponent {
                        trace.filtered_system_only_count += 1;
                    } else if !header.content_sha256.is_empty()
                        && rec.content_sha256 != header.content_sha256
                    {
                        trace.diagnostics.push(format!(
                            "planner stale_entry_hash_rejected: {}#{}",
                            rec.book_name, rec.uid
                        ));
                    } else if !gate_result.ineligible_entries.contains(key) {
                        fg_entries.insert(key.clone(), rec);
                    }
                }
            }
        }

        let mut raw_fg_units: Vec<CompiledUnit> = hydrated_units
            .into_iter()
            .filter(|u| {
                let key = (u.book_name.clone(), u.uid);
                fg_entries.contains_key(&key)
                    && header_by_key.get(&key).is_some_and(|hdr| {
                        hdr.content_sha256.is_empty() || u.content_sha256 == hdr.content_sha256
                    })
            })
            .collect();

        if raw_fg_units.is_empty() {
            return Ok(None);
        }

        propagate_entry_dynamic_ejs_flags(&mut fg_entries, &mut raw_fg_units);
        apply_source_fts_compact_overrides(&mut raw_fg_units, &source_compact_overrides);

        let exclusivity_index =
            AuthoritativeExclusivityIndex::from_raw_units(&raw_fg_units, &header_by_key);

        let fg_headers: HashMap<EntryKey, &WorldEntryHeader> = fg_entries
            .keys()
            .filter_map(|k| header_by_key.get(k).map(|h| (k.clone(), h)))
            .collect();
        let (corpus_df, total_fg_entries) =
            build_foreground_key_df(fg_headers.values().copied(), &native_ctx.macros);

        let fg_units = dedup_non_mechanics_units(raw_fg_units.clone());
        let mut match_key =
            |key: &str, h: &str, hl: &str, cs: bool, ww: bool, diags: &mut Vec<String>| {
                match_single_world_key(key, h, hl, cs, ww, &mut regex_cache, diags)
            };
        let sensory_focus = detect_focused_sensory_books(
            &fg_headers,
            Some(&raw_fg_units),
            &sensory_manifest_books,
            book_scope_by_name,
            &gate_result.mandatory_active_entries,
            &gate_result.selective_passed_entries,
            &corpus_df,
            total_fg_entries,
            query_signals,
            &native_ctx,
            &mut native_haystack_cache,
            &mut match_key,
            &mut trace.diagnostics,
        );
        let (entry_specific_keys, entry_ambiguous_keys) = match_foreground_entry_keys(
            &fg_units,
            &fg_entries,
            &fg_headers,
            &corpus_df,
            total_fg_entries,
            query_signals,
            &native_ctx,
            &mut native_haystack_cache,
            &sensory_focus,
            &mut match_key,
            &mut trace.ambiguous_quarantined_refs,
            &mut trace.diagnostics,
        );

        // Generic `[Category]:Target` explicit reference linkage from active `turn_contract` units.
        let small_entry_total_tokens = build_entry_total_tokens_map(&raw_fg_units, &header_by_key);
        let active_contract_units: Vec<&CompiledUnit> = fg_units
            .iter()
            .filter(|u| {
                let key = (u.book_name.clone(), u.uid);
                let hdr = header_by_key.get(&key);
                let is_const = hdr.is_some_and(|h| h.constant);
                let entry_total_tokens = entry_total_tokens_for_units(
                    hdr.map_or(0, |h| h.token_count),
                    small_entry_total_tokens.get(&key).copied().unwrap_or(0),
                    u.token_count,
                );
                is_turn_contract_unit(u)
                    && (is_pinned_turn_contract(
                        u,
                        is_const,
                        entry_total_tokens,
                        book_scope_by_name,
                    ) || gate_result.mandatory_active_entries.contains(&key)
                        || entry_specific_keys.contains_key(&key)
                        || fts_scores.contains_key(&u.unit_id))
            })
            .collect();
        for linked_key in resolve_turn_contract_explicit_references(
            &active_contract_units,
            &fg_entries,
            &live_headers,
            &gate_result.ineligible_entries,
            query_signals,
        ) {
            if fg_entries.contains_key(&linked_key) {
                gate_result.contract_referenced_entries.insert(linked_key);
            }
        }

        let fg_entry_keys: Vec<EntryKey> = fg_entries.keys().cloned().collect();
        let surviving_unit_ids: HashSet<&str> =
            fg_units.iter().map(|u| u.unit_id.as_str()).collect();
        let indexed_triples = service
            .world_compiler_repository()
            .list_compiled_triples_for_entries(&fg_entry_keys, LOCAL_PPR_MAX_ACTIVE_TRIPLES)
            .await?;
        let fg_triples: Vec<CompiledTriple> = indexed_triples
            .into_iter()
            .filter(|t| {
                fg_entries.contains_key(&(t.book_name.clone(), t.uid))
                    && surviving_unit_ids.contains(t.unit_id.as_str())
            })
            .collect();

        (
            fg_entries,
            raw_fg_units,
            HashMap::new(),
            exclusivity_index,
            fg_units,
            entry_specific_keys,
            entry_ambiguous_keys,
            sensory_focus.focused_books,
            sensory_focus.broadly_focused_books,
            sensory_focus.matched_specific_keys_by_book,
            corpus_df,
            total_fg_entries,
            fg_triples,
            false,
        )
    } else {
        // Large Corpus (> 250 units or headers): TRUE Index-First Candidate Hydration!
        // ZERO full-table scans (`list_entries_for_books`, `list_compiled_entries`,
        // `list_compiled_units`, `list_compiled_triples`).
        trace.filtered_background_only_count = gate_result.header_background_keys.len();
        trace.filtered_system_only_count = gate_result.header_system_keys.len();

        let eligible_headers: HashMap<EntryKey, &WorldEntryHeader> = header_by_key
            .iter()
            .filter(|(k, _)| !gate_result.ineligible_entries.contains(*k))
            .map(|(k, h)| (k.clone(), h))
            .collect();

        if eligible_headers.is_empty() || total_compiled_units == 0 {
            return Ok(None);
        }

        let sensory_manifest_books: HashSet<String> = manifests
            .iter()
            .filter(|m| m.book_role == "sensory_craft_pack")
            .map(|m| m.book_name.clone())
            .collect();

        let (corpus_df, total_fg_entries) =
            build_foreground_key_df(eligible_headers.values().copied(), &native_ctx.macros);

        // 1. Pre-hydration sensory focus detection & key match across lightweight headers ONLY.
        let mut match_key =
            |key: &str, h: &str, hl: &str, cs: bool, ww: bool, diags: &mut Vec<String>| {
                match_single_world_key(key, h, hl, cs, ww, &mut regex_cache, diags)
            };
        let initial_sensory_focus = detect_focused_sensory_books(
            &eligible_headers,
            None,
            &sensory_manifest_books,
            book_scope_by_name,
            &gate_result.mandatory_active_entries,
            &gate_result.selective_passed_entries,
            &corpus_df,
            total_fg_entries,
            query_signals,
            &native_ctx,
            &mut native_haystack_cache,
            &mut match_key,
            &mut trace.diagnostics,
        );
        let (pre_exact, pre_ambiguous) = pre_match_header_keys(
            &eligible_headers,
            &sensory_manifest_books,
            &corpus_df,
            total_fg_entries,
            query_signals,
            &native_ctx,
            &mut native_haystack_cache,
            &initial_sensory_focus,
            &mut match_key,
            &mut trace.diagnostics,
        );

        // 2. Fetch slot-indexed baseline units via `idx_world_ir_units_book_domain_slot`.
        let slot_units: Vec<CompiledUnit> = service
            .world_compiler_repository()
            .list_compiled_units_by_slots(
                book_names,
                &[
                    "turn_contract",
                    "gameplay_mechanics",
                    "prose_backbone",
                    "prose_style",
                ],
                BASELINE_SLOT_LIMIT_PER_SLOT,
            )
            .await?
            .into_iter()
            .filter(|u| {
                !gate_result
                    .ineligible_entries
                    .contains(&(u.book_name.clone(), u.uid))
            })
            .collect();

        // 3. Assemble bounded `candidate_entry_keys` to hydrate via indexed key queries.
        let mut candidate_entry_keys = assemble_bounded_candidate_keys(
            &eligible_headers,
            &sensory_manifest_books,
            book_scope_by_name,
            &gate_result.mandatory_active_entries,
            &pre_exact,
            &pre_ambiguous,
            &fts_hits,
            &hybrid_vector_out.hits.entry_hits,
            &slot_units,
            &req.active_anchors,
            query_signals,
            &initial_sensory_focus.focused_books,
        );

        if candidate_entry_keys.is_empty() {
            return Ok(None);
        }

        // 4. Hydrate ONLY bounded candidate entries & their units.
        let mut compiled_by_key: HashMap<EntryKey, CompiledEntryRecord> = service
            .world_compiler_repository()
            .list_compiled_entries_for_keys(&candidate_entry_keys)
            .await?
            .into_iter()
            .map(|rec| ((rec.book_name.clone(), rec.uid), rec))
            .collect();
        let mut hydrated_units = service
            .world_compiler_repository()
            .list_compiled_units_for_entries(&candidate_entry_keys)
            .await?;
        let units_by_key = group_units_by_key(&hydrated_units);

        // Defense-in-depth drift check on hydrated keys (one-time targeted auto-refresh if drifted).
        let (drifted_books, forced_uids) = detect_hydrated_entry_drift(
            &candidate_entry_keys,
            &header_by_key,
            &compiled_by_key,
            &units_by_key,
            &refreshed_books,
        );
        let mut corpus_df = corpus_df;
        let mut total_fg_entries = total_fg_entries;
        if !drifted_books.is_empty() {
            let prev_header_sigs: HashMap<EntryKey, (String, String, Vec<String>, Vec<String>)> =
                header_by_key
                    .iter()
                    .map(|(k, h)| {
                        (
                            k.clone(),
                            (
                                h.content_sha256.clone(),
                                h.comment.clone(),
                                h.keys.clone(),
                                h.secondary_keys.clone(),
                            ),
                        )
                    })
                    .collect();
            let inherited_epochs =
                (!claimed_model_epochs.is_empty()).then_some(&claimed_model_epochs);
            let report = service
                .compile_books_with_forced_uids_and_epochs(
                    &drifted_books,
                    &compile_options,
                    &forced_uids,
                    inherited_epochs,
                    None,
                )
                .await?;
            let vectors_synced_on_drift = report.unit_vectors_synced;
            trace.diagnostics.extend(report.diagnostics);
            if req.auto_vector_index_enabled && !req.sync_unit_vectors_inline {
                let queued = service.schedule_background_unit_vector_sync_with_epochs(
                    &drifted_books,
                    book_names,
                    req.local_embedding_model,
                    None,
                    Some(&claimed_model_epochs),
                    &mut trace.diagnostics,
                );
                extend_unique_books(&mut trace.background_vector_sync_queued, &queued);
            }
            refreshed_books.extend(drifted_books);

            live_headers = service
                .world_info_repository()
                .list_entry_headers_for_books(book_names)
                .await?;
            manifests = service
                .world_compiler_repository()
                .list_book_manifests(book_names)
                .await?;
            let live_set: HashSet<&str> =
                live_headers.iter().map(|h| h.book_name.as_str()).collect();
            manifests.retain(|m| live_set.contains(m.book_name.as_str()));
            trace.total_source_entries = live_headers.len();
            header_by_key = live_headers
                .iter()
                .map(|h| ((h.book_name.clone(), h.uid), h.clone()))
                .collect();
            gate_result = evaluate_native_header_gates(
                &live_headers,
                &native_ctx,
                &req.excluded_entry_refs,
                &mut native_haystack_cache,
                &mut trace.diagnostics,
            );
            (
                fts_hits,
                fts_scores,
                fts_ordered_ids,
                source_compact_overrides,
            ) = run_indexed_fts_search(
                service,
                query_signals,
                &req.active_anchors,
                book_names,
                &header_by_key,
                &gate_result.ineligible_entries,
                &mut trace.diagnostics,
            )
            .await;
            let headers_vector_changed = prev_header_sigs.len() != header_by_key.len()
                || header_by_key.iter().any(|(k, h)| {
                    prev_header_sigs
                        .get(k)
                        .is_none_or(|(sha, comment, keys, sec)| {
                            sha != &h.content_sha256
                                || comment != &h.comment
                                || keys != &h.keys
                                || sec != &h.secondary_keys
                        })
                });
            if headers_vector_changed || vectors_synced_on_drift > 0 {
                hybrid_vector_out = query_vector_recall_hybrid_internal(
                    service,
                    book_names,
                    &vector_query_text,
                    req.local_embedding_model,
                    vector_top_k,
                    vector_min_score,
                    req.auto_vector_index_enabled,
                    req.sync_unit_vectors_inline,
                    Some(&claimed_model_epochs),
                    &header_by_key,
                    &gate_result.ineligible_entries,
                    &mut trace.diagnostics,
                )
                .await;
                extend_unique_books(
                    &mut trace.background_vector_sync_queued,
                    &hybrid_vector_out.background_vector_sync_queued,
                );
            } else {
                hybrid_vector_out.retain_eligible(&gate_result.ineligible_entries);
            }
            trace.unit_vector_hits_count = hybrid_vector_out.hits.unit_hits.len();
            total_compiled_units = service
                .world_compiler_repository()
                .count_compiled_units_for_books(book_names)
                .await?;
            let _ = total_compiled_units;
            candidate_entry_keys.retain(|k| {
                header_by_key.contains_key(k) && !gate_result.ineligible_entries.contains(k)
            });
            compiled_by_key = service
                .world_compiler_repository()
                .list_compiled_entries_for_keys(&candidate_entry_keys)
                .await?
                .into_iter()
                .map(|rec| ((rec.book_name.clone(), rec.uid), rec))
                .collect();
            hydrated_units = service
                .world_compiler_repository()
                .list_compiled_units_for_entries(&candidate_entry_keys)
                .await?;
            let refreshed_eligible = header_by_key
                .iter()
                .filter(|(k, _)| !gate_result.ineligible_entries.contains(*k))
                .map(|(_, h)| h);
            let (refreshed_df, refreshed_total) =
                build_foreground_key_df(refreshed_eligible, &native_ctx.macros);
            corpus_df = refreshed_df;
            total_fg_entries = refreshed_total;
        }

        let refreshed_sensory_manifest_books: HashSet<String> = manifests
            .iter()
            .filter(|m| m.book_role == "sensory_craft_pack")
            .map(|m| m.book_name.clone())
            .collect();

        let mut fg_entries = HashMap::<EntryKey, CompiledEntryRecord>::new();
        let mut hydrated_key_set = HashSet::<EntryKey>::new();
        let mut seen_blocked_predicates: HashSet<String> =
            trace.blocked_guarded_predicates.iter().cloned().collect();
        for key in &candidate_entry_keys {
            hydrated_key_set.insert(key.clone());
            let Some(header) = header_by_key.get(key) else {
                continue;
            };
            let Some(rec) = compiled_by_key.remove(key) else {
                continue;
            };
            ingest_compiled_entry_record(
                key,
                header,
                rec,
                &gate_result.ineligible_entries,
                &mut fg_entries,
                &mut seen_blocked_predicates,
                trace,
            );
        }

        let mut raw_fg_units: Vec<CompiledUnit> = hydrated_units
            .into_iter()
            .filter(|u| {
                let key = (u.book_name.clone(), u.uid);
                fg_entries.contains_key(&key)
                    && header_by_key.get(&key).is_some_and(|hdr| {
                        hdr.content_sha256.is_empty() || u.content_sha256 == hdr.content_sha256
                    })
            })
            .collect();

        if raw_fg_units.is_empty() {
            return Ok(None);
        }

        // Refine book-level sensory focus using hydrated units' titles & trigger_intents too.
        let live_eligible_headers: HashMap<EntryKey, &WorldEntryHeader> = header_by_key
            .iter()
            .filter(|(k, _)| !gate_result.ineligible_entries.contains(*k))
            .map(|(k, h)| (k.clone(), h))
            .collect();
        let sensory_focus = detect_focused_sensory_books(
            &live_eligible_headers,
            Some(&raw_fg_units),
            &refreshed_sensory_manifest_books,
            book_scope_by_name,
            &gate_result.mandatory_active_entries,
            &gate_result.selective_passed_entries,
            &corpus_df,
            total_fg_entries,
            query_signals,
            &native_ctx,
            &mut native_haystack_cache,
            &mut match_key,
            &mut trace.diagnostics,
        );

        // Exact key matching on hydrated foreground entries (using real unit roles/slots!).
        let hydrated_fg_headers: HashMap<EntryKey, &WorldEntryHeader> = fg_entries
            .keys()
            .filter_map(|k| header_by_key.get(k).map(|h| (k.clone(), h)))
            .collect();
        let (mut entry_specific_keys, mut entry_ambiguous_keys) = match_foreground_entry_keys(
            &raw_fg_units,
            &fg_entries,
            &hydrated_fg_headers,
            &corpus_df,
            total_fg_entries,
            query_signals,
            &native_ctx,
            &mut native_haystack_cache,
            &sensory_focus,
            &mut match_key,
            &mut trace.ambiguous_quarantined_refs,
            &mut trace.diagnostics,
        );

        // Generic `[Category]:Target` explicit reference linkage from active `turn_contract` units.
        let large_entry_total_tokens = build_entry_total_tokens_map(&raw_fg_units, &header_by_key);
        let active_contract_units: Vec<&CompiledUnit> = raw_fg_units
            .iter()
            .filter(|u| {
                let key = (u.book_name.clone(), u.uid);
                let hdr = header_by_key.get(&key);
                let is_const = hdr.is_some_and(|h| h.constant);
                let entry_total_tokens = entry_total_tokens_for_units(
                    hdr.map_or(0, |h| h.token_count),
                    large_entry_total_tokens.get(&key).copied().unwrap_or(0),
                    u.token_count,
                );
                is_turn_contract_unit(u)
                    && (is_pinned_turn_contract(
                        u,
                        is_const,
                        entry_total_tokens,
                        book_scope_by_name,
                    ) || gate_result.mandatory_active_entries.contains(&key)
                        || entry_specific_keys.contains_key(&key)
                        || fts_scores.contains_key(&u.unit_id))
            })
            .collect();
        let linked_contract_keys = resolve_turn_contract_explicit_references(
            &active_contract_units,
            &fg_entries,
            &live_headers,
            &gate_result.ineligible_entries,
            query_signals,
        );
        if !linked_contract_keys.is_empty() {
            let unhydrated_linked: Vec<EntryKey> = linked_contract_keys
                .iter()
                .filter(|k| !hydrated_key_set.contains(*k) && header_by_key.contains_key(*k))
                .cloned()
                .collect();
            if !unhydrated_linked.is_empty() {
                for key in &unhydrated_linked {
                    hydrated_key_set.insert(key.clone());
                }
                let linked_entries = service
                    .world_compiler_repository()
                    .list_compiled_entries_for_keys(&unhydrated_linked)
                    .await?;
                let linked_units = service
                    .world_compiler_repository()
                    .list_compiled_units_for_entries(&unhydrated_linked)
                    .await?;
                let mut newly_hydrated_headers = HashMap::<EntryKey, &WorldEntryHeader>::new();
                for rec in linked_entries {
                    let key = (rec.book_name.clone(), rec.uid);
                    if let Some(hdr) = header_by_key.get(&key) {
                        ingest_compiled_entry_record(
                            &key,
                            hdr,
                            rec,
                            &gate_result.ineligible_entries,
                            &mut fg_entries,
                            &mut seen_blocked_predicates,
                            trace,
                        );
                        if fg_entries.contains_key(&key) {
                            newly_hydrated_headers.insert(key, hdr);
                        }
                    }
                }
                let mut newly_hydrated_units = Vec::new();
                for unit in linked_units {
                    let key = (unit.book_name.clone(), unit.uid);
                    if fg_entries.contains_key(&key)
                        && header_by_key.get(&key).is_some_and(|hdr| {
                            hdr.content_sha256.is_empty()
                                || unit.content_sha256 == hdr.content_sha256
                        })
                    {
                        newly_hydrated_units.push(unit.clone());
                        raw_fg_units.push(unit);
                    }
                }
                if !newly_hydrated_headers.is_empty() {
                    let (linked_specific, linked_ambiguous) = match_foreground_entry_keys(
                        &newly_hydrated_units,
                        &fg_entries,
                        &newly_hydrated_headers,
                        &corpus_df,
                        total_fg_entries,
                        query_signals,
                        &native_ctx,
                        &mut native_haystack_cache,
                        &sensory_focus,
                        &mut match_key,
                        &mut trace.ambiguous_quarantined_refs,
                        &mut trace.diagnostics,
                    );
                    entry_specific_keys.extend(linked_specific);
                    entry_ambiguous_keys.extend(linked_ambiguous);
                }
            }
            for linked_key in linked_contract_keys {
                if fg_entries.contains_key(&linked_key) {
                    gate_result.contract_referenced_entries.insert(linked_key);
                }
            }
        }
        let focused_sensory_books = sensory_focus.focused_books;
        let broadly_focused_sensory_books = sensory_focus.broadly_focused_books;
        let matched_sensory_keys_by_book = sensory_focus.matched_specific_keys_by_book;

        // 5. 1-Hop Indexed Triple Expansion (ZERO `list_compiled_triples`!).
        let mut strong_keys = HashSet::<EntryKey>::new();
        for key in &gate_result.mandatory_active_entries {
            if fg_entries.contains_key(key) {
                strong_keys.insert(key.clone());
            }
        }
        if !gate_result.contract_referenced_entries.is_empty() {
            let mut sensory_entry_keys = HashSet::<EntryKey>::new();
            let mut global_gated_skill_entries = HashSet::<EntryKey>::new();
            for unit in &raw_fg_units {
                let key = (unit.book_name.clone(), unit.uid);
                if is_sensory_skill_unit(unit) {
                    sensory_entry_keys.insert(key);
                } else if book_scope_by_name.get(&unit.book_name) == Some(&WorldBookScope::Global)
                    && !is_turn_contract_unit(unit)
                    && (is_gameplay_mechanics_unit(unit) || is_style_rule_unit(unit))
                {
                    global_gated_skill_entries.insert(key);
                }
            }
            for key in &gate_result.contract_referenced_entries {
                let is_quarantined = entry_ambiguous_keys.contains_key(key)
                    && !entry_specific_keys.contains_key(key);
                let is_unfocused_sensory =
                    sensory_entry_keys.contains(key) && !focused_sensory_books.contains(&key.0);
                let is_ungated_global_skill = global_gated_skill_entries.contains(key)
                    && !entry_specific_keys.contains_key(key);
                if !is_quarantined
                    && !is_unfocused_sensory
                    && !is_ungated_global_skill
                    && fg_entries.contains_key(key)
                {
                    strong_keys.insert(key.clone());
                }
            }
        }
        for key in entry_specific_keys.keys() {
            if fg_entries.contains_key(key) {
                strong_keys.insert(key.clone());
            }
        }
        for hit in &fts_hits {
            let key = (hit.unit.book_name.clone(), hit.unit.uid);
            let is_quarantined =
                entry_ambiguous_keys.contains_key(&key) && !entry_specific_keys.contains_key(&key);
            if !is_quarantined
                && fg_entries.contains_key(&key)
                && (focused_sensory_books.contains(&hit.unit.book_name)
                    || !is_sensory_skill_unit(&hit.unit))
            {
                strong_keys.insert(key);
            }
        }
        if !hybrid_vector_out.hits.entry_hits.is_empty() {
            let mut sensory_entry_keys = HashSet::<EntryKey>::new();
            let mut global_gated_skill_entries = HashSet::<EntryKey>::new();
            for unit in &raw_fg_units {
                let key = (unit.book_name.clone(), unit.uid);
                if is_sensory_skill_unit(unit) {
                    sensory_entry_keys.insert(key);
                } else if book_scope_by_name.get(&unit.book_name) == Some(&WorldBookScope::Global)
                    && !is_turn_contract_unit(unit)
                    && (is_gameplay_mechanics_unit(unit) || is_style_rule_unit(unit))
                {
                    global_gated_skill_entries.insert(key);
                }
            }
            for (key, &(_rank, score)) in &hybrid_vector_out.hits.entry_hits {
                if score < VECTOR_RECALL_STRONG_SCORE || !fg_entries.contains_key(key) {
                    continue;
                }
                let is_quarantined = entry_ambiguous_keys.contains_key(key)
                    && !entry_specific_keys.contains_key(key);
                let is_unfocused_sensory =
                    sensory_entry_keys.contains(key) && !focused_sensory_books.contains(&key.0);
                let is_ungated_global_skill = global_gated_skill_entries.contains(key)
                    && score < VECTOR_RECALL_GLOBAL_SKILL_SCORE
                    && !entry_specific_keys.contains_key(key);
                if !is_quarantined && !is_unfocused_sensory && !is_ungated_global_skill {
                    strong_keys.insert(key.clone());
                }
            }
        }
        let anchor_lowers: Vec<String> = req
            .active_anchors
            .iter()
            .map(|a| a.trim().to_lowercase())
            .filter(|a| a.chars().count() >= 2)
            .collect();
        if !anchor_lowers.is_empty() {
            for (key, hdr) in &hydrated_fg_headers {
                let c_low = hdr.comment.to_lowercase();
                if anchor_lowers.iter().any(|a| {
                    c_low.contains(a.as_str())
                        || hdr
                            .keys
                            .iter()
                            .any(|k| k.to_lowercase().contains(a.as_str()))
                }) {
                    strong_keys.insert(key.clone());
                }
            }
        }

        let strong_key_vec: Vec<EntryKey> = strong_keys.iter().cloned().collect();
        let active_triples = service
            .world_compiler_repository()
            .list_compiled_triples_for_entries(&strong_key_vec, LOCAL_PPR_MAX_ACTIVE_TRIPLES)
            .await?;

        let seed_entities = collect_indexed_seed_entities(
            &req.active_anchors,
            &strong_keys,
            &header_by_key,
            &fg_entries,
            &active_triples,
            query_signals,
        );
        let bridge_triples = if seed_entities.is_empty() {
            Vec::new()
        } else {
            service
                .world_compiler_repository()
                .list_compiled_triples_for_entities(
                    book_names,
                    &seed_entities,
                    LOCAL_PPR_MAX_BRIDGE_TRIPLES,
                )
                .await?
        };

        // Hydrate newly discovered 1-hop neighbor entries (capped at 60).
        let mut new_neighbor_weights = HashMap::<EntryKey, f32>::new();
        for triple in &bridge_triples {
            let key = (triple.book_name.clone(), triple.uid);
            if hydrated_key_set.contains(&key)
                || gate_result.ineligible_entries.contains(&key)
                || !header_by_key.contains_key(&key)
            {
                continue;
            }
            let w = if triple.weight.is_finite() && triple.weight > 0.0 {
                triple.weight
            } else {
                0.8
            };
            new_neighbor_weights
                .entry(key)
                .and_modify(|s| *s = s.max(w))
                .or_insert(w);
        }
        if !new_neighbor_weights.is_empty() {
            let mut ranked_neighbors: Vec<(EntryKey, f32)> =
                new_neighbor_weights.into_iter().collect();
            ranked_neighbors.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let neighbor_keys: Vec<EntryKey> = ranked_neighbors
                .into_iter()
                .take(COARSE_MAX_TRIPLE_EXPANSION_UNITS)
                .map(|(k, _)| k)
                .collect();
            if !neighbor_keys.is_empty() {
                let neighbor_entries = service
                    .world_compiler_repository()
                    .list_compiled_entries_for_keys(&neighbor_keys)
                    .await?;
                let neighbor_units = service
                    .world_compiler_repository()
                    .list_compiled_units_for_entries(&neighbor_keys)
                    .await?;
                for rec in neighbor_entries {
                    let key = (rec.book_name.clone(), rec.uid);
                    hydrated_key_set.insert(key.clone());
                    if let Some(hdr) = header_by_key.get(&key) {
                        ingest_compiled_entry_record(
                            &key,
                            hdr,
                            rec,
                            &gate_result.ineligible_entries,
                            &mut fg_entries,
                            &mut seen_blocked_predicates,
                            trace,
                        );
                    }
                }
                for unit in neighbor_units {
                    let key = (unit.book_name.clone(), unit.uid);
                    if fg_entries.contains_key(&key)
                        && header_by_key.get(&key).is_some_and(|hdr| {
                            hdr.content_sha256.is_empty()
                                || unit.content_sha256 == hdr.content_sha256
                        })
                    {
                        raw_fg_units.push(unit);
                    }
                }
            }
        }

        // Deduplicate combined indexed triples for coarse selection + local PPR.
        let mut combined_triples =
            Vec::<CompiledTriple>::with_capacity(active_triples.len() + bridge_triples.len());
        let mut seen_triples = HashSet::<(String, i64, String, String, String, String)>::new();
        for triple in active_triples.into_iter().chain(bridge_triples) {
            let key = (triple.book_name.clone(), triple.uid);
            if !fg_entries.contains_key(&key) {
                continue;
            }
            let dedup = (
                triple.book_name.clone(),
                triple.uid,
                triple.unit_id.clone(),
                triple.subject.clone(),
                triple.predicate.clone(),
                triple.object.clone(),
            );
            if seen_triples.insert(dedup) {
                combined_triples.push(triple);
            }
        }

        propagate_entry_dynamic_ejs_flags(&mut fg_entries, &mut raw_fg_units);
        apply_source_fts_compact_overrides(&mut raw_fg_units, &source_compact_overrides);

        // Authoritative exclusivity index built across ALL units of every hydrated candidate entry.
        let exclusivity_index =
            AuthoritativeExclusivityIndex::from_raw_units(&raw_fg_units, &header_by_key);

        let mut raw_units_by_entry = HashMap::<EntryKey, Vec<usize>>::new();
        for (idx, unit) in raw_fg_units.iter().enumerate() {
            raw_units_by_entry
                .entry((unit.book_name.clone(), unit.uid))
                .or_default()
                .push(idx);
        }
        for indices in raw_units_by_entry.values_mut() {
            indices.sort_by(|&a, &b| {
                raw_fg_units[a]
                    .byte_start
                    .cmp(&raw_fg_units[b].byte_start)
                    .then_with(|| raw_fg_units[a].unit_id.cmp(&raw_fg_units[b].unit_id))
            });
        }

        let (coarse_units, seed_matched_triple_indices) = select_coarse_prefilter_units(
            &raw_fg_units,
            &raw_units_by_entry,
            &fg_entries,
            &header_by_key,
            book_scope_by_name,
            &gate_result.mandatory_active_entries,
            &gate_result.contract_referenced_entries,
            &combined_triples,
            &entry_specific_keys,
            &entry_ambiguous_keys,
            &fts_scores,
            &fts_ordered_ids,
            &hybrid_vector_out.hits.unit_hits,
            &hybrid_vector_out.hits.entry_hits,
            &hybrid_vector_out.unit_hit_entries,
            &req.active_anchors,
            query_signals,
            &focused_sensory_books,
            budget,
        );

        let active_units = dedup_non_mechanics_units(coarse_units);
        let active_unit_ids: HashSet<&str> =
            active_units.iter().map(|u| u.unit_id.as_str()).collect();

        let mut local_ppr_triples = Vec::<CompiledTriple>::new();
        let mut added_triple_indices = HashSet::<usize>::new();
        for (idx, triple) in combined_triples.iter().enumerate() {
            if local_ppr_triples.len() >= LOCAL_PPR_MAX_ACTIVE_TRIPLES {
                break;
            }
            if active_unit_ids.contains(triple.unit_id.as_str()) && added_triple_indices.insert(idx)
            {
                local_ppr_triples.push(triple.clone());
            }
        }
        let mut bridge_added = 0usize;
        for idx in seed_matched_triple_indices {
            if bridge_added >= LOCAL_PPR_MAX_BRIDGE_TRIPLES {
                break;
            }
            if added_triple_indices.insert(idx) {
                local_ppr_triples.push(combined_triples[idx].clone());
                bridge_added += 1;
            }
        }

        (
            fg_entries,
            raw_fg_units,
            raw_units_by_entry,
            exclusivity_index,
            active_units,
            entry_specific_keys,
            entry_ambiguous_keys,
            focused_sensory_books,
            broadly_focused_sensory_books,
            matched_sensory_keys_by_book,
            corpus_df,
            total_fg_entries,
            local_ppr_triples,
            true,
        )
    };

    if active_units.is_empty() {
        return Ok(None);
    }

    let entry_total_tokens_by_key = build_entry_total_tokens_map(&raw_fg_units, &header_by_key);

    let anchor_lowers: Vec<String> = req
        .active_anchors
        .iter()
        .map(|a| a.trim().to_lowercase())
        .filter(|a| a.chars().count() >= 2)
        .collect();

    let active_term_idf = build_active_corpus_term_idf(&active_units, &fg_entries, query_signals);

    let mut candidates_by_id = HashMap::<String, CandidateEval>::with_capacity(active_units.len());
    let mut unit_ids_by_entry = HashMap::<EntryKey, Vec<String>>::new();

    let (shadowed_bracket_entries, shadowed_ppr_entities) = find_shadowed_shorter_bracket_entries(
        &live_headers,
        &gate_result.ineligible_entries,
        query_signals,
    );
    let empty_fts_scores = HashMap::<String, f32>::new();
    let empty_fts_ranks = HashMap::<String, usize>::new();
    let mut masked_signals_cache = HashMap::<EntryKey, QuerySignals>::new();
    let exact_key_ranks = build_exact_key_ranks(&entry_specific_keys, query_signals);
    let fts_unit_ranks = build_fts_unit_ranks(&fts_ordered_ids);
    let focused_exact_key_units = build_focused_exact_key_units(
        &active_units,
        &raw_units_by_entry,
        &entry_specific_keys,
        &gate_result.mandatory_active_entries,
        &fts_scores,
        &hybrid_vector_out.hits.unit_hits,
        vector_min_score,
        query_signals,
    );

    for unit in &active_units {
        let entry_key = (unit.book_name.clone(), unit.uid);
        unit_ids_by_entry
            .entry(entry_key.clone())
            .or_default()
            .push(unit.unit_id.clone());

        let header = header_by_key.get(&entry_key);
        let entry_total_tokens = entry_total_tokens_for_units(
            header.map_or(0, |h| h.token_count),
            entry_total_tokens_by_key
                .get(&entry_key)
                .copied()
                .unwrap_or(0),
            unit.token_count,
        );
        let has_anchor_overlap =
            compute_unit_anchor_overlap(unit, &fg_entries[&entry_key], header, &anchor_lowers);
        let source_positive_selective_passed =
            gate_result.selective_passed_entries.contains(&entry_key)
                && header.is_some_and(|h| {
                    matches!(
                        h.selective_logic,
                        SelectiveLogic::AndAny | SelectiveLogic::AndAll
                    )
                });
        let source_is_global_scope =
            book_scope_by_name.get(&unit.book_name) == Some(&WorldBookScope::Global);
        let (eval_fts_scores, eval_fts_ranks, eval_query_signals): (
            &HashMap<String, f32>,
            &HashMap<String, usize>,
            &QuerySignals,
        ) = if !gate_result.mandatory_active_entries.contains(&entry_key)
            && !gate_result.contract_referenced_entries.contains(&entry_key)
            && !entry_specific_keys.contains_key(&entry_key)
            && !has_anchor_overlap
            && let Some(longer_targets) = shadowed_bracket_entries.get(&entry_key)
        {
            let masked = masked_signals_cache
                .entry(entry_key.clone())
                .or_insert_with(|| {
                    let mut cloned = query_signals.clone();
                    cloned.user_lower =
                        mask_target_occurrences_in_text(&query_signals.user_lower, longer_targets);
                    cloned.history_lower = mask_target_occurrences_in_text(
                        &query_signals.history_lower,
                        longer_targets,
                    );
                    cloned.user_terms = extract_meaningful_terms(&cloned.user_lower);
                    cloned.history_terms = extract_meaningful_terms(&cloned.history_lower);
                    cloned
                });
            let (masked_overlap, _, _) = score_unit_semantic_overlap(
                unit,
                &fg_entries[&entry_key],
                masked,
                &active_term_idf,
                &focused_sensory_books,
                true,
            );
            if masked_overlap > 0.0 {
                (&fts_scores, &fts_unit_ranks, masked as &QuerySignals)
            } else {
                (&empty_fts_scores, &empty_fts_ranks, masked as &QuerySignals)
            }
        } else {
            (&fts_scores, &fts_unit_ranks, query_signals)
        };
        let resolved_vec_hit = resolve_unit_vector_hit(
            unit,
            &hybrid_vector_out.hits.unit_hits,
            &hybrid_vector_out.hits.entry_hits,
            Some(&hybrid_vector_out.unit_hit_entries),
            None,
        );
        let suppress_entry_exact_key = focused_exact_key_units
            .get(&entry_key)
            .is_some_and(|focused| !focused.contains(&unit.unit_id));
        let eval = evaluate_unit_candidate_internal(
            unit,
            &fg_entries[&entry_key],
            header,
            gate_result.mandatory_active_entries.contains(&entry_key),
            gate_result.contract_referenced_entries.contains(&entry_key),
            source_positive_selective_passed,
            source_is_global_scope,
            entry_total_tokens,
            has_anchor_overlap,
            &entry_specific_keys,
            &entry_ambiguous_keys,
            eval_fts_scores,
            exact_key_ranks.get(&entry_key).copied(),
            eval_fts_ranks.get(&unit.unit_id).copied(),
            resolved_vec_hit,
            vector_min_score,
            eval_query_signals,
            &active_term_idf,
            &focused_sensory_books,
            &broadly_focused_sensory_books,
            suppress_entry_exact_key,
        );
        candidates_by_id.insert(unit.unit_id.clone(), eval);
    }

    for sibling_ids in unit_ids_by_entry.values_mut() {
        sibling_ids.sort_by(|a, b| {
            let a_start = candidates_by_id
                .get(a)
                .map_or(usize::MAX, |c| c.unit.byte_start);
            let b_start = candidates_by_id
                .get(b)
                .map_or(usize::MAX, |c| c.unit.byte_start);
            a_start.cmp(&b_start).then_with(|| a.cmp(b))
        });
    }

    apply_multi_facet_entry_convergence(
        &mut candidates_by_id,
        &unit_ids_by_entry,
        query_signals,
        &active_term_idf,
    );

    let (ppr_edges, graph_entities) = build_ppr_graph(
        &local_ppr_triples,
        &active_units,
        &fg_entries,
        &header_by_key,
    );
    let ppr_seeds = build_ppr_seeds(
        &candidates_by_id,
        &graph_entities,
        &req.active_anchors,
        query_signals,
        &shadowed_ppr_entities,
    );

    if !ppr_edges.is_empty() && !ppr_seeds.is_empty() {
        let ppr_results = run_personalized_pagerank(
            &ppr_edges,
            &ppr_seeds,
            &PprConfig {
                damping: 0.85,
                iterations: 20,
                top_k: 40,
            },
        );

        for (node_id, rank) in ppr_results {
            let Some(unit_id) = node_id.strip_prefix("u:") else {
                continue;
            };
            let Some(eval) = candidates_by_id.get_mut(unit_id) else {
                continue;
            };
            if rank < 0.015 {
                continue;
            }
            // Do not smear PPR mass from a focused section of a multi-unit compendium
            // onto unfocused sibling units via the shared entry-title hub node.
            let entry_key = (eval.unit.book_name.clone(), eval.unit.uid);
            if focused_exact_key_units
                .get(&entry_key)
                .is_some_and(|focused| !focused.contains(&eval.unit.unit_id))
            {
                continue;
            }
            eval.ppr_score = rank;
            let was_strong_direct =
                eval.has_reason(CandidateReason::ExactKey) || eval.lexical_evidence >= 1.5;
            eval.score += (rank * 8.0).min(2.4);
            if !was_strong_direct {
                eval.push_reason(CandidateReason::PprGraph);
                trace.ppr_promoted_units.push(unit_id.to_string());
            }
        }
    }

    let candidate_slate = assemble_candidate_slate(
        &candidates_by_id,
        book_scope_by_name,
        &focused_sensory_books,
        budget,
    );
    trace.candidate_unit_count = candidate_slate.len();

    let outgoing_triple_targets_by_entry =
        build_outgoing_triple_targets_by_entry(&local_ppr_triples, &header_by_key);
    let unfocused_sensory_books: HashSet<&str> = manifests
        .iter()
        .filter(|m| {
            m.book_role == "sensory_craft_pack" && !focused_sensory_books.contains(&m.book_name)
        })
        .map(|m| m.book_name.as_str())
        .collect();
    let max_raw_vector_score =
        compute_focused_max_raw_vector_score(&hybrid_vector_out, &unfocused_sensory_books);

    let compiled_aliases = match service
        .world_compiler_repository()
        .list_compiled_entity_aliases(book_names)
        .await
    {
        Ok(aliases) => aliases,
        Err(err) => {
            let safe_err = sanitize_error_for_log(&ApplicationError::from(err));
            trace.diagnostics.push(format!(
                "planner list_compiled_entity_aliases_error: {safe_err}"
            ));
            Vec::new()
        }
    };

    let mut state = IndexedRetrievalState {
        manifests,
        use_coarse_prefilter,
        native_ctx,
        live_headers,
        header_by_key,
        book_scope_by_name: book_scope_by_name.clone(),
        ineligible_entries: gate_result.ineligible_entries,
        mandatory_active_entries: gate_result.mandatory_active_entries,
        contract_referenced_entries: gate_result.contract_referenced_entries,
        selective_passed_entries: gate_result.selective_passed_entries,
        focused_sensory_books,
        broadly_focused_sensory_books,
        matched_sensory_keys_by_book,
        corpus_df,
        total_fg_entries,
        entry_total_tokens_by_key,
        anchor_lowers,
        fg_entries,
        raw_fg_units,
        raw_units_by_entry,
        exclusivity_index,
        entry_specific_keys,
        entry_ambiguous_keys,
        fts_scores,
        unit_vector_hits: hybrid_vector_out.hits.unit_hits,
        vector_hits: hybrid_vector_out.hits.entry_hits,
        exact_key_ranks,
        fts_unit_ranks,
        active_term_idf,
        candidates_by_id,
        unit_ids_by_entry,
        candidate_slate,
        outgoing_triple_targets_by_entry,
        max_raw_vector_score,
        max_active_turn_raw_vector_score: 0.0,
        compiled_aliases,
        turn_offers: Vec::new(),
        closure_added_entries: HashSet::new(),
        closure_truncated: false,
        uncertain_dependency_hints: Vec::new(),
        resolved_closure_mentions: HashMap::new(),
        suppressed_closure_mentions: HashSet::new(),
    };

    // Bounded local semantic dependency closure over compiled `world_ir_dependencies` so BOTH
    // `CompilerLocal` and `CompilerLlm` deterministically resolve high-confidence unconditional
    // multi-hop chains while gating conditional edges cleanly.
    super::closure::expand_local_dependency_closure(
        service,
        req,
        &mut state,
        book_scope_by_name,
        query_signals,
        budget,
        has_runtime_agent,
        trace,
    )
    .await?;
    trace.candidate_unit_count = state.candidate_slate.len();

    // Attribute zero-hit vector rescue strictly to the current turn's `active_user_text`.
    // Normal turns reuse `max_raw_vector_score` with zero extra embedding calls; history-augmented
    // turns probe `active_only_query` at most once and ONLY when zero non-pinned hits exist AND
    // the combined score cleared the rescue floor (`>= ZERO_HIT_RESCUE_MIN_RAW_VECTOR_SCORE`).
    state.max_active_turn_raw_vector_score = if !vector_query_used_history {
        state.max_raw_vector_score
    } else {
        let has_non_pinned = state.candidate_slate.iter().any(|eval| {
            !is_pinned_turn_contract(
                &eval.unit,
                eval.source_constant,
                eval.entry_total_tokens,
                book_scope_by_name,
            )
        });
        let active_only_query = query_signals.active_user_text.trim();
        if !has_non_pinned
            && state.max_raw_vector_score.is_finite()
            && state.max_raw_vector_score >= ZERO_HIT_RESCUE_MIN_RAW_VECTOR_SCORE
            && !active_only_query.is_empty()
        {
            let active_vec_out = query_vector_recall_hybrid_internal(
                service,
                book_names,
                active_only_query,
                req.local_embedding_model,
                vector_top_k,
                vector_min_score,
                false,
                false,
                None,
                &state.header_by_key,
                &state.ineligible_entries,
                &mut trace.diagnostics,
            )
            .await;
            let unfocused_sensory_books: HashSet<&str> = state
                .manifests
                .iter()
                .filter(|m| {
                    m.book_role == "sensory_craft_pack"
                        && !state.focused_sensory_books.contains(&m.book_name)
                })
                .map(|m| m.book_name.as_str())
                .collect();
            compute_focused_max_raw_vector_score(&active_vec_out, &unfocused_sensory_books)
        } else {
            0.0
        }
    };

    Ok(Some(state))
}

fn build_outgoing_triple_targets_by_entry(
    local_ppr_triples: &[CompiledTriple],
    header_by_key: &HashMap<EntryKey, WorldEntryHeader>,
) -> HashMap<EntryKey, Vec<String>> {
    let mut out = HashMap::<EntryKey, Vec<String>>::new();
    let mut seen_by_entry = HashMap::<EntryKey, HashSet<String>>::new();

    for triple in local_ppr_triples {
        let entry_key = (triple.book_name.clone(), triple.uid);
        let heading_lower = header_by_key
            .get(&entry_key)
            .map(|h| {
                strip_acu_meta_comment(&h.comment)
                    .trim()
                    .trim_matches(|c: char| {
                        c.is_whitespace()
                            || matches!(
                                c,
                                '【' | '】' | '[' | ']' | '《' | '》' | '「' | '」' | '『' | '』'
                            )
                    })
                    .to_lowercase()
            })
            .unwrap_or_default();

        let mut push_target = |raw: &str| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return;
            }
            let lower = trimmed.to_lowercase();
            if seen_by_entry
                .entry(entry_key.clone())
                .or_default()
                .insert(lower)
            {
                out.entry(entry_key.clone())
                    .or_default()
                    .push(trimmed.to_string());
            }
        };

        push_target(&triple.object);

        let subj_trimmed = triple.subject.trim();
        if !subj_trimmed.is_empty() {
            let subj_lower = subj_trimmed.to_lowercase();
            if heading_lower.is_empty()
                || (subj_lower != heading_lower && !heading_lower.contains(&subj_lower))
            {
                push_target(subj_trimmed);
            }
        }
    }

    out
}

fn group_units_by_key(units: &[CompiledUnit]) -> HashMap<EntryKey, Vec<CompiledUnit>> {
    let mut map = HashMap::<EntryKey, Vec<CompiledUnit>>::new();
    for unit in units {
        map.entry((unit.book_name.clone(), unit.uid))
            .or_default()
            .push(unit.clone());
    }
    map
}

fn ingest_compiled_entry_record(
    key: &EntryKey,
    header: &WorldEntryHeader,
    rec: CompiledEntryRecord,
    ineligible_entries: &HashSet<EntryKey>,
    fg_entries: &mut HashMap<EntryKey, CompiledEntryRecord>,
    seen_blocked_predicates: &mut HashSet<String>,
    trace: &mut WorldCompilerTurnTrace,
) {
    match rec.audience {
        EntryAudience::BackgroundUpdaterOnly | EntryAudience::SystemOnly => {}
        EntryAudience::Foreground => {
            if let Some(ref reason) = rec.guarded_external_predicate {
                let marker = format!("{}#{}: {reason}", rec.book_name, rec.uid);
                if seen_blocked_predicates.insert(marker.clone()) {
                    trace.blocked_guarded_predicates.push(marker);
                }
            } else if rec.role_kind == EntrySemanticRole::AssetComponent {
                // Non-foreground structural wrapper / asset component.
            } else if !header.content_sha256.is_empty()
                && rec.content_sha256 != header.content_sha256
            {
                trace.diagnostics.push(format!(
                    "planner stale_entry_hash_rejected: {}#{}",
                    rec.book_name, rec.uid
                ));
            } else if !ineligible_entries.contains(key) {
                fg_entries.insert(key.clone(), rec);
            }
        }
    }
}

fn is_unit_dynamic_for_source_fts(unit: &CompiledUnit) -> bool {
    unit.requires_runtime_eval
        || unit.compact_text.contains(DYNAMIC_EJS_RUNTIME_MARKER)
        || has_dynamic_ejs_logic(&unit.compact_text)
}

/// Applies a transient source-content evidence window onto a static in-memory `CompiledUnit`
/// clone without mutating its `unit_id`, `content_sha256`, or `byte_start..byte_end` span and
/// without ever touching dynamic EJS units or persisting to storage.
pub(super) fn merge_source_compact_text_if_enriched(
    target: &mut CompiledUnit,
    incoming: &CompiledUnit,
) -> bool {
    if target.unit_id != incoming.unit_id
        || target.content_sha256 != incoming.content_sha256
        || is_unit_dynamic_for_source_fts(target)
        || is_unit_dynamic_for_source_fts(incoming)
        || incoming.compact_text.is_empty()
        || target.compact_text.ends_with(&incoming.compact_text)
    {
        return false;
    }
    target.compact_text = incoming.compact_text.clone();
    true
}

fn apply_source_fts_compact_overrides(
    units: &mut [CompiledUnit],
    overrides: &HashMap<String, (String, String)>,
) {
    if overrides.is_empty() {
        return;
    }
    for unit in units {
        if is_unit_dynamic_for_source_fts(unit) {
            continue;
        }
        if let Some((expected_sha, enriched_text)) = overrides.get(&unit.unit_id)
            && unit.content_sha256 == *expected_sha
            && !enriched_text.is_empty()
            && unit.compact_text != *enriched_text
            && !enriched_text.contains(DYNAMIC_EJS_RUNTIME_MARKER)
            && !has_dynamic_ejs_logic(enriched_text)
        {
            unit.compact_text = enriched_text.clone();
        }
    }
}

struct MergedFtsUnitHit {
    hit: CompiledUnitFtsHit,
    score: f32,
    has_source_window: bool,
}

/// Shared merge, deduplication, and bounded multi-cue entry aggregation across compact FTS5
/// (`search_units_fts`) and source-content trigram FTS5 (`search_source_units_fts`).
/// Preserves compact-FTS priority, rejects ineligible/disabled/stale/dynamic hits fail-closed,
/// and retains transient source-window `compact_text` clones in memory only.
#[allow(clippy::too_many_arguments)]
async fn search_merged_fts_units(
    service: &WorldCompilerService,
    compact_query: &str,
    source_terms: &[String],
    book_names: &[String],
    allowed_books: Option<&HashSet<String>>,
    header_by_key: Option<&HashMap<EntryKey, WorldEntryHeader>>,
    ineligible_entries: &HashSet<EntryKey>,
    compact_limit: usize,
    source_limit: usize,
    diag_prefix: &str,
    diagnostics: &mut Vec<String>,
) -> Vec<MergedFtsUnitHit> {
    if book_names.is_empty() || (compact_query.is_empty() && source_terms.is_empty()) {
        return Vec::new();
    }

    struct Acc {
        unit: CompiledUnit,
        raw_rank: f32,
        compact_score: f32,
        source_score: f32,
        from_compact: bool,
        from_source: bool,
        has_source_window: bool,
        best_rank: usize,
    }

    let is_unit_allowed = |unit: &CompiledUnit, require_static: bool| -> bool {
        if let Some(allowed) = allowed_books
            && !allowed.contains(&unit.book_name)
        {
            return false;
        }
        let key = (unit.book_name.clone(), unit.uid);
        if ineligible_entries.contains(&key) {
            return false;
        }
        if let Some(headers) = header_by_key {
            let Some(header) = headers.get(&key) else {
                return false;
            };
            if header.disabled
                || (!header.content_sha256.is_empty()
                    && unit.content_sha256 != header.content_sha256)
            {
                return false;
            }
        }
        if require_static && is_unit_dynamic_for_source_fts(unit) {
            return false;
        }
        true
    };

    let mut merged = HashMap::<String, Acc>::new();
    let mut compact_hit_count = 0usize;
    let mut source_hit_count = 0usize;

    let run_compact = !compact_query.is_empty() && compact_limit > 0;
    let run_source = !source_terms.is_empty() && source_limit > 0;
    let (compact_res, source_res) = tokio::join!(
        async {
            if run_compact {
                Some(
                    service
                        .world_compiler_repository()
                        .search_units_fts(compact_query, book_names, compact_limit)
                        .await,
                )
            } else {
                None
            }
        },
        async {
            if run_source {
                Some(
                    service
                        .world_compiler_repository()
                        .search_source_units_fts(source_terms, book_names, source_limit)
                        .await,
                )
            } else {
                None
            }
        },
    );

    if let Some(res) = compact_res {
        match res {
            Ok(hits) => {
                for (rank_idx, hit) in hits.into_iter().enumerate() {
                    if !is_unit_allowed(&hit.unit, false) {
                        continue;
                    }
                    compact_hit_count = compact_hit_count.saturating_add(1);
                    let order_score = (1.25 - (rank_idx as f32 * 0.015)).max(0.30);
                    let idf_rank = if hit.rank.is_finite() {
                        hit.rank.clamp(0.0, 4.0)
                    } else {
                        0.0
                    };
                    let idf_bonus = (idf_rank * 0.45).min(1.65);
                    let score = (order_score + idf_bonus).min(2.8);

                    merged
                        .entry(hit.unit.unit_id.clone())
                        .and_modify(|e| {
                            e.from_compact = true;
                            e.compact_score = e.compact_score.max(score);
                            e.raw_rank = e.raw_rank.max(hit.rank);
                            e.best_rank = e.best_rank.min(rank_idx);
                        })
                        .or_insert(Acc {
                            unit: hit.unit,
                            raw_rank: hit.rank,
                            compact_score: score,
                            source_score: 0.0,
                            from_compact: true,
                            from_source: false,
                            has_source_window: false,
                            best_rank: rank_idx,
                        });
                }
            }
            Err(err) => {
                let safe_err = sanitize_error_for_log(&ApplicationError::from(err));
                diagnostics.push(format!("{diag_prefix} fts_search_error: {safe_err}"));
            }
        }
    }

    if let Some(res) = source_res {
        match res {
            Ok(hits) => {
                for (rank_idx, hit) in hits.into_iter().enumerate() {
                    if !is_unit_allowed(&hit.unit, true) {
                        continue;
                    }
                    source_hit_count = source_hit_count.saturating_add(1);
                    let source_rank = if hit.rank.is_finite() {
                        hit.rank.clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let order_score = (0.95 - (rank_idx as f32 * 0.012)).max(0.25);
                    let score = (order_score + source_rank * 1.10).min(2.05);

                    merged
                        .entry(hit.unit.unit_id.clone())
                        .and_modify(|e| {
                            e.from_source = true;
                            e.source_score = e.source_score.max(score);
                            if merge_source_compact_text_if_enriched(&mut e.unit, &hit.unit) {
                                e.has_source_window = true;
                            }
                        })
                        .or_insert(Acc {
                            unit: hit.unit,
                            raw_rank: source_rank,
                            compact_score: 0.0,
                            source_score: score,
                            from_compact: false,
                            from_source: true,
                            has_source_window: true,
                            best_rank: compact_limit.saturating_add(rank_idx),
                        });
                }
            }
            Err(err) => {
                let safe_err = sanitize_error_for_log(&ApplicationError::from(err));
                diagnostics.push(format!("{diag_prefix} source_fts_search_error: {safe_err}"));
            }
        }
    }

    if merged.is_empty() {
        return Vec::new();
    }

    // Bounded multi-cue entry aggregation: entries corroborated across multiple distinct units
    // and/or both compact & source channels get a capped boost while staying under the 2.8 ceiling.
    let mut entry_stats = HashMap::<EntryKey, (usize, bool, bool)>::new();
    for item in merged.values() {
        let key = (item.unit.book_name.clone(), item.unit.uid);
        entry_stats
            .entry(key)
            .and_modify(|(count, any_compact, any_source)| {
                *count = count.saturating_add(1);
                *any_compact |= item.from_compact;
                *any_source |= item.from_source;
            })
            .or_insert((1, item.from_compact, item.from_source));
    }

    let mut multi_cue_boosted_entries = 0usize;
    let mut entry_bonuses = HashMap::<EntryKey, f32>::new();
    for (key, (distinct_units, any_compact, any_source)) in entry_stats {
        if !any_source {
            continue;
        }
        let extra_units = distinct_units.saturating_sub(1).min(3) as f32;
        let multi_unit_bonus = extra_units * 0.18;
        let cross_channel_bonus = if any_compact { 0.15 } else { 0.0 };
        let bonus = (multi_unit_bonus + cross_channel_bonus).min(0.60);
        if bonus > 0.0 {
            multi_cue_boosted_entries = multi_cue_boosted_entries.saturating_add(1);
            entry_bonuses.insert(key, bonus);
        }
    }

    let mut results = Vec::<(f32, bool, usize, MergedFtsUnitHit)>::with_capacity(merged.len());
    for item in merged.into_values() {
        let key = (item.unit.book_name.clone(), item.unit.uid);
        let entry_bonus = entry_bonuses.get(&key).copied().unwrap_or(0.0);
        let dual_unit_bonus = if item.from_compact && item.from_source {
            0.20
        } else {
            0.0
        };
        let final_score =
            (item.compact_score.max(item.source_score) + dual_unit_bonus + entry_bonus).min(2.8);
        results.push((
            final_score,
            item.from_compact,
            item.best_rank,
            MergedFtsUnitHit {
                hit: CompiledUnitFtsHit {
                    unit: item.unit,
                    rank: item.raw_rank,
                },
                score: final_score,
                has_source_window: item.has_source_window,
            },
        ));
    }

    results.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.3.hit.unit.unit_id.cmp(&b.3.hit.unit.unit_id))
    });

    if source_hit_count > 0 {
        diagnostics.push(format!(
            "{diag_prefix} source_fts_merged: terms={} compact_hits={compact_hit_count} source_hits={source_hit_count} merged_hits={} multi_cue_entries={multi_cue_boosted_entries}",
            source_terms.len(),
            results.len(),
        ));
    }

    results.into_iter().map(|(_, _, _, item)| item).collect()
}

async fn run_indexed_fts_search(
    service: &WorldCompilerService,
    query_signals: &QuerySignals,
    active_anchors: &[String],
    book_names: &[String],
    header_by_key: &HashMap<EntryKey, WorldEntryHeader>,
    ineligible_entries: &HashSet<EntryKey>,
    diagnostics: &mut Vec<String>,
) -> (
    Vec<CompiledUnitFtsHit>,
    HashMap<String, f32>,
    Vec<String>,
    HashMap<String, (String, String)>,
) {
    let source_terms = build_source_fts_terms_for_turn(query_signals, active_anchors);
    let merged = search_merged_fts_units(
        service,
        &query_signals.fts_query,
        &source_terms,
        book_names,
        None,
        Some(header_by_key),
        ineligible_entries,
        FTS_SEARCH_LIMIT,
        SOURCE_FTS_SEARCH_LIMIT,
        "planner",
        diagnostics,
    )
    .await;

    let mut fts_scores = HashMap::<String, f32>::with_capacity(merged.len());
    let mut fts_ordered_ids = Vec::<String>::with_capacity(merged.len());
    let mut filtered_hits = Vec::<CompiledUnitFtsHit>::with_capacity(merged.len());
    let mut source_compact_overrides = HashMap::<String, (String, String)>::new();

    for item in merged {
        let uid = item.hit.unit.unit_id.clone();
        if item.has_source_window && !is_unit_dynamic_for_source_fts(&item.hit.unit) {
            source_compact_overrides.insert(
                uid.clone(),
                (
                    item.hit.unit.content_sha256.clone(),
                    item.hit.unit.compact_text.clone(),
                ),
            );
        }
        if !fts_scores.contains_key(&uid) {
            fts_ordered_ids.push(uid.clone());
        }
        fts_scores
            .entry(uid)
            .and_modify(|s| *s = s.max(item.score))
            .or_insert(item.score);
        filtered_hits.push(item.hit);
    }

    (
        filtered_hits,
        fts_scores,
        fts_ordered_ids,
        source_compact_overrides,
    )
}

fn compute_focused_max_raw_vector_score(
    out: &HybridVectorRecallOutput,
    unfocused_sensory_books: &HashSet<&str>,
) -> f32 {
    if unfocused_sensory_books.is_empty() {
        out.max_raw_vector_score
    } else {
        out.max_raw_vector_score_by_book
            .iter()
            .filter(|(book, _)| !unfocused_sensory_books.contains(book.as_str()))
            .map(|(_, &score)| score)
            .fold(0.0_f32, f32::max)
    }
}

fn build_vector_query_text(query_signals: &QuerySignals) -> (String, bool) {
    let active = query_signals.active_user_text.trim();
    if query_signals.turn_mode == TurnContinuityMode::Continuation {
        let last_user = query_signals.last_user_text.trim();
        if !last_user.is_empty() {
            // Pure minimal acknowledgement/ellipsis continuations ("嗯", "继续呢", "go on", "...")
            // add zero semantic signal and would bust query embedding cache reuse; reuse `last_user` verbatim.
            let query = if active.is_empty() || is_pure_minimal_continuation_ack(active) {
                last_user.to_string()
            } else {
                format!("{last_user}\n{active}")
            };
            return (query, true);
        }
    }
    if !active.is_empty() {
        return (active.to_string(), false);
    }
    if query_signals.turn_mode != TurnContinuityMode::TopicPivot {
        let recent = query_signals.recent_scan_text.trim();
        if !recent.is_empty() {
            return (recent.to_string(), true);
        }
    }
    (String::new(), false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BookVectorIndexMode {
    UnitLevel,
    EntryLevelFallback,
}

fn build_stepped_vector_limits(base_top_k: usize) -> Vec<usize> {
    let mut steps = Vec::with_capacity(3);
    for raw in [
        base_top_k,
        base_top_k
            .saturating_mul(3)
            .min(VECTOR_STEPPED_EXPANSION_CAP),
        base_top_k
            .saturating_mul(8)
            .min(VECTOR_STEPPED_EXPANSION_CAP),
    ] {
        if steps.last().is_none_or(|&prev| raw > prev) {
            steps.push(raw);
        }
    }
    steps
}

fn resolve_unit_vector_hit(
    unit: &CompiledUnit,
    unit_vector_hits: &HashMap<String, (usize, f32)>,
    entry_vector_hits: &HashMap<EntryKey, (usize, f32)>,
    unit_hit_entries: Option<&HashSet<EntryKey>>,
    entry_unit_ids: Option<&Vec<String>>,
) -> Option<ResolvedVectorHit> {
    if let Some(&(rank, score)) = unit_vector_hits.get(&unit.unit_id) {
        return Some(ResolvedVectorHit {
            rank,
            score,
            is_direct_unit: true,
        });
    }
    let entry_key = (unit.book_name.clone(), unit.uid);
    let has_unit_hits_for_entry = match unit_hit_entries {
        Some(entries) => entries.contains(&entry_key),
        None => {
            let prefix = format!("{}#{}#", unit.book_name, unit.uid);
            unit_vector_hits.keys().any(|id| id.starts_with(&prefix))
                || entry_unit_ids
                    .is_some_and(|ids| ids.iter().any(|id| unit_vector_hits.contains_key(id)))
        }
    };
    if has_unit_hits_for_entry {
        // Entry matched at unit-level (`wi_units:{book}`); never smear its rolled-up entry
        // vector hit onto unrelated sibling units of the same entry.
        return None;
    }
    entry_vector_hits
        .get(&entry_key)
        .copied()
        .map(|(rank, score)| ResolvedVectorHit {
            rank,
            score,
            is_direct_unit: false,
        })
}

/// Queries unit-level dense vector collections (`wi_units:{book}`) with fallback to legacy
/// entry-level collections (`wi:{book}`), applying stepped post-filter expansion to recover
/// valid hits behind ineligible/stale distractors.
///
/// Zero-cost no-op when vector services are not configured, `query_text` is blank, or no
/// requested book has an existing vector index under `local_embedding_model`.
#[allow(clippy::too_many_arguments)]
async fn query_vector_recall_hybrid_batch_internal(
    service: &WorldCompilerService,
    book_names: &[String],
    query_texts: &[&str],
    local_embedding_model: LocalEmbeddingModel,
    top_k: usize,
    min_score: f32,
    auto_vector_index_enabled: bool,
    sync_unit_vectors_inline: bool,
    claimed_model_epochs: Option<&HashMap<String, u64>>,
    header_by_key: &HashMap<EntryKey, WorldEntryHeader>,
    ineligible_entries: &HashSet<EntryKey>,
    diagnostics: &mut Vec<String>,
) -> Vec<HybridVectorRecallOutput> {
    let (Some(vector_repo), Some(embedding_service)) =
        (service.vector_repository(), service.embedding_service())
    else {
        return (0..query_texts.len())
            .map(|_| HybridVectorRecallOutput::default())
            .collect();
    };
    query_vector_recall_batch_with_deps_and_epochs(
        vector_repo.as_ref(),
        embedding_service.as_ref(),
        service.world_compiler_repository().as_ref(),
        Some(service),
        book_names,
        query_texts,
        local_embedding_model,
        top_k,
        min_score,
        auto_vector_index_enabled,
        sync_unit_vectors_inline,
        claimed_model_epochs,
        header_by_key,
        ineligible_entries,
        diagnostics,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn query_vector_recall_hybrid_internal(
    service: &WorldCompilerService,
    book_names: &[String],
    query_text: &str,
    local_embedding_model: LocalEmbeddingModel,
    top_k: usize,
    min_score: f32,
    auto_vector_index_enabled: bool,
    sync_unit_vectors_inline: bool,
    claimed_model_epochs: Option<&HashMap<String, u64>>,
    header_by_key: &HashMap<EntryKey, WorldEntryHeader>,
    ineligible_entries: &HashSet<EntryKey>,
    diagnostics: &mut Vec<String>,
) -> HybridVectorRecallOutput {
    query_vector_recall_hybrid_batch_internal(
        service,
        book_names,
        &[query_text],
        local_embedding_model,
        top_k,
        min_score,
        auto_vector_index_enabled,
        sync_unit_vectors_inline,
        claimed_model_epochs,
        header_by_key,
        ineligible_entries,
        diagnostics,
    )
    .await
    .pop()
    .unwrap_or_default()
}

fn is_unit_vector_match_fresh(
    header: &WorldEntryHeader,
    loaded_units_by_entry: &HashMap<EntryKey, HashMap<String, CompiledUnit>>,
    entry_key: &EntryKey,
    unit_id: &str,
    vector_hash: i64,
) -> bool {
    loaded_units_by_entry
        .get(entry_key)
        .and_then(|units| units.get(unit_id))
        .is_some_and(|unit| {
            (header.content_sha256.is_empty() || unit.content_sha256 == header.content_sha256)
                && vector_hash == compute_unit_vector_hash(unit, header)
        })
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn query_vector_recall_with_deps(
    vector_repo: &dyn VectorRepository,
    embedding_service: &EmbeddingService,
    compiler_repo: &dyn WorldCompilerRepository,
    service: Option<&WorldCompilerService>,
    book_names: &[String],
    query_text: &str,
    local_embedding_model: LocalEmbeddingModel,
    top_k: usize,
    min_score: f32,
    auto_vector_index_enabled: bool,
    sync_unit_vectors_inline: bool,
    header_by_key: &HashMap<EntryKey, WorldEntryHeader>,
    ineligible_entries: &HashSet<EntryKey>,
    diagnostics: &mut Vec<String>,
) -> HybridVectorRecallOutput {
    query_vector_recall_with_deps_and_epochs(
        vector_repo,
        embedding_service,
        compiler_repo,
        service,
        book_names,
        query_text,
        local_embedding_model,
        top_k,
        min_score,
        auto_vector_index_enabled,
        sync_unit_vectors_inline,
        None,
        header_by_key,
        ineligible_entries,
        diagnostics,
    )
    .await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn query_vector_recall_with_deps_and_epochs(
    vector_repo: &dyn VectorRepository,
    embedding_service: &EmbeddingService,
    compiler_repo: &dyn WorldCompilerRepository,
    service: Option<&WorldCompilerService>,
    book_names: &[String],
    query_text: &str,
    local_embedding_model: LocalEmbeddingModel,
    top_k: usize,
    min_score: f32,
    auto_vector_index_enabled: bool,
    sync_unit_vectors_inline: bool,
    claimed_model_epochs: Option<&HashMap<String, u64>>,
    header_by_key: &HashMap<EntryKey, WorldEntryHeader>,
    ineligible_entries: &HashSet<EntryKey>,
    diagnostics: &mut Vec<String>,
) -> HybridVectorRecallOutput {
    query_vector_recall_batch_with_deps_and_epochs(
        vector_repo,
        embedding_service,
        compiler_repo,
        service,
        book_names,
        &[query_text],
        local_embedding_model,
        top_k,
        min_score,
        auto_vector_index_enabled,
        sync_unit_vectors_inline,
        claimed_model_epochs,
        header_by_key,
        ineligible_entries,
        diagnostics,
    )
    .await
    .pop()
    .unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
async fn query_vector_recall_batch_with_deps_and_epochs(
    vector_repo: &dyn VectorRepository,
    embedding_service: &EmbeddingService,
    compiler_repo: &dyn WorldCompilerRepository,
    service: Option<&WorldCompilerService>,
    book_names: &[String],
    query_texts: &[&str],
    local_embedding_model: LocalEmbeddingModel,
    top_k: usize,
    min_score: f32,
    auto_vector_index_enabled: bool,
    sync_unit_vectors_inline: bool,
    claimed_model_epochs: Option<&HashMap<String, u64>>,
    header_by_key: &HashMap<EntryKey, WorldEntryHeader>,
    ineligible_entries: &HashSet<EntryKey>,
    diagnostics: &mut Vec<String>,
) -> Vec<HybridVectorRecallOutput> {
    let mut outputs: Vec<HybridVectorRecallOutput> = (0..query_texts.len())
        .map(|_| HybridVectorRecallOutput::default())
        .collect();
    if query_texts.is_empty() || book_names.is_empty() || top_k == 0 {
        return outputs;
    }
    let non_empty: Vec<(usize, String)> = query_texts
        .iter()
        .enumerate()
        .filter_map(|(idx, raw)| {
            let trimmed = raw.trim();
            (!trimmed.is_empty()).then(|| (idx, trimmed.to_string()))
        })
        .collect();
    if non_empty.is_empty() {
        return outputs;
    }

    let base_top_k = clamp_vector_top_k(top_k);
    let clamped_min_score = clamp_vector_min_score(min_score);
    let step_limits = build_stepped_vector_limits(base_top_k);
    let target_valid = base_top_k.clamp(4, 16);

    struct IndexedBookEntry {
        book: String,
        mode: BookVectorIndexMode,
        scope: VectorScope,
        unit_any_hashes: HashSet<i64>,
    }

    struct ResolvedBookVectorTarget {
        book: String,
        mode: BookVectorIndexMode,
        scope: VectorScope,
        partial_entry_fallback: Option<(VectorScope, HashSet<i64>)>,
    }

    let ctx = service.map_or_else(
        || EmbeddingSourceContext::local_default(local_embedding_model),
        |svc| svc.embedding_context(local_embedding_model),
    );
    let mut indexed_books = Vec::<IndexedBookEntry>::new();
    let mut unindexed_books = Vec::new();
    let mut seen_books = HashSet::<&str>::new();

    for book in book_names {
        if !seen_books.insert(book.as_str()) {
            continue;
        }
        let unit_scope = ctx.scope(&unit_vector_collection_id(book));
        match vector_repo.list_hashes(&unit_scope).await {
            Ok(hashes) if !hashes.is_empty() => {
                indexed_books.push(IndexedBookEntry {
                    book: book.clone(),
                    mode: BookVectorIndexMode::UnitLevel,
                    scope: unit_scope,
                    unit_any_hashes: hashes.into_iter().collect(),
                });
            }
            Ok(_) | Err(DomainError::NotFound(_)) => {
                let entry_scope = ctx.scope(&format!("wi:{book}"));
                match vector_repo.list_hashes(&entry_scope).await {
                    Ok(hashes) if !hashes.is_empty() => {
                        indexed_books.push(IndexedBookEntry {
                            book: book.clone(),
                            mode: BookVectorIndexMode::EntryLevelFallback,
                            scope: entry_scope,
                            unit_any_hashes: HashSet::new(),
                        });
                    }
                    Ok(_) | Err(DomainError::NotFound(_)) => {
                        unindexed_books.push(book.clone());
                    }
                    Err(err) => {
                        let safe_err = sanitize_error_for_log(&ApplicationError::from(err));
                        diagnostics.push(format!(
                            "planner vector_list_hashes_error[{book}]: {safe_err}"
                        ));
                    }
                }
            }
            Err(err) => {
                let safe_err = sanitize_error_for_log(&ApplicationError::from(err));
                diagnostics.push(format!(
                    "planner vector_list_hashes_error[{book}]: {safe_err}"
                ));
            }
        }
    }

    if !unindexed_books.is_empty() {
        diagnostics.push(format!(
            "planner vector_recall: skipped unindexed books [{}]",
            unindexed_books.join(", ")
        ));
    }
    if indexed_books.is_empty() {
        return outputs;
    }

    if service.is_some_and(WorldCompilerService::is_embedding_route_cancelled) {
        diagnostics.push("planner vector_embed_cancelled: route_invalidated".to_string());
        return outputs;
    }

    // Cache query embeddings ONLY for remote HTTP routes (`VectorSource::OpenAi`) where every
    // call incurs network RTT (~1.5-2.3s). Local Candle routes remain uncached so local model
    // upgrades / same-model dimension switches probe live `query_dim` on every turn.
    let use_query_embed_cache =
        ctx.source == crate::services::world_compiler_service::VectorSource::OpenAi;
    let mut cached_vecs: Vec<Option<Vec<f32>>> = vec![None; non_empty.len()];
    let mut miss_positions = Vec::<usize>::new();
    let mut miss_texts = Vec::<String>::new();
    let mut cache_hits = 0usize;
    let mut cache_generation: Option<u64> = None;

    if use_query_embed_cache && let Some(svc) = service {
        let query_refs: Vec<&str> = non_empty.iter().map(|(_, q)| q.as_str()).collect();
        let Some((generation, lookup_hits)) =
            svc.lookup_cached_query_embeddings(&ctx.profile, &query_refs)
        else {
            diagnostics.push("planner vector_embed_cancelled: route_invalidated".to_string());
            return outputs;
        };
        cache_generation = Some(generation);
        for (slot_idx, hit_opt) in lookup_hits.into_iter().enumerate() {
            if let Some(hit_vec) = hit_opt {
                cached_vecs[slot_idx] = Some(hit_vec);
                cache_hits = cache_hits.saturating_add(1);
            } else {
                miss_positions.push(slot_idx);
                miss_texts.push(non_empty[slot_idx].1.clone());
            }
        }
    } else {
        for (slot_idx, (_, q)) in non_empty.iter().enumerate() {
            miss_positions.push(slot_idx);
            miss_texts.push(q.clone());
        }
    }

    let mut authoritative_fetched_dim: Option<usize> = None;
    if !miss_texts.is_empty() {
        let embed_result = {
            let _fg_query_guard = service.map(WorldCompilerService::begin_foreground_vector_query);
            match service {
                Some(svc) => {
                    svc.embed_units(embedding_service, local_embedding_model, miss_texts, true)
                        .await
                }
                None => {
                    embedding_service
                        .embed_local(local_embedding_model, miss_texts, true)
                        .await
                }
            }
        };
        let fetched_vecs = match embed_result {
            Ok(vecs) => {
                if vecs.len() != miss_positions.len() {
                    if vecs.is_empty() {
                        diagnostics.push("planner vector_embed_empty".to_string());
                    } else {
                        diagnostics.push(format!(
                            "planner vector_embed_count_mismatch: expected={} got={}",
                            miss_positions.len(),
                            vecs.len()
                        ));
                    }
                    return outputs;
                }
                vecs
            }
            Err(err) => {
                let safe_err = sanitize_error_for_log(&err);
                diagnostics.push(format!("planner vector_embed_error: {safe_err}"));
                return outputs;
            }
        };

        // Treat freshly fetched remote vectors as authoritative for `query_dim`. If any cached
        // hit in this batch came from an older dimension under the same endpoint+model profile,
        // drop those stale slots safely rather than querying with stale dimensions; the writeback
        // call below atomically evicts all stale-dim entries for this profile under one lock
        // (covering both partial-hit batches and cross-request full-miss dimension upgrades).
        authoritative_fetched_dim = fetched_vecs.iter().find(|v| !v.is_empty()).map(Vec::len);
        let mut dim_mismatch_slots = 0usize;
        if let Some(auth_dim) = authoritative_fetched_dim {
            for slot in &mut cached_vecs {
                if let Some(hit) = slot.as_ref()
                    && hit.len() != auth_dim
                {
                    *slot = None;
                    dim_mismatch_slots = dim_mismatch_slots.saturating_add(1);
                }
            }
        }

        let mut to_cache = Vec::<(&str, Vec<f32>)>::new();
        for (slot_idx, vec) in miss_positions.iter().copied().zip(fetched_vecs) {
            if use_query_embed_cache
                && authoritative_fetched_dim.is_none_or(|auth_dim| vec.len() == auth_dim)
            {
                to_cache.push((non_empty[slot_idx].1.as_str(), vec.clone()));
            }
            cached_vecs[slot_idx] = Some(vec);
        }

        if use_query_embed_cache
            && let (Some(svc), Some(expected_gen)) = (service, cache_generation)
            && !to_cache.is_empty()
        {
            match svc.put_cached_query_embeddings_if_gen(expected_gen, &ctx.profile, &to_cache) {
                Some(evicted) => {
                    if let Some(auth_dim) = authoritative_fetched_dim
                        && (dim_mismatch_slots > 0 || evicted > 0)
                    {
                        diagnostics.push(format!(
                            "planner vector_query_embed_cache_dim_evicted: expected_dim={auth_dim} mismatch_slots={dim_mismatch_slots} evicted={evicted}"
                        ));
                    }
                }
                None => {
                    diagnostics.push(
                        "planner vector_query_embed_cache_stale_write_rejected: route_or_gen_changed"
                            .to_string(),
                    );
                    if svc.is_embedding_route_cancelled() {
                        return outputs;
                    }
                }
            }
        }
    }

    if service.is_some_and(WorldCompilerService::is_embedding_route_cancelled) {
        diagnostics.push("planner vector_embed_cancelled: route_invalidated".to_string());
        return outputs;
    }

    if cache_hits > 0 {
        diagnostics.push(format!(
            "planner vector_query_embed_cache: hits={cache_hits} misses={}",
            miss_positions.len()
        ));
    }

    let query_vecs: Vec<Vec<f32>> = cached_vecs
        .into_iter()
        .map(Option::unwrap_or_default)
        .collect();
    let Some(query_dim) = authoritative_fetched_dim
        .or_else(|| query_vecs.iter().find(|v| !v.is_empty()).map(Vec::len))
    else {
        diagnostics.push("planner vector_embed_empty".to_string());
        return outputs;
    };

    // Resolve per-book dimension partitions and fallback scopes ONCE across the batch.
    let mut resolved_targets = Vec::<ResolvedBookVectorTarget>::with_capacity(indexed_books.len());
    let mut background_vector_sync_queued = Vec::<String>::new();

    for IndexedBookEntry {
        book,
        mut mode,
        mut scope,
        unit_any_hashes,
    } in indexed_books
    {
        // When `wi_units:{book}` is partially populated in `query_dim` (e.g. dimension partition
        // mismatch with auto-sync off, or non-blocking background sync still in flight), query
        // legacy `wi:{book}` in `query_dim` as a complementary fallback for entries whose unit
        // vectors are not yet present in `query_dim`.
        let mut partial_entry_fallback: Option<(VectorScope, HashSet<i64>)> = None;

        // Reuse the already-computed `query_dim` to detect same-`LocalEmbeddingModel`
        // dimension partition mismatches with zero extra warm-check embedding calls.
        if mode == BookVectorIndexMode::UnitLevel {
            let dim_hashes_opt: Option<HashSet<i64>> = match vector_repo
                .list_hashes_for_dimension(&scope, query_dim)
                .await
            {
                Ok(hashes) => Some(hashes.into_iter().collect()),
                Err(DomainError::NotFound(_)) => Some(HashSet::new()),
                Err(err) => {
                    let safe_err = sanitize_error_for_log(&ApplicationError::from(err));
                    diagnostics.push(format!(
                        "planner vector_list_hashes_dim_error[{book}]: {safe_err}"
                    ));
                    None
                }
            };

            if let Some(dim_hash_set) = dim_hashes_opt {
                let missing_in_dim = dim_hash_set.is_empty()
                    || unit_any_hashes.iter().any(|h| !dim_hash_set.contains(h));
                let bg_sync_in_flight = service.is_some_and(|svc| {
                    svc.is_book_unit_vector_sync_in_flight(&book, &scope.profile)
                });

                if missing_in_dim {
                    if let Some(svc) = service {
                        svc.invalidate_unit_vector_sync_cache(&book, &scope.profile);
                    }
                    if auto_vector_index_enabled
                        && sync_unit_vectors_inline
                        && let Some(svc) = service
                    {
                        diagnostics.push(format!(
                            "vector: dimension_mismatch_self_heal[{book}] query_dim={query_dim} dim_hashes={} total_hashes={}",
                            dim_hash_set.len(),
                            unit_any_hashes.len(),
                        ));
                        if let Err(err) = svc
                            .sync_unit_vectors_for_books_with_dimension(
                                std::slice::from_ref(&book),
                                local_embedding_model,
                                Some(query_dim),
                                diagnostics,
                            )
                            .await
                        {
                            let safe_err = sanitize_error_for_log(&err);
                            diagnostics.push(format!(
                                "planner vector_dim_self_heal_error[{book}]: {safe_err}"
                            ));
                        }
                        let healed_has_dim = matches!(
                            vector_repo
                                .list_hashes_for_dimension(&scope, query_dim)
                                .await,
                            Ok(ref hashes) if !hashes.is_empty()
                        );
                        if !healed_has_dim {
                            let entry_scope = ctx.scope(&format!("wi:{book}"));
                            if matches!(
                                vector_repo
                                    .list_hashes_for_dimension(&entry_scope, query_dim)
                                    .await,
                                Ok(ref hashes) if !hashes.is_empty()
                            ) {
                                mode = BookVectorIndexMode::EntryLevelFallback;
                                scope = entry_scope;
                            } else {
                                continue;
                            }
                        }
                    } else {
                        if auto_vector_index_enabled
                            && !sync_unit_vectors_inline
                            && let Some(svc) = service
                        {
                            let queued = svc.schedule_background_unit_vector_sync_with_epochs(
                                std::slice::from_ref(&book),
                                book_names,
                                local_embedding_model,
                                Some(query_dim),
                                claimed_model_epochs,
                                diagnostics,
                            );
                            extend_unique_books(&mut background_vector_sync_queued, &queued);
                        }

                        let entry_scope = ctx.scope(&format!("wi:{book}"));
                        if dim_hash_set.is_empty() {
                            diagnostics.push(format!(
                                "vector: dimension_partition_empty[{book}] query_dim={query_dim}; checking entry-level fallback"
                            ));
                            match vector_repo
                                .list_hashes_for_dimension(&entry_scope, query_dim)
                                .await
                            {
                                Ok(entry_hashes) if !entry_hashes.is_empty() => {
                                    mode = BookVectorIndexMode::EntryLevelFallback;
                                    scope = entry_scope;
                                }
                                Ok(_) | Err(DomainError::NotFound(_)) => continue,
                                Err(err) => {
                                    let safe_err =
                                        sanitize_error_for_log(&ApplicationError::from(err));
                                    diagnostics.push(format!(
                                        "planner vector_list_hashes_error[{book}]: {safe_err}"
                                    ));
                                    continue;
                                }
                            }
                        } else {
                            diagnostics.push(format!(
                                "vector: dimension_partition_partial[{book}] query_dim={query_dim} dim_hashes={} total_hashes={}; checking entry-level fallback",
                                dim_hash_set.len(),
                                unit_any_hashes.len(),
                            ));
                            match vector_repo
                                .list_hashes_for_dimension(&entry_scope, query_dim)
                                .await
                            {
                                Ok(entry_hashes) if !entry_hashes.is_empty() => {
                                    partial_entry_fallback = Some((entry_scope, dim_hash_set));
                                }
                                Ok(_) | Err(DomainError::NotFound(_)) => {}
                                Err(err) => {
                                    let safe_err =
                                        sanitize_error_for_log(&ApplicationError::from(err));
                                    diagnostics.push(format!(
                                        "planner vector_list_hashes_error[{book}]: {safe_err}"
                                    ));
                                }
                            }
                        }
                    }
                } else if bg_sync_in_flight {
                    let entry_scope = ctx.scope(&format!("wi:{book}"));
                    if matches!(
                        vector_repo
                            .list_hashes_for_dimension(&entry_scope, query_dim)
                            .await,
                        Ok(ref entry_hashes) if !entry_hashes.is_empty()
                    ) {
                        partial_entry_fallback = Some((entry_scope, dim_hash_set));
                    }
                }
            }
        }

        resolved_targets.push(ResolvedBookVectorTarget {
            book,
            mode,
            scope,
            partial_entry_fallback,
        });
    }

    // Share SQLite unit-hydration freshness cache across all queries in the batch.
    let mut loaded_units_by_entry = HashMap::<EntryKey, HashMap<String, CompiledUnit>>::new();
    let mut attempted_load_keys = HashSet::<EntryKey>::new();
    let mut pending_bg_sync_queued = Some(background_vector_sync_queued);

    for ((orig_idx, _), query_vec) in non_empty.into_iter().zip(query_vecs) {
        if query_vec.is_empty() {
            diagnostics.push("planner vector_embed_empty".to_string());
            continue;
        }
        if query_vec.len() != query_dim {
            diagnostics.push(format!(
                "planner vector_embed_dim_mismatch: expected={query_dim} got={}",
                query_vec.len()
            ));
            continue;
        }

        let mut all_unit_scores = HashMap::<String, f32>::new();
        let mut all_entry_scores = HashMap::<EntryKey, f32>::new();
        let mut unit_hit_entries = HashSet::<EntryKey>::new();
        let mut unit_to_entry = HashMap::<String, EntryKey>::new();
        let mut total_stale_count = 0usize;
        let mut max_raw_vector_score = 0.0_f32;
        let mut max_raw_vector_score_by_book = HashMap::<String, f32>::new();

        for target in &resolved_targets {
            let book = &target.book;
            let mode = target.mode;
            let scope = &target.scope;

            let mut final_limit = base_top_k;
            let mut book_unit_scores = HashMap::<String, f32>::new();
            let mut book_unit_entries = HashMap::<String, EntryKey>::new();
            let mut book_entry_scores = HashMap::<EntryKey, f32>::new();
            let mut book_max_raw_score = 0.0_f32;
            let mut filtered_ineligible = 0usize;
            let mut stale_for_book = 0usize;
            let mut query_failed = false;

            for &step_limit in &step_limits {
                final_limit = step_limit;
                book_unit_scores.clear();
                book_unit_entries.clear();
                book_entry_scores.clear();
                filtered_ineligible = 0;
                stale_for_book = 0;

                let matches = match vector_repo
                    .query(scope, query_vec.clone(), step_limit)
                    .await
                {
                    Ok(m) => m,
                    Err(DomainError::NotFound(_)) => break,
                    Err(err) => {
                        let safe_err = sanitize_error_for_log(&ApplicationError::from(err));
                        diagnostics.push(format!("planner vector_query_error[{book}]: {safe_err}"));
                        query_failed = true;
                        break;
                    }
                };
                let raw_len = matches.len();

                match mode {
                    BookVectorIndexMode::UnitLevel => {
                        let mut candidates = Vec::with_capacity(raw_len);
                        let mut rescue_candidates = Vec::new();
                        let mut missing_keys = Vec::<EntryKey>::new();
                        let mut seen_missing = HashSet::<EntryKey>::new();

                        for m in matches {
                            let entry_key = (book.clone(), m.metadata.index);
                            if !m.score.is_finite() {
                                continue;
                            }
                            if m.score < clamped_min_score {
                                if m.score >= ZERO_HIT_RESCUE_MIN_RAW_VECTOR_SCORE
                                    && m.score > book_max_raw_score
                                    && !ineligible_entries.contains(&entry_key)
                                    && header_by_key
                                        .get(&entry_key)
                                        .is_some_and(|header| !header.disabled)
                                {
                                    rescue_candidates.push((entry_key, m));
                                }
                                continue;
                            }
                            if ineligible_entries.contains(&entry_key) {
                                filtered_ineligible += 1;
                                continue;
                            }
                            if !header_by_key.contains_key(&entry_key) {
                                stale_for_book += 1;
                                continue;
                            }
                            if !attempted_load_keys.contains(&entry_key)
                                && seen_missing.insert(entry_key.clone())
                            {
                                missing_keys.push(entry_key.clone());
                            }
                            candidates.push((entry_key, m));
                        }

                        if !missing_keys.is_empty() {
                            match compiler_repo
                                .list_compiled_units_for_entries(&missing_keys)
                                .await
                            {
                                Ok(units) => {
                                    for key in &missing_keys {
                                        attempted_load_keys.insert(key.clone());
                                    }
                                    for unit in units {
                                        let k = (unit.book_name.clone(), unit.uid);
                                        loaded_units_by_entry
                                            .entry(k)
                                            .or_default()
                                            .insert(unit.unit_id.clone(), unit);
                                    }
                                }
                                Err(err) => {
                                    let safe_err =
                                        sanitize_error_for_log(&ApplicationError::from(err));
                                    diagnostics.push(format!(
                                        "planner vector_unit_load_error[{book}]: {safe_err}"
                                    ));
                                    query_failed = true;
                                    break;
                                }
                            }
                        }

                        for (entry_key, m) in candidates {
                            let Some(header) = header_by_key.get(&entry_key) else {
                                stale_for_book += 1;
                                continue;
                            };
                            if !is_unit_vector_match_fresh(
                                header,
                                &loaded_units_by_entry,
                                &entry_key,
                                m.metadata.text.as_str(),
                                m.metadata.hash,
                            ) {
                                stale_for_book += 1;
                                continue;
                            }
                            if !header.disabled {
                                book_max_raw_score = book_max_raw_score.max(m.score);
                            }
                            let unit_id = m.metadata.text;
                            book_unit_scores
                                .entry(unit_id.clone())
                                .and_modify(|s| *s = s.max(m.score))
                                .or_insert(m.score);
                            book_unit_entries
                                .entry(unit_id)
                                .or_insert_with(|| entry_key.clone());
                            book_entry_scores
                                .entry(entry_key)
                                .and_modify(|s| *s = s.max(m.score))
                                .or_insert(m.score);
                        }

                        // Hash-verify below-threshold rescue candidates only if no verified higher
                        // hit has already surpassed them (`m.score > book_max_raw_score`).
                        rescue_candidates.retain(|(_, m)| m.score > book_max_raw_score);
                        if !rescue_candidates.is_empty() {
                            for (entry_key, m) in &rescue_candidates {
                                if m.score <= book_max_raw_score
                                    || !attempted_load_keys.contains(entry_key)
                                {
                                    continue;
                                }
                                if let Some(header) = header_by_key.get(entry_key)
                                    && !header.disabled
                                    && is_unit_vector_match_fresh(
                                        header,
                                        &loaded_units_by_entry,
                                        entry_key,
                                        m.metadata.text.as_str(),
                                        m.metadata.hash,
                                    )
                                {
                                    book_max_raw_score = book_max_raw_score.max(m.score);
                                }
                            }

                            rescue_candidates.retain(|(entry_key, m)| {
                                m.score > book_max_raw_score
                                    && !attempted_load_keys.contains(entry_key)
                            });
                            if !rescue_candidates.is_empty() {
                                rescue_candidates.sort_by(|a, b| {
                                    b.1.score
                                        .total_cmp(&a.1.score)
                                        .then_with(|| a.1.metadata.text.cmp(&b.1.metadata.text))
                                });
                                let mut rescue_missing_keys = Vec::<EntryKey>::new();
                                let mut seen_rescue_missing = HashSet::<EntryKey>::new();
                                for (entry_key, _) in &rescue_candidates {
                                    if seen_rescue_missing.insert(entry_key.clone()) {
                                        rescue_missing_keys.push(entry_key.clone());
                                    }
                                }
                                match compiler_repo
                                    .list_compiled_units_for_entries(&rescue_missing_keys)
                                    .await
                                {
                                    Ok(units) => {
                                        for key in &rescue_missing_keys {
                                            attempted_load_keys.insert(key.clone());
                                        }
                                        for unit in units {
                                            let k = (unit.book_name.clone(), unit.uid);
                                            loaded_units_by_entry
                                                .entry(k)
                                                .or_default()
                                                .insert(unit.unit_id.clone(), unit);
                                        }
                                        for (entry_key, m) in &rescue_candidates {
                                            if m.score <= book_max_raw_score {
                                                break;
                                            }
                                            if let Some(header) = header_by_key.get(entry_key)
                                                && !header.disabled
                                                && is_unit_vector_match_fresh(
                                                    header,
                                                    &loaded_units_by_entry,
                                                    entry_key,
                                                    m.metadata.text.as_str(),
                                                    m.metadata.hash,
                                                )
                                            {
                                                book_max_raw_score =
                                                    book_max_raw_score.max(m.score);
                                                break;
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        let safe_err =
                                            sanitize_error_for_log(&ApplicationError::from(err));
                                        diagnostics.push(format!(
                                            "planner vector_rescue_unit_load_error[{book}]: {safe_err}"
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    BookVectorIndexMode::EntryLevelFallback => {
                        for m in matches {
                            let entry_key = (book.clone(), m.metadata.index);
                            let hash_valid = header_by_key.get(&entry_key).is_some_and(|header| {
                                !header.content_sha256.is_empty()
                                    && m.metadata.hash
                                        == entry_vector_hash(header.uid, &header.content_sha256)
                            });
                            if m.score.is_finite()
                                && !ineligible_entries.contains(&entry_key)
                                && hash_valid
                                && header_by_key
                                    .get(&entry_key)
                                    .is_some_and(|header| !header.disabled)
                            {
                                book_max_raw_score = book_max_raw_score.max(m.score);
                            }
                            if !m.score.is_finite() || m.score < clamped_min_score {
                                continue;
                            }
                            if ineligible_entries.contains(&entry_key) {
                                filtered_ineligible += 1;
                                continue;
                            }
                            if !hash_valid {
                                stale_for_book += 1;
                                continue;
                            }
                            book_entry_scores
                                .entry(entry_key)
                                .and_modify(|s| *s = s.max(m.score))
                                .or_insert(m.score);
                        }
                    }
                }

                let valid_count_for_book = match mode {
                    BookVectorIndexMode::UnitLevel => book_unit_scores.len(),
                    BookVectorIndexMode::EntryLevelFallback => book_entry_scores.len(),
                };
                // Stop expanding as soon as target valid hits are met, the index is exhausted, or
                // zero above-threshold candidates were lost to ineligibility/staleness (expanding
                // deeper into already-below-threshold ranks cannot yield new >= min_score hits).
                if valid_count_for_book >= target_valid
                    || raw_len < step_limit
                    || (filtered_ineligible == 0 && stale_for_book == 0)
                {
                    break;
                }
            }

            let mut book_unit_hit_entries = HashSet::<EntryKey>::new();
            if !query_failed {
                if book_max_raw_score > 0.0 {
                    max_raw_vector_score = max_raw_vector_score.max(book_max_raw_score);
                    max_raw_vector_score_by_book
                        .entry(book.clone())
                        .and_modify(|s| *s = s.max(book_max_raw_score))
                        .or_insert(book_max_raw_score);
                }
                let valid_count_for_book = match mode {
                    BookVectorIndexMode::UnitLevel => book_unit_scores.len(),
                    BookVectorIndexMode::EntryLevelFallback => book_entry_scores.len(),
                };
                if final_limit > base_top_k {
                    diagnostics.push(format!(
                        "vector: stepped_expansion[{book}] final_limit={final_limit} valid={valid_count_for_book} filtered_ineligible={filtered_ineligible} stale={stale_for_book}"
                    ));
                }

                total_stale_count += stale_for_book;

                for (unit_id, score) in book_unit_scores {
                    all_unit_scores
                        .entry(unit_id.clone())
                        .and_modify(|s| *s = s.max(score))
                        .or_insert(score);
                    if let Some(entry_key) = book_unit_entries.remove(&unit_id) {
                        book_unit_hit_entries.insert(entry_key.clone());
                        unit_hit_entries.insert(entry_key.clone());
                        unit_to_entry.insert(unit_id, entry_key);
                    }
                }
                for (entry_key, score) in book_entry_scores {
                    all_entry_scores
                        .entry(entry_key)
                        .and_modify(|s| *s = s.max(score))
                        .or_insert(score);
                }
            }

            // Complementary entry-level fallback (`wi:{book}`) when `wi_units:{book}` is non-empty
            // but incomplete in `query_dim` (Codex Round 2 P2-03 & in-flight background sync):
            // merge hash-verified `wi:{book}` hits ONLY for entries whose live unit vectors are not
            // yet completely represented in `dim_hash_set` (and did not already match at unit level).
            if let Some((fallback_scope, dim_hash_set)) = target.partial_entry_fallback.as_ref() {
                let mut partial_entry_scores = HashMap::<EntryKey, f32>::new();
                let mut fb_max_raw_score = 0.0_f32;
                let mut fb_stale = 0usize;
                let mut fb_failed = false;

                for &step_limit in &step_limits {
                    partial_entry_scores.clear();
                    let mut fb_filtered = 0usize;
                    fb_stale = 0;

                    let matches = match vector_repo
                        .query(fallback_scope, query_vec.clone(), step_limit)
                        .await
                    {
                        Ok(m) => m,
                        Err(DomainError::NotFound(_)) => break,
                        Err(err) => {
                            let safe_err = sanitize_error_for_log(&ApplicationError::from(err));
                            diagnostics.push(format!(
                                "planner vector_partial_fallback_query_error[{book}]: {safe_err}"
                            ));
                            fb_failed = true;
                            break;
                        }
                    };
                    let raw_len = matches.len();

                    let mut valid_candidates = Vec::<(EntryKey, f32)>::with_capacity(raw_len);
                    let mut missing_keys = Vec::<EntryKey>::new();
                    let mut seen_missing = HashSet::<EntryKey>::new();

                    for m in matches {
                        let entry_key = (book.clone(), m.metadata.index);
                        let hash_valid = header_by_key.get(&entry_key).is_some_and(|header| {
                            !header.content_sha256.is_empty()
                                && m.metadata.hash
                                    == entry_vector_hash(header.uid, &header.content_sha256)
                        });
                        if m.score.is_finite()
                            && !ineligible_entries.contains(&entry_key)
                            && hash_valid
                            && header_by_key
                                .get(&entry_key)
                                .is_some_and(|header| !header.disabled)
                        {
                            fb_max_raw_score = fb_max_raw_score.max(m.score);
                        }
                        if !m.score.is_finite() || m.score < clamped_min_score {
                            continue;
                        }
                        if ineligible_entries.contains(&entry_key)
                            || book_unit_hit_entries.contains(&entry_key)
                        {
                            fb_filtered += 1;
                            continue;
                        }
                        if !hash_valid {
                            fb_stale += 1;
                            continue;
                        }
                        if !attempted_load_keys.contains(&entry_key)
                            && seen_missing.insert(entry_key.clone())
                        {
                            missing_keys.push(entry_key.clone());
                        }
                        valid_candidates.push((entry_key, m.score));
                    }

                    if !missing_keys.is_empty() {
                        match compiler_repo
                            .list_compiled_units_for_entries(&missing_keys)
                            .await
                        {
                            Ok(units) => {
                                for key in &missing_keys {
                                    attempted_load_keys.insert(key.clone());
                                }
                                for unit in units {
                                    let k = (unit.book_name.clone(), unit.uid);
                                    loaded_units_by_entry
                                        .entry(k)
                                        .or_default()
                                        .insert(unit.unit_id.clone(), unit);
                                }
                            }
                            Err(err) => {
                                let safe_err = sanitize_error_for_log(&ApplicationError::from(err));
                                diagnostics.push(format!(
                                    "planner vector_partial_fallback_unit_load_error[{book}]: {safe_err}"
                                ));
                                fb_failed = true;
                                break;
                            }
                        }
                    }

                    for (entry_key, score) in valid_candidates {
                        let all_live_units_in_dim =
                            header_by_key.get(&entry_key).is_some_and(|header| {
                                loaded_units_by_entry
                                    .get(&entry_key)
                                    .is_some_and(|units_map| {
                                        let mut has_live_unit = false;
                                        for unit in units_map.values() {
                                            if !header.content_sha256.is_empty()
                                                && unit.content_sha256 != header.content_sha256
                                            {
                                                continue;
                                            }
                                            has_live_unit = true;
                                            if !dim_hash_set
                                                .contains(&compute_unit_vector_hash(unit, header))
                                            {
                                                return false;
                                            }
                                        }
                                        has_live_unit
                                    })
                            });
                        if all_live_units_in_dim {
                            fb_filtered += 1;
                            continue;
                        }
                        partial_entry_scores
                            .entry(entry_key)
                            .and_modify(|s| *s = s.max(score))
                            .or_insert(score);
                    }

                    if partial_entry_scores.len() >= target_valid
                        || raw_len < step_limit
                        || (fb_filtered == 0 && fb_stale == 0)
                    {
                        break;
                    }
                }

                if !fb_failed {
                    if fb_max_raw_score > 0.0 {
                        max_raw_vector_score = max_raw_vector_score.max(fb_max_raw_score);
                        max_raw_vector_score_by_book
                            .entry(book.clone())
                            .and_modify(|s| *s = s.max(fb_max_raw_score))
                            .or_insert(fb_max_raw_score);
                    }
                    total_stale_count += fb_stale;
                    for (entry_key, score) in partial_entry_scores {
                        all_entry_scores
                            .entry(entry_key)
                            .and_modify(|s| *s = s.max(score))
                            .or_insert(score);
                    }
                }
            }
        }

        if total_stale_count > 0 {
            diagnostics.push(format!(
                "vector: discarded {total_stale_count} stale vector hit(s) (content hash mismatch)"
            ));
        }

        let mut ranked_units: Vec<(String, f32)> = all_unit_scores.into_iter().collect();
        ranked_units.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let unit_hits: HashMap<String, (usize, f32)> = ranked_units
            .into_iter()
            .enumerate()
            .map(|(rank, (unit_id, score))| (unit_id, (rank, score)))
            .collect();

        let mut ranked_entries: Vec<(EntryKey, f32)> = all_entry_scores.into_iter().collect();
        ranked_entries.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let entry_hits: HashMap<EntryKey, (usize, f32)> = ranked_entries
            .into_iter()
            .enumerate()
            .map(|(rank, (key, score))| (key, (rank, score)))
            .collect();

        let mut loaded_units = HashMap::<String, CompiledUnit>::with_capacity(unit_hits.len());
        for (unit_id, entry_key) in &unit_to_entry {
            if unit_hits.contains_key(unit_id)
                && let Some(unit) = loaded_units_by_entry
                    .get(entry_key)
                    .and_then(|units| units.get(unit_id))
            {
                loaded_units.insert(unit_id.clone(), unit.clone());
            }
        }

        outputs[orig_idx] = HybridVectorRecallOutput {
            hits: HybridVectorHits {
                unit_hits,
                entry_hits,
            },
            unit_hit_entries,
            unit_to_entry,
            loaded_units,
            background_vector_sync_queued: pending_bg_sync_queued.take().unwrap_or_default(),
            max_raw_vector_score,
            max_raw_vector_score_by_book,
        };
    }

    if let Some(leftover) = pending_bg_sync_queued
        && !leftover.is_empty()
        && let Some(first) = outputs.first_mut()
    {
        first.background_vector_sync_queued = leftover;
    }

    if service.is_some_and(WorldCompilerService::is_embedding_route_cancelled) {
        diagnostics.push("planner vector_embed_cancelled: route_invalidated".to_string());
        return vec![HybridVectorRecallOutput::default(); outputs.len()];
    }

    outputs
}

/// Executes up to 4 per-query merged FTS5 searches concurrently per chunk with zero extra
/// crate dependencies, returning hits and diagnostics in deterministic query order.
async fn run_agent_fts_queries_concurrently(
    service: &WorldCompilerService,
    clean_queries: &[&str],
    scoped_book_names: &[String],
    allowed_books: &HashSet<String>,
    state: &IndexedRetrievalState,
    per_query_limit: usize,
) -> (Vec<Vec<MergedFtsUnitHit>>, Vec<Vec<String>>) {
    async fn run_one(
        service: &WorldCompilerService,
        query_opt: Option<&str>,
        scoped_book_names: &[String],
        allowed_books: &HashSet<String>,
        state: &IndexedRetrievalState,
        per_query_limit: usize,
    ) -> Option<(Vec<MergedFtsUnitHit>, Vec<String>)> {
        let query = query_opt?;
        let mut q_diags = Vec::<String>::new();
        let source_terms = build_source_fts_terms(query, &[], true);
        let hits = search_merged_fts_units(
            service,
            query,
            &source_terms,
            scoped_book_names,
            Some(allowed_books),
            Some(&state.header_by_key),
            &state.ineligible_entries,
            per_query_limit,
            per_query_limit,
            "agent",
            &mut q_diags,
        )
        .await;
        Some((hits, q_diags))
    }

    let mut all_hits = Vec::<Vec<MergedFtsUnitHit>>::with_capacity(clean_queries.len());
    let mut all_diags = Vec::<Vec<String>>::with_capacity(clean_queries.len());

    for chunk in clean_queries.chunks(4) {
        let (r0, r1, r2, r3) = tokio::join!(
            run_one(
                service,
                chunk.first().copied(),
                scoped_book_names,
                allowed_books,
                state,
                per_query_limit,
            ),
            run_one(
                service,
                chunk.get(1).copied(),
                scoped_book_names,
                allowed_books,
                state,
                per_query_limit,
            ),
            run_one(
                service,
                chunk.get(2).copied(),
                scoped_book_names,
                allowed_books,
                state,
                per_query_limit,
            ),
            run_one(
                service,
                chunk.get(3).copied(),
                scoped_book_names,
                allowed_books,
                state,
                per_query_limit,
            ),
        );
        for res in [r0, r1, r2, r3].into_iter().flatten() {
            all_hits.push(res.0);
            all_diags.push(res.1);
        }
    }

    (all_hits, all_diags)
}

/// Reusable hybrid (FTS5 + unit-level dense vector with entry-level fallback) read-only search
/// for the adaptive Retrieval Agent (`planner/agent.rs`).
#[allow(clippy::too_many_arguments)]
pub(super) async fn search_hybrid_units_for_agent(
    service: &WorldCompilerService,
    queries: &[String],
    book_names: &[String],
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    state: &IndexedRetrievalState,
    local_embedding_model: LocalEmbeddingModel,
    vector_top_k: usize,
    vector_min_score: f32,
    per_query_limit: usize,
    diagnostics: &mut Vec<String>,
) -> Vec<AgentHybridUnitHit> {
    if per_query_limit == 0 || book_names.is_empty() {
        return Vec::new();
    }

    let clean_queries: Vec<&str> = queries
        .iter()
        .map(|q| q.trim())
        .filter(|q| !q.is_empty())
        .collect();
    if clean_queries.is_empty() {
        return Vec::new();
    }

    let mut scoped_book_names = Vec::<String>::with_capacity(book_names.len());
    let mut allowed_books = HashSet::<String>::with_capacity(book_names.len());
    for book in book_names {
        if !book_scope_by_name.is_empty() && !book_scope_by_name.contains_key(book) {
            continue;
        }
        if allowed_books.insert(book.clone()) {
            scoped_book_names.push(book.clone());
        }
    }
    if scoped_book_names.is_empty() {
        return Vec::new();
    }

    let clamped_top_k = clamp_vector_top_k(vector_top_k);
    let clamped_min_score = clamp_vector_min_score(vector_min_score);

    struct AgentAcc {
        unit: CompiledUnit,
        fts_score: f32,
        fts_rank: Option<usize>,
        vec_score: f32,
        vec_rank: Option<usize>,
        via_fts: bool,
        via_vector: bool,
        is_direct_unit_vec: bool,
        has_source_window: bool,
    }

    let mut acc = HashMap::<String, AgentAcc>::new();

    // Run the single batched dense-vector recall CONCURRENTLY with bounded 4-way parallel
    // per-query FTS5 merges so SQLite FTS latency overlaps completely with remote embedding RTT.
    let mut vec_diags = Vec::<String>::new();
    let (vec_outputs, (fts_results_per_query, fts_diags_per_query)) = tokio::join!(
        query_vector_recall_hybrid_batch_internal(
            service,
            &scoped_book_names,
            &clean_queries,
            local_embedding_model,
            clamped_top_k,
            clamped_min_score,
            false,
            false,
            None,
            &state.header_by_key,
            &state.ineligible_entries,
            &mut vec_diags,
        ),
        run_agent_fts_queries_concurrently(
            service,
            &clean_queries,
            &scoped_book_names,
            &allowed_books,
            state,
            per_query_limit,
        ),
    );
    diagnostics.extend(vec_diags);

    // Pre-sort per-query vector hits and batch-hydrate ALL missing vector-recalled entries across
    // queries in ONE SQLite call instead of N sequential calls.
    struct PreparedQueryVec {
        vec_out: HybridVectorRecallOutput,
        ranked_unit_hits: Vec<(usize, f32, String)>,
        fallback_entry_hits: Vec<(usize, f32, EntryKey)>,
    }

    let mut prepared_vecs = Vec::<PreparedQueryVec>::with_capacity(vec_outputs.len());
    let mut all_keys_to_hydrate = Vec::<EntryKey>::new();
    let mut seen_hydrate = HashSet::<EntryKey>::new();

    for vec_out in vec_outputs {
        let mut ranked_unit_hits: Vec<(usize, f32, String)> = vec_out
            .hits
            .unit_hits
            .iter()
            .map(|(uid, &(rank, score))| (rank, score, uid.clone()))
            .collect();
        ranked_unit_hits.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));

        let mut fallback_entry_hits: Vec<(usize, f32, EntryKey)> = vec_out
            .hits
            .entry_hits
            .iter()
            .filter(|(key, _)| !vec_out.unit_hit_entries.contains(*key))
            .map(|(key, &(rank, score))| (rank, score, key.clone()))
            .collect();
        fallback_entry_hits.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));

        for (_, _, unit_id) in ranked_unit_hits.iter().take(per_query_limit) {
            if state.candidates_by_id.contains_key(unit_id)
                || vec_out.loaded_units.contains_key(unit_id)
            {
                continue;
            }
            if let Some(entry_key) = vec_out.unit_to_entry.get(unit_id)
                && seen_hydrate.insert(entry_key.clone())
            {
                all_keys_to_hydrate.push(entry_key.clone());
            }
        }
        for (_, _, entry_key) in fallback_entry_hits.iter().take(per_query_limit) {
            let already_in_state = state
                .unit_ids_by_entry
                .get(entry_key)
                .is_some_and(|ids| !ids.is_empty());
            if !already_in_state && seen_hydrate.insert(entry_key.clone()) {
                all_keys_to_hydrate.push(entry_key.clone());
            }
        }

        prepared_vecs.push(PreparedQueryVec {
            vec_out,
            ranked_unit_hits,
            fallback_entry_hits,
        });
    }

    let mut hydrated_by_entry = HashMap::<EntryKey, Vec<CompiledUnit>>::new();
    if !all_keys_to_hydrate.is_empty() {
        match service
            .world_compiler_repository()
            .list_compiled_units_for_entries(&all_keys_to_hydrate)
            .await
        {
            Ok(units) => {
                for unit in units {
                    hydrated_by_entry
                        .entry((unit.book_name.clone(), unit.uid))
                        .or_default()
                        .push(unit);
                }
            }
            Err(err) => {
                let safe_err = sanitize_error_for_log(&ApplicationError::from(err));
                diagnostics.push(format!("agent hybrid_vector_hydrate_error: {safe_err}"));
            }
        }
    }

    for ((fts_merged, fts_diags), prepared_vec) in fts_results_per_query
        .into_iter()
        .zip(fts_diags_per_query)
        .zip(prepared_vecs)
    {
        diagnostics.extend(fts_diags);
        // 1. Shared compact + source-content FTS5 merge with scope, eligibility, SHA, and static
        //    guards plus bounded multi-cue entry aggregation.
        for (rank_idx, item) in fts_merged.into_iter().enumerate() {
            let score = item.score;
            let has_source_window = item.has_source_window;
            let unit = item.hit.unit;
            acc.entry(unit.unit_id.clone())
                .and_modify(|entry| {
                    entry.via_fts = true;
                    entry.fts_score = entry.fts_score.max(score);
                    entry.fts_rank =
                        Some(entry.fts_rank.map_or(rank_idx, |prev| prev.min(rank_idx)));
                    if has_source_window
                        && merge_source_compact_text_if_enriched(&mut entry.unit, &unit)
                    {
                        entry.has_source_window = true;
                    }
                })
                .or_insert(AgentAcc {
                    unit,
                    fts_score: score,
                    fts_rank: Some(rank_idx),
                    vec_score: 0.0,
                    vec_rank: None,
                    via_fts: true,
                    via_vector: false,
                    is_direct_unit_vec: false,
                    has_source_window,
                });
        }

        // 2. Unit-level (with entry-level fallback) stepped dense vector recall (from single batch).
        let PreparedQueryVec {
            vec_out,
            ranked_unit_hits,
            fallback_entry_hits,
        } = prepared_vec;

        let mut record_vec_unit = |unit: CompiledUnit, rank: usize, score: f32, is_direct: bool| {
            if !allowed_books.contains(&unit.book_name) {
                return;
            }
            let entry_key = (unit.book_name.clone(), unit.uid);
            if state.ineligible_entries.contains(&entry_key) {
                return;
            }
            let Some(header) = state.header_by_key.get(&entry_key) else {
                return;
            };
            if !header.content_sha256.is_empty() && unit.content_sha256 != header.content_sha256 {
                return;
            }
            acc.entry(unit.unit_id.clone())
                .and_modify(|entry| {
                    entry.via_vector = true;
                    entry.vec_score = entry.vec_score.max(score);
                    entry.vec_rank = Some(entry.vec_rank.map_or(rank, |prev| prev.min(rank)));
                    entry.is_direct_unit_vec |= is_direct;
                })
                .or_insert(AgentAcc {
                    unit,
                    fts_score: 0.0,
                    fts_rank: None,
                    vec_score: score,
                    vec_rank: Some(rank),
                    via_fts: false,
                    via_vector: true,
                    is_direct_unit_vec: is_direct,
                    has_source_window: false,
                });
        };

        for (rank, score, unit_id) in ranked_unit_hits.into_iter().take(per_query_limit) {
            let unit_opt = state
                .candidates_by_id
                .get(&unit_id)
                .map(|c| c.unit.clone())
                .or_else(|| vec_out.loaded_units.get(&unit_id).cloned())
                .or_else(|| {
                    vec_out.unit_to_entry.get(&unit_id).and_then(|key| {
                        hydrated_by_entry
                            .get(key)
                            .and_then(|units| units.iter().find(|u| u.unit_id == unit_id).cloned())
                    })
                });
            if let Some(unit) = unit_opt {
                record_vec_unit(unit, rank, score, true);
            }
        }

        for (rank, score, entry_key) in fallback_entry_hits.into_iter().take(per_query_limit) {
            let mut units: Vec<CompiledUnit> =
                if let Some(ids) = state.unit_ids_by_entry.get(&entry_key) {
                    ids.iter()
                        .filter_map(|id| state.candidates_by_id.get(id).map(|c| c.unit.clone()))
                        .collect()
                } else {
                    hydrated_by_entry
                        .get(&entry_key)
                        .cloned()
                        .unwrap_or_default()
                };
            units.sort_by(|a, b| {
                (a.facet != "core")
                    .cmp(&(b.facet != "core"))
                    .then_with(|| a.byte_start.cmp(&b.byte_start))
                    .then_with(|| a.unit_id.cmp(&b.unit_id))
            });
            for unit in units.into_iter().take(2) {
                record_vec_unit(unit, rank, score, false);
            }
        }
    }

    let mut results = Vec::<AgentHybridUnitHit>::with_capacity(acc.len());
    for item in acc.into_values() {
        let is_global_skill = book_scope_by_name.get(&item.unit.book_name)
            == Some(&WorldBookScope::Global)
            && !is_turn_contract_unit(&item.unit)
            && (is_gameplay_mechanics_unit(&item.unit) || is_style_rule_unit(&item.unit));
        if !item.via_fts && is_global_skill && item.vec_score < VECTOR_RECALL_GLOBAL_SKILL_SCORE {
            continue;
        }

        let mut fused_score = 0.0_f32;
        if item.via_fts {
            fused_score += item.fts_score;
        }
        if item.via_vector {
            let margin = (item.vec_score - clamped_min_score).max(0.0);
            let vec_component = if item.vec_score >= VECTOR_RECALL_STRONG_SCORE {
                let (base, slope, margin_mult, margin_cap) = if item.is_direct_unit_vec {
                    (0.95_f32, 2.6_f32, 1.5_f32, 0.90_f32)
                } else {
                    (0.85_f32, 2.2_f32, 0.6_f32, 0.35_f32)
                };
                (base + (item.vec_score - VECTOR_RECALL_STRONG_SCORE) * slope).min(2.4)
                    + (margin * margin_mult).min(margin_cap)
            } else {
                let margin_mult = if item.is_direct_unit_vec { 2.0 } else { 1.0 };
                (margin * margin_mult).min(0.65)
            };
            fused_score += vec_component;
        }
        let rrf = compute_rrf_fusion_bonus(None, item.fts_rank, item.vec_rank);
        if item.via_fts && item.via_vector {
            fused_score += rrf + 0.35;
        } else if item.via_vector {
            fused_score += rrf;
        }

        results.push(AgentHybridUnitHit {
            unit: item.unit,
            score: fused_score,
            via_fts: item.via_fts,
            via_vector: item.via_vector,
            has_source_window: item.has_source_window,
        });
    }

    results.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.unit.unit_id.cmp(&b.unit.unit_id))
    });
    let max_total = per_query_limit
        .saturating_mul(clean_queries.len().max(1))
        .min(24);
    results.truncate(max_total);
    results
}

fn build_exact_key_ranks(
    entry_specific_keys: &SpecificKeyHitMap,
    query_signals: &QuerySignals,
) -> HashMap<EntryKey, usize> {
    if entry_specific_keys.is_empty() {
        return HashMap::new();
    }
    let cont_active = query_signals.turn_mode == TurnContinuityMode::Continuation;
    let mut ranked: Vec<(f32, bool, usize, EntryKey)> = entry_specific_keys
        .iter()
        .map(|(key, hit)| {
            let has_direct = !hit.current_user_keys.is_empty()
                || (cont_active && !hit.cont_prev_user_keys.is_empty());
            let max_chars = hit
                .keys
                .iter()
                .map(|k| k.chars().count())
                .max()
                .unwrap_or(0);
            (hit.weight, has_direct, max_chars, key.clone())
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.3.cmp(&b.3))
    });
    ranked
        .into_iter()
        .enumerate()
        .map(|(rank, (_, _, _, key))| (key, rank))
        .collect()
}

fn build_fts_unit_ranks(fts_ordered_ids: &[String]) -> HashMap<String, usize> {
    fts_ordered_ids
        .iter()
        .enumerate()
        .map(|(rank, unit_id)| (unit_id.clone(), rank))
        .collect()
}

fn compute_rrf_fusion_bonus(
    exact_rank: Option<usize>,
    fts_rank: Option<usize>,
    vector_rank: Option<usize>,
) -> f32 {
    let channel_count = usize::from(exact_rank.is_some())
        + usize::from(fts_rank.is_some())
        + usize::from(vector_rank.is_some());
    if channel_count == 0 || (channel_count == 1 && vector_rank.is_none()) {
        return 0.0;
    }
    let mut rrf = 0.0_f32;
    if let Some(rank) = exact_rank {
        rrf += 1.0 / (RRF_K + rank as f32);
    }
    if let Some(rank) = fts_rank {
        rrf += 1.0 / (RRF_K + rank as f32);
    }
    if let Some(rank) = vector_rank {
        rrf += 1.0 / (RRF_K + rank as f32);
    }
    rrf * RRF_SCORE_SCALE
}

#[allow(clippy::too_many_arguments)]
fn pre_match_header_keys<F>(
    eligible_headers: &HashMap<EntryKey, &WorldEntryHeader>,
    sensory_manifest_books: &HashSet<String>,
    corpus_df: &HashMap<String, usize>,
    total_fg_entries: usize,
    query_signals: &QuerySignals,
    native_ctx: &NativeActivationContext,
    native_haystack_cache: &mut HashMap<(usize, u32), (String, String)>,
    sensory_focus: &SensoryBookFocusState,
    match_key: &mut F,
    diagnostics: &mut Vec<String>,
) -> (SpecificKeyHitMap, AmbiguousKeyHitMap)
where
    F: FnMut(&str, &str, &str, bool, bool, &mut Vec<String>) -> bool,
{
    let mut entry_specific_keys = SpecificKeyHitMap::new();
    let mut entry_ambiguous_keys = AmbiguousKeyHitMap::new();

    for (entry_key, header) in eligible_headers {
        let is_sensory_heuristic = header_looks_sensory(header, sensory_manifest_books);
        let book_focused_sensory = sensory_focus.focused_books.contains(&header.book_name);
        let book_broadly_focused = sensory_focus
            .broadly_focused_books
            .contains(&header.book_name);
        let matched_book_specific_keys = sensory_focus
            .matched_specific_keys_by_book
            .get(&header.book_name)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let (spec, amb) = match_single_header_keys(
            header,
            is_sensory_heuristic,
            corpus_df,
            total_fg_entries,
            query_signals,
            native_ctx,
            native_haystack_cache,
            book_focused_sensory,
            book_broadly_focused,
            matched_book_specific_keys,
            match_key,
            diagnostics,
        );
        if let Some(hit) = spec {
            entry_specific_keys.insert(entry_key.clone(), hit);
        }
        if !amb.is_empty() {
            entry_ambiguous_keys.insert(entry_key.clone(), amb);
        }
    }

    (entry_specific_keys, entry_ambiguous_keys)
}

#[allow(clippy::too_many_arguments)]
fn assemble_bounded_candidate_keys(
    eligible_headers: &HashMap<EntryKey, &WorldEntryHeader>,
    sensory_manifest_books: &HashSet<String>,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    mandatory_active_entries: &HashSet<EntryKey>,
    pre_exact: &SpecificKeyHitMap,
    pre_ambiguous: &AmbiguousKeyHitMap,
    fts_hits: &[tt_ports::repositories::world_compiler_repository::CompiledUnitFtsHit],
    vector_hits: &HashMap<EntryKey, (usize, f32)>,
    slot_units: &[CompiledUnit],
    active_anchors: &[String],
    query_signals: &QuerySignals,
    focused_sensory_books: &HashSet<String>,
) -> Vec<EntryKey> {
    let mut keys = Vec::<EntryKey>::with_capacity(256);
    let mut seen = HashSet::<EntryKey>::new();
    let mut push_key = |k: EntryKey| {
        if eligible_headers.contains_key(&k) && seen.insert(k.clone()) {
            keys.push(k);
        }
    };

    // 1. Mandatory active entries (`forced_refs`, `@@activate`, active `sticky`).
    let mut mandatory_sorted: Vec<EntryKey> = mandatory_active_entries.iter().cloned().collect();
    mandatory_sorted.sort();
    for k in mandatory_sorted {
        push_key(k);
    }

    // 2. Pinned `turn_contract` entries from slot-indexed baseline units.
    let mut slot_unit_tokens_by_entry = HashMap::<EntryKey, usize>::new();
    for unit in slot_units {
        *slot_unit_tokens_by_entry
            .entry((unit.book_name.clone(), unit.uid))
            .or_insert(0) += unit.token_count;
    }
    let mut pinned_contracts: Vec<(u8, EntryKey)> = slot_units
        .iter()
        .filter_map(|u| {
            let k = (u.book_name.clone(), u.uid);
            let hdr = eligible_headers.get(&k).copied();
            let is_const = hdr.is_some_and(|h| h.constant);
            let entry_total_tokens = entry_total_tokens_for_units(
                hdr.map_or(0, |h| h.token_count),
                slot_unit_tokens_by_entry.get(&k).copied().unwrap_or(0),
                u.token_count,
            );
            is_pinned_turn_contract(u, is_const, entry_total_tokens, book_scope_by_name)
                .then(|| (book_scope_priority(&u.book_name, book_scope_by_name), k))
        })
        .collect();
    pinned_contracts.sort();
    pinned_contracts.dedup();
    for (_, k) in pinned_contracts
        .into_iter()
        .take(COARSE_MAX_PINNED_TURN_CONTRACT_UNITS)
    {
        push_key(k);
    }

    // 3. Prioritized `ExactKey` entries (non-sensory prioritized + focused sensory ExactKey).
    let fts_rank_by_entry: HashMap<EntryKey, usize> = {
        let mut m = HashMap::new();
        for (idx, hit) in fts_hits.iter().enumerate() {
            m.entry((hit.unit.book_name.clone(), hit.unit.uid))
                .or_insert(idx);
        }
        m
    };

    let mut exact_non_sensory = Vec::<(f32, bool, usize, usize, EntryKey)>::new();
    let mut exact_sensory = Vec::<(f32, bool, usize, usize, EntryKey)>::new();
    let cont_active = query_signals.turn_mode == TurnContinuityMode::Continuation;

    for (entry_key, hit) in pre_exact {
        let has_direct = !hit.current_user_keys.is_empty()
            || (cont_active && !hit.cont_prev_user_keys.is_empty());
        let max_len = if has_direct {
            hit.current_user_keys
                .iter()
                .chain(if cont_active {
                    hit.cont_prev_user_keys.as_slice()
                } else {
                    &[]
                })
                .map(|s| s.chars().count())
                .max()
                .unwrap_or(0)
        } else {
            hit.keys
                .iter()
                .map(|s| s.chars().count())
                .max()
                .unwrap_or(0)
        };
        let fts_rank = fts_rank_by_entry
            .get(entry_key)
            .copied()
            .unwrap_or(usize::MAX);
        let item = (hit.weight, has_direct, max_len, fts_rank, entry_key.clone());
        let is_sens = eligible_headers
            .get(entry_key)
            .is_some_and(|h| header_looks_sensory(h, sensory_manifest_books));
        if is_sens {
            exact_sensory.push(item);
        } else {
            exact_non_sensory.push(item);
        }
    }
    let sort_exact = |list: &mut Vec<(f32, bool, usize, usize, EntryKey)>| {
        list.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| a.3.cmp(&b.3))
                .then_with(|| a.4.cmp(&b.4))
        });
    };
    sort_exact(&mut exact_non_sensory);
    sort_exact(&mut exact_sensory);

    let mut sensory_books_to_hydrate_charter: HashSet<String> =
        focused_sensory_books.iter().cloned().collect();
    for (_, _, _, _, k) in exact_non_sensory
        .into_iter()
        .take(COARSE_HYDRATE_MAX_EXACT_NON_SENSORY)
    {
        push_key(k);
    }
    for (_, _, _, _, k) in exact_sensory
        .into_iter()
        .take(COARSE_HYDRATE_MAX_EXACT_SENSORY)
    {
        if focused_sensory_books.contains(&k.0) {
            sensory_books_to_hydrate_charter.insert(k.0.clone());
        }
        push_key(k);
    }

    // 4. All unique entries hit by indexed FTS (<= 60 hits; top 20 non-quarantined entries get
    //    core+sibling hydration inside `select_coarse_prefilter_units`).
    for hit in fts_hits {
        let k = (hit.unit.book_name.clone(), hit.unit.uid);
        if focused_sensory_books.contains(&k.0) && is_sensory_skill_unit(&hit.unit) {
            sensory_books_to_hydrate_charter.insert(k.0.clone());
        }
        push_key(k);
    }

    // 4.5. Dense vector semantic hits (capped at `COARSE_HYDRATE_MAX_VECTOR_ENTRIES`) so
    //      paraphrased semantic matches outside literal ExactKey/FTS still hydrate on demand.
    if !vector_hits.is_empty() {
        let mut ranked_vector: Vec<(usize, &EntryKey)> = vector_hits
            .iter()
            .filter(|(k, _)| {
                eligible_headers.get(*k).is_some_and(|hdr| {
                    !header_looks_sensory(hdr, sensory_manifest_books)
                        || focused_sensory_books.contains(&k.0)
                })
            })
            .map(|(k, &(rank, _))| (rank, k))
            .collect();
        ranked_vector.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
        for (_, k) in ranked_vector
            .into_iter()
            .take(COARSE_HYDRATE_MAX_VECTOR_ENTRIES)
        {
            push_key(k.clone());
        }
    }

    // 5. Active-anchor entries matching `header.comment` or `header.keys`.
    let anchor_lowers: Vec<String> = active_anchors
        .iter()
        .map(|a| a.trim().to_lowercase())
        .filter(|a| a.chars().count() >= 2)
        .collect();
    if !anchor_lowers.is_empty() {
        let mut anchor_keys: Vec<EntryKey> = eligible_headers
            .iter()
            .filter_map(|(k, hdr)| {
                let c_low = hdr.comment.to_lowercase();
                let hit = anchor_lowers.iter().any(|a| {
                    c_low.contains(a.as_str())
                        || hdr
                            .keys
                            .iter()
                            .any(|key| key.to_lowercase().contains(a.as_str()))
                });
                hit.then(|| k.clone())
            })
            .collect();
        anchor_keys.sort();
        for k in anchor_keys
            .into_iter()
            .take(COARSE_HYDRATE_MAX_ANCHOR_ENTRIES)
        {
            push_key(k);
        }
    }

    // 6. Slot-indexed baseline entries (`gameplay_mechanics`, `prose_backbone`, `prose_style`),
    //    prioritizing local (`Chat > Persona > Character`) over `Global` books so global
    //    background packs never starve character/chat rules.
    let mut mechanics_keys = Vec::<(u8, bool, EntryKey)>::new();
    let mut prose_keys = Vec::<(u8, bool, EntryKey)>::new();
    let mut seen_slot_entries = HashSet::<EntryKey>::new();
    for unit in slot_units {
        let k = (unit.book_name.clone(), unit.uid);
        if !seen_slot_entries.insert(k.clone()) {
            continue;
        }
        let scope_prio = book_scope_priority(&k.0, book_scope_by_name);
        let is_const = eligible_headers.get(&k).is_some_and(|h| h.constant);
        if is_gameplay_mechanics_unit(unit) {
            mechanics_keys.push((scope_prio, is_const, k));
        } else if is_style_rule_unit(unit) {
            prose_keys.push((scope_prio, is_const, k));
        }
    }
    mechanics_keys.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    for (_, _, k) in mechanics_keys
        .into_iter()
        .take(COARSE_MAX_MECHANICS_ENTRIES)
    {
        push_key(k);
    }
    prose_keys.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    for (_, _, k) in prose_keys.into_iter().take(COARSE_MAX_CONSTANT_UNITS) {
        push_key(k);
    }

    // 7. Constant entries (non-sensory prioritized by local-before-global scope + lowest-uid
    //    charter per focused sensory book).
    let mut const_non_sensory = Vec::<(u8, EntryKey)>::new();
    let mut const_focused_sensory = Vec::<EntryKey>::new();
    for (k, hdr) in eligible_headers {
        if !hdr.constant {
            continue;
        }
        if header_looks_sensory(hdr, sensory_manifest_books) {
            if focused_sensory_books.contains(&k.0) {
                const_focused_sensory.push(k.clone());
            }
        } else {
            const_non_sensory.push((book_scope_priority(&k.0, book_scope_by_name), k.clone()));
        }
    }
    const_non_sensory.sort();
    const_focused_sensory.sort();
    for (_, k) in const_non_sensory
        .into_iter()
        .take(COARSE_MAX_CONSTANT_UNITS)
    {
        push_key(k);
    }
    // Always hydrate lowest-uid constant charter for every focused sensory book.
    for book in &sensory_books_to_hydrate_charter {
        if let Some(charter_key) = eligible_headers
            .iter()
            .filter(|(k, hdr)| &k.0 == book && hdr.constant)
            .map(|(k, _)| k.clone())
            .min_by_key(|(_, uid)| *uid)
        {
            push_key(charter_key);
        }
    }
    for k in const_focused_sensory
        .into_iter()
        .take(COARSE_MAX_SENSORY_CONSTANT_UNITS)
    {
        push_key(k);
    }

    // 8. Quarantined `AmbiguousKey` entries (capped at 40 non-sensory + sensory cap).
    let mut q_non_sensory = Vec::<EntryKey>::new();
    let mut q_focused_sensory = Vec::<EntryKey>::new();
    let mut q_ordinary_sensory = Vec::<EntryKey>::new();
    for k in pre_ambiguous.keys() {
        if pre_exact.contains_key(k) {
            continue;
        }
        let is_sens = eligible_headers
            .get(k)
            .is_some_and(|h| header_looks_sensory(h, sensory_manifest_books));
        if is_sens {
            if focused_sensory_books.contains(&k.0) {
                q_focused_sensory.push(k.clone());
            } else {
                q_ordinary_sensory.push(k.clone());
            }
        } else {
            q_non_sensory.push(k.clone());
        }
    }
    q_non_sensory.sort();
    q_focused_sensory.sort();
    q_ordinary_sensory.sort();
    for k in q_non_sensory
        .into_iter()
        .take(COARSE_MAX_QUARANTINED_ENTRIES)
    {
        push_key(k);
    }
    for k in q_focused_sensory
        .into_iter()
        .take(COARSE_MAX_SENSORY_UNITS_FOCUSED)
    {
        push_key(k);
    }
    for k in q_ordinary_sensory
        .into_iter()
        .take(COARSE_MAX_SENSORY_UNITS_ORDINARY)
    {
        push_key(k);
    }

    keys
}

fn collect_indexed_seed_entities(
    active_anchors: &[String],
    strong_keys: &HashSet<EntryKey>,
    header_by_key: &HashMap<EntryKey, WorldEntryHeader>,
    fg_entries: &HashMap<EntryKey, CompiledEntryRecord>,
    active_triples: &[CompiledTriple],
    query_signals: &QuerySignals,
) -> Vec<String> {
    let mut seen = HashSet::<String>::new();
    let mut out = Vec::<String>::new();
    let mut push_seed = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.chars().count() < 2 {
            return;
        }
        let norm = trimmed.to_lowercase();
        if CJK_STOP_NGRAMS.contains(&norm.as_str()) || ASCII_STOP_WORDS.contains(&norm.as_str()) {
            return;
        }
        if classify_key(trimmed, 1, 1) == KeyQuality::Specific && seen.insert(norm.clone()) {
            out.push(norm);
        }
    };

    for anchor in active_anchors {
        push_seed(anchor);
    }
    for term in &query_signals.fts_terms {
        push_seed(term);
    }
    for entry_key in strong_keys {
        if let Some(hdr) = header_by_key.get(entry_key) {
            let subject_label = hdr
                .comment
                .split("ACU_SKILL_META_START")
                .next()
                .unwrap_or(&hdr.comment);
            push_seed(subject_label);
            for raw_key in &hdr.keys {
                for key in split_compound_world_key(raw_key) {
                    if !key.starts_with('/') {
                        push_seed(key);
                    }
                }
            }
        }
        if let Some(rec) = fg_entries.get(entry_key) {
            let book_lower = entry_key.0.trim().to_lowercase();
            for hint in &rec.disambiguation_hints {
                let lower = hint.trim().to_lowercase();
                if book_lower.is_empty() || (lower != book_lower && !book_lower.contains(&lower)) {
                    push_seed(hint);
                }
            }
        }
    }
    for triple in active_triples {
        push_seed(&triple.subject);
        push_seed(&triple.object);
    }

    out
}

fn dedup_non_mechanics_units(units: Vec<CompiledUnit>) -> Vec<CompiledUnit> {
    let mut exempt_units = Vec::<CompiledUnit>::new();
    let mut dedup_pool = Vec::<CompiledUnit>::with_capacity(units.len());
    for unit in units {
        if is_gameplay_mechanics_unit(&unit)
            || is_turn_contract_unit(&unit)
            || (is_style_rule_unit(&unit) && !is_abstract_style_advice(&unit))
        {
            exempt_units.push(unit);
        } else {
            dedup_pool.push(unit);
        }
    }
    let mut surviving = deduplicate_skill_units(dedup_pool);
    surviving.extend(exempt_units);
    surviving
}

#[allow(clippy::too_many_arguments)]
fn match_single_header_keys<F>(
    header: &WorldEntryHeader,
    is_sensory_skill_entry: bool,
    corpus_df: &HashMap<String, usize>,
    total_fg_entries: usize,
    query_signals: &QuerySignals,
    native_ctx: &NativeActivationContext,
    native_haystack_cache: &mut HashMap<(usize, u32), (String, String)>,
    book_focused_sensory: bool,
    book_broadly_focused: bool,
    matched_book_specific_keys: &[String],
    match_key: &mut F,
    diagnostics: &mut Vec<String>,
) -> (Option<SpecificKeyMatch>, Vec<String>)
where
    F: FnMut(&str, &str, &str, bool, bool, &mut Vec<String>) -> bool,
{
    let allow_recent = match query_signals.turn_mode {
        TurnContinuityMode::TopicPivot => false,
        TurnContinuityMode::Continuation => true,
        TurnContinuityMode::Normal => book_focused_sensory || !is_sensory_skill_entry,
    };
    let case_sensitive = header
        .case_sensitive
        .unwrap_or(native_ctx.config.case_sensitive);
    let whole_words = header
        .match_whole_words
        .unwrap_or(native_ctx.config.match_whole_words);

    let mut spec_hits = Vec::<String>::new();
    let mut current_user_keys = Vec::<String>::new();
    let mut cont_prev_user_keys = Vec::<String>::new();
    let mut amb_hits = Vec::<String>::new();
    let mut seen_sub_keys = HashSet::<String>::new();
    let mut best_key_weight = 0.0_f32;

    for raw_key in &header.keys {
        let expanded = expand_world_key(raw_key, &native_ctx.macros);
        for key in split_compound_world_key(expanded.as_ref()) {
            if !seen_sub_keys.insert(key.to_string()) {
                continue;
            }
            let mask_generic_subkey = is_sensory_skill_entry
                && !matched_book_specific_keys.is_empty()
                && is_everyday_mundane_term(key);
            let (hit_user, hit_last_user_cont) = if is_js_regex_key(key)
                && (!native_ctx.scan.messages.is_empty() || header.match_sources_mask != 0)
            {
                let (native_haystack, native_haystack_lower) =
                    get_or_build_native_entry_haystack(header, native_ctx, native_haystack_cache);
                let hit_native = match_key(
                    key,
                    native_haystack,
                    native_haystack_lower,
                    case_sensitive,
                    whole_words,
                    diagnostics,
                );
                if !hit_native {
                    continue;
                }
                let hit_user = match_key(
                    key,
                    &query_signals.active_user_text,
                    &query_signals.user_lower,
                    case_sensitive,
                    whole_words,
                    diagnostics,
                );
                let hit_last_user_cont = !hit_user
                    && query_signals.turn_mode == TurnContinuityMode::Continuation
                    && !query_signals.last_user_lower.is_empty()
                    && match_key(
                        key,
                        &query_signals.last_user_text,
                        &query_signals.last_user_lower,
                        case_sensitive,
                        whole_words,
                        diagnostics,
                    );
                (hit_user, hit_last_user_cont)
            } else {
                let hit_user = match_key(
                    key,
                    &query_signals.active_user_text,
                    &query_signals.user_lower,
                    case_sensitive,
                    whole_words,
                    diagnostics,
                ) && !(mask_generic_subkey
                    && is_key_masked_by_longer_specific_keys(
                        key,
                        &query_signals.user_lower,
                        matched_book_specific_keys,
                    ));
                let hit_last_user_cont = !hit_user
                    && query_signals.turn_mode == TurnContinuityMode::Continuation
                    && !query_signals.last_user_lower.is_empty()
                    && match_key(
                        key,
                        &query_signals.last_user_text,
                        &query_signals.last_user_lower,
                        case_sensitive,
                        whole_words,
                        diagnostics,
                    )
                    && !(mask_generic_subkey
                        && is_key_masked_by_longer_specific_keys(
                            key,
                            &query_signals.last_user_lower,
                            matched_book_specific_keys,
                        ));
                let hit_recent = !hit_user
                    && allow_recent
                    && (hit_last_user_cont
                        || (match_key(
                            key,
                            &query_signals.recent_scan_text,
                            &query_signals.recent_scan_lower,
                            case_sensitive,
                            whole_words,
                            diagnostics,
                        ) && !(mask_generic_subkey
                            && is_key_masked_by_longer_specific_keys(
                                key,
                                &query_signals.recent_scan_lower,
                                matched_book_specific_keys,
                            ))));
                if !hit_user && !hit_recent {
                    continue;
                }
                (hit_user, hit_last_user_cont)
            };

            let df = if key.starts_with('/') {
                1
            } else {
                corpus_df.get(&key.to_lowercase()).copied().unwrap_or(1)
            };
            let mut quality = classify_key(key, df, total_fg_entries);
            if is_sensory_skill_entry
                && ((!book_focused_sensory
                    && !is_high_specificity_sensory_key(key, df, total_fg_entries))
                    || (!header.constant && !book_broadly_focused && is_everyday_mundane_term(key)))
            {
                quality = KeyQuality::AmbiguousGeneric;
            }

            match quality {
                KeyQuality::Specific => {
                    spec_hits.push(key.to_string());
                    if hit_user {
                        current_user_keys.push(key.to_string());
                    } else if hit_last_user_cont {
                        cont_prev_user_keys.push(key.to_string());
                    }
                    let key_weight = if hit_user {
                        1.0
                    } else if query_signals.turn_mode == TurnContinuityMode::Continuation {
                        0.85
                    } else {
                        0.55
                    };
                    best_key_weight = best_key_weight.max(key_weight);
                }
                KeyQuality::AmbiguousShort | KeyQuality::AmbiguousGeneric => {
                    amb_hits.push(key.to_string());
                }
            }
        }
    }

    let spec = (!spec_hits.is_empty()).then_some(SpecificKeyMatch {
        keys: spec_hits,
        current_user_keys,
        cont_prev_user_keys,
        weight: best_key_weight,
    });
    (spec, amb_hits)
}

#[allow(clippy::too_many_arguments)]
fn match_foreground_entry_keys<F>(
    units: &[CompiledUnit],
    fg_entries: &HashMap<EntryKey, CompiledEntryRecord>,
    fg_headers: &HashMap<EntryKey, &WorldEntryHeader>,
    corpus_df: &HashMap<String, usize>,
    total_fg_entries: usize,
    query_signals: &QuerySignals,
    native_ctx: &NativeActivationContext,
    native_haystack_cache: &mut HashMap<(usize, u32), (String, String)>,
    sensory_focus: &SensoryBookFocusState,
    match_key: &mut F,
    ambiguous_quarantined_refs: &mut Vec<String>,
    diagnostics: &mut Vec<String>,
) -> (SpecificKeyHitMap, AmbiguousKeyHitMap)
where
    F: FnMut(&str, &str, &str, bool, bool, &mut Vec<String>) -> bool,
{
    let sensory_entry_keys: HashSet<EntryKey> = units
        .iter()
        .filter(|u| is_sensory_skill_unit(u))
        .map(|u| (u.book_name.clone(), u.uid))
        .collect();

    let mut entry_specific_keys = SpecificKeyHitMap::new();
    let mut entry_ambiguous_keys = AmbiguousKeyHitMap::new();

    for (entry_key, header) in fg_headers {
        let Some(entry_rec) = fg_entries.get(entry_key) else {
            continue;
        };
        let is_sensory_skill_entry = entry_rec.role_kind == EntrySemanticRole::ProceduralSkill
            && sensory_entry_keys.contains(entry_key);
        let book_focused_sensory = sensory_focus.focused_books.contains(&header.book_name);
        let book_broadly_focused = sensory_focus
            .broadly_focused_books
            .contains(&header.book_name);
        let matched_book_specific_keys = sensory_focus
            .matched_specific_keys_by_book
            .get(&header.book_name)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let (spec, amb_hits) = match_single_header_keys(
            header,
            is_sensory_skill_entry,
            corpus_df,
            total_fg_entries,
            query_signals,
            native_ctx,
            native_haystack_cache,
            book_focused_sensory,
            book_broadly_focused,
            matched_book_specific_keys,
            match_key,
            diagnostics,
        );

        if let Some(hit) = spec {
            entry_specific_keys.insert(entry_key.clone(), hit);
        }
        if !amb_hits.is_empty() {
            for key in &amb_hits {
                ambiguous_quarantined_refs
                    .push(format!("{}#{}[key={key}]", header.book_name, header.uid));
            }
            entry_ambiguous_keys.insert(entry_key.clone(), amb_hits);
        }
    }

    (entry_specific_keys, entry_ambiguous_keys)
}

fn build_foreground_key_df<'a>(
    headers: impl Iterator<Item = &'a WorldEntryHeader>,
    macros: &MacroEngine,
) -> (HashMap<String, usize>, usize) {
    let mut df = HashMap::<String, usize>::new();
    let mut total = 0usize;
    let mut seen = HashSet::<String>::new();

    for header in headers {
        total += 1;
        seen.clear();
        for raw_key in &header.keys {
            let expanded = expand_world_key(raw_key, macros);
            for key in split_compound_world_key(expanded.as_ref()) {
                if key.starts_with('/') {
                    continue;
                }
                seen.insert(key.to_lowercase());
            }
        }
        for key in seen.drain() {
            *df.entry(key).or_insert(0) += 1;
        }
    }
    (df, total)
}

fn literal_term_matches(term: &str, haystack_lower: &str) -> bool {
    let needle = term.trim().to_lowercase();
    if needle.is_empty() {
        return false;
    }
    if contains_cjk(&needle) {
        return haystack_lower.contains(&needle);
    }
    let mut search_from = 0usize;
    while let Some(pos) = haystack_lower[search_from..].find(&needle) {
        let start = search_from + pos;
        let end = start + needle.len();
        let left_ok = haystack_lower[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
        let right_ok = haystack_lower[end..]
            .chars()
            .next()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
        if left_ok && right_ok {
            return true;
        }
        search_from = end;
    }
    false
}

fn build_active_corpus_term_idf(
    active_units: &[CompiledUnit],
    fg_entries: &HashMap<EntryKey, CompiledEntryRecord>,
    signals: &QuerySignals,
) -> ActiveCorpusTermIdf {
    let mut entry_texts = HashMap::<(&str, i64), String>::new();
    let mut matched_terms = HashSet::<String>::new();

    for t in &signals.user_terms {
        if t.chars().count() >= 2 {
            matched_terms.insert(t.clone());
        }
    }
    for t in &signals.anchor_terms {
        if t.chars().count() >= 2 {
            matched_terms.insert(t.clone());
        }
    }
    for t in &signals.fts_terms {
        let lower = t.to_lowercase();
        if lower.chars().count() >= 2 {
            matched_terms.insert(lower);
        }
    }

    for unit in active_units {
        let key = (unit.book_name.as_str(), unit.uid);
        let buf = entry_texts.entry(key).or_default();
        buf.push_str(&unit.title);
        buf.push('\n');
        buf.push_str(&unit.compact_text);
        buf.push('\n');
        for intent in &unit.trigger_intents {
            let trimmed = intent.trim();
            if trimmed.chars().count() >= 2 {
                let lower = trimmed.to_lowercase();
                if signals.user_lower.contains(&lower) || signals.history_lower.contains(&lower) {
                    matched_terms.insert(lower);
                }
                buf.push_str(trimmed);
                buf.push(' ');
            }
        }
        buf.push('\n');
    }

    let total_active_entries = entry_texts.len();
    if total_active_entries < 6 || matched_terms.is_empty() {
        return ActiveCorpusTermIdf {
            total_active_entries,
            entry_df: HashMap::new(),
        };
    }

    for (&(book_name, uid), buf) in &mut entry_texts {
        if let Some(rec) = fg_entries.get(&(book_name.to_string(), uid)) {
            for hint in &rec.disambiguation_hints {
                let trimmed = hint.trim();
                if trimmed.chars().count() >= 2 {
                    let lower = trimmed.to_lowercase();
                    if signals.user_lower.contains(&lower)
                        || signals.history_lower.contains(&lower)
                        || signals.anchor_terms.contains(&lower)
                    {
                        matched_terms.insert(lower);
                    }
                    buf.push_str(trimmed);
                    buf.push(' ');
                }
            }
        }
    }

    let lowered_entries: Vec<String> = entry_texts
        .into_values()
        .map(|s| s.to_lowercase())
        .collect();
    let mut entry_df = HashMap::<String, usize>::with_capacity(matched_terms.len());
    for term in matched_terms {
        let df = lowered_entries
            .iter()
            .filter(|haystack| haystack.contains(term.as_str()))
            .count();
        if df > 0 {
            entry_df.insert(term, df);
        }
    }

    ActiveCorpusTermIdf {
        total_active_entries,
        entry_df,
    }
}

fn compute_unit_anchor_overlap(
    unit: &CompiledUnit,
    entry_rec: &CompiledEntryRecord,
    header: Option<&WorldEntryHeader>,
    anchor_lowers: &[String],
) -> bool {
    if anchor_lowers.is_empty() {
        return false;
    }
    if let Some(hdr) = header {
        let comment_lower = hdr.comment.to_lowercase();
        if anchor_lowers.iter().any(|a| {
            literal_term_matches(a, &comment_lower)
                || hdr
                    .keys
                    .iter()
                    .any(|k| literal_term_matches(a, &k.to_lowercase()))
        }) {
            return true;
        }
    }
    let title_lower = unit.title.to_lowercase();
    if anchor_lowers
        .iter()
        .any(|a| literal_term_matches(a, &title_lower))
    {
        return true;
    }
    let compact_lower = unit.compact_text.to_lowercase();
    if anchor_lowers
        .iter()
        .any(|a| literal_term_matches(a, &compact_lower))
    {
        return true;
    }
    let card_lower = entry_rec.core_card.to_lowercase();
    if !card_lower.is_empty()
        && anchor_lowers
            .iter()
            .any(|a| literal_term_matches(a, &card_lower))
    {
        return true;
    }
    entry_rec.disambiguation_hints.iter().any(|hint| {
        let h_lower = hint.to_lowercase();
        anchor_lowers
            .iter()
            .any(|a| literal_term_matches(a, &h_lower))
    })
}

/// Returns all expanded trigger keys when `!header.constant`, `header.keys` is non-empty,
/// and EVERY expanded sub-key is inherently ambiguous (`AmbiguousShort` / generic dictionary
/// `AmbiguousGeneric` / unfocused sensory mundane key), so Router 1-hop lookups never bypass
/// ambiguity quarantine on entries whose only trigger keys are ambiguous.
fn classify_header_ambiguous_only_keys(
    header: &WorldEntryHeader,
    is_sensory_skill_entry: bool,
    corpus_df: &HashMap<String, usize>,
    total_fg_entries: usize,
    macros: &MacroEngine,
    book_focused_sensory: bool,
    book_broadly_focused: bool,
) -> Option<Vec<String>> {
    if header.constant {
        return None;
    }
    let mut seen = HashSet::<String>::new();
    let mut expanded_keys = Vec::<String>::new();
    let mut all_ambiguous = true;

    for raw_key in &header.keys {
        let expanded = expand_world_key(raw_key, macros);
        for key in split_compound_world_key(expanded.as_ref()) {
            if !seen.insert(key.to_string()) {
                continue;
            }
            let df = if key.starts_with('/') {
                1
            } else {
                corpus_df.get(&key.to_lowercase()).copied().unwrap_or(1)
            };
            // Check inherent lexical ambiguity (`classify_key(key, 1, 1)`) plus sensory
            // specificity downgrades; corpus-DF ambiguity for turn-matched keys is already
            // classified by `match_single_header_keys` with full `(corpus_df, total_fg_entries)`.
            let mut quality = classify_key(key, 1, 1);
            if is_sensory_skill_entry
                && ((!book_focused_sensory
                    && !is_high_specificity_sensory_key(key, df, total_fg_entries))
                    || (!header.constant && !book_broadly_focused && is_everyday_mundane_term(key)))
            {
                quality = KeyQuality::AmbiguousGeneric;
            }
            if !matches!(
                quality,
                KeyQuality::AmbiguousShort | KeyQuality::AmbiguousGeneric
            ) {
                all_ambiguous = false;
                break;
            }
            expanded_keys.push(key.to_string());
        }
        if !all_ambiguous {
            break;
        }
    }

    (all_ambiguous && !expanded_keys.is_empty()).then_some(expanded_keys)
}

/// Ensures an already-loaded candidate pulled via Router 1-hop lookup enforces the exact same
/// ambiguous-only trigger key quarantine as an unloaded Router 1-hop candidate.
pub(super) fn apply_ambiguous_only_router_guard(
    eval: &mut CandidateEval,
    header: &WorldEntryHeader,
    state: &IndexedRetrievalState,
) {
    if eval.has_reason(CandidateReason::ExactKey)
        || eval.source_mandatory_active
        || eval.has_reason(CandidateReason::AmbiguousKey)
    {
        return;
    }
    let fallback_df_pair = (state.total_fg_entries == 0).then(|| {
        if state.live_headers.is_empty() {
            build_foreground_key_df(std::iter::once(header), &state.native_ctx.macros)
        } else {
            build_foreground_key_df(state.live_headers.iter(), &state.native_ctx.macros)
        }
    });
    let (corpus_df, total_fg_entries) = match fallback_df_pair.as_ref() {
        Some((df, total)) => (df, *total),
        None => (&state.corpus_df, state.total_fg_entries),
    };
    let is_sensory_skill_entry = eval.entry.role_kind == EntrySemanticRole::ProceduralSkill
        && is_sensory_skill_unit(&eval.unit);
    let book_focused_sensory = state.focused_sensory_books.contains(&header.book_name);
    let book_broadly_focused = state
        .broadly_focused_sensory_books
        .contains(&header.book_name);
    if let Some(all_amb_keys) = classify_header_ambiguous_only_keys(
        header,
        is_sensory_skill_entry,
        corpus_df,
        total_fg_entries,
        &state.native_ctx.macros,
        book_focused_sensory,
        book_broadly_focused,
    ) {
        if eval.matched_ambiguous_keys.is_empty() {
            eval.matched_ambiguous_keys = all_amb_keys;
        }
        eval.push_reason(CandidateReason::AmbiguousKey);
    }
}

/// Evaluates an unloaded unit hydrated by a Router 1-hop FTS lookup using the EXACT same key
/// quality classification, ambiguity quarantine, anchor overlap, semantic overlap, and
/// `evaluate_unit_candidate` scoring pipeline as regular retrieval — never treating Router
/// `lookup_queries` as independent disambiguation evidence or `ExactKey`.
pub(super) fn evaluate_router_lookup_unit_candidate(
    unit: &CompiledUnit,
    rec: &CompiledEntryRecord,
    header: &WorldEntryHeader,
    state: &IndexedRetrievalState,
    query_signals: &QuerySignals,
) -> CandidateEval {
    let entry_key = (unit.book_name.clone(), unit.uid);
    let fallback_df_pair = (state.total_fg_entries == 0).then(|| {
        if state.live_headers.is_empty() {
            build_foreground_key_df(std::iter::once(header), &state.native_ctx.macros)
        } else {
            build_foreground_key_df(state.live_headers.iter(), &state.native_ctx.macros)
        }
    });
    let (corpus_df, total_fg_entries) = match fallback_df_pair.as_ref() {
        Some((df, total)) => (df, *total),
        None => (&state.corpus_df, state.total_fg_entries),
    };

    let is_sensory_skill_entry =
        rec.role_kind == EntrySemanticRole::ProceduralSkill && is_sensory_skill_unit(unit);
    let book_focused_sensory = state.focused_sensory_books.contains(&header.book_name);
    let book_broadly_focused = state
        .broadly_focused_sensory_books
        .contains(&header.book_name);
    let matched_book_specific_keys = state
        .matched_sensory_keys_by_book
        .get(&header.book_name)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut regex_cache = HashMap::new();
    let mut native_haystack_cache = HashMap::<(usize, u32), (String, String)>::new();
    let mut match_diags = Vec::new();
    let mut match_key =
        |key: &str, h: &str, hl: &str, cs: bool, ww: bool, diags: &mut Vec<String>| {
            match_single_world_key(key, h, hl, cs, ww, &mut regex_cache, diags)
        };
    let (live_spec, live_amb) = match_single_header_keys(
        header,
        is_sensory_skill_entry,
        corpus_df,
        total_fg_entries,
        query_signals,
        &state.native_ctx,
        &mut native_haystack_cache,
        book_focused_sensory,
        book_broadly_focused,
        matched_book_specific_keys,
        &mut match_key,
        &mut match_diags,
    );

    let spec_hit = state
        .entry_specific_keys
        .get(&entry_key)
        .cloned()
        .or(live_spec);
    let mut amb_hits = state
        .entry_ambiguous_keys
        .get(&entry_key)
        .cloned()
        .unwrap_or_default();
    for key in live_amb {
        if !amb_hits.contains(&key) {
            amb_hits.push(key);
        }
    }

    let source_mandatory_active = state.mandatory_active_entries.contains(&entry_key);
    if spec_hit.is_none()
        && !source_mandatory_active
        && amb_hits.is_empty()
        && let Some(all_amb_keys) = classify_header_ambiguous_only_keys(
            header,
            is_sensory_skill_entry,
            corpus_df,
            total_fg_entries,
            &state.native_ctx.macros,
            book_focused_sensory,
            book_broadly_focused,
        )
    {
        amb_hits = all_amb_keys;
    }

    let mut local_specific = SpecificKeyHitMap::new();
    if let Some(hit) = spec_hit {
        local_specific.insert(entry_key.clone(), hit);
    }
    let mut local_ambiguous = AmbiguousKeyHitMap::new();
    if !amb_hits.is_empty() {
        local_ambiguous.insert(entry_key.clone(), amb_hits);
    }

    let entry_total_tokens = entry_total_tokens_for_units(
        header.token_count,
        state
            .entry_total_tokens_by_key
            .get(&entry_key)
            .copied()
            .unwrap_or(0),
        unit.token_count,
    );
    let has_anchor_overlap =
        compute_unit_anchor_overlap(unit, rec, Some(header), &state.anchor_lowers);
    let source_positive_selective_passed = state.selective_passed_entries.contains(&entry_key)
        && matches!(
            header.selective_logic,
            SelectiveLogic::AndAny | SelectiveLogic::AndAll
        );
    let source_is_global_scope =
        state.book_scope_by_name.get(&unit.book_name) == Some(&WorldBookScope::Global);

    let resolved_vec_hit = resolve_unit_vector_hit(
        unit,
        &state.unit_vector_hits,
        &state.vector_hits,
        None,
        state.unit_ids_by_entry.get(&entry_key),
    );
    let effective_min_score = resolved_vec_hit.map_or(VECTOR_RECALL_MIN_SCORE, |h| {
        VECTOR_RECALL_MIN_SCORE.min(h.score.max(0.10))
    });

    evaluate_unit_candidate(
        unit,
        rec,
        Some(header),
        source_mandatory_active,
        state.contract_referenced_entries.contains(&entry_key),
        source_positive_selective_passed,
        source_is_global_scope,
        entry_total_tokens,
        has_anchor_overlap,
        &local_specific,
        &local_ambiguous,
        &state.fts_scores,
        state.exact_key_ranks.get(&entry_key).copied(),
        state.fts_unit_ranks.get(&unit.unit_id).copied(),
        resolved_vec_hit,
        effective_min_score,
        query_signals,
        &state.active_term_idf,
        &state.focused_sensory_books,
        &state.broadly_focused_sensory_books,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn evaluate_unit_candidate(
    unit: &CompiledUnit,
    entry_rec: &CompiledEntryRecord,
    header: Option<&WorldEntryHeader>,
    source_mandatory_active: bool,
    source_contract_referenced: bool,
    source_positive_selective_passed: bool,
    source_is_global_scope: bool,
    entry_total_tokens: usize,
    has_anchor_overlap: bool,
    entry_specific_keys: &SpecificKeyHitMap,
    entry_ambiguous_keys: &AmbiguousKeyHitMap,
    fts_scores: &HashMap<String, f32>,
    exact_rank: Option<usize>,
    fts_rank: Option<usize>,
    vector_hit: Option<ResolvedVectorHit>,
    vector_min_score: f32,
    query_signals: &QuerySignals,
    term_idf: &ActiveCorpusTermIdf,
    focused_sensory_books: &HashSet<String>,
    broadly_focused_sensory_books: &HashSet<String>,
) -> CandidateEval {
    evaluate_unit_candidate_internal(
        unit,
        entry_rec,
        header,
        source_mandatory_active,
        source_contract_referenced,
        source_positive_selective_passed,
        source_is_global_scope,
        entry_total_tokens,
        has_anchor_overlap,
        entry_specific_keys,
        entry_ambiguous_keys,
        fts_scores,
        exact_rank,
        fts_rank,
        vector_hit,
        vector_min_score,
        query_signals,
        term_idf,
        focused_sensory_books,
        broadly_focused_sensory_books,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn evaluate_unit_candidate_internal(
    unit: &CompiledUnit,
    entry_rec: &CompiledEntryRecord,
    header: Option<&WorldEntryHeader>,
    source_mandatory_active: bool,
    source_contract_referenced: bool,
    source_positive_selective_passed: bool,
    source_is_global_scope: bool,
    entry_total_tokens: usize,
    has_anchor_overlap: bool,
    entry_specific_keys: &SpecificKeyHitMap,
    entry_ambiguous_keys: &AmbiguousKeyHitMap,
    fts_scores: &HashMap<String, f32>,
    exact_rank: Option<usize>,
    fts_rank: Option<usize>,
    vector_hit: Option<ResolvedVectorHit>,
    vector_min_score: f32,
    query_signals: &QuerySignals,
    term_idf: &ActiveCorpusTermIdf,
    focused_sensory_books: &HashSet<String>,
    broadly_focused_sensory_books: &HashSet<String>,
    suppress_entry_exact_key: bool,
) -> CandidateEval {
    let entry_key = (unit.book_name.clone(), unit.uid);
    let mut normalized_unit = unit.clone();
    let source_constant = header.is_some_and(|h| h.constant);
    let procedural_supplement =
        !unit.exclusive_group.is_empty() && effective_exclusive_group(unit, header).is_empty();
    if procedural_supplement {
        normalized_unit.exclusive_group.clear();
    }
    if entry_rec.requires_runtime_eval
        || normalized_unit
            .compact_text
            .contains(DYNAMIC_EJS_RUNTIME_MARKER)
    {
        normalized_unit.requires_runtime_eval = true;
    }
    let mut eval = CandidateEval {
        unit: normalized_unit,
        entry: entry_rec.clone(),
        source_constant,
        source_mandatory_active,
        source_contract_referenced,
        source_positive_selective_passed,
        source_is_global_scope,
        procedural_supplement,
        entry_total_tokens,
        has_anchor_overlap,
        reasons: Vec::new(),
        matched_specific_keys: Vec::new(),
        matched_current_user_keys: Vec::new(),
        matched_cont_prev_user_keys: Vec::new(),
        matched_ambiguous_keys: Vec::new(),
        score: 0.0,
        lexical_evidence: 0.0,
        has_strong_specific_lexical_evidence: false,
        ppr_score: 0.0,
        corroborating_hint_hits: 0,
        multi_facet_converged: false,
    };

    if source_mandatory_active {
        eval.push_reason(CandidateReason::ExactKey);
        let facet_mult = if unit.facet == "core" { 1.0 } else { 0.88 };
        eval.score += 2.4 * facet_mult;
    }

    let effective_exact_rank = if suppress_entry_exact_key {
        None
    } else {
        if let Some(hit) = entry_specific_keys.get(&entry_key) {
            eval.push_reason(CandidateReason::ExactKey);
            eval.matched_specific_keys = hit.keys.clone();
            eval.matched_current_user_keys = hit.current_user_keys.clone();
            eval.matched_cont_prev_user_keys = hit.cont_prev_user_keys.clone();
            let facet_mult = if unit.facet == "core" { 1.0 } else { 0.82 };
            eval.score += hit.weight * 2.2 * facet_mult;
        }
        if let Some(amb_keys) = entry_ambiguous_keys.get(&entry_key) {
            eval.matched_ambiguous_keys = amb_keys.clone();
            if !eval.has_reason(CandidateReason::ExactKey) {
                eval.push_reason(CandidateReason::AmbiguousKey);
                eval.score += 0.15;
            }
        }
        exact_rank
    };

    if let Some(&fts_score) = fts_scores.get(&unit.unit_id) {
        let fts_grounded_in_unit_body = if suppress_entry_exact_key {
            unit_fts_grounded_in_own_body(unit, query_signals)
        } else {
            true
        };
        if fts_grounded_in_unit_body {
            eval.push_reason(CandidateReason::LexicalFts);
            eval.lexical_evidence += fts_score;
            eval.score += fts_score;
        }
    }

    let (overlap_score, hint_hits, has_strong_specific_lexical_evidence) =
        score_unit_semantic_overlap(
            unit,
            entry_rec,
            query_signals,
            term_idf,
            focused_sensory_books,
            !suppress_entry_exact_key,
        );
    eval.corroborating_hint_hits = hint_hits;
    eval.has_strong_specific_lexical_evidence = has_strong_specific_lexical_evidence;
    if overlap_score > 0.0 {
        eval.push_reason(CandidateReason::IntentOverlap);
        eval.lexical_evidence += overlap_score;
        eval.score += overlap_score;
    }

    // Hybrid vector semantic evidence + score-margin-preserving convex fusion alongside RRF
    // (`1 / (60 + rank)` across ExactKey, FTS5/BM25, and dense Vector rankings). Direct
    // unit-level hits (`wi_units:{book}`) preserve cosine score margin `(vec_score - min_score)`
    // so a high-cosine tail unit decisively outranks weak neighbors without smearing onto
    // unrelated sibling units; Global non-contract skill and sensory focus anti-pollution
    // guards remain strictly enforced.
    let min_score = clamp_vector_min_score(vector_min_score);
    let effective_min_vec_score = if suppress_entry_exact_key {
        min_score.max(UNFOCUSED_SIBLING_MIN_VECTOR_SCORE)
    } else {
        min_score
    };
    let suppress_unfocused_sensory_vector =
        eval.is_sensory_skill() && !focused_sensory_books.contains(&unit.book_name);
    let mut active_vector_rank = None;
    if let Some(hit) = vector_hit
        && hit.score.is_finite()
        && hit.score >= effective_min_vec_score
        && (!suppress_entry_exact_key || hit.is_direct_unit)
    {
        let vec_rank = hit.rank;
        let vec_score = hit.score;
        eval.push_reason(CandidateReason::VectorSemantic);
        if !suppress_unfocused_sensory_vector && !eval.is_quarantined_ambiguous() {
            active_vector_rank = Some(vec_rank);
            let is_global_skill = is_global_gated_non_contract_skill(&eval);
            let score_margin = (vec_score - min_score).max(0.0);
            if vec_score >= VECTOR_RECALL_STRONG_SCORE {
                if !is_global_skill || vec_score >= VECTOR_RECALL_GLOBAL_SKILL_SCORE {
                    let (facet_mult, base, slope) = if hit.is_direct_unit {
                        (1.0_f32, 0.95_f32, 2.6_f32)
                    } else {
                        (
                            if unit.facet == "core" {
                                1.0_f32
                            } else {
                                0.85_f32
                            },
                            0.90_f32,
                            2.4_f32,
                        )
                    };
                    let cap = if hit.is_direct_unit { 2.4_f32 } else { 2.2_f32 };
                    let semantic_evidence =
                        (base + (vec_score - VECTOR_RECALL_STRONG_SCORE) * slope).min(cap)
                            * facet_mult;
                    eval.lexical_evidence += semantic_evidence;
                    eval.score += semantic_evidence;
                    eval.has_strong_specific_lexical_evidence = true;
                }
            } else if !is_global_skill {
                let (mult, cap) = if hit.is_direct_unit {
                    (1.1_f32, 0.40_f32)
                } else {
                    (0.8_f32, 0.16_f32)
                };
                eval.score += (score_margin * mult).min(cap);
            }

            if hit.is_direct_unit
                && (!is_global_skill || vec_score >= VECTOR_RECALL_GLOBAL_SKILL_SCORE)
            {
                eval.score += (score_margin * 1.5).min(0.90);
            }
        }
    }

    if !suppress_unfocused_sensory_vector && !eval.is_quarantined_ambiguous() {
        let rrf_bonus =
            compute_rrf_fusion_bonus(effective_exact_rank, fts_rank, active_vector_rank);
        if rrf_bonus > 0.0
            && (!is_global_gated_non_contract_skill(&eval) || effective_exact_rank.is_some())
        {
            eval.score += rrf_bonus;
        }
    }

    // Explicit `[Category]:Target` turn-contract linkage boosts retrieval priority for eligible
    // non-quarantined entries, while never granting `source_mandatory_active` bypasses over
    // ambiguity quarantine, sensory focus, or Global non-contract skill relevance gates.
    if source_contract_referenced
        && !source_mandatory_active
        && !eval.is_quarantined_ambiguous()
        && passes_global_non_contract_skill_gate(&eval)
        && (!eval.is_sensory_skill() || focused_sensory_books.contains(&unit.book_name))
    {
        let facet_mult = if unit.facet == "core" { 1.0 } else { 0.88 };
        eval.score += 2.0 * facet_mult;
    }

    // When a sensory book is focused ONLY by an isolated high-specificity key on one module
    // (not via broad multi-term co-occurrence / mandatory / selective gates), keep sibling
    // non-constant modules lacking ExactKey from piggybacking in on incidental FTS/intent hits.
    if eval.is_sensory_skill()
        && !source_constant
        && !source_mandatory_active
        && !eval.has_reason(CandidateReason::ExactKey)
        && focused_sensory_books.contains(&unit.book_name)
        && !broadly_focused_sensory_books.contains(&unit.book_name)
    {
        eval.lexical_evidence = eval.lexical_evidence.min(0.45);
        eval.score = eval.score.min(0.45);
    }

    if eval.is_core_book_skill() {
        if passes_global_non_contract_skill_gate(&eval)
            && (source_constant
                || source_mandatory_active
                || source_contract_referenced
                || has_turn_relevance_evidence(&eval))
        {
            eval.push_reason(CandidateReason::BookSkill);
            if source_constant {
                eval.score += 0.45;
            } else {
                eval.score += 0.20;
            }
        }
    } else if source_constant && eval.unit.unit_kind != UnitKind::SkillDirective {
        // Large constant encyclopedias (> 450 tok) must show genuine turn relevance evidence
        // instead of receiving unconditional constant-prior admission in unrelated scenes.
        if !is_large_constant_non_contract(&eval) || has_turn_relevance_evidence(&eval) {
            eval.push_reason(CandidateReason::ConstantPrior);
            eval.score += 0.35;
        }
    }

    eval
}

const MULTI_UNIT_EXACT_KEY_FOCUS_THRESHOLD: usize = 4;
const UNFOCUSED_SIBLING_MIN_VECTOR_SCORE: f32 = 0.72;

fn unit_fts_grounded_in_own_body(unit: &CompiledUnit, query_signals: &QuerySignals) -> bool {
    let unit_body_lower = format!("{}\n{}", unit.title, unit.compact_text).to_lowercase();
    query_signals
        .user_terms
        .iter()
        .any(|term| term.chars().count() >= 2 && unit_body_lower.contains(term.as_str()))
}

fn unit_matches_exact_key_terms(unit: &CompiledUnit, lowered_keys: &[String]) -> bool {
    if lowered_keys.is_empty() {
        return false;
    }
    let title_lower = unit.title.to_lowercase();
    let compact_lower = unit.compact_text.to_lowercase();
    // Intentionally exclude `unit.trigger_intents`, because `local_compiler` inherits parent
    // `entry.keys` across all split units of a multi-section encyclopedia; checking only the
    // unit's own `title` and `compact_text` prevents sibling weapons/rules from matching each
    // other's parent keys.
    lowered_keys
        .iter()
        .any(|key| title_lower.contains(key.as_str()) || compact_lower.contains(key.as_str()))
}

#[allow(clippy::too_many_arguments)]
fn build_focused_exact_key_units(
    active_units: &[CompiledUnit],
    raw_units_by_entry: &HashMap<EntryKey, Vec<usize>>,
    entry_specific_keys: &SpecificKeyHitMap,
    mandatory_active_entries: &HashSet<EntryKey>,
    fts_scores: &HashMap<String, f32>,
    unit_vector_hits: &HashMap<String, (usize, f32)>,
    vector_min_score: f32,
    query_signals: &QuerySignals,
) -> HashMap<EntryKey, HashSet<String>> {
    let min_vec_score =
        clamp_vector_min_score(vector_min_score).max(UNFOCUSED_SIBLING_MIN_VECTOR_SCORE);
    let mut active_units_by_entry = HashMap::<EntryKey, Vec<&CompiledUnit>>::new();
    for unit in active_units {
        let entry_key = (unit.book_name.clone(), unit.uid);
        if entry_specific_keys.contains_key(&entry_key)
            && !mandatory_active_entries.contains(&entry_key)
        {
            active_units_by_entry
                .entry(entry_key)
                .or_default()
                .push(unit);
        }
    }
    let mut focused_by_entry = HashMap::<EntryKey, HashSet<String>>::new();
    for (entry_key, units) in active_units_by_entry {
        let total_entry_units = raw_units_by_entry
            .get(&entry_key)
            .map(Vec::len)
            .unwrap_or(0)
            .max(units.len());
        if total_entry_units < MULTI_UNIT_EXACT_KEY_FOCUS_THRESHOLD {
            continue;
        }
        let Some(hit) = entry_specific_keys.get(&entry_key) else {
            continue;
        };
        let lowered_keys: Vec<String> = hit
            .keys
            .iter()
            .map(|k| k.trim().to_lowercase())
            .filter(|k| !k.is_empty() && !is_js_regex_key(k))
            .collect();
        let mut key_matched_units = HashSet::<String>::new();
        let mut strong_fallback_units = HashSet::<String>::new();
        let mut core_units = HashSet::<String>::new();
        for unit in units {
            if unit.facet == "core" {
                core_units.insert(unit.unit_id.clone());
            }
            if unit_matches_exact_key_terms(unit, &lowered_keys) {
                key_matched_units.insert(unit.unit_id.clone());
                continue;
            }
            let body_grounded_fts_hit = fts_scores.contains_key(&unit.unit_id)
                && unit_fts_grounded_in_own_body(unit, query_signals);
            let strong_direct_vec_hit = unit_vector_hits
                .get(&unit.unit_id)
                .is_some_and(|(_, score)| score.is_finite() && *score >= min_vec_score);
            if body_grounded_fts_hit || strong_direct_vec_hit {
                strong_fallback_units.insert(unit.unit_id.clone());
            }
        }
        let mut matched_units = if !key_matched_units.is_empty() {
            key_matched_units
        } else if !strong_fallback_units.is_empty() {
            strong_fallback_units
        } else {
            HashSet::new()
        };
        matched_units.extend(core_units);
        focused_by_entry.insert(entry_key, matched_units);
    }
    focused_by_entry
}

#[allow(clippy::too_many_arguments)]
fn select_coarse_prefilter_units(
    raw_fg_units: &[CompiledUnit],
    raw_units_by_entry: &HashMap<EntryKey, Vec<usize>>,
    fg_entries: &HashMap<EntryKey, CompiledEntryRecord>,
    header_by_key: &HashMap<EntryKey, WorldEntryHeader>,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    mandatory_active_entries: &HashSet<EntryKey>,
    contract_referenced_entries: &HashSet<EntryKey>,
    compiled_triples: &[CompiledTriple],
    entry_specific_keys: &SpecificKeyHitMap,
    entry_ambiguous_keys: &AmbiguousKeyHitMap,
    fts_scores: &HashMap<String, f32>,
    fts_ordered_ids: &[String],
    unit_vector_hits: &HashMap<String, (usize, f32)>,
    vector_hits: &HashMap<EntryKey, (usize, f32)>,
    unit_hit_entries: &HashSet<EntryKey>,
    active_anchors: &[String],
    query_signals: &QuerySignals,
    focused_sensory_books: &HashSet<String>,
    budget: usize,
) -> (Vec<CompiledUnit>, Vec<usize>) {
    let raw_units_by_id: HashMap<&str, usize> = raw_fg_units
        .iter()
        .enumerate()
        .map(|(idx, u)| (u.unit_id.as_str(), idx))
        .collect();

    struct CoarsePoolBuilder<'a> {
        raw_fg_units: &'a [CompiledUnit],
        focused_sensory_books: &'a HashSet<String>,
        focused_sensory_cap: usize,
        focused_sensory_count: usize,
        ordinary_sensory_cap: usize,
        ordinary_sensory_count: usize,
        seen_coarse: HashSet<usize>,
        selected_indices: Vec<usize>,
        strong_coarse_indices: HashSet<usize>,
        strong_entry_keys: HashSet<EntryKey>,
    }

    impl<'a> CoarsePoolBuilder<'a> {
        fn try_add(&mut self, idx: usize, is_strong: bool) -> bool {
            let unit = &self.raw_fg_units[idx];
            let is_sensory = is_sensory_skill_unit(unit);
            let is_focused_book = self.focused_sensory_books.contains(&unit.book_name);
            if !self.seen_coarse.insert(idx) {
                if is_strong && (!is_sensory || is_focused_book) {
                    self.strong_coarse_indices.insert(idx);
                    self.strong_entry_keys
                        .insert((unit.book_name.clone(), unit.uid));
                }
                return false;
            }
            if is_sensory {
                if is_focused_book {
                    if self.focused_sensory_count >= self.focused_sensory_cap {
                        self.seen_coarse.remove(&idx);
                        return false;
                    }
                    self.focused_sensory_count += 1;
                } else {
                    if self.ordinary_sensory_count >= self.ordinary_sensory_cap {
                        self.seen_coarse.remove(&idx);
                        return false;
                    }
                    self.ordinary_sensory_count += 1;
                }
            }
            self.selected_indices.push(idx);
            if is_strong && (!is_sensory || is_focused_book) {
                self.strong_coarse_indices.insert(idx);
                self.strong_entry_keys
                    .insert((unit.book_name.clone(), unit.uid));
            }
            true
        }
    }

    let focused_sensory_cap = (budget / 250).clamp(COARSE_MAX_SENSORY_UNITS_FOCUSED, 128);
    let full_entry_token_allowance = (budget / 2).max(1600);
    let mut pool = CoarsePoolBuilder {
        raw_fg_units,
        focused_sensory_books,
        focused_sensory_cap,
        focused_sensory_count: 0,
        ordinary_sensory_cap: COARSE_MAX_SENSORY_UNITS_ORDINARY,
        ordinary_sensory_count: 0,
        seen_coarse: HashSet::new(),
        selected_indices: Vec::with_capacity(256),
        strong_coarse_indices: HashSet::new(),
        strong_entry_keys: HashSet::new(),
    };

    let giant_match_terms: Vec<String> = {
        let mut terms = Vec::<String>::new();
        let mut seen = HashSet::<String>::new();
        for t in &query_signals.fts_terms {
            let lower = t.to_lowercase();
            if lower.chars().count() >= 2 && seen.insert(lower.clone()) {
                terms.push(lower);
            }
        }
        for t in &query_signals.user_terms {
            if t.chars().count() >= 2 && seen.insert(t.clone()) {
                terms.push(t.clone());
            }
        }
        terms
    };

    // (0) Mandatory active entries (`forced_refs`, `@@activate`, active `sticky`) plus
    //     high-priority turn-contract explicit references (subject to standard gates) and pinned
    //     non-Global `turn_contract` units.
    let mut mandatory_sorted: Vec<&EntryKey> = mandatory_active_entries.iter().collect();
    mandatory_sorted.sort();
    for entry_key in mandatory_sorted {
        if let Some(indices) = raw_units_by_entry.get(entry_key) {
            let entry_tokens: usize = indices
                .iter()
                .map(|&idx| raw_fg_units[idx].token_count)
                .sum();
            let take_count = if entry_tokens <= full_entry_token_allowance {
                indices.len()
            } else {
                GIANT_ENTRY_INITIAL_UNITS
            };
            for &idx in indices.iter().take(take_count) {
                pool.try_add(idx, true);
            }
        }
    }

    let mut contract_ref_sorted: Vec<&EntryKey> = contract_referenced_entries
        .iter()
        .filter(|k| !mandatory_active_entries.contains(*k))
        .collect();
    contract_ref_sorted.sort();
    for entry_key in contract_ref_sorted {
        let is_quarantined = entry_ambiguous_keys.contains_key(entry_key)
            && !entry_specific_keys.contains_key(entry_key);
        if is_quarantined {
            continue;
        }
        let Some(indices) = raw_units_by_entry.get(entry_key) else {
            continue;
        };
        let is_global = book_scope_by_name.get(&entry_key.0) == Some(&WorldBookScope::Global);
        let has_exact = entry_specific_keys.contains_key(entry_key);
        let entry_tokens: usize = indices
            .iter()
            .map(|&idx| raw_fg_units[idx].token_count)
            .sum();
        let take_count = if entry_tokens <= full_entry_token_allowance {
            indices.len()
        } else {
            GIANT_ENTRY_INITIAL_UNITS
        };
        for &idx in indices.iter().take(take_count) {
            let unit = &raw_fg_units[idx];
            if is_sensory_skill_unit(unit) && !focused_sensory_books.contains(&unit.book_name) {
                continue;
            }
            if is_global
                && !has_exact
                && !is_turn_contract_unit(unit)
                && (is_gameplay_mechanics_unit(unit) || is_style_rule_unit(unit))
            {
                continue;
            }
            pool.try_add(idx, true);
        }
    }

    let coarse_entry_total_tokens = build_entry_total_tokens_map(raw_fg_units, header_by_key);
    let mut pinned_contract_indices: Vec<usize> = raw_fg_units
        .iter()
        .enumerate()
        .filter_map(|(idx, unit)| {
            let entry_key = (unit.book_name.clone(), unit.uid);
            let hdr = header_by_key.get(&entry_key);
            let source_constant = hdr.is_some_and(|h| h.constant);
            let entry_total_tokens = entry_total_tokens_for_units(
                hdr.map_or(0, |h| h.token_count),
                coarse_entry_total_tokens
                    .get(&entry_key)
                    .copied()
                    .unwrap_or(0),
                unit.token_count,
            );
            is_pinned_turn_contract(
                unit,
                source_constant,
                entry_total_tokens,
                book_scope_by_name,
            )
            .then_some(idx)
        })
        .collect();
    pinned_contract_indices.sort_by(|&a, &b| {
        let ua = &raw_fg_units[a];
        let ub = &raw_fg_units[b];
        book_scope_priority(&ua.book_name, book_scope_by_name)
            .cmp(&book_scope_priority(&ub.book_name, book_scope_by_name))
            .then_with(|| ua.book_name.cmp(&ub.book_name))
            .then_with(|| ua.uid.cmp(&ub.uid))
            .then_with(|| ua.byte_start.cmp(&ub.byte_start))
            .then_with(|| ua.unit_id.cmp(&ub.unit_id))
    });
    for idx in pinned_contract_indices
        .into_iter()
        .take(COARSE_MAX_PINNED_TURN_CONTRACT_UNITS)
    {
        pool.try_add(idx, false);
    }

    // (a) ExactKey hits BEFORE FTS hits so explicit entries are never starved.
    struct ExactEntryCandidate<'a> {
        entry_key: &'a EntryKey,
        weight: f32,
        has_direct_key: bool,
        max_key_chars: usize,
        best_fts: f32,
    }

    let mut exact_entries: Vec<ExactEntryCandidate<'_>> = entry_specific_keys
        .iter()
        .map(|(entry_key, hit)| {
            let cont_active = query_signals.turn_mode == TurnContinuityMode::Continuation;
            let has_direct_key = !hit.current_user_keys.is_empty()
                || (cont_active && !hit.cont_prev_user_keys.is_empty());
            let max_key_chars = if has_direct_key {
                hit.current_user_keys
                    .iter()
                    .chain(if cont_active {
                        hit.cont_prev_user_keys.as_slice()
                    } else {
                        &[]
                    })
                    .map(|s| s.chars().count())
                    .max()
                    .unwrap_or(0)
            } else {
                hit.keys
                    .iter()
                    .map(|s| s.chars().count())
                    .max()
                    .unwrap_or(0)
            };
            let best_fts = raw_units_by_entry
                .get(entry_key)
                .map(|idxs| {
                    idxs.iter()
                        .filter_map(|&idx| fts_scores.get(&raw_fg_units[idx].unit_id).copied())
                        .fold(0.0_f32, f32::max)
                })
                .unwrap_or(0.0);
            ExactEntryCandidate {
                entry_key,
                weight: hit.weight,
                has_direct_key,
                max_key_chars,
                best_fts,
            }
        })
        .collect();
    exact_entries.sort_by(|a, b| {
        b.weight
            .total_cmp(&a.weight)
            .then_with(|| b.has_direct_key.cmp(&a.has_direct_key))
            .then_with(|| b.max_key_chars.cmp(&a.max_key_chars))
            .then_with(|| b.best_fts.total_cmp(&a.best_fts))
            .then_with(|| a.entry_key.cmp(b.entry_key))
    });

    for candidate in exact_entries {
        let entry_key = candidate.entry_key;
        let Some(indices) = raw_units_by_entry.get(entry_key) else {
            continue;
        };
        let sensory_unit_count = indices
            .iter()
            .filter(|&&idx| is_sensory_skill_unit(&raw_fg_units[idx]))
            .count();
        let entry_sensory_cap = (sensory_unit_count > COARSE_MAX_EXACT_SENSORY_UNITS_PER_ENTRY)
            .then_some(COARSE_MAX_EXACT_SENSORY_UNITS_PER_ENTRY);
        let entry_total_tokens: usize = indices
            .iter()
            .map(|&idx| raw_fg_units[idx].token_count)
            .sum();
        let preserve_full_core_entry = sensory_unit_count == 0
            && entry_total_tokens <= full_entry_token_allowance
            && (candidate.has_direct_key || candidate.weight >= 0.85);
        let mut entry_sensory_added = 0usize;
        let mut try_add_exact = |pool: &mut CoarsePoolBuilder<'_>, idx: usize| -> bool {
            let is_sensory = is_sensory_skill_unit(&raw_fg_units[idx]);
            if is_sensory && entry_sensory_cap.is_some_and(|cap| entry_sensory_added >= cap) {
                return false;
            }
            let added = pool.try_add(idx, true);
            if added && is_sensory {
                entry_sensory_added += 1;
            }
            added
        };

        if preserve_full_core_entry
            || (indices.len() <= GIANT_ENTRY_UNIT_THRESHOLD && entry_sensory_cap.is_none())
        {
            for &idx in indices {
                try_add_exact(&mut pool, idx);
            }
            continue;
        }

        let mut added_core = false;
        for &idx in indices {
            if raw_fg_units[idx].facet == "core" {
                try_add_exact(&mut pool, idx);
                added_core = true;
            }
        }
        if !added_core && let Some(&first_idx) = indices.first() {
            try_add_exact(&mut pool, first_idx);
        }

        for &idx in indices {
            if fts_scores.contains_key(&raw_fg_units[idx].unit_id) {
                try_add_exact(&mut pool, idx);
            }
        }

        let lowered_exact_keys: Vec<String> = entry_specific_keys
            .get(entry_key)
            .map(|hit| {
                hit.keys
                    .iter()
                    .map(|k| k.trim().to_lowercase())
                    .filter(|k| !k.is_empty() && !is_js_regex_key(k))
                    .collect()
            })
            .unwrap_or_default();
        if !lowered_exact_keys.is_empty() {
            for &idx in indices {
                if unit_matches_exact_key_terms(&raw_fg_units[idx], &lowered_exact_keys) {
                    try_add_exact(&mut pool, idx);
                }
            }
        }

        let excluded_keys: HashSet<String> = entry_specific_keys
            .get(entry_key)
            .map(|hit| hit.keys.iter().map(|k| k.to_lowercase()).collect())
            .unwrap_or_default();
        let entry_terms: Vec<&str> = giant_match_terms
            .iter()
            .filter(|t| !excluded_keys.contains(t.as_str()))
            .map(String::as_str)
            .collect();

        if !entry_terms.is_empty() {
            let mut scored_siblings = Vec::<(usize, usize)>::new();
            for &idx in indices {
                if pool.seen_coarse.contains(&idx) {
                    continue;
                }
                let unit = &raw_fg_units[idx];
                let haystack = format!(
                    "{}\n{}\n{}\n{}",
                    unit.title,
                    unit.compact_text,
                    unit.activation_condition,
                    unit.trigger_intents.join(" ")
                )
                .to_lowercase();
                let mut hit_weight = 0usize;
                for &term in &entry_terms {
                    if haystack.contains(term) {
                        hit_weight += term.chars().count().min(8);
                    }
                }
                if hit_weight > 0 {
                    scored_siblings.push((hit_weight, idx));
                }
            }
            scored_siblings.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            for (_, idx) in scored_siblings
                .into_iter()
                .take(GIANT_ENTRY_MATCHED_UNITS_CAP)
            {
                try_add_exact(&mut pool, idx);
            }
        }

        for &idx in indices.iter().take(GIANT_ENTRY_INITIAL_UNITS) {
            try_add_exact(&mut pool, idx);
        }
    }

    // (c) FTS units + (c.5) top-20 FTS entry core & sibling hydration.
    let mut fts_entry_stats = HashMap::<EntryKey, (usize, usize)>::new();
    let mut fts_entry_order = Vec::<EntryKey>::new();
    for (rank_idx, unit_id) in fts_ordered_ids.iter().enumerate() {
        if let Some(&idx) = raw_units_by_id.get(unit_id.as_str()) {
            let unit = &raw_fg_units[idx];
            let entry_key = (unit.book_name.clone(), unit.uid);
            let is_quarantined_only = entry_ambiguous_keys.contains_key(&entry_key)
                && !entry_specific_keys.contains_key(&entry_key);
            pool.try_add(idx, !is_quarantined_only);

            let entry_is_pure_sensory = raw_units_by_entry.get(&entry_key).is_some_and(|idxs| {
                !idxs.is_empty()
                    && idxs
                        .iter()
                        .all(|&i| is_sensory_skill_unit(&raw_fg_units[i]))
            });
            if !is_quarantined_only
                && (focused_sensory_books.contains(&unit.book_name) || !entry_is_pure_sensory)
            {
                fts_entry_stats
                    .entry(entry_key.clone())
                    .and_modify(|(hits, _)| *hits += 1)
                    .or_insert_with(|| {
                        fts_entry_order.push(entry_key);
                        (1, rank_idx)
                    });
            }
        }
    }

    for entry_key in fts_entry_order
        .into_iter()
        .take(COARSE_FTS_HYDRATE_MAX_ENTRIES)
    {
        let Some(indices) = raw_units_by_entry.get(&entry_key) else {
            continue;
        };
        if indices.is_empty() {
            continue;
        }
        let (hit_count, best_rank_idx) = fts_entry_stats
            .get(&entry_key)
            .copied()
            .unwrap_or((1, usize::MAX));

        let core_idx = indices
            .iter()
            .copied()
            .find(|&idx| raw_fg_units[idx].facet == "core")
            .unwrap_or(indices[0]);
        let core_is_strong = hit_count >= 2 || best_rank_idx < 10;
        pool.try_add(core_idx, core_is_strong);

        let book_lower = entry_key.0.trim().to_lowercase();
        let entry_terms: Vec<&str> = giant_match_terms
            .iter()
            .filter(|t| {
                !CJK_STOP_NGRAMS.contains(&t.as_str())
                    && !ASCII_STOP_WORDS.contains(&t.as_str())
                    && (book_lower.is_empty()
                        || (t.as_str() != book_lower.as_str() && !book_lower.contains(t.as_str())))
            })
            .map(String::as_str)
            .collect();

        if !entry_terms.is_empty() {
            let mut scored_siblings = Vec::<(usize, usize, usize)>::new();
            for idx in indices
                .iter()
                .copied()
                .filter(|idx| !pool.seen_coarse.contains(idx))
                .take(COARSE_FTS_HYDRATE_SCAN_UNITS_PER_ENTRY)
            {
                let unit = &raw_fg_units[idx];
                let haystack = format!(
                    "{}\n{}\n{}\n{}",
                    unit.title,
                    unit.compact_text,
                    unit.activation_condition,
                    unit.trigger_intents.join(" ")
                )
                .to_lowercase();
                let mut hit_weight = 0usize;
                let mut distinct_hits = 0usize;
                for &term in &entry_terms {
                    if haystack.contains(term) {
                        distinct_hits += 1;
                        hit_weight += term.chars().count().min(8);
                    }
                }
                if hit_weight > 0 {
                    scored_siblings.push((hit_weight, distinct_hits, idx));
                }
            }
            scored_siblings.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| b.1.cmp(&a.1))
                    .then_with(|| a.2.cmp(&b.2))
            });
            for (_, distinct_hits, idx) in scored_siblings
                .into_iter()
                .take(COARSE_FTS_HYDRATE_MAX_SIBLINGS_PER_ENTRY)
            {
                pool.try_add(idx, distinct_hits >= 1);
            }
        }
    }

    // (c.7a) Direct unit-level dense vector hits (`wi_units:{book}`): admit the exact matched
    //        unit directly (including tail units of 3,500+ char multi-unit entries!) without
    //        smearing onto unrelated sibling units, respecting sensory & Global skill gates.
    if !unit_vector_hits.is_empty() {
        let mut ranked_unit_vector: Vec<(usize, f32, &String)> = unit_vector_hits
            .iter()
            .map(|(uid, &(rank, score))| (rank, score, uid))
            .collect();
        ranked_unit_vector.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(b.2)));
        let mut admitted_entries = HashSet::<EntryKey>::new();
        for (_, vec_score, unit_id) in ranked_unit_vector {
            let Some(&idx) = raw_units_by_id.get(unit_id.as_str()) else {
                continue;
            };
            let unit = &raw_fg_units[idx];
            let entry_key = (unit.book_name.clone(), unit.uid);
            if !admitted_entries.contains(&entry_key)
                && admitted_entries.len() >= COARSE_HYDRATE_MAX_VECTOR_ENTRIES
            {
                continue;
            }
            if is_sensory_skill_unit(unit) && !focused_sensory_books.contains(&unit.book_name) {
                continue;
            }
            let is_global =
                book_scope_by_name.get(&unit.book_name) == Some(&WorldBookScope::Global);
            if is_global
                && !is_turn_contract_unit(unit)
                && (is_gameplay_mechanics_unit(unit) || is_style_rule_unit(unit))
                && vec_score < VECTOR_RECALL_GLOBAL_SKILL_SCORE
            {
                continue;
            }
            let is_quarantined_only = entry_ambiguous_keys.contains_key(&entry_key)
                && !entry_specific_keys.contains_key(&entry_key);
            let is_strong = vec_score >= VECTOR_RECALL_STRONG_SCORE && !is_quarantined_only;
            if pool.try_add(idx, is_strong) {
                admitted_entries.insert(entry_key);
            }
        }
    }

    // (c.7b) Legacy entry-level fallback dense vector hits (`wi:{book}`): admit `core` + up to
    //        1 sibling unit ONLY for entries without direct unit-level hits.
    if !vector_hits.is_empty() {
        let mut ranked_vector: Vec<(usize, f32, &EntryKey)> = vector_hits
            .iter()
            .filter(|(k, _)| !unit_hit_entries.contains(*k))
            .map(|(k, &(rank, score))| (rank, score, k))
            .collect();
        ranked_vector.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(b.2)));
        for (_, vec_score, entry_key) in ranked_vector
            .into_iter()
            .take(COARSE_HYDRATE_MAX_VECTOR_ENTRIES)
        {
            let Some(indices) = raw_units_by_entry.get(entry_key) else {
                continue;
            };
            if indices.is_empty() {
                continue;
            }
            let is_quarantined_only = entry_ambiguous_keys.contains_key(entry_key)
                && !entry_specific_keys.contains_key(entry_key);
            let is_global = book_scope_by_name.get(&entry_key.0) == Some(&WorldBookScope::Global);
            let is_strong = vec_score >= VECTOR_RECALL_STRONG_SCORE && !is_quarantined_only;
            let core_idx = indices
                .iter()
                .copied()
                .find(|&idx| raw_fg_units[idx].facet == "core")
                .unwrap_or(indices[0]);
            let mut added_for_entry = 0usize;
            for &idx in std::iter::once(&core_idx).chain(indices.iter()) {
                if added_for_entry >= 2 {
                    break;
                }
                let unit = &raw_fg_units[idx];
                if is_sensory_skill_unit(unit) && !focused_sensory_books.contains(&unit.book_name) {
                    continue;
                }
                if is_global
                    && !is_turn_contract_unit(unit)
                    && (is_gameplay_mechanics_unit(unit) || is_style_rule_unit(unit))
                    && vec_score < VECTOR_RECALL_GLOBAL_SKILL_SCORE
                {
                    continue;
                }
                if pool.try_add(idx, is_strong) {
                    added_for_entry += 1;
                }
            }
        }
    }

    // (f) Active anchor entries.
    let anchor_lowers: Vec<String> = active_anchors
        .iter()
        .map(|a| a.trim().to_lowercase())
        .filter(|a| a.chars().count() >= 2)
        .collect();
    if !anchor_lowers.is_empty() {
        let mut anchor_matched_entries = HashSet::<EntryKey>::new();
        for entry_key in fg_entries.keys() {
            if let Some(hdr) = header_by_key.get(entry_key) {
                let comment_lower = hdr.comment.to_lowercase();
                let hit = anchor_lowers.iter().any(|a| {
                    comment_lower.contains(a.as_str())
                        || hdr
                            .keys
                            .iter()
                            .any(|k| k.to_lowercase().contains(a.as_str()))
                });
                if hit {
                    anchor_matched_entries.insert(entry_key.clone());
                }
            }
        }
        for unit in raw_fg_units {
            let title_lower = unit.title.to_lowercase();
            if anchor_lowers
                .iter()
                .any(|a| title_lower.contains(a.as_str()))
            {
                anchor_matched_entries.insert((unit.book_name.clone(), unit.uid));
            }
        }

        let mut sorted_anchor_entries: Vec<EntryKey> = anchor_matched_entries.into_iter().collect();
        sorted_anchor_entries.sort();
        let mut anchor_added = 0usize;
        for entry_key in sorted_anchor_entries {
            if anchor_added >= COARSE_MAX_ANCHOR_UNITS {
                break;
            }
            let Some(indices) = raw_units_by_entry.get(&entry_key) else {
                continue;
            };
            let mut per_entry_added = 0usize;
            for &idx in indices {
                if anchor_added >= COARSE_MAX_ANCHOR_UNITS
                    || per_entry_added >= GIANT_ENTRY_INITIAL_UNITS
                {
                    break;
                }
                let title_hit = anchor_lowers
                    .iter()
                    .any(|a| raw_fg_units[idx].title.to_lowercase().contains(a.as_str()));
                if raw_fg_units[idx].facet == "core" || title_hit || per_entry_added < 4 {
                    if pool.try_add(idx, true) {
                        anchor_added += 1;
                    }
                    per_entry_added += 1;
                }
            }
        }
    }

    // (d) `gameplay_mechanics` representative units (1 per entry, capped at 30).
    //     Skip zero-hit Global mechanics entries so irrelevant global packs never occupy coarse
    //     slots; prioritize query-evidenced & local-scope entries first.
    let mut mechanics_candidates = Vec::<((u8, u8, bool, String, i64), usize)>::new();
    for (entry_key, indices) in raw_units_by_entry {
        let mech_indices: Vec<usize> = indices
            .iter()
            .copied()
            .filter(|&idx| is_gameplay_mechanics_unit(&raw_fg_units[idx]))
            .collect();
        if mech_indices.is_empty() {
            continue;
        }

        let mut best_idx = mech_indices[0];
        let mut best_unit_rank = (0u8, 0.0_f32);
        for &idx in &mech_indices {
            let unit = &raw_fg_units[idx];
            let fts = fts_scores.get(&unit.unit_id).copied().unwrap_or(0.0);
            let intent_hit = unit.trigger_intents.iter().any(|intent| {
                let l = intent.trim().to_lowercase();
                l.chars().count() >= 2
                    && (query_signals.user_lower.contains(&l)
                        || (query_signals.turn_mode != TurnContinuityMode::TopicPivot
                            && query_signals.history_lower.contains(&l)))
            });
            let rank = if fts > 0.0 {
                (2u8, fts)
            } else if intent_hit {
                (1u8, 1.0)
            } else {
                (0u8, 0.0)
            };
            if rank.0 > best_unit_rank.0
                || (rank.0 == best_unit_rank.0 && rank.1 > best_unit_rank.1)
            {
                best_unit_rank = rank;
                best_idx = idx;
            }
        }

        let tier = if entry_specific_keys.contains_key(entry_key) {
            3u8
        } else {
            best_unit_rank.0
        };
        let is_global = book_scope_by_name.get(&entry_key.0) == Some(&WorldBookScope::Global);
        if is_global && tier == 0 && !mandatory_active_entries.contains(entry_key) {
            continue;
        }
        let scope_prio = book_scope_priority(&entry_key.0, book_scope_by_name);
        let is_constant = header_by_key.get(entry_key).is_some_and(|h| h.constant);
        mechanics_candidates.push((
            (
                tier,
                scope_prio,
                is_constant,
                entry_key.0.clone(),
                entry_key.1,
            ),
            best_idx,
        ));
    }
    mechanics_candidates.sort_by(|a, b| {
        b.0.0
            .cmp(&a.0.0)
            .then_with(|| a.0.1.cmp(&b.0.1))
            .then_with(|| b.0.2.cmp(&a.0.2))
            .then_with(|| a.0.3.cmp(&b.0.3))
            .then_with(|| a.0.4.cmp(&b.0.4))
    });
    for (_, rep_idx) in mechanics_candidates
        .into_iter()
        .take(COARSE_MAX_MECHANICS_ENTRIES)
    {
        pool.try_add(rep_idx, false);
    }

    // (b) Quarantined `AmbiguousKey` entries: strictly 1 representative unit per entry.
    let mut quarantined_entries = Vec::<(bool, &EntryKey)>::new();
    for entry_key in entry_ambiguous_keys.keys() {
        if entry_specific_keys.contains_key(entry_key) {
            continue;
        }
        let book_lower = entry_key.0.trim().to_lowercase();
        let has_hint_hit = fg_entries.get(entry_key).is_some_and(|rec| {
            rec.disambiguation_hints.iter().any(|hint| {
                let trimmed = hint.trim();
                let lower = trimmed.to_lowercase();
                trimmed.chars().count() >= 2
                    && (book_lower.is_empty()
                        || (lower != book_lower && !book_lower.contains(&lower)))
                    && (query_signals.user_lower.contains(&lower)
                        || (query_signals.turn_mode != TurnContinuityMode::TopicPivot
                            && query_signals.history_lower.contains(&lower))
                        || query_signals.anchor_terms.contains(&lower))
            })
        });
        quarantined_entries.push((has_hint_hit, entry_key));
    }
    quarantined_entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));

    let mut non_sensory_quarantined_added = 0usize;
    for (_, entry_key) in quarantined_entries {
        let Some(indices) = raw_units_by_entry.get(entry_key) else {
            continue;
        };
        let rep_idx = indices
            .iter()
            .copied()
            .find(|&idx| raw_fg_units[idx].facet == "core")
            .unwrap_or(indices[0]);
        let is_sensory = is_sensory_skill_unit(&raw_fg_units[rep_idx]);
        if !is_sensory && non_sensory_quarantined_added >= COARSE_MAX_QUARANTINED_ENTRIES {
            continue;
        }
        if pool.try_add(rep_idx, false) && !is_sensory {
            non_sensory_quarantined_added += 1;
        }
    }

    // (e) `constant == true` entries, prioritizing local scope over global books and excluding
    //     unevidenced Global non-contract `gameplay_mechanics` / `style_rule` units.
    let mut constant_entries: Vec<(&EntryKey, u8, bool)> = fg_entries
        .keys()
        .filter(|k| header_by_key.get(*k).is_some_and(|h| h.constant))
        .map(|k| {
            let scope_prio = book_scope_priority(&k.0, book_scope_by_name);
            let is_prose = raw_units_by_entry
                .get(k)
                .is_some_and(|idxs| idxs.iter().any(|&i| is_style_rule_unit(&raw_fg_units[i])));
            (k, scope_prio, is_prose)
        })
        .collect();
    constant_entries.sort_by(|a, b| {
        a.1.cmp(&b.1)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.0.cmp(b.0))
    });

    let mut constant_non_sensory_added = 0usize;
    let mut constant_sensory_added = 0usize;
    let mut style_tails = Vec::new();
    for (entry_key, _, _) in constant_entries {
        let Some(indices) = raw_units_by_entry.get(entry_key) else {
            continue;
        };
        let is_global = book_scope_by_name.get(&entry_key.0) == Some(&WorldBookScope::Global);
        let mut entry_non_sensory = 0usize;
        let mut entry_sensory = 0usize;
        for &idx in indices {
            let unit = &raw_fg_units[idx];
            if is_global
                && !mandatory_active_entries.contains(entry_key)
                && !is_turn_contract_unit(unit)
                && (is_gameplay_mechanics_unit(unit) || is_style_rule_unit(unit))
            {
                continue;
            }
            if is_sensory_skill_unit(unit) {
                if focused_sensory_books.contains(&unit.book_name)
                    && constant_sensory_added < COARSE_MAX_SENSORY_CONSTANT_UNITS
                    && entry_sensory < 2
                    && pool.try_add(idx, false)
                {
                    constant_sensory_added += 1;
                    entry_sensory += 1;
                }
            } else if constant_non_sensory_added < COARSE_MAX_CONSTANT_UNITS
                && entry_non_sensory < 2
            {
                if pool.try_add(idx, false) {
                    constant_non_sensory_added += 1;
                }
                entry_non_sensory += 1;
            } else if entry_non_sensory >= 2
                && can_offer_style_sections(
                    unit,
                    true,
                    is_global,
                    coarse_entry_total_tokens[entry_key],
                    full_entry_token_allowance,
                )
            {
                style_tails.push(idx);
            }
        }
    }
    for idx in style_tails {
        if constant_non_sensory_added >= COARSE_MAX_CONSTANT_UNITS {
            break;
        }
        if pool.try_add(idx, false) {
            constant_non_sensory_added += 1;
        }
    }

    // (g) 1-Hop Triple Expansion over already-indexed triples.
    let mut seed_entities = HashSet::<String>::new();
    let mut insert_seed_entity = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.chars().count() < 2 {
            return;
        }
        let norm = trimmed.to_lowercase();
        if CJK_STOP_NGRAMS.contains(&norm.as_str()) || ASCII_STOP_WORDS.contains(&norm.as_str()) {
            return;
        }
        if classify_key(trimmed, 1, 1) == KeyQuality::Specific {
            seed_entities.insert(norm);
        }
    };

    for anchor in active_anchors {
        insert_seed_entity(anchor);
    }
    for entry_key in &pool.strong_entry_keys {
        if let Some(hdr) = header_by_key.get(entry_key) {
            let subject_label = hdr
                .comment
                .split("ACU_SKILL_META_START")
                .next()
                .unwrap_or(&hdr.comment);
            insert_seed_entity(subject_label);
            for raw_key in &hdr.keys {
                for key in split_compound_world_key(raw_key) {
                    if !key.starts_with('/') {
                        insert_seed_entity(key);
                    }
                }
            }
        }
        if let Some(rec) = fg_entries.get(entry_key) {
            let book_lower = entry_key.0.trim().to_lowercase();
            for hint in &rec.disambiguation_hints {
                let lower = hint.trim().to_lowercase();
                if book_lower.is_empty() || (lower != book_lower && !book_lower.contains(&lower)) {
                    insert_seed_entity(hint);
                }
            }
        }
    }

    for triple in compiled_triples {
        if let Some(&unit_idx) = raw_units_by_id.get(triple.unit_id.as_str())
            && pool.strong_coarse_indices.contains(&unit_idx)
        {
            insert_seed_entity(&triple.subject);
            insert_seed_entity(&triple.object);
        }
    }

    let mut seed_matched_triple_indices = Vec::<usize>::new();
    let mut triple_expansion_scores = HashMap::<usize, f32>::new();
    let match_entity = |raw: &str| -> f32 {
        let trimmed = raw.trim();
        if trimmed.chars().count() < 2 {
            return 0.0;
        }
        let norm = trimmed.to_lowercase();
        if CJK_STOP_NGRAMS.contains(&norm.as_str()) || ASCII_STOP_WORDS.contains(&norm.as_str()) {
            return 0.0;
        }
        if query_signals.user_lower.contains(&norm)
            && classify_key(trimmed, 1, 1) == KeyQuality::Specific
        {
            2.0
        } else if seed_entities.contains(&norm) {
            1.0
        } else {
            0.0
        }
    };

    for (triple_idx, triple) in compiled_triples.iter().enumerate() {
        let Some(&unit_idx) = raw_units_by_id.get(triple.unit_id.as_str()) else {
            continue;
        };
        let hit_weight = match_entity(&triple.subject).max(match_entity(&triple.object));
        if hit_weight <= 0.0 {
            continue;
        }
        seed_matched_triple_indices.push(triple_idx);
        if !pool.seen_coarse.contains(&unit_idx) {
            let w = if triple.weight.is_finite() && triple.weight > 0.0 {
                triple.weight
            } else {
                0.8
            };
            let priority = hit_weight * w;
            triple_expansion_scores
                .entry(unit_idx)
                .and_modify(|s| *s = s.max(priority))
                .or_insert(priority);
        }
    }

    let mut ranked_expansions: Vec<(usize, f32)> = triple_expansion_scores.into_iter().collect();
    ranked_expansions.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| raw_fg_units[a.0].unit_id.cmp(&raw_fg_units[b.0].unit_id))
    });
    let mut triple_added = 0usize;
    for (unit_idx, _) in ranked_expansions {
        if triple_added >= COARSE_MAX_TRIPLE_EXPANSION_UNITS {
            break;
        }
        if pool.try_add(unit_idx, false) {
            triple_added += 1;
        }
    }

    let coarse_units: Vec<CompiledUnit> = pool
        .selected_indices
        .into_iter()
        .map(|idx| raw_fg_units[idx].clone())
        .collect();
    (coarse_units, seed_matched_triple_indices)
}

/// Hydrates missing siblings for entries selected in `plan` (mechanics closure, character `core`,
/// detail-question compressed siblings, and same-book sensory charter) strictly via indexed
/// key queries when a charter entry was not yet hydrated.
pub(super) async fn hydrate_selected_entry_siblings_on_demand(
    service: &WorldCompilerService,
    plan: &ReconstructionPlan,
    state: &mut IndexedRetrievalState,
    query_signals: &QuerySignals,
) -> Result<(), ApplicationError> {
    if !state.use_coarse_prefilter {
        return Ok(());
    }

    let mut referenced_entries = HashSet::<EntryKey>::new();
    let mut character_referenced_entries = HashSet::<EntryKey>::new();
    for uid in &plan.selected_characters {
        if let Some(cand) = state.candidates_by_id.get(uid) {
            let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
            referenced_entries.insert(entry_key.clone());
            character_referenced_entries.insert(entry_key);
        }
    }
    for uid in plan
        .selected_world_facts
        .iter()
        .chain(plan.selected_skills.iter())
        .chain(plan.selected_references.iter())
        .chain(plan.need_verbatim_spans.iter())
    {
        if let Some(cand) = state.candidates_by_id.get(uid) {
            let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
            referenced_entries.insert(entry_key.clone());
            if cand.unit.unit_kind == UnitKind::EntityFacet
                && cand.unit.facet != "core"
                && is_character_unit(cand)
            {
                character_referenced_entries.insert(entry_key);
            }
        }
    }

    let detail_question = is_verbatim_detail_question(&query_signals.user_lower);
    for entry_key in referenced_entries {
        let Some(indices) = state.raw_units_by_entry.get(&entry_key) else {
            continue;
        };
        let Some(entry_rec) = state.fg_entries.get(&entry_key) else {
            continue;
        };
        let header = state.header_by_key.get(&entry_key);
        let source_mandatory = state.mandatory_active_entries.contains(&entry_key);
        let source_contract_referenced = state.contract_referenced_entries.contains(&entry_key);
        let entry_total_tokens = state
            .entry_total_tokens_by_key
            .get(&entry_key)
            .copied()
            .unwrap_or(0);
        let needs_character_core = character_referenced_entries.contains(&entry_key);
        let mut added_any = false;

        for &idx in indices {
            let unit = &state.raw_fg_units[idx];
            if state.candidates_by_id.contains_key(&unit.unit_id) {
                continue;
            }
            let should_hydrate = is_gameplay_mechanics_unit(unit)
                || (needs_character_core
                    && unit.unit_kind == UnitKind::EntityFacet
                    && unit.facet == "core")
                || (detail_question
                    && unit.unit_kind != UnitKind::SkillDirective
                    && is_compressed_unit(unit));
            if !should_hydrate {
                continue;
            }

            let has_anchor_overlap =
                compute_unit_anchor_overlap(unit, entry_rec, header, &state.anchor_lowers);
            let source_positive_selective_passed =
                state.selective_passed_entries.contains(&entry_key)
                    && header.is_some_and(|h| {
                        matches!(
                            h.selective_logic,
                            SelectiveLogic::AndAny | SelectiveLogic::AndAll
                        )
                    });
            let source_is_global_scope =
                state.book_scope_by_name.get(&unit.book_name) == Some(&WorldBookScope::Global);
            let resolved_vec_hit = resolve_unit_vector_hit(
                unit,
                &state.unit_vector_hits,
                &state.vector_hits,
                None,
                state.unit_ids_by_entry.get(&entry_key),
            );
            let effective_min_score = resolved_vec_hit.map_or(VECTOR_RECALL_MIN_SCORE, |h| {
                VECTOR_RECALL_MIN_SCORE.min(h.score.max(0.10))
            });
            let eval = evaluate_unit_candidate(
                unit,
                entry_rec,
                header,
                source_mandatory,
                source_contract_referenced,
                source_positive_selective_passed,
                source_is_global_scope,
                entry_total_tokens_for_units(
                    header.map_or(0, |h| h.token_count),
                    entry_total_tokens,
                    unit.token_count,
                ),
                has_anchor_overlap,
                &state.entry_specific_keys,
                &state.entry_ambiguous_keys,
                &state.fts_scores,
                state.exact_key_ranks.get(&entry_key).copied(),
                state.fts_unit_ranks.get(&unit.unit_id).copied(),
                resolved_vec_hit,
                effective_min_score,
                query_signals,
                &state.active_term_idf,
                &state.focused_sensory_books,
                &state.broadly_focused_sensory_books,
            );
            state.candidates_by_id.insert(unit.unit_id.clone(), eval);
            state
                .unit_ids_by_entry
                .entry(entry_key.clone())
                .or_default()
                .push(unit.unit_id.clone());
            added_any = true;
        }

        if added_any && let Some(sibling_ids) = state.unit_ids_by_entry.get_mut(&entry_key) {
            let cands = &state.candidates_by_id;
            sibling_ids.sort_by(|a, b| {
                let a_start = cands.get(a).map_or(usize::MAX, |c| c.unit.byte_start);
                let b_start = cands.get(b).map_or(usize::MAX, |c| c.unit.byte_start);
                a_start.cmp(&b_start).then_with(|| a.cmp(b))
            });
        }
    }

    // Same-book sensory charter hydration (on-demand via indexed key query if not yet hydrated).
    let mut sensory_books = Vec::<String>::new();
    let mut seen_sensory_books = HashSet::<String>::new();
    for uid in plan
        .selected_skills
        .iter()
        .chain(plan.need_verbatim_spans.iter())
        .chain(plan.selected_world_facts.iter())
        .chain(plan.selected_characters.iter())
        .chain(plan.selected_references.iter())
    {
        if let Some(cand) = state.candidates_by_id.get(uid)
            && cand.is_sensory_skill()
            && is_candidate_admissible(cand, &state.focused_sensory_books).is_ok()
            && seen_sensory_books.insert(cand.unit.book_name.clone())
        {
            sensory_books.push(cand.unit.book_name.clone());
        }
    }

    for book_name in sensory_books {
        let mut charter_entry_key = state
            .raw_units_by_entry
            .iter()
            .filter(|(entry_key, indices)| {
                entry_key.0 == book_name
                    && state
                        .header_by_key
                        .get(*entry_key)
                        .is_some_and(|h| h.constant)
                    && state.fg_entries.contains_key(*entry_key)
                    && indices
                        .iter()
                        .any(|&idx| is_sensory_skill_unit(&state.raw_fg_units[idx]))
            })
            .map(|(entry_key, _)| entry_key.clone())
            .min_by_key(|(_, uid)| *uid);

        // If the winning book's constant sensory charter was not hydrated yet, look up its
        // constant candidate headers and fetch strictly those entries via indexed key queries.
        if charter_entry_key.is_none() {
            let mut unhydrated_constants: Vec<EntryKey> = state
                .live_headers
                .iter()
                .filter(|h| {
                    h.book_name == book_name
                        && h.constant
                        && !state
                            .ineligible_entries
                            .contains(&(h.book_name.clone(), h.uid))
                        && !state.fg_entries.contains_key(&(h.book_name.clone(), h.uid))
                })
                .map(|h| (h.book_name.clone(), h.uid))
                .collect();
            unhydrated_constants.sort_by_key(|(_, uid)| *uid);
            unhydrated_constants.truncate(8);

            if !unhydrated_constants.is_empty() {
                let fetched_entries = service
                    .world_compiler_repository()
                    .list_compiled_entries_for_keys(&unhydrated_constants)
                    .await?;
                let fetched_units = service
                    .world_compiler_repository()
                    .list_compiled_units_for_entries(&unhydrated_constants)
                    .await?;
                for rec in fetched_entries {
                    let k = (rec.book_name.clone(), rec.uid);
                    if rec.audience == EntryAudience::Foreground
                        && rec.role_kind != EntrySemanticRole::AssetComponent
                        && rec.guarded_external_predicate.is_none()
                    {
                        state.fg_entries.insert(k, rec);
                    }
                }
                state
                    .exclusivity_index
                    .ingest_units(&fetched_units, &state.header_by_key);
                for unit in fetched_units {
                    let k = (unit.book_name.clone(), unit.uid);
                    if state.fg_entries.contains_key(&k) {
                        *state
                            .entry_total_tokens_by_key
                            .entry(k.clone())
                            .or_insert(0) += unit.token_count;
                        let idx = state.raw_fg_units.len();
                        state.raw_fg_units.push(unit);
                        state.raw_units_by_entry.entry(k).or_default().push(idx);
                    }
                }
                propagate_entry_dynamic_ejs_flags(&mut state.fg_entries, &mut state.raw_fg_units);
                for key in &unhydrated_constants {
                    if let Some(indices) = state.raw_units_by_entry.get_mut(key) {
                        let units_ref = &state.raw_fg_units;
                        indices.sort_by(|&a, &b| {
                            units_ref[a]
                                .byte_start
                                .cmp(&units_ref[b].byte_start)
                                .then_with(|| units_ref[a].unit_id.cmp(&units_ref[b].unit_id))
                        });
                    }
                }
                charter_entry_key = state
                    .raw_units_by_entry
                    .iter()
                    .filter(|(entry_key, indices)| {
                        entry_key.0 == book_name
                            && state
                                .header_by_key
                                .get(*entry_key)
                                .is_some_and(|h| h.constant)
                            && state.fg_entries.contains_key(*entry_key)
                            && indices
                                .iter()
                                .any(|&idx| is_sensory_skill_unit(&state.raw_fg_units[idx]))
                    })
                    .map(|(entry_key, _)| entry_key.clone())
                    .min_by_key(|(_, uid)| *uid);
            }
        }

        let Some(charter_entry_key) = charter_entry_key else {
            continue;
        };
        let Some(indices) = state.raw_units_by_entry.get(&charter_entry_key) else {
            continue;
        };
        let Some(entry_rec) = state.fg_entries.get(&charter_entry_key) else {
            continue;
        };
        let header = state.header_by_key.get(&charter_entry_key);
        let source_mandatory = state.mandatory_active_entries.contains(&charter_entry_key);
        let source_contract_referenced = state
            .contract_referenced_entries
            .contains(&charter_entry_key);
        let entry_total_tokens = state
            .entry_total_tokens_by_key
            .get(&charter_entry_key)
            .copied()
            .unwrap_or(0);

        let mut added_any = false;
        for idx in indices
            .iter()
            .copied()
            .filter(|&idx| is_sensory_skill_unit(&state.raw_fg_units[idx]))
            .take(2)
        {
            let unit = &state.raw_fg_units[idx];
            if state.candidates_by_id.contains_key(&unit.unit_id) {
                continue;
            }
            let has_anchor_overlap =
                compute_unit_anchor_overlap(unit, entry_rec, header, &state.anchor_lowers);
            let source_positive_selective_passed =
                state.selective_passed_entries.contains(&charter_entry_key)
                    && header.is_some_and(|h| {
                        matches!(
                            h.selective_logic,
                            SelectiveLogic::AndAny | SelectiveLogic::AndAll
                        )
                    });
            let source_is_global_scope =
                state.book_scope_by_name.get(&unit.book_name) == Some(&WorldBookScope::Global);
            let resolved_vec_hit = resolve_unit_vector_hit(
                unit,
                &state.unit_vector_hits,
                &state.vector_hits,
                None,
                state.unit_ids_by_entry.get(&charter_entry_key),
            );
            let effective_min_score = resolved_vec_hit.map_or(VECTOR_RECALL_MIN_SCORE, |h| {
                VECTOR_RECALL_MIN_SCORE.min(h.score.max(0.10))
            });
            let eval = evaluate_unit_candidate(
                unit,
                entry_rec,
                header,
                source_mandatory,
                source_contract_referenced,
                source_positive_selective_passed,
                source_is_global_scope,
                entry_total_tokens_for_units(
                    header.map_or(0, |h| h.token_count),
                    entry_total_tokens,
                    unit.token_count,
                ),
                has_anchor_overlap,
                &state.entry_specific_keys,
                &state.entry_ambiguous_keys,
                &state.fts_scores,
                state.exact_key_ranks.get(&charter_entry_key).copied(),
                state.fts_unit_ranks.get(&unit.unit_id).copied(),
                resolved_vec_hit,
                effective_min_score,
                query_signals,
                &state.active_term_idf,
                &state.focused_sensory_books,
                &state.broadly_focused_sensory_books,
            );
            state.candidates_by_id.insert(unit.unit_id.clone(), eval);
            state
                .unit_ids_by_entry
                .entry(charter_entry_key.clone())
                .or_default()
                .push(unit.unit_id.clone());
            added_any = true;
        }

        if added_any && let Some(sibling_ids) = state.unit_ids_by_entry.get_mut(&charter_entry_key)
        {
            let cands = &state.candidates_by_id;
            sibling_ids.sort_by(|a, b| {
                let a_start = cands.get(a).map_or(usize::MAX, |c| c.unit.byte_start);
                let b_start = cands.get(b).map_or(usize::MAX, |c| c.unit.byte_start);
                a_start.cmp(&b_start).then_with(|| a.cmp(b))
            });
        }
    }

    Ok(())
}

fn is_discriminating_non_mundane_term(
    term_lower: &str,
    book_lower: &str,
    term_idf: &ActiveCorpusTermIdf,
    forbid_internal_cjk_function_chars: bool,
) -> bool {
    let trimmed = term_lower.trim();
    if trimmed.chars().count() < 2
        || is_everyday_mundane_term(trimmed)
        || CJK_STOP_NGRAMS.contains(&trimmed)
        || ASCII_STOP_WORDS.contains(&trimmed)
        || GENERIC_BOOK_STRUCTURAL_TERMS.contains(&trimmed)
        || SYNTHETIC_FACET_INTENT_LABELS
            .iter()
            .any(|label| label.eq_ignore_ascii_case(trimmed))
    {
        return false;
    }
    if !book_lower.is_empty() && (trimmed == book_lower || book_lower.contains(trimmed)) {
        return false;
    }
    if term_idf.weight(trimmed) < 0.35 {
        return false;
    }
    if contains_cjk(trimmed) {
        if forbid_internal_cjk_function_chars {
            !trimmed.chars().any(is_cjk_hard_function_char)
        } else {
            !trimmed
                .chars()
                .next()
                .is_some_and(is_cjk_hard_function_char)
                && !trimmed
                    .chars()
                    .next_back()
                    .is_some_and(is_cjk_hard_function_char)
        }
    } else {
        trimmed
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .count()
            >= 3
    }
}

fn is_rich_specific_term(term_lower: &str, term_idf: &ActiveCorpusTermIdf) -> bool {
    if term_idf.weight(term_lower) < 0.55 {
        return false;
    }
    if contains_cjk(term_lower) {
        term_lower.chars().filter(|&c| is_cjk_char(c)).count() >= 3
    } else {
        term_lower
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .count()
            >= 6
    }
}

fn score_unit_semantic_overlap(
    unit: &CompiledUnit,
    entry: &CompiledEntryRecord,
    signals: &QuerySignals,
    term_idf: &ActiveCorpusTermIdf,
    focused_sensory_books: &HashSet<String>,
    allow_entry_disambiguation_hints: bool,
) -> (f32, usize, bool) {
    let mut score = 0.0_f32;
    let mut hint_hits = 0usize;
    let book_focused_sensory = focused_sensory_books.contains(&unit.book_name);
    let allow_history_bonus = match signals.turn_mode {
        TurnContinuityMode::TopicPivot => false,
        TurnContinuityMode::Normal => book_focused_sensory || !is_sensory_skill_unit(unit),
        TurnContinuityMode::Continuation => book_focused_sensory || !is_sensory_skill_unit(unit),
    };
    let allow_history_strong_signal = signals.turn_mode == TurnContinuityMode::Continuation;

    let book_lower = unit.book_name.trim().to_lowercase();
    let mut direct_specific_intent_hit = false;
    let mut specific_title_or_intent_terms = HashSet::<String>::new();
    let mut specific_all_terms = HashSet::<String>::new();

    let collect_specific_terms = |terms: &HashSet<String>,
                                  is_title_or_intent: bool,
                                  title_or_intent_out: &mut HashSet<String>,
                                  all_out: &mut HashSet<String>| {
        for term in terms {
            let matched_active = signals.user_terms.contains(term)
                || signals.anchor_terms.contains(term)
                || (allow_history_strong_signal && signals.history_terms.contains(term));
            if matched_active
                && is_discriminating_non_mundane_term(term, &book_lower, term_idf, true)
            {
                if is_title_or_intent {
                    title_or_intent_out.insert(term.clone());
                }
                all_out.insert(term.clone());
            }
        }
    };

    let unit_own_lower = if !allow_entry_disambiguation_hints {
        Some(format!("{}\n{}", unit.title, unit.compact_text).to_lowercase())
    } else {
        None
    };
    let mut intent_score = 0.0_f32;
    for intent in &unit.trigger_intents {
        let trimmed = intent.trim();
        if trimmed.chars().count() < 2 {
            continue;
        }
        let lower = trimmed.to_lowercase();
        if let Some(ref own_lower) = unit_own_lower
            && !own_lower.contains(lower.as_str())
        {
            continue;
        }

        let idf_mult = term_idf.weight(&lower);
        if signals.user_lower.contains(&lower) {
            intent_score += 2.2 * idf_mult;
            if is_discriminating_non_mundane_term(&lower, "", term_idf, false) {
                direct_specific_intent_hit = true;
            }
        } else if allow_history_bonus && signals.history_lower.contains(&lower) {
            intent_score += 0.9 * idf_mult;
            if allow_history_strong_signal
                && is_discriminating_non_mundane_term(&lower, "", term_idf, false)
            {
                direct_specific_intent_hit = true;
            }
        } else {
            let intent_terms = extract_meaningful_terms(trimmed);
            collect_specific_terms(
                &intent_terms,
                true,
                &mut specific_title_or_intent_terms,
                &mut specific_all_terms,
            );
            let overlap =
                weighted_term_overlap(&intent_terms, signals, term_idf, allow_history_bonus);
            if overlap > 0.0 {
                intent_score += (overlap * 1.4).min(1.8);
            }
        }
    }
    score += intent_score.min(3.5);

    let mut hint_score = 0.0_f32;
    if allow_entry_disambiguation_hints {
        for hint in &entry.disambiguation_hints {
            let trimmed = hint.trim();
            if trimmed.chars().count() < 2 || classify_key(trimmed, 1, 1) != KeyQuality::Specific {
                continue;
            }
            let lower = trimmed.to_lowercase();
            if !book_lower.is_empty() && (lower == book_lower || book_lower.contains(&lower)) {
                continue;
            }
            let idf_mult = term_idf.weight(&lower);
            if signals.user_lower.contains(&lower) || signals.anchor_terms.contains(&lower) {
                if idf_mult >= 0.25 {
                    hint_hits += 1;
                }
                if is_discriminating_non_mundane_term(&lower, &book_lower, term_idf, false) {
                    specific_all_terms.insert(lower);
                }
                hint_score += 1.25 * idf_mult;
            } else if allow_history_bonus && signals.history_lower.contains(&lower) {
                if idf_mult >= 0.25 {
                    hint_hits += 1;
                }
                if allow_history_strong_signal
                    && is_discriminating_non_mundane_term(&lower, &book_lower, term_idf, false)
                {
                    specific_all_terms.insert(lower);
                }
                hint_score += 0.65 * idf_mult;
            }
        }
    }
    score += hint_score.min(2.5);

    let activation_terms = extract_meaningful_terms(&unit.activation_condition);
    collect_specific_terms(
        &activation_terms,
        true,
        &mut specific_title_or_intent_terms,
        &mut specific_all_terms,
    );
    score += (weighted_term_overlap(&activation_terms, signals, term_idf, allow_history_bonus)
        * 1.25)
        .min(2.2);

    let title_terms = extract_meaningful_terms(&unit.title);
    collect_specific_terms(
        &title_terms,
        true,
        &mut specific_title_or_intent_terms,
        &mut specific_all_terms,
    );
    score += (weighted_term_overlap(&title_terms, signals, term_idf, allow_history_bonus) * 1.45)
        .min(2.4);

    let body_terms = extract_meaningful_terms(&unit.compact_text);
    collect_specific_terms(
        &body_terms,
        false,
        &mut specific_title_or_intent_terms,
        &mut specific_all_terms,
    );
    score += (weighted_term_overlap(&body_terms, signals, term_idf, allow_history_bonus) * 0.95)
        .min(2.2);

    if unit.facet == "core" && !entry.core_card.is_empty() {
        let card_terms = extract_meaningful_terms(&entry.core_card);
        collect_specific_terms(
            &card_terms,
            false,
            &mut specific_title_or_intent_terms,
            &mut specific_all_terms,
        );
        score += (weighted_term_overlap(&card_terms, signals, term_idf, allow_history_bonus)
            * 0.75)
            .min(1.5);
    }

    let has_rich_title_or_intent_term = specific_title_or_intent_terms
        .iter()
        .any(|term| is_rich_specific_term(term, term_idf));
    let has_multi_independent_specific_terms =
        if direct_specific_intent_hit || has_rich_title_or_intent_term {
            false
        } else if specific_all_terms.len() >= 2 {
            let mut sorted_specific: Vec<String> = specific_all_terms.into_iter().collect();
            sorted_specific.sort_by(|a, b| {
                b.chars()
                    .count()
                    .cmp(&a.chars().count())
                    .then_with(|| b.len().cmp(&a.len()))
                    .then_with(|| a.cmp(b))
            });
            let mut active_haystack_lower = signals.user_lower.clone();
            for anchor in &signals.anchor_terms {
                active_haystack_lower.push(' ');
                active_haystack_lower.push_str(anchor);
            }
            if allow_history_strong_signal && !signals.history_lower.is_empty() {
                active_haystack_lower.push(' ');
                active_haystack_lower.push_str(&signals.history_lower);
            }
            find_non_overlapping_vocab_hits(&active_haystack_lower, &sorted_specific).len() >= 2
        } else {
            false
        };
    let has_strong_specific_lexical_evidence = direct_specific_intent_hit
        || has_rich_title_or_intent_term
        || has_multi_independent_specific_terms;

    (score, hint_hits, has_strong_specific_lexical_evidence)
}

fn weighted_term_overlap(
    target_terms: &HashSet<String>,
    signals: &QuerySignals,
    term_idf: &ActiveCorpusTermIdf,
    allow_history: bool,
) -> f32 {
    if target_terms.is_empty() {
        return 0.0;
    }
    let mut total = 0.0_f32;
    for term in target_terms {
        let len_bonus = if term.chars().count() >= 3 {
            1.35
        } else {
            0.85
        };
        let idf_mult = term_idf.weight(term);
        if signals.user_terms.contains(term) {
            total += 0.65 * len_bonus * idf_mult;
        } else if signals.anchor_terms.contains(term) {
            total += 0.55 * len_bonus * idf_mult;
        } else if allow_history && signals.history_terms.contains(term) {
            total += 0.22 * len_bonus * idf_mult;
        }
    }
    total
}

fn apply_multi_facet_entry_convergence(
    candidates_by_id: &mut HashMap<String, CandidateEval>,
    unit_ids_by_entry: &HashMap<EntryKey, Vec<String>>,
    query_signals: &QuerySignals,
    term_idf: &ActiveCorpusTermIdf,
) {
    let base_discriminating_terms: Vec<&str> = query_signals
        .user_terms
        .iter()
        .filter(|term| {
            term.chars().count() >= 2
                && term_idf.weight(term) >= 0.35
                && !term.chars().next().is_some_and(is_cjk_hard_function_char)
                && !term
                    .chars()
                    .next_back()
                    .is_some_and(is_cjk_hard_function_char)
        })
        .map(String::as_str)
        .collect();

    if base_discriminating_terms.len() < 2 {
        return;
    }

    for ((book_name, _uid), sibling_ids) in unit_ids_by_entry {
        if sibling_ids.len() < 2 {
            continue;
        }

        let mut any_uncorroborated_quarantined = false;
        let mut all_sensory = true;
        let mut evidenced_ids = Vec::<String>::new();

        for id in sibling_ids {
            let Some(eval) = candidates_by_id.get(id) else {
                continue;
            };
            if eval.is_quarantined_ambiguous() && eval.corroborating_hint_hits == 0 {
                any_uncorroborated_quarantined = true;
                break;
            }
            if !eval.is_sensory_skill() {
                all_sensory = false;
            }
            if eval.has_reason(CandidateReason::LexicalFts) || eval.lexical_evidence >= 0.85 {
                evidenced_ids.push(id.clone());
            }
        }

        if any_uncorroborated_quarantined || all_sensory || evidenced_ids.len() < 2 {
            continue;
        }

        let book_lower = book_name.trim().to_lowercase();
        let entry_terms: Vec<&str> = base_discriminating_terms
            .iter()
            .copied()
            .filter(|term| {
                book_lower.is_empty()
                    || (*term != book_lower.as_str() && !book_lower.contains(*term))
            })
            .collect();

        if entry_terms.len() < 2 {
            continue;
        }

        let mut unit_matched_terms = Vec::<(String, String, HashSet<&str>)>::new();
        let mut union_terms = HashSet::<&str>::new();

        for id in &evidenced_ids {
            let Some(eval) = candidates_by_id.get(id) else {
                continue;
            };
            let mut unit_haystack =
                String::with_capacity(eval.unit.title.len() + eval.unit.compact_text.len() + 32);
            unit_haystack.push_str(&eval.unit.title);
            unit_haystack.push('\n');
            unit_haystack.push_str(&eval.unit.compact_text);
            unit_haystack.push('\n');
            for intent in &eval.unit.trigger_intents {
                unit_haystack.push_str(intent);
                unit_haystack.push(' ');
            }
            let unit_haystack_lower = unit_haystack.to_lowercase();

            let mut matched = HashSet::<&str>::new();
            for &term in &entry_terms {
                let is_hit = if contains_cjk(term) {
                    unit_haystack_lower.contains(term)
                } else {
                    literal_term_matches(term, &unit_haystack_lower)
                };
                if is_hit {
                    matched.insert(term);
                    union_terms.insert(term);
                }
            }
            if !matched.is_empty() {
                unit_matched_terms.push((id.clone(), eval.unit.facet.clone(), matched));
            }
        }

        if union_terms.len() < 2 || unit_matched_terms.len() < 2 {
            continue;
        }

        unit_matched_terms.sort_by(|a, b| b.2.len().cmp(&a.2.len()).then_with(|| a.0.cmp(&b.0)));

        let mut covered_terms = HashSet::<&str>::new();
        let mut contributing_ids = Vec::<String>::new();
        let mut contributing_facets = HashSet::<String>::new();
        for (id, facet, matched) in unit_matched_terms {
            if matched.iter().any(|term| !covered_terms.contains(term)) {
                covered_terms.extend(matched);
                contributing_ids.push(id);
                contributing_facets.insert(facet);
            }
        }

        let independent_contributors = contributing_ids.len();
        if independent_contributors < 2 {
            continue;
        }

        let facet_mult = if contributing_facets.len() >= 2 {
            1.0_f32
        } else {
            0.85_f32
        };
        let convergence_bonus = ((((independent_contributors - 1) as f32) * 0.90).min(2.5)
            + ((union_terms.len().saturating_sub(2) as f32) * 0.16).min(0.9))
            * facet_mult;

        let mut boosted_ids = HashSet::<String>::with_capacity(contributing_ids.len() + 1);
        let mut max_evidenced_score = 0.0_f32;
        for id in &contributing_ids {
            if let Some(eval) = candidates_by_id.get_mut(id) {
                eval.score += convergence_bonus;
                eval.multi_facet_converged = true;
                max_evidenced_score = max_evidenced_score.max(eval.score);
                boosted_ids.insert(id.clone());
            }
        }

        let core_id = sibling_ids
            .iter()
            .find(|id| {
                candidates_by_id
                    .get(*id)
                    .is_some_and(|eval| eval.unit.facet == "core")
            })
            .or_else(|| sibling_ids.first())
            .cloned();

        if let Some(core_id) = core_id
            && let Some(eval) = candidates_by_id.get_mut(&core_id)
        {
            if !boosted_ids.contains(&core_id) {
                eval.score += convergence_bonus * 0.92;
            }
            eval.score = eval.score.max(max_evidenced_score * 0.85);
            eval.multi_facet_converged = true;
        }
    }
}

fn build_ppr_graph(
    triples: &[CompiledTriple],
    units: &[CompiledUnit],
    entries: &HashMap<EntryKey, CompiledEntryRecord>,
    header_by_key: &HashMap<EntryKey, WorldEntryHeader>,
) -> (Vec<PprEdge>, HashSet<String>) {
    let mut edges = Vec::<PprEdge>::with_capacity(triples.len() * 3 + units.len() * 2);
    let mut entities = HashSet::<String>::new();

    let mut register_entity = |raw: &str| -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let norm = trimmed.to_lowercase();
        if trimmed.chars().count() >= 2 && classify_key(trimmed, 1, 1) == KeyQuality::Specific {
            entities.insert(norm.clone());
        }
        Some(format!("e:{norm}"))
    };

    for triple in triples {
        let Some(subj_node) = register_entity(&triple.subject) else {
            continue;
        };
        let Some(obj_node) = register_entity(&triple.object) else {
            continue;
        };
        let unit_node = format!("u:{}", triple.unit_id);
        let w = if triple.weight.is_finite() && triple.weight > 0.0 {
            triple.weight
        } else {
            0.8
        };

        edges.push(PprEdge {
            src: subj_node.clone(),
            dst: obj_node.clone(),
            weight: w,
        });
        edges.push(PprEdge {
            src: subj_node.clone(),
            dst: unit_node.clone(),
            weight: w * 0.9,
        });
        edges.push(PprEdge {
            src: obj_node,
            dst: unit_node.clone(),
            weight: w * 0.85,
        });
        edges.push(PprEdge {
            src: unit_node,
            dst: subj_node,
            weight: 0.7,
        });
    }

    for unit in units {
        let unit_node = format!("u:{}", unit.unit_id);
        let entry_key = (unit.book_name.clone(), unit.uid);

        if let Some(header) = header_by_key.get(&entry_key) {
            let subject_label = header
                .comment
                .split("ACU_SKILL_META_START")
                .next()
                .unwrap_or(&header.comment)
                .trim();
            if let Some(subj_node) = register_entity(subject_label) {
                edges.push(PprEdge {
                    src: subj_node.clone(),
                    dst: unit_node.clone(),
                    weight: 0.75,
                });
                edges.push(PprEdge {
                    src: unit_node.clone(),
                    dst: subj_node,
                    weight: 0.65,
                });
            }
        }

        for intent in &unit.trigger_intents {
            let trimmed = intent.trim();
            if trimmed.chars().count() >= 2
                && !SYNTHETIC_FACET_INTENT_LABELS
                    .iter()
                    .any(|label| label.eq_ignore_ascii_case(trimmed))
                && let Some(intent_node) = register_entity(trimmed)
            {
                edges.push(PprEdge {
                    src: intent_node,
                    dst: unit_node.clone(),
                    weight: 0.85,
                });
            }
        }

        if let Some(rec) = entries.get(&entry_key) {
            let book_lower = unit.book_name.trim().to_lowercase();
            for hint in &rec.disambiguation_hints {
                let trimmed = hint.trim();
                let lower = trimmed.to_lowercase();
                if !book_lower.is_empty() && (lower == book_lower || book_lower.contains(&lower)) {
                    continue;
                }
                if trimmed.chars().count() >= 2
                    && let Some(hint_node) = register_entity(trimmed)
                {
                    edges.push(PprEdge {
                        src: hint_node,
                        dst: unit_node.clone(),
                        weight: 0.75,
                    });
                }
            }
        }
    }

    (edges, entities)
}

fn build_ppr_seeds(
    candidates: &HashMap<String, CandidateEval>,
    graph_entities: &HashSet<String>,
    active_anchors: &[String],
    signals: &QuerySignals,
    shadowed_ppr_entities: &HashSet<String>,
) -> Vec<(String, f32)> {
    let mut seeds = Vec::<(String, f32)>::new();

    for anchor in active_anchors {
        let trimmed = anchor.trim();
        if !trimmed.is_empty() {
            seeds.push((format!("e:{}", trimmed.to_lowercase()), 1.0));
        }
    }

    for entity in graph_entities {
        if CJK_STOP_NGRAMS.contains(&entity.as_str())
            || ASCII_STOP_WORDS.contains(&entity.as_str())
            || shadowed_ppr_entities.contains(entity.as_str())
        {
            continue;
        }
        if signals.user_lower.contains(entity.as_str()) {
            seeds.push((format!("e:{entity}"), 0.95));
        } else if signals.turn_mode != TurnContinuityMode::TopicPivot
            && signals.history_lower.contains(entity.as_str())
        {
            let hist_w = if signals.turn_mode == TurnContinuityMode::Continuation {
                0.65
            } else {
                0.45
            };
            seeds.push((format!("e:{entity}"), hist_w));
        }
    }

    let mut ranked_units: Vec<(&str, f32)> = candidates
        .values()
        .filter_map(|eval| {
            let seed_w = if eval.has_reason(CandidateReason::ExactKey) {
                1.0
            } else if eval.is_quarantined_ambiguous() {
                if eval.corroborating_hint_hits >= 1 {
                    (0.5 + (eval.corroborating_hint_hits as f32 * 0.15)).min(0.9)
                } else {
                    0.0
                }
            } else if eval.source_contract_referenced
                && !eval.is_sensory_skill()
                && passes_global_non_contract_skill_gate(eval)
            {
                0.9
            } else if eval.lexical_evidence >= 0.8 {
                (eval.lexical_evidence * 0.45).min(0.95)
            } else {
                0.0
            };
            (seed_w > 0.0).then_some((eval.unit.unit_id.as_str(), seed_w))
        })
        .collect();

    ranked_units.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    for (unit_id, w) in ranked_units.into_iter().take(12) {
        seeds.push((format!("u:{unit_id}"), w));
    }

    seeds
}

fn is_expansion_slot_high_relevance(
    eval: &CandidateEval,
    focused_sensory_books: &HashSet<String>,
) -> bool {
    if eval.is_quarantined_ambiguous() {
        return false;
    }
    if !passes_global_non_contract_skill_gate(eval) {
        return false;
    }
    if eval.is_sensory_skill() && !focused_sensory_books.contains(&eval.unit.book_name) {
        return false;
    }
    eval.source_mandatory_active
        || eval.source_contract_referenced
        || eval.has_reason(CandidateReason::ExactKey)
        || (eval.lexical_evidence >= 0.9 && eval.has_strong_specific_lexical_evidence)
        || eval.ppr_score >= 0.03
}

fn assemble_candidate_slate(
    candidates: &HashMap<String, CandidateEval>,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    focused_sensory_books: &HashSet<String>,
    budget: usize,
) -> Vec<CandidateEval> {
    let limits = AdaptiveSlateLimits::for_budget(budget);
    let full_entry_token_allowance = (budget / 2).max(1600);
    let cmp_eval = |a: &CandidateEval, b: &CandidateEval| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.unit.byte_start.cmp(&b.unit.byte_start))
            .then_with(|| a.unit.unit_id.cmp(&b.unit.unit_id))
    };

    let mut pinned_turn_contracts = Vec::<CandidateEval>::new();
    let mut mechanics_by_entry = HashMap::<EntryKey, Vec<CandidateEval>>::new();
    let mut other_core_skills_by_entry = HashMap::<EntryKey, Vec<CandidateEval>>::new();
    let mut sensory_by_entry = HashMap::<EntryKey, Vec<CandidateEval>>::new();
    let mut non_skills_by_entry = HashMap::<EntryKey, Vec<CandidateEval>>::new();

    for eval in candidates.values() {
        let entry_key = (eval.unit.book_name.clone(), eval.unit.uid);
        if is_pinned_turn_contract(
            &eval.unit,
            eval.source_constant,
            eval.entry_total_tokens,
            book_scope_by_name,
        ) {
            pinned_turn_contracts.push(eval.clone());
        } else if is_gameplay_mechanics_unit(&eval.unit) {
            if !passes_global_non_contract_skill_gate(eval) {
                continue;
            }
            if !eval.source_constant
                && eval.score <= 0.0
                && !eval.source_mandatory_active
                && !eval.source_contract_referenced
            {
                continue;
            }
            mechanics_by_entry
                .entry(entry_key)
                .or_default()
                .push(eval.clone());
        } else if eval.is_sensory_skill() {
            if eval.score > 0.0 || eval.source_mandatory_active {
                sensory_by_entry
                    .entry(entry_key)
                    .or_default()
                    .push(eval.clone());
            }
        } else if eval.unit.unit_kind == UnitKind::SkillDirective {
            if !passes_global_non_contract_skill_gate(eval) {
                continue;
            }
            if (eval.is_core_book_skill() && eval.source_constant)
                || eval.score > 0.0
                || eval.source_mandatory_active
                || eval.source_contract_referenced
            {
                other_core_skills_by_entry
                    .entry(entry_key)
                    .or_default()
                    .push(eval.clone());
            }
        } else if eval.score > 0.0
            || eval.source_mandatory_active
            || eval.source_contract_referenced
        {
            if is_large_constant_non_contract(eval) && !has_turn_relevance_evidence(eval) {
                continue;
            }
            non_skills_by_entry
                .entry(entry_key)
                .or_default()
                .push(eval.clone());
        }
    }

    pinned_turn_contracts.sort_by(|a, b| {
        book_scope_priority(&a.unit.book_name, book_scope_by_name)
            .cmp(&book_scope_priority(&b.unit.book_name, book_scope_by_name))
            .then_with(|| a.unit.book_name.cmp(&b.unit.book_name))
            .then_with(|| a.unit.uid.cmp(&b.unit.uid))
            .then_with(|| a.unit.byte_start.cmp(&b.unit.byte_start))
            .then_with(|| a.unit.unit_id.cmp(&b.unit.unit_id))
    });

    let mut reserved_turn_contracts = pinned_turn_contracts;
    let mut all_mechanics_reps = Vec::<CandidateEval>::new();
    let mut overflow_core_skills = Vec::<CandidateEval>::new();

    if reserved_turn_contracts.len() > limits.turn_contract_reserved {
        let extras = reserved_turn_contracts.split_off(limits.turn_contract_reserved);
        overflow_core_skills.extend(extras);
    }

    for (_, mut units) in mechanics_by_entry {
        units.sort_by(cmp_eval);
        let mut iter = units.into_iter();
        if let Some(rep) = iter.next() {
            all_mechanics_reps.push(rep);
        }
        if let Some(second) = iter.next() {
            overflow_core_skills.push(second);
        }
    }
    all_mechanics_reps.sort_by(cmp_eval);
    let mechanics_limit = limits
        .core_skill_slots
        .saturating_sub(reserved_turn_contracts.len())
        .min(limits.mechanics_reserved);
    let base_mechanics_limit = BASE_MECHANICS_RESERVED.min(mechanics_limit);
    let mut reserved_mechanics = Vec::with_capacity(mechanics_limit);
    for eval in all_mechanics_reps {
        if reserved_mechanics.len() < mechanics_limit
            && (reserved_mechanics.len() < base_mechanics_limit
                || is_expansion_slot_high_relevance(&eval, focused_sensory_books))
        {
            reserved_mechanics.push(eval);
        } else {
            overflow_core_skills.push(eval);
        }
    }

    for (_, mut units) in other_core_skills_by_entry {
        units.sort_by(cmp_eval);
        let cap = if units
            .first()
            .is_some_and(CandidateEval::is_quarantined_ambiguous)
        {
            1
        } else {
            2
        };
        overflow_core_skills.extend(units.into_iter().take(cap));
    }
    overflow_core_skills.sort_by(cmp_eval);

    let mut core_skills = reserved_turn_contracts;
    core_skills.extend(reserved_mechanics);
    for eval in overflow_core_skills {
        if core_skills.len() >= limits.core_skill_slots {
            break;
        }
        let is_local_compact_style = !eval.source_is_global_scope
            && eval.source_constant
            && is_style_rule_unit(&eval.unit)
            && eval.unit.token_count <= GLOBAL_COMPACT_TURN_CONTRACT_MAX_TOKENS;
        if core_skills.len() < BASE_CORE_SKILL_SLOTS
            || is_pinned_turn_contract(
                &eval.unit,
                eval.source_constant,
                eval.entry_total_tokens,
                book_scope_by_name,
            )
            || is_local_compact_style
            || is_expansion_slot_high_relevance(&eval, focused_sensory_books)
        {
            core_skills.push(eval);
        }
    }

    let mut sensory_pool = Vec::<CandidateEval>::new();
    let any_focused_sensory = !focused_sensory_books.is_empty();
    for (_, mut units) in sensory_by_entry {
        if any_focused_sensory
            && units
                .first()
                .is_some_and(|u| !focused_sensory_books.contains(&u.unit.book_name))
        {
            continue;
        }
        units.sort_by(cmp_eval);
        let cap = if units
            .first()
            .is_some_and(CandidateEval::is_quarantined_ambiguous)
        {
            1
        } else {
            2
        };
        sensory_pool.extend(units.into_iter().take(cap));
    }
    sensory_pool.sort_by(cmp_eval);

    let sensory_skills = if !any_focused_sensory {
        sensory_pool.truncate(limits.sensory_ordinary_slots);
        sensory_pool
    } else {
        let top_sensory_book = sensory_pool.first().map(|c| c.unit.book_name.clone());
        let top_book_charter = top_sensory_book.as_ref().and_then(|top_book| {
            candidates
                .values()
                .filter(|c| {
                    &c.unit.book_name == top_book
                        && c.source_constant
                        && c.is_sensory_skill()
                        && !c.is_quarantined_ambiguous()
                })
                .min_by(|a, b| {
                    a.unit
                        .uid
                        .cmp(&b.unit.uid)
                        .then_with(|| a.unit.byte_start.cmp(&b.unit.byte_start))
                        .then_with(|| a.unit.unit_id.cmp(&b.unit.unit_id))
                })
                .cloned()
        });
        let charter_id = top_book_charter.as_ref().map(|c| c.unit.unit_id.as_str());

        let max_sensory_slots = limits.sensory_focused_slots;
        let top_book_max = (max_sensory_slots * 2 / 3).max(4);
        let other_book_max = (max_sensory_slots / 3).max(2);

        let mut selected = Vec::<CandidateEval>::with_capacity(max_sensory_slots);
        let mut per_book_counts = HashMap::<String, usize>::new();
        let mut charter_picked = false;

        for cand in sensory_pool {
            let is_charter = charter_id == Some(cand.unit.unit_id.as_str());
            if selected.len() >= BASE_SENSORY_FOCUSED_SLOTS
                && !is_charter
                && !is_expansion_slot_high_relevance(&cand, focused_sensory_books)
            {
                continue;
            }
            let pending_reserve =
                usize::from(charter_id.is_some() && !charter_picked && !is_charter);
            let total_limit = max_sensory_slots.saturating_sub(pending_reserve);
            if selected.len() >= total_limit && !(is_charter && selected.len() < max_sensory_slots)
            {
                continue;
            }
            let is_top_book = top_sensory_book.as_deref() == Some(cand.unit.book_name.as_str());
            let book_cap = if is_top_book {
                top_book_max.saturating_sub(pending_reserve)
            } else {
                other_book_max
            };
            let count = per_book_counts
                .entry(cand.unit.book_name.clone())
                .or_insert(0);
            if *count >= book_cap {
                continue;
            }
            *count += 1;
            if is_charter {
                charter_picked = true;
            }
            selected.push(cand);
            if selected.len() >= max_sensory_slots {
                break;
            }
        }

        if !charter_picked
            && let Some(charter) = top_book_charter
            && selected.len() < max_sensory_slots
        {
            let count = per_book_counts
                .entry(charter.unit.book_name.clone())
                .or_insert(0);
            if *count < top_book_max {
                *count += 1;
                selected.push(charter);
            }
        }

        selected
    };

    let mut non_skills = Vec::<CandidateEval>::new();
    for (_, mut units) in non_skills_by_entry {
        let is_quarantined = units
            .first()
            .is_some_and(CandidateEval::is_quarantined_ambiguous);
        let is_exact_key = units
            .iter()
            .any(|u| u.has_reason(CandidateReason::ExactKey));
        let is_mandatory = units.iter().any(|u| u.source_mandatory_active);
        let is_contract_referenced = units.iter().any(|u| u.source_contract_referenced);

        if is_quarantined {
            units.sort_by(|a, b| {
                b.score
                    .total_cmp(&a.score)
                    .then_with(|| (b.unit.facet == "core").cmp(&(a.unit.facet == "core")))
                    .then_with(|| a.unit.byte_start.cmp(&b.unit.byte_start))
                    .then_with(|| a.unit.unit_id.cmp(&b.unit.unit_id))
            });
            if let Some(rep) = units.into_iter().next() {
                non_skills.push(rep);
            }
            continue;
        }

        let strong_non_core_intent_hits = units
            .iter()
            .filter(|u| {
                u.unit.unit_kind == UnitKind::EntityFacet
                    && u.unit.facet != "core"
                    && (u.has_reason(CandidateReason::LexicalFts)
                        || u.has_reason(CandidateReason::IntentOverlap))
                    && u.lexical_evidence >= 1.0
            })
            .count();
        let has_core_unit = units.iter().any(|u| u.unit.facet == "core");
        let is_converged = units.iter().any(|u| u.multi_facet_converged);
        let per_entry_cap = if is_exact_key || is_contract_referenced {
            limits.default_exact_key_per_entry
        } else if is_converged && strong_non_core_intent_hits >= 3 && has_core_unit {
            4
        } else if (strong_non_core_intent_hits >= 2 || is_converged) && has_core_unit {
            3
        } else {
            2
        };

        if is_exact_key || is_contract_referenced {
            let entry_total_tokens: usize = units.iter().map(|u| u.unit.token_count).sum();
            let has_strong_query_hit = is_mandatory
                || is_contract_referenced
                || units.iter().any(|u| {
                    !u.matched_current_user_keys.is_empty()
                        || !u.matched_cont_prev_user_keys.is_empty()
                        || u.has_reason(CandidateReason::LexicalFts)
                        || u.lexical_evidence >= 0.85
                });
            // Prevent tearing long core lore/entity entries across arbitrary 4-unit caps when
            // the whole entry comfortably fits inside the turn's budget allowance.
            if is_mandatory
                || (entry_total_tokens <= full_entry_token_allowance && has_strong_query_hit)
            {
                units.sort_by(|a, b| {
                    (b.unit.facet == "core")
                        .cmp(&(a.unit.facet == "core"))
                        .then_with(|| a.unit.byte_start.cmp(&b.unit.byte_start))
                        .then_with(|| a.unit.unit_id.cmp(&b.unit.unit_id))
                });
                non_skills.extend(units);
            } else {
                units.sort_by(cmp_eval);
                let mut picked = Vec::<CandidateEval>::with_capacity(per_entry_cap);
                if let Some(core_pos) = units.iter().position(|u| u.unit.facet == "core") {
                    picked.push(units.remove(core_pos));
                }
                let mut zero_evidence_siblings = 0usize;
                for u in units {
                    if picked.len() >= per_entry_cap {
                        break;
                    }
                    let has_query_evidence = u.has_reason(CandidateReason::LexicalFts)
                        || u.lexical_evidence >= 0.45
                        || u.ppr_score >= 0.015;
                    if has_query_evidence {
                        picked.push(u);
                    } else if zero_evidence_siblings < 1 {
                        zero_evidence_siblings += 1;
                        picked.push(u);
                    }
                }
                non_skills.extend(picked);
            }
        } else if per_entry_cap > 2 {
            units.sort_by(cmp_eval);
            let mut picked = Vec::<CandidateEval>::with_capacity(per_entry_cap);
            if let Some(core_pos) = units.iter().position(|u| u.unit.facet == "core") {
                picked.push(units.remove(core_pos));
            }
            for u in units {
                if picked.len() >= per_entry_cap {
                    break;
                }
                picked.push(u);
            }
            non_skills.extend(picked);
        } else {
            units.sort_by(cmp_eval);
            non_skills.extend(units.into_iter().take(2));
        }
    }
    non_skills.sort_by(cmp_eval);

    // Keep base slots (`1..=26`) ranking intact while gating adaptive expansion slots
    // (`27..=limits.candidate_slate`) strictly to high-relevance, non-quarantined evidence so
    // large budgets never vacuum low-score noise just to fill capacity.
    let skill_count = core_skills.len() + sensory_skills.len();
    let remaining_for_entities = limits.candidate_slate.saturating_sub(skill_count);
    let base_entity_slots = BASE_CANDIDATE_SLATE_CAP.saturating_sub(skill_count);
    let mut kept_non_skills = Vec::with_capacity(non_skills.len().min(remaining_for_entities));
    for eval in non_skills {
        if kept_non_skills.len() >= remaining_for_entities {
            break;
        }
        if kept_non_skills.len() < base_entity_slots
            || is_expansion_slot_high_relevance(&eval, focused_sensory_books)
        {
            kept_non_skills.push(eval);
        }
    }

    let spare_style_slots = limits
        .core_skill_slots
        .saturating_sub(core_skills.len())
        .min(remaining_for_entities.saturating_sub(kept_non_skills.len()));
    let mut slate = Vec::with_capacity(skill_count + kept_non_skills.len());
    slate.extend(kept_non_skills);
    slate.extend(core_skills);
    slate.extend(sensory_skills);
    if spare_style_slots > 0 {
        let presented: HashSet<_> = slate.iter().map(|c| c.unit.unit_id.as_str()).collect();
        let mut extra: Vec<_> = candidates
            .values()
            .filter(|c| {
                can_offer_style_sections(
                    &c.unit,
                    c.source_constant,
                    c.source_is_global_scope,
                    c.entry_total_tokens,
                    full_entry_token_allowance,
                ) && !c.is_quarantined_ambiguous()
                    && !presented.contains(c.unit.unit_id.as_str())
            })
            .collect();
        extra.sort_by(|a, b| cmp_eval(a, b));
        slate.extend(extra.into_iter().take(spare_style_slots).cloned());
    }
    slate.sort_by(cmp_eval);
    slate.truncate(limits.candidate_slate);
    slate
}

#[cfg(test)]
#[path = "retrieval_tests.rs"]
mod retrieval_v7_tests;
