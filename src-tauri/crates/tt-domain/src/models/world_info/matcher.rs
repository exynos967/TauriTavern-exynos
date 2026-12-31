use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};

use regex::{Regex, RegexBuilder};
use sha2::{Digest, Sha256};

use crate::macro_engine::{MAX_EXPANDED_TEXT_BYTES, MacroEngine};
use crate::models::chat_state::TimedWorldInfoState;

use super::{
    MATCH_SOURCE_CHAR_DEPTH_PROMPT, MATCH_SOURCE_CHAR_DESC, MATCH_SOURCE_CHAR_PERSONALITY,
    MATCH_SOURCE_CREATOR_NOTES, MATCH_SOURCE_PERSONA_DESC, MATCH_SOURCE_SCENARIO, SelectiveLogic,
    WorldBookScope, WorldEntry, WorldInfoInsertionStrategy,
};

#[derive(Debug, Clone)]
pub struct GreenLightCandidate {
    pub scope: WorldBookScope,
    pub book_rank: usize,
    pub entry: WorldEntry,
}

#[derive(Debug, Clone)]
pub struct GreenLightConfig {
    pub scan_depth: usize,
    pub case_sensitive: bool,
    pub match_whole_words: bool,
    pub recursive: bool,
    pub max_recursion_steps: usize,
    pub min_activations: usize,
    pub min_activations_depth_max: usize,
    /// Forced `(book_name, uid_string)` activations (`WORLDINFO_FORCE_ACTIVATE`).
    pub forced_refs: HashSet<(String, String)>,
    pub insertion_strategy: WorldInfoInsertionStrategy,
    pub use_group_scoring: bool,
    pub generation_type: String,
    pub deterministic_seed: u64,
}

