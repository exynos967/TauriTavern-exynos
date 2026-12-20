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
use tt_adapter_provider_http::ProviderWirePayloadBuilder;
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
            preset_name: None,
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
        active_character_id: None,
        active_character_name: None,
        chat_file: Some(chat_file.to_string()),
        group_id: None,
        stable_chat_id: stable_chat_id.to_string(),
        message_index: 0,
        swipe_id: 0,
        content: "<% setvar('hp', 77); addvar('score', 5); addvar('world_day', 1, { scope: 'global' }); %>Done".to_string(),
        parent_state_id: None,
        run_id: None,
        user_name: Some("Traveler".to_string()),
        preset_name: None,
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
                global_variables_update: Some(
                    tt_domain::models::settings::revision::GlobalVariablesUpdate::ReplaceAll(
                        Map::from_iter([("world_day".into(), json!(999))]),
                    ),
                ),
                pending_aux_json: None,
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
    use tt_ports::repositories::settings_repository::SettingsRepository;
    let rev_before_swipe1 = fixture
        .settings_repository
        .load_user_settings()
        .await
        .expect("load settings rev before swipe 1")
        .revision;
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
    let swipe1_rev = swipe1
        .settings_revision_transition
        .as_ref()
        .expect("global variable mutation must return settings revision transition");
    assert_eq!(swipe1_rev.previous, rev_before_swipe1);
    assert_ne!(swipe1_rev.current, rev_before_swipe1);
    let rev_after_swipe1 = fixture
        .settings_repository
        .load_user_settings()
        .await
        .expect("load settings rev after swipe 1")
        .revision;
    assert_eq!(swipe1_rev.current, rev_after_swipe1);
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
    let committed_outcome = fixture
        .chat_state_service
        .commit_compiled_context_state(
            None,
            &tt_domain::models::chat_state::ChatStateVersion::empty_root(
                rollback_ws,
                chrono::Utc::now().timestamp_millis(),
            ),
            compiled_vars,
            tt_domain::models::chat_state::SceneWorkingSet::default(),
            Some(
                tt_domain::models::settings::revision::GlobalVariablesUpdate::ReplaceAll(
                    compiled_globals,
                ),
            ),
        )
        .await
        .expect("atomic compiled context state commit");
    let committed_rev = committed_outcome
        .settings_revision_transition
        .as_ref()
        .expect("compiled context global write must return settings revision transition");
    assert_eq!(committed_rev.previous, rev_after_swipe1);
    assert_ne!(committed_rev.current, rev_after_swipe1);
    assert_eq!(
        committed_rev.current,
        fixture
            .settings_repository
            .load_user_settings()
            .await
            .expect("load settings rev after compiled commit")
            .revision
    );
    let committed = committed_outcome
        .state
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
            active_character_name: None,
            group_member_names: Vec::new(),
            quiet_prompt: None,
            quiet_image: None,
            impersonate_prompt: None,
            continue_mode: false,
            character_id: None,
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
        Arc::new(ProviderWirePayloadBuilder),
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
        Arc::new(ProviderWirePayloadBuilder),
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
        Arc::new(tt_adapter_storage_core::SqliteScriptRepository::new(
            Arc::clone(&fixture.sqlite_library),
        )),
        fixture.settings_repository.clone(),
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
        ..Default::default()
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

    // 3. Global-only commit_compiled_context_state goes through unified transactional port,
    // and Patch preserves disjoint concurrent global keys without lost updates.
    fixture
        .chat_state_service
        .set_global_variables(Map::from_iter([("concurrent_b".to_string(), json!(1))]))
        .await
        .expect("seed concurrent_b");
    let base = tt_domain::models::chat_state::ChatStateVersion::empty_root(
        "ws_global_only_tx",
        chrono::Utc::now().timestamp_millis(),
    );
    let branch_res = fixture
        .chat_state_service
        .commit_compiled_context_state(
            None,
            &base,
            base.variables.clone(),
            base.scene_working_set.clone(),
            Some(
                tt_domain::models::settings::revision::GlobalVariablesUpdate::Patch(vec![
                    tt_domain::models::settings::revision::GlobalVariableOp::Set {
                        key: "era".to_string(),
                        value: json!("gold"),
                    },
                ]),
            ),
        )
        .await
        .expect("global-only atomic commit succeeds");
    assert!(
        branch_res.state.is_none(),
        "no branch row created for global-only"
    );
    assert!(
        branch_res.settings_revision_transition.is_some(),
        "global-only commit must report settings revision transition"
    );
    assert_eq!(
        branch_res
            .global_variables
            .as_ref()
            .and_then(|g| g.get("concurrent_b")),
        Some(&json!(1)),
        "Patch must merge against live SQLite globals without clobbering concurrent disjoint keys"
    );
    assert_eq!(
        branch_res
            .global_variables
            .as_ref()
            .and_then(|g| g.get("era")),
        Some(&json!("gold"))
    );
    let persisted_globals = fixture
        .chat_state_service
        .get_global_variables()
        .await
        .unwrap();
    assert_eq!(persisted_globals.get("era"), Some(&json!("gold")));
    assert_eq!(persisted_globals.get("concurrent_b"), Some(&json!(1)));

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
        async fn replace_book_entries(
            &self,
            _: &str,
            _: Vec<WorldEntry>,
            _: tt_ports::repositories::world_info_repository::WorldBookReplaceMode,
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
            Ok(Vec::new())
        }
        async fn list_avatar_filenames(&self) -> Result<Vec<String>, DomainError> {
            Ok(Vec::new())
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
            preset_json: Value::Null,
            quick_replies_json: Value::Null,
            ..Default::default()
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
                preset_json: Value::Null,
                quick_replies_json: Value::Null,
                ..Default::default()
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
            preset_name: None,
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
            preset_name: None,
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
            preset_name: None,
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
            active_character_id: None,
            active_character_name: None,
            chat_file: Some(seeded_file.to_string()),
            group_id: None,
            stable_chat_id: "stable-oob-msg".to_string(),
            message_index: 9,
            swipe_id: 0,
            content: "<% setvar('oob_leak', 1, { scope: 'global' }); %>hi".to_string(),
            parent_state_id: None,
            run_id: None,
            user_name: None,
            preset_name: None,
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
            active_character_id: None,
            active_character_name: None,
            chat_file: Some(seeded_file.to_string()),
            group_id: None,
            stable_chat_id: "stable-bad-parent".to_string(),
            message_index: 0,
            swipe_id: 0,
            content: "<% setvar('parent_leak', 1, { scope: 'global' }); %>hi".to_string(),
            parent_state_id: Some("nonexistent-parent-state-id".to_string()),
            run_id: None,
            user_name: None,
            preset_name: None,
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
            active_character_id: None,
            active_character_name: None,
            chat_file: Some(seeded_file.to_string()),
            group_id: None,
            stable_chat_id: "stable-corrupt-char".to_string(),
            message_index: 0,
            swipe_id: 0,
            content: "<% setvar('x', 1); %>hi".to_string(),
            parent_state_id: None,
            run_id: None,
            user_name: None,
            preset_name: None,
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

struct FaultInjectingWorldInfoRepo {
    inner: Arc<SqliteWorldInfoRepository>,
    fail_replace_edges: Arc<AtomicBool>,
    fail_list_edges: Arc<AtomicBool>,
}

#[async_trait]
impl tt_ports::repositories::world_info_repository::WorldInfoRepository
    for FaultInjectingWorldInfoRepo
{
    async fn read_world_info_json(&self, name: &str) -> Result<Option<Vec<u8>>, DomainError> {
        self.inner.read_world_info_json(name).await
    }
    async fn write_world_info_json(&self, name: &str, json: Vec<u8>) -> Result<(), DomainError> {
        self.inner.write_world_info_json(name, json).await
    }
    async fn begin_commit(&self) -> Result<tt_contracts::byte_commit::CommitBegin, DomainError> {
        self.inner.begin_commit().await
    }
    async fn append_commit(
        &self,
        session_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, DomainError> {
        self.inner.append_commit(session_id, offset, bytes).await
    }
    async fn finish_commit(&self, session_id: &str, expected_size: u64) -> Result<(), DomainError> {
        self.inner.finish_commit(session_id, expected_size).await
    }
    async fn abort_commit(&self, session_id: &str) -> Result<(), DomainError> {
        self.inner.abort_commit(session_id).await
    }
    async fn delete_world_info(&self, name: &str) -> Result<(), DomainError> {
        self.inner.delete_world_info(name).await
    }
    async fn import_world_info(
        &self,
        file_path: &Path,
        original_filename: &str,
        converted_data: Option<&str>,
    ) -> Result<String, DomainError> {
        self.inner
            .import_world_info(file_path, original_filename, converted_data)
            .await
    }
    async fn list_world_names(&self) -> Result<Vec<String>, DomainError> {
        self.inner.list_world_names().await
    }
    async fn list_world_info(
        &self,
    ) -> Result<Vec<tt_contracts::world_info::WorldInfoListItem>, DomainError> {
        self.inner.list_world_info().await
    }
    async fn get_world_book_meta(
        &self,
        name: &str,
    ) -> Result<Option<tt_domain::models::world_info::WorldBookMeta>, DomainError> {
        self.inner.get_world_book_meta(name).await
    }
    async fn list_world_books_meta(
        &self,
    ) -> Result<Vec<tt_domain::models::world_info::WorldBookMeta>, DomainError> {
        self.inner.list_world_books_meta().await
    }
    async fn list_entries(&self, book_name: &str) -> Result<Vec<WorldEntry>, DomainError> {
        self.inner.list_entries(book_name).await
    }
    async fn list_entries_for_books(
        &self,
        book_names: &[String],
    ) -> Result<Vec<WorldEntry>, DomainError> {
        self.inner.list_entries_for_books(book_names).await
    }
    async fn get_entry(
        &self,
        book_name: &str,
        uid: i64,
    ) -> Result<Option<WorldEntry>, DomainError> {
        self.inner.get_entry(book_name, uid).await
    }
    async fn upsert_entry(
        &self,
        book_name: &str,
        entry: WorldEntry,
    ) -> Result<WorldEntry, DomainError> {
        self.inner.upsert_entry(book_name, entry).await
    }
    async fn upsert_entries_batch(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
    ) -> Result<Vec<WorldEntry>, DomainError> {
        self.inner.upsert_entries_batch(book_name, entries).await
    }
    async fn replace_book_entries(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
        mode: tt_ports::repositories::world_info_repository::WorldBookReplaceMode,
    ) -> Result<Vec<WorldEntry>, DomainError> {
        self.inner
            .replace_book_entries(book_name, entries, mode)
            .await
    }
    async fn delete_entries(&self, book_name: &str, uids: &[i64]) -> Result<usize, DomainError> {
        self.inner.delete_entries(book_name, uids).await
    }
    async fn update_entry_l1(
        &self,
        book_name: &str,
        uid: i64,
        l1_card: String,
        l1_source: tt_domain::models::world_info::WorldEntryL1Source,
        l1_content_sha256: String,
    ) -> Result<WorldEntry, DomainError> {
        self.inner
            .update_entry_l1(book_name, uid, l1_card, l1_source, l1_content_sha256)
            .await
    }
    async fn search_entries_fts(
        &self,
        query: &str,
        book_names: Option<&[String]>,
        include_disabled: bool,
        limit: usize,
    ) -> Result<Vec<tt_ports::repositories::world_info_repository::WorldEntryFtsHit>, DomainError>
    {
        self.inner
            .search_entries_fts(query, book_names, include_disabled, limit)
            .await
    }
    async fn export_world_info_png(
        &self,
        name: &str,
        base_png: Option<&[u8]>,
    ) -> Result<Vec<u8>, DomainError> {
        self.inner.export_world_info_png(name, base_png).await
    }
    async fn replace_book_edges(
        &self,
        book_name: &str,
        edges: Vec<tt_ports::repositories::world_info_repository::WorldEdge>,
    ) -> Result<usize, DomainError> {
        if self.fail_replace_edges.load(Ordering::SeqCst) {
            return Err(DomainError::InternalError(
                "sqlite world_edges write unavailable".to_string(),
            ));
        }
        self.inner.replace_book_edges(book_name, edges).await
    }
    async fn list_book_edges(
        &self,
        book_name: &str,
    ) -> Result<Vec<tt_ports::repositories::world_info_repository::WorldEdge>, DomainError> {
        self.inner.list_book_edges(book_name).await
    }
    async fn list_edges_for_entries(
        &self,
        anchors: &[(String, i64)],
        allowed_books: &[String],
        max_hops: usize,
    ) -> Result<Vec<tt_ports::repositories::world_info_repository::WorldEdge>, DomainError> {
        if self.fail_list_edges.load(Ordering::SeqCst) {
            return Err(DomainError::InternalError(
                "sqlite world_edges io fault".to_string(),
            ));
        }
        self.inner
            .list_edges_for_entries(anchors, allowed_books, max_hops)
            .await
    }
    async fn delete_book_edges(&self, book_name: &str) -> Result<usize, DomainError> {
        self.inner.delete_book_edges(book_name).await
    }
    async fn rebuild_book_edges(&self, book_name: &str) -> Result<usize, DomainError> {
        if self.fail_replace_edges.load(Ordering::SeqCst) {
            return Err(DomainError::InternalError(
                "sqlite world_edges write unavailable".to_string(),
            ));
        }
        self.inner.rebuild_book_edges(book_name).await
    }
}

#[tokio::test]
async fn context_compiler_and_worldinfo_fail_fast_on_preset_tool_id_and_recall_errors() {
    use tt_application::services::world_info_engine_service::WorldInfoActivationRequest;
    use tt_contracts::world_info::WorldInfoSearchMode;
    use tt_domain::macro_engine::MacroEngine;
    use tt_domain::models::world_info::matcher::GreenLightScanContext;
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
        active_character_name: None,
        group_member_names: Vec::new(),
        quiet_prompt: None,
        quiet_image: None,
        impersonate_prompt: None,
        continue_mode: false,
        character_id: None,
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
        FailTraversal,
        EmptyEdges,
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
        let wi_repo = Arc::new(FaultInjectingWorldInfoRepo {
            inner: fixture.world_info_repository.clone(),
            fail_replace_edges: Arc::new(AtomicBool::new(false)),
            fail_list_edges: Arc::new(AtomicBool::new(matches!(
                graph_mode,
                GraphFaultMode::FailTraversal
            ))),
        });
        WorldInfoEngineService::new(
            wi_repo,
            Arc::new(FaultInjectingVectorRepo(vec_mode)),
            embed_svc,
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
    let list_fail_engine = make_engine(VectorFaultMode::FailListHashes, GraphFaultMode::EmptyEdges);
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
    let query_fail_engine = make_engine(VectorFaultMode::FailQuery, GraphFaultMode::EmptyEdges);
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

    // 3c. SQLite world_edges traversal failure fails fast; absent edges succeed cleanly with diagnostics.
    let graph_fail_engine = make_engine(VectorFaultMode::OkEmpty, GraphFaultMode::FailTraversal);
    let err = graph_fail_engine
        .activate_for_context(&make_wi_req(false, true), &macros)
        .await
        .expect_err("graph traversal error must fail fast in activate_for_context");
    assert!(
        err.to_string().contains(book) && err.to_string().contains("sqlite world_edges io fault"),
        "expected book locator + graph io error, got: {err}"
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
        .expect_err("graph traversal error must fail fast in search");
    assert!(
        err.to_string().contains(book) && err.to_string().contains("sqlite world_edges io fault")
    );

    let graph_empty_engine = make_engine(VectorFaultMode::OkEmpty, GraphFaultMode::EmptyEdges);
    let act_diag = graph_empty_engine
        .activate_for_context(&make_wi_req(true, true), &macros)
        .await
        .expect("empty vector index and empty world_edges succeed cleanly");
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
            .any(|d| d.contains("no world_edges found") && d.contains(book)),
        "expected empty world_edges diagnostic in activate_for_context: {:?}",
        act_diag.trace.diagnostics
    );
}

#[tokio::test]
async fn tool_result_wire_fidelity_downstream_provenance_and_worldinfo_graph_sync_diagnostics() {
    use std::sync::atomic::AtomicBool;
    use tt_contracts::world_info::WorldInfoSearchMode;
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
        active_character_name: None,
        group_member_names: Vec::new(),
        quiet_prompt: None,
        quiet_image: None,
        impersonate_prompt: None,
        continue_mode: false,
        character_id: None,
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
        Arc::new(ProviderWirePayloadBuilder),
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
    // 3. WorldInfo CRUD SQLite `world_edges` sync fail-fast + unified search diagnostics
    // -------------------------------------------------------------------------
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
    let wi_repo = Arc::new(FaultInjectingWorldInfoRepo {
        inner: fixture.world_info_repository.clone(),
        fail_replace_edges: Arc::clone(&fail_writes),
        fail_list_edges: Arc::new(AtomicBool::new(false)),
    });
    let engine =
        WorldInfoEngineService::new(wi_repo, Arc::new(EmptyVectorRepo), embed_svc, tok_svc);

    let graph_book = "GraphSyncBook";
    let mut e1 = WorldEntry::new_default(graph_book, 10, 0);
    e1.keys = vec!["citadel".to_string()];
    e1.comment = "Citadel Gates".to_string();
    e1.content = "The obsidian citadel gates.".to_string();

    // 3a. CRUD upsert commits entries + world_edges atomically in a single SQLite transaction,
    // while explicit `sync_book_graph` surfaces `rebuild_book_edges` failures visibly.
    engine
        .upsert_entry(graph_book, e1.clone())
        .await
        .expect("single-transaction SQLite upsert succeeds");
    assert!(
        fixture
            .world_info_repository
            .get_entry(graph_book, 10)
            .await
            .expect("read persisted entry")
            .is_some()
    );
    let sync_err = engine
        .sync_book_graph(graph_book)
        .await
        .expect_err("sync_book_graph must surface rebuild_book_edges failure");
    assert!(
        sync_err
            .to_string()
            .contains("sqlite world_edges write unavailable"),
        "expected visible SQLite world_edges sync failure, got: {sync_err}"
    );

    // 3b. With Graph disabled, search reports disabled modes cleanly.
    let disabled_search = engine
        .search(
            "citadel",
            Some(&[graph_book.to_string()]),
            Some(&[WorldInfoSearchMode::Keyword]),
            5,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect("keyword-only search succeeds");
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
            .any(|d| d == "graph: disabled"),
        "expected graph: disabled in diagnostics: {:?}",
        disabled_search.diagnostics
    );

    // 3c. Batch upsert and delete also maintain SQLite entries + world_edges in the same tx.
    let mut e2 = WorldEntry::new_default(graph_book, 11, 0);
    e2.keys = vec!["spire".to_string()];
    e2.content = "The tall spire overlooks the citadel.".to_string();
    engine
        .upsert_entries_batch(graph_book, vec![e2])
        .await
        .expect("single-tx batch upsert succeeds");
    assert!(
        !fixture
            .world_info_repository
            .list_book_edges(graph_book)
            .await
            .unwrap()
            .is_empty(),
        "batch upsert must atomically populate world_edges in the same SQLite transaction"
    );
    assert_eq!(
        engine
            .delete_entries(graph_book, &[11])
            .await
            .expect("single-tx delete_entries succeeds"),
        1
    );
    assert!(
        fixture
            .world_info_repository
            .list_book_edges(graph_book)
            .await
            .unwrap()
            .is_empty(),
        "delete_entries must atomically prune world_edges in the same SQLite transaction"
    );

    // 3d. Recover writes -> sync_book_graph succeeds and search() emits unified diagnostics.
    fail_writes.store(false, Ordering::SeqCst);
    engine
        .sync_book_graph(graph_book)
        .await
        .expect("sync_book_graph succeeds once writes recover");

    let full_search = engine
        .search(
            "citadel",
            Some(&[graph_book.to_string()]),
            None,
            5,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect("full search succeeds");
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
            .any(|d| d.contains("no world_edges found") && d.contains(graph_book)),
        "expected empty world_edges diagnostic in search(): {:?}",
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

    // 3e. Disabling sole entry and failing replace_book_edges surfaces error cleanly, then succeeds.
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
        .expect_err("all-disabled book sync must fail when replace_book_edges fails");
    assert!(
        empty_purge_err
            .to_string()
            .contains("sqlite world_edges write unavailable"),
        "expected graph delete failure, got: {empty_purge_err}"
    );
    fail_writes.store(false, Ordering::SeqCst);
    assert_eq!(
        engine
            .sync_book_graph(graph_book)
            .await
            .expect("empty/disabled purge succeeds once writes recover"),
        0
    );
}

#[tokio::test]
async fn worldinfo_sync_book_graph_purges_disabled_and_emptied_book_nodes_and_edges() {
    use tt_application::services::world_info_engine_service::WorldInfoActivationRequest;
    use tt_contracts::observability::WorldInfoRecallSource;
    use tt_contracts::world_info::WorldInfoSearchMode;
    use tt_domain::macro_engine::MacroEngine;
    use tt_domain::models::world_info::matcher::GreenLightScanContext;
    use tt_ports::repositories::vector_repository::LocalEmbeddingModel;
    use tt_ports::repositories::world_info_repository::{WorldEdge, WorldInfoRepository};

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let purge_book = "Purge'Book 中文";
    let survivor_book = "SurvivorBook";

    // Seed an independent control book with two linked entries that must never be affected.
    let mut s1 = WorldEntry::new_default(survivor_book, 1, 0);
    s1.keys = vec!["harbor".to_string()];
    s1.comment = "Harbor Keep".to_string();
    s1.content = "Safe harbor tower guiding ships to the lighthouse.".to_string();
    let mut s2 = WorldEntry::new_default(survivor_book, 2, 0);
    s2.keys = vec!["lighthouse".to_string()];
    s2.comment = "Lighthouse".to_string();
    s2.content = "Ancient beacon overlooking the harbor.".to_string();
    fixture
        .world_info_engine
        .upsert_entries_batch(survivor_book, vec![s1, s2])
        .await
        .expect("upsert survivor book");

    let initial_survivor_edges = fixture
        .world_info_repository
        .list_book_edges(survivor_book)
        .await
        .expect("list survivor edges");
    assert!(
        !initial_survivor_edges.is_empty(),
        "expected survivor book internal mention edges"
    );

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

    let initial_purge_edges = fixture
        .world_info_repository
        .list_book_edges(purge_book)
        .await
        .expect("list purge book edges");
    assert!(
        initial_purge_edges.len() >= 2,
        "expected deterministic SQLite world_edges, got: {initial_purge_edges:?}"
    );

    // Confirm Graph recall traverses 1 -> 2 ("moonwell") via SQLite `world_edges`.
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

    // 1. Disabling 1 of 3 entries purges only edges involving entry 3.
    let mut e3_disabled = e3.clone();
    e3_disabled.disabled = true;
    fixture
        .world_info_engine
        .upsert_entry(purge_book, e3_disabled)
        .await
        .expect("disable entry 3 and reconcile SQLite world_edges");
    let edges_after_disable_e3 = fixture
        .world_info_repository
        .list_book_edges(purge_book)
        .await
        .expect("list purge edges after disabling e3");
    assert!(
        edges_after_disable_e3
            .iter()
            .all(|edge| edge.source_uid != 3 && edge.target_uid != 3),
        "disabled entry 3 must have zero remaining edges: {edges_after_disable_e3:?}"
    );
    assert!(
        edges_after_disable_e3
            .iter()
            .any(|edge| edge.source_uid == 1 && edge.target_uid == 2),
        "active edge 1 -> 2 must remain intact: {edges_after_disable_e3:?}"
    );

    // 2. Disabling ALL remaining entries and syncing purges every edge of `purge_book`.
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
            .expect("sync all-disabled book purges SQLite edges"),
        0
    );
    assert!(
        fixture
            .world_info_repository
            .list_book_edges(purge_book)
            .await
            .unwrap()
            .is_empty(),
        "all-disabled book must leave zero edges in SQLite world_edges"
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

    // 3. Cross-book incoming edges are atomically pruned when target entries are deleted,
    // while `SurvivorBook`'s internal edges and Graph recall stay 100% intact.
    fixture
        .world_info_engine
        .upsert_entries_batch(purge_book, vec![e1, e2, e3])
        .await
        .expect("re-enable entries 1, 2, 3");

    let mut survivor_with_cross = fixture
        .world_info_repository
        .list_book_edges(survivor_book)
        .await
        .unwrap();
    survivor_with_cross.push(WorldEdge {
        source_book: survivor_book.to_string(),
        source_uid: 1,
        target_book: purge_book.to_string(),
        target_uid: 2,
        edge_kind: "cross_book_ref".to_string(),
        weight: 1.0,
    });
    fixture
        .world_info_repository
        .replace_book_edges(survivor_book, survivor_with_cross)
        .await
        .expect("seed cross-book edge survivor#1 -> purge#2");

    fixture
        .world_info_repository
        .delete_entries(purge_book, &[1, 2, 3])
        .await
        .expect("empty purge_book in SQLite");
    assert_eq!(
        fixture
            .world_info_engine
            .sync_book_graph(purge_book)
            .await
            .expect("sync emptied book"),
        0
    );
    assert!(
        fixture
            .world_info_repository
            .list_book_edges(purge_book)
            .await
            .unwrap()
            .is_empty()
    );
    let surviving_edges = fixture
        .world_info_repository
        .list_book_edges(survivor_book)
        .await
        .unwrap();
    assert!(
        surviving_edges
            .iter()
            .all(|edge| edge.target_book != purge_book),
        "cross-book incoming edges targeting deleted entries must be pruned: {surviving_edges:?}"
    );
    assert!(
        surviving_edges
            .iter()
            .any(|edge| edge.source_book == survivor_book && edge.target_book == survivor_book),
        "survivor book internal edges must remain intact: {surviving_edges:?}"
    );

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
        .expect("survivor graph recall succeeds cleanly after purge");
    assert!(
        survivor_search.hits.iter().all(|h| h.book == survivor_book),
        "no purged book hits may appear: {:?}",
        survivor_search.hits
    );
    assert!(
        survivor_search.hits.iter().any(|h| h.book == survivor_book
            && h.uid == 2
            && h.sources.contains(&WorldInfoRecallSource::Graph)),
        "survivor internal Graph edge (harbor -> lighthouse) must remain intact: {:?}",
        survivor_search.hits
    );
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
        Arc::new(ProviderWirePayloadBuilder),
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
        Arc::new(tt_adapter_storage_core::SqliteScriptRepository::new(
            Arc::clone(&fixture.sqlite_library),
        )),
        fixture.settings_repository.clone(),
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
        ..Default::default()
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
            active_character_name: None,
            group_member_names: Vec::new(),
            quiet_prompt: None,
            quiet_image: None,
            impersonate_prompt: None,
            continue_mode: false,
            character_id: None,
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
        ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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
                ..Default::default()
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
                ..Default::default()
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
            active_character_id: None,
            active_character_name: None,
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
            preset_name: None,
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
            active_character_name: None,
            group_member_names: Vec::new(),
            quiet_prompt: None,
            quiet_image: None,
            impersonate_prompt: None,
            continue_mode: false,
            character_id: None,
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
    // `extension_settings.variables.global` and reads back identically, while reporting the exact
    // settings revision transition so subsequent user settings saves do not 409-conflict.
    let initial_settings = fixture
        .settings_repository
        .load_user_settings()
        .await
        .expect("load initial settings revision");
    let committed_outcome = fixture
        .chat_state_service
        .commit_compiled_context_state(
            compiled.state_binding.clone(),
            &compiled.effective_state,
            Map::from_iter([
                ("legacy_seed".to_string(), json!("from_meta")),
                ("local_score".to_string(), json!(5)),
            ]),
            compiled.effective_state.scene_working_set.clone(),
            Some(
                tt_domain::models::settings::revision::GlobalVariablesUpdate::Patch(vec![
                    tt_domain::models::settings::revision::GlobalVariableOp::Set {
                        key: "shared_day".to_string(),
                        value: json!(17),
                    },
                ]),
            ),
        )
        .await
        .expect("commit compiled state and global var");
    let committed = committed_outcome.state.expect("state committed");
    let rev_transition = committed_outcome
        .settings_revision_transition
        .expect("global var write must emit settings revision transition");
    assert_eq!(rev_transition.previous, initial_settings.revision);
    assert_ne!(rev_transition.current, initial_settings.revision);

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
    assert_eq!(stored_settings.revision, rev_transition.current);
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

#[tokio::test]
async fn atomic_persisted_prune_rejects_mismatched_chat_and_timed_world_info_reconciles() {
    use tt_ports::repositories::chat_commit_repository::{
        ChatCommitOperation, ChatCommitRepository, ChatCommitTarget,
    };
    use tt_ports::repositories::chat_state_repository::ChatStateBinding;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let char_name = "PruneAndTimedChar";
    let chat_file = "prune-timed-chat.jsonl";
    let stable_id = "prune-timed-stable-id";

    save_test_character(
        &fixture.character_repository,
        char_name,
        "PruneTimedBook",
        json!({}),
    )
    .await;

    let mut chat = Chat::new("User", char_name);
    chat.file_name = Some(chat_file.to_string());
    chat.chat_metadata.integrity = Some(stable_id.to_string());
    chat.messages.push(
        serde_json::from_value::<ChatMessage>(json!({
            "name": "User",
            "is_user": true,
            "mes": "Turn 1"
        }))
        .expect("turn 1"),
    );
    chat.messages.push(
        serde_json::from_value::<ChatMessage>(json!({
            "name": char_name,
            "is_user": false,
            "mes": "Turn 2"
        }))
        .expect("turn 2"),
    );
    fixture
        .chat_repository
        .save(&chat)
        .await
        .expect("save chat");

    let chat_ref = AgentChatRef::Character {
        character_id: char_name.to_string(),
        file_name: chat_file.to_string(),
    };
    let workspace_key = tt_application::services::agent_identity::workspace_id_for_stable_chat_id(
        &chat_ref, stable_id,
    )
    .expect("workspace");

    // Commit one orphan state and one active state bound to message 1.
    let orphan = fixture
        .chat_state_service
        .commit_next_state(
            &workspace_key,
            None,
            None,
            serde_json::from_value(json!({"branch": "orphan"})).unwrap(),
            Default::default(),
            None,
        )
        .await
        .expect("commit orphan state");

    let mut active_vars = Map::new();
    active_vars.insert("branch".into(), json!("active"));
    let active = fixture
        .chat_state_service
        .commit_compiled_context_state(
            Some(ChatStateBinding {
                chat_ref: chat_ref.clone(),
                message_index: 1,
                swipe_id: 0,
                message_variables: None,
                allow_append_next_swipe: false,
                bind_chat_state_pointer: true,
            }),
            &tt_domain::models::chat_state::ChatStateVersion::empty_root(&workspace_key, 0),
            active_vars,
            Default::default(),
            None,
        )
        .await
        .expect("commit active state")
        .state
        .expect("active state created");

    // 1. Cross-chat safety: mismatched stable_chat_id must prune nothing.
    let wrong_pruned = fixture
        .chat_state_service
        .prune_persisted_chat_states(&chat_ref, "other-chat-stable-id")
        .await
        .expect("mismatched stable_chat_id should no-op");
    assert!(wrong_pruned.is_empty());
    assert!(
        fixture
            .chat_state_service
            .get_state(&workspace_key, &orphan.state_id)
            .await
            .expect("get orphan")
            .is_some()
    );

    // 2. Authoritative SQLite prune removes orphan while preserving active state.
    let pruned = fixture
        .chat_state_service
        .prune_persisted_chat_states(&chat_ref, stable_id)
        .await
        .expect("prune persisted chat states");
    assert_eq!(pruned, vec![orphan.state_id.clone()]);
    assert!(
        fixture
            .chat_state_service
            .get_state(&workspace_key, &active.state_id)
            .await
            .expect("get active")
            .is_some()
    );

    // 3. Editing ST camelCase `timedWorldInfo` when a branch state already exists must reconcile
    // into `scene_working_set.timed_world_info`, and re-saving unchanged metadata stays idempotent.
    let mut loaded = fixture
        .chat_repository
        .get_chat(char_name, chat_file)
        .await
        .expect("reload chat");
    let mut meta_val = serde_json::to_value(&loaded.chat_metadata).expect("meta json");
    meta_val["timedWorldInfo"] = json!({
        "sticky": {
            "Lore#Book.7": { "hash": 1, "start": 1, "end": 5, "protected": false }
        },
        "cooldown": {}
    });
    loaded.chat_metadata = serde_json::from_value(meta_val).expect("roundtrip meta");
    let commit_chat_payload = |c: &Chat| {
        let mut payload = String::new();
        let header_value = json!({
            "user_name": c.user_name,
            "character_name": c.character_name,
            "create_date": c.create_date,
            "chat_metadata": c.chat_metadata,
        });
        payload.push_str(&serde_json::to_string(&header_value).unwrap());
        payload.push('\n');
        for msg in &c.messages {
            payload.push_str(&serde_json::to_string(msg).unwrap());
            payload.push('\n');
        }
        payload.into_bytes()
    };

    let bytes = commit_chat_payload(&loaded);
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
        .expect("begin timed commit");
    fixture
        .chat_repository
        .append(&begin.session_id, 0, &bytes)
        .await
        .expect("append timed commit");
    fixture
        .chat_repository
        .finish(&begin.session_id, bytes.len() as u64)
        .await
        .expect("finish timed commit");

    let after_timed = fixture
        .chat_repository
        .get_chat(char_name, chat_file)
        .await
        .expect("reload after timed commit");
    let raw_msgs: Vec<Value> = after_timed
        .messages
        .iter()
        .map(|m| serde_json::to_value(m).unwrap())
        .collect();
    let after_meta = serde_json::to_value(&after_timed.chat_metadata).unwrap();
    let timed_state = fixture
        .chat_state_service
        .resolve_effective_state(&workspace_key, &raw_msgs, None, Some(&after_meta))
        .await
        .expect("resolve timed state");
    assert_ne!(timed_state.state_id, active.state_id);
    // `message_count == 2`, `start == 1`, `end == 5` => remaining turns = 5 - 2 = 3.
    assert_eq!(
        timed_state
            .scene_working_set
            .timed_world_info
            .sticky
            .get("Lore#Book#7"),
        Some(&3)
    );
    assert!(after_timed.chat_metadata.timed_world_info.sticky.is_empty());
    assert!(
        after_timed
            .chat_metadata
            .timed_world_info
            .cooldown
            .is_empty()
    );

    // Re-committing unchanged metadata must not create a duplicate state version.
    let bytes2 = commit_chat_payload(&after_timed);
    let begin2 = fixture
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
        .expect("begin idempotent commit");
    fixture
        .chat_repository
        .append(&begin2.session_id, 0, &bytes2)
        .await
        .expect("append idempotent commit");
    fixture
        .chat_repository
        .finish(&begin2.session_id, bytes2.len() as u64)
        .await
        .expect("finish idempotent commit");

    let after_second = fixture
        .chat_repository
        .get_chat(char_name, chat_file)
        .await
        .expect("reload after second commit");
    let raw_msgs2: Vec<Value> = after_second
        .messages
        .iter()
        .map(|m| serde_json::to_value(m).unwrap())
        .collect();
    let after_meta2 = serde_json::to_value(&after_second.chat_metadata).unwrap();
    let idempotent_state = fixture
        .chat_state_service
        .resolve_effective_state(&workspace_key, &raw_msgs2, None, Some(&after_meta2))
        .await
        .expect("resolve idempotent state");
    assert_eq!(idempotent_state.state_id, timed_state.state_id);

    // 4. Shared-integrity cross-character isolation + ancestor preservation (P0-A & P0-B):
    // Character B shares `stable_id` with Character A; pruning from Character A must preserve
    // states referenced by Character B AND ancestors of any retained state.
    let char_b = "SharedIntegrityCharB";
    let chat_b_file = "shared-b-chat.jsonl";
    save_test_character(
        &fixture.character_repository,
        char_b,
        "SharedBookB",
        json!({}),
    )
    .await;
    let mut chat_b = Chat::new("User", char_b);
    chat_b.file_name = Some(chat_b_file.to_string());
    chat_b.chat_metadata.integrity = Some(stable_id.to_string());
    chat_b.messages.push(
        serde_json::from_value::<ChatMessage>(json!({
            "name": char_b,
            "is_user": false,
            "mes": "Branch B message"
        }))
        .expect("b msg"),
    );
    fixture
        .chat_repository
        .save(&chat_b)
        .await
        .expect("save chat B");

    let chat_b_ref = AgentChatRef::Character {
        character_id: char_b.to_string(),
        file_name: chat_b_file.to_string(),
    };
    let ancestor_b = fixture
        .chat_state_service
        .commit_next_state(
            &workspace_key,
            None,
            None,
            serde_json::from_value(json!({"owner": "B-ancestor"})).unwrap(),
            Default::default(),
            None,
        )
        .await
        .expect("commit B ancestor");
    let leaf_b = fixture
        .chat_state_service
        .commit_compiled_context_state(
            Some(ChatStateBinding {
                chat_ref: chat_b_ref,
                message_index: 0,
                swipe_id: 0,
                message_variables: None,
                allow_append_next_swipe: false,
                bind_chat_state_pointer: true,
            }),
            &ancestor_b,
            serde_json::from_value(json!({"owner": "B-leaf"})).unwrap(),
            Default::default(),
            None,
        )
        .await
        .expect("commit B leaf")
        .state
        .expect("leaf B created");

    let extra_orphan = fixture
        .chat_state_service
        .commit_next_state(
            &workspace_key,
            None,
            None,
            serde_json::from_value(json!({"owner": "orphan-2"})).unwrap(),
            Default::default(),
            None,
        )
        .await
        .expect("commit extra orphan");

    let pruned_shared = fixture
        .chat_state_service
        .prune_persisted_chat_states(&chat_ref, stable_id)
        .await
        .expect("prune from chat A with shared-integrity chat B");
    assert_eq!(pruned_shared, vec![extra_orphan.state_id]);
    assert!(
        fixture
            .chat_state_service
            .get_state(&workspace_key, &ancestor_b.state_id)
            .await
            .expect("get B ancestor")
            .is_some(),
        "ancestor of shared-integrity chat B leaf must be preserved"
    );
    assert!(
        fixture
            .chat_state_service
            .get_state(&workspace_key, &leaf_b.state_id)
            .await
            .expect("get B leaf")
            .is_some(),
        "leaf of shared-integrity chat B must be preserved"
    );

    // 5. Shared-workspace output side-effect idempotency isolation (P1-7) &
    // projected-header root truncation isolation (P1-4):
    // Two characters sharing `stable_id` running identical output side-effect text at the same
    // message/swipe index must produce distinct idempotency keys and independent commits.
    let side_a = fixture
        .prompt_template_service
        .apply_output_side_effects(OutputSideEffectRequestDto {
            character_name: Some(char_name.to_string()),
            active_character_id: None,
            active_character_name: None,
            chat_file: Some(chat_file.to_string()),
            group_id: None,
            stable_chat_id: stable_id.to_string(),
            message_index: 0,
            swipe_id: 0,
            content: "<% setvar('side_marker', 'applied') %>hello".to_string(),
            parent_state_id: Some(String::new()),
            run_id: None,
            user_name: Some("User".to_string()),
            preset_name: None,
            active_world_books: vec![],
            base_message_vars: None,
        })
        .await
        .expect("apply output side effect on char A");
    assert!(side_a.applied);

    let side_b = fixture
        .prompt_template_service
        .apply_output_side_effects(OutputSideEffectRequestDto {
            character_name: Some(char_b.to_string()),
            active_character_id: None,
            active_character_name: None,
            chat_file: Some(chat_b_file.to_string()),
            group_id: None,
            stable_chat_id: stable_id.to_string(),
            message_index: 0,
            swipe_id: 0,
            content: "<% setvar('side_marker', 'applied') %>hello".to_string(),
            parent_state_id: Some(String::new()),
            run_id: None,
            user_name: Some("User".to_string()),
            preset_name: None,
            active_world_books: vec![],
            base_message_vars: None,
        })
        .await
        .expect("apply output side effect on char B");
    assert!(
        side_b.applied,
        "shared-integrity character B must not collide with character A idempotency key"
    );
    assert_ne!(side_a.idempotency_key, side_b.idempotency_key);

    // A truncated uncommitted prefix must NOT inherit a committed sibling's projected metadata.
    let truncated_root = fixture
        .chat_state_service
        .resolve_effective_state(&workspace_key, &[], None, Some(&after_meta2))
        .await
        .expect("resolve truncated root");
    assert!(truncated_root.state_id.is_empty());
    assert!(truncated_root.variables.is_empty());
    assert!(
        truncated_root
            .scene_working_set
            .timed_world_info
            .sticky
            .is_empty()
    );

    // 6. Active vs terminal (`partial_success`) Agent run protection (P0-C & P1-9):
    // Terminal `partial_success` runs MUST allow pruning, while non-terminal runs MUST refuse.
    fixture
        .sqlite_library
        .tx_async({
            let ws = workspace_key.clone();
            move |tx| {
                tx.execute(
                    "INSERT INTO agent_runs (run_id, scope_kind, scope_id, status, created_at_ms, updated_at_ms, raw_json)
                     VALUES (?1, 'chat', ?2, 'partial_success', 1, 1, '{}')",
                    tt_adapter_storage_core::sqlite::rusqlite::params!["terminal-partial-1", ws],
                )
                .map_err(|e| tt_domain::errors::DomainError::InternalError(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .expect("insert partial_success agent run");

    let prune_with_partial = fixture
        .chat_state_service
        .prune_persisted_chat_states(&chat_ref, stable_id)
        .await
        .expect("terminal partial_success run must not wedge GC");
    assert!(
        prune_with_partial.contains(&leaf_b.state_id),
        "expected superseded leaf_b to be pruned when only partial_success run exists, got: {prune_with_partial:?}"
    );
    assert!(
        fixture
            .chat_state_service
            .get_state(&workspace_key, side_a.state_id.as_deref().unwrap())
            .await
            .expect("get side_a")
            .is_some()
            && fixture
                .chat_state_service
                .get_state(&workspace_key, side_b.state_id.as_deref().unwrap())
                .await
                .expect("get side_b")
                .is_some(),
        "active side_a and side_b states must remain reachable after GC"
    );

    fixture
        .sqlite_library
        .tx_async({
            let ws = workspace_key.clone();
            move |tx| {
                tx.execute(
                    "INSERT INTO agent_runs (run_id, scope_kind, scope_id, status, created_at_ms, updated_at_ms, raw_json)
                     VALUES (?1, 'chat', ?2, 'calling_model', 2, 2, '{}')",
                    tt_adapter_storage_core::sqlite::rusqlite::params!["active-run-1", ws],
                )
                .map_err(|e| tt_domain::errors::DomainError::InternalError(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .expect("insert active agent run");

    let active_err = fixture
        .chat_state_service
        .prune_persisted_chat_states(&chat_ref, stable_id)
        .await
        .expect_err("pruning during active agent run must fail fast");
    assert!(
        active_err.to_string().contains("agent.workspace_in_use"),
        "expected agent.workspace_in_use error, got: {active_err}"
    );
}

#[tokio::test]
async fn async_ejs_three_mode_worldinfo_injects_generate_shortcuts_and_group_speaker() {
    use tt_ports::repositories::chat_commit_repository::{
        ChatCommitOperation, ChatCommitRepository, ChatCommitTarget,
    };
    use tt_ports::repositories::world_info_repository::WorldInfoRepository;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    let speaker_name = "Elysia";
    let book_name = "Phase1InjectBook";
    fixture
        .world_info_repository
        .upsert_entry(book_name, {
            let mut e = WorldEntry::new_default(book_name, 1, 0);
            e.disabled = true;
            e.display_order = 10;
            e.comment = "[GENERATE:BEFORE] Prelude".to_string();
            e.content = "PRELUDE_<%= await Promise.resolve('ASYNC') %>".to_string();
            e
        })
        .await
        .expect("upsert generate before");
    fixture
        .world_info_repository
        .upsert_entry(book_name, {
            let mut e = WorldEntry::new_default(book_name, 2, 0);
            e.disabled = true;
            e.display_order = 20;
            e.comment = "SubRule".to_string();
            e.content = "NestedRule(<%= getpreset('name') %>)".to_string();
            e
        })
        .await
        .expect("upsert subrule");
    fixture
        .world_info_repository
        .upsert_entry(book_name, {
            let mut e = WorldEntry::new_default(book_name, 3, 0);
            e.disabled = true;
            e.display_order = 30;
            e.comment = "@INJECT(target=user, index=-1, at=before, role=system)".to_string();
            e.content = "<% define('fmt', function(tag) { return tag + ':' + this.getwi('SubRule'); }); %><%= fmt('TARGET_BEFORE_USER') %>".to_string();
            e
        })
        .await
        .expect("upsert target inject");
    fixture
        .world_info_repository
        .upsert_entry(book_name, {
            let mut e = WorldEntry::new_default(book_name, 4, 0);
            e.disabled = true;
            e.display_order = 40;
            e.comment = r#"@INJECT regex="/crimson.*gate/i" at=after role=system"#.to_string();
            e.content = "REGEX_AFTER_GATE".to_string();
            e
        })
        .await
        .expect("upsert regex inject");
    fixture
        .world_info_repository
        .upsert_entry(book_name, {
            let mut e = WorldEntry::new_default(book_name, 5, 0);
            e.disabled = true;
            e.display_order = 50;
            e.comment = "[GENERATE:AFTER] Postscript".to_string();
            e.content = "POSTSCRIPT_TAIL".to_string();
            e
        })
        .await
        .expect("upsert generate after");

    save_test_character(
        &fixture.character_repository,
        speaker_name,
        book_name,
        json!({}),
    )
    .await;
    let group_id = "group-phase1-inject";
    let group_jsonl = [
        json!({ "chat_metadata": { "integrity": group_id } }),
        json!({ "name": "Traveler", "is_user": true, "mes": "We approach the Crimson Gate." }),
        json!({ "name": speaker_name, "is_user": false, "mes": "Stay sharp." }),
        json!({ "name": "Traveler", "is_user": true, "mes": "Open it now!" }),
    ]
    .iter()
    .map(|v| serde_json::to_string(v).expect("jsonl line"))
    .collect::<Vec<_>>()
    .join("\n")
        + "\n";
    let group_bytes = group_jsonl.into_bytes();
    let begin = fixture
        .chat_repository
        .begin(
            ChatCommitTarget::Group {
                chat_id: group_id.to_string(),
            },
            ChatCommitOperation::Payload {
                force: false,
                cold_source: None,
            },
        )
        .await
        .expect("begin group chat commit");
    fixture
        .chat_repository
        .append(&begin.session_id, 0, &group_bytes)
        .await
        .expect("append group chat commit");
    fixture
        .chat_repository
        .finish(&begin.session_id, group_bytes.len() as u64)
        .await
        .expect("finish group chat commit");

    let compiled = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextRequest {
            chat_ref: AgentChatRef::Group {
                chat_id: group_id.to_string(),
            },
            stable_chat_id: group_id.to_string(),
            generation_type: "normal".to_string(),
            preset_name: None,
            inline_preset: Some(json!({
                "name": "Phase1Preset",
                "prompts": [{ "identifier": "main", "role": "system", "content": "Group={{group}} Speaker={{char}}" }],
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
            world_info_hard_token_cap: Some(1024),
            evaluate_ejs: true,
            extension_prompts: Vec::new(),
            include_world_info: true,
            active_character_name: Some(speaker_name.to_string()),
            group_member_names: vec![speaker_name.to_string(), "Vesper".to_string()],
            quiet_prompt: None,
            quiet_image: None,
            impersonate_prompt: None,
            continue_mode: false,
            character_id: None,
        })
        .await
        .expect("compile group context with 3-mode @INJECT");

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
                .join("")
        })
        .collect();

    assert_eq!(texts.first().map(String::as_str), Some("PRELUDE_ASYNC"));
    assert_eq!(texts.last().map(String::as_str), Some("POSTSCRIPT_TAIL"));
    assert!(
        texts
            .iter()
            .any(|t| t.contains("Group=Elysia, Vesper Speaker=Elysia")),
        "group speaker and member names must resolve: {texts:?}"
    );
    let gate_idx = texts
        .iter()
        .position(|t| t.contains("Crimson Gate"))
        .expect("gate msg");
    assert_eq!(texts[gate_idx + 1], "REGEX_AFTER_GATE");
    let last_user_idx = texts
        .iter()
        .position(|t| t.contains("Open it now!"))
        .expect("last user msg");
    assert_eq!(
        texts[last_user_idx - 1],
        "TARGET_BEFORE_USER:NestedRule(Phase1Preset)"
    );
}

#[tokio::test]
async fn six_scope_variables_insert_only_and_mvu_macro_expansion_compile_end_to_end() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let recording_repo = Arc::new(RecordingChatCompletionRepo::new());
    let th = build_test_tavern_helper(&fixture, recording_repo);

    let char_name = "MvuHeroine";
    let preset_name = "MvuPreset";
    let chat_file = "mvu-chat.jsonl";
    let stable_chat_id = "stable-mvu-1";

    // Seed character with tuple-shaped `tavern_helper` scripts + initial variables
    let card_json = json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "name": char_name,
        "description": "Heroine",
        "personality": "",
        "scenario": "",
        "first_mes": "Hello",
        "mes_example": "",
        "data": {
            "name": char_name,
            "description": "Heroine",
            "personality": "",
            "scenario": "",
            "first_mes": "Hello",
            "mes_example": "",
            "extensions": {
                "tavern_helper": [
                    ["scripts", [{"id": "bg-mvu", "name": "MVU Engine"}]],
                    ["variables", {"rank": "S", "$meta": {"keep": true}}]
                ]
            }
        }
    });
    fixture
        .character_repository
        .create_with_avatar(char_name, &card_json.to_string(), None, None)
        .await
        .expect("create character");

    // Seed preset using historical `variales` typo and MVU prompt macros
    let preset_json = json!({
        "name": preset_name,
        "openai_max_context": 4096,
        "openai_max_tokens": 256,
        "prompts": [
            {
                "identifier": "main",
                "name": "Main",
                "role": "system",
                "content": "G={{get_global_variable::world.era}}|P={{get_preset_variable::tier}}|C={{get_character_variable::rank}}|Ch={{get_chat_variable::bag.0.item}}|M={{get_message_variable::stat_data.体力}}|YAML:\n{{format_message_variable::stat_data}}\nQUOTED:\n{{format_message_variable_quoted::stat_data}}",
                "system_prompt": true,
                "enabled": true
            }
        ],
        "prompt_order": [{
            "character_id": 100001,
            "order": [
                { "identifier": "main", "enabled": true },
                { "identifier": "chatHistory", "enabled": true }
            ]
        }],
        "extensions": {
            "tavern_helper": {
                "scripts": [{"id": "preset-script"}],
                "variales": { "tier": "legacy-tier" }
            }
        }
    });
    let preset_doc = tt_domain::json_document::JsonDocument::parse(
        serde_json::to_vec(&preset_json).unwrap().as_slice(),
    )
    .unwrap();
    fixture
        .preset_repository
        .save_preset(
            preset_name,
            &tt_domain::models::preset::PresetType::OpenAI,
            preset_doc,
        )
        .await
        .expect("save preset");

    let chat_ref = AgentChatRef::Character {
        character_id: char_name.to_string(),
        file_name: chat_file.to_string(),
    };
    let mut chat = Chat::new("Player", char_name);
    chat.file_name = Some(chat_file.to_string());
    chat.chat_metadata.integrity = Some(stable_chat_id.to_string());
    chat.messages.push(
        serde_json::from_value::<ChatMessage>(json!({
            "name": char_name,
            "is_user": false,
            "mes": "Floor 0 greeting",
            "swipes": ["Floor 0 greeting"],
            "swipe_id": 0,
            "swipe_info": [{ "extra": { "tauritavern": { "messageVars": { "floor": "zero" } } } }],
            "extra": { "tauritavern": { "messageVars": { "floor": "zero" } } }
        }))
        .expect("floor 0"),
    );
    chat.messages.push(
        serde_json::from_value::<ChatMessage>(json!({
            "name": "Player",
            "is_user": true,
            "mes": "Check status",
            "swipes": ["Check status"],
            "swipe_id": 0,
            "swipe_info": [{}],
            "extra": {}
        }))
        .expect("floor 1"),
    );
    fixture
        .chat_repository
        .save(&chat)
        .await
        .expect("save mvu chat");

    let ctx = TavernChatContextDto {
        chat_ref: Some(chat_ref.clone()),
        stable_chat_id: Some(stable_chat_id.to_string()),
        character_id: Some(char_name.to_string()),
        character_name: Some(char_name.to_string()),
        user_name: Some("Player".to_string()),
        preset_name: Some(preset_name.to_string()),
        message_id: None,
        swipe_id: None,
        script_scope_kind: Some(tt_domain::models::script::ScriptScopeKind::Global),
        script_owner_id: Some(String::new()),
        script_id: Some("bg-mvu".to_string()),
        extension_id: Some("third-party/hud".to_string()),
    };

    // 1. Global scope + insertVariables (must not overwrite existing keys)
    th.replace_variables(
        &ctx,
        serde_json::from_value(json!({ "world": { "era": "Edo" } })).unwrap(),
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Global,
            ..Default::default()
        },
    )
    .await
    .expect("replace global");
    let inserted = th
        .insert_variables(
            &ctx,
            serde_json::from_value(
                json!({ "world": { "era": "OVERWRITE_BLOCKED", "moon": "full" } }),
            )
            .unwrap(),
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Global,
                ..Default::default()
            },
        )
        .await
        .expect("insert global");
    assert_eq!(
        inserted.variables.get("world").unwrap()["era"],
        json!("Edo")
    );
    assert_eq!(
        inserted.variables.get("world").unwrap()["moon"],
        json!("full")
    );

    // 2. Preset scope reads legacy `variales`, updates cleanly, and preserves `scripts`
    let preset_before = th
        .get_variables(
            &ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Preset,
                ..Default::default()
            },
        )
        .await
        .expect("get preset vars");
    assert_eq!(
        preset_before.variables.get("tier"),
        Some(&json!("legacy-tier"))
    );
    th.insert_or_assign_variables(
        &ctx,
        serde_json::from_value(json!({ "tier": "Mythic" })).unwrap(),
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Preset,
            ..Default::default()
        },
    )
    .await
    .expect("update preset vars");
    let reloaded_preset = fixture
        .preset_repository
        .get_preset(preset_name, &tt_domain::models::preset::PresetType::OpenAI)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reloaded_preset
            .get::<Value>(&["extensions", "tavern_helper", "scripts"])
            .unwrap()
            .unwrap()[0]["id"],
        json!("preset-script")
    );

    // 3. Character scope reads tuple format, updates cleanly, and preserves `scripts`
    let char_before = th
        .get_variables(
            &ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Character,
                ..Default::default()
            },
        )
        .await
        .expect("get char vars");
    assert_eq!(char_before.variables.get("rank"), Some(&json!("S")));
    th.insert_or_assign_variables(
        &ctx,
        serde_json::from_value(json!({ "rank": "SS" })).unwrap(),
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Character,
            ..Default::default()
        },
    )
    .await
    .expect("update char vars");
    let updated_card = fixture
        .character_repository
        .find_by_name(char_name)
        .await
        .expect("reload char");
    assert_eq!(
        updated_card.data.extensions.get("tavern_helper").unwrap()["scripts"][0]["id"],
        json!("bg-mvu")
    );

    // 4. Chat scope
    th.replace_variables(
        &ctx,
        serde_json::from_value(json!({ "bag": [{ "item": "Katana" }] })).unwrap(),
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Chat,
            ..Default::default()
        },
    )
    .await
    .expect("replace chat vars");

    // 5. Message scope with negative index `-2` (floor 0) and `'latest'` (-1, floor 1)
    let floor_zero = th
        .get_variables(
            &ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Message,
                message_id: Some(-2),
                ..Default::default()
            },
        )
        .await
        .expect("get floor -2");
    assert_eq!(floor_zero.variables.get("floor"), Some(&json!("zero")));

    let oob = th
        .get_variables(
            &ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Message,
                message_id: Some(-3),
                ..Default::default()
            },
        )
        .await;
    assert!(
        oob.is_err(),
        "message_id outside [-len, len) must fail fast"
    );

    th.replace_variables(
        &ctx,
        serde_json::from_value(json!({
            "stat_data": {
                "$meta": { "extensible": true },
                "体力": "100/100",
                "好感度": [88, "挚友"]
            }
        }))
        .unwrap(),
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Message,
            message_id: Some(-1),
            ..Default::default()
        },
    )
    .await
    .expect("set latest message vars");

    // 6. Script (registered in SQLite) & Extension scopes
    let script_repo =
        tt_adapter_storage_core::SqliteScriptRepository::new(Arc::clone(&fixture.sqlite_library));
    use tt_ports::repositories::script_repository::ScriptRepository as _;
    script_repo
        .upsert(tt_domain::models::script::ScriptRecord {
            id: "bg-mvu".to_string(),
            scope_kind: tt_domain::models::script::ScriptScopeKind::Global,
            owner_id: String::new(),
            parent_id: None,
            is_folder: false,
            name: "BG MVU".to_string(),
            enabled: true,
            effective_enabled: true,
            content: "console.log('bg');".to_string(),
            content_sha256: tt_domain::models::script::compute_script_sha256("console.log('bg');"),
            approved_sha256: None,
            info: String::new(),
            button_enabled: true,
            buttons: Vec::new(),
            data: Map::new(),
            export_with: Default::default(),
            display_order: 0,
            updated_at_ms: 1,
        })
        .await
        .expect("register bg-mvu script");
    th.replace_variables(
        &ctx,
        serde_json::from_value(json!({ "tick": 7 })).unwrap(),
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Script,
            ..Default::default()
        },
    )
    .await
    .expect("set script vars");
    assert_eq!(
        th.get_variables(
            &ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Script,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .variables
        .get("tick"),
        Some(&json!(7))
    );

    th.replace_variables(
        &ctx,
        serde_json::from_value(json!({ "theme": "neon" })).unwrap(),
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Extension,
            ..Default::default()
        },
    )
    .await
    .expect("set extension vars");
    assert_eq!(
        th.get_variables(
            &ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Extension,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .variables
        .get("theme"),
        Some(&json!("neon"))
    );

    // 7. Compile chat context and verify all 5 prompt-visible variable macros + MVU `$meta` stripping
    let compiled = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextRequest {
            chat_ref,
            stable_chat_id: stable_chat_id.to_string(),
            generation_type: "normal".to_string(),
            preset_name: Some(preset_name.to_string()),
            inline_preset: None,
            connection_ref: None,
            model_id: None,
            user_name: Some("Player".to_string()),
            persona_description: None,
            extra_world_books: Vec::new(),
            compilation_mode: CompilationMode::Standard,
            read_only_preview: true,
            agent_system_prompt: None,
            agent_task_prompt: None,
            cache_scope_suffix: None,
            up_to_message_count: None,
            world_info_budget_pct: None,
            world_info_hard_token_cap: Some(1024),
            evaluate_ejs: true,
            extension_prompts: Vec::new(),
            include_world_info: false,
            active_character_name: None,
            group_member_names: Vec::new(),
            quiet_prompt: None,
            quiet_image: None,
            impersonate_prompt: None,
            continue_mode: false,
            character_id: None,
        })
        .await
        .expect("compile MVU context");

    let system_text = compiled.messages[0]
        .parts
        .iter()
        .filter_map(|p| match p {
            tt_domain::models::agent::AgentModelContentPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");

    assert!(
        system_text.contains("G=Edo|P=Mythic|C=SS|Ch=Katana|M=100/100"),
        "expected all 5 scopes expanded cleanly, got:\n{system_text}"
    );
    assert!(
        !system_text.contains("$meta"),
        "MVU $meta keys must be stripped recursively:\n{system_text}"
    );
    assert!(
        system_text.contains("YAML:\n体力: 100/100"),
        "expected unquoted YAML block:\n{system_text}"
    );
    assert!(
        system_text.contains("QUOTED:\n体力: \"100/100\""),
        "expected quoted YAML block:\n{system_text}"
    );
    assert!(
        system_text.contains("- \"挚友\""),
        "expected quoted array string item:\n{system_text}"
    );
}

#[tokio::test]
async fn script_service_auto_seeds_unapproved_card_scripts_binds_data_json_and_sanitizes_exports() {
    use tt_adapter_storage_core::SqliteScriptRepository;
    use tt_application::services::script_service::ScriptService;
    use tt_domain::models::script::{ScriptButton, ScriptKey, ScriptScopeKind};
    use tt_ports::repositories::script_repository::ScriptRepository;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let script_repo: Arc<dyn ScriptRepository> = Arc::new(SqliteScriptRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    let script_service = ScriptService::new(
        Arc::clone(&script_repo),
        fixture.character_repository.clone(),
        fixture.preset_repository.clone(),
    );
    let recording_repo = Arc::new(RecordingChatCompletionRepo::new());
    let th = build_test_tavern_helper(&fixture, recording_repo);

    let char_name = "ScriptCard";
    let card_json = json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "name": char_name,
        "description": "Has background MVU script",
        "personality": "",
        "scenario": "",
        "first_mes": "Hi",
        "mes_example": "",
        "data": {
            "name": char_name,
            "description": "Has background MVU script",
            "personality": "",
            "scenario": "",
            "first_mes": "Hi",
            "mes_example": "",
            "extensions": {
                "tavern_helper": [
                    ["scripts", [{
                        "type": "script",
                        "id": "char-mvu-1",
                        "name": "MVU Auto Tracker",
                        "enabled": true,
                        "content": "import { z } from 'zod';\nconst s = z.object({ hp: z.number() });",
                        "button": {
                            "enabled": true,
                            "buttons": [{ "name": "Recalc", "visible": true }]
                        },
                        "data": { "seed": 1 },
                        "export_with": { "data": false, "button": true }
                    }]]
                ]
            }
        }
    });
    fixture
        .character_repository
        .create_with_avatar(char_name, &card_json.to_string(), None, None)
        .await
        .expect("create script character");

    // 1. First list auto-imports from card, strictly unapproved (`approved_sha256 = None`).
    let active = script_service
        .list_active_scripts(None, Some(char_name))
        .await
        .expect("list active scripts");
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, "char-mvu-1");
    assert!(!active[0].is_approved());
    assert!(!active[0].is_runnable());

    // 2. Approving exact SHA-256 enables execution; TavernHelper script scope writes straight to `scripts.data_json`.
    let key = ScriptKey::new(ScriptScopeKind::Character, char_name, "char-mvu-1").unwrap();
    let approved = script_service
        .approve_script(&key, &active[0].content_sha256)
        .await
        .expect("approve script");
    assert!(approved.is_runnable());

    let ctx = TavernChatContextDto {
        character_id: Some(char_name.to_string()),
        character_name: Some(char_name.to_string()),
        script_scope_kind: Some(ScriptScopeKind::Character),
        script_owner_id: Some(char_name.to_string()),
        script_id: Some("char-mvu-1".to_string()),
        ..Default::default()
    };
    th.insert_or_assign_variables(
        &ctx,
        serde_json::from_value(json!({ "runtimeSecret": "do-not-export" })).unwrap(),
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Script,
            ..Default::default()
        },
    )
    .await
    .expect("persist script variable to scripts.data_json");

    let persisted_data = script_repo
        .get_data(&key)
        .await
        .expect("read scripts.data_json")
        .expect("row exists");
    assert_eq!(
        persisted_data.get("runtimeSecret"),
        Some(&json!("do-not-export"))
    );

    // 3. Updating buttons and exporting honors `export_with: { data: false, button: true }`.
    script_service
        .update_script_buttons(
            &key,
            vec![ScriptButton {
                name: "Force Sync".to_string(),
                visible: true,
            }],
        )
        .await
        .expect("update buttons");
    let exported = script_service
        .export_scope_scripts(ScriptScopeKind::Character, char_name)
        .await
        .expect("export scripts");
    assert_eq!(exported[0]["data"], json!({}));
    assert_eq!(
        exported[0]["button"]["buttons"][0]["name"],
        json!("Force Sync")
    );

    // 4. Deleting the script does NOT resurrect it from the card on subsequent opens.
    assert_eq!(script_service.delete_script(&key).await.unwrap(), 1);
    let after_delete = script_service
        .list_active_scripts(None, Some(char_name))
        .await
        .expect("re-list after delete");
    assert!(after_delete.is_empty());
}

