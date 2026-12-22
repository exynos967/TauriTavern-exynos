use std::collections::{BTreeMap, HashMap, HashSet};

use regex::RegexBuilder;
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
        if entry.disabled {
            continue;
        }
        if has_decorator(entry, "@@dont_activate") {
            continue;
        }

        let is_forced = !config.forced_refs.is_empty()
            && config
                .forced_refs
                .contains(&(entry.book_name.clone(), entry.uid.to_string()));
        if !is_forced
            && (!passes_triggers(entry, &config.generation_type)
                || !passes_character_filter(entry, scan))
        {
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
        let is_decorator = has_decorator(entry, "@@activate");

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
            let mut step_matched = Vec::<(usize, usize, Vec<String>)>::new();

            for &idx in &order {
                if activated_indices.contains(&idx) {
                    continue;
                }
                let entry = &candidates[idx].entry;
                if entry.disabled || entry.constant || has_decorator(entry, "@@dont_activate") {
                    continue;
                }
                if !passes_triggers(entry, &config.generation_type)
                    || !passes_character_filter(entry, scan)
                {
                    continue;
                }
                if let Some(delay) = entry.delay
                    && delay > 0
                    && scan.total_chat_messages < delay as usize
                {
                    continue;
                }
                let timed_key = entry.timed_key();
                if scan
                    .timed_state
                    .cooldown
                    .get(&timed_key)
                    .copied()
                    .unwrap_or(0)
                    > 0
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

                let haystack = build_scan_haystack(
                    entry,
                    scan,
                    config,
                    depth_skew,
                    step,
                    &step_recursion_buffer,
                );
                if haystack.is_empty() {
                    continue;
                }

                match match_entry_keys(entry, &haystack, config, macros, &mut diagnostics) {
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
                if entry.use_probability && entry.probability < 100 {
                    if entry.probability <= 0 {
                        continue;
                    }
                    let roll = deterministic_percent(
                        config.deterministic_seed,
                        &entry.book_name,
                        entry.uid,
                        "prob",
                    );
                    if roll >= entry.probability as u32 {
                        continue;
                    }
                }

                activated_indices.insert(idx);
                if !entry.inclusion_group.is_empty() {
                    activated_groups.insert(entry.inclusion_group.clone());
                }
                if !entry.prevent_recursion {
                    next_recursion_additions.push('\n');
                    next_recursion_additions.push_str(&entry.content);
                }
                hits.push(GreenLightHit {
                    candidate_index: idx,
                    reason: if step == 0 {
                        GreenLightHitReason::KeywordDirect
                    } else {
                        GreenLightHitReason::KeywordRecursive
                    },
                    match_score: score,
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

    let next_timed_state = compute_next_timed_state(candidates, &hits, &scan.timed_state);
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

fn build_scan_haystack(
    entry: &WorldEntry,
    scan: &GreenLightScanContext,
    config: &GreenLightConfig,
    depth_skew: usize,
    step: usize,
    recursion_buffer: &str,
) -> String {
    if step > 0 {
        return recursion_buffer.to_owned();
    }
    let depth = entry
        .scan_depth
        .filter(|&d| d >= 0)
        .map(|d| d as usize)
        .unwrap_or(config.scan_depth)
        .saturating_add(depth_skew);

    let mut parts = Vec::<&str>::new();
    if depth > 0 && !scan.messages.is_empty() {
        let start = scan.messages.len().saturating_sub(depth);
        for msg in &scan.messages[start..] {
            if !msg.is_empty() {
                parts.push(msg.as_str());
            }
        }
    }

    let mask = entry.match_sources_mask;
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
    config: &GreenLightConfig,
    macros: &MacroEngine,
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
            case_sensitive,
            whole_words,
            diagnostics,
        ) {
            primary_hits.push(expanded);
        }
    }
    if primary_hits.is_empty() {
        return None;
    }

    if !entry.selective || entry.secondary_keys.is_empty() {
        let score = primary_hits.len();
        return Some((score, primary_hits));
    }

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
            case_sensitive,
            whole_words,
            diagnostics,
        ) {
            secondary_hits.push(expanded);
        }
    }

    if secondary_total == 0 {
        let score = primary_hits.len();
        return Some((score, primary_hits));
    }

    let passed = match entry.selective_logic {
        SelectiveLogic::AndAny => !secondary_hits.is_empty(),
        SelectiveLogic::NotAll => secondary_hits.len() < secondary_total,
        SelectiveLogic::NotAny => secondary_hits.is_empty(),
        SelectiveLogic::AndAll => secondary_hits.len() == secondary_total,
    };

    if !passed {
        return None;
    }

    let score = primary_hits.len() + secondary_hits.len();
    primary_hits.extend(secondary_hits);
    Some((score, primary_hits))
}

fn expand_key(raw_key: &str, macros: &MacroEngine) -> String {
    macros
        .render(raw_key, MAX_EXPANDED_TEXT_BYTES)
        .map(|cow| cow.trim().to_owned())
        .unwrap_or_else(|_| raw_key.trim().to_owned())
}

fn key_matches(
    key: &str,
    haystack: &str,
    case_sensitive: bool,
    whole_words: bool,
    diagnostics: &mut Vec<String>,
) -> bool {
    if let Some((pattern, flags)) = parse_js_regex_literal(key) {
        let mut builder = RegexBuilder::new(pattern);
        builder.case_insensitive(flags.contains('i'));
        builder.multi_line(flags.contains('m'));
        builder.dot_matches_new_line(flags.contains('s'));
        builder.size_limit(1 << 20);
        return match builder.build() {
            Ok(re) => re.is_match(haystack),
            Err(err) => {
                diagnostics.push(format!("Invalid worldinfo regex '{key}': {err}"));
                false
            }
        };
    }

    let (needle, target) = if case_sensitive {
        (key.to_owned(), haystack.to_owned())
    } else {
        (key.to_lowercase(), haystack.to_lowercase())
    };

    if !whole_words || contains_cjk(&needle) {
        return target.contains(&needle);
    }

    // Whole-word matching for Latin/numeric keys.
    let mut search_from = 0usize;
    while let Some(pos) = target[search_from..].find(&needle) {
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

fn compute_next_timed_state(
    candidates: &[GreenLightCandidate],
    hits: &[GreenLightHit],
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

    // Apply sticky/cooldown timers from newly activated entries.
    for hit in hits {
        let entry = &candidates[hit.candidate_index].entry;
        let key = entry.timed_key();
        if hit.reason != GreenLightHitReason::Sticky
            && let Some(sticky) = entry.sticky
            && sticky > 0
        {
            next_sticky.insert(key.clone(), sticky);
        }
        if hit.reason != GreenLightHitReason::Sticky
            && let Some(cooldown) = entry.cooldown
            && cooldown > 0
        {
            next_cooldown.insert(key, cooldown);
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
}
