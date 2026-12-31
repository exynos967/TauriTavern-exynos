use serde::Deserialize;
use serde_json::Value;

use crate::app::AppState;
use crate::presentation::commands::helpers::map_command_error;
use crate::presentation::errors::CommandError;
use tt_application::services::compiled_turn_coordinator::ResolvedCompileScopes;
use tt_application::services::context_compiler_service::{
    CompileChatContextInput, CompiledContext, WorldInfoCompilerMode,
};
use tt_contracts::context_compiler::{
    ChatMetadataOverridesDto, CompilationMode, ExtensionPromptDto, ForcedWorldInfoEntryDto,
};
use tt_contracts::prompt_template::CommittedScopeUpdateDto;
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::world_info::WorldBookScope;
use tt_ports::repositories::chat_state_repository::ChatStateCommitOutcome;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompileChatContextDto {
    #[serde(default)]
    pub chat_ref: Option<AgentChatRef>,
    #[serde(default)]
    pub stable_chat_id: String,
    #[serde(default = "default_generation_type")]
    pub generation_type: String,
    #[serde(default)]
    pub preset_name: Option<String>,
    #[serde(default)]
    pub inline_preset: Option<Value>,
    #[serde(default)]
    pub connection_ref: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub user_name: Option<String>,
    #[serde(default)]
    pub persona_description: Option<String>,
    #[serde(default)]
    pub extra_world_books: Vec<String>,
    #[serde(default)]
    pub compilation_mode: CompilationMode,
    #[serde(default)]
    pub up_to_message_count: Option<usize>,
    #[serde(default)]
    pub world_info_budget_pct: Option<f64>,
    #[serde(default)]
    pub world_info_hard_token_cap: Option<usize>,
    #[serde(default = "default_true")]
    pub include_world_info: bool,
    #[serde(default = "default_true")]
    pub evaluate_ejs: bool,
    #[serde(default)]
    pub read_only_preview: bool,
    #[serde(default)]
    pub extension_prompts: Vec<ExtensionPromptDto>,
    #[serde(default)]
    pub active_character_name: Option<String>,
    #[serde(default)]
    pub group_member_names: Vec<String>,
    #[serde(default)]
    pub quiet_prompt: Option<String>,
    #[serde(default)]
    pub quiet_image: Option<String>,
    #[serde(default)]
    pub impersonate_prompt: Option<String>,
    #[serde(default)]
    pub continue_mode: bool,
    #[serde(default)]
    pub character_id: Option<String>,
    #[serde(default)]
    pub inline_messages: Option<Vec<Value>>,
    #[serde(default)]
    pub inline_header_meta: Option<Value>,
    #[serde(default)]
    pub group_generation_mode: Option<u8>,
    #[serde(default)]
    pub group_join_prefix: Option<String>,
    #[serde(default)]
    pub group_join_suffix: Option<String>,
    #[serde(default)]
    pub group_member_character_ids: Vec<String>,
    #[serde(default)]
    pub group_nudge_prompt: Option<String>,
    #[serde(default)]
    pub tool_token_overhead: usize,
    #[serde(default)]
    pub strip_old_tool_calls: bool,
    #[serde(default)]
    pub literal_tail_prompt: Option<String>,
    #[serde(default)]
    pub prompt_bias: Option<String>,
    #[serde(default)]
    pub prompt_bias_is_user: bool,
    #[serde(default)]
    pub continue_prefill: bool,
    #[serde(default)]
    pub forced_world_info_refs: Vec<ForcedWorldInfoEntryDto>,
    #[serde(default)]
    pub chat_metadata_overrides: Option<ChatMetadataOverridesDto>,
    #[serde(default)]
    pub names_behavior: Option<i32>,
    #[serde(default)]
    pub accepts_images: Option<bool>,
    #[serde(default)]
    pub reasoning_prefix: Option<String>,
    #[serde(default)]
    pub reasoning_suffix: Option<String>,
    #[serde(default)]
    pub reasoning_separator: Option<String>,
    #[serde(default)]
    pub reasoning_add_to_prompts: Option<bool>,
    #[serde(default)]
    pub reasoning_max_additions: Option<usize>,
    #[serde(default)]
    pub max_context: Option<usize>,
    #[serde(default)]
    pub max_response_tokens: Option<usize>,
    #[serde(default)]
    pub world_info_compiler_mode: Option<String>,
}

