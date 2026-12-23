use super::agent_runtime::{model_tool_call, model_tool_response};
use super::*;
use tt_application::services::context_compiler_service::CompileChatContextRequest;
use tt_application::services::world_info_engine_service::{
    L0_CATALOG_HARD_TOKEN_CAP, WorldInfoActivationRequest,
};
use tt_contracts::context_compiler::CompilationMode;
use tt_contracts::observability::{WorldInfoInjectedLevel, WorldInfoRecallSource};
use tt_domain::macro_engine::MacroEngine;
use tt_domain::models::chat_state::{SceneWorkingSet, set_swipe_state_id};
use tt_domain::models::world_info::matcher::{GreenLightConfig, GreenLightScanContext};
use tt_domain::models::world_info::{WorldBookScope, WorldEntry};
use tt_ports::repositories::vector_repository::LocalEmbeddingModel;
use tt_ports::workspace_fs::WorkspaceWriteGuard;

fn make_entry(
    book: &str,
    uid: i64,
    comment: &str,
    keys: &[&str],
    content: &str,
    constant: bool,
    group: &str,
) -> WorldEntry {
    let mut entry = WorldEntry::new_default(book, uid, 0);
    entry.comment = comment.to_string();
    entry.keys = keys.iter().map(|s| s.to_string()).collect();
    entry.content = content.to_string();
    entry.constant = constant;
    entry.inclusion_group = group.to_string();
    entry.display_order = 100;
    tt_domain::models::world_info::distill::refresh_entry_derived_fields(&mut entry, false);
    entry
}

