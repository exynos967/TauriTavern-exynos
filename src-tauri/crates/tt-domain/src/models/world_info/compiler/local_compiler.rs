//! Deterministic local heuristic compiler for WorldInfo entries.
//!
//! Splits long entries into non-overlapping UTF-8 byte spans at structural boundaries,
//! classifies facets/slots/exclusive groups, extracts core cards and knowledge triples,
//! deduplicates overlapping skill directives, and builds book manifests.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::ambiguity::{
    AcuSkillMeta, KeyQuality, classify_key, compute_entry_compile_fingerprint,
    count_imperative_directive_lines, detect_entry_role_and_audience, has_dynamic_ejs_logic,
    has_explicit_declarative_lore_prefix, has_structured_mechanics_pattern,
    is_compact_behavioral_turn_constraint, is_entity_profile_entry, parse_acu_skill_meta,
    parse_explicit_execution_policy, split_compound_world_key, strip_acu_meta_comment,
};
use super::ir::{
    CompiledBookManifest, CompiledEntryBundle, CompiledEntryRecord, CompiledTriple, CompiledUnit,
    CompilerSourceMode, DIRECT_LORE_DOMAIN_SLOT, EntryAudience, EntryExecutionPolicy,
    EntrySemanticRole, TripleViewKind, UnitKind, WORLD_IR_VERSION,
};
use crate::models::world_info::WorldEntry;
use crate::models::world_info::distill::{
    build_l1_card, estimate_tokens_fast, sha256_hex, truncate_to_token_budget,
};

const LONG_ENTRY_SPLIT_TOKENS: usize = 650;
const TARGET_UNIT_MIN_TOKENS: usize = 250;
const TARGET_UNIT_MAX_TOKENS: usize = 750;
const MIN_HEADER_SECTION_STUB_TOKENS: usize = 35;
const CORE_CARD_MAX_TOKENS: usize = 220;
const COMPACT_TEXT_MAX_TOKENS: usize = 220;
const SKILL_DEDUP_JACCARD_THRESHOLD: f32 = 0.55;
const MAX_KEY_TRIGGER_INTENTS: usize = 6;
const MAX_TRIGGER_INTENTS: usize = 10;
const STRUCTURED_RULE_METADATA_SCAN_LINES: usize = 12;
const DYNAMIC_EJS_RUNTIME_MARKER: &str = "[动态 EJS 模板：需运行时按当前状态求值]";

/// Minimum foreground non-asset entry count required for book-level statistical sensory-pack
/// propagation.
pub const BOOK_SENSORY_PROPAGATION_MIN_ENTRIES: usize = 3;

/// Minimum ratio of foreground `sensory_craft` entries required for book-level statistical
/// sensory-pack propagation (`3 / 5 = 0.6`).
pub const BOOK_SENSORY_PROPAGATION_MIN_RATIO: f32 = 0.6;

#[derive(Debug, Clone)]
struct RawSpan {
    heading: Option<String>,
    byte_start: usize,
    byte_end: usize,
}

/// Compiles a single `WorldEntry` deterministically using local heuristics (or ACU metadata when
/// embedded in `entry.comment`).
///
/// Entries classified as `SystemOnly`, `BackgroundUpdaterOnly`, `AssetComponent`, or guarded by an
/// external SQL predicate emit only a `CompiledEntryRecord` with empty units and triples so no
/// indexing budget is wasted.
pub fn compile_entry_locally(entry: &WorldEntry, now_ms: i64) -> CompiledEntryBundle {
    let content_sha256 = if entry.content_sha256.is_empty() {
        sha256_hex(&entry.content)
    } else {
        entry.content_sha256.clone()
    };
    let input_fingerprint = compute_entry_compile_fingerprint(entry);
    let entry_requires_runtime_eval = has_dynamic_ejs_logic(&entry.content);
    let entry_cf_prefix_end = if entry_requires_runtime_eval {
        resolve_entry_control_flow_prefix_end(&entry.content)
    } else {
        None
    };

    let explicit_policy = parse_explicit_execution_policy(entry);
    let compact_turn_constraint =
        explicit_policy.is_none() && is_compact_behavioral_turn_constraint(entry);
    let (role_kind, audience, guarded_external_predicate) = detect_entry_role_and_audience(entry);
    let acu_meta = if role_kind == EntrySemanticRole::ProceduralSkill {
        parse_acu_skill_meta(&entry.comment)
    } else {
        None
    };
    let compiler_mode = if acu_meta.is_some() {
        CompilerSourceMode::AcuImported
    } else {
        CompilerSourceMode::LocalHeuristic
    };

    let cleaned_comment = strip_acu_meta_comment(&entry.comment);
    let entity_name = resolve_canonical_subject(entry);
    let disambiguation_hints = build_disambiguation_hints(entry, &entity_name, entry_cf_prefix_end);

    let skip_indexing = matches!(
        audience,
        EntryAudience::SystemOnly | EntryAudience::BackgroundUpdaterOnly
    ) || role_kind == EntrySemanticRole::AssetComponent
        || guarded_external_predicate.is_some();

    if skip_indexing || entry.content.trim().is_empty() {
        let core_card = if let Some(ref meta) = acu_meta {
            build_acu_core_card(&entity_name, meta)
        } else {
            String::new()
        };
        return CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: entry.book_name.clone(),
                uid: entry.uid,
                content_sha256,
                input_fingerprint,
                ir_version: WORLD_IR_VERSION,
                role_kind,
                audience,
                compiler_mode,
                core_card,
                disambiguation_hints,
                guarded_external_predicate,
                requires_runtime_eval: entry_requires_runtime_eval,
                compiled_at_ms: now_ms,
            },
            units: Vec::new(),
            triples: Vec::new(),
        };
    }

    let raw_spans = split_entry_content(&entry.content);
    let unit_kind = unit_kind_for_role(role_kind);
    let mut units = Vec::<CompiledUnit>::with_capacity(raw_spans.len());

    for (idx, span) in raw_spans.iter().enumerate() {
        let Some(slice) = entry.content.get(span.byte_start..span.byte_end) else {
            continue;
        };
        let (safe_heading, safe_slice, compact_text) = if let Some(prefix_end) = entry_cf_prefix_end
        {
            let (safe_prefix, safe_heading) =
                safe_static_prefix_for_unit(&entry.content, span, idx, prefix_end);
            let compact = build_safe_dynamic_ejs_summary_from_prefix(
                safe_prefix,
                safe_heading,
                acu_meta.as_ref(),
                COMPACT_TEXT_MAX_TOKENS,
            );
            (safe_heading, safe_prefix, compact)
        } else {
            let compact = compact_unit_text(slice, span.heading.as_deref(), acu_meta.as_ref());
            (span.heading.as_deref(), slice, compact)
        };
        let facet = if explicit_policy == Some(EntryExecutionPolicy::MandatoryConstraint)
            || compact_turn_constraint
        {
            "contract"
        } else if explicit_policy == Some(EntryExecutionPolicy::MechanicsRule) {
            "mechanics"
        } else if explicit_policy == Some(EntryExecutionPolicy::StyleExample) {
            "style_rule"
        } else {
            classify_unit_facet(
                unit_kind,
                &entry.book_name,
                &cleaned_comment,
                safe_heading,
                safe_slice,
                idx,
            )
        };
        let (mut domain_slot, exclusive_group) =
            classify_domain_slot_and_group(unit_kind, facet, &entry.inclusion_group);
        if explicit_policy == Some(EntryExecutionPolicy::DirectLore)
            && unit_kind == UnitKind::EntityFacet
        {
            domain_slot = DIRECT_LORE_DOMAIN_SLOT.to_string();
        }
        let title = build_unit_title(&entity_name, safe_heading, facet, idx, raw_spans.len());
        let activation_condition =
            build_activation_condition(unit_kind, facet, &entity_name, acu_meta.as_ref());
        let termination_condition = build_termination_condition(unit_kind, facet);
        let trigger_intents = build_trigger_intents(unit_kind, facet, &entry.keys, safe_slice);
        let token_count = estimate_tokens_fast(slice);
        // Any split chunk of a dynamic EJS entry must inherit entry-level runtime evaluation
        // protection so pure-prose middle spans inside conditional blocks cannot bypass gating.
        let unit_requires_runtime_eval =
            entry_requires_runtime_eval || has_dynamic_ejs_logic(slice);
        let unit_id = format!("{}#{}#u{:02}:{}", entry.book_name, entry.uid, idx, facet);

        units.push(CompiledUnit {
            unit_id,
            book_name: entry.book_name.clone(),
            uid: entry.uid,
            content_sha256: content_sha256.clone(),
            unit_kind,
            facet: facet.to_string(),
            domain_slot,
            exclusive_group,
            title,
            compact_text,
            activation_condition,
            termination_condition,
            trigger_intents,
            byte_start: span.byte_start,
            byte_end: span.byte_end,
            token_count,
            requires_runtime_eval: unit_requires_runtime_eval,
        });
    }

    let core_card = build_core_card(entry, &entity_name, &units, acu_meta.as_ref());
    let triples = extract_triples(entry, &entity_name, &units, entry_cf_prefix_end);

    CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: entry.book_name.clone(),
            uid: entry.uid,
            content_sha256,
            input_fingerprint,
            ir_version: WORLD_IR_VERSION,
            role_kind,
            audience,
            compiler_mode,
            core_card,
            disambiguation_hints,
            guarded_external_predicate,
            requires_runtime_eval: entry_requires_runtime_eval,
            compiled_at_ms: now_ms,
        },
        units,
        triples,
    }
}

/// MemFolder RecordFolder-style deduplication merging near-duplicate `SkillDirective` units
/// within the same `domain_slot` (normalized char 3-gram Jaccard >= 0.55) while preserving
/// the highest-information representative.
///
/// Non-`SkillDirective` units are preserved unchanged in their original relative order.
pub fn deduplicate_skill_units(units: Vec<CompiledUnit>) -> Vec<CompiledUnit> {
    if units.len() <= 1 {
        return units;
    }

    // Group skill directive indices by `domain_slot`.
    let mut skill_slots = BTreeMap::<String, Vec<usize>>::new();
    for (idx, unit) in units.iter().enumerate() {
        if unit.unit_kind == UnitKind::SkillDirective {
            skill_slots
                .entry(unit.domain_slot.clone())
                .or_default()
                .push(idx);
        }
    }

    if skill_slots.is_empty() {
        return units;
    }

    // Precompute normalized char 3-grams for all skill directive units.
    let mut trigrams = HashMap::<usize, (String, HashSet<[char; 3]>)>::new();
    for indices in skill_slots.values() {
        for &idx in indices {
            let norm = normalize_for_similarity(&units[idx].compact_text);
            let grams = char_trigrams(&norm);
            trigrams.insert(idx, (norm, grams));
        }
    }

    let mut keep = vec![true; units.len()];
    let mut merged_intents = HashMap::<usize, BTreeSet<String>>::new();

    for indices in skill_slots.values() {
        if indices.len() <= 1 {
            continue;
        }
        // Rank candidates by information richness descending so the highest-information
        // representative is always admitted first (order-independent and deterministic).
        let mut ranked = indices.clone();
        ranked.sort_by(|&a, &b| {
            let a_info = trigrams[&a].1.len();
            let b_info = trigrams[&b].1.len();
            b_info
                .cmp(&a_info)
                .then_with(|| units[b].token_count.cmp(&units[a].token_count))
                .then_with(|| {
                    units[b]
                        .compact_text
                        .chars()
                        .count()
                        .cmp(&units[a].compact_text.chars().count())
                })
                .then_with(|| units[a].unit_id.cmp(&units[b].unit_id))
        });

        let mut admitted = Vec::<usize>::new();
        for idx in ranked {
            let (norm_cand, grams_cand) = &trigrams[&idx];
            let duplicate_of = admitted.iter().copied().find(|&rep| {
                let (norm_rep, grams_rep) = &trigrams[&rep];
                trigram_jaccard_from_sets(norm_cand, grams_cand, norm_rep, grams_rep)
                    >= SKILL_DEDUP_JACCARD_THRESHOLD
            });

            if let Some(rep_idx) = duplicate_of {
                keep[idx] = false;
                let entry_set = merged_intents.entry(rep_idx).or_default();
                for intent in &units[idx].trigger_intents {
                    entry_set.insert(intent.clone());
                }
            } else {
                admitted.push(idx);
            }
        }
    }

    let mut output = Vec::with_capacity(units.len());
    for (idx, mut unit) in units.into_iter().enumerate() {
        if !keep[idx] {
            continue;
        }
        if let Some(extra_intents) = merged_intents.remove(&idx) {
            let mut existing: HashSet<String> = unit.trigger_intents.iter().cloned().collect();
            for intent in extra_intents {
                if existing.insert(intent.clone()) {
                    unit.trigger_intents.push(intent);
                }
            }
        }
        output.push(unit);
    }
    output
}

/// Returns `true` when `bundle` is a foreground `ProceduralSkill` entry whose dominant skill
/// slot is `"sensory_craft"`.
pub fn is_sensory_craft_entry_bundle(bundle: &CompiledEntryBundle) -> bool {
    bundle.entry.audience == EntryAudience::Foreground
        && bundle.entry.role_kind == EntrySemanticRole::ProceduralSkill
        && dominant_skill_slot(&bundle.units) == Some("sensory_craft")
}

/// Applies book-level sensory-pack propagation to a single compiled entry bundle in place,
/// promoting ambiguous foreground `DeclarativeEntity` entries into `ProceduralSkill` /
/// `sensory_craft` while keeping every triple's `unit_id` remapped and valid.
///
/// Entries carrying an explicit `@@policy:` override, explicit entity profile structure, or
/// explicit declarative lore prefix are preserved untouched.
pub fn apply_sensory_pack_propagation_to_bundle(
    entry: &WorldEntry,
    bundle: &mut CompiledEntryBundle,
) {
    if bundle.entry.audience != EntryAudience::Foreground
        || bundle.entry.role_kind != EntrySemanticRole::DeclarativeEntity
        || bundle.units.is_empty()
        || parse_explicit_execution_policy(entry).is_some()
        || is_entity_profile_entry(entry)
    {
        return;
    }
    let cleaned_comment_lower = strip_acu_meta_comment(&entry.comment).to_lowercase();
    if has_explicit_declarative_lore_prefix(&cleaned_comment_lower) {
        return;
    }

    bundle.entry.role_kind = EntrySemanticRole::ProceduralSkill;
    let entity_name = resolve_canonical_subject(entry);
    let (domain_slot, exclusive_group) = classify_domain_slot_and_group(
        UnitKind::SkillDirective,
        "sensory_rule",
        &entry.inclusion_group,
    );
    let mut unit_id_remap = HashMap::<String, String>::with_capacity(bundle.units.len());
    let mut valid_unit_ids = HashSet::<String>::with_capacity(bundle.units.len());
    for (idx, unit) in bundle.units.iter_mut().enumerate() {
        let safe_slice = entry
            .content
            .get(unit.byte_start..unit.byte_end)
            .unwrap_or_default();
        let new_unit_id = format!("{}#{}#u{:02}:sensory_rule", entry.book_name, entry.uid, idx);
        let old_unit_id = std::mem::replace(&mut unit.unit_id, new_unit_id);
        valid_unit_ids.insert(unit.unit_id.clone());
        unit_id_remap.insert(old_unit_id, unit.unit_id.clone());
        unit.unit_kind = UnitKind::SkillDirective;
        unit.facet = "sensory_rule".to_string();
        unit.domain_slot = domain_slot.clone();
        unit.exclusive_group = exclusive_group.clone();
        unit.activation_condition = build_activation_condition(
            UnitKind::SkillDirective,
            "sensory_rule",
            &entity_name,
            None,
        );
        unit.termination_condition =
            build_termination_condition(UnitKind::SkillDirective, "sensory_rule");
        unit.trigger_intents = build_trigger_intents(
            UnitKind::SkillDirective,
            "sensory_rule",
            &entry.keys,
            safe_slice,
        );
    }
    bundle.triples.retain_mut(|triple| {
        if let Some(new_id) = unit_id_remap.get(&triple.unit_id) {
            triple.unit_id = new_id.clone();
            true
        } else {
            valid_unit_ids.contains(&triple.unit_id)
        }
    });
    debug_assert!(
        bundle
            .triples
            .iter()
            .all(|triple| valid_unit_ids.contains(&triple.unit_id))
    );
}

/// Compiles all entries of a WorldInfo book locally with book-level statistical classification
/// propagation and synthesizes its `CompiledBookManifest`.
///
/// When a clear majority of a book's foreground entries are sensory/descriptive skill templates
/// (or the book title matches generic sensory/craft meta-cues), remaining ambiguous non-profile,
/// non-explicit-lore foreground entries in the same book inherit `ProceduralSkill` /
/// `sensory_craft` without hardcoding any specific user book names.
pub fn compile_book_locally(
    book_name: &str,
    revision: i64,
    entries: &[WorldEntry],
    now_ms: i64,
) -> (Vec<CompiledEntryBundle>, CompiledBookManifest) {
    let mut bundles: Vec<CompiledEntryBundle> = entries
        .iter()
        .map(|entry| compile_entry_locally(entry, now_ms))
        .collect();

    let mut fg_total = 0usize;
    let mut sensory_fg_count = 0usize;
    for bundle in &bundles {
        if bundle.entry.audience == EntryAudience::Foreground
            && bundle.entry.role_kind != EntrySemanticRole::AssetComponent
        {
            fg_total += 1;
            if is_sensory_craft_entry_bundle(bundle) {
                sensory_fg_count += 1;
            }
        }
    }

    let book_lower = book_name.to_lowercase();
    let sensory_majority = fg_total >= BOOK_SENSORY_PROPAGATION_MIN_ENTRIES
        && (sensory_fg_count as f32 / fg_total as f32) >= BOOK_SENSORY_PROPAGATION_MIN_RATIO;
    let sensory_book_meta =
        matches_any(&book_lower, SENSORY_BOOK_CUES) && fg_total > 0 && sensory_fg_count > 0;

    if sensory_majority || sensory_book_meta {
        for (entry, bundle) in entries.iter().zip(bundles.iter_mut()) {
            apply_sensory_pack_propagation_to_bundle(entry, bundle);
        }
    }

    let manifest = build_book_manifest(book_name, revision, &bundles, now_ms);
    (bundles, manifest)
}

fn dominant_skill_slot(units: &[CompiledUnit]) -> Option<&'static str> {
    let mut sensory = 0usize;
    let mut prose = 0usize;
    let mut mechanics = 0usize;
    for unit in units {
        if unit.unit_kind != UnitKind::SkillDirective {
            continue;
        }
        match unit.domain_slot.as_str() {
            "sensory_craft" => sensory += 1,
            "gameplay_mechanics" | "turn_contract" => mechanics += 1,
            "prose_style" => prose += 1,
            _ => {}
        }
    }
    if sensory == 0 && prose == 0 && mechanics == 0 {
        return None;
    }
    if sensory >= mechanics && sensory >= prose {
        Some("sensory_craft")
    } else if mechanics >= prose {
        Some("gameplay_mechanics")
    } else {
        Some("prose_style")
    }
}

/// Aggregates compiled entry bundles for a WorldInfo book into a deterministic
/// `CompiledBookManifest`.
pub fn build_book_manifest(
    book_name: &str,
    revision: i64,
    bundles: &[CompiledEntryBundle],
    now_ms: i64,
) -> CompiledBookManifest {
    let mut entity_count = 0usize;
    let mut skill_count = 0usize;
    let mut reference_count = 0usize;
    let mut executable_fg_count = 0usize;
    let mut sensory_entry_count = 0usize;
    let mut prose_entry_count = 0usize;
    let mut mechanics_entry_count = 0usize;
    let mut skill_slots_set = BTreeSet::<String>::new();
    let mut sample_titles = Vec::<String>::new();

    for bundle in bundles {
        let rec = &bundle.entry;
        if rec.audience == EntryAudience::Foreground {
            match rec.role_kind {
                EntrySemanticRole::DeclarativeEntity => entity_count += 1,
                EntrySemanticRole::ProceduralSkill => {
                    skill_count += 1;
                    match dominant_skill_slot(&bundle.units) {
                        Some("sensory_craft") => sensory_entry_count += 1,
                        Some("gameplay_mechanics") => mechanics_entry_count += 1,
                        Some("prose_style") => prose_entry_count += 1,
                        _ => {}
                    }
                }
                EntrySemanticRole::ReferenceKnowledge => reference_count += 1,
                EntrySemanticRole::Executable => executable_fg_count += 1,
                EntrySemanticRole::AssetComponent => {}
            }
        }
        for unit in &bundle.units {
            if unit.unit_kind == UnitKind::SkillDirective && !unit.domain_slot.is_empty() {
                skill_slots_set.insert(unit.domain_slot.clone());
            }
        }
        if rec.audience == EntryAudience::Foreground
            && sample_titles.len() < 8
            && let Some(first_unit) = bundle.units.first()
            && !first_unit.title.is_empty()
        {
            sample_titles.push(first_unit.title.clone());
        }
    }

    let skill_slots: Vec<String> = skill_slots_set.into_iter().collect();
    let fg_total = entity_count + skill_count + reference_count + executable_fg_count;
    let book_lower = book_name.to_lowercase();
    let book_is_sensory_meta = matches_any(&book_lower, SENSORY_BOOK_CUES);
    let book_is_prose_meta = matches_any(&book_lower, PROSE_PROFILE_CUES);
    let book_is_mechanics_meta = matches_any(&book_lower, MECHANICS_BOOK_CUES);

    let majority_sensory = fg_total > 0 && sensory_entry_count.saturating_mul(2) > fg_total;
    let majority_mechanics = fg_total > 0 && mechanics_entry_count.saturating_mul(2) > fg_total;
    let majority_prose = fg_total > 0 && prose_entry_count.saturating_mul(2) > fg_total;
    let low_entity_ratio = entity_count.saturating_mul(3) < fg_total;
    let is_hybrid = entity_count > 0
        && skill_count > 0
        && entity_count.saturating_mul(4) >= fg_total
        && skill_count.saturating_mul(4) >= fg_total;
    let skill_dominant = fg_total > 0
        && skill_count >= entity_count
        && skill_count >= reference_count
        && skill_count >= executable_fg_count;

    let book_role = if fg_total == 0 {
        "system_or_empty".to_string()
    } else if (majority_sensory && low_entity_ratio)
        || (book_is_sensory_meta && low_entity_ratio && (sensory_entry_count > 0 || skill_dominant))
    {
        "sensory_craft_pack".to_string()
    } else if is_hybrid {
        "hybrid_worldbook".to_string()
    } else if skill_dominant {
        if sensory_entry_count > 0
            && sensory_entry_count > mechanics_entry_count
            && sensory_entry_count > prose_entry_count
        {
            "sensory_craft_pack".to_string()
        } else if (majority_mechanics
            || (mechanics_entry_count > sensory_entry_count
                && mechanics_entry_count > prose_entry_count)
            || book_is_mechanics_meta)
            && mechanics_entry_count > 0
        {
            "gameplay_mechanics_pack".to_string()
        } else if (majority_prose
            || (prose_entry_count > sensory_entry_count
                && prose_entry_count > mechanics_entry_count)
            || book_is_prose_meta)
            && prose_entry_count > 0
        {
            "prose_style_pack".to_string()
        } else if book_is_sensory_meta {
            "sensory_craft_pack".to_string()
        } else {
            "procedural_skill_pack".to_string()
        }
    } else if reference_count >= entity_count
        && reference_count >= skill_count
        && reference_count >= executable_fg_count
    {
        "reference_compendium".to_string()
    } else if executable_fg_count > entity_count {
        "executable_script_pack".to_string()
    } else {
        "character_and_lore_worldbook".to_string()
    };

    let mut summary_parts = vec![format!(
        "{book_name} ({book_role}): {fg_total} foreground / {} total entries",
        bundles.len()
    )];
    if entity_count > 0 || skill_count > 0 || reference_count > 0 {
        summary_parts.push(format!(
            "entities={entity_count}, skills={skill_count}, references={reference_count}"
        ));
    }
    if !skill_slots.is_empty() {
        summary_parts.push(format!("skill_slots=[{}]", skill_slots.join(", ")));
    }
    if !sample_titles.is_empty() {
        summary_parts.push(format!("samples=[{}]", sample_titles.join("; ")));
    }
    let domain_summary = truncate_to_token_budget(&summary_parts.join(" | "), 180);

    CompiledBookManifest {
        book_name: book_name.to_string(),
        book_revision: revision,
        book_role,
        domain_summary,
        skill_slots,
        entity_count,
        compiled_entry_count: bundles.len(),
        updated_at_ms: now_ms,
    }
}

