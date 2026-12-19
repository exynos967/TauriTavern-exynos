use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;

use super::*;
use crate::infrastructure::logging::llm_api_logs::{
    LlmApiLogStore, LoggingChatCompletionRepository,
};
use tt_adapter_storage_core::SqlitePromptCacheRepository;
use tt_application::dto::generation_stream_dto::GenerationStreamEventDto;
use tt_application::services::chat_commit_service::ChatCommitService;
use tt_application::services::chat_completion_service::ChatCompletionService;
use tt_application::services::context_compiler_service::CompileChatContextRequest;
use tt_application::services::generation_runtime::GenerationRuntime;
use tt_application::services::tavern_helper_service::TavernHelperService;
use tt_contracts::context_compiler::CompilationMode;
use tt_contracts::observability::{RequestDescriptionDto, RequestHeaderDto, RequestTransportDto};
use tt_contracts::prompt_template::{OutputSideEffectRequestDto, PromptTemplatePreviewRequestDto};
use tt_contracts::tavern_helper::{
    TavernChatContextDto, TavernChatMessagePatchDto, TavernChatMessagesOptionsDto,
    TavernCreateChatMessageDto, TavernFormatRegexRequestDto, TavernGenerateConfigDto,
    TavernLorebookEntryFilterDto, TavernRegexQueryDto, TavernVariableOptionDto,
    TavernVariableScopeDto,
};
use tt_domain::models::chat::{Chat, ChatMessage};
use tt_domain::models::chat_state::set_message_vars;
use tt_domain::models::regex_script::{RegexScript, RegexScriptScope};
use tt_domain::models::secret::Secrets;
use tt_domain::models::world_info::{WorldBookScope, WorldEntry};
use tt_ports::generation_stream::{GenerationCancelReceiver, GenerationStreamSender};
use tt_ports::repositories::character_repository::CharacterRepository;
use tt_ports::repositories::chat_completion_repository::{
    ChatCompletionApiConfig, ChatCompletionRepository, ChatCompletionRepositoryGenerateResponse,
    ChatCompletionSource, ChatCompletionStreamDelta, GenerationCall, WireRequest,
};
use tt_ports::repositories::secret_repository::SecretRepository;

struct StreamControl {
    started: Arc<AtomicBool>,
    started_notify: Arc<Notify>,
    release_first: Arc<Notify>,
    cancelled: Arc<AtomicBool>,
    cancelled_notify: Arc<Notify>,
}

impl StreamControl {
    fn new() -> Self {
        Self {
            started: Arc::new(AtomicBool::new(false)),
            started_notify: Arc::new(Notify::new()),
            release_first: Arc::new(Notify::new()),
            cancelled: Arc::new(AtomicBool::new(false)),
            cancelled_notify: Arc::new(Notify::new()),
        }
    }

    async fn wait_started(&self) {
        while !self.started.load(Ordering::SeqCst) {
            let notified = self.started_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.started.load(Ordering::SeqCst) {
                break;
            }
            notified.await;
        }
    }
}

struct RecordingChatCompletionRepo {
    recorded_payloads: StdMutex<Vec<Value>>,
    stream_controls: StdMutex<HashMap<String, Arc<StreamControl>>>,
}

impl RecordingChatCompletionRepo {
    fn new() -> Self {
        Self {
            recorded_payloads: StdMutex::new(Vec::new()),
            stream_controls: StdMutex::new(HashMap::new()),
        }
    }

    fn register_stream_control(&self, marker: &str) -> Arc<StreamControl> {
        let ctrl = Arc::new(StreamControl::new());
        self.stream_controls
            .lock()
            .unwrap()
            .insert(marker.to_string(), Arc::clone(&ctrl));
        ctrl
    }
}

#[async_trait]
impl ChatCompletionRepository for RecordingChatCompletionRepo {
    async fn list_models(
        &self,
        _source: ChatCompletionSource,
        _config: &ChatCompletionApiConfig,
    ) -> Result<Value, DomainError> {
        Ok(json!({ "data": [] }))
    }

    async fn generate(
        &self,
        _source: ChatCompletionSource,
        _config: &ChatCompletionApiConfig,
        _endpoint_path: &str,
        payload: &Value,
    ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
        self.recorded_payloads.lock().unwrap().push(payload.clone());
        Ok(ChatCompletionRepositoryGenerateResponse::from_body(json!({
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "Mock reply" },
                "finish_reason": "stop"
            }]
        })))
    }

    async fn generate_stream(
        &self,
        _source: ChatCompletionSource,
        _config: &ChatCompletionApiConfig,
        _endpoint_path: &str,
        payload: &Value,
        sender: GenerationStreamSender,
        mut cancel: GenerationCancelReceiver,
    ) -> Result<(), DomainError> {
        self.recorded_payloads.lock().unwrap().push(payload.clone());
        let serialized = payload.to_string();
        let control = {
            let guard = self.stream_controls.lock().unwrap();
            guard
                .iter()
                .find(|(marker, _)| serialized.contains(marker.as_str()))
                .map(|(_, ctrl)| Arc::clone(ctrl))
        };

        if let Some(ctrl) = control {
            struct DropCancelGuard(Arc<StreamControl>);
            impl Drop for DropCancelGuard {
                fn drop(&mut self) {
                    self.0.cancelled.store(true, Ordering::SeqCst);
                    self.0.cancelled_notify.notify_waiters();
                }
            }
            let _drop_guard = DropCancelGuard(Arc::clone(&ctrl));
            ctrl.started.store(true, Ordering::SeqCst);
            ctrl.started_notify.notify_waiters();
            tokio::select! {
                _ = ctrl.release_first.notified() => {
                    let _ = sender.send(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"chunk-1\"}}]}\n\n".to_string()
                    );
                }
                _ = cancel.changed() => {
                    return Err(DomainError::generation_cancelled_by_user());
                }
            }
            if *cancel.borrow() {
                return Err(DomainError::generation_cancelled_by_user());
            }
            let _ = cancel.changed().await;
            return Err(DomainError::generation_cancelled_by_user());
        }

        let _ = sender
            .send("data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n".to_string());
        let _ = sender.send("data: [DONE]\n\n".to_string());
        Ok(())
    }

    async fn generate_with_deltas(
        &self,
        source: ChatCompletionSource,
        config: &ChatCompletionApiConfig,
        endpoint_path: &str,
        payload: &Value,
        _on_delta: &mut (dyn FnMut(ChatCompletionStreamDelta) + Send),
    ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
        self.generate(source, config, endpoint_path, payload).await
    }

    async fn close_provider_session(&self, _session_id: &str) {}

    fn describe_request<'a>(
        &self,
        _source: ChatCompletionSource,
        config: &ChatCompletionApiConfig,
        endpoint_path: &str,
        payload: &'a Value,
        _call: GenerationCall,
    ) -> Result<WireRequest<'a>, DomainError> {
        Ok(WireRequest {
            http: RequestDescriptionDto {
                transport: RequestTransportDto::Http,
                method: "POST".to_string(),
                url: format!("{}{}", config.base_url.trim_end_matches('/'), endpoint_path),
                headers: vec![RequestHeaderDto {
                    name: "content-type".to_string(),
                    value: "application/json".to_string(),
                }],
            },
            body: Cow::Borrowed(payload),
        })
    }
}

async fn save_test_character(
    repo: &Arc<dyn CharacterRepository>,
    name: &str,
    world: &str,
    initvar: Value,
) {
    let raw = json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "name": name,
        "description": "Keeper of the Silver Archive",
        "personality": "Composed",
        "scenario": "Library at dusk",
        "first_mes": "Welcome.",
        "data": {
            "name": name,
            "description": "Keeper of the Silver Archive",
            "personality": "Composed",
            "scenario": "Library at dusk",
            "first_mes": "Welcome.",
            "extensions": {
                "world": world,
                "initvar": initvar,
            }
        }
    });
    repo.create_with_avatar(name, &raw.to_string(), None, None)
        .await
        .expect("create test character");
}

async fn save_test_chat(
    repo: &Arc<SqliteChatRepository>,
    character: &str,
    file_name: &str,
    messages: Vec<ChatMessage>,
) {
    let mut chat = Chat::new("User", character);
    chat.file_name = Some(file_name.to_string());
    chat.messages = messages;
    repo.save(&chat).await.expect("save test chat");
}

async fn save_openai_secret(repo: &Arc<SqliteSecretRepository>, key: &str) {
    let mut secrets = Secrets::new();
    secrets.write_secret(
        "api_key_openai".to_string(),
        key.to_string(),
        "test".to_string(),
    );
    repo.save(&secrets).await.expect("save test api key");
}

#[tokio::test]
async fn prompt_template_five_scopes_readonly_preview_and_single_commit_idempotency() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let book = "Chronicle";
    let char_name = "Alice";
    let chat_file = "alice_tpl.jsonl";
    let stable_chat_id = "stable-alice-tpl";

    save_test_character(
        &fixture.character_repository,
        char_name,
        book,
        json!({ "hp": 100, "mana": 50 }),
    )
    .await;

    let mut init_entry = WorldEntry::new_default(book, 1, 0);
    init_entry.comment = "[initvar]".to_string();
    init_entry.content = r#"{"gold": 25}"#.to_string();
    let mut lore_entry = WorldEntry::new_default(book, 2, 1);
    lore_entry.comment = "Vault Lore".to_string();
    lore_entry.keys = vec!["vault".to_string()];
    lore_entry.content = "Secrets of the Vault".to_string();
    fixture
        .world_info_engine
        .upsert_entries_batch(book, vec![init_entry, lore_entry])
        .await
        .expect("seed world book");

    let mut global_vars = Map::new();
    global_vars.insert("world_day".to_string(), json!(7));
    fixture
        .chat_state_service
        .set_global_variables(global_vars)
        .await
        .expect("seed global vars");

    let mut msg0_val =
        serde_json::to_value(ChatMessage::character(char_name, "Opening line")).expect("msg val");
    let mut msg_vars = Map::new();
    msg_vars.insert("mood".to_string(), json!("calm"));
    set_message_vars(&mut msg0_val, msg_vars);
    let msg0: ChatMessage = serde_json::from_value(msg0_val).expect("msg roundtrip");
    save_test_chat(&fixture.chat_repository, char_name, chat_file, vec![msg0]).await;

    let template = concat!(
        "<% setvar('tmp', 99, { scope: 'cache' }); ",
        "setvar('hp', 80); ",
        "setvar('world_day', 8, { scope: 'global' }); %>",
        "@INJECT(id=dyn_rule, role=system, priority=10) Dynamic note\n",
        "@INJECT(id=static_rule, static=true, priority=5) Static note\n",
        "day=<%- getvar('world_day', { scope: 'global' }) %>|",
        "hp=<%- getvar('hp') %>|",
        "init_hp=<%- getvar('hp', { scope: 'initial' }) %>|",
        "gold=<%- getvar('gold') %>|",
        "mood=<%- getmessagevar('mood') %>|",
        "tmp=<%- getvar('tmp', { scope: 'cache' }) %>|",
        "wi=<%- getwi('Chronicle', 'Vault Lore') %>|",
        "char=<%- getchar('name') %>|",
        "pair=<%- subst('{{user}}/{{char}}') %>"
    );

    let preview = fixture
        .prompt_template_service
        .preview_template(PromptTemplatePreviewRequestDto {
            template: template.to_string(),
            source_label: Some("preview:test".to_string()),
            character_name: Some(char_name.to_string()),
            chat_file: Some(chat_file.to_string()),
            group_id: None,
            stable_chat_id: Some(stable_chat_id.to_string()),
            user_name: Some("Traveler".to_string()),
            message_index: Some(0),
            active_world_books: vec![book.to_string()],
        })
        .await
        .expect("preview_template succeeds");

    assert!(
        preview.errors.is_empty(),
        "unexpected errors: {:?}",
        preview.errors
    );
    assert!(
        preview.rendered.contains(
            "day=8|hp=80|init_hp=100|gold=25|mood=calm|tmp=99|wi=Secrets of the Vault|char=Alice|pair=Traveler/Alice"
        ),
        "rendered mismatch: {}",
        preview.rendered
    );
    assert!(
        preview
            .mutations
            .iter()
            .any(|m| m.scope == "local" && m.key == "hp"),
        "expected local hp mutation preview: {:?}",
        preview.mutations
    );
    assert!(
        preview
            .mutations
            .iter()
            .any(|m| m.scope == "global" && m.key == "world_day"),
        "expected global world_day mutation preview: {:?}",
        preview.mutations
    );
    assert_eq!(preview.injects.len(), 2, "expected two @INJECT directives");

    // ReadOnlyPreview MUST leave SQLite completely untouched (zero dirty writes).
    let persisted_global = fixture
        .chat_state_service
        .get_global_variables()
        .await
        .expect("read global vars");
    assert_eq!(
        persisted_global.get("world_day"),
        Some(&json!(7)),
        "ReadOnlyPreview mutated persisted global variables!"
    );
    let loaded_chat = fixture
        .chat_repository
        .get_chat(char_name, chat_file)
        .await
        .expect("load chat");
    let raw_messages: Vec<Value> = loaded_chat
        .messages
        .iter()
        .map(|m| serde_json::to_value(m).expect("serialize msg"))
        .collect();
    let effective = fixture
        .chat_state_service
        .resolve_effective_state(stable_chat_id, &raw_messages, Some(0), None)
        .await
        .expect("resolve state");
    assert!(
        effective.state_id.is_empty(),
        "ReadOnlyPreview unexpectedly created a persisted state version: {}",
        effective.state_id
    );

    // AI output side-effect atomic single-commit idempotency under concurrency (local + global).
    let output_req = OutputSideEffectRequestDto {
        character_name: Some(char_name.to_string()),
        chat_file: Some(chat_file.to_string()),
        group_id: None,
        stable_chat_id: stable_chat_id.to_string(),
        message_index: 0,
        swipe_id: 0,
        content: "<% setvar('hp', 77); addvar('score', 5); addvar('world_day', 1, { scope: 'global' }); %>Done".to_string(),
        parent_state_id: None,
        run_id: None,
        user_name: Some("Traveler".to_string()),
        active_world_books: vec![book.to_string()],
        base_message_vars: None,
    };
    let (res_a, res_b) = tokio::join!(
        fixture
            .prompt_template_service
            .apply_output_side_effects(output_req.clone()),
        fixture
            .prompt_template_service
            .apply_output_side_effects(output_req.clone()),
    );
    let res_a = res_a.expect("concurrent side effect A");
    let res_b = res_b.expect("concurrent side effect B");
    assert_ne!(
        res_a.applied, res_b.applied,
        "exactly one concurrent caller must commit the side effect"
    );
    let first = if res_a.applied { res_a } else { res_b };
    assert!(first.state_id.is_some());
    assert_eq!(first.next_variables.get("hp"), Some(&json!(77)));
    assert_eq!(first.next_variables.get("score"), Some(&json!(5)));
    assert_eq!(first.rendered_text, "Done");

    // Global variable updated atomically inside the same SQLite transaction (7 -> 8 once).
    let global_after_first = fixture
        .chat_state_service
        .get_global_variables()
        .await
        .expect("read global vars after atomic commit");
    assert_eq!(global_after_first.get("world_day"), Some(&json!(8)));

    // Re-running with same (chat_id, msg_idx, swipe_id, content_sha256) must be a strict no-op.
    let mut second_req = output_req.clone();
    second_req.parent_state_id = first.state_id.clone();
    let second = fixture
        .prompt_template_service
        .apply_output_side_effects(second_req)
        .await
        .expect("second duplicate side effect call");
    assert!(
        !second.applied,
        "duplicate output must not re-apply side effects"
    );
    assert_eq!(second.idempotency_key, first.idempotency_key);
    assert_eq!(second.next_variables.get("score"), Some(&json!(5)));
    let global_after_dup = fixture
        .chat_state_service
        .get_global_variables()
        .await
        .expect("read global vars after duplicate");
    assert_eq!(global_after_dup.get("world_day"), Some(&json!(8)));

    // Transaction rollback check: when the state insert fails inside the atomic commit
    // (colliding state_id), global variables MUST roll back untouched in user settings.
    let rollback_ws = "ws_atomic_rollback_test";
    let mut seed_version = tt_domain::models::chat_state::ChatStateVersion::empty_root(
        rollback_ws,
        chrono::Utc::now().timestamp_millis(),
    );
    seed_version.state_id = "existing-state-id".to_string();
    fixture
        .agent_repository
        .commit_state(seed_version)
        .await
        .expect("seed existing state for collision rollback test");

    let mut poisoned_version = tt_domain::models::chat_state::ChatStateVersion::empty_root(
        rollback_ws,
        chrono::Utc::now().timestamp_millis(),
    );
    poisoned_version.state_id = "existing-state-id".to_string();
    poisoned_version
        .variables
        .insert("poison".to_string(), json!(true));
    let rollback_err = fixture
        .agent_repository
        .commit_output_side_effect_atomic(
            tt_ports::repositories::chat_state_repository::AtomicOutputSideEffectCommit {
                workspace_key: rollback_ws.to_string(),
                idempotency_key: "forced-rollback-key".to_string(),
                version: poisoned_version,
                binding: None,
                global_variables_update: Some(Map::from_iter([("world_day".into(), json!(999))])),
            },
        )
        .await
        .expect_err("colliding state_id must fail atomic commit");
    assert!(!rollback_err.to_string().is_empty());
    let global_after_rollback = fixture
        .chat_state_service
        .get_global_variables()
        .await
        .expect("read global vars after rollback");
    assert_eq!(
        global_after_rollback.get("world_day"),
        Some(&json!(8)),
        "global variable write must roll back when branch state commit fails"
    );
    assert!(
        fixture
            .chat_state_service
            .get_output_side_effect_state(rollback_ws, "forced-rollback-key")
            .await
            .expect("check rolled-back idempotency key")
            .is_none(),
        "idempotency key must not be persisted when transaction rolls back"
    );

    // Different swipe_id on the same message creates a distinct idempotency key and applies once.
    let mut swipe1_req = output_req;
    swipe1_req.swipe_id = 1;
    swipe1_req.parent_state_id = first.state_id.clone();
    let swipe1 = fixture
        .prompt_template_service
        .apply_output_side_effects(swipe1_req)
        .await
        .expect("swipe 1 side effect");
    assert!(swipe1.applied, "new swipe_id must apply side effects");
    assert_ne!(swipe1.idempotency_key, first.idempotency_key);
    assert_eq!(swipe1.next_variables.get("score"), Some(&json!(10)));
    let global_after_swipe1 = fixture
        .chat_state_service
        .get_global_variables()
        .await
        .expect("read global vars after swipe 1");
    assert_eq!(global_after_swipe1.get("world_day"), Some(&json!(9)));

    // Atomic compiled-context commit persists both branch state and globals in one transaction.
    let mut compiled_vars = Map::new();
    compiled_vars.insert("turn_flag".to_string(), json!("committed"));
    let mut compiled_globals = global_after_swipe1.clone();
    compiled_globals.insert("world_day".to_string(), json!(10));
    let committed = fixture
        .chat_state_service
        .commit_compiled_context_state(
            None,
            &tt_domain::models::chat_state::ChatStateVersion::empty_root(
                rollback_ws,
                chrono::Utc::now().timestamp_millis(),
            ),
            compiled_vars,
            tt_domain::models::chat_state::SceneWorkingSet::default(),
            Some(compiled_globals),
        )
        .await
        .expect("atomic compiled context state commit")
        .expect("branch state version created");
    assert_eq!(
        committed.variables.get("turn_flag"),
        Some(&json!("committed"))
    );
    assert_eq!(
        fixture
            .chat_state_service
            .get_global_variables()
            .await
            .unwrap()
            .get("world_day"),
        Some(&json!(10))
    );
}