#[tokio::test]
async fn phase1_security_atomicity_and_compiler_invariants() {
    use tt_adapter_storage_core::SqliteScriptRepository;
    use tt_application::services::agent_workspace_lifecycle_service::AgentWorkspaceLifecycleService;
    use tt_application::services::character_service::CharacterService;
    use tt_application::services::chat_history_coordinator::ChatHistoryCoordinator;
    use tt_application::services::script_service::ScriptService;
    use tt_contracts::tavern_helper::TavernLorebookEntryInputDto;
    use tt_domain::models::quick_reply::QuickReplySet;
    use tt_ports::repositories::quick_reply_repository::QuickReplyRepository as _;
    use tt_ports::repositories::script_repository::ScriptRepository;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let recording_repo = Arc::new(RecordingChatCompletionRepo::new());
    let th = build_test_tavern_helper(&fixture, recording_repo);

    // 1. P0-02: Character path traversal & unregistered lookup MUST be rejected.
    let bad_ctx = TavernChatContextDto::default();
    assert!(th.get_character(&bad_ctx, Some("../escape")).await.is_err());
    assert!(
        th.replace_character(&bad_ctx, Some("sub/evil"), json!({"name": "x"}))
            .await
            .is_err()
    );
    assert!(
        th.get_character(&bad_ctx, Some("NonExistentChar"))
            .await
            .is_err()
    );

    // 2. P0-04: Atomic worldbook replacement rolls back cleanly when batch validation fails.
    th.create_worldbook(
        "AtomicLore",
        vec![TavernLorebookEntryInputDto {
            uid: Some(1),
            comment: Some("Original".into()),
            content: Some("Keep me safe".into()),
            ..Default::default()
        }],
    )
    .await
    .expect("create AtomicLore");
    let bad_replace = th
        .replace_worldbook(
            "AtomicLore",
            vec![
                TavernLorebookEntryInputDto {
                    uid: Some(10),
                    comment: Some("Good".into()),
                    content: Some("A".into()),
                    ..Default::default()
                },
                TavernLorebookEntryInputDto {
                    uid: Some(-5), // Invalid negative UID
                    comment: Some("Bad".into()),
                    content: Some("B".into()),
                    ..Default::default()
                },
            ],
        )
        .await;
    assert!(bad_replace.is_err());
    let intact = th.get_lorebook_entries("AtomicLore", None).await.unwrap();
    assert_eq!(intact.len(), 1);
    assert_eq!(intact[0].content, "Keep me safe");

    // 3. P0-07: Real CharacterService export enforces `export_with.data = false` & strips legacy copies.
    let script_repo: Arc<dyn ScriptRepository> = Arc::new(SqliteScriptRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    let script_service = Arc::new(ScriptService::new(
        Arc::clone(&script_repo),
        fixture.character_repository.clone(),
        fixture.preset_repository.clone(),
    ));
    let char_name = "ExportSafeChar";
    let card_json = json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "name": char_name,
        "description": "Export test",
        "personality": "",
        "scenario": "",
        "first_mes": "Hi",
        "mes_example": "",
        "data": {
            "name": char_name,
            "description": "Export test",
            "personality": "",
            "scenario": "",
            "first_mes": "Hi",
            "mes_example": "",
            "extensions": {
                "TavernHelper_scripts": [{ "type": "script", "id": "legacy-leak", "data": { "secret": "LEAK" } }],
                "tavern_helper": {
                    "scripts": [{
                        "type": "script",
                        "id": "safe-1",
                        "name": "Safe",
                        "enabled": true,
                        "content": "1;",
                        "data": { "token": "TOP_SECRET" },
                        "export_with": { "data": false, "button": true }
                    }]
                }
            }
        }
    });
    fixture
        .character_repository
        .create_with_avatar(char_name, &card_json.to_string(), None, None)
        .await
        .expect("create ExportSafeChar");
    let chat_coord = Arc::new(ChatHistoryCoordinator::new(
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    ));
    let lifecycle_svc = Arc::new(AgentWorkspaceLifecycleService::new(
        Arc::new(tt_adapter_storage_userdata::SqliteAgentRepository::new(
            Arc::clone(&fixture.sqlite_library),
            temp.path().to_path_buf(),
        )),
        fixture.service.clone(),
        Arc::new(tokio::sync::Mutex::new(())),
    ));
    let char_svc = CharacterService::new(
        fixture.character_repository.clone(),
        fixture.chat_repository.clone(),
        fixture.world_info_repository.clone(),
        lifecycle_svc,
        chat_coord,
    )
    .with_script_service(Arc::clone(&script_service));
    let exported = char_svc
        .export_character_content(
            tt_application::dto::character_dto::ExportCharacterContentDto {
                name: char_name.to_string(),
                format: "json".to_string(),
            },
        )
        .await
        .expect("export character json");
    let exported_val: Value = serde_json::from_slice(&exported.data).unwrap();
    let exported_ext = &exported_val["data"]["extensions"];
    assert!(exported_ext.get("TavernHelper_scripts").is_none());
    assert_eq!(
        exported_ext["tavern_helper"]["scripts"][0]["data"],
        json!({})
    );

    // 4. P1-03 + P1-04 + P1-07 + P1-02: `@INJECT` same-pos ascending order, unmatched skips EJS,
    //    real `getqr()`, and `quiet_image` multimodal output.
    let qr_repo = tt_adapter_storage_core::SqliteQuickReplyRepository::new(Arc::clone(
        &fixture.sqlite_library,
    ));
    let qr_doc = tt_domain::json_document::JsonDocument::parse(
        br#"{"name":"CombatQR","qrList":[{"label":"Strike","message":"Slash!"}]}"#,
    )
    .unwrap();
    qr_repo
        .save_quick_reply_set(&QuickReplySet {
            name: "CombatQR".into(),
            data: qr_doc,
        })
        .await
        .unwrap();

    th.create_worldbook(
        "InjectOrderBook",
        vec![
            TavernLorebookEntryInputDto {
                uid: Some(1),
                disabled: Some(true),
                display_order: Some(10),
                comment: Some("@INJECT pos=0".into()),
                content: Some("ORDER_TEN qr=<%- getqr('CombatQR', 'Strike')?.message %>".into()),
                ..Default::default()
            },
            TavernLorebookEntryInputDto {
                uid: Some(2),
                disabled: Some(true),
                display_order: Some(20),
                comment: Some("@INJECT pos=0".into()),
                content: Some("ORDER_TWENTY".into()),
                ..Default::default()
            },
            TavernLorebookEntryInputDto {
                uid: Some(3),
                disabled: Some(true),
                display_order: Some(30),
                comment: Some("@INJECT regex=/WILL_NEVER_MATCH/ at=after".into()),
                content: Some("<% setvar('leaked_unmatched', 'BAD'); %>NEVER".into()),
                ..Default::default()
            },
        ],
    )
    .await
    .unwrap();

    let chat_file = "phase1_invariants.jsonl";
    let mut chat = tt_domain::models::chat::Chat::new("User", char_name);
    chat.file_name = Some(chat_file.to_string());
    chat.chat_metadata.integrity = Some("stable-p1-inv".to_string());
    chat.add_message(tt_domain::models::chat::ChatMessage::user("User", "Hello"));
    fixture.chat_repository.save(&chat).await.unwrap();

    let compiled = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextRequest {
            chat_ref: AgentChatRef::Character {
                character_id: char_name.to_string(),
                file_name: chat_file.to_string(),
            },
            stable_chat_id: "stable-p1-inv".to_string(),
            generation_type: "quiet".to_string(),
            preset_name: None,
            inline_preset: Some(json!({
                "prompts": [{ "identifier": "main", "content": "Base" }],
                "openai_max_context": 8192,
                "openai_max_tokens": 512,
            })),
            connection_ref: None,
            model_id: None,
            user_name: Some("User".to_string()),
            persona_description: None,
            extra_world_books: vec![(WorldBookScope::Global, "InjectOrderBook".to_string())],
            compilation_mode: CompilationMode::Standard,
            read_only_preview: true,
            agent_system_prompt: None,
            agent_task_prompt: None,
            cache_scope_suffix: None,
            up_to_message_count: None,
            world_info_budget_pct: Some(0.25),
            world_info_hard_token_cap: Some(2048),
            evaluate_ejs: true,
            extension_prompts: Vec::new(),
            include_world_info: true,
            active_character_name: None,
            group_member_names: Vec::new(),
            quiet_prompt: Some("Describe image".to_string()),
            quiet_image: Some("data:image/png;base64,AAAA".to_string()),
            impersonate_prompt: None,
            continue_mode: false,
            character_id: Some(char_name.to_string()),
        })
        .await
        .expect("compile phase1 invariants");

    let wire = compiled.to_openai_messages().unwrap();
    // P1-03: order 10 MUST precede order 20 at pos=0, and P1-07 `getqr` resolved "Slash!"
    assert_eq!(wire[0]["content"], json!("ORDER_TEN qr=Slash!"));
    assert_eq!(wire[1]["content"], json!("ORDER_TWENTY"));
    // P1-04: unmatched `@INJECT` produced ZERO variable side effects
    assert!(compiled.next_variables.get("leaked_unmatched").is_none());
    // P1-02: `quiet_image` produced multimodal `image_url` content array
    let last_wire = wire.last().unwrap();
    assert!(last_wire["content"].is_array());
    assert_eq!(
        last_wire["content"][1]["image_url"]["url"],
        json!("data:image/png;base64,AAAA")
    );

    // 5. P1-14 + P0-08: real `delete_occurred` & out-of-bounds swipe rejection
    let valid_ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: char_name.to_string(),
            file_name: chat_file.to_string(),
        }),
        stable_chat_id: Some("stable-p1-inv".to_string()),
        character_id: Some(char_name.to_string()),
        character_name: Some(char_name.to_string()),
        message_id: Some(0),
        swipe_id: Some(0),
        ..Default::default()
    };
    let del_missing = th
        .delete_variable(
            &valid_ctx,
            "does_not_exist",
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Message,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(del_missing.delete_occurred, Some(false));

    let bad_swipe = th
        .replace_variables(
            &valid_ctx,
            serde_json::from_value(json!({ "x": 1 })).unwrap(),
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Message,
                swipe_id: Some(99),
                ..Default::default()
            },
        )
        .await;
    assert!(bad_swipe.is_err());
}