#[tokio::test]
async fn large_worldinfo_hybrid_4path_recall_budget_cap_and_lossless_png_roundtrip() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let fixture = agent_runtime_fixture(root);
    let book = "GrandChronicle";

    // Build a 520-entry book mixing constant, short, long (>400 tokens), and graph-linked entries.
    let mut entries = Vec::with_capacity(520);
    entries.push(make_entry(
        book,
        0,
        "Core World Laws",
        &["laws"],
        "Gravity flows upward inside the Glass Spire.",
        true,
        "core",
    ));
    // Entry 10 mentions "Obsidian Key" (Entry 11's primary key), creating a deterministic graph edge.
    let long_body = (0..90)
        .map(|i| {
            format!(
                "Archive record paragraph {i}: The Astral Compass requires the Obsidian Key to unlock the Vault of Echoes."
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    entries.push(make_entry(
        book,
        10,
        "Astral Compass Dossier",
        &["Astral Compass"],
        &long_body,
        false,
        "relics",
    ));
    entries.push(make_entry(
        book,
        11,
        "Obsidian Key Lore",
        &["Obsidian Key"],
        "Forged by the Seventh Watchmaker, the Obsidian Key resonates near starlight.",
        false,
        "relics",
    ));
    for uid in 12..529 {
        let grp = format!("region_{}", uid % 25);
        entries.push(make_entry(
            book,
            uid,
            &format!("Chronicle Entry {uid}"),
            &[&format!("kw_{uid}")],
            &format!("Short historical note number {uid} in {grp}."),
            false,
            &grp,
        ));
    }

    fixture
        .world_info_engine
        .upsert_entries_batch(book, entries)
        .await
        .expect("batch upsert 520 entries");

    // Sync vectors into unified `vectors-v2.redb` ("worldinfo" namespace) and graph into SQLite `world_edges`.
    let vec_count = fixture
        .world_info_engine
        .sync_book_vectors(book, LocalEmbeddingModel::default())
        .await
        .expect("sync book vectors");
    assert_eq!(vec_count, 520);
    let edge_count = fixture
        .world_info_engine
        .sync_book_graph(book)
        .await
        .expect("sync book graph");
    assert!(
        edge_count > 0,
        "expected deterministic mentions/group edges"
    );

    let hard_cap = 320;
    let activation = fixture
        .world_info_engine
        .activate_for_context(
            &WorldInfoActivationRequest {
                scoped_books: vec![(WorldBookScope::Global, book.to_string())],
                scan: GreenLightScanContext {
                    messages: vec!["Tell me about the Astral Compass.".to_string()],
                    total_chat_messages: 1,
                    ..Default::default()
                },
                green_light_config: GreenLightConfig::default(),
                compilation_mode: CompilationMode::Agent,
                context_limit: 16_384,
                budget_pct: 0.25,
                hard_token_cap: hard_cap,
                tokenizer_model: "gpt-4o".to_string(),
                enable_fts: true,
                enable_vector: true,
                enable_graph: true,
                vector_top_k: 8,
                vector_threshold: 0.1,
                graph_max_depth: 1,
                graph_min_edge_weight: 0.4,
                local_embedding_model: LocalEmbeddingModel::default(),
            },
            &MacroEngine::default(),
        )
        .await
        .expect("activate 4-path hybrid recall");

    // 1. L0 catalog aggregates 520 entries within 2,000-token hard cap.
    assert!(!activation.l0_catalog_text.is_empty());
    assert!(
        activation.l0_catalog_tokens <= L0_CATALOG_HARD_TOKEN_CAP,
        "L0 catalog tokens {} exceeded hard cap {}",
        activation.l0_catalog_tokens,
        L0_CATALOG_HARD_TOKEN_CAP
    );
    // 2. Hard token cap enforced strictly.
    assert!(
        activation.trace.used_tokens <= hard_cap,
        "used tokens {} exceeded hard cap {}",
        activation.trace.used_tokens,
        hard_cap
    );
    // 3. Constant entry goes to StaticPrefix; dynamic entries go to EphemeralTail.
    assert_eq!(activation.static_constant_entries.len(), 1);
    assert_eq!(activation.static_constant_entries[0].entry.uid, 0);
    // 4. Long entry (uid 10) exceeds Agent L2 quota and downgrades gracefully to L1 with ref hint.
    let compass = activation
        .ephemeral_dynamic_entries
        .iter()
        .find(|item| item.entry.uid == 10)
        .expect("Astral Compass activated");
    assert_eq!(compass.level, WorldInfoInjectedLevel::L1);
    assert!(
        compass
            .rendered_text
            .contains("[ref: worldinfo:GrandChronicle#10,"),
        "Agent L1 card must include canonical ref + line count"
    );
    // 5. Graph neighbor (uid 11, Obsidian Key) recalled via SQLite `world_edges`
    //    AND short entry <= 250 tokens always injects L2 directly.
    let key_entry = activation
        .ephemeral_dynamic_entries
        .iter()
        .find(|item| item.entry.uid == 11)
        .expect("Obsidian Key recalled via mentions graph");
    assert_eq!(key_entry.level, WorldInfoInjectedLevel::L2);
    assert!(
        key_entry.sources.contains(&WorldInfoRecallSource::Graph),
        "expected Graph recall source on neighbor entry: {:?}",
        key_entry.sources
    );

    // 6. End-to-end lossless PNG (`naidata`) export roundtrip with extreme ST fixture:
    //    unknown outer & entry fields, `character_book` extensions, lone surrogate escape `\ud800`,
    //    non-ASCII CJK text, integer > 2^53, original key order, and outer whitespace formatting.
    let lossless_book = "LosslessPngRoundtrip";
    let raw_worldbook_json = concat!(
        "{\n",
        "  \"zeta_outer_unknown\": \"preserve-order-before-entries\",\n",
        "  \"character_book\": {\n",
        "    \"name\": \"EmbeddedBook\",\n",
        "    \"extensions\": { \"tt_custom_flag\": true, \"nested_id\": 9007199254740993 }\n",
        "  },\n",
        "  \"big_int\": 9007199254740993,\n",
        "  \"lone_surrogate_raw\": \"prefix-\\ud800-星穹\",\n",
        "  \"entries\": {\n",
        "    \"7\": {\n",
        "      \"uid\": 7,\n",
        "      \"key\": [\"星辰钥匙\"],\n",
        "      \"keysecondary\": [],\n",
        "      \"comment\": \"星穹条目\",\n",
        "      \"content\": \"原始正文内容\",\n",
        "      \"constant\": false,\n",
        "      \"selective\": true,\n",
        "      \"order\": 100,\n",
        "      \"position\": 0,\n",
        "      \"disable\": false,\n",
        "      \"extensions\": { \"author_meta\": \"keep-me\", \"precision_id\": 9007199254740993 },\n",
        "      \"custom_unknown_entry_field\": \"still-here\"\n",
        "    }\n",
        "  },\n",
        "  \"alpha_outer_tail\": [\"尾随未知字段\", 42]\n",
        "}\n"
    );
    fixture
        .world_info_repository
        .write_world_info_json(lossless_book, raw_worldbook_json.as_bytes().to_vec())
        .await
        .expect("import raw lossless worldbook JSON");

    // Perform an incremental single-entry edit and verify PNG `naidata` still preserves
    // outer unknown fields, whitespace, key order, >2^53 ints, `\ud800`, and entry extensions.
    let mut edited = fixture
        .world_info_engine
        .get_entry(lossless_book, 7)
        .await
        .expect("load entry 7")
        .expect("entry 7 exists");
    edited.content = "增量更新后的正文内容".to_string();
    fixture
        .world_info_engine
        .upsert_entry(lossless_book, edited)
        .await
        .expect("incremental update entry 7");

    let png_bytes = fixture
        .world_info_engine
        .export_world_info_png(lossless_book, None)
        .await
        .expect("export worldinfo png");
    let chunks = read_text_chunks_from_png(&png_bytes).expect("read png chunks");
    let naidata = chunks
        .into_iter()
        .find(|chunk| chunk.keyword == "naidata")
        .expect("naidata chunk present");
    let decoded_bytes = BASE64
        .decode(naidata.text.as_bytes())
        .expect("base64 decode naidata");
    let decoded_str = String::from_utf8(decoded_bytes).expect("valid utf-8 JSON text");

    // Preserve outer indentation/whitespace, key order, lone surrogate escape, and >2^53 integer.
    assert!(
        decoded_str.starts_with("{\n  \"zeta_outer_unknown\": \"preserve-order-before-entries\",")
    );
    let pos_zeta = decoded_str
        .find("\"zeta_outer_unknown\"")
        .expect("zeta key");
    let pos_char_book = decoded_str
        .find("\"character_book\"")
        .expect("character_book key");
    let pos_entries = decoded_str.find("\"entries\"").expect("entries key");
    let pos_alpha = decoded_str
        .find("\"alpha_outer_tail\"")
        .expect("alpha tail key");
    assert!(pos_zeta < pos_char_book && pos_char_book < pos_entries && pos_entries < pos_alpha);
    assert!(decoded_str.contains("\"lone_surrogate_raw\": \"prefix-\\ud800-星穹\""));
    assert!(decoded_str.contains("9007199254740993"));
    assert!(decoded_str.contains("\"alpha_outer_tail\": [\"尾随未知字段\", 42]"));

    // Parse structural JSON after neutralizing the lone surrogate escape for serde_json inspection.
    let parsed_val: Value = serde_json::from_str(&decoded_str.replace("\\ud800", "SURROGATE"))
        .expect("valid worldbook JSON structure");
    assert_eq!(parsed_val["character_book"]["name"], "EmbeddedBook");
    assert_eq!(
        parsed_val["character_book"]["extensions"]["tt_custom_flag"],
        true
    );
    assert_eq!(
        parsed_val["entries"]["7"]["content"],
        "增量更新后的正文内容"
    );
    assert_eq!(
        parsed_val["entries"]["7"]["custom_unknown_entry_field"],
        "still-here"
    );
    assert_eq!(
        parsed_val["entries"]["7"]["extensions"]["author_meta"],
        "keep-me"
    );
    assert_eq!(
        parsed_val["entries"]["7"]["extensions"]["precision_id"],
        9007199254740993i64
    );
}

#[tokio::test]
async fn constant_worldinfo_entries_obey_hard_token_cap_and_ignore_budget_safety_ceiling() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let book = "ConstantBudgetBook";

    // 25 ordinary short constant entries (~20 tokens each -> ~500 tokens total).
    // Even though `is_short()` is true and `context_limit = 16_384` (safety ceiling 8_192),
    // `hard_token_cap = 120` MUST strictly cap ordinary constant entries.
    let mut entries = Vec::new();
    for uid in 0..25 {
        let mut entry = make_entry(
            book,
            uid,
            &format!("Short Constant {uid}"),
            &[],
            &format!(
                "Immutable lore rule #{uid}: Every lantern along the harbor wall burns cobalt blue at midnight."
            ),
            true,
            "",
        );
        entry.ignore_budget = false;
        entries.push(entry);
    }
    // An `ignore_budget = true` constant entry that fits within `safety_ceiling` (50% of 16_384)
    // is explicitly allowed beyond `hard_token_cap`, while an oversized one exceeding `safety_ceiling`
    // must still be dropped with `safety_ceiling_exceeded`.
    let mut exempt_ok = make_entry(
        book,
        100,
        "Exempt Constant OK",
        &[],
        "Critical system invariant permitted beyond normal budget cap.",
        true,
        "",
    );
    exempt_ok.ignore_budget = true;
    entries.push(exempt_ok);

    let huge_body = "overflow ".repeat(9_000);
    let mut exempt_too_large = make_entry(
        book,
        101,
        "Exempt Constant Oversized",
        &[],
        &huge_body,
        true,
        "",
    );
    exempt_too_large.ignore_budget = true;
    entries.push(exempt_too_large);

    fixture
        .world_info_engine
        .upsert_entries_batch(book, entries)
        .await
        .expect("upsert constant entries");

    let hard_cap = 120;
    let activation = fixture
        .world_info_engine
        .activate_for_context(
            &WorldInfoActivationRequest {
                scoped_books: vec![(WorldBookScope::Global, book.to_string())],
                scan: GreenLightScanContext::default(),
                green_light_config: GreenLightConfig::default(),
                compilation_mode: CompilationMode::Standard,
                context_limit: 16_384,
                budget_pct: 0.25,
                hard_token_cap: hard_cap,
                tokenizer_model: "gpt-4o".to_string(),
                enable_fts: false,
                enable_vector: false,
                enable_graph: false,
                ..Default::default()
            },
            &MacroEngine::default(),
        )
        .await
        .expect("activate constant entries under hard cap");

    let ordinary_used: usize = activation
        .static_constant_entries
        .iter()
        .filter(|e| !e.entry.ignore_budget)
        .map(|e| e.tokens)
        .sum();
    assert!(
        ordinary_used <= hard_cap,
        "ordinary constant entries ({ordinary_used} tok) bypassed hard_token_cap ({hard_cap})"
    );
    assert!(
        activation
            .static_constant_entries
            .iter()
            .filter(|e| !e.entry.ignore_budget)
            .count()
            < 25,
        "short ordinary constant entries must be truncated once hard_token_cap is reached"
    );

    let dropped_ordinary = activation
        .trace
        .entries
        .iter()
        .filter(|t| t.uid < 25 && t.injected_level == WorldInfoInjectedLevel::Dropped)
        .collect::<Vec<_>>();
    assert!(!dropped_ordinary.is_empty());
    assert!(
        dropped_ordinary
            .iter()
            .all(|t| t.dropped_reason.as_deref() == Some("budget_exceeded")),
        "ordinary budget drops must record budget_exceeded, got: {:?}",
        dropped_ordinary
    );

    // Explicit `ignore_budget` entry within safety_ceiling is admitted; oversized one is dropped.
    assert!(
        activation
            .static_constant_entries
            .iter()
            .any(|e| e.entry.uid == 100),
        "ignore_budget entry within safety ceiling should be admitted"
    );
    let dropped_exempt = activation
        .trace
        .entries
        .iter()
        .find(|t| t.uid == 101)
        .expect("trace for oversized ignore_budget entry");
    assert_eq!(
        dropped_exempt.injected_level,
        WorldInfoInjectedLevel::Dropped
    );
    assert_eq!(
        dropped_exempt.dropped_reason.as_deref(),
        Some("safety_ceiling_exceeded")
    );
}

#[tokio::test]
async fn context_compiler_preserves_kv_cache_prefix_across_dynamic_turns_and_isolates_cache_keys() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let fixture = agent_runtime_fixture(root);

    let book = "KvLore";
    fixture
        .world_info_engine
        .upsert_entries_batch(
            book,
            vec![
                make_entry(
                    book,
                    0,
                    "World Constant",
                    &["const"],
                    "Always true.",
                    true,
                    "",
                ),
                make_entry(
                    book,
                    1,
                    "Dragon Lore",
                    &["dragon"],
                    "Dragons breathe frost.",
                    false,
                    "",
                ),
                make_entry(
                    book,
                    2,
                    "Phoenix Lore",
                    &["phoenix"],
                    "Phoenixes sing at dawn.",
                    false,
                    "",
                ),
            ],
        )
        .await
        .expect("seed KvLore");

    let file_name = "kv-chat.jsonl".to_string();
    let mut chat = Chat::new("User", "Alice");
    chat.file_name = Some(file_name.clone());
    chat.add_message(tt_domain::models::chat::ChatMessage::user(
        "User",
        "Tell me about the dragon.",
    ));
    fixture.chat_repository.save(&chat).await.unwrap();

    let chat_ref = AgentChatRef::Character {
        character_id: "Alice".to_string(),
        file_name: file_name.clone(),
    };
    let make_req = |suffix: Option<&str>| CompileChatContextRequest {
        chat_ref: chat_ref.clone(),
        stable_chat_id: "stable-kv-1".to_string(),
        generation_type: "normal".to_string(),
        preset_name: None,
        inline_preset: Some(json!({
            "prompts": [{ "identifier": "main", "content": "System narrative rules." }],
            "openai_max_context": 8192,
            "openai_max_tokens": 512,
        })),
        connection_ref: None,
        model_id: None,
        user_name: Some("Hero".to_string()),
        persona_description: Some("Wandering scholar".to_string()),
        extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
        compilation_mode: CompilationMode::Standard,
        read_only_preview: true,
        agent_system_prompt: None,
        agent_task_prompt: None,
        cache_scope_suffix: suffix.map(ToOwned::to_owned),
        up_to_message_count: None,
        world_info_budget_pct: Some(0.25),
        world_info_hard_token_cap: Some(2048),
        evaluate_ejs: true,
        extension_prompts: Vec::new(),
        include_world_info: true,
        active_character_name: None,
        group_member_names: Vec::new(),
        quiet_prompt: None,
        quiet_image: None,
        impersonate_prompt: None,
        continue_mode: false,
        character_id: None,
    };

    let turn1 = fixture
        .context_compiler
        .compile_chat_context(make_req(None))
        .await
        .expect("compile turn 1");

    // Append assistant reply + second user turn triggering a DIFFERENT dynamic WorldInfo entry.
    chat.add_message(tt_domain::models::chat::ChatMessage::character(
        "Alice",
        "The frost dragon slumbers.",
    ));
    chat.add_message(tt_domain::models::chat::ChatMessage::user(
        "User",
        "Now tell me about the phoenix.",
    ));
    fixture.chat_repository.save(&chat).await.unwrap();

    let turn2 = fixture
        .context_compiler
        .compile_chat_context(make_req(None))
        .await
        .expect("compile turn 2");
    let turn2_subagent = fixture
        .context_compiler
        .compile_chat_context(make_req(Some("inv_child_1")))
        .await
        .expect("compile subagent");

    // Strict KV Cache prefix invariance: StaticPrefix and prior AppendOnlyHistory stay byte-identical!
    assert_eq!(turn1.static_prefix_end_index, turn2.static_prefix_end_index);
    assert_eq!(
        &turn1.messages[..turn1.static_prefix_end_index],
        &turn2.messages[..turn2.static_prefix_end_index],
        "StaticPrefix must be 100% byte-identical across turns"
    );
    assert_eq!(
        &turn1.messages[turn1.static_prefix_end_index..turn1.history_end_index],
        &turn2.messages[turn2.static_prefix_end_index..turn1.history_end_index],
        "Prior AppendOnlyHistory messages must never be mutated by dynamic WorldInfo"
    );
    // Dynamic WorldInfo changes live ONLY in EphemeralTail!
    let tail1_text = serde_json::to_string(&turn1.messages[turn1.history_end_index..]).unwrap();
    let tail2_text = serde_json::to_string(&turn2.messages[turn2.history_end_index..]).unwrap();
    assert!(tail1_text.contains("Dragons breathe frost."));
    assert!(tail2_text.contains("Phoenixes sing at dawn."));
    assert!(turn2.provenance.world_info_trace.is_some());
    // Session / SubAgent cache scopes stay isolated.
    assert_ne!(turn2.cache_scope, turn2_subagent.cache_scope);
}