impl Default for GreenLightConfig {
    fn default() -> Self {
        Self {
            scan_depth: 4,
            case_sensitive: false,
            match_whole_words: true,
            recursive: true,
            max_recursion_steps: 4,
            min_activations: 0,
            min_activations_depth_max: 0,
            forced_refs: HashSet::new(),
            insertion_strategy: WorldInfoInsertionStrategy::Evenly,
            use_group_scoring: false,
            generation_type: "normal".to_string(),
            deterministic_seed: 0,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct GreenLightScanContext {
    /// Recent chat messages in chronological order (oldest -> newest).
    pub messages: Vec<String>,
    pub total_chat_messages: usize,
    pub character_name: Option<String>,
    pub character_tags: Vec<String>,
    pub persona_description: Option<String>,
    pub character_description: Option<String>,
    pub character_personality: Option<String>,
    pub character_depth_prompt: Option<String>,
    pub scenario: Option<String>,
    pub creator_notes: Option<String>,
    pub timed_state: TimedWorldInfoState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GreenLightHitReason {
    Constant,
    Sticky,
    DecoratorActivate,
    ForcedActivate,
    KeywordDirect,
    KeywordRecursive,
}

#[derive(Debug, Clone)]
pub struct GreenLightHit {
    pub candidate_index: usize,
    pub reason: GreenLightHitReason,
    pub match_score: usize,
    pub specificity_score: f32,
    pub recursion_step: usize,
    pub matched_keys: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct GreenLightOutput {
    pub hits: Vec<GreenLightHit>,
    pub next_timed_state: TimedWorldInfoState,
    pub diagnostics: Vec<String>,
}

/// Evaluates SillyTavern deterministic green-light activation rules across candidate entries.
///
/// Faithfully implements scope ordering, `display_order` descending sort, primary/secondary
/// keyword & `/regex/flags` matching (with macro expansion, `case_sensitive`, CJK-aware
/// `match_whole_words`, 4 `selectiveLogic` modes), 6 extended scan sources, `characterFilter`,
/// `triggers`, `@@activate`/`@@dont_activate` decorators, `sticky`/`cooldown`/`delay`,
/// multi-step recursion (`excludeRecursion`, `preventRecursion`, `delayUntilRecursion`),
/// inclusion group arbitration, and deterministic seeded probability rolls.
pub fn evaluate_green_light(
    candidates: &[GreenLightCandidate],
    scan: &GreenLightScanContext,
    config: &GreenLightConfig,
    macros: &MacroEngine,
) -> GreenLightOutput {
    let mut diagnostics = Vec::new();
    let (key_df, dynamic_total) = build_key_document_frequency(candidates, macros);
    let mut step0_haystack_cache = HashMap::<(usize, u32), (String, String)>::new();
    let mut regex_cache = HashMap::<(String, u8), Option<Regex>>::new();
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by(|&a, &b| {
        compare_candidate_priority(&candidates[a], &candidates[b], config.insertion_strategy)
    });

    let mut activated_indices = HashSet::<usize>::new();
    let mut activated_groups = HashSet::<String>::new();
    let mut hits = Vec::<GreenLightHit>::new();
    let mut recursion_buffer = String::new();

    // Pass 0: Constant (blue-light), forced activation (WORLDINFO_FORCE_ACTIVATE),
    // @@activate decorator, and active sticky entries.
    for &idx in &order {
        let entry = &candidates[idx].entry;
        let is_forced = !entry.disabled
            && !config.forced_refs.is_empty()
            && config
                .forced_refs
                .contains(&(entry.book_name.clone(), entry.uid.to_string()));
        if !entry_passes_constant_activation_guards(entry, scan, config, is_forced) {
            continue;
        }

        let timed_key = entry.timed_key();
        let is_sticky = scan
            .timed_state
            .sticky
            .get(&timed_key)
            .copied()
            .unwrap_or(0)
            > 0;
        let is_decorator = entry_has_activate_decorator(entry);

        let reason = if entry.constant {
            Some(GreenLightHitReason::Constant)
        } else if is_forced {
            Some(GreenLightHitReason::ForcedActivate)
        } else if is_sticky {
            Some(GreenLightHitReason::Sticky)
        } else if is_decorator {
            Some(GreenLightHitReason::DecoratorActivate)
        } else {
            None
        };

        if let Some(reason) = reason {
            activated_indices.insert(idx);
            if !entry.inclusion_group.is_empty() {
                activated_groups.insert(entry.inclusion_group.clone());
            }
            if !entry.prevent_recursion {
                recursion_buffer.push('\n');
                recursion_buffer.push_str(&entry.content);
            }
            hits.push(GreenLightHit {
                candidate_index: idx,
                reason,
                match_score: usize::MAX / 2,
                specificity_score: 0.0,
                recursion_step: 0,
                matched_keys: Vec::new(),
            });
        }
    }

    // Pass 1..=N: Direct scan (step 0) + recursive passes (steps 1..=max_recursion_steps),
    // plus optional `min_activations` depth expansion passes when enabled.
    let max_steps = if config.recursive {
        if config.max_recursion_steps == 0 {
            candidates.len().min(32)
        } else {
            config.max_recursion_steps
        }
    } else {
        0
    };

    let mut depth_skew = 0usize;
    loop {
        let mut step_recursion_buffer = if depth_skew == 0 {
            std::mem::take(&mut recursion_buffer)
        } else {
            String::new()
        };

        for step in 0..=max_steps {
            if step > 0 && step_recursion_buffer.trim().is_empty() {
                break;
            }
            let step_recursion_buffer_lower = if step > 0 {
                step_recursion_buffer.to_lowercase()
            } else {
                String::new()
            };
            let mut step_matched = Vec::<(usize, usize, Vec<String>)>::new();

            for &idx in &order {
                if activated_indices.contains(&idx) {
                    continue;
                }
                let entry = &candidates[idx].entry;
                if entry.constant
                    || !entry_passes_native_activation_guards(entry, scan, config, false)
                {
                    continue;
                }
                if !entry.inclusion_group.is_empty()
                    && activated_groups.contains(&entry.inclusion_group)
                {
                    continue;
                }

                if step == 0 {
                    if entry.delay_until_recursion > 0 {
                        continue;
                    }
                } else {
                    if entry.exclude_recursion {
                        continue;
                    }
                    if entry.delay_until_recursion > 0
                        && (step as i32) < entry.delay_until_recursion
                    {
                        continue;
                    }
                }

                let (haystack, haystack_lower): (&str, &str) = if step == 0 {
                    let effective_depth = resolve_native_entry_scan_depth(
                        entry.scan_depth,
                        config,
                        scan.messages.len(),
                        depth_skew,
                    );
                    let (cached, cached_lower) = step0_haystack_cache
                        .entry((effective_depth, entry.match_sources_mask))
                        .or_insert_with(|| {
                            build_native_entry_scan_haystack(
                                effective_depth,
                                entry.match_sources_mask,
                                scan,
                            )
                        });
                    (cached.as_str(), cached_lower.as_str())
                } else {
                    (
                        step_recursion_buffer.as_str(),
                        step_recursion_buffer_lower.as_str(),
                    )
                };
                if haystack.is_empty() {
                    continue;
                }

                match match_entry_keys(
                    entry,
                    haystack,
                    haystack_lower,
                    config,
                    macros,
                    &mut regex_cache,
                    &mut diagnostics,
                ) {
                    Some((score, matched_keys)) => {
                        step_matched.push((idx, score, matched_keys));
                    }
                    None => continue,
                }
            }

            if step_matched.is_empty() {
                if step == 0 && !step_recursion_buffer.trim().is_empty() {
                    continue;
                }
                break;
            }

            // Arbitrate inclusion groups before applying probability rolls.
            let winners = arbitrate_inclusion_groups(
                candidates,
                step_matched,
                &activated_groups,
                config,
                step,
            );

            let mut next_recursion_additions = String::new();
            let mut any_new = false;

            for (idx, score, matched_keys) in winners {
                let entry = &candidates[idx].entry;
                if !entry_passes_probability_roll(entry, config) {
                    continue;
                }

                activated_indices.insert(idx);
                if !entry.inclusion_group.is_empty() {
                    activated_groups.insert(entry.inclusion_group.clone());
                }
                if !entry.prevent_recursion {
                    next_recursion_additions.push('\n');
                    next_recursion_additions.push_str(&entry.content);
                }
                let specificity_score =
                    compute_specificity_score(&matched_keys, &key_df, dynamic_total);
                hits.push(GreenLightHit {
                    candidate_index: idx,
                    reason: if step == 0 {
                        GreenLightHitReason::KeywordDirect
                    } else {
                        GreenLightHitReason::KeywordRecursive
                    },
                    match_score: score,
                    specificity_score,
                    recursion_step: step,
                    matched_keys,
                });
                any_new = true;
            }

            if !any_new {
                if step == 0 && !step_recursion_buffer.trim().is_empty() {
                    continue;
                }
                break;
            }
            if step == 0 && !step_recursion_buffer.trim().is_empty() {
                step_recursion_buffer.push('\n');
                step_recursion_buffer.push_str(&next_recursion_additions);
            } else {
                step_recursion_buffer = next_recursion_additions;
            }
        }

        if config.min_activations == 0 || activated_indices.len() >= config.min_activations {
            break;
        }
        depth_skew += 1;
        let next_depth = config.scan_depth.saturating_add(depth_skew);
        let exceeds_cap =
            config.min_activations_depth_max > 0 && next_depth > config.min_activations_depth_max;
        if exceeds_cap || next_depth > scan.messages.len() {
            break;
        }
    }

    let admitted_refs: HashSet<String> = hits
        .iter()
        .map(|hit| candidates[hit.candidate_index].entry.canonical_ref())
        .collect();
    let next_timed_state =
        compute_next_timed_state_for_refs(candidates, &admitted_refs, &scan.timed_state);
    GreenLightOutput {
        hits,
        next_timed_state,
        diagnostics,
    }
}

fn compare_candidate_priority(
    left: &GreenLightCandidate,
    right: &GreenLightCandidate,
    strategy: WorldInfoInsertionStrategy,
) -> std::cmp::Ordering {
    scope_priority(left.scope, strategy)
        .cmp(&scope_priority(right.scope, strategy))
        .then_with(|| left.book_rank.cmp(&right.book_rank))
        .then_with(|| right.entry.display_order.cmp(&left.entry.display_order))
        .then_with(|| left.entry.uid.cmp(&right.entry.uid))
}

fn scope_priority(scope: WorldBookScope, strategy: WorldInfoInsertionStrategy) -> u8 {
    match scope {
        WorldBookScope::Chat => 0,
        WorldBookScope::Persona => 1,
        WorldBookScope::Character => match strategy {
            WorldInfoInsertionStrategy::GlobalFirst => 3,
            WorldInfoInsertionStrategy::CharacterFirst | WorldInfoInsertionStrategy::Evenly => 2,
        },
        WorldBookScope::Global => match strategy {
            WorldInfoInsertionStrategy::CharacterFirst => 3,
            WorldInfoInsertionStrategy::GlobalFirst | WorldInfoInsertionStrategy::Evenly => 2,
        },
    }
}

/// Resolves an entry's effective SillyTavern step-0 scan depth from optional entry-level
/// `scan_depth` override (when `>= 0`) or global `config.scan_depth`, plus `depth_skew`,
/// clamped to `total_scan_messages`.
pub fn resolve_native_entry_scan_depth(
    entry_scan_depth: Option<i32>,
    config: &GreenLightConfig,
    total_scan_messages: usize,
    depth_skew: usize,
) -> usize {
    entry_scan_depth
        .filter(|&d| d >= 0)
        .map(|d| d as usize)
        .unwrap_or(config.scan_depth)
        .saturating_add(depth_skew)
        .min(total_scan_messages)
}

/// Builds the SillyTavern step-0 scan haystack and its lowercased companion for an entry from
/// the last `effective_depth` items in `scan.messages` (including any `scan`-enabled extension
/// prompt messages already appended there) plus any extended fields enabled in
/// `match_sources_mask`.
pub fn build_native_entry_scan_haystack(
    effective_depth: usize,
    match_sources_mask: u32,
    scan: &GreenLightScanContext,
) -> (String, String) {
    let haystack = build_step0_haystack(effective_depth, match_sources_mask, scan);
    let haystack_lower = haystack.to_lowercase();
    (haystack, haystack_lower)
}

/// Returns `true` if `entry` declares the `@@activate` decorator (case-insensitive).
pub fn entry_has_activate_decorator(entry: &WorldEntry) -> bool {
    has_decorator(entry, "@@activate")
}

/// Checks SillyTavern Pass-0 activation guards for `constant` (blue-light), forced,
/// `@@activate`, and active sticky entries:
/// - `disabled` and `@@dont_activate` always block activation (even when `is_forced` is true).
/// - Unless `is_forced`, enforces `triggers` and `character_filter`.
/// - Consistent with SillyTavern Pass 0, does NOT enforce `delay` or `cooldown`.
pub fn entry_passes_constant_activation_guards(
    entry: &WorldEntry,
    scan: &GreenLightScanContext,
    config: &GreenLightConfig,
    is_forced: bool,
) -> bool {
    if entry.disabled || has_decorator(entry, "@@dont_activate") {
        return false;
    }
    if is_forced {
        return true;
    }
    passes_triggers(entry, &config.generation_type) && passes_character_filter(entry, scan)
}

/// Evaluates SillyTavern deterministic seeded probability roll for `entry`.
pub fn entry_passes_probability_roll(entry: &WorldEntry, config: &GreenLightConfig) -> bool {
    if !entry.use_probability || entry.probability >= 100 {
        return true;
    }
    if entry.probability <= 0 {
        return false;
    }
    deterministic_percent(
        config.deterministic_seed,
        &entry.book_name,
        entry.uid,
        "prob",
    ) < entry.probability as u32
}

/// Checks SillyTavern native activation eligibility guards for `entry`:
/// - `disabled` and `@@dont_activate` always block activation (even when `is_forced` is true).
/// - Unless `is_forced`, enforces `triggers`, `character_filter`, `delay` vs `total_chat_messages`,
///   and `cooldown` (when `!entry.constant` and not continuing an active `sticky` turn).
pub fn entry_passes_native_activation_guards(
    entry: &WorldEntry,
    scan: &GreenLightScanContext,
    config: &GreenLightConfig,
    is_forced: bool,
) -> bool {
    if !entry_passes_constant_activation_guards(entry, scan, config, is_forced) {
        return false;
    }
    if is_forced {
        return true;
    }
    if let Some(delay) = entry.delay
        && delay > 0
        && scan.total_chat_messages < delay as usize
    {
        return false;
    }
    if !entry.constant {
        let timed_key = entry.timed_key();
        let is_sticky = scan
            .timed_state
            .sticky
            .get(&timed_key)
            .copied()
            .unwrap_or(0)
            > 0;
        if !is_sticky
            && scan
                .timed_state
                .cooldown
                .get(&timed_key)
                .copied()
                .unwrap_or(0)
                > 0
        {
            return false;
        }
    }
    true
}

/// Matches a single WorldInfo trigger key (literal CJK/whole-word key or `/pattern/flags` JS regex
/// literal) against `haystack` / `haystack_lower`.
pub fn match_single_world_key(
    key: &str,
    haystack: &str,
    haystack_lower: &str,
    case_sensitive: bool,
    whole_words: bool,
    regex_cache: &mut HashMap<(String, u8), Option<Regex>>,
    diagnostics: &mut Vec<String>,
) -> bool {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return false;
    }
    key_matches(
        trimmed,
        haystack,
        haystack_lower,
        case_sensitive,
        whole_words,
        regex_cache,
        diagnostics,
    )
}

/// Evaluates an entry's secondary `selective_keys` gate using exact SillyTavern
/// `SelectiveLogic::{AndAny, NotAll, NotAny, AndAll}` semantics with macro expansion,
/// `/pattern/flags` regex literals, `case_sensitive`, and CJK-aware `match_whole_words`.
pub fn entry_passes_secondary_selective_gate(
    entry: &WorldEntry,
    haystack: &str,
    haystack_lower: &str,
    config: &GreenLightConfig,
    macros: &MacroEngine,
    regex_cache: &mut HashMap<(String, u8), Option<Regex>>,
    diagnostics: &mut Vec<String>,
) -> bool {
    evaluate_secondary_selective_keys(
        entry,
        haystack,
        haystack_lower,
        config,
        macros,
        regex_cache,
        diagnostics,
    )
    .is_some()
}

fn has_decorator(entry: &WorldEntry, target: &str) -> bool {
    entry
        .decorators
        .iter()
        .any(|d| d.eq_ignore_ascii_case(target))
}

fn passes_triggers(entry: &WorldEntry, generation_type: &str) -> bool {
    if entry.triggers.is_empty() || generation_type.is_empty() {
        return true;
    }
    entry
        .triggers
        .iter()
        .any(|t| t.eq_ignore_ascii_case(generation_type))
}

fn passes_character_filter(entry: &WorldEntry, scan: &GreenLightScanContext) -> bool {
    let Some(filter) = &entry.character_filter else {
        return true;
    };
    if filter.names.is_empty() && filter.tags.is_empty() {
        return true;
    }
    let name_match = scan.character_name.as_deref().is_some_and(|name| {
        filter
            .names
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(name))
    });
    let tag_match = scan.character_tags.iter().any(|tag| {
        filter
            .tags
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(tag))
    });
    let matched = name_match || tag_match;
    if filter.is_exclude { !matched } else { matched }
}

fn uses_positive_secondary_keys(entry: &WorldEntry) -> bool {
    entry.selective
        && matches!(
            entry.selective_logic,
            SelectiveLogic::AndAny | SelectiveLogic::AndAll
        )
}

fn build_key_document_frequency(
    candidates: &[GreenLightCandidate],
    macros: &MacroEngine,
) -> (HashMap<String, usize>, usize) {
    let mut key_df = HashMap::<String, usize>::new();
    let mut dynamic_total = 0usize;
    let mut seen_in_entry = HashSet::<String>::new();

    for candidate in candidates {
        let entry = &candidate.entry;
        if entry.disabled || entry.constant {
            continue;
        }
        dynamic_total += 1;
        seen_in_entry.clear();

        let secondary_keys: &[String] = if uses_positive_secondary_keys(entry) {
            &entry.secondary_keys
        } else {
            &[]
        };
        for raw_key in entry.keys.iter().chain(secondary_keys.iter()) {
            let expanded = expand_key(raw_key, macros);
            if expanded.is_empty() || parse_js_regex_literal(&expanded).is_some() {
                continue;
            }
            seen_in_entry.insert(expanded.to_lowercase());
        }

        for normalized in seen_in_entry.drain() {
            *key_df.entry(normalized).or_insert(0) += 1;
        }
    }

    (key_df, dynamic_total)
}

fn compute_specificity_score(
    matched_keys: &[String],
    key_df: &HashMap<String, usize>,
    dynamic_total: usize,
) -> f32 {
    let total_plus_one = dynamic_total as f32 + 1.0;
    let mut seen_regex = HashSet::<(String, u8)>::new();
    let mut seen_literal = HashSet::<String>::new();
    let mut score = 0.0_f32;
    for key in matched_keys {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((pattern, flags)) = parse_js_regex_literal(trimmed) {
            if !seen_regex.insert((pattern.to_owned(), regex_flags_mask(flags))) {
                continue;
            }
            let idf = (total_plus_one / 2.0).ln() + 1.0;
            score += idf * 1.25;
        } else {
            let normalized = trimmed.to_lowercase();
            if seen_literal.contains(&normalized) {
                continue;
            }
            let df = key_df.get(&normalized).copied().unwrap_or(1) as f32;
            seen_literal.insert(normalized);
            let idf = (total_plus_one / (df + 1.0)).ln() + 1.0;
            let length_weight = match trimmed.chars().count() {
                0 | 1 => 0.55,
                2 => 0.85,
                _ => 1.0,
            };
            score += idf * length_weight;
        }
    }
    score
}

fn build_step0_haystack(effective_depth: usize, mask: u32, scan: &GreenLightScanContext) -> String {
    let mut parts = Vec::<&str>::new();
    if effective_depth > 0 && !scan.messages.is_empty() {
        let start = scan.messages.len().saturating_sub(effective_depth);
        for msg in &scan.messages[start..] {
            if !msg.is_empty() {
                parts.push(msg.as_str());
            }
        }
    }

    if mask & MATCH_SOURCE_PERSONA_DESC != 0
        && let Some(text) = scan.persona_description.as_deref()
    {
        parts.push(text);
    }
    if mask & MATCH_SOURCE_CHAR_DESC != 0
        && let Some(text) = scan.character_description.as_deref()
    {
        parts.push(text);
    }
    if mask & MATCH_SOURCE_CHAR_PERSONALITY != 0
        && let Some(text) = scan.character_personality.as_deref()
    {
        parts.push(text);
    }
    if mask & MATCH_SOURCE_CHAR_DEPTH_PROMPT != 0
        && let Some(text) = scan.character_depth_prompt.as_deref()
    {
        parts.push(text);
    }
    if mask & MATCH_SOURCE_SCENARIO != 0
        && let Some(text) = scan.scenario.as_deref()
    {
        parts.push(text);
    }
    if mask & MATCH_SOURCE_CREATOR_NOTES != 0
        && let Some(text) = scan.creator_notes.as_deref()
    {
        parts.push(text);
    }

    parts.join("\n")
}

fn match_entry_keys(
    entry: &WorldEntry,
    haystack: &str,
    haystack_lower: &str,
    config: &GreenLightConfig,
    macros: &MacroEngine,
    regex_cache: &mut HashMap<(String, u8), Option<Regex>>,
    diagnostics: &mut Vec<String>,
) -> Option<(usize, Vec<String>)> {
    if entry.keys.is_empty() {
        return None;
    }
    let case_sensitive = entry.case_sensitive.unwrap_or(config.case_sensitive);
    let whole_words = entry.match_whole_words.unwrap_or(config.match_whole_words);

    let mut primary_hits = Vec::new();
    for raw_key in &entry.keys {
        let expanded = expand_key(raw_key, macros);
        if expanded.is_empty() {
            continue;
        }
        if key_matches(
            &expanded,
            haystack,
            haystack_lower,
            case_sensitive,
            whole_words,
            regex_cache,
            diagnostics,
        ) {
            primary_hits.push(expanded.into_owned());
        }
    }
    if primary_hits.is_empty() {
        return None;
    }

    let secondary_hits = evaluate_secondary_selective_keys(
        entry,
        haystack,
        haystack_lower,
        config,
        macros,
        regex_cache,
        diagnostics,
    )?;

    if uses_positive_secondary_keys(entry) {
        let score = primary_hits.len() + secondary_hits.len();
        primary_hits.extend(secondary_hits);
        Some((score, primary_hits))
    } else {
        let score = primary_hits.len();
        Some((score, primary_hits))
    }
}

fn evaluate_secondary_selective_keys(
    entry: &WorldEntry,
    haystack: &str,
    haystack_lower: &str,
    config: &GreenLightConfig,
    macros: &MacroEngine,
    regex_cache: &mut HashMap<(String, u8), Option<Regex>>,
    diagnostics: &mut Vec<String>,
) -> Option<Vec<String>> {
    if !entry.selective || entry.secondary_keys.is_empty() {
        return Some(Vec::new());
    }
    let case_sensitive = entry.case_sensitive.unwrap_or(config.case_sensitive);
    let whole_words = entry.match_whole_words.unwrap_or(config.match_whole_words);

    let mut secondary_total = 0usize;
    let mut secondary_hits = Vec::new();
    for raw_key in &entry.secondary_keys {
        let expanded = expand_key(raw_key, macros);
        if expanded.is_empty() {
            continue;
        }
        secondary_total += 1;
        if key_matches(
            &expanded,
            haystack,
            haystack_lower,
            case_sensitive,
            whole_words,
            regex_cache,
            diagnostics,
        ) {
            secondary_hits.push(expanded.into_owned());
        }
    }

    if secondary_total == 0 {
        return Some(Vec::new());
    }

    let passed = match entry.selective_logic {
        SelectiveLogic::AndAny => !secondary_hits.is_empty(),
        SelectiveLogic::NotAll => secondary_hits.len() < secondary_total,
        SelectiveLogic::NotAny => secondary_hits.is_empty(),
        SelectiveLogic::AndAll => secondary_hits.len() == secondary_total,
    };

    passed.then_some(secondary_hits)
}

fn expand_key<'a>(raw_key: &'a str, macros: &MacroEngine) -> Cow<'a, str> {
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

fn key_matches(
    key: &str,
    haystack: &str,
    haystack_lower: &str,
    case_sensitive: bool,
    whole_words: bool,
    regex_cache: &mut HashMap<(String, u8), Option<Regex>>,
    diagnostics: &mut Vec<String>,
) -> bool {
    if let Some((pattern, flags)) = parse_js_regex_literal(key) {
        let flags_mask = regex_flags_mask(flags);
        let cache_key = (pattern.to_owned(), flags_mask);
        let compiled = regex_cache.entry(cache_key).or_insert_with(|| {
            let mut builder = RegexBuilder::new(pattern);
            builder.case_insensitive(flags_mask & 0b001 != 0);
            builder.multi_line(flags_mask & 0b010 != 0);
            builder.dot_matches_new_line(flags_mask & 0b100 != 0);
            builder.size_limit(1 << 20);
            match builder.build() {
                Ok(re) => Some(re),
                Err(err) => {
                    diagnostics.push(format!("Invalid worldinfo regex '{key}': {err}"));
                    None
                }
            }
        });
        return compiled.as_ref().is_some_and(|re| re.is_match(haystack));
    }

    let (needle, target): (Cow<'_, str>, &str) = if case_sensitive {
        (Cow::Borrowed(key), haystack)
    } else if key.bytes().all(|b| b.is_ascii() && !b.is_ascii_uppercase()) {
        (Cow::Borrowed(key), haystack_lower)
    } else {
        (Cow::Owned(key.to_lowercase()), haystack_lower)
    };

    if !whole_words || contains_cjk(&needle) {
        return target.contains(needle.as_ref());
    }

    // Whole-word matching for Latin/numeric keys.
    let mut search_from = 0usize;
    while let Some(pos) = target[search_from..].find(needle.as_ref()) {
        let start = search_from + pos;
        let end = start + needle.len();
        let left_ok = target[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_ascii_word_char(c));
        let right_ok = target[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_ascii_word_char(c));
        if left_ok && right_ok {
            return true;
        }
        search_from = end;
    }
    false
}

fn regex_flags_mask(flags: &str) -> u8 {
    u8::from(flags.contains('i'))
        | (u8::from(flags.contains('m')) << 1)
        | (u8::from(flags.contains('s')) << 2)
}

fn parse_js_regex_literal(key: &str) -> Option<(&str, &str)> {
    let rest = key.strip_prefix('/')?;
    let last_slash = rest.rfind('/')?;
    if last_slash == 0 {
        return None;
    }
    let pattern = &rest[..last_slash];
    let flags = &rest[last_slash + 1..];
    if flags
        .chars()
        .all(|c| matches!(c, 'i' | 'm' | 's' | 'u' | 'g'))
    {
        Some((pattern, flags))
    } else {
        None
    }
}

fn is_ascii_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn contains_cjk(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c as u32,
            0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF
        )
    })
}

