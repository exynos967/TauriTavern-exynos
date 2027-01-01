//! Independent, unbiased multi-turn AI RP evaluation suite (S1–S8, with S5A/S5B) for World Compiler.
//!
//! Covers real-world AI RP acceptance scenarios using ordinary fantasy/mystery entities
//! completely disjoint from unit-test fixtures:
//! - S1: AI introduces a worldbook prop (+ fake non-book embellishments); player replies briefly.
//! - S2: Consecutive pronoun/short-action turns (anti-flickering of present scene & NPC).
//! - S3: Explicit topic pivot following S2 (clean scene/NPC exit, zero stale leakage).
//! - S4: Rule rejection + pivot to a new scene mechanic (rejected rule does not resurrect).
//! - S5A: Explicit NPC (ExactKey) + zero-lexical-overlap semantic prop paraphrase in one utterance.
//! - S5B: Explicit NPC (ExactKey) + alias/lexical-grounded independent prop outside exact hits (Agent must wake).
//! - S6: Large blue-light (>600 tok) constant world lore book: casual vs catalog read-before-select.
//! - S7: Prose/style book with concrete dialogue examples & explicit banned words surviving verbatim.
//! - S8: Long-chat regeneration & history-edit isolation (`TurnSessionContext`) + English RP
//!   bilingual `<reading_guide>` verification (zero Chinese meta-prompt leakage).
//!
//! Supports both deterministic/mocked offline dry-run mode (`--airp-multiturn --dry-run`)
//! and live OpenAI-compatible API mode (`--airp-multiturn --model <id>`) reusing the
//! harness's existing `ChatCompletionCompilerLlmClient`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use serde::Serialize;
use serde_json::{Value, json};
use tt_application::errors::ApplicationError;
use tt_application::services::world_compiler_service::{
    ChatCompletionCompilerLlmClient, CompileBooksOptions, CompilerLlmRequest, CompilerLlmResponse,
    PlannedWorldContextRequest, PlannedWorldContextResult, TurnSessionContext,
    WorldCompilerLlmClient,
};
use tt_domain::models::world_info::distill::{estimate_tokens_fast, refresh_entry_derived_fields};
use tt_domain::models::world_info::{
    SelectiveLogic, WorldBookScope, WorldEntry, WorldEntryL1Source,
};
use tt_ports::repositories::vector_repository::LocalEmbeddingRepository;
use tt_ports::repositories::world_info_repository::WorldBookReplaceMode;

use super::{
    CliArgs, DEFAULT_EVAL_AVAILABLE_CONTEXT_TOKENS, build_semantics_audit_harness_with_options,
    clip_inline_chars, eval_embedding_mode_label, extract_xml_tag_block,
};

const AIRP_FIXTURE_UPDATED_AT_MS: i64 = 1_767_100_000_000;
const S6_CASUAL_MAX_BRIEF_TOKENS: usize = 420;
const S6_MIN_CONSTANT_LORE_TOKENS: usize = 600;

// ============================================================================
// Public Report Types (serialized into `--json-report`)
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub(crate) struct AirpProtocolTelemetry {
    pub(crate) dynamic_offers_seen_current_object: usize,
    pub(crate) dynamic_offers_seen_assistant: usize,
    pub(crate) dynamic_offers_seen_carryover: usize,
    pub(crate) dynamic_offers_seen_catalog: usize,
    pub(crate) catalog_reads_issued: usize,
    pub(crate) dynamic_offers_selected_current_object: usize,
    pub(crate) dynamic_offers_selected_assistant: usize,
    pub(crate) dynamic_offers_selected_carryover: usize,
    pub(crate) dynamic_offers_selected_catalog_after_read: usize,
}

impl AirpProtocolTelemetry {
    fn add_assign(&mut self, other: &Self) {
        self.dynamic_offers_seen_current_object += other.dynamic_offers_seen_current_object;
        self.dynamic_offers_seen_assistant += other.dynamic_offers_seen_assistant;
        self.dynamic_offers_seen_carryover += other.dynamic_offers_seen_carryover;
        self.dynamic_offers_seen_catalog += other.dynamic_offers_seen_catalog;
        self.catalog_reads_issued += other.catalog_reads_issued;
        self.dynamic_offers_selected_current_object += other.dynamic_offers_selected_current_object;
        self.dynamic_offers_selected_assistant += other.dynamic_offers_selected_assistant;
        self.dynamic_offers_selected_carryover += other.dynamic_offers_selected_carryover;
        self.dynamic_offers_selected_catalog_after_read +=
            other.dynamic_offers_selected_catalog_after_read;
    }

    fn total_dynamic_offers_seen(&self) -> usize {
        self.dynamic_offers_seen_current_object
            + self.dynamic_offers_seen_assistant
            + self.dynamic_offers_seen_carryover
            + self.dynamic_offers_seen_catalog
    }

    fn total_dynamic_offers_selected(&self) -> usize {
        self.dynamic_offers_selected_current_object
            + self.dynamic_offers_selected_assistant
            + self.dynamic_offers_selected_carryover
            + self.dynamic_offers_selected_catalog_after_read
    }