#[tokio::test]
async fn unified_chat_state_tree_handles_swipe_switch_branch_fork_and_disk_safe_gc() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let fixture = agent_runtime_fixture(root);

    // 1. Seed a real Agent run that commits a `persist/` file into state S1.
    let profile = resolve_contract_profile(&fixture).await;
    let run = contract_run("run_state_seed", AgentRunPresentation::Background, &profile);
    let workspace_key = run.workspace_id.clone();
    fixture.agent_repository.create_run(&run).await.unwrap();
    let manifest = tt_domain::models::agent::WorkspaceManifest {
        workspace_version: 1,
        run_id: run.id.clone(),
        created_at: Utc::now(),
        input: tt_domain::models::agent::WorkspaceInputManifest {
            mode: "prompt_snapshot".to_string(),
            prompt_snapshot_path: "input/prompt_snapshot.json".to_string(),
            resolved_profile_path: "input/resolved_profile.json".to_string(),
        },
        roots: vec![tt_domain::models::agent::WorkspaceRootSpec {
            path: "persist".to_string(),
            lifecycle: tt_domain::models::agent::WorkspaceRootLifecycle::Persistent,
            scope: tt_domain::models::agent::WorkspaceRootScope::Chat,
            mount: tt_domain::models::agent::WorkspaceRootMount::ProjectedOverlay,
            visible: true,
            writable: true,
            commit: tt_domain::models::agent::WorkspaceRootCommit::OnRunCompleted,
        }],
        artifacts: Vec::new(),
        commit_policy: tt_domain::models::agent::CommitPolicy {
            default_target: tt_domain::models::agent::ArtifactTarget::MessageBody,
            combine_template: None,
            store_artifacts_in_extra: false,
        },
    };
    fixture
        .agent_repository
        .initialize_run(&run, &manifest, &json!({}), &profile)
        .await
        .unwrap();
    fixture
        .agent_repository
        .open_filesystem(&run.id)
        .await
        .unwrap()
        .write_text(
            &WorkspacePath::parse("persist/world_fact.md").unwrap(),
            "King Aldric is alive.",
            WorkspaceWriteGuard::Unchecked,
        )
        .await
        .unwrap();
    let published = fixture
        .agent_repository
        .commit_persistent_changes(&run.id, None)
        .await
        .expect("commit S1 persist files");
    let s1_id = published.state_id.clone();

    // 2. Commit two child swipes derived from S1 (normal turns inheriting S1's persist_manifest_json).
    let mut vars_s2 = serde_json::Map::new();
    vars_s2.insert("hp".into(), json!(80));
    let s2 = fixture
        .chat_state_service
        .commit_next_state(
            &workspace_key,
            Some(&s1_id),
            None,
            vars_s2,
            SceneWorkingSet::default(),
            None,
        )
        .await
        .expect("commit S2");
    assert_eq!(s2.persist_disk_state_id(), Some(s1_id.clone()));

    let mut vars_s3 = serde_json::Map::new();
    vars_s3.insert("hp".into(), json!(50));
    let s3 = fixture
        .chat_state_service
        .commit_next_state(
            &workspace_key,
            Some(&s1_id),
            None,
            vars_s3,
            SceneWorkingSet::default(),
            None,
        )
        .await
        .expect("commit S3");

    // 3. Build a message with two swipes pointing to S2 and S3; verify swipe switch resolves atomically.
    let mut msg = json!({
        "is_user": false,
        "mes": "Swipe 0",
        "swipe_id": 0,
        "swipes": ["Swipe 0", "Swipe 1"],
        "swipe_info": [{}, {}],
    });
    set_swipe_state_id(&mut msg, 0, &s2.state_id);
    set_swipe_state_id(&mut msg, 1, &s3.state_id);

    let resolved_swipe0 = fixture
        .chat_state_service
        .resolve_effective_state(&workspace_key, std::slice::from_ref(&msg), None, None)
        .await
        .unwrap();
    assert_eq!(resolved_swipe0.variables["hp"], json!(80));

    msg["swipe_id"] = json!(1);
    let resolved_swipe1 = fixture
        .chat_state_service
        .resolve_effective_state(&workspace_key, std::slice::from_ref(&msg), None, None)
        .await
        .unwrap();
    assert_eq!(resolved_swipe1.variables["hp"], json!(50));

    // 4. Fork chat keeping only Swipe 0 (S2 -> ancestor S1): target workspace gets S2, S1, and S1's disk dir.
    msg["swipe_id"] = json!(0);
    msg["swipe_info"] = json!([msg["swipe_info"][0].clone()]);
    let forked_ws = format!("{workspace_key}_fork");
    let copied = fixture
        .chat_state_service
        .fork_chat_states(&workspace_key, &forked_ws, std::slice::from_ref(&msg))
        .await
        .expect("fork chat states");
    assert_eq!(copied, 2, "must copy S2 and its ancestor S1");
    fixture
        .agent_repository
        .validate_persistent_state(&forked_ws, &s2.state_id)
        .await
        .expect("forked workspace can open S2's inherited persist/ disk dir");

    // 5. Prune unreachable swipe S3 in original workspace: S3 deleted, S2 & S1's shared persist/ dir preserved!
    let removed = fixture
        .chat_state_service
        .prune_chat_states(&workspace_key, std::slice::from_ref(&msg))
        .await
        .expect("prune unreachable swipe S3");
    assert_eq!(removed, vec![s3.state_id]);
    assert!(
        fixture
            .chat_state_service
            .get_state(&workspace_key, &s2.state_id)
            .await
            .unwrap()
            .is_some()
    );
    fixture
        .agent_repository
        .validate_persistent_state(&workspace_key, &s2.state_id)
        .await
        .expect("shared ancestor S1 disk dir must remain intact after GC");
}

#[tokio::test]
async fn agent_full_book_worldinfo_tools_run_natively_without_prompt_assembly_roundtrip() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let book = "HiddenArchives";
    let entry_ref = format!("worldinfo:{book}#42");
    let fixture = agent_runtime_fixture_with_responses(
        root,
        vec![
            model_tool_response(vec![
                model_tool_call(
                    "call_catalog",
                    "worldinfo_list_catalog",
                    json!({ "scope": "all", "limit": 10 }),
                ),
                model_tool_call(
                    "call_search",
                    "worldinfo_search",
                    json!({ "query": "Silver Citadels", "modes": ["keyword", "fts"] }),
                ),
                model_tool_call(
                    "call_read",
                    "worldinfo_read_entry",
                    json!({ "entries": [{ "ref": entry_ref, "start_line": 2, "line_count": 2 }] }),
                ),
            ]),
            model_tool_response(vec![model_tool_call(
                "call_finish",
                "workspace_finish",
                json!({}),
            )]),
        ],
    );

    fixture
        .world_info_engine
        .upsert_entry(
            book,
            make_entry(
                book,
                42,
                "Silver Citadels",
                &["Silver Citadels"],
                "Line 1: Outer Gates\nLine 2: Inner Sanctum\nLine 3: Starlight Bridge\nLine 4: Vault",
                false,
                "",
            ),
        )
        .await
        .expect("seed hidden archive entry");

    let file_name = "native-agent.jsonl".to_string();
    let mut chat = Chat::new("User", "Alice");
    chat.file_name = Some(file_name.clone());
    chat.add_message(tt_domain::models::chat::ChatMessage::user(
        "User",
        "Check the archives.",
    ));
    fixture.chat_repository.save(&chat).await.unwrap();

    // Start Agent run with `prompt_snapshot: None` -> 100% native Rust ContextCompilerService!
    let handle = fixture
        .service
        .start_run(AgentStartRunDto {
            chat_ref: AgentChatRef::Character {
                character_id: "Alice".to_string(),
                file_name,
            },
            stable_chat_id: "stable-native-agent".to_string(),
            generation_type: "normal".to_string(),
            profile_id: Some("default-writer".to_string()),
            persist_base_state_id: None,
            prompt_snapshot: None,
            frozen_run_input_snapshot: None,
            generation_intent: None,
            skill_scope_refs: AgentSkillScopeRefsDto::default(),
            options: AgentStartRunOptionsDto {
                presentation: Some(AgentRunPresentation::Background),
                stream: Some(false),
                ..Default::default()
            },
            evaluate_ejs: None,
        })
        .await
        .expect("start native Agent run without prompt_snapshot");

    let run = wait_for_terminal_agent_run(&fixture.agent_repository, &handle.run_id).await;
    assert_eq!(run.status, AgentRunStatus::Completed);

    let events = read_agent_events(&fixture.agent_repository, &handle.run_id).await;
    assert!(
        events
            .iter()
            .all(|e| e.event_type != "prompt_assembly_requested"),
        "native Agent run must emit zero prompt_assembly_requested events"
    );

    let requests = fixture.model_gateway.requests().await;
    assert_eq!(requests.len(), 2);
    let results: HashMap<_, _> = requests[1]
        .messages
        .iter()
        .flat_map(|m| &m.parts)
        .filter_map(|p| match p {
            AgentModelContentPart::ToolResult { result } => Some((result.call_id.as_str(), result)),
            _ => None,
        })
        .collect();
    assert!(!results["call_catalog"].is_error);
    assert!(
        results["call_catalog"]
            .content
            .contains("worldinfo:HiddenArchives#42")
    );
    assert!(!results["call_search"].is_error);
    assert!(results["call_search"].content.contains("Silver Citadels"));
    assert!(!results["call_read"].is_error);
    assert!(
        results["call_read"]
            .content
            .contains("2: Line 2: Inner Sanctum")
    );
    assert!(
        results["call_read"]
            .content
            .contains("3: Line 3: Starlight Bridge")
    );
    assert!(results["call_read"].content.contains("start_line=4"));
}