fn arbitrate_inclusion_groups(
    candidates: &[GreenLightCandidate],
    matched: Vec<(usize, usize, Vec<String>)>,
    activated_groups: &HashSet<String>,
    config: &GreenLightConfig,
    step: usize,
) -> Vec<(usize, usize, Vec<String>)> {
    let mut ungrouped = Vec::new();
    let mut grouped = HashMap::<String, Vec<(usize, usize, Vec<String>)>>::new();

    for item in matched {
        let group = &candidates[item.0].entry.inclusion_group;
        if group.is_empty() {
            ungrouped.push(item);
        } else if !activated_groups.contains(group) {
            grouped.entry(group.clone()).or_default().push(item);
        }
    }

    let mut selected = ungrouped;
    let mut group_names: Vec<String> = grouped.keys().cloned().collect();
    group_names.sort();

    for group_name in group_names {
        let Some(mut members) = grouped.remove(&group_name) else {
            continue;
        };
        if members.len() == 1 {
            selected.push(members.remove(0));
            continue;
        }

        // 1. Group scoring if enabled by global or any member.
        let use_scoring = config.use_group_scoring
            || members
                .iter()
                .any(|(idx, _, _)| candidates[*idx].entry.use_group_scoring == Some(true));
        if use_scoring {
            let max_score = members.iter().map(|(_, s, _)| *s).max().unwrap_or(0);
            members.retain(|(_, s, _)| *s == max_score);
            if members.len() == 1 {
                selected.push(members.remove(0));
                continue;
            }
        }

        // 2. Group override (highest display_order among override candidates wins).
        let overrides: Vec<_> = members
            .iter()
            .enumerate()
            .filter(|(_, (idx, _, _))| candidates[*idx].entry.group_override)
            .collect();
        if !overrides.is_empty() {
            let best_pos = overrides
                .into_iter()
                .max_by_key(|(_, (idx, _, _))| candidates[*idx].entry.display_order)
                .map(|(pos, _)| pos)
                .unwrap_or(0);
            selected.push(members.swap_remove(best_pos));
            continue;
        }

        // 3. Deterministic weighted selection by `group_weight`.
        let total_weight: u64 = members
            .iter()
            .map(|(idx, _, _)| candidates[*idx].entry.group_weight.max(1) as u64)
            .sum();
        let roll = deterministic_u64(
            config.deterministic_seed,
            &format!("group:{group_name}:step:{step}"),
        ) % total_weight.max(1);
        let mut acc = 0u64;
        let mut chosen = 0usize;
        for (pos, (idx, _, _)) in members.iter().enumerate() {
            acc += candidates[*idx].entry.group_weight.max(1) as u64;
            if roll < acc {
                chosen = pos;
                break;
            }
        }
        selected.push(members.swap_remove(chosen));
    }

    selected
}

