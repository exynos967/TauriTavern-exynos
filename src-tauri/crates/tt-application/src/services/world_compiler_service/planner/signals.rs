//! Query signal extraction, turn continuity detection, dismissal negation stripping,
//! and CJK/ASCII FTS term builders for the World Compiler planner.

use std::collections::HashSet;

use super::PlannedWorldContextRequest;

pub(super) const MAX_FTS_QUERY_TERMS: usize = 18;
pub(super) const MAX_FTS_SHORT_CJK_TERMS: usize = 6;
pub(super) const MAX_SOURCE_FTS_TERMS: usize = 64;
pub(super) const CONTINUATION_USER_HEAD_BASE_TERMS: usize = 6;
pub(super) const CONTINUATION_PREV_USER_RESERVED_TERMS: usize = 6;

pub(super) const CJK_HARD_FUNCTION_CHARS: &[char] = &[
    '的', '了', '是', '在', '有', '和', '与', '或', '把', '被', '给', '让', '向', '从', '到', '对',
    '为', '就', '都', '也', '还', '很', '太', '最', '这', '那', '个', '位', '种', '套', '些', '吗',
    '呢', '吧', '啊', '呀', '您', '我', '你', '他', '她', '它', '们', '上', '下', '里', '中', '后',
    '前', '过', '着', '么', '什', '怎', '哪', '谁', '请', '帮', '问', '总', '常', '先', '再', '又',
    '已', '正',
];

pub(super) const CJK_SOFT_AUX_CHARS: &[char] =
    &['会', '能', '要', '想', '说', '看', '听', '知', '道'];

pub(super) const CJK_STOP_NGRAMS: &[&str] = &[
    "我们",
    "你们",
    "他们",
    "她们",
    "它们",
    "什么",
    "怎么",
    "怎样",
    "为什么",
    "一个",
    "这个",
    "那个",
    "这里",
    "那里",
    "没有",
    "可以",
    "已经",
    "因为",
    "所以",
    "但是",
    "如果",
    "时候",
    "这样",
    "那样",
    "还是",
    "或者",
    "不是",
    "就是",
    "一下",
    "一直",
    "开始",
    "知道",
    "觉得",
    "今天",
    "昨天",
    "明天",
    "今年",
    "去年",
    "明年",
    "现在",
    "刚才",
    "以后",
    "之前",
    "大家",
    "自己",
    "事情",
    "地方",
    "问题",
    "时间",
    "东西",
    "喜欢",
    "准备",
    "打算",
    "需要",
    "应该",
    "正在",
    "突然",
    "非常",
    "有点",
    "一些",
    "一点",
    "一下",
    "出来",
    "起来",
    "下去",
    "回来",
];

pub(super) const ASCII_STOP_WORDS: &[&str] = &[
    "the", "and", "for", "that", "this", "with", "from", "have", "what", "when", "where", "which",
    "about", "there", "their", "they", "them", "then", "than", "into", "onto", "your", "you",
    "are", "was", "were", "will", "would", "could", "should", "been", "being", "does", "did",
    "not", "but", "all", "any", "can", "had", "has", "her", "his", "its", "our", "out", "she",
    "too", "who", "why", "how", "just", "like", "more", "some", "very", "also",
];

pub(super) const TOPIC_PIVOT_CUES: &[&str] = &[
    "离开",
    "回到",
    "换个话题",
    "说回正题",
    "谈正事",
    "穿好衣服",
    "整理好衣着",
    "整理好衣服",
    "收拾完",
    "第二天",
    "次日",
    "梦境彻底消散",
    "梦境消散",
    "切换场景",
    "去会议室",
    "去舰桥",
    "先不管刚才",
    "不提刚才",
    "change topic",
    "move on",
    "next day",
];

pub(super) const DISMISSAL_NEGATION_CUES: &[&str] = &[
    "不提",
    "别提",
    "别再提",
    "不要提",
    "不要再写",
    "先不管",
    "停止",
    "结束刚才",
    "忘记刚才",
    "不再提",
    "no more",
    "stop talking about",
    "forget about",
];

pub(super) const CONTINUATION_ANAPHORA_CUES: &[&str] = &[
    "继续",
    "接着",
    "接过来",
    "接过它",
    "拿起它",
    "看看它",
    "take it",
    "pick it up",
    "inspect it",
    "别停",
    "再多写",
    "再细写",
    "再展开",
    "展开写",
    "详细说说",
    "然后呢",
    "后来呢",
    "刚才",
    "刚刚",
    "那个装置",
    "那个器具",
    "那个道具",
    "那种",
    "这双",
    "那双",
    "这件",
    "这套",
    "二阶段",
    "后续",
    "再说",
    "多写点",
    "往下写",
    "continue",
    "keep going",
    "go on",
];

pub(super) const MINIMAL_CONTINUATION_ACKS: &[&str] =
    &["嗯", "嗯嗯", "然后", "接着呢", "继续呢", "go on", "more"];

pub(super) const VERBATIM_DETAIL_QUESTION_CUES: &[&str] = &[
    "编号",
    "刻着",
    "什么字",
    "多少",
    "原文",
    "台词",
    "哪一",
    "细节",
    "礼服",
    "名字",
    "叫什么",
    "铭文",
    "型号",
    "尺寸",
    "参数",
    "原话",
    "配方",
    "坐标",
    "口令",
    "密码",
    "数值",
    "条款",
    "全称",
    "具体",
    "exact",
    "verbatim",
    "quote",
    "inscription",
    "number",
    "code",
    "detail",
];

pub(super) const CHARACTER_CUES: &[&str] = &[
    "角色",
    "人物",
    "少女",
    "少年",
    "干员",
    "舰娘",
    "同伴",
    "外貌",
    "性格",
    "口癖",
    "服装",
    "语音",
    "character",
    "persona",
    "appearance",
    "personality",
    "voice",
];

