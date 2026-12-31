use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::Mutex;

use crate::errors::ApplicationError;
use crate::services::world_compiler_service::WorldCompilerService;
use crate::services::world_compiler_service::llm_client::{
    CompilerLlmRequest, CompilerLlmResponse, WorldCompilerLlmClient,
};
use crate::services::world_compiler_service::offline_compiler::CompileBooksOptions;
use crate::services::world_compiler_service::planner::retrieval::{
    build_book_scope_by_name, ordered_unique_book_names, retrieve_and_score_candidates,
};
use crate::services::world_compiler_service::planner::router_lookup_tests::{
    StubWorldCompilerRepo, StubWorldInfoRepo, make_entry,
};
use crate::services::world_compiler_service::planner::signals::build_query_signals;
use crate::services::world_compiler_service::planner::{
    PlannedWorldContextRequest, WorldCompilerTurnTrace,
};
use tt_domain::errors::DomainError;
use tt_domain::models::world_info::WorldBookScope;
use tt_domain::models::world_info::compiler::{
    CompiledBookManifest, CompiledBookScopeView, CompiledDependencyEdge, CompiledEntityAlias,
    CompiledEntryBundle, CompiledEntryRecord, CompiledTriple, CompiledUnit, CompilerSourceMode,
    DependencyPolarity, DependencyRelation, EdgeResolutionSource, EntryAudience, EntrySemanticRole,
    TripleViewKind, UnitKind, WORLD_IR_VERSION,
};
use tt_domain::models::world_info::distill::estimate_tokens_fast;
use tt_ports::repositories::world_compiler_repository::{
    BookManifestUpdate, CompiledUnitFtsHit, ScopedSemanticGraphCas, WorldCompilerRepository,
};

type StepHandler = Box<
    dyn Fn(usize, &CompilerLlmRequest) -> Result<CompilerLlmResponse, ApplicationError>
        + Send
        + Sync,
>;

struct ScriptedAgentLlmClient {
    handler: StepHandler,
    captured_requests: Mutex<Vec<CompilerLlmRequest>>,
    call_count: AtomicUsize,
}

impl ScriptedAgentLlmClient {
    fn new<F>(handler: F) -> Self
    where
        F: Fn(usize, &CompilerLlmRequest) -> Result<CompilerLlmResponse, ApplicationError>
            + Send
            + Sync
            + 'static,
    {
        Self {
            handler: Box::new(handler),
            captured_requests: Mutex::new(Vec::new()),
            call_count: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl WorldCompilerLlmClient for ScriptedAgentLlmClient {
    async fn complete(
        &self,
        request: CompilerLlmRequest,
    ) -> Result<CompilerLlmResponse, ApplicationError> {
        let step_idx = self.call_count.fetch_add(1, Ordering::SeqCst) + 1;
        self.captured_requests.lock().await.push(request.clone());
        (self.handler)(step_idx, &request)
    }
}

fn ok_resp(
    json: serde_json::Value,
    prompt_tokens: usize,
    completion_tokens: usize,
) -> Result<CompilerLlmResponse, ApplicationError> {
    Ok(CompilerLlmResponse {
        text: json.to_string(),
        prompt_tokens,
        completion_tokens,
    })
}

fn all_followup_user_text(req: &CompilerLlmRequest) -> String {
    req.followup_messages
        .iter()
        .filter(|(role, _)| role == "user")
        .map(|(_, content)| content.as_str())
        .collect::<Vec<_>>()
        .join("\n---\n")
}

fn last_followup_user_text(req: &CompilerLlmRequest) -> &str {
    req.followup_messages
        .iter()
        .rev()
        .find(|(role, _)| role == "user")
        .map(|(_, content)| content.as_str())
        .unwrap_or("")
}

struct DelayedAgentLlmClient {
    delay: std::time::Duration,
    call_count: AtomicUsize,
}

#[async_trait]
impl WorldCompilerLlmClient for DelayedAgentLlmClient {
    async fn complete(
        &self,
        _request: CompilerLlmRequest,
    ) -> Result<CompilerLlmResponse, ApplicationError> {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        ok_resp(
            serde_json::json!({
                "action": "finish",
                "rejected_false_positives": [],
                "selected_world_facts": [],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [],
                "lookup_queries": [],
                "synthesized_craft_and_rules": null
            }),
            100,
            20,
        )
    }
}

#[tokio::test]
async fn simple_grounded_turn_skips_agent_with_zero_llm_calls() {
    let book = "单步测试书";
    let entry = make_entry(
        book,
        1,
        "阿米娅档案",
        &["阿米娅"],
        "阿米娅是罗德岛公开领导人，随身携带黑色法杖，代号 AMIYA-ONE-STEP。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo.put_book(book, 1, vec![entry]).await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let mock_llm = ScriptedAgentLlmClient::new(|step, _| {
        panic!("sufficiency gate must skip LLM on clean grounded turn (got step {step})")
    });

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "阿米娅现在手里拿着什么？".to_string(),
        token_budget: 2000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };

    let result = service
        .plan_world_context(&req, Some(&mock_llm))
        .await
        .expect("simple grounded turn succeeds with zero LLM calls");

    assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 0);
    assert!(result.trace.agent_skipped_sufficient);
    assert_eq!(
        result.trace.agent_skip_reason.as_deref(),
        Some("local_evidence_sufficient")
    );
    assert!(!result.trace.agent_zero_hit_rescue);
    assert_eq!(result.trace.agent_steps_used, 0);
    assert_eq!(result.trace.agent_tool_calls, 0);
    assert_eq!(result.trace.reconstructor_prompt_tokens, 0);
    assert_eq!(result.trace.reconstructor_completion_tokens, 0);
    assert!(result.brief.text.contains("AMIYA-ONE-STEP"));
}

#[tokio::test]
async fn ambiguous_or_compressed_turn_invokes_agent_and_finishes_in_one_step_when_sufficient() {
    let book = "压缩单步收敛书";
    let long_body = format!(
        "{} 末端核心校验码 AMIYA-COMPRESSED-1STEP。",
        "阿米娅在罗德岛舰桥主持作战会议并审阅各地干员发回的源石灾害监测与物资调配报告。".repeat(22)
    );
    let entry = make_entry(book, 1, "阿米娅档案", &["阿米娅"], &long_body, false, false);

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo.put_book(book, 1, vec![entry]).await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let units = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap();
    assert!(
        units.iter().any(super::is_compressed_unit),
        "fixture must produce at least one COMPRESSED unit to exercise the sufficiency gate"
    );
    let all_u1_ids: Vec<String> = units.into_iter().map(|u| u.unit_id).collect();
    let all_u1_clone = all_u1_ids.clone();

    let mock_llm = ScriptedAgentLlmClient::new(move |step, req| {
        assert_eq!(step, 1);
        assert!(req.system_prompt.contains("action: \"finish\""));
        assert!(req.system_prompt.contains("[FINAL STEP]"));
        assert!(req.user_prompt.contains(&all_u1_clone[0]));
        assert!(req.user_prompt.contains("COMPRESSED"));
        assert!(req.followup_messages.is_empty());
        ok_resp(
            serde_json::json!({
                "action": "finish",
                "rejected_false_positives": [],
                "selected_world_facts": all_u1_clone,
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": all_u1_clone,
                "lookup_queries": [],
                "synthesized_craft_and_rules": null
            }),
            180,
            55,
        )
    });

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "阿米娅刚才在舰桥上确认了什么？".to_string(),
        token_budget: 3000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };

    let result = service
        .plan_world_context(&req, Some(&mock_llm))
        .await
        .expect("compressed turn invokes agent and finishes in 1 step");

    assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 1);
    assert!(!result.trace.agent_skipped_sufficient);
    assert_eq!(result.trace.agent_steps_used, 1);
    assert_eq!(result.trace.agent_tool_calls, 0);
    assert_eq!(result.trace.agent_units_discovered, 0);
    assert_eq!(result.trace.reconstructor_prompt_tokens, 180);
    assert_eq!(result.trace.reconstructor_completion_tokens, 55);
    assert!(result.brief.text.contains("AMIYA-COMPRESSED-1STEP"));
}

#[tokio::test]
async fn zero_hit_turn_wakes_agent_for_semantic_rescue() {
    let book = "隐秘秘典";
    let entry = make_entry(
        book,
        1,
        "绯红祈祷法",
        &["绯红祈祷法"],
        "绯红祈祷法：赤色天象降临之际，咏唱秘典咒文 RED-RESCUE-999 可激活王族印记。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo.put_book(book, 1, vec![entry]).await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let u1 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let u1_clone = u1.clone();

    let mock_llm = ScriptedAgentLlmClient::new(move |step, req| match step {
        1 => {
            assert!(
                req.user_prompt.contains("BOOKS:") && req.user_prompt.contains("隐秘秘典"),
                "zero-hit rescue Step 1 must include BOOKS manifests:\n{}",
                req.user_prompt
            );
            assert!(
                req.user_prompt.contains("CANDIDATES (0):"),
                "zero-hit rescue Step 1 must report CANDIDATES (0):\n{}",
                req.user_prompt
            );
            assert!(req.followup_messages.is_empty());
            ok_resp(
                serde_json::json!({
                    "action": "tool_call",
                    "search_units": ["绯红祈祷法"],
                    "read_unit_context": []
                }),
                120,
                25,
            )
        }
        2 => {
            let obs = last_followup_user_text(req);
            assert!(
                obs.contains(&u1_clone) && obs.contains("RED-RESCUE-999"),
                "Step 2 follow-up must deliver rescued search hit:\n{obs}"
            );
            ok_resp(
                serde_json::json!({
                    "action": "finish",
                    "rejected_false_positives": [],
                    "selected_world_facts": [u1_clone],
                    "selected_characters": [],
                    "selected_skills": [],
                    "selected_references": [],
                    "need_verbatim_spans": [u1_clone],
                    "lookup_queries": [],
                    "synthesized_craft_and_rules": null
                }),
                190,
                45,
            )
        }
        other => panic!("unexpected step {other}"),
    });

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "今晚月亮圆了，用那套古老的仪式唤醒力量会触发什么后果？".to_string(),
        token_budget: 2000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };

    let result = service
        .plan_world_context(&req, Some(&mock_llm))
        .await
        .expect("zero-hit rescue succeeds");

    assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 2);
    assert!(result.trace.agent_zero_hit_rescue);
    assert!(!result.trace.agent_skipped_sufficient);
    assert_eq!(result.trace.agent_steps_used, 2);
    assert_eq!(result.trace.agent_tool_calls, 1);
    assert_eq!(result.trace.agent_units_discovered, 1);
    assert!(
        result.brief.text.contains("RED-RESCUE-999"),
        "rescued entry must be verbatim injected into <scene_brief>:\n{}",
        result.brief.text
    );

    // Tiny `< 4`-char utterance like `"嗯"` must NOT wake the Agent.
    let tiny_llm = ScriptedAgentLlmClient::new(|step, _| {
        panic!("tiny utterance must not wake zero-hit rescue Agent (got step {step})")
    });
    let tiny_req = PlannedWorldContextRequest {
        user_input: "嗯".to_string(),
        ..req
    };
    let tiny_res = service
        .plan_world_context(&tiny_req, Some(&tiny_llm))
        .await
        .expect("tiny zero-hit turn succeeds without LLM");
    assert_eq!(tiny_llm.call_count.load(Ordering::SeqCst), 0);
    assert!(!tiny_res.trace.agent_zero_hit_rescue);
    assert_eq!(tiny_res.trace.agent_steps_used, 0);
    assert!(tiny_res.brief.text.is_empty());
}

#[tokio::test]
async fn multistep_agent_preserves_byte_identical_kv_prefix_across_steps() {
    let book = "前缀缓存秘典";
    let e1 = make_entry(
        book,
        1,
        "玄冰钥匙",
        &["玄冰钥匙"],
        "玄冰钥匙表面刻有编号 ICE-KEY-01，唯有在【极夜密室】中才会产生共鸣。",
        false,
        false,
    );
    let e2 = make_entry(
        book,
        2,
        "极夜密室",
        &["极夜密室"],
        "极夜密室位于霜塔底层，密码 POLAR-CHAMBER-02，内部供奉着【霜冠法典】。",
        false,
        false,
    );
    let e3 = make_entry(
        book,
        3,
        "霜冠法典",
        &["霜冠法典"],
        "霜冠法典记录了寒霜禁咒 FROST-CODEX-03。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo.put_book(book, 1, vec![e1, e2, e3]).await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    // Explicitly clear compiled dependency edges so this test exercises multi-step Agent KV prefix reuse.
    compiler_repo
        .replace_book_semantic_graph(book, None, Vec::new(), Vec::new())
        .await
        .unwrap();

    let u1 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let u2 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 2)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let u3 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 3)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();

    let (u1_c, u2_c, u3_c) = (u1.clone(), u2.clone(), u3.clone());
    let mock_llm = ScriptedAgentLlmClient::new(move |step, _| match step {
        1 => ok_resp(
            serde_json::json!({
                "action": "tool_call",
                "read_unit_context": [u1_c],
                "search_units": ["极夜密室"]
            }),
            140,
            30,
        ),
        2 => ok_resp(
            serde_json::json!({
                "action": "tool_call",
                "read_unit_context": [u2_c],
                "search_units": ["霜冠法典"]
            }),
            220,
            32,
        ),
        3 => ok_resp(
            serde_json::json!({
                "action": "finish",
                "rejected_false_positives": [],
                "selected_world_facts": [u1_c, u2_c, u3_c],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [u1_c, u2_c, u3_c],
                "lookup_queries": [],
                "synthesized_craft_and_rules": null
            }),
            290,
            60,
        ),
        other => panic!("unexpected step {other}"),
    });

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "我取出玄冰钥匙观察上面的刻痕。".to_string(),
        token_budget: 3500,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };

    let result = service
        .plan_world_context(&req, Some(&mock_llm))
        .await
        .expect("3-step KV prefix reuse succeeds");

    assert_eq!(result.trace.agent_steps_used, 3);
    for marker in ["ICE-KEY-01", "POLAR-CHAMBER-02", "FROST-CODEX-03"] {
        assert!(result.brief.text.contains(marker));
    }

    let captured = mock_llm.captured_requests.lock().await;
    assert_eq!(captured.len(), 3);

    // `system_prompt` and Step 1 `user_prompt` MUST be 100% byte-identical across Steps 1..3.
    assert_eq!(captured[0].system_prompt, captured[1].system_prompt);
    assert_eq!(captured[0].system_prompt, captured[2].system_prompt);
    assert_eq!(captured[0].user_prompt, captured[1].user_prompt);
    assert_eq!(captured[0].user_prompt, captured[2].user_prompt);

    // `followup_messages` must grow strictly monotonically as `[assistant, user, assistant, user]`.
    assert!(captured[0].followup_messages.is_empty());
    assert_eq!(captured[1].followup_messages.len(), 2);
    assert_eq!(captured[1].followup_messages[0].0, "assistant");
    assert_eq!(captured[1].followup_messages[1].0, "user");
    assert!(!captured[1].followup_messages[1].1.contains("[FINAL STEP]"));

    assert_eq!(captured[2].followup_messages.len(), 4);
    // Step 2's follow-up prefix MUST remain byte-identical inside Step 3's follow-up!
    assert_eq!(
        captured[2].followup_messages[0..2],
        captured[1].followup_messages[0..2]
    );
    assert_eq!(captured[2].followup_messages[2].0, "assistant");
    assert_eq!(captured[2].followup_messages[3].0, "user");
    assert!(
        captured[2].followup_messages[3].1.contains("[FINAL STEP]"),
        "final-step forced-finish cue must live inside final follow-up user message:\n{}",
        captured[2].followup_messages[3].1
    );
}

#[tokio::test(start_paused = true)]
async fn agent_total_token_budget_and_timeout_gracefully_cap_and_fallback() {
    let book = "预算熔断书";
    let e1 = make_entry(
        book,
        1,
        "银月圣坛",
        &["银月圣坛"],
        "银月圣坛位于白塔之巅，编号 BUDGET-ALTAR-1，由【白塔守夜人】看守。",
        false,
        false,
    );
    let e2 = make_entry(
        book,
        2,
        "白塔守夜人",
        &["白塔守夜人"],
        "白塔守夜人是隐居钟楼的古老护卫，掌管永熄秘火 BUDGET-WATCHER-2。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo.put_book(book, 1, vec![e1, e2]).await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    // Explicitly clear compiled edges so this test exercises Agent budget/timeout capping.
    compiler_repo
        .replace_book_semantic_graph(book, None, Vec::new(), Vec::new())
        .await
        .unwrap();

    let u1 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let u2 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 2)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();

    let base_req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "我登上银月圣坛仰望星空。".to_string(),
        token_budget: 2500,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };

    // Case A: Hard `agent_max_total_tokens` cap exhausted after Step 1 -> stops before Step 2
    // and cleanly falls back to deterministic local plan (including Step 1's discovered unit!).
    let over_budget_llm = ScriptedAgentLlmClient::new(|step, _| {
        assert_eq!(step, 1, "token budget cap must prevent Step 2 LLM call");
        ok_resp(
            serde_json::json!({
                "action": "tool_call",
                "search_units": ["白塔守夜人"],
                "read_unit_context": []
            }),
            1_750,
            350,
        )
    });
    let req_hard_cap = PlannedWorldContextRequest {
        agent_max_total_tokens: 2_000,
        ..base_req.clone()
    };
    let res_hard_cap = service
        .plan_world_context(&req_hard_cap, Some(&over_budget_llm))
        .await
        .expect("hard token budget cap falls back cleanly");
    assert_eq!(over_budget_llm.call_count.load(Ordering::SeqCst), 1);
    assert!(res_hard_cap.trace.agent_budget_capped);
    assert_eq!(
        res_hard_cap.trace.agent_skip_reason.as_deref(),
        Some("agent_token_budget_exhausted")
    );
    assert!(res_hard_cap.brief.text.contains("BUDGET-ALTAR-1"));
    assert!(res_hard_cap.brief.text.contains("BUDGET-WATCHER-2"));

    // Case B: Soft headroom cap (`remaining_tokens < 2_000` with `agent_max_steps = 4`) forces
    // Step 2 to converge directly via `[FINAL STEP]` instead of burning Steps 3..4, while
    // still fitting Step 2's pre-send admission with a dynamically shrunk `max_tokens`.
    let (u1_c, u2_c) = (u1.clone(), u2.clone());
    let headroom_llm = ScriptedAgentLlmClient::new(move |step, req| match step {
        1 => ok_resp(
            serde_json::json!({
                "action": "tool_call",
                "search_units": ["白塔守夜人"],
                "read_unit_context": []
            }),
            1_600,
            200,
        ),
        2 => {
            assert!(
                last_followup_user_text(req).contains("[FINAL STEP]"),
                "low headroom must inject [FINAL STEP] before Step 2"
            );
            assert!(
                req.max_tokens < super::RECONSTRUCTOR_MAX_TOKENS,
                "Step 2 max_tokens must dynamically shrink to fit remaining budget, got {}",
                req.max_tokens
            );
            ok_resp(
                serde_json::json!({
                    "action": "finish",
                    "rejected_false_positives": [],
                    "selected_world_facts": [u1_c, u2_c],
                    "selected_characters": [],
                    "selected_skills": [],
                    "selected_references": [],
                    "need_verbatim_spans": [u1_c, u2_c],
                    "lookup_queries": [],
                    "synthesized_craft_and_rules": null
                }),
                1_500,
                120,
            )
        }
        other => panic!("unexpected step {other} after early convergence"),
    });
    let req_headroom = PlannedWorldContextRequest {
        agent_max_steps: 4,
        agent_max_total_tokens: 4_000,
        ..base_req.clone()
    };
    let res_headroom = service
        .plan_world_context(&req_headroom, Some(&headroom_llm))
        .await
        .expect("headroom early convergence succeeds");
    assert_eq!(
        headroom_llm.call_count.load(Ordering::SeqCst),
        2,
        "headroom trace: {:?}",
        res_headroom.trace
    );
    assert!(res_headroom.trace.agent_budget_capped);
    assert!(res_headroom.brief.text.contains("BUDGET-ALTAR-1"));
    assert!(res_headroom.brief.text.contains("BUDGET-WATCHER-2"));

    // Case C: Hard wall-clock `agent_timeout_ms` timeout with a delayed mock LLM client ->
    // cleanly caps and falls back to deterministic local plan with zero error.
    let delayed_llm = DelayedAgentLlmClient {
        delay: std::time::Duration::from_millis(2_500),
        call_count: AtomicUsize::new(0),
    };
    let req_timeout = PlannedWorldContextRequest {
        agent_timeout_ms: 2_000,
        ..base_req
    };
    let res_timeout = service
        .plan_world_context(&req_timeout, Some(&delayed_llm))
        .await
        .expect("agent wall-clock timeout falls back cleanly");
    assert_eq!(delayed_llm.call_count.load(Ordering::SeqCst), 1);
    assert!(res_timeout.trace.agent_budget_capped);
    assert_eq!(
        res_timeout.trace.agent_skip_reason.as_deref(),
        Some("agent_timeout")
    );
    assert!(
        res_timeout
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("agent_timeout")),
        "expected agent_timeout diagnostic, got: {:?}",
        res_timeout.trace.diagnostics
    );
    assert!(res_timeout.brief.text.contains("BUDGET-ALTAR-1"));
}

#[tokio::test]
async fn four_hop_rp_chain_discovers_and_injects_all_four_units_verbatim() {
    let book = "赤月秘典";
    let e1 = make_entry(
        book,
        1,
        "滴血银匕",
        &["滴血银匕"],
        concat!(
            "滴血银匕是猩红议会以陨铁与秘银合铸的祭仪短刃，护手呈双翼弯月造型，常年保存在静谧圣堂的黑曜石匣中。\n",
            "平时它只是一柄手感冰凉的古董短刀，刀身暗淡无光，只有熟悉古纹学的学者才能辨认出剑格内侧的微雕印记。\n",
            "刃脊深处刻有铭文编号 DAGGER-01，记载着这柄短刃唯有在【月蚀仪式】开启时才会渗出冷冽银辉。"
        ),
        false,
        false,
    );
    let e2 = make_entry(
        book,
        2,
        "月蚀仪式",
        &["月蚀仪式"],
        concat!(
            "月蚀仪式是绯红教会传承千年的午夜秘仪，须于满月掩影之时在钟楼祭坛点亮三盏铜灯。\n",
            "主祭者需于子夜诵念仪式口令 ECLIPSE-02，仪典辉光会唤醒受术者体内沉睡的【赤月血脉】，",
            "令绯红印记在月影之下重燃。"
        ),
        false,
        false,
    );
    let e3 = make_entry(
        book,
        3,
        "赤月血脉",
        &["赤月血脉"],
        "赤月血脉源自初代绯红王族，苏醒者瞳孔浮现血脉秘纹 CRIMSON-03，能在月影下短暂凝滞时间流速。",
        false,
        false,
    );
    let e4 = make_entry(
        book,
        4,
        "觉醒检定规则",
        &["觉醒检定规则"],
        "觉醒检定规则：执行检定公式 2d6+意志>=12（编号 AWAKEN-04），成功则完全掌控血脉之力，失败则承受一回合猩红反噬。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo.put_book(book, 1, vec![e1, e2, e3, e4]).await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    // Explicitly test the Agent fallback path when compiled dependency edges are absent.
    compiler_repo
        .replace_book_semantic_graph(book, None, Vec::new(), Vec::new())
        .await
        .unwrap();

    let u_dagger = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let u_ritual = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 2)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let u_bloodline = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 3)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let u_awakening = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 4)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();

    let d1 = u_dagger.clone();
    let r1 = u_ritual.clone();
    let b1 = u_bloodline.clone();
    let a1 = u_awakening.clone();

    let mock_llm = ScriptedAgentLlmClient::new(move |step, req| match step {
        1 => {
            assert!(req.user_prompt.contains(&d1));
            assert!(
                !req.user_prompt.contains(&r1),
                "Step 1 should not include r1 ({r1}); prompt:\n{}",
                req.user_prompt
            );
            assert!(!req.user_prompt.contains(&b1));
            assert!(req.followup_messages.is_empty());
            ok_resp(
                serde_json::json!({
                    "action": "tool_call",
                    "read_unit_context": [d1],
                    "search_units": ["月蚀仪式"]
                }),
                150,
                30,
            )
        }
        2 => {
            let obs = last_followup_user_text(req);
            assert!(
                obs.contains("DAGGER-01"),
                "Step 2 must receive verbatim read_unit_context for u_dagger in followup_messages:\n{obs}"
            );
            assert!(
                obs.contains(&r1),
                "Step 2 must receive search_units hit for u_ritual in followup_messages:\n{obs}"
            );
            ok_resp(
                serde_json::json!({
                    "action": "tool_call",
                    "read_unit_context": [r1],
                    "search_units": ["赤月血脉", "觉醒检定规则"]
                }),
                240,
                35,
            )
        }
        3 => {
            let obs = last_followup_user_text(req);
            assert!(
                obs.contains("[FINAL STEP]") && obs.contains("这是最后一步"),
                "Step 3 follow-up user message must instruct final-step finish:\n{obs}"
            );
            assert!(obs.contains("ECLIPSE-02"));
            assert!(obs.contains(&b1));
            assert!(obs.contains(&a1));
            ok_resp(
                serde_json::json!({
                    "action": "finish",
                    "rejected_false_positives": [],
                    "selected_world_facts": [d1, r1, b1],
                    "selected_characters": [],
                    "selected_skills": [a1],
                    "selected_references": [],
                    "need_verbatim_spans": [d1, r1, b1, a1],
                    "lookup_queries": [],
                    "synthesized_craft_and_rules": null
                }),
                320,
                70,
            )
        }
        other => panic!("unexpected agent step {other}"),
    });

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "我拔出滴血银匕，仔细端详匕身上的奇异纹路。".to_string(),
        token_budget: 4000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };

    let result = service
        .plan_world_context(&req, Some(&mock_llm))
        .await
        .expect("4-hop agent plan succeeds");

    assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 3);
    assert_eq!(result.trace.agent_steps_used, 3);
    assert_eq!(result.trace.agent_tool_calls, 4);
    assert!(
        result.trace.agent_units_discovered >= 2,
        "expected at least u_ritual & u_bloodline newly discovered, got {}",
        result.trace.agent_units_discovered
    );
    assert_eq!(result.trace.reconstructor_prompt_tokens, 150 + 240 + 320);
    assert_eq!(result.trace.reconstructor_completion_tokens, 30 + 35 + 70);

    for marker in ["DAGGER-01", "ECLIPSE-02", "CRIMSON-03", "AWAKEN-04"] {
        assert!(
            result.brief.text.contains(marker),
            "missing verbatim marker {marker} in <scene_brief>:\n{}",
            result.brief.text
        );
    }
    for uid in 1..=4 {
        assert!(
            result
                .admitted_entry_keys
                .contains(&(book.to_string(), uid)),
            "missing admitted entry uid={uid}: {:?}",
            result.admitted_entry_keys
        );
    }
}

#[tokio::test]
async fn legacy_actionless_json_parses_identically_as_finish() {
    let book = "兼容测试书";
    let entry = make_entry(
        book,
        1,
        "星轨灯塔",
        &["星轨灯塔"],
        "星轨灯塔矗立在北境冰原尽头，编号 LIGHTHOUSE-LEGACY，归属【北境守望协议】管辖。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo.put_book(book, 1, vec![entry]).await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let u1 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let u1_clone = u1.clone();

    // No `"action"` key at all (legacy Reconstructor JSON schema).
    let mock_llm = ScriptedAgentLlmClient::new(move |step, _| {
        assert_eq!(step, 1);
        ok_resp(
            serde_json::json!({
                "rejected_false_positives": [],
                "selected_world_facts": [u1_clone],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [u1_clone],
                "lookup_queries": [],
                "synthesized_craft_and_rules": null
            }),
            110,
            40,
        )
    });

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "我们正在走向星轨灯塔。".to_string(),
        token_budget: 2000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };

    let result = service
        .plan_world_context(&req, Some(&mock_llm))
        .await
        .expect("legacy JSON succeeds");

    assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 1);
    assert_eq!(result.trace.agent_steps_used, 1);
    assert_eq!(result.trace.agent_tool_calls, 0);
    assert!(result.brief.text.contains("LIGHTHOUSE-LEGACY"));

    // Also verify single-pass mode (`adaptive_retrieval_agent_enabled: false`).
    let single_pass_llm = ScriptedAgentLlmClient::new(move |step, req| {
        assert_eq!(step, 1);
        assert!(!req.system_prompt.contains("tool_call"));
        ok_resp(
            serde_json::json!({
                "rejected_false_positives": [],
                "selected_world_facts": [u1],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [],
                "lookup_queries": [],
                "synthesized_craft_and_rules": null
            }),
            95,
            32,
        )
    });
    let single_req = PlannedWorldContextRequest {
        adaptive_retrieval_agent_enabled: false,
        ..req
    };
    let single_res = service
        .plan_world_context(&single_req, Some(&single_pass_llm))
        .await
        .expect("single-pass succeeds");
    assert_eq!(single_pass_llm.call_count.load(Ordering::SeqCst), 1);
    assert_eq!(single_res.trace.agent_steps_used, 1);
    assert_eq!(single_res.trace.agent_tool_calls, 0);
}

#[tokio::test]
async fn read_unit_context_blocks_ineligible_nonexistent_and_raw_dynamic_ejs() {
    let book = "安全护栏书";
    let e1 = make_entry(
        book,
        1,
        "滴血银匕",
        &["滴血银匕"],
        "滴血银匕基础档案 SAFE-DAGGER-1。",
        false,
        false,
    );
    let e2_disabled = make_entry(
        book,
        2,
        "禁用秘档",
        &["禁用秘档"],
        "禁用秘档绝密内容 INELIGIBLE_SECRET_2。",
        false,
        true,
    );
    let e3_dyn_raw = make_entry(
        book,
        3,
        "动态状态卡",
        &["滴血银匕"],
        "<% const secretVar = getvar('secret_ejs_code'); if (secretVar) { %>DYNAMIC_RAW_LEAK<% } %>",
        false,
        false,
    );
    let e4_dyn_preeval = make_entry(
        book,
        4,
        "已求值状态卡",
        &["滴血银匕"],
        "<% if (getvar('hp') > 0) { %>RAW_PREEVAL_CODE<% } %>",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo
        .put_book(
            book,
            1,
            vec![e1, e2_disabled.clone(), e3_dyn_raw, e4_dyn_preeval],
        )
        .await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo.clone(), compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    // Seed stale IR for disabled entry 2 to verify `ineligible_entries` still blocks reads.
    let u2_disabled = format!("{book}#2#u00:core");
    compiler_repo
        .upsert_compiled_entry_bundle(CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: book.to_string(),
                uid: 2,
                content_sha256: e2_disabled.content_sha256.clone(),
                input_fingerprint: "fp-2".to_string(),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: "禁用秘档".to_string(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                requires_runtime_eval: false,
                compiled_at_ms: 1,
            },
            units: vec![CompiledUnit {
                unit_id: u2_disabled.clone(),
                book_name: book.to_string(),
                uid: 2,
                content_sha256: e2_disabled.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: "core".to_string(),
                domain_slot: "entity:core".to_string(),
                exclusive_group: String::new(),
                title: "禁用秘档".to_string(),
                compact_text: e2_disabled.content.clone(),
                activation_condition: String::new(),
                termination_condition: String::new(),
                trigger_intents: Vec::new(),
                byte_start: 0,
                byte_end: e2_disabled.content.len(),
                token_count: estimate_tokens_fast(&e2_disabled.content),
                requires_runtime_eval: false,
            }],
            triples: Vec::new(),
        })
        .await
        .unwrap();

    let u1 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let u3 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 3)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let u4 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 4)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();

    let u1_c = u1.clone();
    let u2_c = u2_disabled.clone();
    let u3_c = u3.clone();
    let u4_c = u4.clone();

    let mock_llm = ScriptedAgentLlmClient::new(move |step, req| match step {
        1 => ok_resp(
            serde_json::json!({
                "action": "tool_call",
                "read_unit_context": [u2_c, "不存在书#999#u00:core", u3_c, u4_c],
                "search_units": []
            }),
            140,
            30,
        ),
        2 => {
            let obs = all_followup_user_text(req);
            assert!(
                !obs.contains("INELIGIBLE_SECRET_2")
                    && !req.user_prompt.contains("INELIGIBLE_SECRET_2"),
                "disabled entry must never be read into observation"
            );
            assert!(
                !obs.contains("<%")
                    && !obs.contains("secret_ejs_code")
                    && !obs.contains("DYNAMIC_RAW_LEAK"),
                "raw dynamic EJS code must NEVER leak into Agent observation:\n{obs}"
            );
            assert!(
                obs.contains("[动态 EJS 模板：运行时按当前状态求值]"),
                "unevaluated dynamic EJS must show safe placeholder:\n{obs}"
            );
            assert!(
                obs.contains("PRE_EVAL_SAFE_TEXT_4"),
                "pre-evaluated dynamic EJS should show pre-evaluated text:\n{obs}"
            );
            ok_resp(
                serde_json::json!({
                    "action": "finish",
                    "rejected_false_positives": [],
                    "selected_world_facts": [u1_c],
                    "selected_characters": [],
                    "selected_skills": [],
                    "selected_references": [],
                    "need_verbatim_spans": [],
                    "lookup_queries": [],
                    "synthesized_craft_and_rules": null
                }),
                200,
                40,
            )
        }
        other => panic!("unexpected step {other}"),
    });

    let mut pre_eval = HashMap::new();
    pre_eval.insert((book.to_string(), 4), "PRE_EVAL_SAFE_TEXT_4".to_string());

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "检查滴血银匕状态。".to_string(),
        token_budget: 2000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 2,
        pre_evaluated_entries: pre_eval,
        ..Default::default()
    };

    let result = service
        .plan_world_context(&req, Some(&mock_llm))
        .await
        .expect("safe read succeeds");

    assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 2);
    assert!(result.brief.text.contains("SAFE-DAGGER-1"));
    assert!(!result.brief.text.contains("INELIGIBLE_SECRET_2"));
    assert!(!result.brief.text.contains("DYNAMIC_RAW_LEAK"));
}

