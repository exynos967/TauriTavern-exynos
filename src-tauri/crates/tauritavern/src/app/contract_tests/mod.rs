use std::collections::{HashMap, VecDeque};
use std::io::Cursor;
use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use chrono::Utc;
use image::{DynamicImage, ImageFormat, RgbaImage};
use serde_json::{Value, json};
use tokio::fs;
use tokio::sync::{Mutex, Notify, watch};
use tokio_util::sync::CancellationToken;

use tt_adapter_http::HttpClientPool;
use tt_adapter_storage_core::sqlite::SqliteLibrary;
use tt_adapter_storage_core::{
    SqliteChatRepository, SqliteLlmConnectionRepository, SqliteMcpServerRepository,
    SqliteSecretRepository, SqliteSettingsRepository,
};
use tt_adapter_storage_userdata::png_card_metadata::{
    read_character_data_from_png, read_text_chunks_from_png, write_character_data_to_png,
};
use tt_adapter_storage_userdata::{
    FileSkillRepository, SqliteAgentProfileRepository, SqliteAgentRepository,
    SqliteCharacterRepository, SqliteWorldInfoRepository,
};
use tt_adapter_tokenization::MiktikTokenizerRepository;
use tt_adapter_triviumdb::TriviumDatabaseBackend;
use tt_adapter_vector::RedbVectorStore;
use tt_adapter_workspace_shell::WorkspaceShellEngine;
use tt_application::dto::agent_dto::{
    AgentResolveChatCommitDto, AgentResolvePersistentStateMetadataUpdateDto, AgentRunHandleDto,
    AgentSkillScopeRefsDto, AgentStartRunDto, AgentStartRunOptionsDto,
};
use tt_application::dto::character_dto::{
    CharacterLorebookAdoptionChoice, CharacterLorebookAdoptionDto, CreateCharacterDto,
    ExportCharacterContentDto, ImportCharacterDto, MergeCharacterCardDataDto, RenameCharacterDto,
    ReplaceCharacterDto, ResolveCharacterLorebookAdoptionDto, UpdateAvatarDto,
    UpdateCharacterCardDataDto,
};
use tt_application::dto::chat_completion_dto::ChatCompletionGenerateRequestDto;
use tt_application::errors::ApplicationError;
use tt_application::services::agent_model_gateway::{
    AgentModelExchange, AgentModelGateway, AgentModelStreamDelta, decode_chat_completion_response,
};
use tt_application::services::agent_profile_service::{
    AgentProfileResolveInput, AgentProfileService,
};
use tt_application::services::agent_runtime_service::AgentRuntimeService;
use tt_application::services::agent_tools::BuiltinAgentToolRegistry;
use tt_application::services::agent_workspace_lifecycle_service::{
    AgentRunActivity, AgentWorkspaceLifecycleService,
};
use tt_application::services::character_service::CharacterService;
use tt_application::services::chat_history_coordinator::ChatHistoryCoordinator;
use tt_application::services::chat_state_service::ChatStateService;
use tt_application::services::context_compiler_service::ContextCompilerService;
use tt_application::services::database_service::DatabaseService;
use tt_application::services::embedding_service::EmbeddingService;
use tt_application::services::llm_connection_service::LlmConnectionService;
use tt_application::services::mcp_service::McpService;
use tt_application::services::skill_service::SkillService;
use tt_application::services::tokenization_service::TokenizationService;
use tt_application::services::world_info_engine_service::WorldInfoEngineService;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::agent::profile::{
    AgentDelegationPolicy, AgentProfileId, DEFAULT_AGENT_PROFILE_ID,
};
use tt_domain::models::agent::{
    AgentChatRef, AgentModelContentPart, AgentModelRequest, AgentRun, AgentRunEventLevel,
    AgentRunPresentation, AgentRunStatus, WorkspacePath,
};
use tt_domain::models::chat::Chat;
use tt_domain::models::mcp::{
    McpEndpoint, McpProtocolVersionPreference, McpRequestHeaders, McpToolPermission,
};
use tt_domain::models::preset::PresetType;
use tt_ports::mcp::{
    McpCallIssue, McpCallOutcome, McpDiscoveredTool, McpDiscoveryResult, McpGateway,
    McpKnownResponse, McpTextContent, McpToolCallResult,
};
use tt_ports::repositories::agent_profile_repository::AgentProfileRepository;
use tt_ports::repositories::agent_run_repository::{AgentRunEventReadQuery, AgentRunRepository};
use tt_ports::repositories::agent_workspace_lifecycle_repository::AgentWorkspaceLifecycleRepository;
use tt_ports::repositories::chat_repository::ChatRepository;
use tt_ports::repositories::chat_state_repository::ChatStateRepository;
use tt_ports::repositories::group_chat_repository::GroupChatRepository;
use tt_ports::repositories::preset_repository::PresetRepository;
use tt_ports::repositories::vector_repository::{
    LocalEmbeddingRepository, LocalEmbeddingRequest, RemoteEmbeddingBatch, RemoteEmbeddingCatalog,
    RemoteEmbeddingRepository, RemoteEmbeddingRequest, VectorRepository,
};
use tt_ports::repositories::workspace_repository::WorkspaceRepository;
use tt_ports::repositories::world_info_repository::WorldInfoRepository;

const AGENT_CONTRACT_ASYNC_TIMEOUT: Duration = Duration::from_secs(5);

mod agent_runtime;
mod character;
mod compat_runtime;
mod data_archive;
mod host_resources;
mod native_engine;
mod native_shell_commit;
mod profile_migration;
mod safe_mode;
mod settings;
mod sync_selective;
mod world_info;

struct NotifyingAgentRunRepository {
    inner: Arc<SqliteAgentRepository>,
    notify: Arc<Notify>,
    fail_append_event_type: std::sync::Mutex<Option<(String, String)>>,
}