#[tokio::test]
async fn phase1_r2_remediation_invariants() {
    use tt_adapter_storage_core::SqliteScriptRepository;
    use tt_application::services::agent_workspace_lifecycle_service::AgentWorkspaceLifecycleService;
    use tt_application::services::character_service::CharacterService;
    use tt_application::services::chat_history_coordinator::ChatHistoryCoordinator;
    use tt_application::services::preset_service::PresetService;
    use tt_application::services::script_service::ScriptService;
    use tt_contracts::tavern_helper::{
        TavernChatMessagePatchDto, TavernGenerateConfigDto, TavernLorebookEntryInputDto,
    };
    use tt_domain::models::preset::PresetType;
    use tt_domain::models::script::{ScriptKey, ScriptScopeKind};
    use tt_ports::repositories::script_repository::ScriptRepository;
    use tt_ports::repositories::settings_repository::SettingsRepository as _;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let recording_repo = Arc::new(RecordingChatCompletionRepo::new());
    let th = build_test_tavern_helper(&fixture, Arc::clone(&recording_repo));

    // 1. P2-R2-02: ScriptKey::canonical_instance_key distinguishes delimiter-bearing tuples.
    let key_a = ScriptKey::new(ScriptScopeKind::Preset, "A:B", "C").unwrap();
    let key_b = ScriptKey::new(ScriptScopeKind::Preset, "A", "B:C").unwrap();
    assert_ne!(
        key_a.canonical_instance_key(),
        key_b.canonical_instance_key()
    );

    // 2. P1-R2-04: create_worldbook rejects existing book with Conflict without clobbering entries.
    th.create_worldbook(
        "ConflictLore",
        vec![TavernLorebookEntryInputDto {
            uid: Some(1),
            comment: Some("Original".into()),
            content: Some("SafeLore".into()),
            keys: Some(vec!["dragon".into()]),
            constant: Some(true),
            ..Default::default()
        }],
    )
    .await
    .expect("create ConflictLore");
    let dup_err = th
        .create_worldbook(
            "ConflictLore",
            vec![TavernLorebookEntryInputDto {
                uid: Some(2),
                comment: Some("Overwrite".into()),
                content: Some("BAD".into()),
                ..Default::default()
            }],
        )
        .await
        .expect_err("duplicate create_worldbook must fail with Conflict");
    assert!(matches!(dup_err, ApplicationError::Conflict(_)));
    let intact = th.get_lorebook_entries("ConflictLore", None).await.unwrap();
    assert_eq!(intact.len(), 1);
    assert_eq!(intact[0].content, "SafeLore");

    // 3. P1-R2-02 & P1-R2-03: rebind_global_worldbooks writes nested world_info_settings.world_info.globalSelect
    //    without clobbering unrelated settings, and ContextCompilerService activates it automatically.
    let initial_settings = tt_domain::json_document::JsonDocument::parse(
        br#"{"theme":"Cobalt","world_info_settings":{"world_info":{"depth":7}}}"#,
    )
    .unwrap();
    fixture
        .settings_repository
        .save_user_settings(initial_settings)
        .await
        .unwrap();

    th.rebind_global_worldbooks(vec!["ConflictLore".to_string()])
        .await
        .expect("rebind global worldbooks");
    let after_rebind = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap()
        .settings;
    assert_eq!(
        after_rebind
            .get::<Vec<String>>(&["world_info_settings", "world_info", "globalSelect"])
            .unwrap(),
        Some(vec!["ConflictLore".to_string()])
    );
    assert_eq!(
        after_rebind.get::<String>(&["theme"]).unwrap(),
        Some("Cobalt".to_string())
    );
    assert_eq!(
        after_rebind
            .get::<i64>(&["world_info_settings", "world_info", "depth"])
            .unwrap(),
        Some(7)
    );
    assert_eq!(
        th.get_global_worldbook_names().await.unwrap(),
        vec!["ConflictLore".to_string()]
    );

    // 4. Seed character + 2-message chat for P0-R2-01, P1-R2-01, P1-R2-05, P1-R2-06, P1-R2-13.
    let char_name = "R2Hero";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;
    let chat_file = "r2_invariants.jsonl";
    let mut chat = Chat::new("User", char_name);
    chat.file_name = Some(chat_file.to_string());
    chat.chat_metadata.integrity = Some("stable-r2-inv".to_string());
    chat.add_message(ChatMessage::user("User", "First turn"));
    chat.add_message(ChatMessage::character(char_name, "Last assistant line"));
    fixture.chat_repository.save(&chat).await.unwrap();

    let chat_ref = AgentChatRef::Character {
        character_id: char_name.to_string(),
        file_name: chat_file.to_string(),
    };
    let live_ctx = TavernChatContextDto {
        chat_ref: Some(chat_ref.clone()),
        stable_chat_id: Some("stable-r2-inv".to_string()),
        character_id: Some(char_name.to_string()),
        character_name: Some(char_name.to_string()),
        message_id: Some(1),
        swipe_id: Some(0),
        ..Default::default()
    };

    // P0-R2-01: Chat-scope write & set_chat_messages both reject out-of-bounds swipe_id without mutating swipe_info.
    let bad_chat_swipe = th
        .replace_variables(
            &live_ctx,
            serde_json::from_value(json!({ "oob": true })).unwrap(),
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                swipe_id: Some(99),
                ..Default::default()
            },
        )
        .await;
    assert!(bad_chat_swipe.is_err());

    let bad_msg_swipe = th
        .set_chat_messages(
            &live_ctx,
            vec![TavernChatMessagePatchDto {
                message_id: 1,
                swipe_id: Some(99),
                message: Some("Exploit".to_string()),
                name: None,
                role: None,
                is_hidden: None,
                swipes: None,
                extra: None,
            }],
        )
        .await;
    assert!(bad_msg_swipe.is_err());
    let reloaded_after_oob = fixture
        .chat_repository
        .get_chat(char_name, chat_file)
        .await
        .unwrap();
    let msg1_val = serde_json::to_value(&reloaded_after_oob.messages[1]).unwrap();
    assert!(
        msg1_val
            .get("swipe_info")
            .and_then(Value::as_array)
            .is_none_or(|si| si.len() <= 1)
    );

    // P1-R2-05: Historical floor Chat scope uses distinct key `chat:<id>:floor:0:0` vs live `chat:<id>`.
    let floor0_res = th
        .get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                message_id: Some(0),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(floor0_res.scope_key, "chat:stable-r2-inv:floor:0:0");
    let live_res = th
        .get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(live_res.scope_key, "chat:stable-r2-inv");

    // P1-R2-06: Optimistic CAS rejects stale expected_revision and succeeds on matching revision.
    let first_write = th
        .replace_variables(
            &live_ctx,
            serde_json::from_value(json!({ "hp": 10 })).unwrap(),
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                expected_revision: Some(live_res.revision),
                ..Default::default()
            },
        )
        .await
        .expect("matching expected_revision succeeds");
    assert!(first_write.revision > live_res.revision);
    let stale_err = th
        .replace_variables(
            &live_ctx,
            serde_json::from_value(json!({ "hp": 999 })).unwrap(),
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                expected_revision: Some(live_res.revision),
                ..Default::default()
            },
        )
        .await
        .expect_err("stale expected_revision must fail with Conflict");
    assert!(matches!(stale_err, ApplicationError::Conflict(_)));

    // P1-R2-01 & P1-R2-02: continue_nudge_prompt reads explicit PresetDocument field + expands {{lastChatMessage}}
    // and auto-includes global worldbook `ConflictLore` from nested settings.
    let compiled_continue = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextRequest {
            chat_ref: chat_ref.clone(),
            stable_chat_id: "stable-r2-inv".to_string(),
            generation_type: "continue".to_string(),
            preset_name: None,
            inline_preset: Some(json!({
                "prompts": [
                    { "identifier": "main", "content": "Base" },
                    { "identifier": "worldInfoBefore", "marker": true },
                    { "identifier": "chatHistory", "marker": true }
                ],
                "continue_nudge_prompt": "[Continue from: {{lastChatMessage}}]",
                "openai_max_context": 8192,
                "openai_max_tokens": 512,
            })),
            connection_ref: None,
            model_id: None,
            user_name: Some("User".to_string()),
            persona_description: None,
            extra_world_books: Vec::new(),
            compilation_mode: CompilationMode::Standard,
            read_only_preview: true,
            agent_system_prompt: None,
            agent_task_prompt: None,
            cache_scope_suffix: None,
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
            continue_mode: true,
            character_id: Some(char_name.to_string()),
        })
        .await
        .expect("compile continue mode");
    let wire_continue = compiled_continue.to_openai_messages().unwrap();
    let combined_continue = wire_continue
        .iter()
        .filter_map(|m| m["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        combined_continue.contains("[Continue from: Last assistant line]"),
        "expected continue_nudge_prompt with expanded {{{{lastChatMessage}}}}, got: {combined_continue}"
    );
    assert!(
        combined_continue.contains("SafeLore"),
        "expected global worldbook `ConflictLore` compiled from nested settings, got: {combined_continue}"
    );

    // P1-R2-13 & P1-R3-11: prepare_generate does NOT commit mutations before authorization;
    // commit_and_execute_prepared_generation commits them, advances revision, and returns committed_scopes.
    let secret_repo = Arc::new(SqliteSecretRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    save_openai_secret(&secret_repo, "sk-r2-test").await;
    let prepared_gen = th
        .prepare_generate(
            &live_ctx,
            TavernGenerateConfigDto {
                inline_preset: Some(json!({
                    "prompts": [{ "identifier": "main", "content": "<% setvar('prep_flag', 'committed'); %>Hi" }],
                    "openai_max_context": 8192,
                    "openai_max_tokens": 256,
                })),
                ..Default::default()
            },
        )
        .await
        .expect("prepare_generate compiles without premature commit");
    let before_commit_prep = th
        .get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        before_commit_prep.variables.get("prep_flag").is_none(),
        "prepare_generate must not commit side effects before endpoint authorization"
    );
    let gen_result = th
        .commit_and_execute_prepared_generation(prepared_gen)
        .await
        .expect("commit_and_execute_prepared_generation commits mutations");
    assert!(
        gen_result
            .committed_scopes
            .iter()
            .any(|s| s.scope == "chat" && s.variables.get("prep_flag") == Some(&json!("committed")))
    );
    let after_prep = th
        .get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        after_prep.variables.get("prep_flag"),
        Some(&json!("committed"))
    );
    assert!(after_prep.revision > first_write.revision);

    // P1-R2-08 & P1-R2-12 & P1-R2-13: Group chat output side-effect resolves active_character_id,
    // emits committed_scopes, updates shared revision registry, and idempotent replay does NOT double-mutate character vars.
    let group_id = "r2-group-chat";
    let group_commit_coord = Arc::new(ChatHistoryCoordinator::new(
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    ));
    let group_commit_svc =
        ChatCommitService::new(fixture.chat_repository.clone(), group_commit_coord);
    let group_jsonl = [
        json!({ "chat_metadata": { "integrity": "stable-r2-group" } }).to_string(),
        json!({
            "name": char_name,
            "is_user": false,
            "mes": "Group turn",
            "original_avatar": format!("{char_name}.png")
        })
        .to_string(),
    ]
    .join("\n");
    let g_begin = group_commit_svc
        .begin(
            tt_application::dto::chat_history_dto::ChatHistoryLocator::Group {
                chat_id: group_id.to_string(),
            },
            tt_ports::repositories::chat_commit_repository::ChatCommitOperation::Payload {
                force: true,
                cold_source: None,
            },
        )
        .await
        .expect("begin r2 group commit");
    group_commit_svc
        .append(&g_begin.session_id, 0, group_jsonl.as_bytes())
        .await
        .expect("append r2 group jsonl");
    group_commit_svc
        .finish(
            &g_begin.session_id,
            group_jsonl.len() as u64,
            tt_application::dto::chat_history_dto::CurrentCommitReason::Mutation,
        )
        .await
        .expect("finish r2 group commit");

    let group_req = OutputSideEffectRequestDto {
        character_name: None,
        active_character_id: Some(char_name.to_string()),
        active_character_name: Some(char_name.to_string()),
        chat_file: Some(group_id.to_string()),
        group_id: Some(group_id.to_string()),
        stable_chat_id: "stable-r2-group".to_string(),
        message_index: 0,
        swipe_id: 0,
        content: "<% setvar('bond', (Number(getvar('bond', { scope: 'character' }) || 0)) + 1, { scope: 'character' }); setvar('turn', 1); %>Hello group"
            .to_string(),
        parent_state_id: None,
        run_id: None,
        user_name: Some("User".to_string()),
        preset_name: None,
        active_world_books: Vec::new(),
        base_message_vars: None,
    };
    let group_res_1 = fixture
        .prompt_template_service
        .apply_output_side_effects(group_req.clone())
        .await
        .expect("group output side effect #1");
    assert!(group_res_1.applied);
    assert!(
        group_res_1
            .committed_scopes
            .iter()
            .any(|s| s.scope == "character"
                && s.scope_key == format!("character:{char_name}")
                && s.variables.get("bond") == Some(&json!(1)))
    );
    let char_scope_rev = group_res_1
        .committed_scopes
        .iter()
        .find(|s| s.scope == "character")
        .unwrap()
        .revision;

    // Replaying identical group side-effect MUST be idempotent (`applied == false`, `bond` remains 1, NOT 2).
    let group_res_2 = fixture
        .prompt_template_service
        .apply_output_side_effects(group_req)
        .await
        .expect("group output side effect #2");
    assert!(!group_res_2.applied);
    assert!(group_res_2.committed_scopes.is_empty());
    let char_vars_after = th
        .get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Character,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(char_vars_after.variables.get("bond"), Some(&json!(1)));
    assert_eq!(char_vars_after.revision, char_scope_rev);

    // P1-R2-10: Character replace/delete/rename and Preset delete clean up / migrate scripts atomically.
    let script_repo: Arc<dyn ScriptRepository> = Arc::new(SqliteScriptRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    let script_service = Arc::new(ScriptService::new(
        Arc::clone(&script_repo),
        fixture.character_repository.clone(),
        fixture.preset_repository.clone(),
    ));
    let chat_coord = Arc::new(ChatHistoryCoordinator::new(
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    ));
    let lifecycle_svc = Arc::new(AgentWorkspaceLifecycleService::new(
        Arc::new(tt_adapter_storage_userdata::SqliteAgentRepository::new(
            Arc::clone(&fixture.sqlite_library),
            temp.path().to_path_buf(),
        )),
        fixture.service.clone(),
        Arc::new(tokio::sync::Mutex::new(())),
    ));
    let char_svc = CharacterService::new(
        fixture.character_repository.clone(),
        fixture.chat_repository.clone(),
        fixture.world_info_repository.clone(),
        lifecycle_svc,
        chat_coord,
    )
    .with_script_service(Arc::clone(&script_service));
    let preset_svc = PresetService::new(fixture.preset_repository.clone())
        .with_script_service(Arc::clone(&script_service));

    let make_script_card = |name: &str, script_code: &str| {
        json!({
            "spec": "chara_card_v2",
            "spec_version": "2.0",
            "name": name,
            "description": "Lifecycle test",
            "personality": "",
            "scenario": "",
            "first_mes": "Hi",
            "mes_example": "",
            "data": {
                "name": name,
                "description": "Lifecycle test",
                "personality": "",
                "scenario": "",
                "first_mes": "Hi",
                "mes_example": "",
                "extensions": {
                    "tavern_helper": {
                        "scripts": [{
                            "type": "script",
                            "id": "life-1",
                            "name": "Life",
                            "enabled": true,
                            "content": script_code
                        }]
                    }
                }
            }
        })
    };

    let life_char = "ScriptLifecycleChar";
    fixture
        .character_repository
        .create_with_avatar(
            life_char,
            &make_script_card(life_char, "console.log(1);").to_string(),
            None,
            None,
        )
        .await
        .unwrap();
    let seeded = script_service
        .list_active_scripts(None, Some(life_char))
        .await
        .unwrap();
    assert_eq!(seeded.len(), 1);
    let life_key = ScriptKey::new(ScriptScopeKind::Character, life_char, "life-1").unwrap();
    script_service
        .approve_script(&life_key, &seeded[0].content_sha256)
        .await
        .unwrap();
    assert!(
        script_service
            .list_active_scripts(None, Some(life_char))
            .await
            .unwrap()[0]
            .is_approved()
    );

    // Replace character via CharacterService with a different script: old approval MUST NOT survive.
    let replace_card_path = temp.path().join("replace_life.json");
    std::fs::write(
        &replace_card_path,
        make_script_card(life_char, "console.log(2);").to_string(),
    )
    .unwrap();
    char_svc
        .replace_character(tt_application::dto::character_dto::ReplaceCharacterDto {
            name: life_char.to_string(),
            file_path: replace_card_path.to_string_lossy().to_string(),
        })
        .await
        .expect("replace character");
    let reseeded = script_service
        .list_active_scripts(None, Some(life_char))
        .await
        .unwrap();
    assert_eq!(reseeded.len(), 1);
    assert!(!reseeded[0].is_approved());

    // Rename character via CharacterService migrates scripts cleanly to new owner stem.
    let renamed_char = "ScriptLifecycleCharRenamed";
    char_svc
        .rename_character(tt_application::dto::character_dto::RenameCharacterDto {
            old_name: life_char.to_string(),
            new_name: renamed_char.to_string(),
        })
        .await
        .expect("rename character");
    assert!(
        script_repo
            .list_by_scope(ScriptScopeKind::Character, life_char)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        script_repo
            .list_by_scope(ScriptScopeKind::Character, renamed_char)
            .await
            .unwrap()
            .len(),
        1
    );

    // Delete renamed character via CharacterService wipes scripts completely.
    char_svc
        .delete_character(tt_application::dto::character_dto::DeleteCharacterDto {
            name: renamed_char.to_string(),
            delete_chats: false,
        })
        .await
        .expect("delete character");
    assert!(
        script_repo
            .list_by_scope(ScriptScopeKind::Character, renamed_char)
            .await
            .unwrap()
            .is_empty()
    );

    // Preset delete via PresetService wipes preset scripts.
    let preset_name = "ScriptLifecyclePreset";
    let preset_doc = tt_domain::json_document::JsonDocument::parse(
        br#"{"prompts":[],"extensions":{"tavern_helper":{"scripts":[{"type":"script","id":"ps-1","name":"PS","enabled":true,"content":"1;"}]}}}"#,
    )
    .unwrap();
    fixture
        .preset_repository
        .save_preset(preset_name, &PresetType::OpenAI, preset_doc)
        .await
        .unwrap();
    let ps_list = script_service
        .list_active_scripts(Some(preset_name), None)
        .await
        .unwrap();
    assert_eq!(ps_list.len(), 1);
    preset_svc
        .delete_preset(preset_name, &PresetType::OpenAI)
        .await
        .expect("delete preset");
    assert!(
        script_repo
            .list_by_scope(ScriptScopeKind::Preset, preset_name)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn phase1_r3_remediation_invariants() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tt_adapter_storage_core::SqliteScriptRepository;
    use tt_contracts::tavern_helper::{
        TavernChatMessagePatchDto, TavernCreateChatMessageDto, TavernLorebookEntryInputDto,
    };
    use tt_domain::models::character::Character;
    use tt_domain::models::script::{ScriptRecord, ScriptScopeKind};
    use tt_ports::repositories::script_repository::ScriptRepository;
    use tt_ports::repositories::settings_repository::SettingsRepository as _;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let recording_repo = Arc::new(RecordingChatCompletionRepo::new());
    let th = build_test_tavern_helper(&fixture, Arc::clone(&recording_repo));

    // Seed character + chat with a 2-swipe tail message for P1-R3-06/07/08/11/12 & P2-R3-01.
    let char_name = "R3Hero";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;
    let chat_file = "r3_invariants.jsonl";
    let mut chat = Chat::new("User", char_name);
    chat.file_name = Some(chat_file.to_string());
    chat.chat_metadata.integrity = Some("stable-r3-inv".to_string());
    chat.add_message(ChatMessage::user("User", "Floor 0 user"));
    let mut swipe_msg: ChatMessage = serde_json::from_value(json!({
        "name": char_name,
        "is_user": false,
        "mes": "Swipe zero text",
        "swipe_id": 0,
        "swipes": ["Swipe zero text", "Swipe one text"],
        "swipe_info": [{}, {}]
    }))
    .unwrap();
    swipe_msg.name = char_name.to_string();
    chat.add_message(swipe_msg);
    fixture.chat_repository.save(&chat).await.unwrap();

    let chat_ref = AgentChatRef::Character {
        character_id: char_name.to_string(),
        file_name: chat_file.to_string(),
    };
    let live_ctx = TavernChatContextDto {
        chat_ref: Some(chat_ref.clone()),
        stable_chat_id: Some("stable-r3-inv".to_string()),
        character_id: Some(char_name.to_string()),
        character_name: Some(char_name.to_string()),
        message_id: Some(1),
        swipe_id: Some(0),
        ..Default::default()
    };

    // 1. P1-R3-06: Non-active swipe Chat read/write isolates from active swipe 0 and rejects OOB indices.
    let s0_write = th
        .replace_variables(
            &live_ctx,
            serde_json::from_value(json!({ "branch": "swipe0" })).unwrap(),
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                ..Default::default()
            },
        )
        .await
        .expect("write live swipe 0");
    assert_eq!(s0_write.scope_key, "chat:stable-r3-inv");

    let s1_before = th
        .get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                message_id: Some(1),
                swipe_id: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect("read non-active swipe 1");
    assert_eq!(s1_before.scope_key, "chat:stable-r3-inv:floor:1:1");
    assert!(
        s1_before.variables.get("branch").is_none(),
        "non-active swipe 1 must NOT leak active swipe 0 state"
    );

    let s1_write = th
        .replace_variables(
            &live_ctx,
            serde_json::from_value(json!({ "branch": "swipe1" })).unwrap(),
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                message_id: Some(1),
                swipe_id: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect("write non-active swipe 1");
    assert_eq!(s1_write.scope_key, "chat:stable-r3-inv:floor:1:1");
    let s0_after = th
        .get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(s0_after.variables.get("branch"), Some(&json!("swipe0")));

    // Out-of-bounds Chat indices must fail fast (never clamped to 0 or len - 1).
    assert!(
        th.get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                message_id: Some(99),
                ..Default::default()
            },
        )
        .await
        .is_err()
    );
    assert!(
        th.get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                message_id: Some(-99),
                ..Default::default()
            },
        )
        .await
        .is_err()
    );

    // Shrinking swipes without updating swipe_id fails fast when active swipe_id goes out of bounds.
    th.set_chat_messages(
        &live_ctx,
        vec![TavernChatMessagePatchDto {
            message_id: 1,
            swipe_id: Some(1),
            message: None,
            name: None,
            role: None,
            is_hidden: None,
            swipes: None,
            extra: None,
        }],
    )
    .await
    .expect("switch active swipe to 1");
    let shrink_err = th
        .set_chat_messages(
            &live_ctx,
            vec![TavernChatMessagePatchDto {
                message_id: 1,
                swipe_id: None,
                message: None,
                name: None,
                role: None,
                is_hidden: None,
                swipes: Some(vec!["Only swipe 0".to_string()]),
                extra: None,
            }],
        )
        .await;
    assert!(
        shrink_err.is_err(),
        "shrinking swipes below active swipe_id without updating swipe_id must fail fast"
    );

    // 2. P1-R3-07: Structural chat mutations advance revision, and historical output commits use floor key.
    let rev_before_append = th
        .get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                message_id: Some(-1),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .revision;
    th.create_chat_messages(
        &live_ctx,
        vec![TavernCreateChatMessageDto {
            role: "assistant".to_string(),
            name: Some(char_name.to_string()),
            message: "Appended message".to_string(),
            is_hidden: false,
            insert_at: None,
            extra: None,
        }],
    )
    .await
    .expect("append chat message");
    let rev_after_append = th
        .get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                message_id: Some(-1),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .revision;
    assert!(rev_after_append > rev_before_append);

    let historical_output = fixture
        .prompt_template_service
        .apply_output_side_effects(OutputSideEffectRequestDto {
            character_name: Some(char_name.to_string()),
            active_character_id: Some(char_name.to_string()),
            active_character_name: Some(char_name.to_string()),
            chat_file: Some(chat_file.to_string()),
            group_id: None,
            stable_chat_id: "stable-r3-inv".to_string(),
            message_index: 0,
            swipe_id: 0,
            content: "<% setvar('hist_only', 'yes'); %>Floor0".to_string(),
            parent_state_id: None,
            run_id: None,
            user_name: Some("User".to_string()),
            preset_name: None,
            active_world_books: Vec::new(),
            base_message_vars: None,
        })
        .await
        .expect("historical output side effect");
    assert!(
        historical_output
            .committed_scopes
            .iter()
            .any(|s| s.scope == "chat" && s.scope_key == "chat:stable-r3-inv:floor:0:0"),
        "historical output commit must NOT broadcast under live chat:<id>, got: {:?}",
        historical_output.committed_scopes
    );

    // 3. P1-R3-08: Global worldbook rebind & global variable write return chained SettingsRevisionTransition.
    let rebind_res = th
        .rebind_global_worldbooks(vec!["R3GlobalBook".to_string()])
        .await
        .expect("rebind global worldbooks");
    assert_eq!(rebind_res.names, vec!["R3GlobalBook".to_string()]);
    let tr1 = rebind_res
        .settings_revision_transition
        .expect("rebind must return SettingsRevisionTransition");
    assert_ne!(tr1.previous, tr1.current);

    let global_write = th
        .replace_variables(
            &live_ctx,
            serde_json::from_value(json!({ "day": 42 })).unwrap(),
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Global,
                ..Default::default()
            },
        )
        .await
        .expect("write global variables");
    let tr2 = global_write
        .settings_revision_transition
        .expect("global variable write must return SettingsRevisionTransition");
    assert_eq!(tr2.previous, tr1.current);
    assert_ne!(tr2.previous, tr2.current);

    // 4. P1-R3-11: trigger_slash on historical floor returns authoritative committed_scopes + settings transition.
    let floor0_ctx = TavernChatContextDto {
        message_id: Some(0),
        swipe_id: Some(0),
        ..live_ctx.clone()
    };
    let slash_res = th
        .trigger_slash(
            &floor0_ctx,
            "/setvar key=floor_var ok | /setglobalvar key=g_slash 7",
        )
        .await
        .expect("trigger_slash historical floor + global");
    assert!(slash_res.committed_scopes.iter().any(|s| s.scope == "chat"
        && s.scope_key == "chat:stable-r3-inv:floor:0:0"
        && s.revision > 1));
    assert!(
        slash_res
            .committed_scopes
            .iter()
            .any(|s| s.scope == "global"
                && s.scope_key == "global"
                && s.variables.get("g_slash") == Some(&json!(7)))
    );
    assert!(slash_res.settings_revision_transition.is_some());

    // 5. P1-R3-12: get_or_create_chat_worldbook uses CreateOnly and preserves existing entries under concurrency.
    th.create_worldbook(
        "ExistingChatLore",
        vec![TavernLorebookEntryInputDto {
            uid: Some(1),
            comment: Some("Keep".into()),
            content: Some("Precious".into()),
            ..Default::default()
        }],
    )
    .await
    .unwrap();
    let (wb_a, wb_b) = tokio::join!(
        th.get_or_create_chat_worldbook(&live_ctx, Some("ExistingChatLore".to_string())),
        th.get_or_create_chat_worldbook(&live_ctx, Some("ExistingChatLore".to_string())),
    );
    assert_eq!(wb_a.unwrap(), "ExistingChatLore");
    assert_eq!(wb_b.unwrap(), "ExistingChatLore");
    let preserved = th
        .get_lorebook_entries("ExistingChatLore", None)
        .await
        .unwrap();
    assert_eq!(preserved.len(), 1);
    assert_eq!(preserved[0].content, "Precious");

    // 6. P1-R3-09: rename_scope_owner refuses silent overwrite when target owner already has scripts.
    let script_repo = SqliteScriptRepository::new(Arc::clone(&fixture.sqlite_library));
    let mk_rec = |owner: &str, id: &str| {
        serde_json::from_value::<ScriptRecord>(json!({
            "id": id,
            "scopeKind": "character",
            "ownerId": owner,
            "name": id,
            "enabled": true,
            "content": "1;",
            "updatedAtMs": 1_000
        }))
        .unwrap()
    };
    script_repo.upsert(mk_rec("OwnerA", "s1")).await.unwrap();
    script_repo.upsert(mk_rec("OwnerB", "s2")).await.unwrap();
    let rename_conflict = script_repo
        .rename_scope_owner(ScriptScopeKind::Character, "OwnerA", "OwnerB")
        .await
        .expect_err("renaming onto owner with existing scripts must fail with Conflict");
    assert!(matches!(rename_conflict, DomainError::Conflict(_)));
    assert_eq!(
        script_repo
            .list_by_scope(ScriptScopeKind::Character, "OwnerB")
            .await
            .unwrap()
            .len(),
        1
    );

    // 7. P2-R3-01: get_context_snapshot computes real character_regexes_enabled from settings.
    let snap_before_regex = th.get_context_snapshot(&live_ctx).await.unwrap();
    assert!(!snap_before_regex.character_regexes_enabled);
    let mut settings_doc = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap()
        .settings;
    settings_doc
        .object_entry(&["extension_settings"])
        .unwrap()
        .set(
            "character_allowed_regex",
            &json!([format!("{char_name}.png")]),
        );
    fixture
        .settings_repository
        .save_user_settings(settings_doc)
        .await
        .unwrap();
    let snap_after_regex = th.get_context_snapshot(&live_ctx).await.unwrap();
    assert!(snap_after_regex.character_regexes_enabled);

    // 8. P1-R3-10: Outbox recovery heals failed auxiliary character write on retry WITHOUT re-running EJS!
    struct FailOnceCharWriteRepo {
        inner: Arc<dyn CharacterRepository>,
        fail_remaining: AtomicUsize,
    }
    #[async_trait]
    impl CharacterRepository for FailOnceCharWriteRepo {
        async fn find_all(&self, shallow: bool) -> Result<Vec<Character>, DomainError> {
            self.inner.find_all(shallow).await
        }
        async fn find_by_name(&self, name: &str) -> Result<Character, DomainError> {
            self.inner.find_by_name(name).await
        }
        async fn find_shared_by_name(&self, name: &str) -> Result<Arc<Character>, DomainError> {
            self.inner.find_shared_by_name(name).await
        }
        async fn create_with_avatar(
            &self,
            name: &str,
            card_json: &str,
            avatar_path: Option<&std::path::Path>,
            crop: Option<tt_ports::avatar_images::ImageCrop>,
        ) -> Result<tt_ports::repositories::character_repository::CharacterCreateResult, DomainError>
        {
            self.inner
                .create_with_avatar(name, card_json, avatar_path, crop)
                .await
        }
        async fn read_character_card_json(&self, name: &str) -> Result<String, DomainError> {
            self.inner.read_character_card_json(name).await
        }
        async fn write_character_card_json(
            &self,
            name: &str,
            card_json: &str,
            avatar_path: Option<&std::path::Path>,
            crop: Option<tt_ports::avatar_images::ImageCrop>,
        ) -> Result<Character, DomainError> {
            if self.fail_remaining.load(Ordering::SeqCst) > 0 {
                self.fail_remaining.fetch_sub(1, Ordering::SeqCst);
                return Err(DomainError::InternalError(
                    "Simulated transient character card I/O failure".to_string(),
                ));
            }
            self.inner
                .write_character_card_json(name, card_json, avatar_path, crop)
                .await
        }
        async fn delete(&self, name: &str, delete_chats: bool) -> Result<(), DomainError> {
            self.inner.delete(name, delete_chats).await
        }
        async fn rename(&self, old_name: &str, new_name: &str) -> Result<Character, DomainError> {
            self.inner.rename(old_name, new_name).await
        }
        async fn duplicate(&self, name: &str) -> Result<Character, DomainError> {
            self.inner.duplicate(name).await
        }
        async fn import_character(
            &self,
            file_path: &std::path::Path,
            preserve_file_name: Option<String>,
        ) -> Result<Character, DomainError> {
            self.inner
                .import_character(file_path, preserve_file_name)
                .await
        }
        async fn replace_character(
            &self,
            file_path: &std::path::Path,
            name: &str,
            primary_lorebook: &str,
        ) -> Result<Character, DomainError> {
            self.inner
                .replace_character(file_path, name, primary_lorebook)
                .await
        }
        async fn export_character_png_bytes(
            &self,
            name: &str,
            character_card_json: &str,
        ) -> Result<Vec<u8>, DomainError> {
            self.inner
                .export_character_png_bytes(name, character_card_json)
                .await
        }
        async fn list_avatar_filenames(&self) -> Result<Vec<String>, DomainError> {
            self.inner.list_avatar_filenames().await
        }
        async fn get_character_chats(
            &self,
            name: &str,
            simple: bool,
        ) -> Result<Vec<tt_ports::repositories::character_repository::CharacterChat>, DomainError>
        {
            self.inner.get_character_chats(name, simple).await
        }
        async fn clear_cache(&self) -> Result<(), DomainError> {
            self.inner.clear_cache().await
        }
    }

    let flaky_char_repo: Arc<dyn CharacterRepository> = Arc::new(FailOnceCharWriteRepo {
        inner: fixture.character_repository.clone(),
        fail_remaining: AtomicUsize::new(1),
    });
    let flaky_tpl_svc =
        tt_application::services::prompt_template_service::PromptTemplateService::new(
            Arc::new(tt_adapter_prompt_template::QuickJsPromptTemplateEvaluator::new()),
            fixture.chat_state_service.clone(),
            fixture.world_info_repository.clone(),
            flaky_char_repo,
            fixture.chat_repository.clone(),
            fixture.chat_repository.clone(),
        )
        .with_context_repositories(
            fixture.preset_repository.clone(),
            fixture.settings_repository.clone(),
        );
    let aux_req = OutputSideEffectRequestDto {
        character_name: Some(char_name.to_string()),
        active_character_id: Some(char_name.to_string()),
        active_character_name: Some(char_name.to_string()),
        chat_file: Some(chat_file.to_string()),
        group_id: None,
        stable_chat_id: "stable-r3-inv".to_string(),
        message_index: 2,
        swipe_id: 0,
        content: "<% setvar('chat_once', (Number(getvar('chat_once') || 0)) + 1); setvar('char_once', (Number(getvar('char_once', { scope: 'character' }) || 0)) + 1, { scope: 'character' }); %>Recovered"
            .to_string(),
        parent_state_id: None,
        run_id: None,
        user_name: Some("User".to_string()),
        preset_name: None,
        active_world_books: Vec::new(),
        base_message_vars: None,
    };
    // First attempt: SQLite commits chat_once=1 with outbox, then simulated char write fails.
    assert!(
        flaky_tpl_svc
            .apply_output_side_effects(aux_req.clone())
            .await
            .is_err()
    );
    // Second attempt: recovers pending character outbox WITHOUT re-evaluating EJS (chat_once stays 1, char_once becomes 1).
    let recovered = flaky_tpl_svc
        .apply_output_side_effects(aux_req.clone())
        .await
        .expect("retry heals pending auxiliary outbox");
    assert!(recovered.applied);
    assert_eq!(recovered.next_variables.get("chat_once"), Some(&json!(1)));
    assert!(
        recovered
            .committed_scopes
            .iter()
            .any(|s| s.scope == "character" && s.variables.get("char_once") == Some(&json!(1)))
    );
    // Third attempt: fully drained -> pure idempotent no-op.
    let replayed = flaky_tpl_svc
        .apply_output_side_effects(aux_req)
        .await
        .expect("third call is pure idempotent no-op");
    assert!(!replayed.applied);
    assert!(replayed.committed_scopes.is_empty());
    let final_char_vars = th
        .get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Character,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(final_char_vars.variables.get("char_once"), Some(&json!(1)));
}