#[tokio::test]
async fn worldinfo_sync_book_vectors_rebuilds_new_dimension_partition_on_same_scope() {
    use tt_contracts::world_info::WorldInfoSearchMode;
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingRepository, LocalEmbeddingRequest, RemoteEmbeddingBatch,
        RemoteEmbeddingCatalog, RemoteEmbeddingRepository, RemoteEmbeddingRequest,
        VectorRepository,
    };

    struct SwitchableDimEmbeddingRepo {
        dim: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl RemoteEmbeddingRepository for SwitchableDimEmbeddingRepo {
        async fn embed(
            &self,
            _request: RemoteEmbeddingRequest,
        ) -> Result<RemoteEmbeddingBatch, DomainError> {
            unreachable!()
        }

        async fn list_models(
            &self,
            _catalog: RemoteEmbeddingCatalog,
        ) -> Result<Vec<Value>, DomainError> {
            Ok(Vec::new())
        }
    }

    #[async_trait]
    impl LocalEmbeddingRepository for SwitchableDimEmbeddingRepo {
        async fn embed(
            &self,
            request: LocalEmbeddingRequest,
        ) -> Result<Vec<Vec<f32>>, DomainError> {
            let dim = self.dim.load(Ordering::SeqCst);
            Ok(request
                .texts
                .iter()
                .map(|text| {
                    let mut v = vec![0.0_f32; dim];
                    for (i, b) in text.bytes().enumerate() {
                        v[i % dim] += f32::from(b) / 255.0;
                    }
                    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
                    if norm > 0.0 {
                        for x in &mut v {
                            *x /= norm;
                        }
                    } else {
                        v[0] = 1.0;
                    }
                    v
                })
                .collect())
        }
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let book = "DimSwitchLore";
    let dim = Arc::new(AtomicUsize::new(8));
    let embed_repo = Arc::new(SwitchableDimEmbeddingRepo {
        dim: Arc::clone(&dim),
    });
    let embed_svc = Arc::new(EmbeddingService::new(
        embed_repo.clone(),
        embed_repo,
        Arc::new(SqliteSecretRepository::new(Arc::clone(
            &fixture.sqlite_library,
        ))),
        tt_domain::ios_policy::resolve_ios_policy_activation_report(
            tt_domain::ios_policy::IosPolicyScope::Ignored,
            None,
            None,
        )
        .expect("ios policy"),
    ));
    let tok_svc = Arc::new(TokenizationService::new(Arc::new(
        MiktikTokenizerRepository::new(
            temp.path().join("tokenizers_dim"),
            Arc::new(HttpClientPool::new("test")),
        ),
    )));
    let wi_vec_repo: Arc<dyn VectorRepository> =
        Arc::new(fixture.vector_store.namespaced("worldinfo"));
    let engine = WorldInfoEngineService::new(
        fixture.world_info_repository.clone(),
        wi_vec_repo,
        embed_svc,
        tok_svc,
    );

    engine
        .upsert_entries_batch(
            book,
            vec![
                make_entry(
                    book,
                    1,
                    "Sun Spire",
                    &["sunspire"],
                    "Golden sun spire towering above the desert.",
                    false,
                    "",
                ),
                make_entry(
                    book,
                    2,
                    "Moon Crypt",
                    &["mooncrypt"],
                    "Silver moon crypt beneath the frozen sea.",
                    false,
                    "",
                ),
            ],
        )
        .await
        .expect("seed entries");

    // 1. Initial sync indexes 2 entries under dim=8; immediate second sync is a 0-work no-op.
    assert_eq!(
        engine
            .sync_book_vectors(book, LocalEmbeddingModel::default())
            .await
            .expect("initial dim=8 sync"),
        2
    );
    assert_eq!(
        engine
            .sync_book_vectors(book, LocalEmbeddingModel::default())
            .await
            .expect("idempotent dim=8 sync"),
        0
    );

    // 2. Switch embedding output dimension from 8 -> 16 under the EXACT SAME VectorScope.
    // Dimension-scoped `list_hashes_for_dimension` must rebuild all 2 entries for dim=16!
    dim.store(16, Ordering::SeqCst);
    assert_eq!(
        engine
            .sync_book_vectors(book, LocalEmbeddingModel::default())
            .await
            .expect("dim=16 rebuild sync"),
        2
    );
    let hits = engine
        .search(
            "Golden sun spire towering above the desert",
            Some(&[book.to_string()]),
            Some(&[WorldInfoSearchMode::Vector]),
            5,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect("dim=16 vector search succeeds");
    assert!(
        hits.hits.iter().any(|hit| hit.uid == 1),
        "expected dim=16 vector search to recall uid=1, got: {:?}",
        hits.hits
    );
}

#[tokio::test]
async fn standard_mode_decouples_l0_and_tier_c_protects_local_pools_and_preserves_book_locality() {
    use tt_application::services::context_compiler_service::CompileChatContextInput;
    use tt_ports::repositories::settings_repository::SettingsRepository as _;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    // Local character book: two contiguous entries (order=10 overview, order=20 bio) matched by
    // rare key "Aetheris", plus a graph-linked neighbor that would only be pulled by Tier C Graph.
    let char_book = "CharLore";
    let mut c1 = make_entry(
        char_book,
        10,
        "Faction Overview",
        &["Aetheris"],
        "LOCAL_OVERVIEW: Order of Aetheris guards the StarGate.",
        false,
        "",
    );
    c1.display_order = 10;
    let mut c2 = make_entry(
        char_book,
        20,
        "Heroine Bio",
        &["Aetheris"],
        "LOCAL_HEROINE: Lyra leads the Aetheris vanguard.",
        false,
        "",
    );
    c2.display_order = 20;
    let mut c3_graph_only = make_entry(
        char_book,
        30,
        "Unmentioned Graph Neighbor",
        &["StarGate"],
        "GRAPH_ONLY_NOISE: Must not appear in Standard single-turn chat.",
        false,
        "",
    );
    c3_graph_only.display_order = 30;
    fixture
        .world_info_engine
        .upsert_entries_batch(char_book, vec![c1, c2, c3_graph_only])
        .await
        .expect("seed char book");

    // Global reference book: massive constant entry + generic 1-char key entries + rare key entry.
    let global_book = "GlobalRef";
    let mut g_const = make_entry(
        global_book,
        1,
        "Huge Global Constant",
        &[],
        &format!("GLOBAL_HUGE_CONST: {}", "rule ".repeat(400)),
        true,
        "",
    );
    g_const.display_order = 100;
    let mut g_generic = make_entry(
        global_book,
        2,
        "Generic 1-char Hit",
        &["a"],
        "GLOBAL_GENERIC_SHORT: brief generic note.",
        false,
        "",
    );
    g_generic.display_order = 100;
    // Seed 5 extra entries sharing the generic key "a" so its corpus DF is high (low IDF).
    let mut global_entries = vec![g_const, g_generic];
    for extra_uid in 3..8 {
        let mut filler = make_entry(
            global_book,
            extra_uid,
            &format!("Generic Filler {extra_uid}"),
            &["a", "never_matched_secondary"],
            "GLOBAL_FILLER",
            false,
            "",
        );
        filler.selective = true;
        global_entries.push(filler);
    }
    let mut g_rare = make_entry(
        global_book,
        10,
        "Rare Specific Entry",
        &["ChronoCompass"],
        &format!(
            "GLOBAL_RARE_LONG: Detailed lore about the ChronoCompass. {}",
            "detail ".repeat(40)
        ),
        false,
        "",
    );
    g_rare.display_order = 50;
    global_entries.push(g_rare);
    fixture
        .world_info_engine
        .upsert_entries_batch(global_book, global_entries)
        .await
        .expect("seed global book");

    // 1. Explicit `world_info_budget_cap: 0` must NOT silently clamp effective budget to 4,096.
    fixture
        .settings_repository
        .save_user_settings(user_settings(serde_json::json!({
            "world_info_settings": {
                "world_info_budget": 100,
                "world_info_budget_cap": 0,
                "world_info_depth": 4,
                "world_info_recursive": false,
                "world_info_match_whole_words": false,
                "world_info_character_strategy": 1
            }
        })))
        .await
        .expect("save settings");

    let uncapped = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextInput {
            stable_chat_id: "std-uncapped".to_string(),
            inline_preset: Some(serde_json::json!({
                "openai_max_context": 16_384,
                "prompts": [{ "identifier": "main", "content": "Base" }]
            })),
            inline_messages: Some(vec![serde_json::json!({
                "is_user": true,
                "mes": "Tell me about Aetheris and ChronoCompass."
            })]),
            extra_world_books: vec![
                (WorldBookScope::Character, char_book.to_string()),
                (WorldBookScope::Global, global_book.to_string()),
            ],
            compilation_mode: CompilationMode::Standard,
            include_world_info: true,
            evaluate_ejs: false,
            ..Default::default()
        })
        .await
        .expect("compile uncapped standard chat");

    let trace = uncapped
        .provenance
        .world_info_trace
        .as_ref()
        .expect("wi trace");
    assert_eq!(
        trace.effective_token_budget, 16_384,
        "explicit budget_cap=0 must honor percentage budget without silent 4096 clamp"
    );
    assert!(
        uncapped.world_info.l0_catalog_text.is_empty() && trace.l0_tokens == 0,
        "Standard single-turn mode must not inject L0 catalog"
    );
    let combined = uncapped
        .to_openai_messages()
        .unwrap()
        .into_iter()
        .filter_map(|m| m["content"].as_str().map(ToOwned::to_owned))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !combined.contains("GRAPH_ONLY_NOISE"),
        "Standard mode must not pull unsolicited Tier C graph/FTS neighbors"
    );
    assert!(
        combined.contains("LOCAL_OVERVIEW")
            && combined.contains("LOCAL_HEROINE")
            && combined.contains("GLOBAL_RARE_LONG")
    );
    // Book-locality layout: same-book entries stay contiguous in native display_order (10 -> 20),
    // never split by global entries.
    let pos_overview = combined.find("LOCAL_OVERVIEW").expect("overview pos");
    let pos_heroine = combined.find("LOCAL_HEROINE").expect("heroine pos");
    let pos_global = combined.find("GLOBAL_RARE_LONG").expect("global pos");
    assert!(
        pos_overview < pos_heroine && pos_heroine < pos_global,
        "same-book local entries must stay contiguous and in native order before global block"
    );

    // 2. Under a tight hard cap, Local Character entries MUST NOT be starved by Global's huge
    // constant, Standard mode MUST NOT truncate to L1, and rare specific global key beats generic 1-char key.
    let tight = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextInput {
            stable_chat_id: "std-tight".to_string(),
            inline_preset: Some(serde_json::json!({
                "openai_max_context": 16_384,
                "prompts": [{ "identifier": "main", "content": "Base" }]
            })),
            inline_messages: Some(vec![serde_json::json!({
                "is_user": true,
                "mes": "Aetheris ChronoCompass a"
            })]),
            extra_world_books: vec![
                (WorldBookScope::Character, char_book.to_string()),
                (WorldBookScope::Global, global_book.to_string()),
            ],
            compilation_mode: CompilationMode::Standard,
            world_info_hard_token_cap: Some(200),
            include_world_info: true,
            evaluate_ejs: false,
            ..Default::default()
        })
        .await
        .expect("compile tight standard chat");

    assert!(
        tight
            .world_info
            .ephemeral_dynamic_entries
            .iter()
            .any(|e| e.entry.book_name == char_book && e.entry.uid == 10),
        "Local Character entry must be admitted before huge Global constant can starve it"
    );
    assert!(
        tight
            .world_info
            .ephemeral_dynamic_entries
            .iter()
            .all(|e| e.level == WorldInfoInjectedLevel::L2),
        "Standard mode must never silently truncate entries into L1 cards"
    );
    let tight_trace = tight.provenance.world_info_trace.as_ref().unwrap();
    let rare_trace = tight_trace
        .entries
        .iter()
        .find(|t| t.book == global_book && t.uid == 10)
        .expect("rare global trace");
    let generic_trace = tight_trace
        .entries
        .iter()
        .find(|t| t.book == global_book && t.uid == 2)
        .expect("generic global trace");
    assert!(
        rare_trace.fused_score > generic_trace.fused_score,
        "rare multi-char key ({}) must outrank high-DF 1-char generic key ({}) regardless of length",
        rare_trace.fused_score,
        generic_trace.fused_score
    );
}