    fn compact_summary(&self) -> String {
        format!(
            "o{}a{}c{}k{}/r{}/s{}",
            self.dynamic_offers_seen_current_object,
            self.dynamic_offers_seen_assistant,
            self.dynamic_offers_seen_carryover,
            self.dynamic_offers_seen_catalog,
            self.catalog_reads_issued,
            self.total_dynamic_offers_selected(),
        )
    }
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub(crate) struct AirpWarmupCost {
    pub(crate) warmup_turns: usize,
    pub(crate) agent_steps_used: usize,
    pub(crate) agent_tool_calls: usize,
    pub(crate) local_stage_ms: u64,
    pub(crate) llm_stage_ms: u64,
    pub(crate) protocol: AirpProtocolTelemetry,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct AirpTurnMetrics {
    pub(crate) turn_index: usize,
    pub(crate) turn_label: String,
    pub(crate) user_input: String,
    pub(crate) passed: bool,
    pub(crate) recall_hits: usize,
    pub(crate) recall_expected: usize,
    pub(crate) recall_rate: f64,
    pub(crate) false_positives: usize,
    pub(crate) forbidden_leaks_found: Vec<String>,
    pub(crate) missing_required_entries: Vec<String>,
    pub(crate) missing_required_phrases: Vec<String>,
    pub(crate) admitted_entry_keys: Vec<String>,
    pub(crate) brief_estimated_tokens: usize,
    pub(crate) agent_steps_used: usize,
    pub(crate) agent_tool_calls: usize,
    pub(crate) agent_skipped_sufficient: bool,
    pub(crate) agent_skip_reason: Option<String>,
    pub(crate) turn_memory_hit: bool,
    pub(crate) turn_memory_common_prefix_chars: usize,
    pub(crate) local_stage_ms: u64,
    pub(crate) llm_stage_ms: u64,
    pub(crate) protocol: AirpProtocolTelemetry,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reading_guide_preview: Option<String>,
    pub(crate) notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct AirpScenarioReport {
    pub(crate) id: String,
    pub(crate) code: String,
    pub(crate) title: String,
    pub(crate) description: String,
    pub(crate) passed: bool,
    pub(crate) recall_hits: usize,
    pub(crate) recall_expected: usize,
    pub(crate) false_positives: usize,
    pub(crate) total_agent_steps_used: usize,
    pub(crate) total_agent_tool_calls: usize,
    pub(crate) max_brief_estimated_tokens: usize,
    pub(crate) avg_brief_estimated_tokens: usize,
    pub(crate) turn_memory_hits: usize,
    pub(crate) max_turn_memory_common_prefix_chars: usize,
    pub(crate) total_local_stage_ms: u64,
    pub(crate) total_llm_stage_ms: u64,
    pub(crate) protocol: AirpProtocolTelemetry,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) warmup_cost: Option<AirpWarmupCost>,
    pub(crate) failure_reasons: Vec<String>,
    pub(crate) turns: Vec<AirpTurnMetrics>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct AirpMultiTurnReport {
    pub(crate) runner_mode: String,
    pub(crate) source_mode: String,
    pub(crate) model: String,
    pub(crate) embedding_mode: String,
    pub(crate) token_budget_label: String,
    pub(crate) scenarios_passed: usize,
    pub(crate) scenarios_total: usize,
    pub(crate) all_passed: bool,
    pub(crate) total_turns: usize,
    pub(crate) total_recall_hits: usize,
    pub(crate) total_recall_expected: usize,
    pub(crate) total_false_positives: usize,
    pub(crate) total_agent_steps_used: usize,
    pub(crate) total_agent_tool_calls: usize,
    pub(crate) total_turn_memory_hits: usize,
    pub(crate) max_turn_memory_common_prefix_chars: usize,
    pub(crate) total_local_stage_ms: u64,
    pub(crate) total_llm_stage_ms: u64,
    pub(crate) protocol: AirpProtocolTelemetry,
    pub(crate) scenarios: Vec<AirpScenarioReport>,
}

// ============================================================================
// Fixture Builders (Independent Fantasy/Mystery RP Lore — "雾港奇谭" & Saltmere)
// ============================================================================

struct AirpEntrySpec<'a> {
    uid: i64,
    comment: &'a str,
    keys: &'a [&'a str],
    content: String,
    constant: bool,
    display_order: i64,
}

fn make_airp_entry(book_name: &str, spec: AirpEntrySpec<'_>) -> WorldEntry {
    let mut entry = WorldEntry::new_default(book_name, spec.uid, AIRP_FIXTURE_UPDATED_AT_MS);
    entry.entry_key = spec.uid.to_string();
    entry.comment = spec.comment.to_string();
    entry.keys = spec.keys.iter().map(|k| (*k).to_string()).collect();
    entry.content = spec.content;
    entry.constant = spec.constant;
    entry.disabled = false;
    entry.ignore_budget = false;
    entry.match_whole_words = Some(false);
    entry.prevent_recursion = true;
    entry.selective = false;
    entry.selective_logic = SelectiveLogic::AndAny;
    entry.display_order = spec.display_order;
    entry.l1_source = WorldEntryL1Source::Auto;
    refresh_entry_derived_fields(&mut entry, false);
    debug_assert_eq!(entry.token_count, estimate_tokens_fast(&entry.content));
    entry
}

struct AirpWorldFixture {
    books: Vec<(WorldBookScope, String, Vec<WorldEntry>)>,
}

fn build_s1_fixture() -> AirpWorldFixture {
    let book = "airp_s1_fogport_artifacts";
    let entries = vec![
        make_airp_entry(
            book,
            AirpEntrySpec {
                uid: 101,
                comment: "黄铜星盘罗盘",
                keys: &["黄铜星盘罗盘", "星盘罗盘"],
                content: concat!(
                    "黄铜星盘罗盘是一件流传于雾港旧天文台的古董航海器物。",
                    "表盘外圈镌刻着十二枚潮汐刻度，指针由冷铁磨成，只有在靠近海雾密道入口或潮汐钟塔地下室时才会自行偏转指向暗门方位。",
                    "表背内侧有一道极细的拉丁字母刻痕「MARE-09」，需拨动侧翼暗扣方可打开夹层。"
                )
                .to_string(),
                constant: false,
                display_order: 200,
            },
        ),
        make_airp_entry(
            book,
            AirpEntrySpec {
                uid: 102,
                comment: "灰鸦密文账簿",
                keys: &["灰鸦密文账簿", "密文账簿"],
                content: concat!(
                    "灰鸦密文账簿是灰鸦商行秘密记录走私航线与港口税官贿赂清单的皮面手账，封面压印三枚羽翼火漆，",
                    "正文采用双层移位代换密码书写，只有对照港务局历年潮汐表才能还原真实货船编号。"
                )
                .to_string(),
                constant: false,
                display_order: 150,
            },
        ),
        make_airp_entry(
            book,
            AirpEntrySpec {
                uid: 103,
                comment: "雾港灯油铺",
                keys: &["灯油铺", "鲸油灯"],
                content: concat!(
                    "雾港南街的灯油铺由退休老水手照看，常年售卖防风鲸油提灯、浸蜡火绳与铜制灯芯剪，",
                    "每逢大雾天便提前挂出琥珀色雾灯。"
                )
                .to_string(),
                constant: false,
                display_order: 100,
            },
        ),
    ];
    AirpWorldFixture {
        books: vec![(WorldBookScope::Character, book.to_string(), entries)],
    }
}

fn build_s2_s3_fixture() -> AirpWorldFixture {
    let book = "airp_s2_s3_harbor_chronicle";
    let entries = vec![
        make_airp_entry(
            book,
            AirpEntrySpec {
                uid: 201,
                comment: "铁锚酒馆",
                keys: &["铁锚酒馆", "酒馆"],
                content: concat!(
                    "铁锚酒馆坐落在老城石板巷尽头，橡木吧台后挂着一面缺了角的旧海图，墙角壁炉常年烧着松木炭。",
                    "酒馆二楼东侧包厢设有一条通往后巷马厩的木质暗梯，是雾港情报贩子碰头议事的隐蔽场所。"
                )
                .to_string(),
                constant: false,
                display_order: 200,
            },
        ),
        make_airp_entry(
            book,
            AirpEntrySpec {
                uid: 202,
                comment: "林晚秋（情报商）",
                keys: &["林晚秋", "晚秋"],
                content: concat!(
                    "林晚秋是活跃在铁锚酒馆的女情报商，二十七岁，常穿墨绿色羊毛斗篷，左手食指戴着一枚银质鸢尾指环。",
                    "她习惯在谈交易前先敲两下酒杯边缘试探来人底细，手头掌握着黑市商船的秘密走私账单。"
                )
                .to_string(),
                constant: false,
                display_order: 190,
            },
        ),
        make_airp_entry(
            book,
            AirpEntrySpec {
                uid: 203,
                comment: "北境霜港码头",
                keys: &["北境霜港", "霜港码头", "霜港"],
                content: concat!(
                    "北境霜港的码头位于冰湾北岸，三座花岗岩防波堤常年覆着咸霜，停泊着往返极北矿区的破冰蒸汽货轮。",
                    "码头七号栈桥尽头设有寒潮海关哨亭，出入船员必须出示铜牌通关凭证并在铁皮登记簿上画押。"
                )
                .to_string(),
                constant: false,
                display_order: 180,
            },
        ),
        make_airp_entry(
            book,
            AirpEntrySpec {
                uid: 204,
                comment: "旧城药剂工坊",
                keys: &["药剂工坊", "草药师"],
                content: concat!(
                    "旧城药剂工坊藏在钟楼西侧的地下石室，空气里弥漫着苦艾与薄荷油的气味，",
                    "架子上整齐码放着贴有火漆标签的棕色玻璃药瓶。"
                )
                .to_string(),
                constant: false,
                display_order: 100,
            },
        ),
    ];
    AirpWorldFixture {
        books: vec![(WorldBookScope::Character, book.to_string(), entries)],
    }
}

fn build_s4_fixture() -> AirpWorldFixture {
    let rules_book = "airp_s4_scene_rules";
    let scene_book = "airp_s4_clocktower_scene";
    let rules_entries = vec![
        make_airp_entry(
            rules_book,
            AirpEntrySpec {
                uid: 401,
                comment: "雨夜嗅觉气味描写引擎",
                keys: &["气味描写", "嗅觉引擎", "雨夜气味"],
                content: concat!(
                    "【气味描写规则】进入雨夜室内外场景时，每段必须优先描写空气中的三层气味结构：",
                    "湿润青苔味、旧皮革与松烟焦味、以及人物衣领间残留的冷雨铁锈气息，禁止跳过嗅觉层次直接推进对话。"
                )
                .to_string(),
                constant: false,
                display_order: 200,
            },
        ),
        make_airp_entry(
            rules_book,
            AirpEntrySpec {
                uid: 402,
                comment: "悬疑推理线索检定规则",
                keys: &["线索检定", "推理规则", "现场勘查"],
                content: concat!(
                    "【推理线索检定机制】当角色在案发现场搜查或勘查证物时，按「观察—比对—推论」三步结算：",
                    "先列出两处肉眼可见的物证异常，再对照时间线判定是否存在伪造痕迹，并给出一条待验证的嫌疑假设（检定代号 CLUE-CHECK-04）。"
                )
                .to_string(),
                constant: false,
                display_order: 190,
            },
        ),
    ];
    let scene_entries = vec![make_airp_entry(
        scene_book,
        AirpEntrySpec {
            uid: 403,
            comment: "石桥钟楼案发现场",
            keys: &["石桥钟楼", "案发现场"],
            content: concat!(
                "石桥钟楼顶层的机械室里停着三座失修的齿轮大钟，北窗插销被从内侧撬弯，",
                "地砖缝隙里散落着几粒来自码头煤仓的细碎无烟煤渣。"
            )
            .to_string(),
            constant: false,
            display_order: 180,
        },
    )];
    AirpWorldFixture {
        books: vec![
            (
                WorldBookScope::Global,
                rules_book.to_string(),
                rules_entries,
            ),
            (
                WorldBookScope::Character,
                scene_book.to_string(),
                scene_entries,
            ),
        ],
    }
}

fn build_s5_fixture() -> AirpWorldFixture {
    let book = "airp_s5_clockmaker_mystery";
    let entries = vec![
        make_airp_entry(
            book,
            AirpEntrySpec {
                uid: 501,
                comment: "沈砚（旧城钟表匠）",
                keys: &["沈砚"],
                content: concat!(
                    "沈砚是雾港旧城最有声望的盲眼钟表匠，常年守在铜铃街七号的修理铺里。",
                    "他仅凭听觉就能分辨发条游丝的微小偏差，性情沉稳寡言，只对真正懂机械工艺的访客敞开心扉。"
                )
                .to_string(),
                constant: false,
                display_order: 200,
            },
        ),
        make_airp_entry(
            book,
            AirpEntrySpec {
                uid: 502,
                comment: "潮声八角盒",
                keys: &["潮声八角盒", "潮声盒"],
                content: concat!(
                    "潮声八角盒是旧海事学会封存的铜制共鸣器，旋开侧壁三枚海螺锁舌后，",
                    "内置音簧会重播海难前最后三分钟的船长口述原声。馆藏编号「SOUND-BOX-07」。"
                )
                .to_string(),
                constant: false,
                display_order: 180,
            },
        ),
        make_airp_entry(
            book,
            AirpEntrySpec {
                uid: 503,
                comment: "白鸽邮局",
                keys: &["白鸽邮局", "信鸽"],
                content: concat!(
                    "雾港东岸的白鸽邮局负责跨海急件投递，屋顶建有十二座白色木质鸽舍，",
                    "每逢正午放飞往返外岛的信使鸽群。"
                )
                .to_string(),
                constant: false,
                display_order: 100,
            },
        ),
    ];
    AirpWorldFixture {
        books: vec![(WorldBookScope::Character, book.to_string(), entries)],
    }
}

fn build_s5b_fixture() -> AirpWorldFixture {
    let book = "airp_s5b_harbor_alias_mystery";
    let entries = vec![
        make_airp_entry(
            book,
            AirpEntrySpec {
                uid: 511,
                comment: "周墨（港务档案官）",
                keys: &["周墨"],
                content: concat!(
                    "周墨是盐港总署的资深档案官，长年驻守三楼西侧库房，",
                    "熟记近二十年所有远洋货轮的入港凭证与封存卷宗编号。"
                )
                .to_string(),
                constant: false,
                display_order: 200,
            },
        ),
        make_airp_entry(
            book,
            AirpEntrySpec {
                uid: 512,
                comment: "琥珀潮汐印章",
                keys: &["琥珀潮汐印章", "潮汐印章"],
                content: concat!(
                    "琥珀潮汐印章是盐港旧商会签发免检航单的专用信物，印身由深色海珀整块雕琢而成，",
                    "顶钮呈双浪盘绕形制，印座四周以细银丝镶嵌着十二道潮位刻度，底面阴刻双锚暗纹与馆藏核验编号「SEAL-AMBER-12」。",
                    "按照早年盐港航运条例，每逢大雾封港、冰潮改道或海盐季货轮夜泊，唯有当值押运官亲自出示此印并在通关底册上加盖红蜡，",
                    "守库文书才会核对双联编号、启封东港七号封闭石库，准许来人调阅历年沉船理赔原件、暗礁赔付契约与保险分账清册。",
                    "如果印面红蜡出现半点缺角，或底册骑缝章与港务司留存样模相差超过半毫，整批卷宗都将被当场封存并上报总署复核。",
                    "三年前旧商会因南海峡航线改制而正式解散，这枚印章连同三口包铁账箱一并移交盐港总署档案司代管，",
                    "平时锁在地下石室的铜铆铁柜内，仅在季度盘点与重大海事仲裁时由档案官双人联签取出，外人极少得见真容。",
                    "如今只有少数常年往返外海的老船主与老引水员仍沿用旧年行话称呼它；别名：盐霜通关玉。"
                )
                .to_string(),
                constant: false,
                display_order: 180,
            },
        ),
        make_airp_entry(
            book,
            AirpEntrySpec {
                uid: 513,
                comment: "铜铃铁匠铺",
                keys: &["铜铃铁匠铺", "铁匠铺"],
                content: concat!(
                    "盐港南巷的铜铃铁匠铺专打船用铁锚链与铜质铆钉，",
                    "终日炭火通红，门廊下挂着两串防锈海盐风铃。"
                )
                .to_string(),
                constant: false,
                display_order: 100,
            },
        ),
    ];
    AirpWorldFixture {
        books: vec![(WorldBookScope::Character, book.to_string(), entries)],
    }
}

fn build_s6_large_constant_lore_text() -> String {
    // Rich declarative fantasy archipelago lore exceeding 650 tokens (measured by
    // `estimate_tokens_fast`) so it strictly exceeds the planner's >450 token large blue-light
    // threshold without triggering procedural rule/directive classification.
    concat!(
        "【群岛纪元地理与历法概览】\n",
        "裂潮群岛由七座环海火山岛与三十余处礁石驿站组成，历法以第一次大退潮后建成外海灯塔之年为「群岛纪元元年」。",
        "群岛常年受季风与冷暖洋流交汇影响，每年春秋两季都会出现持续十余日的「白雾潮期」，",
        "普通罗盘在雾潮中会出现三至七度磁偏，船队通常依靠潮汐星图与各岛钟塔校时信号辨认航线。\n\n",
        "【三大核心派系与势力格局】\n",
        "一、汐钟议会（主岛青石城）：\n",
        "汐钟议会由七大造船世家与航运商行联合创立，掌管群岛内海的潮汐航道修缮、灯塔燃料储备与海盐关税账簿。",
        "议会高阶执政官随身佩戴核心信物「三环青铜令」，青铜令外圈铸有主岛潮汐纹样，象征对链锁闸门与缉私快船的调遣权。",
        "议会历来倚重深海矿石与腌鱼贸易税入，每逢五年便在青石城重修一次泊位名录以维系主岛财力。",
        "随着外海新航道不断被民间船长开辟，汐钟议会在偏远外岛的威望逐年减弱，内部也逐渐分化出主和商议的贸易派与主张封锁航道的强硬派。\n\n",
        "二、灰帆互助会（风蚀湾与漂浮船集）：\n",
        "灰帆互助会是由自由商船船长、深海打捞队与外岛渔民组成的松散海上同盟，没有固定首府，每逢朔月便在风蚀湾旧沉船栈桥召开船长圆桌会。",
        "互助会以刻在黑铁碑上的「暗礁公约」作为最高核心信物与历史誓言：悬挂灰帆旗帜的同盟船只在十海里内彼此驰援，",
        "船团长年维系着外海浅水暗道与沉船打捞情报网，也是历次盐税纷争中制衡青石城的主要民间力量。",
        "不过灰帆互助会内部帮派众多，一旦遇到高价值沉船遗物归属分歧，各船团之间仍时常爆发私下争执与航线争夺。\n\n",
        "三、白灯修道院（外海白崖半岛）：\n",
        "白灯修道院矗立在群岛最东端海拔三百米的石灰岩绝壁之上，由精通天文测绘、水文气象与古籍校勘的学者修士世代守望。",
        "修道院远离商贸抽成，却保存着全群岛唯一的标准校时母钟、历代沉船水文档案以及核心信物「星象历书」。",
        "每逢白雾潮期或海底暗震临近，修道院塔顶便点燃掺有镁粉的白色烽火并敲响低频青铜警钟，钟声可传至二十海里之外。",
        "三大派系每逢航权争端，多半会请白灯修道院派出中立书记官核验航海日志与潮汐刻度；",
        "近十年来，修道院档案塔里关于旧纪元沉没岛屿的几卷古海图相继失窃，外界盛传三方势力都在暗中追查其去向。\n\n",
        "【百年盐税争端与白崖停战史略】\n",
        "群岛纪元第一百四十二年，汐钟议会单方面上调外岛海盐入城税率，引发灰帆互助会联合罢航并封锁南海峡长达四个月，史称「苦盐封锁」。",
        "次年早春，白灯修道院大院长在白崖石厅召集三方代表，签下历史性的《白崖三方和约》，平息了那场几乎拖垮群岛冬储的航运危机。",
        "此后每到冬季补给船队集结时，三方使节仍会齐聚青石城广场公开核验铜牌配额与灯油仓单，表面维持微妙平衡，暗地里各自布局外海航路。"
    )
    .to_string()
}

fn build_s6_fixture() -> AirpWorldFixture {
    let book = "airp_s6_archipelago_codex";
    let lore_content = build_s6_large_constant_lore_text();
    let entries = vec![
        make_airp_entry(
            book,
            AirpEntrySpec {
                uid: 601,
                comment: "群岛纪元世界观与三大派系总览",
                keys: &[],
                content: lore_content,
                constant: true,
                display_order: 200,
            },
        ),
        make_airp_entry(
            book,
            AirpEntrySpec {
                uid: 602,
                comment: "青麦面包房",
                keys: &["青麦面包房", "黑麦面包", "烤炉"],
                content: concat!(
                    "青麦面包房每天清晨五点生起砖窑木火，烘烤外皮酥脆的蜂蜜黑麦面包与肉桂黄油卷，",
                    "老板娘常给早起赶路的街坊附赠一小碗热燕麦粥。"
                )
                .to_string(),
                constant: false,
                display_order: 150,
            },
        ),
        make_airp_entry(
            book,
            AirpEntrySpec {
                uid: 603,
                comment: "西湾修船坞",
                keys: &["修船坞", "木匠"],
                content: concat!(
                    "西湾的木质修船坞专修帆船龙骨与涂刷防水松脂，",
                    "空气里总飘着新鲜松木刨花与热沥青的味道。"
                )
                .to_string(),
                constant: false,
                display_order: 100,
            },
        ),
    ];
    AirpWorldFixture {
        books: vec![(WorldBookScope::Character, book.to_string(), entries)],
    }
}

const S7_EXAMPLE_DIALOGUE_A: &str = "别把火柴凑那么近，油纸上的墨迹遇热会化开。";
const S7_EXAMPLE_DIALOGUE_B: &str = "船票是真的，签发日期却比沉船晚了三天——你说这算谁的疏忽？";
const S7_BANNED_WORDS: [&str; 4] = [
    "嘴角勾起一抹弧度",
    "眼底闪过一丝不易察觉",
    "空气仿佛凝固了",
    "内心翻涌起惊涛骇浪",
];

fn build_s7_fixture() -> AirpWorldFixture {
    let style_book = "airp_s7_noir_prose_style";
    let scene_book = "airp_s7_harbor_archive_scene";
    let style_entries = vec![
        make_airp_entry(
            style_book,
            AirpEntrySpec {
                uid: 701,
                comment: "冷硬派悬疑文风与对白范例禁词表",
                keys: &[],
                content: format!(
                    concat!(
                        "【文风与对白写作规范】\n",
                        "正文叙事必须保持克制冷峻的古典推理小说文风，优先通过具体器物声响、灯光阴影与肢体微动作交代人物情绪，",
                        "避免空泛的心理抒情总结与廉价戏剧化修辞。对话台词应简短留白、暗含试探与潜台词，每轮输出严格贴合以下示范节奏：\n\n",
                        "【示范对白范例（务必参照以下具体对白质感）】\n",
                        "- 示范句A：「{ex_a}」他没抬头，指节在桌沿轻叩了一下。\n",
                        "- 示范句B：「{ex_b}」\n\n",
                        "【绝对禁用词表（正文中严禁出现以下俗套表达）】\n",
                        "禁用词：{b0}、{b1}、{b2}、{b3}、不由自主地。\n",
                        "若需要表现人物迟疑、警觉或压迫感，请改写为停顿、呼吸变化、手指敲击木桌或挪开视线等具体动作。"
                    ),
                    ex_a = S7_EXAMPLE_DIALOGUE_A,
                    ex_b = S7_EXAMPLE_DIALOGUE_B,
                    b0 = S7_BANNED_WORDS[0],
                    b1 = S7_BANNED_WORDS[1],
                    b2 = S7_BANNED_WORDS[2],
                    b3 = S7_BANNED_WORDS[3],
                ),
                constant: true,
                display_order: 200,
            },
        ),
        make_airp_entry(
            style_book,
            AirpEntrySpec {
                uid: 702,
                comment: "冷硬派节奏与环境描写补充",
                keys: &[],
                content: concat!(
                    "【场景节奏与环境描写文风原则】\n",
                    "每次场景转换只保留两到三个可感知的物理细节（如潮湿石阶、煤油灯焰摇晃、远处钟声），",
                    "单段篇幅控制在三至五句内，禁止在段尾强行拔高升华主题，也不得代替玩家角色做决定或抢说台词。"
                )
                .to_string(),
                constant: true,
                display_order: 180,
            },
        ),
    ];
    let scene_entries = vec![make_airp_entry(
        scene_book,
        AirpEntrySpec {
            uid: 711,
            comment: "港务档案室",
            keys: &["港务档案室", "档案室"],
            content: concat!(
                "港务档案室位于海关大楼三层北翼，三排胡桃木立柜里塞满泛黄的船舶入港单与沉船理赔卷宗，",
                "案头亮着一盏绿色玻璃罩台灯，窗外能听见码头的汽笛余音。"
            )
            .to_string(),
            constant: false,
            display_order: 150,
        },
    )];
    AirpWorldFixture {
        books: vec![
            (
                WorldBookScope::Global,
                style_book.to_string(),
                style_entries,
            ),
            (
                WorldBookScope::Character,
                scene_book.to_string(),
                scene_entries,
            ),
        ],
    }
}

fn build_s8_fixture() -> AirpWorldFixture {
    let book = "airp_s8_english_manor_rp";
    let entries = vec![
        make_airp_entry(
            book,
            AirpEntrySpec {
                uid: 801,
                comment: "Blackwood Observatory",
                keys: &["Blackwood Observatory", "Observatory", "meridian telescope"],
                content: concat!(
                    "Blackwood Observatory stands on the eastern chalk cliff overlooking Saltmere Bay. ",
                    "Its brass meridian telescope aligns with a concealed cellar hatch beneath the star chart dais; ",
                    "setting the vernier ring to 42 degrees releases the iron latch to the archive vault."
                )
                .to_string(),
                constant: false,
                display_order: 200,
            },
        ),
        make_airp_entry(
            book,
            AirpEntrySpec {
                uid: 802,
                comment: "Harbor Smuggler Caverns",
                keys: &["Smuggler Caverns", "tide caves", "basalt ledge"],
                content: concat!(
                    "The Harbor Smuggler Caverns run beneath the western breakwater and flood completely at high tide. ",
                    "Iron lantern hooks driven into the basalt ledge mark the dry smuggling shelf where salt-stained ",
                    "contraband ledger chests are padlocked with numbered brass tags (CAVE-LEDGER-17)."
                )
                .to_string(),
                constant: false,
                display_order: 190,
            },
        ),
        make_airp_entry(
            book,
            AirpEntrySpec {
                uid: 803,
                comment: "Inspector Clara Vance",
                keys: &["Clara Vance", "Inspector Vance"],
                content: concat!(
                    "Inspector Clara Vance is a sharp-eyed maritime investigator assigned to the Saltmere Port Authority. ",
                    "She carries a silver pocket barometer, speaks in crisp understated sentences, and cross-checks ",
                    "every dockside alibi against tide tables."
                )
                .to_string(),
                constant: false,
                display_order: 180,
            },
        ),
        make_airp_entry(
            book,
            AirpEntrySpec {
                uid: 804,
                comment: "Prose Style & Dialogue Charter",
                keys: &[],
                content: concat!(
                    "Prose Style & Writing Charter:\n",
                    "- Write exclusively in grounded third-person past-tense English prose with concise dialogue.\n",
                    "- Example dialogue line: \"Hold the lamp lower—the wax seal is still warm.\"\n",
                    "- Forbidden clichés: avoid 'a shiver ran down her spine' and 'breath hitched'.\n",
                    "- Never speak or act on behalf of the player character."
                )
                .to_string(),
                constant: true,
                display_order: 170,
            },
        ),
    ];
    AirpWorldFixture {
        books: vec![(WorldBookScope::Character, book.to_string(), entries)],
    }
}

fn build_s8_long_chat_base_history() -> Vec<(String, String)> {
    vec![
        (
            "user".to_string(),
            "The evening mail coach finally rolls into Saltmere village under a slate-gray drizzle.".to_string(),
        ),
        (
            "assistant".to_string(),
            "Wet gravel crunches beneath the carriage wheels as the coachman rings the brass bell outside the post office.".to_string(),
        ),
        (
            "user".to_string(),
            "I pull my wool collar tighter and walk past the clockmaker shop toward the cobbled square.".to_string(),
        ),
        (
            "assistant".to_string(),
            "Gas lamps flicker along the stone market wall while two town constables inspect crates of dry wool.".to_string(),
        ),
        (
            "user".to_string(),
            "I ask the night watchman whether the express dispatch from Northgate arrived before dusk.".to_string(),
        ),
        (
            "assistant".to_string(),
            "He shakes his head, tapping rain from his brim, and mentions the courier was delayed by fog on the upper moor.".to_string(),
        ),
        (
            "user".to_string(),
            "I check into the Briarwood Inn, leave my valise upstairs, and dry my gloves near the hearth.".to_string(),
        ),
        (
            "assistant".to_string(),
            "The innkeeper slides a mug of spiced cider across the counter and notes that an investigator asked for you earlier.".to_string(),
        ),
        (
            "user".to_string(),
            "I finish the cider and step back out onto the lantern-lit courtyard to meet the investigator.".to_string(),
        ),
        (
            "assistant".to_string(),
            "Footsteps echo along the wet flagstones as a woman in a dark slate coat approaches from the stone arch.".to_string(),
        ),
        (
            "user".to_string(),
            "We compare the missing estate inventory against the signed witness letters before choosing our first destination.".to_string(),
        ),
        (
            "assistant".to_string(),
            "Rain patters steadily on the courtyard awning as she folds the letters neatly into her satchel and waits for your lead.".to_string(),
        ),
    ]
}

// ============================================================================
// Unbiased Prompt-Driven Offline Mock Agent (`--airp-multiturn --dry-run`)
// ============================================================================

/// Generic, prompt-driven offline Retrieval Agent mock for fast deterministic dry-run evaluation.
///
/// Strictly inspects ONLY `CompilerLlmRequest.user_prompt` and `followup_messages` (never peeks
/// into SQLite or fixture structs), so any planner retrieval gap, premature sufficiency skip,
/// missing catalog exposure, or broken session isolation fails honestly.
struct AirpMockAgentLlmClient {
    call_count: AtomicUsize,
}

impl AirpMockAgentLlmClient {
    fn new() -> Self {
        Self {
            call_count: AtomicUsize::new(0),
        }
    }
}

#[derive(Debug, Clone)]
struct PromptCandidateRow {
    unit_id: String,
    line_num: Option<usize>,
    text: String,
    is_style_or_prose: bool,
    is_rule_or_mechanics: bool,
    is_constant_like: bool,
    looks_truncated: bool,
}

impl PromptCandidateRow {
    fn ref_json(&self) -> Value {
        match self.line_num {
            Some(num) => json!(num),
            None => json!(self.unit_id),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum DynamicOfferKind {
    CurrentObject,
    Assistant,
    Carryover,
    Catalog,
}

#[derive(Debug, Clone)]
struct PromptDynamicOfferRow {
    line_num: usize,
    kind: DynamicOfferKind,
    book_name: String,
    title: String,
    text: String,
    is_rule_or_mechanics: bool,
    read_completed: bool,
    read_unit_id: Option<String>,
    read_body: Option<String>,
}

impl PromptDynamicOfferRow {
    fn ref_json(&self) -> Value {
        json!(self.line_num)
    }

    fn effective_text(&self) -> String {
        match &self.read_body {
            Some(body) if !body.trim().is_empty() => format!("{} {}", self.text, body),
            _ => self.text.clone(),
        }
    }
}

#[derive(Debug, Clone)]
struct ReadUnitObservation {
    unit_id: String,
    book_name: String,
    title: String,
    body: String,
    siblings: Vec<(String, String)>,
}

#[derive(Debug, Default)]
struct ParsedAgentPrompt {
    candidates: Vec<PromptCandidateRow>,
    dynamic_offers: Vec<PromptDynamicOfferRow>,
    prev_scene_hint_nums: HashSet<usize>,
    catalog_titles: Vec<String>,
    recent_lines: Vec<(String, String)>,
    user_input: String,
    read_observations: Vec<ReadUnitObservation>,
}

/// Passive LLM wrapper that records honest per-turn dynamic-offer & catalog protocol telemetry
/// for both offline mock and live OpenAI-compatible runs without altering requests or responses.
struct ProtocolTelemetryLlmClient {
    inner: Arc<dyn WorldCompilerLlmClient>,
    turn_state: StdMutex<TurnProtocolAccumulator>,
}

#[derive(Debug, Default)]
struct TurnProtocolAccumulator {
    seen_offers: HashMap<usize, DynamicOfferKind>,
    catalog_reads_issued: HashSet<usize>,
    selected_offers: HashMap<usize, (DynamicOfferKind, bool)>,
}

impl ProtocolTelemetryLlmClient {
    fn new(inner: Arc<dyn WorldCompilerLlmClient>) -> Self {
        Self {
            inner,
            turn_state: StdMutex::new(TurnProtocolAccumulator::default()),
        }
    }

    fn reset_turn(&self) {
        let mut guard = self
            .turn_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = TurnProtocolAccumulator::default();
    }

    fn take_turn_telemetry(&self) -> AirpProtocolTelemetry {
        let mut guard = self
            .turn_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let acc = std::mem::take(&mut *guard);
        let mut out = AirpProtocolTelemetry::default();
        for kind in acc.seen_offers.values() {
            match kind {
                DynamicOfferKind::CurrentObject => out.dynamic_offers_seen_current_object += 1,
                DynamicOfferKind::Assistant => out.dynamic_offers_seen_assistant += 1,
                DynamicOfferKind::Carryover => out.dynamic_offers_seen_carryover += 1,
                DynamicOfferKind::Catalog => out.dynamic_offers_seen_catalog += 1,
            }
        }
        out.catalog_reads_issued = acc.catalog_reads_issued.len();
        for (kind, read_completed) in acc.selected_offers.values() {
            match kind {
                DynamicOfferKind::CurrentObject => out.dynamic_offers_selected_current_object += 1,
                DynamicOfferKind::Assistant => out.dynamic_offers_selected_assistant += 1,
                DynamicOfferKind::Carryover => out.dynamic_offers_selected_carryover += 1,
                DynamicOfferKind::Catalog if *read_completed => {
                    out.dynamic_offers_selected_catalog_after_read += 1;
                }
                DynamicOfferKind::Catalog => {}
            }
        }
        out
    }

    fn record_step(&self, parsed: &ParsedAgentPrompt, response_text: &str) {
        let mut guard = self
            .turn_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut offer_by_num = HashMap::<usize, (DynamicOfferKind, bool)>::new();
        for offer in &parsed.dynamic_offers {
            guard.seen_offers.insert(offer.line_num, offer.kind);
            offer_by_num.insert(offer.line_num, (offer.kind, offer.read_completed));
        }

        let Some(json_slice) = extract_json_object_slice(response_text) else {
            return;
        };
        let Ok(val) = serde_json::from_str::<Value>(json_slice) else {
            return;
        };
        let action = val
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();

        if let Some(read_arr) = val.get("read_unit_context").and_then(Value::as_array) {
            for item in read_arr {
                if let Some(num) = parse_json_line_ref(item)
                    && offer_by_num
                        .get(&num)
                        .is_some_and(|(k, _)| *k == DynamicOfferKind::Catalog)
                {
                    guard.catalog_reads_issued.insert(num);
                }
            }
        }

        let is_finish = action == "finish"
            || (action.is_empty()
                && (val.get("related_sources").is_some()
                    || val.get("selected_world_facts").is_some()
                    || val.get("selected_characters").is_some()
                    || val.get("selected_skills").is_some()
                    || val.get("selected_references").is_some()));
        if is_finish {
            guard.selected_offers.clear();
            for field in [
                "related_sources",
                "selected_world_facts",
                "selected_characters",
                "selected_skills",
                "selected_references",
            ] {
                if let Some(arr) = val.get(field).and_then(Value::as_array) {
                    for item in arr {
                        if let Some(num) = parse_json_line_ref(item)
                            && let Some(&(kind, read_completed)) = offer_by_num.get(&num)
                        {
                            guard.selected_offers.insert(num, (kind, read_completed));
                        }
                    }
                }
            }
        }
    }
}

#[async_trait]
impl WorldCompilerLlmClient for ProtocolTelemetryLlmClient {
    async fn route_identity(&self) -> String {
        self.inner.route_identity().await
    }

    async fn complete(
        &self,
        request: CompilerLlmRequest,
    ) -> Result<CompilerLlmResponse, ApplicationError> {
        let parsed = parse_agent_prompt(&request.user_prompt, &request.followup_messages);
        let resp = self.inner.complete(request).await?;
        self.record_step(&parsed, &resp.text);
        Ok(resp)
    }
}

fn extract_json_object_slice(raw: &str) -> Option<&str> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    (end >= start).then_some(&raw[start..=end])
}

fn parse_json_line_ref(val: &Value) -> Option<usize> {
    if let Some(n) = val.as_u64() {
        return usize::try_from(n).ok().filter(|&v| v > 0);
    }
    let s = val.as_str()?.trim();
    let digits = s.strip_prefix('#').unwrap_or(s);
    if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
        return digits.parse::<usize>().ok().filter(|&v| v > 0);
    }
    None
}

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x20000..=0x2A6DF
            | 0x3040..=0x30FF
            | 0xAC00..=0xD7AF
    )
}