#[tokio::test]
async fn context_compiler_provenance_persists_in_llm_api_log_and_strips_wire_field() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let char_name = "Alice";
    let chat_file = "alice_prov.jsonl";
    let book = "ProvBook";

    save_test_character(
        &fixture.character_repository,
        char_name,
        book,
        json!({ "hp": 88 }),
    )
    .await;
    let mut entry = WorldEntry::new_default(book, 1, 0);
    entry.comment = "Citadel Rule".to_string();
    entry.keys = vec!["citadel".to_string()];
    entry.content = "The Citadel floats above the sea.".to_string();
    fixture
        .world_info_engine
        .upsert_entries_batch(book, vec![entry])
        .await
        .expect("seed world book");

    let msg0 = ChatMessage::user("Traveler", "Tell me about the citadel.");
    save_test_chat(&fixture.chat_repository, char_name, chat_file, vec![msg0]).await;

    let preset_doc = JsonDocument::from_serialize(&json!({
        "prompts": [
            {
                "identifier": "main",
                "name": "Main System",
                "role": "system",
                "content": "You are {{char}}. <% setvar('seen', 1); %>Current HP=<%- getvar('hp') %>.",
                "enabled": true
            },
            { "identifier": "chatHistory", "marker": true, "enabled": true }
        ],
        "prompt_order": [{
            "character_id": 100001,
            "order": [
                { "identifier": "main", "enabled": true },
                { "identifier": "chatHistory", "enabled": true }
            ]
        }]
    }))
    .expect("preset doc");
    fixture
        .preset_repository
        .save_preset("ProvPreset", &PresetType::OpenAI, preset_doc)
        .await
        .expect("save preset");

    let compiled = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextRequest {
            chat_ref: AgentChatRef::Character {
                character_id: char_name.to_string(),
                file_name: chat_file.to_string(),
            },
            stable_chat_id: "stable-prov-test".to_string(),
            generation_type: "normal".to_string(),
            preset_name: Some("ProvPreset".to_string()),
            inline_preset: None,
            connection_ref: None,
            model_id: Some("gpt-4o".to_string()),
            user_name: Some("Traveler".to_string()),
            persona_description: None,
            extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
            compilation_mode: CompilationMode::Standard,
            read_only_preview: true,
            agent_system_prompt: None,
            agent_task_prompt: None,
            cache_scope_suffix: None,
            up_to_message_count: None,
            world_info_budget_pct: None,
            world_info_hard_token_cap: Some(1200),
            evaluate_ejs: true,
            extension_prompts: Vec::new(),
            include_world_info: true,
        })
        .await
        .expect("compile_chat_context succeeds");

    let mut req_dto = compiled
        .to_chat_completion_request_dto(false)
        .expect("build chat completion request dto with provenance");
    assert!(
        req_dto.payload.contains_key("_tauritavern_provenance"),
        "compiled request DTO should carry internal _tauritavern_provenance before preparation"
    );
    assert!(
        compiled
            .provenance
            .template_trace
            .as_ref()
            .is_some_and(|t| t.mutations.iter().any(|m| m.key == "seen")),
        "expected EJS template mutation trace in provenance: {:?}",
        compiled.provenance.template_trace
    );
    assert!(
        compiled
            .provenance
            .world_info_trace
            .as_ref()
            .is_some_and(|w| !w.entries.is_empty()),
        "expected world_info_trace in provenance"
    );

    // Wire ChatCompletionService with LoggingChatCompletionRepository + RecordingChatCompletionRepo.
    let secret_repo = Arc::new(SqliteSecretRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    save_openai_secret(&secret_repo, "sk-contract-test").await;

    let recorded_entry_id = Arc::new(StdMutex::new(None::<u64>));
    let log_published = Arc::new(Notify::new());
    let id_clone = Arc::clone(&recorded_entry_id);
    let notify_clone = Arc::clone(&log_published);
    let log_store = Arc::new(LlmApiLogStore::with_publisher(
        temp.path().join("llm-logs"),
        move |entry| {
            *id_clone.lock().unwrap() = Some(entry.id);
            notify_clone.notify_waiters();
        },
    ));
    log_store.set_stream_enabled(true);
    let recording_repo = Arc::new(RecordingChatCompletionRepo::new());
    let logging_repo: Arc<dyn ChatCompletionRepository> = Arc::new(
        LoggingChatCompletionRepository::new(recording_repo.clone(), Arc::clone(&log_store)),
    );
    let generation_runtime = Arc::new(GenerationRuntime::new(None, false));
    let ios_policy = tt_domain::ios_policy::resolve_ios_policy_activation_report(
        tt_domain::ios_policy::IosPolicyScope::Ignored,
        None,
        None,
    )
    .expect("ios policy");
    let chat_completion_service = ChatCompletionService::new(
        logging_repo,
        secret_repo,
        fixture.settings_repository.clone(),
        Arc::new(SqlitePromptCacheRepository::new(Arc::clone(
            &fixture.sqlite_library,
        ))),
        Arc::clone(&generation_runtime),
        ios_policy,
    );

    req_dto
        .payload
        .insert("chat_completion_source".to_string(), json!("openai"));
    req_dto.payload.insert("model".to_string(), json!("gpt-4o"));

    let registered = generation_runtime
        .register_request("prov-req-1")
        .expect("register request");
    let _ = chat_completion_service
        .generate_request(registered, req_dto)
        .await
        .expect("chat_completion_service.generate_request succeeds");

    // Upstream wire payload MUST NOT leak `_tauritavern_provenance`.
    let sent = recording_repo.recorded_payloads.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].get("_tauritavern_provenance").is_none(),
        "internal _tauritavern_provenance leaked onto wire payload!"
    );

    // Wait deterministically for background log store write completion.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if recorded_entry_id.lock().unwrap().is_some() {
                break;
            }
            let notified = log_published.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if recorded_entry_id.lock().unwrap().is_some() {
                break;
            }
            notified.await;
        }
    })
    .await
    .expect("LLM API log persisted");

    let log_id = recorded_entry_id.lock().unwrap().expect("log id");
    let view = log_store.get_view(log_id).await.expect("load log view");
    let persisted_prov = view
        .provenance
        .expect("LlmApiLogViewDto must include persisted PromptProvenanceDto");
    assert!(!persisted_prov.pieces.is_empty());
    assert!(persisted_prov.total_tokens > 0);
    assert!(
        persisted_prov
            .template_trace
            .as_ref()
            .is_some_and(|t| t.mutations.iter().any(|m| m.key == "seen"))
    );
    assert!(
        persisted_prov
            .world_info_trace
            .as_ref()
            .is_some_and(|w| !w.entries.is_empty())
    );
}

#[tokio::test]
async fn tavern_helper_variables_lorebook_messages_regex_slash_and_concurrent_stream_stop() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let char_name = "Alice";
    let chat_file = "alice_th.jsonl";
    let book = "HelperBook";
    let preset_name = "HelperPreset";

    save_test_character(&fixture.character_repository, char_name, book, json!({})).await;
    save_test_chat(
        &fixture.chat_repository,
        char_name,
        chat_file,
        vec![ChatMessage::character(char_name, "Initial greeting")],
    )
    .await;
    let preset_doc = JsonDocument::from_serialize(&json!({
        "prompts": [
            { "identifier": "main", "role": "system", "content": "Helper test", "enabled": true },
            { "identifier": "chatHistory", "marker": true, "enabled": true }
        ],
        "prompt_order": [{
            "character_id": 100001,
            "order": [
                { "identifier": "main", "enabled": true },
                { "identifier": "chatHistory", "enabled": true }
            ]
        }]
    }))
    .expect("preset doc");
    fixture
        .preset_repository
        .save_preset(preset_name, &PresetType::OpenAI, preset_doc)
        .await
        .expect("save preset");

    let secret_repo = Arc::new(SqliteSecretRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    save_openai_secret(&secret_repo, "sk-helper-test").await;

    let recording_repo = Arc::new(RecordingChatCompletionRepo::new());
    let generation_runtime = Arc::new(GenerationRuntime::new(None, false));
    let ios_policy = tt_domain::ios_policy::resolve_ios_policy_activation_report(
        tt_domain::ios_policy::IosPolicyScope::Ignored,
        None,
        None,
    )
    .expect("ios policy");
    let chat_completion_service = Arc::new(ChatCompletionService::new(
        recording_repo.clone(),
        secret_repo,
        fixture.settings_repository.clone(),
        Arc::new(SqlitePromptCacheRepository::new(Arc::clone(
            &fixture.sqlite_library,
        ))),
        Arc::clone(&generation_runtime),
        ios_policy,
    ));
    let chat_history_coordinator = Arc::new(ChatHistoryCoordinator::new(
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    ));
    let chat_commit_service = Arc::new(ChatCommitService::new(
        fixture.chat_repository.clone(),
        chat_history_coordinator,
    ));

    let th = TavernHelperService::new(
        fixture.chat_state_service.clone(),
        fixture.world_info_engine.clone(),
        fixture.world_info_repository.clone(),
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
        chat_commit_service,
        fixture.character_repository.clone(),
        fixture.preset_repository.clone(),
        fixture.regex_service.clone(),
        fixture.context_compiler.clone(),
        chat_completion_service,
        Arc::clone(&generation_runtime),
        fixture.llm_connection_service.clone(),
    );

    let ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: char_name.to_string(),
            file_name: chat_file.to_string(),
        }),
        stable_chat_id: Some("stable-th-1".to_string()),
        character_name: Some(char_name.to_string()),
        user_name: Some("Player".to_string()),
        preset_name: Some(preset_name.to_string()),
        message_id: Some(0),
        swipe_id: Some(0),
    };

    // 1. Variables (chat + nested dot-path delete).
    let mut chat_vars = Map::new();
    chat_vars.insert("stats".to_string(), json!({ "hp": 100, "mp": 40 }));
    let res = th
        .insert_or_assign_variables(
            &ctx,
            chat_vars,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                ..Default::default()
            },
        )
        .await
        .expect("insert chat vars");
    assert!(res.state_id.is_some());
    assert_eq!(res.variables["stats"]["hp"], json!(100));

    let after_del = th
        .delete_variable(
            &ctx,
            "stats.mp",
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                ..Default::default()
            },
        )
        .await
        .expect("delete nested variable");
    assert!(after_del.variables["stats"].get("mp").is_none());
    assert_eq!(after_del.variables["stats"]["hp"], json!(100));

    // 2. Lossless single-entry WorldInfo CRUD.
    let mut entry = WorldEntry::new_default(book, 0, 0);
    entry.comment = "Sword Spec".to_string();
    entry.keys = vec!["sword".to_string()];
    entry.content = "Silver blade".to_string();
    let created_entries = th
        .create_lorebook_entries(book, vec![entry.into()])
        .await
        .expect("create lorebook entry");
    assert_eq!(created_entries.len(), 1);
    let uid = created_entries[0].uid;

    let fetched = th
        .get_lorebook_entries(
            book,
            Some(&TavernLorebookEntryFilterDto {
                uids: Some(vec![uid]),
                ..Default::default()
            }),
        )
        .await
        .expect("get lorebook entry");
    assert_eq!(fetched.len(), 1);
    assert_eq!(fetched[0].content, "Silver blade");

    let mut updated_entry = fetched[0].clone();
    updated_entry.content = "Enchanted silver blade".to_string();
    th.set_lorebook_entries(book, vec![updated_entry.into()])
        .await
        .expect("set lorebook entry");
    assert_eq!(
        th.get_lorebook_entries(book, None).await.unwrap()[0].content,
        "Enchanted silver blade"
    );

    // 3. Chat messages CRUD.
    let added = th
        .create_chat_messages(
            &ctx,
            vec![TavernCreateChatMessageDto {
                role: "user".to_string(),
                name: Some("Player".to_string()),
                message: "Draw the sword".to_string(),
                is_hidden: false,
                insert_at: None,
                extra: None,
            }],
        )
        .await
        .expect("create chat message");
    assert_eq!(added.len(), 1);
    assert_eq!(th.get_last_message_id(&ctx).await.unwrap(), 1);

    th.set_chat_messages(
        &ctx,
        vec![TavernChatMessagePatchDto {
            message_id: 1,
            message: Some("Draw the enchanted sword".to_string()),
            name: None,
            role: None,
            is_hidden: None,
            swipe_id: None,
            swipes: None,
            extra: None,
        }],
    )
    .await
    .expect("patch chat message");
    let msgs = th
        .get_chat_messages(&ctx, "0-1", &TavernChatMessagesOptionsDto::default())
        .await
        .expect("get chat messages");
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[1].message, "Draw the enchanted sword");

    // 4. 3-Layer Regex execution order: Global -> Preset -> Scoped.
    let mk_regex = |id: &str, find: &str, replace: &str| RegexScript {
        id: id.to_string(),
        script_name: id.to_string(),
        find_regex: find.to_string(),
        replace_string: replace.to_string(),
        trim_strings: Vec::new(),
        placement: vec![2], // AiOutput
        disabled: false,
        markdown_only: true,
        prompt_only: false,
        run_on_edit: false,
        substitute_regex: 0,
        min_depth: None,
        max_depth: None,
        extra: Map::new(),
    };
    th.replace_tavern_regexes(
        &ctx,
        RegexScriptScope::Global,
        vec![mk_regex("g1", "foo", "bar")],
    )
    .await
    .expect("set global regex");
    th.replace_tavern_regexes(
        &ctx,
        RegexScriptScope::Preset,
        vec![mk_regex("p1", "bar", "baz")],
    )
    .await
    .expect("set preset regex");
    th.replace_tavern_regexes(
        &ctx,
        RegexScriptScope::Scoped,
        vec![mk_regex("s1", "baz", "QUX")],
    )
    .await
    .expect("set scoped regex");

    let all_regexes = th
        .get_tavern_regexes(&ctx, &TavernRegexQueryDto::default())
        .await
        .expect("get regexes");
    assert_eq!(all_regexes.len(), 3);
    let formatted = th
        .format_as_tavern_regexed_string(
            &ctx,
            &TavernFormatRegexRequestDto {
                text: "foo".to_string(),
                placement: 2,
                is_markdown: true,
                is_prompt: false,
                is_edit: false,
                depth: Some(0),
            },
        )
        .await
        .expect("format regex");
    assert_eq!(
        formatted, "QUX",
        "regex layers must chain Global -> Preset -> Scoped"
    );

    // 5. High-frequency triggerSlash subset & fail-fast on unsupported commands/closures.
    let pipe_res = th
        .trigger_slash(
            &ctx,
            "/setvar key=gold 10 | /addvar key=gold 5 | /getvar gold | /echo Gold={{pipe}}",
        )
        .await
        .expect("triggerSlash pipeline");
    assert_eq!(pipe_res.pipe, "Gold=15");
    assert_eq!(pipe_res.echoes, vec!["Gold=15"]);
    assert!(pipe_res.mutated_variables);

    let unsupported_cmd = th.trigger_slash(&ctx, "/bg castle.png").await;
    assert!(
        matches!(&unsupported_cmd, Err(ApplicationError::ValidationError(msg)) if msg.contains("Unsupported")),
        "unsupported slash command must fail fast with Unsupported error, got: {unsupported_cmd:?}"
    );
    let unsupported_closure = th.trigger_slash(&ctx, "{: /echo hi :}").await;
    assert!(
        matches!(&unsupported_closure, Err(ApplicationError::ValidationError(msg)) if msg.contains("Unsupported")),
        "unsupported STscript closure must fail fast with Unsupported error, got: {unsupported_closure:?}"
    );

    // 6. Concurrent streaming generation + immediate stopGenerationById / stopAllGeneration.
    let ctrl_a = recording_repo.register_stream_control("STREAM_MARKER_A");
    let ctrl_b = recording_repo.register_stream_control("STREAM_MARKER_B");

    let started_a = th
        .generate(
            &ctx,
            TavernGenerateConfigDto {
                generation_id: Some("gen_a".to_string()),
                user_input: Some("STREAM_MARKER_A".to_string()),
                should_stream: true,
                model_id: Some("gpt-4o".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("start concurrent stream A");
    let started_b = th
        .generate(
            &ctx,
            TavernGenerateConfigDto {
                generation_id: Some("gen_b".to_string()),
                user_input: Some("STREAM_MARKER_B".to_string()),
                should_stream: true,
                model_id: Some("gpt-4o".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("start concurrent stream B");
    assert!(started_a.streaming && started_b.streaming);

    tokio::time::timeout(Duration::from_secs(5), ctrl_a.wait_started())
        .await
        .expect("stream A started");
    tokio::time::timeout(Duration::from_secs(5), ctrl_b.wait_started())
        .await
        .expect("stream B started");

    ctrl_a.release_first.notify_waiters();
    let stream_a_id = started_a.stream_id.expect("stream_a id");
    let batch = generation_runtime
        .read_stream(&stream_a_id, 0)
        .await
        .expect("read stream A token");
    assert!(
        batch.events.iter().any(|e| matches!(
            e,
            GenerationStreamEventDto::Chunk { data, .. } if data.contains("chunk-1")
        )),
        "expected streamed chunk-1 from stream A: {:?}",
        batch.events
    );

    // Stop only stream A: stream A cancels immediately while stream B stays alive.
    let stopped_a = th.stop_generation_by_id("gen_a").await.expect("stop gen_a");
    assert_eq!(stopped_a.stopped_ids, vec!["gen_a".to_string()]);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !ctrl_a.cancelled.load(Ordering::SeqCst) {
            let n = ctrl_a.cancelled_notify.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if ctrl_a.cancelled.load(Ordering::SeqCst) {
                break;
            }
            n.await;
        }
    })
    .await
    .expect("stream A cancelled deterministically");
    assert!(
        !ctrl_b.cancelled.load(Ordering::SeqCst),
        "stopping gen_a must not cancel independent concurrent stream gen_b"
    );

    // stop_all_generation cancels remaining stream B immediately.
    let stopped_all = th.stop_all_generation().await.expect("stop all");
    assert!(stopped_all.stopped_ids.contains(&"gen_b".to_string()));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !ctrl_b.cancelled.load(Ordering::SeqCst) {
            let n = ctrl_b.cancelled_notify.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if ctrl_b.cancelled.load(Ordering::SeqCst) {
                break;
            }
            n.await;
        }
    })
    .await
    .expect("stream B cancelled deterministically");
}

#[tokio::test]
async fn agent_output_side_effect_failure_halts_in_partial_success_with_exact_swipe_and_group_lookup()
 {
    use tt_ports::repositories::chat_commit_repository::ChatCommitOperation;

    let temp = tempfile::tempdir().expect("tempdir");
    // Round 1 writes a reply with a broken EJS template and commits to chat;
    // round 2 MUST NEVER run because the side-effect failure halts the run in PartialSuccess.
    let responses = vec![
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Writing and committing reply.",
                    "tool_calls": [
                        {
                            "id": "call_write_broken_ejs",
                            "type": "function",
                            "function": {
                                "name": "workspace_write_file",
                                "arguments": "{\"path\":\"output/main.md\",\"content\":\"<% throw new Error('template_boom'); %>Committed draft\"}"
                            }
                        },
                        {
                            "id": "call_commit_broken_ejs",
                            "type": "function",
                            "function": {
                                "name": "workspace_commit",
                                "arguments": "{}"
                            }
                        }
                    ]
                }
            }]
        }),
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_finish_never_reached",
                        "type": "function",
                        "function": {
                            "name": "workspace_finish",
                            "arguments": "{}"
                        }
                    }]
                }
            }]
        }),
    ];
    let fixture = agent_runtime_fixture_with_responses(temp.path(), responses);
    let profile = resolve_contract_profile(&fixture).await;

    // Seed character chat with message index 0 at top-level ST JSONL `swipe_id == 2`.
    let label = "side_effect_fail";
    let file_name = format!("{label}.jsonl");
    let mut msg0 = ChatMessage::character("Alice", "Original swipe 0");
    msg0.additional.insert("swipe_id".to_string(), json!(2));
    msg0.additional.insert(
        "swipes".to_string(),
        json!(["Original swipe 0", "Swipe 1", "Swipe 2"]),
    );
    save_test_chat(&fixture.chat_repository, "Alice", &file_name, vec![msg0]).await;

    let mut run = contract_run(
        "run_side_effect_failure_contract",
        AgentRunPresentation::Foreground,
        &profile,
    );
    run.target = tt_domain::models::agent::AgentRunTarget::Chat(
        tt_domain::models::agent::AgentChatRunTarget {
            stable_chat_id: format!("stable-{label}"),
            chat_ref: AgentChatRef::Character {
                character_id: "Alice".to_string(),
                file_name: file_name.clone(),
            },
            generation_type: "normal".to_string(),
            skill_scope_refs: Default::default(),
            persist_base_state_id: None,
            input_message_count: None,
            presentation: AgentRunPresentation::Foreground,
        },
    );
    fixture
        .agent_repository
        .create_run(&run)
        .await
        .expect("create run");

    let prompt_snapshot = json!({
        "chatCompletionPayload": chat_request(label).payload,
    });
    let (_cancel_sender, mut cancel_receiver) = watch::channel(false);

    let resolver_service = fixture.service.clone();
    let resolver_repo = fixture.agent_repository.clone();
    let resolver_run_id = run.id.clone();
    let resolver = async move {
        let mut resolved_commits = 0usize;
        loop {
            let notified = resolver_repo.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let events = read_agent_events(&resolver_repo, &resolver_run_id).await;
            for event in events
                .iter()
                .filter(|event| event.event_type == "chat_commit_requested")
                .skip(resolved_commits)
            {
                resolver_service
                    .resolve_chat_commit(AgentResolveChatCommitDto {
                        run_id: resolver_run_id.clone(),
                        commit_id: event.payload["commitId"].as_str().unwrap().to_string(),
                        message_id: Some("0".to_string()),
                        error: None,
                    })
                    .await?;
                resolved_commits += 1;
            }
            let current = resolver_repo
                .load_run(&resolver_run_id)
                .await
                .expect("load run");
            if matches!(
                current.status,
                AgentRunStatus::Completed
                    | AgentRunStatus::PartialSuccess
                    | AgentRunStatus::Cancelled
                    | AgentRunStatus::Failed
            ) {
                return Ok(());
            }
            notified.await;
        }
    };

    let _loop_res = execute_agent_loop_with_host_resolver(
        fixture.service.clone(),
        run.id.clone(),
        prompt_snapshot,
        profile,
        &mut cancel_receiver,
        resolver,
    )
    .await;

    let terminal = fixture
        .agent_repository
        .load_run(&run.id)
        .await
        .expect("load terminal run");
    assert_eq!(
        terminal.status,
        AgentRunStatus::PartialSuccess,
        "output side-effect failure after host commit must halt run in PartialSuccess, not swallow error"
    );
    assert_eq!(
        fixture.model_gateway.requests().await.len(),
        1,
        "agent loop must halt immediately without running round 2 after side-effect failure"
    );

    let events = read_agent_events(&fixture.agent_repository, &run.id).await;
    let se_fail = events
        .iter()
        .find(|e| e.event_type == "output_side_effects_failed")
        .expect("output_side_effects_failed event emitted");
    assert_eq!(se_fail.level, AgentRunEventLevel::Error);
    assert_eq!(se_fail.payload["swipeId"], json!(2));
    assert_eq!(
        se_fail.payload["retryAction"],
        json!("prompt_template_handle:apply_output_side_effects")
    );
    assert!(
        se_fail.payload["message"]
            .as_str()
            .unwrap_or_default()
            .contains("template_boom"),
        "expected root EJS error in event payload: {:?}",
        se_fail.payload
    );
    assert!(
        events.iter().any(|e| e.event_type == "run_partial_success"),
        "expected run_partial_success terminal event"
    );

    // 2. Verify exact absolute-index raw message lookup on group chats (O(1) by msg_idx).
    let chat_history_coordinator = Arc::new(ChatHistoryCoordinator::new(
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    ));
    let chat_commit_service = Arc::new(ChatCommitService::new(
        fixture.chat_repository.clone(),
        chat_history_coordinator,
    ));
    let group_id = "grp_exact_swipe_test";
    let group_jsonl = [
        json!({ "chat_metadata": { "integrity": "g-int-1" } }).to_string(),
        json!({ "name": "User", "is_user": true, "mes": "m0" }).to_string(),
        json!({ "name": "Alice", "is_user": false, "mes": "m1", "swipe_id": 1 }).to_string(),
        json!({ "name": "Bob", "is_user": false, "mes": "m2", "swipe_id": 4 }).to_string(),
    ]
    .join("\n");
    let begin = chat_commit_service
        .begin(
            tt_application::dto::chat_history_dto::ChatHistoryLocator::Group {
                chat_id: group_id.to_string(),
            },
            ChatCommitOperation::Payload {
                force: true,
                cold_source: None,
            },
        )
        .await
        .expect("begin group chat commit");
    chat_commit_service
        .append(&begin.session_id, 0, group_jsonl.as_bytes())
        .await
        .expect("append group jsonl");
    chat_commit_service
        .finish(
            &begin.session_id,
            group_jsonl.len() as u64,
            tt_application::dto::chat_history_dto::CurrentCommitReason::Mutation,
        )
        .await
        .expect("finish group commit");

    let msg2 = fixture
        .chat_repository
        .get_group_chat_raw_message(group_id, 2)
        .await
        .expect("read group raw msg 2")
        .expect("msg 2 present");
    assert_eq!(msg2["swipe_id"], json!(4));
    assert_eq!(msg2["mes"], json!("m2"));
    assert!(
        fixture
            .chat_repository
            .get_group_chat_raw_message(group_id, 99)
            .await
            .expect("out-of-bounds query succeeds with None")
            .is_none()
    );

    // 3. Global-only commit_compiled_context_state goes through unified transactional port.
    let base = tt_domain::models::chat_state::ChatStateVersion::empty_root(
        "ws_global_only_tx",
        chrono::Utc::now().timestamp_millis(),
    );
    let mut only_globals = Map::new();
    only_globals.insert("era".to_string(), json!("gold"));
    let branch_res = fixture
        .chat_state_service
        .commit_compiled_context_state(
            None,
            &base,
            base.variables.clone(),
            base.scene_working_set.clone(),
            Some(only_globals),
        )
        .await
        .expect("global-only atomic commit succeeds");
    assert!(
        branch_res.is_none(),
        "no branch row created for global-only"
    );
    assert_eq!(
        fixture
            .chat_state_service
            .get_global_variables()
            .await
            .unwrap()
            .get("era"),
        Some(&json!("gold"))
    );

    // 4. Out-of-bounds swipe_id on committed message fails fast BEFORE applying output side effects.
    let oob_temp = tempfile::tempdir().expect("oob tempdir");
    let oob_responses = vec![json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "Commit with valid side-effect EJS.",
                "tool_calls": [
                    {
                        "id": "call_write_oob",
                        "type": "function",
                        "function": {
                            "name": "workspace_write_file",
                            "arguments": "{\"path\":\"output/main.md\",\"content\":\"<% setvar('should_not_commit', 99, { scope: 'global' }); %>Draft\"}"
                        }
                    },
                    {
                        "id": "call_commit_oob",
                        "type": "function",
                        "function": {
                            "name": "workspace_commit",
                            "arguments": "{}"
                        }
                    }
                ]
            }
        }]
    })];
    let oob_fixture = agent_runtime_fixture_with_responses(oob_temp.path(), oob_responses);
    let oob_profile = resolve_contract_profile(&oob_fixture).await;
    let oob_file = "oob_swipe.jsonl";
    let mut oob_msg = ChatMessage::character("Alice", "Swipe 0");
    oob_msg.additional.insert("swipe_id".to_string(), json!(5));
    oob_msg
        .additional
        .insert("swipes".to_string(), json!(["Swipe 0", "Swipe 1"]));
    save_test_chat(
        &oob_fixture.chat_repository,
        "Alice",
        oob_file,
        vec![oob_msg],
    )
    .await;

    let mut oob_run = contract_run(
        "run_oob_swipe_contract",
        AgentRunPresentation::Foreground,
        &oob_profile,
    );
    oob_run.target = tt_domain::models::agent::AgentRunTarget::Chat(
        tt_domain::models::agent::AgentChatRunTarget {
            stable_chat_id: "stable-oob-swipe".to_string(),
            chat_ref: AgentChatRef::Character {
                character_id: "Alice".to_string(),
                file_name: oob_file.to_string(),
            },
            generation_type: "normal".to_string(),
            skill_scope_refs: Default::default(),
            persist_base_state_id: None,
            input_message_count: None,
            presentation: AgentRunPresentation::Foreground,
        },
    );
    oob_fixture
        .agent_repository
        .create_run(&oob_run)
        .await
        .expect("create oob run");
    let (_oob_cancel_tx, mut oob_cancel_rx) = watch::channel(false);
    let oob_svc = oob_fixture.service.clone();
    let oob_repo = oob_fixture.agent_repository.clone();
    let oob_run_id = oob_run.id.clone();
    let oob_resolver = async move {
        let mut resolved = 0usize;
        loop {
            let notified = oob_repo.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let evs = read_agent_events(&oob_repo, &oob_run_id).await;
            for ev in evs
                .iter()
                .filter(|e| e.event_type == "chat_commit_requested")
                .skip(resolved)
            {
                oob_svc
                    .resolve_chat_commit(AgentResolveChatCommitDto {
                        run_id: oob_run_id.clone(),
                        commit_id: ev.payload["commitId"].as_str().unwrap().to_string(),
                        message_id: Some("0".to_string()),
                        error: None,
                    })
                    .await?;
                resolved += 1;
            }
            let cur = oob_repo.load_run(&oob_run_id).await.expect("load oob run");
            if matches!(
                cur.status,
                AgentRunStatus::Completed
                    | AgentRunStatus::PartialSuccess
                    | AgentRunStatus::Cancelled
                    | AgentRunStatus::Failed
            ) {
                return Ok(());
            }
            notified.await;
        }
    };
    let _ = execute_agent_loop_with_host_resolver(
        oob_fixture.service.clone(),
        oob_run.id.clone(),
        json!({ "chatCompletionPayload": chat_request("oob").payload }),
        oob_profile,
        &mut oob_cancel_rx,
        oob_resolver,
    )
    .await;

    let oob_terminal = oob_fixture
        .agent_repository
        .load_run(&oob_run.id)
        .await
        .expect("load oob terminal");
    assert_eq!(oob_terminal.status, AgentRunStatus::PartialSuccess);
    let oob_events = read_agent_events(&oob_fixture.agent_repository, &oob_run.id).await;
    let oob_err = oob_events
        .iter()
        .find(|e| e.event_type == "output_side_effects_failed")
        .expect("output_side_effects_failed emitted for out-of-bounds swipe_id");
    assert_eq!(oob_err.level, AgentRunEventLevel::Error);
    let oob_msg_text = oob_err.payload["message"].as_str().unwrap_or_default();
    assert!(
        oob_msg_text.contains("index 0") && oob_msg_text.contains("swipe_id 5"),
        "expected out-of-bounds swipe error with index & swipe_id, got: {oob_msg_text}"
    );
    assert!(
        oob_fixture
            .chat_state_service
            .get_global_variables()
            .await
            .unwrap()
            .get("should_not_commit")
            .is_none(),
        "side effects must NOT execute when swipe_id is out of swipes bounds"
    );
}