// Synthetic facet-class tags emitted by local_compiler::build_trigger_intents; excluding them
// from PPR graph hubs prevents unrelated entities/skills from short-circuiting through shared
// schema labels like `entity_presence` or `scene_description`.
pub(super) const SYNTHETIC_FACET_INTENT_LABELS: &[&str] = &[
    "turn_contract",
    "output_contract",
    "scene_description",
    "sensory_detail",
    "rule_check",
    "state_resolution",
    "prose_craft",
    "narration",
    "world_reference",
    "fact_lookup",
    "visual_description",
    "character_intro",
    "clothing",
    "wardrobe",
    "character_reaction",
    "inner_thought",
    "dialogue",
    "speech_style",
    "combat",
    "skill_use",
    "social_interaction",
    "character_bond",
    "lore_recall",
    "past_events",
    "entity_presence",
    "identity",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::services::world_compiler_service) enum TurnContinuityMode {
    Normal,
    Continuation,
    TopicPivot,
}

#[derive(Debug, Clone)]
pub(in crate::services::world_compiler_service) struct QuerySignals {
    pub(in crate::services::world_compiler_service) active_user_text: String,
    pub(in crate::services::world_compiler_service) user_lower: String,
    pub(in crate::services::world_compiler_service) dismissed_clause_lower: String,
    pub(in crate::services::world_compiler_service) last_user_text: String,
    pub(in crate::services::world_compiler_service) last_user_lower: String,
    pub(in crate::services::world_compiler_service) last_assistant_text: String,
    pub(in crate::services::world_compiler_service) last_assistant_lower: String,
    pub(in crate::services::world_compiler_service) continuation_prior_users: Vec<(String, String)>,
    pub(in crate::services::world_compiler_service) allow_continuation_assistant_carryover: bool,
    pub(in crate::services::world_compiler_service) history_lower: String,
    pub(in crate::services::world_compiler_service) recent_scan_text: String,
    pub(in crate::services::world_compiler_service) recent_scan_lower: String,
    pub(in crate::services::world_compiler_service) turn_mode: TurnContinuityMode,
    pub(in crate::services::world_compiler_service) user_terms: HashSet<String>,
    pub(in crate::services::world_compiler_service) anchor_terms: HashSet<String>,
    pub(in crate::services::world_compiler_service) history_terms: HashSet<String>,
    pub(in crate::services::world_compiler_service) fts_terms: Vec<String>,
    pub(in crate::services::world_compiler_service) fts_query: String,
}

pub(super) fn matches_cue_at(sentence: &str, byte_idx: usize, cue: &str) -> bool {
    let tail = &sentence[byte_idx..];
    if !tail.starts_with(cue) {
        return false;
    }
    if !cue.is_ascii() {
        return true;
    }
    let left_ok = sentence.as_bytes()[..byte_idx]
        .last()
        .is_none_or(|&b| !(b.is_ascii_alphanumeric() || b == b'_'));
    let right_ok = tail.as_bytes()[cue.len()..]
        .first()
        .is_none_or(|&b| !(b.is_ascii_alphanumeric() || b == b'_'));
    left_ok && right_ok
}

pub(in crate::services::world_compiler_service) fn strip_negated_dismissal_clauses(
    text: &str,
) -> (String, bool) {
    let lower = text.to_lowercase();
    if !contains_any_boundary_cue(&lower, DISMISSAL_NEGATION_CUES) {
        return (text.to_string(), false);
    }
    let mut kept = Vec::<&str>::new();
    let mut stripped_any = false;
    for clause in text
        .split(['，', ',', '。', '！', '？', '!', '?', '；', ';', '\n'])
        .map(str::trim)
        .filter(|clause| !clause.is_empty())
    {
        if contains_any_boundary_cue(&clause.to_lowercase(), DISMISSAL_NEGATION_CUES) {
            stripped_any = true;
        } else {
            kept.push(clause);
        }
    }
    if !stripped_any {
        return (text.to_string(), false);
    }
    (kept.join("。"), true)
}

fn is_cjk_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '，' | '。'
            | '！'
            | '？'
            | '；'
            | '：'
            | '、'
            | '…'
            | '—'
            | '～'
            | '·'
            | '（'
            | '）'
            | '「'
            | '」'
            | '『'
            | '』'
            | '《'
            | '》'
            | '【'
            | '】'
            | '“'
            | '”'
            | '‘'
            | '’'
    )
}

fn is_pure_ellipsis_utterance(text: &str) -> bool {
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() {
        return false;
    }
    let char_count = compact.chars().count();
    compact.chars().all(|c| matches!(c, '.' | '…' | '。'))
        && (compact.contains('…') || char_count >= 2)
}