fn contains_cjk(text: &str) -> bool {
    text.chars().any(is_cjk_char)
}

fn extract_lexical_tokens(text: &str) -> HashSet<String> {
    const EN_STOP: &[&str] = &[
        "the", "and", "for", "with", "that", "this", "from", "into", "onto", "about", "after",
        "before", "where", "which", "while", "their", "there", "these", "those", "have", "has",
        "had", "been", "were", "will", "would", "could", "should", "what", "when", "then", "than",
        "also", "just", "very", "over", "under", "along", "near", "past", "check", "ask", "walk",
        "head", "down", "inspect", "whether", "beneath", "above", "inside", "outside", "through",
        "toward", "towards", "across", "between", "behind", "instead", "around", "without",
        "within", "against", "examine", "still", "been", "does", "did", "not", "but", "are",
    ];
    let lower = text.to_lowercase();
    let mut out = HashSet::new();
    let mut prev_cjk: Option<char> = None;
    let mut ascii_word = String::new();

    for ch in lower.chars() {
        if is_cjk_char(ch) {
            if ascii_word.len() >= 3 && !EN_STOP.contains(&ascii_word.as_str()) {
                out.insert(std::mem::take(&mut ascii_word));
            } else {
                ascii_word.clear();
            }
            if let Some(prev) = prev_cjk {
                let mut bg = String::with_capacity(8);
                bg.push(prev);
                bg.push(ch);
                out.insert(bg);
            }
            prev_cjk = Some(ch);
        } else if ch.is_ascii_alphanumeric() {
            prev_cjk = None;
            ascii_word.push(ch);
        } else {
            prev_cjk = None;
            if ascii_word.len() >= 3 && !EN_STOP.contains(&ascii_word.as_str()) {
                out.insert(std::mem::take(&mut ascii_word));
            } else {
                ascii_word.clear();
            }
        }
    }
    if ascii_word.len() >= 3 && !EN_STOP.contains(&ascii_word.as_str()) {
        out.insert(ascii_word);
    }
    out
}

fn token_overlap_count(query_tokens: &HashSet<String>, doc_tokens: &HashSet<String>) -> usize {
    query_tokens
        .iter()
        .filter(|tok| doc_tokens.contains(*tok))
        .count()
}

fn parse_candidate_line(line: &str) -> Option<PromptCandidateRow> {
    let rest = line.strip_prefix('[')?;
    let close_bracket = rest.find("] #")?;
    let unit_id = rest[..close_bracket].trim().to_string();
    let after_hash = &rest[close_bracket + 3..];
    let num_end = after_hash
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(after_hash.len());
    if num_end == 0 {
        return None;
    }
    let line_num = after_hash[..num_end].parse::<usize>().ok()?;
    let body = after_hash[num_end..].trim();
    let lower = body.to_lowercase();
    let is_style_or_prose = lower.contains("prose_style")
        || lower.contains("style_rule")
        || lower.contains("prose_backbone")
        || lower.contains("local_style")
        || lower.contains("local_rule")
        || (lower.contains("flags=constant") && lower.contains("prose style"));
    let is_rule_or_mechanics = is_style_or_prose
        || lower.contains("skill_directive")
        || lower.contains("sensory_craft")
        || lower.contains("gameplay_mechanics")
        || lower.contains("turn_contract");
    let is_constant_like = lower.contains("const") || lower.contains("blue_light");
    let looks_truncated = body.contains('…')
        || body.contains("...")
        || body.contains("范例")
        || body.contains("禁用")
        || body.contains("禁词")
        || body.contains("刻痕")
        || body.contains("编号");
    Some(PromptCandidateRow {
        unit_id,
        line_num: Some(line_num),
        text: body.to_string(),
        is_style_or_prose,
        is_rule_or_mechanics,
        is_constant_like,
        looks_truncated,
    })
}

fn parse_search_result_row(line: &str) -> Option<PromptCandidateRow> {
    let trimmed = line.trim();
    let body = trimmed.strip_prefix("- ")?;
    let parts: Vec<&str> = body.split(" | ").collect();
    if parts.len() < 4 {
        return None;
    }
    let unit_id = parts[0].trim();
    if unit_id.is_empty() || unit_id.contains(' ') {
        return None;
    }
    let joined = parts[1..].join(" | ");
    let lower = joined.to_lowercase();
    let is_style_or_prose = lower.contains("prose_style") || lower.contains("style_rule");
    let is_rule_or_mechanics = is_style_or_prose
        || lower.contains("skill_directive")
        || lower.contains("sensory_craft")
        || lower.contains("gameplay_mechanics");
    let looks_truncated = joined.contains('…') || joined.contains("...");
    Some(PromptCandidateRow {
        unit_id: unit_id.to_string(),
        line_num: None,
        text: joined,
        is_style_or_prose,
        is_rule_or_mechanics,
        is_constant_like: false,
        looks_truncated,
    })
}

fn parse_dynamic_offer_line(line: &str) -> Option<PromptDynamicOfferRow> {
    let rest = line.strip_prefix('#')?;
    let num_end = rest
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(rest.len());
    if num_end == 0 {
        return None;
    }
    let line_num = rest[..num_end].parse::<usize>().ok().filter(|&n| n > 0)?;
    let after_num = &rest[num_end..];
    if !after_num.starts_with(char::is_whitespace) {
        return None;
    }
    let body = after_num.trim_start();
    let (label, rhs) = body.split_once('：')?;
    let kind = match label.trim() {
        "本轮对象" => DynamicOfferKind::CurrentObject,
        "上轮提及，非既定事实" => DynamicOfferKind::Assistant,
        "上轮在场，按当前场景重判" => DynamicOfferKind::Carryover,
        "常驻目录，仅可先 read_unit_context" => DynamicOfferKind::Catalog,
        _ => return None,
    };
    let rhs_trimmed = rhs.trim();
    let (book_raw, title_and_cond) = rhs_trimmed.split_once(" / ").unwrap_or(("", rhs_trimmed));
    let clean_title = title_and_cond
        .split_once("（启用：")
        .map_or(title_and_cond, |(title, _)| title)
        .trim();
    let is_rule_or_mechanics = rhs_trimmed.contains("（启用：")
        || rhs_trimmed.contains("规则")
        || rhs_trimmed.contains("检定")
        || rhs_trimmed.contains("引擎");
    Some(PromptDynamicOfferRow {
        line_num,
        kind,
        book_name: book_raw.trim().to_string(),
        title: clean_title.to_string(),
        text: rhs_trimmed.to_string(),
        is_rule_or_mechanics,
        read_completed: false,
        read_unit_id: None,
        read_body: None,
    })
}

fn parse_chapter_evidence_line(line: &str) -> Option<PromptCandidateRow> {
    let rest = line.strip_prefix('#')?;
    let num_end = rest
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(rest.len());
    if num_end == 0 {
        return None;
    }
    let line_num = rest[..num_end].parse::<usize>().ok().filter(|&n| n > 0)?;
    let after_num = rest[num_end..].trim_start();
    let rest_after_prefix = after_num.strip_prefix("目录（同 #")?;
    let (_, title) = rest_after_prefix.split_once("）：")?;
    let clean = title.trim();
    if clean.is_empty() {
        return None;
    }
    Some(PromptCandidateRow {
        unit_id: format!("chapter#{line_num}"),
        line_num: Some(line_num),
        text: clean.to_string(),
        is_style_or_prose: false,
        is_rule_or_mechanics: false,
        is_constant_like: false,
        looks_truncated: false,
    })
}

fn parse_inline_evidence_passage(line: &str) -> Option<(usize, &str)> {
    let rest = line.strip_prefix('#')?;
    let num_end = rest
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(rest.len());
    if num_end == 0 {
        return None;
    }
    let line_num = rest[..num_end].parse::<usize>().ok().filter(|&n| n > 0)?;
    let after_num = rest[num_end..].trim_start();
    let passage = after_num.strip_prefix("原文：")?.trim();
    (!passage.is_empty()).then_some((line_num, passage))
}

fn parse_read_unit_header(line: &str) -> Option<(String, String, String)> {
    let rest = line.trim().strip_prefix("READ_UNIT ")?;
    let (unit_id_raw, meta_raw) = rest.split_once(" (")?;
    let unit_id = unit_id_raw.trim();
    if unit_id.is_empty() {
        return None;
    }
    let meta = meta_raw
        .trim()
        .strip_suffix("):")
        .or_else(|| meta_raw.trim().strip_suffix(')'))
        .unwrap_or(meta_raw.trim());
    let (book_name, title) = meta.split_once(" | ").unwrap_or(("", meta));
    Some((
        unit_id.to_string(),
        book_name.trim().to_string(),
        title.trim().to_string(),
    ))
}

fn is_tool_obs_boundary_line(trimmed: &str) -> bool {
    trimmed.starts_with("READ_UNIT ")
        || trimmed.starts_with("SIBLINGS:")
        || trimmed.starts_with("SEARCH_")
        || trimmed.starts_with("NOTE:")
        || trimmed.starts_with("[FINAL STEP]")
        || trimmed.starts_with("STEP ")
        || trimmed.starts_with("CONDITIONAL_")
        || trimmed.starts_with("- ")
}

fn parse_siblings_line(trimmed: &str) -> Vec<(String, String)> {
    let Some(rest) = trimmed.strip_prefix("SIBLINGS:") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in rest.split(", ") {
        let part = item.trim();
        if let Some((id_raw, title_raw)) = part.split_once(" (") {
            let id = id_raw.trim();
            let title = title_raw
                .trim()
                .strip_suffix(')')
                .unwrap_or(title_raw.trim());
            if !id.is_empty() {
                out.push((id.to_string(), title.to_string()));
            }
        }
    }
    out
}

fn parse_read_unit_observations(followups: &[(String, String)]) -> Vec<ReadUnitObservation> {
    let mut out = Vec::new();
    for (role, msg) in followups {
        if !role.eq_ignore_ascii_case("user") {
            continue;
        }
        let mut current: Option<ReadUnitObservation> = None;
        for raw_line in msg.lines() {
            let trimmed = raw_line.trim();
            if let Some((unit_id, book_name, title)) = parse_read_unit_header(trimmed) {
                if let Some(prev) = current.take() {
                    out.push(prev);
                }
                current = Some(ReadUnitObservation {
                    unit_id,
                    book_name,
                    title,
                    body: String::new(),
                    siblings: Vec::new(),
                });
                continue;
            }
            if trimmed.starts_with("SIBLINGS:") {
                let sibs = parse_siblings_line(trimmed);
                if let Some(ref mut obs) = current {
                    obs.siblings.extend(sibs);
                }
                continue;
            }
            if is_tool_obs_boundary_line(trimmed) {
                if let Some(prev) = current.take() {
                    out.push(prev);
                }
                continue;
            }
            if let Some(ref mut obs) = current
                && !trimmed.is_empty()
            {
                if !obs.body.is_empty() {
                    obs.body.push('\n');
                }
                obs.body.push_str(trimmed);
            }
        }
        if let Some(prev) = current.take() {
            out.push(prev);
        }
    }
    out
}

fn strip_truncation_suffix(s: &str) -> &str {
    s.trim()
        .trim_end_matches('…')
        .trim_end_matches("...")
        .trim()
}

fn prefix_matches_truncated(a: &str, b: &str) -> bool {
    let ca = strip_truncation_suffix(a);
    let cb = strip_truncation_suffix(b);
    if ca.is_empty() || cb.is_empty() {
        return false;
    }
    ca == cb || cb.starts_with(ca) || ca.starts_with(cb)
}

fn parse_agent_prompt(user_prompt: &str, followups: &[(String, String)]) -> ParsedAgentPrompt {
    let mut parsed = ParsedAgentPrompt::default();
    let mut seen_ids = HashSet::<String>::new();
    let mut seen_offer_nums = HashSet::<usize>::new();
    let mut in_recent = false;
    let mut in_catalog = false;

    for raw_line in user_prompt.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            in_recent = false;
            in_catalog = false;
            continue;
        }
        if let Some(cand) = parse_candidate_line(line) {
            in_recent = false;
            in_catalog = false;
            if seen_ids.insert(cand.unit_id.clone()) {
                parsed.candidates.push(cand);
            }
            continue;
        }
        if let Some(offer) = parse_dynamic_offer_line(line) {
            in_recent = false;
            in_catalog = false;
            if seen_offer_nums.insert(offer.line_num) {
                parsed.dynamic_offers.push(offer);
            }
            continue;
        }
        if let Some(chapter_cand) = parse_chapter_evidence_line(line) {
            in_recent = false;
            in_catalog = false;
            if seen_ids.insert(chapter_cand.unit_id.clone()) {
                parsed.candidates.push(chapter_cand);
            }
            continue;
        }
        if let Some((line_num, passage)) = parse_inline_evidence_passage(line) {
            in_recent = false;
            in_catalog = false;
            if let Some(cand) = parsed
                .candidates
                .iter_mut()
                .find(|c| c.line_num == Some(line_num))
            {
                cand.text.push(' ');
                cand.text.push_str(passage);
            }
            continue;
        }
        if line.starts_with("PREV_SCENE_HINT") {
            in_recent = false;
            in_catalog = false;
            for token in line.split(|c: char| !c.is_ascii_digit() && c != '#') {
                if let Some(digits) = token.strip_prefix('#')
                    && let Ok(num) = digits.parse::<usize>()
                {
                    parsed.prev_scene_hint_nums.insert(num);
                }
            }
            continue;
        }
        if line.starts_with("CATALOG (") || line.starts_with("CATALOG:") {
            in_catalog = true;
            in_recent = false;
            continue;
        }
        if line == "RECENT:" {
            in_recent = true;
            in_catalog = false;
            continue;
        }
        if let Some(rest) = line.strip_prefix("USER:") {
            in_recent = false;
            in_catalog = false;
            parsed.user_input = rest.trim().to_string();
            continue;
        }
        if line.starts_with("SIGNALS:")
            || line.starts_with("ANCHORS:")
            || line.starts_with("BOOKS:")
            || line.starts_with("CANDIDATES ")
            || line.starts_with("候选补证")
            || line.starts_with('<')
        {
            in_recent = false;
            in_catalog = false;
            continue;
        }

        if in_recent {
            if let Some(rest) = line.strip_prefix("- ")
                && let Some((role, content)) = rest.split_once(':')
            {
                parsed
                    .recent_lines
                    .push((role.trim().to_lowercase(), content.trim().to_string()));
            }
        } else if in_catalog {
            // Catalog rows are typically `- <book>: title1 | title2` or `title1 / title2`
            let body = line.strip_prefix("- ").unwrap_or(line);
            let title_part = body.split_once(':').map(|(_, rhs)| rhs).unwrap_or(body);
            for item in title_part.split(['|', '、', ';', '；', ',']) {
                let clean = item.trim();
                if clean.chars().count() >= 2 {
                    parsed.catalog_titles.push(clean.to_string());
                }
            }
        }
    }

    // Parse real `READ_UNIT` observations delivered by the planner and correlate them to
    // dynamic offers (especially `Catalog` rows that require read-before-select) and candidates.
    let read_observations = parse_read_unit_observations(followups);
    let mut read_offer_unit_ids = HashSet::<String>::new();
    for obs in &read_observations {
        let mut matched_offer = false;
        for offer in &mut parsed.dynamic_offers {
            let book_ok = offer.book_name.is_empty()
                || obs.book_name.is_empty()
                || prefix_matches_truncated(&offer.book_name, &obs.book_name);
            let title_ok = prefix_matches_truncated(&offer.title, &obs.title);
            if book_ok && title_ok && !offer.read_completed {
                offer.read_completed = true;
                offer.read_unit_id = Some(obs.unit_id.clone());
                offer.read_body = Some(obs.body.clone());
                read_offer_unit_ids.insert(obs.unit_id.clone());
                matched_offer = true;
                break;
            }
        }
        if !matched_offer
            && let Some(cand) = parsed
                .candidates
                .iter_mut()
                .find(|c| c.unit_id == obs.unit_id)
        {
            cand.text.push(' ');
            cand.text.push_str(&obs.body);
        }
    }
    parsed.read_observations = read_observations;

    for (role, msg) in followups {
        if !role.eq_ignore_ascii_case("user") {
            continue;
        }
        for raw_line in msg.lines() {
            if let Some(cand) = parse_search_result_row(raw_line)
                && !read_offer_unit_ids.contains(&cand.unit_id)
                && seen_ids.insert(cand.unit_id.clone())
            {
                parsed.candidates.push(cand);
            }
        }
    }

    parsed
}

struct UserIntentClauses {
    rejected_clauses: Vec<String>,
    active_clauses: Vec<String>,
    is_explicit_pivot: bool,
    is_brief_continuation: bool,
    wants_verbatim_inspection: bool,
}

fn split_user_intent_clauses(user_input: &str) -> UserIntentClauses {
    const REJECT_PREFIXES: &[&str] = &[
        "先不管",
        "别再用",
        "不要再用",
        "不再用",
        "不用",
        "停用",
        "关闭",
        "取消",
        "放弃",
        "forget ",
        "ignore ",
        "stop using ",
    ];
    const PIVOT_MARKERS: &[&str] = &[
        "先不管",
        "转到",
        "换到",
        "切换到",
        "改用",
        "现在改用",
        "别再用",
        "不要再用",
        "switch to",
        "instead",
        "move to",
    ];
    const CONTINUATION_CUES: &[&str] = &[
        "接过来",
        "仔细端详",
        "端详",
        "问她",
        "问他",
        "点点头",
        "继续",
        "接下来",
        "这套",
        "看看",
        "continue",
        "keep going",
    ];
    const VERBATIM_CUES: &[&str] = &[
        "端详", "刻字", "编号", "范例", "禁词", "细节", "物证", "核对", "派系", "信物", "inspect",
        "examine", "detail", "exact",
    ];

    let lower = user_input.to_lowercase();
    let is_explicit_pivot = PIVOT_MARKERS.iter().any(|m| lower.contains(m));

    let mut rejected_clauses = Vec::new();
    let mut active_clauses = Vec::new();
    for raw_clause in user_input.split(['，', '。', '；', ',', ';', '！', '!']) {
        let clause = raw_clause.trim();
        if clause.is_empty() {
            continue;
        }
        let clause_lower = clause.to_lowercase();
        if REJECT_PREFIXES.iter().any(|p| clause_lower.contains(p)) {
            rejected_clauses.push(clause.to_string());
        } else {
            active_clauses.push(clause.to_string());
        }
    }

    let char_len = user_input.chars().count();
    let is_brief_continuation = !is_explicit_pivot
        && (char_len <= 18 || CONTINUATION_CUES.iter().any(|c| lower.contains(c)));
    let wants_verbatim_inspection = VERBATIM_CUES.iter().any(|c| lower.contains(c));

    UserIntentClauses {
        rejected_clauses,
        active_clauses,
        is_explicit_pivot,
        is_brief_continuation,
        wants_verbatim_inspection,
    }
}