#[tokio::test]
async fn output_side_effects_event_persistence_failure_does_not_mask_root_error() {
    let temp = tempfile::tempdir().expect("tempdir");
    let responses = vec![json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "Commit broken template.",
                "tool_calls": [
                    {
                        "id": "call_write_mask",
                        "type": "function",
                        "function": {
                            "name": "workspace_write_file",
                            "arguments": "{\"path\":\"output/main.md\",\"content\":\"<% throw new Error('template_boom'); %>Committed\"}"
                        }
                    },
                    {
                        "id": "call_commit_mask",
                        "type": "function",
                        "function": {
                            "name": "workspace_commit",
                            "arguments": "{}"
                        }
                    }
                ]
            }
        }]
    })];
    let fixture = agent_runtime_fixture_with_responses(temp.path(), responses);
    fixture
        .agent_repository
        .fail_append_event_for("output_side_effects_failed", "event journal disk full");
    let profile = resolve_contract_profile(&fixture).await;

    let file_name = "mask_test.jsonl";
    let mut msg0 = ChatMessage::character("Alice", "Swipe 0");
    msg0.additional.insert("swipe_id".to_string(), json!(2));
    msg0.additional
        .insert("swipes".to_string(), json!(["s0", "s1", "s2"]));
    save_test_chat(&fixture.chat_repository, "Alice", file_name, vec![msg0]).await;

    let mut run = contract_run(
        "run_event_fail_no_mask",
        AgentRunPresentation::Foreground,
        &profile,
    );
    run.target = tt_domain::models::agent::AgentRunTarget::Chat(
        tt_domain::models::agent::AgentChatRunTarget {
            stable_chat_id: "stable-mask-check".to_string(),
            chat_ref: AgentChatRef::Character {
                character_id: "Alice".to_string(),
                file_name: file_name.to_string(),
            },
            generation_type: "normal".to_string(),
            skill_scope_refs: Default::default(),
            persist_base_state_id: None,
            input_message_count: None,
            presentation: AgentRunPresentation::Foreground,
        },
    );
    fixture
        .agent_repository
        .create_run(&run)
        .await
        .expect("create run");

    let (_cancel_tx, mut cancel_rx) = watch::channel(false);
    let resolver_svc = fixture.service.clone();
    let resolver_repo = fixture.agent_repository.clone();
    let resolver_run_id = run.id.clone();
    let resolver = async move {
        let mut resolved = 0usize;
        loop {
            let notified = resolver_repo.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let evs = read_agent_events(&resolver_repo, &resolver_run_id).await;
            for ev in evs
                .iter()
                .filter(|e| e.event_type == "chat_commit_requested")
                .skip(resolved)
            {
                resolver_svc
                    .resolve_chat_commit(AgentResolveChatCommitDto {
                        run_id: resolver_run_id.clone(),
                        commit_id: ev.payload["commitId"].as_str().unwrap().to_string(),
                        message_id: Some("0".to_string()),
                        error: None,
                    })
                    .await?;
                resolved += 1;
            }
            let cur = resolver_repo
                .load_run(&resolver_run_id)
                .await
                .expect("load run");
            if matches!(
                cur.status,
                AgentRunStatus::Completed
                    | AgentRunStatus::PartialSuccess
                    | AgentRunStatus::Cancelled
                    | AgentRunStatus::Failed
            ) {
                return Ok(());
            }
            notified.await;
        }
    };

    let loop_result = execute_agent_loop_with_host_resolver(
        fixture.service.clone(),
        run.id.clone(),
        json!({ "chatCompletionPayload": chat_request("mask").payload }),
        profile,
        &mut cancel_rx,
        resolver,
    )
    .await;

    let terminal = fixture
        .agent_repository
        .load_run(&run.id)
        .await
        .expect("load terminal run");
    assert_eq!(terminal.status, AgentRunStatus::PartialSuccess);

    let events = read_agent_events(&fixture.agent_repository, &run.id).await;
    let partial_ev = events
        .iter()
        .find(|e| e.event_type == "run_partial_success")
        .expect("run_partial_success emitted");
    let partial_msg = partial_ev.payload["message"].as_str().unwrap_or_default();
    assert!(
        partial_msg.contains("template_boom")
            && partial_msg.contains("stableChatId=stable-mask-check")
            && partial_msg.contains("messageIndex=0")
            && partial_msg.contains("swipeId=2")
            && partial_msg.contains("retryAction=prompt_template_handle:apply_output_side_effects")
            && !partial_msg.contains("event journal disk full"),
        "original side-effect error and retry context must survive event write failure, got: {partial_msg}"
    );
    if let Err(err) = loop_result {
        let err_str = err.to_string();
        assert!(
            err_str.contains("template_boom") && !err_str.contains("event journal disk full"),
            "returned loop error must preserve original side-effect error: {err_str}"
        );
    }
}