#[tokio::test]
async fn transactional_worldinfo_ejs_skips_empty_rolls_back_dropped_and_isolates_volatile_constants()
 {
    use tt_application::services::context_compiler_service::CompileChatContextInput;
    use tt_contracts::observability::ProvenanceSegmentKind;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let book = "TxEjsBook";

    // 1. Pure-static constant -> MUST stay frozen in StaticPrefix (`cache_pinned = true`).
    let mut e_static = make_entry(
        book,
        1,
        "Static Law",
        &[],
        "STATIC_LAW: Gravity pulls downward for {{char}}.",
        true,
        "",
    );
    e_static.display_order = 100;

    // 2. Silent EJS logic constant (>600 chars raw template, evaluates to empty string) ->
    // MUST cost 0 tokens and STILL preserve `init_done = "yes"` in next_variables!
    let mut e_silent = make_entry(
        book,
        2,
        "Silent Init Script",
        &[],
        &format!(
            "<% /* {} */ setvar('init_done', 'yes'); %>",
            "comment ".repeat(120)
        ),
        true,
        "",
    );
    e_silent.display_order = 90;

    // 3. Volatile constant reading live variable `hp` -> MUST move out of StaticPrefix into
    // EphemeralTail (`cache_pinned = false`) so StaticPrefix stays byte-identical across turns!
    let mut e_volatile = make_entry(
        book,
        3,
        "Volatile Status Constant",
        &[],
        "<% const cur = getvar('hp'); %>VOLATILE_CONST: HP=<%= cur %>",
        true,
        "",
    );
    e_volatile.display_order = 80;

    // 4. Over-budget dynamic EJS entry with sticky/cooldown -> MUST be dropped, roll back
    // `leaked_var`, AND MUST NOT start sticky/cooldown in `next_timed_state` (P1-6)!
    let mut e_overflow = make_entry(
        book,
        4,
        "Overflowing EJS Entry",
        &["trigger"],
        &format!(
            "<% setvar('leaked_var', 'SHOULD_ROLLBACK'); %>OVERFLOW_BODY: {}",
            "token ".repeat(500)
        ),
        false,
        "",
    );
    e_overflow.display_order = 70;
    e_overflow.sticky = Some(5);
    e_overflow.cooldown = Some(3);

    // 5. Constant using JS `Date.now()` with NO host var calls -> MUST still isolate into
    // EphemeralTail so JS clock/randomness never busts frozen StaticPrefix KV Cache (P1-4)!
    let mut e_js_clock = make_entry(
        book,
        5,
        "JS Clock Constant",
        &[],
        "CLOCK_CONST: <%= Date.now() %>",
        true,
        "",
    );
    e_js_clock.display_order = 75;

    fixture
        .world_info_engine
        .upsert_entries_batch(
            book,
            vec![e_static, e_silent, e_volatile, e_overflow, e_js_clock],
        )
        .await
        .expect("seed transactional ejs entries");

    let run_with_hp = |hp: i64| CompileChatContextInput {
        stable_chat_id: "tx-ejs-cache".to_string(),
        inline_preset: Some(serde_json::json!({
            "openai_max_context": 16_384,
            "prompts": [{ "identifier": "main", "content": "Base System" }]
        })),
        inline_header_meta: Some(serde_json::json!({
            "variables": { "hp": hp }
        })),
        inline_messages: Some(vec![serde_json::json!({
            "is_user": true,
            "mes": "Please trigger the check."
        })]),
        extra_world_books: vec![(WorldBookScope::Character, book.to_string())],
        compilation_mode: CompilationMode::Standard,
        world_info_hard_token_cap: Some(120),
        include_world_info: true,
        evaluate_ejs: true,
        read_only_preview: true,
        ..Default::default()
    };

    let turn_a = fixture
        .context_compiler
        .compile_chat_context(run_with_hp(100))
        .await
        .expect("compile turn A");
    let turn_b = fixture
        .context_compiler
        .compile_chat_context(run_with_hp(42))
        .await
        .expect("compile turn B");

    // Pure-static constant stays in StaticPrefix; volatile constant moves to EphemeralTail.
    assert_eq!(turn_a.world_info.static_constant_entries.len(), 1);
    assert_eq!(turn_a.world_info.static_constant_entries[0].entry.uid, 1);
    assert!(
        turn_a
            .world_info
            .ephemeral_dynamic_entries
            .iter()
            .any(|e| e.entry.uid == 3 && e.accessed_volatile_state),
        "volatile constant reading live getvar('hp') must be isolated into EphemeralTail"
    );

    // StaticPrefix wire message MUST remain byte-identical when `hp` changes from 100 -> 42!
    let wire_a = turn_a.to_openai_messages().expect("wire A");
    let wire_b = turn_b.to_openai_messages().expect("wire B");
    assert_eq!(
        wire_a[..turn_a.static_prefix_end_index],
        wire_b[..turn_b.static_prefix_end_index],
        "volatile constant must not invalidate frozen StaticPrefix KV Cache across turns"
    );
    assert!(
        turn_a
            .provenance
            .pieces
            .iter()
            .any(|p| p.identifier == format!("worldinfo:{book}#1")
                && p.segment == ProvenanceSegmentKind::StaticPrefix
                && p.cache_pinned)
    );
    assert!(
        turn_a
            .provenance
            .pieces
            .iter()
            .any(|p| p.identifier == format!("worldinfo:{book}#3")
                && p.segment == ProvenanceSegmentKind::EphemeralTail
                && !p.cache_pinned)
    );

    // Silent logic EJS constant consumed 0 tokens while preserving `init_done = "yes"`.
    assert_eq!(
        turn_a.next_variables.get("init_done"),
        Some(&serde_json::json!("yes"))
    );
    let silent_trace = turn_a
        .provenance
        .world_info_trace
        .as_ref()
        .unwrap()
        .entries
        .iter()
        .find(|t| t.uid == 2)
        .expect("silent trace");
    assert_eq!(silent_trace.tokens, 0);
    assert_eq!(
        silent_trace.dropped_reason.as_deref(),
        Some("empty_after_render")
    );

    // Over-budget dynamic EJS entry was dropped, rolled back `leaked_var`, AND did NOT start
    // sticky/cooldown timers in `next_timed_state` (P1-6).
    assert_eq!(
        turn_a.next_variables.get("leaked_var"),
        None,
        "dropped over-budget EJS entry must roll back variable mutations"
    );
    assert!(
        !turn_a
            .provenance
            .template_trace
            .as_ref()
            .is_some_and(|t| t.mutations.iter().any(|m| m.key == "leaked_var")),
        "rolled-back EJS entry must not leave ghost mutations in template_trace"
    );
    let dropped_timed_key = format!("{book}#4");
    assert!(
        !turn_a
            .world_info
            .next_timed_state
            .sticky
            .contains_key(&dropped_timed_key)
            && !turn_a
                .world_info
                .next_timed_state
                .cooldown
                .contains_key(&dropped_timed_key),
        "dropped over-budget entry must not advance sticky/cooldown timers: {:?}",
        turn_a.world_info.next_timed_state
    );
    // JS `Date.now()` constant also isolated into EphemeralTail (`cache_pinned = false`).
    assert!(
        turn_a
            .world_info
            .ephemeral_dynamic_entries
            .iter()
            .any(|e| e.entry.uid == 5 && e.accessed_volatile_state),
        "constant reading Date.now() must isolate into EphemeralTail"
    );
}