pub(super) fn normalize_minimal_ack(text_lower: &str) -> String {
    let mut out = String::with_capacity(text_lower.len());
    let mut prev_space = true;
    for ch in text_lower.chars() {
        if ch.is_whitespace() || ch.is_ascii_punctuation() || is_cjk_punctuation(ch) {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

fn is_continuation_utterance(text: &str, text_lower: &str) -> bool {
    if contains_any_boundary_cue(text_lower, CONTINUATION_ANAPHORA_CUES) {
        return true;
    }
    if is_pure_ellipsis_utterance(text) {
        return true;
    }
    let ack = normalize_minimal_ack(text_lower);
    !ack.is_empty() && MINIMAL_CONTINUATION_ACKS.contains(&ack.as_str())
}

/// Returns `true` when `text` is a pure minimal acknowledgement/ellipsis continuation
/// (carrying no new semantic terms beyond the continuation trigger itself), reusing the exact
/// same punctuation normalization and ack lexicon as `detect_turn_continuity_mode`.
pub(super) fn is_pure_minimal_continuation_ack(text: &str) -> bool {
    if is_pure_ellipsis_utterance(text) {
        return true;
    }
    let ack = normalize_minimal_ack(&text.to_lowercase());
    ack.is_empty()
        || MINIMAL_CONTINUATION_ACKS.contains(&ack.as_str())
        || matches!(
            ack.as_str(),
            "继续" | "接着" | "然后呢" | "后来呢" | "continue" | "keep going"
        )
}

pub(in crate::services::world_compiler_service) fn detect_turn_continuity_mode(
    req: &PlannedWorldContextRequest,
) -> TurnContinuityMode {
    if req.chat_history.is_empty() {
        return TurnContinuityMode::Normal;
    }
    let user_lower = req.user_input.to_lowercase();
    if contains_any_boundary_cue(&user_lower, TOPIC_PIVOT_CUES) {
        return TurnContinuityMode::TopicPivot;
    }
    let (active_user, _) = strip_negated_dismissal_clauses(&req.user_input);
    if active_user.trim().is_empty() {
        return TurnContinuityMode::Normal;
    }
    let active_lower = active_user.to_lowercase();
    if is_continuation_utterance(&active_user, &active_lower) {
        TurnContinuityMode::Continuation
    } else {
        TurnContinuityMode::Normal
    }
}

/// Collects sanitized `(active_text, active_lower)` pairs for the contiguous chain of prior user
/// turns belonging to the current topic (up to 3 user turns), halting immediately at any topic
/// pivot, pure dismissal turn, or the first substantive non-continuation user turn.
fn collect_continuation_prior_users(
    req: &PlannedWorldContextRequest,
    turn_mode: TurnContinuityMode,
    is_pure_dismissal_turn: bool,
) -> Vec<(String, String)> {
    if turn_mode != TurnContinuityMode::Continuation || is_pure_dismissal_turn {
        return Vec::new();
    }
    let mut prior_users = Vec::<(String, String)>::new();
    for (_, content) in req
        .chat_history
        .iter()
        .rev()
        .filter(|(role, _)| role.eq_ignore_ascii_case("user"))
        .take(3)
    {
        let prior_lower = content.to_lowercase();
        if contains_any_boundary_cue(&prior_lower, TOPIC_PIVOT_CUES) {
            break;
        }
        let (prior_active, prior_stripped_any) = strip_negated_dismissal_clauses(content);
        if prior_stripped_any && prior_active.trim().is_empty() {
            break;
        }
        let prior_active_lower = prior_active.to_lowercase();
        if !prior_active.trim().is_empty() {
            prior_users.push((prior_active.clone(), prior_active_lower.clone()));
        }
        if prior_active.trim().is_empty()
            || !is_continuation_utterance(&prior_active, &prior_active_lower)
        {
            break;
        }
    }
    prior_users
}

fn collect_dismissed_clauses_lower(text: &str) -> String {
    let lower = text.to_lowercase();
    if !contains_any_boundary_cue(&lower, DISMISSAL_NEGATION_CUES) {
        return String::new();
    }
    text.split(['，', ',', '。', '！', '？', '!', '?', '；', ';', '\n'])
        .map(str::trim)
        .filter(|clause| !clause.is_empty())
        .map(str::to_lowercase)
        .filter(|clause_lower| contains_any_boundary_cue(clause_lower, DISMISSAL_NEGATION_CUES))
        .collect::<Vec<_>>()
        .join("。")
}

pub(in crate::services::world_compiler_service) fn build_query_signals(
    req: &PlannedWorldContextRequest,
) -> QuerySignals {
    let turn_mode = detect_turn_continuity_mode(req);
    let (stripped_user, user_stripped_any) = strip_negated_dismissal_clauses(&req.user_input);
    let dismissed_clause_lower = if user_stripped_any {
        collect_dismissed_clauses_lower(&req.user_input)
    } else {
        String::new()
    };
    let active_user_text = if user_stripped_any {
        stripped_user
    } else {
        req.user_input.clone()
    };
    let is_pure_dismissal_turn = user_stripped_any && active_user_text.trim().is_empty();

    let mut last_user = String::new();
    let mut last_assistant = String::new();
    let mut seen_last_user = false;
    let mut seen_last_assistant = false;
    let mut last_user_blocked_continuation = false;
    let mut recent_history_chunks = Vec::<String>::with_capacity(4);
    if turn_mode != TurnContinuityMode::TopicPivot && !is_pure_dismissal_turn {
        for (role, content) in req.chat_history.iter().rev() {
            if role.eq_ignore_ascii_case("user") {
                let raw_lower = content.to_lowercase();
                let is_pivot = contains_any_boundary_cue(&raw_lower, TOPIC_PIVOT_CUES);
                let (stripped, prior_stripped_any) = strip_negated_dismissal_clauses(content);
                let is_pure_dismissal = prior_stripped_any && stripped.trim().is_empty();
                let sanitized = if prior_stripped_any {
                    stripped
                } else {
                    content.clone()
                };
                if !seen_last_user {
                    last_user = sanitized.clone();
                    seen_last_user = true;
                    last_user_blocked_continuation = is_pivot || is_pure_dismissal;
                }
                if recent_history_chunks.len() < 4 && !sanitized.trim().is_empty() {
                    recent_history_chunks.push(sanitized);
                }
                if is_pivot || is_pure_dismissal {
                    break;
                }
            } else {
                if role.eq_ignore_ascii_case("assistant") && !seen_last_assistant {
                    last_assistant = content.clone();
                    seen_last_assistant = true;
                }
                if recent_history_chunks.len() < 4 {
                    recent_history_chunks.push(content.clone());
                }
            }
            if recent_history_chunks.len() >= 4 && seen_last_user && seen_last_assistant {
                break;
            }
        }
    }
    let recent_history_text = recent_history_chunks.join("\n");

    let mut recent_parts = Vec::<&str>::with_capacity(3);
    if !active_user_text.is_empty() {
        recent_parts.push(active_user_text.as_str());
    }
    if !last_user.is_empty() {
        recent_parts.push(last_user.as_str());
    }
    if !last_assistant.is_empty() {
        recent_parts.push(last_assistant.as_str());
    }
    let recent_scan_text = recent_parts.join("\n");

    let quoted_phrases = extract_quoted_phrases(&active_user_text);
    let mut user_terms = extract_meaningful_terms(&active_user_text);
    for phrase in &quoted_phrases {
        let lower = phrase.to_lowercase();
        if lower.chars().count() >= 2 {
            user_terms.insert(lower);
        }
    }

    let mut anchor_terms = HashSet::new();
    for anchor in &req.active_anchors {
        let trimmed = anchor.trim();
        if trimmed.chars().count() >= 2 {
            anchor_terms.insert(trimmed.to_lowercase());
            anchor_terms.extend(extract_meaningful_terms(trimmed));
        }
    }
    let history_terms = extract_meaningful_terms(&recent_history_text);

    let mut fts_terms =
        build_prioritized_fts_terms(&active_user_text, &quoted_phrases, &req.active_anchors);
    let user_non_ws_chars = active_user_text
        .chars()
        .filter(|c| !c.is_whitespace())
        .count();
    if turn_mode == TurnContinuityMode::Continuation {
        let mut priority_prefix_seen = HashSet::<String>::new();
        for phrase in &quoted_phrases {
            priority_prefix_seen.insert(phrase.to_lowercase());
        }
        for anchor in &req.active_anchors {
            let trimmed = anchor.trim();
            if trimmed.chars().count() >= 2 {
                priority_prefix_seen.insert(trimmed.to_lowercase());
            }
        }
        let priority_prefix_len = priority_prefix_seen.len();

        let has_prev_user = !last_user.trim().is_empty();
        let has_prev_assistant = !last_assistant.trim().is_empty();
        let prev_reserve = if has_prev_user || has_prev_assistant {
            CONTINUATION_PREV_USER_RESERVED_TERMS
        } else {
            0
        };
        let max_user_head = MAX_FTS_QUERY_TERMS.saturating_sub(prev_reserve);
        let user_head_len = (priority_prefix_len + CONTINUATION_USER_HEAD_BASE_TERMS)
            .min(max_user_head)
            .min(fts_terms.len());

        let mut user_iter = fts_terms.into_iter();
        let mut merged = Vec::<String>::with_capacity(MAX_FTS_QUERY_TERMS);
        let mut seen_lower = HashSet::<String>::new();
        for term in user_iter.by_ref().take(user_head_len) {
            if merged.len() >= MAX_FTS_QUERY_TERMS {
                break;
            }
            if seen_lower.insert(term.to_lowercase()) {
                merged.push(term);
            }
        }
        let user_tail: Vec<String> = user_iter.collect();

        let remaining_after_head = MAX_FTS_QUERY_TERMS.saturating_sub(merged.len());
        let post_reserve = remaining_after_head.saturating_sub(prev_reserve);
        let user_tail_share = user_tail.len().min(post_reserve / 3);
        let prev_target_budget = remaining_after_head
            .saturating_sub(user_tail_share)
            .max(prev_reserve);

        let prev_user_terms = if has_prev_user {
            let prev_quoted = extract_quoted_phrases(&last_user);
            build_prioritized_fts_terms_with_budget(
                &last_user,
                &prev_quoted,
                &[],
                prev_target_budget,
            )
        } else {
            Vec::new()
        };

        let mut prev_iter = prev_user_terms.into_iter();
        let mut prev_reserved_added = 0usize;
        while prev_reserved_added < CONTINUATION_PREV_USER_RESERVED_TERMS
            && merged.len() < MAX_FTS_QUERY_TERMS
        {
            let Some(term) = prev_iter.next() else {
                break;
            };
            if seen_lower.insert(term.to_lowercase()) {
                merged.push(term);
                prev_reserved_added += 1;
            }
        }

        let mut assistant_iter: Option<std::vec::IntoIter<String>> = None;
        if prev_reserved_added < CONTINUATION_PREV_USER_RESERVED_TERMS && has_prev_assistant {
            let assist_quoted = extract_quoted_phrases(&last_assistant);
            let assist_budget = CONTINUATION_PREV_USER_RESERVED_TERMS
                .saturating_sub(prev_reserved_added)
                .max(CONTINUATION_PREV_USER_RESERVED_TERMS);
            let iter = build_prioritized_fts_terms_with_budget(
                &last_assistant,
                &assist_quoted,
                &[],
                assist_budget,
            )
            .into_iter();
            let iter_ref = assistant_iter.insert(iter);
            while prev_reserved_added < CONTINUATION_PREV_USER_RESERVED_TERMS
                && merged.len() < MAX_FTS_QUERY_TERMS
            {
                let Some(term) = iter_ref.next() else {
                    break;
                };
                if seen_lower.insert(term.to_lowercase()) {
                    merged.push(term);
                    prev_reserved_added += 1;
                }
            }
        }

        let mut user_tail_iter = user_tail.into_iter();
        while merged.len() < MAX_FTS_QUERY_TERMS {
            let mut progressed = false;
            for _ in 0..2 {
                if merged.len() >= MAX_FTS_QUERY_TERMS {
                    break;
                }
                for term in prev_iter.by_ref() {
                    if seen_lower.insert(term.to_lowercase()) {
                        merged.push(term);
                        progressed = true;
                        break;
                    }
                }
            }
            if merged.len() >= MAX_FTS_QUERY_TERMS {
                break;
            }
            for term in user_tail_iter.by_ref() {
                if seen_lower.insert(term.to_lowercase()) {
                    merged.push(term);
                    progressed = true;
                    break;
                }
            }
            if !progressed {
                break;
            }
        }

        if merged.len() < MAX_FTS_QUERY_TERMS
            && (user_non_ws_chars <= 20 || merged.len() < 12)
            && has_prev_assistant
        {
            let iter = assistant_iter.get_or_insert_with(|| {
                let assist_quoted = extract_quoted_phrases(&last_assistant);
                build_prioritized_fts_terms(&last_assistant, &assist_quoted, &[]).into_iter()
            });
            for term in iter {
                if merged.len() >= MAX_FTS_QUERY_TERMS {
                    break;
                }
                if seen_lower.insert(term.to_lowercase()) {
                    merged.push(term);
                }
            }
        }

        fts_terms = merged;
    }
    let fts_query = fts_terms.join(" ");

    let continuation_prior_users =
        collect_continuation_prior_users(req, turn_mode, is_pure_dismissal_turn);
    let user_lower = active_user_text.to_lowercase();
    let last_user_lower = last_user.to_lowercase();
    let last_assistant_lower = last_assistant.to_lowercase();
    let allow_continuation_assistant_carryover = turn_mode == TurnContinuityMode::Continuation
        && !is_pure_dismissal_turn
        && !last_user_blocked_continuation
        && !last_assistant_lower.trim().is_empty();
    QuerySignals {
        active_user_text,
        user_lower,
        dismissed_clause_lower,
        last_user_text: last_user,
        last_user_lower,
        last_assistant_text: last_assistant,
        last_assistant_lower,
        continuation_prior_users,
        allow_continuation_assistant_carryover,
        history_lower: recent_history_text.to_lowercase(),
        recent_scan_lower: recent_scan_text.to_lowercase(),
        recent_scan_text,
        turn_mode,
        user_terms,
        anchor_terms,
        history_terms,
        fts_terms,
        fts_query,
    }
}

fn extract_quoted_phrases(text: &str) -> Vec<String> {
    const PAIRS: &[(char, char)] = &[
        ('「', '」'),
        ('《', '》'),
        ('“', '”'),
        ('"', '"'),
        ('『', '』'),
        ('【', '】'),
    ];

    let chars: Vec<char> = text.chars().collect();
    let mut phrases = Vec::<String>::new();
    let mut seen = HashSet::<String>::new();
    let mut i = 0usize;

    while i < chars.len() {
        if let Some(&(_, close)) = PAIRS.iter().find(|&&(open, _)| open == chars[i]) {
            let open = chars[i];
            let mut j = i + 1;
            let mut found_close = None;
            while j < chars.len() {
                if chars[j] == close {
                    found_close = Some(j);
                    break;
                }
                if open != close && chars[j] == open {
                    break;
                }
                j += 1;
            }
            if let Some(end_idx) = found_close {
                let raw: String = chars[i + 1..end_idx].iter().collect();
                let cleaned = collapse_whitespace(&raw);
                let char_len = cleaned.chars().count();
                let alnum_count = cleaned
                    .chars()
                    .filter(|c| c.is_alphanumeric() || is_cjk_char(*c))
                    .count();
                if (2..=24).contains(&char_len)
                    && alnum_count >= 2
                    && seen.insert(cleaned.to_lowercase())
                {
                    phrases.push(cleaned);
                }
                i = end_idx + 1;
                continue;
            }
        }
        i += 1;
    }

    phrases
}

pub(super) fn is_cjk_hard_function_char(ch: char) -> bool {
    CJK_HARD_FUNCTION_CHARS.contains(&ch)
}

fn is_cjk_soft_aux_char(ch: char) -> bool {
    CJK_SOFT_AUX_CHARS.contains(&ch)
}

pub(super) fn split_cjk_content_chunks(cjk_run: &[char]) -> Vec<Vec<char>> {
    let mut chunks = Vec::<Vec<char>>::new();
    let mut hard_buf = Vec::<char>::new();

    let flush_hard = |buf: &mut Vec<char>, out: &mut Vec<Vec<char>>| {
        if buf.len() == 2 {
            if !(is_cjk_soft_aux_char(buf[0]) && is_cjk_soft_aux_char(buf[1])) {
                out.push(buf.clone());
            }
        } else if buf.len() >= 3 {
            let mut soft_buf = Vec::<char>::new();
            for &ch in buf.iter() {
                if is_cjk_soft_aux_char(ch) {
                    if soft_buf.len() >= 2 {
                        out.push(std::mem::take(&mut soft_buf));
                    } else {
                        soft_buf.clear();
                    }
                } else {
                    soft_buf.push(ch);
                }
            }
            if soft_buf.len() >= 2 {
                out.push(soft_buf);
            }
        }
        buf.clear();
    };

    for &ch in cjk_run {
        if is_cjk_hard_function_char(ch) {
            flush_hard(&mut hard_buf, &mut chunks);
        } else {
            hard_buf.push(ch);
        }
    }
    flush_hard(&mut hard_buf, &mut chunks);

    chunks
}

fn split_strided_trigrams(chunk: &[char]) -> (Vec<String>, Vec<String>) {
    if chunk.len() < 3 {
        return (Vec::new(), Vec::new());
    }
    let last_start = chunk.len() - 3;
    let mut primary_starts = Vec::<usize>::new();
    let mut pos = 0usize;
    while pos < last_start {
        primary_starts.push(pos);
        pos += 3;
    }
    if primary_starts.last().copied() != Some(last_start) {
        primary_starts.push(last_start);
    }

    let primary_set: HashSet<usize> = primary_starts.iter().copied().collect();
    let mut primary = Vec::<String>::with_capacity(primary_starts.len());
    for start in primary_starts {
        let gram: String = chunk[start..start + 3].iter().collect();
        if !CJK_STOP_NGRAMS.contains(&gram.as_str()) {
            primary.push(gram);
        }
    }

    let mut secondary = Vec::<String>::new();
    for start in 0..=last_start {
        if primary_set.contains(&start) {
            continue;
        }
        let gram: String = chunk[start..start + 3].iter().collect();
        if !CJK_STOP_NGRAMS.contains(&gram.as_str()) {
            secondary.push(gram);
        }
    }

    (primary, secondary)
}

fn build_prioritized_fts_terms(
    user_input: &str,
    quoted_phrases: &[String],
    active_anchors: &[String],
) -> Vec<String> {
    build_prioritized_fts_terms_with_budget(
        user_input,
        quoted_phrases,
        active_anchors,
        MAX_FTS_QUERY_TERMS,
    )
}

fn build_prioritized_fts_terms_with_budget(
    user_input: &str,
    quoted_phrases: &[String],
    active_anchors: &[String],
    target_budget: usize,
) -> Vec<String> {
    let mut fts_terms = Vec::<String>::with_capacity(MAX_FTS_QUERY_TERMS);
    let mut seen_lower = HashSet::<String>::new();

    for phrase in quoted_phrases {
        if fts_terms.len() >= MAX_FTS_QUERY_TERMS {
            return fts_terms;
        }
        if seen_lower.insert(phrase.to_lowercase()) {
            fts_terms.push(phrase.clone());
        }
    }

    for anchor in active_anchors {
        if fts_terms.len() >= MAX_FTS_QUERY_TERMS {
            return fts_terms;
        }
        let trimmed = anchor.trim();
        if trimmed.chars().count() >= 2 && seen_lower.insert(trimmed.to_lowercase()) {
            fts_terms.push(trimmed.to_string());
        }
    }

    let mut cjk_chunks = Vec::<Vec<char>>::new();
    let mut ascii_words = Vec::<String>::new();
    let mut ascii_buf = String::new();
    let mut cjk_buf = Vec::<char>::new();

    let flush_ascii = |buf: &mut String, out: &mut Vec<String>| {
        if buf.len() >= 2 {
            let lower = buf.to_ascii_lowercase();
            if !ASCII_STOP_WORDS.contains(&lower.as_str())
                && !lower.chars().all(|c| c.is_ascii_digit())
            {
                out.push(lower);
            }
        }
        buf.clear();
    };
    let flush_cjk = |buf: &mut Vec<char>, out: &mut Vec<Vec<char>>| {
        if buf.len() >= 2 {
            out.extend(split_cjk_content_chunks(buf));
        }
        buf.clear();
    };

    for ch in user_input.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            flush_cjk(&mut cjk_buf, &mut cjk_chunks);
            ascii_buf.push(ch);
        } else if is_cjk_char(ch) {
            flush_ascii(&mut ascii_buf, &mut ascii_words);
            cjk_buf.push(ch);
        } else {
            flush_ascii(&mut ascii_buf, &mut ascii_words);
            flush_cjk(&mut cjk_buf, &mut cjk_chunks);
        }
    }
    flush_ascii(&mut ascii_buf, &mut ascii_words);
    flush_cjk(&mut cjk_buf, &mut cjk_chunks);

    let mut long_candidates = Vec::<String>::new();
    let mut long_seen = seen_lower.clone();
    let mut push_long = |term: String| {
        let lower = term.to_lowercase();
        if !CJK_STOP_NGRAMS.contains(&lower.as_str()) && long_seen.insert(lower) {
            long_candidates.push(term);
        }
    };

    for chunk in &cjk_chunks {
        if (3..=6).contains(&chunk.len()) {
            let word: String = chunk.iter().collect();
            push_long(word);
        }
    }
    for word in ascii_words {
        push_long(word);
    }

    let mut indexed_long_chunks: Vec<(usize, usize, &[char])> = cjk_chunks
        .iter()
        .enumerate()
        .filter(|(_, chunk)| chunk.len() >= 4)
        .map(|(idx, chunk)| (chunk.len(), idx, chunk.as_slice()))
        .collect();
    indexed_long_chunks.sort_by_key(|&(len, idx, _)| (len, idx));

    let mut secondary_buckets = Vec::<Vec<String>>::with_capacity(indexed_long_chunks.len());
    for (_, _, chunk) in &indexed_long_chunks {
        let (primary, secondary) = split_strided_trigrams(chunk);
        for gram in primary {
            push_long(gram);
        }
        if !secondary.is_empty() {
            secondary_buckets.push(secondary);
        }
    }
    let max_secondary_len = secondary_buckets.iter().map(Vec::len).max().unwrap_or(0);
    for round in 0..max_secondary_len {
        for bucket in &secondary_buckets {
            if let Some(gram) = bucket.get(round) {
                push_long(gram.clone());
            }
        }
    }

    let mut short_candidates = Vec::<String>::new();
    let mut short_seen = seen_lower.clone();
    let mut push_short = |term: String| {
        if short_candidates.len() >= MAX_FTS_SHORT_CJK_TERMS {
            return;
        }
        let lower = term.to_lowercase();
        if !CJK_STOP_NGRAMS.contains(&lower.as_str()) && short_seen.insert(lower) {
            short_candidates.push(term);
        }
    };

    for chunk in &cjk_chunks {
        if chunk.len() == 2 {
            let word: String = chunk.iter().collect();
            push_short(word);
        }
    }
    for chunk in &cjk_chunks {
        if chunk.len() >= 4 {
            let first: String = chunk[..2].iter().collect();
            let last: String = chunk[chunk.len() - 2..].iter().collect();
            push_short(first);
            push_short(last);
        }
    }
    for chunk in &cjk_chunks {
        if chunk.len() >= 6 {
            let mid_start: String = chunk[2..4].iter().collect();
            push_short(mid_start);
            if chunk.len() >= 8 {
                let near_end: String = chunk[chunk.len() - 4..chunk.len() - 2].iter().collect();
                push_short(near_end);
            }
        }
    }

    let effective_budget = target_budget.min(MAX_FTS_QUERY_TERMS);
    let remaining = effective_budget.saturating_sub(fts_terms.len());
    let short_cap = if effective_budget >= MAX_FTS_QUERY_TERMS {
        MAX_FTS_SHORT_CJK_TERMS
    } else {
        (effective_budget / 3).clamp(2, MAX_FTS_SHORT_CJK_TERMS)
    };
    let short_reserve = short_candidates.len().min(short_cap).min(remaining);
    let long_budget = remaining.saturating_sub(short_reserve);

    let mut long_iter = long_candidates.into_iter();
    let mut long_taken = 0usize;
    while long_taken < long_budget && fts_terms.len() < MAX_FTS_QUERY_TERMS {
        let Some(term) = long_iter.next() else {
            break;
        };
        if seen_lower.insert(term.to_lowercase()) {
            fts_terms.push(term);
            long_taken += 1;
        }
    }

    let mut short_iter = short_candidates.into_iter();
    let mut short_taken = 0usize;
    while short_taken < short_reserve && fts_terms.len() < MAX_FTS_QUERY_TERMS {
        let Some(term) = short_iter.next() else {
            break;
        };
        if seen_lower.insert(term.to_lowercase()) {
            fts_terms.push(term);
            short_taken += 1;
        }
    }

    for term in long_iter {
        if fts_terms.len() >= MAX_FTS_QUERY_TERMS {
            break;
        }
        if seen_lower.insert(term.to_lowercase()) {
            fts_terms.push(term);
        }
    }

    for term in short_iter {
        if fts_terms.len() >= MAX_FTS_QUERY_TERMS {
            break;
        }
        if seen_lower.insert(term.to_lowercase()) {
            fts_terms.push(term);
        }
    }

    fts_terms
}

pub(super) fn extract_meaningful_terms(text: &str) -> HashSet<String> {
    let mut terms = HashSet::<String>::new();
    let mut ascii_buf = String::new();
    let mut cjk_buf = Vec::<char>::new();

    let flush_ascii = |buf: &mut String, out: &mut HashSet<String>| {
        if buf.len() >= 2 {
            let lower = buf.to_ascii_lowercase();
            if !ASCII_STOP_WORDS.contains(&lower.as_str())
                && !lower.chars().all(|c| c.is_ascii_digit())
            {
                out.insert(lower);
            }
        }
        buf.clear();
    };

    let flush_cjk = |buf: &mut Vec<char>, out: &mut HashSet<String>| {
        if buf.len() >= 2 {
            for n in 2..=4 {
                if buf.len() < n {
                    break;
                }
                for window in buf.windows(n) {
                    let gram: String = window.iter().collect();
                    if !CJK_STOP_NGRAMS.contains(&gram.as_str()) {
                        out.insert(gram);
                    }
                }
            }
        }
        buf.clear();
    };

    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            flush_cjk(&mut cjk_buf, &mut terms);
            ascii_buf.push(ch);
        } else if is_cjk_char(ch) {
            flush_ascii(&mut ascii_buf, &mut terms);
            cjk_buf.push(ch);
        } else {
            flush_ascii(&mut ascii_buf, &mut terms);
            flush_cjk(&mut cjk_buf, &mut terms);
        }
    }
    flush_ascii(&mut ascii_buf, &mut terms);
    flush_cjk(&mut cjk_buf, &mut terms);

    terms
}