/// Computes the next turn's [`TimedWorldInfoState`] from the actually admitted
/// `entry.canonical_ref()` set.
///
/// Existing `sticky` and `cooldown` counters decrement by 1 turn (entries reaching 0 are
/// dropped). Freshly admitted non-constant entries that were neither continuing an active
/// `sticky` turn nor currently on `cooldown` start their configured `sticky`/`cooldown` timers.
pub fn compute_next_timed_state_for_refs(
    candidates: &[GreenLightCandidate],
    admitted_refs: &HashSet<String>,
    prev: &TimedWorldInfoState,
) -> TimedWorldInfoState {
    let mut next_sticky = BTreeMap::<String, i32>::new();
    let mut next_cooldown = BTreeMap::<String, i32>::new();

    // Decrement existing timers by 1 turn.
    for (key, &rem) in &prev.sticky {
        if rem > 1 {
            next_sticky.insert(key.clone(), rem - 1);
        }
    }
    for (key, &rem) in &prev.cooldown {
        if rem > 1 {
            next_cooldown.insert(key.clone(), rem - 1);
        }
    }

    if !admitted_refs.is_empty() {
        for candidate in candidates {
            let entry = &candidate.entry;
            if entry.disabled || entry.constant {
                continue;
            }
            if (entry.sticky.is_none_or(|v| v <= 0) && entry.cooldown.is_none_or(|v| v <= 0))
                || !admitted_refs.contains(&entry.canonical_ref())
            {
                continue;
            }
            let key = entry.timed_key();
            let was_sticky = prev.sticky.get(&key).copied().unwrap_or(0) > 0;
            let in_cooldown = prev.cooldown.get(&key).copied().unwrap_or(0) > 0;
            if was_sticky || in_cooldown {
                continue;
            }
            if let Some(sticky) = entry.sticky
                && sticky > 0
            {
                next_sticky.insert(key.clone(), sticky);
            }
            if let Some(cooldown) = entry.cooldown
                && cooldown > 0
            {
                next_cooldown.insert(key, cooldown);
            }
        }
    }

    TimedWorldInfoState {
        sticky: next_sticky,
        cooldown: next_cooldown,
    }
}

fn deterministic_u64(seed: u64, label: &str) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(seed.to_le_bytes());
    hasher.update(label.as_bytes());
    let digest = hasher.finalize();
    u64::from_le_bytes(digest[..8].try_into().expect("sha256 >= 8 bytes"))
}