#[tokio::test]
async fn phase1_r4_remediation_invariants() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tt_adapter_storage_core::SqliteScriptRepository;
    use tt_application::services::agent_workspace_lifecycle_service::AgentWorkspaceLifecycleService;
    use tt_application::services::character_service::CharacterService;
    use tt_application::services::chat_history_coordinator::ChatHistoryCoordinator;
    use tt_application::services::script_service::ScriptService;
    use tt_contracts::tavern_helper::TavernGenerateConfigDto;
    use tt_domain::models::character::Character;
    use tt_domain::models::script::ScriptRecord;
    use tt_ports::repositories::script_repository::ScriptRepository;
    use tt_ports::repositories::settings_repository::SettingsRepository as _;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let recording_repo = Arc::new(RecordingChatCompletionRepo::new());
    let th = build_test_tavern_helper(&fixture, Arc::clone(&recording_repo));
    let secret_repo = Arc::new(SqliteSecretRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    save_openai_secret(&secret_repo, "sk-r4-test").await;

    let char_name = "R4Hero";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;
    let chat_file = "r4_invariants.jsonl";
    let mut chat = Chat::new("User", char_name);
    chat.file_name = Some(chat_file.to_string());
    chat.chat_metadata.integrity = Some("stable-r4-inv".to_string());
    chat.add_message(ChatMessage::user("User", "Floor 0 user"));
    chat.add_message(ChatMessage::character(char_name, "Tail swipe 0"));
    fixture.chat_repository.save(&chat).await.unwrap();

    let chat_ref = AgentChatRef::Character {
        character_id: char_name.to_string(),
        file_name: chat_file.to_string(),
    };
    let live_ctx = TavernChatContextDto {
        chat_ref: Some(chat_ref.clone()),
        stable_chat_id: Some("stable-r4-inv".to_string()),
        character_id: Some(char_name.to_string()),
        character_name: Some(char_name.to_string()),
        message_id: Some(1),
        swipe_id: Some(0),
        ..Default::default()
    };

    // 1. P1-R4-04: Real canonical camelCase JS IPC payload deserializes cleanly while duplicate fails.
    let canonical_opt: TavernVariableOptionDto = serde_json::from_value(json!({
        "scope": "script",
        "scriptScopeKind": "character",
        "scriptOwnerId": char_name,
        "scriptId": "s1",
        "expectedRevision": 2
    }))
    .expect("canonical camelCase IPC payload");
    assert_eq!(canonical_opt.scope, TavernVariableScopeDto::Script);
    assert!(
        serde_json::from_value::<TavernVariableOptionDto>(json!({
            "scope": "script",
            "scriptId": "s1",
            "script_id": "s1"
        }))
        .is_err()
    );

    // 2. P1-R4-06: Concurrent chat write between prepare_generate and commit_and_execute fails with Conflict.
    let prepared = th
        .prepare_generate(
            &live_ctx,
            TavernGenerateConfigDto {
                inline_preset: Some(json!({
                    "prompts": [{ "identifier": "main", "content": "<% setvar('gen_k', 'stale'); %>Hi" }],
                    "openai_max_context": 8192,
                    "openai_max_tokens": 256,
                })),
                ..Default::default()
            },
        )
        .await
        .expect("prepare_generate");
    th.replace_variables(
        &live_ctx,
        serde_json::from_value(json!({ "concurrent": "winner" })).unwrap(),
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Chat,
            ..Default::default()
        },
    )
    .await
    .expect("concurrent chat write while auth pending");
    let conflict_err = th
        .commit_and_execute_prepared_generation(prepared)
        .await
        .expect_err("commit after concurrent chat mutation must fail with Conflict");
    assert!(matches!(conflict_err, ApplicationError::Conflict(_)));
    let after_conflict = th
        .get_variables(
            &live_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        after_conflict.variables.get("concurrent"),
        Some(&json!("winner"))
    );
    assert!(after_conflict.variables.get("gen_k").is_none());

    // 3. P1-R4-07: New swipe (swipe_id == valid_swipes, NOT active swipe 0) must NOT broadcast live `chat:<id>`.
    let new_swipe_out = fixture
        .prompt_template_service
        .apply_output_side_effects(OutputSideEffectRequestDto {
            character_name: Some(char_name.to_string()),
            active_character_id: Some(char_name.to_string()),
            active_character_name: Some(char_name.to_string()),
            chat_file: Some(chat_file.to_string()),
            group_id: None,
            stable_chat_id: "stable-r4-inv".to_string(),
            message_index: 1,
            swipe_id: 1,
            content: "<% setvar('unactivated_swipe', true); %>Swipe 1".to_string(),
            parent_state_id: None,
            run_id: None,
            user_name: Some("User".to_string()),
            preset_name: None,
            active_world_books: Vec::new(),
            base_message_vars: None,
        })
        .await
        .expect("apply output side effects on newly appended swipe 1");
    assert!(
        new_swipe_out
            .committed_scopes
            .iter()
            .any(|s| s.scope == "chat" && s.scope_key == "chat:stable-r4-inv:floor:1:1"),
        "unactivated new swipe 1 must broadcast floor key, not live chat:<id>: {:?}",
        new_swipe_out.committed_scopes
    );

    // 4. P1-R4-08 (Slash): Multi `/setglobalvar` pipeline returns chained 2-step transitions & contiguous net A->C.
    let baseline_settings_rev = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap()
        .revision;
    let multi_slash = th
        .trigger_slash(&live_ctx, "/setglobalvar key=x 1 | /setglobalvar key=y 2")
        .await
        .expect("multi global var slash");
    assert_eq!(multi_slash.settings_revision_transitions.len(), 2);
    assert_eq!(
        multi_slash.settings_revision_transitions[0].previous,
        baseline_settings_rev
    );
    assert_eq!(
        multi_slash.settings_revision_transitions[0].current,
        multi_slash.settings_revision_transitions[1].previous
    );
    let merged = multi_slash
        .settings_revision_transition
        .expect("merged net transition");
    assert_eq!(merged.previous, baseline_settings_rev);
    assert_eq!(
        merged.current,
        multi_slash.settings_revision_transitions[1].current
    );

    // 5. P1-R4-08 (Outbox): Combined global + character output write recovers BOTH character var & settings transition on retry.
    struct FailOnceCharRepoR4 {
        inner: Arc<dyn CharacterRepository>,
        fail_remaining: AtomicUsize,
    }
    #[async_trait]
    impl CharacterRepository for FailOnceCharRepoR4 {
        async fn find_all(&self, shallow: bool) -> Result<Vec<Character>, DomainError> {
            self.inner.find_all(shallow).await
        }
        async fn find_by_name(&self, name: &str) -> Result<Character, DomainError> {
            self.inner.find_by_name(name).await
        }
        async fn find_shared_by_name(&self, name: &str) -> Result<Arc<Character>, DomainError> {
            self.inner.find_shared_by_name(name).await
        }
        async fn create_with_avatar(
            &self,
            name: &str,
            card_json: &str,
            avatar_path: Option<&std::path::Path>,
            crop: Option<tt_ports::avatar_images::ImageCrop>,
        ) -> Result<tt_ports::repositories::character_repository::CharacterCreateResult, DomainError>
        {
            self.inner
                .create_with_avatar(name, card_json, avatar_path, crop)
                .await
        }
        async fn read_character_card_json(&self, name: &str) -> Result<String, DomainError> {
            self.inner.read_character_card_json(name).await
        }
        async fn write_character_card_json(
            &self,
            name: &str,
            card_json: &str,
            avatar_path: Option<&std::path::Path>,
            crop: Option<tt_ports::avatar_images::ImageCrop>,
        ) -> Result<Character, DomainError> {
            if self.fail_remaining.load(Ordering::SeqCst) > 0 {
                self.fail_remaining.fetch_sub(1, Ordering::SeqCst);
                return Err(DomainError::InternalError("Transient card I/O fail".into()));
            }
            self.inner
                .write_character_card_json(name, card_json, avatar_path, crop)
                .await
        }
        async fn delete(&self, name: &str, delete_chats: bool) -> Result<(), DomainError> {
            self.inner.delete(name, delete_chats).await
        }
        async fn rename(&self, old_name: &str, new_name: &str) -> Result<Character, DomainError> {
            self.inner.rename(old_name, new_name).await
        }
        async fn duplicate(&self, name: &str) -> Result<Character, DomainError> {
            self.inner.duplicate(name).await
        }
        async fn import_character(
            &self,
            file_path: &std::path::Path,
            preserve_file_name: Option<String>,
        ) -> Result<Character, DomainError> {
            self.inner
                .import_character(file_path, preserve_file_name)
                .await
        }
        async fn replace_character(
            &self,
            file_path: &std::path::Path,
            name: &str,
            primary_lorebook: &str,
        ) -> Result<Character, DomainError> {
            self.inner
                .replace_character(file_path, name, primary_lorebook)
                .await
        }
        async fn export_character_png_bytes(
            &self,
            name: &str,
            character_card_json: &str,
        ) -> Result<Vec<u8>, DomainError> {
            self.inner
                .export_character_png_bytes(name, character_card_json)
                .await
        }
        async fn list_avatar_filenames(&self) -> Result<Vec<String>, DomainError> {
            self.inner.list_avatar_filenames().await
        }
        async fn get_character_chats(
            &self,
            name: &str,
            simple: bool,
        ) -> Result<Vec<tt_ports::repositories::character_repository::CharacterChat>, DomainError>
        {
            self.inner.get_character_chats(name, simple).await
        }
        async fn clear_cache(&self) -> Result<(), DomainError> {
            self.inner.clear_cache().await
        }
    }

    let rev_before_outbox = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap()
        .revision;
    let flaky_tpl = tt_application::services::prompt_template_service::PromptTemplateService::new(
        Arc::new(tt_adapter_prompt_template::QuickJsPromptTemplateEvaluator::new()),
        fixture.chat_state_service.clone(),
        fixture.world_info_repository.clone(),
        Arc::new(FailOnceCharRepoR4 {
            inner: fixture.character_repository.clone(),
            fail_remaining: AtomicUsize::new(1),
        }),
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    )
    .with_context_repositories(
        fixture.preset_repository.clone(),
        fixture.settings_repository.clone(),
    );
    let outbox_req = OutputSideEffectRequestDto {
        character_name: Some(char_name.to_string()),
        active_character_id: Some(char_name.to_string()),
        active_character_name: Some(char_name.to_string()),
        chat_file: Some(chat_file.to_string()),
        group_id: None,
        stable_chat_id: "stable-r4-inv".to_string(),
        message_index: 0,
        swipe_id: 0,
        content: "<% setvar('g_outbox', 99, { scope: 'global' }); setvar('c_outbox', 7, { scope: 'character' }); %>Both"
            .to_string(),
        parent_state_id: None,
        run_id: None,
        user_name: Some("User".to_string()),
        preset_name: None,
        active_world_books: Vec::new(),
        base_message_vars: None,
    };
    assert!(
        flaky_tpl
            .apply_output_side_effects(outbox_req.clone())
            .await
            .is_err()
    );
    let recovered = flaky_tpl
        .apply_output_side_effects(outbox_req)
        .await
        .expect("outbox retry recovers character + settings transition");
    assert!(recovered.applied);
    let recovered_tr = recovered
        .settings_revision_transition
        .expect("outbox retry MUST re-deliver committed settings_revision_transition");
    assert_eq!(recovered_tr.previous, rev_before_outbox);
    assert_ne!(recovered_tr.previous, recovered_tr.current);
    assert_eq!(
        recovered
            .next_global_variables
            .as_ref()
            .and_then(|g| g.get("g_outbox")),
        Some(&json!(99))
    );

    // 6. P1-R4-10: CharacterService::rename_character fails fast BEFORE mutating asset when target has scripts.
    let script_repo: Arc<dyn ScriptRepository> = Arc::new(SqliteScriptRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    let script_svc = Arc::new(ScriptService::new(
        Arc::clone(&script_repo),
        fixture.character_repository.clone(),
        fixture.preset_repository.clone(),
    ));
    let chat_coord = Arc::new(ChatHistoryCoordinator::new(
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    ));
    let lifecycle_svc = Arc::new(AgentWorkspaceLifecycleService::new(
        Arc::new(tt_adapter_storage_userdata::SqliteAgentRepository::new(
            Arc::clone(&fixture.sqlite_library),
            temp.path().to_path_buf(),
        )),
        fixture.service.clone(),
        Arc::new(tokio::sync::Mutex::new(())),
    ));
    let char_svc = CharacterService::new(
        fixture.character_repository.clone(),
        fixture.chat_repository.clone(),
        fixture.world_info_repository.clone(),
        lifecycle_svc,
        chat_coord,
    )
    .with_script_service(Arc::clone(&script_svc));

    let src_char = "RenameSourceR4";
    let dst_char = "RenameConflictTargetR4";
    save_test_character(&fixture.character_repository, src_char, "", json!({})).await;
    script_repo
        .upsert(
            serde_json::from_value::<ScriptRecord>(json!({
                "id": "existing-dst",
                "scopeKind": "character",
                "ownerId": dst_char,
                "name": "Existing",
                "enabled": true,
                "content": "1;",
                "updatedAtMs": 1_000
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let rename_err = char_svc
        .rename_character(tt_application::dto::character_dto::RenameCharacterDto {
            old_name: src_char.to_string(),
            new_name: dst_char.to_string(),
        })
        .await
        .expect_err("renaming character onto target with existing scripts must fail with Conflict");
    assert!(matches!(rename_err, ApplicationError::Conflict(_)));
    // Source character MUST remain intact on disk/SQLite!
    assert!(
        fixture
            .character_repository
            .find_by_name(src_char)
            .await
            .is_ok()
    );

    // 7. P1-R4-11: trigger_slash_with_authorizer authorizes the EXACT prepared DTO BEFORE committing mutations.
    let mut saw_prepared_prompt = false;
    let denied = th
        .trigger_slash_with_authorizer(&live_ctx, "/gen Write a poem", |dto| {
            let has_user_input = dto
                .payload
                .get("messages")
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().any(|m| m.to_string().contains("Write a poem")));
            saw_prepared_prompt = has_user_input;
            async {
                Err(ApplicationError::ValidationError(
                    "User denied endpoint access".to_string(),
                ))
            }
        })
        .await;
    assert!(denied.is_err());
    assert!(
        saw_prepared_prompt,
        "authorizer must receive the exact prepared generation DTO (not a separate raw probe)"
    );
}

#[tokio::test]
async fn phase1_r5_remediation_invariants() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tt_adapter_storage_core::SqliteScriptRepository;
    use tt_application::services::agent_workspace_lifecycle_service::AgentWorkspaceLifecycleService;
    use tt_application::services::character_service::CharacterService;
    use tt_application::services::chat_history_coordinator::ChatHistoryCoordinator;
    use tt_application::services::script_service::ScriptService;
    use tt_contracts::tavern_helper::TavernGenerateConfigDto;
    use tt_domain::json_document::JsonDocument;
    use tt_domain::models::preset::PresetType;
    use tt_domain::models::script::{ScriptRecord, ScriptScopeKind};
    use tt_ports::repositories::preset_repository::PresetRepository;
    use tt_ports::repositories::script_repository::ScriptRepository;
    use tt_ports::repositories::settings_repository::SettingsRepository as _;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let recording_repo = Arc::new(RecordingChatCompletionRepo::new());
    let th = build_test_tavern_helper(&fixture, Arc::clone(&recording_repo));
    let secret_repo = Arc::new(SqliteSecretRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    save_openai_secret(&secret_repo, "sk-r5-test").await;

    // 1. P1-R5-02 (Rust): Standalone `swipe_id` on an empty chat MUST be rejected.
    let empty_char = "EmptyChatCharR5";
    save_test_character(&fixture.character_repository, empty_char, "", json!({})).await;
    let empty_chat_file = "empty_r5.jsonl";
    let mut empty_chat = Chat::new("User", empty_char);
    empty_chat.file_name = Some(empty_chat_file.to_string());
    empty_chat.chat_metadata.integrity = Some("stable-empty-r5".to_string());
    fixture.chat_repository.save(&empty_chat).await.unwrap();
    let empty_ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: empty_char.to_string(),
            file_name: empty_chat_file.to_string(),
        }),
        stable_chat_id: Some("stable-empty-r5".to_string()),
        character_id: Some(empty_char.to_string()),
        character_name: Some(empty_char.to_string()),
        ..Default::default()
    };
    let swipe_oob = th
        .get_variables(
            &empty_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                swipe_id: Some(3),
                ..Default::default()
            },
        )
        .await;
    assert!(
        swipe_oob.is_err(),
        "standalone swipe_id on empty chat MUST fail validation"
    );

    // 2. P1-R5-03 (Rust atomic foreign data guard): Unprivileged sandbox writing back sanitized
    // script tree MUST NOT wipe sibling script's persisted private `data_json` in SQLite.
    let script_repo: Arc<dyn ScriptRepository> = Arc::new(SqliteScriptRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    let script_svc = Arc::new(ScriptService::new(
        Arc::clone(&script_repo),
        fixture.character_repository.clone(),
        fixture.preset_repository.clone(),
    ));
    let sibling_owner = "SiblingGuardHeroR5";
    save_test_character(&fixture.character_repository, sibling_owner, "", json!({})).await;
    let script_a: ScriptRecord = serde_json::from_value(json!({
        "id": "script-a",
        "scopeKind": "character",
        "ownerId": sibling_owner,
        "name": "Script A",
        "enabled": true,
        "content": "console.log('a');",
        "data": { "progress": 42, "secret": "keep-me" },
        "updatedAtMs": 1_000
    }))
    .unwrap();
    let script_b: ScriptRecord = serde_json::from_value(json!({
        "id": "script-b",
        "scopeKind": "character",
        "ownerId": sibling_owner,
        "name": "Script B",
        "enabled": true,
        "content": "console.log('b');",
        "data": { "mine": 1 },
        "updatedAtMs": 1_000
    }))
    .unwrap();
    script_svc
        .replace_scope_scripts(
            ScriptScopeKind::Character,
            sibling_owner,
            vec![script_a.clone(), script_b.clone()],
        )
        .await
        .unwrap();

    // Script B receives sanitized tree (Script A has `data: {}`), updates its own name/data,
    // and writes back with `preserve_foreign_data_except_script_id = Some("script-b")`.
    let mut sanitized_a = script_a.clone();
    sanitized_a.data.clear();
    let mut updated_b = script_b.clone();
    updated_b.name = "Script B Renamed".to_string();
    updated_b.data.insert("mine".to_string(), json!(2));
    script_svc
        .replace_scope_scripts_with_data_guard(
            ScriptScopeKind::Character,
            sibling_owner,
            vec![sanitized_a, updated_b],
            Some("script-b"),
        )
        .await
        .unwrap();
    let persisted = script_svc
        .list_scope_scripts(ScriptScopeKind::Character, sibling_owner)
        .await
        .unwrap();
    let persisted_a = persisted.iter().find(|s| s.id == "script-a").unwrap();
    let persisted_b = persisted.iter().find(|s| s.id == "script-b").unwrap();
    assert_eq!(persisted_a.data.get("progress"), Some(&json!(42)));
    assert_eq!(persisted_a.data.get("secret"), Some(&json!("keep-me")));
    assert_eq!(persisted_b.name, "Script B Renamed");
    assert_eq!(persisted_b.data.get("mine"), Some(&json!(2)));

    // 3. P1-R5-05A: Without explicit `stableChatId`, `replace_variables` and `prepare_generate`
    // MUST resolve the exact same authoritative chat identity (`chat_metadata.integrity`) so
    // concurrent variable writes during authorization trigger `Conflict`.
    let no_stable_char = "NoStableHeroR5";
    save_test_character(
        &fixture.character_repository,
        no_stable_char,
        "<% setvar('chat_turn', 1); %>",
        json!({}),
    )
    .await;
    let no_stable_file = "no_stable_r5.jsonl";
    let mut no_stable_chat = Chat::new("User", no_stable_char);
    no_stable_chat.file_name = Some(no_stable_file.to_string());
    no_stable_chat.chat_metadata.integrity = Some("integrity-r5-shared".to_string());
    no_stable_chat.add_message(ChatMessage::user("User", "Start"));
    no_stable_chat.add_message(ChatMessage::character(no_stable_char, "Reply"));
    fixture.chat_repository.save(&no_stable_chat).await.unwrap();
    let no_stable_ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: no_stable_char.to_string(),
            file_name: no_stable_file.to_string(),
        }),
        stable_chat_id: None, // Explicitly omitted!
        character_id: Some(no_stable_char.to_string()),
        character_name: Some(no_stable_char.to_string()),
        ..Default::default()
    };
    let prepared_no_stable = th
        .prepare_generate(
            &no_stable_ctx,
            TavernGenerateConfigDto {
                inline_preset: Some(json!({
                    "prompts": [{ "identifier": "main", "content": "<% setvar('chat_turn', 1); %>Continue" }],
                    "openai_max_context": 8192,
                    "openai_max_tokens": 256,
                })),
                ..Default::default()
            },
        )
        .await
        .expect("prepare_generate without explicit stableChatId");
    // Intervening chat variable write ALSO omits `stable_chat_id`!
    let mut concurrent_chat_vars = serde_json::Map::new();
    concurrent_chat_vars.insert("chat_turn".to_string(), json!(999));
    let chat_write_res = th
        .replace_variables(
            &no_stable_ctx,
            concurrent_chat_vars,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(chat_write_res.scope_key, "chat:integrity-r5-shared");
    let conflict = th
        .commit_and_execute_prepared_generation(prepared_no_stable)
        .await
        .expect_err(
            "stale prepared generation MUST conflict when concurrent write omitted stableChatId",
        );
    assert!(matches!(conflict, ApplicationError::Conflict(_)));

    // 4. P1-R5-05B: Active default preset from `oai_settings.preset_settings_openai` is resolved
    // identically by `apply_output_side_effects` pre-lock/load AND `TavernHelperService`.
    let active_preset = "ActivePresetR5";
    fixture
        .preset_repository
        .save_preset(
            active_preset,
            &PresetType::OpenAI,
            JsonDocument::parse(
                &serde_json::to_vec(&json!({
                    "name": active_preset,
                    "extensions": { "tavern_helper": { "variables": { "p_init": 1 } } }
                }))
                .unwrap(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let mut stored_settings = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap();
    stored_settings
        .settings
        .object_entry(&["oai_settings"])
        .unwrap()
        .set("preset_settings_openai", &json!(active_preset));
    fixture
        .settings_repository
        .save_user_settings(stored_settings.settings)
        .await
        .unwrap();
    let preset_read = th
        .get_variables(
            &no_stable_ctx, // preset_name is None!
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Preset,
                ..Default::default()
            },
        )
        .await
        .expect(
            "preset scope should resolve active preset from oai_settings.preset_settings_openai",
        );
    assert_eq!(preset_read.scope_key, format!("preset:{active_preset}"));
    assert_eq!(preset_read.variables.get("p_init"), Some(&json!(1)));

    // 5. P1-R5-06: 3-scope outbox (Global + Character + Preset) where Character succeeds on attempt 1
    // and Preset fails on attempt 1, followed by an intervening global write before retry:
    // retry MUST still recover `settings_revision_transition` AND return authoritative latest globals!
    struct FailFirstSavePresetRepo {
        inner: Arc<dyn PresetRepository>,
        remaining_failures: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl PresetRepository for FailFirstSavePresetRepo {
        async fn save_preset(
            &self,
            name: &str,
            preset_type: &PresetType,
            preset: JsonDocument,
        ) -> Result<(), tt_domain::errors::DomainError> {
            if self
                .remaining_failures
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(tt_domain::errors::DomainError::InternalError(
                    "simulated preset save failure after character succeeded".to_string(),
                ));
            }
            self.inner.save_preset(name, preset_type, preset).await
        }
        async fn delete_preset(
            &self,
            name: &str,
            preset_type: &PresetType,
        ) -> Result<(), tt_domain::errors::DomainError> {
            self.inner.delete_preset(name, preset_type).await
        }
        async fn preset_exists(
            &self,
            name: &str,
            preset_type: &PresetType,
        ) -> Result<bool, tt_domain::errors::DomainError> {
            self.inner.preset_exists(name, preset_type).await
        }
        async fn get_preset(
            &self,
            name: &str,
            preset_type: &PresetType,
        ) -> Result<Option<JsonDocument>, tt_domain::errors::DomainError> {
            self.inner.get_preset(name, preset_type).await
        }
        async fn get_default_preset(
            &self,
            name: &str,
            preset_type: &PresetType,
        ) -> Result<Option<JsonDocument>, tt_domain::errors::DomainError> {
            self.inner.get_default_preset(name, preset_type).await
        }
    }

    let flaky_preset_repo: Arc<dyn PresetRepository> = Arc::new(FailFirstSavePresetRepo {
        inner: fixture.preset_repository.clone(),
        remaining_failures: AtomicUsize::new(1),
    });
    let flaky_tpl = tt_application::services::prompt_template_service::PromptTemplateService::new(
        Arc::new(tt_adapter_prompt_template::QuickJsPromptTemplateEvaluator::new()),
        fixture.chat_state_service.clone(),
        fixture.world_info_repository.clone(),
        fixture.character_repository.clone(),
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    )
    .with_context_repositories(flaky_preset_repo, fixture.settings_repository.clone());

    let rev_before_3scope = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap()
        .revision;
    let outbox_3scope_req = OutputSideEffectRequestDto {
        character_name: Some(no_stable_char.to_string()),
        active_character_id: Some(no_stable_char.to_string()),
        active_character_name: Some(no_stable_char.to_string()),
        chat_file: Some(no_stable_file.to_string()),
        group_id: None,
        stable_chat_id: "integrity-r5-shared".to_string(),
        message_index: 1,
        swipe_id: 0,
        parent_state_id: None,
        run_id: None,
        content: "<% setvar('g_3scope', 10, { scope: 'global' }); setvar('c_3scope', 20, { scope: 'character' }); setvar('p_3scope', 30, { scope: 'preset' }); %>3-scope outbox".to_string(),
        user_name: Some("User".to_string()),
        preset_name: None, // Also proves P1-R5-05B active preset resolution in apply_output_side_effects!
        active_world_books: Vec::new(),
        base_message_vars: None,
    };
    assert!(
        flaky_tpl
            .apply_output_side_effects(outbox_3scope_req.clone())
            .await
            .is_err(),
        "attempt 1 must fail on preset AFTER character already succeeded and rewrote pending_aux_json"
    );

    // Intervening global write occurs BEFORE retry!
    let mut extra_global = serde_json::Map::new();
    extra_global.insert("g_intervening".to_string(), json!(777));
    th.insert_or_assign_variables(
        &no_stable_ctx,
        extra_global,
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Global,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let rev_after_intervening = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap()
        .revision;

    let recovered = flaky_tpl
        .apply_output_side_effects(outbox_3scope_req)
        .await
        .expect(
            "attempt 2 must drain remaining preset + recover transition & authoritative globals",
        );
    assert!(recovered.applied);
    let tr = recovered
        .settings_revision_transition
        .expect("3-scope partial outbox retry MUST NOT lose settings_revision_transition");
    assert_eq!(tr.previous, rev_before_3scope);
    assert_eq!(tr.current, rev_after_intervening);
    let rec_globals = recovered
        .next_global_variables
        .as_ref()
        .expect("must return authoritative current globals");
    assert_eq!(rec_globals.get("g_3scope"), Some(&json!(10)));
    assert_eq!(
        rec_globals.get("g_intervening"),
        Some(&json!(777)),
        "recovered globals MUST reflect latest authoritative SQLite globals, never stale pre-intervening snapshot"
    );
    let preset_after = th
        .get_variables(
            &no_stable_ctx,
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Preset,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(preset_after.variables.get("p_3scope"), Some(&json!(30)));

    // 6. P1-R5-07: CharacterService::replace_character failure MUST NOT permanently delete
    // original scripts/approvals/data/seed state; valid replace MUST still wipe old approvals.
    let chat_coord = Arc::new(ChatHistoryCoordinator::new(
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    ));
    let lifecycle_svc = Arc::new(AgentWorkspaceLifecycleService::new(
        Arc::new(tt_adapter_storage_userdata::SqliteAgentRepository::new(
            Arc::clone(&fixture.sqlite_library),
            temp.path().to_path_buf(),
        )),
        fixture.service.clone(),
        Arc::new(tokio::sync::Mutex::new(())),
    ));
    let char_svc = CharacterService::new(
        fixture.character_repository.clone(),
        fixture.chat_repository.clone(),
        fixture.world_info_repository.clone(),
        lifecycle_svc,
        chat_coord,
    )
    .with_script_service(Arc::clone(&script_svc));

    let rep_char = "ReplaceSafeHeroR5";
    save_test_character(&fixture.character_repository, rep_char, "", json!({})).await;
    let orig_script: ScriptRecord = serde_json::from_value(json!({
        "id": "keep-safe-1",
        "scopeKind": "character",
        "ownerId": rep_char,
        "name": "Approved Script",
        "enabled": true,
        "content": "console.log('trusted');",
        "data": { "progress": 88 },
        "updatedAtMs": 1_000
    }))
    .unwrap();
    let saved_orig = script_svc.upsert_script(orig_script).await.unwrap();
    let orig_key = saved_orig.key().unwrap();
    script_svc
        .approve_script(&orig_key, &saved_orig.content_sha256)
        .await
        .unwrap();

    // Attempt replacement with a nonexistent file -> MUST fail AND restore all original scripts!
    let missing_file = temp.path().join("does-not-exist-r5.json");
    let failed_rep = char_svc
        .replace_character(tt_application::dto::character_dto::ReplaceCharacterDto {
            name: rep_char.to_string(),
            file_path: missing_file.to_string_lossy().into_owned(),
        })
        .await;
    assert!(failed_rep.is_err());
    let after_failed = script_svc
        .list_scope_scripts(ScriptScopeKind::Character, rep_char)
        .await
        .unwrap();
    assert_eq!(after_failed.len(), 1);
    assert_eq!(after_failed[0].id, "keep-safe-1");
    assert_eq!(
        after_failed[0].approved_sha256.as_deref(),
        Some(saved_orig.content_sha256.as_str()),
        "failed replace_character MUST restore prior approval intact"
    );
    assert_eq!(after_failed[0].data.get("progress"), Some(&json!(88)));
    assert!(
        script_repo
            .is_scope_seeded(ScriptScopeKind::Character, rep_char)
            .await
            .unwrap()
    );

    // Now perform a VALID replacement with a JSON card carrying the same script id & content ->
    // old approval MUST be wiped (fail-closed: new character cannot inherit old approval!).
    let valid_card_path = temp.path().join("valid-replace-r5.json");
    std::fs::write(
        &valid_card_path,
        serde_json::to_vec(&json!({
            "spec": "chara_card_v2",
            "spec_version": "2.0",
            "data": {
                "name": rep_char,
                "description": "Replaced character",
                "extensions": {
                    "tavern_helper": {
                        "scripts": [{
                            "id": "keep-safe-1",
                            "name": "Approved Script",
                            "enabled": true,
                            "content": "console.log('trusted');"
                        }]
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    char_svc
        .replace_character(tt_application::dto::character_dto::ReplaceCharacterDto {
            name: rep_char.to_string(),
            file_path: valid_card_path.to_string_lossy().into_owned(),
        })
        .await
        .expect("valid replace_character should succeed");
    let after_valid = script_svc
        .list_scope_scripts(ScriptScopeKind::Character, rep_char)
        .await
        .unwrap();
    assert_eq!(after_valid.len(), 1);
    assert_eq!(
        after_valid[0].approved_sha256, None,
        "valid replace_character MUST NOT inherit prior script approval"
    );

    // 7. P1-R4-11: `/genraw` MUST also authorize the exact prepared DTO and abort when denied.
    let mut saw_genraw_prompt = false;
    let genraw_denied = th
        .trigger_slash_with_authorizer(&no_stable_ctx, "/genraw Raw prompt check", |dto| {
            let has_raw_prompt = dto
                .payload
                .get("messages")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .any(|m| m.to_string().contains("Raw prompt check"))
                });
            saw_genraw_prompt = has_raw_prompt;
            async {
                Err(ApplicationError::ValidationError(
                    "User denied /genraw endpoint access".to_string(),
                ))
            }
        })
        .await;
    assert!(genraw_denied.is_err());
    assert!(
        saw_genraw_prompt,
        "/genraw authorizer must receive the exact prepared generation DTO"
    );
}

#[tokio::test]
async fn phase1_r6_remediation_invariants() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tt_adapter_storage_core::SqliteScriptRepository;
    use tt_application::services::agent_workspace_lifecycle_service::AgentWorkspaceLifecycleService;
    use tt_application::services::character_service::CharacterService;
    use tt_application::services::chat_history_coordinator::ChatHistoryCoordinator;
    use tt_application::services::script_service::ScriptService;
    use tt_contracts::tavern_helper::TavernGenerateConfigDto;
    use tt_domain::json_document::JsonDocument;
    use tt_domain::models::preset::PresetType;
    use tt_domain::models::script::{ScriptRecord, ScriptScopeKind};
    use tt_ports::repositories::preset_repository::PresetRepository;
    use tt_ports::repositories::script_repository::ScriptRepository;
    use tt_ports::repositories::settings_repository::SettingsRepository as _;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let recording_repo = Arc::new(RecordingChatCompletionRepo::new());
    let th = build_test_tavern_helper(&fixture, Arc::clone(&recording_repo));
    let secret_repo = Arc::new(SqliteSecretRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    save_openai_secret(&secret_repo, "sk-r6-test").await;

    let script_repo: Arc<dyn ScriptRepository> = Arc::new(SqliteScriptRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    let script_svc = Arc::new(ScriptService::new(
        Arc::clone(&script_repo),
        fixture.character_repository.clone(),
        fixture.preset_repository.clone(),
    ));

    // 1. P1-R6-03: Unprivileged stale script tree writeback MUST abort with Conflict instead of
    // deleting concurrently added Script C, and corrupt persisted sibling `data_json` MUST abort
    // instead of being silently replaced with `{}`.
    let guard_owner = "R6GuardOwner";
    save_test_character(&fixture.character_repository, guard_owner, "", json!({})).await;
    let mk_script = |id: &str, data: Value| -> ScriptRecord {
        serde_json::from_value(json!({
            "id": id,
            "scopeKind": "character",
            "ownerId": guard_owner,
            "name": id,
            "enabled": true,
            "content": format!("console.log('{id}');"),
            "data": data,
            "updatedAtMs": 1_000
        }))
        .unwrap()
    };
    let s_a = mk_script("s-a", json!({ "a": 1 }));
    let s_b = mk_script("s-b", json!({ "b": 2 }));
    let s_c = mk_script("s-c", json!({ "progress": 999 }));
    script_svc
        .replace_scope_scripts(
            ScriptScopeKind::Character,
            guard_owner,
            vec![s_a.clone(), s_b.clone(), s_c.clone()],
        )
        .await
        .unwrap();
    // Stale tree from Script B omits concurrently added Script C -> MUST fail with Conflict!
    let stale_err = script_svc
        .replace_scope_scripts_with_data_guard(
            ScriptScopeKind::Character,
            guard_owner,
            vec![
                mk_script("s-a", json!({})),
                mk_script("s-b", json!({ "b": 3 })),
            ],
            Some("s-b"),
        )
        .await
        .expect_err("stale unprivileged tree omitting sibling Script C MUST conflict");
    assert!(matches!(stale_err, ApplicationError::Conflict(_)));
    let after_conflict = script_svc
        .list_scope_scripts(ScriptScopeKind::Character, guard_owner)
        .await
        .unwrap();
    assert_eq!(after_conflict.len(), 3);
    assert_eq!(
        after_conflict
            .iter()
            .find(|s| s.id == "s-c")
            .unwrap()
            .data
            .get("progress"),
        Some(&json!(999))
    );
    // Corrupt persisted `data_json` on sibling `s-a` -> MUST abort with ValidationError/InvalidData!
    fixture
        .sqlite_library
        .write_async({
            let owner = guard_owner.to_string();
            move |conn| {
                conn.execute(
                    "UPDATE scripts SET data_json = '{corrupt' WHERE scope_kind = 'character' AND owner_id = ?1 AND id = 's-a'",
                    [owner],
                )
                .unwrap();
                Ok(())
            }
        })
        .await
        .unwrap();
    let corrupt_err = script_svc
        .replace_scope_scripts_with_data_guard(
            ScriptScopeKind::Character,
            guard_owner,
            vec![
                mk_script("s-a", json!({})),
                mk_script("s-b", json!({ "b": 4 })),
                mk_script("s-c", json!({})),
            ],
            Some("s-b"),
        )
        .await
        .expect_err(
            "corrupt persisted sibling data_json MUST abort tx instead of overwriting with {}",
        );
    assert!(matches!(corrupt_err, ApplicationError::ValidationError(_)));

    // 2. P1-R6-04: Blank/whitespace `stableChatId` in `apply_output_side_effects` resolves ONCE to
    // authoritative `chat_metadata.integrity` for workspace, idempotency, lock, and scope keys.
    let ws_char = "R6WhitespaceHero";
    save_test_character(&fixture.character_repository, ws_char, "", json!({})).await;
    let ws_file = "ws_r6.jsonl";
    let mut ws_chat = Chat::new("User", ws_char);
    ws_chat.file_name = Some(ws_file.to_string());
    ws_chat.chat_metadata.integrity = Some("integrity-r6-ws".to_string());
    ws_chat.add_message(ChatMessage::user("User", "Hello"));
    ws_chat.add_message(ChatMessage::character(ws_char, "World"));
    fixture.chat_repository.save(&ws_chat).await.unwrap();
    let tpl_svc = tt_application::services::prompt_template_service::PromptTemplateService::new(
        Arc::new(tt_adapter_prompt_template::QuickJsPromptTemplateEvaluator::new()),
        fixture.chat_state_service.clone(),
        fixture.world_info_repository.clone(),
        fixture.character_repository.clone(),
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    )
    .with_context_repositories(
        fixture.preset_repository.clone(),
        fixture.settings_repository.clone(),
    );
    let blank_stable_res = tpl_svc
        .apply_output_side_effects(OutputSideEffectRequestDto {
            character_name: Some(ws_char.to_string()),
            active_character_id: Some(ws_char.to_string()),
            active_character_name: Some(ws_char.to_string()),
            chat_file: Some(ws_file.to_string()),
            group_id: None,
            stable_chat_id: "   ".to_string(),
            message_index: 1,
            swipe_id: 0,
            parent_state_id: None,
            run_id: None,
            content: "<% setvar('ws_key', 'unified'); %>Unified".to_string(),
            user_name: Some("User".to_string()),
            preset_name: None,
            active_world_books: Vec::new(),
            base_message_vars: None,
        })
        .await
        .expect("blank stableChatId must resolve to integrity-r6-ws");
    assert!(blank_stable_res.applied);
    assert!(
        blank_stable_res
            .committed_scopes
            .iter()
            .any(|s| s.scope_key == "chat:integrity-r6-ws"),
        "committed scope key must use authoritative integrity-r6-ws"
    );
    // Verify state was committed under the authoritative workspace (`integrity-r6-ws`), not empty `""`!
    let read_back_ws = th
        .get_variables(
            &TavernChatContextDto {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: ws_char.to_string(),
                    file_name: ws_file.to_string(),
                }),
                stable_chat_id: Some("integrity-r6-ws".to_string()),
                ..Default::default()
            },
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Chat,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        read_back_ws.variables.get("ws_key"),
        Some(&json!("unified"))
    );

    // 3. P1-R6-05: Group chat with ONLY `activeCharacterName` resolves speaker lock stem, AND
    // frozen `Default` preset stays `Default` even if active preset switches to `CustomR6`!
    let group_speaker = "GroupAliceR6";
    save_test_character(&fixture.character_repository, group_speaker, "", json!({})).await;
    let (grp_chat_key, grp_char_stem, grp_preset) = fixture
        .context_compiler
        .resolve_compile_scope_lock_identities(
            &AgentChatRef::Group {
                chat_id: "grp-r6-1".to_string(),
            },
            None,
            None,
            Some(group_speaker),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(grp_chat_key, "grp-r6-1");
    assert_eq!(grp_char_stem.as_deref(), Some(group_speaker));
    assert_eq!(grp_preset.as_deref(), Some("Default"));

    // Save a custom preset and switch settings AFTER pre-lock resolved `Default`:
    // compiling with frozen `preset_name: Some("Default")` MUST stay `Default` (never re-read CustomR6!).
    fixture
        .preset_repository
        .save_preset(
            "CustomR6",
            &PresetType::OpenAI,
            JsonDocument::parse(
                &serde_json::to_vec(&json!({
                    "name": "CustomR6",
                    "prompts": [{ "identifier": "main", "content": "CUSTOM_SENTINEL_R6" }],
                    "openai_max_context": 8192,
                    "openai_max_tokens": 256
                }))
                .unwrap(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let mut s_doc = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap();
    s_doc
        .settings
        .object_entry(&["oai_settings"])
        .unwrap()
        .set("preset_settings_openai", &json!("CustomR6"));
    fixture
        .settings_repository
        .save_user_settings(s_doc.settings)
        .await
        .unwrap();
    let compiled_default = fixture
        .context_compiler
        .compile_chat_context(CompileChatContextRequest {
            chat_ref: AgentChatRef::Character {
                character_id: ws_char.to_string(),
                file_name: ws_file.to_string(),
            },
            stable_chat_id: "integrity-r6-ws".to_string(),
            generation_type: "normal".to_string(),
            preset_name: Some("Default".to_string()),
            inline_preset: None,
            connection_ref: None,
            model_id: None,
            user_name: Some("User".to_string()),
            persona_description: None,
            extra_world_books: Vec::new(),
            compilation_mode: tt_contracts::context_compiler::CompilationMode::Standard,
            read_only_preview: true,
            agent_system_prompt: None,
            agent_task_prompt: None,
            cache_scope_suffix: None,
            up_to_message_count: None,
            world_info_budget_pct: None,
            world_info_hard_token_cap: None,
            include_world_info: false,
            evaluate_ejs: false,
            extension_prompts: Vec::new(),
            active_character_name: None,
            group_member_names: Vec::new(),
            quiet_prompt: None,
            quiet_image: None,
            impersonate_prompt: None,
            continue_mode: false,
            character_id: Some(ws_char.to_string()),
        })
        .await
        .expect(
            "frozen Default preset MUST compile with built-in Default without reading CustomR6",
        );
    assert_eq!(compiled_default.preset_name, "Default");

    // 4. P1-R6-06 & P1-R6-09:
    // (a) Replacing character during pending generation auth advances character revision -> Conflict!
    // (b) SQLite failure AFTER disk PNG write restores exact original PNG bytes AND preserves
    //     original scripts/approvals intact!
    let chat_coord = Arc::new(ChatHistoryCoordinator::new(
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    ));
    let lifecycle_svc = Arc::new(AgentWorkspaceLifecycleService::new(
        Arc::new(tt_adapter_storage_userdata::SqliteAgentRepository::new(
            Arc::clone(&fixture.sqlite_library),
            temp.path().to_path_buf(),
        )),
        fixture.service.clone(),
        Arc::new(tokio::sync::Mutex::new(())),
    ));
    let char_svc = CharacterService::new(
        fixture.character_repository.clone(),
        fixture.chat_repository.clone(),
        fixture.world_info_repository.clone(),
        lifecycle_svc,
        chat_coord,
    )
    .with_script_service(Arc::clone(&script_svc));

    let rep_char = "R6ReplaceAtomicHero";
    save_test_character(&fixture.character_repository, rep_char, "", json!({})).await;
    let rep_chat_file = "rep_r6.jsonl";
    let mut rep_chat = Chat::new("User", rep_char);
    rep_chat.file_name = Some(rep_chat_file.to_string());
    rep_chat.chat_metadata.integrity = Some("integrity-r6-rep".to_string());
    rep_chat.add_message(ChatMessage::user("User", "Hi"));
    rep_chat.add_message(ChatMessage::character(rep_char, "Hello"));
    fixture.chat_repository.save(&rep_chat).await.unwrap();
    let rep_script = script_svc
        .upsert_script(
            serde_json::from_value::<ScriptRecord>(json!({
                "id": "atomic-rep-script",
                "scopeKind": "character",
                "ownerId": rep_char,
                "name": "Trusted",
                "enabled": true,
                "content": "console.log('trusted-r6');",
                "data": { "keep": 123 },
                "updatedAtMs": 1_000
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let rep_key = rep_script.key().unwrap();
    script_svc
        .approve_script(&rep_key, &rep_script.content_sha256)
        .await
        .unwrap();

    // Snapshot original PNG bytes on disk.
    let char_png_path = temp
        .path()
        .join("default-user")
        .join("characters")
        .join(format!("{rep_char}.png"));
    let orig_png_bytes = std::fs::read(&char_png_path).expect("read original character PNG");

    let replacement_card_path = temp.path().join("r6-valid-replace.json");
    std::fs::write(
        &replacement_card_path,
        serde_json::to_vec(&json!({
            "spec": "chara_card_v2",
            "spec_version": "2.0",
            "data": {
                "name": rep_char,
                "description": "Brand new replaced card R6",
                "extensions": {
                    "tavern_helper": {
                        "scripts": [{
                            "id": "atomic-rep-script",
                            "name": "Trusted",
                            "enabled": true,
                            "content": "console.log('trusted-r6');"
                        }]
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // (b) Inject SQLite abort triggers on `characters` INSERT/UPDATE so DB commit fails AFTER PNG write!
    fixture
        .sqlite_library
        .write_async(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER trg_fail_char_replace_upd_r6
                 BEFORE UPDATE ON characters
                 WHEN NEW.avatar = 'R6ReplaceAtomicHero.png'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated sqlite update failure after disk png write');
                 END;
                 CREATE TRIGGER trg_fail_char_replace_ins_r6
                 BEFORE INSERT ON characters
                 WHEN NEW.avatar = 'R6ReplaceAtomicHero.png'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated sqlite insert failure after disk png write');
                 END;",
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    let db_fail_err = char_svc
        .replace_character(tt_application::dto::character_dto::ReplaceCharacterDto {
            name: rep_char.to_string(),
            file_path: replacement_card_path.to_string_lossy().into_owned(),
        })
        .await;
    assert!(
        db_fail_err.is_err(),
        "DB trigger must fail replace_character after PNG write"
    );
    // Drop triggers & verify BOTH disk PNG bytes AND SQLite approved script were preserved intact!
    fixture
        .sqlite_library
        .write_async(|conn| {
            conn.execute_batch(
                "DROP TRIGGER trg_fail_char_replace_upd_r6;
                 DROP TRIGGER trg_fail_char_replace_ins_r6;",
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    let png_after_db_fail = std::fs::read(&char_png_path).expect("read restored PNG");
    assert_eq!(
        png_after_db_fail, orig_png_bytes,
        "disk PNG MUST be restored byte-for-byte when SQLite replace tx fails"
    );
    let scripts_after_db_fail = script_svc
        .list_scope_scripts(ScriptScopeKind::Character, rep_char)
        .await
        .unwrap();
    assert_eq!(scripts_after_db_fail.len(), 1);
    assert_eq!(
        scripts_after_db_fail[0].approved_sha256.as_deref(),
        Some(rep_script.content_sha256.as_str()),
        "prior approval MUST stay intact when SQLite replace tx rolled back"
    );
    assert_eq!(scripts_after_db_fail[0].data.get("keep"), Some(&json!(123)));

    // (a) Prepare generation mutating character variable, then succeed replace_character during
    // auth window -> commit MUST reject with Conflict AND old approval MUST be wiped!
    let rep_ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: rep_char.to_string(),
            file_name: rep_chat_file.to_string(),
        }),
        stable_chat_id: Some("integrity-r6-rep".to_string()),
        character_id: Some(rep_char.to_string()),
        character_name: Some(rep_char.to_string()),
        ..Default::default()
    };
    let prepared_char_gen = th
        .prepare_generate(
            &rep_ctx,
            TavernGenerateConfigDto {
                inline_preset: Some(json!({
                    "prompts": [{ "identifier": "main", "content": "<% setvar('stale_char_var', 1, { scope: 'character' }); %>Hi" }],
                    "openai_max_context": 8192,
                    "openai_max_tokens": 256,
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    char_svc
        .replace_character(tt_application::dto::character_dto::ReplaceCharacterDto {
            name: rep_char.to_string(),
            file_path: replacement_card_path.to_string_lossy().into_owned(),
        })
        .await
        .expect("valid replace_character should succeed");
    let conflict_after_rep = th
        .commit_and_execute_prepared_generation(prepared_char_gen)
        .await
        .expect_err("successful replace_character during auth window MUST trigger Conflict");
    assert!(matches!(conflict_after_rep, ApplicationError::Conflict(_)));
    let scripts_after_ok_rep = script_svc
        .list_scope_scripts(ScriptScopeKind::Character, rep_char)
        .await
        .unwrap();
    assert_eq!(scripts_after_ok_rep.len(), 1);
    assert_eq!(
        scripts_after_ok_rep[0].approved_sha256, None,
        "valid replace_character MUST atomically wipe prior approval in SQLite"
    );

    // 5. P1-R6-07 & P1-R6-08:
    // (a) Outbox retry merges incremental Preset ops onto concurrent `{ newValue: 777 }` write
    //     WITHOUT clobbering `newValue`;
    // (b) When authoritative global settings read fails AFTER preset succeeded, outbox stays
    //     persisted (with preset already cleared) so a subsequent retry recovers transition +
    //     authoritative globals cleanly without re-running preset!
    let merge_preset = "OutboxMergePresetR6";
    fixture
        .preset_repository
        .save_preset(
            merge_preset,
            &PresetType::OpenAI,
            JsonDocument::parse(
                &serde_json::to_vec(&json!({
                    "name": merge_preset,
                    "extensions": { "tavern_helper": { "variables": { "count": 1 } } }
                }))
                .unwrap(),
            )
            .unwrap(),
        )
        .await
        .unwrap();

    struct FlakyPresetRepoR6 {
        inner: Arc<dyn PresetRepository>,
        fail_save_remaining: AtomicUsize,
        save_calls: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl PresetRepository for FlakyPresetRepoR6 {
        async fn save_preset(
            &self,
            name: &str,
            preset_type: &PresetType,
            preset: JsonDocument,
        ) -> Result<(), tt_domain::errors::DomainError> {
            self.save_calls.fetch_add(1, Ordering::SeqCst);
            if self
                .fail_save_remaining
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(tt_domain::errors::DomainError::InternalError(
                    "simulated preset save failure R6".to_string(),
                ));
            }
            self.inner.save_preset(name, preset_type, preset).await
        }
        async fn delete_preset(
            &self,
            name: &str,
            preset_type: &PresetType,
        ) -> Result<(), tt_domain::errors::DomainError> {
            self.inner.delete_preset(name, preset_type).await
        }
        async fn preset_exists(
            &self,
            name: &str,
            preset_type: &PresetType,
        ) -> Result<bool, tt_domain::errors::DomainError> {
            self.inner.preset_exists(name, preset_type).await
        }
        async fn get_preset(
            &self,
            name: &str,
            preset_type: &PresetType,
        ) -> Result<Option<JsonDocument>, tt_domain::errors::DomainError> {
            self.inner.get_preset(name, preset_type).await
        }
        async fn get_default_preset(
            &self,
            name: &str,
            preset_type: &PresetType,
        ) -> Result<Option<JsonDocument>, tt_domain::errors::DomainError> {
            self.inner.get_default_preset(name, preset_type).await
        }
    }

    let flaky_preset = Arc::new(FlakyPresetRepoR6 {
        inner: fixture.preset_repository.clone(),
        fail_save_remaining: AtomicUsize::new(1),
        save_calls: AtomicUsize::new(0),
    });
    let r6_tpl = tt_application::services::prompt_template_service::PromptTemplateService::new(
        Arc::new(tt_adapter_prompt_template::QuickJsPromptTemplateEvaluator::new()),
        fixture.chat_state_service.clone(),
        fixture.world_info_repository.clone(),
        fixture.character_repository.clone(),
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    )
    .with_context_repositories(flaky_preset.clone(), fixture.settings_repository.clone());

    let rev_before_r6_outbox = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap()
        .revision;
    let r6_outbox_req = OutputSideEffectRequestDto {
        character_name: Some(ws_char.to_string()),
        active_character_id: Some(ws_char.to_string()),
        active_character_name: Some(ws_char.to_string()),
        chat_file: Some(ws_file.to_string()),
        group_id: None,
        stable_chat_id: "integrity-r6-ws".to_string(),
        message_index: 1,
        swipe_id: 0,
        parent_state_id: None,
        run_id: None,
        content: "<% setvar('g_r6_out', 42, { scope: 'global' }); setvar('c_r6_out', 99, { scope: 'character' }); setvar('count', 2, { scope: 'preset' }); %>R6 merge"
            .to_string(),
        user_name: Some("User".to_string()),
        preset_name: Some(merge_preset.to_string()),
        active_world_books: Vec::new(),
        base_message_vars: None,
    };

    // Attempt 1: commits SQLite (global `g_r6_out = 42`), FAILS on preset save!
    assert!(
        r6_tpl
            .apply_output_side_effects(r6_outbox_req.clone())
            .await
            .is_err()
    );
    assert_eq!(flaky_preset.save_calls.load(Ordering::SeqCst), 1);

    // Concurrent user preset write adds `{ newValue: 777 }` BEFORE retry!
    let mut preset_concurrent = serde_json::Map::new();
    preset_concurrent.insert("newValue".to_string(), json!(777));
    th.insert_or_assign_variables(
        &TavernChatContextDto {
            preset_name: Some(merge_preset.to_string()),
            ..Default::default()
        },
        preset_concurrent,
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Preset,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Attempt 2: Preset save SUCCEEDS (merging `count: 2` + `newValue: 777`), THEN real SQLite
    // `settings_sections` read FAILS -> outbox MUST NOT be cleared yet!
    let saved_core_raw: String = fixture
        .sqlite_library
        .write_async(|conn| {
            let orig: String = conn
                .query_row(
                    "SELECT raw_json FROM settings_sections WHERE section = 'core'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            conn.execute(
                "UPDATE settings_sections SET raw_json = '{\"extension_settings\":{\"variables\":{\"global\":\"corrupt\"}}}' WHERE section = 'core'",
                [],
            )
            .unwrap();
            Ok(orig)
        })
        .await
        .unwrap();
    assert!(
        r6_tpl
            .apply_output_side_effects(r6_outbox_req.clone())
            .await
            .is_err(),
        "global authoritative read failure MUST propagate fail-fast and retain outbox"
    );
    fixture
        .sqlite_library
        .write_async(move |conn| {
            conn.execute(
                "UPDATE settings_sections SET raw_json = ?1 WHERE section = 'core'",
                [saved_core_raw],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(flaky_preset.save_calls.load(Ordering::SeqCst), 2);
    // Verify incremental merge preserved concurrent `newValue: 777` AND applied `count: 2`!
    let merged_preset = th
        .get_variables(
            &TavernChatContextDto {
                preset_name: Some(merge_preset.to_string()),
                ..Default::default()
            },
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Preset,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(merged_preset.variables.get("count"), Some(&json!(2)));
    assert_eq!(
        merged_preset.variables.get("newValue"),
        Some(&json!(777)),
        "outbox retry MUST merge incremental ops without clobbering concurrent preset keys"
    );

    // Attempt 3: Settings load succeeds -> recovers transition & globals WITHOUT re-saving preset!
    let final_recovered = r6_tpl
        .apply_output_side_effects(r6_outbox_req)
        .await
        .expect("attempt 3 must recover retained global transition & globals");
    assert!(final_recovered.applied);
    assert_eq!(
        flaky_preset.save_calls.load(Ordering::SeqCst),
        2,
        "already-drained preset MUST NOT be re-saved on attempt 3"
    );
    let tr = final_recovered
        .settings_revision_transition
        .expect("attempt 3 must recover committed settings_revision_transition");
    assert_eq!(tr.previous, rev_before_r6_outbox);
    assert_ne!(tr.previous, tr.current);
    assert_eq!(
        final_recovered
            .next_global_variables
            .as_ref()
            .and_then(|g| g.get("g_r6_out")),
        Some(&json!(42))
    );
    // R8-10 (P1-R7-07): Attempt 3 MUST re-hydrate and return ALL THREE committed scopes
    // (Character, Preset, and Global) AND their authoritative variable contents without re-saving!
    let recovered_char_scope = final_recovered
        .committed_scopes
        .iter()
        .find(|s| s.scope == "character" && s.scope_key == format!("character:{ws_char}"))
        .expect("attempt 3 recovery MUST include previously drained character scope");
    assert_eq!(
        recovered_char_scope.variables.get("c_r6_out"),
        Some(&json!(99))
    );
    let recovered_preset_scope = final_recovered
        .committed_scopes
        .iter()
        .find(|s| s.scope == "preset" && s.scope_key == format!("preset:{merge_preset}"))
        .expect("attempt 3 recovery MUST include previously drained preset scope");
    assert_eq!(
        recovered_preset_scope.variables.get("count"),
        Some(&json!(2))
    );
    assert_eq!(
        recovered_preset_scope.variables.get("newValue"),
        Some(&json!(777))
    );
    let recovered_global_scope = final_recovered
        .committed_scopes
        .iter()
        .find(|s| s.scope == "global" && s.scope_key == "global")
        .expect("attempt 3 recovery MUST include global scope");
    assert_eq!(
        recovered_global_scope.variables.get("g_r6_out"),
        Some(&json!(42))
    );
}

#[tokio::test]
async fn phase1_r7_remediation_invariants() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tt_adapter_storage_core::SqliteScriptRepository;
    use tt_adapter_storage_core::sqlite::character_replace_quarantine_key;
    use tt_adapter_storage_core::sqlite::migration::sha256_hex;
    use tt_application::services::agent_workspace_lifecycle_service::AgentWorkspaceLifecycleService;
    use tt_application::services::character_service::CharacterService;
    use tt_application::services::chat_history_coordinator::ChatHistoryCoordinator;
    use tt_application::services::prompt_template_service::{
        PromptTemplateService, resolve_authoritative_chat_scope_key,
    };
    use tt_application::services::script_service::ScriptService;
    use tt_contracts::tavern_helper::TavernGenerateConfigDto;
    use tt_domain::json_document::JsonDocument;
    use tt_domain::models::preset::PresetType;
    use tt_domain::models::script::{ScriptRecord, ScriptScopeKind};
    use tt_ports::repositories::preset_repository::PresetRepository;
    use tt_ports::repositories::script_repository::ScriptRepository;
    use tt_ports::repositories::settings_repository::SettingsRepository as _;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let recording_repo = Arc::new(RecordingChatCompletionRepo::new());
    let th = build_test_tavern_helper(&fixture, Arc::clone(&recording_repo));
    let secret_repo = Arc::new(SqliteSecretRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    save_openai_secret(&secret_repo, "sk-r7-test").await;

    let script_repo: Arc<dyn ScriptRepository> = Arc::new(SqliteScriptRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    let script_svc = Arc::new(ScriptService::new(
        Arc::clone(&script_repo),
        fixture.character_repository.clone(),
        fixture.preset_repository.clone(),
    ));

    // 1. R8-07 (P1-R7-04): Chat header read failure propagates error instead of fabricating `char:C:file`.
    let alice = "AliceR7";
    let bob = "BobR7";
    save_test_character(&fixture.character_repository, alice, "", json!({})).await;
    save_test_character(&fixture.character_repository, bob, "", json!({})).await;
    let chat_file = "r7_chat.jsonl";
    let mut chat = Chat::new("User", alice);
    chat.file_name = Some(chat_file.to_string());
    chat.chat_metadata.integrity = Some("integrity-r7-real".to_string());
    chat.add_message(ChatMessage::user("User", "Hello"));
    chat.add_message(ChatMessage::character(alice, "Hi"));
    fixture.chat_repository.save(&chat).await.unwrap();
    // Corrupt chat header_raw in SQLite temporarily to simulate transient header read error.
    let saved_header_raw: String = fixture
        .sqlite_library
        .write_async(|conn| {
            let orig: String = conn
                .query_row(
                    "SELECT header_raw FROM chats WHERE file_name = 'r7_chat'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            conn.execute(
                "UPDATE chats SET header_raw = '{corrupt' WHERE file_name = 'r7_chat'",
                [],
            )
            .unwrap();
            Ok(orig)
        })
        .await
        .unwrap();
    let header_err = resolve_authoritative_chat_scope_key(
        &AgentChatRef::Character {
            character_id: alice.to_string(),
            file_name: chat_file.to_string(),
        },
        None,
        fixture.chat_repository.as_ref(),
        fixture.chat_repository.as_ref(),
    )
    .await
    .expect_err(
        "corrupt/failing header read MUST propagate error instead of fabricating char:C:file",
    );
    assert!(
        !header_err.to_string().contains("char:AliceR7"),
        "error must not silently fabricate fallback key"
    );
    fixture
        .sqlite_library
        .write_async(move |conn| {
            conn.execute(
                "UPDATE chats SET header_raw = ?1 WHERE file_name = 'r7_chat'",
                [saved_header_raw],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();

    // 2. R8-08 (P1-R7-05): Single-character chat with conflicting `activeCharacterName: Some("Bob")`
    // MUST still resolve `Alice` (from `chatRef.characterId`), NEVER switching to `Bob`!
    let (_chat_key, resolved_stem, _preset) = fixture
        .context_compiler
        .resolve_compile_scope_lock_identities(
            &AgentChatRef::Character {
                character_id: alice.to_string(),
                file_name: chat_file.to_string(),
            },
            Some("integrity-r7-real"),
            None,
            Some(bob),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        resolved_stem.as_deref(),
        Some(alice),
        "single-character chat MUST NOT let activeCharacterName override chatRef.characterId"
    );

    // 3. R8-09 (P1-R7-06): Invalid `oai_settings.preset_settings_openai` type (integer 123) MUST
    // fail with ValidationError instead of silently falling back to `Default`!
    let orig_settings = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap()
        .settings;
    let mut bad_preset_settings = orig_settings.clone();
    bad_preset_settings
        .object_entry(&["oai_settings"])
        .unwrap()
        .set("preset_settings_openai", &json!(123));
    fixture
        .settings_repository
        .save_user_settings(bad_preset_settings)
        .await
        .unwrap();
    let bad_preset_err = fixture
        .context_compiler
        .resolve_compile_scope_lock_identities(
            &AgentChatRef::Character {
                character_id: alice.to_string(),
                file_name: chat_file.to_string(),
            },
            Some("integrity-r7-real"),
            None,
            None,
            None,
            None,
        )
        .await
        .expect_err("non-string oai_settings.preset_settings_openai MUST fail fast");
    assert!(matches!(
        bad_preset_err,
        ApplicationError::ValidationError(_)
    ));
    fixture
        .settings_repository
        .save_user_settings(orig_settings)
        .await
        .unwrap();

    // 4. R8-11 (P1-R7-08): Array element deletion `delvar('items[0]')` MUST NOT double-delete when
    // preset save succeeds and subsequent outbox clearing fails before retry!
    let arr_preset = "ArrayDelIdempotentR7";
    fixture
        .preset_repository
        .save_preset(
            arr_preset,
            &PresetType::OpenAI,
            JsonDocument::parse(
                &serde_json::to_vec(&json!({
                    "name": arr_preset,
                    "extensions": {
                        "tavern_helper": {
                            "variables": { "items": ["A", "B", "C"] }
                        }
                    }
                }))
                .unwrap(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let tpl_svc = PromptTemplateService::new(
        Arc::new(tt_adapter_prompt_template::QuickJsPromptTemplateEvaluator::new()),
        fixture.chat_state_service.clone(),
        fixture.world_info_repository.clone(),
        fixture.character_repository.clone(),
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    )
    .with_context_repositories(
        fixture.preset_repository.clone(),
        fixture.settings_repository.clone(),
    );
    let del_req = OutputSideEffectRequestDto {
        character_name: Some(alice.to_string()),
        active_character_id: Some(alice.to_string()),
        active_character_name: Some(alice.to_string()),
        chat_file: Some(chat_file.to_string()),
        group_id: None,
        stable_chat_id: "integrity-r7-real".to_string(),
        message_index: 1,
        swipe_id: 0,
        parent_state_id: None,
        run_id: None,
        content: "<% delvar('items[0]', { scope: 'preset' }); %>Del0".to_string(),
        user_name: Some("User".to_string()),
        preset_name: Some(arr_preset.to_string()),
        active_world_books: Vec::new(),
        base_message_vars: None,
    };
    let first_del = tpl_svc
        .apply_output_side_effects(del_req.clone())
        .await
        .expect("first array delete succeeds");
    assert!(first_del.applied);
    // Simulate outbox update/clear failure AFTER preset save succeeded by re-populating `pending_aux_json`
    // with the exact same `presetOps: [Delete("items[0]")]` and retrying `apply_output_side_effects`!
    let replayed_outbox = json!({
        "presetOps": [arr_preset, [{ "op": "delete", "key": "items[0]" }]]
    })
    .to_string();
    fixture
        .sqlite_library
        .write_async({
            let idem = first_del.idempotency_key.clone();
            move |conn| {
                conn.execute(
                    "UPDATE chat_output_side_effects SET pending_aux_json = ?1 WHERE idempotency_key = ?2",
                    [&replayed_outbox, &idem],
                )
                .unwrap();
                Ok(())
            }
        })
        .await
        .unwrap();
    let _retry_del = tpl_svc
        .apply_output_side_effects(del_req)
        .await
        .expect("retry after simulated outbox clear failure succeeds");
    let items_after = th
        .get_variables(
            &TavernChatContextDto {
                preset_name: Some(arr_preset.to_string()),
                ..Default::default()
            },
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Preset,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        items_after.variables.get("items"),
        Some(&json!(["B", "C"])),
        "retrying delvar('items[0]') MUST NOT double-delete to ['C']"
    );

    // 5. R8-12 (P1-R7-09): Outbox replay MUST fail & retain outbox when concurrent array shrink
    // causes `items[499]` to exceed `MAX_VARIABLE_ARRAY_GROWTH = 256`!
    let grow_preset = "ArrayGrowthFailR7";
    let init_500: Vec<Value> = (0..500).map(|i| json!(i)).collect();
    fixture
        .preset_repository
        .save_preset(
            grow_preset,
            &PresetType::OpenAI,
            JsonDocument::parse(
                &serde_json::to_vec(&json!({
                    "name": grow_preset,
                    "extensions": {
                        "tavern_helper": {
                            "variables": { "items": init_500 }
                        }
                    }
                }))
                .unwrap(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    struct FailOnceSavePresetR7 {
        inner: Arc<dyn PresetRepository>,
        fail_remaining: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl PresetRepository for FailOnceSavePresetR7 {
        async fn save_preset(
            &self,
            name: &str,
            preset_type: &PresetType,
            preset: JsonDocument,
        ) -> Result<(), tt_domain::errors::DomainError> {
            if self
                .fail_remaining
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(tt_domain::errors::DomainError::InternalError(
                    "fail attempt 1".to_string(),
                ));
            }
            self.inner.save_preset(name, preset_type, preset).await
        }
        async fn delete_preset(
            &self,
            name: &str,
            preset_type: &PresetType,
        ) -> Result<(), tt_domain::errors::DomainError> {
            self.inner.delete_preset(name, preset_type).await
        }
        async fn preset_exists(
            &self,
            name: &str,
            preset_type: &PresetType,
        ) -> Result<bool, tt_domain::errors::DomainError> {
            self.inner.preset_exists(name, preset_type).await
        }
        async fn get_preset(
            &self,
            name: &str,
            preset_type: &PresetType,
        ) -> Result<Option<JsonDocument>, tt_domain::errors::DomainError> {
            self.inner.get_preset(name, preset_type).await
        }
        async fn get_default_preset(
            &self,
            name: &str,
            preset_type: &PresetType,
        ) -> Result<Option<JsonDocument>, tt_domain::errors::DomainError> {
            self.inner.get_default_preset(name, preset_type).await
        }
    }
    let flaky_grow_tpl = PromptTemplateService::new(
        Arc::new(tt_adapter_prompt_template::QuickJsPromptTemplateEvaluator::new()),
        fixture.chat_state_service.clone(),
        fixture.world_info_repository.clone(),
        fixture.character_repository.clone(),
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    )
    .with_context_repositories(
        Arc::new(FailOnceSavePresetR7 {
            inner: fixture.preset_repository.clone(),
            fail_remaining: AtomicUsize::new(1),
        }),
        fixture.settings_repository.clone(),
    );
    let grow_req = OutputSideEffectRequestDto {
        character_name: Some(alice.to_string()),
        active_character_id: Some(alice.to_string()),
        active_character_name: Some(alice.to_string()),
        chat_file: Some(chat_file.to_string()),
        group_id: None,
        stable_chat_id: "integrity-r7-real".to_string(),
        message_index: 1,
        swipe_id: 0,
        parent_state_id: None,
        run_id: None,
        content: "<% setvar('items[499]', 42, { scope: 'preset' }); %>Grow499".to_string(),
        user_name: Some("User".to_string()),
        preset_name: Some(grow_preset.to_string()),
        active_world_books: Vec::new(),
        base_message_vars: None,
    };
    assert!(
        flaky_grow_tpl
            .apply_output_side_effects(grow_req.clone())
            .await
            .is_err()
    );
    // Shrink array to `[]` concurrently!
    let mut shrunk = serde_json::Map::new();
    shrunk.insert("items".to_string(), json!([]));
    th.replace_variables(
        &TavernChatContextDto {
            preset_name: Some(grow_preset.to_string()),
            ..Default::default()
        },
        shrunk,
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Preset,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    // Retry MUST fail with ValidationError (NOT silently succeed and clear outbox!)!
    let grow_err = flaky_grow_tpl
        .apply_output_side_effects(grow_req)
        .await
        .expect_err("out-of-bounds array growth during outbox replay MUST fail explicitly");
    assert!(matches!(grow_err, ApplicationError::ValidationError(_)));
    let grow_chat_ref = AgentChatRef::Character {
        character_id: alice.to_string(),
        file_name: chat_file.to_string(),
    };
    let expected_grow_ws =
        tt_domain::models::chat_state::chat_workspace_key("character", "integrity-r7-real");
    let expected_grow_idem =
        tt_application::services::prompt_template_service::compute_output_idempotency_key(
            &grow_chat_ref,
            "integrity-r7-real",
            1,
            0,
            "<% setvar('items[499]', 42, { scope: 'preset' }); %>Grow499",
        );
    let remaining_outbox: Option<String> = fixture
        .sqlite_library
        .read_async({
            let ws = expected_grow_ws.clone();
            let idem = expected_grow_idem.clone();
            move |conn| {
                let pending: Option<String> = conn
                    .query_row(
                        "SELECT pending_aux_json FROM chat_output_side_effects
                         WHERE workspace_key = ?1 AND idempotency_key = ?2",
                        [&ws, &idem],
                        |r| r.get(0),
                    )
                    .unwrap();
                Ok(pending)
            }
        })
        .await
        .unwrap();
    let parsed_outbox: Value = serde_json::from_str(
        remaining_outbox
            .as_deref()
            .expect("failed outbox replay MUST retain target pending_aux_json"),
    )
    .expect("pending_aux_json must be valid JSON");
    assert_eq!(
        parsed_outbox
            .get("presetOps")
            .and_then(|v| v.get(0))
            .and_then(Value::as_str),
        Some(grow_preset),
        "failed outbox replay MUST retain the exact target (workspace_key, idempotency_key) pending_aux_json, got: {parsed_outbox}"
    );
    assert!(
        parsed_outbox
            .get("presetOps")
            .and_then(|v| v.get(1))
            .and_then(Value::as_array)
            .is_some_and(|ops| ops.iter().any(|op| {
                op.get("key")
                    .and_then(Value::as_str)
                    .is_some_and(|k| k.contains("items") && k.contains("499"))
            })),
        "retained pending_aux_json MUST carry the exact failed preset op, got: {parsed_outbox}"
    );

    // 6. R8-13 & R8-14 (P1-R7-10): Crash after disk PNG replace & before SQLite commit MUST
    // quarantine stale approvals immediately AND recover cleanly on next character access!
    let crash_char = "CrashQuarantineR7";
    save_test_character(&fixture.character_repository, crash_char, "", json!({})).await;
    let crash_script = script_svc
        .upsert_script(
            serde_json::from_value::<ScriptRecord>(json!({
                "id": "quarantined-1",
                "scopeKind": "character",
                "ownerId": crash_char,
                "name": "Trusted",
                "enabled": true,
                "content": "console.log('crash-r7');",
                "updatedAtMs": 1_000
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let crash_key = crash_script.key().unwrap();
    script_svc
        .approve_script(&crash_key, &crash_script.content_sha256)
        .await
        .unwrap();

    let crash_png_path = temp
        .path()
        .join("default-user")
        .join("characters")
        .join(format!("{crash_char}.png"));
    let orig_crash_png = std::fs::read(&crash_png_path).unwrap();
    let orig_crash_sha = sha256_hex(&orig_crash_png);

    // Simulate crash right after writing quarantine marker + replacing PNG bytes on disk (before SQLite commit)!
    let marker_key = character_replace_quarantine_key(crash_char);
    fixture
        .sqlite_library
        .write_async({
            let k = marker_key.clone();
            let v = orig_crash_sha.clone();
            move |conn| {
                conn.execute(
                    "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
                    [&k, &v],
                )
                .unwrap();
                Ok(())
            }
        })
        .await
        .unwrap();
    // Write a different valid PNG (using `alice`'s PNG as replacement card bytes) directly to disk!
    let alice_png = std::fs::read(
        temp.path()
            .join("default-user")
            .join("characters")
            .join(format!("{alice}.png")),
    )
    .unwrap();
    std::fs::write(&crash_png_path, &alice_png).unwrap();

    // R8-13: While quarantine marker is present, `list_scope_scripts` MUST strip approval AND
    // `approve_script` MUST reject with Conflict!
    let quarantined_list = script_svc
        .list_scope_scripts(ScriptScopeKind::Character, crash_char)
        .await
        .unwrap();
    assert_eq!(quarantined_list.len(), 1);
    assert_eq!(
        quarantined_list[0].approved_sha256, None,
        "quarantined character MUST NEVER expose prior approved_sha256"
    );
    let approve_quarantined_err = script_svc
        .approve_script(&crash_key, &crash_script.content_sha256)
        .await
        .expect_err("approving scripts under active replace quarantine MUST fail");
    assert!(
        matches!(approve_quarantined_err, ApplicationError::Conflict(_)),
        "quarantined approve MUST explicitly return Conflict, got: {approve_quarantined_err:?}"
    );

    // R8-14: Next character access triggers crash recovery -> sees disk PNG != prev_sha ->
    // atomically updates character row, wipes old scripts/approvals/seed state, clears marker!
    let recovered_char = fixture
        .character_repository
        .find_by_name(crash_char)
        .await
        .expect("character access recovers interrupted replacement cleanly");
    assert_eq!(
        recovered_char.name, alice,
        "recovered character row MUST match replacement PNG content"
    );
    let after_recovery_scripts = script_repo
        .list_by_scope(ScriptScopeKind::Character, crash_char)
        .await
        .unwrap();
    assert!(
        after_recovery_scripts.is_empty(),
        "crash recovery on changed disk PNG MUST wipe old scripts & approvals"
    );
    let (marker_left, seed_left, db_char_name): (i64, i64, String) = fixture
        .sqlite_library
        .read_async({
            let mk = marker_key.clone();
            let owner = crash_char.to_string();
            let avatar = format!("{crash_char}.png");
            move |conn| {
                let m: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM schema_meta WHERE key = ?1",
                        [&mk],
                        |r| r.get(0),
                    )
                    .unwrap();
                let s: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM script_scope_seed_state WHERE scope_kind = 'character' AND owner_id = ?1",
                        [&owner],
                        |r| r.get(0),
                    )
                    .unwrap();
                let n: String = conn
                    .query_row(
                        "SELECT name FROM characters WHERE avatar = ?1",
                        [&avatar],
                        |r| r.get(0),
                    )
                    .unwrap();
                Ok((m, s, n))
            }
        })
        .await
        .unwrap();
    assert_eq!(
        marker_left, 0,
        "quarantine marker MUST be cleared after recovery"
    );
    assert_eq!(
        seed_left, 0,
        "script_scope_seed_state MUST be cleared after recovery"
    );
    assert_eq!(
        db_char_name, alice,
        "characters row MUST match replacement PNG after recovery"
    );
    assert_eq!(
        std::fs::read(&crash_png_path).unwrap(),
        alice_png,
        "disk PNG MUST remain the replacement PNG after recovery"
    );

    // 7. R8-15 (P1-R7-11) & R8-16 (P2-R7-02):
    // (a) Failed character delete (DB trigger abort) MUST preserve original PNG AND original
    //     approved script + private data intact;
    // (b) Rename & Delete on CharacterService (WITHOUT script_service!) during pending generation
    //     auth MUST advance character revision and trigger Conflict!
    let chat_coord = Arc::new(ChatHistoryCoordinator::new(
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    ));
    let lifecycle_svc = Arc::new(AgentWorkspaceLifecycleService::new(
        Arc::new(tt_adapter_storage_userdata::SqliteAgentRepository::new(
            Arc::clone(&fixture.sqlite_library),
            temp.path().to_path_buf(),
        )),
        fixture.service.clone(),
        Arc::new(tokio::sync::Mutex::new(())),
    ));
    // Intentionally construct WITHOUT `.with_script_service(...)` to prove P2-R7-02!
    let char_svc_no_scripts = CharacterService::new(
        fixture.character_repository.clone(),
        fixture.chat_repository.clone(),
        fixture.world_info_repository.clone(),
        lifecycle_svc,
        chat_coord,
    );

    let del_hero = "DeleteAtomicHeroR7";
    save_test_character(&fixture.character_repository, del_hero, "", json!({})).await;
    let del_script = script_svc
        .upsert_script(
            serde_json::from_value::<ScriptRecord>(json!({
                "id": "del-keep-1",
                "scopeKind": "character",
                "ownerId": del_hero,
                "name": "KeepOnFail",
                "enabled": true,
                "content": "console.log('keep-on-del-fail');",
                "data": { "treasure": 555 },
                "updatedAtMs": 1_000
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let del_key = del_script.key().unwrap();
    script_svc
        .approve_script(&del_key, &del_script.content_sha256)
        .await
        .unwrap();
    fixture
        .sqlite_library
        .write_async(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER trg_fail_char_delete_r7
                 BEFORE DELETE ON characters
                 WHEN OLD.avatar = 'DeleteAtomicHeroR7.png'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated delete failure');
                 END;",
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    let del_err = char_svc_no_scripts
        .delete_character(tt_application::dto::character_dto::DeleteCharacterDto {
            name: del_hero.to_string(),
            delete_chats: false,
        })
        .await;
    assert!(del_err.is_err());
    fixture
        .sqlite_library
        .write_async(|conn| {
            conn.execute_batch("DROP TRIGGER trg_fail_char_delete_r7;")
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    // Both character PNG and approved script + private data MUST survive failed delete!
    assert!(
        fixture
            .character_repository
            .find_by_name(del_hero)
            .await
            .is_ok()
    );
    let scripts_after_del_fail = script_svc
        .list_scope_scripts(ScriptScopeKind::Character, del_hero)
        .await
        .unwrap();
    assert_eq!(scripts_after_del_fail.len(), 1);
    assert_eq!(
        scripts_after_del_fail[0].approved_sha256.as_deref(),
        Some(del_script.content_sha256.as_str())
    );
    assert_eq!(
        scripts_after_del_fail[0].data.get("treasure"),
        Some(&json!(555))
    );

    // R8-16: Prepare generation mutating character var -> rename character (WITHOUT script_service)
    // during auth wait -> MUST fail with Conflict! Same for delete!
    let del_chat_file = "del_r7.jsonl";
    let mut del_chat = Chat::new("User", del_hero);
    del_chat.file_name = Some(del_chat_file.to_string());
    del_chat.chat_metadata.integrity = Some("integrity-r7-del".to_string());
    del_chat.add_message(ChatMessage::user("User", "Go"));
    del_chat.add_message(ChatMessage::character(del_hero, "Ok"));
    fixture.chat_repository.save(&del_chat).await.unwrap();
    let del_ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: del_hero.to_string(),
            file_name: del_chat_file.to_string(),
        }),
        stable_chat_id: Some("integrity-r7-del".to_string()),
        character_id: Some(del_hero.to_string()),
        character_name: Some(del_hero.to_string()),
        ..Default::default()
    };
    let prep_before_rename = th
        .prepare_generate(
            &del_ctx,
            TavernGenerateConfigDto {
                inline_preset: Some(json!({
                    "prompts": [{ "identifier": "main", "content": "<% setvar('c_r7', 1, { scope: 'character' }); %>Hi" }],
                    "openai_max_context": 8192,
                    "openai_max_tokens": 256,
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let renamed_hero = "RenamedHeroR7";
    char_svc_no_scripts
        .rename_character(tt_application::dto::character_dto::RenameCharacterDto {
            old_name: del_hero.to_string(),
            new_name: renamed_hero.to_string(),
        })
        .await
        .unwrap();
    let rename_conflict = th
        .commit_and_execute_prepared_generation(prep_before_rename)
        .await
        .expect_err("rename during auth wait MUST trigger Conflict even without ScriptService");
    assert!(matches!(rename_conflict, ApplicationError::Conflict(_)));

    // Now prepare generation on `renamed_hero` -> delete character during auth wait -> Conflict!
    let mut renamed_chat = Chat::new("User", renamed_hero);
    renamed_chat.file_name = Some("renamed_r7.jsonl".to_string());
    renamed_chat.chat_metadata.integrity = Some("integrity-r7-ren".to_string());
    renamed_chat.add_message(ChatMessage::user("User", "Go"));
    renamed_chat.add_message(ChatMessage::character(renamed_hero, "Ok"));
    fixture.chat_repository.save(&renamed_chat).await.unwrap();
    let ren_ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: renamed_hero.to_string(),
            file_name: "renamed_r7.jsonl".to_string(),
        }),
        stable_chat_id: Some("integrity-r7-ren".to_string()),
        character_id: Some(renamed_hero.to_string()),
        character_name: Some(renamed_hero.to_string()),
        ..Default::default()
    };
    let prep_before_delete = th
        .prepare_generate(
            &ren_ctx,
            TavernGenerateConfigDto {
                inline_preset: Some(json!({
                    "prompts": [{ "identifier": "main", "content": "<% setvar('c_del_r7', 1, { scope: 'character' }); %>Hi" }],
                    "openai_max_context": 8192,
                    "openai_max_tokens": 256,
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    char_svc_no_scripts
        .delete_character(tt_application::dto::character_dto::DeleteCharacterDto {
            name: renamed_hero.to_string(),
            delete_chats: false,
        })
        .await
        .unwrap();
    let delete_conflict = th
        .commit_and_execute_prepared_generation(prep_before_delete)
        .await
        .expect_err("delete during auth wait MUST trigger Conflict even without ScriptService");
    assert!(matches!(delete_conflict, ApplicationError::Conflict(_)));
}

#[tokio::test]
async fn phase1_r8_remediation_invariants() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tt_adapter_storage_core::SqliteScriptRepository;
    use tt_adapter_storage_core::sqlite::character_replace_quarantine_key;
    use tt_adapter_storage_core::sqlite::migration::sha256_hex;
    use tt_application::services::agent_workspace_lifecycle_service::AgentWorkspaceLifecycleService;
    use tt_application::services::character_service::CharacterService;
    use tt_application::services::chat_history_coordinator::ChatHistoryCoordinator;
    use tt_application::services::prompt_template_service::{
        PromptTemplateService, character_scope_lock_key, lock_host_variable_scope,
    };
    use tt_application::services::script_service::ScriptService;
    use tt_domain::json_document::JsonDocument;
    use tt_domain::models::character::Character;
    use tt_domain::models::preset::PresetType;
    use tt_domain::models::script::{ScriptRecord, ScriptScopeKind};
    use tt_domain::models::settings::revision::{GlobalVariableOp, GlobalVariablesUpdate};
    use tt_ports::avatar_images::ImageCrop;
    use tt_ports::repositories::character_repository::{
        CharacterChat, CharacterCreateResult, CharacterRepository,
    };
    use tt_ports::repositories::chat_state_repository::ChatStateBinding;
    use tt_ports::repositories::preset_repository::PresetRepository;
    use tt_ports::repositories::script_repository::ScriptRepository;

    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let recording_repo = Arc::new(RecordingChatCompletionRepo::new());
    let th = build_test_tavern_helper(&fixture, Arc::clone(&recording_repo));
    let script_repo: Arc<dyn ScriptRepository> = Arc::new(SqliteScriptRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    let script_svc = Arc::new(ScriptService::new(
        Arc::clone(&script_repo),
        fixture.character_repository.clone(),
        fixture.preset_repository.clone(),
    ));

    // 1. R9-10 (P1-R8-05): Output side-effect character registry lookup failure MUST propagate
    // fail-fast instead of swallowing via `.ok().flatten()` and locking the wrong owner!
    let real_stem = "AliceR8_2";
    let display_name = "AliceR8Display";
    let alice_card = json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "name": display_name,
        "description": "real Alice_2",
        "data": { "name": display_name, "description": "real Alice_2" }
    })
    .to_string();
    fixture
        .character_repository
        .create_with_avatar(real_stem, &alice_card, None, None)
        .await
        .unwrap();
    let r8_chat_file = "r8_chat.jsonl";
    let mut r8_chat = Chat::new("User", real_stem);
    r8_chat.file_name = Some(r8_chat_file.to_string());
    r8_chat.chat_metadata.integrity = Some("integrity-r8-main".to_string());
    r8_chat.add_message(ChatMessage::user("User", "Hi"));
    r8_chat.add_message(ChatMessage::character(display_name, "Hello"));
    fixture.chat_repository.save(&r8_chat).await.unwrap();

    struct FailFirstListAvatarsRepo {
        inner: Arc<dyn CharacterRepository>,
        fail_next: AtomicBool,
    }
    #[async_trait::async_trait]
    impl CharacterRepository for FailFirstListAvatarsRepo {
        async fn find_by_name(&self, name: &str) -> Result<Character, DomainError> {
            self.inner.find_by_name(name).await
        }
        async fn find_shared_by_name(&self, name: &str) -> Result<Arc<Character>, DomainError> {
            self.inner.find_shared_by_name(name).await
        }
        async fn find_all(&self, shallow: bool) -> Result<Vec<Character>, DomainError> {
            self.inner.find_all(shallow).await
        }
        async fn list_avatar_filenames(&self) -> Result<Vec<String>, DomainError> {
            if self.fail_next.swap(false, Ordering::SeqCst) {
                return Err(DomainError::InternalError(
                    "simulated transient registry failure".to_string(),
                ));
            }
            self.inner.list_avatar_filenames().await
        }
        async fn delete(&self, name: &str, delete_chats: bool) -> Result<(), DomainError> {
            self.inner.delete(name, delete_chats).await
        }
        async fn write_character_card_json(
            &self,
            name: &str,
            character_card_json: &str,
            avatar_path: Option<&std::path::Path>,
            crop: Option<ImageCrop>,
        ) -> Result<Character, DomainError> {
            self.inner
                .write_character_card_json(name, character_card_json, avatar_path, crop)
                .await
        }
        async fn rename(&self, old_name: &str, new_name: &str) -> Result<Character, DomainError> {
            self.inner.rename(old_name, new_name).await
        }
        async fn duplicate(&self, name: &str) -> Result<Character, DomainError> {
            self.inner.duplicate(name).await
        }
        async fn import_character(
            &self,
            file_path: &std::path::Path,
            preserve_file_name: Option<String>,
        ) -> Result<Character, DomainError> {
            self.inner
                .import_character(file_path, preserve_file_name)
                .await
        }
        async fn replace_character(
            &self,
            file_path: &std::path::Path,
            name: &str,
            primary_lorebook: &str,
        ) -> Result<Character, DomainError> {
            self.inner
                .replace_character(file_path, name, primary_lorebook)
                .await
        }
        async fn read_character_card_json(&self, name: &str) -> Result<String, DomainError> {
            self.inner.read_character_card_json(name).await
        }
        async fn export_character_png_bytes(
            &self,
            name: &str,
            character_card_json: &str,
        ) -> Result<Vec<u8>, DomainError> {
            self.inner
                .export_character_png_bytes(name, character_card_json)
                .await
        }
        async fn create_with_avatar(
            &self,
            file_name: &str,
            character_card_json: &str,
            avatar_path: Option<&std::path::Path>,
            crop: Option<ImageCrop>,
        ) -> Result<CharacterCreateResult, DomainError> {
            self.inner
                .create_with_avatar(file_name, character_card_json, avatar_path, crop)
                .await
        }
        async fn get_character_chats(
            &self,
            name: &str,
            simple: bool,
        ) -> Result<Vec<CharacterChat>, DomainError> {
            self.inner.get_character_chats(name, simple).await
        }
        async fn clear_cache(&self) -> Result<(), DomainError> {
            self.inner.clear_cache().await
        }
    }

    let flaky_char_repo = Arc::new(FailFirstListAvatarsRepo {
        inner: fixture.character_repository.clone(),
        fail_next: AtomicBool::new(true),
    });
    let flaky_reg_tpl = PromptTemplateService::new(
        Arc::new(tt_adapter_prompt_template::QuickJsPromptTemplateEvaluator::new()),
        fixture.chat_state_service.clone(),
        fixture.world_info_repository.clone(),
        flaky_char_repo,
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    )
    .with_context_repositories(
        fixture.preset_repository.clone(),
        fixture.settings_repository.clone(),
    );
    let r9_10_req = OutputSideEffectRequestDto {
        character_name: Some(real_stem.to_string()),
        active_character_id: Some(display_name.to_string()),
        active_character_name: Some(display_name.to_string()),
        chat_file: Some(r8_chat_file.to_string()),
        group_id: None,
        stable_chat_id: "integrity-r8-main".to_string(),
        message_index: 1,
        swipe_id: 0,
        parent_state_id: None,
        run_id: None,
        content: "<% setvar('c_r9_10', 123, { scope: 'character' }); %>R9-10".to_string(),
        user_name: Some("User".to_string()),
        preset_name: None,
        active_world_books: Vec::new(),
        base_message_vars: None,
    };
    let reg_err = flaky_reg_tpl
        .apply_output_side_effects(r9_10_req.clone())
        .await
        .expect_err(
            "transient registry lookup failure MUST fail fast instead of locking wrong owner",
        );
    assert!(
        reg_err
            .to_string()
            .contains("simulated transient registry failure"),
        "expected propagated registry error, got: {reg_err:?}"
    );
    let reg_ok = flaky_reg_tpl
        .apply_output_side_effects(r9_10_req)
        .await
        .expect("retry after transient failure resolves real_stem and commits");
    assert!(reg_ok.applied);
    let char_vars = th
        .get_variables(
            &TavernChatContextDto {
                character_id: Some(real_stem.to_string()),
                ..Default::default()
            },
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Character,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(char_vars.variables.get("c_r9_10"), Some(&json!(123)));

    // 2. R9-11 (P1-R8-06): Unfinished outbox idempotency key for BOTH Preset AND Character MUST
    // NOT be evicted by 64+ subsequent operations on the same asset, preventing duplicate delvar!
    let fifo_preset = "FifoProtectedPresetR8";
    fixture
        .preset_repository
        .save_preset(
            fifo_preset,
            &PresetType::OpenAI,
            JsonDocument::parse(
                &serde_json::to_vec(&json!({
                    "name": fifo_preset,
                    "extensions": {
                        "tavern_helper": {
                            "variables": { "items": ["A", "B", "C"] }
                        }
                    }
                }))
                .unwrap(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let fifo_char = "FifoProtectedCharR8";
    save_test_character(&fixture.character_repository, fifo_char, "", json!({})).await;
    let mut init_fifo_char_vars = serde_json::Map::new();
    init_fifo_char_vars.insert("items".to_string(), json!(["X", "Y", "Z"]));
    th.replace_variables(
        &TavernChatContextDto {
            character_id: Some(fifo_char.to_string()),
            ..Default::default()
        },
        init_fifo_char_vars,
        &TavernVariableOptionDto {
            scope: TavernVariableScopeDto::Character,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let fifo_chat_file = "r8_fifo.jsonl";
    let mut fifo_chat = Chat::new("User", fifo_char);
    fifo_chat.file_name = Some(fifo_chat_file.to_string());
    fifo_chat.chat_metadata.integrity = Some("integrity-r8-fifo".to_string());
    fifo_chat.add_message(ChatMessage::user("User", "Start"));
    fifo_chat.add_message(ChatMessage::character(fifo_char, "Go"));
    fixture.chat_repository.save(&fifo_chat).await.unwrap();

    let tpl_svc = PromptTemplateService::new(
        Arc::new(tt_adapter_prompt_template::QuickJsPromptTemplateEvaluator::new()),
        fixture.chat_state_service.clone(),
        fixture.world_info_repository.clone(),
        fixture.character_repository.clone(),
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    )
    .with_context_repositories(
        fixture.preset_repository.clone(),
        fixture.settings_repository.clone(),
    );
    let k_req = OutputSideEffectRequestDto {
        character_name: Some(fifo_char.to_string()),
        active_character_id: Some(fifo_char.to_string()),
        active_character_name: Some(fifo_char.to_string()),
        chat_file: Some(fifo_chat_file.to_string()),
        group_id: None,
        stable_chat_id: "integrity-r8-fifo".to_string(),
        message_index: 1,
        swipe_id: 0,
        parent_state_id: None,
        run_id: None,
        content: "<% delvar('items[0]', { scope: 'preset' }); delvar('items[0]', { scope: 'character' }); %>K"
            .to_string(),
        user_name: Some("User".to_string()),
        preset_name: Some(fifo_preset.to_string()),
        active_world_books: Vec::new(),
        base_message_vars: None,
    };
    let k_first = tpl_svc
        .apply_output_side_effects(k_req.clone())
        .await
        .unwrap();
    // Simulate outbox clear failure for K (leaving K's pending_aux_json non-null in SQLite!).
    let k_pending_aux = json!({
        "characterOps": [fifo_char, [{ "op": "delete", "key": "items[0]" }]],
        "presetOps": [fifo_preset, [{ "op": "delete", "key": "items[0]" }]]
    })
    .to_string();
    fixture
        .sqlite_library
        .write_async({
            let idem = k_first.idempotency_key.clone();
            move |conn| {
                conn.execute(
                    "UPDATE chat_output_side_effects SET pending_aux_json = ?1 WHERE idempotency_key = ?2",
                    [&k_pending_aux, &idem],
                )
                .unwrap();
                Ok(())
            }
        })
        .await
        .unwrap();

    // Execute 70 (> 64) distinct subsequent operations on BOTH the same preset AND character!
    for i in 0..70usize {
        let other_req = OutputSideEffectRequestDto {
            character_name: Some(fifo_char.to_string()),
            active_character_id: Some(fifo_char.to_string()),
            active_character_name: Some(fifo_char.to_string()),
            chat_file: Some(fifo_chat_file.to_string()),
            group_id: None,
            stable_chat_id: "integrity-r8-fifo".to_string(),
            message_index: 1,
            swipe_id: 0,
            parent_state_id: None,
            run_id: None,
            content: format!(
                "<% setvar('tick', {i}, {{ scope: 'preset' }}); setvar('tick', {i}, {{ scope: 'character' }}); %>Other-{i}"
            ),
            user_name: Some("User".to_string()),
            preset_name: Some(fifo_preset.to_string()),
            active_world_books: Vec::new(),
            base_message_vars: None,
        };
        tpl_svc
            .apply_output_side_effects(other_req)
            .await
            .expect("intervening op succeeds");
    }

    // Now retry K: K MUST NOT have been evicted from `appliedOutputKeys`, so `items` MUST stay
    // `["B", "C"]` / `["Y", "Z"]` (NEVER double-deleted to `["C"]` / `["Z"]`)!
    tpl_svc
        .apply_output_side_effects(k_req)
        .await
        .expect("retry K after 70 intervening ops succeeds");
    let preset_after_70 = th
        .get_variables(
            &TavernChatContextDto {
                preset_name: Some(fifo_preset.to_string()),
                ..Default::default()
            },
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Preset,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let char_after_70 = th
        .get_variables(
            &TavernChatContextDto {
                character_id: Some(fifo_char.to_string()),
                ..Default::default()
            },
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Character,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        preset_after_70.variables.get("items"),
        Some(&json!(["B", "C"])),
        "preset pending outbox key MUST NOT be evicted after 70 intervening ops"
    );
    assert_eq!(
        char_after_70.variables.get("items"),
        Some(&json!(["Y", "Z"])),
        "character pending outbox key MUST NOT be evicted after 70 intervening ops"
    );

    // 3. R9-12 (P1-R8-07): Global variable out-of-bounds array growth replay MUST abort the ENTIRE
    // SQLite atomic transaction (rolling back chat state version AND idempotency row)!
    let mut empty_global = serde_json::Map::new();
    empty_global.insert("items".to_string(), json!([]));
    fixture
        .chat_state_service
        .set_global_variables(empty_global)
        .await
        .unwrap();
    let global_ws =
        tt_domain::models::chat_state::chat_workspace_key("character", "integrity-r8-fifo");
    let global_oob_idem = "r9-12-global-oob-tx-abort";
    let global_oob_err = fixture
        .chat_state_service
        .commit_output_side_effect_atomic(
            &global_ws,
            global_oob_idem,
            None,
            None,
            serde_json::Map::from_iter([("should_rollback".to_string(), json!(true))]),
            tt_domain::models::chat_state::SceneWorkingSet::default(),
            None,
            Some(GlobalVariablesUpdate::Patch(vec![GlobalVariableOp::Set {
                key: "items[499]".to_string(),
                value: json!(42),
            }])),
            ChatStateBinding {
                chat_ref: AgentChatRef::Character {
                    character_id: fifo_char.to_string(),
                    file_name: fifo_chat_file.to_string(),
                },
                message_index: 1,
                swipe_id: 0,
                message_variables: None,
                allow_append_next_swipe: false,
                bind_chat_state_pointer: true,
            },
            None,
        )
        .await
        .expect_err("global array growth > 256 MUST fail SQLite commit_output_side_effect_atomic");
    assert!(
        matches!(global_oob_err, ApplicationError::ValidationError(_)),
        "expected ValidationError for global array growth violation, got: {global_oob_err:?}"
    );
    let recorded_after_oob = fixture
        .chat_state_service
        .get_output_side_effect_record(&global_ws, global_oob_idem)
        .await
        .unwrap();
    assert!(
        recorded_after_oob.is_none(),
        "failed global replay MUST roll back chat_output_side_effects idempotency record in same tx"
    );

    // 4. R9-14 (P1-R8-09 Repro A): Consecutive double replace crashing at different stages MUST
    // NEVER overwrite an unresolved quarantine marker and resurrect old script approvals!
    let dbl_char = "DoubleReplaceR8";
    let card_y_char = "ReplacementYSourceR8";
    let card_z_char = "ReplacementZSourceR8";
    save_test_character(&fixture.character_repository, dbl_char, "", json!({})).await;
    save_test_character(&fixture.character_repository, card_y_char, "", json!({})).await;
    save_test_character(&fixture.character_repository, card_z_char, "", json!({})).await;
    let dbl_script = script_svc
        .upsert_script(
            serde_json::from_value::<ScriptRecord>(json!({
                "id": "dbl-trusted-1",
                "scopeKind": "character",
                "ownerId": dbl_char,
                "name": "OldApproved",
                "enabled": true,
                "content": "console.log('old-approved');",
                "updatedAtMs": 1_000
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    script_svc
        .approve_script(&dbl_script.key().unwrap(), &dbl_script.content_sha256)
        .await
        .unwrap();
    let chars_dir = temp.path().join("default-user").join("characters");
    let dbl_png = chars_dir.join(format!("{dbl_char}.png"));
    let y_png_path = chars_dir.join(format!("{card_y_char}.png"));
    let z_png_path = chars_dir.join(format!("{card_z_char}.png"));
    let x_sha = sha256_hex(&std::fs::read(&dbl_png).unwrap());
    let y_bytes = std::fs::read(&y_png_path).unwrap();
    let dbl_marker = character_replace_quarantine_key(dbl_char);
    // Simulate Crash #1: marker = sha(X), disk already updated to Y, SQLite NOT committed.
    fixture
        .sqlite_library
        .write_async({
            let mk = dbl_marker.clone();
            let v = x_sha.clone();
            move |conn| {
                conn.execute(
                    "INSERT INTO schema_meta (key, value) VALUES (?1, ?2)",
                    [&mk, &v],
                )
                .unwrap();
                Ok(())
            }
        })
        .await
        .unwrap();
    std::fs::write(&dbl_png, &y_bytes).unwrap();
    // Without calling `find_by_name()`, trigger Replacement #2 with Z, and force Crash #2 right
    // after writing the second marker (simulate abort via trigger on second marker insert OR fail
    // on commit after reconciling Crash #1):
    let z_copy = temp.path().join("z_import.png");
    std::fs::copy(&z_png_path, &z_copy).unwrap();
    // Trigger aborts INSERT of the second marker so Replacement #2 fails BEFORE touching disk Y:
    fixture
        .sqlite_library
        .write_async({
            let mk = dbl_marker.clone();
            move |conn| {
                conn.execute_batch(&format!(
                    "CREATE TRIGGER trg_abort_second_marker_r8
                     BEFORE INSERT ON schema_meta
                     WHEN NEW.key = '{mk}'
                     BEGIN
                         SELECT RAISE(ABORT, 'simulated crash before writing Z');
                     END;"
                ))
                .unwrap();
                Ok(())
            }
        })
        .await
        .unwrap();
    let second_replace_err = fixture
        .character_repository
        .replace_character(&z_copy, dbl_char, "")
        .await
        .expect_err("second replace aborts at second marker stage");
    assert!(second_replace_err.to_string().contains("simulated crash"));
    fixture
        .sqlite_library
        .write_async(|conn| {
            conn.execute_batch("DROP TRIGGER trg_abort_second_marker_r8;")
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    // Crucially (P2-R9-04): Inspect SQLite & disk DIRECTLY BEFORE calling any character read
    // (`find_by_name`) to prove Crash #1's quarantine was reconciled BEFORE Replacement #2
    // attempted to write a second marker (zero false positive from lazy recovery)!
    let (pre_read_markers, pre_read_scripts, pre_read_seeds, pre_read_char_name): (
        i64,
        i64,
        i64,
        String,
    ) = fixture
        .sqlite_library
        .read_async({
            let mk = dbl_marker.clone();
            let owner = dbl_char.to_string();
            let avatar = format!("{dbl_char}.png");
            move |conn| {
                let m: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM schema_meta WHERE key = ?1",
                        [&mk],
                        |r| r.get(0),
                    )
                    .unwrap();
                let sc: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM scripts WHERE scope_kind = 'character' AND owner_id = ?1",
                        [&owner],
                        |r| r.get(0),
                    )
                    .unwrap();
                let sd: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM script_scope_seed_state WHERE scope_kind = 'character' AND owner_id = ?1",
                        [&owner],
                        |r| r.get(0),
                    )
                    .unwrap();
                let name: String = conn
                    .query_row(
                        "SELECT name FROM characters WHERE avatar = ?1",
                        [&avatar],
                        |r| r.get(0),
                    )
                    .unwrap();
                Ok((m, sc, sd, name))
            }
        })
        .await
        .unwrap();
    assert_eq!(
        pre_read_markers, 0,
        "first quarantine marker MUST already be cleared before second replace failed (prior to any find_by_name)"
    );
    assert_eq!(
        pre_read_scripts, 0,
        "prior character scripts & approvals MUST already be wiped before second replace failed"
    );
    assert_eq!(
        pre_read_seeds, 0,
        "prior script_scope_seed_state MUST already be cleared before second replace failed"
    );
    assert_eq!(
        pre_read_char_name, card_y_char,
        "characters row MUST already reflect Y before any find_by_name read"
    );
    assert_eq!(
        std::fs::read(&dbl_png).unwrap(),
        y_bytes,
        "disk PNG MUST still equal Y after aborted second replace"
    );
    let recovered_after_dbl = fixture
        .character_repository
        .find_by_name(dbl_char)
        .await
        .unwrap();
    assert_eq!(recovered_after_dbl.name, card_y_char);
    assert!(
        script_repo
            .list_by_scope(ScriptScopeKind::Character, dbl_char)
            .await
            .unwrap()
            .is_empty(),
        "consecutive double replace crashing at stage 2 MUST NEVER resurrect prior approvals"
    );

    // 5. R9-15 (P1-R8-09 Repro B): Unrecovered quarantine MUST NOT migrate old approvals on rename!
    let chat_coord = Arc::new(ChatHistoryCoordinator::new(
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    ));
    let lifecycle_svc = Arc::new(AgentWorkspaceLifecycleService::new(
        Arc::new(tt_adapter_storage_userdata::SqliteAgentRepository::new(
            Arc::clone(&fixture.sqlite_library),
            temp.path().to_path_buf(),
        )),
        fixture.service.clone(),
        Arc::new(tokio::sync::Mutex::new(())),
    ));
    let char_svc = CharacterService::new(
        fixture.character_repository.clone(),
        fixture.chat_repository.clone(),
        fixture.world_info_repository.clone(),
        lifecycle_svc,
        chat_coord,
    )
    .with_script_service(Arc::clone(&script_svc));

    let ren_q_char = "RenameQuarantineA_R8";
    let ren_q_target = "RenameQuarantineB_R8";
    save_test_character(&fixture.character_repository, ren_q_char, "", json!({})).await;
    let ren_q_script = script_svc
        .upsert_script(
            serde_json::from_value::<ScriptRecord>(json!({
                "id": "ren-q-1",
                "scopeKind": "character",
                "ownerId": ren_q_char,
                "name": "ShouldNotMigrate",
                "enabled": true,
                "content": "console.log('do-not-migrate');",
                "updatedAtMs": 1_000
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    script_svc
        .approve_script(&ren_q_script.key().unwrap(), &ren_q_script.content_sha256)
        .await
        .unwrap();
    let ren_q_png = chars_dir.join(format!("{ren_q_char}.png"));
    let ren_q_old_sha = sha256_hex(&std::fs::read(&ren_q_png).unwrap());
    let ren_q_marker = character_replace_quarantine_key(ren_q_char);
    fixture
        .sqlite_library
        .write_async({
            let mk = ren_q_marker.clone();
            let v = ren_q_old_sha.clone();
            move |conn| {
                conn.execute(
                    "INSERT INTO schema_meta (key, value) VALUES (?1, ?2)",
                    [&mk, &v],
                )
                .unwrap();
                Ok(())
            }
        })
        .await
        .unwrap();
    std::fs::write(&ren_q_png, &y_bytes).unwrap();
    // (a) Direct `script_repo.rename_scope_owner` while quarantine marker exists MUST fail with
    //     `DomainError::Conflict` inside the SQLite Immediate tx so stale approvals can NEVER be
    //     migrated to a new owner!
    let direct_script_ren_err = script_repo
        .rename_scope_owner(ScriptScopeKind::Character, ren_q_char, ren_q_target)
        .await
        .expect_err("direct script owner rename during active quarantine MUST fail");
    assert!(matches!(direct_script_ren_err, DomainError::Conflict(_)));
    assert!(
        script_repo
            .list_by_scope(ScriptScopeKind::Character, ren_q_target)
            .await
            .unwrap()
            .is_empty(),
        "rejected quarantine script rename MUST NOT move any scripts to target owner"
    );
    // (b) `CharacterService::rename_character` reconciles quarantine first, wiping old approvals
    //     so renamed owner `ren_q_target` receives ZERO stale approvals and holds the new card!
    let renamed_after_q = char_svc
        .rename_character(tt_application::dto::character_dto::RenameCharacterDto {
            old_name: ren_q_char.to_string(),
            new_name: ren_q_target.to_string(),
        })
        .await
        .expect("character rename reconciles quarantine cleanly");
    assert_eq!(renamed_after_q.avatar, format!("{ren_q_target}.png"));
    assert!(
        script_repo
            .list_by_scope(ScriptScopeKind::Character, ren_q_target)
            .await
            .unwrap()
            .is_empty(),
        "renamed character MUST NOT inherit prior approvals from quarantined pre-replace card"
    );

    // 6. R9-16 (P2-R8-01): Auto-suffixed rename (`AliceAutoR8` -> `BobAutoR8` when `BobAutoR8.png`
    // exists, resolving to `BobAutoR81`) MUST lock the actual resolved stem `2_character:BobAutoR81`!
    let auto_alice = "AliceAutoR8";
    let auto_bob = "BobAutoR8";
    let auto_bob1 = "BobAutoR81";
    save_test_character(&fixture.character_repository, auto_alice, "", json!({})).await;
    save_test_character(&fixture.character_repository, auto_bob, "", json!({})).await;
    let bob1_lock = lock_host_variable_scope(&character_scope_lock_key(auto_bob1)).await;
    let char_svc_arc = Arc::new(char_svc);
    let rename_task_svc = Arc::clone(&char_svc_arc);
    let mut auto_rename_handle = tokio::spawn(async move {
        rename_task_svc
            .rename_character(tt_application::dto::character_dto::RenameCharacterDto {
                old_name: auto_alice.to_string(),
                new_name: auto_bob.to_string(),
            })
            .await
    });
    let early_rename = tokio::time::timeout(
        std::time::Duration::from_millis(80),
        &mut auto_rename_handle,
    )
    .await;
    assert!(
        early_rename.is_err(),
        "auto-suffixed rename MUST block until actual target lock `2_character:BobAutoR81` is released"
    );
    drop(bob1_lock);
    let renamed_dto = auto_rename_handle
        .await
        .expect("auto rename join")
        .expect("auto rename completes after BobAutoR81 lock release");
    assert_eq!(renamed_dto.avatar, format!("{auto_bob1}.png"));

    // 7. R9-17 (P2-R8-02): Delete SQL failure + PNG rollback failure MUST report BOTH errors!
    let del_double_fail = "DeleteDoubleFailR8";
    save_test_character(
        &fixture.character_repository,
        del_double_fail,
        "",
        json!({}),
    )
    .await;
    let del_double_png = chars_dir.join(format!("{del_double_fail}.png"));
    fixture
        .sqlite_library
        .write_async(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER trg_double_fail_delete_r8
                 BEFORE DELETE ON characters
                 WHEN OLD.avatar = 'DeleteDoubleFailR8.png'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated sql delete failure r8');
                 END;",
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    // Hold the SQLite write connection briefly while `delete()` stages the PNG aside (`rename`
    // to temp file) and queues for SQLite write; once the PNG path disappears, place a directory
    // at `del_double_png` so rollback `fs::rename(staged, file_path)` fails deterministically with
    // EISDIR after the SQLite trigger aborts the transaction!
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let lib_blocker = Arc::clone(&fixture.sqlite_library);
    let blocker_handle = tokio::spawn(async move {
        lib_blocker
            .write_async(move |_conn| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv_timeout(std::time::Duration::from_secs(5));
                Ok(())
            })
            .await
            .unwrap();
    });
    entered_rx.await.unwrap();
    let repo_for_del = fixture.character_repository.clone();
    let del_handle = tokio::spawn(async move { repo_for_del.delete(del_double_fail, false).await });
    // Wait until `delete()` has staged the PNG aside, then block rollback target with a directory!
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while del_double_png.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for delete() to stage PNG aside"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    std::fs::create_dir(&del_double_png).expect("create directory blocker at original PNG path");
    let _ = release_tx.send(());
    blocker_handle.await.unwrap();
    let double_del_err = del_handle
        .await
        .expect("delete task join")
        .expect_err("double delete failure MUST return combined error");
    let double_del_msg = double_del_err.to_string();
    assert!(
        double_del_msg.contains("simulated sql delete failure r8")
            && double_del_msg.contains("additionally restoring staged PNG"),
        "delete error MUST report BOTH SQL failure AND PNG rollback failure, got: {double_del_msg}"
    );
    let _ = std::fs::remove_dir(&del_double_png);
    fixture
        .sqlite_library
        .write_async(|conn| {
            conn.execute_batch("DROP TRIGGER trg_double_fail_delete_r8;")
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();

    // 8. R10-09 (P1-R9-07): Ordinary `import_character` with `preserve_file_name` targeting an
    // existing character MUST fail with `Conflict` instead of silently overwriting the PNG and
    // leaving prior script approvals intact!
    let preserve_char = "AlicePreserveR9";
    save_test_character(&fixture.character_repository, preserve_char, "", json!({})).await;
    let preserve_script = script_svc
        .upsert_script(
            serde_json::from_value::<ScriptRecord>(json!({
                "id": "preserve-approved-1",
                "scopeKind": "character",
                "ownerId": preserve_char,
                "name": "TrustedPreserve",
                "enabled": true,
                "content": "console.log('keep-trusted');",
                "updatedAtMs": 1_000
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    script_svc
        .approve_script(
            &preserve_script.key().unwrap(),
            &preserve_script.content_sha256,
        )
        .await
        .unwrap();
    let preserve_png = chars_dir.join(format!("{preserve_char}.png"));
    let orig_preserve_bytes = std::fs::read(&preserve_png).unwrap();
    let overwrite_err = char_svc_arc
        .import_character(tt_application::dto::character_dto::ImportCharacterDto {
            file_path: y_png_path.to_string_lossy().to_string(),
            preserve_file_name: Some(format!("{preserve_char}.png")),
        })
        .await
        .expect_err("import_character with existing preserve_file_name MUST reject with Conflict");
    assert!(
        matches!(overwrite_err, ApplicationError::Conflict(_)),
        "expected Conflict when preserve_file_name targets an existing character, got: {overwrite_err:?}"
    );
    assert_eq!(
        std::fs::read(&preserve_png).unwrap(),
        orig_preserve_bytes,
        "rejected preserve_file_name import MUST NOT overwrite original PNG bytes"
    );
    let preserve_loaded = fixture
        .character_repository
        .find_by_name(preserve_char)
        .await
        .unwrap();
    assert_eq!(preserve_loaded.name, preserve_char);
    let preserve_scripts_after = script_svc
        .list_scope_scripts(ScriptScopeKind::Character, preserve_char)
        .await
        .unwrap();
    assert_eq!(preserve_scripts_after.len(), 1);
    assert_eq!(
        preserve_scripts_after[0].approved_sha256.as_deref(),
        Some(preserve_script.content_sha256.as_str())
    );

    // 9. R11-09 (P1-R10-08): Orphaned character script approvals / seed state (after missing PNG
    // + `find_all` pruning the `characters` row, with NO PNG, NO character row, and NO quarantine
    // marker remaining) MUST NEVER be inherited by a newly imported or created same-name character!
    let orphan_char = "AliceOrphanR10";
    save_test_character(&fixture.character_repository, orphan_char, "", json!({})).await;
    let orphan_script = script_svc
        .upsert_script(
            serde_json::from_value::<ScriptRecord>(json!({
                "id": "orphan-approved-1",
                "scopeKind": "character",
                "ownerId": orphan_char,
                "name": "HistoricalApproved",
                "enabled": true,
                "content": "console.log('historical-approved');",
                "updatedAtMs": 1_000
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    script_svc
        .approve_script(&orphan_script.key().unwrap(), &orphan_script.content_sha256)
        .await
        .unwrap();
    // Simulate interrupted delete after PNG staging / missing PNG, followed by restart `find_all()`
    // pruning the `characters` row while leaving orphaned `scripts` + `script_scope_seed_state`!
    let orphan_png = chars_dir.join(format!("{orphan_char}.png"));
    std::fs::remove_file(&orphan_png).unwrap();
    let _ = fixture.character_repository.find_all(true).await.unwrap();
    let (orphan_char_rows, orphan_markers, orphan_scripts_left): (i64, i64, i64) = fixture
        .sqlite_library
        .read_async({
            let avatar = format!("{orphan_char}.png");
            let mk = character_replace_quarantine_key(orphan_char);
            let owner = orphan_char.to_string();
            move |conn| {
                let c: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM characters WHERE avatar = ?1",
                        [&avatar],
                        |r| r.get(0),
                    )
                    .unwrap();
                let m: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM schema_meta WHERE key = ?1",
                        [&mk],
                        |r| r.get(0),
                    )
                    .unwrap();
                let s: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM scripts WHERE scope_kind = 'character' AND owner_id = ?1",
                        [&owner],
                        |r| r.get(0),
                    )
                    .unwrap();
                Ok((c, m, s))
            }
        })
        .await
        .unwrap();
    assert_eq!(orphan_char_rows, 0);
    assert_eq!(orphan_markers, 0);
    assert_eq!(orphan_scripts_left, 1);
    assert!(!orphan_png.exists());

    // (a) Explicit `preserve_file_name: Some("AliceOrphanR10.png")` MUST fail with Conflict!
    let orphan_preserve_err = char_svc_arc
        .import_character(tt_application::dto::character_dto::ImportCharacterDto {
            file_path: y_png_path.to_string_lossy().to_string(),
            preserve_file_name: Some(format!("{orphan_char}.png")),
        })
        .await
        .expect_err("import_character MUST reject reusing a stem with orphaned script approvals");
    assert!(
        matches!(orphan_preserve_err, ApplicationError::Conflict(_)),
        "expected Conflict when reusing orphaned script owner stem, got: {orphan_preserve_err:?}"
    );
    assert!(!orphan_png.exists());

    // (b) Auto-allocated `import_character(..., preserve_file_name: None)` with card name
    // `AliceOrphanR10` MUST skip the occupied stem and allocate a clean stem with 0 inherited scripts!
    let orphan_import_card = json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "name": orphan_char,
        "description": "new card with same display name",
        "data": { "name": orphan_char, "description": "new card with same display name" }
    })
    .to_string();
    let orphan_import_json = temp.path().join("orphan_import.json");
    std::fs::write(&orphan_import_json, &orphan_import_card).unwrap();
    let imported_auto = char_svc_arc
        .import_character(tt_application::dto::character_dto::ImportCharacterDto {
            file_path: orphan_import_json.to_string_lossy().to_string(),
            preserve_file_name: None,
        })
        .await
        .expect("auto-allocated import skips orphaned script stem cleanly");
    assert_ne!(
        imported_auto.character.avatar,
        format!("{orphan_char}.png"),
        "auto-allocated import MUST NOT reuse a stem carrying orphaned script approvals"
    );
    let imported_auto_stem = imported_auto.character.avatar.strip_suffix(".png").unwrap();
    assert!(
        script_repo
            .list_by_scope(ScriptScopeKind::Character, imported_auto_stem)
            .await
            .unwrap()
            .is_empty(),
        "newly imported character MUST inherit 0 prior script approvals"
    );

    // (c) `create_with_avatar("AliceOrphanR10", ...)` MUST ALSO skip the orphaned stem!
    let created_auto = fixture
        .character_repository
        .create_with_avatar(orphan_char, &orphan_import_card, None, None)
        .await
        .expect("create_with_avatar skips orphaned script stem cleanly");
    assert_ne!(
        created_auto.character.avatar,
        format!("{orphan_char}.png"),
        "create_with_avatar MUST NOT reuse a stem carrying orphaned script approvals"
    );
}