pub(super) fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

pub(super) fn contains_cjk(text: &str) -> bool {
    text.chars().any(is_cjk_char)
}

pub(super) fn is_verbatim_detail_question(user_lower: &str) -> bool {
    contains_any_cue(user_lower, VERBATIM_DETAIL_QUESTION_CUES)
}

pub(super) fn contains_any_cue(text_lower: &str, cues: &[&str]) -> bool {
    cues.iter().any(|cue| text_lower.contains(cue))
}

pub(super) fn contains_any_boundary_cue(text_lower: &str, cues: &[&str]) -> bool {
    cues.iter().any(|&cue| {
        if !cue.is_ascii() {
            return text_lower.contains(cue);
        }
        let mut search_from = 0usize;
        while let Some(rel) = text_lower[search_from..].find(cue) {
            let pos = search_from + rel;
            if matches_cue_at(text_lower, pos, cue) {
                return true;
            }
            search_from = pos + cue.len();
        }
        false
    })
}

pub(super) fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_source_strong_stop_char(ch: char) -> bool {
    matches!(
        ch,
        '的' | '了'
            | '是'
            | '在'
            | '有'
            | '我'
            | '你'
            | '他'
            | '她'
            | '它'
            | '们'
            | '吗'
            | '呢'
            | '吧'
            | '啊'
            | '呀'
            | '什'
            | '么'
            | '怎'
            | '哪'
            | '谁'
            | '请'
            | '帮'
            | '问'
    )
}