#[tokio::test]
async fn search_units_blocks_ineligible_and_enforces_ambiguous_key_quarantine() {
    let book = "检索门控书";
    let e1 = make_entry(
        book,
        1,
        "凯尔希",
        &["凯尔希"],
        "凯尔希正在庭院检阅古代典籍目录。",
        false,
        false,
    );
    let e2_disabled = make_entry(
        book,
        2,
        "禁区密钥",
        &["禁区密钥"],
        "禁区密钥绝密内容 INELIGIBLE_SEARCH_LEAK。",
        false,
        true,
    );
    let e3_ambiguous = make_entry(
        book,
        3,
        "孤风剑客",
        &["风"],
        "风是隐居青岚剑宗的无名剑客，绝技孤风断云剑 AMBIG_SEARCH_LEAK。",
        false,
        false,
    );
    let e4_valid = make_entry(
        book,
        4,
        "赤月圣典",
        &["赤月圣典"],
        "赤月圣典记载了泰拉古历纪年 VALID_SEARCH_HIT_4。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo
        .put_book(
            book,
            1,
            vec![e1, e2_disabled.clone(), e3_ambiguous, e4_valid],
        )
        .await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    // Seed stale IR for disabled entry 2 so FTS returns it.
    compiler_repo
        .upsert_compiled_entry_bundle(CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: book.to_string(),
                uid: 2,
                content_sha256: e2_disabled.content_sha256.clone(),
                input_fingerprint: "fp-2".to_string(),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: "禁区密钥".to_string(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                requires_runtime_eval: false,
                compiled_at_ms: 1,
            },
            units: vec![CompiledUnit {
                unit_id: format!("{book}#2#u00:core"),
                book_name: book.to_string(),
                uid: 2,
                content_sha256: e2_disabled.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: "core".to_string(),
                domain_slot: "entity:core".to_string(),
                exclusive_group: String::new(),
                title: "禁区密钥".to_string(),
                compact_text: e2_disabled.content.clone(),
                activation_condition: String::new(),
                termination_condition: String::new(),
                trigger_intents: vec!["禁区密钥".to_string()],
                byte_start: 0,
                byte_end: e2_disabled.content.len(),
                token_count: estimate_tokens_fast(&e2_disabled.content),
                requires_runtime_eval: false,
            }],
            triples: Vec::new(),
        })
        .await
        .unwrap();

    let u1 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let u4 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 4)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let u1_c = u1.clone();
    let u4_c = u4.clone();

    let mock_llm = ScriptedAgentLlmClient::new(move |step, req| match step {
        1 => ok_resp(
            serde_json::json!({
                "action": "tool_call",
                "search_units": ["禁区密钥", "孤风断云剑", "赤月圣典"],
                "read_unit_context": []
            }),
            130,
            28,
        ),
        2 => {
            let obs_section = last_followup_user_text(req);
            assert!(
                !obs_section.is_empty(),
                "Step 2 must contain tool observations in followup_messages"
            );
            assert!(
                !obs_section.contains("INELIGIBLE_SEARCH_LEAK") && !obs_section.contains("#2#"),
                "disabled entry must never appear in search observations:\n{obs_section}"
            );
            assert!(
                !obs_section.contains("AMBIG_SEARCH_LEAK") && !obs_section.contains("#3#"),
                "quarantined ambiguous entry must never appear in search observations:\n{obs_section}"
            );
            assert!(
                obs_section.contains(&u4_c) && obs_section.contains("VALID_SEARCH_HIT_4"),
                "valid specific entry must appear in search observations:\n{obs_section}"
            );
            ok_resp(
                serde_json::json!({
                    "action": "finish",
                    "rejected_false_positives": [],
                    "selected_world_facts": [u1_c, u4_c],
                    "selected_characters": [],
                    "selected_skills": [],
                    "selected_references": [],
                    "need_verbatim_spans": [u4_c],
                    "lookup_queries": [],
                    "synthesized_craft_and_rules": null
                }),
                210,
                45,
            )
        }
        other => panic!("unexpected step {other}"),
    });

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "今天的风真大，我和凯尔希在庭院喝茶闲聊。".to_string(),
        token_budget: 2000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 2,
        ..Default::default()
    };

    let result = service
        .plan_world_context(&req, Some(&mock_llm))
        .await
        .expect("search gate test succeeds");

    assert!(result.brief.text.contains("VALID_SEARCH_HIT_4"));
    assert!(!result.brief.text.contains("INELIGIBLE_SEARCH_LEAK"));
    assert!(!result.brief.text.contains("AMBIG_SEARCH_LEAK"));
    assert!(
        result
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("ambiguous_key_quarantine_enforced")),
        "expected quarantine rejection diagnostic, got: {:?}",
        result.trace.diagnostics
    );
}

#[tokio::test]
async fn step2_llm_error_and_malformed_json_gracefully_fall_back_to_local_plan() {
    let book = "降级容错书";
    let e1 = make_entry(
        book,
        1,
        "银月圣坛",
        &["银月圣坛"],
        "银月圣坛位于白塔之巅，编号 FALLBACK-ALTAR-1，由【白塔守夜人】世代看守。",
        false,
        false,
    );
    let e2 = make_entry(
        book,
        2,
        "白塔守夜人",
        &["白塔守夜人"],
        "白塔守夜人是隐居钟楼的古老护卫，掌管永熄秘火 FALLBACK-WATCHER-2。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo.put_book(book, 1, vec![e1, e2]).await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    // Explicitly clear compiled edges so this test exercises Step 2 LLM error fallback.
    compiler_repo
        .replace_book_semantic_graph(book, None, Vec::new(), Vec::new())
        .await
        .unwrap();

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "我登上银月圣坛仰望星空。".to_string(),
        token_budget: 2000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 2,
        ..Default::default()
    };

    // Case A: Step 2 LLM returns Err.
    let err_llm = ScriptedAgentLlmClient::new(|step, _| match step {
        1 => ok_resp(
            serde_json::json!({
                "action": "tool_call",
                "search_units": ["白塔守夜人"],
                "read_unit_context": []
            }),
            100,
            25,
        ),
        _ => Err(ApplicationError::InternalError(
            "upstream timeout".to_string(),
        )),
    });
    let res_err = service
        .plan_world_context(&req, Some(&err_llm))
        .await
        .expect("LLM error must fall back cleanly");
    assert_eq!(res_err.trace.agent_steps_used, 2);
    assert!(res_err.brief.text.contains("FALLBACK-ALTAR-1"));
    assert!(
        res_err
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("agent_llm_error"))
    );

    // Case B: Step 2 returns malformed JSON.
    let bad_json_llm = ScriptedAgentLlmClient::new(|step, _| match step {
        1 => ok_resp(
            serde_json::json!({
                "action": "tool_call",
                "search_units": ["白塔守夜人"],
                "read_unit_context": []
            }),
            100,
            25,
        ),
        _ => Ok(CompilerLlmResponse {
            text: "not valid json {{{{".to_string(),
            prompt_tokens: 150,
            completion_tokens: 12,
        }),
    });
    let res_bad = service
        .plan_world_context(&req, Some(&bad_json_llm))
        .await
        .expect("malformed JSON must fall back cleanly");
    assert_eq!(res_bad.trace.agent_steps_used, 2);
    assert!(res_bad.brief.text.contains("FALLBACK-ALTAR-1"));
    assert!(
        res_bad
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("agent_parse_error"))
    );

    // Case C: Final step still emits tool_call with search_units -> executes bounded lookup
    // and falls back cleanly without crashing.
    let stubborn_tool_llm = ScriptedAgentLlmClient::new(|_, _| {
        ok_resp(
            serde_json::json!({
                "action": "tool_call",
                "search_units": ["白塔守夜人"],
                "read_unit_context": []
            }),
            100,
            25,
        )
    });
    let res_stubborn = service
        .plan_world_context(&req, Some(&stubborn_tool_llm))
        .await
        .expect("final-step tool_call must fall back cleanly");
    assert_eq!(res_stubborn.trace.agent_steps_used, 2);
    assert!(res_stubborn.brief.text.contains("FALLBACK-ALTAR-1"));
    assert!(
        res_stubborn
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("agent_final_step_tool_call_fallback"))
    );
}