#[tokio::test]
async fn prompt_template_service_propagates_worldinfo_and_character_repo_errors_while_allowing_not_found()
 {
    use tt_application::services::prompt_template_service::{
        PromptTemplateService, TemplateSessionInit,
    };
    use tt_contracts::byte_commit::CommitBegin;
    use tt_contracts::character::{CharacterChat, CharacterCreateResult};
    use tt_contracts::prompt_template::TemplateEvalMode;
    use tt_contracts::world_info::WorldInfoListItem;
    use tt_domain::macro_engine::MacroEngine;
    use tt_domain::models::character::Character;
    use tt_domain::models::world_info::{WorldBookMeta, WorldEntryL1Source};
    use tt_ports::avatar_images::ImageCrop;
    use tt_ports::repositories::world_info_repository::{WorldEntryFtsHit, WorldInfoRepository};

    struct FaultInjectingWorldInfoRepo;

    #[async_trait]
    impl WorldInfoRepository for FaultInjectingWorldInfoRepo {
        async fn read_world_info_json(&self, _: &str) -> Result<Option<Vec<u8>>, DomainError> {
            unreachable!()
        }
        async fn write_world_info_json(&self, _: &str, _: Vec<u8>) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn begin_commit(&self) -> Result<CommitBegin, DomainError> {
            unreachable!()
        }
        async fn append_commit(&self, _: &str, _: u64, _: &[u8]) -> Result<u64, DomainError> {
            unreachable!()
        }
        async fn finish_commit(&self, _: &str, _: u64) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn abort_commit(&self, _: &str) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn delete_world_info(&self, _: &str) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn import_world_info(
            &self,
            _: &Path,
            _: &str,
            _: Option<&str>,
        ) -> Result<String, DomainError> {
            unreachable!()
        }
        async fn list_world_names(&self) -> Result<Vec<String>, DomainError> {
            unreachable!()
        }
        async fn list_world_info(&self) -> Result<Vec<WorldInfoListItem>, DomainError> {
            unreachable!()
        }
        async fn get_world_book_meta(&self, _: &str) -> Result<Option<WorldBookMeta>, DomainError> {
            unreachable!()
        }
        async fn list_world_books_meta(&self) -> Result<Vec<WorldBookMeta>, DomainError> {
            unreachable!()
        }
        async fn list_entries(&self, book_name: &str) -> Result<Vec<WorldEntry>, DomainError> {
            match book_name {
                "MissingBook" => Err(DomainError::NotFound("book not found".to_string())),
                "CorruptBook" => Err(DomainError::InternalError(
                    "sqlite page corrupt".to_string(),
                )),
                _ => Ok(Vec::new()),
            }
        }
        async fn list_entries_for_books(
            &self,
            _: &[String],
        ) -> Result<Vec<WorldEntry>, DomainError> {
            unreachable!()
        }
        async fn get_entry(&self, _: &str, _: i64) -> Result<Option<WorldEntry>, DomainError> {
            unreachable!()
        }
        async fn upsert_entry(&self, _: &str, _: WorldEntry) -> Result<WorldEntry, DomainError> {
            unreachable!()
        }
        async fn upsert_entries_batch(
            &self,
            _: &str,
            _: Vec<WorldEntry>,
        ) -> Result<Vec<WorldEntry>, DomainError> {
            unreachable!()
        }
        async fn delete_entries(&self, _: &str, _: &[i64]) -> Result<usize, DomainError> {
            unreachable!()
        }
        async fn update_entry_l1(
            &self,
            _: &str,
            _: i64,
            _: String,
            _: WorldEntryL1Source,
            _: String,
        ) -> Result<WorldEntry, DomainError> {
            unreachable!()
        }
        async fn search_entries_fts(
            &self,
            _: &str,
            _: Option<&[String]>,
            _: bool,
            _: usize,
        ) -> Result<Vec<WorldEntryFtsHit>, DomainError> {
            unreachable!()
        }
        async fn export_world_info_png(
            &self,
            _: &str,
            _: Option<&[u8]>,
        ) -> Result<Vec<u8>, DomainError> {
            unreachable!()
        }
    }

    struct FaultInjectingCharacterRepo;

    #[async_trait]
    impl CharacterRepository for FaultInjectingCharacterRepo {
        async fn find_by_name(&self, name: &str) -> Result<Character, DomainError> {
            match name {
                "MissingChar" => Err(DomainError::NotFound("character missing".to_string())),
                "CorruptChar" => Err(DomainError::InternalError("card png corrupt".to_string())),
                _ => Err(DomainError::NotFound(name.to_string())),
            }
        }
        async fn find_all(&self, _: bool) -> Result<Vec<Character>, DomainError> {
            unreachable!()
        }
        async fn list_avatar_filenames(&self) -> Result<Vec<String>, DomainError> {
            unreachable!()
        }
        async fn delete(&self, _: &str, _: bool) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn write_character_card_json(
            &self,
            _: &str,
            _: &str,
            _: Option<&Path>,
            _: Option<ImageCrop>,
        ) -> Result<Character, DomainError> {
            unreachable!()
        }
        async fn rename(&self, _: &str, _: &str) -> Result<Character, DomainError> {
            unreachable!()
        }
        async fn duplicate(&self, _: &str) -> Result<Character, DomainError> {
            unreachable!()
        }
        async fn import_character(
            &self,
            _: &Path,
            _: Option<String>,
        ) -> Result<Character, DomainError> {
            unreachable!()
        }
        async fn replace_character(
            &self,
            _: &Path,
            _: &str,
            _: &str,
        ) -> Result<Character, DomainError> {
            unreachable!()
        }
        async fn read_character_card_json(&self, _: &str) -> Result<String, DomainError> {
            unreachable!()
        }
        async fn export_character_png_bytes(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Vec<u8>, DomainError> {
            unreachable!()
        }
        async fn create_with_avatar(
            &self,
            _: &str,
            _: &str,
            _: Option<&Path>,
            _: Option<ImageCrop>,
        ) -> Result<CharacterCreateResult, DomainError> {
            unreachable!()
        }
        async fn get_character_chats(
            &self,
            _: &str,
            _: bool,
        ) -> Result<Vec<CharacterChat>, DomainError> {
            unreachable!()
        }
        async fn clear_cache(&self) -> Result<(), DomainError> {
            unreachable!()
        }
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let tpl_svc = PromptTemplateService::new(
        Arc::new(tt_adapter_prompt_template::QuickJsPromptTemplateEvaluator::new()),
        fixture.chat_state_service.clone(),
        Arc::new(FaultInjectingWorldInfoRepo),
        Arc::new(FaultInjectingCharacterRepo),
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    );

    // 1. Existing empty world book succeeds; missing (NotFound) and corrupt world books BOTH fail fast
    // in begin_session AND dynamic getwi (never cached as empty books).
    let ok_session = tpl_svc
        .begin_session(TemplateSessionInit {
            mode: TemplateEvalMode::ReadOnlyPreview,
            character: None,
            chat_messages: Vec::new(),
            active_world_books: vec!["EmptyBook".to_string()],
            global_variables: Map::new(),
            local_variables: Map::new(),
            message_variables: Map::new(),
            evaluate_ejs: true,
            materialize_initial_into_local: false,
            macro_engine: MacroEngine::default(),
        })
        .await
        .expect("existing empty world book allowed in begin_session");

    let empty_wi_rendered = ok_session
        .evaluate_segment("<%= getwi('EmptyBook', 'any') %>", "test:empty_wi", None)
        .await
        .expect("getwi on existing empty book returns empty string");
    assert_eq!(empty_wi_rendered, "");

    for (book, needle) in [
        ("MissingBook", "book not found"),
        ("CorruptBook", "sqlite page corrupt"),
    ] {
        // Call twice to prove failed/missing books are NEVER cached as empty.
        for attempt in 0..2 {
            let err = ok_session
                .evaluate_segment(
                    &format!("<%= getwi('{book}', 'any') %>"),
                    "test:getwi_fail",
                    None,
                )
                .await
                .expect_err("getwi on missing/corrupt world book must fail fast");
            assert!(
                err.to_string().contains(book) && err.to_string().contains(needle),
                "attempt {attempt}: expected locator `{book}` + `{needle}`, got: {err}"
            );
        }

        let begin_err = match tpl_svc
            .begin_session(TemplateSessionInit {
                mode: TemplateEvalMode::ReadOnlyPreview,
                character: None,
                chat_messages: Vec::new(),
                active_world_books: vec![book.to_string()],
                global_variables: Map::new(),
                local_variables: Map::new(),
                message_variables: Map::new(),
                evaluate_ejs: true,
                materialize_initial_into_local: false,
                macro_engine: MacroEngine::default(),
            })
            .await
        {
            Ok(_) => panic!("begin_session must fail fast on `{book}`"),
            Err(err) => err,
        };
        assert!(
            begin_err.to_string().contains(book) && begin_err.to_string().contains(needle),
            "expected `{book}` locator + `{needle}`, got: {begin_err}"
        );
    }

    // 2. preview_template allows NotFound character & omitted message_index,
    //    but fails fast on corrupt character card, missing world book, or out-of-bounds message_index.
    let preview_missing = tpl_svc
        .preview_template(PromptTemplatePreviewRequestDto {
            template: "<%= 2 + 2 %>".to_string(),
            character_name: Some("MissingChar".to_string()),
            chat_file: None,
            group_id: None,
            stable_chat_id: None,
            message_index: None,
            user_name: None,
            active_world_books: vec!["EmptyBook".to_string()],
            source_label: None,
        })
        .await
        .expect("NotFound character + empty world book + omitted message_index allowed");
    assert_eq!(preview_missing.rendered, "4");

    let preview_corrupt = tpl_svc
        .preview_template(PromptTemplatePreviewRequestDto {
            template: "<%= 2 + 2 %>".to_string(),
            character_name: Some("CorruptChar".to_string()),
            chat_file: None,
            group_id: None,
            stable_chat_id: None,
            message_index: None,
            user_name: None,
            active_world_books: Vec::new(),
            source_label: None,
        })
        .await
        .expect_err("corrupt character must fail fast in preview_template");
    assert!(
        preview_corrupt.to_string().contains("CorruptChar")
            && preview_corrupt.to_string().contains("card png corrupt"),
        "expected CorruptChar locator + error, got: {preview_corrupt}"
    );

    // Seed a real 1-message chat so message_index / parent_state_id / character checks isolate cleanly.
    let seeded_file = "seeded_bounds.jsonl";
    save_test_chat(
        &fixture.chat_repository,
        "CorruptChar",
        seeded_file,
        vec![ChatMessage::character("CorruptChar", "hello")],
    )
    .await;

    let preview_oob = tpl_svc
        .preview_template(PromptTemplatePreviewRequestDto {
            template: "<%= getmessagevar('mood') %>".to_string(),
            character_name: Some("MissingChar".to_string()),
            chat_file: Some(seeded_file.to_string()),
            group_id: None,
            stable_chat_id: None,
            message_index: Some(5),
            user_name: None,
            active_world_books: Vec::new(),
            source_label: None,
        })
        .await
        .expect_err("out-of-bounds message_index in preview_template must fail fast");
    assert!(
        preview_oob.to_string().contains("index 5")
            && preview_oob
                .to_string()
                .contains("character:MissingChar/seeded_bounds.jsonl"),
        "expected locator + index in preview_oob error, got: {preview_oob}"
    );

    // 3. apply_output_side_effects fails fast on:
    //    (a) out-of-bounds message_index,
    //    (b) missing explicit parent_state_id (never silently falls back to current_state),
    //    (c) corrupt character card.
    let side_effect_oob = tpl_svc
        .apply_output_side_effects(OutputSideEffectRequestDto {
            character_name: Some("CorruptChar".to_string()),
            chat_file: Some(seeded_file.to_string()),
            group_id: None,
            stable_chat_id: "stable-oob-msg".to_string(),
            message_index: 9,
            swipe_id: 0,
            content: "<% setvar('oob_leak', 1, { scope: 'global' }); %>hi".to_string(),
            parent_state_id: None,
            run_id: None,
            user_name: None,
            active_world_books: Vec::new(),
            base_message_vars: None,
        })
        .await
        .expect_err("out-of-bounds message_index must fail fast in apply_output_side_effects");
    assert!(
        side_effect_oob.to_string().contains("index 9")
            && side_effect_oob
                .to_string()
                .contains("character:CorruptChar/seeded_bounds.jsonl"),
        "expected locator + index in side_effect_oob error, got: {side_effect_oob}"
    );

    let side_effect_bad_parent = tpl_svc
        .apply_output_side_effects(OutputSideEffectRequestDto {
            character_name: Some("CorruptChar".to_string()),
            chat_file: Some(seeded_file.to_string()),
            group_id: None,
            stable_chat_id: "stable-bad-parent".to_string(),
            message_index: 0,
            swipe_id: 0,
            content: "<% setvar('parent_leak', 1, { scope: 'global' }); %>hi".to_string(),
            parent_state_id: Some("nonexistent-parent-state-id".to_string()),
            run_id: None,
            user_name: None,
            active_world_books: Vec::new(),
            base_message_vars: None,
        })
        .await
        .expect_err("missing explicit parent_state_id must fail fast instead of falling back");
    let bad_parent_msg = side_effect_bad_parent.to_string();
    assert!(
        bad_parent_msg.contains("nonexistent-parent-state-id")
            && bad_parent_msg.contains("message index 0"),
        "expected parent id + workspace + message index in error, got: {bad_parent_msg}"
    );
    let globals_after_bad = fixture
        .chat_state_service
        .get_global_variables()
        .await
        .expect("read globals");
    assert!(globals_after_bad.get("oob_leak").is_none());
    assert!(globals_after_bad.get("parent_leak").is_none());

    let side_effect_corrupt = tpl_svc
        .apply_output_side_effects(OutputSideEffectRequestDto {
            character_name: Some("CorruptChar".to_string()),
            chat_file: Some(seeded_file.to_string()),
            group_id: None,
            stable_chat_id: "stable-corrupt-char".to_string(),
            message_index: 0,
            swipe_id: 0,
            content: "<% setvar('x', 1); %>hi".to_string(),
            parent_state_id: None,
            run_id: None,
            user_name: None,
            active_world_books: Vec::new(),
            base_message_vars: None,
        })
        .await
        .expect_err("corrupt character must fail fast in apply_output_side_effects");
    assert!(
        side_effect_corrupt.to_string().contains("CorruptChar")
            && side_effect_corrupt.to_string().contains("card png corrupt"),
        "expected CorruptChar locator + error, got: {side_effect_corrupt}"
    );
}

#[tokio::test]
async fn context_compiler_and_worldinfo_fail_fast_on_preset_tool_id_and_recall_errors() {
    use tt_application::services::world_info_engine_service::WorldInfoActivationRequest;
    use tt_contracts::database::{DatabaseRequest, DatabaseResponse};
    use tt_contracts::world_info::WorldInfoSearchMode;
    use tt_domain::macro_engine::MacroEngine;
    use tt_domain::models::world_info::matcher::GreenLightScanContext;
    use tt_ports::database::DatabaseBackend;
    use tt_ports::repositories::settings_repository::SettingsRepository;
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingModel, VectorMatch, VectorRecord, VectorRepository, VectorScope,
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let char_name = "Alice";
    let chat_file = "strict_compile.jsonl";
    save_test_chat(
        &fixture.chat_repository,
        char_name,
        chat_file,
        vec![ChatMessage::user("Traveler", "Hello world")],
    )
    .await;

    let make_compile_req = |file: &str| CompileChatContextRequest {
        chat_ref: AgentChatRef::Character {
            character_id: char_name.to_string(),
            file_name: file.to_string(),
        },
        stable_chat_id: "stable-strict-compile".to_string(),
        generation_type: "normal".to_string(),
        compilation_mode: CompilationMode::Standard,
        read_only_preview: true,
        preset_name: None,
        inline_preset: None,
        connection_ref: None,
        model_id: None,
        user_name: Some("Traveler".to_string()),
        persona_description: None,
        extra_world_books: Vec::new(),
        agent_system_prompt: None,
        agent_task_prompt: None,
        cache_scope_suffix: None,
        up_to_message_count: None,
        world_info_budget_pct: None,
        world_info_hard_token_cap: Some(512),
        evaluate_ejs: true,
        extension_prompts: Vec::new(),
        include_world_info: false,
    };

    // 1a. Missing named active preset configured in user settings fails fast instead of falling back to Default.
    fixture
        .settings_repository
        .save_user_settings(user_settings(json!({
            "oai_settings": { "preset_settings_openai": "MissingActivePreset" }
        })))
        .await
        .expect("save missing active preset setting");
    let missing_preset_err = fixture
        .context_compiler
        .compile_chat_context(make_compile_req(chat_file))
        .await
        .expect_err("missing active preset must fail fast");
    assert!(
        missing_preset_err
            .to_string()
            .contains("MissingActivePreset"),
        "expected MissingActivePreset locator, got: {missing_preset_err}"
    );

    // 1b. Invalid active preset setting type fails fast instead of falling back to Default.
    fixture
        .settings_repository
        .save_user_settings(user_settings(json!({
            "oai_settings": { "preset_settings_openai": 12345 }
        })))
        .await
        .expect("save invalid active preset setting type");
    let invalid_setting_err = fixture
        .context_compiler
        .compile_chat_context(make_compile_req(chat_file))
        .await
        .expect_err("non-string preset_settings_openai must fail fast");
    assert!(
        invalid_setting_err
            .to_string()
            .contains("preset_settings_openai"),
        "expected setting key locator, got: {invalid_setting_err}"
    );

    // 1c. Corrupt preset document fails fast instead of falling back to Default.
    fixture
        .preset_repository
        .save_preset(
            "BrokenPreset",
            &PresetType::OpenAI,
            JsonDocument::parse(br#"{"prompts": "not-an-array"}"#)
                .expect("parse invalid preset json doc"),
        )
        .await
        .expect("save corrupt preset doc");
    fixture
        .settings_repository
        .save_user_settings(user_settings(json!({
            "oai_settings": { "preset_settings_openai": "BrokenPreset" }
        })))
        .await
        .expect("select BrokenPreset");
    let corrupt_preset_err = fixture
        .context_compiler
        .compile_chat_context(make_compile_req(chat_file))
        .await
        .expect_err("corrupt active preset document must fail fast");
    assert!(
        corrupt_preset_err.to_string().contains("BrokenPreset"),
        "expected BrokenPreset locator, got: {corrupt_preset_err}"
    );

    // 1d. Explicit "Default" active preset with no stored file legitimately uses built-in Default.
    fixture
        .settings_repository
        .save_user_settings(user_settings(json!({
            "oai_settings": { "preset_settings_openai": "Default" }
        })))
        .await
        .expect("select Default preset");
    fixture
        .context_compiler
        .compile_chat_context(make_compile_req(chat_file))
        .await
        .expect("Default preset allowed");

    // 2a. Tool result missing tool_call_id fails fast with exact chat locator and index.
    let bad_tool_res_file = "bad_tool_res.jsonl";
    let mut bad_tool_msg = ChatMessage::character(char_name, "tool output");
    bad_tool_msg
        .additional
        .insert("role".to_string(), json!("tool"));
    bad_tool_msg.is_system = true;
    save_test_chat(
        &fixture.chat_repository,
        char_name,
        bad_tool_res_file,
        vec![ChatMessage::user("Traveler", "run tool"), bad_tool_msg],
    )
    .await;
    let missing_call_id_err = fixture
        .context_compiler
        .compile_chat_context(make_compile_req(bad_tool_res_file))
        .await
        .expect_err("tool result missing tool_call_id must fail fast");
    let missing_call_id_str = missing_call_id_err.to_string();
    assert!(
        missing_call_id_str.contains("tool_call_id")
            && missing_call_id_str.contains("index 1")
            && missing_call_id_str.contains("character:Alice/bad_tool_res.jsonl"),
        "expected locator and index in missing tool_call_id error, got: {missing_call_id_str}"
    );

    // 2b. Assistant tool_calls[0] missing id fails fast with exact locator, index, and slot.
    let bad_tool_call_file = "bad_tool_call.jsonl";
    let mut bad_asst_msg = ChatMessage::character(char_name, "");
    bad_asst_msg.additional.insert(
        "tool_calls".to_string(),
        json!([{ "type": "function", "function": { "name": "lookup", "arguments": "{}" } }]),
    );
    save_test_chat(
        &fixture.chat_repository,
        char_name,
        bad_tool_call_file,
        vec![bad_asst_msg],
    )
    .await;
    let missing_id_err = fixture
        .context_compiler
        .compile_chat_context(make_compile_req(bad_tool_call_file))
        .await
        .expect_err("assistant tool_call missing id must fail fast");
    let missing_id_str = missing_id_err.to_string();
    assert!(
        missing_id_str.contains("tool_calls[0]")
            && missing_id_str.contains("index 0")
            && missing_id_str.contains("character:Alice/bad_tool_call.jsonl"),
        "expected locator, index, and tool_calls[0] in error, got: {missing_id_str}"
    );

    // 3. WorldInfo vector & graph recall errors fail fast with exact book/collection/graph locator.
    let book = "RecallFaultBook";
    let mut entry = WorldEntry::new_default(book, 1, 0);
    entry.keys = vec!["crystal".to_string()];
    entry.comment = "Crystal Vault".to_string();
    entry.content = "Ancient crystal lore.".to_string();
    fixture
        .world_info_repository
        .upsert_entry(book, entry)
        .await
        .expect("seed world info entry");

    enum VectorFaultMode {
        FailListHashes,
        FailQuery,
        OkEmpty,
    }
    struct FaultInjectingVectorRepo(VectorFaultMode);

    #[async_trait]
    impl VectorRepository for FaultInjectingVectorRepo {
        async fn list_hashes(&self, _: &VectorScope) -> Result<Vec<i64>, DomainError> {
            match self.0 {
                VectorFaultMode::FailListHashes => {
                    Err(DomainError::InternalError("redb table corrupt".to_string()))
                }
                VectorFaultMode::FailQuery => Ok(vec![42]),
                VectorFaultMode::OkEmpty => Ok(Vec::new()),
            }
        }
        async fn upsert(&self, _: &VectorScope, _: Vec<VectorRecord>) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn delete_hashes(&self, _: &VectorScope, _: &[i64]) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn query(
            &self,
            _: &VectorScope,
            _: Vec<f32>,
            _: usize,
        ) -> Result<Vec<VectorMatch>, DomainError> {
            match self.0 {
                VectorFaultMode::FailQuery => {
                    Err(DomainError::Conflict("vector dim mismatch".to_string()))
                }
                _ => Ok(Vec::new()),
            }
        }
        async fn purge_collection(&self, _: &str) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn purge_all(&self) -> Result<(), DomainError> {
            unreachable!()
        }
    }

    enum GraphFaultMode {
        FailSubgraph,
        NotFoundNode,
    }
    struct FaultInjectingGraphBackend(GraphFaultMode);

    #[async_trait]
    impl DatabaseBackend for FaultInjectingGraphBackend {
        async fn execute(&self, request: DatabaseRequest) -> Result<DatabaseResponse, DomainError> {
            match request {
                DatabaseRequest::Open { .. } => Ok(DatabaseResponse::Unit),
                DatabaseRequest::Execute { .. } => match self.0 {
                    GraphFaultMode::FailSubgraph => {
                        Err(DomainError::InternalError("triviumdb io fault".to_string()))
                    }
                    GraphFaultMode::NotFoundNode => {
                        Err(DomainError::NotFound("node absent".to_string()))
                    }
                },
                _ => Ok(DatabaseResponse::Unit),
            }
        }
    }

    let make_engine = |vec_mode: VectorFaultMode, graph_mode: GraphFaultMode| {
        let embed_repo = Arc::new(DeterministicTestEmbeddingRepository);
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
                temp.path().join("tokenizers"),
                Arc::new(HttpClientPool::new("test")),
            ),
        )));
        let db_svc = Arc::new(DatabaseService::new(Arc::new(FaultInjectingGraphBackend(
            graph_mode,
        ))));
        WorldInfoEngineService::new(
            fixture.world_info_repository.clone(),
            Arc::new(FaultInjectingVectorRepo(vec_mode)),
            embed_svc,
            db_svc,
            tok_svc,
        )
    };

    let make_wi_req = |enable_vec: bool, enable_graph: bool| WorldInfoActivationRequest {
        scoped_books: vec![(WorldBookScope::Global, book.to_string())],
        scan: GreenLightScanContext {
            messages: vec!["Tell me about the crystal".to_string()],
            total_chat_messages: 1,
            ..Default::default()
        },
        enable_fts: true,
        enable_vector: enable_vec,
        enable_graph,
        ..Default::default()
    };

    let macros = MacroEngine::default();

    // 3a. Vector list_hashes storage failure fails fast in both activate_for_context and search.
    let list_fail_engine = make_engine(
        VectorFaultMode::FailListHashes,
        GraphFaultMode::NotFoundNode,
    );
    let err = list_fail_engine
        .activate_for_context(&make_wi_req(true, false), &macros)
        .await
        .expect_err("vector list_hashes error must fail fast in activate_for_context");
    assert!(
        err.to_string().contains(book) && err.to_string().contains("redb table corrupt"),
        "expected book locator + vector error, got: {err}"
    );
    let err = list_fail_engine
        .search(
            "crystal",
            Some(&[book.to_string()]),
            Some(&[WorldInfoSearchMode::Vector]),
            5,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect_err("vector list_hashes error must fail fast in search");
    assert!(err.to_string().contains(book) && err.to_string().contains("redb table corrupt"));

    // 3b. Vector query failure fails fast in both activate_for_context and search.
    let query_fail_engine = make_engine(VectorFaultMode::FailQuery, GraphFaultMode::NotFoundNode);
    let err = query_fail_engine
        .activate_for_context(&make_wi_req(true, false), &macros)
        .await
        .expect_err("vector query error must fail fast in activate_for_context");
    assert!(
        err.to_string().contains(book) && err.to_string().contains("vector dim mismatch"),
        "expected book locator + query error, got: {err}"
    );
    let err = query_fail_engine
        .search(
            "crystal",
            Some(&[book.to_string()]),
            Some(&[WorldInfoSearchMode::Vector]),
            5,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect_err("vector query error must fail fast in search");
    assert!(err.to_string().contains(book) && err.to_string().contains("vector dim mismatch"));

    // 3c. Graph subgraph storage failure fails fast; explicit missing node (NotFound) succeeds cleanly.
    let graph_fail_engine = make_engine(VectorFaultMode::OkEmpty, GraphFaultMode::FailSubgraph);
    let err = graph_fail_engine
        .activate_for_context(&make_wi_req(false, true), &macros)
        .await
        .expect_err("graph subgraph error must fail fast in activate_for_context");
    assert!(
        err.to_string().contains("tt_worldinfo_graph")
            && err.to_string().contains("triviumdb io fault"),
        "expected graph namespace locator + io error, got: {err}"
    );
    let err = graph_fail_engine
        .search(
            "crystal",
            Some(&[book.to_string()]),
            Some(&[WorldInfoSearchMode::Keyword, WorldInfoSearchMode::Graph]),
            5,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect_err("graph subgraph error must fail fast in search");
    assert!(
        err.to_string().contains("tt_worldinfo_graph")
            && err.to_string().contains("triviumdb io fault")
    );

    let graph_not_found_engine =
        make_engine(VectorFaultMode::OkEmpty, GraphFaultMode::NotFoundNode);
    let act_diag = graph_not_found_engine
        .activate_for_context(&make_wi_req(true, true), &macros)
        .await
        .expect("empty vector index and absent graph node succeed cleanly");
    assert!(
        act_diag
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("vector: skipped") && d.contains(book)),
        "expected vector skip diagnostic in activate_for_context: {:?}",
        act_diag.trace.diagnostics
    );
    assert!(
        act_diag
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("not indexed in `tt_worldinfo_graph`")),
        "expected missing graph node diagnostic in activate_for_context: {:?}",
        act_diag.trace.diagnostics
    );
}