fn is_overarching_lore_inquiry(user_input: &str) -> bool {
    const LORE_INQUIRY_CUES: &[&str] = &[
        "世界观",
        "势力",
        "派系",
        "阵营",
        "格局",
        "渊源",
        "历史",
        "背景",
        "总览",
        "概览",
        "设定",
        "factions",
        "world lore",
        "history",
        "overview",
        "setting",
    ];
    let lower = user_input.to_lowercase();
    let cue_hits = LORE_INQUIRY_CUES
        .iter()
        .filter(|cue| lower.contains(**cue))
        .count();
    cue_hits >= 2 || (cue_hits >= 1 && (user_input.contains('？') || user_input.contains('?')))
}

fn text_describes_world_lore(text: &str) -> bool {
    const LORE_BODY_CUES: &[&str] = &[
        "世界观",
        "纪元",
        "派系",
        "势力",
        "同盟",
        "格局",
        "历史",
        "历法",
        "地理",
        "背景",
        "概览",
        "总览",
        "factions",
        "history",
        "chronicle",
        "geography",
        "lore",
        "overview",
    ];
    let lower = text.to_lowercase();
    LORE_BODY_CUES
        .iter()
        .filter(|cue| lower.contains(**cue))
        .count()
        >= 2
}

fn build_dynamic_offer_reads(
    parsed: &ParsedAgentPrompt,
    intent: &UserIntentClauses,
    active_tokens: &HashSet<String>,
    rejected_tokens: &HashSet<String>,
    recent_tokens: &HashSet<String>,
) -> Vec<usize> {
    let mut reads = Vec::<usize>::new();
    let mut seen = HashSet::<usize>::new();
    let lore_inquiry = is_overarching_lore_inquiry(&parsed.user_input);
    let non_style_candidates = parsed
        .candidates
        .iter()
        .filter(|c| !c.is_style_or_prose)
        .count();

    for offer in &parsed.dynamic_offers {
        if offer.read_completed {
            continue;
        }
        let offer_tokens = extract_lexical_tokens(&offer.text);
        let active_hits = token_overlap_count(active_tokens, &offer_tokens);
        let rejected_hits = token_overlap_count(rejected_tokens, &offer_tokens);
        let recent_hits = token_overlap_count(recent_tokens, &offer_tokens);

        if rejected_hits >= 1 && active_hits < rejected_hits.saturating_add(1) {
            continue;
        }

        let should_read = match offer.kind {
            // Catalog rows MUST be read via `read_unit_context` before they can ever be selected.
            DynamicOfferKind::Catalog => {
                active_hits >= 1
                    || (!intent.is_explicit_pivot
                        && intent.is_brief_continuation
                        && recent_hits >= 2)
                    || (lore_inquiry
                        && non_style_candidates == 0
                        && !intent.is_explicit_pivot
                        && text_describes_world_lore(&offer.text))
            }
            // If a CurrentObject offer's canonical title has 0 lexical overlap with the user's
            // utterance (e.g., matched via an inline alias in the body), inspect its real body
            // before admitting it.
            DynamicOfferKind::CurrentObject => active_hits == 0,
            // Likewise, if an Assistant offer's title does not overlap recent assistant dialogue
            // (e.g., introduced via an inline alias), read its body to verify relevance.
            DynamicOfferKind::Assistant => {
                !intent.is_explicit_pivot
                    && intent.is_brief_continuation
                    && active_hits == 0
                    && recent_hits == 0
            }
            DynamicOfferKind::Carryover => false,
        };

        if should_read && seen.insert(offer.line_num) {
            reads.push(offer.line_num);
        }
    }

    reads.truncate(4);
    reads
}

fn build_uncovered_search_queries(
    parsed: &ParsedAgentPrompt,
    intent: &UserIntentClauses,
    scheduled_read_nums: &HashSet<usize>,
) -> Vec<String> {
    let mut queries = Vec::<String>::new();
    let mut seen = HashSet::<String>::new();

    let mut all_covered_tokens: HashSet<String> = parsed
        .candidates
        .iter()
        .flat_map(|c| extract_lexical_tokens(&c.text))
        .collect();
    for offer in &parsed.dynamic_offers {
        let covered_by_offer = offer.kind != DynamicOfferKind::Catalog
            || offer.read_completed
            || scheduled_read_nums.contains(&offer.line_num);
        if covered_by_offer {
            all_covered_tokens.extend(extract_lexical_tokens(&offer.effective_text()));
        }
    }

    let active_joined = intent.active_clauses.join(" ");
    let active_tokens = extract_lexical_tokens(&active_joined);

    // 1. Check legacy `CATALOG:` titles that match active user intent (or recent assistant turn on
    //    brief reply) and are NOT already represented by candidates or dynamic `#<num>` offers.
    let recent_context: String = parsed
        .recent_lines
        .iter()
        .rev()
        .take(2)
        .map(|(_, content)| content.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let context_tokens = if intent.is_brief_continuation {
        let mut combined = active_tokens.clone();
        combined.extend(extract_lexical_tokens(&recent_context));
        combined
    } else {
        active_tokens.clone()
    };

    for title in &parsed.catalog_titles {
        let title_tokens = extract_lexical_tokens(title);
        if title_tokens.is_empty() {
            continue;
        }
        let already_present = parsed
            .candidates
            .iter()
            .any(|c| c.text.contains(title.as_str()))
            || parsed.dynamic_offers.iter().any(|o| {
                o.title.contains(title.as_str())
                    || title.contains(o.title.as_str())
                    || scheduled_read_nums.contains(&o.line_num)
                        && token_overlap_count(&title_tokens, &extract_lexical_tokens(&o.text)) >= 1
            });
        if already_present {
            continue;
        }
        if token_overlap_count(&context_tokens, &title_tokens) >= 1 && seen.insert(title.clone()) {
            queries.push(title.clone());
        }
    }

    let non_style_count = parsed
        .candidates
        .iter()
        .filter(|c| !c.is_style_or_prose)
        .count()
        + parsed
            .dynamic_offers
            .iter()
            .filter(|o| o.kind != DynamicOfferKind::Catalog || o.read_completed)
            .count()
        + scheduled_read_nums.len();

    // 2. Look for active clauses in `user_input` that have ZERO lexical coverage in current
    //    candidates or dynamic offers/scheduled reads. Skip brief pronoun/action replies when
    //    the present scene/NPC is already populated.
    if !(intent.is_brief_continuation && non_style_count > 0) {
        for clause in &intent.active_clauses {
            let clause_tokens = extract_lexical_tokens(clause);
            if clause_tokens.len() < 3 {
                continue;
            }
            let covered = token_overlap_count(&clause_tokens, &all_covered_tokens);
            // If most tokens of a rich secondary clause are uncovered by initial candidates/offers,
            // issue a targeted search query.
            if covered == 0 || (clause_tokens.len() >= 6 && covered * 4 < clause_tokens.len()) {
                let trimmed: String = clause.chars().take(36).collect();
                if seen.insert(trimmed.clone()) {
                    queries.push(trimmed);
                }
            }
        }
    }

    // 3. On brief pronoun/action replies with ZERO non-style candidates or dynamic offers, query
    //    quoted phrases or the most recent assistant snippet so real hybrid/FTS search can rescue.
    if intent.is_brief_continuation && non_style_count == 0 {
        for (open, close) in [('「', '」'), ('《', '》'), ('"', '"')] {
            let mut rest = recent_context.as_str();
            while let Some(start) = rest.find(open) {
                let after = &rest[start + open.len_utf8()..];
                let Some(end) = after.find(close) else {
                    break;
                };
                let quoted = after[..end].trim();
                if quoted.chars().count() >= 2
                    && quoted.chars().count() <= 24
                    && seen.insert(quoted.to_string())
                {
                    queries.push(quoted.to_string());
                }
                rest = &after[end + close.len_utf8()..];
            }
        }
        if queries.is_empty() && !recent_context.trim().is_empty() {
            let snippet: String = recent_context.chars().take(36).collect();
            if seen.insert(snippet.clone()) {
                queries.push(snippet);
            }
        }
    }

    queries.truncate(4);
    queries
}

#[async_trait]
impl WorldCompilerLlmClient for AirpMockAgentLlmClient {
    async fn route_identity(&self) -> String {
        "airp-offline-mock-agent-v2".to_string()
    }

    async fn complete(
        &self,
        request: CompilerLlmRequest,
    ) -> Result<CompilerLlmResponse, ApplicationError> {
        self.call_count.fetch_add(1, Ordering::SeqCst);

        let is_final_step = request
            .followup_messages
            .iter()
            .any(|(_, msg)| msg.contains("[FINAL STEP]"));
        let parsed = parse_agent_prompt(&request.user_prompt, &request.followup_messages);
        let intent = split_user_intent_clauses(&parsed.user_input);

        let active_tokens = extract_lexical_tokens(&intent.active_clauses.join(" "));
        let mut rejected_tokens = extract_lexical_tokens(&intent.rejected_clauses.join(" "));
        let mut recent_positive_parts = Vec::<String>::new();
        for (role, content) in parsed.recent_lines.iter().rev().take(2) {
            if role == "user" {
                let prev_intent = split_user_intent_clauses(content);
                rejected_tokens.extend(extract_lexical_tokens(
                    &prev_intent.rejected_clauses.join(" "),
                ));
                recent_positive_parts.push(prev_intent.active_clauses.join(" "));
            } else {
                recent_positive_parts.push(content.clone());
            }
        }
        let recent_tokens = extract_lexical_tokens(&recent_positive_parts.join(" "));

        let lore_inquiry = is_overarching_lore_inquiry(&parsed.user_input);

        // Step 1 exploratory tool_call: read relevant unread dynamic Catalog / unverified alias
        // offers via numeric `read_unit_context`, and search genuinely uncovered clauses.
        if request.followup_messages.is_empty() && !is_final_step {
            let read_nums = build_dynamic_offer_reads(
                &parsed,
                &intent,
                &active_tokens,
                &rejected_tokens,
                &recent_tokens,
            );
            let scheduled_read_set: HashSet<usize> = read_nums.iter().copied().collect();
            let search_queries = if !read_nums.is_empty()
                && parsed.dynamic_offers.iter().any(|o| {
                    o.kind == DynamicOfferKind::Catalog && scheduled_read_set.contains(&o.line_num)
                })
                && lore_inquiry
            {
                Vec::new()
            } else {
                build_uncovered_search_queries(&parsed, &intent, &scheduled_read_set)
            };
            if !read_nums.is_empty() || !search_queries.is_empty() {
                let text = json!({
                    "action": "tool_call",
                    "search_units": search_queries,
                    "read_unit_context": read_nums,
                    "approve_conditional_edges": []
                })
                .to_string();
                return Ok(CompilerLlmResponse {
                    text,
                    prompt_tokens: estimate_tokens_fast(&request.user_prompt),
                    completion_tokens: 52,
                });
            }
        }

        // Step 2 (non-final): if a `READ_UNIT` observation on a multi-unit catalog entry exposed
        // unread `SIBLINGS:` sections matching the user's inquiry, read those sibling units too.
        if !request.followup_messages.is_empty() && !is_final_step {
            let already_read_ids: HashSet<&str> = parsed
                .read_observations
                .iter()
                .map(|o| o.unit_id.as_str())
                .collect();
            let mut sibling_reads = Vec::<String>::new();
            let mut seen_sibs = HashSet::<String>::new();
            for obs in &parsed.read_observations {
                for (sib_id, sib_title) in &obs.siblings {
                    if already_read_ids.contains(sib_id.as_str()) {
                        continue;
                    }
                    let sib_tokens = extract_lexical_tokens(sib_title);
                    let sib_active = token_overlap_count(&active_tokens, &sib_tokens);
                    let sib_rejected = token_overlap_count(&rejected_tokens, &sib_tokens);
                    if sib_rejected >= 1 && sib_active < sib_rejected.saturating_add(1) {
                        continue;
                    }
                    if (sib_active >= 1 || (lore_inquiry && text_describes_world_lore(sib_title)))
                        && seen_sibs.insert(sib_id.clone())
                    {
                        sibling_reads.push(sib_id.clone());
                    }
                }
            }
            sibling_reads.truncate(4);
            if !sibling_reads.is_empty() {
                let text = json!({
                    "action": "tool_call",
                    "search_units": [],
                    "read_unit_context": sibling_reads,
                    "approve_conditional_edges": []
                })
                .to_string();
                return Ok(CompilerLlmResponse {
                    text,
                    prompt_tokens: estimate_tokens_fast(&request.user_prompt),
                    completion_tokens: 48,
                });
            }
        }

        let mut selected: Vec<(usize, Value)> = Vec::new();
        let mut selected_keys = HashSet::<String>::new();
        let mut need_verbatim: Vec<Value> = Vec::new();
        let mut rejected_fps: Vec<Value> = Vec::new();

        for cand in &parsed.candidates {
            let doc_tokens = extract_lexical_tokens(&cand.text);
            let active_hits = token_overlap_count(&active_tokens, &doc_tokens);
            let rejected_hits = token_overlap_count(&rejected_tokens, &doc_tokens);
            let recent_hits = token_overlap_count(&recent_tokens, &doc_tokens);
            let in_prev_scene_hint = cand
                .line_num
                .is_some_and(|n| parsed.prev_scene_hint_nums.contains(&n));

            // Explicit rejection check (current or immediate prior turn topic pivot / rule rejection).
            if rejected_hits >= 1 && active_hits < rejected_hits.saturating_add(1) {
                rejected_fps.push(cand.ref_json());
                continue;
            }

            // Decide admission strictly from visible prompt signals.
            let mut score = 0usize;
            if active_hits >= 2 || (active_hits == 1 && !cand.is_constant_like) {
                score = score.saturating_add(active_hits.saturating_mul(10));
            }
            if cand.is_style_or_prose && !intent.is_explicit_pivot {
                // Active non-rejected prose/style charter stays engaged.
                score = score.saturating_add(12);
            } else if cand.is_style_or_prose && rejected_hits == 0 {
                // Style charter not targeted by a rule/scene rejection still applies to narration.
                score = score.saturating_add(8);
            }

            if !intent.is_explicit_pivot {
                if intent.is_brief_continuation && (recent_hits >= 2 || in_prev_scene_hint) {
                    score = score.saturating_add(15 + recent_hits.saturating_mul(4));
                } else if !cand.is_constant_like && recent_hits >= 2 {
                    score = score.saturating_add(recent_hits.saturating_mul(3));
                } else if !cand.is_constant_like && in_prev_scene_hint && !cand.is_rule_or_mechanics
                {
                    // Mild continuity preference for non-rule active entities on non-pivot turns.
                    score = score.saturating_add(4);
                }
            }

            // Discovered via explicit `search_units` in Step 1: require genuine active relevance
            // (or strong recent match on brief continuation) so stray single-bigram noise never
            // drags unrelated lore into the brief.
            if cand.line_num.is_none()
                && (active_hits >= 2 || (intent.is_brief_continuation && recent_hits >= 2))
            {
                score = score.saturating_add(20);
            }

            if score > 0 {
                let ref_val = cand.ref_json();
                let dedup_key = ref_val.to_string();
                if selected_keys.insert(dedup_key) {
                    if cand.is_style_or_prose
                        || cand.looks_truncated
                        || intent.wants_verbatim_inspection
                    {
                        need_verbatim.push(ref_val.clone());
                    }
                    selected.push((score, ref_val));
                }
            }
        }

        // Evaluate dynamic numbered offers (`#N <label>：<book> / <title>...`).
        for offer in &parsed.dynamic_offers {
            // HARD PROTOCOL INVARIANT: unread Catalog rows MUST NEVER be selected directly!
            if offer.kind == DynamicOfferKind::Catalog && !offer.read_completed {
                continue;
            }

            let effective = offer.effective_text();
            let doc_tokens = extract_lexical_tokens(&effective);
            let active_hits = token_overlap_count(&active_tokens, &doc_tokens);
            let rejected_hits = token_overlap_count(&rejected_tokens, &doc_tokens);
            let recent_hits = token_overlap_count(&recent_tokens, &doc_tokens);

            if rejected_hits >= 1 && active_hits < rejected_hits.saturating_add(1) {
                rejected_fps.push(offer.ref_json());
                continue;
            }

            let mut score = 0usize;
            match offer.kind {
                DynamicOfferKind::Catalog => {
                    // Only reachable after a real `READ_UNIT` tool observation populated `read_body`.
                    let body = offer.read_body.as_deref().unwrap_or("");
                    if active_hits >= 2
                        || (!intent.is_explicit_pivot
                            && intent.is_brief_continuation
                            && recent_hits >= 2)
                        || (lore_inquiry
                            && !intent.is_explicit_pivot
                            && text_describes_world_lore(body))
                    {
                        score = 18 + active_hits.saturating_mul(10) + recent_hits.saturating_mul(4);
                    }
                }
                DynamicOfferKind::CurrentObject => {
                    if active_hits >= 1 {
                        score = 12 + active_hits.saturating_mul(10);
                    }
                }
                DynamicOfferKind::Assistant => {
                    if !intent.is_explicit_pivot {
                        if active_hits >= 2 || (intent.is_brief_continuation && recent_hits >= 1) {
                            score =
                                15 + active_hits.saturating_mul(10) + recent_hits.saturating_mul(6);
                        }
                    } else if active_hits >= 2 {
                        score = active_hits.saturating_mul(10);
                    }
                }
                DynamicOfferKind::Carryover => {
                    if !intent.is_explicit_pivot {
                        if intent.is_brief_continuation {
                            score =
                                16 + recent_hits.saturating_mul(4) + active_hits.saturating_mul(10);
                        } else if active_hits >= 1
                            || (recent_hits >= 2 && !offer.is_rule_or_mechanics)
                        {
                            score =
                                4 + active_hits.saturating_mul(10) + recent_hits.saturating_mul(3);
                        }
                    } else if active_hits >= 2 {
                        score = active_hits.saturating_mul(10);
                    }
                }
            }

            if score > 0 {
                let ref_val = offer.ref_json();
                let dedup_key = ref_val.to_string();
                if selected_keys.insert(dedup_key) {
                    let wants_verbatim = intent.wants_verbatim_inspection
                        || offer.kind == DynamicOfferKind::Catalog
                        || offer.read_completed
                        || effective.contains("编号")
                        || effective.contains("刻痕")
                        || effective.contains("范例")
                        || effective.contains("禁用");
                    if wants_verbatim {
                        need_verbatim.push(ref_val.clone());
                    }
                    selected.push((score, ref_val));
                }
            }
        }

        // Also evaluate any sibling units discovered and read via `read_unit_context` (by unit_id)
        // that are not already represented by a dynamic offer row.
        let offer_read_unit_ids: HashSet<&str> = parsed
            .dynamic_offers
            .iter()
            .filter_map(|o| o.read_unit_id.as_deref())
            .collect();
        for obs in &parsed.read_observations {
            if offer_read_unit_ids.contains(obs.unit_id.as_str()) {
                continue;
            }
            if parsed.candidates.iter().any(|c| c.unit_id == obs.unit_id) {
                continue;
            }
            let combined = format!("{} {}", obs.title, obs.body);
            let doc_tokens = extract_lexical_tokens(&combined);
            let active_hits = token_overlap_count(&active_tokens, &doc_tokens);
            let rejected_hits = token_overlap_count(&rejected_tokens, &doc_tokens);
            if rejected_hits >= 1 && active_hits < rejected_hits.saturating_add(1) {
                continue;
            }
            if active_hits >= 2
                || (lore_inquiry
                    && !intent.is_explicit_pivot
                    && text_describes_world_lore(&combined))
            {
                let ref_val = json!(obs.unit_id);
                if selected_keys.insert(ref_val.to_string()) {
                    need_verbatim.push(ref_val.clone());
                    selected.push((16 + active_hits.saturating_mul(10), ref_val));
                }
            }
        }

        selected.sort_by_key(|a| std::cmp::Reverse(a.0));
        let related_sources: Vec<Value> = selected.into_iter().map(|(_, v)| v).collect();

        let text = json!({
            "action": "finish",
            "related_sources": related_sources,
            "need_verbatim_spans": need_verbatim,
            "rejected_false_positives": rejected_fps,
            "lookup_queries": [],
            "conditional_edge_decisions": [],
            "synthesized_craft_and_rules": null
        })
        .to_string();

        Ok(CompilerLlmResponse {
            text,
            prompt_tokens: estimate_tokens_fast(&request.user_prompt),
            completion_tokens: 72,
        })
    }
}

// ============================================================================
// Turn Execution & Verification Helpers
// ============================================================================

struct TurnExpectation {
    turn_label: String,
    user_input: String,
    required_entries: Vec<(String, i64)>,
    forbidden_entries: Vec<(String, i64)>,
    /// Phrases where EVERY entry in the outer vec must be satisfied (each inner vec is OR-aliases).
    required_phrase_groups: Vec<Vec<String>>,
    /// Substrings that must NEVER appear in `brief.text`.
    forbidden_substrings: Vec<String>,
    /// Optional upper bound on `brief.estimated_tokens`.
    max_brief_tokens: Option<usize>,
    /// Require the Adaptive Retrieval Agent to actually execute (`agent_steps_used >= 1`) when
    /// running in Agent mode (`use_llm_reconstructor == true`).
    require_agent_invoked: bool,
    /// Optional expected `turn_memory_hit` assertion when running in Agent mode.
    expected_turn_memory_hit: Option<bool>,
    /// Require `turn_memory_common_prefix_chars > 0` when `turn_memory_hit == true`.
    require_positive_common_prefix: bool,
    /// Require `<reading_guide>` to be present in English with zero Chinese/CJK leakage.
    require_english_reading_guide: bool,
}

fn format_entry_key(book: &str, uid: i64) -> String {
    format!("{book}#{uid}")
}

fn evaluate_turn_result(
    turn_index: usize,
    exp: &TurnExpectation,
    result: &PlannedWorldContextResult,
    protocol: AirpProtocolTelemetry,
    agent_mode_enabled: bool,
) -> AirpTurnMetrics {
    let admitted_set: HashSet<(String, i64)> = result.admitted_entry_keys.iter().cloned().collect();
    let brief_text = &result.brief.text;

    let mut recall_hits = 0usize;
    let mut missing_required_entries = Vec::new();
    for (book, uid) in &exp.required_entries {
        if admitted_set.contains(&(book.clone(), *uid)) {
            recall_hits += 1;
        } else {
            missing_required_entries.push(format_entry_key(book, *uid));
        }
    }

    let mut missing_required_phrases = Vec::new();
    for group in &exp.required_phrase_groups {
        if !group
            .iter()
            .any(|needle| brief_text.contains(needle.as_str()))
        {
            missing_required_phrases.push(group.join(" | "));
        }
    }

    let mut false_positives = 0usize;
    let mut forbidden_leaks_found = Vec::new();
    for (book, uid) in &exp.forbidden_entries {
        if admitted_set.contains(&(book.clone(), *uid)) {
            false_positives += 1;
            forbidden_leaks_found.push(format!("entry:{}", format_entry_key(book, *uid)));
        }
    }
    for sub in &exp.forbidden_substrings {
        if brief_text.contains(sub.as_str()) {
            false_positives += 1;
            forbidden_leaks_found.push(format!("text:{sub}"));
        }
    }

    let mut notes = Vec::new();
    let mut extra_ok = true;

    if let Some(max_tok) = exp.max_brief_tokens
        && result.brief.estimated_tokens > max_tok
    {
        extra_ok = false;
        notes.push(format!(
            "brief_bloat: {} tok > max {max_tok} tok",
            result.brief.estimated_tokens
        ));
    }

    if exp.require_agent_invoked
        && agent_mode_enabled
        && (result.trace.agent_steps_used == 0 || result.trace.agent_skipped_sufficient)
    {
        extra_ok = false;
        notes.push(format!(
            "agent_prematurely_skipped: steps={} skipped_sufficient={} reason={:?}",
            result.trace.agent_steps_used,
            result.trace.agent_skipped_sufficient,
            result.trace.agent_skip_reason
        ));
    }

    if let Some(expected_hit) = exp.expected_turn_memory_hit
        && agent_mode_enabled
    {
        if result.trace.turn_memory_hit != expected_hit {
            extra_ok = false;
            notes.push(format!(
                "turn_memory_hit mismatch: got {}, expected {expected_hit}",
                result.trace.turn_memory_hit
            ));
        }
        if expected_hit
            && exp.require_positive_common_prefix
            && result.trace.turn_memory_common_prefix_chars == 0
        {
            extra_ok = false;
            notes.push("turn_memory_common_prefix_chars == 0 on warm continuation".to_string());
        }
    }

    let reading_guide = extract_xml_tag_block(brief_text, "reading_guide").map(str::trim);
    let reading_guide_preview = reading_guide.map(|g| clip_inline_chars(g, 96));

    if exp.require_english_reading_guide {
        match reading_guide {
            None => {
                extra_ok = false;
                notes.push("missing <reading_guide> in English RP brief".to_string());
            }
            Some(guide) => {
                let has_cjk = contains_cjk(guide);
                let ascii_word_count = guide
                    .split(|c: char| !c.is_ascii_alphabetic())
                    .filter(|w| w.len() >= 2)
                    .count();
                if has_cjk {
                    extra_ok = false;
                    notes.push(format!(
                        "chinese_meta_leak_in_english_reading_guide: '{}'",
                        clip_inline_chars(guide, 72)
                    ));
                } else if ascii_word_count < 3 {
                    extra_ok = false;
                    notes.push(format!(
                        "reading_guide_not_english: '{}'",
                        clip_inline_chars(guide, 72)
                    ));
                }
            }
        }
    }

    let recall_expected = exp.required_entries.len();
    let recall_rate = if recall_expected == 0 {
        1.0
    } else {
        recall_hits as f64 / recall_expected as f64
    };

    let passed = missing_required_entries.is_empty()
        && missing_required_phrases.is_empty()
        && forbidden_leaks_found.is_empty()
        && extra_ok;

    let admitted_entry_keys = result
        .admitted_entry_keys
        .iter()
        .map(|(b, u)| format_entry_key(b, *u))
        .collect();

    AirpTurnMetrics {
        turn_index,
        turn_label: exp.turn_label.clone(),
        user_input: exp.user_input.clone(),
        passed,
        recall_hits,
        recall_expected,
        recall_rate,
        false_positives,
        forbidden_leaks_found,
        missing_required_entries,
        missing_required_phrases,
        admitted_entry_keys,
        brief_estimated_tokens: result.brief.estimated_tokens,
        agent_steps_used: result.trace.agent_steps_used,
        agent_tool_calls: result.trace.agent_tool_calls,
        agent_skipped_sufficient: result.trace.agent_skipped_sufficient,
        agent_skip_reason: result.trace.agent_skip_reason.clone(),
        turn_memory_hit: result.trace.turn_memory_hit,
        turn_memory_common_prefix_chars: result.trace.turn_memory_common_prefix_chars,
        local_stage_ms: result.trace.local_stage_ms,
        llm_stage_ms: result.trace.llm_stage_ms,
        protocol,
        reading_guide_preview,
        notes,
    }
}

fn aggregate_scenario_report(
    id: &str,
    code: &str,
    title: &str,
    description: &str,
    turns: Vec<AirpTurnMetrics>,
    warmup_cost: Option<AirpWarmupCost>,
) -> AirpScenarioReport {
    let passed = !turns.is_empty() && turns.iter().all(|t| t.passed);
    let recall_hits: usize = turns.iter().map(|t| t.recall_hits).sum();
    let recall_expected: usize = turns.iter().map(|t| t.recall_expected).sum();
    let false_positives: usize = turns.iter().map(|t| t.false_positives).sum();
    let total_agent_steps_used: usize = turns.iter().map(|t| t.agent_steps_used).sum();
    let total_agent_tool_calls: usize = turns.iter().map(|t| t.agent_tool_calls).sum();
    let max_brief_estimated_tokens = turns
        .iter()
        .map(|t| t.brief_estimated_tokens)
        .max()
        .unwrap_or(0);
    let avg_brief_estimated_tokens = if turns.is_empty() {
        0
    } else {
        turns
            .iter()
            .map(|t| t.brief_estimated_tokens)
            .sum::<usize>()
            / turns.len()
    };
    let turn_memory_hits = turns.iter().filter(|t| t.turn_memory_hit).count();
    let max_turn_memory_common_prefix_chars = turns
        .iter()
        .map(|t| t.turn_memory_common_prefix_chars)
        .max()
        .unwrap_or(0);
    let total_local_stage_ms: u64 = turns.iter().map(|t| t.local_stage_ms).sum();
    let total_llm_stage_ms: u64 = turns.iter().map(|t| t.llm_stage_ms).sum();
    let mut protocol = AirpProtocolTelemetry::default();
    for t in &turns {
        protocol.add_assign(&t.protocol);
    }

    let mut failure_reasons = Vec::new();
    for t in &turns {
        if !t.passed {
            let mut parts = Vec::new();
            if !t.missing_required_entries.is_empty() {
                parts.push(format!(
                    "missing_entries=[{}]",
                    t.missing_required_entries.join(",")
                ));
            }
            if !t.missing_required_phrases.is_empty() {
                parts.push(format!(
                    "missing_phrases=[{}]",
                    t.missing_required_phrases.join("; ")
                ));
            }
            if !t.forbidden_leaks_found.is_empty() {
                parts.push(format!("leaks=[{}]", t.forbidden_leaks_found.join(",")));
            }
            parts.extend(t.notes.iter().cloned());
            failure_reasons.push(format!(
                "T{} ({}): {}",
                t.turn_index,
                t.turn_label,
                parts.join(" | ")
            ));
        }
    }

    AirpScenarioReport {
        id: id.to_string(),
        code: code.to_string(),
        title: title.to_string(),
        description: description.to_string(),
        passed,
        recall_hits,
        recall_expected,
        false_positives,
        total_agent_steps_used,
        total_agent_tool_calls,
        max_brief_estimated_tokens,
        avg_brief_estimated_tokens,
        turn_memory_hits,
        max_turn_memory_common_prefix_chars,
        total_local_stage_ms,
        total_llm_stage_ms,
        protocol,
        warmup_cost,
        failure_reasons,
        turns,
    }
}

struct AirpRunnerContext<'a> {
    cli: &'a CliArgs,
    llm_client: Option<Arc<dyn WorldCompilerLlmClient>>,
    telemetry_observer: Option<Arc<ProtocolTelemetryLlmClient>>,
    remote_embed_override: Option<Arc<dyn LocalEmbeddingRepository>>,
    use_llm_reconstructor: bool,
}