#[tokio::test]
async fn read_unit_context_blocks_uncorroborated_ambiguous_unit_and_never_leaks_verbatim_to_next_step()
 {
    let char_book = "读取门控角色书";
    let sensory_book = "全域感官描写书";

    let valid_part_core =
        "阿米娅是罗德岛公开领导人，负责战略统筹与现场指挥，档案校验码 VALID-AMIYA-READ-101。\n";
    let valid_part_good_sib =
        "阿米娅随身携带黑色法杖与战术终端，装备校验码 SIBLING-ALLOWED-202。\n";
    let valid_part_bad_sib = "未经聚焦触发的感官描写附注，私有校验码 SIBLING-SENSORY-BLOCKED-303。";
    let valid_full_content = format!("{valid_part_core}{valid_part_good_sib}{valid_part_bad_sib}");

    let e_valid = make_entry(
        char_book,
        1,
        "阿米娅档案",
        &[],
        &valid_full_content,
        true,
        false,
    );

    let amb_matched_body = concat!(
        "苍岚山谷深处有一座荒废百年的古旧木屋，屋檐下垂挂着斑驳风铃，四周被青苔与松针覆盖，寻常旅人几乎不会留意此处小径。",
        "山谷终年云雾缭绕，溪流沿着青石缓缓流淌，远处断崖上生长着耐寒的野生冷杉与山茶，四季更迭皆寂静无声。",
        "石阶尽头立着一座风化的石碑，碑面刻满难以辨认的古老铭文与星象刻度，记录着数百年前隐世宗门的迁徙路线与守山戒律。",
        "藏经阁密室暗格里封存着失传禁术密卷 QUARANTINED-AMBIGUOUS-SECRET-991。"
    );
    let e_amb_matched = make_entry(
        char_book,
        2,
        "苍手道人",
        &["手"],
        amb_matched_body,
        false,
        false,
    );

    let amb_unmatched_body = concat!(
        "幽冥谷底的青铜钟楼沉睡在浓雾之中，钟身布满绿锈，每逢朔月之夜便会发出低沉共鸣，惊起崖壁栖息的夜鸦。",
        "古籍记载这座钟楼由上古匠师以玄铁铸造，内部机关环环相扣，用来镇守地脉深处涌动的炽热灵泉与古老契约。",
        "历经数百年风雨侵蚀，塔顶石瓦大多碎裂，只余孤零零的铁链在寒风里轻轻晃动，无人敢靠近半步。",
        "钟楼地宫暗门密码为 UNMATCHED-AMBIGUOUS-SECRET-992。"
    );
    let e_amb_unmatched = make_entry(
        char_book,
        3,
        "玄眼守望者",
        &["眼"],
        amb_unmatched_body,
        false,
        false,
    );

    let sensory_body = concat!(
        "通用五感氛围写作参考模块，要求在特定聚焦场景下细致刻画环境光线变化、空气温度层次、布料纹理细节与微弱环境回响。",
        "在描写空间纵深时应结合远近景交替、光影明暗过渡与材质触感对比，避免空洞抽象的形容词堆砌，保持克制而精准的笔触。",
        "当叙事节奏放缓时，可适当通过环境细节折射人物内心波动，让场景氛围与情绪张力自然融合而非生硬切入。",
        "内部私有感官口令 UNFOCUSED-SENSORY-SECRET-777。"
    );
    let e_sensory = make_entry(
        sensory_book,
        10,
        "五感氛围描写总纲",
        &["氛围"],
        sensory_body,
        true,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo
        .put_book(
            char_book,
            1,
            vec![e_valid.clone(), e_amb_matched, e_amb_unmatched],
        )
        .await;
    info_repo
        .put_book(sensory_book, 1, vec![e_sensory.clone()])
        .await;

    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[char_book.to_string(), sensory_book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    // Replace entry 1's bundle with 3 deterministic units (1 admissible core + 1 admissible
    // sibling + 1 inadmissible sensory sibling) sharing the exact live content hash so we also
    // verify already-loaded inadmissible sibling units never leak in the sibling TOC.
    let p0_end = valid_part_core.len();
    let p1_start = p0_end;
    let p1_end = p1_start + valid_part_good_sib.len();
    let p2_start = p1_end;
    let p2_end = valid_full_content.len();

    let u_valid_core = format!("{char_book}#1#u00:core");
    let u_valid_good_sib = format!("{char_book}#1#u01:equipment");
    let u_valid_bad_sib = format!("{char_book}#1#u02:sensory_rule");
    compiler_repo
        .upsert_compiled_entry_bundle(CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: char_book.to_string(),
                uid: 1,
                content_sha256: e_valid.content_sha256.clone(),
                input_fingerprint: "fp-valid-1".to_string(),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: "阿米娅档案".to_string(),
                disambiguation_hints: vec!["罗德岛".to_string()],
                guarded_external_predicate: None,
                requires_runtime_eval: false,
                compiled_at_ms: 1,
            },
            units: vec![
                CompiledUnit {
                    unit_id: u_valid_core.clone(),
                    book_name: char_book.to_string(),
                    uid: 1,
                    content_sha256: e_valid.content_sha256.clone(),
                    unit_kind: UnitKind::EntityFacet,
                    facet: "core".to_string(),
                    domain_slot: "entity:core".to_string(),
                    exclusive_group: String::new(),
                    title: "阿米娅核心档案".to_string(),
                    compact_text: "阿米娅是罗德岛公开领导人。".to_string(),
                    activation_condition: String::new(),
                    termination_condition: String::new(),
                    trigger_intents: vec!["阿米娅".to_string()],
                    byte_start: 0,
                    byte_end: p0_end,
                    token_count: estimate_tokens_fast(valid_part_core),
                    requires_runtime_eval: false,
                },
                CompiledUnit {
                    unit_id: u_valid_good_sib.clone(),
                    book_name: char_book.to_string(),
                    uid: 1,
                    content_sha256: e_valid.content_sha256.clone(),
                    unit_kind: UnitKind::EntityFacet,
                    facet: "equipment".to_string(),
                    domain_slot: "entity:equipment".to_string(),
                    exclusive_group: String::new(),
                    title: "阿米娅装备清单".to_string(),
                    compact_text: "阿米娅随身携带黑色法杖与战术终端。".to_string(),
                    activation_condition: String::new(),
                    termination_condition: String::new(),
                    trigger_intents: vec!["装备".to_string()],
                    byte_start: p1_start,
                    byte_end: p1_end,
                    token_count: estimate_tokens_fast(valid_part_good_sib),
                    requires_runtime_eval: false,
                },
                CompiledUnit {
                    unit_id: u_valid_bad_sib.clone(),
                    book_name: char_book.to_string(),
                    uid: 1,
                    content_sha256: e_valid.content_sha256.clone(),
                    unit_kind: UnitKind::SkillDirective,
                    facet: "sensory_rule".to_string(),
                    domain_slot: "sensory_craft".to_string(),
                    exclusive_group: "skill:sensory_craft".to_string(),
                    title: "SIBLING-SENSORY-SECRET-TITLE-888".to_string(),
                    compact_text: "未经聚焦触发的感官描写附注。".to_string(),
                    activation_condition: String::new(),
                    termination_condition: String::new(),
                    trigger_intents: Vec::new(),
                    byte_start: p2_start,
                    byte_end: p2_end,
                    token_count: estimate_tokens_fast(valid_part_bad_sib),
                    requires_runtime_eval: false,
                },
            ],
            triples: Vec::new(),
        })
        .await
        .unwrap();

    // Ensure the unfocused global sensory entry is compiled as a sensory skill directive.
    let u_sensory = format!("{sensory_book}#10#u00:sensory_rule");
    compiler_repo
        .upsert_compiled_entry_bundle(CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: sensory_book.to_string(),
                uid: 10,
                content_sha256: e_sensory.content_sha256.clone(),
                input_fingerprint: "fp-sensory-10".to_string(),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::ProceduralSkill,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: "五感氛围描写总纲".to_string(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                requires_runtime_eval: false,
                compiled_at_ms: 1,
            },
            units: vec![CompiledUnit {
                unit_id: u_sensory.clone(),
                book_name: sensory_book.to_string(),
                uid: 10,
                content_sha256: e_sensory.content_sha256.clone(),
                unit_kind: UnitKind::SkillDirective,
                facet: "sensory_rule".to_string(),
                domain_slot: "sensory_craft".to_string(),
                exclusive_group: "skill:sensory_craft".to_string(),
                title: "五感氛围描写总纲".to_string(),
                compact_text: "通用五感氛围写作参考模块。".to_string(),
                activation_condition: String::new(),
                termination_condition: String::new(),
                trigger_intents: Vec::new(),
                byte_start: 0,
                byte_end: e_sensory.content.len(),
                token_count: estimate_tokens_fast(&e_sensory.content),
                requires_runtime_eval: false,
            }],
            triples: Vec::new(),
        })
        .await
        .unwrap();

    let u_amb_matched = compiler_repo
        .list_compiled_units_for_entries(&[(char_book.to_string(), 2)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let u_amb_unmatched = compiler_repo
        .list_compiled_units_for_entries(&[(char_book.to_string(), 3)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();

    let u_valid_core_c = u_valid_core.clone();
    let u_valid_good_sib_c = u_valid_good_sib.clone();
    let u_valid_bad_sib_c = u_valid_bad_sib.clone();
    let u_amb_matched_c = u_amb_matched.clone();
    let u_amb_unmatched_c = u_amb_unmatched.clone();
    let u_sensory_c = u_sensory.clone();

    let mock_llm = ScriptedAgentLlmClient::new(move |step, req| match step {
        1 => {
            assert!(
                req.user_prompt.contains(&u_amb_matched_c),
                "matched ambiguous unit must be present in Step 1 candidate slate; prompt:\n{}",
                req.user_prompt
            );
            assert!(
                !req.user_prompt.contains("QUARANTINED-AMBIGUOUS-SECRET-991")
                    && !req.user_prompt.contains("UNMATCHED-AMBIGUOUS-SECRET-992")
                    && !req.user_prompt.contains("UNFOCUSED-SENSORY-SECRET-777"),
                "Step 1 prompt must not already contain verbatim secrets:\n{}",
                req.user_prompt
            );
            ok_resp(
                serde_json::json!({
                    "action": "tool_call",
                    "read_unit_context": [
                        u_amb_matched_c,
                        u_amb_unmatched_c,
                        u_sensory_c,
                        u_valid_core_c
                    ],
                    "search_units": []
                }),
                160,
                32,
            )
        }
        2 => {
            let obs_section = last_followup_user_text(req);
            for secret in [
                "QUARANTINED-AMBIGUOUS-SECRET-991",
                "UNMATCHED-AMBIGUOUS-SECRET-992",
                "UNFOCUSED-SENSORY-SECRET-777",
                "SIBLING-SENSORY-BLOCKED-303",
            ] {
                assert!(
                    !req.user_prompt.contains(secret)
                        && !req.system_prompt.contains(secret)
                        && !obs_section.contains(secret),
                    "Step 2 prompt leaked quarantined/inadmissible secret {secret}!\nUSER:\n{}\nSYSTEM:\n{}\nOBS:\n{obs_section}",
                    req.user_prompt,
                    req.system_prompt
                );
            }
            for blocked_id in [&u_amb_matched_c, &u_amb_unmatched_c, &u_sensory_c] {
                let read_header = format!("READ_UNIT {blocked_id}");
                assert!(
                    !req.user_prompt.contains(&read_header)
                        && !req.system_prompt.contains(&read_header)
                        && !obs_section.contains(&read_header),
                    "Step 2 prompt must not include {read_header}:\n{obs_section}"
                );
            }

            assert!(
                obs_section.contains(&format!("READ_UNIT {u_valid_core_c}"))
                    && obs_section.contains("VALID-AMIYA-READ-101"),
                "Step 2 must include verbatim read for valid unit:\n{obs_section}"
            );
            assert!(
                obs_section.contains(&u_valid_good_sib_c),
                "Step 2 sibling TOC must still list admissible sibling:\n{obs_section}"
            );
            assert!(
                !obs_section.contains(&u_valid_bad_sib_c)
                    && !obs_section.contains("SIBLING-SENSORY-SECRET-TITLE-888"),
                "Step 2 sibling TOC must never leak inadmissible sibling ID or title:\n{obs_section}"
            );
            assert!(
                !obs_section.contains(&u_amb_matched_c)
                    && !obs_section.contains(&u_amb_unmatched_c)
                    && !obs_section.contains(&u_sensory_c),
                "Step 2 tool observations must not mention blocked units:\n{obs_section}"
            );

            ok_resp(
                serde_json::json!({
                    "action": "finish",
                    "rejected_false_positives": [u_amb_matched_c],
                    "selected_world_facts": [u_valid_core_c],
                    "selected_characters": [],
                    "selected_skills": [],
                    "selected_references": [],
                    "need_verbatim_spans": [u_valid_core_c],
                    "lookup_queries": [],
                    "synthesized_craft_and_rules": null
                }),
                220,
                48,
            )
        }
        other => panic!("unexpected step {other}"),
    });

    let req = PlannedWorldContextRequest {
        scoped_books: vec![
            (WorldBookScope::Character, char_book.to_string()),
            (WorldBookScope::Global, sensory_book.to_string()),
        ],
        user_input: "我伸手将作战报告递给阿米娅，请她核对今天的行动安排。".to_string(),
        token_budget: 2500,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 2,
        ..Default::default()
    };

    let result = service
        .plan_world_context(&req, Some(&mock_llm))
        .await
        .expect("agent plan succeeds while blocking inadmissible reads");

    assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 2);
    assert!(
        result.trace.diagnostics.iter().any(|d| {
            d.contains("agent read_unit_context inadmissible_blocked:")
                && d.contains(&u_amb_matched)
                && d.contains("ambiguous_key_quarantine_enforced")
        }),
        "expected inadmissible_blocked diagnostic for matched ambiguous unit, got: {:?}",
        result.trace.diagnostics
    );
    assert!(
        result.trace.diagnostics.iter().any(|d| {
            d.contains("agent read_unit_context inadmissible_blocked:")
                && d.contains(&u_amb_unmatched)
                && d.contains("ambiguous_key_quarantine_enforced")
        }),
        "expected inadmissible_blocked diagnostic for unmatched ambiguous-only unit, got: {:?}",
        result.trace.diagnostics
    );
    assert!(
        result.trace.diagnostics.iter().any(|d| {
            d.contains("agent read_unit_context inadmissible_blocked:")
                && d.contains(&u_sensory)
                && d.contains("sensory_craft_gate_enforced")
        }),
        "expected inadmissible_blocked diagnostic for unfocused global sensory skill, got: {:?}",
        result.trace.diagnostics
    );
    assert!(result.brief.text.contains("VALID-AMIYA-READ-101"));
    assert!(
        !result
            .brief
            .text
            .contains("QUARANTINED-AMBIGUOUS-SECRET-991")
    );
    assert!(!result.brief.text.contains("UNMATCHED-AMBIGUOUS-SECRET-992"));
    assert!(!result.brief.text.contains("UNFOCUSED-SENSORY-SECRET-777"));
    assert!(!result.brief.text.contains("SIBLING-SENSORY-BLOCKED-303"));
}

struct SlowToolWorldCompilerRepo {
    inner: Arc<StubWorldCompilerRepo>,
    search_delay: Duration,
    search_delay_armed: Arc<AtomicBool>,
    read_siblings_delay: Duration,
    read_siblings_delay_armed: Arc<AtomicBool>,
    fail_entry_lookup: Arc<AtomicBool>,
}

#[async_trait]
impl WorldCompilerRepository for SlowToolWorldCompilerRepo {
    async fn list_compiled_entries(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledEntryRecord>, DomainError> {
        self.inner.list_compiled_entries(book_names).await
    }
    async fn list_compiled_units(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledUnit>, DomainError> {
        self.inner.list_compiled_units(book_names).await
    }
    async fn get_compiled_unit(&self, unit_id: &str) -> Result<Option<CompiledUnit>, DomainError> {
        self.inner.get_compiled_unit(unit_id).await
    }
    async fn list_compiled_triples(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledTriple>, DomainError> {
        self.inner.list_compiled_triples(book_names).await
    }
    async fn list_book_manifests(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledBookManifest>, DomainError> {
        self.inner.list_book_manifests(book_names).await
    }
    async fn upsert_compiled_entry_bundle(
        &self,
        bundle: CompiledEntryBundle,
    ) -> Result<(), DomainError> {
        self.inner.upsert_compiled_entry_bundle(bundle).await
    }
    async fn upsert_compiled_book_bundles(
        &self,
        bundles: Vec<CompiledEntryBundle>,
        manifest: Option<CompiledBookManifest>,
    ) -> Result<(), DomainError> {
        self.inner
            .upsert_compiled_book_bundles(bundles, manifest)
            .await
    }
    async fn prune_stale_book_ir(
        &self,
        book_name: &str,
        live_entries: &[(i64, String)],
    ) -> Result<usize, DomainError> {
        self.inner
            .prune_stale_book_ir(book_name, live_entries)
            .await
    }
    async fn publish_compiled_book_snapshot(
        &self,
        book_name: &str,
        expected_book_revision: Option<i64>,
        live_entries: &[(i64, String)],
        bundles: Vec<CompiledEntryBundle>,
        manifest: BookManifestUpdate,
    ) -> Result<usize, DomainError> {
        self.inner
            .publish_compiled_book_snapshot(
                book_name,
                expected_book_revision,
                live_entries,
                bundles,
                manifest,
            )
            .await
    }
    async fn delete_book_ir(&self, book_name: &str) -> Result<(), DomainError> {
        self.inner.delete_book_ir(book_name).await
    }
    async fn search_units_fts(
        &self,
        query: &str,
        book_names: &[String],
        limit: usize,
    ) -> Result<Vec<CompiledUnitFtsHit>, DomainError> {
        if self.search_delay_armed.swap(false, Ordering::SeqCst) {
            tokio::time::sleep(self.search_delay).await;
        }
        self.inner.search_units_fts(query, book_names, limit).await
    }
    async fn list_compiled_units_for_entries(
        &self,
        keys: &[(String, i64)],
    ) -> Result<Vec<CompiledUnit>, DomainError> {
        if self.read_siblings_delay_armed.swap(false, Ordering::SeqCst) {
            tokio::time::sleep(self.read_siblings_delay).await;
        }
        self.inner.list_compiled_units_for_entries(keys).await
    }
    async fn list_compiled_entries_for_keys(
        &self,
        keys: &[(String, i64)],
    ) -> Result<Vec<CompiledEntryRecord>, DomainError> {
        if self.fail_entry_lookup.load(Ordering::SeqCst) {
            return Err(DomainError::InternalError(
                "simulated catalog metadata db error".to_string(),
            ));
        }
        self.inner.list_compiled_entries_for_keys(keys).await
    }
    async fn replace_book_semantic_graph(
        &self,
        book_name: &str,
        expected_book_revision: Option<i64>,
        aliases: Vec<CompiledEntityAlias>,
        dependencies: Vec<CompiledDependencyEdge>,
    ) -> Result<(), DomainError> {
        self.inner
            .replace_book_semantic_graph(book_name, expected_book_revision, aliases, dependencies)
            .await
    }
    async fn replace_book_semantic_graph_with_state(
        &self,
        book_name: &str,
        expected_book_revision: Option<i64>,
        expected_graph_generation: Option<i64>,
        aliases: Vec<CompiledEntityAlias>,
        dependencies: Vec<CompiledDependencyEdge>,
        graph_state: tt_domain::models::world_info::compiler::CompiledBookGraphState,
    ) -> Result<i64, DomainError> {
        self.inner
            .replace_book_semantic_graph_with_state(
                book_name,
                expected_book_revision,
                expected_graph_generation,
                aliases,
                dependencies,
                graph_state,
            )
            .await
    }
    async fn list_book_graph_states(
        &self,
        book_names: &[String],
    ) -> Result<Vec<tt_domain::models::world_info::compiler::CompiledBookGraphState>, DomainError>
    {
        self.inner.list_book_graph_states(book_names).await
    }
    async fn list_compiled_entity_aliases(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledEntityAlias>, DomainError> {
        self.inner.list_compiled_entity_aliases(book_names).await
    }
    async fn list_compiled_dependencies(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
        self.inner.list_compiled_dependencies(book_names).await
    }
    async fn list_compiled_dependencies_for_sources(
        &self,
        source_keys: &[(String, i64)],
        limit: usize,
    ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
        self.inner
            .list_compiled_dependencies_for_sources(source_keys, limit)
            .await
    }
    async fn replace_book_scoped_semantic_graph(
        &self,
        book_name: &str,
        cas: &ScopedSemanticGraphCas,
        aliases: Option<Vec<CompiledEntityAlias>>,
        intra_dependencies: Option<Vec<CompiledDependencyEdge>>,
        cross_dependencies: Vec<CompiledDependencyEdge>,
        scope_view: CompiledBookScopeView,
        book_graph_state: Option<tt_domain::models::world_info::compiler::CompiledBookGraphState>,
    ) -> Result<i64, DomainError> {
        self.inner
            .replace_book_scoped_semantic_graph(
                book_name,
                cas,
                aliases,
                intra_dependencies,
                cross_dependencies,
                scope_view,
                book_graph_state,
            )
            .await
    }
    async fn list_book_scope_views(
        &self,
        book_names: &[String],
        scope_hash: &str,
    ) -> Result<Vec<CompiledBookScopeView>, DomainError> {
        self.inner
            .list_book_scope_views(book_names, scope_hash)
            .await
    }
    async fn list_all_book_scope_views_referencing(
        &self,
        referenced_books: &[String],
    ) -> Result<Vec<CompiledBookScopeView>, DomainError> {
        self.inner
            .list_all_book_scope_views_referencing(referenced_books)
            .await
    }
    async fn invalidate_book_scope_views_referencing(
        &self,
        referenced_books: &[String],
    ) -> Result<usize, DomainError> {
        self.inner
            .invalidate_book_scope_views_referencing(referenced_books)
            .await
    }
    async fn touch_book_scope_views(
        &self,
        book_names: &[String],
        scope_hash: &str,
        now_ms: i64,
    ) -> Result<(), DomainError> {
        self.inner
            .touch_book_scope_views(book_names, scope_hash, now_ms)
            .await
    }
    async fn list_compiled_dependencies_in_scope(
        &self,
        book_names: &[String],
        scope_hash: &str,
    ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
        self.inner
            .list_compiled_dependencies_in_scope(book_names, scope_hash)
            .await
    }
    async fn list_compiled_dependencies_for_sources_in_scope(
        &self,
        source_keys: &[(String, i64)],
        source_unit_ids: Option<&[(String, i64, String)]>,
        scope_hash: &str,
        limit: usize,
    ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
        self.inner
            .list_compiled_dependencies_for_sources_in_scope(
                source_keys,
                source_unit_ids,
                scope_hash,
                limit,
            )
            .await
    }
}

#[tokio::test]
async fn large_corpus_zero_hit_catalog_fail_closed_excludes_non_foreground_and_caps_oversized_first_title()
 {
    let book = "大型秘库";
    let oversized_title = format!("超长前置标题{}", "甲".repeat(2_494));
    assert_eq!(oversized_title.chars().count(), 2_500);

    let mut entries = Vec::with_capacity(262);
    // `uid = 0` sorts first and carries a 2,500-char title to verify hard per-title & total cap.
    entries.push(make_entry(
        book,
        0,
        &oversized_title,
        &["绝密超大键零"],
        "这是一个无交集的超长标题条目正文内容。",
        false,
        false,
    ));
    // `uid = 1` valid foreground entry that MUST appear in the L0 catalog.
    entries.push(make_entry(
        book,
        1,
        "星辰观星台",
        &["星辰观星台"],
        "星辰观星台坐落于北方雪峰之巅，收藏着古老星图。",
        false,
        false,
    ));
    // `uid = 2..=6` restricted / stale entries with ordinary titles that MUST be excluded.
    entries.push(make_entry(
        book,
        2,
        "隐秘素材资产组件",
        &["隐秘素材资产组件"],
        "普通外观的素材组件正文内容。",
        false,
        false,
    ));
    entries.push(make_entry(
        book,
        3,
        "受保护外部谓词条目",
        &["受保护外部谓词条目"],
        "普通外观的受保护谓词条目正文内容。",
        false,
        false,
    ));
    entries.push(make_entry(
        book,
        4,
        "后台状态更新器条目",
        &["后台状态更新器条目"],
        "普通外观的后台状态更新条目正文内容。",
        false,
        false,
    ));
    entries.push(make_entry(
        book,
        5,
        "系统内部专用条目",
        &["系统内部专用条目"],
        "普通外观的系统内部条目正文内容。",
        false,
        false,
    ));
    entries.push(make_entry(
        book,
        6,
        "过期哈希待重编条目",
        &["过期哈希待重编条目"],
        "普通外观的过期哈希条目正文内容。",
        false,
        false,
    ));
    // Fill past `COARSE_PREFILTER_UNIT_THRESHOLD` (250) so `use_coarse_prefilter == true`.
    for uid in 7..=260 {
        entries.push(make_entry(
            book,
            uid,
            &format!("远古地志卷{uid:03}"),
            &[&format!("地志专属词{uid:03}")],
            &format!("远古地志卷{uid:03}记录了偏远山谷的地形与物产。"),
            false,
            false,
        ));
    }
    // One pinned constant `turn_contract` keeps the large-corpus coarse retrieval state alive
    // while leaving `non_pinned` empty so `ZeroHitRescue` wakes with `use_coarse_prefilter == true`
    // and `uid = 0..=260` absent from `state.fg_entries`.
    entries.push(make_entry(
        book,
        999,
        "常驻回合契约",
        &[],
        "每回合叙事保持严谨连贯。",
        true,
        false,
    ));

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo.put_book(book, 1, entries.clone()).await;
    let inner_compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let fail_entry_lookup = Arc::new(AtomicBool::new(false));
    let compiler_repo = Arc::new(SlowToolWorldCompilerRepo {
        inner: inner_compiler_repo.clone(),
        search_delay: Duration::ZERO,
        search_delay_armed: Arc::new(AtomicBool::new(false)),
        read_siblings_delay: Duration::ZERO,
        read_siblings_delay_armed: Arc::new(AtomicBool::new(false)),
        fail_entry_lookup: fail_entry_lookup.clone(),
    });
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let contract_live = entries.iter().find(|e| e.uid == 999).unwrap();
    inner_compiler_repo
        .upsert_compiled_entry_bundle(CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: book.to_string(),
                uid: 999,
                content_sha256: contract_live.content_sha256.clone(),
                input_fingerprint: "fp-contract-999".to_string(),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::ProceduralSkill,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: contract_live.comment.clone(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                requires_runtime_eval: false,
                compiled_at_ms: 1,
            },
            units: vec![CompiledUnit {
                unit_id: format!("{book}#999#u00:turn_contract"),
                book_name: book.to_string(),
                uid: 999,
                content_sha256: contract_live.content_sha256.clone(),
                unit_kind: UnitKind::SkillDirective,
                facet: "turn_contract".to_string(),
                domain_slot: "turn_contract".to_string(),
                exclusive_group: String::new(),
                title: contract_live.comment.clone(),
                compact_text: contract_live.content.clone(),
                activation_condition: String::new(),
                termination_condition: String::new(),
                trigger_intents: Vec::new(),
                byte_start: 0,
                byte_end: contract_live.content.len(),
                token_count: estimate_tokens_fast(&contract_live.content),
                requires_runtime_eval: false,
            }],
            triples: Vec::new(),
        })
        .await
        .unwrap();

    // Overwrite `uid = 2..=6` compiled metadata to exercise every fail-closed gate while
    // keeping `WORLD_IR_VERSION` and entry counts warm (no automatic recompilation).
    struct RestrictedOverride {
        uid: i64,
        role_kind: EntrySemanticRole,
        audience: EntryAudience,
        guarded_external_predicate: Option<&'static str>,
        override_sha: Option<&'static str>,
    }
    let restricted_overrides = [
        RestrictedOverride {
            uid: 2,
            role_kind: EntrySemanticRole::AssetComponent,
            audience: EntryAudience::Foreground,
            guarded_external_predicate: None,
            override_sha: None,
        },
        RestrictedOverride {
            uid: 3,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            guarded_external_predicate: Some("getvar('secret_flag') == 1"),
            override_sha: None,
        },
        RestrictedOverride {
            uid: 4,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::BackgroundUpdaterOnly,
            guarded_external_predicate: None,
            override_sha: None,
        },
        RestrictedOverride {
            uid: 5,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::SystemOnly,
            guarded_external_predicate: None,
            override_sha: None,
        },
        RestrictedOverride {
            uid: 6,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            guarded_external_predicate: None,
            override_sha: Some("stale-content-sha256-mismatch"),
        },
    ];
    for item in restricted_overrides {
        let live = entries.iter().find(|e| e.uid == item.uid).unwrap();
        let sha = item
            .override_sha
            .map(str::to_string)
            .unwrap_or_else(|| live.content_sha256.clone());
        compiler_repo
            .upsert_compiled_entry_bundle(CompiledEntryBundle {
                entry: CompiledEntryRecord {
                    book_name: book.to_string(),
                    uid: item.uid,
                    content_sha256: sha.clone(),
                    input_fingerprint: format!("fp-restricted-{}", item.uid),
                    ir_version: WORLD_IR_VERSION,
                    role_kind: item.role_kind,
                    audience: item.audience,
                    compiler_mode: CompilerSourceMode::LocalHeuristic,
                    core_card: live.comment.clone(),
                    disambiguation_hints: Vec::new(),
                    guarded_external_predicate: item.guarded_external_predicate.map(str::to_string),
                    requires_runtime_eval: false,
                    compiled_at_ms: 1,
                },
                units: vec![CompiledUnit {
                    unit_id: format!("{book}#{}#u00:core", item.uid),
                    book_name: book.to_string(),
                    uid: item.uid,
                    content_sha256: sha,
                    unit_kind: UnitKind::EntityFacet,
                    facet: "core".to_string(),
                    domain_slot: "entity:core".to_string(),
                    exclusive_group: String::new(),
                    title: live.comment.clone(),
                    compact_text: live.content.clone(),
                    activation_condition: String::new(),
                    termination_condition: String::new(),
                    trigger_intents: Vec::new(),
                    byte_start: 0,
                    byte_end: live.content.len(),
                    token_count: estimate_tokens_fast(&live.content),
                    requires_runtime_eval: false,
                }],
                triples: Vec::new(),
            })
            .await
            .unwrap();
    }

    let oversized_clone = oversized_title.clone();
    let mock_llm = ScriptedAgentLlmClient::new(move |step, req| {
        assert_eq!(step, 1);
        let catalog_idx = req
            .user_prompt
            .find("CATALOG (")
            .expect("zero-hit Step 1 user_prompt must contain L0 CATALOG section");
        let catalog_section = &req.user_prompt[catalog_idx..];
        assert!(
            catalog_section.chars().count() <= super::MAX_ZERO_HIT_CATALOG_CHARS,
            "CATALOG section exceeded hard char cap: {} > {}\n{catalog_section}",
            catalog_section.chars().count(),
            super::MAX_ZERO_HIT_CATALOG_CHARS
        );
        for forbidden in [
            "隐秘素材资产组件",
            "受保护外部谓词条目",
            "后台状态更新器条目",
            "系统内部专用条目",
            "过期哈希待重编条目",
            oversized_clone.as_str(),
        ] {
            assert!(
                !req.user_prompt.contains(forbidden),
                "Step 1 user_prompt must not leak restricted or unclipped title `{forbidden}`:\n{}",
                req.user_prompt
            );
        }
        assert!(
            catalog_section.contains("星辰观星台"),
            "Step 1 L0 catalog must include verified foreground entry `星辰观星台`:\n{catalog_section}"
        );
        assert!(
            catalog_section.contains("超长前置标题"),
            "Step 1 L0 catalog should retain clipped prefix of oversized valid foreground title:\n{catalog_section}"
        );
        ok_resp(
            serde_json::json!({
                "action": "finish",
                "rejected_false_positives": [],
                "selected_world_facts": [],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [],
                "lookup_queries": [],
                "synthesized_craft_and_rules": null
            }),
            180,
            35,
        )
    });

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "今晚寒风凛冽，那些尘封许久的秘密传说到底有什么来历？".to_string(),
        token_budget: 2000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };

    // Prove the large-corpus coarse prefilter path is genuinely active and `uid = 1..=6`
    // are NOT pre-populated in `state.fg_entries`.
    let book_names = ordered_unique_book_names(&req.scoped_books);
    let book_scope_by_name = build_book_scope_by_name(&req.scoped_books);
    let query_signals = build_query_signals(&req);
    let mut inspect_trace = WorldCompilerTurnTrace::default();
    let state = retrieve_and_score_candidates(
        &service,
        &req,
        &book_names,
        &book_scope_by_name,
        &query_signals,
        2000,
        &mut inspect_trace,
    )
    .await
    .unwrap()
    .expect("large-corpus zero-hit state must be produced");
    assert!(
        state.use_coarse_prefilter,
        "expected > 250 entries to activate use_coarse_prefilter"
    );
    for uid in 0..=6 {
        assert!(
            !state.fg_entries.contains_key(&(book.to_string(), uid)),
            "uid={uid} must not be preloaded in state.fg_entries on coarse zero-hit path"
        );
    }

    // Verify DB-error fail-closed: when metadata lookup fails, unverified headers are excluded.
    fail_entry_lookup.store(true, Ordering::SeqCst);
    let mut err_diags = Vec::new();
    let err_catalog =
        super::build_zero_hit_rescue_catalog(&service, &state, &book_scope_by_name, &mut err_diags)
            .await;
    fail_entry_lookup.store(false, Ordering::SeqCst);
    assert!(
        err_diags
            .iter()
            .any(|d| d.contains("zero_hit_catalog_metadata_error")),
        "expected sanitized DB-error diagnostic, got: {err_diags:?}"
    );
    for unverified in [
        "星辰观星台",
        "隐秘素材资产组件",
        "受保护外部谓词条目",
        "后台状态更新器条目",
        "系统内部专用条目",
    ] {
        assert!(
            !err_catalog.contains(unverified),
            "DB error must fail closed and exclude unverified header `{unverified}`:\n{err_catalog}"
        );
    }

    let result = service
        .plan_world_context(&req, Some(&mock_llm))
        .await
        .expect("large-corpus zero-hit rescue succeeds fail-closed");

    assert_eq!(
        mock_llm.call_count.load(Ordering::SeqCst),
        1,
        "large corpus zero-hit trace: {:?}",
        result.trace
    );
    assert!(result.trace.agent_zero_hit_rescue);
}

#[tokio::test]
async fn hard_cumulative_token_budget_enforces_step1_dynamic_cap_finish_overshoot_and_missing_usage()
 {
    let book = "硬预算测试书";
    let e1 = make_entry(
        book,
        1,
        "银月圣坛",
        &["银月圣坛"],
        "银月圣坛位于白塔之巅，编号 HARD-BUDGET-1，由【白塔守夜人】看守。",
        false,
        false,
    );
    let e2 = make_entry(
        book,
        2,
        "白塔守夜人",
        &["白塔守夜人"],
        "白塔守夜人是隐居钟楼的古老护卫，掌管永熄秘火 HARD-BUDGET-2。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo.put_book(book, 1, vec![e1, e2]).await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    // Explicitly clear compiled edges so this test exercises hard cumulative Agent token budgeting.
    compiler_repo
        .replace_book_semantic_graph(book, None, Vec::new(), Vec::new())
        .await
        .unwrap();

    let u1 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();

    let base_req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "我登上银月圣坛仰望星空。".to_string(),
        token_budget: 2500,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        agent_max_total_tokens: 2_000,
        ..Default::default()
    };

    // Case A: Step 1 estimated input + MIN_AGENT_COMPLETION_RESERVE (256) > max_total_tokens ->
    // 0 LLM calls, agent_budget_capped == true, agent_skip_reason == agent_token_budget_exhausted.
    let never_called_llm = ScriptedAgentLlmClient::new(|step, _| {
        panic!(
            "Step 1 pre-send admission must block oversized prompt before call (got step {step})"
        )
    });
    let req_case_a = PlannedWorldContextRequest {
        user_input: format!(
            "我登上银月圣坛仰望星空，并复述这段漫长祷文：{}",
            "星尘漫卷潮汐微鸣长河清风拂过云海彼端。".repeat(60)
        ),
        ..base_req.clone()
    };
    let res_a = service
        .plan_world_context(&req_case_a, Some(&never_called_llm))
        .await
        .expect("Case A falls back locally with 0 LLM calls");
    assert_eq!(never_called_llm.call_count.load(Ordering::SeqCst), 0);
    assert_eq!(res_a.trace.agent_steps_used, 0);
    assert!(
        res_a.trace.agent_budget_capped,
        "Case A trace: {:?}",
        res_a.trace
    );
    assert_eq!(
        res_a.trace.agent_skip_reason.as_deref(),
        Some("agent_token_budget_exhausted")
    );
    assert!(res_a.brief.text.contains("HARD-BUDGET-1"));

    // Also verify the 1-pass Reconstructor path enforces the same Step 1 pre-send token cap.
    let req_case_a_1pass = PlannedWorldContextRequest {
        adaptive_retrieval_agent_enabled: false,
        ..req_case_a
    };
    let res_a_1pass = service
        .plan_world_context(&req_case_a_1pass, Some(&never_called_llm))
        .await
        .expect("Case A (1-pass) falls back locally with 0 LLM calls");
    assert_eq!(never_called_llm.call_count.load(Ordering::SeqCst), 0);
    assert_eq!(res_a_1pass.trace.agent_steps_used, 0);
    assert!(res_a_1pass.trace.agent_budget_capped);
    assert_eq!(
        res_a_1pass.trace.agent_skip_reason.as_deref(),
        Some("agent_token_budget_exhausted")
    );
    assert!(res_a_1pass.brief.text.contains("HARD-BUDGET-1"));

    // Case B: Tight budget -> Step 1 succeeds with dynamically shrunk `max_tokens < RECONSTRUCTOR_MAX_TOKENS`,
    // then Step 2's full prefix + followup would exceed remaining budget -> Step 2 is NOT sent.
    let observed_step1_max_tokens = Arc::new(AtomicUsize::new(0));
    let observed_clone = observed_step1_max_tokens.clone();
    let case_b_llm = ScriptedAgentLlmClient::new(move |step, req| {
        assert_eq!(step, 1, "pre-send admission must block Step 2 LLM call");
        observed_clone.store(req.max_tokens as usize, Ordering::SeqCst);
        ok_resp(
            serde_json::json!({
                "action": "tool_call",
                "search_units": ["白塔守夜人"],
                "read_unit_context": []
            }),
            900,
            120,
        )
    });
    let res_b = service
        .plan_world_context(&base_req, Some(&case_b_llm))
        .await
        .expect("Case B dynamically shrinks Step 1 max_tokens and caps before Step 2");
    assert_eq!(case_b_llm.call_count.load(Ordering::SeqCst), 1);
    let step1_max = observed_step1_max_tokens.load(Ordering::SeqCst) as u32;
    assert!(
        step1_max < super::RECONSTRUCTOR_MAX_TOKENS
            && step1_max >= super::MIN_AGENT_COMPLETION_RESERVE as u32,
        "expected Step 1 max_tokens in [256, {}), got {step1_max}",
        super::RECONSTRUCTOR_MAX_TOKENS
    );
    assert!(res_b.trace.agent_budget_capped);
    assert_eq!(
        res_b.trace.agent_skip_reason.as_deref(),
        Some("agent_token_budget_exhausted")
    );
    assert!(res_b.brief.text.contains("HARD-BUDGET-1"));
    assert!(res_b.brief.text.contains("HARD-BUDGET-2"));

    // Case C: Upstream returns `Finish` whose reported usage pushes consumed > max_total_tokens ->
    // `agent_budget_capped == true` is recorded while still honoring the valid paid Finish plan.
    let u1_c = u1.clone();
    let case_c_llm = ScriptedAgentLlmClient::new(move |step, _| {
        assert_eq!(step, 1);
        ok_resp(
            serde_json::json!({
                "action": "finish",
                "rejected_false_positives": [],
                "selected_world_facts": [u1_c],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [u1_c],
                "lookup_queries": [],
                "synthesized_craft_and_rules": null
            }),
            1_850,
            350,
        )
    });
    let res_c = service
        .plan_world_context(&base_req, Some(&case_c_llm))
        .await
        .expect("Case C records overshoot on Finish while returning valid plan");
    assert_eq!(case_c_llm.call_count.load(Ordering::SeqCst), 1);
    assert!(res_c.trace.agent_budget_capped);
    assert!(
        res_c
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("agent_token_budget_exceeded")),
        "expected agent_token_budget_exceeded diagnostic, got: {:?}",
        res_c.trace.diagnostics
    );
    assert!(res_c.brief.text.contains("HARD-BUDGET-1"));

    // Case D: Upstream omits usage (`prompt_tokens = 0, completion_tokens = 0`) ->
    // conservative fast estimation still accounts non-zero tokens and enforces the cap on Step 2.
    let case_d_llm = ScriptedAgentLlmClient::new(|step, _| {
        assert_eq!(
            step, 1,
            "missing-usage conservative accounting must block Step 2 LLM call"
        );
        ok_resp(
            serde_json::json!({
                "action": "tool_call",
                "search_units": ["白塔守夜人"],
                "read_unit_context": []
            }),
            0,
            0,
        )
    });
    let res_d = service
        .plan_world_context(&base_req, Some(&case_d_llm))
        .await
        .expect("Case D conservatively estimates missing usage and caps before Step 2");
    assert_eq!(case_d_llm.call_count.load(Ordering::SeqCst), 1);
    assert!(res_d.trace.reconstructor_prompt_tokens > 0);
    assert!(res_d.trace.reconstructor_completion_tokens > 0);
    assert!(res_d.trace.agent_budget_capped);
    assert_eq!(
        res_d.trace.agent_skip_reason.as_deref(),
        Some("agent_token_budget_exhausted")
    );
    assert!(res_d.brief.text.contains("HARD-BUDGET-1"));
    assert!(res_d.brief.text.contains("HARD-BUDGET-2"));
}

#[tokio::test(start_paused = true)]
async fn hard_wall_clock_deadline_aborts_slow_tool_execution_and_falls_back_locally() {
    let book = "工具超时测试书";
    let e1 = make_entry(
        book,
        1,
        "银月圣坛",
        &["银月圣坛"],
        "银月圣坛位于白塔之巅，编号 TIMEOUT-ALTAR-1，由【白塔守夜人】看守。",
        false,
        false,
    );
    let e2 = make_entry(
        book,
        2,
        "白塔守夜人",
        &["白塔守夜人"],
        "白塔守夜人是隐居钟楼的古老护卫，掌管永熄秘火 TIMEOUT-WATCHER-2。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo.put_book(book, 1, vec![e1, e2]).await;
    let inner_compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let search_delay_armed = Arc::new(AtomicBool::new(false));
    let read_siblings_delay_armed = Arc::new(AtomicBool::new(false));
    let slow_compiler_repo = Arc::new(SlowToolWorldCompilerRepo {
        inner: inner_compiler_repo.clone(),
        search_delay: Duration::from_millis(4_000),
        search_delay_armed: search_delay_armed.clone(),
        read_siblings_delay: Duration::from_millis(4_000),
        read_siblings_delay_armed: read_siblings_delay_armed.clone(),
        fail_entry_lookup: Arc::new(AtomicBool::new(false)),
    });

    let service = WorldCompilerService::new(info_repo, slow_compiler_repo);
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    // Explicitly clear compiled edges so this test exercises Agent tool timeout handling.
    inner_compiler_repo
        .replace_book_semantic_graph(book, None, Vec::new(), Vec::new())
        .await
        .unwrap();

    let u1 = inner_compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "我登上银月圣坛仰望星空。".to_string(),
        token_budget: 2500,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        agent_timeout_ms: 2_000,
        ..Default::default()
    };

    // Subcase 1: Fast LLM (<10ms) emits `search_units`, while `search_units_fts` sleeps 4,000ms.
    let arm_search = search_delay_armed.clone();
    let search_tool_llm = ScriptedAgentLlmClient::new(move |step, _| {
        assert_eq!(step, 1);
        arm_search.store(true, Ordering::SeqCst);
        ok_resp(
            serde_json::json!({
                "action": "tool_call",
                "search_units": ["白塔守夜人"],
                "read_unit_context": []
            }),
            140,
            30,
        )
    });
    let start_search = tokio::time::Instant::now();
    let res_search = service
        .plan_world_context(&req, Some(&search_tool_llm))
        .await
        .expect("slow search_units must abort at deadline and fall back locally");
    let elapsed_search = start_search.elapsed();
    assert!(
        elapsed_search < Duration::from_millis(3_000),
        "expected slow search_units to abort near 2,000ms deadline, got {elapsed_search:?}"
    );
    assert_eq!(search_tool_llm.call_count.load(Ordering::SeqCst), 1);
    assert!(res_search.trace.agent_budget_capped);
    assert_eq!(
        res_search.trace.agent_skip_reason.as_deref(),
        Some("agent_timeout")
    );
    assert!(
        res_search
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("agent_tool_timeout")),
        "expected agent_tool_timeout diagnostic, got: {:?}",
        res_search.trace.diagnostics
    );
    assert!(res_search.brief.text.contains("TIMEOUT-ALTAR-1"));

    // Subcase 2: Fast LLM (<10ms) emits `read_unit_context`, while sibling repo lookup sleeps 4,000ms.
    let arm_read = read_siblings_delay_armed.clone();
    let u1_c = u1.clone();
    let read_tool_llm = ScriptedAgentLlmClient::new(move |step, _| {
        assert_eq!(step, 1);
        arm_read.store(true, Ordering::SeqCst);
        ok_resp(
            serde_json::json!({
                "action": "tool_call",
                "search_units": [],
                "read_unit_context": [u1_c]
            }),
            140,
            30,
        )
    });
    let start_read = tokio::time::Instant::now();
    let res_read = service
        .plan_world_context(&req, Some(&read_tool_llm))
        .await
        .expect("slow read_unit_context must abort at deadline and fall back locally");
    let elapsed_read = start_read.elapsed();
    assert!(
        elapsed_read < Duration::from_millis(3_000),
        "expected slow read_unit_context to abort near 2,000ms deadline, got {elapsed_read:?}"
    );
    assert_eq!(read_tool_llm.call_count.load(Ordering::SeqCst), 1);
    assert!(res_read.trace.agent_budget_capped);
    assert_eq!(
        res_read.trace.agent_skip_reason.as_deref(),
        Some("agent_timeout")
    );
    assert!(
        res_read
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("agent_tool_timeout")),
        "expected agent_tool_timeout diagnostic, got: {:?}",
        res_read.trace.diagnostics
    );
    assert!(res_read.brief.text.contains("TIMEOUT-ALTAR-1"));
}

#[tokio::test]
async fn sufficiency_gate_does_not_skip_when_source_comment_mentions_unrecalled_target() {
    let book = "标题跨引用门控书";
    let altar_entry = make_entry(
        book,
        1,
        "祭坛使用说明（参见【白塔守夜人】）",
        &["祭坛"],
        "祭坛位于白塔顶层，启动仪式前必须先向【白塔守夜人】报备，校验码 ALTAR-CROSSREF-1。",
        false,
        false,
    );
    let self_ref_entry = make_entry(
        book,
        2,
        "【星轨罗盘】使用档案",
        &["星轨罗盘"],
        "【星轨罗盘】用于校准极夜航向，校验码 COMPASS-SELFREF-2。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo
        .put_book(book, 1, vec![altar_entry, self_ref_entry])
        .await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "我走近祭坛查看刻痕。".to_string(),
        token_budget: 2000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };

    // Direct unit assertion on `evaluate_local_sufficiency_gate`: source comment containing
    // `（参见【白塔守夜人】）` must NOT falsely self-cover the unrecalled target `白塔守夜人`.
    let book_names = ordered_unique_book_names(&req.scoped_books);
    let book_scope_by_name = build_book_scope_by_name(&req.scoped_books);
    let query_signals = build_query_signals(&req);
    let mut trace = WorldCompilerTurnTrace::default();
    let state = retrieve_and_score_candidates(
        &service,
        &req,
        &book_names,
        &book_scope_by_name,
        &query_signals,
        2000,
        &mut trace,
    )
    .await
    .unwrap()
    .expect("expected retrieved state for altar entry");
    assert_eq!(state.candidate_slate.len(), 1);
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &req,
            &state,
            &book_scope_by_name,
            &query_signals,
            2000,
            &trace,
        ),
        super::LocalSufficiencyDecision::InvokeAgent
    );

    // End-to-end verification: Agent LLM IS invoked (not skipped as `local_evidence_sufficient`).
    let u1 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let u1_c = u1.clone();
    let mock_llm = ScriptedAgentLlmClient::new(move |step, _| {
        assert_eq!(step, 1);
        ok_resp(
            serde_json::json!({
                "action": "finish",
                "rejected_false_positives": [],
                "selected_world_facts": [u1_c],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [u1_c],
                "lookup_queries": [],
                "synthesized_craft_and_rules": null
            }),
            150,
            40,
        )
    });
    let result = service
        .plan_world_context(&req, Some(&mock_llm))
        .await
        .expect("unresolved target in source comment must invoke agent");
    assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 1);
    assert!(!result.trace.agent_skipped_sufficient);
    assert_ne!(
        result.trace.agent_skip_reason.as_deref(),
        Some("local_evidence_sufficient")
    );

    // Positive control: genuine self-heading `【星轨罗盘】使用档案` referencing `【星轨罗盘】`
    // still fast-paths as `Sufficient("local_evidence_sufficient")`.
    let self_req = PlannedWorldContextRequest {
        user_input: "请查看星轨罗盘的校准状态。".to_string(),
        ..req
    };
    let self_signals = build_query_signals(&self_req);
    let mut self_trace = WorldCompilerTurnTrace::default();
    let self_state = retrieve_and_score_candidates(
        &service,
        &self_req,
        &book_names,
        &book_scope_by_name,
        &self_signals,
        2000,
        &mut self_trace,
    )
    .await
    .unwrap()
    .expect("expected retrieved state for self-ref compass entry");
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &self_req,
            &self_state,
            &book_scope_by_name,
            &self_signals,
            2000,
            &self_trace,
        ),
        super::LocalSufficiencyDecision::Sufficient("local_evidence_sufficient")
    );

    // Codex vNext.9 Round 2 P2-02: Same-entry multi-unit sibling (same book + same uid,
    // distinct `unit_id`) whose title mentions `祭坛使用说明（参见【白塔守夜人】）` must ALSO
    // use `is_self_heading_match` and MUST NOT falsely mark the unrecalled `白塔守夜人`
    // target as covered.
    let mut multi_unit_state = state;
    let mut sibling_cand = multi_unit_state.candidate_slate[0].clone();
    sibling_cand.unit.unit_id = format!("{book}#1#u01:details");
    sibling_cand.unit.title = "祭坛使用说明（参见【白塔守夜人】）".to_string();
    sibling_cand.unit.compact_text = "补充铭文：触发后立即召唤【白塔守夜人】审查。".to_string();
    multi_unit_state
        .candidates_by_id
        .insert(sibling_cand.unit.unit_id.clone(), sibling_cand.clone());
    multi_unit_state.candidate_slate.push(sibling_cand);
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "我走近祭坛查看刻痕。".to_string(),
                token_budget: 2000,
                use_llm_reconstructor: true,
                adaptive_retrieval_agent_enabled: true,
                agent_max_steps: 3,
                ..Default::default()
            },
            &multi_unit_state,
            &book_scope_by_name,
            &query_signals,
            2000,
            &trace,
        ),
        super::LocalSufficiencyDecision::InvokeAgent,
        "same-entry sibling unit title mentioning unrecalled target must not falsely cover it"
    );
}

/// Codex vNext.9 Round 2 P1-01 + P2-01 regression test:
/// 1. Finish responses carrying `lookup_queries` share the EXACT same end-to-end `agent_deadline`
///    so a slow 1-hop router lookup aborts at the 2s deadline instead of hanging 4s+, sets
///    `agent_budget_capped = true` / `agent_skip_reason = Some("agent_timeout")`, accounts
///    for lookup time in `llm_stage_ms`, and preserves validated Finish selections.
/// 2. Multi-step pre-send token admission enforces the previous step's provider-reported
///    `prompt_tokens` as the immutable prefix floor: with a 3,000-token budget and Step 1
///    reporting `1600 + 100` tokens (remaining = 1,300), Step 2 is blocked BEFORE sending even
///    when fast estimation of the full prompt is lower than 1,300.
#[tokio::test]
async fn finish_lookup_queries_obeys_deadline_and_step2_respects_reported_prefix_floor() {
    let book = "终审边界书";
    let e1 = make_entry(
        book,
        1,
        "白塔契约碑",
        &["契约碑"],
        "白塔契约碑矗立于北麓广场，刻有铭文 VERIFIED-FINISH-UNIT-01，触碰后可查阅【白塔守夜人】档案。",
        false,
        false,
    );
    let e2 = make_entry(
        book,
        2,
        "白塔守夜人",
        &["白塔守夜人"],
        "白塔守夜人负责夜间巡视，代号 WATCHER-LATE-02。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo.put_book(book, 1, vec![e1, e2]).await;
    let base_compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let base_service = WorldCompilerService::new(info_repo.clone(), base_compiler_repo.clone());
    base_service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    // Explicitly clear compiled edges so this test exercises Finish lookup_queries deadline & Step 2 prefix floor.
    base_compiler_repo
        .replace_book_semantic_graph(book, None, Vec::new(), Vec::new())
        .await
        .unwrap();
    let u1 = base_compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();

    // Part 1 (P1-01): Slow `search_units_fts` during Finish `lookup_queries` must abort at
    // the shared 2,000ms deadline while keeping the validated Finish unit `u1`.
    let search_delay_armed = Arc::new(AtomicBool::new(false));
    let slow_compiler_repo = Arc::new(SlowToolWorldCompilerRepo {
        inner: base_compiler_repo.clone(),
        search_delay: Duration::from_millis(4_000),
        search_delay_armed: Arc::clone(&search_delay_armed),
        read_siblings_delay: Duration::ZERO,
        read_siblings_delay_armed: Arc::new(AtomicBool::new(false)),
        fail_entry_lookup: Arc::new(AtomicBool::new(false)),
    });
    let slow_service = WorldCompilerService::new(info_repo.clone(), slow_compiler_repo);
    let u1_finish = u1.clone();
    let arm_on_finish = Arc::clone(&search_delay_armed);
    let finish_lookup_llm = ScriptedAgentLlmClient::new(move |step, _| {
        assert_eq!(step, 1);
        // Arm the 4,000ms search delay ONLY after Step 1's initial retrieval has finished,
        // so it strictly exercises Finish `lookup_queries` under the shared `agent_deadline`.
        arm_on_finish.store(true, Ordering::SeqCst);
        ok_resp(
            serde_json::json!({
                "action": "finish",
                "rejected_false_positives": [],
                "selected_world_facts": [u1_finish],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [u1_finish],
                "lookup_queries": ["白塔守夜人"],
                "synthesized_craft_and_rules": null
            }),
            180,
            50,
        )
    });
    let start = std::time::Instant::now();
    let res_timeout = slow_service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "我伸手抚摸契约碑的铭文。".to_string(),
                token_budget: 2_000,
                use_llm_reconstructor: true,
                adaptive_retrieval_agent_enabled: true,
                agent_max_steps: 3,
                agent_timeout_ms: 2_000,
                ..Default::default()
            },
            Some(&finish_lookup_llm),
        )
        .await
        .expect("finish lookup_queries timeout must degrade cleanly");
    let elapsed_ms = start.elapsed().as_millis();
    assert!(
        elapsed_ms < 3_200,
        "finish lookup_queries must abort near 2,000ms deadline, took {elapsed_ms}ms"
    );
    assert!(res_timeout.trace.agent_budget_capped);
    assert_eq!(
        res_timeout.trace.agent_skip_reason.as_deref(),
        Some("agent_timeout")
    );
    assert!(
        res_timeout
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("router_1hop_lookup_timeout")),
        "expected router_1hop_lookup_timeout diagnostic: {:?}",
        res_timeout.trace.diagnostics
    );
    assert!(
        res_timeout.trace.llm_stage_ms >= 1_800,
        "llm_stage_ms must include timed-out finish lookup_queries latency, got {}ms",
        res_timeout.trace.llm_stage_ms
    );
    assert!(
        res_timeout.brief.text.contains("VERIFIED-FINISH-UNIT-01"),
        "validated finish selection must be preserved on lookup_queries timeout"
    );

    // Part 2 (P2-01): Monotonic observed-prefix floor blocks Step 2 when Step 1 reported
    // `1600 + 100 = 1700` on a `3000` budget (remaining = 1300 < 1600 + delta + 256), even
    // though fast estimation of the full Step 2 prompt is well below 1300.
    let u1_read = u1.clone();
    let prefix_floor_llm = ScriptedAgentLlmClient::new(move |step, _| {
        assert_eq!(
            step, 1,
            "Step 2 must be blocked before sending by observed 1600-token prefix floor"
        );
        ok_resp(
            serde_json::json!({
                "action": "tool_call",
                "read_unit_context": [u1_read],
                "search_units": []
            }),
            1_600,
            100,
        )
    });
    let res_prefix = base_service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "我伸手抚摸契约碑的铭文。".to_string(),
                token_budget: 2_000,
                use_llm_reconstructor: true,
                adaptive_retrieval_agent_enabled: true,
                agent_max_steps: 3,
                agent_max_total_tokens: 3_000,
                ..Default::default()
            },
            Some(&prefix_floor_llm),
        )
        .await
        .expect("prefix floor cap must fall back locally without error");
    assert_eq!(prefix_floor_llm.call_count.load(Ordering::SeqCst), 1);
    assert!(res_prefix.trace.agent_budget_capped);
    assert_eq!(
        res_prefix.trace.agent_skip_reason.as_deref(),
        Some("agent_token_budget_exhausted")
    );
    assert!(res_prefix.brief.text.contains("VERIFIED-FINISH-UNIT-01"));
}