#[cfg(test)]
pub(crate) fn normalized_trigram_jaccard(a: &str, b: &str) -> f32 {
    let norm_a = normalize_for_similarity(a);
    let norm_b = normalize_for_similarity(b);
    let grams_a = char_trigrams(&norm_a);
    let grams_b = char_trigrams(&norm_b);
    trigram_jaccard_from_sets(&norm_a, &grams_a, &norm_b, &grams_b)
}

pub(crate) fn normalize_for_similarity(text: &str) -> String {
    text.chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn char_trigrams(normalized: &str) -> HashSet<[char; 3]> {
    let chars: Vec<char> = normalized.chars().collect();
    if chars.len() < 3 {
        return HashSet::new();
    }
    let mut set = HashSet::with_capacity(chars.len().saturating_sub(2));
    for window in chars.windows(3) {
        set.insert([window[0], window[1], window[2]]);
    }
    set
}

fn trigram_jaccard_from_sets(
    norm_a: &str,
    grams_a: &HashSet<[char; 3]>,
    norm_b: &str,
    grams_b: &HashSet<[char; 3]>,
) -> f32 {
    if grams_a.is_empty() || grams_b.is_empty() {
        return if !norm_a.is_empty() && norm_a == norm_b {
            1.0
        } else {
            0.0
        };
    }
    let (small, large) = if grams_a.len() <= grams_b.len() {
        (grams_a, grams_b)
    } else {
        (grams_b, grams_a)
    };
    let intersection = small.iter().filter(|g| large.contains(*g)).count();
    let union = grams_a.len() + grams_b.len() - intersection;
    if union == 0 {
        0.0
    } else {
        intersection as f32 / union as f32
    }
}

fn unit_kind_for_role(role: EntrySemanticRole) -> UnitKind {
    match role {
        EntrySemanticRole::ProceduralSkill => UnitKind::SkillDirective,
        EntrySemanticRole::ReferenceKnowledge => UnitKind::ReferenceFact,
        EntrySemanticRole::DeclarativeEntity
        | EntrySemanticRole::Executable
        | EntrySemanticRole::AssetComponent => UnitKind::EntityFacet,
    }
}

fn resolve_canonical_subject(entry: &WorldEntry) -> String {
    let cleaned_comment = strip_acu_meta_comment(&entry.comment);
    if !cleaned_comment.is_empty() {
        return cleaned_comment;
    }
    for key in &entry.keys {
        let trimmed = key.trim();
        if !trimmed.is_empty() && !trimmed.starts_with('/') {
            return trimmed.to_string();
        }
    }
    format!("{}#{}", entry.book_name, entry.uid)
}

fn build_disambiguation_hints(
    entry: &WorldEntry,
    entity_name: &str,
    entry_cf_prefix_end: Option<usize>,
) -> Vec<String> {
    let has_ambiguous_key = entry.keys.iter().any(|raw_key| {
        let sub_keys = split_compound_world_key(raw_key);
        if sub_keys.is_empty() {
            classify_key(raw_key, 1, 1) != KeyQuality::Specific
        } else {
            sub_keys
                .into_iter()
                .any(|sub| classify_key(sub, 1, 1) != KeyQuality::Specific)
        }
    });

    if !has_ambiguous_key {
        return Vec::new();
    }

    let mut hints = Vec::<String>::new();
    let mut seen = HashSet::<String>::new();
    let mut push_hint = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 36 || hints.len() >= 8 {
            return;
        }
        let lower = trimmed.to_lowercase();
        if seen.insert(lower) {
            hints.push(trimmed.to_string());
        }
    };

    if !entry.book_name.trim().is_empty() {
        push_hint(&entry.book_name);
    }
    if classify_key(entity_name, 1, 1) == KeyQuality::Specific {
        push_hint(entity_name);
    }
    for raw_key in entry.keys.iter().chain(entry.secondary_keys.iter()) {
        for key in split_compound_world_key(raw_key) {
            if classify_key(key, 1, 1) == KeyQuality::Specific && !key.starts_with('/') {
                push_hint(key);
            }
        }
    }

    // Mine faction/affiliation/title cues from explicit structured lines in static content
    // strictly outside any conditional EJS control flow.
    let content_for_hints = match entry_cf_prefix_end {
        Some(prefix_end) => entry.content.get(..prefix_end).unwrap_or_default(),
        None => entry.content.as_str(),
    };
    for line in content_for_hints.lines().take(60) {
        if line.contains("<%") {
            continue;
        }
        let trimmed = line.trim().trim_start_matches(['-', '*', '•', ' ']);
        if let Some((label, value)) = split_kv_line(trimmed) {
            let label_lower = label.to_lowercase();
            if matches!(
                label_lower.as_str(),
                "阵营"
                    | "势力"
                    | "所属"
                    | "归属"
                    | "组织"
                    | "称号"
                    | "代号"
                    | "职业"
                    | "种族"
                    | "faction"
                    | "affiliation"
                    | "organization"
                    | "title"
                    | "codename"
                    | "class"
            ) {
                for token in split_entity_values(value) {
                    if classify_key(&token, 1, 1) == KeyQuality::Specific {
                        push_hint(&token);
                    }
                }
            }
        }
    }

    hints
}

/// Splits `content` into non-overlapping UTF-8 byte spans.
/// Short/medium entries (`<= 650` tokens) remain a single trimmed span; long entries split at
/// top-level XML blocks, Markdown headings (`#`/`##`/`###`), `【...】` headers, top-level YAML
/// sections, or paragraph clusters.
fn split_entry_content(content: &str) -> Vec<RawSpan> {
    let Some((full_start, full_end)) = trimmed_byte_range(content, 0, content.len()) else {
        return Vec::new();
    };
    if estimate_tokens_fast(&content[full_start..full_end]) <= LONG_ENTRY_SPLIT_TOKENS {
        return vec![RawSpan {
            heading: None,
            byte_start: full_start,
            byte_end: full_end,
        }];
    }

    let (line_start, line_end) = unwrap_single_outer_xml_body(content, full_start, full_end)
        .unwrap_or((full_start, full_end));

    let structured = split_top_level_xml_blocks(content, full_start, full_end)
        .filter(|spans| spans.len() >= 2)
        .or_else(|| {
            split_standalone_tag_headers(content, line_start, line_end)
                .filter(|spans| spans.len() >= 2)
        })
        .or_else(|| {
            split_markdown_headings(content, line_start, line_end).filter(|spans| spans.len() >= 2)
        })
        .or_else(|| {
            split_bracket_headers(content, line_start, line_end).filter(|spans| spans.len() >= 2)
        })
        .or_else(|| {
            split_yaml_top_level_sections(content, line_start, line_end)
                .filter(|spans| spans.len() >= 2)
        });

    let base_spans = match structured {
        Some(spans) => spans,
        None => pack_paragraph_clusters(content, full_start, full_end, None),
    };

    // Subdivide any individual span exceeding `TARGET_UNIT_MAX_TOKENS` while maintaining
    // strict non-overlapping ascending byte offsets into `content`.
    let mut final_spans = Vec::<RawSpan>::with_capacity(base_spans.len());
    for span in base_spans {
        let Some(slice) = content.get(span.byte_start..span.byte_end) else {
            continue;
        };
        if estimate_tokens_fast(slice) <= TARGET_UNIT_MAX_TOKENS {
            final_spans.push(span);
        } else {
            let sub_spans = subdivide_oversized_span(content, &span);
            final_spans.extend(sub_spans);
        }
    }

    // Defensive invariant enforcement: drop empty/inverted spans and guarantee monotonic order.
    let mut validated = Vec::<RawSpan>::with_capacity(final_spans.len());
    let mut last_end = 0usize;
    for span in final_spans {
        if span.byte_start < span.byte_end
            && span.byte_end <= content.len()
            && span.byte_start >= last_end
            && content.is_char_boundary(span.byte_start)
            && content.is_char_boundary(span.byte_end)
        {
            last_end = span.byte_end;
            validated.push(span);
        }
    }

    if validated.is_empty() {
        validated.push(RawSpan {
            heading: None,
            byte_start: full_start,
            byte_end: full_end,
        });
    }
    validated
}

fn trimmed_byte_range(content: &str, start: usize, end: usize) -> Option<(usize, usize)> {
    let slice = content.get(start..end)?;
    let trimmed_start = slice.trim_start_matches(|ch: char| ch.is_whitespace() || ch == '\u{FEFF}');
    if trimmed_start.is_empty() {
        return None;
    }
    let lead = slice.len() - trimmed_start.len();
    let core_len = trimmed_start
        .trim_end_matches(|ch: char| ch.is_whitespace() || ch == '\u{FEFF}')
        .len();
    if core_len == 0 {
        return None;
    }
    Some((start + lead, start + lead + core_len))
}

fn unwrap_single_outer_xml_body(content: &str, start: usize, end: usize) -> Option<(usize, usize)> {
    let blocks = scan_xml_blocks(content, start, end);
    if blocks.len() != 1 {
        return None;
    }
    let only = blocks.first()?;
    let tag_name = only.heading.as_deref()?;
    unwrap_xml_element_body(content, only.byte_start, only.byte_end, tag_name)
}

fn split_top_level_xml_blocks(content: &str, start: usize, end: usize) -> Option<Vec<RawSpan>> {
    let blocks = scan_xml_blocks(content, start, end);
    let named_count = blocks.iter().filter(|b| b.heading.is_some()).count();
    if named_count >= 2 {
        return Some(blocks);
    }

    // Handle a single outer XML wrapper (e.g. `<拉菲><外貌>...</外貌><性格>...</性格></拉菲>`).
    if named_count == 1
        && blocks.len() == 1
        && let Some(only) = blocks.first()
        && let Some(tag_name) = only.heading.as_deref()
        && let Some((inner_start, inner_end)) =
            unwrap_xml_element_body(content, only.byte_start, only.byte_end, tag_name)
    {
        let inner = scan_xml_blocks(content, inner_start, inner_end);
        let inner_named = inner.iter().filter(|b| b.heading.is_some()).count();
        if inner_named >= 2 {
            return Some(inner);
        }
    }

    None
}

fn scan_xml_blocks(content: &str, region_start: usize, region_end: usize) -> Vec<RawSpan> {
    let mut spans = Vec::<RawSpan>::new();
    let mut cursor = region_start;
    let mut scan = region_start;

    while scan < region_end {
        let Some(rel_lt) = content[scan..region_end].find('<') else {
            break;
        };
        let open_pos = scan + rel_lt;
        if let Some((tag_name, open_tag_end, is_self_closing)) =
            parse_xml_open_tag(content, open_pos, region_end)
            && !is_self_closing
            && let Some(close_end) =
                find_matching_xml_close_tag(content, tag_name, open_tag_end, region_end)
        {
            if let Some((pre_start, pre_end)) = trimmed_byte_range(content, cursor, open_pos) {
                spans.push(RawSpan {
                    heading: None,
                    byte_start: pre_start,
                    byte_end: pre_end,
                });
            }
            spans.push(RawSpan {
                heading: Some(tag_name.to_string()),
                byte_start: open_pos,
                byte_end: close_end,
            });
            cursor = close_end;
            scan = close_end;
            continue;
        }
        scan = open_pos + 1;
    }

    if let Some((tail_start, tail_end)) = trimmed_byte_range(content, cursor, region_end) {
        spans.push(RawSpan {
            heading: None,
            byte_start: tail_start,
            byte_end: tail_end,
        });
    }

    spans
}

fn parse_xml_open_tag(
    content: &str,
    open_pos: usize,
    region_end: usize,
) -> Option<(&str, usize, bool)> {
    let rest = content.get(open_pos + 1..region_end)?;
    let first_ch = rest.chars().next()?;
    if !first_ch.is_alphabetic() && first_ch != '_' {
        return None;
    }

    let mut name_end_rel = 0usize;
    for (idx, ch) in rest.char_indices() {
        if ch.is_alphanumeric() || matches!(ch, '_' | '-' | ':') {
            name_end_rel = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    if name_end_rel == 0 {
        return None;
    }
    let tag_name = &rest[..name_end_rel];

    // Scan for closing `>` of the opening tag within a single line or 160 bytes.
    let after_name = &rest[name_end_rel..];
    let mut in_quote: Option<char> = None;
    let mut gt_rel = None;
    for (idx, ch) in after_name.char_indices() {
        if idx > 160 {
            break;
        }
        if let Some(q) = in_quote {
            if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => in_quote = Some(ch),
            '>' => {
                gt_rel = Some(idx);
                break;
            }
            '<' | '\n' => return None,
            _ => {}
        }
    }
    let gt_idx = gt_rel?;
    let attrs = after_name[..gt_idx].trim();
    if !attrs.is_empty() && !after_name.starts_with([' ', '\t', '/', '>']) {
        return None;
    }
    let is_self_closing = attrs.ends_with('/');
    let open_tag_end = open_pos + 1 + name_end_rel + gt_idx + 1;
    Some((tag_name, open_tag_end, is_self_closing))
}

fn find_matching_xml_close_tag(
    content: &str,
    tag_name: &str,
    search_start: usize,
    region_end: usize,
) -> Option<usize> {
    let close_needle = format!("</{tag_name}>");
    let mut depth = 1usize;
    let mut cursor = search_start;

    while cursor < region_end {
        let rel_lt = content[cursor..region_end].find('<')?;
        let pos = cursor + rel_lt;
        let tail = &content[pos..region_end];

        if tail.starts_with(&close_needle) {
            depth -= 1;
            let close_end = pos + close_needle.len();
            if depth == 0 {
                return Some(close_end);
            }
            cursor = close_end;
            continue;
        }

        if let Some((nested_name, nested_end, is_self_closing)) =
            parse_xml_open_tag(content, pos, region_end)
            && !is_self_closing
            && nested_name == tag_name
        {
            depth += 1;
            cursor = nested_end;
            continue;
        }

        cursor = pos + 1;
    }

    None
}

fn unwrap_xml_element_body(
    content: &str,
    elem_start: usize,
    elem_end: usize,
    tag_name: &str,
) -> Option<(usize, usize)> {
    let (_, open_end, is_self_closing) = parse_xml_open_tag(content, elem_start, elem_end)?;
    if is_self_closing {
        return None;
    }
    let close_needle = format!("</{tag_name}>");
    let close_start = elem_end.checked_sub(close_needle.len())?;
    if content.get(close_start..elem_end) != Some(close_needle.as_str()) {
        return None;
    }
    (open_end < close_start).then_some((open_end, close_start))
}

const IGNORED_STANDALONE_TAGS: &[&str] = &[
    "html",
    "head",
    "body",
    "main",
    "header",
    "footer",
    "nav",
    "aside",
    "article",
    "section",
    "div",
    "span",
    "p",
    "br",
    "hr",
    "ul",
    "ol",
    "li",
    "dl",
    "dt",
    "dd",
    "table",
    "thead",
    "tbody",
    "tfoot",
    "tr",
    "td",
    "th",
    "form",
    "input",
    "button",
    "select",
    "option",
    "textarea",
    "label",
    "script",
    "style",
    "link",
    "meta",
    "title",
    "img",
    "svg",
    "canvas",
    "audio",
    "video",
    "source",
    "iframe",
    "pre",
    "code",
    "blockquote",
    "details",
    "summary",
    "figure",
    "figcaption",
    "strong",
    "em",
    "small",
    "mark",
    "del",
    "ins",
    "sub",
    "sup",
    "scene_brief",
    "active_world_facts",
    "present_characters",
    "scene_craft_and_rules",
    "reference_notes",
];

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0x3040..=0x30FF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
    )
}

fn split_standalone_tag_headers(content: &str, start: usize, end: usize) -> Option<Vec<RawSpan>> {
    split_by_line_headers(content, start, end, parse_standalone_tag_header_line)
}

fn parse_standalone_tag_header_line(line: &str) -> Option<String> {
    let trimmed = line.trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{FEFF}');
    let inner = trimmed.strip_prefix('<')?.strip_suffix('>')?;
    if inner.is_empty()
        || inner.starts_with(['/', '!', '?', '%'])
        || inner.ends_with('/')
        || inner.contains(['<', '>'])
        || inner.chars().any(char::is_whitespace)
    {
        return None;
    }

    let char_count = inner.chars().count();
    if !(4..=80).contains(&char_count) {
        return None;
    }

    let first = inner.chars().next()?;
    if !first.is_alphabetic() && first != '_' {
        return None;
    }
    if !inner
        .chars()
        .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '-' | ':' | '·' | '.'))
    {
        return None;
    }

    let lower = inner.to_ascii_lowercase();
    if IGNORED_STANDALONE_TAGS.contains(&lower.as_str()) {
        return None;
    }

    let has_underscore = inner.contains('_');
    let has_cjk = inner.chars().any(is_cjk_char);
    let has_upper_module_prefix = inner.starts_with("WORLD_")
        || inner.starts_with("RULE_")
        || inner.starts_with("MODULE_")
        || inner.starts_with("SECTION_")
        || (inner
            .chars()
            .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
            && inner.chars().any(|ch| ch.is_ascii_uppercase()));

    if !(has_underscore || has_cjk || has_upper_module_prefix) {
        return None;
    }

    Some(inner.to_string())
}

fn split_markdown_headings(content: &str, start: usize, end: usize) -> Option<Vec<RawSpan>> {
    split_by_line_headers(content, start, end, parse_markdown_heading_line)
}

fn parse_markdown_heading_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=3).contains(&hashes) {
        return None;
    }
    let rest = trimmed[hashes..].trim();
    if rest.is_empty() {
        return None;
    }
    Some(rest.trim_end_matches('#').trim().to_string())
}

fn split_bracket_headers(content: &str, start: usize, end: usize) -> Option<Vec<RawSpan>> {
    split_by_line_headers(content, start, end, parse_bracket_header_line)
}

fn parse_bracket_header_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let after_open = trimmed.strip_prefix('【')?;
    let close_idx = after_open.find('】')?;
    let title = after_open[..close_idx].trim();
    if title.is_empty() || title.chars().count() > 24 {
        return None;
    }
    Some(title.to_string())
}

fn split_by_line_headers(
    content: &str,
    region_start: usize,
    region_end: usize,
    matcher: fn(&str) -> Option<String>,
) -> Option<Vec<RawSpan>> {
    let mut headers = Vec::<(usize, String)>::new();
    for (line_start, _line_end, line) in iter_line_spans(content, region_start, region_end) {
        if let Some(title) = matcher(line) {
            headers.push((line_start, title));
        }
    }
    if headers.len() < 2 {
        return None;
    }

    let mut spans = Vec::<RawSpan>::new();
    if let Some(&(first_pos, _)) = headers.first()
        && let Some((pre_start, pre_end)) = trimmed_byte_range(content, region_start, first_pos)
    {
        spans.push(RawSpan {
            heading: None,
            byte_start: pre_start,
            byte_end: pre_end,
        });
    }

    for i in 0..headers.len() {
        let sec_start = headers[i].0;
        let sec_end = headers.get(i + 1).map_or(region_end, |next| next.0);
        if let Some((s, e)) = trimmed_byte_range(content, sec_start, sec_end) {
            spans.push(RawSpan {
                heading: Some(headers[i].1.clone()),
                byte_start: s,
                byte_end: e,
            });
        }
    }

    // Coalesce leading or tiny header-only stub sections (< 35 tokens) forward into the
    // immediately following section so standalone `# Top Title` headings do not become
    // tiny orphan units while preserving contiguous non-overlapping UTF-8 spans.
    let mut coalesced = Vec::<RawSpan>::with_capacity(spans.len());
    let mut pending_start: Option<usize> = None;
    let total = spans.len();
    for (idx, mut span) in spans.into_iter().enumerate() {
        let is_last = idx + 1 == total;
        let slice = content
            .get(span.byte_start..span.byte_end)
            .unwrap_or_default();
        if !is_last && estimate_tokens_fast(slice) < MIN_HEADER_SECTION_STUB_TOKENS {
            pending_start.get_or_insert(span.byte_start);
            continue;
        }
        if let Some(start) = pending_start.take() {
            span.byte_start = start;
        }
        coalesced.push(span);
    }

    (coalesced.len() >= 2).then_some(coalesced)
}

fn split_yaml_top_level_sections(content: &str, start: usize, end: usize) -> Option<Vec<RawSpan>> {
    let mut headers = Vec::<(usize, String)>::new();
    for (line_start, _line_end, line) in iter_line_spans(content, start, end) {
        if let Some(title) = parse_yaml_top_level_section_line(line) {
            headers.push((line_start, title));
        }
    }
    if headers.len() < 2 {
        return None;
    }

    let mut spans = Vec::<RawSpan>::new();
    if let Some(&(first_pos, _)) = headers.first()
        && let Some((pre_start, pre_end)) = trimmed_byte_range(content, start, first_pos)
    {
        spans.push(RawSpan {
            heading: None,
            byte_start: pre_start,
            byte_end: pre_end,
        });
    }

    for i in 0..headers.len() {
        let sec_start = headers[i].0;
        let sec_end = headers.get(i + 1).map_or(end, |next| next.0);
        if let Some((s, e)) = trimmed_byte_range(content, sec_start, sec_end) {
            spans.push(RawSpan {
                heading: Some(headers[i].1.clone()),
                byte_start: s,
                byte_end: e,
            });
        }
    }

    // Coalesce header-only stubs (<= 1 non-empty line) so bare wrapper keys do not produce
    // orphan spans while compact multi-line YAML sections like `核心身份:` remain intact.
    let mut coalesced = Vec::<RawSpan>::with_capacity(spans.len());
    let mut pending_start: Option<usize> = None;
    let total = spans.len();
    for (idx, mut span) in spans.into_iter().enumerate() {
        let is_last = idx + 1 == total;
        let slice = content
            .get(span.byte_start..span.byte_end)
            .unwrap_or_default();
        let non_empty_lines = slice.lines().filter(|l| !l.trim().is_empty()).count();
        if non_empty_lines <= 1 {
            if !is_last {
                pending_start.get_or_insert(span.byte_start);
                continue;
            }
            if let Some(prev) = coalesced.last_mut() {
                prev.byte_end = span.byte_end;
                continue;
            }
        }
        if let Some(start_pos) = pending_start.take() {
            span.byte_start = start_pos;
        }
        coalesced.push(span);
    }

    (coalesced.len() >= 2).then_some(coalesced)
}

fn parse_yaml_top_level_section_line(line: &str) -> Option<String> {
    let line = line.strip_prefix('\u{FEFF}').unwrap_or(line);
    let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces > 1 {
        return None;
    }
    let trimmed = line[leading_spaces..].trim_end();
    parse_yaml_section_key(trimmed)
}

fn parse_yaml_section_key(trimmed: &str) -> Option<String> {
    let first = trimmed.chars().next()?;
    if first.is_whitespace()
        || matches!(
            first,
            '-' | '*'
                | '•'
                | '·'
                | '#'
                | '<'
                | '>'
                | '['
                | ']'
                | '{'
                | '}'
                | '"'
                | '\''
                | '「'
                | '“'
                | '/'
                | '@'
                | ':'
                | '：'
        )
    {
        return None;
    }

    let sep_pos = trimmed.find([':', '：'])?;
    let sep_len = trimmed[sep_pos..].chars().next()?.len_utf8();
    let key = trimmed[..sep_pos].trim();
    let value = trimmed[sep_pos + sep_len..].trim();

    if !value.is_empty() && !matches!(value, "|" | "|-" | "|+" | ">" | ">-" | ">+") {
        return None;
    }

    let key_chars = key.chars().count();
    if !(1..=24).contains(&key_chars) {
        return None;
    }
    if !key.chars().all(|ch| {
        ch.is_alphanumeric()
            || matches!(
                ch,
                '_' | '-' | ' ' | '·' | '(' | ')' | '（' | '）' | '&' | '/'
            )
    }) {
        return None;
    }
    if key.contains("//") || !key.chars().any(char::is_alphabetic) {
        return None;
    }

    Some(key.to_string())
}