#[tokio::test]
async fn tool_result_wire_fidelity_downstream_provenance_and_worldinfo_graph_sync_diagnostics() {
    use std::sync::atomic::AtomicBool;
    use tt_application::services::world_info_engine_service::WorldInfoActivationRequest;
    use tt_contracts::database::{DatabaseOperation, DatabaseRequest, DatabaseResponse};
    use tt_contracts::world_info::WorldInfoSearchMode;
    use tt_domain::macro_engine::MacroEngine;
    use tt_domain::models::world_info::matcher::GreenLightScanContext;
    use tt_ports::database::DatabaseBackend;
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingModel, VectorMatch, VectorRecord, VectorRepository, VectorScope,
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let char_name = "Alice";
    let chat_file = "tool_wire_fidelity.jsonl";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;

    // -------------------------------------------------------------------------
    // 1. Lossless ToolResult OpenAI + Claude wire mapping & malformed metadata rejection
    // -------------------------------------------------------------------------
    let mut asst_calls = ChatMessage::character(char_name, "Checking lore and stats.");
    asst_calls.additional.insert(
        "tool_calls".to_string(),
        json!([
            {
                "id": "call_err",
                "type": "function",
                "function": { "name": "worldinfo.search", "arguments": "{\"query\":\"citadel\"}" }
            },
            {
                "id": "call_ok",
                "type": "function",
                "function": { "name": "lookup", "arguments": "{\"key\":\"stats\"}" }
            }
        ]),
    );
    let mut err_tool_msg = ChatMessage::character(char_name, "Book is locked");
    err_tool_msg
        .additional
        .insert("role".to_string(), json!("tool"));
    err_tool_msg.is_system = true;
    err_tool_msg
        .additional
        .insert("tool_call_id".to_string(), json!("call_err"));
    err_tool_msg
        .additional
        .insert("name".to_string(), json!("worldinfo.search"));
    err_tool_msg
        .additional
        .insert("is_error".to_string(), json!(true));
    err_tool_msg
        .additional
        .insert("error_code".to_string(), json!("worldinfo.book_locked"));
    err_tool_msg.additional.insert(
        "structured".to_string(),
        json!({ "book": "Lore", "retryable": false }),
    );
    err_tool_msg.additional.insert(
        "resource_refs".to_string(),
        json!(["worldinfo:Lore#7", "doc:alpha", "worldinfo:Lore#7"]),
    );

    let mut ok_structured_msg = ChatMessage::character(char_name, "");
    ok_structured_msg
        .additional
        .insert("role".to_string(), json!("tool"));
    ok_structured_msg.is_system = true;
    ok_structured_msg
        .additional
        .insert("tool_call_id".to_string(), json!("call_ok"));
    ok_structured_msg
        .additional
        .insert("name".to_string(), json!("lookup"));
    ok_structured_msg.additional.insert(
        "structured".to_string(),
        json!({ "hp": 88, "zone": "citadel" }),
    );
    ok_structured_msg
        .additional
        .insert("resource_refs".to_string(), json!(["state:sheet"]));

    save_test_chat(
        &fixture.chat_repository,
        char_name,
        chat_file,
        vec![
            ChatMessage::user("Traveler", "Check citadel lore"),
            asst_calls,
            err_tool_msg,
            ok_structured_msg,
        ],
    )
    .await;

    let compile_req = |file: &str| CompileChatContextRequest {
        chat_ref: AgentChatRef::Character {
            character_id: char_name.to_string(),
            file_name: file.to_string(),
        },
        stable_chat_id: "stable-tool-wire".to_string(),
        generation_type: "normal".to_string(),
        compilation_mode: CompilationMode::Standard,
        read_only_preview: true,
        preset_name: None,
        inline_preset: None,
        connection_ref: None,
        model_id: None,
        user_name: Some("Traveler".to_string()),
        persona_description: None,
        extra_world_books: Vec::new(),
        agent_system_prompt: None,
        agent_task_prompt: None,
        cache_scope_suffix: None,
        up_to_message_count: None,
        world_info_budget_pct: None,
        world_info_hard_token_cap: Some(512),
        evaluate_ejs: true,
        extension_prompts: Vec::new(),
        include_world_info: false,
    };

    let compiled = fixture
        .context_compiler
        .compile_chat_context(compile_req(chat_file))
        .await
        .expect("compile chat with rich tool results");
    let wire_dto = compiled
        .to_chat_completion_request_dto(false)
        .expect("build wire dto");
    let wire_msgs = wire_dto.payload["messages"]
        .as_array()
        .expect("wire messages array");
    let err_wire = wire_msgs
        .iter()
        .find(|m| m.get("tool_call_id").and_then(Value::as_str) == Some("call_err"))
        .expect("error tool message present on OpenAI wire");
    assert_eq!(err_wire["role"], json!("tool"));
    assert_eq!(err_wire["name"], json!("worldinfo.search"));
    assert_eq!(err_wire["is_error"], json!(true));
    assert_eq!(err_wire["error_code"], json!("worldinfo.book_locked"));
    assert_eq!(
        err_wire["structured"],
        json!({ "book": "Lore", "retryable": false })
    );
    assert_eq!(
        err_wire["resource_refs"],
        json!(["doc:alpha", "worldinfo:Lore#7"])
    );
    let err_content = err_wire["content"].as_str().expect("error content string");
    assert!(
        err_content.contains("## Tool error (worldinfo.book_locked)")
            && err_content.contains("Book is locked"),
        "expected structured error banner in content, got: {err_content}"
    );

    let ok_wire = wire_msgs
        .iter()
        .find(|m| m.get("tool_call_id").and_then(Value::as_str) == Some("call_ok"))
        .expect("structured tool message present on OpenAI wire");
    assert_eq!(ok_wire["name"], json!("lookup"));
    assert!(ok_wire.get("is_error").is_none());
    assert_eq!(
        ok_wire["structured"],
        json!({ "hp": 88, "zone": "citadel" })
    );
    assert_eq!(ok_wire["resource_refs"], json!(["state:sheet"]));
    let ok_content = ok_wire["content"]
        .as_str()
        .expect("structured fallback content string");
    assert!(
        ok_content.contains("\"hp\":88") && ok_content.contains("\"zone\":\"citadel\""),
        "empty-text structured tool result must expose JSON text on wire: {ok_content}"
    );

    // Invalid tool result metadata type fails fast instead of silently defaulting.
    let bad_meta_file = "bad_tool_meta.jsonl";
    let mut bad_meta_msg = ChatMessage::character(char_name, "boom");
    bad_meta_msg
        .additional
        .insert("role".to_string(), json!("tool"));
    bad_meta_msg.is_system = true;
    bad_meta_msg
        .additional
        .insert("tool_call_id".to_string(), json!("call_bad_meta"));
    bad_meta_msg
        .additional
        .insert("is_error".to_string(), json!("not-a-bool"));
    save_test_chat(
        &fixture.chat_repository,
        char_name,
        bad_meta_file,
        vec![bad_meta_msg],
    )
    .await;
    let bad_meta_err = fixture
        .context_compiler
        .compile_chat_context(compile_req(bad_meta_file))
        .await
        .expect_err("non-boolean is_error must fail fast");
    assert!(
        bad_meta_err.to_string().contains("is_error")
            && bad_meta_err.to_string().contains(bad_meta_file),
        "expected is_error locator, got: {bad_meta_err}"
    );

    // Oversized structured payload fails fast identically on the OpenAI compile path.
    let huge_meta_file = "huge_tool_meta.jsonl";
    let mut huge_meta_msg = ChatMessage::character(char_name, "ok");
    huge_meta_msg
        .additional
        .insert("role".to_string(), json!("tool"));
    huge_meta_msg.is_system = true;
    huge_meta_msg
        .additional
        .insert("tool_call_id".to_string(), json!("call_huge_meta"));
    huge_meta_msg.additional.insert(
        "structured".to_string(),
        json!({ "blob": "x".repeat(tt_contracts::llm_ir::MAX_TOOL_RESULT_STRUCTURED_BYTES + 32) }),
    );
    save_test_chat(
        &fixture.chat_repository,
        char_name,
        huge_meta_file,
        vec![huge_meta_msg],
    )
    .await;
    let huge_meta_err = fixture
        .context_compiler
        .compile_chat_context(compile_req(huge_meta_file))
        .await
        .expect_err("oversized structured payload must fail fast on OpenAI path");
    assert!(
        huge_meta_err.to_string().contains("structured")
            && huge_meta_err.to_string().contains("exceeds"),
        "expected structured size limit error, got: {huge_meta_err}"
    );

    // Direct `CompiledContext::to_openai_messages()` shares the exact same checked validation
    // path (no unchecked bypass): oversized error_code fails fast and unordered duplicate refs normalize.
    let mut mutated_compiled = compiled;
    for msg in &mut mutated_compiled.messages {
        for part in &mut msg.parts {
            if let tt_domain::models::agent::AgentModelContentPart::ToolResult { result } = part
                && result.call_id == "call_err"
            {
                result.error_code =
                    Some("e".repeat(tt_contracts::llm_ir::MAX_TOOL_RESULT_ERROR_CODE_BYTES + 1));
                result.resource_refs = vec![
                    "z:ref".to_string(),
                    "a:ref".to_string(),
                    "z:ref".to_string(),
                ];
            }
        }
    }
    let direct_oversized_err = mutated_compiled
        .to_openai_messages()
        .expect_err("to_openai_messages() must reject oversized error_code without bypass");
    assert!(
        direct_oversized_err.to_string().contains("error_code")
            && direct_oversized_err.to_string().contains("exceeds"),
        "expected error_code size limit error from to_openai_messages(), got: {direct_oversized_err}"
    );
    for msg in &mut mutated_compiled.messages {
        for part in &mut msg.parts {
            if let tt_domain::models::agent::AgentModelContentPart::ToolResult { result } = part
                && result.call_id == "call_err"
            {
                result.error_code = Some("worldinfo.book_locked".to_string());
            }
        }
    }
    let direct_wire = mutated_compiled
        .to_openai_messages()
        .expect("to_openai_messages() succeeds after fixing error_code");
    let direct_err_msg = direct_wire
        .iter()
        .find(|m| m.get("tool_call_id").and_then(Value::as_str) == Some("call_err"))
        .expect("call_err in direct to_openai_messages");
    assert_eq!(
        direct_err_msg["resource_refs"],
        json!(["a:ref", "z:ref"]),
        "to_openai_messages() must normalize duplicate/unordered resource_refs"
    );

    // -------------------------------------------------------------------------
    // 2. Downstream provenance fail-fast + Claude is_error forwarding
    // -------------------------------------------------------------------------
    let secret_repo = Arc::new(SqliteSecretRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    let mut secrets = Secrets::new();
    secrets.write_secret(
        "api_key_openai".to_string(),
        "sk-prov-test".to_string(),
        "openai-test".to_string(),
    );
    secrets.write_secret(
        "api_key_claude".to_string(),
        "sk-ant-test".to_string(),
        "claude-test".to_string(),
    );
    secret_repo.save(&secrets).await.expect("save test secrets");

    let recording_repo = Arc::new(RecordingChatCompletionRepo::new());
    let generation_runtime = Arc::new(GenerationRuntime::new(None, false));
    let ios_policy = tt_domain::ios_policy::resolve_ios_policy_activation_report(
        tt_domain::ios_policy::IosPolicyScope::Ignored,
        None,
        None,
    )
    .expect("ios policy");
    let chat_completion_service = ChatCompletionService::new(
        recording_repo,
        secret_repo,
        fixture.settings_repository.clone(),
        Arc::new(SqlitePromptCacheRepository::new(Arc::clone(
            &fixture.sqlite_library,
        ))),
        generation_runtime,
        ios_policy,
    );

    // 2a. Valid compiled DTO previews cleanly for Claude and preserves full tool_result metadata
    // strictly inside Anthropic's native `tool_result` schema (no illegal top-level keys).
    let mut claude_dto = wire_dto.clone();
    claude_dto
        .payload
        .insert("chat_completion_source".to_string(), json!("claude"));
    claude_dto
        .payload
        .insert("model".to_string(), json!("claude-3-5-sonnet-20241022"));
    let claude_preview = chat_completion_service
        .preview_request(claude_dto)
        .await
        .expect("claude preview with valid provenance succeeds");
    let claude_msgs = claude_preview.payload["messages"]
        .as_array()
        .expect("claude messages array");
    let claude_tool_blocks: Vec<&serde_json::Map<String, Value>> = claude_msgs
        .iter()
        .filter_map(|msg| msg.get("content").and_then(Value::as_array))
        .flatten()
        .filter_map(Value::as_object)
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
        .collect();
    assert_eq!(
        claude_tool_blocks.len(),
        2,
        "expected both call_err and call_ok Claude tool_result blocks: {:?}",
        claude_msgs
    );
    for block in &claude_tool_blocks {
        for key in block.keys() {
            assert!(
                matches!(
                    key.as_str(),
                    "type" | "tool_use_id" | "content" | "is_error"
                ),
                "illegal non-Anthropic key `{key}` on Claude tool_result block: {block:?}"
            );
        }
    }
    let claude_err_block = claude_tool_blocks
        .iter()
        .find(|b| b.get("tool_use_id").and_then(Value::as_str) == Some("call_err"))
        .expect("Claude call_err tool_result block");
    assert_eq!(claude_err_block.get("is_error"), Some(&json!(true)));
    let claude_err_text = claude_err_block
        .get("content")
        .and_then(Value::as_str)
        .expect("Claude call_err text");
    assert!(
        claude_err_text.contains("## Tool error (worldinfo.book_locked)")
            && claude_err_text.matches("worldinfo.book_locked").count() == 1
            && claude_err_text.contains("Book is locked")
            && claude_err_text
                .contains("Structured result: {\"book\":\"Lore\",\"retryable\":false}")
            && claude_err_text.contains("Resource refs: doc:alpha, worldinfo:Lore#7"),
        "Claude call_err tool_result must preserve full metadata without duplicating banner: {claude_err_text}"
    );
    let claude_ok_block = claude_tool_blocks
        .iter()
        .find(|b| b.get("tool_use_id").and_then(Value::as_str) == Some("call_ok"))
        .expect("Claude call_ok tool_result block");
    assert!(claude_ok_block.get("is_error").is_none());
    let claude_ok_text = claude_ok_block
        .get("content")
        .and_then(Value::as_str)
        .expect("Claude call_ok text");
    assert!(
        claude_ok_text
            .matches("{\"hp\":88,\"zone\":\"citadel\"}")
            .count()
            == 1
            && claude_ok_text.contains("Resource refs: state:sheet"),
        "Claude call_ok tool_result must preserve structured JSON (deduplicated) & resource_refs: {claude_ok_text}"
    );

    // 2b. Malformed `_tauritavern_provenance` fails fast instead of silently becoming None.
    let mut malformed_prov_dto = wire_dto.clone();
    malformed_prov_dto
        .payload
        .insert("model".to_string(), json!("gpt-4o"));
    malformed_prov_dto.payload.insert(
        "_tauritavern_provenance".to_string(),
        json!({ "broken": 123 }),
    );
    let malformed_err = chat_completion_service
        .preview_request(malformed_prov_dto)
        .await
        .expect_err("malformed _tauritavern_provenance must fail fast");
    assert!(
        matches!(&malformed_err, ApplicationError::ValidationError(msg) if msg.contains("chat_completion.invalid_provenance")),
        "expected chat_completion.invalid_provenance ValidationError, got: {malformed_err:?}"
    );

    // 2c. Explicit missing or null `_tauritavern_provenance` remains valid.
    let mut null_prov_dto = wire_dto;
    null_prov_dto
        .payload
        .insert("model".to_string(), json!("gpt-4o"));
    null_prov_dto
        .payload
        .insert("_tauritavern_provenance".to_string(), Value::Null);
    chat_completion_service
        .preview_request(null_prov_dto)
        .await
        .expect("explicit null provenance remains allowed");

    // -------------------------------------------------------------------------
    // 3. WorldInfo CRUD graph sync fail-fast + stale tracking + unified search diagnostics
    // -------------------------------------------------------------------------
    struct SwitchableGraphBackend {
        fail_writes: Arc<AtomicBool>,
        not_found_subgraph: Arc<AtomicBool>,
        nodes: std::sync::Mutex<std::collections::HashMap<u64, (String, Value)>>,
    }

    #[async_trait]
    impl DatabaseBackend for SwitchableGraphBackend {
        async fn execute(&self, request: DatabaseRequest) -> Result<DatabaseResponse, DomainError> {
            match request {
                DatabaseRequest::Open { .. } => Ok(DatabaseResponse::Unit),
                DatabaseRequest::Execute { operation, .. } => match *operation {
                    DatabaseOperation::Get { id } => {
                        let node = self.nodes.lock().unwrap().get(&id).map(|(_, payload)| {
                            tt_contracts::database::DatabaseNode {
                                id,
                                vector: Vec::new(),
                                payload: payload.clone(),
                                edges: Vec::new(),
                            }
                        });
                        Ok(DatabaseResponse::Node(node))
                    }
                    DatabaseOperation::Upsert { id, payload, .. } => {
                        if self.fail_writes.load(Ordering::SeqCst) {
                            Err(DomainError::InternalError(
                                "triviumdb write unavailable".to_string(),
                            ))
                        } else {
                            let book = payload
                                .get("book")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            self.nodes.lock().unwrap().insert(id, (book, payload));
                            Ok(DatabaseResponse::Unit)
                        }
                    }
                    DatabaseOperation::Link { .. } | DatabaseOperation::Unlink { .. } => {
                        if self.fail_writes.load(Ordering::SeqCst) {
                            Err(DomainError::InternalError(
                                "triviumdb write unavailable".to_string(),
                            ))
                        } else {
                            Ok(DatabaseResponse::Unit)
                        }
                    }
                    DatabaseOperation::Delete { id } => {
                        if self.fail_writes.load(Ordering::SeqCst) {
                            Err(DomainError::InternalError(
                                "triviumdb write unavailable".to_string(),
                            ))
                        } else {
                            self.nodes.lock().unwrap().remove(&id);
                            Ok(DatabaseResponse::Unit)
                        }
                    }
                    DatabaseOperation::Query { params, .. } => {
                        let target_book = params
                            .get("book")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let rows = self
                            .nodes
                            .lock()
                            .unwrap()
                            .iter()
                            .filter(|(_, (book, _))| book == target_book)
                            .map(|(&id, (_, payload))| {
                                let mut row = std::collections::BTreeMap::new();
                                row.insert(
                                    "n".to_string(),
                                    tt_contracts::database::QueryValue::Node(
                                        tt_contracts::database::DatabaseNode {
                                            id,
                                            vector: Vec::new(),
                                            payload: payload.clone(),
                                            edges: Vec::new(),
                                        },
                                    ),
                                );
                                row
                            })
                            .collect();
                        Ok(DatabaseResponse::Query(
                            tt_contracts::database::QueryResult::Query { rows },
                        ))
                    }
                    DatabaseOperation::Subgraph { .. } => {
                        if self.not_found_subgraph.load(Ordering::SeqCst) {
                            Err(DomainError::NotFound("graph node missing".to_string()))
                        } else {
                            Ok(DatabaseResponse::Subgraph(
                                tt_contracts::database::Subgraph {
                                    nodes: Vec::new(),
                                    edges: Vec::new(),
                                },
                            ))
                        }
                    }
                    _ => Ok(DatabaseResponse::Unit),
                },
                _ => Ok(DatabaseResponse::Unit),
            }
        }
    }

    struct EmptyVectorRepo;

    #[async_trait]
    impl VectorRepository for EmptyVectorRepo {
        async fn list_hashes(&self, _: &VectorScope) -> Result<Vec<i64>, DomainError> {
            Ok(Vec::new())
        }
        async fn upsert(&self, _: &VectorScope, _: Vec<VectorRecord>) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn delete_hashes(&self, _: &VectorScope, _: &[i64]) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn query(
            &self,
            _: &VectorScope,
            _: Vec<f32>,
            _: usize,
        ) -> Result<Vec<VectorMatch>, DomainError> {
            Ok(Vec::new())
        }
        async fn purge_collection(&self, _: &str) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn purge_all(&self) -> Result<(), DomainError> {
            unreachable!()
        }
    }

    let fail_writes = Arc::new(AtomicBool::new(true));
    let not_found_subgraph = Arc::new(AtomicBool::new(true));
    let embed_repo = Arc::new(DeterministicTestEmbeddingRepository);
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
            temp.path().join("tokenizers_graph_sync"),
            Arc::new(HttpClientPool::new("test")),
        ),
    )));
    let db_svc = Arc::new(DatabaseService::new(Arc::new(SwitchableGraphBackend {
        fail_writes: Arc::clone(&fail_writes),
        not_found_subgraph: Arc::clone(&not_found_subgraph),
        nodes: std::sync::Mutex::new(std::collections::HashMap::new()),
    })));
    let engine = WorldInfoEngineService::new(
        fixture.world_info_repository.clone(),
        Arc::new(EmptyVectorRepo),
        embed_svc,
        db_svc,
        tok_svc,
    );

    let graph_book = "GraphSyncBook";
    let mut e1 = WorldEntry::new_default(graph_book, 10, 0);
    e1.keys = vec!["citadel".to_string()];
    e1.comment = "Citadel Gates".to_string();
    e1.content = "The obsidian citadel gates.".to_string();

    // 3a. CRUD upsert fails visibly when graph sync fails and marks the book stale.
    let upsert_err = engine
        .upsert_entry(graph_book, e1.clone())
        .await
        .expect_err("upsert_entry must surface graph sync failure");
    let upsert_err_str = upsert_err.to_string();
    assert!(
        upsert_err_str.contains("tt_worldinfo_graph")
            && upsert_err_str.contains("stale")
            && upsert_err_str.contains("triviumdb write unavailable"),
        "expected visible graph sync failure with stale notice, got: {upsert_err_str}"
    );
    // SQLite row was persisted before graph sync failed.
    assert!(
        fixture
            .world_info_repository
            .get_entry(graph_book, 10)
            .await
            .expect("read persisted entry")
            .is_some()
    );

    // 3b. Stale book blocks Graph recall in both `search()` and `activate_for_context()`.
    let stale_search_err = engine
        .search(
            "citadel",
            Some(&[graph_book.to_string()]),
            Some(&[WorldInfoSearchMode::Keyword, WorldInfoSearchMode::Graph]),
            5,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect_err("search with Graph mode must fail fast while book graph is stale");
    assert!(
        stale_search_err.to_string().contains("stale")
            && stale_search_err.to_string().contains(graph_book),
        "expected stale graph error from search, got: {stale_search_err}"
    );

    let stale_act_err = engine
        .activate_for_context(
            &WorldInfoActivationRequest {
                scoped_books: vec![(WorldBookScope::Global, graph_book.to_string())],
                scan: GreenLightScanContext {
                    messages: vec!["Approach the citadel".to_string()],
                    total_chat_messages: 1,
                    ..Default::default()
                },
                enable_graph: true,
                enable_vector: false,
                ..Default::default()
            },
            &MacroEngine::default(),
        )
        .await
        .expect_err(
            "activate_for_context with Graph mode must fail fast while book graph is stale",
        );
    assert!(
        stale_act_err.to_string().contains("stale")
            && stale_act_err.to_string().contains(graph_book),
        "expected stale graph error from activate_for_context, got: {stale_act_err}"
    );

    // 3c. With Graph disabled while stale, search succeeds and reports both disabled modes & stale graph!
    let disabled_search = engine
        .search(
            "citadel",
            Some(&[graph_book.to_string()]),
            Some(&[WorldInfoSearchMode::Keyword]),
            5,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect("keyword-only search succeeds while graph is stale");
    assert_eq!(disabled_search.hits.len(), 1);
    assert!(
        disabled_search
            .diagnostics
            .iter()
            .any(|d| d == "fts: disabled"),
        "expected fts: disabled in diagnostics: {:?}",
        disabled_search.diagnostics
    );
    assert!(
        disabled_search
            .diagnostics
            .iter()
            .any(|d| d == "vector: disabled"),
        "expected vector: disabled in diagnostics: {:?}",
        disabled_search.diagnostics
    );
    assert!(
        disabled_search
            .diagnostics
            .iter()
            .any(|d| d.contains("graph: disabled")
                && d.contains("stale")
                && d.contains(graph_book)),
        "expected stale graph notice when graph disabled: {:?}",
        disabled_search.diagnostics
    );

    // 3d. upsert_entries_batch and delete_entries also surface graph failure visibly.
    let mut e2 = WorldEntry::new_default(graph_book, 11, 0);
    e2.keys = vec!["spire".to_string()];
    e2.content = "The tall spire.".to_string();
    let batch_err = engine
        .upsert_entries_batch(graph_book, vec![e2])
        .await
        .expect_err("upsert_entries_batch must surface graph sync failure");
    assert!(
        batch_err.to_string().contains("tt_worldinfo_graph")
            && batch_err.to_string().contains("stale"),
        "expected visible graph failure on upsert_entries_batch, got: {batch_err}"
    );
    let del_err = engine
        .delete_entries(graph_book, &[11])
        .await
        .expect_err("delete_entries must surface graph delete/sync failure");
    assert!(
        del_err.to_string().contains("tt_worldinfo_graph") && del_err.to_string().contains("stale"),
        "expected visible graph failure on delete_entries, got: {del_err}"
    );

    // 3e. Recover graph backend -> sync_book_graph clears stale flag, and search() emits unified diagnostics
    // for unindexed vectors, absent graph seed nodes, and no-seed graph skips.
    fail_writes.store(false, Ordering::SeqCst);
    engine
        .sync_book_graph(graph_book)
        .await
        .expect("sync_book_graph clears stale flag once backend recovers");

    let full_search = engine
        .search(
            "citadel",
            Some(&[graph_book.to_string()]),
            None,
            5,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect("full search succeeds after graph sync recovery");
    assert_eq!(full_search.hits.len(), 1);
    assert!(
        full_search
            .diagnostics
            .iter()
            .any(|d| d.contains("vector: skipped") && d.contains(graph_book)),
        "expected unindexed vector diagnostic in search(): {:?}",
        full_search.diagnostics
    );
    assert!(
        full_search
            .diagnostics
            .iter()
            .any(|d| d.contains("not indexed in `tt_worldinfo_graph`")
                && d.contains("GraphSyncBook#10")),
        "expected missing graph seed diagnostic in search(): {:?}",
        full_search.diagnostics
    );

    let no_seed_search = engine
        .search(
            "nonexistent_token_xyz",
            Some(&[graph_book.to_string()]),
            None,
            5,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect("zero-hit search succeeds with diagnostics");
    assert!(no_seed_search.hits.is_empty());
    assert!(
        no_seed_search
            .diagnostics
            .iter()
            .any(|d| d.contains("graph: skipped (no seed hits")),
        "expected graph no-seed skip diagnostic in search(): {:?}",
        no_seed_search.diagnostics
    );

    // 3f. When all entries in a synced book are disabled and purge delete fails,
    // sync_book_graph MUST fail and keep the book marked stale (never clearing stale early).
    let mut disabled_e1 = e1.clone();
    disabled_e1.disabled = true;
    fixture
        .world_info_repository
        .upsert_entry(graph_book, disabled_e1)
        .await
        .expect("disable sole entry directly in SQLite");
    fail_writes.store(true, Ordering::SeqCst);
    let empty_purge_err = engine
        .sync_book_graph(graph_book)
        .await
        .expect_err("all-disabled book sync must fail when deleting old graph nodes fails");
    assert!(
        empty_purge_err
            .to_string()
            .contains("triviumdb write unavailable"),
        "expected graph delete failure, got: {empty_purge_err}"
    );
    let still_stale_err = engine
        .search(
            "citadel",
            Some(&[graph_book.to_string()]),
            Some(&[WorldInfoSearchMode::Graph]),
            5,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect_err("stale gate must remain active when empty/disabled purge fails");
    assert!(
        still_stale_err.to_string().contains("stale")
            && still_stale_err.to_string().contains(graph_book),
        "expected stale graph error after failed empty purge, got: {still_stale_err}"
    );
    fail_writes.store(false, Ordering::SeqCst);
    assert_eq!(
        engine
            .sync_book_graph(graph_book)
            .await
            .expect("empty/disabled purge succeeds once writes recover"),
        0
    );
    engine
        .search(
            "citadel",
            Some(&[graph_book.to_string()]),
            Some(&[WorldInfoSearchMode::Graph]),
            5,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect("stale gate clears only after old graph nodes are purged");
}

#[tokio::test]
async fn worldinfo_sync_book_graph_purges_disabled_and_emptied_book_nodes_and_edges() {
    use tt_application::services::world_info_engine_service::{
        WORLDINFO_GRAPH_NAMESPACE, WorldInfoActivationRequest,
    };
    use tt_contracts::database::{
        DatabaseOperation, DatabaseRequest, DatabaseResponse, QueryResult,
    };
    use tt_contracts::observability::WorldInfoRecallSource;
    use tt_contracts::world_info::WorldInfoSearchMode;
    use tt_domain::macro_engine::MacroEngine;
    use tt_domain::models::world_info::matcher::GreenLightScanContext;
    use tt_ports::repositories::vector_repository::LocalEmbeddingModel;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let purge_book = "Purge'Book 中文";
    let survivor_book = "SurvivorBook";

    let count_book_graph_nodes = |book: String| {
        let db = Arc::clone(&fixture.database_service);
        async move {
            let mut params = std::collections::BTreeMap::new();
            params.insert("book".to_string(), Value::String(book));
            let resp = db
                .execute(DatabaseRequest::Execute {
                    namespace: WORLDINFO_GRAPH_NAMESPACE.to_string(),
                    operation: Box::new(DatabaseOperation::Query {
                        query: "MATCH (n) WHERE n.book == $book RETURN n".to_string(),
                        params,
                    }),
                })
                .await
                .expect("query book graph nodes");
            let DatabaseResponse::Query(QueryResult::Query { rows }) = resp else {
                panic!("expected QueryResult::Query, got: {resp:?}");
            };
            rows.len()
        }
    };

    let graph_edge_count = || {
        let db = Arc::clone(&fixture.database_service);
        async move {
            let resp = db
                .execute(DatabaseRequest::Execute {
                    namespace: WORLDINFO_GRAPH_NAMESPACE.to_string(),
                    operation: Box::new(DatabaseOperation::Stats),
                })
                .await
                .expect("read graph stats");
            let DatabaseResponse::Stats(stats) = resp else {
                panic!("expected Stats, got: {resp:?}");
            };
            (stats.graph.node_count, stats.graph.edge_count)
        }
    };

    // Seed an independent control book that must never be affected by purging `purge_book`.
    let mut s1 = WorldEntry::new_default(survivor_book, 1, 0);
    s1.keys = vec!["harbor".to_string()];
    s1.comment = "Harbor Keep".to_string();
    s1.content = "Safe harbor tower.".to_string();
    fixture
        .world_info_engine
        .upsert_entry(survivor_book, s1)
        .await
        .expect("upsert survivor book");

    // Seed 3 linked entries in `purge_book`: 1 mentions 2 ("moonwell"), 2 mentions 3 ("starforge").
    let mut e1 = WorldEntry::new_default(purge_book, 1, 0);
    e1.keys = vec!["astral".to_string()];
    e1.comment = "Astral Gate".to_string();
    e1.content = "The astral gate leads straight to the moonwell.".to_string();

    let mut e2 = WorldEntry::new_default(purge_book, 2, 0);
    e2.keys = vec!["moonwell".to_string()];
    e2.comment = "Moonwell".to_string();
    e2.content = "Waters of the moonwell cool the starforge.".to_string();

    let mut e3 = WorldEntry::new_default(purge_book, 3, 0);
    e3.keys = vec!["starforge".to_string()];
    e3.comment = "Starforge".to_string();
    e3.content = "Ancient forge of fallen stars.".to_string();

    fixture
        .world_info_engine
        .upsert_entries_batch(purge_book, vec![e1.clone(), e2.clone(), e3.clone()])
        .await
        .expect("seed 3 linked entries");

    assert_eq!(count_book_graph_nodes(purge_book.to_string()).await, 3);
    assert_eq!(count_book_graph_nodes(survivor_book.to_string()).await, 1);
    let (_, initial_edges) = graph_edge_count().await;
    assert!(
        initial_edges >= 2,
        "expected deterministic mention edges in real TriviumDB, got {initial_edges}"
    );

    // Confirm Graph recall traverses 1 -> 2 ("moonwell").
    let linked_hits = fixture
        .world_info_engine
        .search(
            "astral",
            Some(&[purge_book.to_string()]),
            Some(&[WorldInfoSearchMode::Keyword, WorldInfoSearchMode::Graph]),
            10,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect("graph search finds linked moonwell");
    assert!(
        linked_hits
            .hits
            .iter()
            .any(|h| h.uid == 2 && h.sources.contains(&WorldInfoRecallSource::Graph)),
        "expected uid=2 via Graph recall, got: {:?}",
        linked_hits.hits
    );

    // 1. Disabling 1 of 3 entries purges only that disabled entry's node and its edges.
    let mut e3_disabled = e3.clone();
    e3_disabled.disabled = true;
    fixture
        .world_info_engine
        .upsert_entry(purge_book, e3_disabled)
        .await
        .expect("disable entry 3 and reconcile graph");
    assert_eq!(count_book_graph_nodes(purge_book.to_string()).await, 2);
    assert_eq!(count_book_graph_nodes(survivor_book.to_string()).await, 1);

    // 2. Disabling ALL remaining entries and running sync_book_graph purges every node & edge of `purge_book`.
    let mut e1_disabled = e1.clone();
    e1_disabled.disabled = true;
    let mut e2_disabled = e2.clone();
    e2_disabled.disabled = true;
    fixture
        .world_info_repository
        .upsert_entries_batch(purge_book, vec![e1_disabled, e2_disabled])
        .await
        .expect("disable remaining entries directly in SQLite");
    assert_eq!(
        fixture
            .world_info_engine
            .sync_book_graph(purge_book)
            .await
            .expect("sync all-disabled book purges graph"),
        0
    );
    assert_eq!(
        count_book_graph_nodes(purge_book.to_string()).await,
        0,
        "all-disabled book must leave zero nodes in tt_worldinfo_graph"
    );
    let (nodes_after_disable, edges_after_disable) = graph_edge_count().await;
    assert_eq!(
        edges_after_disable, 0,
        "all-disabled book must leave zero edges in tt_worldinfo_graph"
    );
    assert_eq!(
        nodes_after_disable, 2,
        "only survivor book entry node + deterministic book_index node should remain"
    );
    let post_disable_act = fixture
        .world_info_engine
        .activate_for_context(
            &WorldInfoActivationRequest {
                scoped_books: vec![(WorldBookScope::Global, purge_book.to_string())],
                scan: GreenLightScanContext {
                    messages: vec!["Enter the astral gate".to_string()],
                    total_chat_messages: 1,
                    ..Default::default()
                },
                enable_graph: true,
                enable_vector: false,
                ..Default::default()
            },
            &MacroEngine::default(),
        )
        .await
        .expect("activation on all-disabled book succeeds cleanly");
    assert!(post_disable_act.ephemeral_dynamic_entries.is_empty());

    // 3. Cross-book incoming edges + missing/corrupted `payload.book` + emptied SQLite book:
    // Re-populate `purge_book`, inject cross-book incoming edges from `survivor_book` to
    // `purge_book` entries 2 & 3, then corrupt/strip `payload.book` on those nodes so TQL
    // `MATCH (n) WHERE n.book == $book` can no longer find them, then empty SQLite and sync.
    fixture
        .world_info_engine
        .upsert_entries_batch(purge_book, vec![e1, e2, e3])
        .await
        .expect("re-enable entries 1, 2, 3");
    assert_eq!(count_book_graph_nodes(purge_book.to_string()).await, 3);

    let list_node_ids_by_uid = |book: String| {
        let db = Arc::clone(&fixture.database_service);
        async move {
            let mut params = std::collections::BTreeMap::new();
            params.insert("book".to_string(), Value::String(book));
            let resp = db
                .execute(DatabaseRequest::Execute {
                    namespace: WORLDINFO_GRAPH_NAMESPACE.to_string(),
                    operation: Box::new(DatabaseOperation::Query {
                        query: "MATCH (n) WHERE n.book == $book RETURN n".to_string(),
                        params,
                    }),
                })
                .await
                .expect("query nodes for id lookup");
            let DatabaseResponse::Query(QueryResult::Query { rows }) = resp else {
                panic!("expected QueryResult::Query");
            };
            let mut by_uid = std::collections::HashMap::<i64, u64>::new();
            for mut row in rows {
                if let Some(tt_contracts::database::QueryValue::Node(node)) = row.remove("n")
                    && let Some(uid) = node.payload.get("uid").and_then(Value::as_i64)
                {
                    by_uid.insert(uid, node.id);
                }
            }
            by_uid
        }
    };

    let survivor_ids = list_node_ids_by_uid(survivor_book.to_string()).await;
    let purge_ids = list_node_ids_by_uid(purge_book.to_string()).await;
    let survivor_nid = survivor_ids[&1];
    let purge_nid_2 = purge_ids[&2];
    let purge_nid_3 = purge_ids[&3];

    // Add cross-book incoming edges of both custom & standard labels pointing into `purge_book`.
    fixture
        .database_service
        .execute(DatabaseRequest::Execute {
            namespace: WORLDINFO_GRAPH_NAMESPACE.to_string(),
            operation: Box::new(DatabaseOperation::Link {
                src: survivor_nid,
                dst: purge_nid_2,
                label: "cross_book_ref".to_string(),
                weight: 1.0,
                metadata: None,
            }),
        })
        .await
        .expect("link survivor -> purge#2");
    fixture
        .database_service
        .execute(DatabaseRequest::Execute {
            namespace: WORLDINFO_GRAPH_NAMESPACE.to_string(),
            operation: Box::new(DatabaseOperation::Link {
                src: survivor_nid,
                dst: purge_nid_3,
                label: "mentions".to_string(),
                weight: 1.0,
                metadata: None,
            }),
        })
        .await
        .expect("link survivor -> purge#3");

    // Corrupt payloads on purge#2 (missing `book`) and purge#3 (non-string `book`).
    fixture
        .database_service
        .execute(DatabaseRequest::Execute {
            namespace: WORLDINFO_GRAPH_NAMESPACE.to_string(),
            operation: Box::new(DatabaseOperation::UpdatePayload {
                id: purge_nid_2,
                payload: json!({ "corrupted": true }),
            }),
        })
        .await
        .expect("strip book payload on purge#2");
    fixture
        .database_service
        .execute(DatabaseRequest::Execute {
            namespace: WORLDINFO_GRAPH_NAMESPACE.to_string(),
            operation: Box::new(DatabaseOperation::UpdatePayload {
                id: purge_nid_3,
                payload: json!({ "book": 12345 }),
            }),
        })
        .await
        .expect("corrupt book payload type on purge#3");

    // Confirm TQL payload scan alone now misses the two corrupted nodes (only uid=1 remains visible).
    assert_eq!(count_book_graph_nodes(purge_book.to_string()).await, 1);

    // Empty the SQLite book completely and sync -> deterministic book_index + bidirectional unlink
    // must still delete ALL nodes (including corrupted-payload nodes) and ALL cross-book incoming edges.
    fixture
        .world_info_repository
        .delete_entries(purge_book, &[1, 2, 3])
        .await
        .expect("empty book in SQLite");
    assert_eq!(
        fixture
            .world_info_engine
            .sync_book_graph(purge_book)
            .await
            .expect("sync emptied book purges corrupted nodes and cross-book incoming edges"),
        0
    );
    assert_eq!(
        count_book_graph_nodes(purge_book.to_string()).await,
        0,
        "emptied book must leave zero nodes in tt_worldinfo_graph"
    );
    for deleted_nid in [purge_nid_2, purge_nid_3] {
        let resp = fixture
            .database_service
            .execute(DatabaseRequest::Execute {
                namespace: WORLDINFO_GRAPH_NAMESPACE.to_string(),
                operation: Box::new(DatabaseOperation::Get { id: deleted_nid }),
            })
            .await
            .expect("get purged corrupted node");
        assert!(
            matches!(resp, DatabaseResponse::Node(None)),
            "corrupted-payload node {deleted_nid} must be completely deleted: {resp:?}"
        );
    }

    // Verify `survivor_nid` has ZERO dangling edges in both `Get` and bidirectional `Subgraph`.
    let survivor_node_resp = fixture
        .database_service
        .execute(DatabaseRequest::Execute {
            namespace: WORLDINFO_GRAPH_NAMESPACE.to_string(),
            operation: Box::new(DatabaseOperation::Get { id: survivor_nid }),
        })
        .await
        .expect("get survivor node after purge");
    let DatabaseResponse::Node(Some(survivor_node)) = survivor_node_resp else {
        panic!("expected surviving SurvivorBook#1 node");
    };
    assert!(
        survivor_node.edges.is_empty(),
        "cross-book incoming edges on survivor node must be removed: {:?}",
        survivor_node.edges
    );
    let survivor_sub_resp = fixture
        .database_service
        .execute(DatabaseRequest::Execute {
            namespace: WORLDINFO_GRAPH_NAMESPACE.to_string(),
            operation: Box::new(DatabaseOperation::Subgraph {
                id: survivor_nid,
                max_depth: Some(2),
                labels: None,
                direction: Some(tt_contracts::database::Direction::Both),
            }),
        })
        .await
        .expect("subgraph on survivor node after purge");
    let DatabaseResponse::Subgraph(survivor_sub) = survivor_sub_resp else {
        panic!("expected Subgraph response");
    };
    assert!(
        survivor_sub.edges.is_empty(),
        "Subgraph from survivor book must have zero edges to deleted book: {:?}",
        survivor_sub.edges
    );
    assert!(
        !survivor_sub
            .nodes
            .iter()
            .any(|n| n.id == purge_nid_2 || n.id == purge_nid_3),
        "Subgraph must not reference any purged node: {:?}",
        survivor_sub.nodes
    );

    let (nodes_after_empty, edges_after_empty) = graph_edge_count().await;
    assert_eq!(edges_after_empty, 0);
    assert_eq!(nodes_after_empty, 2);
    assert_eq!(count_book_graph_nodes(survivor_book.to_string()).await, 1);

    // End-to-end Graph recall from survivor book sees ONLY survivor entry, never stale purged nodes.
    let survivor_search = fixture
        .world_info_engine
        .search(
            "harbor",
            Some(&[survivor_book.to_string(), purge_book.to_string()]),
            Some(&[WorldInfoSearchMode::Keyword, WorldInfoSearchMode::Graph]),
            10,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect("cross-book graph search succeeds after purge");
    assert_eq!(survivor_search.hits.len(), 1);
    assert_eq!(survivor_search.hits[0].book, survivor_book);
    assert_eq!(survivor_search.hits[0].uid, 1);

    // 4. Cross-book tampered `book_index` & ownership-mismatch guard:
    // Give `SurvivorBook` a second linked entry so we verify its nodes, internal edges, and
    // Graph recall all survive tampered index/ownership attacks against `purge_book`.
    let mut s1_linked = WorldEntry::new_default(survivor_book, 1, 0);
    s1_linked.keys = vec!["harbor".to_string()];
    s1_linked.comment = "Harbor Keep".to_string();
    s1_linked.content = "Safe harbor tower guiding ships to the lighthouse.".to_string();
    let mut s2 = WorldEntry::new_default(survivor_book, 2, 0);
    s2.keys = vec!["lighthouse".to_string()];
    s2.comment = "Lighthouse".to_string();
    s2.content = "Ancient beacon overlooking the harbor.".to_string();
    fixture
        .world_info_engine
        .upsert_entries_batch(survivor_book, vec![s1_linked, s2])
        .await
        .expect("seed 2 linked entries in survivor book");

    let mut p_guard = WorldEntry::new_default(purge_book, 10, 0);
    p_guard.keys = vec!["citadel".to_string()];
    p_guard.comment = "Citadel".to_string();
    p_guard.content = "Isolated purge book entry.".to_string();
    fixture
        .world_info_engine
        .upsert_entry(purge_book, p_guard)
        .await
        .expect("seed purge book entry 10");

    let survivor_ids_2 = list_node_ids_by_uid(survivor_book.to_string()).await;
    let survivor_nid_1 = survivor_ids_2[&1];
    let survivor_nid_2 = survivor_ids_2[&2];
    let purge_guard_nid = list_node_ids_by_uid(purge_book.to_string()).await[&10];

    let find_book_index_nid = |book: String| {
        let db = Arc::clone(&fixture.database_service);
        async move {
            let mut params = std::collections::BTreeMap::new();
            params.insert("book".to_string(), Value::String(book));
            let resp = db
                .execute(DatabaseRequest::Execute {
                    namespace: WORLDINFO_GRAPH_NAMESPACE.to_string(),
                    operation: Box::new(DatabaseOperation::Query {
                        query: "MATCH (n) WHERE n.indexBook == $book RETURN n".to_string(),
                        params,
                    }),
                })
                .await
                .expect("find book_index node");
            let DatabaseResponse::Query(QueryResult::Query { mut rows }) = resp else {
                panic!("expected QueryResult::Query");
            };
            assert_eq!(rows.len(), 1, "expected exactly 1 book_index node");
            match rows.remove(0).remove("n") {
                Some(tt_contracts::database::QueryValue::Node(node)) => node.id,
                other => panic!("unexpected book_index cell: {other:?}"),
            }
        }
    };
    let purge_index_nid = find_book_index_nid(purge_book.to_string()).await;

    let assert_survivor_intact = || {
        let engine = Arc::clone(&fixture.world_info_engine);
        let db = Arc::clone(&fixture.database_service);
        let survivor_book = survivor_book.to_string();
        async move {
            for nid in [survivor_nid_1, survivor_nid_2] {
                let resp = db
                    .execute(DatabaseRequest::Execute {
                        namespace: WORLDINFO_GRAPH_NAMESPACE.to_string(),
                        operation: Box::new(DatabaseOperation::Get { id: nid }),
                    })
                    .await
                    .expect("get survivor node");
                assert!(
                    matches!(resp, DatabaseResponse::Node(Some(_))),
                    "survivor node {nid} must remain intact"
                );
            }
            let search = engine
                .search(
                    "harbor",
                    Some(std::slice::from_ref(&survivor_book)),
                    Some(&[WorldInfoSearchMode::Keyword, WorldInfoSearchMode::Graph]),
                    10,
                    LocalEmbeddingModel::default(),
                )
                .await
                .expect("survivor graph recall must remain intact");
            assert!(
                search.hits.iter().any(|h| h.book == survivor_book
                    && h.uid == 2
                    && h.sources.contains(&WorldInfoRecallSource::Graph)),
                "survivor internal Graph edge (harbor -> lighthouse) must remain intact: {:?}",
                search.hits
            );
        }
    };

    // 4a. Injecting raw `nodeIds` pointing to SurvivorBook nodes into `purge_book`'s index fails fast.
    fixture
        .database_service
        .execute(DatabaseRequest::Execute {
            namespace: WORLDINFO_GRAPH_NAMESPACE.to_string(),
            operation: Box::new(DatabaseOperation::UpdatePayload {
                id: purge_index_nid,
                payload: json!({
                    "kind": "book_index",
                    "indexBook": purge_book,
                    "nodeIds": [survivor_nid_1, survivor_nid_2],
                    "uids": [10],
                }),
            }),
        })
        .await
        .expect("tamper book_index with raw cross-book nodeIds");
    let raw_ids_err = fixture
        .world_info_engine
        .sync_book_graph(purge_book)
        .await
        .expect_err("tampered raw nodeIds in book_index must fail fast");
    assert!(
        raw_ids_err.to_string().contains("nodeIds"),
        "expected raw nodeIds rejection, got: {raw_ids_err}"
    );
    assert!(
        fixture
            .world_info_engine
            .search(
                "citadel",
                Some(&[purge_book.to_string()]),
                Some(&[WorldInfoSearchMode::Graph]),
                5,
                LocalEmbeddingModel::default(),
            )
            .await
            .expect_err("purge_book must remain stale after tampered index failure")
            .to_string()
            .contains("stale")
    );
    assert_survivor_intact().await;

    // 4b. Tampering `indexBook` to point at SurvivorBook fails fast without touching SurvivorBook.
    fixture
        .database_service
        .execute(DatabaseRequest::Execute {
            namespace: WORLDINFO_GRAPH_NAMESPACE.to_string(),
            operation: Box::new(DatabaseOperation::UpdatePayload {
                id: purge_index_nid,
                payload: json!({
                    "kind": "book_index",
                    "indexBook": survivor_book,
                    "uids": [1, 2],
                }),
            }),
        })
        .await
        .expect("tamper book_index indexBook");
    let wrong_book_err = fixture
        .world_info_engine
        .sync_book_graph(purge_book)
        .await
        .expect_err("cross-book indexBook mismatch must fail fast");
    assert!(
        wrong_book_err.to_string().contains("ownership mismatch"),
        "expected ownership mismatch error, got: {wrong_book_err}"
    );
    assert_survivor_intact().await;

    // 4c. Even with a valid book_index, a candidate node whose payload claims another book
    // fails ownership verification before any Unlink or Delete runs.
    fixture
        .database_service
        .execute(DatabaseRequest::Execute {
            namespace: WORLDINFO_GRAPH_NAMESPACE.to_string(),
            operation: Box::new(DatabaseOperation::UpdatePayload {
                id: purge_index_nid,
                payload: json!({
                    "kind": "book_index",
                    "indexBook": purge_book,
                    "uids": [10],
                }),
            }),
        })
        .await
        .expect("restore valid book_index payload");
    fixture
        .database_service
        .execute(DatabaseRequest::Execute {
            namespace: WORLDINFO_GRAPH_NAMESPACE.to_string(),
            operation: Box::new(DatabaseOperation::UpdatePayload {
                id: purge_guard_nid,
                payload: json!({
                    "kind": "entry",
                    "book": survivor_book,
                    "uid": 99,
                }),
            }),
        })
        .await
        .expect("forge cross-book payload on purge candidate node");
    let candidate_mismatch_err = fixture
        .world_info_engine
        .sync_book_graph(purge_book)
        .await
        .expect_err("cross-book candidate node payload must fail fast before delete");
    assert!(
        candidate_mismatch_err
            .to_string()
            .contains("ownership mismatch")
            && candidate_mismatch_err.to_string().contains(survivor_book),
        "expected candidate ownership mismatch mentioning SurvivorBook, got: {candidate_mismatch_err}"
    );
    let forged_still_present = fixture
        .database_service
        .execute(DatabaseRequest::Execute {
            namespace: WORLDINFO_GRAPH_NAMESPACE.to_string(),
            operation: Box::new(DatabaseOperation::Get {
                id: purge_guard_nid,
            }),
        })
        .await
        .expect("check mismatched node not deleted");
    assert!(
        matches!(forged_still_present, DatabaseResponse::Node(Some(_))),
        "node failing ownership verification must not be deleted"
    );
    assert_survivor_intact().await;

    // 4d. Repairing the candidate payload lets sync_book_graph succeed and clears stale.
    fixture
        .database_service
        .execute(DatabaseRequest::Execute {
            namespace: WORLDINFO_GRAPH_NAMESPACE.to_string(),
            operation: Box::new(DatabaseOperation::UpdatePayload {
                id: purge_guard_nid,
                payload: json!({
                    "kind": "entry",
                    "book": purge_book,
                    "uid": 10,
                }),
            }),
        })
        .await
        .expect("repair purge candidate payload");
    fixture
        .world_info_engine
        .sync_book_graph(purge_book)
        .await
        .expect("sync recovers and clears stale after repair");
    assert_survivor_intact().await;
}

fn build_test_tavern_helper(
    fixture: &AgentRuntimeFixture,
    recording_repo: Arc<RecordingChatCompletionRepo>,
) -> TavernHelperService {
    let secret_repo = Arc::new(SqliteSecretRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    let generation_runtime = Arc::new(GenerationRuntime::new(None, false));
    let ios_policy = tt_domain::ios_policy::resolve_ios_policy_activation_report(
        tt_domain::ios_policy::IosPolicyScope::Ignored,
        None,
        None,
    )
    .expect("ios policy");
    let chat_completion_service = Arc::new(ChatCompletionService::new(
        recording_repo,
        secret_repo,
        fixture.settings_repository.clone(),
        Arc::new(SqlitePromptCacheRepository::new(Arc::clone(
            &fixture.sqlite_library,
        ))),
        Arc::clone(&generation_runtime),
        ios_policy,
    ));
    let chat_history_coordinator = Arc::new(ChatHistoryCoordinator::new(
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    ));
    let chat_commit_service = Arc::new(ChatCommitService::new(
        fixture.chat_repository.clone(),
        chat_history_coordinator,
    ));
    TavernHelperService::new(
        fixture.chat_state_service.clone(),
        fixture.world_info_engine.clone(),
        fixture.world_info_repository.clone(),
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
        chat_commit_service,
        fixture.character_repository.clone(),
        fixture.preset_repository.clone(),
        fixture.regex_service.clone(),
        fixture.context_compiler.clone(),
        chat_completion_service,
        generation_runtime,
        fixture.llm_connection_service.clone(),
    )
}

fn test_tool_call(id: &str, name: &str, arguments: Value) -> Value {
    json!({
        "id": id,
        "type": "function",
        "function": {
            "name": name,
            "arguments": arguments.to_string(),
        }
    })
}

fn test_tool_response(calls: Vec<Value>) -> Value {
    json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "",
                "tool_calls": calls,
            }
        }]
    })
}

#[tokio::test]
async fn tavern_helper_partial_lorebook_and_integrity_workspace_key_unification() {
    use tt_application::services::agent_identity::workspace_id_for_stable_chat_id;
    use tt_contracts::tavern_helper::TavernLorebookEntryInputDto;
    use tt_domain::models::chat_state::{SceneWorkingSet, set_swipe_state_id};
    use tt_domain::models::world_info::SelectiveLogic;

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let fixture = agent_runtime_fixture(root);

    let char_name = "Alice";
    let chat_file = "integrity_unify.jsonl";
    let book = "CardBook";
    let integrity = "integrity-uuid-round12";
    save_test_character(&fixture.character_repository, char_name, book, json!({})).await;

    let chat_ref = AgentChatRef::Character {
        character_id: char_name.to_string(),
        file_name: chat_file.to_string(),
    };
    let expected_ws = workspace_id_for_stable_chat_id(&chat_ref, integrity).expect("workspace key");

    // 1. Partial community/ST lorebook entry create & update preserves extra_raw_json and refreshes L0/L1.
    let minimal_create: Vec<TavernLorebookEntryInputDto> = serde_json::from_value(json!([
        {
            "comment": "Vault",
            "keys": ["vault", "gold"],
            "content": "Ancient silver vault beneath the abbey."
        },
        {
            "name": "Gate",
            "key": ["gate"],
            "keysecondary": ["key"],
            "order": 33,
            "disable": true,
            "selectiveLogic": 2,
            "content": "Iron gate sealed by rune.",
            "extra_raw_json": "{\"customExtension\":77}"
        }
    ]))
    .expect("deserialize minimal community lorebook entries");

    let recording_repo = Arc::new(RecordingChatCompletionRepo::new());
    let th = build_test_tavern_helper(&fixture, recording_repo);

    let created = th
        .create_lorebook_entries(book, minimal_create)
        .await
        .expect("create minimal lorebook entries");
    assert_eq!(created.len(), 2);
    assert_eq!(created[0].comment, "Vault");
    assert_eq!(created[0].keys, vec!["vault", "gold"]);
    assert!(!created[0].l0_line.is_empty());
    assert_eq!(created[0].l1_card, created[0].content);
    assert!(created[0].token_count > 0);
    assert_eq!(created[1].comment, "Gate");
    assert_eq!(created[1].display_order, 33);
    assert!(created[1].disabled);
    assert_eq!(created[1].selective_logic, SelectiveLogic::NotAny);

    // Partial update via `{ uid, content, enabled: false }` keeps comment, keys, and extra_raw_json intact.
    let gate_uid = created[1].uid;
    let partial_update: Vec<TavernLorebookEntryInputDto> = serde_json::from_value(json!([
        { "uid": gate_uid, "content": "Unlocked iron gate.", "enabled": true }
    ]))
    .expect("deserialize partial update");
    let updated = th
        .set_lorebook_entries(book, partial_update)
        .await
        .expect("partial set_lorebook_entries");
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].comment, "Gate");
    assert_eq!(updated[0].keys, vec!["gate"]);
    assert_eq!(updated[0].content, "Unlocked iron gate.");
    assert!(!updated[0].disabled);
    assert!(updated[0].extra_raw_json.contains("customExtension"));

    // Missing `uid` in `set_lorebook_entries` must fail fast.
    let missing_uid: Vec<TavernLorebookEntryInputDto> =
        serde_json::from_value(json!([{ "content": "No uid" }])).expect("deserialize");
    let missing_uid_err = th
        .set_lorebook_entries(book, missing_uid)
        .await
        .expect_err("set_lorebook_entries without uid must fail fast");
    assert!(missing_uid_err.to_string().contains("uid"));

    // 2. Seed an Agent-committed state version carrying a persist manifest under the integrity workspace key.
    let seed_manifest = json!({
        "version": 2,
        "stateId": "agent-persist-0",
        "runId": "run-seed",
        "baseStateId": null,
        "createdAt": "2026-01-01T00:00:00Z",
        "files": [],
        "directories": [],
        "changes": []
    })
    .to_string();
    let mut initial_vars = Map::new();
    initial_vars.insert("seed_flag".to_string(), json!("alive"));
    let agent_state = fixture
        .chat_state_service
        .commit_next_state(
            &expected_ws,
            None,
            Some("run-seed"),
            initial_vars,
            SceneWorkingSet::default(),
            Some(seed_manifest.clone()),
        )
        .await
        .expect("commit seed agent state");

    let mut msg0 = json!({
        "name": char_name,
        "is_user": false,
        "mes": "Welcome, traveler.",
        "swipe_id": 0,
        "swipes": ["Welcome, traveler."],
        "swipe_info": [{}]
    });
    set_swipe_state_id(&mut msg0, 0, &agent_state.state_id);

    let mut chat = Chat::new("Traveler", char_name);
    chat.file_name = Some(chat_file.to_string());
    chat.chat_metadata.integrity = Some(integrity.to_string());
    chat.messages
        .push(serde_json::from_value::<ChatMessage>(msg0).expect("chat message"));
    fixture
        .chat_repository
        .save(&chat)
        .await
        .expect("save chat");

    // 3. Call TavernHelper WITHOUT passing `stable_chat_id` (only `chat_ref`), simulating a floor iframe.
    let ctx_without_stable = TavernChatContextDto {
        chat_ref: Some(chat_ref.clone()),
        stable_chat_id: None,
        character_name: Some(char_name.to_string()),
        user_name: Some("Traveler".to_string()),
        preset_name: None,
        message_id: Some(0),
        swipe_id: Some(0),
    };
    let mut patch = Map::new();
    patch.insert("quest_rank".to_string(), json!("S"));
    let mutated = th
        .insert_or_assign_variables(
            &ctx_without_stable,
            patch,
            &TavernVariableOptionDto::default(),
        )
        .await
        .expect("TavernHelper variable mutation resolves workspace_key from header integrity");
    let committed_id = mutated.state_id.as_deref().expect("committed state id");
    assert_eq!(mutated.variables["seed_flag"], json!("alive"));
    assert_eq!(mutated.variables["quest_rank"], json!("S"));

    // Verify the state lives in the exact integrity workspace_key AND preserved Agent persist_manifest_json.
    let stored = fixture
        .chat_state_service
        .get_state(&expected_ws, committed_id)
        .await
        .expect("read state")
        .expect("state must exist under canonical integrity workspace_key");
    assert_eq!(
        stored.persist_manifest_json.as_deref(),
        Some(seed_manifest.as_str())
    );
    assert_eq!(stored.variables["quest_rank"], json!("S"));

    // Verify ContextCompiler compiles from the exact same workspace_key and reads TavernHelper's variable.
    let compiled = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextRequest {
            chat_ref: chat_ref.clone(),
            stable_chat_id: integrity.to_string(),
            generation_type: "normal".to_string(),
            preset_name: None,
            inline_preset: Some(json!({
                "prompts": [
                    {
                        "identifier": "main",
                        "role": "system",
                        "content": "Rank is <%= getvar('quest_rank') %>"
                    }
                ],
                "prompt_order": [{
                    "character_id": 100001,
                    "order": [
                        { "identifier": "main", "enabled": true },
                        { "identifier": "chatHistory", "enabled": true }
                    ]
                }]
            })),
            connection_ref: None,
            model_id: None,
            user_name: Some("Traveler".to_string()),
            persona_description: None,
            extra_world_books: Vec::new(),
            compilation_mode: CompilationMode::Standard,
            read_only_preview: true,
            agent_system_prompt: None,
            agent_task_prompt: None,
            cache_scope_suffix: None,
            up_to_message_count: None,
            world_info_budget_pct: None,
            world_info_hard_token_cap: None,
            evaluate_ejs: true,
            extension_prompts: Vec::new(),
            include_world_info: false,
        })
        .await
        .expect("context compiler sees TavernHelper variable");
    let rendered_prompt = serde_json::to_string(&compiled.messages).expect("serialize compiled");
    assert!(
        rendered_prompt.contains("Rank is S"),
        "ContextCompiler must see variable written via TavernHelper without stableChatId: {rendered_prompt}"
    );

    // 4. Character chat missing `chat_metadata.integrity` with `stable_chat_id: None` must fail fast.
    let no_integrity_file = "missing_integrity.jsonl";
    let mut bad_chat = Chat::new("Traveler", char_name);
    bad_chat.file_name = Some(no_integrity_file.to_string());
    bad_chat.chat_metadata.integrity = None;
    fixture
        .chat_repository
        .save(&bad_chat)
        .await
        .expect("save chat without integrity");
    let missing_ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: char_name.to_string(),
            file_name: no_integrity_file.to_string(),
        }),
        stable_chat_id: None,
        ..Default::default()
    };
    let err = th
        .get_variables(&missing_ctx, &TavernVariableOptionDto::default())
        .await
        .expect_err(
            "missing chat_metadata.integrity must fail fast instead of fabricating workspace_key",
        );
    assert!(
        err.to_string().contains("chat_metadata.integrity"),
        "expected integrity validation error, got: {err}"
    );
}