#[tokio::test]
async fn format_agnostic_cross_reference_wakes_agent_without_brackets() {
    // Verify broadened delimiter extraction and status-bar / noise rejection directly.
    let extracted = super::extract_bracketed_cross_references(
        "唤醒【月蚀仪式】、唤醒《星辰秘典》、唤醒「赤月血脉」、唤醒『守夜人誓约』、唤醒[血脉觉醒检定]、参见[规则]:凛冬圣印反制，忽略【雾港观测记录｜气压稳定｜灯塔正常】与[HP=100|MP=50]与[a]。",
    );
    for expected in [
        "月蚀仪式",
        "星辰秘典",
        "赤月血脉",
        "守夜人誓约",
        "血脉觉醒检定",
        "凛冬圣印反制",
    ] {
        assert!(
            extracted.iter().any(|item| item == expected),
            "expected `{expected}` in extracted cross-refs: {extracted:?}"
        );
    }
    assert!(
        !extracted
            .iter()
            .any(|item| item.contains('｜') || item.contains('|') || item.contains('=')),
        "status-bar templates must be rejected: {extracted:?}"
    );

    let book = "无括号多跳闭环书";
    let hop1_variants = [
        "唤醒【月蚀仪式】",
        "唤醒月蚀仪式",
        "唤醒《月蚀仪式》",
        "唤醒「月蚀仪式」",
        "唤醒[月蚀仪式]",
    ];

    for (variant_idx, hop1_ref_phrase) in hop1_variants.iter().enumerate() {
        let mut hop1 = make_entry(
            book,
            1,
            "滴血银匕",
            &["银匕首"],
            &format!(
                "滴血银匕是仪祭短刃，每当血槽沾染鲜血时短刃会发出低沉嗡鸣并立刻{hop1_ref_phrase}（HOP1_SILVER_DAGGER）。"
            ),
            false,
            false,
        );
        hop1.prevent_recursion = true;

        let mut hop2 = make_entry(
            book,
            2,
            "月蚀仪式",
            &["月蚀仪式"],
            "月蚀仪式是银月教团失传的禁忌共鸣术式，唤醒后会令持有者体内的赤月血脉苏醒（HOP2_ECLIPSE_RITUAL）。",
            false,
            false,
        );
        hop2.prevent_recursion = true;
        hop2.exclude_recursion = true;

        let mut hop3 = make_entry(
            book,
            3,
            "赤月血脉",
            &["赤月血脉"],
            "赤月血脉苏醒后双瞳转为猩红，紧接着会引动血脉觉醒检定（HOP3_CRIMSON_BLOODLINE）。",
            false,
            false,
        );
        hop3.prevent_recursion = true;
        hop3.exclude_recursion = true;

        let mut hop4 = make_entry(
            book,
            4,
            "血脉觉醒检定",
            &["血脉觉醒检定"],
            "血脉觉醒检定公式：2d6 + 意志 >= 9（HOP4_AWAKENING_CHECK），失败陷入红月狂化。",
            false,
            false,
        );
        hop4.prevent_recursion = true;
        hop4.exclude_recursion = true;

        let tavern = make_entry(
            book,
            5,
            "旧港口酒馆",
            &["旧港口酒馆", "热麦酒"],
            "【旧港口酒馆】坐落在雾港石阶尽头的老牌木屋酒馆，老板娘玛尔塔的招牌是加了肉桂与丁香的热麦酒，每杯售价 3 枚铜币（SIMPLE_TAVERN_FACT）。",
            false,
            false,
        );

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo
            .put_book(book, 1, vec![hop1, hop2, hop3, hop4, tavern])
            .await;
        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
        let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
        service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    force_recompile: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        // Explicitly test format-agnostic cross-reference fallback when compiled edges are absent.
        compiler_repo
            .replace_book_semantic_graph(book, None, Vec::new(), Vec::new())
            .await
            .unwrap();

        let req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            user_input: "我划破指尖，把一滴血滴在银匕首的凹槽上。".to_string(),
            token_budget: 4000,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 4,
            ..Default::default()
        };
        let book_names = ordered_unique_book_names(&req.scoped_books);
        let book_scope_by_name = build_book_scope_by_name(&req.scoped_books);
        let query_signals = build_query_signals(&req);
        let mut trace = WorldCompilerTurnTrace::default();
        let state = retrieve_and_score_candidates(
            &service,
            &req,
            &book_names,
            &book_scope_by_name,
            &query_signals,
            4000,
            &mut trace,
        )
        .await
        .unwrap()
        .expect("expected retrieved state for hop1");
        assert_eq!(
            super::evaluate_local_sufficiency_gate(
                &req,
                &state,
                &book_scope_by_name,
                &query_signals,
                4000,
                &trace,
            ),
            super::LocalSufficiencyDecision::InvokeAgent,
            "variant #{variant_idx} (`{hop1_ref_phrase}`) must wake Agent instead of returning Sufficient"
        );

        // End-to-end 4-hop recovery with completely bracketless `唤醒月蚀仪式`.
        if *hop1_ref_phrase == "唤醒月蚀仪式" {
            let u1 = compiler_repo
                .list_compiled_units_for_entries(&[(book.to_string(), 1)])
                .await
                .unwrap()[0]
                .unit_id
                .clone();
            let u2 = compiler_repo
                .list_compiled_units_for_entries(&[(book.to_string(), 2)])
                .await
                .unwrap()[0]
                .unit_id
                .clone();
            let u3 = compiler_repo
                .list_compiled_units_for_entries(&[(book.to_string(), 3)])
                .await
                .unwrap()[0]
                .unit_id
                .clone();
            let u4 = compiler_repo
                .list_compiled_units_for_entries(&[(book.to_string(), 4)])
                .await
                .unwrap()[0]
                .unit_id
                .clone();
            let (u1_c, u2_c, u3_c, u4_c) = (u1.clone(), u2.clone(), u3.clone(), u4.clone());
            let mock_llm = ScriptedAgentLlmClient::new(move |step, _| match step {
                1 => ok_resp(
                    serde_json::json!({
                        "action": "tool_call",
                        "read_unit_context": [u1_c],
                        "search_units": ["月蚀仪式"]
                    }),
                    140,
                    30,
                ),
                2 => ok_resp(
                    serde_json::json!({
                        "action": "tool_call",
                        "read_unit_context": [u2_c],
                        "search_units": ["赤月血脉"]
                    }),
                    220,
                    32,
                ),
                3 => ok_resp(
                    serde_json::json!({
                        "action": "tool_call",
                        "read_unit_context": [u3_c],
                        "search_units": ["血脉觉醒检定"]
                    }),
                    290,
                    34,
                ),
                4 => ok_resp(
                    serde_json::json!({
                        "action": "finish",
                        "rejected_false_positives": [],
                        "selected_world_facts": [u1_c, u2_c, u3_c],
                        "selected_characters": [],
                        "selected_skills": [u4_c],
                        "selected_references": [],
                        "need_verbatim_spans": [u1_c, u2_c, u3_c, u4_c],
                        "lookup_queries": [],
                        "synthesized_craft_and_rules": null
                    }),
                    360,
                    70,
                ),
                other => panic!("unexpected step {other}"),
            });
            let result = service
                .plan_world_context(&req, Some(&mock_llm))
                .await
                .expect("bracketless 4-hop chain must recover all 4 hops");
            assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 4);
            assert!(!result.trace.agent_skipped_sufficient);
            for marker in [
                "HOP1_SILVER_DAGGER",
                "HOP2_ECLIPSE_RITUAL",
                "HOP3_CRIMSON_BLOODLINE",
                "2d6 + 意志 >= 9",
            ] {
                assert!(
                    result.brief.text.contains(marker),
                    "bracketless 4-hop brief missing `{marker}`:\n{}",
                    result.brief.text
                );
            }

            // Positive control 1: `旧港口酒馆` in the same book MUST still return Sufficient (0 LLM calls).
            let tavern_req = PlannedWorldContextRequest {
                user_input: "我推开旧港口酒馆的木门，坐到吧台前点了一杯热麦酒。".to_string(),
                ..req.clone()
            };
            let never_llm = ScriptedAgentLlmClient::new(|step, _| {
                panic!("positive control 旧港口酒馆 must skip LLM (got step {step})")
            });
            let tavern_res = service
                .plan_world_context(&tavern_req, Some(&never_llm))
                .await
                .expect("旧港口酒馆 positive control succeeds with 0 LLM calls");
            assert_eq!(never_llm.call_count.load(Ordering::SeqCst), 0);
            assert!(tavern_res.trace.agent_skipped_sufficient);
            assert_eq!(
                tavern_res.trace.agent_skip_reason.as_deref(),
                Some("local_evidence_sufficient")
            );
            assert!(tavern_res.brief.text.contains("SIMPLE_TAVERN_FACT"));
        }
    }

    // Positive control 2: `雾港观测记录 + 白雾警铃` (inline 「琥珀信号灯」/「第三内港泊位」 quotes
    // without matching unloaded entries) MUST still return Sufficient with 0 LLM calls.
    let s4_book = "雾港观测正控书";
    let contract = make_entry(
        s4_book,
        1,
        "雾港观测记录",
        &[],
        "每次回复结尾必须另起一行严格附带固定标签：【雾港观测记录｜气压稳定｜灯塔正常】。本条为每回合强制输出契约，任何情况下都不可省略或改写。",
        true,
        false,
    );
    let playbook = make_entry(
        s4_book,
        2,
        "防波堤白雾警铃应急手册",
        &["白雾警铃", "防波堤"],
        "【防波堤白雾警铃应急手册】（FOGPORT_ALARM_PLAYBOOK）\n一旦防波堤拉响三声短促的「白雾警铃」，港务值守员必须立刻按顺序执行以下三条铁律：\n1. 第一时间点燃塔顶「琥珀信号灯」警示外海船只；\n2. 引导全部小型渔船撤入「第三内港泊位」避险；\n3. 严禁在警铃解除前独自下海打捞，违者记「港务违纪扣分 5 点」。",
        false,
        false,
    );
    let decoy = make_entry(
        s4_book,
        3,
        "北坞修船排期",
        &["干船坞"],
        "北岸干船坞每月逢初五清淤检修，仅接待龙骨受损超过三尺的远洋帆船。",
        false,
        false,
    );
    let s4_info_repo = Arc::new(StubWorldInfoRepo::default());
    s4_info_repo
        .put_book(s4_book, 1, vec![contract, playbook, decoy])
        .await;
    let s4_compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let s4_service = WorldCompilerService::new(s4_info_repo, s4_compiler_repo);
    s4_service
        .compile_books(
            &[s4_book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let s4_req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, s4_book.to_string())],
        user_input: "防波堤那边突然响起了三声短促的白雾警铃，作为值守员我现在应该怎么处置？"
            .to_string(),
        token_budget: 2500,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };
    let s4_never_llm = ScriptedAgentLlmClient::new(|step, _| {
        panic!("positive control 雾港观测记录 + 白雾警铃 must skip LLM (got step {step})")
    });
    let s4_res = s4_service
        .plan_world_context(&s4_req, Some(&s4_never_llm))
        .await
        .expect("雾港观测记录 + 白雾警铃 positive control succeeds with 0 LLM calls");
    assert_eq!(s4_never_llm.call_count.load(Ordering::SeqCst), 0);
    assert!(s4_res.trace.agent_skipped_sufficient);
    assert_eq!(
        s4_res.trace.agent_skip_reason.as_deref(),
        Some("local_evidence_sufficient")
    );
    assert!(s4_res.brief.text.contains("FOGPORT_ALARM_PLAYBOOK"));
}

#[tokio::test]
async fn compiled_triple_outgoing_edge_wakes_agent_for_unloaded_target() {
    let book = "三元组出边闭环书";
    // Entry 1 body uses a pure paraphrase ("古塔深处的冰封力场") with ZERO lexical/bracket match
    // to Entry 2 ("永冬结界"); only the compiled IR outgoing triple links `(寒霜护符 -> 永冬结界)`.
    let e1 = make_entry(
        book,
        1,
        "寒霜护符",
        &["寒霜护符"],
        "寒霜护符是北境遗留的古银挂坠，佩戴时可与古塔深处的冰封力场产生共鸣（TRIPLE_AMULET_01）。",
        false,
        false,
    );
    let e2 = make_entry(
        book,
        2,
        "永冬结界",
        &["永冬结界"],
        "永冬结界是霜塔核心禁制，触发后会在三回合内封锁一切火焰术式（TRIPLE_BARRIER_02）。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo.put_book(book, 1, vec![e1.clone(), e2]).await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let existing_u1 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap();
    let existing_e1 = compiler_repo
        .list_compiled_entries_for_keys(&[(book.to_string(), 1)])
        .await
        .unwrap()
        .pop()
        .unwrap();
    let u1_id = existing_u1[0].unit_id.clone();

    compiler_repo
        .upsert_compiled_entry_bundle(CompiledEntryBundle {
            entry: existing_e1,
            units: existing_u1,
            triples: vec![CompiledTriple {
                book_name: book.to_string(),
                uid: 1,
                subject: "寒霜护符".to_string(),
                predicate: "resonates_with".to_string(),
                object: "永冬结界".to_string(),
                view_kind: TripleViewKind::World,
                unit_id: u1_id.clone(),
                weight: 0.9,
            }],
        })
        .await
        .unwrap();

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "我把寒霜护符贴近胸口感受它的温度。".to_string(),
        token_budget: 2500,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };
    let book_names = ordered_unique_book_names(&req.scoped_books);
    let book_scope_by_name = build_book_scope_by_name(&req.scoped_books);
    let query_signals = build_query_signals(&req);
    let mut trace = WorldCompilerTurnTrace::default();
    let mut state = retrieve_and_score_candidates(
        &service,
        &req,
        &book_names,
        &book_scope_by_name,
        &query_signals,
        2500,
        &mut trace,
    )
    .await
    .unwrap()
    .expect("expected retrieved state for amulet entry");

    // Verify `retrieve_and_score_candidates` populated outgoing triple target from `local_ppr_triples`.
    let recorded_targets = state
        .outgoing_triple_targets_by_entry
        .get(&(book.to_string(), 1))
        .expect("expected outgoing triple targets for entry 1");
    assert!(
        recorded_targets.iter().any(|t| t == "永冬结界"),
        "expected `永冬结界` in outgoing_triple_targets_by_entry: {recorded_targets:?}"
    );

    // Keep ONLY entry 1 in `candidate_slate` so entry 2 (`永冬结界`) is strictly unloaded
    // (mirroring coarse/capped retrieval where the target has not yet been loaded).
    state.candidate_slate.retain(|c| c.unit.uid == 1);
    assert_eq!(state.candidate_slate.len(), 1);
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &req,
            &state,
            &book_scope_by_name,
            &query_signals,
            2500,
            &trace,
        ),
        super::LocalSufficiencyDecision::InvokeAgent,
        "outgoing CompiledTriple pointing to eligible unloaded target must wake Agent"
    );

    // Negative control A: if the target entry is ineligible, outgoing triple must NOT wake Agent.
    let mut ineligible_state = state;
    ineligible_state
        .ineligible_entries
        .insert((book.to_string(), 2));
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &req,
            &ineligible_state,
            &book_scope_by_name,
            &query_signals,
            2500,
            &trace,
        ),
        super::LocalSufficiencyDecision::Sufficient("local_evidence_sufficient"),
        "outgoing triple pointing only to an ineligible entry must not falsely wake Agent"
    );

    // Negative control B: with entry 2 eligible again but outgoing triple removed, pure paraphrase
    // body returns Sufficient (proving the outgoing triple edge is what triggered InvokeAgent).
    ineligible_state
        .ineligible_entries
        .remove(&(book.to_string(), 2));
    ineligible_state.outgoing_triple_targets_by_entry.clear();
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &req,
            &ineligible_state,
            &book_scope_by_name,
            &query_signals,
            2500,
            &trace,
        ),
        super::LocalSufficiencyDecision::Sufficient("local_evidence_sufficient")
    );
}

#[tokio::test]
async fn short_atmospheric_reactions_do_not_trigger_zero_hit_rescue() {
    let book = "零命中意图门控书";
    let target = make_entry(
        book,
        1,
        "黑蚀泉眼与祈愿反噬",
        &["黑蚀泉眼", "祈愿反噬"],
        "【黑蚀泉眼｜祈愿反噬规则】凡向黑蚀泉眼投落乌锈古钱祈求私欲者，须进行心智抗蚀检定 2d6 + 冷静 >= 10（ZERO_HIT_INTENT_GATE_RULE）。",
        false,
        false,
    );
    let decoy = make_entry(
        book,
        2,
        "雾港钟表行价目",
        &["钟表行"],
        "雾港钟表行承接发条怀表洗油、游丝校正与铜壳抛光业务，常规保养收费四枚银币。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo.put_book(book, 1, vec![target, decoy]).await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo);
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let base_req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        token_budget: 2500,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };
    let book_names = ordered_unique_book_names(&base_req.scoped_books);
    let book_scope_by_name = build_book_scope_by_name(&base_req.scoped_books);

    // 1. All 6 short phatic/atmospheric reactions MUST return `SkipNoCandidates` and make 0 LLM calls.
    for short_input in [
        "嗯",
        "继续",
        "我点头",
        "我点点头",
        "我笑了笑。",
        "我看着窗外的云。",
    ] {
        let req = PlannedWorldContextRequest {
            user_input: short_input.to_string(),
            ..base_req.clone()
        };
        let signals = build_query_signals(&req);
        let mut trace = WorldCompilerTurnTrace::default();
        let state = retrieve_and_score_candidates(
            &service,
            &req,
            &book_names,
            &book_scope_by_name,
            &signals,
            2500,
            &mut trace,
        )
        .await
        .unwrap()
        .expect("expected retrieved zero-hit state");
        assert_eq!(
            super::evaluate_local_sufficiency_gate(
                &req,
                &state,
                &book_scope_by_name,
                &signals,
                2500,
                &trace,
            ),
            super::LocalSufficiencyDecision::SkipNoCandidates,
            "short/atmospheric turn `{short_input}` must not trigger ZeroHitRescue"
        );

        let never_llm = ScriptedAgentLlmClient::new(move |step, _| {
            panic!("short input `{short_input}` must make 0 Agent LLM calls (got step {step})")
        });
        let res = service
            .plan_world_context(&req, Some(&never_llm))
            .await
            .expect("short zero-hit turn completes cleanly without LLM");
        assert_eq!(never_llm.call_count.load(Ordering::SeqCst), 0);
        assert!(!res.trace.agent_zero_hit_rescue);
        assert_eq!(res.trace.agent_steps_used, 0);
    }

    // 2. Real lore/mechanics inquiry turns MUST still trigger `ZeroHitRescue`.
    for rescue_input in [
        "我想在雨夜把那枚发黑的铜币放进喷泉池底许愿，会触发什么后果？",
        "许愿泉的代价是什么？",
    ] {
        let req = PlannedWorldContextRequest {
            user_input: rescue_input.to_string(),
            ..base_req.clone()
        };
        let signals = build_query_signals(&req);
        let mut trace = WorldCompilerTurnTrace::default();
        let state = retrieve_and_score_candidates(
            &service,
            &req,
            &book_names,
            &book_scope_by_name,
            &signals,
            2500,
            &mut trace,
        )
        .await
        .unwrap()
        .expect("expected retrieved zero-hit state");
        assert_eq!(
            super::evaluate_local_sufficiency_gate(
                &req,
                &state,
                &book_scope_by_name,
                &signals,
                2500,
                &trace,
            ),
            super::LocalSufficiencyDecision::ZeroHitRescue,
            "substantive/inquiry turn `{rescue_input}` must trigger ZeroHitRescue"
        );
    }

    // 3. Short input with near-miss raw vector signal (>= 0.30) DOES trigger `ZeroHitRescue`.
    let vec_req = PlannedWorldContextRequest {
        user_input: "我看着窗外的云。".to_string(),
        ..base_req.clone()
    };
    let vec_signals = build_query_signals(&vec_req);
    let mut vec_trace = WorldCompilerTurnTrace::default();
    let mut vec_state = retrieve_and_score_candidates(
        &service,
        &vec_req,
        &book_names,
        &book_scope_by_name,
        &vec_signals,
        2500,
        &mut vec_trace,
    )
    .await
    .unwrap()
    .expect("expected retrieved zero-hit state");
    vec_state.max_raw_vector_score = 0.31;
    vec_state.max_active_turn_raw_vector_score = 0.31;
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &vec_req,
            &vec_state,
            &book_scope_by_name,
            &vec_signals,
            2500,
            &vec_trace,
        ),
        super::LocalSufficiencyDecision::ZeroHitRescue,
        "raw vector cosine >= 0.30 should unlock ZeroHitRescue"
    );
}

#[tokio::test]
async fn loaded_heading_prefix_or_substring_does_not_mask_distinct_unloaded_dependency() {
    let book = "标题前缀边界书";
    let record_entry = make_entry(
        book,
        1,
        "月蚀仪式记录",
        &["月蚀仪式记录"],
        "若要启动秘术，必须先唤醒月蚀仪式。",
        false,
        false,
    );
    let ritual_entry = make_entry(
        book,
        2,
        "月蚀仪式",
        &["月蚀仪式"],
        "月蚀仪式将唤醒赤月血脉，仪式失败者须承受血蚀反噬。",
        false,
        false,
    );
    let compass_guide = make_entry(
        book,
        3,
        "星轨罗盘：基础指南",
        &["星轨罗盘"],
        "【星轨罗盘】用于校准极夜航向，启动前须校零。",
        false,
        false,
    );
    let compass_cal = make_entry(
        book,
        4,
        "星轨罗盘（校准版）",
        &["校准版罗盘"],
        "【星轨罗盘】校准版附带磁偏角补偿刻度。",
        false,
        false,
    );
    let dagger_entry = make_entry(
        book,
        5,
        "银匕首",
        &["银匕首"],
        "银匕首刻满晦暗符文，滴血后将触发月蚀仪式。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo
        .put_book(
            book,
            1,
            vec![
                record_entry,
                ritual_entry,
                compass_guide,
                compass_cal,
                dagger_entry,
            ],
        )
        .await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    // Explicitly test unloaded-dependency heading boundary detection when compiled edges are absent.
    compiler_repo
        .replace_book_semantic_graph(book, None, Vec::new(), Vec::new())
        .await
        .unwrap();

    let base_req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        token_budget: 2500,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };
    let book_names = ordered_unique_book_names(&base_req.scoped_books);
    let book_scope_by_name = build_book_scope_by_name(&base_req.scoped_books);

    // 1. Codex P2-2 counter-example: loaded `月蚀仪式记录` referencing unloaded `月蚀仪式`
    //    must NOT self-cover `月蚀仪式` -> must return `InvokeAgent`.
    let req_record = PlannedWorldContextRequest {
        user_input: "我翻开这本泛黄的月蚀仪式记录。".to_string(),
        ..base_req.clone()
    };
    let sig_record = build_query_signals(&req_record);
    let mut trace_record = WorldCompilerTurnTrace::default();
    let mut state_record = retrieve_and_score_candidates(
        &service,
        &req_record,
        &book_names,
        &book_scope_by_name,
        &sig_record,
        2500,
        &mut trace_record,
    )
    .await
    .unwrap()
    .expect("expected retrieved state for 月蚀仪式记录");
    state_record.candidate_slate.retain(|c| c.unit.uid == 1);
    assert_eq!(state_record.candidate_slate.len(), 1);
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &req_record,
            &state_record,
            &book_scope_by_name,
            &sig_record,
            2500,
            &trace_record,
        ),
        super::LocalSufficiencyDecision::InvokeAgent,
        "loaded `月蚀仪式记录` must not mask distinct unloaded dependency `月蚀仪式`"
    );

    // 2. Non-same-entry superstring trap: loaded `银匕首` + loaded `月蚀仪式记录` must NOT
    //    mask distinct unloaded dependency `月蚀仪式` via substring `contains`.
    let req_both = PlannedWorldContextRequest {
        user_input: "我同时拿起银匕首和月蚀仪式记录。".to_string(),
        ..base_req.clone()
    };
    let sig_both = build_query_signals(&req_both);
    let mut trace_both = WorldCompilerTurnTrace::default();
    let mut state_both = retrieve_and_score_candidates(
        &service,
        &req_both,
        &book_names,
        &book_scope_by_name,
        &sig_both,
        2500,
        &mut trace_both,
    )
    .await
    .unwrap()
    .expect("expected retrieved state for 银匕首 + 月蚀仪式记录");
    state_both
        .candidate_slate
        .retain(|c| c.unit.uid == 1 || c.unit.uid == 5);
    assert_eq!(state_both.candidate_slate.len(), 2);
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &req_both,
            &state_both,
            &book_scope_by_name,
            &sig_both,
            2500,
            &trace_both,
        ),
        super::LocalSufficiencyDecision::InvokeAgent,
        "another loaded entry `月蚀仪式记录` must not cover unloaded `月蚀仪式` via substring contains"
    );

    // 3. Positive controls: genuine delimiter-bounded self-headings `星轨罗盘：基础指南`
    //    and `星轨罗盘（校准版）` still return `Sufficient`.
    assert!(!super::is_self_heading_match("月蚀仪式记录", "月蚀仪式"));
    assert!(super::is_self_heading_match(
        "星轨罗盘：基础指南",
        "星轨罗盘"
    ));
    assert!(super::is_self_heading_match(
        "星轨罗盘（校准版）",
        "星轨罗盘"
    ));

    let req_compass = PlannedWorldContextRequest {
        user_input: "我拿出星轨罗盘准备校准航向。".to_string(),
        ..base_req
    };
    let sig_compass = build_query_signals(&req_compass);
    let mut trace_compass = WorldCompilerTurnTrace::default();
    let mut state_compass = retrieve_and_score_candidates(
        &service,
        &req_compass,
        &book_names,
        &book_scope_by_name,
        &sig_compass,
        2500,
        &mut trace_compass,
    )
    .await
    .unwrap()
    .expect("expected retrieved state for 星轨罗盘：基础指南");
    state_compass.candidate_slate.retain(|c| c.unit.uid == 3);
    assert_eq!(state_compass.candidate_slate.len(), 1);
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &req_compass,
            &state_compass,
            &book_scope_by_name,
            &sig_compass,
            2500,
            &trace_compass,
        ),
        super::LocalSufficiencyDecision::Sufficient("local_evidence_sufficient"),
        "genuine delimiter-bounded self-heading `星轨罗盘：基础指南` must stay Sufficient"
    );
}

#[tokio::test]
async fn zero_hit_length_thresholds_use_post_dismissal_active_text() {
    let book = "否定过滤长度门控书";
    let target = make_entry(
        book,
        1,
        "黑蚀泉眼与祈愿反噬",
        &["黑蚀泉眼", "祈愿反噬"],
        "【黑蚀泉眼｜祈愿反噬规则】凡向黑蚀泉眼投落乌锈古钱祈求私欲者，须进行心智抗蚀检定 2d6 + 冷静 >= 10。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo.put_book(book, 1, vec![target]).await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo);
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let base_req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        token_budget: 2500,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };
    let book_names = ordered_unique_book_names(&base_req.scoped_books);
    let book_scope_by_name = build_book_scope_by_name(&base_req.scoped_books);

    // 1. Dismissed inquiry/rule prefix + atmospheric reaction MUST return `SkipNoCandidates`
    //    and make 0 LLM calls (dismissed cues must not leak into the length-free Knowledge-Gap Gate).
    for dismissed_short_input in [
        "刚才那些规则和秘密先不管，别再提那些旧设定了，我点头",
        "刚才那些规则和代价先不管，别再提那些旧设定了，我轻轻点了点头然后安静地坐在椅子上。",
    ] {
        let req = PlannedWorldContextRequest {
            user_input: dismissed_short_input.to_string(),
            ..base_req.clone()
        };
        let signals = build_query_signals(&req);
        assert!(
            !signals.dismissed_clause_lower.is_empty(),
            "fixture `{dismissed_short_input}` must parse dismissed clauses"
        );
        let mut trace = WorldCompilerTurnTrace::default();
        let state = retrieve_and_score_candidates(
            &service,
            &req,
            &book_names,
            &book_scope_by_name,
            &signals,
            2500,
            &mut trace,
        )
        .await
        .unwrap()
        .expect("expected retrieved zero-hit state");
        assert_eq!(
            super::evaluate_local_sufficiency_gate(
                &req,
                &state,
                &book_scope_by_name,
                &signals,
                2500,
                &trace,
            ),
            super::LocalSufficiencyDecision::SkipNoCandidates,
            "dismissed prefix must not leak inquiry cues for `{dismissed_short_input}`"
        );

        let never_llm = ScriptedAgentLlmClient::new(move |step, _| {
            panic!(
                "post-dismissal atmospheric input `{dismissed_short_input}` must make 0 LLM calls (got step {step})"
            )
        });
        let res = service
            .plan_world_context(&req, Some(&never_llm))
            .await
            .expect("post-dismissal atmospheric turn completes cleanly without LLM");
        assert_eq!(never_llm.call_count.load(Ordering::SeqCst), 0);
        assert!(!res.trace.agent_zero_hit_rescue);
        assert_eq!(res.trace.agent_steps_used, 0);
    }

    // 2. Positive control: dismissed prefix followed by a real knowledge-gap question (even a
    //    4-char gameplay check like `"能反击吗？"`) STILL triggers `ZeroHitRescue`.
    for dismissed_inquiry_input in [
        "刚才那些废话先不管，能反击吗？",
        "别再提那些旧设定了，许愿泉的代价是什么？",
    ] {
        let req = PlannedWorldContextRequest {
            user_input: dismissed_inquiry_input.to_string(),
            ..base_req.clone()
        };
        let signals = build_query_signals(&req);
        let mut trace = WorldCompilerTurnTrace::default();
        let state = retrieve_and_score_candidates(
            &service,
            &req,
            &book_names,
            &book_scope_by_name,
            &signals,
            2500,
            &mut trace,
        )
        .await
        .unwrap()
        .expect("expected retrieved zero-hit state");
        assert_eq!(
            super::evaluate_local_sufficiency_gate(
                &req,
                &state,
                &book_scope_by_name,
                &signals,
                2500,
                &trace,
            ),
            super::LocalSufficiencyDecision::ZeroHitRescue,
            "post-dismissal inquiry `{dismissed_inquiry_input}` must still trigger ZeroHitRescue"
        );
    }
}

#[tokio::test]
async fn local_dependency_closure_resolves_4hop_chain_with_zero_agent_calls() {
    let book = "本地闭环四跳书";
    let hop1_variants = [
        ("exact_plain", "唤醒月蚀仪式"),
        ("whitespace_normalized", "唤醒月蚀 仪式"),
        ("fuzzy_classical", "唤醒月蚀之仪"),
        ("fuzzy_bracketed", "唤醒【月蚀之仪】"),
    ];

    for (variant_label, hop1_ref_phrase) in hop1_variants {
        let hop1 = make_entry(
            book,
            1,
            "滴血银匕",
            &["滴血银匕", "银匕首"],
            &format!(
                "滴血银匕是猩红议会以陨铁合铸的仪祭短刃，每当血槽沾染鲜血便会发出嗡鸣并立刻{hop1_ref_phrase}（HOP1_SILVER_DAGGER）。"
            ),
            false,
            false,
        );
        let hop2 = make_entry(
            book,
            2,
            "月蚀仪式",
            &["月蚀仪式"],
            "月蚀仪式是银月教团的禁忌共鸣术式，唤醒后会引动持有者体内沉睡的赤月血脉（HOP2_ECLIPSE_RITUAL）。",
            false,
            false,
        );
        let hop3 = make_entry(
            book,
            3,
            "赤月血脉",
            &["赤月血脉"],
            "赤月血脉苏醒后双瞳转为猩红，紧接着会引动血脉觉醒检定（HOP3_CRIMSON_BLOODLINE）。",
            false,
            false,
        );
        let hop4 = make_entry(
            book,
            4,
            "血脉觉醒检定",
            &["血脉觉醒检定"],
            "血脉觉醒检定公式：2d6 + 意志 >= 9（HOP4_AWAKENING_CHECK），失败则陷入红月狂化。",
            false,
            false,
        );
        let entries = vec![hop1, hop2, hop3, hop4];

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo.put_book(book, 1, entries).await;
        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
        let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
        service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    force_recompile: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();

        let persisted_edges = compiler_repo
            .list_compiled_dependencies(&[book.to_string()])
            .await
            .unwrap();
        let llm_req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            user_input: "我划破指尖，把一滴血滴在银匕首的凹槽上。".to_string(),
            token_budget: 4000,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 3,
            ..Default::default()
        };

        // 1. CompilerLlm MUST resolve all 4 hops locally with ZERO Agent LLM calls!
        let edges_for_msg = persisted_edges.clone();
        let never_llm = ScriptedAgentLlmClient::new(move |step, req| {
            panic!(
                "variant `{variant_label}` must complete 4-hop closure with 0 Agent calls (got step {step}); persisted_edges={edges_for_msg:?}\nprompt=\n{}",
                req.user_prompt
            )
        });
        let llm_res = service
            .plan_world_context(&llm_req, Some(&never_llm))
            .await
            .expect("CompilerLlm local dependency closure succeeds");

        assert_eq!(never_llm.call_count.load(Ordering::SeqCst), 0);
        assert!(
            llm_res.trace.agent_skipped_sufficient,
            "variant `{variant_label}` should skip agent via completed local closure: {:?}",
            llm_res.trace
        );
        assert_eq!(
            llm_res.trace.agent_skip_reason.as_deref(),
            Some("local_dependency_closure_complete"),
            "variant `{variant_label}` skip reason mismatch"
        );
        assert_eq!(llm_res.trace.agent_steps_used, 0);
        assert_eq!(llm_res.trace.dependency_closure_hops, 3);
        assert_eq!(llm_res.trace.dependency_closure_entries_added, 3);
        assert_eq!(llm_res.trace.uncertain_dependency_edges_count, 0);
        assert!(
            llm_res.trace.diagnostics.iter().any(|d| d.contains(
                "closure: hops=3, added_entries=3, suppressed_edges=0, uncertain_edges=0"
            )),
            "variant `{variant_label}` missing closure diagnostic: {:?}",
            llm_res.trace.diagnostics
        );
        for marker in [
            "HOP1_SILVER_DAGGER",
            "HOP2_ECLIPSE_RITUAL",
            "HOP3_CRIMSON_BLOODLINE",
            "HOP4_AWAKENING_CHECK",
        ] {
            assert!(
                llm_res.brief.text.contains(marker),
                "variant `{variant_label}` CompilerLlm brief missing `{marker}`:\n{}",
                llm_res.brief.text
            );
        }

        // 2. CompilerLocal MUST also resolve and emit all 4 hops verbatim!
        let local_req = PlannedWorldContextRequest {
            use_llm_reconstructor: false,
            ..llm_req
        };
        let local_res = service
            .plan_world_context(&local_req, None)
            .await
            .expect("CompilerLocal dependency closure succeeds");
        assert_eq!(local_res.trace.dependency_closure_hops, 3);
        assert_eq!(local_res.trace.dependency_closure_entries_added, 3);
        assert_eq!(local_res.trace.uncertain_dependency_edges_count, 0);
        for marker in [
            "HOP1_SILVER_DAGGER",
            "HOP2_ECLIPSE_RITUAL",
            "HOP3_CRIMSON_BLOODLINE",
            "HOP4_AWAKENING_CHECK",
        ] {
            assert!(
                local_res.brief.text.contains(marker),
                "variant `{variant_label}` CompilerLocal brief missing `{marker}`:\n{}",
                local_res.brief.text
            );
        }
    }
}