fn parse_yaml_named_list_item_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let after_dash = trimmed.strip_prefix('-')?;
    if !after_dash.starts_with([' ', '\t']) {
        return None;
    }
    let body = after_dash.trim_start();
    let (label, value) = split_kv_line(body)?;
    let label_lower = label.to_lowercase();
    if !matches!(
        label_lower.as_str(),
        "名称"
            | "名字"
            | "换装名"
            | "换装名称"
            | "皮肤名"
            | "皮肤名称"
            | "技能名"
            | "技能名称"
            | "标题"
            | "name"
            | "title"
    ) {
        return None;
    }
    let clean_val = value
        .trim_matches(['"', '\'', '「', '」', '《', '》', '【', '】'])
        .trim();
    if clean_val.is_empty() || clean_val.chars().count() > 64 {
        return None;
    }
    Some(clean_val.to_string())
}

fn combine_parent_heading(parent: Option<&str>, child: &str) -> String {
    let child_clean = child.trim();
    match parent.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) if !child_clean.contains(p) => format!("{p} · {child_clean}"),
        _ => child_clean.to_string(),
    }
}

fn split_yaml_named_list_items(
    content: &str,
    start: usize,
    end: usize,
    parent_heading: Option<&str>,
) -> Option<Vec<RawSpan>> {
    let mut raw_matches = Vec::<(usize, usize, String)>::new();
    for (line_start, _line_end, line) in iter_line_spans(content, start, end) {
        if let Some(item_name) = parse_yaml_named_list_item_line(line) {
            let indent = line.bytes().take_while(|&b| b == b' ').count();
            raw_matches.push((line_start, indent, item_name));
        }
    }
    if raw_matches.len() < 2 {
        return None;
    }

    let min_indent = raw_matches.iter().map(|m| m.1).min().unwrap_or(0);
    let items: Vec<(usize, String)> = raw_matches
        .into_iter()
        .filter(|m| m.1 <= min_indent + 1)
        .map(|(pos, _, name)| (pos, name))
        .collect();
    if items.len() < 2 {
        return None;
    }

    let mut spans = Vec::<RawSpan>::new();
    let mut fold_pre_start: Option<usize> = None;
    if let Some(&(first_pos, _)) = items.first()
        && let Some((pre_start, pre_end)) = trimmed_byte_range(content, start, first_pos)
    {
        let pre_slice = &content[pre_start..pre_end];
        let pre_lines = pre_slice.lines().filter(|l| !l.trim().is_empty()).count();
        if pre_lines <= 1 || estimate_tokens_fast(pre_slice) < MIN_HEADER_SECTION_STUB_TOKENS {
            fold_pre_start = Some(pre_start);
        } else {
            spans.push(RawSpan {
                heading: parent_heading.map(str::to_string),
                byte_start: pre_start,
                byte_end: pre_end,
            });
        }
    }

    for i in 0..items.len() {
        let item_start = if i == 0 {
            fold_pre_start.unwrap_or(items[i].0)
        } else {
            items[i].0
        };
        let item_end = items.get(i + 1).map_or(end, |next| next.0);
        if let Some((s, e)) = trimmed_byte_range(content, item_start, item_end) {
            spans.push(RawSpan {
                heading: Some(combine_parent_heading(parent_heading, &items[i].1)),
                byte_start: s,
                byte_end: e,
            });
        }
    }

    (spans.len() >= 2).then_some(spans)
}

fn split_yaml_nested_sections(
    content: &str,
    start: usize,
    end: usize,
    parent_heading: Option<&str>,
) -> Option<Vec<RawSpan>> {
    let mut raw_headers = Vec::<(usize, usize, String)>::new();
    for (idx, (line_start, _line_end, line)) in
        iter_line_spans(content, start, end).into_iter().enumerate()
    {
        if idx == 0 && parse_yaml_top_level_section_line(line).is_some() {
            continue;
        }
        let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
        if leading_spaces == 0 {
            continue;
        }
        let trimmed = line[leading_spaces..].trim_end();
        if let Some(title) = parse_yaml_section_key(trimmed) {
            raw_headers.push((line_start, leading_spaces, title));
        }
    }
    if raw_headers.len() < 2 {
        return None;
    }

    let min_indent = raw_headers.iter().map(|h| h.1).min().unwrap_or(1);
    let headers: Vec<(usize, String)> = raw_headers
        .into_iter()
        .filter(|h| h.1 <= min_indent + 1)
        .map(|(pos, _, title)| (pos, title))
        .collect();
    if headers.len() < 2 {
        return None;
    }

    let mut spans = Vec::<RawSpan>::new();
    if let Some(&(first_pos, _)) = headers.first()
        && let Some((pre_start, pre_end)) = trimmed_byte_range(content, start, first_pos)
    {
        spans.push(RawSpan {
            heading: parent_heading.map(str::to_string),
            byte_start: pre_start,
            byte_end: pre_end,
        });
    }

    for i in 0..headers.len() {
        let sec_start = headers[i].0;
        let sec_end = headers.get(i + 1).map_or(end, |next| next.0);
        if let Some((s, e)) = trimmed_byte_range(content, sec_start, sec_end) {
            spans.push(RawSpan {
                heading: Some(combine_parent_heading(parent_heading, &headers[i].1)),
                byte_start: s,
                byte_end: e,
            });
        }
    }

    let mut coalesced = Vec::<RawSpan>::with_capacity(spans.len());
    let mut pending_start: Option<usize> = None;
    let total = spans.len();
    for (idx, mut span) in spans.into_iter().enumerate() {
        let is_last = idx + 1 == total;
        let slice = content
            .get(span.byte_start..span.byte_end)
            .unwrap_or_default();
        if !is_last && estimate_tokens_fast(slice) < MIN_HEADER_SECTION_STUB_TOKENS {
            pending_start.get_or_insert(span.byte_start);
            continue;
        }
        if let Some(start_pos) = pending_start.take() {
            span.byte_start = start_pos;
        }
        coalesced.push(span);
    }

    (coalesced.len() >= 2).then_some(coalesced)
}

fn pack_or_keep_sub_spans(
    content: &str,
    sub_spans: Vec<RawSpan>,
    fallback_heading: Option<&str>,
) -> Vec<RawSpan> {
    let mut out = Vec::new();
    for mut sub in sub_spans {
        sub.heading = match (fallback_heading, sub.heading.as_deref()) {
            (Some(parent), Some(child)) => Some(combine_parent_heading(Some(parent), child)),
            (Some(parent), None) => Some(parent.to_string()),
            (None, Some(child)) => Some(child.to_string()),
            (None, None) => None,
        };
        let slice = &content[sub.byte_start..sub.byte_end];
        if estimate_tokens_fast(slice) <= TARGET_UNIT_MAX_TOKENS {
            out.push(sub);
        } else {
            out.extend(pack_paragraph_clusters(
                content,
                sub.byte_start,
                sub.byte_end,
                sub.heading.as_deref(),
            ));
        }
    }
    out
}

fn subdivide_oversized_span(content: &str, span: &RawSpan) -> Vec<RawSpan> {
    if let Some(inner_md) = split_markdown_headings(content, span.byte_start, span.byte_end) {
        return pack_or_keep_sub_spans(content, inner_md, span.heading.as_deref());
    }

    if let Some(inner_br) = split_bracket_headers(content, span.byte_start, span.byte_end) {
        return pack_or_keep_sub_spans(content, inner_br, span.heading.as_deref());
    }

    if let Some(inner_items) = split_yaml_named_list_items(
        content,
        span.byte_start,
        span.byte_end,
        span.heading.as_deref(),
    ) {
        return pack_or_keep_sub_spans(content, inner_items, span.heading.as_deref());
    }

    if let Some(inner_yaml) = split_yaml_nested_sections(
        content,
        span.byte_start,
        span.byte_end,
        span.heading.as_deref(),
    ) {
        return pack_or_keep_sub_spans(content, inner_yaml, span.heading.as_deref());
    }

    pack_paragraph_clusters(
        content,
        span.byte_start,
        span.byte_end,
        span.heading.as_deref(),
    )
}

fn pack_paragraph_clusters(
    content: &str,
    region_start: usize,
    region_end: usize,
    inherited_heading: Option<&str>,
) -> Vec<RawSpan> {
    let paragraphs = collect_paragraph_spans(content, region_start, region_end);
    let mut atom_spans = Vec::<(usize, usize)>::new();

    for (p_start, p_end) in paragraphs {
        let p_tokens = estimate_tokens_fast(&content[p_start..p_end]);
        if p_tokens <= TARGET_UNIT_MAX_TOKENS {
            atom_spans.push((p_start, p_end));
        } else {
            // Subdivide huge single paragraph by single lines, and huge single lines by sentences.
            for (l_start, l_end, l_text) in iter_line_spans(content, p_start, p_end) {
                let Some((ts, te)) = trimmed_byte_range(content, l_start, l_end) else {
                    continue;
                };
                if estimate_tokens_fast(l_text.trim()) <= TARGET_UNIT_MAX_TOKENS {
                    atom_spans.push((ts, te));
                } else {
                    atom_spans.extend(split_long_line_utf8(
                        content,
                        ts,
                        te,
                        TARGET_UNIT_MAX_TOKENS,
                    ));
                }
            }
        }
    }

    if atom_spans.is_empty() {
        return trimmed_byte_range(content, region_start, region_end)
            .map(|(s, e)| {
                vec![RawSpan {
                    heading: inherited_heading.map(str::to_string),
                    byte_start: s,
                    byte_end: e,
                }]
            })
            .unwrap_or_default();
    }

    // Greedily pack consecutive atoms into ~250-750 token spans using exact contiguous byte bounds.
    let mut clusters = Vec::<RawSpan>::new();
    let mut cur_start = atom_spans[0].0;
    let mut cur_end = atom_spans[0].1;

    for &(next_start, next_end) in &atom_spans[1..] {
        let current_tokens = estimate_tokens_fast(&content[cur_start..cur_end]);
        let merged_tokens = estimate_tokens_fast(&content[cur_start..next_end]);

        if merged_tokens <= TARGET_UNIT_MAX_TOKENS
            || (current_tokens < TARGET_UNIT_MIN_TOKENS
                && merged_tokens <= TARGET_UNIT_MAX_TOKENS + 60)
        {
            cur_end = next_end;
        } else {
            clusters.push(RawSpan {
                heading: inherited_heading.map(str::to_string),
                byte_start: cur_start,
                byte_end: cur_end,
            });
            cur_start = next_start;
            cur_end = next_end;
        }
    }

    clusters.push(RawSpan {
        heading: inherited_heading.map(str::to_string),
        byte_start: cur_start,
        byte_end: cur_end,
    });

    clusters
}

fn collect_paragraph_spans(
    content: &str,
    region_start: usize,
    region_end: usize,
) -> Vec<(usize, usize)> {
    let mut paragraphs = Vec::<(usize, usize)>::new();
    let mut para_start: Option<usize> = None;
    let mut para_end = region_start;

    for (l_start, l_end, line) in iter_line_spans(content, region_start, region_end) {
        if line.trim().is_empty() {
            if let Some(ps) = para_start.take()
                && let Some(trimmed) = trimmed_byte_range(content, ps, para_end)
            {
                paragraphs.push(trimmed);
            }
        } else {
            if para_start.is_none() {
                para_start = Some(l_start);
            }
            para_end = l_end;
        }
    }
    if let Some(ps) = para_start
        && let Some(trimmed) = trimmed_byte_range(content, ps, para_end)
    {
        paragraphs.push(trimmed);
    }

    paragraphs
}

fn split_long_line_utf8(
    content: &str,
    start: usize,
    end: usize,
    max_tokens: usize,
) -> Vec<(usize, usize)> {
    let mut chunks = Vec::new();
    let mut cur = start;
    let target = max_tokens.saturating_sub(40).max(120);

    while cur < end {
        let remaining = &content[cur..end];
        if estimate_tokens_fast(remaining) <= max_tokens {
            if let Some(trimmed) = trimmed_byte_range(content, cur, end) {
                chunks.push(trimmed);
            }
            break;
        }

        let mut best_sentence_break: Option<usize> = None;
        let mut last_fit_pos = cur;
        let mut saw_char = false;

        for (rel_idx, ch) in remaining.char_indices() {
            let next_abs = cur + rel_idx + ch.len_utf8();
            let tok = estimate_tokens_fast(&content[cur..next_abs]);
            if tok > max_tokens && saw_char {
                break;
            }
            saw_char = true;
            last_fit_pos = next_abs;
            if tok >= target / 2 && matches!(ch, '。' | '！' | '？' | '.' | '!' | '?' | '；' | ';')
            {
                best_sentence_break = Some(next_abs);
            }
        }

        let cut = best_sentence_break
            .unwrap_or(last_fit_pos)
            .max(cur + remaining.chars().next().map_or(0, char::len_utf8));
        if let Some(trimmed) = trimmed_byte_range(content, cur, cut.min(end)) {
            chunks.push(trimmed);
        }
        cur = cut.min(end);
    }

    chunks
}

fn iter_line_spans(
    content: &str,
    region_start: usize,
    region_end: usize,
) -> Vec<(usize, usize, &str)> {
    let mut lines = Vec::new();
    let mut cursor = region_start;
    while cursor < region_end {
        let rel_nl = content[cursor..region_end].find('\n');
        let line_end = match rel_nl {
            Some(offset) => cursor + offset,
            None => region_end,
        };
        let clean_end = if line_end > cursor && content.as_bytes()[line_end - 1] == b'\r' {
            line_end - 1
        } else {
            line_end
        };
        lines.push((cursor, clean_end, &content[cursor..clean_end]));
        cursor = match rel_nl {
            Some(offset) => cursor + offset + 1,
            None => region_end,
        };
    }
    lines
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkillEntryFamily {
    TurnContract,
    Mechanics,
    Sensory,
    ProseCharter,
}

const SENSORY_BOOK_CUES: &[&str] = &[
    "感官",
    "五感",
    "描写引擎",
    "nsfw",
    "色情",
    "情色",
    "sensory",
    "tactile",
    "atmosphere",
];

/// Profile metadata is narrower than the procedural fallback slot `prose_style`.
pub const PROSE_PROFILE_CUES: &[&str] = &[
    "文风",
    "笔法",
    "叙事美学",
    "叙事规范",
    "反八股",
    "prose",
    "style",
];

const MECHANICS_BOOK_CUES: &[&str] = &[
    "玩法",
    "规则书",
    "判定",
    "检定",
    "机制",
    "mechanics",
    "gameplay",
    "rulebook",
];

const TURN_CONTRACT_ENTRY_CUES: &[&str] = &[
    "[强调]",
    "锚定",
    "防全知",
    "防抢话",
    "状态栏",
    "输出契约",
    "语言规范",
    "行动选项",
    "contract",
    "override",
    "status bar",
];

const TURN_CONTRACT_SLICE_CUES: &[&str] = &[
    "每楼必须",
    "每次行动结束后",
    "每次输出时",
    "每条回复必须",
    "绝对禁止人物拥有上帝视角",
    "防全知",
    "防抢话",
    "every turn",
    "each turn",
    "per turn",
    "never speak for",
    "do not act for",
    "must output",
    "output contract",
    "turn contract",
];

const SENSORY_ENTRY_CUES: &[&str] = &[
    "感官",
    "五感",
    "描写引擎",
    "视觉",
    "触觉",
    "嗅觉",
    "气味",
    "氛围",
    "听觉",
    "味觉",
    "特写",
    "nsfw",
    "色情",
    "情色",
    "sensory",
    "tactile",
    "atmosphere",
];

const MECHANICS_ENTRY_STRONG_CUES: &[&str] = &[
    "玩法",
    "规则书",
    "铁律",
    "机制",
    "判定",
    "检定",
    "骰",
    "结算",
    "战斗",
    "数值",
    "分级",
    "体系",
    "系统",
    "回合制",
    "mechanics",
    "gameplay",
    "rules",
    "combat",
    "dice",
    "check",
    "system",
];

const MECHANICS_ENTRY_SOFT_CUES: &[&str] = &["规则", "禁忌", "rule"];

const PROSE_ENTRY_CUES: &[&str] = &[
    "文风",
    "笔法",
    "叙事",
    "反八股",
    "写作",
    "输出规范",
    "prose",
    "style",
    "writing",
    "narrative",
    "anti-cliche",
];

const DEDICATED_SENSORY_HEADING_CUES: &[&str] = &[
    "五感",
    "感官描写",
    "感官细节",
    "视觉描写",
    "触觉描写",
    "嗅觉描写",
    "听觉描写",
    "味觉描写",
    "sensory craft",
    "sensory detail",
    "sensory description",
];

const MECHANICS_HEADING_CUES: &[&str] = &[
    "玩法",
    "规则",
    "铁律",
    "禁忌",
    "机制",
    "判定",
    "检定",
    "骰",
    "结算",
    "战斗",
    "数值",
    "属性",
    "分级",
    "体系",
    "系统",
    "回合制",
    "先手",
    "mechanics",
    "gameplay",
    "rule",
    "rules",
    "combat",
    "dice",
    "stat",
    "check",
    "system",
];

const MECHANICS_SLICE_STRONG_CUES: &[&str] = &[
    "判定规则",
    "检定",
    "骰点",
    "骰子",
    "伤害计算",
    "数值计算",
    "回合制",
    "<combat_system>",
    "roll d",
    "skill check",
    "saving throw",
    "combat system",
    "damage roll",
];

const MECHANICS_SLICE_BROAD_CUES: &[&str] = &[
    "玩法",
    "规则",
    "铁律",
    "禁忌",
    "机制",
    "判定",
    "检定",
    "骰",
    "结算",
    "战斗",
    "数值",
    "分级",
    "体系",
    "系统",
    "回合制",
    "先手",
    "<combat_system>",
    "roll d",
    "skill check",
    "mechanics",
    "gameplay",
    "rules",
    "rule",
    "combat",
    "dice",
    "check",
    "system",
];

fn detect_skill_entry_family(
    entry_book_lower: &str,
    entry_comment_lower: &str,
) -> Option<SkillEntryFamily> {
    if matches_any(entry_book_lower, SENSORY_BOOK_CUES)
        && !matches_any(entry_comment_lower, MECHANICS_ENTRY_STRONG_CUES)
    {
        return Some(SkillEntryFamily::Sensory);
    }
    if matches_any(entry_comment_lower, TURN_CONTRACT_ENTRY_CUES) {
        return Some(SkillEntryFamily::TurnContract);
    }
    if matches_any(entry_comment_lower, MECHANICS_ENTRY_STRONG_CUES) {
        return Some(SkillEntryFamily::Mechanics);
    }
    if matches_any(entry_comment_lower, SENSORY_ENTRY_CUES) {
        return Some(SkillEntryFamily::Sensory);
    }
    if matches_any(entry_comment_lower, PROSE_ENTRY_CUES) {
        return Some(SkillEntryFamily::ProseCharter);
    }
    if entry_comment_lower.contains("描写") {
        return Some(SkillEntryFamily::Sensory);
    }

    if matches_any(entry_book_lower, MECHANICS_ENTRY_STRONG_CUES) {
        return Some(SkillEntryFamily::Mechanics);
    }
    if matches_any(entry_book_lower, SENSORY_ENTRY_CUES) {
        return Some(SkillEntryFamily::Sensory);
    }
    if matches_any(entry_book_lower, PROSE_ENTRY_CUES) {
        return Some(SkillEntryFamily::ProseCharter);
    }

    if matches_any(entry_comment_lower, MECHANICS_ENTRY_SOFT_CUES)
        || matches_any(entry_book_lower, MECHANICS_ENTRY_SOFT_CUES)
    {
        return Some(SkillEntryFamily::Mechanics);
    }

    None
}

fn classify_unit_facet(
    unit_kind: UnitKind,
    entry_book_name: &str,
    entry_comment_clean: &str,
    heading: Option<&str>,
    slice: &str,
    unit_index: usize,
) -> &'static str {
    let heading_lower = heading.unwrap_or_default().to_lowercase();
    let slice_lower = slice.to_lowercase();

    match unit_kind {
        UnitKind::SkillDirective => {
            let entry_book_lower = entry_book_name.to_lowercase();
            let entry_comment_lower = entry_comment_clean.to_lowercase();

            match detect_skill_entry_family(&entry_book_lower, &entry_comment_lower) {
                Some(SkillEntryFamily::TurnContract) => return "contract",
                Some(SkillEntryFamily::Mechanics) => return "mechanics",
                Some(SkillEntryFamily::Sensory) => return "sensory_rule",
                Some(SkillEntryFamily::ProseCharter) => {
                    if matches_any(&heading_lower, DEDICATED_SENSORY_HEADING_CUES) {
                        return "sensory_rule";
                    }
                    return "style_rule";
                }
                None => {}
            }

            if matches_any(&slice_lower, TURN_CONTRACT_SLICE_CUES) {
                return "contract";
            }

            let sensory_heading = matches_any(
                &heading_lower,
                &[
                    "感官",
                    "五感",
                    "嗅觉",
                    "触觉",
                    "听觉",
                    "视觉",
                    "味觉",
                    "光影",
                    "氛围",
                    "环境描写",
                    "细节描写",
                    "sensory",
                    "atmosphere",
                    "imagery",
                    "tactile",
                ],
            );
            let strong_mech_heading = matches_any(&heading_lower, MECHANICS_ENTRY_STRONG_CUES);

            if sensory_heading && !strong_mech_heading {
                "sensory_rule"
            } else if matches_any(&heading_lower, MECHANICS_HEADING_CUES)
                || matches_any(&slice_lower, MECHANICS_SLICE_STRONG_CUES)
                || count_matches(&slice_lower, MECHANICS_SLICE_BROAD_CUES) >= 2
                || has_structured_mechanics_pattern(slice, &slice_lower)
            {
                "mechanics"
            } else if matches_any(
                &slice_lower,
                &[
                    "五感",
                    "感官描写",
                    "嗅觉",
                    "触觉",
                    "味觉",
                    "光影变化",
                    "环境质感",
                    "sensory detail",
                    "sensory craft",
                ],
            ) {
                "sensory_rule"
            } else {
                let (imp_lines, imp_cues) = count_imperative_directive_lines(&slice_lower);
                if imp_lines >= 3 && imp_cues >= 3 && slice_lower.contains("输出") {
                    "contract"
                } else {
                    "style_rule"
                }
            }
        }
        UnitKind::ReferenceFact => {
            if matches_any(
                &heading_lower,
                &["规则", "机制", "判定", "mechanics", "rules"],
            ) {
                "mechanics"
            } else {
                "fact"
            }
        }
        UnitKind::EntityFacet => {
            if matches_any(
                &heading_lower,
                &[
                    "core_profile",
                    "核心档案",
                    "核心身份",
                    "基本信息",
                    "基础信息",
                ],
            ) {
                return "core";
            }
            // Heading takes top priority for entity facet classification.
            if let Some(f) = classify_entity_facet_text(&heading_lower) {
                return f;
            }
            if unit_index == 0
                && matches_any(
                    &heading_lower,
                    &[
                        "基础", "基本", "简介", "概览", "档案", "core", "profile", "overview",
                        "identity", "summary",
                    ],
                )
            {
                return "core";
            }
            // Fall back to body cue density when heading is absent or generic.
            if let Some(f) = classify_entity_facet_text(&slice_lower) {
                return f;
            }
            "core"
        }
    }
}