impl NotifyingAgentRunRepository {
    fn new(inner: Arc<SqliteAgentRepository>) -> Self {
        Self {
            inner,
            notify: Arc::new(Notify::new()),
            fail_append_event_type: std::sync::Mutex::new(None),
        }
    }

    fn fail_append_event_for(&self, event_type: &str, message: &str) {
        *self.fail_append_event_type.lock().unwrap() =
            Some((event_type.to_string(), message.to_string()));
    }
}

impl Deref for NotifyingAgentRunRepository {
    type Target = SqliteAgentRepository;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[async_trait]
impl AgentRunRepository for NotifyingAgentRunRepository {
    async fn create_run(&self, run: &AgentRun) -> Result<(), DomainError> {
        let result = self.inner.create_run(run).await;
        if result.is_ok() {
            self.notify.notify_waiters();
        }
        result
    }

    async fn load_run(&self, run_id: &str) -> Result<AgentRun, DomainError> {
        self.inner.load_run(run_id).await
    }

    async fn list_runs(
        &self,
        query: tt_ports::repositories::agent_run_repository::AgentRunListQuery,
    ) -> Result<Vec<AgentRun>, DomainError> {
        self.inner.list_runs(query).await
    }

    async fn list_all_runs(&self) -> Result<Vec<AgentRun>, DomainError> {
        self.inner.list_all_runs().await
    }

    async fn inspect_run_storage(
        &self,
        run: &AgentRun,
    ) -> Result<tt_ports::repositories::agent_run_repository::AgentRunStorageStats, DomainError>
    {
        self.inner.inspect_run_storage(run).await
    }

    async fn slim_run_heavy_artifacts(
        &self,
        run: &AgentRun,
    ) -> Result<tt_ports::repositories::agent_run_repository::AgentRunStorageEntryStats, DomainError>
    {
        self.inner.slim_run_heavy_artifacts(run).await
    }

    async fn delete_run(
        &self,
        run: &AgentRun,
    ) -> Result<tt_ports::repositories::agent_run_repository::AgentRunStorageEntryStats, DomainError>
    {
        let result = self.inner.delete_run(run).await;
        if result.is_ok() {
            self.notify.notify_waiters();
        }
        result
    }

    async fn load_run_summary_projection(
        &self,
        run_id: &str,
    ) -> Result<Option<tt_domain::models::agent::AgentRunSummaryProjection>, DomainError> {
        self.inner.load_run_summary_projection(run_id).await
    }

    async fn save_run_summary_projection(
        &self,
        projection: &tt_domain::models::agent::AgentRunSummaryProjection,
    ) -> Result<(), DomainError> {
        self.inner.save_run_summary_projection(projection).await
    }

    async fn save_run(&self, run: &AgentRun) -> Result<(), DomainError> {
        let result = self.inner.save_run(run).await;
        if result.is_ok() {
            self.notify.notify_waiters();
        }
        result
    }

    async fn save_run_checkpoint(&self, run_id: &str, data: &[u8]) -> Result<(), DomainError> {
        let result = self.inner.save_run_checkpoint(run_id, data).await;
        if result.is_ok() {
            self.notify.notify_waiters();
        }
        result
    }

    async fn load_run_checkpoint(&self, run_id: &str) -> Result<Option<Vec<u8>>, DomainError> {
        self.inner.load_run_checkpoint(run_id).await
    }

    async fn reset_event_sequence(&self, run_id: &str) -> Result<(), DomainError> {
        self.inner.reset_event_sequence(run_id).await
    }

    async fn append_event(
        &self,
        run_id: &str,
        level: AgentRunEventLevel,
        event_type: &str,
        payload: Value,
    ) -> Result<tt_domain::models::agent::AgentRunEvent, DomainError> {
        if let Some((target_type, message)) = self.fail_append_event_type.lock().unwrap().clone()
            && target_type == event_type
        {
            return Err(DomainError::InternalError(message));
        }
        let result = self
            .inner
            .append_event(run_id, level, event_type, payload)
            .await;
        if result.is_ok() {
            self.notify.notify_waiters();
        }
        result
    }

    async fn read_events(
        &self,
        run_id: &str,
        query: AgentRunEventReadQuery,
    ) -> Result<Vec<tt_domain::models::agent::AgentRunEvent>, DomainError> {
        self.inner.read_events(run_id, query).await
    }