#[tokio::test]
async fn local_dependency_closure_blocks_disabled_prob0_and_dynamic_ejs_and_handles_cycles() {
    let book = "闭环门控与环路书";
    let seed = make_entry(
        book,
        1,
        "星尘罗盘",
        &["星尘罗盘"],
        "星尘罗盘是古代星象仪，激活后连接诸多机关（SEED_COMPASS_01）。",
        false,
        false,
    );
    let mut disabled_target = make_entry(
        book,
        2,
        "禁用密室",
        &["禁用密室"],
        "禁用密室内容 BLOCKED_DISABLED_02 绝对不应被闭环放行。",
        false,
        false,
    );
    disabled_target.disabled = true;

    let mut prob0_target = make_entry(
        book,
        3,
        "零概率秘闻",
        &["零概率秘闻"],
        "零概率秘闻内容 BLOCKED_PROB0_03 绝对不应被闭环放行。",
        false,
        false,
    );
    prob0_target.use_probability = true;
    prob0_target.probability = 0;

    let dynamic_ejs_target = make_entry(
        book,
        4,
        "动态状态结界",
        &["动态状态结界"],
        "<% if (getvar('barrier_open') === true) { %>动态结界已开启 BLOCKED_DYNAMIC_EJS_04<% } else { %>结界关闭<% } %>",
        false,
        false,
    );
    let cycle_b = make_entry(
        book,
        5,
        "环路节点乙",
        &["环路节点乙"],
        "环路节点乙连接环路节点丙（CYCLE_NODE_B_05）。",
        false,
        false,
    );
    let cycle_c = make_entry(
        book,
        6,
        "环路节点丙",
        &["环路节点丙"],
        "环路节点丙回指起点机关与环路节点乙（CYCLE_NODE_C_06）。",
        false,
        false,
    );
    let ungrounded_const = make_entry(
        book,
        7,
        "北境常驻风物",
        &[],
        "北境常驻风物是普通蓝灯背景，不应成为依赖闭环种子。",
        true,
        false,
    );
    let const_linked_target = make_entry(
        book,
        8,
        "远方港务志",
        &["远方港务志"],
        "远方港务志内容 BLOCKED_CONST_SEED_08 绝对不应由未落地常驻条目拉入闭环。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo
        .put_book(
            book,
            1,
            vec![
                seed,
                disabled_target,
                prob0_target,
                dynamic_ejs_target,
                cycle_b,
                cycle_c,
                ungrounded_const,
                const_linked_target,
            ],
        )
        .await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let make_edge = |src_uid: i64, dst_uid: i64, mention: &str| CompiledDependencyEdge {
        source_book: book.to_string(),
        source_uid: src_uid,
        source_unit_id: format!("{book}#{src_uid}#u00:core"),
        target_book: book.to_string(),
        target_uid: dst_uid,
        target_unit_id: String::new(),
        relation: DependencyRelation::Triggers,
        polarity: DependencyPolarity::Positive,
        confidence: 0.96,
        activation_confidence: 0.95,
        activation_condition: String::new(),
        resolution_source: EdgeResolutionSource::ExactAlias,
        matched_mention: mention.to_string(),
    };
    compiler_repo
        .replace_book_semantic_graph(
            book,
            None,
            Vec::new(),
            vec![
                make_edge(1, 2, "禁用密室"),
                make_edge(1, 3, "零概率秘闻"),
                make_edge(1, 4, "动态状态结界"),
                make_edge(1, 5, "环路节点乙"),
                make_edge(5, 6, "环路节点丙"),
                // Cycles back to seed (1) and hop1 (5) plus self-loop (6 -> 6).
                make_edge(6, 1, "星尘罗盘"),
                make_edge(6, 5, "环路节点乙"),
                make_edge(6, 6, "环路节点丙"),
                // Outbound edge from ungrounded blue-light constant entry (7 -> 8) must NOT seed closure.
                make_edge(7, 8, "远方港务志"),
            ],
        )
        .await
        .unwrap();

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "我转动手里的星尘罗盘。".to_string(),
        token_budget: 4000,
        use_llm_reconstructor: false,
        ..Default::default()
    };
    let result = service
        .plan_world_context(&req, None)
        .await
        .expect("closure with blocked targets and cycles must terminate cleanly");

    assert_eq!(result.trace.dependency_closure_hops, 2);
    assert_eq!(result.trace.dependency_closure_entries_added, 2);
    assert_eq!(result.trace.uncertain_dependency_edges_count, 0);
    assert!(
        result
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("closure_blocked_dynamic_ejs") && d.contains("#4")),
        "expected closure_blocked_dynamic_ejs diagnostic for uid 4: {:?}",
        result.trace.diagnostics
    );

    // Valid cyclic entries MUST be admitted exactly once with zero infinite recursion.
    for expected in ["SEED_COMPASS_01", "CYCLE_NODE_B_05", "CYCLE_NODE_C_06"] {
        assert!(
            result.brief.text.contains(expected),
            "expected valid closure marker `{expected}`:\n{}",
            result.brief.text
        );
    }
    assert_eq!(
        result
            .admitted_entry_keys
            .iter()
            .filter(|(_, uid)| *uid == 5)
            .count(),
        1
    );
    assert_eq!(
        result
            .admitted_entry_keys
            .iter()
            .filter(|(_, uid)| *uid == 6)
            .count(),
        1
    );

    // Disabled, prob=0, unevaluated dynamic EJS, and ungrounded-constant targets MUST be strictly blocked.
    for forbidden in [
        "BLOCKED_DISABLED_02",
        "BLOCKED_PROB0_03",
        "BLOCKED_DYNAMIC_EJS_04",
        "BLOCKED_CONST_SEED_08",
        "<%",
    ] {
        assert!(
            !result.brief.text.contains(forbidden),
            "forbidden target content `{forbidden}` leaked into brief:\n{}",
            result.brief.text
        );
    }
    for blocked_uid in [2, 3, 4, 8] {
        assert!(
            !result
                .admitted_entry_keys
                .contains(&(book.to_string(), blocked_uid)),
            "blocked uid={blocked_uid} must not be admitted: {:?}",
            result.admitted_entry_keys
        );
    }
}

#[tokio::test]
async fn uncertain_compiled_dependency_edge_wakes_agent() {
    let book = "不确定依赖边唤醒书";
    let mut seed = make_entry(
        book,
        1,
        "灰塔密钥",
        &["灰塔密钥"],
        "灰塔密钥是一枚刻有星纹的古老铜钥，可呼应灰塔秘境（UNCERTAIN_SEED_01）。",
        false,
        false,
    );
    seed.inclusion_group = "stance_slot".to_string();

    let candidate_target = make_entry(
        book,
        2,
        "苍穹暗室",
        &["苍穹暗室"],
        "苍穹暗室藏有先代学者留下的星图手稿（UNCERTAIN_TARGET_02）。",
        false,
        false,
    );
    let mut conflicting_target = make_entry(
        book,
        3,
        "猩红剑势条文",
        &["猩红剑势条文"],
        "猩红剑势条文与起点共享互斥组 stance_slot（CONFLICT_TARGET_03）。",
        false,
        false,
    );
    conflicting_target.inclusion_group = "stance_slot".to_string();

    let large_target = make_entry(
        book,
        4,
        "超预算古籍长卷",
        &["超预算古籍长卷"],
        &format!(
            "超预算古籍长卷记录了浩繁典章（BUDGET_TARGET_04）：{}",
            "星辰潮汐与律法条文绵延不绝。".repeat(40)
        ),
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo
        .put_book(
            book,
            1,
            vec![seed, candidate_target, conflicting_target, large_target],
        )
        .await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let u1 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let u2 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 2)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();

    // Case 1: Uncertain compiled edge (0.54 <= confidence < 0.72) MUST NOT auto-admit and MUST wake Agent.
    compiler_repo
        .replace_book_semantic_graph(
            book,
            None,
            Vec::new(),
            vec![CompiledDependencyEdge {
                source_book: book.to_string(),
                source_uid: 1,
                source_unit_id: u1.clone(),
                target_book: book.to_string(),
                target_uid: 2,
                target_unit_id: String::new(),
                relation: DependencyRelation::References,
                polarity: DependencyPolarity::Positive,
                confidence: 0.60,
                activation_confidence: 0.90,
                activation_condition: String::new(),
                resolution_source: EdgeResolutionSource::SemanticVector,
                matched_mention: "灰塔秘境".to_string(),
            }],
        )
        .await
        .unwrap();

    let base_req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "我拿出灰塔密钥端详上面的纹路。".to_string(),
        token_budget: 3000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };
    let book_names = ordered_unique_book_names(&base_req.scoped_books);
    let book_scope_by_name = build_book_scope_by_name(&base_req.scoped_books);
    let signals = build_query_signals(&base_req);
    let mut inspect_trace = WorldCompilerTurnTrace::default();
    let inspect_state = retrieve_and_score_candidates(
        &service,
        &base_req,
        &book_names,
        &book_scope_by_name,
        &signals,
        3000,
        &mut inspect_trace,
    )
    .await
    .unwrap()
    .expect("expected retrieved state");
    assert_eq!(inspect_trace.dependency_closure_entries_added, 0);
    assert_eq!(inspect_trace.uncertain_dependency_edges_count, 1);
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &base_req,
            &inspect_state,
            &book_scope_by_name,
            &signals,
            3000,
            &inspect_trace,
        ),
        super::LocalSufficiencyDecision::InvokeAgent
    );

    let (u1_c, u2_c) = (u1.clone(), u2.clone());
    let mock_llm = ScriptedAgentLlmClient::new(move |step, _| match step {
        1 => ok_resp(
            serde_json::json!({
                "action": "tool_call",
                "search_units": ["苍穹暗室"],
                "read_unit_context": []
            }),
            130,
            25,
        ),
        2 => ok_resp(
            serde_json::json!({
                "action": "finish",
                "rejected_false_positives": [],
                "selected_world_facts": [u1_c, u2_c],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [u1_c, u2_c],
                "lookup_queries": [],
                "synthesized_craft_and_rules": null
            }),
            200,
            50,
        ),
        other => panic!("unexpected step {other}"),
    });
    let res = service
        .plan_world_context(&base_req, Some(&mock_llm))
        .await
        .expect("uncertain edge wakes agent cleanly");
    assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 2);
    assert!(!res.trace.agent_skipped_sufficient);
    assert_eq!(res.trace.uncertain_dependency_edges_count, 1);
    assert!(res.brief.text.contains("UNCERTAIN_TARGET_02"));

    // Case 2: High-confidence edge conflicting on `exclusive_group` MUST defer to uncertain_edges (not silently admit).
    compiler_repo
        .replace_book_semantic_graph(
            book,
            None,
            Vec::new(),
            vec![CompiledDependencyEdge {
                source_book: book.to_string(),
                source_uid: 1,
                source_unit_id: u1.clone(),
                target_book: book.to_string(),
                target_uid: 3,
                target_unit_id: String::new(),
                relation: DependencyRelation::Triggers,
                polarity: DependencyPolarity::Positive,
                confidence: 0.95,
                activation_confidence: 0.95,
                activation_condition: String::new(),
                resolution_source: EdgeResolutionSource::ExactAlias,
                matched_mention: "互斥姿态条文".to_string(),
            }],
        )
        .await
        .unwrap();
    let mut conflict_trace = WorldCompilerTurnTrace::default();
    let conflict_state = retrieve_and_score_candidates(
        &service,
        &base_req,
        &book_names,
        &book_scope_by_name,
        &signals,
        3000,
        &mut conflict_trace,
    )
    .await
    .unwrap()
    .expect("expected conflict state");
    assert_eq!(conflict_trace.dependency_closure_entries_added, 0);
    assert_eq!(conflict_trace.uncertain_dependency_edges_count, 1);
    assert!(
        conflict_trace
            .diagnostics
            .iter()
            .any(|d| d.contains("closure_exclusivity_conflict_deferred")),
        "expected exclusivity conflict deferral diagnostic: {:?}",
        conflict_trace.diagnostics
    );
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &base_req,
            &conflict_state,
            &book_scope_by_name,
            &signals,
            3000,
            &conflict_trace,
        ),
        super::LocalSufficiencyDecision::InvokeAgent
    );

    // Case 3: High-confidence edge overflowing tight turn budget MUST defer to uncertain_edges.
    compiler_repo
        .replace_book_semantic_graph(
            book,
            None,
            Vec::new(),
            vec![CompiledDependencyEdge {
                source_book: book.to_string(),
                source_uid: 1,
                source_unit_id: u1,
                target_book: book.to_string(),
                target_uid: 4,
                target_unit_id: String::new(),
                relation: DependencyRelation::References,
                polarity: DependencyPolarity::Positive,
                confidence: 0.95,
                activation_confidence: 0.95,
                activation_condition: String::new(),
                resolution_source: EdgeResolutionSource::ExactAlias,
                matched_mention: "超预算古籍长卷".to_string(),
            }],
        )
        .await
        .unwrap();
    let mut budget_trace = WorldCompilerTurnTrace::default();
    let budget_state = retrieve_and_score_candidates(
        &service,
        &base_req,
        &book_names,
        &book_scope_by_name,
        &signals,
        120,
        &mut budget_trace,
    )
    .await
    .unwrap()
    .expect("expected budget-deferred state");
    assert_eq!(budget_trace.dependency_closure_entries_added, 0);
    assert_eq!(budget_trace.uncertain_dependency_edges_count, 1);
    assert!(
        budget_trace
            .diagnostics
            .iter()
            .any(|d| d.contains("closure_budget_deferred")),
        "expected budget deferral diagnostic: {:?}",
        budget_trace.diagnostics
    );
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &base_req,
            &budget_state,
            &book_scope_by_name,
            &signals,
            120,
            &budget_trace,
        ),
        super::LocalSufficiencyDecision::InvokeAgent
    );
}

#[tokio::test]
async fn length_free_zero_hit_gate_wakes_short_gameplay_question_and_skips_long_atmospheric_action()
{
    let book = "无长度阈值零命中书";
    let combat_rule = make_entry(
        book,
        1,
        "剑术反制与格挡判定",
        &["剑术反制", "格挡判定"],
        "面对近身突刺时可消耗一点架势值发动反制，检定 2d6 + 敏捷 >= 11（COUNTER_RULE_01）。",
        false,
        false,
    );
    let tavern = make_entry(
        book,
        2,
        "旧港口酒馆",
        &["旧港口酒馆", "热麦酒"],
        "旧港口酒馆坐落在雾港石阶尽头，热麦酒售价三枚铜币（SIMPLE_TAVERN_02）。",
        false,
        false,
    );
    let alias_entry = make_entry(
        book,
        3,
        "秘银圣约",
        &["秘银圣约"],
        "秘银圣约规定了白塔学徒的守密义务（ALIAS_PACT_03）。",
        false,
        false,
    );

    let entries = vec![combat_rule, tavern, alias_entry];
    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo.put_book(book, 1, entries).await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    // Persist an inline alias (`星辉圣契`) in `world_ir_entity_aliases` whose text is absent from
    // compact unit FTS so Step 1 yields 0 hits and Signal 3 (compiled_aliases overlap) rescues it.
    let mut aliases = compiler_repo
        .list_compiled_entity_aliases(&[book.to_string()])
        .await
        .unwrap();
    aliases.push(CompiledEntityAlias {
        book_name: book.to_string(),
        uid: 3,
        unit_id: String::new(),
        canonical_name: "秘银圣约".to_string(),
        alias_raw: "星辉圣契".to_string(),
        alias_norm: "星辉圣契".to_string(),
        alias_source: "inline_alias".to_string(),
    });
    compiler_repo
        .replace_book_semantic_graph(book, None, aliases, Vec::new())
        .await
        .unwrap();

    let base_req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        token_budget: 2500,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };
    let book_names = ordered_unique_book_names(&base_req.scoped_books);
    let book_scope_by_name = build_book_scope_by_name(&base_req.scoped_books);

    // 1. Short & long pure atmospheric / filler inputs MUST return `SkipNoCandidates` (0 calls; no 14-char trap!).
    for skip_input in [
        "",
        "？？？",
        "嗯",
        "好的",
        "ok",
        "continue",
        "我点点头",
        "我轻轻点了点头然后安静地坐在椅子上。",
    ] {
        let req = PlannedWorldContextRequest {
            user_input: skip_input.to_string(),
            ..base_req.clone()
        };
        let signals = build_query_signals(&req);
        let mut trace = WorldCompilerTurnTrace::default();
        let state = retrieve_and_score_candidates(
            &service,
            &req,
            &book_names,
            &book_scope_by_name,
            &signals,
            2500,
            &mut trace,
        )
        .await
        .unwrap()
        .expect("expected retrieved zero-hit state");
        assert_eq!(
            super::evaluate_local_sufficiency_gate(
                &req,
                &state,
                &book_scope_by_name,
                &signals,
                2500,
                &trace,
            ),
            super::LocalSufficiencyDecision::SkipNoCandidates,
            "atmospheric/filler input `{skip_input}` must return SkipNoCandidates"
        );

        let never_llm = ScriptedAgentLlmClient::new(move |step, _| {
            panic!("`{skip_input}` must make 0 Agent LLM calls (got step {step})")
        });
        let res = service
            .plan_world_context(&req, Some(&never_llm))
            .await
            .expect("skip input completes with 0 LLM calls");
        assert_eq!(never_llm.call_count.load(Ordering::SeqCst), 0);
        assert!(!res.trace.agent_zero_hit_rescue);
    }

    // 2. Short gameplay/rule questions (4 chars `"能反击吗？"` and `"我现在能反击吗？"`) AND
    //    compiled-alias overlap (`"星辉 圣契"`) MUST trigger `ZeroHitRescue`!
    for rescue_input in ["能反击吗？", "我现在能反击吗？", "我提起星辉 圣契"] {
        let req = PlannedWorldContextRequest {
            user_input: rescue_input.to_string(),
            ..base_req.clone()
        };
        let signals = build_query_signals(&req);
        let mut trace = WorldCompilerTurnTrace::default();
        let state = retrieve_and_score_candidates(
            &service,
            &req,
            &book_names,
            &book_scope_by_name,
            &signals,
            2500,
            &mut trace,
        )
        .await
        .unwrap()
        .expect("expected retrieved state");
        assert_eq!(
            super::evaluate_local_sufficiency_gate(
                &req,
                &state,
                &book_scope_by_name,
                &signals,
                2500,
                &trace,
            ),
            super::LocalSufficiencyDecision::ZeroHitRescue,
            "knowledge-gap input `{rescue_input}` must trigger ZeroHitRescue"
        );
    }

    // 3. Routine grounded tavern turn MUST stay `Sufficient("local_evidence_sufficient")` (0 LLM calls).
    let tavern_req = PlannedWorldContextRequest {
        user_input: "我推开旧港口酒馆的木门，坐到吧台前点了一杯热麦酒。".to_string(),
        ..base_req
    };
    let never_llm = ScriptedAgentLlmClient::new(|step, _| {
        panic!("grounded tavern turn must skip LLM (got step {step})")
    });
    let tavern_res = service
        .plan_world_context(&tavern_req, Some(&never_llm))
        .await
        .expect("tavern turn succeeds with 0 LLM calls");
    assert_eq!(never_llm.call_count.load(Ordering::SeqCst), 0);
    assert!(tavern_res.trace.agent_skipped_sufficient);
    assert_eq!(
        tavern_res.trace.agent_skip_reason.as_deref(),
        Some("local_evidence_sufficient")
    );
    assert!(tavern_res.brief.text.contains("SIMPLE_TAVERN_02"));
}

#[tokio::test]
async fn closure_truncation_at_depth_5_and_capacity_12_wakes_agent() {
    // Sub-case (a): 5-hop pure-vector dependency chain (1 -> 2 -> 3 -> 4 -> 5 -> 6, zero string
    // cross-reference clues on hop 4 entry 5). BFS stops after 4 hops; bounded frontier truncation
    // probe detects hop 5 (entry 6), sets `closure_truncated = true`, records `depth_truncated`,
    // and wakes the Agent (`InvokeAgent`, NOT `local_dependency_closure_complete`).
    let depth_book = "五跳深度截断书";
    let depth_entries = vec![
        make_entry(
            depth_book,
            1,
            "星穹枢机",
            &["星穹枢机"],
            "星穹枢机是一座静默的青铜星盘（DEPTH_NODE_01）。",
            false,
            false,
        ),
        make_entry(
            depth_book,
            2,
            "白银钟摆",
            &["白银钟摆"],
            "白银钟摆按潮汐节律缓慢摆动（DEPTH_NODE_02）。",
            false,
            false,
        ),
        make_entry(
            depth_book,
            3,
            "赤铜沙漏",
            &["赤铜沙漏"],
            "赤铜沙漏只计量极夜里的霜降（DEPTH_NODE_03）。",
            false,
            false,
        ),
        make_entry(
            depth_book,
            4,
            "靛蓝棱镜",
            &["靛蓝棱镜"],
            "靛蓝棱镜能折射出微弱星辉（DEPTH_NODE_04）。",
            false,
            false,
        ),
        make_entry(
            depth_book,
            5,
            "黑曜石碑",
            &["黑曜石碑"],
            "黑曜石碑矗立在风雪山谷尽头（DEPTH_NODE_05）。",
            false,
            false,
        ),
        make_entry(
            depth_book,
            6,
            "苍白秘匣",
            &["苍白秘匣"],
            "苍白秘匣封印着第五跳终极密钥（DEPTH_NODE_06）。",
            false,
            false,
        ),
    ];

    let depth_info_repo = Arc::new(StubWorldInfoRepo::default());
    depth_info_repo.put_book(depth_book, 1, depth_entries).await;
    let depth_compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let depth_service = WorldCompilerService::new(depth_info_repo, depth_compiler_repo.clone());
    depth_service
        .compile_books(
            &[depth_book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let mut depth_unit_ids = HashMap::<i64, String>::new();
    for uid in 1..=6 {
        let uid_str = depth_compiler_repo
            .list_compiled_units_for_entries(&[(depth_book.to_string(), uid)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();
        depth_unit_ids.insert(uid, uid_str);
    }

    let make_edge =
        |book: &str, src: i64, dst: i64, src_unit_id: &str, mention: &str| CompiledDependencyEdge {
            source_book: book.to_string(),
            source_uid: src,
            source_unit_id: src_unit_id.to_string(),
            target_book: book.to_string(),
            target_uid: dst,
            target_unit_id: String::new(),
            relation: DependencyRelation::References,
            polarity: DependencyPolarity::Positive,
            confidence: 0.90,
            activation_confidence: 0.90,
            activation_condition: String::new(),
            resolution_source: EdgeResolutionSource::SemanticVector,
            matched_mention: mention.to_string(),
        };

    depth_compiler_repo
        .replace_book_semantic_graph(
            depth_book,
            None,
            Vec::new(),
            vec![
                make_edge(depth_book, 1, 2, &depth_unit_ids[&1], "暗线甲"),
                make_edge(depth_book, 2, 3, &depth_unit_ids[&2], "暗线乙"),
                make_edge(depth_book, 3, 4, &depth_unit_ids[&3], "暗线丙"),
                make_edge(depth_book, 4, 5, &depth_unit_ids[&4], "暗线丁"),
                make_edge(depth_book, 5, 6, &depth_unit_ids[&5], "暗线戊"),
            ],
        )
        .await
        .unwrap();

    let depth_req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, depth_book.to_string())],
        user_input: "我轻触星穹枢机的刻度。".to_string(),
        token_budget: 4000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };
    let depth_book_names = ordered_unique_book_names(&depth_req.scoped_books);
    let depth_scope = build_book_scope_by_name(&depth_req.scoped_books);
    let depth_signals = build_query_signals(&depth_req);
    let mut depth_trace = WorldCompilerTurnTrace::default();
    let depth_state = retrieve_and_score_candidates(
        &depth_service,
        &depth_req,
        &depth_book_names,
        &depth_scope,
        &depth_signals,
        4000,
        &mut depth_trace,
    )
    .await
    .unwrap()
    .expect("expected retrieved depth state");

    assert_eq!(depth_trace.dependency_closure_hops, 4);
    assert_eq!(depth_trace.dependency_closure_entries_added, 4);
    assert!(
        depth_state.closure_truncated,
        "5-hop chain must mark closure_truncated = true"
    );
    assert_eq!(depth_state.uncertain_dependency_hints.len(), 1);
    assert_eq!(depth_state.uncertain_dependency_hints[0].edge.target_uid, 6);
    assert_eq!(
        depth_state.uncertain_dependency_hints[0].reason,
        "depth_truncated"
    );
    assert_eq!(depth_trace.uncertain_dependency_edges_count, 1);
    assert!(
        depth_trace
            .diagnostics
            .iter()
            .any(|d| d.contains("closure:") && d.contains("truncated=true")),
        "expected truncated=true in closure diagnostic: {:?}",
        depth_trace.diagnostics
    );
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &depth_req,
            &depth_state,
            &depth_scope,
            &depth_signals,
            4000,
            &depth_trace,
        ),
        super::LocalSufficiencyDecision::InvokeAgent,
        "depth-truncated 5-hop closure must wake Agent instead of claiming closure complete"
    );

    // Control check: exact 4-hop chain (no hop 5 successor) stays complete with 0 truncation.
    depth_compiler_repo
        .replace_book_semantic_graph(
            depth_book,
            None,
            Vec::new(),
            vec![
                make_edge(depth_book, 1, 2, &depth_unit_ids[&1], "暗线甲"),
                make_edge(depth_book, 2, 3, &depth_unit_ids[&2], "暗线乙"),
                make_edge(depth_book, 3, 4, &depth_unit_ids[&3], "暗线丙"),
                make_edge(depth_book, 4, 5, &depth_unit_ids[&4], "暗线丁"),
            ],
        )
        .await
        .unwrap();
    let mut exact4_trace = WorldCompilerTurnTrace::default();
    let exact4_state = retrieve_and_score_candidates(
        &depth_service,
        &depth_req,
        &depth_book_names,
        &depth_scope,
        &depth_signals,
        4000,
        &mut exact4_trace,
    )
    .await
    .unwrap()
    .expect("expected retrieved 4-hop state");
    assert!(!exact4_state.closure_truncated);
    assert!(exact4_state.uncertain_dependency_hints.is_empty());
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &depth_req,
            &exact4_state,
            &depth_scope,
            &depth_signals,
            4000,
            &exact4_trace,
        ),
        super::LocalSufficiencyDecision::Sufficient("local_dependency_closure_complete")
    );

    // Sub-case (b): Fan-out hitting exact `MAX_CLOSURE_ENTRIES` (`12`) at hop 1 boundary while
    // one of the newly added frontier nodes (uid 13) has a valid 13th successor (uid 14).
    let cap_book = "十二容量截断书";
    let mut cap_entries = vec![make_entry(
        cap_book,
        1,
        "总控石座",
        &["总控石座"],
        "总控石座负责校准十二座星门（CAP_SEED_01）。",
        false,
        false,
    )];
    for idx in 2..=14 {
        cap_entries.push(make_entry(
            cap_book,
            idx,
            &format!("星门分柱{idx:02}"),
            &[&format!("星门分柱{idx:02}")],
            &format!("分柱{idx:02}维持平稳共振（CAP_NODE_{idx:02}）。"),
            false,
            false,
        ));
    }

    let cap_info_repo = Arc::new(StubWorldInfoRepo::default());
    cap_info_repo.put_book(cap_book, 1, cap_entries).await;
    let cap_compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let cap_service = WorldCompilerService::new(cap_info_repo, cap_compiler_repo.clone());
    cap_service
        .compile_books(
            &[cap_book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let cap_u1 = cap_compiler_repo
        .list_compiled_units_for_entries(&[(cap_book.to_string(), 1)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let cap_u13 = cap_compiler_repo
        .list_compiled_units_for_entries(&[(cap_book.to_string(), 13)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();

    let mut cap_edges = Vec::new();
    for dst in 2..=13 {
        cap_edges.push(make_edge(
            cap_book,
            1,
            dst,
            &cap_u1,
            &format!("分支线索{dst:02}"),
        ));
    }
    cap_edges.push(make_edge(cap_book, 13, 14, &cap_u13, "越界终章"));
    cap_compiler_repo
        .replace_book_semantic_graph(cap_book, None, Vec::new(), cap_edges)
        .await
        .unwrap();

    let cap_req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, cap_book.to_string())],
        user_input: "我查看总控石座的铭文。".to_string(),
        token_budget: 8000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };
    let cap_book_names = ordered_unique_book_names(&cap_req.scoped_books);
    let cap_scope = build_book_scope_by_name(&cap_req.scoped_books);
    let cap_signals = build_query_signals(&cap_req);
    let mut cap_trace = WorldCompilerTurnTrace::default();
    let cap_state = retrieve_and_score_candidates(
        &cap_service,
        &cap_req,
        &cap_book_names,
        &cap_scope,
        &cap_signals,
        8000,
        &mut cap_trace,
    )
    .await
    .unwrap()
    .expect("expected retrieved capacity state");

    assert_eq!(cap_trace.dependency_closure_hops, 1);
    assert_eq!(cap_trace.dependency_closure_entries_added, 12);
    assert!(
        cap_state.closure_truncated,
        "exact capacity-12 frontier with valid 13th successor must mark closure_truncated = true"
    );
    assert!(
        cap_state
            .uncertain_dependency_hints
            .iter()
            .any(|h| h.edge.target_uid == 14 && h.reason == "capacity_truncated"),
        "expected capacity_truncated hint for uid 14, got: {:?}",
        cap_state.uncertain_dependency_hints
    );
    assert!(
        cap_trace
            .diagnostics
            .iter()
            .any(|d| d.contains("closure:") && d.contains("truncated=true")),
        "expected truncated=true in capacity closure diagnostic: {:?}",
        cap_trace.diagnostics
    );
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &cap_req,
            &cap_state,
            &cap_scope,
            &cap_signals,
            8000,
            &cap_trace,
        ),
        super::LocalSufficiencyDecision::InvokeAgent
    );
}