fn default_generation_type() -> String {
    "normal".to_string()
}

fn default_true() -> bool {
    true
}

pub(crate) fn into_compile_request(
    dto: CompileChatContextDto,
    read_only_preview: bool,
) -> CompileChatContextInput {
    let effective_preview =
        read_only_preview || dto.inline_messages.is_some() || dto.chat_ref.is_none();
    CompileChatContextInput {
        chat_ref: dto.chat_ref,
        stable_chat_id: dto.stable_chat_id,
        generation_type: dto.generation_type,
        preset_name: dto.preset_name,
        inline_preset: dto.inline_preset,
        connection_ref: dto.connection_ref,
        model_id: dto.model_id,
        user_name: dto.user_name,
        persona_description: dto.persona_description,
        extra_world_books: dto
            .extra_world_books
            .into_iter()
            .map(|name| (WorldBookScope::Global, name))
            .collect(),
        compilation_mode: dto.compilation_mode,
        read_only_preview: effective_preview,
        agent_system_prompt: None,
        agent_task_prompt: None,
        cache_scope_suffix: None,
        up_to_message_count: dto.up_to_message_count,
        world_info_budget_pct: dto.world_info_budget_pct,
        world_info_hard_token_cap: dto.world_info_hard_token_cap,
        include_world_info: dto.include_world_info,
        extension_prompts: dto.extension_prompts,
        evaluate_ejs: dto.evaluate_ejs,
        active_character_name: dto.active_character_name,
        group_member_names: dto.group_member_names,
        quiet_prompt: dto.quiet_prompt,
        quiet_image: dto.quiet_image,
        impersonate_prompt: dto.impersonate_prompt,
        continue_mode: dto.continue_mode,
        character_id: dto.character_id,
        inline_messages: dto.inline_messages,
        inline_header_meta: dto.inline_header_meta,
        group_generation_mode: dto.group_generation_mode,
        group_join_prefix: dto.group_join_prefix,
        group_join_suffix: dto.group_join_suffix,
        group_member_character_ids: dto.group_member_character_ids,
        group_nudge_prompt: dto.group_nudge_prompt,
        tool_token_overhead: dto.tool_token_overhead,
        strip_old_tool_calls: dto.strip_old_tool_calls,
        literal_tail_prompt: dto.literal_tail_prompt,
        prompt_bias: dto.prompt_bias,
        prompt_bias_is_user: dto.prompt_bias_is_user,
        continue_prefill: dto.continue_prefill,
        forced_world_info_refs: dto.forced_world_info_refs,
        chat_metadata_overrides: dto.chat_metadata_overrides,
        names_behavior: dto.names_behavior,
        accepts_images: dto.accepts_images,
        reasoning_prefix: dto.reasoning_prefix,
        reasoning_suffix: dto.reasoning_suffix,
        reasoning_separator: dto.reasoning_separator,
        reasoning_add_to_prompts: dto.reasoning_add_to_prompts,
        reasoning_max_additions: dto.reasoning_max_additions,
        max_context: dto.max_context,
        max_response_tokens: dto.max_response_tokens,
        world_info_compiler_mode: dto
            .world_info_compiler_mode
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(WorldInfoCompilerMode::parse_str),
    }
}