fn classify_entity_facet_text(text_lower: &str) -> Option<&'static str> {
    if text_lower.is_empty() {
        return None;
    }
    const FACET_RULES: &[(&str, &[&str])] = &[
        (
            "outfit",
            &[
                "服装", "服饰", "衣着", "穿搭", "装扮", "着装", "装束", "配饰", "换装", "皮肤",
                "outfit", "clothing", "attire", "wardrobe", "uniform",
            ],
        ),
        (
            "appearance",
            &[
                "外貌",
                "外观",
                "相貌",
                "身材",
                "容貌",
                "体貌",
                "发色",
                "瞳色",
                "立绘",
                "appearance",
                "physical",
                "looks",
            ],
        ),
        (
            "personality",
            &[
                "性格",
                "性情",
                "个性",
                "心理",
                "习惯",
                "癖好",
                "喜好",
                "厌恶",
                "价值观",
                "personality",
                "temperament",
                "traits",
                "habits",
            ],
        ),
        (
            "voice",
            &[
                "语音",
                "口癖",
                "台词",
                "说话",
                "语气",
                "语言风格",
                "声线",
                "对话示例",
                "voice",
                "speech",
                "dialogue",
                "catchphrase",
            ],
        ),
        (
            "abilities",
            &[
                "能力",
                "技能",
                "战斗",
                "源石技艺",
                "魔法",
                "天赋",
                "装备",
                "武器",
                "舰装",
                "战力",
                "abilities",
                "skills",
                "powers",
                "combat",
                "weapons",
            ],
        ),
        (
            "relationships",
            &[
                "关系",
                "人际",
                "羁绊",
                "亲友",
                "同伴",
                "宿敌",
                "好感",
                "评价",
                "relationships",
                "relations",
                "bonds",
                "allies",
                "rivals",
            ],
        ),
        (
            "backstory",
            &[
                "背景",
                "经历",
                "过去",
                "历史",
                "生平",
                "履历",
                "身世",
                "过往",
                "起源",
                "backstory",
                "history",
                "background",
                "biography",
                "origin",
            ],
        ),
        (
            "core",
            &[
                "核心身份",
                "基本信息",
                "基础信息",
                "核心档案",
                "core_profile",
            ],
        ),
    ];

    let mut best_facet: Option<&'static str> = None;
    let mut best_hits = 0usize;
    for &(facet, cues) in FACET_RULES {
        let hits = cues.iter().filter(|&&cue| text_lower.contains(cue)).count();
        if hits > best_hits {
            best_hits = hits;
            best_facet = Some(facet);
        }
    }
    best_facet
}

fn matches_any(text_lower: &str, cues: &[&str]) -> bool {
    cues.iter().any(|cue| text_lower.contains(cue))
}

fn count_matches(text_lower: &str, cues: &[&str]) -> usize {
    cues.iter().filter(|&&cue| text_lower.contains(cue)).count()
}

fn classify_domain_slot_and_group(
    unit_kind: UnitKind,
    facet: &str,
    entry_inclusion_group: &str,
) -> (String, String) {
    let explicit_group = entry_inclusion_group.trim();
    let explicit_or = |default_group: &str| {
        if !explicit_group.is_empty() {
            explicit_group.to_string()
        } else {
            default_group.to_string()
        }
    };
    match unit_kind {
        UnitKind::SkillDirective => match facet {
            "contract" => ("turn_contract".to_string(), explicit_group.to_string()),
            "mechanics" => ("gameplay_mechanics".to_string(), explicit_group.to_string()),
            "sensory_rule" => (
                "sensory_craft".to_string(),
                explicit_or("skill:sensory_craft"),
            ),
            _ => ("prose_style".to_string(), explicit_or("skill:prose_style")),
        },
        UnitKind::ReferenceFact => (
            "reference_knowledge".to_string(),
            explicit_group.to_string(),
        ),
        UnitKind::EntityFacet => (format!("entity:{facet}"), explicit_group.to_string()),
    }
}

fn build_unit_title(
    entity_name: &str,
    heading: Option<&str>,
    facet: &str,
    idx: usize,
    total_units: usize,
) -> String {
    match heading {
        Some(h) if !h.trim().is_empty() => {
            let h_clean = h.trim();
            if entity_name.is_empty() || h_clean.contains(entity_name) {
                h_clean.to_string()
            } else {
                format!("{entity_name} · {h_clean}")
            }
        }
        _ if total_units <= 1 => entity_name.to_string(),
        _ => format!("{entity_name} · {facet} #{part}", part = idx + 1),
    }
}

fn strip_ejs_control_tags_for_compact(text: &str) -> (String, bool) {
    if !text.contains("<%") {
        return (text.to_string(), false);
    }

    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut stripped_any = false;

    while cursor < text.len() {
        let Some(rel_open) = text[cursor..].find("<%") else {
            out.push_str(&text[cursor..]);
            break;
        };
        let open_pos = cursor + rel_open;
        out.push_str(&text[cursor..open_pos]);

        let after_open = open_pos + 2;
        let Some(rel_close) = text[after_open..].find("%>") else {
            // Unclosed `<%`: preserve remainder verbatim so natural-language text is never swallowed.
            out.push_str(&text[open_pos..]);
            break;
        };

        stripped_any = true;
        let raw_body = &text[after_open..after_open + rel_close];
        if let Some(expr_raw) = raw_body
            .strip_prefix('=')
            .or_else(|| raw_body.strip_prefix('-'))
        {
            let expr = expr_raw.trim_end_matches(['-', '_']).trim();
            if expr.is_empty() {
                push_compact_separator(&mut out);
            } else if is_clean_short_ejs_expr(expr) {
                out.push_str(expr);
            } else {
                out.push_str("[变量]");
            }
        } else {
            push_compact_separator(&mut out);
        }

        cursor = after_open + rel_close + 2;
    }

    (out, stripped_any)
}

fn push_compact_separator(out: &mut String) {
    if !out.is_empty() && !out.ends_with([' ', '\t', '\n', '\r']) {
        out.push(' ');
    }
}

fn is_clean_short_ejs_expr(expr: &str) -> bool {
    let char_count = expr.chars().count();
    (1..=24).contains(&char_count)
        && expr
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '.' | '-'))
}

fn find_first_control_flow_ejs_offset(text: &str) -> Option<usize> {
    let mut cursor = 0usize;
    while let Some(rel_open) = text[cursor..].find("<%") {
        let open_pos = cursor + rel_open;
        let after_open = open_pos + 2;
        let Some(rel_close) = text[after_open..].find("%>") else {
            break;
        };
        let raw_body = &text[after_open..after_open + rel_close];
        cursor = after_open + rel_close + 2;

        // Pure comments (`<%# ... %>`) and output interpolations (`<%= ... %>`, `<%- ... %>`)
        // are not control-flow branch scriptlets.
        if raw_body.starts_with(['#', '=', '-']) || raw_body.trim().is_empty() {
            continue;
        }
        if is_control_flow_ejs_scriptlet(raw_body) {
            return Some(open_pos);
        }
    }
    None
}

fn is_control_flow_ejs_scriptlet(raw_body: &str) -> bool {
    let trimmed = raw_body
        .strip_prefix('_')
        .unwrap_or(raw_body)
        .trim_end_matches(['-', '_'])
        .trim();
    if trimmed.is_empty() {
        return false;
    }

    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        // Skip string literals so keywords/braces inside string constants do not false-trigger.
        if matches!(b, b'\'' | b'"' | b'`') {
            let quote = b;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        // Skip JS single-line and block comments.
        if b == b'/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'/' {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if bytes[i + 1] == b'*' {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
        }
        if matches!(b, b'{' | b'}' | b'?') {
            return true;
        }
        if b.is_ascii_alphabetic() || b == b'_' || b == b'$' {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            if matches!(
                &trimmed[start..i],
                "if" | "else"
                    | "switch"
                    | "case"
                    | "default"
                    | "for"
                    | "while"
                    | "do"
                    | "try"
                    | "catch"
                    | "finally"
                    | "return"
                    | "break"
                    | "continue"
                    | "throw"
            ) {
                return true;
            }
            continue;
        }
        i += 1;
    }
    false
}

/// Returns the byte offset strictly before the first `<%` tag when `content` contains any
/// control-flow EJS scriptlet (`if`/`else`/`switch`/`for`/`{`/`}`/`?`, etc.).
///
/// Any text at or after this offset may belong to a runtime-gated branch and must never be
/// emitted into static `compact_text`, `core_card`, or static `CompiledTriple`s.
fn resolve_entry_control_flow_prefix_end(content: &str) -> Option<usize> {
    let first_cf_pos = find_first_control_flow_ejs_offset(content)?;
    Some(content[..first_cf_pos].find("<%").unwrap_or(first_cf_pos))
}

fn safe_heading_for_prefix<'a>(
    content: &str,
    span: &'a RawSpan,
    raw_prefix_end: usize,
) -> Option<&'a str> {
    let heading = span
        .heading
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())?;
    if span.byte_end <= raw_prefix_end {
        return Some(heading);
    }
    let raw_prefix = content.get(span.byte_start..raw_prefix_end)?;
    if parse_xml_open_tag(content, span.byte_start, raw_prefix_end)
        .is_some_and(|(tag, _, _)| tag == heading)
    {
        return Some(heading);
    }
    let has_header_line = raw_prefix.lines().any(|line| {
        let trimmed = line.trim();
        !trimmed.is_empty()
            && (parse_markdown_heading_line(trimmed).as_deref() == Some(heading)
                || parse_bracket_header_line(trimmed).as_deref() == Some(heading)
                || parse_standalone_tag_header_line(trimmed).as_deref() == Some(heading)
                || parse_yaml_top_level_section_line(trimmed).as_deref() == Some(heading))
    });
    has_header_line.then_some(heading)
}

/// Returns `(static_prefix, safe_heading)` strictly before the first `<%` tag for a unit inside
/// an entry containing control-flow EJS.
///
/// At most unit 0 may retain static preamble lines strictly preceding `prefix_end`; all later
/// units (and any unit starting at or after `prefix_end`) return `("", None)` so controlled
/// branch text can never leak across split chunks.
fn safe_static_prefix_for_unit<'a>(
    content: &'a str,
    span: &'a RawSpan,
    unit_idx: usize,
    prefix_end: usize,
) -> (&'a str, Option<&'a str>) {
    if unit_idx > 0 || span.byte_start >= prefix_end {
        return ("", None);
    }
    let raw_prefix_end = span.byte_end.min(prefix_end);
    let safe_heading = safe_heading_for_prefix(content, span, raw_prefix_end);
    if let Some(tag) = safe_heading
        && let Some((inner_start, inner_end)) =
            unwrap_xml_element_body(content, span.byte_start, span.byte_end, tag)
        && inner_start <= raw_prefix_end
    {
        let stripped_prefix = content
            .get(inner_start..inner_end.min(raw_prefix_end))
            .unwrap_or_default();
        return (stripped_prefix, Some(tag));
    }
    let raw_prefix = content
        .get(span.byte_start..raw_prefix_end)
        .unwrap_or_default();
    (raw_prefix, safe_heading)
}

/// Builds a non-contradictory compact summary from an already-validated static prefix
/// (strictly before the first `<%` tag and outside any control-flow branch), plus optional
/// safe `heading` and `acu_meta.description`, followed by `DYNAMIC_EJS_RUNTIME_MARKER`.
fn build_safe_dynamic_ejs_summary_from_prefix(
    static_prefix: &str,
    safe_heading: Option<&str>,
    acu_meta: Option<&AcuSkillMeta>,
    max_tokens: usize,
) -> String {
    let prefix_clean = if static_prefix.contains("<%") {
        strip_ejs_control_tags_for_compact(static_prefix).0
    } else {
        static_prefix.to_string()
    };

    let prefix_lines: Vec<&str> = prefix_clean
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("@@"))
        .collect();

    let mut safe_lines = Vec::<String>::new();
    if let Some(h) = safe_heading.map(str::trim).filter(|s| !s.is_empty())
        && !prefix_lines.iter().any(|l| l.contains(h))
    {
        safe_lines.push(h.to_string());
    }
    if let Some(desc) = acu_meta
        .map(|m| m.description.trim())
        .filter(|d| !d.is_empty())
        && !safe_lines.iter().any(|existing| existing == desc)
        && !prefix_lines.iter().any(|l| l.contains(desc))
    {
        safe_lines.push(desc.to_string());
    }
    for line in prefix_lines {
        if !safe_lines.iter().any(|existing| existing == line) {
            safe_lines.push(line.to_string());
        }
    }

    let marker_tokens = estimate_tokens_fast(DYNAMIC_EJS_RUNTIME_MARKER);
    if safe_lines.is_empty() || max_tokens <= marker_tokens {
        return truncate_to_token_budget(DYNAMIC_EJS_RUNTIME_MARKER, max_tokens);
    }

    let prefix_joined = safe_lines.join("\n");
    let prefix_budget = max_tokens.saturating_sub(marker_tokens);
    let clipped_prefix = truncate_to_token_budget(&prefix_joined, prefix_budget);
    let combined = format!("{clipped_prefix}\n{DYNAMIC_EJS_RUNTIME_MARKER}");
    if estimate_tokens_fast(&combined) <= max_tokens {
        combined
    } else {
        truncate_to_token_budget(&combined, max_tokens)
    }
}

/// Builds a non-contradictory compact summary when `text` contains conditional/control-flow EJS.
///
/// Only safe static lines strictly BEFORE the first `<%` tag (plus optional safe `heading` /
/// `acu_meta.description`) are retained, followed by `DYNAMIC_EJS_RUNTIME_MARKER`,
/// guaranteeing mutually exclusive branches are never concatenated together.
fn build_safe_control_flow_ejs_summary(
    text: &str,
    heading: Option<&str>,
    acu_meta: Option<&AcuSkillMeta>,
    max_tokens: usize,
) -> Option<String> {
    let prefix_end = resolve_entry_control_flow_prefix_end(text)?;
    let prefix_raw = &text[..prefix_end];
    let safe_heading = heading
        .map(str::trim)
        .filter(|h| !h.is_empty() && prefix_raw.contains(*h));
    Some(build_safe_dynamic_ejs_summary_from_prefix(
        prefix_raw,
        safe_heading,
        acu_meta,
        max_tokens,
    ))
}

fn compact_unit_text(
    slice: &str,
    heading: Option<&str>,
    acu_meta: Option<&AcuSkillMeta>,
) -> String {
    let stripped = strip_outer_xml_wrapper(slice, heading);
    if has_dynamic_ejs_logic(stripped)
        && let Some(safe_summary) = build_safe_control_flow_ejs_summary(
            stripped,
            heading,
            acu_meta,
            COMPACT_TEXT_MAX_TOKENS,
        )
    {
        return safe_summary;
    }

    let (cleaned, stripped_ejs): (Cow<'_, str>, bool) = if stripped.contains("<%") {
        let (out, did_strip) = strip_ejs_control_tags_for_compact(stripped);
        (Cow::Owned(out), did_strip)
    } else {
        (Cow::Borrowed(stripped), false)
    };
    let compact_lines: Vec<&str> = cleaned
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("@@"))
        .collect();
    let joined = compact_lines.join("\n");
    let base = if joined.is_empty() {
        let acu_desc = acu_meta
            .map(|m| m.description.trim())
            .filter(|d| !d.is_empty());
        if stripped_ejs {
            acu_desc.unwrap_or("").to_string()
        } else {
            acu_desc.unwrap_or_else(|| cleaned.trim()).to_string()
        }
    } else {
        joined
    };
    truncate_to_token_budget(&base, COMPACT_TEXT_MAX_TOKENS)
}

fn strip_outer_xml_wrapper<'a>(slice: &'a str, heading: Option<&str>) -> &'a str {
    let Some(tag) = heading else {
        return slice.trim();
    };
    if let Some((inner_start, inner_end)) = unwrap_xml_element_body(slice, 0, slice.len(), tag) {
        slice[inner_start..inner_end].trim()
    } else {
        slice.trim()
    }
}