    async fn read_all_events(
        &self,
        run_id: &str,
    ) -> Result<Vec<tt_domain::models::agent::AgentRunEvent>, DomainError> {
        self.inner.read_all_events(run_id).await
    }
}

struct AgentRuntimeFixture {
    sqlite_library: Arc<SqliteLibrary>,
    service: Arc<AgentRuntimeService>,
    agent_repository: Arc<NotifyingAgentRunRepository>,
    chat_repository: Arc<SqliteChatRepository>,
    character_repository:
        Arc<dyn tt_ports::repositories::character_repository::CharacterRepository>,
    world_info_repository: Arc<SqliteWorldInfoRepository>,
    vector_store: Arc<RedbVectorStore>,
    settings_repository: Arc<SqliteSettingsRepository>,
    llm_connection_service: Arc<LlmConnectionService>,
    world_info_engine: Arc<WorldInfoEngineService>,
    chat_state_service: Arc<ChatStateService>,
    prompt_template_service:
        Arc<tt_application::services::prompt_template_service::PromptTemplateService>,
    regex_service: Arc<tt_application::services::regex_service::RegexService>,
    context_compiler: Arc<ContextCompilerService>,
    database_service: Arc<DatabaseService>,
    profile_service: Arc<AgentProfileService>,
    preset_repository: Arc<TestPresetRepository>,
    model_gateway: Arc<MockAgentModelGateway>,
    mcp_service: Arc<McpService>,
    mcp_gateway: Arc<ContractMcpGateway>,
    extension_tools: Arc<crate::infrastructure::agent_extension_tools::AgentExtensionTools>,
}

/// Deterministic offline embedding repository for contract tests (fixed 8-dim trigram hash vectors).
struct DeterministicTestEmbeddingRepository;

fn deterministic_embed(text: &str) -> Vec<f32> {
    let mut vec = vec![0.0_f32; 8];
    let lower = text.to_lowercase();
    let chars: Vec<char> = lower.chars().collect();
    if chars.is_empty() {
        vec[0] = 1.0;
        return vec;
    }
    let len = vec.len();
    for window in chars.windows(2) {
        let mut h = 2166136261u32;
        for &c in window {
            h ^= c as u32;
            h = h.wrapping_mul(16777619);
        }
        vec[(h as usize) % len] += 1.0;
    }
    let norm: f32 = vec.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > 0.0 {
        for v in &mut vec {
            *v /= norm;
        }
    } else {
        vec[0] = 1.0;
    }
    vec
}

#[async_trait]
impl LocalEmbeddingRepository for DeterministicTestEmbeddingRepository {
    async fn embed(&self, request: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
        Ok(request
            .texts
            .iter()
            .map(|t| deterministic_embed(t))
            .collect())
    }
}

#[async_trait]
impl RemoteEmbeddingRepository for DeterministicTestEmbeddingRepository {
    async fn embed(
        &self,
        request: RemoteEmbeddingRequest,
    ) -> Result<RemoteEmbeddingBatch, DomainError> {
        Ok(RemoteEmbeddingBatch {
            embeddings: request
                .texts
                .iter()
                .map(|t| deterministic_embed(t))
                .collect(),
            reported_model: Some("test-remote-embed".to_string()),
        })
    }