#[tokio::test]
async fn tavern_helper_and_template_message_vars_are_strictly_swipe_isolated() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let fixture = agent_runtime_fixture(root);

    let char_name = "Alice";
    let chat_file = "swipe_msg_vars.jsonl";
    let integrity = "integrity-swipe-isolation";
    save_test_character(
        &fixture.character_repository,
        char_name,
        "SwipeBook",
        json!({}),
    )
    .await;

    // Seed message 0 with 2 swipes and a legacy top-level messageVars entry belonging to active swipe 0.
    let msg0 = json!({
        "name": char_name,
        "is_user": false,
        "mes": "Swipe zero text",
        "swipe_id": 0,
        "swipes": ["Swipe zero text", "Swipe one text"],
        "swipe_info": [{}, {}],
        "extra": {
            "tauritavern": {
                "messageVars": { "origin": "legacy_s0" }
            }
        }
    });
    let mut chat = Chat::new("Traveler", char_name);
    chat.file_name = Some(chat_file.to_string());
    chat.chat_metadata.integrity = Some(integrity.to_string());
    chat.messages
        .push(serde_json::from_value::<ChatMessage>(msg0).expect("chat message"));
    fixture
        .chat_repository
        .save(&chat)
        .await
        .expect("save chat");

    let recording_repo = Arc::new(RecordingChatCompletionRepo::new());
    let th = build_test_tavern_helper(&fixture, recording_repo);
    let base_ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: char_name.to_string(),
            file_name: chat_file.to_string(),
        }),
        stable_chat_id: None,
        character_name: Some(char_name.to_string()),
        user_name: Some("Traveler".to_string()),
        preset_name: None,
        message_id: Some(0),
        swipe_id: None,
    };

    // Mutate swipe 1 FIRST — must preserve swipe 0's legacy top-level vars and keep swipe 1 isolated.
    let mut s1_patch = Map::new();
    s1_patch.insert("mood".to_string(), json!("berserk"));
    s1_patch.insert("phase".to_string(), json!(2));
    th.insert_or_assign_variables(
        &base_ctx,
        s1_patch,
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Message,
            message_id: Some(0),
            swipe_id: Some(1),
        },
    )
    .await
    .expect("write swipe 1 message vars");

    // Mutate swipe 0 separately.
    let mut s0_patch = Map::new();
    s0_patch.insert("mood".to_string(), json!("calm"));
    th.insert_or_assign_variables(
        &base_ctx,
        s0_patch,
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Message,
            message_id: Some(0),
            swipe_id: Some(0),
        },
    )
    .await
    .expect("write swipe 0 message vars");

    let read_s0 = th
        .get_variables(
            &base_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Message,
                message_id: Some(0),
                swipe_id: Some(0),
            },
        )
        .await
        .expect("read swipe 0");
    assert_eq!(read_s0.variables["origin"], json!("legacy_s0"));
    assert_eq!(read_s0.variables["mood"], json!("calm"));
    assert!(read_s0.variables.get("phase").is_none());

    let read_s1 = th
        .get_variables(
            &base_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Message,
                message_id: Some(0),
                swipe_id: Some(1),
            },
        )
        .await
        .expect("read swipe 1");
    assert_eq!(read_s1.variables["mood"], json!("berserk"));
    assert_eq!(read_s1.variables["phase"], json!(2));
    assert!(read_s1.variables.get("origin").is_none());

    // PromptTemplateService::apply_output_side_effects targeting swipe 1 reads swipe 1's messageVars (not swipe 0's).
    let side_effect = fixture
        .prompt_template_service
        .apply_output_side_effects(OutputSideEffectRequestDto {
            character_name: Some(char_name.to_string()),
            chat_file: Some(chat_file.to_string()),
            group_id: None,
            stable_chat_id: integrity.to_string(),
            message_index: 0,
            swipe_id: 1,
            content: "<% setvar('observed_mood', getvar('mood', { scope: 'message' })); setvar('tag', 's1_done', { scope: 'message' }); %>Ok"
                .to_string(),
            parent_state_id: None,
            run_id: None,
            user_name: Some("Traveler".to_string()),
            active_world_books: Vec::new(),
            base_message_vars: None,
        })
        .await
        .expect("apply output side effects on swipe 1");
    assert!(side_effect.applied);
    assert_eq!(
        side_effect.next_variables["observed_mood"],
        json!("berserk")
    );
    assert_eq!(side_effect.next_message_vars["mood"], json!("berserk"));
    assert_eq!(side_effect.next_message_vars["tag"], json!("s1_done"));
    assert!(side_effect.next_message_vars.get("origin").is_none());
}