#[tokio::test]
async fn staged_worldinfo_preserves_preset_var_order_outlets_and_budget_strategy_semantics() {
    use tt_application::services::context_compiler_service::CompileChatContextInput;
    use tt_domain::models::world_info::WorldInfoInsertionStrategy;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    // 1. P0-1 + P2-5: Preset static prompt initializes `preset_mode` and consumes a position==7
    // outlet; Constant & Dynamic WI see `preset_mode`; Dynamic WI's `setvar('dyn_flag', ...)`
    // NEVER leaks backwards into StaticPrefix; and the outlet is NOT duplicated as plain text.
    let order_book = "StagedOrderBook";
    let mut outlet_entry = make_entry(
        order_book,
        1,
        "Stage Banner Outlet",
        &[],
        "BANNER_VALUE_ONLY_VIA_OUTLET",
        true,
        "",
    );
    outlet_entry.position = 7;
    outlet_entry.outlet_name = "stage_banner".to_string();

    let mut const_reads_preset = make_entry(
        order_book,
        2,
        "Const Reads Preset",
        &[],
        "CONST_SEES=<%- getvar('preset_mode') %>",
        true,
        "",
    );
    const_reads_preset.display_order = 90;

    let mut dyn_writes_flag = make_entry(
        order_book,
        3,
        "Dyn Writes Flag",
        &["stagecheck"],
        "<% setvar('dyn_flag', 'FROM_DYNAMIC'); %>DYN_SEES=<%- getvar('preset_mode') %>",
        false,
        "",
    );
    dyn_writes_flag.display_order = 80;

    fixture
        .world_info_engine
        .upsert_entries_batch(
            order_book,
            vec![outlet_entry, const_reads_preset, dyn_writes_flag],
        )
        .await
        .expect("seed staged order book");

    let staged = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextInput {
            stable_chat_id: "staged-order-test".to_string(),
            inline_preset: Some(serde_json::json!({
                "openai_max_context": 16_384,
                "prompts": [{
                    "identifier": "main",
                    "content": "<% setvar('preset_mode', 'hardcore'); %>PRESET_OUTLET={{outlet::stage_banner}} PRESET_DYN=<%- getvar('dyn_flag') || 'NONE' %>"
                }]
            })),
            inline_messages: Some(vec![serde_json::json!({
                "is_user": true,
                "mes": "Run stagecheck now."
            })]),
            extra_world_books: vec![(WorldBookScope::Character, order_book.to_string())],
            compilation_mode: CompilationMode::Standard,
            world_info_hard_token_cap: Some(1_024),
            include_world_info: true,
            evaluate_ejs: true,
            read_only_preview: true,
            ..Default::default()
        })
        .await
        .expect("compile staged order");

    let wire = staged.to_openai_messages().expect("wire messages");
    let static_text: String = wire[..staged.static_prefix_end_index]
        .iter()
        .filter_map(|m| m["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let tail_text: String = wire[staged.history_end_index..]
        .iter()
        .filter_map(|m| m["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n");

    assert!(
        static_text.contains("PRESET_OUTLET=BANNER_VALUE_ONLY_VIA_OUTLET"),
        "Preset must see position==7 outlet value: {static_text}"
    );
    assert!(
        static_text.contains("PRESET_DYN=NONE"),
        "Dynamic WI mutation must NOT leak backwards into StaticPrefix Preset: {static_text}"
    );
    assert_eq!(
        static_text.matches("BANNER_VALUE_ONLY_VIA_OUTLET").count(),
        1,
        "position==7 outlet must not be duplicated as raw body text in StaticPrefix: {static_text}"
    );
    assert!(
        tail_text.contains("CONST_SEES=hardcore") && tail_text.contains("DYN_SEES=hardcore"),
        "Both constant and dynamic WI must observe variables set by Preset static prompt: {tail_text}"
    );

    // 2. P1-1a: Global constant ceiling enforces against TOTAL `used_tokens` so Local usage +
    // Global constant cannot squeeze Global dynamic to 0.
    let local_b = "PoolLocalBook";
    let global_b = "PoolGlobalBook";
    let local_const = make_entry(
        local_b,
        1,
        "Local Heavy Const",
        &[],
        &format!("LOCAL_CONST {}", "word ".repeat(180)),
        true,
        "",
    );
    let global_const = make_entry(
        global_b,
        1,
        "Global Greedy Const",
        &[],
        &format!("GLOBAL_CONST {}", "word ".repeat(140)),
        true,
        "",
    );
    let global_dyn = make_entry(
        global_b,
        2,
        "Global Dynamic Must Survive",
        &["survive"],
        "GLOBAL_DYN_SURVIVED: compact dynamic entry.",
        false,
        "",
    );
    fixture
        .world_info_engine
        .upsert_entries_batch(local_b, vec![local_const])
        .await
        .expect("seed pool local");
    fixture
        .world_info_engine
        .upsert_entries_batch(global_b, vec![global_const, global_dyn])
        .await
        .expect("seed pool global");

    let cfg_char_first = GreenLightConfig {
        insertion_strategy: WorldInfoInsertionStrategy::CharacterFirst,
        ..Default::default()
    };
    let pool_res = fixture
        .world_info_engine
        .activate_for_context(
            &WorldInfoActivationRequest {
                scoped_books: vec![
                    (WorldBookScope::Character, local_b.to_string()),
                    (WorldBookScope::Global, global_b.to_string()),
                ],
                scan: GreenLightScanContext {
                    messages: vec!["please survive".to_string()],
                    total_chat_messages: 1,
                    ..Default::default()
                },
                green_light_config: cfg_char_first,
                compilation_mode: CompilationMode::Standard,
                context_limit: 16_384,
                budget_pct: 1.0,
                hard_token_cap: 300,
                tokenizer_model: String::new(),
                enable_fts: false,
                enable_vector: false,
                enable_graph: false,
                ..Default::default()
            },
            &MacroEngine::default(),
        )
        .await
        .expect("pool activation");
    assert!(
        pool_res
            .ephemeral_dynamic_entries
            .iter()
            .any(|e| e.entry.book_name == global_b && e.entry.uid == 2),
        "Global constant must not consume remaining budget down to 0 and starve global dynamic: {:?}",
        pool_res.trace
    );

    // 3. P1-1b: `Evenly` strategy truly interleaves Character & Global by display_order instead of
    // collapsing into `CharacterFirst`.
    let even_char = "EvenCharBook";
    let even_glob = "EvenGlobalBook";
    let mut ec = make_entry(
        even_char,
        1,
        "Char Low Order",
        &["shared_even"],
        &format!("EVEN_CHAR {}", "alpha ".repeat(55)),
        false,
        "",
    );
    ec.display_order = 50;
    let mut eg = make_entry(
        even_glob,
        1,
        "Global High Order",
        &["shared_even"],
        &format!("EVEN_GLOBAL {}", "beta ".repeat(55)),
        false,
        "",
    );
    eg.display_order = 200;
    fixture
        .world_info_engine
        .upsert_entries_batch(even_char, vec![ec])
        .await
        .expect("seed even char");
    fixture
        .world_info_engine
        .upsert_entries_batch(even_glob, vec![eg])
        .await
        .expect("seed even global");

    let cfg_evenly = GreenLightConfig {
        insertion_strategy: WorldInfoInsertionStrategy::Evenly,
        ..Default::default()
    };
    let even_res = fixture
        .world_info_engine
        .activate_for_context(
            &WorldInfoActivationRequest {
                scoped_books: vec![
                    (WorldBookScope::Character, even_char.to_string()),
                    (WorldBookScope::Global, even_glob.to_string()),
                ],
                scan: GreenLightScanContext {
                    messages: vec!["shared_even".to_string()],
                    total_chat_messages: 1,
                    ..Default::default()
                },
                green_light_config: cfg_evenly,
                compilation_mode: CompilationMode::Standard,
                context_limit: 16_384,
                budget_pct: 1.0,
                hard_token_cap: 200,
                tokenizer_model: String::new(),
                enable_fts: false,
                enable_vector: false,
                enable_graph: false,
                ..Default::default()
            },
            &MacroEngine::default(),
        )
        .await
        .expect("evenly activation");
    assert!(
        even_res
            .ephemeral_dynamic_entries
            .iter()
            .any(|e| e.entry.book_name == even_glob && e.entry.uid == 1),
        "Evenly strategy must admit higher-order Global entry ahead of lower-order Character entry: {:?}",
        even_res.trace
    );
}

#[tokio::test]
async fn worldinfo_trace_enrichment_accounts_all_pools_rollbacks_and_empty_session() {
    use tt_application::services::context_compiler_service::CompileChatContextInput;
    use tt_contracts::observability::{WorldInfoTraceScope, WorldInfoTraceStrategy};
    use tt_ports::repositories::settings_repository::SettingsRepository as _;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    // Configure CharacterFirst explicitly so global_constant_ceiling & global_dynamic_cap apply.
    fixture
        .settings_repository
        .save_user_settings(user_settings(serde_json::json!({
            "world_info_settings": {
                "world_info_budget": 25,
                "world_info_budget_cap": 200,
                "world_info_depth": 4,
                "world_info_recursive": false,
                "world_info_match_whole_words": false,
                "world_info_character_strategy": 1
            }
        })))
        .await
        .expect("save CharacterFirst settings");

    let char_book = "TraceCharBook";
    let global_book = "TraceGlobalBook";

    // 1. Named outlet (position == 7) -> outlet_tokens
    let mut c_outlet = make_entry(
        char_book,
        1,
        "Banner Outlet",
        &[],
        "OUTLET_BANNER_VALUE",
        true,
        "",
    );
    c_outlet.position = 7;
    c_outlet.outlet_name = "trace_banner".to_string();

    // 2. Static local constant -> local_constant_tokens
    let mut c_static = make_entry(
        char_book,
        2,
        "Local Static Const",
        &[],
        "LOCAL_STATIC_LAW: The clocktower chimes at dusk.",
        true,
        "",
    );
    c_static.display_order = 100;

    // 3. Volatile local constant reading live var -> volatile_constant_tokens + volatile_isolated
    let mut c_volatile = make_entry(
        char_book,
        3,
        "Local Volatile Const",
        &[],
        "LOCAL_VOLATILE_HP=<%- getvar('hp') %>",
        true,
        "",
    );
    c_volatile.display_order = 90;

    // 4. Local dynamic (admitted) -> local_dynamic_tokens
    let mut c_dyn_ok = make_entry(
        char_book,
        4,
        "Local Dynamic Hit",
        &["spire"],
        "LOCAL_DYN: Spire wardens patrol the upper ring.",
        false,
        "",
    );
    c_dyn_ok.display_order = 80;

    // 5. Local dynamic (dropped by budget, mutates variable via EJS) -> ejs_rolled_back == true
    let mut c_dyn_drop_ejs = make_entry(
        char_book,
        5,
        "Local Dynamic Dropped EJS",
        &["spire"],
        &format!(
            "<% setvar('leaked_trace_var', 'should_rollback'); %>EJS_OVERFLOW: {}",
            "token ".repeat(300)
        ),
        false,
        "",
    );
    c_dyn_drop_ejs.display_order = 40;

    // 6. Local dynamic (dropped by budget, plain text without side effects) -> ejs_rolled_back == false
    let mut c_dyn_drop_plain = make_entry(
        char_book,
        6,
        "Local Dynamic Dropped Plain",
        &["spire"],
        &format!("PLAIN_OVERFLOW: {}", "word ".repeat(300)),
        false,
        "",
    );
    c_dyn_drop_plain.display_order = 30;

    // 7. Static global constant -> global_constant_tokens
    let mut g_static = make_entry(
        global_book,
        10,
        "Global Static Const",
        &[],
        "GLOBAL_STATIC_RULE: Silver neutralizes shadow mist.",
        true,
        "",
    );
    g_static.display_order = 100;

    // 8. Global dynamic (admitted) -> global_dynamic_tokens
    let mut g_dyn_ok = make_entry(
        global_book,
        11,
        "Global Dynamic Hit",
        &["spire"],
        "GLOBAL_DYN: Distant spire trade routes remain open.",
        false,
        "",
    );
    g_dyn_ok.display_order = 80;

    fixture
        .world_info_engine
        .upsert_entries_batch(
            char_book,
            vec![
                c_outlet,
                c_static,
                c_volatile,
                c_dyn_ok,
                c_dyn_drop_ejs,
                c_dyn_drop_plain,
            ],
        )
        .await
        .expect("seed char trace book");
    fixture
        .world_info_engine
        .upsert_entries_batch(global_book, vec![g_static, g_dyn_ok])
        .await
        .expect("seed global trace book");

    let compiled = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextInput {
            stable_chat_id: "trace-enrichment-standard".to_string(),
            inline_preset: Some(serde_json::json!({
                "openai_max_context": 16_384,
                "prompts": [{ "identifier": "main", "content": "Banner={{outlet::trace_banner}}" }]
            })),
            inline_header_meta: Some(serde_json::json!({
                "variables": { "hp": 88 }
            })),
            inline_messages: Some(vec![serde_json::json!({
                "is_user": true,
                "mes": "Tell me about the spire."
            })]),
            extra_world_books: vec![
                (WorldBookScope::Character, char_book.to_string()),
                (WorldBookScope::Global, global_book.to_string()),
            ],
            compilation_mode: CompilationMode::Standard,
            world_info_hard_token_cap: Some(200),
            include_world_info: true,
            evaluate_ejs: true,
            read_only_preview: true,
            ..Default::default()
        })
        .await
        .expect("compile trace enrichment");

    let trace = compiled
        .provenance
        .world_info_trace
        .as_ref()
        .expect("world_info_trace present");
    assert_eq!(trace.safety_ceiling, 8_192);
    assert_eq!(trace.strategy, Some(WorldInfoTraceStrategy::CharacterFirst));

    let pools = trace.pools.as_ref().expect("pools breakdown present");
    assert!(pools.outlet_tokens > 0, "expected outlet_tokens > 0");
    assert!(
        pools.local_constant_tokens > 0,
        "expected local_constant_tokens > 0"
    );
    assert!(
        pools.volatile_constant_tokens > 0,
        "expected volatile_constant_tokens > 0"
    );
    assert!(
        pools.global_constant_tokens > 0,
        "expected global_constant_tokens > 0"
    );
    assert!(
        pools.local_dynamic_tokens > 0,
        "expected local_dynamic_tokens > 0"
    );
    assert!(
        pools.global_dynamic_tokens > 0,
        "expected global_dynamic_tokens > 0"
    );
    assert_eq!(
        pools.local_constant_tokens
            + pools.global_constant_tokens
            + pools.volatile_constant_tokens
            + pools.local_dynamic_tokens
            + pools.global_dynamic_tokens
            + pools.outlet_tokens,
        trace.used_tokens,
        "all 6 pool token counters must sum exactly to used_tokens"
    );
    assert!(pools.global_constant_ceiling.is_some());
    assert!(pools.global_dynamic_cap.is_some());
    assert_eq!(pools.admitted_count, 6);
    assert_eq!(pools.dropped_count, 2);
    assert_eq!(pools.ejs_rollback_count, 1);

    let find_entry = |book: &str, uid: i64| {
        trace
            .entries
            .iter()
            .find(|e| e.book == book && e.uid == uid)
            .unwrap_or_else(|| panic!("missing trace entry {book}#{uid}"))
    };

    let t_outlet = find_entry(char_book, 1);
    assert_eq!(t_outlet.scope, Some(WorldInfoTraceScope::Character));
    assert!(!t_outlet.volatile_isolated);
    assert!(!t_outlet.ejs_rolled_back);

    let t_volatile = find_entry(char_book, 3);
    assert_eq!(t_volatile.scope, Some(WorldInfoTraceScope::Character));
    assert!(t_volatile.volatile_isolated);
    assert!(!t_volatile.ejs_rolled_back);

    let t_global_const = find_entry(global_book, 10);
    assert_eq!(t_global_const.scope, Some(WorldInfoTraceScope::Global));
    assert!(!t_global_const.volatile_isolated);

    let t_drop_ejs = find_entry(char_book, 5);
    assert_eq!(t_drop_ejs.injected_level, WorldInfoInjectedLevel::Dropped);
    assert_eq!(t_drop_ejs.scope, Some(WorldInfoTraceScope::Character));
    assert_eq!(
        t_drop_ejs.dropped_reason.as_deref(),
        Some("budget_exceeded")
    );
    assert!(
        t_drop_ejs.ejs_rolled_back,
        "dropped EJS entry with setvar side effects must report ejs_rolled_back = true"
    );
    assert_eq!(
        compiled.next_variables.get("leaked_trace_var"),
        None,
        "rolled-back EJS variable must not leak into next_variables"
    );

    let t_drop_plain = find_entry(char_book, 6);
    assert_eq!(t_drop_plain.injected_level, WorldInfoInjectedLevel::Dropped);
    assert_eq!(t_drop_plain.scope, Some(WorldInfoTraceScope::Character));
    assert_eq!(
        t_drop_plain.dropped_reason.as_deref(),
        Some("budget_exceeded")
    );
    assert!(
        !t_drop_plain.ejs_rolled_back,
        "plain dropped entry without EJS/macro side effects must report ejs_rolled_back = false"
    );

    // Agent mode L2 rollback -> L1 admission: rolling back L2's EJS mutation before admitting L1
    // must keep `ejs_rolled_back = true` and `pools.ejs_rollback_count == 1`.
    let agent_book = "TraceAgentRollbackBook";
    let agent_long = make_entry(
        agent_book,
        20,
        "Long Mutating Entry",
        &["vault"],
        &format!(
            "LONG_L2_BODY: {}<% setvar('agent_l2_leak', 'bad'); %>",
            "archive ".repeat(400)
        ),
        false,
        "",
    );
    fixture
        .world_info_engine
        .upsert_entries_batch(agent_book, vec![agent_long])
        .await
        .expect("seed agent rollback book");

    let agent_compiled = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextInput {
            stable_chat_id: "trace-enrichment-agent".to_string(),
            inline_preset: Some(serde_json::json!({
                "openai_max_context": 16_384,
                "prompts": [{ "identifier": "main", "content": "Base" }]
            })),
            inline_messages: Some(vec![serde_json::json!({
                "is_user": true,
                "mes": "Open the vault."
            })]),
            extra_world_books: vec![(WorldBookScope::Character, agent_book.to_string())],
            compilation_mode: CompilationMode::Agent,
            world_info_hard_token_cap: Some(300),
            include_world_info: true,
            evaluate_ejs: true,
            read_only_preview: true,
            ..Default::default()
        })
        .await
        .expect("compile agent rollback trace");

    let agent_trace = agent_compiled
        .provenance
        .world_info_trace
        .as_ref()
        .expect("agent trace");
    let agent_pools = agent_trace.pools.as_ref().expect("agent pools");
    assert_eq!(agent_pools.admitted_count, 1);
    assert_eq!(agent_pools.dropped_count, 0);
    assert_eq!(agent_pools.ejs_rollback_count, 1);
    assert_eq!(
        agent_pools.local_dynamic_tokens, agent_trace.used_tokens,
        "Agent L1 admission must account cleanly into local_dynamic_tokens"
    );
    let t_agent = agent_trace
        .entries
        .iter()
        .find(|e| e.book == agent_book && e.uid == 20)
        .expect("agent entry trace");
    assert_eq!(t_agent.injected_level, WorldInfoInjectedLevel::L1);
    assert!(t_agent.ejs_rolled_back);
    assert_eq!(agent_compiled.next_variables.get("agent_l2_leak"), None);

    // Empty activation session must keep default empty trace (`pools: None`, `strategy: None`, `safety_ceiling: 0`).
    let empty_activation = fixture
        .world_info_engine
        .activate_for_context(
            &WorldInfoActivationRequest {
                scoped_books: Vec::new(),
                ..Default::default()
            },
            &MacroEngine::default(),
        )
        .await
        .expect("empty activation");
    assert_eq!(empty_activation.trace.safety_ceiling, 0);
    assert_eq!(empty_activation.trace.strategy, None);
    assert_eq!(empty_activation.trace.pools, None);
}