    async fn list_models(
        &self,
        _catalog: RemoteEmbeddingCatalog,
    ) -> Result<Vec<Value>, DomainError> {
        Ok(Vec::new())
    }
}

async fn character_service(root: &Path) -> CharacterService {
    character_service_with_world_repository(root).await.0
}

async fn character_service_with_world_repository(
    root: &Path,
) -> (CharacterService, Arc<SqliteWorldInfoRepository>) {
    let (service, world_repository, _) = character_service_with_repositories(root, None).await;
    (service, world_repository)
}

async fn character_service_with_repositories(
    root: &Path,
    max_cache_bytes: Option<usize>,
) -> (
    CharacterService,
    Arc<SqliteWorldInfoRepository>,
    Arc<SqliteCharacterRepository>,
) {
    let default_user = root.join("default-user");
    let characters = default_user.join("characters");
    let default_avatar = default_user.join("default.png");
    fs::create_dir_all(&characters)
        .await
        .expect("create characters dir");
    fs::write(&default_avatar, minimal_png())
        .await
        .expect("write default avatar");

    let library = SqliteLibrary::open(root).expect("open sqlite library");
    let sqlite_chat_repository = Arc::new(SqliteChatRepository::new(
        Arc::clone(&library),
        Default::default(),
        Arc::default(),
        4 * 1024 * 1024,
    ));
    let mut sqlite_character_repository = SqliteCharacterRepository::new(
        Arc::clone(&library),
        characters,
        default_avatar,
        Arc::new(tt_adapter_media::MediaAvatarImageProcessor),
    );
    if let Some(max_bytes) = max_cache_bytes {
        sqlite_character_repository = sqlite_character_repository.with_max_cache_bytes(max_bytes);
    }
    let sqlite_character_repository = Arc::new(sqlite_character_repository);
    let character_repository: Arc<
        dyn tt_ports::repositories::character_repository::CharacterRepository,
    > = sqlite_character_repository.clone();
    let chat_repository: Arc<dyn ChatRepository> = sqlite_chat_repository.clone();
    let group_chat_repository: Arc<dyn GroupChatRepository> = sqlite_chat_repository;
    let chat_history_coordinator = Arc::new(ChatHistoryCoordinator::new(
        chat_repository.clone(),
        group_chat_repository,
    ));
    let world_repository = Arc::new(SqliteWorldInfoRepository::new(
        Arc::clone(&library),
        Arc::default(),
        4 * 1024 * 1024,
    ));
    let agent_repository = Arc::new(SqliteAgentRepository::new(
        library,
        root.join("_tauritavern/agent-workspaces"),
    ));
    let lifecycle_repository: Arc<dyn AgentWorkspaceLifecycleRepository> = agent_repository;
    let lifecycle_service = Arc::new(AgentWorkspaceLifecycleService::new(
        lifecycle_repository,
        Arc::new(NoActiveAgentRuns),
        Arc::new(Mutex::new(())),
    ));

    (
        CharacterService::new(
            character_repository,
            chat_repository,
            world_repository.clone(),
            lifecycle_service,
            chat_history_coordinator,
        ),
        world_repository,
        sqlite_character_repository,
    )
}

fn agent_runtime_fixture(root: &Path) -> AgentRuntimeFixture {
    agent_runtime_fixture_with_responses(root, default_agent_responses())
}

fn agent_runtime_fixture_with_responses(root: &Path, responses: Vec<Value>) -> AgentRuntimeFixture {
    agent_runtime_fixture_with_results(root, responses.into_iter().map(Ok).collect())
}

fn agent_runtime_fixture_with_results(
    root: &Path,
    responses: Vec<Result<Value, ApplicationError>>,
) -> AgentRuntimeFixture {
    agent_runtime_fixture_with_shell(root, responses, Arc::new(WorkspaceShellEngine))
}

fn agent_runtime_fixture_with_shell(
    root: &Path,
    responses: Vec<Result<Value, ApplicationError>>,
    shell: Arc<dyn tt_ports::workspace_shell::WorkspaceShell>,
) -> AgentRuntimeFixture {
    std::fs::create_dir_all(root.join("builtin-skills")).unwrap();
    let default_user = root.join("default-user");
    let library = SqliteLibrary::open(root).expect("open sqlite library");
    let sqlite_agent_repository = Arc::new(SqliteAgentRepository::new(
        Arc::clone(&library),
        root.join("_tauritavern/agent-workspaces"),
    ));
    let agent_repository = Arc::new(NotifyingAgentRunRepository::new(
        sqlite_agent_repository.clone(),
    ));
    let chat_sqlite_repository = Arc::new(SqliteChatRepository::new(
        Arc::clone(&library),
        Default::default(),
        Arc::default(),
        4 * 1024 * 1024,
    ));
    let profile_repository: Arc<dyn AgentProfileRepository> =
        Arc::new(SqliteAgentProfileRepository::new(Arc::clone(&library)));
    let preset_repository = Arc::new(TestPresetRepository::default());
    let profile_service = Arc::new(AgentProfileService::new(
        profile_repository,
        preset_repository.clone(),
        sqlite_agent_repository.clone(),
    ));
    let skill_service = Arc::new(SkillService::new(Arc::new(FileSkillRepository::new(
        root.join("_tauritavern/skills"),
        root.join("builtin-skills"),
    ))));
    let settings_repository = Arc::new(SqliteSettingsRepository::new(
        Arc::clone(&library),
        default_user.clone(),
        JsonDocument::default(),
        Default::default(),
        Arc::default(),
        4 * 1024 * 1024,
    ));
    let llm_connection_service = Arc::new(LlmConnectionService::new(
        Arc::new(SqliteLlmConnectionRepository::new(Arc::clone(&library))),
        settings_repository.clone(),
    ));
    let tokenization_service = Arc::new(TokenizationService::new(Arc::new(
        MiktikTokenizerRepository::new(
            root.join("tokenizers"),
            Arc::new(HttpClientPool::new("TauriTavern contract tests")),
        ),
    )));
    let world_info_repository = Arc::new(SqliteWorldInfoRepository::new(
        Arc::clone(&library),
        Arc::default(),
        4 * 1024 * 1024,
    ));
    let default_avatar = default_user.join("default.png");
    std::fs::create_dir_all(default_user.join("characters")).unwrap();
    if !default_avatar.exists() {
        std::fs::write(&default_avatar, minimal_png()).unwrap();
    }
    let character_repository: Arc<
        dyn tt_ports::repositories::character_repository::CharacterRepository,
    > = Arc::new(SqliteCharacterRepository::new(
        Arc::clone(&library),
        default_user.join("characters"),
        default_avatar,
        Arc::new(tt_adapter_media::MediaAvatarImageProcessor),
    ));
    let vector_dir = default_user.join("vectors");
    std::fs::create_dir_all(&vector_dir).unwrap();
    let vector_store = Arc::new(RedbVectorStore::with_cache_size(
        vector_dir.join("vectors-v2.redb"),
        4 * 1024 * 1024,
    ));
    let worldinfo_vector_repository: Arc<dyn VectorRepository> =
        Arc::new(vector_store.namespaced("worldinfo"));
    let embedding_repo = Arc::new(DeterministicTestEmbeddingRepository);
    let embedding_service = Arc::new(EmbeddingService::new(
        embedding_repo.clone(),
        embedding_repo,
        Arc::new(SqliteSecretRepository::new(Arc::clone(&library))),
        tt_domain::ios_policy::resolve_ios_policy_activation_report(
            tt_domain::ios_policy::IosPolicyScope::Ignored,
            None,
            None,
        )
        .expect("ignored ios policy report"),
    ));
    let database_service = Arc::new(DatabaseService::new(Arc::new(TriviumDatabaseBackend::new(
        root.join("_tauritavern/databases"),
    ))));
    let chat_state_service = Arc::new(ChatStateService::new(
        sqlite_agent_repository.clone() as Arc<dyn ChatStateRepository>,
        settings_repository.clone(),
    ));
    let world_info_engine = Arc::new(WorldInfoEngineService::new(
        world_info_repository.clone(),
        worldinfo_vector_repository,
        embedding_service,
        tokenization_service.clone(),
    ));
    let regex_service = Arc::new(tt_application::services::regex_service::RegexService::new(
        settings_repository.clone(),
        character_repository.clone(),
        preset_repository.clone(),
    ));
    let prompt_template_service = Arc::new(
        tt_application::services::prompt_template_service::PromptTemplateService::new(
            Arc::new(tt_adapter_prompt_template::QuickJsPromptTemplateEvaluator::new()),
            chat_state_service.clone(),
            world_info_repository.clone(),
            character_repository.clone(),
            chat_sqlite_repository.clone(),
            chat_sqlite_repository.clone(),
        ),
    );
    let context_compiler = Arc::new(ContextCompilerService::new(
        world_info_engine.clone(),
        chat_state_service.clone(),
        prompt_template_service.clone(),
        regex_service.clone(),
        character_repository.clone(),
        chat_sqlite_repository.clone(),
        chat_sqlite_repository.clone(),
        preset_repository.clone(),
        settings_repository.clone(),
        tokenization_service.clone(),
        llm_connection_service.clone(),
    ));
    let model_gateway = Arc::new(MockAgentModelGateway::with_results(responses));
    let mcp_gateway = Arc::new(ContractMcpGateway::default());
    let mcp_service = Arc::new(McpService::new(
        Arc::new(SqliteMcpServerRepository::new(Arc::clone(&library))),
        mcp_gateway.clone(),
        false,
    ));
    let extension_tools =
        Arc::new(crate::infrastructure::agent_extension_tools::AgentExtensionTools::default());
    let service = Arc::new(AgentRuntimeService::new(
        agent_repository.clone() as Arc<dyn AgentRunRepository>,
        sqlite_agent_repository.clone()
            as Arc<dyn tt_ports::repositories::agent_session_repository::AgentSessionRepository>,
        sqlite_agent_repository.clone() as Arc<dyn WorkspaceRepository>,
        chat_sqlite_repository.clone() as Arc<dyn ChatRepository>,
        chat_sqlite_repository.clone() as Arc<dyn GroupChatRepository>,
        skill_service,
        model_gateway.clone(),
        profile_service.clone(),
        llm_connection_service.clone(),
        context_compiler.clone(),
        world_info_engine.clone(),
        chat_state_service.clone(),
        prompt_template_service.clone(),
        mcp_service.clone(),
        shell,
        extension_tools.clone(),
        tokenization_service,
        Arc::new(tt_adapter_media::MediaToolImageNormalizer),
    ));

    AgentRuntimeFixture {
        sqlite_library: library,
        service,
        agent_repository,
        chat_repository: chat_sqlite_repository,
        character_repository,
        world_info_repository,
        vector_store,
        settings_repository,
        llm_connection_service,
        world_info_engine,
        chat_state_service,
        prompt_template_service,
        regex_service,
        context_compiler,
        database_service,
        profile_service,
        preset_repository,
        model_gateway,
        mcp_service,
        mcp_gateway,
        extension_tools,
    }
}

fn default_agent_responses() -> Vec<Value> {
    vec![
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "I will write the artifact.",
                    "tool_calls": [{
                        "id": "call_write",
                        "type": "function",
                        "function": {
                            "name": "workspace_write_file",
                            "arguments": "{\"path\":\"output/main.md\",\"content\":\"hello from real repo\"}"
                        }
                    }]
                }
            }]
        }),
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_finish",
                        "type": "function",
                        "function": {
                            "name": "workspace_finish",
                            "arguments": "{}"
                        }
                    }]
                }
            }]
        }),
    ]
}