#[tokio::test]
async fn uncertain_dependency_hints_are_forwarded_to_agent_and_prioritized_over_zero_hit() {
    let book = "不确定提示透传书";
    let seed = make_entry(
        book,
        1,
        "星盘密匙",
        &["星盘密匙"],
        "星盘密匙是开启潮汐档案馆的黄铜钥匙（HINT_SEED_01）。",
        false,
        false,
    );
    let eligible_target = make_entry(
        book,
        2,
        "沉没观测站",
        &["沉没观测站"],
        "沉没观测站保存着完整的深海历法与星图（HINT_TARGET_02）。",
        false,
        false,
    );
    let mut disabled_target = make_entry(
        book,
        3,
        "废弃禁室",
        &["废弃禁室"],
        "废弃禁室已永久封存（DISABLED_SECRET_03）。",
        false,
        false,
    );
    disabled_target.disabled = true;

    let mut ineligible_target = make_entry(
        book,
        4,
        "失格暗门",
        &["失格暗门"],
        "未满足概率门的条目不得泄露（INELIGIBLE_SECRET_04）。",
        false,
        false,
    );
    ineligible_target.use_probability = true;
    ineligible_target.probability = 0;

    let pinned_contract = make_entry(
        book,
        5,
        "回合输出契约",
        &["回合输出契约"],
        "每回合必须严格遵循状态栏格式输出并保持简洁（PINNED_CONTRACT_05）。",
        true,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo
        .put_book(
            book,
            1,
            vec![
                seed,
                eligible_target,
                disabled_target,
                ineligible_target,
                pinned_contract,
            ],
        )
        .await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let u1 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let u2 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 2)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let u5 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 5)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();

    compiler_repo
        .replace_book_semantic_graph(
            book,
            None,
            Vec::new(),
            vec![
                CompiledDependencyEdge {
                    source_book: book.to_string(),
                    source_uid: 1,
                    source_unit_id: u1.clone(),
                    target_book: book.to_string(),
                    target_uid: 2,
                    target_unit_id: String::new(),
                    relation: DependencyRelation::Requires,
                    polarity: DependencyPolarity::Positive,
                    confidence: 0.62,
                    activation_confidence: 0.90,
                    activation_condition: String::new(),
                    resolution_source: EdgeResolutionSource::SemanticVector,
                    matched_mention: "深海观测点".to_string(),
                },
                CompiledDependencyEdge {
                    source_book: book.to_string(),
                    source_uid: 1,
                    source_unit_id: u1.clone(),
                    target_book: book.to_string(),
                    target_uid: 3,
                    target_unit_id: String::new(),
                    relation: DependencyRelation::References,
                    polarity: DependencyPolarity::Positive,
                    confidence: 0.66,
                    activation_confidence: 0.90,
                    activation_condition: String::new(),
                    resolution_source: EdgeResolutionSource::SemanticVector,
                    matched_mention: "已禁用目标".to_string(),
                },
                CompiledDependencyEdge {
                    source_book: book.to_string(),
                    source_uid: 1,
                    source_unit_id: u1.clone(),
                    target_book: book.to_string(),
                    target_uid: 4,
                    target_unit_id: String::new(),
                    relation: DependencyRelation::References,
                    polarity: DependencyPolarity::Positive,
                    confidence: 0.65,
                    activation_confidence: 0.90,
                    activation_condition: String::new(),
                    resolution_source: EdgeResolutionSource::SemanticVector,
                    matched_mention: "未激活目标".to_string(),
                },
                CompiledDependencyEdge {
                    source_book: book.to_string(),
                    source_uid: 5,
                    source_unit_id: u5.clone(),
                    target_book: book.to_string(),
                    target_uid: 2,
                    target_unit_id: String::new(),
                    relation: DependencyRelation::Triggers,
                    polarity: DependencyPolarity::Positive,
                    confidence: 0.60,
                    activation_confidence: 0.90,
                    activation_condition: String::new(),
                    resolution_source: EdgeResolutionSource::SemanticVector,
                    matched_mention: "契约关联观测点".to_string(),
                },
            ],
        )
        .await
        .unwrap();

    // Part 1: Verify Step 1 prompt forwards `<uncertain_dependency_hints>` with only eligible
    // targets and preserves 100% byte-identical KV prefix across multi-step Agent turns.
    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "我仔细端详星盘密匙上的刻痕。".to_string(),
        token_budget: 3000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };
    let (u1_c, u2_c) = (u1.clone(), u2.clone());
    let mock_llm = ScriptedAgentLlmClient::new(move |step, _| match step {
        1 => ok_resp(
            serde_json::json!({
                "action": "tool_call",
                "search_units": ["沉没观测站"],
                "read_unit_context": []
            }),
            150,
            30,
        ),
        2 => ok_resp(
            serde_json::json!({
                "action": "finish",
                "rejected_false_positives": [],
                "selected_world_facts": [u1_c, u2_c],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [u1_c, u2_c],
                "lookup_queries": [],
                "synthesized_craft_and_rules": null
            }),
            240,
            60,
        ),
        other => panic!("unexpected step {other}"),
    });

    let res = service
        .plan_world_context(&req, Some(&mock_llm))
        .await
        .expect("agent plan with uncertain hints succeeds");
    assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 2);
    assert!(res.brief.text.contains("HINT_TARGET_02"));

    let captured = mock_llm.captured_requests.lock().await;
    assert_eq!(captured.len(), 2);
    let step1_prompt = &captured[0].user_prompt;
    assert!(step1_prompt.contains("<uncertain_dependency_hints>"));
    assert!(step1_prompt.contains("</uncertain_dependency_hints>"));
    assert!(step1_prompt.contains("Search/read hints only"));
    assert!(step1_prompt.contains("深海观测点"));
    assert!(step1_prompt.contains(&format!("{book}#2")));
    assert!(step1_prompt.contains("沉没观测站"));
    assert!(step1_prompt.contains("rel=requires"));
    assert!(step1_prompt.contains("conf=0.62"));
    assert!(step1_prompt.contains("reason=low_confidence"));
    assert!(!step1_prompt.contains("废弃禁室"));
    assert!(!step1_prompt.contains("失格暗门"));
    assert!(!step1_prompt.contains(&format!("{book}#3")));
    assert!(!step1_prompt.contains(&format!("{book}#4")));
    // KV-cache prefix byte stability across Steps 1..2:
    assert_eq!(captured[0].system_prompt, captured[1].system_prompt);
    assert_eq!(captured[0].user_prompt, captured[1].user_prompt);
    drop(captured);

    // Part 2: Fail-closed re-verification in `format_uncertain_dependency_hints` when disabled,
    // ineligible, or duplicate hints are present directly in `state.uncertain_dependency_hints`.
    let book_names = ordered_unique_book_names(&req.scoped_books);
    let book_scope_by_name = build_book_scope_by_name(&req.scoped_books);
    let signals = build_query_signals(&req);
    let mut inspect_trace = WorldCompilerTurnTrace::default();
    let mut inspect_state = retrieve_and_score_candidates(
        &service,
        &req,
        &book_names,
        &book_scope_by_name,
        &signals,
        3000,
        &mut inspect_trace,
    )
    .await
    .unwrap()
    .expect("expected inspect state");
    inspect_state.uncertain_dependency_hints.push(
        crate::services::world_compiler_service::planner::retrieval::UncertainDependencyHint {
            edge: CompiledDependencyEdge {
                source_book: book.to_string(),
                source_uid: 1,
                source_unit_id: u1.clone(),
                target_book: book.to_string(),
                target_uid: 2,
                target_unit_id: String::new(),
                relation: DependencyRelation::References,
                polarity: DependencyPolarity::Positive,
                confidence: 0.55,
                activation_confidence: 0.90,
                activation_condition: String::new(),
                resolution_source: EdgeResolutionSource::SemanticVector,
                matched_mention: "深海观测点".to_string(),
            },
            reason: "low_confidence",
        },
    );
    inspect_state.uncertain_dependency_hints.push(
        crate::services::world_compiler_service::planner::retrieval::UncertainDependencyHint {
            edge: CompiledDependencyEdge {
                source_book: book.to_string(),
                source_uid: 1,
                source_unit_id: u1.clone(),
                target_book: book.to_string(),
                target_uid: 3,
                target_unit_id: String::new(),
                relation: DependencyRelation::References,
                polarity: DependencyPolarity::Positive,
                confidence: 0.69,
                activation_confidence: 0.90,
                activation_condition: String::new(),
                resolution_source: EdgeResolutionSource::SemanticVector,
                matched_mention: "直注禁用条目".to_string(),
            },
            reason: "low_confidence",
        },
    );
    inspect_state.uncertain_dependency_hints.push(
        crate::services::world_compiler_service::planner::retrieval::UncertainDependencyHint {
            edge: CompiledDependencyEdge {
                source_book: book.to_string(),
                source_uid: 1,
                source_unit_id: u1,
                target_book: book.to_string(),
                target_uid: 4,
                target_unit_id: String::new(),
                relation: DependencyRelation::References,
                polarity: DependencyPolarity::Positive,
                confidence: 0.68,
                activation_confidence: 0.90,
                activation_condition: String::new(),
                resolution_source: EdgeResolutionSource::SemanticVector,
                matched_mention: "直注失格条目".to_string(),
            },
            reason: "low_confidence",
        },
    );
    let formatted = super::format_uncertain_dependency_hints(&inspect_state)
        .expect("eligible hint should format");
    assert!(formatted.chars().count() <= 800);
    assert_eq!(
        formatted.matches("深海观测点").count(),
        1,
        "duplicate (target_book, target_uid, matched_mention) must be deduplicated keeping highest confidence"
    );
    assert!(formatted.contains("conf=0.62"));
    assert!(!formatted.contains("conf=0.55"));
    assert!(!formatted.contains("直注禁用条目"));
    assert!(!formatted.contains("直注失格条目"));

    // Part 3: Uncertain edge with `non_pinned.is_empty()` MUST still return `InvokeAgent`
    // (never early-return `SkipNoCandidates`!).
    let zero_hit_req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "我安静地坐在椅子上。".to_string(),
        token_budget: 3000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };
    let zero_signals = build_query_signals(&zero_hit_req);
    let mut zero_trace = WorldCompilerTurnTrace::default();
    let mut zero_state = retrieve_and_score_candidates(
        &service,
        &zero_hit_req,
        &book_names,
        &book_scope_by_name,
        &zero_signals,
        3000,
        &mut zero_trace,
    )
    .await
    .unwrap()
    .expect("expected zero-hit state");
    let non_pinned_count = zero_state
        .candidate_slate
        .iter()
        .filter(|eval| {
            !crate::services::world_compiler_service::planner::retrieval::is_pinned_turn_contract(
                &eval.unit,
                eval.source_constant,
                eval.entry_total_tokens,
                &book_scope_by_name,
            )
        })
        .count();
    assert_eq!(
        non_pinned_count, 0,
        "setup requires non_pinned to be empty before checking uncertain edge priority"
    );
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &zero_hit_req,
            &zero_state,
            &book_scope_by_name,
            &zero_signals,
            3000,
            &zero_trace,
        ),
        super::LocalSufficiencyDecision::SkipNoCandidates,
        "baseline without uncertain hints must return SkipNoCandidates"
    );
    zero_state.uncertain_dependency_hints.push(
        crate::services::world_compiler_service::planner::retrieval::UncertainDependencyHint {
            edge: CompiledDependencyEdge {
                source_book: book.to_string(),
                source_uid: 5,
                source_unit_id: u5,
                target_book: book.to_string(),
                target_uid: 2,
                target_unit_id: String::new(),
                relation: DependencyRelation::Triggers,
                polarity: DependencyPolarity::Positive,
                confidence: 0.60,
                activation_confidence: 0.90,
                activation_condition: String::new(),
                resolution_source: EdgeResolutionSource::SemanticVector,
                matched_mention: "契约关联观测点".to_string(),
            },
            reason: "low_confidence",
        },
    );
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &zero_hit_req,
            &zero_state,
            &book_scope_by_name,
            &zero_signals,
            3000,
            &zero_trace,
        ),
        super::LocalSufficiencyDecision::InvokeAgent,
        "uncertain dependency hint must prioritize InvokeAgent even when non_pinned is empty"
    );

    // End-to-end check: a turn-grounded pinned turn contract (`uid 5`) seeds closure with
    // `non_pinned.is_empty()`, discovers uncertain edge `5 -> 2`, and wakes `InvokeAgent`.
    let pinned_seeded_req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "我先核对回合输出契约。".to_string(),
        token_budget: 3000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };
    let pinned_signals = build_query_signals(&pinned_seeded_req);
    let mut pinned_trace = WorldCompilerTurnTrace::default();
    let pinned_state = retrieve_and_score_candidates(
        &service,
        &pinned_seeded_req,
        &book_names,
        &book_scope_by_name,
        &pinned_signals,
        3000,
        &mut pinned_trace,
    )
    .await
    .unwrap()
    .expect("expected pinned-seeded state");
    assert!(
        !pinned_state.candidate_slate.is_empty()
            && pinned_state.candidate_slate.iter().all(|eval| {
                crate::services::world_compiler_service::planner::retrieval::is_pinned_turn_contract(
                    &eval.unit,
                    eval.source_constant,
                    eval.entry_total_tokens,
                    &book_scope_by_name,
                )
            }),
        "only the pinned turn contract should be in candidate_slate"
    );
    assert_eq!(pinned_state.uncertain_dependency_hints.len(), 1);
    assert_eq!(
        pinned_state.uncertain_dependency_hints[0].edge.target_uid,
        2
    );
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &pinned_seeded_req,
            &pinned_state,
            &book_scope_by_name,
            &pinned_signals,
            3000,
            &pinned_trace,
        ),
        super::LocalSufficiencyDecision::InvokeAgent,
        "uncertain edge discovered from a turn-grounded pinned contract must return InvokeAgent"
    );
}

#[tokio::test]
async fn continuation_history_vector_contamination_does_not_wake_zero_hit_rescue() {
    use crate::services::embedding_service::EmbeddingService;
    use crate::services::world_compiler_service::offline_compiler::{
        compute_unit_vector_hash, unit_vector_collection_id,
    };
    use crate::services::world_compiler_service::planner::TurnContinuityMode;
    use serde_json::Value;
    use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
    use tt_domain::models::secret::Secrets;
    use tt_ports::repositories::secret_repository::SecretRepository;
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingRepository, LocalEmbeddingRequest, RemoteEmbeddingBatch,
        RemoteEmbeddingCatalog, RemoteEmbeddingRepository, RemoteEmbeddingRequest, VectorMatch,
        VectorMetadata, VectorRecord, VectorRepository, VectorScope,
    };
    use tt_ports::repositories::world_info_repository::WorldInfoRepository;

    struct DummyRemoteEmbed;
    #[async_trait]
    impl RemoteEmbeddingRepository for DummyRemoteEmbed {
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

    struct DummySecrets;
    #[async_trait]
    impl SecretRepository for DummySecrets {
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
        async fn rename_secret(
            &self,
            _key: &str,
            _id: &str,
            _label: &str,
        ) -> Result<(), DomainError> {
            Ok(())
        }
    }

    struct QueryAwareLocalEmbed {
        embed_calls: Arc<AtomicUsize>,
    }
    #[async_trait]
    impl LocalEmbeddingRepository for QueryAwareLocalEmbed {
        async fn embed(&self, req: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
            self.embed_calls.fetch_add(1, Ordering::SeqCst);
            Ok(req
                .texts
                .iter()
                .map(|text| {
                    if text.contains("远古血契") {
                        // Combined continuation query carrying Turn 1's rule discussion.
                        vec![1.0_f32, 0.0_f32, 0.0_f32]
                    } else if text.contains("绯色月光") {
                        // Active-turn query genuinely referencing semantic lore.
                        vec![0.0_f32, 1.0_f32, 0.0_f32]
                    } else {
                        // Pure atmospheric active-turn query (`"接着，我安静地坐下来"`).
                        vec![0.0_f32, 0.0_f32, 1.0_f32]
                    }
                })
                .collect())
        }
    }

    struct QueryAwareVectorRepo {
        collection_id: String,
        unit_hash: i64,
        unit_id: String,
        upsert_calls: Arc<AtomicUsize>,
    }
    #[async_trait]
    impl VectorRepository for QueryAwareVectorRepo {
        async fn list_hashes(&self, scope: &VectorScope) -> Result<Vec<i64>, DomainError> {
            if scope.collection_id == self.collection_id {
                Ok(vec![self.unit_hash])
            } else {
                Ok(Vec::new())
            }
        }
        async fn upsert(
            &self,
            _scope: &VectorScope,
            _records: Vec<VectorRecord>,
        ) -> Result<(), DomainError> {
            self.upsert_calls.fetch_add(1, Ordering::SeqCst);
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
            embedding: Vec<f32>,
            _limit: usize,
        ) -> Result<Vec<VectorMatch>, DomainError> {
            if scope.collection_id != self.collection_id {
                return Ok(Vec::new());
            }
            let score = if embedding.first().copied().unwrap_or(0.0) > 0.5 {
                0.72_f32
            } else if embedding.get(1).copied().unwrap_or(0.0) > 0.5 {
                0.33_f32
            } else {
                0.08_f32
            };
            Ok(vec![VectorMatch {
                metadata: VectorMetadata {
                    hash: self.unit_hash,
                    text: self.unit_id.clone(),
                    index: 1,
                },
                score,
            }])
        }
        async fn purge_collection(&self, _collection_id: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn purge_all(&self) -> Result<(), DomainError> {
            Ok(())
        }
    }

    let book = "续写历史污染隔离书";
    let rule_entry = make_entry(
        book,
        1,
        "赤月誓约律典",
        &["赤月誓约"],
        "赤月誓约规定背弃盟誓者将承受霜蚀惩罚（CONT_RULE_01）。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo.put_book(book, 1, vec![rule_entry]).await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let base_service = WorldCompilerService::new(info_repo.clone(), compiler_repo.clone());
    base_service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let header = info_repo
        .list_entry_headers_for_books(&[book.to_string()])
        .await
        .unwrap()
        .into_iter()
        .find(|h| h.uid == 1)
        .expect("expected live header");
    let unit = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap()[0]
        .clone();
    let unit_hash = compute_unit_vector_hash(&unit, &header);

    let embed_calls = Arc::new(AtomicUsize::new(0));
    let upsert_calls = Arc::new(AtomicUsize::new(0));
    let ios_policy =
        resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap();
    let embed_service = Arc::new(EmbeddingService::new(
        Arc::new(DummyRemoteEmbed),
        Arc::new(QueryAwareLocalEmbed {
            embed_calls: Arc::clone(&embed_calls),
        }),
        Arc::new(DummySecrets),
        ios_policy,
    ));
    let vector_repo = Arc::new(QueryAwareVectorRepo {
        collection_id: unit_vector_collection_id(book),
        unit_hash,
        unit_id: unit.unit_id.clone(),
        upsert_calls: Arc::clone(&upsert_calls),
    });

    let service = WorldCompilerService::new(info_repo, compiler_repo)
        .with_vector_recall(vector_repo, embed_service);

    // Continuation turn: Turn 1 discussed lore/rules (`0.72` cosine on combined query, below
    // `vector_min_score = 0.75` so zero non-pinned hits); Turn 2 is purely atmospheric
    // `"接着，我安静地坐下来"` (`0.08` cosine on active-only query).
    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        chat_history: vec![
            (
                "user".to_string(),
                "我们方才聊到远古血契的违约代价。".to_string(),
            ),
            (
                "assistant".to_string(),
                "你默默记下了这段古老传闻。".to_string(),
            ),
        ],
        user_input: "接着，我安静地坐下来".to_string(),
        token_budget: 2500,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        auto_vector_index_enabled: false,
        sync_unit_vectors_inline: false,
        vector_min_score: 0.75,
        ..Default::default()
    };

    let book_names = ordered_unique_book_names(&req.scoped_books);
    let book_scope_by_name = build_book_scope_by_name(&req.scoped_books);
    let signals = build_query_signals(&req);
    assert_eq!(signals.turn_mode, TurnContinuityMode::Continuation);

    let mut trace = WorldCompilerTurnTrace::default();
    let state = retrieve_and_score_candidates(
        &service,
        &req,
        &book_names,
        &book_scope_by_name,
        &signals,
        2500,
        &mut trace,
    )
    .await
    .unwrap()
    .expect("expected retrieved state");

    assert!(state.candidate_slate.is_empty());
    assert!(
        state.max_raw_vector_score >= 0.30,
        "combined continuation query must retain raw score >= 0.30 (got {})",
        state.max_raw_vector_score
    );
    assert!(
        state.max_active_turn_raw_vector_score < 0.30,
        "active-only turn score must stay < 0.30 when current turn is purely atmospheric (got {})",
        state.max_active_turn_raw_vector_score
    );
    assert_eq!(
        upsert_calls.load(Ordering::SeqCst),
        0,
        "active-only zero-hit probe must never trigger vector sync upserts"
    );
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &req,
            &state,
            &book_scope_by_name,
            &signals,
            2500,
            &trace,
        ),
        super::LocalSufficiencyDecision::SkipNoCandidates,
        "history-only vector contamination must NOT wake ZeroHitRescue"
    );

    let never_llm = ScriptedAgentLlmClient::new(|step, _| {
        panic!(
            "history-contaminated atmospheric continuation turn must make 0 Agent LLM calls (got step {step})"
        )
    });
    let res = service
        .plan_world_context(&req, Some(&never_llm))
        .await
        .expect("atmospheric continuation turn completes with 0 LLM calls");
    assert_eq!(never_llm.call_count.load(Ordering::SeqCst), 0);
    assert!(!res.trace.agent_zero_hit_rescue);

    // Positive counterpart: when the current turn's active-only text genuinely achieves >= 0.30
    // cosine (`0.33`), `ZeroHitRescue` MUST still wake.
    let genuine_req = PlannedWorldContextRequest {
        user_input: "接着，我凝视窗外的绯色月光".to_string(),
        ..req
    };
    let genuine_signals = build_query_signals(&genuine_req);
    assert_eq!(genuine_signals.turn_mode, TurnContinuityMode::Continuation);
    let mut genuine_trace = WorldCompilerTurnTrace::default();
    let genuine_state = retrieve_and_score_candidates(
        &service,
        &genuine_req,
        &book_names,
        &book_scope_by_name,
        &genuine_signals,
        2500,
        &mut genuine_trace,
    )
    .await
    .unwrap()
    .expect("expected retrieved state for genuine active-turn match");
    assert!(
        genuine_state.max_active_turn_raw_vector_score >= 0.30,
        "genuine active-turn semantic match must record active score >= 0.30 (got {})",
        genuine_state.max_active_turn_raw_vector_score
    );
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &genuine_req,
            &genuine_state,
            &book_scope_by_name,
            &genuine_signals,
            2500,
            &genuine_trace,
        ),
        super::LocalSufficiencyDecision::ZeroHitRescue
    );
}

type RecordedDependencyQuery = (Vec<(String, i64)>, usize);

struct RecordingDepsWorldCompilerRepo {
    inner: Arc<StubWorldCompilerRepo>,
    recorded_queries: Arc<Mutex<Vec<RecordedDependencyQuery>>>,
}

#[async_trait]
impl WorldCompilerRepository for RecordingDepsWorldCompilerRepo {
    async fn list_compiled_entries(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledEntryRecord>, DomainError> {
        self.inner.list_compiled_entries(book_names).await
    }
    async fn list_compiled_units(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledUnit>, DomainError> {
        self.inner.list_compiled_units(book_names).await
    }
    async fn get_compiled_unit(&self, unit_id: &str) -> Result<Option<CompiledUnit>, DomainError> {
        self.inner.get_compiled_unit(unit_id).await
    }
    async fn list_compiled_triples(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledTriple>, DomainError> {
        self.inner.list_compiled_triples(book_names).await
    }
    async fn list_book_manifests(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledBookManifest>, DomainError> {
        self.inner.list_book_manifests(book_names).await
    }
    async fn upsert_compiled_entry_bundle(
        &self,
        bundle: CompiledEntryBundle,
    ) -> Result<(), DomainError> {
        self.inner.upsert_compiled_entry_bundle(bundle).await
    }
    async fn upsert_compiled_book_bundles(
        &self,
        bundles: Vec<CompiledEntryBundle>,
        manifest: Option<CompiledBookManifest>,
    ) -> Result<(), DomainError> {
        self.inner
            .upsert_compiled_book_bundles(bundles, manifest)
            .await
    }
    async fn prune_stale_book_ir(
        &self,
        book_name: &str,
        live_entries: &[(i64, String)],
    ) -> Result<usize, DomainError> {
        self.inner
            .prune_stale_book_ir(book_name, live_entries)
            .await
    }
    async fn publish_compiled_book_snapshot(
        &self,
        book_name: &str,
        expected_book_revision: Option<i64>,
        live_entries: &[(i64, String)],
        bundles: Vec<CompiledEntryBundle>,
        manifest: BookManifestUpdate,
    ) -> Result<usize, DomainError> {
        self.inner
            .publish_compiled_book_snapshot(
                book_name,
                expected_book_revision,
                live_entries,
                bundles,
                manifest,
            )
            .await
    }
    async fn delete_book_ir(&self, book_name: &str) -> Result<(), DomainError> {
        self.inner.delete_book_ir(book_name).await
    }
    async fn search_units_fts(
        &self,
        query: &str,
        book_names: &[String],
        limit: usize,
    ) -> Result<Vec<CompiledUnitFtsHit>, DomainError> {
        self.inner.search_units_fts(query, book_names, limit).await
    }
    async fn list_compiled_units_for_entries(
        &self,
        keys: &[(String, i64)],
    ) -> Result<Vec<CompiledUnit>, DomainError> {
        self.inner.list_compiled_units_for_entries(keys).await
    }
    async fn list_compiled_entries_for_keys(
        &self,
        keys: &[(String, i64)],
    ) -> Result<Vec<CompiledEntryRecord>, DomainError> {
        self.inner.list_compiled_entries_for_keys(keys).await
    }
    async fn replace_book_semantic_graph(
        &self,
        book_name: &str,
        expected_book_revision: Option<i64>,
        aliases: Vec<CompiledEntityAlias>,
        dependencies: Vec<CompiledDependencyEdge>,
    ) -> Result<(), DomainError> {
        self.inner
            .replace_book_semantic_graph(book_name, expected_book_revision, aliases, dependencies)
            .await
    }
    async fn replace_book_semantic_graph_with_state(
        &self,
        book_name: &str,
        expected_book_revision: Option<i64>,
        expected_graph_generation: Option<i64>,
        aliases: Vec<CompiledEntityAlias>,
        dependencies: Vec<CompiledDependencyEdge>,
        graph_state: tt_domain::models::world_info::compiler::CompiledBookGraphState,
    ) -> Result<i64, DomainError> {
        self.inner
            .replace_book_semantic_graph_with_state(
                book_name,
                expected_book_revision,
                expected_graph_generation,
                aliases,
                dependencies,
                graph_state,
            )
            .await
    }
    async fn list_book_graph_states(
        &self,
        book_names: &[String],
    ) -> Result<Vec<tt_domain::models::world_info::compiler::CompiledBookGraphState>, DomainError>
    {
        self.inner.list_book_graph_states(book_names).await
    }
    async fn list_compiled_entity_aliases(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledEntityAlias>, DomainError> {
        self.inner.list_compiled_entity_aliases(book_names).await
    }
    async fn list_compiled_dependencies(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
        self.inner.list_compiled_dependencies(book_names).await
    }
    async fn list_compiled_dependencies_for_sources(
        &self,
        source_keys: &[(String, i64)],
        limit: usize,
    ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
        self.recorded_queries
            .lock()
            .await
            .push((source_keys.to_vec(), limit));
        self.inner
            .list_compiled_dependencies_for_sources(source_keys, limit)
            .await
    }
    async fn replace_book_scoped_semantic_graph(
        &self,
        book_name: &str,
        cas: &ScopedSemanticGraphCas,
        aliases: Option<Vec<CompiledEntityAlias>>,
        intra_dependencies: Option<Vec<CompiledDependencyEdge>>,
        cross_dependencies: Vec<CompiledDependencyEdge>,
        scope_view: CompiledBookScopeView,
        book_graph_state: Option<tt_domain::models::world_info::compiler::CompiledBookGraphState>,
    ) -> Result<i64, DomainError> {
        self.inner
            .replace_book_scoped_semantic_graph(
                book_name,
                cas,
                aliases,
                intra_dependencies,
                cross_dependencies,
                scope_view,
                book_graph_state,
            )
            .await
    }
    async fn list_book_scope_views(
        &self,
        book_names: &[String],
        scope_hash: &str,
    ) -> Result<Vec<CompiledBookScopeView>, DomainError> {
        self.inner
            .list_book_scope_views(book_names, scope_hash)
            .await
    }
    async fn list_all_book_scope_views_referencing(
        &self,
        referenced_books: &[String],
    ) -> Result<Vec<CompiledBookScopeView>, DomainError> {
        self.inner
            .list_all_book_scope_views_referencing(referenced_books)
            .await
    }
    async fn invalidate_book_scope_views_referencing(
        &self,
        referenced_books: &[String],
    ) -> Result<usize, DomainError> {
        self.inner
            .invalidate_book_scope_views_referencing(referenced_books)
            .await
    }
    async fn touch_book_scope_views(
        &self,
        book_names: &[String],
        scope_hash: &str,
        now_ms: i64,
    ) -> Result<(), DomainError> {
        self.inner
            .touch_book_scope_views(book_names, scope_hash, now_ms)
            .await
    }
    async fn list_compiled_dependencies_in_scope(
        &self,
        book_names: &[String],
        scope_hash: &str,
    ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
        self.inner
            .list_compiled_dependencies_in_scope(book_names, scope_hash)
            .await
    }
    async fn list_compiled_dependencies_for_sources_in_scope(
        &self,
        source_keys: &[(String, i64)],
        source_unit_ids: Option<&[(String, i64, String)]>,
        scope_hash: &str,
        limit: usize,
    ) -> Result<Vec<CompiledDependencyEdge>, DomainError> {
        self.recorded_queries
            .lock()
            .await
            .push((source_keys.to_vec(), limit));
        self.inner
            .list_compiled_dependencies_for_sources_in_scope(
                source_keys,
                source_unit_ids,
                scope_hash,
                limit,
            )
            .await
    }
}

#[tokio::test]
async fn closure_truncation_probe_detects_valid_17th_edge_past_16_invalid_edges_and_fails_closed_on_saturation()
 {
    use super::super::closure::{
        CLOSURE_HOP_INITIAL_LIMIT, CLOSURE_HOP_MAX_SCAN_LIMIT, CLOSURE_PROBE_INITIAL_LIMIT,
        CLOSURE_PROBE_MAX_SCAN_LIMIT,
    };

    let book = "探针饱和截断书";
    let out_of_scope_book = "未挂载外域书";
    let mut entries = vec![
        make_entry(
            book,
            0,
            "星核主锚",
            &["星核主锚"],
            "星核主锚是零跳起点青铜刻盘（SAT_NODE_00）。",
            false,
            false,
        ),
        make_entry(
            book,
            1,
            "潮汐游标",
            &["潮汐游标"],
            "潮汐游标记录第一跳潮位变化（SAT_NODE_01）。",
            false,
            false,
        ),
        make_entry(
            book,
            2,
            "银霜轮盘",
            &["银霜轮盘"],
            "银霜轮盘维持第二跳星轨偏移（SAT_NODE_02）。",
            false,
            false,
        ),
        make_entry(
            book,
            3,
            "琥珀罗盘",
            &["琥珀罗盘"],
            "琥珀罗盘指向第三跳深谷钟塔（SAT_NODE_03）。",
            false,
            false,
        ),
        make_entry(
            book,
            4,
            "黑曜方尖碑",
            &["黑曜方尖碑"],
            "黑曜方尖碑是第四跳边界石碑（SAT_NODE_04）。",
            false,
            false,
        ),
        make_entry(
            book,
            5,
            "极昼秘钥",
            &["极昼秘钥"],
            "极昼秘钥是藏在第17条边之后的真实后继（SAT_NODE_05）。",
            false,
            false,
        ),
    ];

    for uid in 101..=104 {
        let mut disabled = make_entry(
            book,
            uid,
            &format!("封存禁用条目{uid}"),
            &[&format!("封存禁用条目{uid}")],
            &format!("已禁用的失效目标（DISABLED_{uid}）。"),
            false,
            false,
        );
        disabled.disabled = true;
        entries.push(disabled);
    }
    for uid in 201..=204 {
        let mut ineligible = make_entry(
            book,
            uid,
            &format!("零概率失格条目{uid}"),
            &[&format!("零概率失格条目{uid}")],
            &format!("概率门为零的运行时失格目标（INELIGIBLE_{uid}）。"),
            false,
            false,
        );
        ineligible.use_probability = true;
        ineligible.probability = 0;
        entries.push(ineligible);
    }

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo.put_book(book, 1, entries).await;
    let inner_repo = Arc::new(StubWorldCompilerRepo::default());
    let recorded_queries = Arc::new(Mutex::new(Vec::<RecordedDependencyQuery>::new()));
    let compiler_repo = Arc::new(RecordingDepsWorldCompilerRepo {
        inner: Arc::clone(&inner_repo),
        recorded_queries: Arc::clone(&recorded_queries),
    });
    let service = WorldCompilerService::new(info_repo, compiler_repo);
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let mut unit_ids = HashMap::<i64, String>::new();
    for uid in 0..=5 {
        let unit_id = inner_repo
            .list_compiled_units_for_entries(&[(book.to_string(), uid)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();
        unit_ids.insert(uid, unit_id);
    }

    let make_edge =
        |src_uid: i64, target_book: &str, target_uid: i64, confidence: f32, mention: &str| {
            CompiledDependencyEdge {
                source_book: book.to_string(),
                source_uid: src_uid,
                source_unit_id: unit_ids[&src_uid].clone(),
                target_book: target_book.to_string(),
                target_uid,
                target_unit_id: String::new(),
                relation: DependencyRelation::References,
                polarity: DependencyPolarity::Positive,
                confidence,
                activation_confidence: 0.90,
                activation_condition: String::new(),
                resolution_source: EdgeResolutionSource::SemanticVector,
                matched_mention: mention.to_string(),
            }
        };

    let base_chain = || {
        vec![
            make_edge(0, book, 1, 0.90, "第一跳"),
            make_edge(1, book, 2, 0.90, "第二跳"),
            make_edge(2, book, 3, 0.90, "第三跳"),
            make_edge(3, book, 4, 0.90, "第四跳"),
        ]
    };

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "我仔细观察星核主锚上的刻度。".to_string(),
        token_budget: 4000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };
    let book_names = ordered_unique_book_names(&req.scoped_books);
    let book_scope = build_book_scope_by_name(&req.scoped_books);
    let signals = build_query_signals(&req);

    // Case 1 (Exact Codex R2 Counter-Example): 4-hop chain (0 -> 1 -> 2 -> 3 -> 4), where Hop 4
    // (`uid = 4`) has 17 outbound edges: edges 1..=16 (conf 0.95) point to visited / disabled /
    // runtime-ineligible / out-of-scope targets, and edge #17 (conf 0.85) points to valid `uid = 5`.
    let mut edges_17 = base_chain();
    for visited_uid in 0..=3 {
        edges_17.push(make_edge(
            4,
            book,
            visited_uid,
            0.95,
            &format!("已访{visited_uid}"),
        ));
    }
    for disabled_uid in 101..=104 {
        edges_17.push(make_edge(
            4,
            book,
            disabled_uid,
            0.95,
            &format!("禁用{disabled_uid}"),
        ));
    }
    for ineligible_uid in 201..=204 {
        edges_17.push(make_edge(
            4,
            book,
            ineligible_uid,
            0.95,
            &format!("失格{ineligible_uid}"),
        ));
    }
    for oos_uid in 1..=4 {
        edges_17.push(make_edge(
            4,
            out_of_scope_book,
            oos_uid,
            0.95,
            &format!("外域{oos_uid}"),
        ));
    }
    edges_17.push(make_edge(4, book, 5, 0.85, "第十七条有效边"));
    assert_eq!(
        edges_17.iter().filter(|e| e.source_uid == 4).count(),
        CLOSURE_PROBE_INITIAL_LIMIT + 1
    );

    inner_repo
        .replace_book_semantic_graph(book, None, Vec::new(), edges_17)
        .await
        .unwrap();
    recorded_queries.lock().await.clear();

    let mut trace_17 = WorldCompilerTurnTrace::default();
    let state_17 = retrieve_and_score_candidates(
        &service,
        &req,
        &book_names,
        &book_scope,
        &signals,
        4000,
        &mut trace_17,
    )
    .await
    .unwrap()
    .expect("expected retrieved state for 17-edge probe case");

    assert_eq!(trace_17.dependency_closure_hops, 4);
    assert_eq!(trace_17.dependency_closure_entries_added, 4);
    assert!(
        state_17.closure_truncated,
        "17th valid edge past 16 invalid edges must set closure_truncated = true"
    );
    assert_eq!(state_17.uncertain_dependency_hints.len(), 1);
    assert_eq!(state_17.uncertain_dependency_hints[0].edge.target_uid, 5);
    assert_eq!(
        state_17.uncertain_dependency_hints[0].reason,
        "depth_truncated"
    );
    let probe_limits_17: Vec<usize> = recorded_queries
        .lock()
        .await
        .iter()
        .filter(|(keys, _)| keys.as_slice() == [(book.to_string(), 4)])
        .map(|(_, limit)| *limit)
        .collect();
    assert_eq!(
        probe_limits_17,
        vec![
            CLOSURE_PROBE_INITIAL_LIMIT + 1,
            CLOSURE_PROBE_INITIAL_LIMIT * 2 + 1
        ],
        "probe must detect LIMIT + 1 saturation at 16 and double to 32"
    );
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &req,
            &state_17,
            &book_scope,
            &signals,
            4000,
            &trace_17,
        ),
        super::LocalSufficiencyDecision::InvokeAgent,
        "probe detecting 17th valid edge must wake Agent (never local_dependency_closure_complete)"
    );

    // Case 2 (Fail-Closed Beyond Max Scan Budget): Hop 4 has `CLOSURE_PROBE_MAX_SCAN_LIMIT + 5`
    // (133) outbound edges where the top 128 are visited/disabled/ineligible/out-of-scope and
    // edge #133 is valid `uid = 5` beyond the 128 cap.
    let mut edges_133 = base_chain();
    for visited_uid in 0..=3 {
        edges_133.push(make_edge(
            4,
            book,
            visited_uid,
            0.95,
            &format!("已访{visited_uid}"),
        ));
    }
    for disabled_uid in 101..=104 {
        edges_133.push(make_edge(
            4,
            book,
            disabled_uid,
            0.95,
            &format!("禁用{disabled_uid}"),
        ));
    }
    for ineligible_uid in 201..=204 {
        edges_133.push(make_edge(
            4,
            book,
            ineligible_uid,
            0.95,
            &format!("失格{ineligible_uid}"),
        ));
    }
    for oos_uid in 1..=(CLOSURE_PROBE_MAX_SCAN_LIMIT as i64 - 12) {
        edges_133.push(make_edge(
            4,
            out_of_scope_book,
            oos_uid,
            0.95,
            &format!("外域{oos_uid}"),
        ));
    }
    for extra_oos_uid in 1001..=1004 {
        edges_133.push(make_edge(
            4,
            out_of_scope_book,
            extra_oos_uid,
            0.90,
            &format!("越界外域{extra_oos_uid}"),
        ));
    }
    edges_133.push(make_edge(4, book, 5, 0.85, "第133条越界有效边"));
    assert_eq!(
        edges_133.iter().filter(|e| e.source_uid == 4).count(),
        CLOSURE_PROBE_MAX_SCAN_LIMIT + 5
    );

    inner_repo
        .replace_book_semantic_graph(book, None, Vec::new(), edges_133)
        .await
        .unwrap();
    recorded_queries.lock().await.clear();

    let mut trace_133 = WorldCompilerTurnTrace::default();
    let state_133 = retrieve_and_score_candidates(
        &service,
        &req,
        &book_names,
        &book_scope,
        &signals,
        4000,
        &mut trace_133,
    )
    .await
    .unwrap()
    .expect("expected retrieved state for 133-edge saturated probe case");

    assert!(
        state_133.closure_truncated,
        "probe exhausting CLOSURE_PROBE_MAX_SCAN_LIMIT while saturated must fail closed"
    );
    assert!(
        trace_133
            .diagnostics
            .iter()
            .any(|d| d == "closure: probe_scan_saturated"),
        "expected probe_scan_saturated diagnostic, got: {:?}",
        trace_133.diagnostics
    );
    let probe_limits_133: Vec<usize> = recorded_queries
        .lock()
        .await
        .iter()
        .filter(|(keys, _)| keys.as_slice() == [(book.to_string(), 4)])
        .map(|(_, limit)| *limit)
        .collect();
    assert_eq!(
        probe_limits_133,
        vec![17, 33, 65, CLOSURE_PROBE_MAX_SCAN_LIMIT + 1],
        "probe must double 16 -> 32 -> 64 -> 128 before failing closed"
    );
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &req,
            &state_133,
            &book_scope,
            &signals,
            4000,
            &trace_133,
        ),
        super::LocalSufficiencyDecision::InvokeAgent,
        "fail-closed saturated probe must return InvokeAgent"
    );

    // Case 3 (Positive Control): 4-hop chain where Hop 4 has ONLY 5 visited/disabled edges
    // (strictly below `CLOSURE_PROBE_INITIAL_LIMIT`, not saturated) -> closure stays complete.
    let mut edges_5 = base_chain();
    for visited_uid in 1..=3 {
        edges_5.push(make_edge(
            4,
            book,
            visited_uid,
            0.95,
            &format!("已访{visited_uid}"),
        ));
    }
    for disabled_uid in 101..=102 {
        edges_5.push(make_edge(
            4,
            book,
            disabled_uid,
            0.95,
            &format!("禁用{disabled_uid}"),
        ));
    }
    inner_repo
        .replace_book_semantic_graph(book, None, Vec::new(), edges_5)
        .await
        .unwrap();
    recorded_queries.lock().await.clear();

    let mut trace_5 = WorldCompilerTurnTrace::default();
    let state_5 = retrieve_and_score_candidates(
        &service,
        &req,
        &book_names,
        &book_scope,
        &signals,
        4000,
        &mut trace_5,
    )
    .await
    .unwrap()
    .expect("expected retrieved state for 5-edge positive control");

    assert!(!state_5.closure_truncated);
    assert!(state_5.uncertain_dependency_hints.is_empty());
    let probe_limits_5: Vec<usize> = recorded_queries
        .lock()
        .await
        .iter()
        .filter(|(keys, _)| keys.as_slice() == [(book.to_string(), 4)])
        .map(|(_, limit)| *limit)
        .collect();
    assert_eq!(
        probe_limits_5,
        vec![CLOSURE_PROBE_INITIAL_LIMIT + 1],
        "unsaturated 5-edge probe must finish in a single LIMIT + 1 query"
    );
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &req,
            &state_5,
            &book_scope,
            &signals,
            4000,
            &trace_5,
        ),
        super::LocalSufficiencyDecision::Sufficient("local_dependency_closure_complete")
    );