#[tokio::test]
async fn global_dynamic_outlet_does_not_starve_global_pool_and_trace_semantics_hold() {
    use tt_application::services::context_compiler_service::CompileChatContextInput;
    use tt_ports::repositories::settings_repository::SettingsRepository as _;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    // Enforce CharacterFirst so `global_dynamic_pool_cap` (40% of 250 = 100 tokens) applies.
    fixture
        .settings_repository
        .save_user_settings(user_settings(serde_json::json!({
            "world_info_settings": {
                "world_info_budget": 25,
                "world_info_budget_cap": 250,
                "world_info_depth": 4,
                "world_info_recursive": false,
                "world_info_match_whole_words": false,
                "world_info_character_strategy": 1
            }
        })))
        .await
        .expect("save CharacterFirst settings");

    let local_book = "OutletPoolLocalBook";
    let global_book = "OutletPoolGlobalBook";

    // Local constant keeps `has_local_books == true` so global_dynamic_pool_cap is active.
    let local_const = make_entry(
        local_book,
        1,
        "Local Anchor",
        &[],
        "LOCAL_ANCHOR: Brief character note.",
        true,
        "",
    );

    // 1. P2-1a: Volatile constant named Outlet reads live variable `hp`; since named outlets
    // belong to BudgetPool::Outlet (not EphemeralTail), `volatile_isolated` and `tier` must agree.
    let mut volatile_const_outlet = make_entry(
        local_book,
        2,
        "Volatile Const Outlet",
        &[],
        "HP_BANNER=<%- getvar('hp') %>",
        true,
        "",
    );
    volatile_const_outlet.position = 7;
    volatile_const_outlet.outlet_name = "hp_banner".to_string();

    // 2. P1-2: Global dynamic named Outlet (>100 tokens, exceeding global_dynamic_pool_cap on its
    // own) must be billed strictly to BudgetPool::Outlet and NEVER starve ordinary Global dynamic.
    let mut global_dyn_outlet = make_entry(
        global_book,
        10,
        "Global Dynamic Outlet",
        &["signal"],
        &format!("GLOBAL_OUTLET_BODY {}", "beacon ".repeat(105)),
        false,
        "",
    );
    global_dyn_outlet.position = 7;
    global_dyn_outlet.outlet_name = "global_dyn_banner".to_string();

    // Ordinary Global dynamic entry (~30 tokens) that must survive under global_dynamic_pool_cap.
    let global_dyn_regular = make_entry(
        global_book,
        11,
        "Global Dynamic Regular",
        &["signal"],
        "GLOBAL_REGULAR_SURVIVED: Regular global dynamic lore fits well within the 100-token global dynamic cap.",
        false,
        "",
    );

    fixture
        .world_info_engine
        .upsert_entries_batch(local_book, vec![local_const, volatile_const_outlet])
        .await
        .expect("seed local book");
    fixture
        .world_info_engine
        .upsert_entries_batch(global_book, vec![global_dyn_outlet, global_dyn_regular])
        .await
        .expect("seed global book");

    let compiled = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextInput {
            stable_chat_id: "global-outlet-pool-check".to_string(),
            inline_preset: Some(serde_json::json!({
                "openai_max_context": 16_384,
                "prompts": [{
                    "identifier": "main",
                    "content": "Status={{outlet::hp_banner}} Signal={{outlet::global_dyn_banner}}"
                }]
            })),
            inline_header_meta: Some(serde_json::json!({
                "variables": { "hp": 77 }
            })),
            inline_messages: Some(vec![serde_json::json!({
                "is_user": true,
                "mes": "Check the signal now."
            })]),
            extra_world_books: vec![
                (WorldBookScope::Character, local_book.to_string()),
                (WorldBookScope::Global, global_book.to_string()),
            ],
            compilation_mode: CompilationMode::Standard,
            world_info_hard_token_cap: Some(250),
            include_world_info: true,
            evaluate_ejs: true,
            read_only_preview: true,
            ..Default::default()
        })
        .await
        .expect("compile global dynamic outlet test");

    let trace = compiled
        .provenance
        .world_info_trace
        .as_ref()
        .expect("wi trace present");
    let pools = trace.pools.as_ref().expect("pools breakdown present");
    let global_cap = pools
        .global_dynamic_cap
        .expect("global_dynamic_cap active under CharacterFirst");
    assert_eq!(global_cap, 100);
    assert!(
        pools.outlet_tokens > global_cap,
        "global dynamic named outlet should consume >100 outlet_tokens (got {})",
        pools.outlet_tokens
    );

    let t_global_regular = trace
        .entries
        .iter()
        .find(|e| e.book == global_book && e.uid == 11)
        .expect("ordinary global dynamic entry trace");
    assert_eq!(
        t_global_regular.injected_level,
        WorldInfoInjectedLevel::L2,
        "global dynamic named outlet must NOT starve ordinary global dynamic entry: {:?}",
        t_global_regular
    );
    assert!(
        pools.global_dynamic_tokens > 0 && pools.global_dynamic_tokens <= global_cap,
        "ordinary global dynamic tokens ({}) must be billed within cap ({})",
        pools.global_dynamic_tokens,
        global_cap
    );

    let t_volatile_outlet = trace
        .entries
        .iter()
        .find(|e| e.book == local_book && e.uid == 2)
        .expect("volatile const outlet trace");
    assert!(
        !t_volatile_outlet.volatile_isolated,
        "constant named outlet must not report volatile_isolated=true"
    );
    assert_eq!(
        t_volatile_outlet.tier, "tier_a_constant",
        "constant named outlet tier must agree with volatile_isolated=false"
    );

    // 3. P2-1b: Agent mode L1 fallback reusing identical `entry.content` re-commits its EJS
    // mutations when admitted, so `ejs_rolled_back` must be `false`.
    let fallback_book = "AgentL1ContentFallbackBook";
    let fallback_entry = make_entry(
        fallback_book,
        30,
        "Expanding EJS Entry",
        &["expand"],
        "<% setvar('fallback_kept', 'yes'); %>EXPANDED_BODY: <%= 'lore '.repeat(270) %>",
        false,
        "",
    );
    fixture
        .world_info_engine
        .upsert_entries_batch(fallback_book, vec![fallback_entry])
        .await
        .expect("seed fallback book");

    let agent_fallback = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextInput {
            stable_chat_id: "agent-l1-content-fallback".to_string(),
            inline_preset: Some(serde_json::json!({
                "openai_max_context": 16_384,
                "prompts": [{ "identifier": "main", "content": "Base" }]
            })),
            inline_messages: Some(vec![serde_json::json!({
                "is_user": true,
                "mes": "Please expand the archive."
            })]),
            extra_world_books: vec![(WorldBookScope::Character, fallback_book.to_string())],
            compilation_mode: CompilationMode::Agent,
            world_info_hard_token_cap: Some(450),
            include_world_info: true,
            evaluate_ejs: true,
            read_only_preview: true,
            ..Default::default()
        })
        .await
        .expect("compile agent fallback test");

    let fb_trace = agent_fallback
        .provenance
        .world_info_trace
        .as_ref()
        .expect("agent fallback trace");
    let fb_pools = fb_trace.pools.as_ref().expect("agent fallback pools");
    let t_fb = fb_trace
        .entries
        .iter()
        .find(|e| e.book == fallback_book && e.uid == 30)
        .expect("fallback entry trace");
    assert_eq!(t_fb.injected_level, WorldInfoInjectedLevel::L1);
    assert!(
        !t_fb.ejs_rolled_back,
        "Agent L1 admitted from identical entry.content fallback must report ejs_rolled_back=false"
    );
    assert_eq!(fb_pools.ejs_rollback_count, 0);
    assert_eq!(
        agent_fallback.next_variables.get("fallback_kept"),
        Some(&serde_json::json!("yes"))
    );
}