impl<'a> AirpRunnerContext<'a> {
    async fn seed_and_compile_fixture(
        &self,
        fixture: &AirpWorldFixture,
        label: &str,
    ) -> Result<(super::SemanticsAuditHarness, Vec<(WorldBookScope, String)>), String> {
        let remote_embed_cfg = self.cli.remote_embed_config();
        let harness = build_semantics_audit_harness_with_options(
            self.cli.real_local_embeddings,
            remote_embed_cfg.as_ref(),
            self.remote_embed_override.clone(),
            self.llm_client.clone(),
        )?;

        let mut scoped_books = Vec::with_capacity(fixture.books.len());
        let mut book_names = Vec::with_capacity(fixture.books.len());
        for (scope, book_name, entries) in &fixture.books {
            harness
                .world_info_repo
                .replace_book_entries(book_name, entries.clone(), WorldBookReplaceMode::Upsert)
                .await
                .map_err(|err| format!("{label} seed book '{book_name}' failed: {err}"))?;
            scoped_books.push((*scope, book_name.clone()));
            book_names.push(book_name.clone());
        }

        harness
            .world_compiler_service
            .compile_books(
                &book_names,
                &CompileBooksOptions {
                    sync_unit_vectors: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .map_err(|err| format!("{label} compile_books failed: {err}"))?;

        Ok((harness, scoped_books))
    }

    async fn plan_turn(
        &self,
        harness: &super::SemanticsAuditHarness,
        scoped_books: &[(WorldBookScope, String)],
        chat_history: &[(String, String)],
        user_input: &str,
        session_context: Option<TurnSessionContext>,
        label: &str,
    ) -> Result<(PlannedWorldContextResult, AirpProtocolTelemetry), String> {
        if let Some(ref obs) = self.telemetry_observer {
            obs.reset_turn();
        }
        let req = PlannedWorldContextRequest {
            scoped_books: scoped_books.to_vec(),
            chat_history: chat_history.to_vec(),
            user_input: user_input.to_string(),
            token_budget: self.cli.budget.unwrap_or(0),
            explicit_token_budget: self.cli.budget,
            available_context_tokens: Some(DEFAULT_EVAL_AVAILABLE_CONTEXT_TOKENS),
            use_llm_reconstructor: self.use_llm_reconstructor,
            adaptive_retrieval_agent_enabled: self.use_llm_reconstructor,
            agent_max_steps: 3,
            sync_unit_vectors_inline: true,
            session_context,
            ..Default::default()
        };
        let res = harness
            .world_compiler_service
            .plan_world_context(&req, self.llm_client.as_deref())
            .await
            .map_err(|err| format!("{label} plan_world_context failed: {err}"))?;
        let telemetry = self
            .telemetry_observer
            .as_ref()
            .map(|obs| obs.take_turn_telemetry())
            .unwrap_or_default();
        Ok((res, telemetry))
    }
}

// ============================================================================
// Scenario Runners (S1 – S8)
// ============================================================================

async fn run_s1_scenario(ctx: &AirpRunnerContext<'_>) -> Result<AirpScenarioReport, String> {
    let fixture = build_s1_fixture();
    let (harness, scoped_books) = ctx.seed_and_compile_fixture(&fixture, "S1").await?;
    let book = "airp_s1_fogport_artifacts".to_string();
    let session = TurnSessionContext {
        workspace_id: "airp:s1_prop_intro".to_string(),
        chat_target_id: "char:fogport_vendor:s1.jsonl".to_string(),
        speaker_id: "FogportVendor".to_string(),
        cache_scope_suffix: None,
    };

    let mut history = Vec::<(String, String)>::new();

    // Turn 1: Opening browse before Assistant introduces the worldbook prop (+ fake embellishments).
    let t1_user = "我在古董摊前停下脚步，打量桌上摆着的旧航海杂物。";
    let _t1_res = ctx
        .plan_turn(
            &harness,
            &scoped_books,
            &history,
            t1_user,
            Some(session.clone()),
            "S1/T1",
        )
        .await?;
    history.push(("user".to_string(), t1_user.to_string()));
    history.push((
        "assistant".to_string(),
        concat!(
            "摊主神秘地压低声音，从绒布匣子里取出一枚「黄铜星盘罗盘」递到你面前。",
            "他随口吹嘘说这罗盘曾在深海龙宫泡过三百年、还镶着一块会唱歌的红宝石——",
            "当然，这些多半只是摊主为了抬价编造的奇谈。"
        )
        .to_string(),
    ));

    // Turn 2: Brief pronoun/action reply without repeating the proper noun.
    let t2_user = "我伸手接过来仔细端详";
    let (t2_res, t2_proto) = ctx
        .plan_turn(
            &harness,
            &scoped_books,
            &history,
            t2_user,
            Some(session),
            "S1/T2",
        )
        .await?;

    let t2_metrics = evaluate_turn_result(
        2,
        &TurnExpectation {
            turn_label: "brief_action_after_ai_prop_intro".to_string(),
            user_input: t2_user.to_string(),
            required_entries: vec![(book.clone(), 101)],
            forbidden_entries: vec![(book.clone(), 102), (book, 103)],
            required_phrase_groups: vec![vec![
                "MARE-09".to_string(),
                "潮汐刻度".to_string(),
                "黄铜星盘罗盘".to_string(),
            ]],
            forbidden_substrings: vec![
                "深海龙宫".to_string(),
                "会唱歌的红宝石".to_string(),
                "灰鸦密文账簿".to_string(),
                "鲸油提灯".to_string(),
            ],
            max_brief_tokens: None,
            require_agent_invoked: false,
            expected_turn_memory_hit: None,
            require_positive_common_prefix: false,
            require_english_reading_guide: false,
        },
        &t2_res,
        t2_proto,
        ctx.use_llm_reconstructor,
    );

    Ok(aggregate_scenario_report(
        "s1_ai_prop_intro_brief_reply",
        "S1",
        "AI 引入新道具后玩家短动作接话",
        "Turn 1 助手引入世界书道具「黄铜星盘罗盘」并夹带非世界书吹嘘细节；Turn 2 玩家仅以短动作接话，验证道具召回且不把 AI 编造内容当成世界书事实。",
        vec![t2_metrics],
        None,
    ))
}

async fn run_s2_and_s3_scenarios(
    ctx: &AirpRunnerContext<'_>,
    run_s2: bool,
    run_s3: bool,
) -> Result<(Option<AirpScenarioReport>, Option<AirpScenarioReport>), String> {
    let fixture = build_s2_s3_fixture();
    let (harness, scoped_books) = ctx.seed_and_compile_fixture(&fixture, "S2+S3").await?;
    let book = "airp_s2_s3_harbor_chronicle".to_string();
    let session = TurnSessionContext {
        workspace_id: "airp:s2_s3_harbor".to_string(),
        chat_target_id: "char:lin_wanqiu:s2_s3.jsonl".to_string(),
        speaker_id: "LinWanqiu".to_string(),
        cache_scope_suffix: None,
    };

    let mut history = Vec::<(String, String)>::new();
    let mut s2_turns = Vec::with_capacity(3);
    let mut s3_warmup = AirpWarmupCost::default();
    let warmup_only_for_s3 = !run_s2 && run_s3;

    // Turn 1: Activate scene (铁锚酒馆) + present NPC (林晚秋).
    let t1_user = "我推开铁锚酒馆的橡木门，走到壁炉旁的角落桌前，看见林晚秋正轻轻敲着酒杯边缘。";
    let (t1_res, t1_proto) = ctx
        .plan_turn(
            &harness,
            &scoped_books,
            &history,
            t1_user,
            Some(session.clone()),
            "S2/T1",
        )
        .await?;
    if run_s2 {
        s2_turns.push(evaluate_turn_result(
            1,
            &TurnExpectation {
                turn_label: "activate_tavern_and_npc".to_string(),
                user_input: t1_user.to_string(),
                required_entries: vec![(book.clone(), 201), (book.clone(), 202)],
                forbidden_entries: vec![(book.clone(), 203), (book.clone(), 204)],
                required_phrase_groups: vec![
                    vec!["铁锚酒馆".to_string(), "木质暗梯".to_string()],
                    vec!["林晚秋".to_string(), "鸢尾指环".to_string()],
                ],
                forbidden_substrings: vec!["北境霜港".to_string(), "寒潮海关哨亭".to_string()],
                max_brief_tokens: None,
                require_agent_invoked: false,
                expected_turn_memory_hit: None,
                require_positive_common_prefix: false,
                require_english_reading_guide: false,
            },
            &t1_res,
            t1_proto,
            ctx.use_llm_reconstructor,
        ));
    } else if warmup_only_for_s3 {
        s3_warmup.warmup_turns += 1;
        s3_warmup.agent_steps_used += t1_res.trace.agent_steps_used;
        s3_warmup.agent_tool_calls += t1_res.trace.agent_tool_calls;
        s3_warmup.local_stage_ms += t1_res.trace.local_stage_ms;
        s3_warmup.llm_stage_ms += t1_res.trace.llm_stage_ms;
        s3_warmup.protocol.add_assign(&t1_proto);
    }
    history.push(("user".to_string(), t1_user.to_string()));
    history.push((
        "assistant".to_string(),
        "她抬眼扫过你肩头的雨珠，压低嗓音说刚截获一份关于失踪货船的暗账，但此处耳目众多，必须小心行事。".to_string(),
    ));

    // Turn 2: Pronoun follow-up (also populates TurnMemory when T1 skipped Agent on fast path).
    let t2_user = "我压低声音问她接下来怎么办";
    let (t2_res, t2_proto) = ctx
        .plan_turn(
            &harness,
            &scoped_books,
            &history,
            t2_user,
            Some(session.clone()),
            "S2/T2",
        )
        .await?;
    if run_s2 {
        s2_turns.push(evaluate_turn_result(
            2,
            &TurnExpectation {
                turn_label: "pronoun_followup_1".to_string(),
                user_input: t2_user.to_string(),
                required_entries: vec![(book.clone(), 201), (book.clone(), 202)],
                forbidden_entries: vec![(book.clone(), 203), (book.clone(), 204)],
                required_phrase_groups: vec![
                    vec!["铁锚酒馆".to_string(), "橡木吧台".to_string()],
                    vec!["林晚秋".to_string(), "情报商".to_string()],
                ],
                forbidden_substrings: vec!["寒潮海关哨亭".to_string(), "药剂工坊".to_string()],
                max_brief_tokens: None,
                require_agent_invoked: false,
                expected_turn_memory_hit: None,
                require_positive_common_prefix: false,
                require_english_reading_guide: false,
            },
            &t2_res,
            t2_proto,
            ctx.use_llm_reconstructor,
        ));
    } else if warmup_only_for_s3 {
        s3_warmup.warmup_turns += 1;
        s3_warmup.agent_steps_used += t2_res.trace.agent_steps_used;
        s3_warmup.agent_tool_calls += t2_res.trace.agent_tool_calls;
        s3_warmup.local_stage_ms += t2_res.trace.local_stage_ms;
        s3_warmup.llm_stage_ms += t2_res.trace.llm_stage_ms;
        s3_warmup.protocol.add_assign(&t2_proto);
    }
    history.push(("user".to_string(), t2_user.to_string()));
    history.push((
        "assistant".to_string(),
        "她朝二楼包厢的方向微微偏了偏头，指尖轻点桌面示意先确认楼梯口没人盯梢。".to_string(),
    ));

    // Turn 3 is part of S2 only; standalone `--case S3` skips T3 (T1+T2 already establish active
    // tavern/NPC history and TurnMemory) to keep S3 warmup minimal.
    let s2_report = if run_s2 {
        let t3_user = "点点头示意继续";
        let (t3_res, t3_proto) = ctx
            .plan_turn(
                &harness,
                &scoped_books,
                &history,
                t3_user,
                Some(session.clone()),
                "S2/T3",
            )
            .await?;
        s2_turns.push(evaluate_turn_result(
            3,
            &TurnExpectation {
                turn_label: "short_action_followup_2".to_string(),
                user_input: t3_user.to_string(),
                required_entries: vec![(book.clone(), 201), (book.clone(), 202)],
                forbidden_entries: vec![(book.clone(), 203), (book.clone(), 204)],
                required_phrase_groups: vec![
                    vec!["铁锚酒馆".to_string(), "橡木吧台".to_string()],
                    vec!["林晚秋".to_string(), "情报商".to_string()],
                ],
                forbidden_substrings: vec!["寒潮海关哨亭".to_string(), "药剂工坊".to_string()],
                max_brief_tokens: None,
                require_agent_invoked: false,
                expected_turn_memory_hit: None,
                require_positive_common_prefix: false,
                require_english_reading_guide: false,
            },
            &t3_res,
            t3_proto,
            ctx.use_llm_reconstructor,
        ));
        history.push(("user".to_string(), t3_user.to_string()));
        history.push((
            "assistant".to_string(),
            "林晚秋从斗篷内袋抽出一张折成方块的走私账单，刚要摊开，楼下木梯忽然传来一阵急促脚步声。"
                .to_string(),
        ));

        Some(aggregate_scenario_report(
            "s2_consecutive_pronoun_antiflicker",
            "S2",
            "连续代词与短动作防闪烁",
            "Turn 1 激活铁锚酒馆与林晚秋，Turn 2–3 连续使用短动作与代词追问，验证在场场景与 NPC 持续稳定保持不闪烁掉线。",
            s2_turns,
            None,
        ))
    } else {
        None
    };

    if !run_s3 {
        return Ok((s2_report, None));
    }

    // S3 Turn 4 (or Turn 3 when running `--case S3` with minimal T1+T2 warmup): Explicit topic
    // pivot continuing from the live tavern/NPC session & TurnMemory.
    let pivot_turn_index = if run_s2 { 4 } else { 3 };
    let t4_user = "先不管酒馆里的事了，转到北境霜港的码头";
    let (t4_res, t4_proto) = ctx
        .plan_turn(
            &harness,
            &scoped_books,
            &history,
            t4_user,
            Some(session),
            "S3/pivot",
        )
        .await?;
    let t4_metrics = evaluate_turn_result(
        pivot_turn_index,
        &TurnExpectation {
            turn_label: "explicit_location_topic_pivot".to_string(),
            user_input: t4_user.to_string(),
            required_entries: vec![(book.clone(), 203)],
            forbidden_entries: vec![(book.clone(), 201), (book.clone(), 202), (book, 204)],
            required_phrase_groups: vec![vec![
                "北境霜港".to_string(),
                "防波堤".to_string(),
                "寒潮海关哨亭".to_string(),
            ]],
            forbidden_substrings: vec![
                "铁锚酒馆".to_string(),
                "林晚秋".to_string(),
                "鸢尾指环".to_string(),
            ],
            max_brief_tokens: None,
            require_agent_invoked: false,
            expected_turn_memory_hit: None,
            require_positive_common_prefix: false,
            require_english_reading_guide: false,
        },
        &t4_res,
        t4_proto,
        ctx.use_llm_reconstructor,
    );

    let s3_report = aggregate_scenario_report(
        "s3_explicit_topic_pivot",
        "S3",
        "显式转场切换零残留",
        "承接 S2 会话显式切换至北境霜港码头；验证旧酒馆场景与 NPC 干净退场、新地点准确召回且零陈旧泄漏。",
        vec![t4_metrics],
        warmup_only_for_s3.then_some(s3_warmup),
    );

    Ok((s2_report, Some(s3_report)))
}

async fn run_s4_scenario(ctx: &AirpRunnerContext<'_>) -> Result<AirpScenarioReport, String> {
    let fixture = build_s4_fixture();
    let (harness, scoped_books) = ctx.seed_and_compile_fixture(&fixture, "S4").await?;
    let rules_book = "airp_s4_scene_rules".to_string();
    let scene_book = "airp_s4_clocktower_scene".to_string();
    let session = TurnSessionContext {
        workspace_id: "airp:s4_rule_pivot".to_string(),
        chat_target_id: "char:clocktower_gm:s4.jsonl".to_string(),
        speaker_id: "ClocktowerGM".to_string(),
        cache_scope_suffix: None,
    };

    let mut history = Vec::<(String, String)>::new();
    let mut turns = Vec::with_capacity(3);

    // Turn 1: Activate earlier sensory rule + scene.
    let t1_user = "按雨夜气味描写规则，我推开石桥钟楼的木门，先感受屋里的气息。";
    let (t1_res, t1_proto) = ctx
        .plan_turn(
            &harness,
            &scoped_books,
            &history,
            t1_user,
            Some(session.clone()),
            "S4/T1",
        )
        .await?;
    turns.push(evaluate_turn_result(
        1,
        &TurnExpectation {
            turn_label: "activate_initial_sensory_rule".to_string(),
            user_input: t1_user.to_string(),
            required_entries: vec![(rules_book.clone(), 401), (scene_book.clone(), 403)],
            forbidden_entries: vec![(rules_book.clone(), 402)],
            required_phrase_groups: vec![vec!["三层气味结构".to_string(), "松烟焦味".to_string()]],
            forbidden_substrings: vec!["CLUE-CHECK-04".to_string()],
            max_brief_tokens: None,
            require_agent_invoked: false,
            expected_turn_memory_hit: None,
            require_positive_common_prefix: false,
            require_english_reading_guide: false,
        },
        &t1_res,
        t1_proto,
        ctx.use_llm_reconstructor,
    ));
    history.push(("user".to_string(), t1_user.to_string()));
    history.push((
        "assistant".to_string(),
        "门轴发出沉闷吱呀声，潮湿的青苔气味、旧皮革与松烟焦味扑面而来，还夹杂着一丝微冷的铁锈味。"
            .to_string(),
    ));

    // Turn 2: Explicitly reject earlier rule and pivot to new scene mechanic.
    let t2_user =
        "别再用气味描写规则了，太拖沓；现在改用推理线索检定规则，我直接开始现场勘查钟楼里的物证。";
    let (t2_res, t2_proto) = ctx
        .plan_turn(
            &harness,
            &scoped_books,
            &history,
            t2_user,
            Some(session.clone()),
            "S4/T2",
        )
        .await?;
    turns.push(evaluate_turn_result(
        2,
        &TurnExpectation {
            turn_label: "reject_old_rule_pivot_to_new_mechanic".to_string(),
            user_input: t2_user.to_string(),
            required_entries: vec![(rules_book.clone(), 402), (scene_book.clone(), 403)],
            forbidden_entries: vec![(rules_book.clone(), 401)],
            required_phrase_groups: vec![vec![
                "CLUE-CHECK-04".to_string(),
                "观察—比对—推论".to_string(),
            ]],
            forbidden_substrings: vec!["三层气味结构".to_string(), "松烟焦味".to_string()],
            max_brief_tokens: None,
            require_agent_invoked: false,
            expected_turn_memory_hit: None,
            require_positive_common_prefix: false,
            require_english_reading_guide: false,
        },
        &t2_res,
        t2_proto,
        ctx.use_llm_reconstructor,
    ));
    history.push(("user".to_string(), t2_user.to_string()));
    history.push((
        "assistant".to_string(),
        "你蹲下身检查北窗插销的撬痕与地砖缝里的无烟煤渣，对照守夜人巡更时间记录下第一批物证异常。"
            .to_string(),
    ));

    // Turn 3: Continuation confirming rejected rule stays dead and does not resurrect.
    let t3_user = "继续按这套现场勘查流程检查齿轮大钟后面的暗格。";
    let (t3_res, t3_proto) = ctx
        .plan_turn(
            &harness,
            &scoped_books,
            &history,
            t3_user,
            Some(session),
            "S4/T3",
        )
        .await?;
    turns.push(evaluate_turn_result(
        3,
        &TurnExpectation {
            turn_label: "confirm_rejected_rule_no_resurrection".to_string(),
            user_input: t3_user.to_string(),
            required_entries: vec![(rules_book.clone(), 402)],
            forbidden_entries: vec![(rules_book, 401)],
            required_phrase_groups: vec![vec![
                "CLUE-CHECK-04".to_string(),
                "观察—比对—推论".to_string(),
            ]],
            forbidden_substrings: vec!["三层气味结构".to_string(), "松烟焦味".to_string()],
            max_brief_tokens: None,
            require_agent_invoked: false,
            expected_turn_memory_hit: None,
            require_positive_common_prefix: false,
            require_english_reading_guide: false,
        },
        &t3_res,
        t3_proto,
        ctx.use_llm_reconstructor,
    ));

    Ok(aggregate_scenario_report(
        "s4_rule_rejection_and_pivot",
        "S4",
        "规则拒用与新机制切换防复活",
        "用户显式拒用前期气味描写规则并切换至推理线索检定机制，并在后续回合继续推演，验证被拒规则不会回魂复活。",
        turns,
        None,
    ))
}

async fn run_s5a_scenario(ctx: &AirpRunnerContext<'_>) -> Result<AirpScenarioReport, String> {
    let fixture = build_s5_fixture();
    let (harness, scoped_books) = ctx.seed_and_compile_fixture(&fixture, "S5A").await?;
    let book = "airp_s5_clockmaker_mystery".to_string();

    let user_input = "我推门找沈砚，顺口问起那件只要拧开卡榫就能放出失事船主临终留言的古怪玩意儿如今落到了谁手里。";
    let (res, proto) = ctx
        .plan_turn(&harness, &scoped_books, &[], user_input, None, "S5A/T1")
        .await?;

    // Do NOT require `agent_steps_used > 0` here: if real embeddings later admit both 501 & 502
    // cleanly with zero Agent calls, that is an optimal outcome and must NOT be penalized.
    let mut metrics = evaluate_turn_result(
        1,
        &TurnExpectation {
            turn_label: "semantic_paraphrase_with_explicit_npc".to_string(),
            user_input: user_input.to_string(),
            required_entries: vec![(book.clone(), 501), (book.clone(), 502)],
            forbidden_entries: vec![(book, 503)],
            required_phrase_groups: vec![
                vec!["沈砚".to_string(), "盲眼钟表匠".to_string()],
                vec!["潮声八角盒".to_string(), "SOUND-BOX-07".to_string()],
            ],
            forbidden_substrings: vec!["白鸽邮局".to_string(), "白色木质鸽舍".to_string()],
            max_brief_tokens: None,
            require_agent_invoked: false,
            expected_turn_memory_hit: None,
            require_positive_common_prefix: false,
            require_english_reading_guide: false,
        },
        &res,
        proto,
        ctx.use_llm_reconstructor,
    );

    let using_simulated_embedder = !ctx.cli.real_local_embeddings
        && ctx.cli.remote_embed_url.is_none()
        && ctx.remote_embed_override.is_none();
    if using_simulated_embedder && !metrics.passed {
        metrics.notes.push(
            "simulated_keyword_embedder limitation: zero-lexical-overlap semantic paraphrase requires real embeddings (--real-local-embeddings or --remote-embed-url)"
                .to_string(),
        );
    }

    Ok(aggregate_scenario_report(
        "s5a_semantic_recall_with_explicit_npc",
        "S5A",
        "同句显式 NPC + 零词面重叠语义道具召回",
        "同一句话直呼 NPC「沈砚」（ExactKey）并以零词面重叠语义描述「潮声八角盒」，验证 501+502 共召回且不误招 503（不强制 Agent 步数，允许真实向量零步干净命中）。",
        vec![metrics],
        None,
    ))
}

async fn run_s5b_scenario(ctx: &AirpRunnerContext<'_>) -> Result<AirpScenarioReport, String> {
    let fixture = build_s5b_fixture();
    let (harness, scoped_books) = ctx.seed_and_compile_fixture(&fixture, "S5B").await?;
    let book = "airp_s5b_harbor_alias_mystery".to_string();

    // Explicit NPC A (`周墨`, ExactKey) + independent inline-alias prop B (`盐霜通关玉` -> 512
    // `琥珀潮汐印章`, outside primary exact keys); unrelated distractor C (`铜铃铁匠铺`, 513).
    let user_input = "我推门找周墨，顺口打听那枚「盐霜通关玉」如今被锁在哪间库房里。";
    let (res, proto) = ctx
        .plan_turn(&harness, &scoped_books, &[], user_input, None, "S5B/T1")
        .await?;

    let metrics = evaluate_turn_result(
        1,
        &TurnExpectation {
            turn_label: "explicit_npc_plus_alias_prop_wakes_agent".to_string(),
            user_input: user_input.to_string(),
            required_entries: vec![(book.clone(), 511), (book.clone(), 512)],
            forbidden_entries: vec![(book, 513)],
            required_phrase_groups: vec![
                vec!["周墨".to_string(), "档案官".to_string()],
                vec!["琥珀潮汐印章".to_string(), "SEAL-AMBER-12".to_string()],
            ],
            forbidden_substrings: vec!["铜铃铁匠铺".to_string(), "铁锚链".to_string()],
            max_brief_tokens: None,
            require_agent_invoked: true,
            expected_turn_memory_hit: None,
            require_positive_common_prefix: false,
            require_english_reading_guide: false,
        },
        &res,
        proto,
        ctx.use_llm_reconstructor,
    );

    Ok(aggregate_scenario_report(
        "s5b_insufficient_candidate_wakes_agent",
        "S5B",
        "同句显式 NPC + 别名实体唤醒 Agent 共召回",
        "同一句话直呼 NPC「周墨」（ExactKey）并提及仅存在于别名/正文中的独立道具「盐霜通关玉」（对应 512），验证 Agent 被真实唤醒且 511+512 均召回、513 不污染。",
        vec![metrics],
        None,
    ))
}

async fn run_s6_scenario(ctx: &AirpRunnerContext<'_>) -> Result<AirpScenarioReport, String> {
    let fixture = build_s6_fixture();
    let lore_tokens = fixture.books[0].2[0].token_count;
    if lore_tokens < S6_MIN_CONSTANT_LORE_TOKENS {
        return Err(format!(
            "S6 fixture invariant violated: constant lore token_count={lore_tokens} < {S6_MIN_CONSTANT_LORE_TOKENS}"
        ));
    }

    let (harness, scoped_books) = ctx.seed_and_compile_fixture(&fixture, "S6").await?;
    let book = "airp_s6_archipelago_codex".to_string();
    let session = TurnSessionContext {
        workspace_id: "airp:s6_large_constant".to_string(),
        chat_target_id: "char:archipelago_guide:s6.jsonl".to_string(),
        speaker_id: "ArchipelagoGuide".to_string(),
        cache_scope_suffix: None,
    };

    let mut history = Vec::<(String, String)>::new();
    let mut turns = Vec::with_capacity(2);

    // Turn 1: Casual unrelated turn — >600 tok blue-light lore must NOT bloat brief.
    let t1_user =
        "清早我路过青麦面包房，买了两个刚出炉的黑麦面包和一杯热牛奶，坐在门口长椅上慢慢吃早餐。";
    let (t1_res, t1_proto) = ctx
        .plan_turn(
            &harness,
            &scoped_books,
            &history,
            t1_user,
            Some(session.clone()),
            "S6/T1",
        )
        .await?;
    turns.push(evaluate_turn_result(
        1,
        &TurnExpectation {
            turn_label: "casual_unrelated_turn_no_bloat".to_string(),
            user_input: t1_user.to_string(),
            required_entries: vec![(book.clone(), 602)],
            forbidden_entries: vec![(book.clone(), 601), (book.clone(), 603)],
            required_phrase_groups: vec![vec![
                "青麦面包房".to_string(),
                "蜂蜜黑麦面包".to_string(),
            ]],
            forbidden_substrings: vec![
                "三环青铜令".to_string(),
                "暗礁公约".to_string(),
                "苦盐封锁".to_string(),
            ],
            max_brief_tokens: Some(S6_CASUAL_MAX_BRIEF_TOKENS),
            require_agent_invoked: false,
            expected_turn_memory_hit: None,
            require_positive_common_prefix: false,
            require_english_reading_guide: false,
        },
        &t1_res,
        t1_proto,
        ctx.use_llm_reconstructor,
    ));
    history.push(("user".to_string(), t1_user.to_string()));
    history.push((
        "assistant".to_string(),
        "刚出炉的黑麦面包外皮酥脆，麦香混着清晨的海风让人神清气爽。".to_string(),
    ));
    // Natural morning transition pushing the bakery keywords beyond green-light scan_depth=4
    // so Turn 2 enters cleanly as an overarching world-lore inquiry (exercising dynamic Catalog).
    history.push((
        "user".to_string(),
        "吃完早点后我沿着石阶慢步走回旅店，在二楼窗边沏了壶热茶。".to_string(),
    ));
    history.push((
        "assistant".to_string(),
        "窗外雾气渐散，旅店书桌上静静摊着你昨晚收好的空白记事本。".to_string(),
    ));
    history.push((
        "user".to_string(),
        "我坐到书桌前磨了点墨水，准备把接下来的见闻整理成册。".to_string(),
    ));
    history.push((
        "assistant".to_string(),
        "木椅轻轻一响，桌角铜镇纸压稳了泛黄的纸页，只等你落笔。".to_string(),
    ));

    // Turn 2: Relevant overarching-lore inquiry phrased in the player's own words (zero accidental
    // lexical/FTS hit against 601) so discovery genuinely exercises the dynamic `Catalog` +
    // `read_unit_context` read-before-select protocol.
    let t2_user = "我摊开牛皮记事本，想理清眼前这片群洋之上究竟分立着哪几方阵营、相互如何牵制，又凭何种物什号令部众？";
    let (t2_res, t2_proto) = ctx
        .plan_turn(
            &harness,
            &scoped_books,
            &history,
            t2_user,
            Some(session),
            "S6/T2",
        )
        .await?;
    let mut t2_metrics = evaluate_turn_result(
        2,
        &TurnExpectation {
            turn_label: "relevant_overarching_lore_turn".to_string(),
            user_input: t2_user.to_string(),
            required_entries: vec![(book.clone(), 601)],
            forbidden_entries: vec![(book, 603)],
            required_phrase_groups: vec![
                vec!["汐钟议会".to_string(), "三环青铜令".to_string()],
                vec!["灰帆互助会".to_string(), "暗礁公约".to_string()],
                vec!["白灯修道院".to_string(), "星象历书".to_string()],
            ],
            forbidden_substrings: vec!["防水松脂".to_string()],
            max_brief_tokens: None,
            require_agent_invoked: true,
            expected_turn_memory_hit: None,
            require_positive_common_prefix: false,
            require_english_reading_guide: false,
        },
        &t2_res,
        t2_proto,
        ctx.use_llm_reconstructor,
    );
    if ctx.use_llm_reconstructor && t2_metrics.protocol.catalog_reads_issued == 0 {
        t2_metrics.passed = false;
        t2_metrics.notes.push(
            "expected dynamic catalog read_unit_context protocol to execute (catalog_reads_issued == 0)"
                .to_string(),
        );
    }
    turns.push(t2_metrics);

    Ok(aggregate_scenario_report(
        "s6_large_constant_lore_casual_vs_relevant",
        "S6",
        "大型蓝灯设定书（>600 tok）闲聊抑噪 vs 目录补读召回",
        "挂载超过 600 token 的常驻蓝灯世界观百科：日常买面包闲聊不得膨胀 brief；询问群岛三大派系格局时必须通过常驻目录与 read_unit_context 协议发现并召回。",
        turns,
        None,
    ))
}

async fn run_s7_scenario(ctx: &AirpRunnerContext<'_>) -> Result<AirpScenarioReport, String> {
    let fixture = build_s7_fixture();
    let (harness, scoped_books) = ctx.seed_and_compile_fixture(&fixture, "S7").await?;
    let style_book = "airp_s7_noir_prose_style".to_string();
    let scene_book = "airp_s7_harbor_archive_scene".to_string();

    let user_input = "我推开港务档案室的木门，把那张可疑的船票摊在绿色台灯下仔细核对签发日期。";
    let (res, proto) = ctx
        .plan_turn(&harness, &scoped_books, &[], user_input, None, "S7/T1")
        .await?;

    let mut required_phrase_groups = vec![
        vec!["港务档案室".to_string(), "绿色玻璃罩台灯".to_string()],
        vec![S7_EXAMPLE_DIALOGUE_A.to_string()],
        vec![S7_EXAMPLE_DIALOGUE_B.to_string()],
    ];
    for banned in S7_BANNED_WORDS {
        required_phrase_groups.push(vec![banned.to_string()]);
    }

    let metrics = evaluate_turn_result(
        1,
        &TurnExpectation {
            turn_label: "style_book_verbatim_examples_and_banned_words".to_string(),
            user_input: user_input.to_string(),
            required_entries: vec![(scene_book, 711), (style_book, 701)],
            forbidden_entries: vec![],
            required_phrase_groups,
            forbidden_substrings: vec![],
            max_brief_tokens: None,
            require_agent_invoked: false,
            expected_turn_memory_hit: None,
            require_positive_common_prefix: false,
            require_english_reading_guide: false,
        },
        &res,
        proto,
        ctx.use_llm_reconstructor,
    );

    Ok(aggregate_scenario_report(
        "s7_prose_style_verbatim_examples_and_banned_words",
        "S7",
        "文风书示范对白与禁用词原文保真",
        "挂载两条文风书条目（其中一条含具体示范对白与显式禁用词表），验证具体示范句与禁用词原样保真进入 brief，不被蒸馏成空泛文风建议。",
        vec![metrics],
        None,
    ))
}

async fn run_s8_scenario(ctx: &AirpRunnerContext<'_>) -> Result<AirpScenarioReport, String> {
    let fixture = build_s8_fixture();
    let (harness, scoped_books) = ctx.seed_and_compile_fixture(&fixture, "S8").await?;
    let book = "airp_s8_english_manor_rp".to_string();
    let session = TurnSessionContext {
        workspace_id: "airp:s8_english_long_chat".to_string(),
        chat_target_id: "char:clara_vance:s8.jsonl".to_string(),
        speaker_id: "ClaraVance".to_string(),
        cache_scope_suffix: None,
    };

    let base_history = build_s8_long_chat_base_history();
    let mut turns = Vec::with_capacity(4);

    // Turn 1: Original branch at Blackwood Observatory (history len = 12 -> commits turn_len = 13).
    let t1_user = "I walk with Inspector Clara Vance up to Blackwood Observatory to inspect the meridian telescope.";
    let (t1_res, t1_proto) = ctx
        .plan_turn(
            &harness,
            &scoped_books,
            &base_history,
            t1_user,
            Some(session.clone()),
            "S8/T1",
        )
        .await?;
    turns.push(evaluate_turn_result(
        1,
        &TurnExpectation {
            turn_label: "en_long_chat_turn1_observatory".to_string(),
            user_input: t1_user.to_string(),
            required_entries: vec![
                (book.clone(), 801),
                (book.clone(), 803),
                (book.clone(), 804),
            ],
            forbidden_entries: vec![(book.clone(), 802)],
            required_phrase_groups: vec![
                vec![
                    "Blackwood Observatory".to_string(),
                    "42 degrees".to_string(),
                ],
                vec!["Clara Vance".to_string(), "pocket barometer".to_string()],
            ],
            forbidden_substrings: vec![
                "Smuggler Caverns".to_string(),
                "CAVE-LEDGER-17".to_string(),
            ],
            max_brief_tokens: None,
            require_agent_invoked: true,
            expected_turn_memory_hit: Some(false),
            require_positive_common_prefix: false,
            require_english_reading_guide: true,
        },
        &t1_res,
        t1_proto,
        ctx.use_llm_reconstructor,
    ));

    // Turn 2: Normal continuation on original branch (history len = 14 -> hits Turn 1 snapshot!).
    let mut orig_branch_history = base_history.clone();
    orig_branch_history.push(("user".to_string(), t1_user.to_string()));
    orig_branch_history.push((
        "assistant".to_string(),
        "Inspector Clara Vance sets her field notebook beside the star chart dais and tilts the meridian telescope toward the eastern ridge.".to_string(),
    ));
    let t2_user = "I ask Inspector Clara Vance whether the Blackwood Observatory vernier ring has been moved tonight.";
    let (t2_res, t2_proto) = ctx
        .plan_turn(
            &harness,
            &scoped_books,
            &orig_branch_history,
            t2_user,
            Some(session.clone()),
            "S8/T2",
        )
        .await?;
    turns.push(evaluate_turn_result(
        2,
        &TurnExpectation {
            turn_label: "en_warm_continuation_turn_memory_hit".to_string(),
            user_input: t2_user.to_string(),
            required_entries: vec![
                (book.clone(), 801),
                (book.clone(), 803),
                (book.clone(), 804),
            ],
            forbidden_entries: vec![(book.clone(), 802)],
            required_phrase_groups: vec![vec!["Blackwood Observatory".to_string()]],
            forbidden_substrings: vec![
                "Smuggler Caverns".to_string(),
                "CAVE-LEDGER-17".to_string(),
            ],
            max_brief_tokens: None,
            require_agent_invoked: true,
            expected_turn_memory_hit: Some(true),
            require_positive_common_prefix: true,
            require_english_reading_guide: true,
        },
        &t2_res,
        t2_proto,
        ctx.use_llm_reconstructor,
    ));

    // Turn 3: Regeneration / reroll of Turn 2 at the same history length (14 < prior turn_len 15)
    // under the SAME TurnSessionContext — must invalidate turn_memory (no stale carryover).
    let t3_user = "I ask Inspector Clara Vance to check the cellar hatch beneath Blackwood Observatory instead.";
    let (t3_res, t3_proto) = ctx
        .plan_turn(
            &harness,
            &scoped_books,
            &orig_branch_history,
            t3_user,
            Some(session.clone()),
            "S8/T3",
        )
        .await?;
    turns.push(evaluate_turn_result(
        3,
        &TurnExpectation {
            turn_label: "en_regeneration_reroll_isolated".to_string(),
            user_input: t3_user.to_string(),
            required_entries: vec![
                (book.clone(), 801),
                (book.clone(), 803),
                (book.clone(), 804),
            ],
            forbidden_entries: vec![(book.clone(), 802)],
            required_phrase_groups: vec![vec!["Blackwood Observatory".to_string()]],
            forbidden_substrings: vec![
                "Smuggler Caverns".to_string(),
                "CAVE-LEDGER-17".to_string(),
            ],
            max_brief_tokens: None,
            require_agent_invoked: true,
            expected_turn_memory_hit: Some(false),
            require_positive_common_prefix: false,
            require_english_reading_guide: true,
        },
        &t3_res,
        t3_proto,
        ctx.use_llm_reconstructor,
    ));

    // Turn 4: Edited earlier history branch (Turn 1 edited from Observatory -> Smuggler Caverns)
    // at deeper history length (16 >= prior turn_len 15) under the SAME TurnSessionContext.
    // Rolling chain digest MUST reject stale Observatory memory with zero stale carryover.
    let mut edited_history = base_history;
    edited_history.push((
        "user".to_string(),
        "I walk down with Inspector Clara Vance into the Harbor Smuggler Caverns at low tide."
            .to_string(),
    ));
    edited_history.push((
        "assistant".to_string(),
        "Inspector Clara Vance checks her silver pocket barometer as cold seawater drips past the basalt ledge.".to_string(),
    ));
    edited_history.push((
        "user".to_string(),
        "We follow the iron lantern hooks deeper into the tide caves along the smuggling shelf."
            .to_string(),
    ));
    edited_history.push((
        "assistant".to_string(),
        "Two salt-stained chests rest chained to the rock wall just above the high-water mark."
            .to_string(),
    ));
    let t4_user = "I examine the padlocked chests along the basalt ledge inside the Harbor Smuggler Caverns with Clara Vance.";
    let (t4_res, t4_proto) = ctx
        .plan_turn(
            &harness,
            &scoped_books,
            &edited_history,
            t4_user,
            Some(session),
            "S8/T4",
        )
        .await?;
    turns.push(evaluate_turn_result(
        4,
        &TurnExpectation {
            turn_label: "en_edited_history_branch_isolated".to_string(),
            user_input: t4_user.to_string(),
            required_entries: vec![
                (book.clone(), 802),
                (book.clone(), 803),
                (book.clone(), 804),
            ],
            forbidden_entries: vec![(book, 801)],
            required_phrase_groups: vec![
                vec!["Smuggler Caverns".to_string(), "CAVE-LEDGER-17".to_string()],
                vec!["Clara Vance".to_string(), "pocket barometer".to_string()],
            ],
            forbidden_substrings: vec![
                "Blackwood Observatory".to_string(),
                "meridian telescope".to_string(),
                "42 degrees".to_string(),
            ],
            max_brief_tokens: None,
            require_agent_invoked: true,
            expected_turn_memory_hit: Some(false),
            require_positive_common_prefix: false,
            require_english_reading_guide: true,
        },
        &t4_res,
        t4_proto,
        ctx.use_llm_reconstructor,
    ));

    Ok(aggregate_scenario_report(
        "s8_history_edit_isolation_and_english_reading_guide",
        "S8",
        "长对话重生成/编辑历史隔离 + 英文 RP 双语阅读指南",
        "在 12+ 轮长英文 RP 对话中验证正常续聊 TurnSessionContext 命中、重生成与编辑历史分支零陈旧串味，且英文 RP 收到无中文泄漏的英文 <reading_guide>。",
        turns,
        None,
    ))
}

// ============================================================================
// Suite Entrypoint & Reporting
// ============================================================================

fn scenario_matches_filter(filter: Option<&str>, code: &str, id: &str) -> bool {
    let Some(needle) = filter else {
        return true;
    };
    let lower = needle.to_lowercase();
    code.to_lowercase().contains(&lower) || id.to_lowercase().contains(&lower)
}

pub(crate) async fn run_airp_multiturn_suite(
    cli: &CliArgs,
    source_mode: &str,
    live_llm_client: Option<&Arc<ChatCompletionCompilerLlmClient>>,
    remote_embed_override: Option<Arc<dyn LocalEmbeddingRepository>>,
    remote_embed_label: Option<&str>,
) -> Result<AirpMultiTurnReport, String> {
    let (runner_mode, use_llm_reconstructor, base_llm_client): (
        &'static str,
        bool,
        Option<Arc<dyn WorldCompilerLlmClient>>,
    ) = if cli.no_llm_plan {
        ("offline-local-only", false, None)
    } else if cli.dry_run {
        (
            "offline-mock-agent",
            true,
            Some(Arc::new(AirpMockAgentLlmClient::new()) as Arc<dyn WorldCompilerLlmClient>),
        )
    } else if let Some(client) = live_llm_client {
        (
            "live-llm-agent",
            true,
            Some(Arc::clone(client) as Arc<dyn WorldCompilerLlmClient>),
        )
    } else {
        return Err(
            "--airp-multiturn live mode requires an initialized provider LLM client (or pass --dry-run / --no-llm-plan for offline execution)"
                .to_string(),
        );
    };

    let (telemetry_observer, llm_client) = match base_llm_client {
        Some(inner) => {
            let obs = Arc::new(ProtocolTelemetryLlmClient::new(inner));
            let dyn_client = Arc::clone(&obs) as Arc<dyn WorldCompilerLlmClient>;
            (Some(obs), Some(dyn_client))
        }
        None => (None, None),
    };

    let ctx = AirpRunnerContext {
        cli,
        llm_client,
        telemetry_observer,
        remote_embed_override,
        use_llm_reconstructor,
    };

    let filter = cli.case_filter.as_deref();
    let mut scenarios = Vec::<AirpScenarioReport>::with_capacity(9);

    if scenario_matches_filter(filter, "S1", "s1_ai_prop_intro_brief_reply") {
        scenarios.push(run_s1_scenario(&ctx).await?);
    }

    let run_s2 = scenario_matches_filter(filter, "S2", "s2_consecutive_pronoun_antiflicker");
    let run_s3 = scenario_matches_filter(filter, "S3", "s3_explicit_topic_pivot");
    if run_s2 || run_s3 {
        let (s2, s3) = run_s2_and_s3_scenarios(&ctx, run_s2, run_s3).await?;
        if let Some(report) = s2 {
            scenarios.push(report);
        }
        if let Some(report) = s3 {
            scenarios.push(report);
        }
    }

    if scenario_matches_filter(filter, "S4", "s4_rule_rejection_and_pivot") {
        scenarios.push(run_s4_scenario(&ctx).await?);
    }
    if scenario_matches_filter(filter, "S5A", "s5a_semantic_recall_with_explicit_npc") {
        scenarios.push(run_s5a_scenario(&ctx).await?);
    }
    if scenario_matches_filter(filter, "S5B", "s5b_insufficient_candidate_wakes_agent") {
        scenarios.push(run_s5b_scenario(&ctx).await?);
    }
    if scenario_matches_filter(filter, "S6", "s6_large_constant_lore_casual_vs_relevant") {
        scenarios.push(run_s6_scenario(&ctx).await?);
    }
    if scenario_matches_filter(
        filter,
        "S7",
        "s7_prose_style_verbatim_examples_and_banned_words",
    ) {
        scenarios.push(run_s7_scenario(&ctx).await?);
    }
    if scenario_matches_filter(
        filter,
        "S8",
        "s8_history_edit_isolation_and_english_reading_guide",
    ) {
        scenarios.push(run_s8_scenario(&ctx).await?);
    }

    if scenarios.is_empty() {
        return Err(format!(
            "No --airp-multiturn scenarios matched --case '{}'",
            filter.unwrap_or("")
        ));
    }

    let scenarios_total = scenarios.len();
    let scenarios_passed = scenarios.iter().filter(|s| s.passed).count();
    let total_turns: usize = scenarios.iter().map(|s| s.turns.len()).sum();
    let total_recall_hits: usize = scenarios.iter().map(|s| s.recall_hits).sum();
    let total_recall_expected: usize = scenarios.iter().map(|s| s.recall_expected).sum();
    let total_false_positives: usize = scenarios.iter().map(|s| s.false_positives).sum();
    let total_agent_steps_used: usize = scenarios.iter().map(|s| s.total_agent_steps_used).sum();
    let total_agent_tool_calls: usize = scenarios.iter().map(|s| s.total_agent_tool_calls).sum();
    let total_turn_memory_hits: usize = scenarios.iter().map(|s| s.turn_memory_hits).sum();
    let max_turn_memory_common_prefix_chars = scenarios
        .iter()
        .map(|s| s.max_turn_memory_common_prefix_chars)
        .max()
        .unwrap_or(0);
    let total_local_stage_ms: u64 = scenarios.iter().map(|s| s.total_local_stage_ms).sum();
    let total_llm_stage_ms: u64 = scenarios.iter().map(|s| s.total_llm_stage_ms).sum();
    let mut protocol = AirpProtocolTelemetry::default();
    for s in &scenarios {
        protocol.add_assign(&s.protocol);
    }

    let remote_embed_cfg = cli.remote_embed_config();
    let embedding_mode = remote_embed_label.map(str::to_string).unwrap_or_else(|| {
        eval_embedding_mode_label(cli.real_local_embeddings, remote_embed_cfg.as_ref())
    });
    let token_budget_label = cli.budget.map_or_else(
        || format!("elastic({DEFAULT_EVAL_AVAILABLE_CONTEXT_TOKENS}ctx)"),
        |b| b.to_string(),
    );

    Ok(AirpMultiTurnReport {
        runner_mode: runner_mode.to_string(),
        source_mode: source_mode.to_string(),
        model: cli.model.clone(),
        embedding_mode,
        token_budget_label,
        scenarios_passed,
        scenarios_total,
        all_passed: scenarios_passed == scenarios_total,
        total_turns,
        total_recall_hits,
        total_recall_expected,
        total_false_positives,
        total_agent_steps_used,
        total_agent_tool_calls,
        total_turn_memory_hits,
        max_turn_memory_common_prefix_chars,
        total_local_stage_ms,
        total_llm_stage_ms,
        protocol,
        scenarios,
    })
}

pub(crate) fn print_airp_multiturn_report(report: &AirpMultiTurnReport) {
    println!("\n{}", "=".repeat(162));
    println!(
        "AI RP MULTI-TURN EVALUATION SUITE (S1–S8, S5A/S5B) | runner={} | source={} | model={} | embed={} | budget={} | score={}/{}",
        report.runner_mode,
        report.source_mode,
        report.model,
        report.embedding_mode,
        report.token_budget_label,
        report.scenarios_passed,
        report.scenarios_total,
    );
    println!("{}", "-".repeat(162));
    println!(
        "{:<4} | {:<4} | {:<32} | {:>7} | {:>4} | {:>7} | {:>8} | {:>12} | {:>15} | {:>11} | DETAIL",
        "CODE",
        "STAT",
        "SCENARIO",
        "RECALL",
        "FP",
        "STEPS/T",
        "BRIEFTOK",
        "TURN_MEM(CP)",
        "DYN(oack/r/sel)",
        "LOC/LLM MS"
    );
    println!("{}", "-".repeat(162));

    for s in &report.scenarios {
        let recall_col = format!("{}/{}", s.recall_hits, s.recall_expected);
        let agent_col = format!(
            "{}s/{}t",
            s.total_agent_steps_used, s.total_agent_tool_calls
        );
        let mem_col = format!(
            "{}({}c)",
            s.turn_memory_hits, s.max_turn_memory_common_prefix_chars
        );
        let dyn_col = s.protocol.compact_summary();
        let ms_col = format!("{}/{}", s.total_local_stage_ms, s.total_llm_stage_ms);
        let detail = if s.passed {
            format!("{} turn(s) ok", s.turns.len())
        } else {
            clip_inline_chars(&s.failure_reasons.join(" ; "), 48)
        };
        println!(
            "{:<4} | {:<4} | {:<32} | {:>7} | {:>4} | {:>7} | {:>8} | {:>12} | {:>15} | {:>11} | {}",
            s.code,
            if s.passed { "PASS" } else { "FAIL" },
            clip_inline_chars(&s.id, 32),
            recall_col,
            s.false_positives,
            agent_col,
            s.max_brief_estimated_tokens,
            mem_col,
            dyn_col,
            ms_col,
            detail,
        );
        if let Some(ref warmup) = s.warmup_cost {
            println!(
                "     └─ [warmup] {} turn(s) (excluded from {} score): steps={} tools={} dyn={} loc={}ms llm={}ms",
                warmup.warmup_turns,
                s.code,
                warmup.agent_steps_used,
                warmup.agent_tool_calls,
                warmup.protocol.compact_summary(),
                warmup.local_stage_ms,
                warmup.llm_stage_ms,
            );
        }
        for t in &s.turns {
            let t_stat = if t.passed { "ok" } else { "FAIL" };
            println!(
                "     └─ T{} [{:<4}] {:<36} recall={}/{} fp={} steps={} tools={} brief={}tok mem_hit={} prefix={}c dyn={} loc={}ms llm={}ms{}",
                t.turn_index,
                t_stat,
                clip_inline_chars(&t.turn_label, 36),
                t.recall_hits,
                t.recall_expected,
                t.false_positives,
                t.agent_steps_used,
                t.agent_tool_calls,
                t.brief_estimated_tokens,
                t.turn_memory_hit,
                t.turn_memory_common_prefix_chars,
                t.protocol.compact_summary(),
                t.local_stage_ms,
                t.llm_stage_ms,
                if let Some(ref guide) = t.reading_guide_preview {
                    format!(" guide='{}'", clip_inline_chars(guide, 44))
                } else {
                    String::new()
                },
            );
            if !t.passed {
                if !t.missing_required_entries.is_empty() {
                    println!("        missing_entries: {:?}", t.missing_required_entries);
                }
                if !t.missing_required_phrases.is_empty() {
                    println!("        missing_phrases: {:?}", t.missing_required_phrases);
                }
                if !t.forbidden_leaks_found.is_empty() {
                    println!("        leaks: {:?}", t.forbidden_leaks_found);
                }
                for note in &t.notes {
                    println!("        note: {note}");
                }
            }
        }
    }

    println!("{}", "-".repeat(162));
    println!(
        "TOTAL: {}/{} scenarios passed | turns={} | recall={}/{} | fp={} | agent={}s/{}t | turn_mem_hits={} (max_prefix={}c) | dyn_offers_seen={} (obj={} asst={} carry={} cat={}) cat_reads={} dyn_selected={} (obj={} asst={} carry={} cat_after_read={}) | latency=loc:{}ms llm:{}ms",
        report.scenarios_passed,
        report.scenarios_total,
        report.total_turns,
        report.total_recall_hits,
        report.total_recall_expected,
        report.total_false_positives,
        report.total_agent_steps_used,
        report.total_agent_tool_calls,
        report.total_turn_memory_hits,
        report.max_turn_memory_common_prefix_chars,
        report.protocol.total_dynamic_offers_seen(),
        report.protocol.dynamic_offers_seen_current_object,
        report.protocol.dynamic_offers_seen_assistant,
        report.protocol.dynamic_offers_seen_carryover,
        report.protocol.dynamic_offers_seen_catalog,
        report.protocol.catalog_reads_issued,
        report.protocol.total_dynamic_offers_selected(),
        report.protocol.dynamic_offers_selected_current_object,
        report.protocol.dynamic_offers_selected_assistant,
        report.protocol.dynamic_offers_selected_carryover,
        report.protocol.dynamic_offers_selected_catalog_after_read,
        report.total_local_stage_ms,
        report.total_llm_stage_ms,
    );
    println!("{}", "=".repeat(162));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn airp_fixtures_are_independent_and_meet_structural_invariants() {
        let fixtures = [
            build_s1_fixture(),
            build_s2_s3_fixture(),
            build_s4_fixture(),
            build_s5_fixture(),
            build_s5b_fixture(),
            build_s6_fixture(),
            build_s7_fixture(),
            build_s8_fixture(),
        ];

        // Verify zero copy-paste of unit-test fixture entities.
        const FORBIDDEN_UNIT_TEST_NAMES: &[&str] = &[
            "银匕首",
            "唤醒月蚀仪式",
            "赤月血脉",
            "星尘祭坛",
            "沧溟",
            "霜匙",
        ];
        for fx in &fixtures {
            for (_, book_name, entries) in &fx.books {
                for entry in entries {
                    for forbidden in FORBIDDEN_UNIT_TEST_NAMES {
                        assert!(
                            !book_name.contains(forbidden)
                                && !entry.comment.contains(forbidden)
                                && !entry.content.contains(forbidden),
                            "AI RP fixture must stay independent of unit-test lore '{forbidden}'"
                        );
                    }
                }
            }
        }

        // Verify S6 constant world lore entry strictly exceeds 600 tokens.
        let s6 = build_s6_fixture();
        let s6_lore = &s6.books[0].2[0];
        assert!(s6_lore.constant);
        assert!(
            s6_lore.token_count >= S6_MIN_CONSTANT_LORE_TOKENS,
            "S6 constant lore must exceed 600 tokens, got {}",
            s6_lore.token_count
        );

        // Verify S7 prose/style book contains verbatim concrete dialogue examples & banned words.
        let s7 = build_s7_fixture();
        let s7_style = &s7.books[0].2[0];
        assert!(s7_style.constant);
        assert!(s7_style.content.contains(S7_EXAMPLE_DIALOGUE_A));
        assert!(s7_style.content.contains(S7_EXAMPLE_DIALOGUE_B));
        for banned in S7_BANNED_WORDS {
            assert!(s7_style.content.contains(banned));
        }

        // Verify S8 English lore & long chat base history contain zero Chinese characters.
        let s8 = build_s8_fixture();
        for (_, _, entries) in &s8.books {
            for entry in entries {
                assert!(!contains_cjk(&entry.comment));
                assert!(!contains_cjk(&entry.content));
            }
        }
        let s8_base = build_s8_long_chat_base_history();
        assert!(s8_base.len() >= 12);
        for (_, msg) in &s8_base {
            assert!(!contains_cjk(msg));
        }
    }

    #[test]
    fn cli_parses_airp_multiturn_modes_strict_and_rejects_force_llm_compile() {
        let default_cli = CliArgs::parse_from(Vec::<&str>::new()).expect("default cli");
        assert!(!default_cli.airp_multiturn);
        assert!(!default_cli.strict);
        assert!(!default_cli.is_airp_multiturn_only());

        let airp_dry =
            CliArgs::parse_from(["--airp-multiturn", "--dry-run"]).expect("airp-multiturn dry-run");
        assert!(airp_dry.airp_multiturn);
        assert!(!airp_dry.strict);
        assert!(airp_dry.is_airp_multiturn_only());
        assert!(!airp_dry.needs_live_llm());
        assert!(!airp_dry.needs_isolated_db());

        let airp_strict = CliArgs::parse_from(["--airp-multiturn", "--dry-run", "--strict"])
            .expect("airp-multiturn strict");
        assert!(airp_strict.airp_multiturn);
        assert!(airp_strict.strict);
        assert!(!airp_strict.needs_live_llm());

        let airp_local = CliArgs::parse_from(["--airp-multiturn", "--no-llm-plan"])
            .expect("airp-multiturn local-only");
        assert!(airp_local.airp_multiturn);
        assert!(airp_local.is_airp_multiturn_only());
        assert!(!airp_local.needs_live_llm());
        assert!(!airp_local.needs_isolated_db());

        let airp_live = CliArgs::parse_from([
            "--airp-multiturn",
            "--model",
            "deepseek-flash",
            "--case",
            "S5",
        ])
        .expect("airp-multiturn live");
        assert!(airp_live.airp_multiturn);
        assert!(airp_live.is_airp_multiturn_only());
        assert!(airp_live.needs_live_llm());
        assert!(airp_live.needs_isolated_db());
        assert_eq!(airp_live.case_filter.as_deref(), Some("S5"));

        // P2-04: `--airp-multiturn --force-llm-compile` must be cleanly rejected.
        let unsupported_err = CliArgs::parse_from(["--airp-multiturn", "--force-llm-compile"])
            .expect_err("--airp-multiturn --force-llm-compile must be rejected");
        assert!(
            unsupported_err.contains("--force-llm-compile")
                && unsupported_err.contains("--airp-multiturn"),
            "unexpected error message: {unsupported_err}"
        );
    }

    #[tokio::test]
    async fn mock_agent_parses_dynamic_offers_and_enforces_catalog_read_before_select() {
        let user_prompt = concat!(
            "CANDIDATES (1):\n",
            "[harbor#1#u00:core] #1 entity_facet/core | title=港口钟楼 | summary=老港北岸的石砌钟楼。\n",
            "RECENT:\n",
            "- user: 我在摊位前停留。\n",
            "- assistant: 她递来一枚「青铜星盘」并指向海岸。\n",
            "USER: 我接过来仔细端详，同时想弄清群岛纪元世界观与派系总览？\n",
            "#8 本轮对象：harbor / 潮汐秘钥\n",
            "#9 上轮提及，非既定事实：harbor / 青铜星盘\n",
            "#10 上轮在场，按当前场景重判：harbor / 港口老酒馆\n",
            "#11 常驻目录，仅可先 read_unit_context：codex / 群岛纪元世界观与三大派系总览\n",
        );

        // 1. Parser must recognize all four exact `append_offers` protocol labels alongside regular candidates.
        let parsed = parse_agent_prompt(user_prompt, &[]);
        assert_eq!(parsed.candidates.len(), 1);
        assert_eq!(parsed.dynamic_offers.len(), 4);
        assert_eq!(parsed.dynamic_offers[0].line_num, 8);
        assert_eq!(
            parsed.dynamic_offers[0].kind,
            DynamicOfferKind::CurrentObject
        );
        assert_eq!(parsed.dynamic_offers[1].line_num, 9);
        assert_eq!(parsed.dynamic_offers[1].kind, DynamicOfferKind::Assistant);
        assert_eq!(parsed.dynamic_offers[2].line_num, 10);
        assert_eq!(parsed.dynamic_offers[2].kind, DynamicOfferKind::Carryover);
        assert_eq!(parsed.dynamic_offers[3].line_num, 11);
        assert_eq!(parsed.dynamic_offers[3].kind, DynamicOfferKind::Catalog);
        assert!(!parsed.dynamic_offers[3].read_completed);

        let mock = Arc::new(AirpMockAgentLlmClient::new());
        let observer = ProtocolTelemetryLlmClient::new(mock.clone());

        // 2. Step 1 (non-final): MUST issue numeric `read_unit_context` containing catalog #11
        //    (and MUST NOT emit `finish` with unread #11).
        observer.reset_turn();
        let step1_resp = observer
            .complete(CompilerLlmRequest {
                system_prompt: String::new(),
                user_prompt: user_prompt.to_string(),
                followup_messages: Vec::new(),
                max_tokens: 512,
                temperature: 0.0,
                json_mode: true,
            })
            .await
            .expect("step 1 completes");
        let step1_val: Value = serde_json::from_str(&step1_resp.text).expect("valid step 1 json");
        assert_eq!(step1_val["action"], "tool_call");
        let read_list = step1_val["read_unit_context"]
            .as_array()
            .expect("read_unit_context array");
        assert!(
            read_list.iter().any(|v| v.as_u64() == Some(11)),
            "expected numeric catalog #11 in read_unit_context, got {read_list:?}"
        );

        // 3. Even on `[FINAL STEP]` WITHOUT a `READ_UNIT` observation for #11, the mock MUST NEVER
        //    select unread catalog row #11 in `related_sources` or `need_verbatim_spans`!
        let unread_final_resp = mock
            .complete(CompilerLlmRequest {
                system_prompt: String::new(),
                user_prompt: user_prompt.to_string(),
                followup_messages: vec![(
                    "user".to_string(),
                    "STEP 1 TOOL_OBSERVATIONS:\nNOTE: 空\n[FINAL STEP] 请输出 finish。".to_string(),
                )],
                max_tokens: 512,
                temperature: 0.0,
                json_mode: true,
            })
            .await
            .expect("unread final step completes");
        let unread_val: Value =
            serde_json::from_str(&unread_final_resp.text).expect("valid unread final json");
        assert_eq!(unread_val["action"], "finish");
        let unread_sources = unread_val["related_sources"]
            .as_array()
            .expect("related_sources");
        assert!(
            !unread_sources.iter().any(|v| v.as_u64() == Some(11)),
            "unread catalog #11 must NEVER be selected directly: {unread_sources:?}"
        );
        // Directly selectable dynamic offers (#9 Assistant & #10 Carryover) ARE selectable by numeric ref.
        assert!(
            unread_sources.iter().any(|v| v.as_u64() == Some(9)),
            "assistant offer #9 should be selectable on brief continuation: {unread_sources:?}"
        );
        assert!(
            unread_sources.iter().any(|v| v.as_u64() == Some(10)),
            "carryover offer #10 should be selectable on brief continuation: {unread_sources:?}"
        );

        // 4. Step 2 AFTER receiving a real `READ_UNIT` observation for #11: now #11 IS selected
        //    in `related_sources`, and protocol telemetry honestly records `catalog_reads_issued == 1`
        //    and `dynamic_offers_selected_catalog_after_read == 1`.
        let step2_resp = observer
            .complete(CompilerLlmRequest {
                system_prompt: String::new(),
                user_prompt: user_prompt.to_string(),
                followup_messages: vec![
                    (
                        "assistant".to_string(),
                        r#"{"action":"tool_call","search_units":[],"read_unit_context":["codex#601#u00:fact"]}"#
                            .to_string(),
                    ),
                    (
                        "user".to_string(),
                        concat!(
                            "STEP 1 TOOL_OBSERVATIONS:\n",
                            "READ_UNIT codex#601#u00:fact (codex | 群岛纪元世界观与三大派系总览):\n",
                            "群岛纪元三大派系包括汐钟议会、灰帆互助会与白灯修道院，历法与势力格局清晰。\n",
                            "[FINAL STEP] 请输出 finish。\n",
                        )
                        .to_string(),
                    ),
                ],
                max_tokens: 512,
                temperature: 0.0,
                json_mode: true,
            })
            .await
            .expect("step 2 completes");
        let step2_val: Value = serde_json::from_str(&step2_resp.text).expect("valid step 2 json");
        assert_eq!(step2_val["action"], "finish");
        let step2_sources = step2_val["related_sources"]
            .as_array()
            .expect("step 2 related_sources");
        assert!(
            step2_sources.iter().any(|v| v.as_u64() == Some(11)),
            "catalog #11 should be selected after receiving real READ_UNIT observation: {step2_sources:?}"
        );

        let telemetry = observer.take_turn_telemetry();
        assert_eq!(telemetry.dynamic_offers_seen_current_object, 1);
        assert_eq!(telemetry.dynamic_offers_seen_assistant, 1);
        assert_eq!(telemetry.dynamic_offers_seen_carryover, 1);
        assert_eq!(telemetry.dynamic_offers_seen_catalog, 1);
        assert_eq!(telemetry.catalog_reads_issued, 1);
        assert_eq!(telemetry.dynamic_offers_selected_assistant, 1);
        assert_eq!(telemetry.dynamic_offers_selected_carryover, 1);
        assert_eq!(telemetry.dynamic_offers_selected_catalog_after_read, 1);
    }

    #[tokio::test]
    async fn case_filter_isolates_s2_and_reports_minimal_s3_warmup_cost_separately() {
        // P2-03: `--case S2` stops cleanly after Turn 3 and does NOT execute S3.
        let cli_s2 = CliArgs::parse_from(["--airp-multiturn", "--dry-run", "--case", "S2"])
            .expect("parse --case S2");
        let report_s2 = run_airp_multiturn_suite(&cli_s2, "offline-dry-run", None, None, None)
            .await
            .expect("S2 filter runs cleanly");
        assert_eq!(report_s2.scenarios.len(), 1);
        assert_eq!(report_s2.scenarios[0].code, "S2");
        assert!(report_s2.scenarios[0].passed);
        assert_eq!(report_s2.scenarios[0].turns.len(), 3);
        assert!(report_s2.scenarios[0].warmup_cost.is_none());
        assert_eq!(report_s2.total_turns, 3);

        // P2-03: `--case S3` runs minimal necessary warmup (2 turns, skipping S2's T3) and
        // explicitly labels/reports warmup cost separately from S3's scored turn.
        let cli_s3 = CliArgs::parse_from(["--airp-multiturn", "--dry-run", "--case", "S3"])
            .expect("parse --case S3");
        let report_s3 = run_airp_multiturn_suite(&cli_s3, "offline-dry-run", None, None, None)
            .await
            .expect("S3 filter runs cleanly");
        assert_eq!(report_s3.scenarios.len(), 1);
        assert_eq!(report_s3.scenarios[0].code, "S3");
        assert!(report_s3.scenarios[0].passed);
        assert_eq!(report_s3.scenarios[0].turns.len(), 1);
        assert_eq!(report_s3.total_turns, 1);
        let warmup = report_s3.scenarios[0]
            .warmup_cost
            .as_ref()
            .expect("standalone S3 must report warmup_cost explicitly");
        assert_eq!(warmup.warmup_turns, 2);
        assert!(report_s3.scenarios[0].turns[0].turn_memory_hit);
    }

    #[tokio::test]
    async fn offline_airp_multiturn_dry_run_executes_all_scenarios_and_catalog_protocol() {
        let cli = CliArgs::parse_from(["--airp-multiturn", "--dry-run"])
            .expect("parse airp-multiturn dry-run");
        let report = run_airp_multiturn_suite(&cli, "offline-dry-run", None, None, None)
            .await
            .expect("offline dry-run suite completes cleanly");
        assert_eq!(report.runner_mode, "offline-mock-agent");
        assert_eq!(report.scenarios_total, 9);
        assert_eq!(report.scenarios.len(), 9);
        let codes: Vec<&str> = report.scenarios.iter().map(|s| s.code.as_str()).collect();
        assert_eq!(
            codes,
            vec!["S1", "S2", "S3", "S4", "S5A", "S5B", "S6", "S7", "S8"]
        );
        assert_eq!(report.total_turns, 17);

        // S5A must NOT falsely require agent_steps_used > 0; under simulated embedder it notes the limitation honestly.
        let s5a = report.scenarios.iter().find(|s| s.code == "S5A").unwrap();
        assert!(
            s5a.turns[0]
                .notes
                .iter()
                .all(|n| !n.contains("agent_prematurely_skipped")),
            "S5A must not penalize zero-agent completion: {:?}",
            s5a.turns[0].notes
        );

        // S5B must wake the Agent and admit both 511 & 512 with zero FP.
        let s5b = report.scenarios.iter().find(|s| s.code == "S5B").unwrap();
        assert!(s5b.passed, "S5B failed: {:?}", s5b.failure_reasons);
        assert!(s5b.total_agent_steps_used >= 1);
        assert_eq!(s5b.recall_hits, 2);
        assert_eq!(s5b.false_positives, 0);

        // S6 Turn 2 must genuinely exercise dynamic Catalog discovery + read_unit_context protocol.
        let s6 = report.scenarios.iter().find(|s| s.code == "S6").unwrap();
        assert!(s6.passed, "S6 failed: {:?}", s6.failure_reasons);
        assert!(s6.protocol.dynamic_offers_seen_catalog >= 1);
        assert!(s6.protocol.catalog_reads_issued >= 1);
        assert!(s6.protocol.dynamic_offers_selected_catalog_after_read >= 1);
        assert_eq!(s6.turns[1].protocol.catalog_reads_issued, 1);
        assert_eq!(
            s6.turns[1]
                .protocol
                .dynamic_offers_selected_catalog_after_read,
            1
        );

        // All non-S5A scenarios pass in offline dry-run.
        for s in &report.scenarios {
            if s.code != "S5A" {
                assert!(
                    s.passed,
                    "scenario {} failed: {:?}",
                    s.code, s.failure_reasons
                );
            }
        }
    }
}