fn build_core_card(
    entry: &WorldEntry,
    entity_name: &str,
    units: &[CompiledUnit],
    acu_meta: Option<&AcuSkillMeta>,
) -> String {
    if let Some(meta) = acu_meta {
        return build_acu_core_card(entity_name, meta);
    }

    let core_unit = units
        .iter()
        .find(|u| u.facet == "core" && !u.compact_text.trim().is_empty())
        .or_else(|| units.iter().find(|u| !u.compact_text.trim().is_empty()));

    let mut parts = Vec::<String>::new();
    let key_preview: Vec<&str> = entry
        .keys
        .iter()
        .map(|k| k.trim())
        .filter(|k| !k.is_empty())
        .take(4)
        .collect();

    if !entity_name.is_empty() && !key_preview.is_empty() {
        parts.push(format!("{entity_name} [{}]", key_preview.join(", ")));
    } else if !entity_name.is_empty() {
        parts.push(entity_name.to_string());
    }

    if let Some(unit) = core_unit {
        parts.push(unit.compact_text.clone());
    } else if has_dynamic_ejs_logic(&entry.content)
        && let Some(safe_summary) = build_safe_control_flow_ejs_summary(
            &entry.content,
            None,
            acu_meta,
            CORE_CARD_MAX_TOKENS,
        )
    {
        parts.push(safe_summary);
    } else {
        let cleaned_comment = strip_acu_meta_comment(&entry.comment);
        let (content_for_card, stripped_ejs): (Cow<'_, str>, bool) = if entry.content.contains("<%")
        {
            let (out, did_strip) = strip_ejs_control_tags_for_compact(&entry.content);
            (Cow::Owned(out), did_strip)
        } else {
            (Cow::Borrowed(entry.content.as_str()), false)
        };
        let cleaned_trimmed = content_for_card.trim();
        if !(stripped_ejs && cleaned_trimmed.is_empty()) {
            let fallback = build_l1_card(
                &cleaned_comment,
                &entry.keys,
                cleaned_trimmed,
                estimate_tokens_fast(cleaned_trimmed),
            );
            let fallback_trimmed = fallback.trim();
            if !fallback_trimmed.is_empty() {
                parts.push(fallback_trimmed.to_string());
            }
        }
    }

    let joined = parts.join("\n");
    if estimate_tokens_fast(&joined) <= CORE_CARD_MAX_TOKENS {
        return joined;
    }
    if joined.ends_with(DYNAMIC_EJS_RUNTIME_MARKER) {
        let marker_tokens = estimate_tokens_fast(DYNAMIC_EJS_RUNTIME_MARKER);
        if CORE_CARD_MAX_TOKENS > marker_tokens {
            let body = joined
                .strip_suffix(DYNAMIC_EJS_RUNTIME_MARKER)
                .unwrap_or_default()
                .trim_end();
            let clipped_body =
                truncate_to_token_budget(body, CORE_CARD_MAX_TOKENS.saturating_sub(marker_tokens));
            return format!("{clipped_body}\n{DYNAMIC_EJS_RUNTIME_MARKER}");
        }
    }
    truncate_to_token_budget(&joined, CORE_CARD_MAX_TOKENS)
}

fn build_acu_core_card(entity_name: &str, meta: &AcuSkillMeta) -> String {
    let mut parts = Vec::new();
    if !entity_name.is_empty() {
        parts.push(entity_name.to_string());
    }
    if !meta.description.is_empty() {
        parts.push(meta.description.clone());
    }
    if !meta.trigger_when.is_empty() {
        parts.push(format!("Trigger when: {}", meta.trigger_when));
    }
    truncate_to_token_budget(&parts.join(" | "), CORE_CARD_MAX_TOKENS)
}

fn build_activation_condition(
    unit_kind: UnitKind,
    facet: &str,
    entity_name: &str,
    acu_meta: Option<&AcuSkillMeta>,
) -> String {
    if let Some(meta) = acu_meta
        && !meta.trigger_when.is_empty()
    {
        return meta.trigger_when.clone();
    }
    match (unit_kind, facet) {
        (UnitKind::SkillDirective, "contract") => {
            "On every turn requiring strict output contract, anchoring, or behavioral constraints"
                .to_string()
        }
        (UnitKind::SkillDirective, "sensory_rule") => {
            "When immersive scene or sensory description is needed".to_string()
        }
        (UnitKind::SkillDirective, "mechanics") => {
            "When rule adjudication, combat checks, or state resolution applies".to_string()
        }
        (UnitKind::SkillDirective, _) => "During active narrative prose generation".to_string(),
        (UnitKind::ReferenceFact, _) => {
            format!("When background reference on {entity_name} is queried or relevant")
        }
        (UnitKind::EntityFacet, "appearance") => {
            format!("When {entity_name} enters view or visual details are described")
        }
        (UnitKind::EntityFacet, "outfit") => {
            format!("When {entity_name}'s attire, uniform, or wardrobe is relevant")
        }
        (UnitKind::EntityFacet, "personality") => {
            format!("When {entity_name}'s reactions, mindset, or habits shape the scene")
        }
        (UnitKind::EntityFacet, "voice") => {
            format!("When {entity_name} speaks or dialogue tone matters")
        }
        (UnitKind::EntityFacet, "abilities") => {
            format!("When {entity_name} uses combat skills, equipment, or special abilities")
        }
        (UnitKind::EntityFacet, "relationships") => {
            format!("When {entity_name}'s bonds or interpersonal dynamics arise")
        }
        (UnitKind::EntityFacet, "backstory") => {
            format!("When {entity_name}'s past, origin, or history is recalled")
        }
        (UnitKind::EntityFacet, _) => {
            format!("When {entity_name} is present or referenced in the scene")
        }
    }
}

fn build_termination_condition(unit_kind: UnitKind, facet: &str) -> String {
    match unit_kind {
        UnitKind::SkillDirective => {
            "When superseded by a higher-priority directive in the same slot".to_string()
        }
        UnitKind::ReferenceFact => {
            "When the conversation moves away from this reference topic".to_string()
        }
        UnitKind::EntityFacet => match facet {
            "core" => "When the entity is no longer present or referenced".to_string(),
            _ => "When the scene focus shifts away from this facet".to_string(),
        },
    }
}

fn build_trigger_intents(
    unit_kind: UnitKind,
    facet: &str,
    keys: &[String],
    slice: &str,
) -> Vec<String> {
    let mut intents: Vec<String> = match (unit_kind, facet) {
        (UnitKind::SkillDirective, "contract") => {
            vec!["turn_contract".into(), "output_contract".into()]
        }
        (UnitKind::SkillDirective, "sensory_rule") => {
            vec!["scene_description".into(), "sensory_detail".into()]
        }
        (UnitKind::SkillDirective, "mechanics") => {
            vec!["rule_check".into(), "state_resolution".into()]
        }
        (UnitKind::SkillDirective, _) => vec!["prose_craft".into(), "narration".into()],
        (UnitKind::ReferenceFact, _) => vec!["world_reference".into(), "fact_lookup".into()],
        (UnitKind::EntityFacet, "appearance") => {
            vec!["visual_description".into(), "character_intro".into()]
        }
        (UnitKind::EntityFacet, "outfit") => vec!["clothing".into(), "wardrobe".into()],
        (UnitKind::EntityFacet, "personality") => {
            vec!["character_reaction".into(), "inner_thought".into()]
        }
        (UnitKind::EntityFacet, "voice") => vec!["dialogue".into(), "speech_style".into()],
        (UnitKind::EntityFacet, "abilities") => vec!["combat".into(), "skill_use".into()],
        (UnitKind::EntityFacet, "relationships") => {
            vec!["social_interaction".into(), "character_bond".into()]
        }
        (UnitKind::EntityFacet, "backstory") => vec!["lore_recall".into(), "past_events".into()],
        (UnitKind::EntityFacet, _) => vec!["entity_presence".into(), "identity".into()],
    };

    let mut seen: HashSet<String> = intents.iter().map(|s| s.to_lowercase()).collect();

    'keys_loop: for raw_key in keys {
        for sub_key in split_compound_world_key(raw_key) {
            if intents.len() >= MAX_KEY_TRIGGER_INTENTS {
                break 'keys_loop;
            }
            let trimmed = sub_key.trim();
            if !trimmed.starts_with('/') && classify_key(trimmed, 1, 1) == KeyQuality::Specific {
                let lower = trimmed.to_lowercase();
                if seen.insert(lower) {
                    intents.push(trimmed.to_string());
                }
            }
        }
    }

    'meta_loop: for raw_line in slice
        .lines()
        .map(|l| l.trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{FEFF}'))
        .filter(|l| !l.is_empty())
        .take(STRUCTURED_RULE_METADATA_SCAN_LINES)
    {
        let Some(value) = extract_structured_rule_field_value(raw_line) else {
            continue;
        };
        let unwrapped_value = strip_matching_wrappers(value.trim_start_matches('*'));
        for raw_cand in unwrapped_value.split([',', '，', '、', '·', ';', '；', '|', '/']) {
            if intents.len() >= MAX_TRIGGER_INTENTS {
                break 'meta_loop;
            }
            let cand = strip_matching_wrappers(raw_cand);
            let char_count = cand.chars().count();
            if (2..=24).contains(&char_count) && classify_key(cand, 1, 1) == KeyQuality::Specific {
                let lower = cand.to_lowercase();
                if seen.insert(lower) {
                    intents.push(cand.to_string());
                }
            }
        }
    }

    intents
}

fn extract_structured_rule_field_value(raw_line: &str) -> Option<&str> {
    let cleaned = raw_line.trim_start_matches(['-', '*', '•', '·', '>', ' ']);
    let (label, value) = split_kv_line(cleaned)?;
    if label.eq_ignore_ascii_case("rule_key")
        || label.eq_ignore_ascii_case("rule_keys")
        || label.eq_ignore_ascii_case("rule_name")
        || label.eq_ignore_ascii_case("tags")
    {
        Some(value)
    } else {
        None
    }
}

fn strip_matching_wrappers(text: &str) -> &str {
    let mut s = text.trim();
    loop {
        let next = s
            .strip_prefix('[')
            .and_then(|v| v.strip_suffix(']'))
            .or_else(|| s.strip_prefix('"').and_then(|v| v.strip_suffix('"')))
            .or_else(|| s.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .or_else(|| s.strip_prefix('`').and_then(|v| v.strip_suffix('`')));
        match next {
            Some(inner) => s = inner.trim(),
            None => return s,
        }
    }
}

fn extract_triples(
    entry: &WorldEntry,
    subject: &str,
    units: &[CompiledUnit],
    entry_cf_prefix_end: Option<usize>,
) -> Vec<CompiledTriple> {
    if subject.is_empty() || units.is_empty() {
        return Vec::new();
    }

    let mut triples = Vec::<CompiledTriple>::new();
    let mut seen = HashSet::<(String, String, String, TripleViewKind)>::new();

    let mut push_triple =
        |subj: &str, pred: &str, obj: &str, view: TripleViewKind, unit_id: &str, weight: f32| {
            let s = subj.trim();
            let o = obj.trim();
            if s.is_empty() || o.is_empty() || s.eq_ignore_ascii_case(o) {
                return;
            }
            let dedup_key = (s.to_lowercase(), pred.to_string(), o.to_lowercase(), view);
            if seen.insert(dedup_key) {
                triples.push(CompiledTriple {
                    book_name: entry.book_name.clone(),
                    uid: entry.uid,
                    subject: s.to_string(),
                    predicate: pred.to_string(),
                    object: o.to_string(),
                    view_kind: view,
                    unit_id: unit_id.to_string(),
                    weight,
                });
            }
        };

    let primary_unit_id = units[0].unit_id.as_str();

    // 1. `(subject, "has_facet", unit.title)`
    for unit in units {
        push_triple(
            subject,
            "has_facet",
            &unit.title,
            TripleViewKind::World,
            &unit.unit_id,
            0.85,
        );
    }

    // 2. `(subject, "alias", key)`
    for key in &entry.keys {
        let trimmed = key.trim();
        if trimmed.is_empty() || trimmed.starts_with('/') {
            continue;
        }
        let weight = if classify_key(trimmed, 1, 1) == KeyQuality::Specific {
            0.90
        } else {
            0.45
        };
        push_triple(
            subject,
            "alias",
            trimmed,
            TripleViewKind::World,
            primary_unit_id,
            weight,
        );
    }

    // 3. Explicit relationship, faction, belief, and development lines inside each unit.
    for (idx, unit) in units.iter().enumerate() {
        let Some(slice) = entry.content.get(unit.byte_start..unit.byte_end) else {
            continue;
        };
        let safe_slice = match entry_cf_prefix_end {
            Some(prefix_end) => {
                if idx > 0 || unit.byte_start >= prefix_end {
                    ""
                } else {
                    entry
                        .content
                        .get(unit.byte_start..unit.byte_end.min(prefix_end))
                        .unwrap_or_default()
                }
            }
            None => match find_first_control_flow_ejs_offset(slice) {
                Some(first_cf) => &slice[..first_cf],
                None => slice,
            },
        };
        if safe_slice.is_empty() {
            continue;
        }
        for raw_line in safe_slice.lines() {
            let line = raw_line
                .trim()
                .trim_start_matches(['-', '*', '•', '·', ' ']);
            if line.is_empty() || line.starts_with('<') || line.contains("<%") {
                continue;
            }
            if let Some((label, value)) = split_kv_line(line) {
                if let Some((predicate, view_kind, weight)) = classify_relation_label(label) {
                    for target in split_entity_values(value) {
                        push_triple(
                            subject,
                            predicate,
                            &target,
                            view_kind,
                            &unit.unit_id,
                            weight,
                        );
                    }
                } else if unit.facet == "relationships" && is_likely_entity_name(label) {
                    // Inside `<relationships>` / `<人际关系>` sections, lines like `- 标枪：挚友`
                    // identify `label` directly as the related entity.
                    let (predicate, view_kind) = infer_relation_from_description(value);
                    push_triple(subject, predicate, label, view_kind, &unit.unit_id, 0.85);
                }
            }
        }
    }

    triples
}

fn split_kv_line(line: &str) -> Option<(&str, &str)> {
    let sep_pos = line.find(['：', ':'])?;
    let sep_len = line[sep_pos..].chars().next()?.len_utf8();
    let label = line[..sep_pos]
        .trim()
        .trim_matches(['【', '】', '[', ']', '*', '`']);
    let value = line[sep_pos + sep_len..].trim();
    if label.is_empty() || value.is_empty() || label.chars().count() > 20 {
        return None;
    }
    Some((label, value))
}

fn classify_relation_label(label: &str) -> Option<(&'static str, TripleViewKind, f32)> {
    let lower = label.to_lowercase();
    if matches_any(
        &lower,
        &[
            "阵营",
            "势力",
            "所属",
            "归属",
            "组织",
            "舰队",
            "faction",
            "affiliation",
            "organization",
        ],
    ) {
        return Some(("belongs_to", TripleViewKind::World, 0.95));
    }
    if matches_any(
        &lower,
        &[
            "朋友",
            "挚友",
            "同伴",
            "伙伴",
            "搭档",
            "队友",
            "盟友",
            "friend",
            "ally",
            "partner",
            "companion",
        ],
    ) {
        return Some(("allied_with", TripleViewKind::World, 0.85));
    }
    if matches_any(
        &lower,
        &["敌人", "宿敌", "对手", "仇人", "enemy", "rival", "nemesis"],
    ) {
        return Some(("opposed_to", TripleViewKind::World, 0.85));
    }
    if matches_any(
        &lower,
        &[
            "关系", "亲属", "家人", "师父", "徒弟", "上司", "下属", "姐妹", "兄弟", "family",
            "mentor", "student", "leader", "related",
        ],
    ) {
        return Some(("related_to", TripleViewKind::World, 0.80));
    }
    if matches_any(
        &lower,
        &[
            "看法", "印象", "态度", "信任", "怀疑", "belief", "opinion", "trust",
        ],
    ) {
        return Some(("attitude_toward", TripleViewKind::Belief, 0.75));
    }
    if matches_any(
        &lower,
        &[
            "目标",
            "愿望",
            "成长",
            "发展",
            "蜕变",
            "goal",
            "arc",
            "development",
        ],
    ) {
        return Some(("develops_toward", TripleViewKind::Development, 0.75));
    }
    None
}

fn infer_relation_from_description(desc: &str) -> (&'static str, TripleViewKind) {
    let lower = desc.to_lowercase();
    if matches_any(&lower, &["敌", "宿敌", "仇", "对手", "rival", "enemy"]) {
        ("opposed_to", TripleViewKind::World)
    } else if matches_any(
        &lower,
        &[
            "友", "伙伴", "同伴", "搭档", "信赖", "friend", "ally", "partner",
        ],
    ) {
        ("allied_with", TripleViewKind::World)
    } else if matches_any(
        &lower,
        &["认为", "觉得", "怀疑", "敬畏", "believes", "trusts"],
    ) {
        ("attitude_toward", TripleViewKind::Belief)
    } else {
        ("related_to", TripleViewKind::World)
    }
}

fn is_likely_entity_name(label: &str) -> bool {
    let count = label.chars().count();
    (1..=16).contains(&count)
        && !matches!(
            label.to_lowercase().as_str(),
            "备注" | "说明" | "总结" | "note" | "notes" | "summary" | "description"
        )
}

fn split_entity_values(raw: &str) -> Vec<String> {
    raw.split(['、', '，', ',', '/', ';', '；'])
        .map(|part| {
            let trimmed = part.trim();
            // Strip parenthetical annotations such as `标枪（皇家驱逐舰）`.
            let before_paren = trimmed.split(['(', '（']).next().unwrap_or(trimmed).trim();
            before_paren
                .trim_matches(['"', '\'', '「', '」', '《', '》', '【', '】'])
                .trim()
        })
        .filter(|tok| {
            let len = tok.chars().count();
            (1..=28).contains(&len)
        })
        .take(6)
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::world_info::compiler::ir::SourceSpan;

    fn make_entry(book: &str, uid: i64, comment: &str, keys: &[&str], content: &str) -> WorldEntry {
        let mut entry = WorldEntry::new_default(book, uid, 10_000);
        entry.comment = comment.to_string();
        entry.keys = keys.iter().map(|s| s.to_string()).collect();
        entry.content = content.to_string();
        entry.content_sha256 = sha256_hex(content);
        entry.token_count = estimate_tokens_fast(content);
        entry
    }

    #[test]
    fn laffey_style_multi_section_xml_entry_splits_into_exact_cjk_utf8_spans_and_facets() {
        let content = r#"<拉菲>
<基础信息>
姓名：拉菲（Laffey）
阵营：白鹰
舰种：本森级驱逐舰，经常处于半梦半醒状态，喜欢喝可乐与睡觉，但在危急时刻会展现惊人的战斗直觉与毅力。即便在炮火纷飞的港区演习中，她也会先确认枕头和指挥官的位置，再慢悠悠地举起舰装炮塔进入迎战姿态。日常在港区执勤时总能凭借极高的夜战直觉提前发现逼近的敌舰信号，并在关键时刻顶住前线压力。
</基础信息>
<外貌>
拉菲有着柔和的白色长发，头顶佩戴标志性的白色兔耳发饰，双眼是略带惺忪睡意的绯红色瞳孔。身形娇小纤细，表情常常显得呆萌而缺乏波澜，只有在提到睡眠或氧气可乐时才会微微亮起神采。在阳光洒落港湾栈桥的午后，她垂落的发梢会泛起柔和银光，微垂的眼睑让人一眼便感受到浓浓的困意。
</外貌>
<服装>
日常身着白鹰驱逐舰风格的红白水手服与短裙，领口系着宽大的红色领结，腿上是过膝白袜与小皮鞋，背后挂载着紧凑的驱逐舰舰装模块与双联装主炮。外套袖口略长于指尖，行走时裙摆与领结随海风轻轻摆动，出击时会利落地扣好舰装挂扣。
</服装>
<性格>
性格极其慵懒嗜睡，随时随地都能找个角落打盹，说话节奏缓慢且直率。然而她内心对指挥官与同伴怀有深厚信赖，面对强敌绝不退缩，具备所罗门战神般的冷静与执着。哪怕敌方主力舰队压境，她也会在轻声叹气后稳稳守住同伴身前的位置。
</性格>
<语音风格>
说话简短、轻柔，夹杂哈欠与停顿。口癖包括"拉菲……困了"、"指挥官，可以借肩膀靠一下吗"以及"歼灭模式，启动"。情绪波动不大，却句句真诚。面对熟识的伙伴时语尾会更加放松，偶尔会冒出一针见血的直白吐槽。
</语音风格>
<人际关系>
- 标枪：皇家驱逐舰挚友，经常一起在港区散步与参加茶会，每当拉菲在长椅上睡过头时总会温柔地叫醒她。
- Z23：认真负责的铁血同伴，总是在拉菲快睡着时提醒她完成训练，也会默默帮忙整理战术笔记。
- 绫波：重樱同伴，两人常在安静的角落并肩发呆，不用多说话也能彼此理解对方的节奏。
</人际关系>
</拉菲>"#;

        assert!(estimate_tokens_fast(content) > LONG_ENTRY_SPLIT_TOKENS);
        let entry = make_entry("碧蓝航线", 101, "拉菲", &["拉菲", "Laffey"], content);
        let bundle = compile_entry_locally(&entry, 123_456);

        assert_eq!(bundle.entry.role_kind, EntrySemanticRole::DeclarativeEntity);
        assert_eq!(bundle.entry.audience, EntryAudience::Foreground);
        assert_eq!(bundle.entry.ir_version, WORLD_IR_VERSION);
        assert!(estimate_tokens_fast(&bundle.entry.core_card) <= CORE_CARD_MAX_TOKENS);
        assert_eq!(bundle.units.len(), 6);

        let facets: Vec<&str> = bundle.units.iter().map(|u| u.facet.as_str()).collect();
        assert_eq!(
            facets,
            vec![
                "core",
                "appearance",
                "outfit",
                "personality",
                "voice",
                "relationships"
            ]
        );

        // Verify strict non-overlapping ascending UTF-8 byte spans & exact roundtrip slice extraction.
        let mut prev_end = 0usize;
        for unit in &bundle.units {
            assert!(unit.byte_start >= prev_end);
            assert!(unit.byte_start < unit.byte_end);
            let span: SourceSpan = unit.source_span();
            let extracted = span
                .extract_slice(&entry.content)
                .expect("span must extract valid UTF-8 slice");
            assert!(!extracted.is_empty());
            assert!(estimate_tokens_fast(&unit.compact_text) <= COMPACT_TEXT_MAX_TOKENS);
            prev_end = unit.byte_end;
        }

        // Verify deterministic triple extraction: facets, alias, faction, and relationships.
        assert!(
            bundle
                .triples
                .iter()
                .any(|t| t.subject == "拉菲" && t.predicate == "belongs_to" && t.object == "白鹰")
        );
        assert!(
            bundle
                .triples
                .iter()
                .any(|t| t.subject == "拉菲" && t.predicate == "alias" && t.object == "Laffey")
        );
        assert!(
            bundle
                .triples
                .iter()
                .any(|t| t.subject == "拉菲" && t.predicate == "allied_with" && t.object == "标枪")
        );
    }

    #[test]
    fn ambiguous_arknights_short_key_generates_disambiguation_hints() {
        let content = "阵营：罗德岛\n代号：W\n萨卡兹雇佣兵出身的爆破专家，曾隶属巴别塔与整合运动。";
        let entry = make_entry(
            "明日方舟",
            7,
            "W（萨卡兹爆破专家）",
            &["W", "萨卡兹爆破手"],
            content,
        );
        let bundle = compile_entry_locally(&entry, 200_000);

        assert!(!bundle.entry.disambiguation_hints.is_empty());
        assert!(
            bundle
                .entry
                .disambiguation_hints
                .contains(&"明日方舟".to_string())
        );
        assert!(
            bundle
                .entry
                .disambiguation_hints
                .contains(&"罗德岛".to_string())
        );
    }

    #[test]
    fn skipped_system_background_and_guarded_sql_entries_emit_zero_units_and_triples() {
        let mvu_update = make_entry("系统", 1, "01_[mvu_update] 状态同步", &[], "更新变量");
        let b1 = compile_entry_locally(&mvu_update, 1);
        assert_eq!(b1.entry.audience, EntryAudience::BackgroundUpdaterOnly);
        assert!(b1.units.is_empty());
        assert!(b1.triples.is_empty());

        let sql_guarded = make_entry(
            "任务",
            2,
            "隐藏任务",
            &["任务"],
            r#"<if sql="SELECT done FROM quests">解锁隐藏结局</if>"#,
        );
        let b2 = compile_entry_locally(&sql_guarded, 1);
        assert!(b2.entry.guarded_external_predicate.is_some());
        assert!(b2.units.is_empty());
        assert!(b2.triples.is_empty());

        let acu_skill = make_entry(
            "文风包",
            3,
            r#"五感描写引擎 ACU_SKILL_META_START {"description":"强化五感细节","trigger_when":"进入新环境时"} ACU_SKILL_META_END"#,
            &["感官"],
            "描写场景时优先使用嗅觉、触觉与光影细节，避免抽象概括。",
        );
        let b3 = compile_entry_locally(&acu_skill, 1);
        assert_eq!(b3.entry.compiler_mode, CompilerSourceMode::AcuImported);
        assert_eq!(b3.entry.role_kind, EntrySemanticRole::ProceduralSkill);
        assert_eq!(b3.units.len(), 1);
        assert_eq!(b3.units[0].domain_slot, "sensory_craft");
        assert_eq!(b3.units[0].exclusive_group, "skill:sensory_craft");
        assert_eq!(b3.units[0].activation_condition, "进入新环境时");
    }

    #[test]
    fn deduplicate_skill_units_merges_near_duplicates_in_same_slot_preserving_richest() {
        let brief_skill = make_entry(
            "文风A",
            10,
            "感官描写引擎A",
            &[],
            "进入场景描写时优先刻画光影质感、空气气味与物体触感，禁止空洞堆砌华丽形容词，让动作带动环境细节自然流露。",
        );
        let richer_skill = make_entry(
            "文风B",
            11,
            "感官描写引擎B（完整版）",
            &[],
            "进入场景描写时优先刻画光影质感、空气气味与物体触感，禁止空洞堆砌华丽形容词，让动作带动环境细节自然流露，并在转场时补足声音回响与温差变化。",
        );
        let distinct_slot = make_entry(
            "规则",
            12,
            "战斗检定机制",
            &[],
            "战斗检定采用1d20加敏捷修正，超过目标护甲等级即命中并结算伤害。",
        );

        let b_brief = compile_entry_locally(&brief_skill, 1);
        let b_rich = compile_entry_locally(&richer_skill, 1);
        let b_mech = compile_entry_locally(&distinct_slot, 1);

        let mut all_units = Vec::new();
        all_units.extend(b_brief.units);
        all_units.extend(b_rich.units);
        all_units.extend(b_mech.units);
        assert_eq!(all_units.len(), 3);

        let deduped = deduplicate_skill_units(all_units);
        assert_eq!(deduped.len(), 2);
        assert!(deduped.iter().any(|u| u.uid == 11));
        assert!(!deduped.iter().any(|u| u.uid == 10));
        assert!(deduped.iter().any(|u| u.uid == 12));
    }

    #[test]
    fn build_book_manifest_aggregates_counts_slots_and_role() {
        let e1 = make_entry("混合书", 1, "阿米娅", &["阿米娅"], "罗德岛公开领袖。");
        let e2 = make_entry(
            "混合书",
            2,
            "叙事美学与反八股文风",
            &[],
            "保持克制冷静的叙事节奏。",
        );
        let e3 = make_entry("混合书", 3, "[initvar] 初始化", &[], "{}");
        let bundles = vec![
            compile_entry_locally(&e1, 100),
            compile_entry_locally(&e2, 100),
            compile_entry_locally(&e3, 100),
        ];

        let manifest = build_book_manifest("混合书", 5, &bundles, 200);
        assert_eq!(manifest.book_name, "混合书");
        assert_eq!(manifest.book_revision, 5);
        assert_eq!(manifest.book_role, "hybrid_worldbook");
        assert_eq!(manifest.entity_count, 1);
        assert_eq!(manifest.compiled_entry_count, 3);
        assert_eq!(manifest.skill_slots, vec!["prose_style".to_string()]);
        assert_eq!(manifest.updated_at_ms, 200);
    }

    #[test]
    fn splits_long_markdown_bracket_and_unstructured_cjk_entries_with_valid_utf8_spans() {
        // 1. Markdown heading split + Belief/Development triple views.
        let md_body = format!(
            "## 外貌特征\n{}\n\n## 背景故事\n{}\n\n## 心理与目标\n看法：怀疑议会高层的真实动机\n目标：找回失落的源石研究手稿\n{}",
            "银灰色的短发在矿区灰尘中依旧整洁，深邃瞳孔带着审视一切的冷静锋芒。".repeat(9),
            "曾经隶属维多利亚边境科研所，因一场突如其来的天灾失去故乡与导师。".repeat(9),
            "她始终在暗中收集各地天灾信标的异常读数。".repeat(8),
        );
        let md_entry = make_entry("泰拉", 21, "艾雅法拉档案", &["艾雅法拉"], &md_body);
        let md_bundle = compile_entry_locally(&md_entry, 1);
        assert_eq!(md_bundle.units.len(), 3);
        assert!(
            md_bundle
                .triples
                .iter()
                .any(|t| t.view_kind == TripleViewKind::Belief)
        );
        assert!(
            md_bundle
                .triples
                .iter()
                .any(|t| t.view_kind == TripleViewKind::Development)
        );
        for unit in &md_bundle.units {
            assert!(
                unit.source_span()
                    .extract_slice(&md_entry.content)
                    .is_some()
            );
        }

        // 2. `【...】` header split.
        let bracket_body = format!(
            "【战斗能力】\n{}\n【语音风格】\n{}",
            "擅长中距离源石技艺压制与战术掩护，能够在复杂街巷中迅速建立火力交叉点。".repeat(11),
            "语气温和却暗含警告，句尾常带轻微停顿，绝不使用浮夸的修辞。".repeat(11),
        );
        let br_entry = make_entry("泰拉", 22, "能天使", &["能天使"], &bracket_body);
        let br_bundle = compile_entry_locally(&br_entry, 1);
        assert_eq!(br_bundle.units.len(), 2);
        assert_eq!(br_bundle.units[0].facet, "abilities");
        assert_eq!(br_bundle.units[1].facet, "voice");

        // 3. Unstructured wall of Chinese text (no headings, no newlines) splits safely at UTF-8 boundaries.
        let wall =
            "黎明前的切尔诺伯格街道笼罩在细雨与浓雾中，废墟间回荡着巡逻队的沉重脚步声。".repeat(25);
        let wall_entry = make_entry("泰拉", 23, "切尔诺伯格废墟", &["切尔诺伯格"], &wall);
        let wall_bundle = compile_entry_locally(&wall_entry, 1);
        assert!(wall_bundle.units.len() >= 2);
        let mut last_end = 0usize;
        for unit in &wall_bundle.units {
            assert!(unit.byte_start >= last_end);
            assert!(unit.byte_start < unit.byte_end);
            assert!(
                unit.source_span()
                    .extract_slice(&wall_entry.content)
                    .is_some()
            );
            last_end = unit.byte_end;
        }
    }

    #[test]
    fn character_encyclopedia_entry_with_acu_meta_compiles_as_clean_entity_facets() {
        let content = format!(
            "<core_profile>\n舰船全称：沧溟号轻巡洋舰\n舰船代号：沧溟\n舷号：CL-09\n阵营：东煌\n{}\n</core_profile>\n<outfits>\n{}\n</outfits>\n<voice_lines>\n{}\n</voice_lines>\n<combat_records>\n{}\n</combat_records>",
            "出身沧海造船厂的实验型轻巡，冷静沉稳，善于利用海雾掩护编队突袭。".repeat(6),
            "常服为深海蓝立领军装与银色暗纹披风，礼装则配以珍珠发簪与渐变海浪纱裙。".repeat(6),
            "「潮汐涨落自有定数，指挥官只需看好航向即可。」「主炮装填完毕，准备齐射。」".repeat(6),
            "在东海护航演习中以精准的夜战雷击击沉多艘模拟重巡目标，荣获港区嘉奖。".repeat(6),
        );
        assert!(estimate_tokens_fast(&content) > LONG_ENTRY_SPLIT_TOKENS);

        let entry = make_entry(
            "角色百科全书",
            301,
            r#"沧溟-苍蓝舰装档案 <!-- ACU_SKILL_META_START {"entity":"沧溟","description":"沧溟角色卡","trigger_when":"沧溟出场时"} ACU_SKILL_META_END -->"#,
            &["沧溟", "CL-09"],
            &content,
        );
        let bundle = compile_entry_locally(&entry, 500_000);

        assert_eq!(bundle.entry.role_kind, EntrySemanticRole::DeclarativeEntity);
        assert_eq!(
            bundle.entry.compiler_mode,
            CompilerSourceMode::LocalHeuristic
        );
        assert_eq!(bundle.units.len(), 4);

        let facets: Vec<&str> = bundle.units.iter().map(|u| u.facet.as_str()).collect();
        assert_eq!(facets, vec!["core", "outfit", "voice", "abilities"]);

        for unit in &bundle.units {
            assert_eq!(unit.unit_kind, UnitKind::EntityFacet);
            assert_eq!(unit.domain_slot, format!("entity:{}", unit.facet));
            assert_eq!(unit.exclusive_group, "");
            assert!(
                !unit.title.contains("<!--"),
                "unit title leaked HTML comment marker: {}",
                unit.title
            );
            assert!(
                !unit.title.contains("ACU_SKILL_META_START"),
                "unit title leaked ACU marker: {}",
                unit.title
            );
            assert!(unit.title.starts_with("沧溟-苍蓝舰装档案"));
        }
    }

    #[test]
    fn sensory_engine_multi_section_entries_keep_all_units_in_sensory_craft_slot() {
        let make_sensory_body = |topic: &str| {
            format!(
                "## 一、核心触发原则\n{}\n\n## 二、细节拆解步骤\n{}\n\n## 三、标准扩写示范段落\n{}\n\n## 四、衔接提示与禁用事项\n{}",
                format!("进入关键特写时，围绕{topic}展开慢镜头细写，避免空洞概括。").repeat(6),
                format!("按照远景过渡、近景聚焦、微距留白三层递进刻画{topic}。").repeat(6),
                "她指尖掠过冰凉的青铜栏杆，薄雾沿着袖口缓缓下沉，远处灯塔投来微弱暖光。".repeat(6),
                "段落收束时自然交还动作节奏，禁止连续堆砌四个以上抽象形容词或打断对话流。"
                    .repeat(6),
            )
        };

        let engine_a = make_entry(
            "感官描写包",
            302,
            "视觉触觉描写引擎A",
            &["特写"],
            &make_sensory_body("视觉光影与指尖触觉"),
        );
        let engine_b = make_entry(
            "感官描写包",
            303,
            "气味氛围描写引擎B",
            &["氛围"],
            &make_sensory_body("空气气味与环境氛围"),
        );

        for entry in [&engine_a, &engine_b] {
            assert!(estimate_tokens_fast(&entry.content) > LONG_ENTRY_SPLIT_TOKENS);
            let bundle = compile_entry_locally(entry, 500_000);
            assert_eq!(bundle.entry.role_kind, EntrySemanticRole::ProceduralSkill);
            assert_eq!(bundle.units.len(), 4);
            for unit in &bundle.units {
                assert_eq!(unit.unit_kind, UnitKind::SkillDirective);
                assert_eq!(
                    unit.facet, "sensory_rule",
                    "section '{}' leaked out of sensory_rule",
                    unit.title
                );
                assert_eq!(unit.domain_slot, "sensory_craft");
                assert_eq!(unit.exclusive_group, "skill:sensory_craft");
            }
        }
    }

    #[test]
    fn multi_section_gameplay_mechanics_entry_uses_gameplay_mechanics_with_empty_exclusive_group() {
        let content = format!(
            "## 一、触发条件\n{}\n\n## 二、仪式流程步骤\n{}\n\n## 三、禁忌事项\n{}\n\n## 四、余波与结算\n{}",
            "角色灵能达到上限并尝试开启晋阶仪式时，必须于子夜点燃九盏引魂灯方可触发判定。"
                .repeat(6),
            "依次完成借灯、引雷、镇魂三步，每步需根据当前心境与资源储备进行风险检定。".repeat(6),
            "严禁在灯火熄灭前强行中断流程，亦不可借助他人道具替代自身核心灯芯。".repeat(6),
            "成功通过检定后结算增益并记录损耗数值；若灯灭失败则属性跌落并触发反噬惩罚。".repeat(6),
        );
        assert!(estimate_tokens_fast(&content) > LONG_ENTRY_SPLIT_TOKENS);

        let entry = make_entry(
            "玄渊界独有玩法规则书",
            304,
            "规则一：子夜祭坛仪式铁律",
            &["祭坛仪式", "晋阶检定"],
            &content,
        );
        let bundle = compile_entry_locally(&entry, 500_000);

        assert_eq!(bundle.entry.role_kind, EntrySemanticRole::ProceduralSkill);
        assert_eq!(bundle.units.len(), 4);
        for unit in &bundle.units {
            assert_eq!(unit.unit_kind, UnitKind::SkillDirective);
            assert_eq!(
                unit.facet, "mechanics",
                "section '{}' should stay mechanics",
                unit.title
            );
            assert_eq!(unit.domain_slot, "gameplay_mechanics");
            assert_eq!(unit.exclusive_group, "");
        }
    }

    #[test]
    fn prose_style_charter_keeps_priority_rule_section_in_prose_style_slot() {
        let content = format!(
            "## 一、总则与叙事基调\n{}\n\n## 二、对话与动作节奏\n{}\n\n## 三、规则与美学的优先级裁决\n{}",
            "全文保持克制凝练的东方奇幻白描风格，以精准动词替代空泛修饰语。".repeat(8),
            "角色对话需保留性格留白与潜台词，禁止替用户决策或抢夺主角心理活动。".repeat(8),
            "当局部写作规则与整体叙事美学发生冲突时，以故事张力与人物真实感作为最高裁决标准。"
                .repeat(8),
        );
        assert!(estimate_tokens_fast(&content) > LONG_ENTRY_SPLIT_TOKENS);

        let entry = make_entry(
            "叙事宪章",
            305,
            "美学文风宪章·全局叙事规范",
            &["文风"],
            &content,
        );
        let bundle = compile_entry_locally(&entry, 500_000);

        assert_eq!(bundle.entry.role_kind, EntrySemanticRole::ProceduralSkill);
        assert_eq!(bundle.units.len(), 3);
        for unit in &bundle.units {
            assert_eq!(unit.unit_kind, UnitKind::SkillDirective);
            assert_eq!(
                unit.facet, "style_rule",
                "section '{}' should remain style_rule",
                unit.title
            );
            assert_eq!(unit.domain_slot, "prose_style");
            assert_eq!(unit.exclusive_group, "skill:prose_style");
        }
    }

    #[test]
    fn markdown_leading_top_title_stub_coalesces_into_first_section_preserving_utf8_spans() {
        let content = format!(
            "# Top Title：子夜仪式总纲\n\n## Section 1：触发与禁忌\n{}\n\n## Section 2：余波与惩罚\n{}",
            "角色临近高阶仪式开启之际，必须前往旧塔典当行借来霜骨灯，严禁点燃普通灯烛或矿石火把。"
                .repeat(9),
            "仪式结束后须在三个时辰内原路归还灯盏，若逾期未还或灯油燃尽则属性受损并触发反噬。"
                .repeat(9),
        );
        assert!(estimate_tokens_fast(&content) > LONG_ENTRY_SPLIT_TOKENS);

        let entry = make_entry(
            "玄渊界规则书",
            306,
            "子夜仪式总纲",
            &["子夜仪式", "霜骨灯"],
            &content,
        );
        let bundle = compile_entry_locally(&entry, 500_000);

        assert_eq!(
            bundle.units.len(),
            2,
            "leading `# Top Title` stub must coalesce into Section 1 instead of producing an orphan unit"
        );

        let first_slice = bundle.units[0]
            .source_span()
            .extract_slice(&entry.content)
            .expect("first span must be valid UTF-8");
        let second_slice = bundle.units[1]
            .source_span()
            .extract_slice(&entry.content)
            .expect("second span must be valid UTF-8");

        assert_eq!(bundle.units[0].byte_start, 0);
        assert!(bundle.units[0].byte_start < bundle.units[0].byte_end);
        assert!(bundle.units[0].byte_end <= bundle.units[1].byte_start);
        assert!(bundle.units[1].byte_start < bundle.units[1].byte_end);
        assert_eq!(bundle.units[1].byte_end, entry.content.len());
        assert!(first_slice.starts_with("# Top Title：子夜仪式总纲"));
        assert!(first_slice.contains("## Section 1：触发与禁忌"));
        assert!(second_slice.starts_with("## Section 2：余波与惩罚"));
        assert!(second_slice.ends_with("触发反噬。"));
        assert!(bundle.units[0].token_count >= MIN_HEADER_SECTION_STUB_TOKENS);
        assert!(bundle.units[1].token_count >= MIN_HEADER_SECTION_STUB_TOKENS);
    }

    #[test]
    fn guarded_cond_sql_predicate_emits_zero_units() {
        let entry = make_entry(
            "BanG! Cross·世界书",
            401,
            "隐藏角色状态分支",
            &["爱音"],
            r#"<if cond="sql:SELECT EXISTS(SELECT 1 FROM isekai_character_state WHERE name='千早爱音')">千早爱音正独自在练习室调弦。</if>"#,
        );
        let bundle = compile_entry_locally(&entry, 600_000);

        assert_eq!(bundle.entry.role_kind, EntrySemanticRole::Executable);
        assert_eq!(
            bundle.entry.guarded_external_predicate.as_deref(),
            Some("guarded_sql_if_predicate")
        );
        assert!(bundle.units.is_empty());
        assert!(bundle.triples.is_empty());
    }

    #[test]
    fn bom_prefixed_character_information_yaml_splits_cleanly_including_skin_outfits() {
        let skin_one_detail = "身穿宽松白色睡衣与浅蓝条纹围裙，睡眼惺忪地抱着小熊抱枕处理港区杂务，走两步就想找沙发打盹。".repeat(11);
        let skin_two_detail = "换上重樱新年风格的绯红和服与雪白毛领披肩，手里举着晶莹剔透的苹果糖，兔耳在冬日微风里轻轻晃动。".repeat(11);
        let voice_detail = "「拉菲……今天也想早点休息。」「指挥官，可以把肩膀借拉菲靠五分钟吗？」「氧气可乐喝完了，需要补充。」".repeat(4);

        let content = format!(
            "\u{FEFF}<character_information character=\"拉菲\">\n核心身份:\n  姓名: 拉菲\n  代号: Laffey\n  阵营: 白鹰\n  稀有度: 精锐\n外貌:\n  柔和的白色长发配标志性白色兔耳发饰，绯红色惺忪双瞳与娇小纤细的身形。\n换装:\n - 名称: 睡意满满忙碌DAY\n   描述: {skin_one_detail}\n - 名称: 雪兔与苹果糖\n   描述: {skin_two_detail}\n台词:\n  主界面台词: {voice_detail}\n  摸头台词: 指挥官的手，很温暖，拉菲快要睡着了。\n</character_information>"
        );
        assert!(estimate_tokens_fast(&content) > LONG_ENTRY_SPLIT_TOKENS);

        let entry = make_entry(
            "碧蓝航线加强版",
            402,
            r#"拉菲 <!-- ACU_SKILL_META_START {"version":1,"description":"白鹰驱逐舰拉菲角色卡"} ACU_SKILL_META_END -->"#,
            &["拉菲", "Laffey"],
            &content,
        );
        let bundle = compile_entry_locally(&entry, 600_000);

        assert_eq!(bundle.entry.role_kind, EntrySemanticRole::DeclarativeEntity);
        assert_eq!(
            bundle.entry.compiler_mode,
            CompilerSourceMode::LocalHeuristic
        );
        assert!(
            bundle.units.len() >= 5,
            "expected split YAML + skin units, got {}",
            bundle.units.len()
        );

        let mut prev_end = 0usize;
        for unit in &bundle.units {
            assert!(unit.byte_start >= prev_end);
            assert!(unit.byte_start < unit.byte_end);
            let extracted = unit
                .source_span()
                .extract_slice(&entry.content)
                .expect("span must extract valid UTF-8 slice");
            assert!(
                !extracted.starts_with('\u{FEFF}'),
                "BOM must be stripped from compiled spans"
            );
            assert!(!extracted.contains("<character_information"));
            assert!(!extracted.contains("</character_information>"));
            prev_end = unit.byte_end;
        }

        assert_eq!(bundle.units[0].facet, "core");
        assert!(
            bundle
                .units
                .iter()
                .any(|u| u.facet == "outfit" && u.title.contains("睡意满满忙碌DAY")),
            "expected outfit unit for 睡意满满忙碌DAY, got titles: {:?}",
            bundle
                .units
                .iter()
                .map(|u| (&u.facet, &u.title))
                .collect::<Vec<_>>()
        );
        assert!(
            bundle
                .units
                .iter()
                .any(|u| u.facet == "outfit" && u.title.contains("雪兔与苹果糖"))
        );
        assert!(bundle.units.iter().any(|u| u.facet == "voice"));
    }

    #[test]
    fn real_global_nsfw_and_adult_sensory_books_classify_into_sensory_craft_slot() {
        let e1 = make_entry(
            "人外nsfw",
            403,
            "异种亲密感官描写",
            &["人外"],
            "描写异形或人外亲密互动时，重点刻画皮肤温差、呼吸频率与细微触感层次。",
        );
        let e2 = make_entry(
            "通用情色感官辞典v1.0",
            404,
            "常见体位与感官描写参考",
            &["感官细节"],
            "整理不同亲密姿态下的肢体承重、视线交错与呼吸节奏描写参考词条。",
        );

        for entry in [&e1, &e2] {
            let bundle = compile_entry_locally(entry, 600_000);
            assert_eq!(bundle.entry.role_kind, EntrySemanticRole::ProceduralSkill);
            assert_eq!(bundle.units.len(), 1);
            assert_eq!(bundle.units[0].unit_kind, UnitKind::SkillDirective);
            assert_eq!(bundle.units[0].facet, "sensory_rule");
            assert_eq!(bundle.units[0].domain_slot, "sensory_craft");
            assert_eq!(bundle.units[0].exclusive_group, "skill:sensory_craft");
        }
    }

    #[test]
    fn story_entry_with_acu_description_only_stays_declarative_entity() {
        let entry = make_entry(
            "BanG! Cross·世界书",
            405,
            r#"MyGO剧情01·灯与爱音相遇 <!-- ACU_SKILL_META_START {"version":1,"description":"MyGO剧情01·灯与爱音相遇"} ACU_SKILL_META_END -->"#,
            &["MyGO剧情01"],
            "放学后的羽丘女子学园，刚从伦敦转回日本的千早爱音误打误撞推开天文部教室，与喜欢收集奇特石子的高松灯正式结识。",
        );
        let bundle = compile_entry_locally(&entry, 600_000);

        assert_eq!(bundle.entry.role_kind, EntrySemanticRole::DeclarativeEntity);
        assert_eq!(
            bundle.entry.compiler_mode,
            CompilerSourceMode::LocalHeuristic
        );
        assert_eq!(bundle.units.len(), 1);
        assert_eq!(bundle.units[0].unit_kind, UnitKind::EntityFacet);
        assert!(!bundle.units[0].title.contains("ACU_SKILL_META_START"));
    }

    #[test]
    fn unclosed_world_module_tag_headers_split_into_distinct_units_and_keep_module_heading() {
        let outfit_sub_a = "上装优先根据季节气温与室内外光照组合材质，严禁直接复用前两回合出现过的颜色或款式标签。".repeat(11);
        let outfit_sub_b =
            "随身配饰与鞋履需随行程切换，例如雨天优先防水短靴与透明折伞，居家则改为毛绒拖鞋。"
                .repeat(11);
        let weather_body = "每日晨昏根据节气与气压梯度动态生成风速、湿度与能见度变化，并同步影响街头行人衣着与交通节奏。".repeat(6);
        let rumor_body = "街区茶馆与便利店柜台每三日刷新一条地方传闻，需与近期角色行动轨迹产生因果呼应，禁止空降无关事件。".repeat(6);

        let content = format!(
            "<WORLD_generative_rules_林妙妙服装生成器>\n## 上装搭配\n{outfit_sub_a}\n\n## 配饰与鞋履\n{outfit_sub_b}\n\n<WORLD_generative_rules_都市天气演化>\n<div>\n{weather_body}\n</div>\n\n<RULE_街区传闻刷新>\n{rumor_body}"
        );
        assert!(estimate_tokens_fast(&content) > LONG_ENTRY_SPLIT_TOKENS);

        let entry = make_entry("规则合集", 501, "🧩生成规则", &["生成规则"], &content);
        let bundle = compile_entry_locally(&entry, 700_000);

        // First oversized `<WORLD_...>` module subdivides into 2 sub-units while retaining its
        // module heading; the other two modules remain distinct units (total = 4).
        assert_eq!(
            bundle.units.len(),
            4,
            "expected 4 module/sub-module units, got titles: {:?}",
            bundle.units.iter().map(|u| &u.title).collect::<Vec<_>>()
        );

        let mut prev_end = 0usize;
        for unit in &bundle.units {
            assert!(unit.byte_start >= prev_end);
            assert!(unit.byte_start < unit.byte_end);
            let extracted = unit
                .source_span()
                .extract_slice(&entry.content)
                .expect("span must extract valid UTF-8 slice");
            assert!(!extracted.is_empty());
            prev_end = unit.byte_end;
        }

        // Oversized module sub-units preserve the `<WORLD_...>` module heading.
        assert!(
            bundle.units[0]
                .title
                .contains("WORLD_generative_rules_林妙妙服装生成器")
        );
        assert!(
            bundle.units[1]
                .title
                .contains("WORLD_generative_rules_林妙妙服装生成器")
        );
        assert!(
            bundle.units[2]
                .title
                .contains("WORLD_generative_rules_都市天气演化")
        );
        assert!(bundle.units[3].title.contains("RULE_街区传闻刷新"));

        // Known HTML tags like `<div>` must NOT be mistaken for standalone module headers.
        assert!(!bundle.units.iter().any(|u| u.title.contains("div")));
    }

    #[test]
    fn ejs_control_boilerplate_stripped_from_compact_text_preserving_facts_and_exact_spans() {
        // 1. Conditional/control-flow EJS MUST NEVER concatenate mutually exclusive branches.
        let conditional_content = r#"雾宁情报档案
<% { const s = getvar('stat_data'); const main = s && s.characters && s.characters['雾宁']; const own = Boolean(main && main.recruited); if (main && own) { %>
雾宁代号鸦爪，隶属白银之城暗影分部，常驻旧钟楼三层情报室。
当前信任度：<%= s.trust %>，活跃据点：<%- getvar('stat_data.characters.雾宁.safehouse.address') -%>。
<% } else if (main && main.met) { %>
仅知雾宁行动极其隐秘，雨夜常穿深灰风衣出没于货运码头。
<% } else { %>
尚未在白银之城遭遇此人。
<% } } %>"#;

        let entry = make_entry(
            "白银之城",
            22,
            "雾宁",
            &["雾宁", "鸦爪"],
            conditional_content,
        );
        let bundle = compile_entry_locally(&entry, 700_000);

        assert!(bundle.entry.requires_runtime_eval);
        assert_eq!(bundle.units.len(), 1);
        let unit = &bundle.units[0];
        assert!(unit.requires_runtime_eval);

        // Keeps safe static prefix before the first control-flow block + runtime marker,
        // never flattening mutually exclusive branches or leaking EJS boilerplate.
        assert!(unit.compact_text.contains("雾宁情报档案"));
        assert!(unit.compact_text.contains(DYNAMIC_EJS_RUNTIME_MARKER));
        assert!(!unit.compact_text.contains("雾宁代号鸦爪"));
        assert!(!unit.compact_text.contains("尚未在白银之城遭遇此人"));
        assert!(!unit.compact_text.contains("const s ="));
        assert!(!unit.compact_text.contains("else if"));
        assert!(!unit.compact_text.contains("<%"));
        assert!(!unit.compact_text.contains("%>"));
        assert!(!bundle.entry.core_card.contains("const s ="));
        assert!(bundle.entry.core_card.contains("雾宁情报档案"));
        assert!(bundle.entry.core_card.contains(DYNAMIC_EJS_RUNTIME_MARKER));

        // Raw `entry.content` and `source_span` byte offsets remain 100% verbatim and byte-accurate.
        let extracted = unit
            .source_span()
            .extract_slice(&entry.content)
            .expect("exact raw span must extract valid UTF-8");
        assert_eq!(extracted, entry.content.trim());
        assert!(extracted.contains("const s = getvar('stat_data')"));

        // 2. Simple interpolation-only EJS (zero control-flow blocks) retains prose & placeholders
        //    while still flagging `requires_runtime_eval = true`.
        let interp_content = "雾宁代号鸦爪，当前信任度：<%= s.trust %>，活跃据点：<%- getvar('stat_data.characters.雾宁.safehouse.address') -%>。";
        let interp_entry = make_entry("白银之城", 24, "雾宁", &["雾宁"], interp_content);
        let interp_bundle = compile_entry_locally(&interp_entry, 700_000);
        assert!(interp_bundle.entry.requires_runtime_eval);
        assert!(interp_bundle.units[0].requires_runtime_eval);
        assert!(interp_bundle.units[0].compact_text.contains("雾宁代号鸦爪"));
        assert!(interp_bundle.units[0].compact_text.contains("s.trust"));
        assert!(interp_bundle.units[0].compact_text.contains("[变量]"));
        assert!(!interp_bundle.units[0].compact_text.contains("<%"));

        // Unclosed `<%` never swallows trailing natural-language text.
        let unclosed = "前言 <% if (broken) 雾宁代号鸦爪仍在场";
        assert_eq!(
            strip_ejs_control_tags_for_compact(unclosed),
            (unclosed.to_string(), false)
        );
    }

    #[test]
    fn conditional_ejs_door_branches_never_emit_contradictory_states_in_compact_or_core_card() {
        let content = "<% if (getvar('door_open')) { %>银门已开启，可以通过。<% } else { %>银门紧闭，禁止通过。<% } %>";
        let entry = make_entry("古老神殿", 25, "银门状态", &["银门"], content);
        let bundle = compile_entry_locally(&entry, 700_000);

        assert!(bundle.entry.requires_runtime_eval);
        assert_eq!(bundle.units.len(), 1);
        let unit = &bundle.units[0];
        assert!(unit.requires_runtime_eval);
        assert!(unit.compact_text.contains(DYNAMIC_EJS_RUNTIME_MARKER));
        assert!(!unit.compact_text.contains("银门已开启"));
        assert!(!unit.compact_text.contains("银门紧闭"));
        assert!(bundle.entry.core_card.contains("银门状态"));
        assert!(bundle.entry.core_card.contains(DYNAMIC_EJS_RUNTIME_MARKER));
        assert!(!bundle.entry.core_card.contains("银门已开启"));
        assert!(!bundle.entry.core_card.contains("银门紧闭"));

        // Raw verbatim source span stays completely intact for live TemplateSession evaluation.
        assert_eq!(
            unit.source_span().extract_slice(&entry.content),
            Some(content)
        );
    }

    #[test]
    fn pure_closed_ejs_control_flow_span_never_leaks_into_compact_text_or_core_card() {
        let pure_cf_ejs = "<% if (state.enabled) { %>\n<% } %>";
        let entry = make_entry("白银之城", 23, "状态开关", &["状态开关"], pure_cf_ejs);
        let bundle = compile_entry_locally(&entry, 700_000);

        assert!(bundle.entry.requires_runtime_eval);
        assert_eq!(bundle.units.len(), 1);
        let unit = &bundle.units[0];
        assert!(unit.requires_runtime_eval);
        assert_eq!(unit.compact_text, DYNAMIC_EJS_RUNTIME_MARKER);
        assert!(!unit.compact_text.contains("<%"));
        assert!(!unit.compact_text.contains("%>"));
        assert!(
            !bundle.entry.core_card.contains("<%"),
            "core_card must never leak raw EJS control boilerplate: {:?}",
            bundle.entry.core_card
        );
        assert!(!bundle.entry.core_card.contains("%>"));

        // `source_span` UTF-8 byte offsets remain 100% verbatim and byte-accurate into `entry.content`.
        let extracted = unit
            .source_span()
            .extract_slice(&entry.content)
            .expect("source_span must extract exact UTF-8 slice");
        assert_eq!(extracted, pure_cf_ejs);

        // `compact_unit_text` with `acu_meta` preserves non-empty description + runtime marker.
        let non_empty_acu = AcuSkillMeta {
            description: "状态开关控制逻辑".to_string(),
            trigger_when: String::new(),
        };
        assert_eq!(
            compact_unit_text(pure_cf_ejs, None, Some(&non_empty_acu)),
            format!("状态开关控制逻辑\n{DYNAMIC_EJS_RUNTIME_MARKER}")
        );
        let empty_acu = AcuSkillMeta {
            description: "   ".to_string(),
            trigger_when: String::new(),
        };
        assert_eq!(
            compact_unit_text(pure_cf_ejs, None, Some(&empty_acu)),
            DYNAMIC_EJS_RUNTIME_MARKER
        );

        // Non-branching pure EJS scriptlet never falls back to raw `<%` either.
        let pure_side_effect = "<% setvar('flag', 1); %>";
        assert_eq!(compact_unit_text(pure_side_effect, None, None), "");
        assert_eq!(
            compact_unit_text(pure_side_effect, None, Some(&non_empty_acu)),
            "状态开关控制逻辑"
        );

        // `build_core_card` skips empty units and never leaks raw EJS on the fallback path.
        let mut empty_unit = unit.clone();
        empty_unit.compact_text.clear();
        let mut prose_unit = unit.clone();
        prose_unit.unit_id = "白银之城#23#u01:appearance".to_string();
        prose_unit.facet = "appearance".to_string();
        prose_unit.compact_text = "雾宁雨夜常穿深灰风衣。".to_string();
        let multi_card = build_core_card(&entry, "状态开关", &[empty_unit, prose_unit], None);
        assert!(multi_card.contains("雾宁雨夜常穿深灰风衣。"));
        assert!(!multi_card.contains("<%"));

        let fallback_card = build_core_card(&entry, "状态开关", &[], None);
        assert_eq!(
            fallback_card,
            format!("状态开关 [状态开关]\n{DYNAMIC_EJS_RUNTIME_MARKER}")
        );
        assert!(!fallback_card.contains("<%"));
    }

    #[test]
    fn turn_contract_entries_compile_to_non_exclusive_turn_contract_slot() {
        let cases = [
            (
                "明日方舟v0.3",
                601,
                "[强调]:user锚定",
                "始终锚定博士身份与行动边界，禁止替用户说出对话或做出关键决策。",
            ),
            (
                "明日方舟v0.3",
                602,
                "[强调]:Mon3tr锚定",
                "Mon3tr保持冷峻寡言与绝对服从凯尔希指令的行为准则，不可随意改写性格与外貌。",
            ),
            (
                "明日方舟v0.3",
                603,
                "[强调]:防全知",
                "绝对禁止人物拥有上帝视角，未亲历场景的角色不可掌握暗处情报。",
            ),
            (
                "明日方舟v0.3",
                604,
                "[强调]:备注",
                "每楼必须维持时间线连续，并确保空间移动与物品去向前后一致。",
            ),
            (
                "魔龙物语",
                605,
                "【魔龙·状态栏】",
                "每次行动结束后必须在文末输出完整状态栏，同步时间、地点、生命值与服装状态。",
            ),
            (
                "魔龙物语",
                606,
                "A1_变量输出契约",
                "每次输出时严格遵守变量更新契约，仅变更本回合实际发生的数值。",
            ),
            (
                "魔龙物语",
                607,
                "A2_语言规范",
                "全文采用沉稳古雅的奇幻语域，统一角色语音与口癖，禁止出现现代网络梗。",
            ),
            (
                "通用规范",
                608,
                "核心输出指令",
                "每楼必须确认角色当前位置，绝对禁止人物拥有上帝视角或跨场景瞬移。",
            ),
        ];

        for (book, uid, comment, content) in cases {
            let entry = make_entry(book, uid, comment, &[], content);
            let bundle = compile_entry_locally(&entry, 800_000);

            assert_eq!(bundle.entry.ir_version, WORLD_IR_VERSION);
            assert_eq!(
                bundle.entry.role_kind,
                EntrySemanticRole::ProceduralSkill,
                "expected ProceduralSkill for {book}/{comment}"
            );
            assert!(!bundle.units.is_empty());
            for unit in &bundle.units {
                assert_eq!(unit.unit_kind, UnitKind::SkillDirective);
                assert_eq!(
                    unit.facet, "contract",
                    "expected contract facet for {book}/{comment}"
                );
                assert_eq!(
                    unit.domain_slot, "turn_contract",
                    "expected turn_contract slot for {book}/{comment}"
                );
                assert_eq!(
                    unit.exclusive_group, "",
                    "turn_contract entries must default to empty exclusive_group so siblings coexist ({book}/{comment})"
                );
            }
        }
    }

    #[test]
    fn rpg_doctrine_power_tier_and_cultivation_entries_compile_to_gameplay_mechanics() {
        let cases = [
            (
                "魔龙物语",
                611,
                "【魔龙·属性克制规则】",
                "光暗与四元素属性遵循相生相克规则，若逆属性施法则消耗翻倍且触发反噬判定。",
            ),
            (
                "魔龙物语",
                612,
                "[设定]:能力分级标准",
                "能力分级分为黑铁、白银、黄金、圣域四阶，跨阶交锋先手压制并减免半数伤害。",
            ),
            (
                "玄渊界",
                613,
                "世界观/灵能体系",
                "层级: 第1重 淬体 (Lv.1)\n层级: 第2重 引气 (Lv.2)\n每重需匹配对应数值上限。",
            ),
            (
                "魔龙物语",
                614,
                "战斗结算流程",
                "<combat_system>采用回合制结算，敏捷高者取得先手，击败首领按概率结算战利品。</combat_system>",
            ),
        ];

        for (book, uid, comment, content) in cases {
            let entry = make_entry(book, uid, comment, &[], content);
            let bundle = compile_entry_locally(&entry, 800_000);

            assert_eq!(
                bundle.entry.role_kind,
                EntrySemanticRole::ProceduralSkill,
                "expected ProceduralSkill for {book}/{comment}"
            );
            assert!(!bundle.units.is_empty());
            for unit in &bundle.units {
                assert_eq!(unit.unit_kind, UnitKind::SkillDirective);
                assert_eq!(
                    unit.facet, "mechanics",
                    "expected mechanics facet for {book}/{comment}"
                );
                assert_eq!(
                    unit.domain_slot, "gameplay_mechanics",
                    "expected gameplay_mechanics slot for {book}/{comment}"
                );
                assert_eq!(unit.exclusive_group, "");
            }
        }
    }

    #[test]
    fn global_sensual_and_nsfw_books_always_stay_sensory_craft_never_turn_contract() {
        let cases = [
            (
                "人外nsfw",
                621,
                "[强调]:人外亲密描写规范",
                "每楼必须细致刻画体温差、呼吸节奏与非人肌理触感。",
            ),
            (
                "通用五感描写引擎v2",
                622,
                "状态栏与气味层次描写",
                "每次输出时依据材质、湿度与温度展开环境气味层次刻画。",
            ),
            (
                "Sensory Atmosphere Pack",
                623,
                "[强调]:特写质感与行动选项",
                "围绕光影反射、表面触感与空气微动展开细腻慢镜头描写。",
            ),
            (
                "成人情色叙事细节包",
                624,
                "消费协议与感官节奏控制",
                "循序渐进刻画环境温度、呼吸变化与细腻触觉反馈。",
            ),
        ];

        for (book, uid, comment, content) in cases {
            let entry = make_entry(book, uid, comment, &[], content);
            let bundle = compile_entry_locally(&entry, 800_000);

            assert_eq!(
                bundle.entry.role_kind,
                EntrySemanticRole::ProceduralSkill,
                "expected ProceduralSkill for sensual pack {book}/{comment}"
            );
            assert!(!bundle.units.is_empty());
            for unit in &bundle.units {
                assert_eq!(unit.unit_kind, UnitKind::SkillDirective);
                assert_eq!(
                    unit.facet, "sensory_rule",
                    "sensual pack {book}/{comment} must remain sensory_rule"
                );
                assert_eq!(
                    unit.domain_slot, "sensory_craft",
                    "sensual pack {book}/{comment} must never become turn_contract"
                );
                assert_eq!(unit.exclusive_group, "skill:sensory_craft");
            }
        }
    }

    #[test]
    fn arknights_character_profile_entries_remain_declarative_entities() {
        let cases = [
            (
                631,
                "[角色]:阿米娅",
                "干员档案：阿米娅\n外貌：棕色长发与卡特斯兔耳。\n性格：温和而坚毅。\n服装：罗德岛黑色外套与蓝色内衬。\n技能与能力：掌握奇美拉源石技艺，可在战斗中释放高爆发源石技能。",
            ),
            (
                632,
                "[角色]:Mon3tr",
                "干员档案：Mon3tr\n外貌：由暗绿源石结晶与骨架组成的巨型造物。\n性格：冷静寡言，绝对服从凯尔希。\n语音：低沉嘶鸣与简短回应。\n能力与技能：具备高机动撕裂与真实伤害输出能力。",
            ),
        ];

        for (uid, comment, content) in cases {
            let entry = make_entry("明日方舟v0.3", uid, comment, &[], content);
            let bundle = compile_entry_locally(&entry, 800_000);

            assert_eq!(
                bundle.entry.role_kind,
                EntrySemanticRole::DeclarativeEntity,
                "character card {comment} must stay DeclarativeEntity"
            );
            assert!(!bundle.units.is_empty());
            for unit in &bundle.units {
                assert_eq!(unit.unit_kind, UnitKind::EntityFacet);
                assert!(
                    unit.domain_slot.starts_with("entity:"),
                    "character card {comment} must use entity:* domain_slot, got {}",
                    unit.domain_slot
                );
            }
        }
    }

    #[test]
    fn trigger_intents_extract_structured_rule_metadata_and_split_compound_keys() {
        let slice = "\n\nrule_name: 寒潮围城·冰霜领域压制机制\nrule_key: 冰霜风暴,霜蚀护甲,极寒失温,冰晶连锁\nTAGS：系统 | 极寒 / 暗黑美学 | A | 超长无效意图候选字符串超过二十四个字符上限不应被收录\n";
        let keys = vec!["烈焰，寒冰".to_string(), "/ignored/i".to_string()];

        let intents = build_trigger_intents(UnitKind::SkillDirective, "sensory_rule", &keys, slice);
        assert_eq!(intents.len(), 10);
        assert_eq!(
            intents,
            vec![
                "scene_description",
                "sensory_detail",
                "烈焰",
                "寒冰",
                "寒潮围城",
                "冰霜领域压制机制",
                "冰霜风暴",
                "霜蚀护甲",
                "极寒失温",
                "冰晶连锁",
            ]
        );

        // Case-insensitive deduplication, generic/short/overlong filtering, and 12-non-empty-line window.
        let mut lines = vec![
            "rule_keys: Scene_Description, 寒潮围城, 规则, X".to_string(),
            "tags: [极寒失温, 暗黑美学]".to_string(),
        ];
        for idx in 0..10 {
            lines.push(format!("正文行{idx}：保持叙事连贯性。"));
        }
        lines.push("rule_key: 超出扫描窗口之外的关键词".to_string());
        let windowed_slice = lines.join("\n");

        let deduped = build_trigger_intents(
            UnitKind::SkillDirective,
            "sensory_rule",
            &["寒潮围城".to_string()],
            &windowed_slice,
        );
        assert_eq!(
            deduped,
            vec![
                "scene_description",
                "sensory_detail",
                "寒潮围城",
                "极寒失温",
                "暗黑美学",
            ]
        );

        // Disambiguation hints also split compound keys cleanly.
        let compound_entry = make_entry(
            "元素法术集",
            640,
            "冰火细节",
            &["W，烈焰，寒冰"],
            "围绕冷热温差与光影闪烁展开细致描写。",
        );
        let bundle = compile_entry_locally(&compound_entry, 900_000);
        assert_eq!(bundle.entry.ir_version, WORLD_IR_VERSION);
        assert!(
            bundle
                .entry
                .disambiguation_hints
                .contains(&"烈焰".to_string())
        );
        assert!(
            bundle
                .entry
                .disambiguation_hints
                .contains(&"寒冰".to_string())
        );
        assert!(
            !bundle
                .entry
                .disambiguation_hints
                .iter()
                .any(|h| h.contains('，'))
        );
    }

    #[test]
    fn medium_length_entry_under_650_tokens_stays_intact_without_over_fragmentation() {
        // ~480 tokens (above old 350 threshold, below new 650 threshold): must stay 1 intact unit.
        let medium_content = format!(
            "## 一、背景概述\n{}\n\n## 二、细节描述\n{}",
            "白银之城旧港口在冬夜常年被浓雾与海风笼罩，货栈钟楼每隔一小时鸣响一次低沉铜钟。"
                .repeat(6),
            "巡夜人提着防风油灯沿石阶巡查栈桥与仓库暗门，记录每一艘夜间靠泊商船的吃水与编号。"
                .repeat(6),
        );
        let tok = estimate_tokens_fast(&medium_content);
        assert!(
            tok > 350 && tok <= LONG_ENTRY_SPLIT_TOKENS,
            "fixture must sit in (350, {LONG_ENTRY_SPLIT_TOKENS}], got {tok}"
        );

        let entry = make_entry(
            "白银之城",
            650,
            "旧港口巡夜章节",
            &["旧港口"],
            &medium_content,
        );
        let bundle = compile_entry_locally(&entry, 910_000);
        assert_eq!(
            bundle.units.len(),
            1,
            "400-600 token chapter must remain intact instead of tearing into fragments"
        );
        assert_eq!(
            bundle.units[0].source_span().extract_slice(&entry.content),
            Some(medium_content.trim())
        );
    }

    #[test]
    fn domain_agnostic_classifier_handles_cthulhu_english_dnd_and_generic_sensory_without_hardcoded_book_names()
     {
        // 1. Call of Cthulhu (CoC 7e) Sanity rules in a neutral book name with NO genre cues.
        let coc_entry = make_entry(
            "Arkham 1925",
            801,
            "Mythos Shock",
            &["sanity", "mythos"],
            "When encountering an unnatural horror, roll 1d100 against current SAN.\n\
             - On success: lose 1d4 SAN.\n\
             - On failure: lose 1d10 SAN and must make an Intelligence check.\n\
             - On critical failure: suffer indefinite madness and never act on the next turn.",
        );
        let coc_bundle = compile_entry_locally(&coc_entry, 960_000);
        assert_eq!(
            coc_bundle.entry.role_kind,
            EntrySemanticRole::ProceduralSkill
        );
        assert_eq!(coc_bundle.units.len(), 1);
        assert_eq!(coc_bundle.units[0].unit_kind, UnitKind::SkillDirective);
        assert_eq!(coc_bundle.units[0].facet, "mechanics");
        assert_eq!(coc_bundle.units[0].domain_slot, "gameplay_mechanics");

        // 2. English D&D 5e combat & tier table in a neutral book name with NO genre cues.
        let dnd_entry = make_entry(
            "Sword Coast Chronicles",
            802,
            "Grappling & Shove Resolution",
            &["grapple", "shove"],
            "Roll 1d20 + Athletics modifier against target AC 15 or contested DC 14.\n\
             | Tier | Level | Bonus |\n\
             | --- | --- | --- |\n\
             | Tier 1 | Lv. 1 | +2 |\n\
             | Tier 2 | Lv. 5 | +4 |\n\
             If the attacker wins the roll, then target speed becomes 0.",
        );
        let dnd_bundle = compile_entry_locally(&dnd_entry, 960_000);
        assert_eq!(
            dnd_bundle.entry.role_kind,
            EntrySemanticRole::ProceduralSkill
        );
        assert_eq!(dnd_bundle.units[0].facet, "mechanics");
        assert_eq!(dnd_bundle.units[0].domain_slot, "gameplay_mechanics");

        // 3. Domain-agnostic structured tier table in sci-fi/mecha setting (no genre wordlist).
        let mecha_tiers = make_entry(
            "星环编年史",
            803,
            "机甲过载阈值表",
            &["过载"],
            "层级: 第1阶 (Lv.1) 散热正常，输出 +10%\n\
             层级: 第2阶 (Lv.2) 核心过热，输出 +30%\n\
             若连续两回合处于第2阶，则必须执行冷却检定，严禁继续超频。",
        );
        let mecha_bundle = compile_entry_locally(&mecha_tiers, 960_000);
        assert_eq!(
            mecha_bundle.entry.role_kind,
            EntrySemanticRole::ProceduralSkill
        );
        assert_eq!(mecha_bundle.units[0].facet, "mechanics");
        assert_eq!(mecha_bundle.units[0].domain_slot, "gameplay_mechanics");

        // 4. Purely descriptive worldbuilding entry whose title contains "系统" stays DeclarativeEntity.
        let descriptive_system = make_entry(
            "星环世界",
            804,
            "轨道防御系统",
            &["轨道防御系统"],
            "建成于旧纪元末期，由十二座环绕赤道的镜面塔构成，如今大多已在星尘中沉寂。",
        );
        let desc_bundle = compile_entry_locally(&descriptive_system, 960_000);
        assert_eq!(
            desc_bundle.entry.role_kind,
            EntrySemanticRole::DeclarativeEntity
        );

        // 5. Generic sensory pack with an arbitrary non-hardcoded book name:
        //    book-level statistical propagation classifies the book as `sensory_craft_pack`
        //    and propagates `sensory_craft` to ambiguous non-profile templates while preserving
        //    explicit character profiles as `DeclarativeEntity`.
        let sensory_entries = vec![
            make_entry(
                "个人素材整理集",
                810,
                "光影与视觉特写模板",
                &["光影"],
                "重点刻画逆光轮廓、阴影层次与空气尘埃漂浮的视觉质感。",
            ),
            make_entry(
                "个人素材整理集",
                811,
                "空气气味与嗅觉描写",
                &["气味"],
                "通过潮湿石壁、旧纸张与雨后泥土的嗅觉层次渲染场景氛围。",
            ),
            make_entry(
                "个人素材整理集",
                812,
                "温度与触觉细节描写",
                &["触觉"],
                "聚焦指尖微凉、织物纹理与呼吸温差等细微触觉变化。",
            ),
            make_entry(
                "个人素材整理集",
                813,
                "雨夜长廊慢镜头素材",
                &["雨夜长廊"],
                "水滴顺着廊檐滑落，脚步在湿润石板上激起轻响，雾气缓缓漫过石阶。",
            ),
            make_entry(
                "个人素材整理集",
                814,
                "[角色]:林雾",
                &["林雾"],
                "外貌：黑发灰瞳，常穿深蓝风衣。\n性格：沉静内敛。\n背景故事：旧港口钟楼守夜人。",
            ),
        ];
        let (book_bundles, manifest) =
            compile_book_locally("个人素材整理集", 1, &sensory_entries, 960_000);
        assert_eq!(manifest.book_role, "sensory_craft_pack");
        // Ambiguous non-profile entry #813 inherits sensory_craft via book-level statistical propagation.
        assert_eq!(
            book_bundles[3].entry.role_kind,
            EntrySemanticRole::ProceduralSkill
        );
        assert_eq!(book_bundles[3].units[0].domain_slot, "sensory_craft");
        // Explicit character profile #814 remains protected as DeclarativeEntity!
        assert_eq!(
            book_bundles[4].entry.role_kind,
            EntrySemanticRole::DeclarativeEntity
        );
        assert!(book_bundles[4].units[0].domain_slot.starts_with("entity:"));
    }

    #[test]
    fn long_conditional_ejs_multi_heading_split_enforces_runtime_eval_and_zero_branch_leakage() {
        let ch1_prose =
            "未解锁分支第一章密室机关开启流程：将霜月密钥插入青铜狮口，顺时针转动三圈即可显露密道。"
                .repeat(6);
        let ch2_part_a =
            "未解锁分支第二章核心秘辛甲段：幕后黑手赤鸦大公早已篡改钟楼密约并藏匿真王印玺于地下祭坛。"
                .repeat(11);
        let ch2_part_b =
            "未解锁分支第二章核心秘辛乙段：只有集齐三枚星纹残片方可在满月夜唤醒守墓傀儡并揭露真相。"
                .repeat(11);
        let ch3_prose =
            "封锁分支第三章外围告示：通往北塔地库的石门仍被圣殿封印锁死，目前无法窥见任何内部卷宗。"
                .repeat(6);

        let content = format!(
            "<% if (getvar('unlocked')) {{ %>\n\n## 第一章：密室入口\n阵营：暗影议会\n{ch1_prose}\n\n## 第二章：核心秘辛\n宿敌：银月骑士\n看法：怀疑议会高层的真实动机\n{ch2_part_a}\n\n{ch2_part_b}\n\n<% }} else {{ %>\n\n## 第三章：封锁告示\n阵营：白银圣殿\n目标：守卫封印之门\n{ch3_prose}\n\n<% }} %>"
        );
        assert!(estimate_tokens_fast(&content) > LONG_ENTRY_SPLIT_TOKENS);

        let entry = make_entry("秘境卷宗", 701, "北塔密室档案", &["北塔密室"], &content);
        let bundle = compile_entry_locally(&entry, 950_000);

        assert!(bundle.entry.requires_runtime_eval);
        assert!(
            bundle.units.len() >= 4,
            "expected multi-heading conditional EJS entry to split into >= 4 units, got {}",
            bundle.units.len()
        );

        // Confirm at least one middle chunk's raw slice contains NO `<%` tag at all, proving the
        // regression exercises the exact pure-prose middle-chunk bypass path.
        let mut saw_raw_slice_without_ejs_tag = false;
        let mut prev_end = 0usize;
        for unit in &bundle.units {
            assert!(
                unit.requires_runtime_eval,
                "every unit of a dynamic EJS entry must enforce requires_runtime_eval=true: {}",
                unit.unit_id
            );
            assert!(unit.byte_start >= prev_end);
            assert!(unit.byte_start < unit.byte_end);
            let raw_slice = unit
                .source_span()
                .extract_slice(&entry.content)
                .expect("span must remain valid UTF-8 slice into raw content");
            if !raw_slice.contains("<%") {
                saw_raw_slice_without_ejs_tag = true;
            }
            prev_end = unit.byte_end;

            assert_eq!(unit.compact_text, DYNAMIC_EJS_RUNTIME_MARKER);
            assert!(!unit.compact_text.contains("<%"));
            assert!(!unit.compact_text.contains("%>"));
        }
        assert!(
            saw_raw_slice_without_ejs_tag,
            "test fixture must produce at least one pure-prose middle chunk without `<%`"
        );

        let forbidden_leaks = [
            "第一章",
            "第二章",
            "第三章",
            "密室入口",
            "核心秘辛",
            "封锁告示",
            "霜月密钥",
            "赤鸦大公",
            "星纹残片",
            "圣殿封印锁死",
            "暗影议会",
            "银月骑士",
            "白银圣殿",
            "怀疑议会高层",
            "守卫封印之门",
        ];

        for leak in forbidden_leaks {
            assert!(
                !bundle.entry.core_card.contains(leak),
                "core_card leaked controlled branch text '{leak}': {}",
                bundle.entry.core_card
            );
            for unit in &bundle.units {
                assert!(
                    !unit.compact_text.contains(leak),
                    "unit {} compact_text leaked '{leak}': {}",
                    unit.unit_id,
                    unit.compact_text
                );
                assert!(
                    !unit.title.contains(leak),
                    "unit {} title leaked '{leak}': {}",
                    unit.unit_id,
                    unit.title
                );
            }
            for triple in &bundle.triples {
                assert!(
                    !triple.subject.contains(leak) && !triple.object.contains(leak),
                    "triple ({}, {}, {}) leaked controlled branch text '{leak}'",
                    triple.subject,
                    triple.predicate,
                    triple.object
                );
            }
        }
        assert!(bundle.entry.core_card.contains("北塔密室档案"));
        assert!(bundle.entry.core_card.contains(DYNAMIC_EJS_RUNTIME_MARKER));

        // Static preamble strictly before the first `<%` is allowed at most on unit 0; subsequent
        // chunks and controlled branches still leak nothing and never emit branch triples.
        let with_preamble =
            format!("公开前导摘要：北塔位于白银之城北郊。\n阵营：白银之城\n{content}");
        let preamble_entry = make_entry(
            "秘境卷宗",
            702,
            "北塔密室档案",
            &["北塔密室"],
            &with_preamble,
        );
        let preamble_bundle = compile_entry_locally(&preamble_entry, 950_000);
        assert!(preamble_bundle.entry.requires_runtime_eval);
        assert!(preamble_bundle.units.len() >= 4);
        assert!(
            preamble_bundle.units[0]
                .compact_text
                .contains("公开前导摘要：北塔位于白银之城北郊。")
        );
        assert!(
            preamble_bundle.units[0]
                .compact_text
                .contains(DYNAMIC_EJS_RUNTIME_MARKER)
        );
        for unit in &preamble_bundle.units {
            assert!(unit.requires_runtime_eval);
        }
        for later_unit in &preamble_bundle.units[1..] {
            assert_eq!(later_unit.compact_text, DYNAMIC_EJS_RUNTIME_MARKER);
            assert!(!later_unit.compact_text.contains("公开前导摘要"));
        }
        assert!(preamble_bundle.triples.iter().any(|t| {
            t.subject == "北塔密室档案" && t.predicate == "belongs_to" && t.object == "白银之城"
        }));
        for leak in forbidden_leaks {
            assert!(!preamble_bundle.entry.core_card.contains(leak));
            for unit in &preamble_bundle.units {
                assert!(!unit.compact_text.contains(leak));
                assert!(!unit.title.contains(leak));
            }
            for triple in &preamble_bundle.triples {
                assert!(!triple.subject.contains(leak) && !triple.object.contains(leak));
            }
        }

        // Long interpolation-only EJS (no control flow) also enforces `requires_runtime_eval=true`
        // on every split unit, including chunks that contain no `<%` tag.
        let long_interp = format!(
            "## 第一章\n雾宁当前信任度：<%= s.trust %>。\n{}\n\n## 第二章\n{}",
            "雨夜的钟楼街区常年笼罩在薄雾之中，巡逻队每隔半个时辰沿石板路巡查一次。".repeat(10),
            "她习惯在旧书店二楼靠窗的角落记录当日的码头货运清单与城防换岗时刻。".repeat(10),
        );
        assert!(estimate_tokens_fast(&long_interp) > LONG_ENTRY_SPLIT_TOKENS);
        let interp_entry = make_entry("白银之城", 703, "雾宁长档案", &["雾宁"], &long_interp);
        let interp_bundle = compile_entry_locally(&interp_entry, 950_000);
        assert!(interp_bundle.entry.requires_runtime_eval);
        assert!(interp_bundle.units.len() >= 2);
        assert!(interp_bundle.units.iter().any(|u| {
            !u.source_span()
                .extract_slice(&interp_entry.content)
                .unwrap_or_default()
                .contains("<%")
        }));
        for unit in &interp_bundle.units {
            assert!(
                unit.requires_runtime_eval,
                "long interpolation-only EJS chunk {} must inherit requires_runtime_eval=true",
                unit.unit_id
            );
        }
    }

    #[test]
    fn compile_book_locally_remaps_triple_unit_ids_and_preserves_bundle_invariant() {
        let multi_chapter_ambiguous = format!(
            "## 雨幕前段\n阵营：白银港\n{}\n\n## 长廊尾声\n关系：守夜人\n{}",
            "雨丝沿着青石檐口斜斜垂落，湿冷的海雾在煤气街灯下泛起淡青色光晕，远港钟声缓慢扩散。"
                .repeat(12),
            "长廊深处的木地板在潮气中微微发响，脚步停顿的瞬间能听见浪潮拍打防波堤的沉闷回音。"
                .repeat(12),
        );
        assert!(estimate_tokens_fast(&multi_chapter_ambiguous) > LONG_ENTRY_SPLIT_TOKENS);

        let entries = vec![
            make_entry(
                "个人素材整理集",
                901,
                "光影与视觉特写模板",
                &["光影"],
                "重点刻画逆光轮廓、阴影层次与空气尘埃漂浮的视觉质感。",
            ),
            make_entry(
                "个人素材整理集",
                902,
                "空气气味与嗅觉描写",
                &["气味"],
                "通过潮湿石壁、旧纸张与雨后泥土的嗅觉层次渲染场景氛围。",
            ),
            make_entry(
                "个人素材整理集",
                903,
                "温度与触觉细节描写",
                &["触觉"],
                "聚焦指尖微凉、织物纹理与呼吸温差等细微触觉变化。",
            ),
            make_entry(
                "个人素材整理集",
                904,
                "听觉与空间回响描写",
                &["回响"],
                "通过远近脚步声、金属轻颤与雨滴落点节奏层次营造沉浸听觉。",
            ),
            make_entry(
                "个人素材整理集",
                908,
                "雾气与呼吸氛围描写",
                &["雾气氛围"],
                "借湿冷雾气、白雾呼吸与衣领寒意呈现细腻感官层次。",
            ),
            make_entry(
                "个人素材整理集",
                905,
                "雨夜长廊慢镜头素材",
                &["雨夜长廊", "雾港回廊"],
                "阵营：白银港\n水滴顺着廊檐滑落，脚步在湿润石板上激起轻响，雾气缓缓漫过石阶。",
            ),
            make_entry(
                "个人素材整理集",
                906,
                "雾港长卷镜头分节",
                &["雾港长卷"],
                &multi_chapter_ambiguous,
            ),
            make_entry(
                "个人素材整理集",
                907,
                "[角色]:林雾",
                &["林雾"],
                "外貌：黑发灰瞳，常穿深蓝风衣。\n性格：沉静内敛。\n阵营：守夜人议会\n背景故事：旧港口钟楼守夜人。",
            ),
        ];

        // Baseline: single-entry compilation must maintain triple->unit invariant everywhere.
        let pre_bundles: Vec<CompiledEntryBundle> = entries
            .iter()
            .map(|entry| compile_entry_locally(entry, 970_000))
            .collect();
        for bundle in &pre_bundles {
            assert!(
                bundle
                    .triples
                    .iter()
                    .all(|t| bundle.units.iter().any(|u| u.unit_id == t.unit_id)),
                "compile_entry_locally violated triple unit_id invariant for uid {}",
                bundle.entry.uid
            );
        }
        assert_eq!(
            pre_bundles[5].entry.role_kind,
            EntrySemanticRole::DeclarativeEntity
        );
        assert!(!pre_bundles[5].triples.is_empty());
        assert_eq!(
            pre_bundles[6].entry.role_kind,
            EntrySemanticRole::DeclarativeEntity
        );
        assert!(pre_bundles[6].units.len() >= 2);
        assert!(!pre_bundles[6].triples.is_empty());

        let (book_bundles, manifest) = compile_book_locally("个人素材整理集", 2, &entries, 970_000);
        assert_eq!(manifest.book_role, "sensory_craft_pack");

        // Every compiled bundle after book-level propagation must satisfy the triple->unit invariant.
        for bundle in &book_bundles {
            assert!(
                bundle
                    .triples
                    .iter()
                    .all(|t| bundle.units.iter().any(|u| u.unit_id == t.unit_id)),
                "compile_book_locally violated triple unit_id invariant for uid {}: units={:?}, triples={:?}",
                bundle.entry.uid,
                bundle.units.iter().map(|u| &u.unit_id).collect::<Vec<_>>(),
                bundle
                    .triples
                    .iter()
                    .map(|t| &t.unit_id)
                    .collect::<Vec<_>>()
            );
        }

        // Single-unit propagated entry #905 retains all triples pointing to its new sensory_rule unit_id.
        let single_prop = &book_bundles[5];
        assert_eq!(
            single_prop.entry.role_kind,
            EntrySemanticRole::ProceduralSkill
        );
        assert_eq!(single_prop.units.len(), 1);
        assert_eq!(
            single_prop.units[0].unit_id,
            "个人素材整理集#905#u00:sensory_rule"
        );
        assert_eq!(single_prop.triples.len(), pre_bundles[5].triples.len());
        assert!(!single_prop.triples.is_empty());
        assert!(
            single_prop
                .triples
                .iter()
                .all(|t| t.unit_id == "个人素材整理集#905#u00:sensory_rule")
        );

        // Multi-unit propagated entry #906 remaps each unit's triples to the matching new unit_id.
        let multi_prop = &book_bundles[6];
        assert_eq!(
            multi_prop.entry.role_kind,
            EntrySemanticRole::ProceduralSkill
        );
        assert_eq!(multi_prop.units.len(), pre_bundles[6].units.len());
        assert_eq!(multi_prop.triples.len(), pre_bundles[6].triples.len());
        let new_ids: HashSet<&str> = multi_prop
            .units
            .iter()
            .map(|u| u.unit_id.as_str())
            .collect();
        for (idx, unit) in multi_prop.units.iter().enumerate() {
            assert_eq!(
                unit.unit_id,
                format!("个人素材整理集#906#u{:02}:sensory_rule", idx)
            );
        }
        assert!(
            multi_prop
                .triples
                .iter()
                .all(|t| new_ids.contains(t.unit_id.as_str()))
        );
        // Verify triples from distinct units still map to distinct remapped unit_ids.
        let distinct_triple_units: HashSet<&str> = multi_prop
            .triples
            .iter()
            .map(|t| t.unit_id.as_str())
            .collect();
        assert!(
            distinct_triple_units.len() >= 2,
            "multi-unit propagated triples should preserve per-unit ownership: {:?}",
            distinct_triple_units
        );
    }

    #[test]
    fn compile_book_locally_preserves_explicit_declarative_lore_prefix_entries() {
        // 7 sensory skill entries + 3 explicit declarative lore entries + 1 ambiguous entry = 11 foreground
        // (7/11 = 63.6% > 60%), triggering book-level `sensory_craft` statistical propagation.
        let entries = vec![
            make_entry(
                "个人素材整理集",
                920,
                "光影与视觉特写模板",
                &["光影"],
                "重点刻画逆光轮廓、阴影层次与空气尘埃漂浮的视觉质感。",
            ),
            make_entry(
                "个人素材整理集",
                921,
                "空气气味与嗅觉描写",
                &["气味"],
                "通过潮湿石壁、旧纸张与雨后泥土的嗅觉层次渲染场景氛围。",
            ),
            make_entry(
                "个人素材整理集",
                922,
                "温度与触觉细节描写",
                &["触觉"],
                "聚焦指尖微凉、织物纹理与呼吸温差等细微触觉变化。",
            ),
            make_entry(
                "个人素材整理集",
                923,
                "听觉与雨声层次描写",
                &["雨声"],
                "细致描摹屋檐滴水、风声穿过狭巷与衣料摩擦的听觉细节。",
            ),
            make_entry(
                "个人素材整理集",
                924,
                "光斑与水面反射视觉描写",
                &["光斑"],
                "表现清晨水波倒影与玻璃折射斑点的明暗流动。",
            ),
            make_entry(
                "个人素材整理集",
                925,
                "风雪体感与寒冷触觉描写",
                &["风雪"],
                "突出寒风刺骨、呼吸白雾与指节僵硬的体感变化。",
            ),
            make_entry(
                "个人素材整理集",
                926,
                "余烬与木炭气味氛围描写",
                &["余烬"],
                "借松木焦香与炉火暖意构建室内氛围层次。",
            ),
            make_entry(
                "个人素材整理集",
                927,
                "[设定]:某地历史",
                &["白银港历史"],
                "白银港建立于旧历三百一十二年，最初是北方商船躲避冬季风暴的天然深水锚地，后逐步发展为自由贸易城邦。",
            ),
            make_entry(
                "个人素材整理集",
                928,
                "[地点]:旧港区钟楼",
                &["旧港区钟楼"],
                "位于白银港西侧岬角，由玄武岩与青铜齿轮构筑，每逢整点会鸣响低沉潮汐钟声。",
            ),
            make_entry(
                "个人素材整理集",
                929,
                "[组织]:白银议会",
                &["白银议会"],
                "由七大航海行会推举代表组成的城邦执政机构，负责港口税制与灯塔维护。",
            ),
            make_entry(
                "个人素材整理集",
                930,
                "雨夜长廊慢镜头素材",
                &["雨夜长廊"],
                "水滴顺着廊檐滑落，脚步在湿润石板上激起轻响，雾气缓缓漫过石阶。",
            ),
        ];

        let (bundles, _manifest) = compile_book_locally("个人素材整理集", 3, &entries, 975_000);

        // Explicit declarative lore prefixes must NEVER be overwritten to `sensory_craft`.
        for idx in [7usize, 8, 9] {
            let bundle = &bundles[idx];
            assert_eq!(
                bundle.entry.role_kind,
                EntrySemanticRole::DeclarativeEntity,
                "explicit lore entry `{}` must remain DeclarativeEntity",
                entries[idx].comment
            );
            assert_eq!(bundle.units[0].unit_kind, UnitKind::EntityFacet);
            assert!(
                bundle.units[0].domain_slot.starts_with("entity:"),
                "explicit lore entry `{}` must keep entity domain_slot, got {}",
                entries[idx].comment,
                bundle.units[0].domain_slot
            );
            assert_ne!(bundle.units[0].domain_slot, "sensory_craft");
        }

        // Genuinely ambiguous entry without declarative lore prefix still inherits `sensory_craft`.
        let ambiguous = &bundles[10];
        assert_eq!(
            ambiguous.entry.role_kind,
            EntrySemanticRole::ProceduralSkill
        );
        assert_eq!(ambiguous.units[0].unit_kind, UnitKind::SkillDirective);
        assert_eq!(ambiguous.units[0].domain_slot, "sensory_craft");
        assert_eq!(
            ambiguous.units[0].unit_id,
            "个人素材整理集#930#u00:sensory_rule"
        );
        assert!(bundles.iter().all(|bundle| {
            bundle
                .triples
                .iter()
                .all(|t| bundle.units.iter().any(|u| u.unit_id == t.unit_id))
        }));
    }

    #[test]
    fn explicit_execution_policy_and_titleless_blue_light_constraints_compile_with_expected_slots()
    {
        // 1. Explicit `@@policy:` overrides take precedence over heuristics.
        let mut forced_mandatory = make_entry(
            "日常书",
            940,
            "普通备忘 @@policy:mandatory",
            &[],
            "银门开启的唯一口令是紫藤花。",
        );
        forced_mandatory.constant = false;
        let b_mand = compile_entry_locally(&forced_mandatory, 980_000);
        assert_eq!(b_mand.entry.role_kind, EntrySemanticRole::ProceduralSkill);
        assert_eq!(b_mand.units[0].facet, "contract");
        assert_eq!(b_mand.units[0].domain_slot, "turn_contract");
        assert_eq!(
            b_mand.entry.effective_execution_policy(&b_mand.units),
            EntryExecutionPolicy::MandatoryConstraint
        );

        let mut forced_background = make_entry(
            "规则书",
            941,
            "[强调]:防全知",
            &["防全知"],
            "绝对禁止人物拥有上帝视角。",
        );
        forced_background.decorators = vec!["@@policy:background".into()];
        let b_bg = compile_entry_locally(&forced_background, 980_000);
        assert_eq!(b_bg.entry.role_kind, EntrySemanticRole::DeclarativeEntity);
        assert_eq!(b_bg.units[0].unit_kind, UnitKind::EntityFacet);
        assert_ne!(b_bg.units[0].domain_slot, DIRECT_LORE_DOMAIN_SLOT);
        assert_eq!(
            b_bg.entry.effective_execution_policy(&b_bg.units),
            EntryExecutionPolicy::BackgroundLore
        );

        let mut forced_direct = make_entry(
            "设定书",
            951,
            "星轨灯塔 @@policy:direct",
            &["星轨灯塔"],
            &format!(
                "## 外观构造\n{}\n\n## 历史沿革\n{}",
                "星轨灯塔由白银港工匠以玄武岩与折射棱镜铸成，塔顶常年燃烧淡蓝色海盐火焰，引导夜航舰队避开北岬暗礁。".repeat(16),
                "旧历二百八十年起，灯塔地下室封存着历代守望者的潮汐星图与海上遇险记录，仅凭白银议会徽章方可启封。".repeat(16),
            ),
        );
        forced_direct.constant = false;
        let b_direct = compile_entry_locally(&forced_direct, 980_000);
        assert_eq!(
            b_direct.entry.role_kind,
            EntrySemanticRole::DeclarativeEntity
        );
        assert!(
            b_direct.units.len() >= 2,
            "long @@policy:direct entry should split into multiple units"
        );
        assert!(b_direct.units.iter().all(|u| {
            u.unit_kind == UnitKind::EntityFacet && u.domain_slot == DIRECT_LORE_DOMAIN_SLOT
        }));
        assert_eq!(
            b_direct.entry.effective_execution_policy(&b_direct.units),
            EntryExecutionPolicy::DirectLore
        );

        let mut forced_mechanics = make_entry("杂项", 942, "条目", &[], "普通正文内容。");
        forced_mechanics.extra_raw_json = r#"{"world_compiler_policy":"mechanics"}"#.to_string();
        let b_mech = compile_entry_locally(&forced_mechanics, 980_000);
        assert_eq!(b_mech.entry.role_kind, EntrySemanticRole::ProceduralSkill);
        assert_eq!(b_mech.units[0].facet, "mechanics");
        assert_eq!(b_mech.units[0].domain_slot, "gameplay_mechanics");
        assert_eq!(
            b_mech.entry.effective_execution_policy(&b_mech.units),
            EntryExecutionPolicy::MechanicsRule
        );

        let mut forced_style = make_entry("杂项", 943, "条目 @@policy:style", &[], "简短范例。");
        forced_style.constant = true;
        let b_style = compile_entry_locally(&forced_style, 980_000);
        assert_eq!(b_style.entry.role_kind, EntrySemanticRole::ProceduralSkill);
        assert_eq!(b_style.units[0].facet, "style_rule");
        assert_eq!(b_style.units[0].domain_slot, "prose_style");
        assert_eq!(
            b_style.entry.effective_execution_policy(&b_style.units),
            EntryExecutionPolicy::StyleExample
        );

        let forced_asset = make_entry(
            "杂项",
            944,
            "素材库条目 @@policy:asset",
            &["素材"],
            "默认不加载正文的素材内容。",
        );
        let b_asset = compile_entry_locally(&forced_asset, 980_000);
        assert_eq!(b_asset.entry.role_kind, EntrySemanticRole::AssetComponent);
        assert_eq!(b_asset.entry.audience, EntryAudience::SystemOnly);
        assert!(b_asset.units.is_empty());
        assert!(b_asset.triples.is_empty());
        assert_eq!(
            b_asset.entry.effective_execution_policy(&b_asset.units),
            EntryExecutionPolicy::AssetLibrary
        );

        // 2. Titleless / generic-titled blue-light behavioral turn constraints compile to
        //    `ProceduralSkill` + `turn_contract` without `[强调]` in comment.
        for (uid, comment, content) in [
            (
                945,
                "旁白规则",
                "每次回复必须以【旅行日志】开头，并使用第二人称。",
            ),
            (
                946,
                "",
                "每轮回答结尾必须附带三项行动建议，严禁替玩家决定台词。",
            ),
            (
                947,
                "Narrative Patch",
                "Always write responses in second person and never speak for the user.",
            ),
        ] {
            let mut entry = make_entry("自由冒险书", uid, comment, &[], content);
            entry.constant = true;
            let bundle = compile_entry_locally(&entry, 980_000);
            assert_eq!(
                bundle.entry.role_kind,
                EntrySemanticRole::ProceduralSkill,
                "uid={uid} must compile as ProceduralSkill"
            );
            assert_eq!(bundle.units.len(), 1);
            assert_eq!(bundle.units[0].facet, "contract");
            assert_eq!(bundle.units[0].domain_slot, "turn_contract");
            assert_eq!(
                bundle.entry.effective_execution_policy(&bundle.units),
                EntryExecutionPolicy::MandatoryConstraint
            );
        }

        // 3. Exported sensory-pack propagation helpers match `compile_book_locally` semantics
        //    and preserve explicit `@@policy:background` overrides.
        let sensory_entry = make_entry(
            "个人素材整理集",
            948,
            "视觉光影描写",
            &["光影"],
            "细致刻画逆光轮廓与阴影层次。",
        );
        let sensory_bundle = compile_entry_locally(&sensory_entry, 980_000);
        assert!(is_sensory_craft_entry_bundle(&sensory_bundle));

        let ambiguous_entry = make_entry(
            "个人素材整理集",
            949,
            "雨夜长廊素材",
            &["雨夜长廊"],
            "阵营：白银港\n水滴沿着廊檐滑落。",
        );
        let mut ambiguous_bundle = compile_entry_locally(&ambiguous_entry, 980_000);
        assert!(!is_sensory_craft_entry_bundle(&ambiguous_bundle));
        apply_sensory_pack_propagation_to_bundle(&ambiguous_entry, &mut ambiguous_bundle);
        assert!(is_sensory_craft_entry_bundle(&ambiguous_bundle));
        assert_eq!(
            ambiguous_bundle.units[0].unit_id,
            "个人素材整理集#949#u00:sensory_rule"
        );
        assert!(
            ambiguous_bundle
                .triples
                .iter()
                .all(|t| t.unit_id == "个人素材整理集#949#u00:sensory_rule")
        );

        let protected_bg = make_entry(
            "个人素材整理集",
            950,
            "雨夜背景设定 @@policy:background",
            &["雨夜背景"],
            "白银港常年多雨。",
        );
        let mut protected_bundle = compile_entry_locally(&protected_bg, 980_000);
        apply_sensory_pack_propagation_to_bundle(&protected_bg, &mut protected_bundle);
        assert_eq!(
            protected_bundle.entry.role_kind,
            EntrySemanticRole::DeclarativeEntity
        );
        assert!(!is_sensory_craft_entry_bundle(&protected_bundle));
        assert_eq!(
            protected_bundle
                .entry
                .effective_execution_policy(&protected_bundle.units),
            EntryExecutionPolicy::BackgroundLore
        );

        let protected_direct = make_entry(
            "个人素材整理集",
            952,
            "雨夜灯塔直触设定 @@policy:direct",
            &["雨夜灯塔"],
            "白银港西岬灯塔在暴雨夜仍会发出三短一长的银色信号光。",
        );
        let mut protected_direct_bundle = compile_entry_locally(&protected_direct, 980_000);
        apply_sensory_pack_propagation_to_bundle(&protected_direct, &mut protected_direct_bundle);
        assert_eq!(
            protected_direct_bundle.entry.role_kind,
            EntrySemanticRole::DeclarativeEntity
        );
        assert!(!is_sensory_craft_entry_bundle(&protected_direct_bundle));
        assert!(protected_direct_bundle.units.iter().all(|u| {
            u.unit_kind == UnitKind::EntityFacet && u.domain_slot == DIRECT_LORE_DOMAIN_SLOT
        }));
        assert_eq!(
            protected_direct_bundle
                .entry
                .effective_execution_policy(&protected_direct_bundle.units),
            EntryExecutionPolicy::DirectLore
        );
    }
}