#[tokio::test]
async fn world_info_ipc_list_books_reports_constant_tokens_and_list_entries_omits_extra_raw_json() {
    use crate::presentation::commands::world_info_commands::{
        WorldInfoEngineRequest, execute_world_info_engine_request,
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    // Book 1: mix of enabled constant, disabled constant, and enabled dynamic entries,
    // plus custom unknown fields in `extra_raw_json` to verify IPC stripping vs lossless get_entry.
    let mut const_enabled_a = make_entry(
        "TokenBook",
        1,
        "Const A",
        &[],
        "Alpha law of the citadel endures through winter.",
        true,
        "",
    );
    const_enabled_a.extra_raw_json =
        r#"{"uid":1,"custom_blob":"must-not-leak-in-list-entries"}"#.to_string();
    let const_enabled_b = make_entry(
        "TokenBook",
        2,
        "Const B",
        &[],
        "Beta law of the harbor.",
        true,
        "",
    );
    let mut const_disabled = make_entry(
        "TokenBook",
        3,
        "Const Disabled",
        &[],
        "Disabled constant entry must not count toward constantTokens.",
        true,
        "",
    );
    const_disabled.disabled = true;
    let dynamic_enabled = make_entry(
        "TokenBook",
        4,
        "Dynamic",
        &["spire"],
        "Dynamic entry must not count toward constantTokens.",
        false,
        "",
    );

    let expected_const_tokens = const_enabled_a.token_count + const_enabled_b.token_count;
    assert!(expected_const_tokens > 0);

    fixture
        .world_info_engine
        .upsert_entries_batch(
            "TokenBook",
            vec![
                const_enabled_a,
                const_enabled_b,
                const_disabled,
                dynamic_enabled,
            ],
        )
        .await
        .expect("seed TokenBook");

    // Book 2: only dynamic entries -> constantTokens must be 0.
    fixture
        .world_info_engine
        .upsert_entries_batch(
            "DynamicOnlyBook",
            vec![make_entry(
                "DynamicOnlyBook",
                10,
                "Dyn",
                &["key"],
                "Only dynamic content.",
                false,
                "",
            )],
        )
        .await
        .expect("seed DynamicOnlyBook");

    let list_books_val = execute_world_info_engine_request(
        WorldInfoEngineRequest::ListBooks,
        &fixture.world_info_engine,
    )
    .await
    .expect("list_books ipc");
    let books = list_books_val.as_array().expect("books array");
    let token_book = books
        .iter()
        .find(|b| b["name"] == "TokenBook")
        .expect("TokenBook in list_books");
    assert_eq!(
        token_book["constantTokens"].as_u64(),
        Some(expected_const_tokens as u64)
    );
    let dynamic_only = books
        .iter()
        .find(|b| b["name"] == "DynamicOnlyBook")
        .expect("DynamicOnlyBook in list_books");
    assert_eq!(dynamic_only["constantTokens"].as_u64(), Some(0));

    let book_meta_val = execute_world_info_engine_request(
        WorldInfoEngineRequest::GetBookMeta {
            book_name: "TokenBook".to_string(),
        },
        &fixture.world_info_engine,
    )
    .await
    .expect("get_book_meta ipc");
    assert_eq!(
        book_meta_val["constantTokens"].as_u64(),
        Some(expected_const_tokens as u64)
    );

    // `list_entries` IPC response must omit `extraRawJson`, while `get_entry` and internal
    // Rust `engine.list_entries` preserve the lossless raw JSON blob.
    let list_entries_val = execute_world_info_engine_request(
        WorldInfoEngineRequest::ListEntries {
            book_name: "TokenBook".to_string(),
        },
        &fixture.world_info_engine,
    )
    .await
    .expect("list_entries ipc");
    let entries = list_entries_val.as_array().expect("entries array");
    assert_eq!(entries.len(), 4);
    for entry in entries {
        assert!(
            entry.get("extraRawJson").is_none(),
            "list_entries IPC must omit extraRawJson, got: {entry}"
        );
    }

    let get_entry_val = execute_world_info_engine_request(
        WorldInfoEngineRequest::GetEntry {
            book_name: "TokenBook".to_string(),
            uid: 1,
        },
        &fixture.world_info_engine,
    )
    .await
    .expect("get_entry ipc");
    let raw_blob = get_entry_val["extraRawJson"]
        .as_str()
        .expect("get_entry keeps extraRawJson");
    assert!(raw_blob.contains("must-not-leak-in-list-entries"));

    let internal_entries = fixture
        .world_info_engine
        .list_entries("TokenBook")
        .await
        .expect("internal list_entries");
    assert!(
        internal_entries
            .iter()
            .find(|e| e.uid == 1)
            .expect("uid 1")
            .extra_raw_json
            .contains("must-not-leak-in-list-entries")
    );

    // Roundtripping an entry returned by `list_entries` (without `extraRawJson`) back into
    // `upsert_entry` must backfill and preserve existing unknown ST fields in SQLite.
    let mut roundtrip_entry: tt_domain::models::world_info::WorldEntry =
        serde_json::from_value(entries[0].clone()).expect("deserialize list_entries item");
    assert!(roundtrip_entry.extra_raw_json.is_empty());
    roundtrip_entry.comment = "Const A Updated".to_string();
    let upserted = execute_world_info_engine_request(
        WorldInfoEngineRequest::UpsertEntry {
            book_name: "TokenBook".to_string(),
            entry: Box::new(roundtrip_entry),
            expected_revision: None,
        },
        &fixture.world_info_engine,
    )
    .await
    .expect("upsert_entry roundtrip");
    assert_eq!(upserted["comment"].as_str(), Some("Const A Updated"));
    assert!(
        upserted["extraRawJson"]
            .as_str()
            .expect("backfilled extraRawJson")
            .contains("must-not-leak-in-list-entries")
    );
}