async fn resolve_contract_profile(
    fixture: &AgentRuntimeFixture,
) -> tt_domain::models::agent::profile::ResolvedAgentProfile {
    let registry = BuiltinAgentToolRegistry::all();
    fixture
        .profile_service
        .resolve_profile(AgentProfileResolveInput {
            profile_id: Some("default-writer"),
            tool_catalog: registry.catalog(),
        })
        .await
        .expect("resolve default profile")
}

async fn start_contract_agent_run(
    fixture: &AgentRuntimeFixture,
    profile: &tt_domain::models::agent::profile::ResolvedAgentProfile,
    presentation: AgentRunPresentation,
    label: &str,
    stream: Option<bool>,
) -> AgentRunHandleDto {
    start_contract_agent_run_with_options(
        fixture,
        profile,
        label,
        AgentStartRunOptionsDto {
            stream,
            presentation: Some(presentation),
            ..Default::default()
        },
        Some(contract_frozen_run_input()),
    )
    .await
}

async fn start_contract_agent_run_with_options(
    fixture: &AgentRuntimeFixture,
    profile: &tt_domain::models::agent::profile::ResolvedAgentProfile,
    label: &str,
    options: AgentStartRunOptionsDto,
    frozen_run_input_snapshot: Option<Value>,
) -> AgentRunHandleDto {
    let request = chat_request(label);
    let file_name = format!("{label}.jsonl");
    let mut chat = Chat::new("User", "Alice");
    chat.file_name = Some(file_name.clone());
    fixture
        .chat_repository
        .save(&chat)
        .await
        .expect("save empty contract chat");
    fixture
        .service
        .start_run(AgentStartRunDto {
            chat_ref: AgentChatRef::Character {
                character_id: "Alice".to_string(),
                file_name,
            },
            stable_chat_id: format!("stable-{label}"),
            generation_type: "normal".to_string(),
            profile_id: Some(profile.id.as_str().to_string()),
            persist_base_state_id: None,
            prompt_snapshot: Some(json!({
                "contextPolicy": &profile.context,
                "chatCompletionPayload": request.payload,
            })),
            frozen_run_input_snapshot,
            generation_intent: None,
            skill_scope_refs: AgentSkillScopeRefsDto::default(),
            options,
        })
        .await
        .expect("start contract Agent run")
}

fn contract_frozen_run_input() -> Value {
    json!({
        "schemaVersion": 2, "kind": "tauritavern.agentFrozenRunInputSnapshot", "generationType": "normal",
        "promptInputs": { "messages": [], "extensionPrompts": {} },
        "worldInfoActivation": { "entries": [] },
        "macroContext": {},
        "currentPreset": {
            "apiId": "openai", "name": "Captured A",
            "settings": { "prompts": [{ "identifier": "main", "content": "Captured preset A" }] }
        },
        "currentModelConnection": {
            "schemaVersion": 1, "kind": "tauritavern.currentModelConnectionSnapshot",
            "settings": { "chat_completion_source": "openai", "model": "captured-model", "openai_model": "captured-model" }
        }
    })
}

async fn wait_for_terminal_agent_run(
    repository: &NotifyingAgentRunRepository,
    run_id: &str,
) -> AgentRun {
    tokio::time::timeout(AGENT_CONTRACT_ASYNC_TIMEOUT, async {
        loop {
            let notified = repository.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let run = repository.load_run(run_id).await.expect("load Agent run");
            if matches!(
                run.status,
                AgentRunStatus::Completed
                    | AgentRunStatus::PartialSuccess
                    | AgentRunStatus::Cancelled
                    | AgentRunStatus::Failed
            ) {
                return run;
            }
            notified.await;
        }
    })
    .await
    .expect("Agent run did not reach a terminal status")
}