fn build_clause_source_terms(clause: &str) -> Vec<String> {
    let mut bucket = Vec::<String>::new();
    let mut seen = HashSet::<String>::new();
    let mut push_term = |term: String| {
        let lower = term.to_lowercase();
        if !CJK_STOP_NGRAMS.contains(&lower.as_str())
            && !ASCII_STOP_WORDS.contains(&lower.as_str())
            && seen.insert(lower)
        {
            bucket.push(term);
        }
    };

    let mut ascii_buf = String::new();
    let mut cjk_buf = Vec::<char>::new();

    let flush_ascii = |buf: &mut String, push: &mut dyn FnMut(String)| {
        if buf.len() >= 3 {
            let lower = buf.to_ascii_lowercase();
            if !lower.chars().all(|c| c.is_ascii_digit()) {
                push(lower);
            }
        }
        buf.clear();
    };
    let flush_cjk = |buf: &mut Vec<char>, push: &mut dyn FnMut(String)| {
        if buf.len() >= 3 {
            let chunks = split_cjk_content_chunks(buf);
            let mut emitted_trigram = false;
            for chunk in &chunks {
                if chunk.len() >= 3 {
                    for window in chunk.windows(3) {
                        let gram: String = window.iter().collect();
                        push(gram);
                        emitted_trigram = true;
                    }
                }
            }
            if !emitted_trigram && !buf.iter().any(|&c| is_source_strong_stop_char(c)) {
                for window in buf.windows(3).take(3) {
                    let gram: String = window.iter().collect();
                    push(gram);
                }
            }
        }
        buf.clear();
    };

    for ch in clause.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            flush_cjk(&mut cjk_buf, &mut push_term);
            ascii_buf.push(ch);
        } else if is_cjk_char(ch) {
            flush_ascii(&mut ascii_buf, &mut push_term);
            cjk_buf.push(ch);
        } else {
            flush_ascii(&mut ascii_buf, &mut push_term);
            flush_cjk(&mut cjk_buf, &mut push_term);
        }
    }
    flush_ascii(&mut ascii_buf, &mut push_term);
    flush_cjk(&mut cjk_buf, &mut push_term);

    bucket
}