fn deterministic_percent(seed: u64, book: &str, uid: i64, salt: &str) -> u32 {
    (deterministic_u64(seed, &format!("{salt}:{book}:{uid}")) % 100) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::world_info::WorldEntry;

    fn make_entry(uid: i64, keys: &[&str], content: &str) -> WorldEntry {
        let mut e = WorldEntry::new_default("Lore", uid, 0);
        e.keys = keys.iter().map(|s| (*s).to_string()).collect();
        e.content = content.to_string();
        e
    }

    #[test]
    fn selective_logic_recursion_sticky_and_cooldown_behave_deterministically() {
        let mut e1 = make_entry(1, &["dragon"], "The obsidian citadel awaits.");
        e1.sticky = Some(2);
        e1.cooldown = Some(3);

        let mut e2 = make_entry(2, &["obsidian"], "Secret vault lore.");
        e2.delay_until_recursion = 1;

        let mut e3 = make_entry(3, &["dragon"], "Only when fire absent.");
        e3.selective = true;
        e3.selective_logic = SelectiveLogic::NotAny;
        e3.secondary_keys = vec!["ice".into()];

        let candidates = vec![
            GreenLightCandidate {
                scope: WorldBookScope::Character,
                book_rank: 0,
                entry: e1,
            },
            GreenLightCandidate {
                scope: WorldBookScope::Character,
                book_rank: 0,
                entry: e2,
            },
            GreenLightCandidate {
                scope: WorldBookScope::Character,
                book_rank: 0,
                entry: e3,
            },
        ];

        let scan = GreenLightScanContext {
            messages: vec!["A dragon flew over the ice peaks.".into()],
            total_chat_messages: 5,
            ..Default::default()
        };
        let out = evaluate_green_light(
            &candidates,
            &scan,
            &GreenLightConfig::default(),
            &MacroEngine::default(),
        );

        let hit_uids: Vec<i64> = out
            .hits
            .iter()
            .map(|h| candidates[h.candidate_index].entry.uid)
            .collect();
        // e1 matched directly; e2 matched via recursion step 1; e3 blocked by NotAny ("ice" present).
        assert_eq!(hit_uids, vec![1, 2]);
        assert_eq!(out.next_timed_state.sticky.get("Lore#1"), Some(&2));
        assert_eq!(out.next_timed_state.cooldown.get("Lore#1"), Some(&3));

        // Next turn without "dragon" still activates e1 via sticky!
        let next_scan = GreenLightScanContext {
            messages: vec!["Quiet camp night.".into()],
            total_chat_messages: 6,
            timed_state: out.next_timed_state,
            ..Default::default()
        };
        let out2 = evaluate_green_light(
            &candidates,
            &next_scan,
            &GreenLightConfig::default(),
            &MacroEngine::default(),
        );
        assert!(
            out2.hits
                .iter()
                .any(|h| candidates[h.candidate_index].entry.uid == 1
                    && h.reason == GreenLightHitReason::Sticky)
        );
    }

    #[test]
    fn forced_refs_bypass_keywords_while_respecting_disabled_and_min_activations_expands_depth() {
        let mut forced_ok = make_entry(10, &["unmatched_key"], "Forced lore content.");
        forced_ok.book_name = "BookA".to_string();
        let mut forced_disabled = make_entry(11, &["unmatched_key"], "Disabled forced lore.");
        forced_disabled.book_name = "BookA".to_string();
        forced_disabled.disabled = true;
        let mut older_lore = make_entry(12, &["ancient_relic"], "Older message lore.");
        older_lore.book_name = "BookA".to_string();

        let candidates = vec![
            GreenLightCandidate {
                scope: WorldBookScope::Global,
                book_rank: 0,
                entry: forced_ok,
            },
            GreenLightCandidate {
                scope: WorldBookScope::Global,
                book_rank: 0,
                entry: forced_disabled,
            },
            GreenLightCandidate {
                scope: WorldBookScope::Global,
                book_rank: 0,
                entry: older_lore,
            },
        ];

        let scan = GreenLightScanContext {
            messages: vec![
                "We found the ancient_relic long ago.".into(),
                "Recent turn 1.".into(),
                "Recent turn 2.".into(),
            ],
            total_chat_messages: 3,
            ..Default::default()
        };

        let mut cfg = GreenLightConfig {
            scan_depth: 1,
            min_activations: 2,
            min_activations_depth_max: 3,
            ..Default::default()
        };
        cfg.forced_refs
            .insert(("BookA".to_string(), "10".to_string()));
        cfg.forced_refs
            .insert(("BookA".to_string(), "11".to_string()));

        let out = evaluate_green_light(&candidates, &scan, &cfg, &MacroEngine::default());
        let hit_pairs: Vec<(i64, GreenLightHitReason)> = out
            .hits
            .iter()
            .map(|h| (candidates[h.candidate_index].entry.uid, h.reason))
            .collect();
        assert_eq!(
            hit_pairs,
            vec![
                (10, GreenLightHitReason::ForcedActivate),
                (12, GreenLightHitReason::KeywordDirect),
            ]
        );
    }

    #[test]
    fn specificity_score_ranks_rare_long_key_above_common_short_key_without_length_penalty() {
        let mut constant_entry = make_entry(1, &["剑"], "Constant lore.");
        constant_entry.constant = true;

        let common_short = make_entry(2, &["剑"], "Short.");
        let common_long = make_entry(3, &["剑"], &"Long body ".repeat(400));
        let common_extra_a = make_entry(4, &["剑", "铁"], "Extra A.");
        let common_extra_b = make_entry(5, &["剑", "钢"], "Extra B.");
        let rare_specific = make_entry(6, &["星辰圣剑"], &"Detailed lore ".repeat(400));
        let regex_entry = make_entry(7, &["/astral\\s+blade/i"], "Regex lore.");

        let candidates: Vec<GreenLightCandidate> = [
            constant_entry,
            common_short,
            common_long,
            common_extra_a,
            common_extra_b,
            rare_specific,
            regex_entry,
        ]
        .into_iter()
        .map(|entry| GreenLightCandidate {
            scope: WorldBookScope::Global,
            book_rank: 0,
            entry,
        })
        .collect();

        let scan = GreenLightScanContext {
            messages: vec!["勇者拔出星辰圣剑，释放 Astral Blade。".into()],
            total_chat_messages: 1,
            ..Default::default()
        };
        let out = evaluate_green_light(
            &candidates,
            &scan,
            &GreenLightConfig::default(),
            &MacroEngine::default(),
        );

        let score_of = |uid: i64| -> f32 {
            out.hits
                .iter()
                .find(|h| candidates[h.candidate_index].entry.uid == uid)
                .expect("expected hit")
                .specificity_score
        };

        assert_eq!(score_of(1), 0.0);
        // 6 dynamic candidates (uid 2..=7); "剑" has df=4, "星辰圣剑" has df=1.
        assert!(score_of(6) > score_of(2));
        // Entry body length never penalizes specificity_score.
        assert!((score_of(2) - score_of(3)).abs() < 1e-6);
        let expected_regex = (((6.0_f32 + 1.0) / 2.0).ln() + 1.0) * 1.25;
        assert!((score_of(7) - expected_regex).abs() < 1e-5);
    }

    #[test]
    fn cached_haystack_and_regex_preserve_matching_semantics_and_dedupe_invalid_diagnostics() {
        let mut case_sensitive_miss = make_entry(1, &["Dragon"], "Needs uppercase.");
        case_sensitive_miss.case_sensitive = Some(true);

        let mut case_insensitive_hit = make_entry(2, &["Dragon"], "Unlocks SECRET_RUNE in vault.");
        case_insensitive_hit.case_sensitive = Some(false);

        let whole_word_miss = make_entry(3, &["cat"], "Should not match catalog.");
        let whole_word_hit = make_entry(4, &["dog"], "Matches standalone dog.");
        let cjk_hit = make_entry(5, &["圣剑"], "Matches inside continuous CJK text.");

        let mut recursive_hit = make_entry(6, &["secret_rune"], "Recursive payload.");
        recursive_hit.delay_until_recursion = 1;

        let valid_regex_a = make_entry(7, &["/rune\\d+/i"], "Valid regex A.");
        let valid_regex_b = make_entry(8, &["/rune\\d+/i"], "Valid regex B.");
        let invalid_regex_a = make_entry(9, &["/[unclosed/i"], "Invalid regex A.");
        let invalid_regex_b = make_entry(10, &["/[unclosed/i"], "Invalid regex B.");

        let candidates: Vec<GreenLightCandidate> = [
            case_sensitive_miss,
            case_insensitive_hit,
            whole_word_miss,
            whole_word_hit,
            cjk_hit,
            recursive_hit,
            valid_regex_a,
            valid_regex_b,
            invalid_regex_a,
            invalid_regex_b,
        ]
        .into_iter()
        .map(|entry| GreenLightCandidate {
            scope: WorldBookScope::Character,
            book_rank: 0,
            entry,
        })
        .collect();

        let scan = GreenLightScanContext {
            messages: vec!["a dragon saw a catalog, a dog, RUNE42, 传说中的圣剑觉醒了".into()],
            total_chat_messages: 1,
            ..Default::default()
        };

        let out = evaluate_green_light(
            &candidates,
            &scan,
            &GreenLightConfig::default(),
            &MacroEngine::default(),
        );

        let hit_uids: HashSet<i64> = out
            .hits
            .iter()
            .map(|h| candidates[h.candidate_index].entry.uid)
            .collect();
        assert!(!hit_uids.contains(&1));
        assert!(hit_uids.contains(&2));
        assert!(!hit_uids.contains(&3));
        assert!(hit_uids.contains(&4));
        assert!(hit_uids.contains(&5));
        assert!(hit_uids.contains(&6));
        assert!(hit_uids.contains(&7));
        assert!(hit_uids.contains(&8));
        assert!(!hit_uids.contains(&9));
        assert!(!hit_uids.contains(&10));

        let rec_hit = out
            .hits
            .iter()
            .find(|h| candidates[h.candidate_index].entry.uid == 6)
            .expect("recursive hit");
        assert_eq!(rec_hit.reason, GreenLightHitReason::KeywordRecursive);
        assert_eq!(rec_hit.recursion_step, 1);
        assert!(rec_hit.specificity_score > 0.0);

        // Identical invalid regex across entries/steps records only a single diagnostic.
        assert_eq!(out.diagnostics.len(), 1);
        assert!(out.diagnostics[0].contains("/[unclosed/i"));
    }

    #[test]
    fn specificity_score_deduplicates_case_variants_overlapping_secondary_and_regex_flags() {
        let single_key = make_entry(1, &["dragon"], "Single key.");
        let dup_case_keys = make_entry(2, &["Dragon", "dragon", " DRAGON "], "Duplicate case.");
        let mut overlap_secondary = make_entry(3, &["Dragon"], "Overlap secondary.");
        overlap_secondary.selective = true;
        overlap_secondary.selective_logic = SelectiveLogic::AndAny;
        overlap_secondary.secondary_keys = vec!["dragon".into()];

        let single_regex = make_entry(4, &["/astral/i"], "Single regex.");
        let dup_regex_flags = make_entry(5, &["/astral/gi", "/astral/ig"], "Duplicate regex.");

        let candidates: Vec<GreenLightCandidate> = [
            single_key,
            dup_case_keys,
            overlap_secondary,
            single_regex,
            dup_regex_flags,
        ]
        .into_iter()
        .map(|entry| GreenLightCandidate {
            scope: WorldBookScope::Global,
            book_rank: 0,
            entry,
        })
        .collect();

        let scan = GreenLightScanContext {
            messages: vec!["An Astral Dragon appeared.".into()],
            total_chat_messages: 1,
            ..Default::default()
        };
        let out = evaluate_green_light(
            &candidates,
            &scan,
            &GreenLightConfig::default(),
            &MacroEngine::default(),
        );
        let score_of = |uid: i64| -> f32 {
            out.hits
                .iter()
                .find(|h| candidates[h.candidate_index].entry.uid == uid)
                .expect("expected hit")
                .specificity_score
        };

        assert!((score_of(1) - score_of(2)).abs() < 1e-6);
        assert!((score_of(1) - score_of(3)).abs() < 1e-6);
        assert!((score_of(4) - score_of(5)).abs() < 1e-6);
    }

    #[test]
    fn secondary_keys_only_contribute_to_df_and_score_for_positive_selective_logic() {
        let mut not_all_entry = make_entry(1, &["dragon"], "Matches unless both ice and storm.");
        not_all_entry.selective = true;
        not_all_entry.selective_logic = SelectiveLogic::NotAll;
        not_all_entry.secondary_keys = vec!["ice".into(), "storm".into()];

        let mut non_selective = make_entry(2, &["citadel"], "Secondary keys disabled.");
        non_selective.selective = false;
        non_selective.selective_logic = SelectiveLogic::AndAny;
        non_selective.secondary_keys = vec!["ice".into()];

        let primary_ice = make_entry(3, &["ice"], "Ice lore.");

        let candidates: Vec<GreenLightCandidate> = [not_all_entry, non_selective, primary_ice]
            .into_iter()
            .map(|entry| GreenLightCandidate {
                scope: WorldBookScope::Character,
                book_rank: 0,
                entry,
            })
            .collect();

        let (key_df, dynamic_total) =
            build_key_document_frequency(&candidates, &MacroEngine::default());
        assert_eq!(dynamic_total, 3);
        // Only uid=3 should count toward "ice" df; uid=1 (NotAll) and uid=2 (!selective) must not.
        assert_eq!(key_df.get("ice"), Some(&1));
        assert!(!key_df.contains_key("storm"));

        let scan = GreenLightScanContext {
            messages: vec!["A dragon flies over the ice.".into()],
            total_chat_messages: 1,
            ..Default::default()
        };
        let out = evaluate_green_light(
            &candidates,
            &scan,
            &GreenLightConfig::default(),
            &MacroEngine::default(),
        );
        let hit = out
            .hits
            .iter()
            .find(|h| candidates[h.candidate_index].entry.uid == 1)
            .expect("NotAll entry should activate when only one secondary key matches");
        assert_eq!(hit.match_score, 1);
        assert_eq!(hit.matched_keys, vec!["dragon".to_string()]);
    }

    #[test]
    fn regex_cache_deduplicates_equivalent_flag_permutations() {
        let valid_gi = make_entry(1, &["/ember\\d+/gi"], "Valid gi.");
        let valid_ig = make_entry(2, &["/ember\\d+/ig"], "Valid ig.");
        let invalid_gi = make_entry(3, &["/[broken/gi"], "Invalid gi.");
        let invalid_ig = make_entry(4, &["/[broken/ig"], "Invalid ig.");

        let candidates: Vec<GreenLightCandidate> = [valid_gi, valid_ig, invalid_gi, invalid_ig]
            .into_iter()
            .map(|entry| GreenLightCandidate {
                scope: WorldBookScope::Global,
                book_rank: 0,
                entry,
            })
            .collect();

        let scan = GreenLightScanContext {
            messages: vec!["EMBER9 glows softly.".into()],
            total_chat_messages: 1,
            ..Default::default()
        };
        let out = evaluate_green_light(
            &candidates,
            &scan,
            &GreenLightConfig::default(),
            &MacroEngine::default(),
        );
        let hit_uids: Vec<i64> = out
            .hits
            .iter()
            .map(|h| candidates[h.candidate_index].entry.uid)
            .collect();
        assert_eq!(hit_uids, vec![1, 2]);
        assert_eq!(out.diagnostics.len(), 1);
    }

    #[test]
    fn compute_next_timed_state_for_refs_skips_dropped_constant_sticky_and_cooldown_entries() {
        let mut admitted_fresh = make_entry(1, &["a"], "Admitted fresh.");
        admitted_fresh.sticky = Some(2);
        admitted_fresh.cooldown = Some(4);

        let mut dropped_fresh = make_entry(2, &["b"], "Dropped by budget.");
        dropped_fresh.sticky = Some(3);
        dropped_fresh.cooldown = Some(5);

        let mut continuing_sticky = make_entry(3, &["c"], "Continuing sticky.");
        continuing_sticky.sticky = Some(4);
        continuing_sticky.cooldown = Some(6);

        let mut constant_entry = make_entry(4, &["d"], "Constant.");
        constant_entry.constant = true;
        constant_entry.sticky = Some(2);
        constant_entry.cooldown = Some(3);

        let mut in_cooldown_entry = make_entry(5, &["e"], "Forced during cooldown.");
        in_cooldown_entry.sticky = Some(2);
        in_cooldown_entry.cooldown = Some(5);

        let candidates: Vec<GreenLightCandidate> = [
            admitted_fresh,
            dropped_fresh,
            continuing_sticky,
            constant_entry,
            in_cooldown_entry,
        ]
        .into_iter()
        .map(|entry| GreenLightCandidate {
            scope: WorldBookScope::Character,
            book_rank: 0,
            entry,
        })
        .collect();

        let mut prev = TimedWorldInfoState::default();
        prev.sticky.insert("Lore#3".into(), 2);
        prev.cooldown.insert("Lore#3".into(), 3);
        prev.cooldown.insert("Lore#5".into(), 2);

        // Admit uid 1, 3, 4, 5; drop uid 2.
        let admitted_refs: HashSet<String> = [0usize, 2, 3, 4]
            .into_iter()
            .map(|idx| candidates[idx].entry.canonical_ref())
            .collect();

        let next = compute_next_timed_state_for_refs(&candidates, &admitted_refs, &prev);

        // uid 1 starts sticky=2, cooldown=4.
        assert_eq!(next.sticky.get("Lore#1"), Some(&2));
        assert_eq!(next.cooldown.get("Lore#1"), Some(&4));
        // uid 2 was dropped -> neither sticky nor cooldown starts.
        assert!(!next.sticky.contains_key("Lore#2"));
        assert!(!next.cooldown.contains_key("Lore#2"));
        // uid 3 was continuing sticky -> decrements without resetting.
        assert_eq!(next.sticky.get("Lore#3"), Some(&1));
        assert_eq!(next.cooldown.get("Lore#3"), Some(&2));
        // uid 4 is constant -> never populates timed state.
        assert!(!next.sticky.contains_key("Lore#4"));
        assert!(!next.cooldown.contains_key("Lore#4"));
        // uid 5 was on cooldown -> decrements cooldown and does not start sticky or reset cooldown.
        assert!(!next.sticky.contains_key("Lore#5"));
        assert_eq!(next.cooldown.get("Lore#5"), Some(&1));
    }

    #[test]
    fn exported_single_key_and_secondary_selective_gate_helpers_match_sillytavern_rules() {
        let mut cache = HashMap::new();
        let mut diagnostics = Vec::new();

        let haystack = "我们抵达了第二道门前的祭坛，旁边刻着火与冰的印记。";
        let haystack_lower = haystack.to_lowercase();
        assert!(match_single_world_key(
            "/第[一二三]道门/",
            haystack,
            &haystack_lower,
            false,
            true,
            &mut cache,
            &mut diagnostics,
        ));
        assert!(!match_single_world_key(
            "/第[四五]道门/",
            haystack,
            &haystack_lower,
            false,
            true,
            &mut cache,
            &mut diagnostics,
        ));
        assert!(!match_single_world_key(
            "   ",
            haystack,
            &haystack_lower,
            false,
            true,
            &mut cache,
            &mut diagnostics,
        ));
        assert!(diagnostics.is_empty());

        let cfg = GreenLightConfig::default();
        let macros = MacroEngine::default();
        let gate_text = "火元素在祭坛燃烧，却没有雷电。";
        let gate_lower = gate_text.to_lowercase();

        let make_selective = |logic: SelectiveLogic, keys: &[&str]| {
            let mut e = make_entry(99, &["祭坛"], "内容");
            e.selective = true;
            e.selective_logic = logic;
            e.secondary_keys = keys.iter().map(|k| (*k).to_string()).collect();
            e
        };

        // AndAny: at least one secondary key matches.
        assert!(entry_passes_secondary_selective_gate(
            &make_selective(SelectiveLogic::AndAny, &["火元素", "风元素"]),
            gate_text,
            &gate_lower,
            &cfg,
            &macros,
            &mut cache,
            &mut diagnostics,
        ));
        assert!(!entry_passes_secondary_selective_gate(
            &make_selective(SelectiveLogic::AndAny, &["风元素", "水元素"]),
            gate_text,
            &gate_lower,
            &cfg,
            &macros,
            &mut cache,
            &mut diagnostics,
        ));

        // AndAll: every secondary key must match.
        assert!(entry_passes_secondary_selective_gate(
            &make_selective(SelectiveLogic::AndAll, &["火元素", "/祭坛/"]),
            gate_text,
            &gate_lower,
            &cfg,
            &macros,
            &mut cache,
            &mut diagnostics,
        ));
        assert!(!entry_passes_secondary_selective_gate(
            &make_selective(SelectiveLogic::AndAll, &["火元素", "风元素"]),
            gate_text,
            &gate_lower,
            &cfg,
            &macros,
            &mut cache,
            &mut diagnostics,
        ));

        // NotAny: zero secondary keys may match.
        assert!(entry_passes_secondary_selective_gate(
            &make_selective(SelectiveLogic::NotAny, &["风元素", "水元素"]),
            gate_text,
            &gate_lower,
            &cfg,
            &macros,
            &mut cache,
            &mut diagnostics,
        ));
        assert!(!entry_passes_secondary_selective_gate(
            &make_selective(SelectiveLogic::NotAny, &["火元素", "风元素"]),
            gate_text,
            &gate_lower,
            &cfg,
            &macros,
            &mut cache,
            &mut diagnostics,
        ));

        // NotAll: passes unless ALL secondary keys match.
        assert!(entry_passes_secondary_selective_gate(
            &make_selective(SelectiveLogic::NotAll, &["火元素", "风元素"]),
            gate_text,
            &gate_lower,
            &cfg,
            &macros,
            &mut cache,
            &mut diagnostics,
        ));
        assert!(!entry_passes_secondary_selective_gate(
            &make_selective(SelectiveLogic::NotAll, &["火元素", "祭坛"]),
            gate_text,
            &gate_lower,
            &cfg,
            &macros,
            &mut cache,
            &mut diagnostics,
        ));

        // Non-selective bypasses secondary keys unconditionally.
        let mut non_selective = make_selective(SelectiveLogic::AndAll, &["不存在的词"]);
        non_selective.selective = false;
        assert!(entry_passes_secondary_selective_gate(
            &non_selective,
            gate_text,
            &gate_lower,
            &cfg,
            &macros,
            &mut cache,
            &mut diagnostics,
        ));
    }

    #[test]
    fn exported_native_activation_guards_and_activate_decorator_enforce_constraints() {
        use crate::models::world_info::WorldEntryCharacterFilter;

        let mut entry = make_entry(7, &["银门"], "门后秘室");
        entry.decorators = vec!["@@Activate".into()];
        assert!(entry_has_activate_decorator(&entry));

        let mut scan = GreenLightScanContext {
            total_chat_messages: 3,
            character_name: Some("阿米娅".into()),
            ..Default::default()
        };
        let cfg = GreenLightConfig::default();

        assert!(entry_passes_native_activation_guards(
            &entry, &scan, &cfg, false
        ));

        // `disabled` and `@@dont_activate` block even when forced.
        entry.disabled = true;
        assert!(!entry_passes_native_activation_guards(
            &entry, &scan, &cfg, true
        ));
        entry.disabled = false;

        entry.decorators.push("@@DONT_ACTIVATE".into());
        assert!(!entry_passes_native_activation_guards(
            &entry, &scan, &cfg, true
        ));
        entry.decorators.pop();

        // `triggers` blocks mismatched generation types unless forced.
        entry.triggers = vec!["swipe".into()];
        assert!(!entry_passes_native_activation_guards(
            &entry, &scan, &cfg, false
        ));
        assert!(entry_passes_native_activation_guards(
            &entry, &scan, &cfg, true
        ));
        entry.triggers.clear();

        // `character_filter` blocks excluded characters unless forced.
        entry.character_filter = Some(WorldEntryCharacterFilter {
            is_exclude: true,
            names: vec!["阿米娅".into()],
            tags: Vec::new(),
        });
        assert!(!entry_passes_native_activation_guards(
            &entry, &scan, &cfg, false
        ));
        assert!(entry_passes_native_activation_guards(
            &entry, &scan, &cfg, true
        ));
        entry.character_filter = None;

        // `delay` blocks when chat has fewer messages than configured delay.
        entry.delay = Some(5);
        assert!(!entry_passes_native_activation_guards(
            &entry, &scan, &cfg, false
        ));
        assert!(entry_passes_native_activation_guards(
            &entry, &scan, &cfg, true
        ));
        scan.total_chat_messages = 5;
        assert!(entry_passes_native_activation_guards(
            &entry, &scan, &cfg, false
        ));

        // `cooldown` blocks non-constant, non-sticky entries unless forced.
        scan.timed_state.cooldown.insert(entry.timed_key(), 2);
        assert!(!entry_passes_native_activation_guards(
            &entry, &scan, &cfg, false
        ));
        assert!(entry_passes_native_activation_guards(
            &entry, &scan, &cfg, true
        ));

        // Constant entries ignore cooldown.
        entry.constant = true;
        assert!(entry_passes_native_activation_guards(
            &entry, &scan, &cfg, false
        ));
        entry.constant = false;

        // Active sticky entries continue despite active cooldown (matching `evaluate_green_light`).
        scan.timed_state.sticky.insert(entry.timed_key(), 1);
        assert!(entry_passes_native_activation_guards(
            &entry, &scan, &cfg, false
        ));
    }

    #[test]
    fn exported_native_scan_window_helpers_match_evaluate_green_light_exactly() {
        let cfg = GreenLightConfig {
            scan_depth: 2,
            recursive: false,
            ..Default::default()
        };

        // `scan.messages` holds chronological chat history followed by scan-enabled extension
        // prompt messages (matching SillyTavern / ContextCompilerService layout).
        let scan = GreenLightScanContext {
            messages: vec![
                "Turn 1: OLD_RELIC mentioned long ago.".into(),
                "Turn 2: MID_SIGNAL mentioned earlier.".into(),
                "Turn 3: RECENT_CHAT_TOKEN spoken just now.".into(),
                "[ExtensionPrompt] EXT_SCAN_BEACON active.".into(),
            ],
            total_chat_messages: 3,
            persona_description: Some("Persona: SILVER_ALCHEMIST".into()),
            character_description: Some("CharDesc: CLOCKWORK_ARCHIVIST".into()),
            character_personality: Some("CharPersonality: STOIC_OBSERVER".into()),
            character_depth_prompt: Some("CharDepth: MIDNIGHT_BELL".into()),
            scenario: Some("Scenario: SUNKEN_LIBRARY".into()),
            creator_notes: Some("CreatorNotes: VAULT_BLUEPRINT".into()),
            ..Default::default()
        };

        // 1. Verify `resolve_native_entry_scan_depth` overrides, negative fallback, skew, clamping.
        assert_eq!(
            resolve_native_entry_scan_depth(None, &cfg, scan.messages.len(), 0),
            2
        );
        assert_eq!(
            resolve_native_entry_scan_depth(Some(-1), &cfg, scan.messages.len(), 0),
            2
        );
        assert_eq!(
            resolve_native_entry_scan_depth(Some(0), &cfg, scan.messages.len(), 0),
            0
        );
        assert_eq!(
            resolve_native_entry_scan_depth(Some(1), &cfg, scan.messages.len(), 0),
            1
        );
        assert_eq!(
            resolve_native_entry_scan_depth(Some(1), &cfg, scan.messages.len(), 2),
            3
        );
        assert_eq!(
            resolve_native_entry_scan_depth(Some(99), &cfg, scan.messages.len(), 5),
            scan.messages.len()
        );
        assert_eq!(
            resolve_native_entry_scan_depth(None, &cfg, scan.messages.len(), usize::MAX),
            scan.messages.len()
        );

        // 2. Verify exact haystack + lowercase construction for each window configuration.
        let (h_global, hl_global) = build_native_entry_scan_haystack(2, 0, &scan);
        assert_eq!(
            h_global,
            "Turn 3: RECENT_CHAT_TOKEN spoken just now.\n[ExtensionPrompt] EXT_SCAN_BEACON active."
        );
        assert_eq!(hl_global, h_global.to_lowercase());
        assert!(!h_global.contains("MID_SIGNAL"));
        assert!(!h_global.contains("OLD_RELIC"));

        let (h_ext_only, hl_ext_only) = build_native_entry_scan_haystack(1, 0, &scan);
        assert_eq!(h_ext_only, "[ExtensionPrompt] EXT_SCAN_BEACON active.");
        assert_eq!(hl_ext_only, h_ext_only.to_lowercase());

        let mask_persona_char_scenario =
            MATCH_SOURCE_PERSONA_DESC | MATCH_SOURCE_CHAR_DESC | MATCH_SOURCE_SCENARIO;
        let (h_sources_only, hl_sources_only) =
            build_native_entry_scan_haystack(0, mask_persona_char_scenario, &scan);
        assert_eq!(
            h_sources_only,
            "Persona: SILVER_ALCHEMIST\nCharDesc: CLOCKWORK_ARCHIVIST\nScenario: SUNKEN_LIBRARY"
        );
        assert_eq!(hl_sources_only, h_sources_only.to_lowercase());
        assert!(!h_sources_only.contains("EXT_SCAN_BEACON"));

        let mask_other_sources = MATCH_SOURCE_CHAR_PERSONALITY
            | MATCH_SOURCE_CHAR_DEPTH_PROMPT
            | MATCH_SOURCE_CREATOR_NOTES;
        let (h_combined, hl_combined) =
            build_native_entry_scan_haystack(1, mask_other_sources, &scan);
        assert_eq!(
            h_combined,
            "[ExtensionPrompt] EXT_SCAN_BEACON active.\nCharPersonality: STOIC_OBSERVER\nCharDepth: MIDNIGHT_BELL\nCreatorNotes: VAULT_BLUEPRINT"
        );
        assert_eq!(hl_combined, h_combined.to_lowercase());

        // 3. Verify 100% activation parity with `evaluate_green_light` across all entry variants.
        // Global depth=2 covers Turn 3 + ExtensionPrompt, excluding Turn 1 & Turn 2.
        let global_recent_hit = make_entry(1, &["RECENT_CHAT_TOKEN"], "Global depth hits recent.");
        let global_ext_hit = make_entry(2, &["EXT_SCAN_BEACON"], "Global depth hits ext prompt.");
        let global_mid_miss = make_entry(3, &["MID_SIGNAL"], "Global depth misses Turn 2.");

        // Entry-level `scan_depth = Some(1)` narrows to ExtensionPrompt only.
        let mut override_narrow_miss =
            make_entry(4, &["RECENT_CHAT_TOKEN"], "Override depth=1 misses Turn 3.");
        override_narrow_miss.scan_depth = Some(1);
        let mut override_narrow_ext_hit =
            make_entry(5, &["EXT_SCAN_BEACON"], "Override depth=1 hits ext prompt.");
        override_narrow_ext_hit.scan_depth = Some(1);

        // Entry-level `scan_depth = Some(4)` widens to include Turn 1.
        let mut override_wide_hit = make_entry(6, &["OLD_RELIC"], "Override depth=4 hits Turn 1.");
        override_wide_hit.scan_depth = Some(4);

        // Entry-level `scan_depth = Some(0)` scans no messages, only enabled match_sources_mask.
        let mut depth_zero_msg_miss = make_entry(7, &["EXT_SCAN_BEACON"], "Depth=0 misses msgs.");
        depth_zero_msg_miss.scan_depth = Some(0);

        let mut depth_zero_sources_hit = make_entry(
            8,
            &["SILVER_ALCHEMIST"],
            "Depth=0 hits persona + scenario via selective AndAll.",
        );
        depth_zero_sources_hit.scan_depth = Some(0);
        depth_zero_sources_hit.match_sources_mask = mask_persona_char_scenario;
        depth_zero_sources_hit.selective = true;
        depth_zero_sources_hit.selective_logic = SelectiveLogic::AndAll;
        depth_zero_sources_hit.secondary_keys =
            vec!["CLOCKWORK_ARCHIVIST".into(), "SUNKEN_LIBRARY".into()];

        // Unmasked persona/scenario fields must NOT match.
        let unmasked_persona_miss =
            make_entry(9, &["SILVER_ALCHEMIST"], "Mask=0 must not scan persona.");

        // Combined window: scan-enabled extension prompt + personality/depth/creator notes.
        let mut combined_mask_hit = make_entry(10, &["MIDNIGHT_BELL"], "Hits char depth prompt.");
        combined_mask_hit.scan_depth = Some(1);
        combined_mask_hit.match_sources_mask = mask_other_sources;
        combined_mask_hit.selective = true;
        combined_mask_hit.selective_logic = SelectiveLogic::AndAll;
        combined_mask_hit.secondary_keys = vec![
            "EXT_SCAN_BEACON".into(),
            "STOIC_OBSERVER".into(),
            "VAULT_BLUEPRINT".into(),
        ];

        let candidates: Vec<GreenLightCandidate> = [
            global_recent_hit,
            global_ext_hit,
            global_mid_miss,
            override_narrow_miss,
            override_narrow_ext_hit,
            override_wide_hit,
            depth_zero_msg_miss,
            depth_zero_sources_hit,
            unmasked_persona_miss,
            combined_mask_hit,
        ]
        .into_iter()
        .map(|entry| GreenLightCandidate {
            scope: WorldBookScope::Global,
            book_rank: 0,
            entry,
        })
        .collect();

        let macros = MacroEngine::default();
        let green_out = evaluate_green_light(&candidates, &scan, &cfg, &macros);
        let green_uids: Vec<i64> = green_out
            .hits
            .iter()
            .map(|h| candidates[h.candidate_index].entry.uid)
            .collect();

        let mut helper_uids = Vec::new();
        let mut regex_cache = HashMap::new();
        let mut diagnostics = Vec::new();
        for cand in &candidates {
            let entry = &cand.entry;
            let depth =
                resolve_native_entry_scan_depth(entry.scan_depth, &cfg, scan.messages.len(), 0);
            let (haystack, haystack_lower) =
                build_native_entry_scan_haystack(depth, entry.match_sources_mask, &scan);
            if haystack.is_empty() {
                continue;
            }
            let case_sensitive = entry.case_sensitive.unwrap_or(cfg.case_sensitive);
            let whole_words = entry.match_whole_words.unwrap_or(cfg.match_whole_words);
            let primary_hit = entry.keys.iter().any(|key| {
                match_single_world_key(
                    key,
                    &haystack,
                    &haystack_lower,
                    case_sensitive,
                    whole_words,
                    &mut regex_cache,
                    &mut diagnostics,
                )
            });
            if primary_hit
                && entry_passes_secondary_selective_gate(
                    entry,
                    &haystack,
                    &haystack_lower,
                    &cfg,
                    &macros,
                    &mut regex_cache,
                    &mut diagnostics,
                )
            {
                helper_uids.push(entry.uid);
            }
        }

        assert_eq!(helper_uids, vec![1, 2, 5, 6, 8, 10]);
        assert_eq!(green_uids, helper_uids);
        assert!(diagnostics.is_empty());
    }

    #[test]
    fn constant_activation_guards_ignore_delay_and_cooldown_matching_pass_zero() {
        use crate::models::world_info::WorldEntryCharacterFilter;

        let mut constant_with_delay = make_entry(1, &[], "Always active blue-light rule.");
        constant_with_delay.constant = true;
        constant_with_delay.delay = Some(10);
        constant_with_delay.cooldown = Some(5);

        let mut scan = GreenLightScanContext {
            messages: vec!["Opening turn.".into()],
            total_chat_messages: 1,
            character_name: Some("阿米娅".into()),
            ..Default::default()
        };
        scan.timed_state
            .cooldown
            .insert(constant_with_delay.timed_key(), 4);
        let cfg = GreenLightConfig::default();

        assert!(entry_passes_constant_activation_guards(
            &constant_with_delay,
            &scan,
            &cfg,
            false
        ));

        let candidates = vec![GreenLightCandidate {
            scope: WorldBookScope::Global,
            book_rank: 0,
            entry: constant_with_delay.clone(),
        }];
        let out = evaluate_green_light(&candidates, &scan, &cfg, &MacroEngine::default());
        assert_eq!(out.hits.len(), 1);
        assert_eq!(out.hits[0].reason, GreenLightHitReason::Constant);

        // `triggers` and `character_filter` block unless forced, while `disabled` / `@@dont_activate`
        // always block even when forced.
        let mut filtered = constant_with_delay.clone();
        filtered.triggers = vec!["swipe".into()];
        assert!(!entry_passes_constant_activation_guards(
            &filtered, &scan, &cfg, false
        ));
        assert!(entry_passes_constant_activation_guards(
            &filtered, &scan, &cfg, true
        ));

        filtered.triggers.clear();
        filtered.character_filter = Some(WorldEntryCharacterFilter {
            is_exclude: true,
            names: vec!["阿米娅".into()],
            tags: Vec::new(),
        });
        assert!(!entry_passes_constant_activation_guards(
            &filtered, &scan, &cfg, false
        ));
        assert!(entry_passes_constant_activation_guards(
            &filtered, &scan, &cfg, true
        ));

        filtered.character_filter = None;
        filtered.decorators = vec!["@@DONT_ACTIVATE".into()];
        assert!(!entry_passes_constant_activation_guards(
            &filtered, &scan, &cfg, true
        ));

        filtered.decorators.clear();
        filtered.disabled = true;
        assert!(!entry_passes_constant_activation_guards(
            &filtered, &scan, &cfg, true
        ));
    }

    #[test]
    fn probability_roll_helper_matches_evaluate_green_light_gating() {
        let cfg = GreenLightConfig {
            deterministic_seed: 42,
            ..Default::default()
        };

        let mut zero_prob = make_entry(1, &["dragon"], "Never rolls.");
        zero_prob.use_probability = true;
        zero_prob.probability = 0;
        assert!(!entry_passes_probability_roll(&zero_prob, &cfg));

        let mut disabled_prob = make_entry(2, &["dragon"], "Probability disabled.");
        disabled_prob.use_probability = false;
        disabled_prob.probability = 0;
        assert!(entry_passes_probability_roll(&disabled_prob, &cfg));

        let mut full_prob = make_entry(3, &["dragon"], "Always rolls.");
        full_prob.use_probability = true;
        full_prob.probability = 100;
        assert!(entry_passes_probability_roll(&full_prob, &cfg));

        let mut partial_prob = make_entry(4, &["dragon"], "Deterministic seeded roll.");
        partial_prob.use_probability = true;
        partial_prob.probability = 50;
        let expected_partial = entry_passes_probability_roll(&partial_prob, &cfg);

        let candidates: Vec<GreenLightCandidate> =
            [zero_prob, disabled_prob, full_prob, partial_prob]
                .into_iter()
                .map(|entry| GreenLightCandidate {
                    scope: WorldBookScope::Global,
                    book_rank: 0,
                    entry,
                })
                .collect();

        let scan = GreenLightScanContext {
            messages: vec!["A dragon descended.".into()],
            total_chat_messages: 1,
            ..Default::default()
        };
        let out = evaluate_green_light(&candidates, &scan, &cfg, &MacroEngine::default());
        let hit_uids: HashSet<i64> = out
            .hits
            .iter()
            .map(|h| candidates[h.candidate_index].entry.uid)
            .collect();

        assert!(!hit_uids.contains(&1));
        assert!(hit_uids.contains(&2));
        assert!(hit_uids.contains(&3));
        assert_eq!(hit_uids.contains(&4), expected_partial);
    }
}