    // Case 4a (Normal BFS Hop Expansion): Hop 1 (`uid = 0`) has 65 outbound edges where the top
    // 64 are disabled/ineligible/out-of-scope and edge #65 points to valid `uid = 1`.
    let mut hop_edges_65 = Vec::new();
    for disabled_uid in 101..=104 {
        hop_edges_65.push(make_edge(
            0,
            book,
            disabled_uid,
            0.95,
            &format!("跳禁用{disabled_uid}"),
        ));
    }
    for ineligible_uid in 201..=204 {
        hop_edges_65.push(make_edge(
            0,
            book,
            ineligible_uid,
            0.95,
            &format!("跳失格{ineligible_uid}"),
        ));
    }
    for oos_uid in 1..=(CLOSURE_HOP_INITIAL_LIMIT as i64 - 8) {
        hop_edges_65.push(make_edge(
            0,
            out_of_scope_book,
            oos_uid,
            0.95,
            &format!("跳外域{oos_uid}"),
        ));
    }
    hop_edges_65.push(make_edge(0, book, 1, 0.85, "第65条有效边"));
    assert_eq!(hop_edges_65.len(), CLOSURE_HOP_INITIAL_LIMIT + 1);

    inner_repo
        .replace_book_semantic_graph(book, None, Vec::new(), hop_edges_65)
        .await
        .unwrap();
    recorded_queries.lock().await.clear();

    let mut trace_hop_65 = WorldCompilerTurnTrace::default();
    let state_hop_65 = retrieve_and_score_candidates(
        &service,
        &req,
        &book_names,
        &book_scope,
        &signals,
        4000,
        &mut trace_hop_65,
    )
    .await
    .unwrap()
    .expect("expected retrieved state for 65-edge BFS hop expansion");

    assert!(
        state_hop_65
            .closure_added_entries
            .contains(&(book.to_string(), 1)),
        "normal BFS hop must expand past 64 invalid edges to admit edge #65 (uid = 1)"
    );
    assert!(!state_hop_65.closure_truncated);
    let hop_limits_65: Vec<usize> = recorded_queries
        .lock()
        .await
        .iter()
        .filter(|(keys, _)| keys.as_slice() == [(book.to_string(), 0)])
        .map(|(_, limit)| *limit)
        .collect();
    assert_eq!(
        hop_limits_65,
        vec![
            CLOSURE_HOP_INITIAL_LIMIT + 1,
            CLOSURE_HOP_INITIAL_LIMIT * 2 + 1
        ],
        "normal BFS hop must detect LIMIT + 1 saturation at 64 and double to 128"
    );
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &req,
            &state_hop_65,
            &book_scope,
            &signals,
            4000,
            &trace_hop_65,
        ),
        super::LocalSufficiencyDecision::Sufficient("local_dependency_closure_complete")
    );

    // Case 4b (Normal BFS Hop Fail-Closed Beyond Max Scan Budget): Hop 1 (`uid = 0`) has
    // `CLOSURE_HOP_MAX_SCAN_LIMIT + 5` (261) edges where the top 256 are invalid and edge #261
    // points to valid `uid = 1` beyond the 256 scan cap.
    let mut hop_edges_261 = Vec::new();
    for disabled_uid in 101..=104 {
        hop_edges_261.push(make_edge(
            0,
            book,
            disabled_uid,
            0.95,
            &format!("跳禁用{disabled_uid}"),
        ));
    }
    for ineligible_uid in 201..=204 {
        hop_edges_261.push(make_edge(
            0,
            book,
            ineligible_uid,
            0.95,
            &format!("跳失格{ineligible_uid}"),
        ));
    }
    for oos_uid in 1..=(CLOSURE_HOP_MAX_SCAN_LIMIT as i64 - 8) {
        hop_edges_261.push(make_edge(
            0,
            out_of_scope_book,
            oos_uid,
            0.95,
            &format!("跳外域{oos_uid}"),
        ));
    }
    for extra_oos_uid in 2001..=2004 {
        hop_edges_261.push(make_edge(
            0,
            out_of_scope_book,
            extra_oos_uid,
            0.90,
            &format!("跳越界外域{extra_oos_uid}"),
        ));
    }
    hop_edges_261.push(make_edge(0, book, 1, 0.85, "第261条越界有效边"));
    assert_eq!(hop_edges_261.len(), CLOSURE_HOP_MAX_SCAN_LIMIT + 5);

    inner_repo
        .replace_book_semantic_graph(book, None, Vec::new(), hop_edges_261)
        .await
        .unwrap();
    recorded_queries.lock().await.clear();

    let mut trace_hop_261 = WorldCompilerTurnTrace::default();
    let state_hop_261 = retrieve_and_score_candidates(
        &service,
        &req,
        &book_names,
        &book_scope,
        &signals,
        4000,
        &mut trace_hop_261,
    )
    .await
    .unwrap()
    .expect("expected retrieved state for 261-edge saturated BFS hop");

    assert!(
        state_hop_261.closure_truncated,
        "BFS hop saturating CLOSURE_HOP_MAX_SCAN_LIMIT must fail closed"
    );
    assert!(
        trace_hop_261
            .diagnostics
            .iter()
            .any(|d| d == "closure: hop_scan_saturated"),
        "expected hop_scan_saturated diagnostic, got: {:?}",
        trace_hop_261.diagnostics
    );
    let hop_limits_261: Vec<usize> = recorded_queries
        .lock()
        .await
        .iter()
        .filter(|(keys, _)| keys.as_slice() == [(book.to_string(), 0)])
        .map(|(_, limit)| *limit)
        .collect();
    assert_eq!(
        hop_limits_261,
        vec![65, 129, CLOSURE_HOP_MAX_SCAN_LIMIT + 1],
        "BFS hop must double 64 -> 128 -> 256 before failing closed"
    );
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &req,
            &state_hop_261,
            &book_scope,
            &signals,
            4000,
            &trace_hop_261,
        ),
        super::LocalSufficiencyDecision::InvokeAgent,
        "fail-closed saturated BFS hop must return InvokeAgent"
    );
}

#[tokio::test]
async fn v12_mega_entry_source_unit_isolation_prevents_unadmitted_weapon_leakage() {
    let book = "源单元隔离兵器书";
    let weapon_specs: [(&str, &str); 15] = [
        (
            "银匕",
            "银匕是巡夜学徒常用的轻便短刃，编号 WEAPON_SILVER_U00。",
        ),
        ("青铜矛", "青铜矛多配发给港口守卫，编号 WEAPON_SPEAR_U01。"),
        ("黑铁战斧", "黑铁战斧用于破甲劈砍，编号 WEAPON_AXE_U02。"),
        ("紫杉长弓", "紫杉长弓射程稳定，编号 WEAPON_BOW_U03。"),
        ("乌木法杖", "乌木法杖导魔平顺，编号 WEAPON_STAFF_U04。"),
        ("灰钢短剑", "灰钢短剑适合近身格挡，编号 WEAPON_SHORT_U05。"),
        (
            "铜柄匕首",
            "铜柄匕首常见于商队护卫，编号 WEAPON_KNIFE_U06。",
        ),
        ("双刃戟", "双刃戟常驻北城门卫队，编号 WEAPON_HALBERD_U07。"),
        ("精钢长枪", "精钢长枪用于骑兵冲锋，编号 WEAPON_LANCE_U08。"),
        ("秘银细剑", "秘银细剑轻盈迅捷，编号 WEAPON_RAPIER_U09。"),
        ("白蜡木弩", "白蜡木弩装填便捷，编号 WEAPON_XBOW_U10。"),
        ("链枷", "链枷擅长击碎盾牌，编号 WEAPON_FLAIL_U11。"),
        ("弯月镰", "弯月镰多用于收割草药，编号 WEAPON_SICKLE_U12。"),
        (
            "寒铁重锤",
            "寒铁重锤由北方铁匠打造，编号 WEAPON_HAMMER_U13。",
        ),
        (
            "赤色长剑",
            "赤色长剑唯有在【月蚀仪式】启动时才会唤醒禁忌火焰，编号 WEAPON_CRIMSON_U14。",
        ),
    ];

    let mut mega_content = String::new();
    let mut spans = Vec::<(usize, usize, String, String)>::with_capacity(weapon_specs.len());
    for (title, body) in weapon_specs {
        if !mega_content.is_empty() {
            mega_content.push('\n');
        }
        let start = mega_content.len();
        mega_content.push_str(body);
        let end = mega_content.len();
        spans.push((start, end, title.to_string(), body.to_string()));
    }

    let weapons_entry = make_entry(
        book,
        1,
        "帝国兵器图鉴",
        &["银匕"],
        &mega_content,
        false,
        false,
    );
    let eclipse_entry = make_entry(
        book,
        2,
        "月蚀仪式",
        &["月蚀仪式"],
        "月蚀仪式是绯红教会最深层的午夜禁仪（ECLIPSE_LEAK_FORBIDDEN_02）。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo
        .put_book(book, 1, vec![weapons_entry, eclipse_entry])
        .await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    // Replace Entry 1's compiled bundle with exact 15 byte-accurate weapon units (`u00:银匕` .. `u14:赤色长剑`).
    let entry1_rec = compiler_repo
        .list_compiled_entries_for_keys(&[(book.to_string(), 1)])
        .await
        .unwrap()
        .into_iter()
        .next()
        .expect("compiled entry 1");
    let weapon_units: Vec<CompiledUnit> = spans
        .into_iter()
        .enumerate()
        .map(|(idx, (byte_start, byte_end, title, body))| CompiledUnit {
            unit_id: format!("{book}#1#u{idx:02}:{title}"),
            book_name: book.to_string(),
            uid: 1,
            content_sha256: entry1_rec.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: format!("item_{idx:02}"),
            domain_slot: "entity:lore".to_string(),
            exclusive_group: String::new(),
            title: title.clone(),
            compact_text: body.clone(),
            activation_condition: String::new(),
            termination_condition: String::new(),
            trigger_intents: vec![title],
            byte_start,
            byte_end,
            token_count: estimate_tokens_fast(&body).max(1),
            requires_runtime_eval: false,
        })
        .collect();
    let u00_id = weapon_units[0].unit_id.clone();
    let u14_id = weapon_units[14].unit_id.clone();
    compiler_repo
        .upsert_compiled_entry_bundle(CompiledEntryBundle {
            entry: entry1_rec,
            units: weapon_units,
            triples: Vec::new(),
        })
        .await
        .unwrap();

    let eclipse_unit_id = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 2)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();

    // Only unadmitted `u14:赤色长剑` links to `月蚀仪式`; `u00:银匕` has ZERO outbound edges.
    compiler_repo
        .replace_book_semantic_graph(
            book,
            None,
            Vec::new(),
            vec![CompiledDependencyEdge {
                source_book: book.to_string(),
                source_uid: 1,
                source_unit_id: u14_id.clone(),
                target_book: book.to_string(),
                target_uid: 2,
                target_unit_id: eclipse_unit_id,
                relation: DependencyRelation::Triggers,
                polarity: DependencyPolarity::Positive,
                confidence: 0.96,
                activation_confidence: 0.95,
                activation_condition: String::new(),
                resolution_source: EdgeResolutionSource::ExactAlias,
                matched_mention: "月蚀仪式".to_string(),
            }],
        )
        .await
        .unwrap();

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "我抽出腰间的银匕擦拭刀锋。".to_string(),
        token_budget: 3000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };
    let book_names = ordered_unique_book_names(&req.scoped_books);
    let book_scope = build_book_scope_by_name(&req.scoped_books);
    let signals = build_query_signals(&req);
    let mut inspect_trace = WorldCompilerTurnTrace::default();
    let inspect_state = retrieve_and_score_candidates(
        &service,
        &req,
        &book_names,
        &book_scope,
        &signals,
        3000,
        &mut inspect_trace,
    )
    .await
    .unwrap()
    .expect("expected retrieved state");

    assert!(
        inspect_state
            .candidate_slate
            .iter()
            .any(|c| c.unit.unit_id == u00_id),
        "u00:银匕 must be seeded in candidate_slate"
    );
    assert!(
        !inspect_state
            .candidate_slate
            .iter()
            .any(|c| c.unit.unit_id == u14_id),
        "u14:赤色长剑 must NOT be seeded in candidate_slate"
    );
    assert!(
        !inspect_state
            .candidate_slate
            .iter()
            .any(|c| c.unit.uid == 2),
        "月蚀仪式 must NEVER leak from unadmitted sibling unit u14"
    );
    assert_eq!(inspect_trace.dependency_closure_entries_added, 0);
    assert_eq!(inspect_trace.dependency_closure_hops, 0);
    assert!(!inspect_state.closure_truncated);

    let never_llm = ScriptedAgentLlmClient::new(|step, _| {
        panic!("source-unit isolation turn must require 0 Agent calls (got step {step})")
    });
    let result = service
        .plan_world_context(&req, Some(&never_llm))
        .await
        .expect("isolated mega-entry turn succeeds with 0 Agent calls");

    assert_eq!(never_llm.call_count.load(Ordering::SeqCst), 0);
    assert!(result.trace.agent_skipped_sufficient);
    assert_eq!(result.trace.dependency_closure_entries_added, 0);
    assert_eq!(result.trace.dependency_closure_hops, 0);
    assert!(result.brief.text.contains("WEAPON_SILVER_U00"));
    assert!(
        !result.brief.text.contains("ECLIPSE_LEAK_FORBIDDEN_02"),
        "月蚀仪式 must never appear in brief:\n{}",
        result.brief.text
    );
    assert!(!result.admitted_entry_keys.contains(&(book.to_string(), 2)));
}

#[tokio::test]
async fn v12_unit_to_unit_target_precision_admits_only_referenced_unit_in_multi_unit_encyclopedia()
{
    let book = "单元精准跳转百科书";
    let sword_body = "赤色长剑剑格刻有古纹 SWORD_SEED_U14，唯有在【月蚀仪式】启动时才会点燃绯炎。";
    let sword_entry = make_entry(book, 1, "武器档案", &["赤色长剑"], sword_body, false, false);

    let ritual_u00_body =
        "月蚀仪式于满月掩影时咏唱，会唤醒受术者体内的【赤月血脉】（ECLIPSE_UNIT_U00）。";
    let ritual_u01_body = "净水祈祷用于澄澈井水并驱散旅途疲惫（WATER_PRAYER_FORBIDDEN_U01）。";
    let ritual_u02_body = "唤风咒仪可借来轻柔海风推动帆船前行（WIND_CHANT_FORBIDDEN_U02）。";
    let encyclopedia_content = format!("{ritual_u00_body}\n{ritual_u01_body}\n{ritual_u02_body}");
    let u00_start = 0usize;
    let u00_end = ritual_u00_body.len();
    let u01_start = u00_end + 1;
    let u01_end = u01_start + ritual_u01_body.len();
    let u02_start = u01_end + 1;
    let u02_end = u02_start + ritual_u02_body.len();

    let encyclopedia_entry = make_entry(
        book,
        2,
        "仪式百科",
        &["仪式百科"],
        &encyclopedia_content,
        false,
        false,
    );
    let bloodline_entry = make_entry(
        book,
        3,
        "赤月血脉",
        &["赤月血脉"],
        "赤月血脉苏醒时必须执行【血脉觉醒检定】（CRIMSON_BLOODLINE_03）。",
        false,
        false,
    );
    let check_entry = make_entry(
        book,
        4,
        "血脉觉醒检定",
        &["血脉觉醒检定"],
        "血脉觉醒检定：2d6 + 意志 >= 12，失败则陷入猩红狂躁（AWAKENING_CHECK_04）。",
        false,
        false,
    );
    let unrelated_shrine_entry = make_entry(
        book,
        5,
        "海神圣所",
        &["海神圣所"],
        "海神圣所是与净水祈祷相连的无关地点（UNRELATED_SHRINE_FORBIDDEN_05）。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo
        .put_book(
            book,
            1,
            vec![
                sword_entry,
                encyclopedia_entry,
                bloodline_entry,
                check_entry,
                unrelated_shrine_entry,
            ],
        )
        .await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    // Give Entry 1 unit `u14:赤色长剑` and Entry 2 three distinct encyclopedia units (`u00`, `u01`, `u02`).
    let entry1_rec = compiler_repo
        .list_compiled_entries_for_keys(&[(book.to_string(), 1)])
        .await
        .unwrap()
        .into_iter()
        .next()
        .expect("entry 1");
    let sword_unit_id = format!("{book}#1#u14:赤色长剑");
    compiler_repo
        .upsert_compiled_entry_bundle(CompiledEntryBundle {
            entry: entry1_rec.clone(),
            units: vec![CompiledUnit {
                unit_id: sword_unit_id.clone(),
                book_name: book.to_string(),
                uid: 1,
                content_sha256: entry1_rec.content_sha256,
                unit_kind: UnitKind::EntityFacet,
                facet: "item_14".to_string(),
                domain_slot: "entity:lore".to_string(),
                exclusive_group: String::new(),
                title: "赤色长剑".to_string(),
                compact_text: sword_body.to_string(),
                activation_condition: String::new(),
                termination_condition: String::new(),
                trigger_intents: vec!["赤色长剑".to_string()],
                byte_start: 0,
                byte_end: sword_body.len(),
                token_count: estimate_tokens_fast(sword_body).max(1),
                requires_runtime_eval: false,
            }],
            triples: Vec::new(),
        })
        .await
        .unwrap();

    let entry2_rec = compiler_repo
        .list_compiled_entries_for_keys(&[(book.to_string(), 2)])
        .await
        .unwrap()
        .into_iter()
        .next()
        .expect("entry 2");
    let ritual_u00_id = format!("{book}#2#u00:月蚀仪式");
    let ritual_u01_id = format!("{book}#2#u01:净水祈祷");
    let ritual_u02_id = format!("{book}#2#u02:唤风咒仪");
    compiler_repo
        .upsert_compiled_entry_bundle(CompiledEntryBundle {
            entry: entry2_rec.clone(),
            units: vec![
                CompiledUnit {
                    unit_id: ritual_u00_id.clone(),
                    book_name: book.to_string(),
                    uid: 2,
                    content_sha256: entry2_rec.content_sha256.clone(),
                    unit_kind: UnitKind::EntityFacet,
                    facet: "ritual_00".to_string(),
                    domain_slot: "entity:lore".to_string(),
                    exclusive_group: String::new(),
                    title: "月蚀仪式".to_string(),
                    compact_text: ritual_u00_body.to_string(),
                    activation_condition: String::new(),
                    termination_condition: String::new(),
                    trigger_intents: vec!["月蚀仪式".to_string()],
                    byte_start: u00_start,
                    byte_end: u00_end,
                    token_count: estimate_tokens_fast(ritual_u00_body).max(1),
                    requires_runtime_eval: false,
                },
                CompiledUnit {
                    unit_id: ritual_u01_id.clone(),
                    book_name: book.to_string(),
                    uid: 2,
                    content_sha256: entry2_rec.content_sha256.clone(),
                    unit_kind: UnitKind::EntityFacet,
                    facet: "ritual_01".to_string(),
                    domain_slot: "entity:lore".to_string(),
                    exclusive_group: String::new(),
                    title: "净水祈祷".to_string(),
                    compact_text: ritual_u01_body.to_string(),
                    activation_condition: String::new(),
                    termination_condition: String::new(),
                    trigger_intents: vec!["净水祈祷".to_string()],
                    byte_start: u01_start,
                    byte_end: u01_end,
                    token_count: estimate_tokens_fast(ritual_u01_body).max(1),
                    requires_runtime_eval: false,
                },
                CompiledUnit {
                    unit_id: ritual_u02_id.clone(),
                    book_name: book.to_string(),
                    uid: 2,
                    content_sha256: entry2_rec.content_sha256,
                    unit_kind: UnitKind::EntityFacet,
                    facet: "ritual_02".to_string(),
                    domain_slot: "entity:lore".to_string(),
                    exclusive_group: String::new(),
                    title: "唤风咒仪".to_string(),
                    compact_text: ritual_u02_body.to_string(),
                    activation_condition: String::new(),
                    termination_condition: String::new(),
                    trigger_intents: vec!["唤风咒仪".to_string()],
                    byte_start: u02_start,
                    byte_end: u02_end,
                    token_count: estimate_tokens_fast(ritual_u02_body).max(1),
                    requires_runtime_eval: false,
                },
            ],
            triples: Vec::new(),
        })
        .await
        .unwrap();

    let bloodline_unit_id = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 3)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let check_unit_id = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 4)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let shrine_unit_id = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 5)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();

    compiler_repo
        .replace_book_semantic_graph(
            book,
            None,
            Vec::new(),
            vec![
                CompiledDependencyEdge {
                    source_book: book.to_string(),
                    source_uid: 1,
                    source_unit_id: sword_unit_id,
                    target_book: book.to_string(),
                    target_uid: 2,
                    target_unit_id: ritual_u00_id.clone(),
                    relation: DependencyRelation::Triggers,
                    polarity: DependencyPolarity::Positive,
                    confidence: 0.96,
                    activation_confidence: 0.95,
                    activation_condition: String::new(),
                    resolution_source: EdgeResolutionSource::ExactAlias,
                    matched_mention: "月蚀仪式".to_string(),
                },
                CompiledDependencyEdge {
                    source_book: book.to_string(),
                    source_uid: 2,
                    source_unit_id: ritual_u00_id.clone(),
                    target_book: book.to_string(),
                    target_uid: 3,
                    target_unit_id: bloodline_unit_id.clone(),
                    relation: DependencyRelation::Triggers,
                    polarity: DependencyPolarity::Positive,
                    confidence: 0.95,
                    activation_confidence: 0.94,
                    activation_condition: String::new(),
                    resolution_source: EdgeResolutionSource::ExactAlias,
                    matched_mention: "赤月血脉".to_string(),
                },
                // Unadmitted sibling `u01:净水祈祷` has an outbound edge that MUST NOT fire!
                CompiledDependencyEdge {
                    source_book: book.to_string(),
                    source_uid: 2,
                    source_unit_id: ritual_u01_id.clone(),
                    target_book: book.to_string(),
                    target_uid: 5,
                    target_unit_id: shrine_unit_id,
                    relation: DependencyRelation::References,
                    polarity: DependencyPolarity::Positive,
                    confidence: 0.98,
                    activation_confidence: 0.98,
                    activation_condition: String::new(),
                    resolution_source: EdgeResolutionSource::ExactAlias,
                    matched_mention: "海神圣所".to_string(),
                },
                CompiledDependencyEdge {
                    source_book: book.to_string(),
                    source_uid: 3,
                    source_unit_id: bloodline_unit_id.clone(),
                    target_book: book.to_string(),
                    target_uid: 4,
                    target_unit_id: check_unit_id.clone(),
                    relation: DependencyRelation::Requires,
                    polarity: DependencyPolarity::Positive,
                    confidence: 0.94,
                    activation_confidence: 0.93,
                    activation_condition: String::new(),
                    resolution_source: EdgeResolutionSource::ExactAlias,
                    matched_mention: "血脉觉醒检定".to_string(),
                },
            ],
        )
        .await
        .unwrap();

    let never_llm = ScriptedAgentLlmClient::new(|step, _| {
        panic!("precise unit-to-unit closure chain must require 0 Agent calls (got step {step})")
    });
    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "我举起赤色长剑迎向月光。".to_string(),
        token_budget: 4000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };

    let result = service
        .plan_world_context(&req, Some(&never_llm))
        .await
        .expect("unit-to-unit precision closure succeeds with 0 Agent calls");

    assert_eq!(never_llm.call_count.load(Ordering::SeqCst), 0);
    assert!(result.trace.agent_skipped_sufficient);
    assert_eq!(
        result.trace.agent_skip_reason.as_deref(),
        Some("local_dependency_closure_complete")
    );
    assert_eq!(result.trace.dependency_closure_hops, 3);
    assert_eq!(result.trace.dependency_closure_entries_added, 3);

    // ONLY `u00:月蚀仪式` from Entry 2 is admitted; `u01:净水祈祷` and `u02:唤风咒仪` are excluded!
    assert!(result.brief.included_unit_ids.contains(&ritual_u00_id));
    assert!(result.brief.included_unit_ids.contains(&bloodline_unit_id));
    assert!(result.brief.included_unit_ids.contains(&check_unit_id));
    assert!(!result.brief.included_unit_ids.contains(&ritual_u01_id));
    assert!(!result.brief.included_unit_ids.contains(&ritual_u02_id));

    for expected in [
        "SWORD_SEED_U14",
        "ECLIPSE_UNIT_U00",
        "CRIMSON_BLOODLINE_03",
        "AWAKENING_CHECK_04",
    ] {
        assert!(
            result.brief.text.contains(expected),
            "expected `{expected}` in brief:\n{}",
            result.brief.text
        );
    }
    for forbidden in [
        "WATER_PRAYER_FORBIDDEN_U01",
        "WIND_CHANT_FORBIDDEN_U02",
        "UNRELATED_SHRINE_FORBIDDEN_05",
    ] {
        assert!(
            !result.brief.text.contains(forbidden),
            "forbidden sibling/unadmitted target `{forbidden}` leaked into brief:\n{}",
            result.brief.text
        );
    }
}