/// Builds bounded source-content FTS5 trigram query terms from negated-clause-stripped user text
/// or an Agent search query: contiguous CJK 3-char sliding windows sampled evenly across clauses
/// (round-robin up to `MAX_SOURCE_FTS_TERMS` so trailing clauses are never starved), plus
/// meaningful ASCII words (>= 3 chars) and explicit quoted/anchor/tool terms without stop-word
/// noise.
pub(super) fn build_source_fts_terms(
    text: &str,
    active_anchors: &[String],
    is_tool_query: bool,
) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() && active_anchors.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::<String>::with_capacity(MAX_SOURCE_FTS_TERMS);
    let mut seen_lower = HashSet::<String>::new();
    let mut push_unique = |term: String, cap: usize| -> bool {
        if out.len() >= cap {
            return true;
        }
        let cleaned = term.trim();
        if cleaned.is_empty() {
            return false;
        }
        let lower = cleaned.to_lowercase();
        if CJK_STOP_NGRAMS.contains(&lower.as_str())
            || ASCII_STOP_WORDS.contains(&lower.as_str())
            || lower.chars().all(|c| c.is_ascii_digit())
        {
            return false;
        }
        if seen_lower.insert(lower) {
            out.push(cleaned.to_string());
        }
        out.len() >= cap
    };

    const PRIORITY_CAP: usize = 12;
    for phrase in extract_quoted_phrases(trimmed) {
        if phrase.chars().count() >= 3 {
            push_unique(phrase, PRIORITY_CAP);
        }
    }
    for anchor in active_anchors.iter().take(6) {
        let a = collapse_whitespace(anchor);
        if a.chars().count() >= 2 {
            push_unique(a, PRIORITY_CAP);
        }
    }
    if is_tool_query && !trimmed.is_empty() {
        let whole = collapse_whitespace(trimmed);
        let whole_len = whole.chars().count();
        let has_clause_sep = whole.chars().any(|c| {
            matches!(
                c,
                '，' | ',' | '。' | '！' | '？' | '!' | '?' | '；' | ';' | '、' | '\n' | '\r'
            )
        });
        if (2..=16).contains(&whole_len) && !has_clause_sep {
            push_unique(whole, PRIORITY_CAP);
        }
        for tok in trimmed.split_whitespace() {
            let clean =
                tok.trim_matches(|c: char| c.is_ascii_punctuation() || is_cjk_punctuation(c));
            let len = clean.chars().count();
            if (2..=16).contains(&len) {
                push_unique(clean.to_string(), PRIORITY_CAP);
            }
        }
    }

    let clause_buckets: Vec<Vec<String>> = trimmed
        .split([
            '，', ',', '。', '！', '？', '!', '?', '；', ';', '、', '\n', '\r', '：', ':',
        ])
        .map(str::trim)
        .filter(|clause| !clause.is_empty())
        .map(build_clause_source_terms)
        .filter(|bucket| !bucket.is_empty())
        .collect();

    let max_bucket_len = clause_buckets.iter().map(Vec::len).max().unwrap_or(0);
    'round_loop: for round in 0..max_bucket_len {
        for bucket in &clause_buckets {
            if let Some(term) = bucket.get(round)
                && push_unique(term.clone(), MAX_SOURCE_FTS_TERMS)
            {
                break 'round_loop;
            }
        }
    }

    out
}

pub(super) fn build_source_fts_terms_for_turn(
    query_signals: &QuerySignals,
    active_anchors: &[String],
) -> Vec<String> {
    let active = query_signals.active_user_text.trim();
    if query_signals.turn_mode == TurnContinuityMode::Continuation
        && active.chars().filter(|c| !c.is_whitespace()).count() <= 20
        && !query_signals.last_user_text.trim().is_empty()
    {
        let combined = if active.is_empty() {
            query_signals.last_user_text.trim().to_string()
        } else {
            format!("{active}\n{}", query_signals.last_user_text.trim())
        };
        return build_source_fts_terms(&combined, active_anchors, false);
    }
    build_source_fts_terms(active, active_anchors, false)
}