#[tokio::test]
async fn agent_workspace_commit_ejs_side_effects_survive_workspace_finish_with_and_without_persist_edits()
 {
    use tt_application::services::agent_identity::workspace_id_for_stable_chat_id;
    use tt_domain::models::chat_state::{
        SceneWorkingSet, extract_swipe_message_vars, set_swipe_message_vars, set_swipe_state_id,
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();

    // Run 1: NO `persist/` edits + 2 `workspace_commit`s mutating chat vars, persistent `@INJECT`, and message vars.
    // Run 2: Modifies `persist/journal.md` AND triggers EJS `workspace_commit`, chaining from Run 1's state.
    let fixture = agent_runtime_fixture_with_responses(
        root,
        vec![
            // --- Run 1 turn 1: write + commit 1 ---
            test_tool_response(vec![
                test_tool_call(
                    "r1_write_1",
                    "workspace_write_file",
                    json!({
                        "path": "output/main.md",
                        "content": "<% setvar('hp', 85); setvar('tag', 'step1', { scope: 'message' }); %>\n@INJECT(id=combat, role=system, priority=10, persistent=true) Boss enraged\nDraft 1"
                    }),
                ),
                test_tool_call("r1_commit_1", "workspace_commit", json!({})),
            ]),
            // --- Run 1 turn 2: write + commit 2 + finish (no persist/ changes) ---
            test_tool_response(vec![
                test_tool_call(
                    "r1_write_2",
                    "workspace_write_file",
                    json!({
                        "path": "output/main.md",
                        "content": "<% setvar('mp', 40); setvar('mood', 'alert', { scope: 'message' }); %>Final reply 1"
                    }),
                ),
                test_tool_call("r1_commit_2", "workspace_commit", json!({})),
                test_tool_call("r1_finish", "workspace_finish", json!({})),
            ]),
            // --- Run 2 turn 1: edit persist/journal.md + write EJS output + commit + finish ---
            test_tool_response(vec![
                test_tool_call(
                    "r2_persist",
                    "workspace_write_file",
                    json!({
                        "path": "persist/journal.md",
                        "content": "Boss defeated in turn 2."
                    }),
                ),
                test_tool_call(
                    "r2_write",
                    "workspace_write_file",
                    json!({
                        "path": "output/main.md",
                        "content": "<% setvar('hp', 42); setvar('mood', 'weary', { scope: 'message' }); %>Final reply 2"
                    }),
                ),
                test_tool_call("r2_commit", "workspace_commit", json!({})),
                test_tool_call("r2_finish", "workspace_finish", json!({})),
            ]),
        ],
    );

    let char_name = "Alice";
    let chat_file = "agent_ejs_finish.jsonl";
    let stable_chat_id = "stable-agent-ejs-finish";
    save_test_character(
        &fixture.character_repository,
        char_name,
        "AgentBook",
        json!({}),
    )
    .await;

    let chat_ref = AgentChatRef::Character {
        character_id: char_name.to_string(),
        file_name: chat_file.to_string(),
    };
    let workspace_id =
        workspace_id_for_stable_chat_id(&chat_ref, stable_chat_id).expect("workspace id");

    // Seed initial state S_0 and message 0.
    let mut s0_vars = Map::new();
    s0_vars.insert("initial_var".to_string(), json!("from_s0"));
    let s0 = fixture
        .chat_state_service
        .commit_next_state(
            &workspace_id,
            None,
            None,
            s0_vars,
            SceneWorkingSet::default(),
            None,
        )
        .await
        .expect("commit S_0");

    let mut msg0 = json!({
        "name": char_name,
        "is_user": false,
        "mes": "Welcome to the boss arena.",
        "swipe_id": 0,
        "swipes": ["Welcome to the boss arena."],
        "swipe_info": [{}]
    });
    set_swipe_state_id(&mut msg0, 0, &s0.state_id);

    let mut chat = Chat::new("Traveler", char_name);
    chat.file_name = Some(chat_file.to_string());
    chat.chat_metadata.integrity = Some(stable_chat_id.to_string());
    chat.messages
        .push(serde_json::from_value::<ChatMessage>(msg0).expect("msg0"));
    fixture
        .chat_repository
        .save(&chat)
        .await
        .expect("save chat");

    let profile = resolve_contract_profile(&fixture).await;
    let request = chat_request("Execute boss turn");

    // Helper: runs one Agent run while simulating the real host chat commit + metadata update bridge.
    let run_and_resolve = |run_label: &'static str,
                           base_state_id: String,
                           target_msg_index: usize| {
        let service = fixture.service.clone();
        let agent_repo = fixture.agent_repository.clone();
        let chat_repo = fixture.chat_repository.clone();
        let profile = profile.clone();
        let chat_ref = chat_ref.clone();
        let payload = request.payload.clone();
        async move {
            let started = service
                .start_run(AgentStartRunDto {
                    chat_ref: chat_ref.clone(),
                    stable_chat_id: stable_chat_id.to_string(),
                    generation_type: "normal".to_string(),
                    profile_id: Some(profile.id.as_str().to_string()),
                    persist_base_state_id: Some(base_state_id),
                    prompt_snapshot: Some(json!({
                        "contextPolicy": &profile.context,
                        "chatCompletionPayload": payload,
                    })),
                    frozen_run_input_snapshot: Some(contract_frozen_run_input()),
                    generation_intent: None,
                    skill_scope_refs: AgentSkillScopeRefsDto::default(),
                    options: Default::default(),
                })
                .await
                .unwrap_or_else(|e| panic!("start {run_label}: {e}"));

            let run_id = started.run_id.clone();
            let mut resolved_commits = 0usize;
            let metadata_payload = tokio::time::timeout(AGENT_CONTRACT_ASYNC_TIMEOUT, async {
                loop {
                    let notified = agent_repo.notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    let events = read_agent_events(&agent_repo, &run_id).await;
                    for event in events
                        .iter()
                        .filter(|e| e.event_type == "chat_commit_requested")
                        .skip(resolved_commits)
                    {
                        // Persist committed assistant message into SQLite before resolving chat commit.
                        let mut persisted = chat_repo
                            .get_chat(char_name, chat_file)
                            .await
                            .expect("load chat");
                        while persisted.messages.len() <= target_msg_index {
                            let placeholder: ChatMessage = serde_json::from_value(json!({
                                "name": char_name,
                                "is_user": false,
                                "mes": "committed",
                                "swipe_id": 0,
                                "swipes": ["committed"],
                                "swipe_info": [{}]
                            }))
                            .expect("placeholder msg");
                            persisted.messages.push(placeholder);
                        }
                        chat_repo
                            .save(&persisted)
                            .await
                            .expect("save committed msg");

                        service
                            .resolve_chat_commit(AgentResolveChatCommitDto {
                                run_id: run_id.clone(),
                                commit_id: event.payload["commitId"].as_str().unwrap().to_string(),
                                message_id: Some(target_msg_index.to_string()),
                                error: None,
                            })
                            .await
                            .expect("resolve chat commit");
                        resolved_commits += 1;
                    }
                    if let Some(meta_event) = events
                        .iter()
                        .find(|e| e.event_type == "persistent_state_metadata_update_requested")
                    {
                        let state_id = meta_event.payload["stateId"]
                            .as_str()
                            .expect("stateId")
                            .to_string();
                        let msg_vars = meta_event
                            .payload
                            .get("messageVars")
                            .and_then(Value::as_object)
                            .cloned();

                        // Mirror `mergePersistentStateExtraIntoMessage` on the chat record.
                        let mut persisted = chat_repo
                            .get_chat(char_name, chat_file)
                            .await
                            .expect("load chat");
                        let mut msg_val =
                            serde_json::to_value(&persisted.messages[target_msg_index])
                                .expect("serialize msg");
                        set_swipe_state_id(&mut msg_val, 0, &state_id);
                        if let Some(vars) = msg_vars {
                            set_swipe_message_vars(&mut msg_val, 0, vars);
                        }
                        persisted.messages[target_msg_index] =
                            serde_json::from_value(msg_val).expect("deserialize msg");
                        chat_repo
                            .save(&persisted)
                            .await
                            .expect("save metadata-bound chat");

                        service
                            .resolve_persistent_state_metadata_update(
                                AgentResolvePersistentStateMetadataUpdateDto {
                                    run_id: run_id.clone(),
                                    update_id: meta_event.payload["updateId"]
                                        .as_str()
                                        .unwrap()
                                        .to_string(),
                                    error: None,
                                },
                            )
                            .await
                            .expect("resolve persistent metadata update");
                        return meta_event.payload.clone();
                    }
                    notified.await;
                }
            })
            .await
            .expect("agent host resolver timed out");

            let terminal = wait_for_terminal_agent_run(&agent_repo, &run_id).await;
            assert_eq!(terminal.status, AgentRunStatus::Completed);
            (run_id, metadata_payload)
        }
    };

    // === Verify Run 1 (no persist/ edits, 2 commits) ===
    let (_run1_id, meta1) = run_and_resolve("run1", s0.state_id.clone(), 1).await;
    let state1_id = meta1["stateId"].as_str().expect("run1 stateId").to_string();
    assert_eq!(meta1["changeCount"], json!(0));
    assert_eq!(meta1["messageVars"]["tag"], json!("step1"));
    assert_eq!(meta1["messageVars"]["mood"], json!("alert"));

    let state1 = fixture
        .chat_state_service
        .get_state(&workspace_id, &state1_id)
        .await
        .expect("get state1")
        .expect("state1 exists");
    assert_eq!(state1.variables["initial_var"], json!("from_s0"));
    assert_eq!(state1.variables["hp"], json!(85));
    assert_eq!(state1.variables["mp"], json!(40));
    assert!(
        state1
            .scene_working_set
            .persistent_injects
            .iter()
            .any(|inj| inj.id == "combat" && inj.content == "Boss enraged"),
        "persistent @INJECT from workspace_commit must survive workspace_finish"
    );

    // === Verify Run 2 (WITH persist/journal.md edit AND EJS commit) ===
    let (run2_id, meta2) = run_and_resolve("run2", state1_id.clone(), 2).await;
    let state2_id = meta2["stateId"].as_str().expect("run2 stateId").to_string();
    assert_ne!(state2_id, state1_id);
    assert_eq!(meta2["changeCount"], json!(1));
    assert_eq!(meta2["messageVars"]["mood"], json!("weary"));

    let state2 = fixture
        .chat_state_service
        .get_state(&workspace_id, &state2_id)
        .await
        .expect("get state2")
        .expect("state2 exists");
    assert!(
        state2.persist_manifest_json.is_some(),
        "Run 2 must publish persist/journal.md manifest"
    );
    assert_eq!(state2.variables["initial_var"], json!("from_s0"));
    assert_eq!(state2.variables["hp"], json!(42));
    assert_eq!(state2.variables["mp"], json!(40));
    assert!(
        state2
            .scene_working_set
            .persistent_injects
            .iter()
            .any(|inj| inj.id == "combat"),
        "Run 2 final persist state must retain persistent @INJECT from earlier state"
    );
    // Parent of Run 2's final persist state must be Run 2's EJS intermediate state, NOT S_1 directly.
    let run2_parent = state2
        .parent_state_id
        .as_deref()
        .expect("state2 has parent");
    assert_ne!(run2_parent, state1_id.as_str());
    let run2_ejs = fixture
        .chat_state_service
        .get_state(&workspace_id, run2_parent)
        .await
        .expect("get run2 ejs")
        .expect("run2 ejs exists");
    assert_eq!(run2_ejs.run_id.as_deref(), Some(run2_id.as_str()));

    // Next turn: resolve_effective_state & extract_swipe_message_vars read back everything cleanly.
    let final_chat = fixture
        .chat_repository
        .get_chat(char_name, chat_file)
        .await
        .expect("load final chat");
    let raw_msgs: Vec<Value> = final_chat
        .messages
        .iter()
        .map(|m| serde_json::to_value(m).expect("msg json"))
        .collect();
    let effective = fixture
        .chat_state_service
        .resolve_effective_state(&workspace_id, &raw_msgs, None, None)
        .await
        .expect("resolve effective state");
    assert_eq!(effective.state_id, state2_id);
    assert_eq!(effective.variables["hp"], json!(42));
    assert_eq!(effective.variables["mp"], json!(40));
    assert!(effective.persist_manifest_json.is_some());
    assert_eq!(
        extract_swipe_message_vars(&raw_msgs[1], Some(0))["tag"],
        json!("step1")
    );
    assert_eq!(
        extract_swipe_message_vars(&raw_msgs[1], Some(0))["mood"],
        json!("alert")
    );
    assert_eq!(
        extract_swipe_message_vars(&raw_msgs[2], Some(0))["mood"],
        json!("weary")
    );
}

#[tokio::test]
async fn context_compiler_ejs_opt_out_extension_prompt_positions_and_chat_global_var_convergence() {
    use tt_contracts::context_compiler::{CompilationMode, ExtensionPromptDto};
    use tt_ports::repositories::chat_commit_repository::{
        ChatCommitOperation, ChatCommitRepository, ChatCommitTarget,
    };
    use tt_ports::repositories::settings_repository::SettingsRepository;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    let char_name = "Alice";
    let chat_file = "ordinary_compile_convergence.jsonl";
    let integrity = "integrity-ordinary-convergence";
    save_test_character(
        &fixture.character_repository,
        char_name,
        "ConvBook",
        json!({}),
    )
    .await;

    let mut chat = Chat::new("Traveler", char_name);
    chat.file_name = Some(chat_file.to_string());
    chat.chat_metadata.integrity = Some(integrity.to_string());
    chat.chat_metadata
        .variables
        .insert("legacy_seed".to_string(), json!("from_meta"));
    let user_msg = json!({
        "name": "Traveler",
        "is_user": true,
        "mes": "Hello <% setvar('should_not_run', 1) %><%= 2 + 2 %>"
    });
    let ai_msg = json!({
        "name": char_name,
        "is_user": false,
        "mes": "Greetings"
    });
    chat.messages
        .push(serde_json::from_value::<ChatMessage>(user_msg).expect("user msg"));
    chat.messages
        .push(serde_json::from_value::<ChatMessage>(ai_msg).expect("ai msg"));
    fixture
        .chat_repository
        .save(&chat)
        .await
        .expect("save initial chat");

    let chat_ref = AgentChatRef::Character {
        character_id: char_name.to_string(),
        file_name: chat_file.to_string(),
    };
    let workspace_id = tt_application::services::agent_identity::workspace_id_for_stable_chat_id(
        &chat_ref, integrity,
    )
    .expect("workspace_id");

    // 1. evaluate_ejs = false must preserve `<% ... %>` verbatim & insert extension_prompts at ST positions 2/0/1.
    let compiled = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextRequest {
            chat_ref: chat_ref.clone(),
            stable_chat_id: integrity.to_string(),
            generation_type: "normal".to_string(),
            preset_name: None,
            inline_preset: None,
            connection_ref: None,
            model_id: None,
            user_name: Some("Traveler".to_string()),
            persona_description: None,
            extra_world_books: Vec::new(),
            compilation_mode: CompilationMode::Standard,
            read_only_preview: true,
            agent_system_prompt: None,
            agent_task_prompt: None,
            cache_scope_suffix: None,
            up_to_message_count: None,
            world_info_budget_pct: None,
            world_info_hard_token_cap: None,
            evaluate_ejs: false,
            extension_prompts: vec![
                ExtensionPromptDto {
                    identifier: "ext_before".to_string(),
                    value: "EXT_POS_BEFORE".to_string(),
                    position: 2,
                    depth: 0,
                    role: 0,
                    scan: false,
                },
                ExtensionPromptDto {
                    identifier: "ext_after_prefix".to_string(),
                    value: "EXT_POS_AFTER_PREFIX".to_string(),
                    position: 0,
                    depth: 0,
                    role: 0,
                    scan: false,
                },
                ExtensionPromptDto {
                    identifier: "ext_depth_1".to_string(),
                    value: "EXT_POS_DEPTH_1".to_string(),
                    position: 1,
                    depth: 1,
                    role: 0,
                    scan: false,
                },
            ],
            include_world_info: false,
        })
        .await
        .expect("compile with evaluate_ejs=false and extension_prompts");

    let texts: Vec<String> = compiled
        .messages
        .iter()
        .map(|m| {
            m.parts
                .iter()
                .filter_map(|p| match p {
                    tt_domain::models::agent::AgentModelContentPart::Text { text } => {
                        Some(text.as_str())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect();
    assert_eq!(texts.first().map(String::as_str), Some("EXT_POS_BEFORE"));
    assert!(
        texts
            .iter()
            .any(|t| t.contains("<% setvar('should_not_run', 1) %><%= 2 + 2 %>")),
        "evaluate_ejs=false must pass raw EJS tags through untouched: {texts:?}"
    );
    assert!(
        !compiled.next_variables.contains_key("should_not_run"),
        "evaluate_ejs=false must not mutate variables"
    );
    let idx_after = texts
        .iter()
        .position(|t| t == "EXT_POS_AFTER_PREFIX")
        .expect("position=0 prompt present");
    let idx_depth = texts
        .iter()
        .position(|t| t == "EXT_POS_DEPTH_1")
        .expect("position=1 depth=1 prompt present");
    assert!(
        idx_after < compiled.static_prefix_end_index,
        "position=0 prompt must stay within static_prefix_end_index"
    );
    assert!(
        idx_depth >= compiled.static_prefix_end_index && idx_depth < compiled.history_end_index,
        "position=1 in-chat prompt must land inside history window"
    );
    assert!(compiled.history_end_index <= compiled.messages.len());

    // 2. Global variable convergence: writing via ChatStateService persists into core settings
    // `extension_settings.variables.global` and reads back identically.
    let mut global_update = Map::new();
    global_update.insert("shared_day".to_string(), json!(17));
    let committed = fixture
        .chat_state_service
        .commit_compiled_context_state(
            compiled.state_binding.clone(),
            &compiled.effective_state,
            Map::from_iter([
                ("legacy_seed".to_string(), json!("from_meta")),
                ("local_score".to_string(), json!(5)),
            ]),
            compiled.effective_state.scene_working_set.clone(),
            Some(global_update),
        )
        .await
        .expect("commit compiled state and global var")
        .expect("state committed");

    let global_vars = fixture
        .chat_state_service
        .get_global_variables()
        .await
        .expect("read global variables");
    assert_eq!(global_vars.get("shared_day"), Some(&json!(17)));

    let stored_settings = fixture
        .settings_repository
        .load_user_settings()
        .await
        .expect("load core settings");
    let shared_day: Option<Value> = stored_settings
        .settings
        .get(&["extension_settings", "variables", "global", "shared_day"])
        .expect("read shared_day from core settings");
    assert_eq!(shared_day, Some(json!(17)));

    // 3. Chat/Local convergence: editing `chat_metadata.variables` via ChatCommitService::finish
    // (external ST plugin mutation with stale projectedStateId watermark) must reconcile a new state version.
    let mut updated_chat = fixture
        .chat_repository
        .get_chat(char_name, chat_file)
        .await
        .expect("reload projected chat");
    assert_eq!(
        updated_chat.chat_metadata.variables.get("local_score"),
        Some(&json!(5))
    );
    updated_chat
        .chat_metadata
        .variables
        .insert("plugin_edited".to_string(), json!("yes"));

    let mut payload = String::new();
    let header_value = serde_json::json!({
        "user_name": updated_chat.user_name,
        "character_name": updated_chat.character_name,
        "create_date": updated_chat.create_date,
        "chat_metadata": updated_chat.chat_metadata,
    });
    payload.push_str(&serde_json::to_string(&header_value).expect("header"));
    payload.push('\n');
    for msg in &updated_chat.messages {
        payload.push_str(&serde_json::to_string(msg).expect("msg"));
        payload.push('\n');
    }
    let bytes = payload.into_bytes();
    let begin = fixture
        .chat_repository
        .begin(
            ChatCommitTarget::Character {
                character_id: char_name.to_string(),
                file_name: chat_file.to_string(),
            },
            ChatCommitOperation::Payload {
                force: false,
                cold_source: None,
            },
        )
        .await
        .expect("begin commit");
    fixture
        .chat_repository
        .append(&begin.session_id, 0, &bytes)
        .await
        .expect("append commit");
    fixture
        .chat_repository
        .finish(&begin.session_id, bytes.len() as u64)
        .await
        .expect("finish commit");

    let reloaded = fixture
        .chat_repository
        .get_chat(char_name, chat_file)
        .await
        .expect("reload chat after commit");
    let raw_msgs: Vec<Value> = reloaded
        .messages
        .iter()
        .map(|m| serde_json::to_value(m).expect("msg"))
        .collect();
    let header_meta = serde_json::to_value(&reloaded.chat_metadata).expect("meta");
    let reconciled = fixture
        .chat_state_service
        .resolve_effective_state(&workspace_id, &raw_msgs, None, Some(&header_meta))
        .await
        .expect("resolve reconciled state");
    assert_ne!(reconciled.state_id, committed.state_id);
    assert_eq!(
        reconciled.variables.get("plugin_edited"),
        Some(&json!("yes"))
    );
    assert_eq!(reconciled.variables.get("local_score"), Some(&json!(5)));
}