pub(crate) async fn resolve_compile_identities_and_locks(
    dto: &mut CompileChatContextDto,
    preview: bool,
    app_state: &AppState,
) -> Result<ResolvedCompileScopes, CommandError> {
    let effective_chat_ref = if dto.inline_messages.is_some() {
        None
    } else {
        dto.chat_ref.as_ref()
    };
    let error_context = if effective_chat_ref.is_none() {
        "Failed to resolve inline compile scope identities"
    } else {
        "Failed to resolve compile scope identities"
    };
    let resolved = app_state
        .services
        .runtime
        .compiled_turn_coordinator
        .resolve_and_lock_compile_scopes(
            effective_chat_ref,
            Some(&dto.stable_chat_id),
            dto.character_id.as_deref(),
            dto.active_character_name.as_deref(),
            dto.preset_name.as_deref(),
            dto.inline_preset.as_ref(),
            preview,
        )
        .await
        .map_err(map_command_error(error_context))?;

    dto.stable_chat_id = resolved.stable_chat_id.clone();
    dto.character_id = resolved.character_id.clone();
    dto.preset_name = resolved.preset_name.clone();
    Ok(resolved)
}

pub(crate) async fn commit_compiled_context_state_and_scopes(
    app_state: &AppState,
    stable_chat_id: &str,
    preview: bool,
    compiled: &CompiledContext,
) -> Result<(ChatStateCommitOutcome, Vec<CommittedScopeUpdateDto>), CommandError> {
    let outcome = app_state
        .services
        .runtime
        .compiled_turn_coordinator
        .commit_compiled_context_state_and_scopes(stable_chat_id, preview, compiled)
        .await
        .map_err(map_command_error("Failed to commit compiled chat context"))?;
    Ok((outcome.state_commit, outcome.committed_scopes))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use async_trait::async_trait;
    use serde_json::{Value, json};
    use tt_adapter_http::HttpClientPool;
    use tt_adapter_media::MediaAvatarImageProcessor;
    use tt_adapter_prompt_template::{QuickJsPromptTemplateEvaluator, QuickJsRegexFallback};
    use tt_adapter_storage_core::sqlite::SqliteLibrary;
    use tt_adapter_storage_core::{
        SqliteChatRepository, SqliteLlmConnectionRepository, SqlitePresetRepository,
        SqliteSecretRepository, SqliteSettingsRepository,
    };
    use tt_adapter_storage_userdata::{
        SqliteAgentRepository, SqliteCharacterRepository, SqliteWorldCompilerRepository,
        SqliteWorldInfoRepository,
    };
    use tt_adapter_tokenization::MiktikTokenizerRepository;
    use tt_adapter_vector::RedbVectorStore;
    use tt_application::services::chat_state_service::ChatStateService;
    use tt_application::services::context_compiler_service::{
        ContextCompilerService, WorldInfoCompilerMode,
    };
    use tt_application::services::embedding_service::EmbeddingService;
    use tt_application::services::llm_connection_service::LlmConnectionService;
    use tt_application::services::prompt_template_service::{
        HostVariableScopeCoordinator, PromptTemplateService,
    };
    use tt_application::services::regex_service::RegexService;
    use tt_application::services::tokenization_service::TokenizationService;
    use tt_application::services::world_compiler_service::WorldCompilerService;
    use tt_application::services::world_info_engine_service::WorldInfoEngineService;
    use tt_domain::errors::DomainError;
    use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
    use tt_domain::json_document::JsonDocument;
    use tt_domain::models::agent::AgentModelContentPart;
    use tt_domain::models::world_info::distill::refresh_entry_derived_fields;
    use tt_domain::models::world_info::{SelectiveLogic, WorldEntry};
    use tt_ports::repositories::chat_state_repository::ChatStateRepository;
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingRepository, LocalEmbeddingRequest, RemoteEmbeddingBatch,
        RemoteEmbeddingCatalog, RemoteEmbeddingRepository, RemoteEmbeddingRequest,
        VectorRepository,
    };
    use tt_ports::repositories::world_info_repository::WorldInfoRepository;

    use super::*;

    struct NoopEmbeddingRepo;

    #[async_trait]
    impl LocalEmbeddingRepository for NoopEmbeddingRepo {
        async fn embed(
            &self,
            request: LocalEmbeddingRequest,
        ) -> Result<Vec<Vec<f32>>, DomainError> {
            Ok(vec![vec![1.0_f32; 4]; request.texts.len()])
        }
    }

    #[async_trait]
    impl RemoteEmbeddingRepository for NoopEmbeddingRepo {
        async fn embed(
            &self,
            request: RemoteEmbeddingRequest,
        ) -> Result<RemoteEmbeddingBatch, DomainError> {
            Ok(RemoteEmbeddingBatch {
                embeddings: vec![vec![1.0_f32; 4]; request.texts.len()],
                reported_model: Some("noop".to_string()),
            })
        }

        async fn list_models(
            &self,
            _catalog: RemoteEmbeddingCatalog,
        ) -> Result<Vec<Value>, DomainError> {
            Ok(Vec::new())
        }
    }

    struct RealQuickJsCompilerFixture {
        compiler: Arc<ContextCompilerService>,
        world_info_repository: Arc<SqliteWorldInfoRepository>,
    }

    fn build_real_quickjs_fixture(root: &Path) -> RealQuickJsCompilerFixture {
        let default_user = root.join("default-user");
        let characters_dir = default_user.join("characters");
        let vectors_dir = default_user.join("vectors");
        std::fs::create_dir_all(&characters_dir).expect("create characters dir");
        std::fs::create_dir_all(&vectors_dir).expect("create vectors dir");
        let default_avatar = default_user.join("default.png");
        std::fs::write(&default_avatar, b"png").expect("write default avatar");

        let library = SqliteLibrary::open(root).expect("open sqlite library");
        let agent_repo = Arc::new(SqliteAgentRepository::new(
            Arc::clone(&library),
            root.join("_tauritavern/agent-workspaces"),
        ));
        let chat_repository = Arc::new(SqliteChatRepository::new(
            Arc::clone(&library),
            Default::default(),
            Arc::default(),
            4 * 1024 * 1024,
        ));
        let settings_repository = Arc::new(SqliteSettingsRepository::new(
            Arc::clone(&library),
            default_user.clone(),
            JsonDocument::default(),
            Default::default(),
            Arc::default(),
            4 * 1024 * 1024,
        ));
        let preset_repository = Arc::new(SqlitePresetRepository::new(Arc::clone(&library)));
        let llm_connection_service = Arc::new(LlmConnectionService::new(
            Arc::new(SqliteLlmConnectionRepository::new(Arc::clone(&library))),
            settings_repository.clone(),
        ));
        let tokenization_service = Arc::new(TokenizationService::new(Arc::new(
            MiktikTokenizerRepository::new(
                root.join("tokenizers"),
                Arc::new(HttpClientPool::new("chat_completion_compile unit test")),
            ),
        )));
        let world_info_repository = Arc::new(SqliteWorldInfoRepository::new(
            Arc::clone(&library),
            Arc::default(),
            4 * 1024 * 1024,
        ));
        let world_compiler_repository =
            Arc::new(SqliteWorldCompilerRepository::new(Arc::clone(&library)));
        let character_repository = Arc::new(SqliteCharacterRepository::new(
            Arc::clone(&library),
            characters_dir,
            default_user.join("user/images"),
            default_avatar,
            Arc::new(MediaAvatarImageProcessor),
        ));
        let vector_store = Arc::new(RedbVectorStore::with_cache_size(
            vectors_dir.join("vectors.redb"),
            4 * 1024 * 1024,
        ));
        let wi_vector_repo: Arc<dyn VectorRepository> =
            Arc::new(vector_store.namespaced("worldinfo"));
        let embed_repo = Arc::new(NoopEmbeddingRepo);
        let embedding_service = Arc::new(EmbeddingService::new(
            embed_repo.clone(),
            embed_repo,
            Arc::new(SqliteSecretRepository::new(Arc::clone(&library))),
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None)
                .expect("ignored ios policy"),
        ));
        let chat_state_service = Arc::new(ChatStateService::new(
            agent_repo as Arc<dyn ChatStateRepository>,
            settings_repository.clone(),
        ));
        let world_info_engine = Arc::new(WorldInfoEngineService::new(
            world_info_repository.clone(),
            wi_vector_repo,
            embedding_service,
            tokenization_service.clone(),
        ));
        let world_compiler_service = Arc::new(WorldCompilerService::new(
            world_info_repository.clone(),
            world_compiler_repository,
        ));
        let regex_service = Arc::new(
            RegexService::new(
                settings_repository.clone(),
                character_repository.clone(),
                preset_repository.clone(),
            )
            .with_js_regex_fallback(Arc::new(QuickJsRegexFallback::new())),
        );
        let prompt_template_service = Arc::new(
            PromptTemplateService::new(
                Arc::new(QuickJsPromptTemplateEvaluator::new()),
                chat_state_service.clone(),
                world_info_repository.clone(),
                character_repository.clone(),
                chat_repository.clone(),
                chat_repository.clone(),
            )
            .with_context_repositories(preset_repository.clone(), settings_repository.clone())
            .with_host_scope_coordinator(Arc::new(HostVariableScopeCoordinator::new())),
        );
        let compiler = Arc::new(
            ContextCompilerService::new(
                world_info_engine,
                chat_state_service,
                prompt_template_service,
                regex_service,
                character_repository,
                chat_repository.clone(),
                chat_repository,
                preset_repository,
                settings_repository,
                tokenization_service,
                llm_connection_service,
            )
            .with_world_compiler(world_compiler_service),
        );

        RealQuickJsCompilerFixture {
            compiler,
            world_info_repository,
        }
    }

    fn join_segment_texts(compiled: &CompiledContext, range: std::ops::Range<usize>) -> String {
        compiled.messages[range]
            .iter()
            .flat_map(|m| {
                m.parts.iter().filter_map(|p| match p {
                    AgentModelContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn make_entry(
        book: &str,
        uid: i64,
        comment: &str,
        keys: &[&str],
        content: &str,
        constant: bool,
    ) -> WorldEntry {
        let mut entry = WorldEntry::new_default(book, uid, uid);
        entry.comment = comment.to_string();
        entry.keys = keys.iter().map(|s| (*s).to_string()).collect();
        entry.content = content.to_string();
        entry.constant = constant;
        refresh_entry_derived_fields(&mut entry, false);
        entry
    }

    fn inline_preset(main_content: &str) -> Value {
        json!({
            "prompts": [
                {
                    "identifier": "main",
                    "name": "Main",
                    "role": "system",
                    "content": main_content,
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
        })
    }

    #[test]
    fn compile_chat_context_dto_maps_world_info_compiler_mode() {
        let dto: CompileChatContextDto = serde_json::from_value(json!({
            "worldInfoCompilerMode": "compiler_local"
        }))
        .expect("deserialize dto");
        let input = into_compile_request(dto, true);
        assert_eq!(
            input.world_info_compiler_mode,
            Some(WorldInfoCompilerMode::CompilerLocal)
        );

        let dto_llm: CompileChatContextDto = serde_json::from_value(json!({
            "worldInfoCompilerMode": "compiler_llm"
        }))
        .expect("deserialize llm dto");
        assert_eq!(
            into_compile_request(dto_llm, true).world_info_compiler_mode,
            Some(WorldInfoCompilerMode::CompilerLlm)
        );
    }

    #[tokio::test]
    async fn real_quickjs_and_sqlite_world_compiler_end_to_end() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fixture = build_real_quickjs_fixture(temp.path());
        let book = "RealE2EBook";

        let mut hud_outlet = make_entry(book, 1, "HUD Outlet", &[], "[HUD] 冒险者={{user}}", true);
        hud_outlet.position = 7;
        hud_outlet.outlet_name = "hud".to_string();
        refresh_entry_derived_fields(&mut hud_outlet, false);

        let door_ejs = make_entry(
            book,
            2,
            "银门动态机关",
            &["银门"],
            "<% if (getvar('door_open')) { %>银门已开启，可以通过。<% } else { %>银门紧闭，禁止通过。<% } %>",
            false,
        );

        let mut selective_entry = make_entry(
            book,
            3,
            "开锁术秘诀",
            &["开锁术"],
            "开锁术秘诀：需用盗贼秘银细针拨动第三弹子。",
            false,
        );
        selective_entry.selective = true;
        selective_entry.secondary_keys = vec!["盗贼".to_string()];
        selective_entry.selective_logic = SelectiveLogic::AndAny;
        refresh_entry_derived_fields(&mut selective_entry, false);

        let regex_entry = make_entry(
            book,
            4,
            "三道封印门",
            &["/第[一二三]道门/"],
            "三道封印门背后直通观测者密室，仅向{{user}}开放。",
            false,
        );

        fixture
            .world_info_repository
            .upsert_entries_batch(
                book,
                vec![hud_outlet, door_ejs, selective_entry, regex_entry],
            )
            .await
            .expect("seed sqlite world book");

        let compile_dto = |main_prompt: &str, user_msg: &str| {
            let dto: CompileChatContextDto = serde_json::from_value(json!({
                "inlinePreset": inline_preset(main_prompt),
                "inlineMessages": [{ "is_user": true, "mes": user_msg }],
                "userName": "汐月",
                "extraWorldBooks": [book],
                "includeWorldInfo": true,
                "worldInfoCompilerMode": "compiler_local"
            }))
            .expect("dto");
            into_compile_request(dto, true)
        };

        // 1. Real QuickJS dynamic EJS: door_open = true + outlet + regex + user macro.
        let open_compiled = fixture
            .compiler
            .compile_chat_context(compile_dto(
                "系统头 {{outlet::hud}}<% setvar('door_open', true); %>",
                "我靠近银门，并准备推开第二道门。",
            ))
            .await
            .expect("open compile");
        let open_static =
            join_segment_texts(&open_compiled, 0..open_compiled.static_prefix_end_index);
        let open_tail = join_segment_texts(
            &open_compiled,
            open_compiled.history_end_index..open_compiled.messages.len(),
        );
        assert!(
            open_static.contains("[HUD] 冒险者=汐月"),
            "expected position==7 outlet in StaticPrefix: {open_static}"
        );
        assert!(
            open_tail.contains("<scene_brief>") && open_tail.contains("银门已开启，可以通过。"),
            "real QuickJS door_open=true must inject open branch: {open_tail}"
        );
        assert!(
            !open_tail.contains("银门紧闭"),
            "real QuickJS door_open=true must NEVER leak closed branch: {open_tail}"
        );
        assert!(
            open_tail.contains("观测者密室") && open_tail.contains("汐月"),
            "regex key /第[一二三]道门/ and {{{{user}}}} expansion must work end-to-end: {open_tail}"
        );

        // 2. Real QuickJS dynamic EJS: door_open = false.
        let closed_compiled = fixture
            .compiler
            .compile_chat_context(compile_dto(
                "系统头<% setvar('door_open', false); %>",
                "我靠近银门查看门锁。",
            ))
            .await
            .expect("closed compile");
        let closed_tail = join_segment_texts(
            &closed_compiled,
            closed_compiled.history_end_index..closed_compiled.messages.len(),
        );
        assert!(
            closed_tail.contains("银门紧闭，禁止通过。"),
            "real QuickJS door_open=false must inject closed branch: {closed_tail}"
        );
        assert!(
            !closed_tail.contains("银门已开启"),
            "real QuickJS door_open=false must NEVER leak open branch: {closed_tail}"
        );

        // 3. Selective AndAny secondary key via real SQLite IR.
        let blocked = fixture
            .compiler
            .compile_chat_context(compile_dto("系统头", "我用开锁术尝试开锁。"))
            .await
            .expect("selective blocked compile");
        let blocked_tail =
            join_segment_texts(&blocked, blocked.history_end_index..blocked.messages.len());
        assert!(
            !blocked_tail.contains("第三弹子"),
            "selective entry without 盗贼 must be blocked: {blocked_tail}"
        );

        let admitted = fixture
            .compiler
            .compile_chat_context(compile_dto("系统头", "身为盗贼，我施展开锁术开锁。"))
            .await
            .expect("selective admitted compile");
        let admitted_tail = join_segment_texts(
            &admitted,
            admitted.history_end_index..admitted.messages.len(),
        );
        assert!(
            admitted_tail.contains("第三弹子"),
            "selective entry with 盗贼 must be admitted: {admitted_tail}"
        );
    }
}