#[tokio::test]
async fn v12_negated_and_deprecated_edges_suppressed_with_zero_hops_and_zero_agent_calls() {
    let book = "否定废弃边抑制书";
    let seed = make_entry(
        book,
        1,
        "苍银怀表",
        &["苍银怀表"],
        "苍银怀表只是常规钟表（WATCH_SEED_01），与【深渊祭仪】毫无关系，现行规范已废弃【旧式血契】。",
        false,
        false,
    );
    let negated_target = make_entry(
        book,
        2,
        "深渊祭仪",
        &["深渊祭仪"],
        "深渊祭仪是绝不可被否定提及误触发的禁术（NEGATED_FORBIDDEN_02）。",
        false,
        false,
    );
    let deprecated_target = make_entry(
        book,
        3,
        "旧式血契",
        &["旧式血契"],
        "旧式血契已被新版律令废除（DEPRECATED_FORBIDDEN_03）。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo
        .put_book(book, 1, vec![seed, negated_target, deprecated_target])
        .await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let u1 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let u2 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 2)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let u3 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 3)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();

    compiler_repo
        .replace_book_semantic_graph(
            book,
            None,
            Vec::new(),
            vec![
                CompiledDependencyEdge {
                    source_book: book.to_string(),
                    source_uid: 1,
                    source_unit_id: u1.clone(),
                    target_book: book.to_string(),
                    target_uid: 2,
                    target_unit_id: u2,
                    relation: DependencyRelation::References,
                    polarity: DependencyPolarity::Negated,
                    confidence: 0.96,
                    activation_confidence: 0.05,
                    activation_condition: String::new(),
                    resolution_source: EdgeResolutionSource::ExactAlias,
                    matched_mention: "深渊祭仪".to_string(),
                },
                CompiledDependencyEdge {
                    source_book: book.to_string(),
                    source_uid: 1,
                    source_unit_id: u1,
                    target_book: book.to_string(),
                    target_uid: 3,
                    target_unit_id: u3,
                    relation: DependencyRelation::Supersedes,
                    polarity: DependencyPolarity::DeprecatedOrSuperseded,
                    confidence: 0.95,
                    activation_confidence: 0.05,
                    activation_condition: String::new(),
                    resolution_source: EdgeResolutionSource::ExactAlias,
                    matched_mention: "旧式血契".to_string(),
                },
            ],
        )
        .await
        .unwrap();

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "我打开苍银怀表的表盖核对时间。".to_string(),
        token_budget: 3000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };
    let book_names = ordered_unique_book_names(&req.scoped_books);
    let book_scope = build_book_scope_by_name(&req.scoped_books);
    let signals = build_query_signals(&req);
    let mut inspect_trace = WorldCompilerTurnTrace::default();
    let inspect_state = retrieve_and_score_candidates(
        &service,
        &req,
        &book_names,
        &book_scope,
        &signals,
        3000,
        &mut inspect_trace,
    )
    .await
    .unwrap()
    .expect("expected retrieved state");

    assert!(
        inspect_trace.dependency_closure_suppressed_edges >= 2,
        "expected >= 2 suppressed edges, got {}",
        inspect_trace.dependency_closure_suppressed_edges
    );
    assert_eq!(inspect_trace.dependency_closure_hops, 0);
    assert_eq!(inspect_trace.dependency_closure_entries_added, 0);
    assert_eq!(inspect_trace.uncertain_dependency_edges_count, 0);
    assert!(inspect_state.uncertain_dependency_hints.is_empty());
    assert!(!inspect_state.closure_truncated);
    assert!(
        inspect_trace
            .diagnostics
            .iter()
            .any(|d| d.contains("closure: suppressed_edge=")),
        "expected suppressed_edge diagnostic: {:?}",
        inspect_trace.diagnostics
    );

    let never_llm = ScriptedAgentLlmClient::new(|step, _| {
        panic!("suppressed negated/deprecated edges must require 0 Agent calls (got step {step})")
    });
    let result = service
        .plan_world_context(&req, Some(&never_llm))
        .await
        .expect("suppressed edge turn completes with 0 Agent calls");

    assert_eq!(never_llm.call_count.load(Ordering::SeqCst), 0);
    assert!(result.trace.agent_skipped_sufficient);
    assert_eq!(result.trace.dependency_closure_suppressed_edges, 2);
    assert_eq!(result.trace.dependency_closure_hops, 0);
    assert_eq!(result.trace.uncertain_dependency_edges_count, 0);
    assert!(result.brief.text.contains("WATCH_SEED_01"));
    assert!(!result.brief.text.contains("NEGATED_FORBIDDEN_02"));
    assert!(!result.brief.text.contains("DEPRECATED_FORBIDDEN_03"));
}

#[tokio::test]
async fn v12_conditional_uncertain_edge_deferred_to_agent_with_polarity_and_condition_hint() {
    let book = "条件触发不确定边书";
    let seed = make_entry(
        book,
        1,
        "月光石匣",
        &["月光石匣"],
        "月光石匣表面镶嵌着银月浮雕（COND_SEED_01）。",
        false,
        false,
    );
    let target = make_entry(
        book,
        2,
        "满月祭仪",
        &["满月祭仪"],
        "满月祭仪仅在满月之夜且处于祭坛时方可生效（COND_TARGET_02）。",
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo.put_book(book, 1, vec![seed, target]).await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let u1 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let u2 = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 2)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();

    compiler_repo
        .replace_book_semantic_graph(
            book,
            None,
            Vec::new(),
            vec![CompiledDependencyEdge {
                source_book: book.to_string(),
                source_uid: 1,
                source_unit_id: u1.clone(),
                target_book: book.to_string(),
                target_uid: 2,
                target_unit_id: u2.clone(),
                relation: DependencyRelation::Triggers,
                polarity: DependencyPolarity::Uncertain,
                confidence: 0.96,
                activation_confidence: 0.58,
                activation_condition: "仅在满月之夜且处于祭坛".to_string(),
                resolution_source: EdgeResolutionSource::ExactAlias,
                matched_mention: "满月祭仪".to_string(),
            }],
        )
        .await
        .unwrap();

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "我轻抚月光石匣上的银月浮雕。".to_string(),
        token_budget: 3000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };
    let book_names = ordered_unique_book_names(&req.scoped_books);
    let book_scope = build_book_scope_by_name(&req.scoped_books);
    let signals = build_query_signals(&req);
    let mut inspect_trace = WorldCompilerTurnTrace::default();
    let inspect_state = retrieve_and_score_candidates(
        &service,
        &req,
        &book_names,
        &book_scope,
        &signals,
        3000,
        &mut inspect_trace,
    )
    .await
    .unwrap()
    .expect("expected retrieved state");

    assert_eq!(inspect_trace.dependency_closure_entries_added, 0);
    assert_eq!(inspect_trace.dependency_closure_hops, 0);
    assert_eq!(inspect_trace.dependency_closure_suppressed_edges, 0);
    assert_eq!(inspect_trace.uncertain_dependency_edges_count, 1);
    assert_eq!(inspect_state.uncertain_dependency_hints.len(), 1);
    let hint = &inspect_state.uncertain_dependency_hints[0];
    assert_eq!(hint.edge.polarity, DependencyPolarity::Uncertain);
    assert!((hint.edge.activation_confidence - 0.58).abs() < 1e-5);
    assert_eq!(hint.edge.activation_condition, "仅在满月之夜且处于祭坛");
    assert_eq!(hint.edge.target_unit_id, u2);
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &req,
            &inspect_state,
            &book_scope,
            &signals,
            3000,
            &inspect_trace,
        ),
        super::LocalSufficiencyDecision::InvokeAgent
    );

    let u1_c = u1.clone();
    let mock_llm = ScriptedAgentLlmClient::new(move |step, _| {
        assert_eq!(step, 1);
        ok_resp(
            serde_json::json!({
                "action": "finish",
                "rejected_false_positives": [],
                "selected_world_facts": [u1_c],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [u1_c],
                "lookup_queries": [],
                "synthesized_craft_and_rules": null
            }),
            160,
            40,
        )
    });

    let result = service
        .plan_world_context(&req, Some(&mock_llm))
        .await
        .expect("conditional uncertain edge wakes Agent with enriched hint");

    assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 1);
    assert!(!result.trace.agent_skipped_sufficient);
    assert_eq!(result.trace.uncertain_dependency_edges_count, 1);

    let captured = mock_llm.captured_requests.lock().await;
    assert_eq!(captured.len(), 1);
    let step1_prompt = &captured[0].user_prompt;
    assert!(
        step1_prompt.contains("<uncertain_dependency_hints>")
            && step1_prompt.contains("polarity=uncertain")
            && step1_prompt.contains("entity_conf=0.96")
            && step1_prompt.contains("act_conf=0.58")
            && step1_prompt.contains("condition=\"仅在满月之夜且处于祭坛\"")
            && step1_prompt.contains(&format!("target_unit_id={u2}")),
        "Step 1 prompt must render enriched polarity/confidence/condition/target_unit_id hints:\n{step1_prompt}"
    );
}

#[tokio::test]
async fn codex_r1_p1_04_stale_target_unit_id_fails_closed_without_admitting_unrelated_sibling() {
    let book = "失活目标单元封闭拒绝书";
    let seed_body = "月陨契约需要携带赤色长剑履行仪轨（SEED_CONTRACT_01）。";
    let seed_entry = make_entry(book, 1, "月陨契约", &["月陨契约"], seed_body, false, false);

    // Multi-unit target entry `#2 武器大百科` with 15 units (`u00:滴血银匕`, `u01..u13`, `u14:赤色长剑`).
    let mut weapon_sections: Vec<(String, String, String)> = Vec::with_capacity(15);
    weapon_sections.push((
        "u00:滴血银匕".to_string(),
        "滴血银匕".to_string(),
        "滴血银匕是刺客暗器，严禁被失效单元边误拉入（FORBIDDEN_DAGGER_U00）。".to_string(),
    ));
    for idx in 1..=13usize {
        weapon_sections.push((
            format!("u{idx:02}:兵械{idx:02}"),
            format!("兵械{idx:02}"),
            format!("常规制式兵械编号{idx:02}，属于无关兄弟条目（FORBIDDEN_SIBLING_U{idx:02}）。"),
        ));
    }
    weapon_sections.push((
        "u14:赤色长剑".to_string(),
        "赤色长剑".to_string(),
        "赤色长剑为古老祭坛专属仪轨佩剑（CRIMSON_SWORD_U14）。".to_string(),
    ));

    let encyclopedia_body = weapon_sections
        .iter()
        .map(|(_, title, body)| format!("## {title}\n{body}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    let encyclopedia_entry = make_entry(
        book,
        2,
        "武器大百科",
        &["武器大百科"],
        &encyclopedia_body,
        false,
        false,
    );

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo
        .put_book(book, 1, vec![seed_entry, encyclopedia_entry])
        .await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let u1_id = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let entry2_rec = compiler_repo
        .list_compiled_entries_for_keys(&[(book.to_string(), 2)])
        .await
        .unwrap()
        .into_iter()
        .next()
        .expect("entry 2");

    let mut cursor = 0usize;
    let mut entry2_units = Vec::with_capacity(weapon_sections.len());
    for (idx, (suffix, title, body)) in weapon_sections.iter().enumerate() {
        let block = format!("## {title}\n{body}");
        let rel = encyclopedia_body[cursor..].find(block.as_str()).unwrap();
        let byte_start = cursor + rel;
        let byte_end = byte_start + block.len();
        cursor = byte_end;
        entry2_units.push(CompiledUnit {
            unit_id: format!("{book}#2#{suffix}"),
            book_name: book.to_string(),
            uid: 2,
            content_sha256: entry2_rec.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: format!("item_{idx:02}"),
            domain_slot: "entity:lore".to_string(),
            exclusive_group: String::new(),
            title: title.clone(),
            compact_text: body.clone(),
            activation_condition: String::new(),
            termination_condition: String::new(),
            trigger_intents: vec![title.clone()],
            byte_start,
            byte_end,
            token_count: estimate_tokens_fast(body).max(1),
            requires_runtime_eval: false,
        });
    }
    let live_sword_unit_id = entry2_units[14].unit_id.clone();

    compiler_repo
        .upsert_compiled_entry_bundle(CompiledEntryBundle {
            entry: entry2_rec,
            units: entry2_units,
            triples: Vec::new(),
        })
        .await
        .unwrap();

    // Part 1: High-confidence edge pointing to a stale/re-split non-existent target_unit_id.
    let stale_target_unit_id = format!("{book}#2#u14:stale_deleted_id");
    compiler_repo
        .replace_book_semantic_graph(
            book,
            None,
            Vec::new(),
            vec![CompiledDependencyEdge {
                source_book: book.to_string(),
                source_uid: 1,
                source_unit_id: u1_id.clone(),
                target_book: book.to_string(),
                target_uid: 2,
                target_unit_id: stale_target_unit_id.clone(),
                relation: DependencyRelation::Requires,
                polarity: DependencyPolarity::Positive,
                confidence: 0.96,
                activation_confidence: 0.95,
                activation_condition: String::new(),
                resolution_source: EdgeResolutionSource::ExactAlias,
                matched_mention: "赤色长剑".to_string(),
            }],
        )
        .await
        .unwrap();

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "我开启月陨契约的封印。".to_string(),
        token_budget: 4000,
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: true,
        agent_max_steps: 3,
        ..Default::default()
    };
    let book_names = ordered_unique_book_names(&req.scoped_books);
    let book_scope = build_book_scope_by_name(&req.scoped_books);
    let signals = build_query_signals(&req);

    let mut inspect_trace = WorldCompilerTurnTrace::default();
    let inspect_state = retrieve_and_score_candidates(
        &service,
        &req,
        &book_names,
        &book_scope,
        &signals,
        4000,
        &mut inspect_trace,
    )
    .await
    .unwrap()
    .expect("expected retrieved state");

    assert_eq!(
        inspect_state
            .candidate_slate
            .iter()
            .filter(|c| c.unit.uid == 2)
            .count(),
        0,
        "stale target_unit_id must fail closed and admit ZERO units from #2: {:?}",
        inspect_state
            .candidate_slate
            .iter()
            .map(|c| c.unit.unit_id.as_str())
            .collect::<Vec<_>>()
    );
    assert_eq!(inspect_trace.dependency_closure_entries_added, 0);
    assert_eq!(inspect_trace.uncertain_dependency_edges_count, 1);
    assert!(
        inspect_trace
            .diagnostics
            .iter()
            .any(|d| d.contains(&format!(
                "closure: stale_target_unit_missing={book}#2#{stale_target_unit_id}"
            ))),
        "expected stale_target_unit_missing diagnostic, got: {:?}",
        inspect_trace.diagnostics
    );
    assert_eq!(inspect_state.uncertain_dependency_hints.len(), 1);
    assert_eq!(
        inspect_state.uncertain_dependency_hints[0].reason,
        "stale_target_unit_missing"
    );
    assert_eq!(
        inspect_state.uncertain_dependency_hints[0]
            .edge
            .target_unit_id,
        stale_target_unit_id
    );
    assert_eq!(
        super::evaluate_local_sufficiency_gate(
            &req,
            &inspect_state,
            &book_scope,
            &signals,
            4000,
            &inspect_trace,
        ),
        super::LocalSufficiencyDecision::InvokeAgent,
        "stale target_unit_id must wake Agent and never claim local_dependency_closure_complete"
    );

    let u1_for_agent = u1_id.clone();
    let mock_llm = ScriptedAgentLlmClient::new(move |step, _| {
        assert_eq!(step, 1);
        ok_resp(
            serde_json::json!({
                "action": "finish",
                "rejected_false_positives": [],
                "selected_world_facts": [u1_for_agent],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [u1_for_agent],
                "lookup_queries": [],
                "synthesized_craft_and_rules": null
            }),
            150,
            40,
        )
    });
    let stale_plan = service
        .plan_world_context(&req, Some(&mock_llm))
        .await
        .expect("plan_world_context succeeds while failing closed on stale target_unit_id");

    assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 1);
    assert!(!stale_plan.trace.agent_skipped_sufficient);
    assert_ne!(
        stale_plan.trace.agent_skip_reason.as_deref(),
        Some("local_dependency_closure_complete")
    );
    assert_eq!(stale_plan.trace.dependency_closure_entries_added, 0);
    assert_eq!(stale_plan.trace.uncertain_dependency_edges_count, 1);
    assert!(
        stale_plan
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("closure: stale_target_unit_missing=")),
        "expected stale_target_unit_missing in plan diagnostics: {:?}",
        stale_plan.trace.diagnostics
    );
    assert!(
        stale_plan
            .brief
            .included_unit_ids
            .iter()
            .all(|id| !id.starts_with(&format!("{book}#2#"))),
        "no sibling unit from #2 may appear in brief: {:?}",
        stale_plan.brief.included_unit_ids
    );
    assert!(stale_plan.brief.text.contains("SEED_CONTRACT_01"));
    assert!(!stale_plan.brief.text.contains("FORBIDDEN_DAGGER_U00"));
    assert!(!stale_plan.brief.text.contains("CRIMSON_SWORD_U14"));

    // Part 2: Positive control — live exact `target_unit_id` already loaded in slate marks
    // resolved without triggering `stale_target_unit_missing`.
    compiler_repo
        .replace_book_semantic_graph(
            book,
            None,
            Vec::new(),
            vec![CompiledDependencyEdge {
                source_book: book.to_string(),
                source_uid: 1,
                source_unit_id: u1_id.clone(),
                target_book: book.to_string(),
                target_uid: 2,
                target_unit_id: live_sword_unit_id.clone(),
                relation: DependencyRelation::Requires,
                polarity: DependencyPolarity::Positive,
                confidence: 0.96,
                activation_confidence: 0.95,
                activation_condition: String::new(),
                resolution_source: EdgeResolutionSource::ExactAlias,
                matched_mention: "赤色长剑".to_string(),
            }],
        )
        .await
        .unwrap();

    let both_req = PlannedWorldContextRequest {
        user_input: "请核对月陨契约以及武器大百科中的赤色长剑。".to_string(),
        ..req.clone()
    };
    let both_signals = build_query_signals(&both_req);
    let mut both_trace = WorldCompilerTurnTrace::default();
    let both_state = retrieve_and_score_candidates(
        &service,
        &both_req,
        &book_names,
        &book_scope,
        &both_signals,
        4000,
        &mut both_trace,
    )
    .await
    .unwrap()
    .expect("expected state when live target_unit_id is already in slate");
    assert!(
        both_state
            .candidate_slate
            .iter()
            .any(|c| c.unit.unit_id == live_sword_unit_id),
        "live exact target unit must be present in slate"
    );
    assert_eq!(both_trace.uncertain_dependency_edges_count, 0);
    assert!(
        both_trace
            .diagnostics
            .iter()
            .all(|d| !d.contains("stale_target_unit_missing")),
        "loaded target unit must never be flagged as stale_target_unit_missing: {:?}",
        both_trace.diagnostics
    );

    // Part 3: Positive control — legacy entry-level edge (`target_unit_id == ""`) STILL expands #2.
    compiler_repo
        .replace_book_semantic_graph(
            book,
            None,
            Vec::new(),
            vec![CompiledDependencyEdge {
                source_book: book.to_string(),
                source_uid: 1,
                source_unit_id: u1_id,
                target_book: book.to_string(),
                target_uid: 2,
                target_unit_id: String::new(),
                relation: DependencyRelation::Requires,
                polarity: DependencyPolarity::Positive,
                confidence: 0.96,
                activation_confidence: 0.95,
                activation_condition: String::new(),
                resolution_source: EdgeResolutionSource::ExactAlias,
                matched_mention: "武器大百科".to_string(),
            }],
        )
        .await
        .unwrap();

    let mut legacy_trace = WorldCompilerTurnTrace::default();
    let legacy_state = retrieve_and_score_candidates(
        &service,
        &req,
        &book_names,
        &book_scope,
        &signals,
        4000,
        &mut legacy_trace,
    )
    .await
    .unwrap()
    .expect("expected retrieved state for legacy entry-level edge");

    let admitted_entry2_count = legacy_state
        .candidate_slate
        .iter()
        .filter(|c| c.unit.uid == 2)
        .count();
    assert!(
        (1..=4).contains(&admitted_entry2_count),
        "legacy empty target_unit_id edge must expand entry #2 bounded to 1..=4 units, got {admitted_entry2_count}"
    );
    assert_eq!(legacy_trace.dependency_closure_entries_added, 1);
    assert_eq!(legacy_trace.uncertain_dependency_edges_count, 0);

    let never_llm = ScriptedAgentLlmClient::new(|step, _| {
        panic!(
            "legacy entry-level closure must complete locally with 0 LLM calls (got step {step})"
        )
    });
    let legacy_plan = service
        .plan_world_context(&req, Some(&never_llm))
        .await
        .expect("legacy entry-level edge expands entry #2 normally");
    assert_eq!(never_llm.call_count.load(Ordering::SeqCst), 0);
    assert!(legacy_plan.trace.agent_skipped_sufficient);
    assert_eq!(
        legacy_plan.trace.agent_skip_reason.as_deref(),
        Some("local_dependency_closure_complete")
    );
    assert_eq!(legacy_plan.trace.dependency_closure_entries_added, 1);
    assert!(
        legacy_plan
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with(&format!("{book}#2#"))),
        "legacy entry-level edge must admit units from #2 into brief: {:?}",
        legacy_plan.brief.included_unit_ids
    );
}

#[tokio::test]
async fn codex_r1_p2_02_multi_unit_abstract_parent_alias_blocks_weak_vector_and_inherited_fts_exact_key()
 {
    use crate::services::embedding_service::EmbeddingService;
    use crate::services::world_compiler_service::offline_compiler::{
        compute_unit_vector_hash, unit_vector_collection_id,
    };
    use crate::services::world_compiler_service::planner::retrieval::CandidateReason;
    use serde_json::Value;
    use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
    use tt_domain::models::secret::Secrets;
    use tt_ports::repositories::secret_repository::SecretRepository;
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingRepository, LocalEmbeddingRequest, RemoteEmbeddingBatch,
        RemoteEmbeddingCatalog, RemoteEmbeddingRepository, RemoteEmbeddingRequest, VectorMatch,
        VectorMetadata, VectorRecord, VectorRepository, VectorScope,
    };
    use tt_ports::repositories::world_info_repository::WorldInfoRepository;

    struct DummyRemoteEmbed;
    #[async_trait]
    impl RemoteEmbeddingRepository for DummyRemoteEmbed {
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

    struct DummySecrets;
    #[async_trait]
    impl SecretRepository for DummySecrets {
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
        async fn rename_secret(
            &self,
            _key: &str,
            _id: &str,
            _label: &str,
        ) -> Result<(), DomainError> {
            Ok(())
        }
    }

    struct FixedLocalEmbed;
    #[async_trait]
    impl LocalEmbeddingRepository for FixedLocalEmbed {
        async fn embed(&self, req: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
            Ok(req.texts.iter().map(|_| vec![1.0_f32, 0.0_f32]).collect())
        }
    }

    struct ConfigurableUnitVectorRepo {
        collection_id: String,
        matches: Mutex<Vec<VectorMatch>>,
    }
    #[async_trait]
    impl VectorRepository for ConfigurableUnitVectorRepo {
        async fn list_hashes(&self, scope: &VectorScope) -> Result<Vec<i64>, DomainError> {
            if scope.collection_id == self.collection_id {
                Ok(self
                    .matches
                    .lock()
                    .await
                    .iter()
                    .map(|m| m.metadata.hash)
                    .collect())
            } else {
                Ok(Vec::new())
            }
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
            _limit: usize,
        ) -> Result<Vec<VectorMatch>, DomainError> {
            if scope.collection_id != self.collection_id {
                return Ok(Vec::new());
            }
            Ok(self.matches.lock().await.clone())
        }
        async fn purge_collection(&self, _collection_id: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn purge_all(&self) -> Result<(), DomainError> {
            Ok(())
        }
    }

    let book = "抽象父别名多单元聚焦书";
    // 5 non-core encyclopedia units (`u00..u04`) whose parent key `"铁器总目"` is copied into
    // `trigger_intents`, while `"铁器总目"` is absent from EVERY unit's `title` and `compact_text`.
    let item_specs = [
        (
            "u00:寒钢短刀",
            "寒钢短刀",
            "寒钢短刀轻巧锋利，适用于近身格挡（ITEM_U00）。",
        ),
        (
            "u01:青铜长戟",
            "青铜长戟",
            "青铜长戟柄长八尺，专破重甲骑兵（ITEM_U01）。",
        ),
        (
            "u02:玄铁重锤",
            "玄铁重锤",
            "玄铁重锤重逾百斤，挥击可震碎城门石锁（ITEM_U02）。",
        ),
        (
            "u03:乌金钩镰",
            "乌金钩镰",
            "乌金钩镰刃口倒弯，擅长勾夺长兵器械（ITEM_U03）。",
        ),
        (
            "u04:白银刺剑",
            "白银刺剑",
            "白银刺剑狭长笔直，偏重贵族决斗突刺（ITEM_U04）。",
        ),
    ];
    let raw_body = item_specs
        .iter()
        .map(|(_, title, text)| format!("## {title}\n{text}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    let entry = make_entry(book, 1, "百兵谱", &["铁器总目"], &raw_body, false, false);

    let info_repo = Arc::new(StubWorldInfoRepo::default());
    info_repo.put_book(book, 1, vec![entry]).await;
    let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
    let base_service = WorldCompilerService::new(info_repo.clone(), compiler_repo.clone());
    base_service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                force_recompile: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let header = info_repo
        .list_entry_headers_for_books(&[book.to_string()])
        .await
        .unwrap()
        .into_iter()
        .find(|h| h.uid == 1)
        .expect("live entry 1 header");
    let entry_rec = compiler_repo
        .list_compiled_entries_for_keys(&[(book.to_string(), 1)])
        .await
        .unwrap()
        .into_iter()
        .next()
        .expect("compiled entry 1");

    let mut cursor = 0usize;
    let mut units = Vec::with_capacity(item_specs.len());
    for (idx, (suffix, title, text)) in item_specs.iter().enumerate() {
        let block = format!("## {title}\n{text}");
        let rel = raw_body[cursor..].find(block.as_str()).unwrap();
        let byte_start = cursor + rel;
        let byte_end = byte_start + block.len();
        cursor = byte_end;
        units.push(CompiledUnit {
            unit_id: format!("{book}#1#{suffix}"),
            book_name: book.to_string(),
            uid: 1,
            content_sha256: entry_rec.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: format!("item_{idx:02}"),
            domain_slot: "entity:lore".to_string(),
            exclusive_group: String::new(),
            title: (*title).to_string(),
            compact_text: (*text).to_string(),
            activation_condition: String::new(),
            termination_condition: String::new(),
            // Inherited parent alias `"铁器总目"` triggers FTS5 hits without appearing in body!
            trigger_intents: vec!["铁器总目".to_string(), (*title).to_string()],
            byte_start,
            byte_end,
            token_count: estimate_tokens_fast(text).max(1),
            requires_runtime_eval: false,
        });
    }
    let u2 = units[2].clone();
    let u3 = units[3].clone();
    let u2_hash = compute_unit_vector_hash(&u2, &header);
    let u3_hash = compute_unit_vector_hash(&u3, &header);
    let all_unit_ids: Vec<String> = units.iter().map(|u| u.unit_id.clone()).collect();

    compiler_repo
        .upsert_compiled_entry_bundle(CompiledEntryBundle {
            entry: entry_rec,
            units,
            triples: Vec::new(),
        })
        .await
        .unwrap();

    let ios_policy =
        resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap();
    let embed_service = Arc::new(EmbeddingService::new(
        Arc::new(DummyRemoteEmbed),
        Arc::new(FixedLocalEmbed),
        Arc::new(DummySecrets),
        ios_policy,
    ));
    let vector_repo = Arc::new(ConfigurableUnitVectorRepo {
        collection_id: unit_vector_collection_id(book),
        matches: Mutex::new(vec![VectorMatch {
            metadata: VectorMetadata {
                hash: u3_hash,
                text: u3.unit_id.clone(),
                index: 1,
            },
            score: 0.45_f32,
        }]),
    });
    let service = WorldCompilerService::new(info_repo, compiler_repo)
        .with_vector_recall(vector_repo.clone(), embed_service);

    // Case 1 (Negative control): Abstract parent alias `"铁器总目"` + inherited-trigger_intents FTS
    // hit + weak direct unit vector hit (`0.45 < 0.72`) on `u03`.
    // ZERO units (`u00..u04`, especially `u03`) may receive `CandidateReason::ExactKey`!
    let abstract_req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, book.to_string())],
        user_input: "请翻阅铁器总目记录。".to_string(),
        token_budget: 4000,
        auto_vector_index_enabled: false,
        sync_unit_vectors_inline: false,
        vector_min_score: 0.35,
        ..Default::default()
    };
    let book_names = ordered_unique_book_names(&abstract_req.scoped_books);
    let book_scope = build_book_scope_by_name(&abstract_req.scoped_books);
    let abstract_signals = build_query_signals(&abstract_req);
    let mut abstract_trace = WorldCompilerTurnTrace::default();
    let abstract_state = retrieve_and_score_candidates(
        &service,
        &abstract_req,
        &book_names,
        &book_scope,
        &abstract_signals,
        4000,
        &mut abstract_trace,
    )
    .await
    .unwrap()
    .expect("expected retrieval state for abstract alias query");

    assert!(
        abstract_state
            .entry_specific_keys
            .contains_key(&(book.to_string(), 1)),
        "test precondition: parent abstract key `铁器总目` must match entry_specific_keys"
    );
    assert!(
        abstract_state.fts_scores.contains_key(&u3.unit_id),
        "test precondition: u03 must receive an inherited trigger_intents FTS hit"
    );
    assert!(
        abstract_state
            .unit_vector_hits
            .get(&u3.unit_id)
            .is_some_and(|(_, score)| (*score - 0.45).abs() < 1e-4),
        "test precondition: u03 must receive a weak 0.45 direct unit vector hit"
    );
    for unit_id in &all_unit_ids {
        let eval = abstract_state
            .candidates_by_id
            .get(unit_id)
            .unwrap_or_else(|| panic!("expected candidate eval for {unit_id}"));
        assert!(
            !eval.has_reason(CandidateReason::ExactKey),
            "abstract parent alias must NOT grant ExactKey to unfocused sibling {unit_id}: reasons={:?}",
            eval.reasons
        );
    }
    let u3_eval = &abstract_state.candidates_by_id[&u3.unit_id];
    assert!(
        !u3_eval.has_reason(CandidateReason::LexicalFts)
            && !u3_eval.has_reason(CandidateReason::VectorSemantic),
        "u03 inherited FTS and weak 0.45 vector hit must also remain suppressed: reasons={:?}",
        u3_eval.reasons
    );

    // Case 2 (Positive control A — body-grounded FTS on `u02`):
    // Query mentions `"铁器总目"` AND `u02`'s own body term `"玄铁重锤"`.
    // `u02` MUST be focused and receive `CandidateReason::ExactKey`, while `u03` (weak 0.45 vector
    // + inherited FTS) STILL must NOT receive `CandidateReason::ExactKey`.
    let fts_focus_req = PlannedWorldContextRequest {
        user_input: "请翻阅铁器总目里的玄铁重锤参数。".to_string(),
        ..abstract_req.clone()
    };
    let fts_focus_signals = build_query_signals(&fts_focus_req);
    let mut fts_focus_trace = WorldCompilerTurnTrace::default();
    let fts_focus_state = retrieve_and_score_candidates(
        &service,
        &fts_focus_req,
        &book_names,
        &book_scope,
        &fts_focus_signals,
        4000,
        &mut fts_focus_trace,
    )
    .await
    .unwrap()
    .expect("expected state for body-grounded FTS positive control");

    assert!(
        fts_focus_state.candidates_by_id[&u2.unit_id].has_reason(CandidateReason::ExactKey),
        "body-grounded FTS hit on u02 must focus u02 with ExactKey: reasons={:?}",
        fts_focus_state.candidates_by_id[&u2.unit_id].reasons
    );
    assert!(
        !fts_focus_state.candidates_by_id[&u3.unit_id].has_reason(CandidateReason::ExactKey),
        "u03 with weak 0.45 vector + inherited FTS must NOT receive ExactKey: reasons={:?}",
        fts_focus_state.candidates_by_id[&u3.unit_id].reasons
    );

    // Case 3 (Positive control B — strong direct vector hit `0.82 >= 0.72` on `u02`):
    // Query only mentions abstract parent alias `"铁器总目"`, while `u02` receives a strong 0.82
    // direct unit vector hit and `u03` still receives a weak 0.45 direct unit vector hit.
    // `u02` MUST be focused and receive `CandidateReason::ExactKey`, while `u03` MUST NOT!
    *vector_repo.matches.lock().await = vec![
        VectorMatch {
            metadata: VectorMetadata {
                hash: u2_hash,
                text: u2.unit_id.clone(),
                index: 1,
            },
            score: 0.82_f32,
        },
        VectorMatch {
            metadata: VectorMetadata {
                hash: u3_hash,
                text: u3.unit_id.clone(),
                index: 1,
            },
            score: 0.45_f32,
        },
    ];
    let mut vec_focus_trace = WorldCompilerTurnTrace::default();
    let vec_focus_state = retrieve_and_score_candidates(
        &service,
        &abstract_req,
        &book_names,
        &book_scope,
        &abstract_signals,
        4000,
        &mut vec_focus_trace,
    )
    .await
    .unwrap()
    .expect("expected state for strong direct vector positive control");

    assert!(
        vec_focus_state.candidates_by_id[&u2.unit_id].has_reason(CandidateReason::ExactKey),
        "strong 0.82 >= 0.72 direct vector hit on u02 must focus u02 with ExactKey: reasons={:?}",
        vec_focus_state.candidates_by_id[&u2.unit_id].reasons
    );
    assert!(
        !vec_focus_state.candidates_by_id[&u3.unit_id].has_reason(CandidateReason::ExactKey),
        "u03 with weak 0.45 vector + inherited FTS must STILL NOT receive ExactKey: reasons={:?}",
        vec_focus_state.candidates_by_id[&u3.unit_id].reasons
    );
}