fn contract_run(
    id: &str,
    presentation: AgentRunPresentation,
    profile: &tt_domain::models::agent::profile::ResolvedAgentProfile,
) -> AgentRun {
    AgentRun {
        id: id.to_string(),
        workspace_id: format!("{id}_workspace"),
        target: tt_domain::models::agent::AgentRunTarget::Chat(
            tt_domain::models::agent::AgentChatRunTarget {
                stable_chat_id: format!("{id}_stable_chat"),
                chat_ref: AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "Alice.png".to_string(),
                },
                generation_type: "normal".to_string(),
                skill_scope_refs: Default::default(),
                persist_base_state_id: None,
                input_message_count: None,
                presentation,
            },
        ),
        profile_id: Some(profile.id.as_str().to_string()),
        status: AgentRunStatus::Created,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

fn create_character(name: &str, extensions: Value) -> CreateCharacterDto {
    CreateCharacterDto {
        card_json: character_card(name, extensions).to_string(),
        file_name: Some(name.to_string()),
        primary_lorebook: None,
    }
}

fn character_card(name: &str, extensions: Value) -> Value {
    json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "name": name,
        "description": "description",
        "personality": "personality",
        "scenario": "scenario",
        "first_mes": "hello",
        "mes_example": "",
        "data": {
            "name": name,
            "description": "description",
            "personality": "personality",
            "scenario": "scenario",
            "first_mes": "hello",
            "mes_example": "",
            "creator": "",
            "creator_notes": "",
            "character_version": "",
            "alternate_greetings": [],
            "tags": [],
            "extensions": extensions,
        },
        "unknownTop": {
            "kept": true
        }
    })
}

fn user_settings(settings: Value) -> JsonDocument {
    JsonDocument::from_serialize(&settings).unwrap()
}

fn world_info(content: &str) -> Value {
    json!({
        "entries": {
            "1": {
                "uid": 1,
                "key": ["alpha"],
                "comment": "memo",
                "content": content,
                "order": 0,
                "position": 0,
                "disable": false
            }
        }
    })
}

fn character_book(name: &str, content: &str) -> Value {
    json!({
        "name": name,
        "entries": [{
            "uid": 1,
            "key": ["alpha"],
            "content": content,
            "extensions": {}
        }],
        "extensions": {}
    })
}

fn character_png(card: &Value) -> Vec<u8> {
    write_character_data_to_png(
        &minimal_png(),
        &serde_json::to_string(card).expect("serialize character card"),
    )
    .expect("write character card to png")
}

async fn read_stored_card(root: &Path, name: &str) -> Value {
    let stored_png = fs::read(root.join(format!("default-user/characters/{name}.png")))
        .await
        .expect("read stored character png");
    read_card_json(&stored_png)
}

fn read_card_json(png: &[u8]) -> Value {
    let card_json = read_character_data_from_png(png).expect("read character card from png");
    serde_json::from_str(&card_json).expect("parse character card json")
}

async fn execute_agent_loop_with_host_resolver<R>(
    service: Arc<AgentRuntimeService>,
    run_id: String,
    prompt_snapshot: Value,
    profile: tt_domain::models::agent::profile::ResolvedAgentProfile,
    cancel_receiver: &mut watch::Receiver<bool>,
    resolver: R,
) -> Result<(), ApplicationError>
where
    R: std::future::Future<Output = Result<(), ApplicationError>>,
{
    let (loop_result, resolver_result) =
        tokio::time::timeout(AGENT_CONTRACT_ASYNC_TIMEOUT, async {
            tokio::join!(
                service.execute_agent_loop_run_inner(
                    &run_id,
                    prompt_snapshot,
                    profile,
                    cancel_receiver,
                ),
                resolver,
            )
        })
        .await
        .expect("agent loop and host resolver timed out");
    resolver_result.expect("host resolver");
    loop_result
}

async fn resolve_chat_commits_and_persistent_state_update(
    service: Arc<AgentRuntimeService>,
    repository: Arc<NotifyingAgentRunRepository>,
    run_id: String,
    message_id: &'static str,
    rejected_call_ids: &[&str],
) -> Result<(), ApplicationError> {
    tokio::time::timeout(AGENT_CONTRACT_ASYNC_TIMEOUT, async {
        let mut resolved_commits = 0;
        loop {
            let notified = repository.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let events = read_agent_events(&repository, &run_id).await;
            for event in events
                .iter()
                .filter(|event| event.event_type == "chat_commit_requested")
                .skip(resolved_commits)
            {
                let call_id = event.payload["callId"].as_str().unwrap();
                let rejected = rejected_call_ids.contains(&call_id);
                service
                    .resolve_chat_commit(AgentResolveChatCommitDto {
                        run_id: run_id.clone(),
                        commit_id: event.payload["commitId"].as_str().unwrap().to_string(),
                        message_id: (!rejected).then(|| message_id.to_string()),
                        error: rejected.then(|| {
                            "agent.chat_commit_temporarily_unavailable: retry the commit"
                                .to_string()
                        }),
                    })
                    .await?;
                resolved_commits += 1;
            }
            if let Some(update_id) = events.iter().find_map(|event| {
                (event.event_type == "persistent_state_metadata_update_requested")
                    .then(|| event.payload["updateId"].as_str())
                    .flatten()
            }) {
                return service
                    .resolve_persistent_state_metadata_update(
                        AgentResolvePersistentStateMetadataUpdateDto {
                            run_id,
                            update_id: update_id.to_string(),
                            error: None,
                        },
                    )
                    .await;
            }
            notified.await;
        }
    })
    .await
    .map_err(|_| {
        ApplicationError::InternalError(
            "agent test timed out waiting for chat commits and persistent metadata update"
                .to_string(),
        )
    })?
}

async fn wait_for_event_type(
    repository: &NotifyingAgentRunRepository,
    run_id: &str,
    event_type: &str,
) {
    tokio::time::timeout(AGENT_CONTRACT_ASYNC_TIMEOUT, async {
        loop {
            let notified = repository.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if read_agent_events(repository, run_id)
                .await
                .iter()
                .any(|event| event.event_type == event_type)
            {
                return;
            }
            notified.await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{event_type} event timed out"));
}

async fn read_agent_events(
    repository: &SqliteAgentRepository,
    run_id: &str,
) -> Vec<tt_domain::models::agent::AgentRunEvent> {
    repository
        .read_events(
            run_id,
            AgentRunEventReadQuery {
                after_seq: Some(0),
                before_seq: None,
                limit: 300,
                invocation_id: None,
            },
        )
        .await
        .expect("read events")
}

async fn read_workspace_json(
    repository: &SqliteAgentRepository,
    run_id: &str,
    path: &str,
) -> Value {
    let file = repository
        .open_filesystem(run_id)
        .await
        .expect("open workspace")
        .read_text(&WorkspacePath::parse(path).expect("workspace path"))
        .await
        .expect("read workspace json");
    serde_json::from_str(&file.text).expect("parse workspace json")
}

async fn wait_for_closed_sessions(gateway: &MockAgentModelGateway, expected: Vec<String>) {
    let mut expected = expected;
    expected.sort();
    tokio::time::timeout(AGENT_CONTRACT_ASYNC_TIMEOUT, async {
        loop {
            let notified = gateway.closed_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let mut sessions = gateway.closed_sessions().await;
            sessions.sort();
            if sessions == expected {
                return;
            }
            notified.await;
        }
    })
    .await
    .expect("model sessions were not closed");
}

fn chat_request(user_content: &str) -> ChatCompletionGenerateRequestDto {
    ChatCompletionGenerateRequestDto::from_payload(
        json!({
            "chat_completion_source": "openai",
            "model": "test-model",
            "messages": [{
                "role": "system",
                "content": "Use the available Agent tools.",
                "_tauritavern_prompt_component": "agentSystemPrompt"
            }, {
                "role": "user",
                "content": user_content
            }]
        })
        .as_object()
        .cloned()
        .unwrap(),
    )
}

fn minimal_png() -> Vec<u8> {
    let image = DynamicImage::ImageRgba8(RgbaImage::new(1, 1));
    let mut output = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut output), ImageFormat::Png)
        .expect("build minimal png");
    output
}

struct NoActiveAgentRuns;

#[async_trait]
impl AgentRunActivity for NoActiveAgentRuns {
    async fn active_run_ids(&self) -> Result<Vec<String>, ApplicationError> {
        Ok(Vec::new())
    }

    async fn active_run_ids_for_workspace(
        &self,
        _workspace_id: &str,
    ) -> Result<Vec<String>, ApplicationError> {
        Ok(Vec::new())
    }
}

#[derive(Default)]
struct TestPresetRepository {
    presets: Mutex<HashMap<(String, PresetType), JsonDocument>>,
}

#[async_trait]
impl PresetRepository for TestPresetRepository {
    async fn save_preset(
        &self,
        name: &str,
        preset_type: &PresetType,
        preset: JsonDocument,
    ) -> Result<(), DomainError> {
        self.presets
            .lock()
            .await
            .insert((name.to_string(), preset_type.clone()), preset);
        Ok(())
    }

    async fn delete_preset(&self, name: &str, preset_type: &PresetType) -> Result<(), DomainError> {
        self.presets
            .lock()
            .await
            .remove(&(name.to_string(), preset_type.clone()));
        Ok(())
    }

    async fn preset_exists(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<bool, DomainError> {
        Ok(self
            .presets
            .lock()
            .await
            .contains_key(&(name.to_string(), preset_type.clone())))
    }

    async fn get_preset(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<Option<JsonDocument>, DomainError> {
        Ok(self
            .presets
            .lock()
            .await
            .get(&(name.to_string(), preset_type.clone()))
            .cloned())
    }

    async fn get_default_preset(
        &self,
        _name: &str,
        _preset_type: &PresetType,
    ) -> Result<Option<JsonDocument>, DomainError> {
        Ok(None)
    }
}

#[derive(Default)]
struct ContractMcpGateway {
    calls: Mutex<Vec<(String, serde_json::Map<String, Value>)>>,
    outcomes: Mutex<VecDeque<McpCallOutcome>>,
    wait_for_cancel: AtomicBool,
    call_started: tokio::sync::Notify,
}

#[async_trait]
impl McpGateway for ContractMcpGateway {
    async fn discover_tools(
        &self,
        _endpoint: &McpEndpoint,
        _request_headers: &McpRequestHeaders,
        _protocol_version: McpProtocolVersionPreference,
    ) -> Result<McpDiscoveryResult, DomainError> {
        Ok(McpDiscoveryResult {
            protocol_version: "2026-07-28".to_string(),
            server_name: Some("contract-mcp".to_string()),
            server_version: Some("1.0".to_string()),
            tools: vec![McpDiscoveredTool {
                native_name: "issue.create".to_string(),
                title: Some("Create issue".to_string()),
                description: Some("Create an issue in the contract fixture.".to_string()),
                input_schema: json!({
                    "type": "object",
                    "properties": { "title": { "type": "string" } },
                    "required": ["title"]
                }),
                output_schema: None,
                annotations: json!({ "readOnlyHint": false }),
            }],
            diagnostics: Vec::new(),
        })
    }

    async fn call_tool(
        &self,
        _endpoint: &McpEndpoint,
        _request_headers: &McpRequestHeaders,
        _protocol_version: McpProtocolVersionPreference,
        native_name: &str,
        arguments: serde_json::Map<String, Value>,
        cancel: CancellationToken,
    ) -> Result<McpCallOutcome, DomainError> {
        self.calls
            .lock()
            .await
            .push((native_name.to_string(), arguments));
        self.call_started.notify_one();
        if self.wait_for_cancel.load(Ordering::SeqCst) {
            cancel.cancelled().await;
        }
        if let Some(outcome) = self.outcomes.lock().await.pop_front() {
            return Ok(outcome);
        }
        Ok(McpCallOutcome::KnownResponse(McpKnownResponse::ToolResult(
            McpToolCallResult {
                images: Vec::new(),
                is_error: false,
                text: vec![McpTextContent {
                    index: 0,
                    text: format!("{}\nEnd of result.", "界".repeat(60_000)),
                }],
                structured_content: Some(json!({ "issueId": 42 })),
                diagnostics: Vec::new(),
            },
        )))
    }
}

struct MockAgentModelGateway {
    responses: Mutex<VecDeque<Result<Value, ApplicationError>>>,
    invocation_responses: Mutex<HashMap<String, VecDeque<Result<Value, ApplicationError>>>>,
    requests: Mutex<Vec<AgentModelRequest>>,
    request_count: watch::Sender<usize>,
    wait_for_cancel_on_request: AtomicUsize,
    stream_requests: Mutex<Vec<bool>>,
    closed_sessions: Mutex<Vec<String>>,
    closed_notify: Notify,
}

impl MockAgentModelGateway {
    fn with_results(responses: Vec<Result<Value, ApplicationError>>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            invocation_responses: Mutex::new(HashMap::new()),
            requests: Mutex::new(Vec::new()),
            request_count: watch::channel(0).0,
            wait_for_cancel_on_request: AtomicUsize::new(0),
            stream_requests: Mutex::new(Vec::new()),
            closed_sessions: Mutex::new(Vec::new()),
            closed_notify: Notify::new(),
        }
    }

    async fn requests(&self) -> Vec<AgentModelRequest> {
        self.requests.lock().await.clone()
    }

    async fn closed_sessions(&self) -> Vec<String> {
        self.closed_sessions.lock().await.clone()
    }

    async fn stream_requests(&self) -> Vec<bool> {
        self.stream_requests.lock().await.clone()
    }
}

#[async_trait]
impl AgentModelGateway for MockAgentModelGateway {
    async fn generate_with_cancel(
        &self,
        request: &AgentModelRequest,
        on_delta: Option<&mut (dyn FnMut(AgentModelStreamDelta) + Send)>,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<AgentModelExchange, ApplicationError> {
        self.stream_requests.lock().await.push(on_delta.is_some());
        let request_count = {
            let mut requests = self.requests.lock().await;
            requests.push(request.clone());
            requests.len()
        };
        self.request_count.send_replace(request_count);
        if self.wait_for_cancel_on_request.load(Ordering::SeqCst) == request_count {
            cancel.wait_for(|cancelled| *cancelled).await.map_err(|_| {
                ApplicationError::InternalError("mock cancellation channel closed".to_string())
            })?;
            return Err(ApplicationError::Cancelled(
                "model request cancelled".to_string(),
            ));
        }
        let invocation_id = request.provider_state["invocationId"]
            .as_str()
            .unwrap_or("");
        let response = match self
            .invocation_responses
            .lock()
            .await
            .get_mut(invocation_id)
        {
            Some(responses) => responses.pop_front(),
            None => self.responses.lock().await.pop_front(),
        };
        let response = response.ok_or_else(|| {
            ApplicationError::ValidationError(
                "mock_model.empty_responses: no response left".to_string(),
            )
        })??;
        let response = decode_chat_completion_response(response, &request.tools)?;
        Ok(AgentModelExchange {
            response,
            provider_state: request.provider_state.clone(),
        })
    }

    async fn close_session(&self, session_id: &str) {
        self.closed_sessions
            .lock()
            .await
            .push(session_id.to_string());
        self.closed_notify.notify_waiters();
    }
}

#[tokio::test]
async fn character_service_serialized_json_cache_evicts_with_repository_byte_budget() {
    let temp = tempfile::tempdir().expect("create temp dir");
    // Budget fits ~1 card + serialized JSON (~11 KiB), not all 5 cards.
    let max_bytes = 16 * 1024;
    let (service, _, repo) =
        character_service_with_repositories(temp.path(), Some(max_bytes)).await;

    for idx in 0..5 {
        let name = format!("BudgetCard{idx}");
        let card_json = json!({
            "spec": "chara_card_v2",
            "spec_version": "2.0",
            "name": name,
            "description": "z".repeat(1600),
            "data": { "name": name, "description": "z".repeat(1600) }
        })
        .to_string();
        service
            .create_character(CreateCharacterDto {
                card_json,
                file_name: Some(format!("BudgetCard{idx}")),
                primary_lorebook: None,
            })
            .await
            .expect("create character card");
    }

    let first_json = service
        .get_character_json("BudgetCard0")
        .await
        .expect("serialize BudgetCard0");
    let weak_first = Arc::downgrade(&first_json);
    drop(first_json);

    // Subsequent reads through CharacterService must evict BudgetCard0 and release its serialized JSON.
    for idx in 1..5 {
        let _ = service
            .get_character_json(&format!("BudgetCard{idx}"))
            .await
            .expect("serialize subsequent card");
    }

    assert!(repo.cached_memory_bytes().await <= max_bytes);
    assert!(
        weak_first.upgrade().is_none(),
        "CharacterService must not retain evicted serialized JSON beyond repository byte budget"
    );
}
