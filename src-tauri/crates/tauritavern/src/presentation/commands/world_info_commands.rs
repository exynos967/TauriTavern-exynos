use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tauri::{AppHandle, Manager, ResourceId, Runtime, State, Webview};

use super::byte_reader_commands::ByteResource;
use crate::app::AppState;
use crate::infrastructure::staging::validate_staged_path;
use crate::presentation::commands::helpers::{
    log_command, map_command_error, run_json_command, to_json_value,
};
use crate::presentation::errors::CommandError;
use tt_application::dto::world_info_dto::{
    DeleteWorldInfoDto, GetWorldInfoDto, ImportWorldInfoDto, ImportWorldInfoResponseDto,
    NormalizeWorldInfoNameDto, NormalizeWorldInfoNameResponseDto,
};
use tt_application::services::chat_completion_service::ChatCompletionService;
use tt_application::services::compiled_turn_coordinator::CompiledTurnCoordinator;
use tt_application::services::context_compiler_service::{
    ContextCompilerService, LoadedWorldInfoSettings, StandaloneTimedWorldInfoContext,
    load_world_info_settings_from_doc,
};
use tt_application::services::settings_service::SettingsService;
use tt_application::services::world_compiler_service::{
    WorldCompilerLlmClient, WorldCompilerService, resolve_manual_compiler_llm_route,
    sanitize_text_for_log,
};
use tt_application::services::world_info_engine_service::{
    RawWorldEntryInput, WorldCatalogQuery, WorldEntryReadSpec, WorldInfoActivationRequest,
    WorldInfoEngineService,
};
use tt_contracts::context_compiler::{CompilationMode, ForcedWorldInfoEntryDto};
use tt_contracts::world_info::{WorldBookSummaryDto, WorldInfoSearchMode};
use tt_domain::json_document::JsonDocument;
use tt_domain::macro_engine::MacroEngine;
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::world_info::matcher::GreenLightScanContext;
use tt_domain::models::world_info::{
    WorldBookMeta, WorldBookScope, WorldEntry, WorldEntryL1Source,
};
use tt_ports::repositories::vector_repository::LocalEmbeddingModel;

#[tauri::command]
pub async fn list_world_info(
    app_state: State<'_, Arc<AppState>>,
) -> Result<tauri::ipc::Response, CommandError> {
    let result = app_state
        .services
        .library
        .world_info_service
        .list_world_info()
        .await
        .map_err(map_command_error("Failed to list world info"))?;
    Ok(tauri::ipc::Response::new(result.bytes))
}

const WORLD_INFO_READ_CHUNK_BYTES: usize = 4 * 1024 * 1024;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenWorldInfoResult {
    reader_id: ResourceId,
    revision: i64,
}

#[tauri::command]
pub async fn get_world_info(
    dto: GetWorldInfoDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<tauri::ipc::Response, CommandError> {
    log_command(format!("get_world_info, name: {}", dto.name));

    let result = app_state
        .services
        .library
        .world_info_service
        .get_world_info(&dto.name)
        .await
        .map_err(map_command_error("Failed to get world info"))?;
    Ok(tauri::ipc::Response::new(result.bytes))
}

#[tauri::command]
pub async fn open_world_info_json<R: Runtime>(
    dto: GetWorldInfoDto,
    webview: Webview<R>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Option<OpenWorldInfoResult>, CommandError> {
    log_command(format!("open_world_info_json, name: {}", dto.name));

    let opened = app_state
        .services
        .library
        .world_info_service
        .open_world_info_json(&dto.name)
        .await
        .map_err(map_command_error("Failed to open world info"))?;

    Ok(opened.map(|(reader, revision)| {
        let reader_id = webview
            .resources_table()
            .add(ByteResource::new(reader, WORLD_INFO_READ_CHUNK_BYTES));
        OpenWorldInfoResult {
            reader_id,
            revision,
        }
    }))
}

#[tauri::command]
pub async fn normalize_world_info_name(
    dto: NormalizeWorldInfoNameDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<NormalizeWorldInfoNameResponseDto, CommandError> {
    log_command(format!(
        "normalize_world_info_name, import_filename: {}",
        dto.import_filename
    ));

    let name = app_state
        .services
        .library
        .world_info_service
        .normalize_world_info_name(&dto.name, dto.import_filename)
        .map_err(map_command_error("Failed to normalize world info name"))?;

    Ok(NormalizeWorldInfoNameResponseDto { name })
}

#[tauri::command]
pub async fn delete_world_info(
    dto: DeleteWorldInfoDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    log_command(format!("delete_world_info, name: {}", dto.name));

    app_state
        .services
        .library
        .world_info_service
        .delete_world_info_with_revision(&dto.name, dto.expected_revision)
        .await
        .map_err(map_command_error("Failed to delete world info"))
}

#[tauri::command]
pub async fn import_world_info(
    app: AppHandle,
    dto: ImportWorldInfoDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<ImportWorldInfoResponseDto, CommandError> {
    log_command(format!(
        "import_world_info, original_filename: {}",
        dto.original_filename
    ));
    if !dto.file_path.is_empty() {
        validate_staged_path(&app, &dto.file_path).await?;
    }

    let name = app_state
        .services
        .library
        .world_info_service
        .import_world_info(&dto.file_path, &dto.original_filename, dto.converted_data)
        .await
        .map_err(map_command_error("Failed to import world info"))?;

    Ok(ImportWorldInfoResponseDto { name })
}

#[derive(Deserialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum WorldInfoEngineRequest {
    ListBooks,
    GetBookMeta {
        book_name: String,
    },
    ListEntries {
        book_name: String,
    },
    GetEntry {
        book_name: String,
        uid: i64,
    },
    UpsertEntry {
        book_name: String,
        entry: Box<WorldEntry>,
        #[serde(default)]
        expected_revision: Option<i64>,
    },
    UpsertEntriesBatch {
        book_name: String,
        entries: Vec<WorldEntry>,
        #[serde(default)]
        expected_revision: Option<i64>,
    },
    UpsertRawEntries {
        book_name: String,
        entries: Vec<RawWorldEntryInput>,
        #[serde(default)]
        original_data_entries: Option<BTreeMap<String, Value>>,
        #[serde(default)]
        expected_revision: Option<i64>,
    },
    DeleteEntries {
        book_name: String,
        uids: Vec<i64>,
        #[serde(default)]
        expected_revision: Option<i64>,
        #[serde(default)]
        sync_original_data: Option<bool>,
    },
    UpdateEntryL1 {
        book_name: String,
        uid: i64,
        l1_card: String,
        #[serde(default)]
        source: Option<String>,
    },
    SyncBookVectors {
        book_name: String,
        #[serde(default)]
        model: Option<String>,
    },
    SyncBookGraph {
        book_name: String,
    },
    ListCatalog {
        #[serde(default)]
        book: Option<String>,
        #[serde(default)]
        active_books: Option<Vec<String>>,
        #[serde(default)]
        scope_all: bool,
        #[serde(default)]
        filter: Option<String>,
        #[serde(default)]
        activated_refs: Vec<String>,
        #[serde(default)]
        offset: usize,
        #[serde(default = "default_catalog_limit")]
        limit: usize,
    },
    Search {
        query: String,
        #[serde(default)]
        books: Option<Vec<String>>,
        #[serde(default)]
        modes: Option<Vec<WorldInfoSearchMode>>,
        #[serde(default = "default_search_top_k")]
        top_k: usize,
        #[serde(default)]
        model: Option<String>,
    },
    ReadEntries {
        entries: Vec<WorldEntryReadSpec>,
    },
    Activate(Box<ActivateWorldInfoRequest>),
    CompilerStatus {
        #[serde(default)]
        books: Option<Vec<String>>,
    },
    CompileBook {
        #[serde(rename = "bookName")]
        book_name: String,
        #[serde(default, rename = "useLlm")]
        use_llm: bool,
        #[serde(default, rename = "forceRecompile")]
        force_recompile: bool,
        #[serde(default = "default_true", rename = "syncVectors")]
        sync_vectors: bool,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivateWorldInfoRequest {
    #[serde(default)]
    books: Vec<String>,
    #[serde(default)]
    messages: Vec<String>,
    #[serde(default)]
    max_context: Option<usize>,
    #[serde(default)]
    generation_type: Option<String>,
    #[serde(default)]
    persona_description: Option<String>,
    #[serde(default)]
    character_description: Option<String>,
    #[serde(default)]
    character_personality: Option<String>,
    #[serde(default)]
    character_depth_prompt: Option<String>,
    #[serde(default)]
    scenario: Option<String>,
    #[serde(default)]
    creator_notes: Option<String>,
    #[serde(default)]
    forced_refs: Vec<ForcedWorldInfoEntryDto>,
    #[serde(default)]
    is_dry_run: bool,
    #[serde(default)]
    chat_ref: Option<AgentChatRef>,
    #[serde(default)]
    stable_chat_id: Option<String>,
}

fn default_catalog_limit() -> usize {
    50
}

fn default_search_top_k() -> usize {
    10
}

fn default_true() -> bool {
    true
}

const MAX_COMPILE_BOOK_DIAGNOSTICS: usize = 32;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CompileBookResponse {
    book_name: String,
    entries_compiled_llm: usize,
    entries_compiled_local: usize,
    entries_skipped_cached: usize,
    units_produced: usize,
    unit_vectors_synced: usize,
    llm_prompt_tokens: usize,
    llm_completion_tokens: usize,
    diagnostics: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpsertWorldEntryResponse {
    #[serde(flatten)]
    entry: WorldEntry,
    revision: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpsertWorldEntriesResponse {
    entries: Vec<WorldEntry>,
    revision: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DeleteWorldEntriesResponse {
    deleted: usize,
    revision: i64,
}

#[derive(Default)]
pub(crate) struct WorldInfoEngineCommandContext<'a> {
    pub(crate) settings_doc: Option<&'a JsonDocument>,
    pub(crate) compiler: Option<&'a ContextCompilerService>,
    pub(crate) compiled_turn_coordinator: Option<&'a CompiledTurnCoordinator>,
    pub(crate) world_compiler: Option<&'a WorldCompilerService>,
    pub(crate) settings_service: Option<&'a SettingsService>,
    pub(crate) chat_completion_service: Option<Arc<ChatCompletionService>>,
}

#[tauri::command]
pub async fn world_info_engine_handle(
    request: WorldInfoEngineRequest,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    let is_activate = matches!(request, WorldInfoEngineRequest::Activate { .. });
    let is_compiler_action = matches!(
        request,
        WorldInfoEngineRequest::CompilerStatus { .. } | WorldInfoEngineRequest::CompileBook { .. }
    );
    let is_compile_book = matches!(request, WorldInfoEngineRequest::CompileBook { .. });
    let compiler = is_activate.then_some(&*app_state.services.runtime.context_compiler_service);
    let compiled_turn_coordinator =
        is_activate.then_some(&*app_state.services.runtime.compiled_turn_coordinator);
    let settings_doc = if let Some(compiler) = compiler {
        compiler.load_persisted_settings_document().await
    } else {
        None
    };
    let ctx = WorldInfoEngineCommandContext {
        settings_doc: settings_doc.as_ref(),
        compiler,
        compiled_turn_coordinator,
        world_compiler: is_compiler_action
            .then_some(&*app_state.services.library.world_compiler_service),
        settings_service: is_compiler_action
            .then_some(&*app_state.services.library.settings_service),
        chat_completion_service: is_compile_book
            .then(|| Arc::clone(&app_state.services.providers.chat_completion_service)),
    };
    execute_world_info_engine_request_inner(
        request,
        &app_state.services.runtime.world_info_engine_service,
        ctx,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn execute_world_info_engine_request(
    request: WorldInfoEngineRequest,
    engine: &WorldInfoEngineService,
) -> Result<Value, CommandError> {
    execute_world_info_engine_request_with_settings(request, engine, None).await
}

#[cfg(test)]
pub(crate) async fn execute_world_info_engine_request_with_settings(
    request: WorldInfoEngineRequest,
    engine: &WorldInfoEngineService,
    settings_doc: Option<&JsonDocument>,
) -> Result<Value, CommandError> {
    execute_world_info_engine_request_with_context(request, engine, settings_doc, None, None).await
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn execute_world_info_engine_request_with_context(
    request: WorldInfoEngineRequest,
    engine: &WorldInfoEngineService,
    settings_doc: Option<&JsonDocument>,
    compiler: Option<&ContextCompilerService>,
    compiled_turn_coordinator: Option<&CompiledTurnCoordinator>,
) -> Result<Value, CommandError> {
    execute_world_info_engine_request_inner(
        request,
        engine,
        WorldInfoEngineCommandContext {
            settings_doc,
            compiler,
            compiled_turn_coordinator,
            ..Default::default()
        },
    )
    .await
}

pub(crate) async fn execute_world_info_engine_request_inner(
    request: WorldInfoEngineRequest,
    engine: &WorldInfoEngineService,
    ctx: WorldInfoEngineCommandContext<'_>,
) -> Result<Value, CommandError> {
    match request {
        WorldInfoEngineRequest::ListBooks => {
            log_command("world_info_engine_handle:list_books");
            let books = engine
                .list_books()
                .await
                .map_err(map_command_error("Failed to list world books"))?;
            let summaries: Vec<WorldBookSummaryDto> =
                books.into_iter().map(world_book_summary_dto).collect();
            to_json_value(summaries)
        }
        WorldInfoEngineRequest::GetBookMeta { book_name } => {
            log_command(format!(
                "world_info_engine_handle:get_book_meta {book_name}"
            ));
            let meta = engine
                .get_book_meta(&book_name)
                .await
                .map_err(map_command_error("Failed to read world book metadata"))?;
            to_json_value(meta.map(world_book_summary_dto))
        }
        WorldInfoEngineRequest::ListEntries { book_name } => {
            log_command("world_info_engine_handle:list_entries");
            let mut entries = engine
                .list_entries(&book_name)
                .await
                .map_err(map_command_error("Failed to list world entries"))?;
            // Strip lossless raw ST roundtrip blobs at the list IPC boundary so bulk
            // entry listings never duplicate full entry JSON over IPC (`GetEntry` and
            // internal Rust callers remain lossless).
            for entry in &mut entries {
                entry.extra_raw_json.clear();
            }
            to_json_value(entries)
        }
        WorldInfoEngineRequest::GetEntry { book_name, uid } => {
            run_json_command(
                "world_info_engine_handle:get_entry",
                "Failed to get world entry",
                engine.get_entry(&book_name, uid),
            )
            .await
        }
        WorldInfoEngineRequest::UpsertEntry {
            book_name,
            entry,
            expected_revision,
        } => {
            log_command("world_info_engine_handle:upsert_entry");
            let (saved, revision) = engine
                .upsert_entry_with_revision(&book_name, *entry, expected_revision)
                .await
                .map_err(map_command_error("Failed to upsert world entry"))?;
            to_json_value(UpsertWorldEntryResponse {
                entry: saved,
                revision,
            })
        }
        WorldInfoEngineRequest::UpsertEntriesBatch {
            book_name,
            entries,
            expected_revision,
        } => {
            log_command("world_info_engine_handle:upsert_entries_batch");
            let (saved, revision) = engine
                .upsert_entries_batch_with_revision(&book_name, entries, expected_revision)
                .await
                .map_err(map_command_error("Failed to batch upsert world entries"))?;
            to_json_value(UpsertWorldEntriesResponse {
                entries: saved,
                revision,
            })
        }
        WorldInfoEngineRequest::UpsertRawEntries {
            book_name,
            entries,
            original_data_entries,
            expected_revision,
        } => {
            log_command("world_info_engine_handle:upsert_raw_entries");
            let (saved, revision) = engine
                .upsert_raw_entries_with_revision(
                    &book_name,
                    entries,
                    original_data_entries,
                    expected_revision,
                )
                .await
                .map_err(map_command_error("Failed to upsert raw world entries"))?;
            to_json_value(UpsertWorldEntriesResponse {
                entries: saved,
                revision,
            })
        }
        WorldInfoEngineRequest::DeleteEntries {
            book_name,
            uids,
            expected_revision,
            sync_original_data,
        } => {
            log_command("world_info_engine_handle:delete_entries");
            let (deleted, revision) = engine
                .delete_entries_with_options(
                    &book_name,
                    &uids,
                    expected_revision,
                    sync_original_data.unwrap_or(false),
                )
                .await
                .map_err(map_command_error("Failed to delete world entries"))?;
            to_json_value(DeleteWorldEntriesResponse { deleted, revision })
        }
        WorldInfoEngineRequest::UpdateEntryL1 {
            book_name,
            uid,
            l1_card,
            source,
        } => {
            let parsed_source =
                WorldEntryL1Source::parse_str(source.as_deref().unwrap_or("manual"));
            run_json_command(
                "world_info_engine_handle:update_entry_l1",
                "Failed to update world entry L1 summary",
                engine.update_entry_l1(&book_name, uid, l1_card, parsed_source),
            )
            .await
        }
        WorldInfoEngineRequest::SyncBookVectors { book_name, model } => {
            let local_model = parse_local_embedding_model(model.as_deref())?;
            run_json_command(
                "world_info_engine_handle:sync_book_vectors",
                "Failed to sync world book vectors",
                engine.sync_book_vectors(&book_name, local_model),
            )
            .await
        }
        WorldInfoEngineRequest::SyncBookGraph { book_name } => {
            run_json_command(
                "world_info_engine_handle:sync_book_graph",
                "Failed to sync world book graph",
                engine.sync_book_graph(&book_name),
            )
            .await
        }
        WorldInfoEngineRequest::ListCatalog {
            book,
            active_books,
            scope_all,
            filter,
            activated_refs,
            offset,
            limit,
        } => {
            let activated: HashSet<String> = activated_refs.into_iter().collect();
            run_json_command(
                "world_info_engine_handle:list_catalog",
                "Failed to list world info catalog",
                engine.list_catalog(WorldCatalogQuery {
                    book: book.as_deref(),
                    active_books: active_books.as_deref(),
                    scope_all,
                    filter: filter.as_deref().unwrap_or("all"),
                    activated_refs: &activated,
                    offset,
                    limit,
                }),
            )
            .await
        }
        WorldInfoEngineRequest::Search {
            query,
            books,
            modes,
            top_k,
            model,
        } => {
            let local_model = parse_local_embedding_model(model.as_deref())?;
            run_json_command(
                "world_info_engine_handle:search",
                "Failed to search world info",
                engine.search(
                    &query,
                    books.as_deref(),
                    modes.as_deref(),
                    top_k,
                    local_model,
                ),
            )
            .await
        }
        WorldInfoEngineRequest::ReadEntries { entries } => {
            run_json_command(
                "world_info_engine_handle:read_entries",
                "Failed to read world info entries",
                engine.read_entries(&entries),
            )
            .await
        }
        WorldInfoEngineRequest::Activate(args) => {
            log_command("world_info_engine_handle:activate");
            execute_world_info_activate(
                engine,
                ctx.settings_doc,
                ctx.compiler,
                ctx.compiled_turn_coordinator,
                *args,
            )
            .await
        }
        WorldInfoEngineRequest::CompilerStatus { books } => {
            log_command("world_info_engine_handle:compiler_status");
            let world_compiler = ctx.world_compiler.ok_or_else(|| {
                CommandError::InternalServerError("World compiler service is unavailable".into())
            })?;
            let settings_service = ctx.settings_service.ok_or_else(|| {
                CommandError::InternalServerError("Settings service is unavailable".into())
            })?;
            let wc_settings = settings_service
                .load_effective_world_compiler_settings()
                .await
                .map_err(map_command_error("Failed to load World Compiler settings"))?;
            let snapshot = world_compiler
                .inspect_compiler_status(
                    &wc_settings,
                    Some(settings_service.settings_repository().as_ref()),
                    books.as_deref(),
                )
                .await
                .map_err(map_command_error("Failed to inspect World Compiler status"))?;
            to_json_value(snapshot)
        }
        WorldInfoEngineRequest::CompileBook {
            book_name,
            use_llm,
            force_recompile,
            sync_vectors,
        } => {
            log_command(format!(
                "world_info_engine_handle:compile_book {book_name} (use_llm={use_llm}, force={force_recompile}, sync_vectors={sync_vectors})"
            ));
            let world_compiler = ctx.world_compiler.ok_or_else(|| {
                CommandError::InternalServerError("World compiler service is unavailable".into())
            })?;
            let settings_service = ctx.settings_service.ok_or_else(|| {
                CommandError::InternalServerError("Settings service is unavailable".into())
            })?;
            let wc_settings = settings_service
                .load_effective_world_compiler_settings()
                .await
                .map_err(map_command_error("Failed to load World Compiler settings"))?;

            let llm_client: Option<Box<dyn WorldCompilerLlmClient>> = if use_llm {
                let chat_completion = ctx.chat_completion_service.ok_or_else(|| {
                    CommandError::InternalServerError(
                        "Chat completion service is unavailable for LLM compilation".into(),
                    )
                })?;
                let settings_repo = Arc::clone(settings_service.settings_repository());
                let resolved_route =
                    resolve_manual_compiler_llm_route(&wc_settings, Some(settings_repo.as_ref()))
                        .await
                        .map_err(map_command_error(
                            "Failed to resolve World Compiler LLM route",
                        ))?;
                let client = resolved_route
                    .into_llm_client(chat_completion, settings_repo)
                    .map_err(map_command_error(
                        "Invalid World Compiler LLM route configuration",
                    ))?;
                Some(Box::new(client))
            } else {
                None
            };

            let trimmed_book = book_name.trim().to_string();
            let report = world_compiler
                .compile_book_manual(
                    &trimmed_book,
                    &wc_settings,
                    use_llm,
                    force_recompile,
                    sync_vectors,
                    llm_client.as_deref(),
                )
                .await
                .map_err(map_command_error("Failed to compile world book"))?;

            let mut diagnostics: Vec<String> = report
                .diagnostics
                .iter()
                .take(MAX_COMPILE_BOOK_DIAGNOSTICS)
                .map(|line| sanitize_text_for_log(line))
                .collect();
            if report.diagnostics.len() > MAX_COMPILE_BOOK_DIAGNOSTICS {
                diagnostics.push(format!(
                    "... ({} additional diagnostics truncated)",
                    report.diagnostics.len() - MAX_COMPILE_BOOK_DIAGNOSTICS
                ));
            }

            to_json_value(CompileBookResponse {
                book_name: trimmed_book,
                entries_compiled_llm: report.entries_compiled_llm,
                entries_compiled_local: report.entries_compiled_local,
                entries_skipped_cached: report.entries_skipped_cached,
                units_produced: report.units_produced,
                unit_vectors_synced: report.unit_vectors_synced,
                llm_prompt_tokens: report.llm_prompt_tokens,
                llm_completion_tokens: report.llm_completion_tokens,
                diagnostics,
            })
        }
    }
}

async fn execute_world_info_activate(
    engine: &WorldInfoEngineService,
    settings_doc: Option<&JsonDocument>,
    compiler: Option<&ContextCompilerService>,
    compiled_turn_coordinator: Option<&CompiledTurnCoordinator>,
    args: ActivateWorldInfoRequest,
) -> Result<Value, CommandError> {
    let normalized_generation_type = args
        .generation_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("normal")
        .to_string();
    let allow_timed_commit = !args.is_dry_run
        && !matches!(
            normalized_generation_type.to_ascii_lowercase().as_str(),
            "quiet" | "impersonate"
        );

    let (standalone_ctx, _scope_guards): (
        Option<StandaloneTimedWorldInfoContext>,
        Vec<tokio::sync::OwnedMutexGuard<()>>,
    ) = if let Some(chat_ref) = args.chat_ref.as_ref() {
        let explicit_sid = args
            .stable_chat_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(coordinator) = compiled_turn_coordinator {
            coordinator
                .load_standalone_world_info_chat_locked(chat_ref, explicit_sid, allow_timed_commit)
                .await
                .map_err(map_command_error(
                    "Failed to load chat timed world info state",
                ))?
        } else if let Some(compiler) = compiler {
            let ctx = compiler
                .load_chat_timed_world_info_state(chat_ref, explicit_sid)
                .await
                .map_err(map_command_error(
                    "Failed to load chat timed world info state",
                ))?;
            (ctx, Vec::new())
        } else {
            (None, Vec::new())
        }
    } else {
        (None, Vec::new())
    };

    let mut scoped_books = Vec::<(WorldBookScope, String)>::new();
    let mut seen_books = HashSet::<String>::new();

    for book in args.books {
        let trimmed = book.trim();
        if !trimmed.is_empty() && seen_books.insert(trimmed.to_string()) {
            scoped_books.push((WorldBookScope::Character, trimmed.to_string()));
        }
    }

    if let Some(doc) = settings_doc {
        let global_books = read_global_worldbooks(doc);
        for book in global_books {
            let trimmed = book.trim();
            if !trimmed.is_empty() && seen_books.insert(trimmed.to_string()) {
                scoped_books.push((WorldBookScope::Global, trimmed.to_string()));
            }
        }
    }

    let mut forced_set = HashSet::<(String, String)>::new();
    for forced in args.forced_refs {
        let world = forced.world.trim();
        let uid = forced.uid.trim();
        if world.is_empty() || uid.is_empty() {
            continue;
        }
        if seen_books.insert(world.to_string()) {
            scoped_books.push((WorldBookScope::Global, world.to_string()));
        }
        forced_set.insert((world.to_string(), uid.to_string()));
    }

    let wi_settings: LoadedWorldInfoSettings = settings_doc
        .map(load_world_info_settings_from_doc)
        .unwrap_or_default();
    let green_light_config =
        wi_settings.build_green_light_config(forced_set, normalized_generation_type, 0);

    let timed_state = standalone_ctx
        .as_ref()
        .map(|ctx| {
            ctx.effective_state
                .scene_working_set
                .timed_world_info
                .clone()
        })
        .unwrap_or_default();
    let total_chat_messages = args.messages.len();
    let scan = GreenLightScanContext {
        messages: args.messages,
        total_chat_messages,
        persona_description: args.persona_description,
        character_description: args.character_description,
        character_personality: args.character_personality,
        character_depth_prompt: args.character_depth_prompt,
        scenario: args.scenario,
        creator_notes: args.creator_notes,
        timed_state,
        ..Default::default()
    };

    let wi_req = WorldInfoActivationRequest {
        scoped_books,
        scan,
        green_light_config,
        compilation_mode: CompilationMode::Standard,
        context_limit: args.max_context.filter(|&n| n > 0).unwrap_or(16_384),
        budget_pct: wi_settings.effective_budget_pct(None),
        hard_token_cap: wi_settings.effective_hard_token_cap(None),
        tokenizer_model: "gpt-4o".to_string(),
        enable_fts: false,
        enable_vector: false,
        enable_graph: false,
        ..Default::default()
    };

    let activated = engine
        .activate_for_context(&wi_req, &MacroEngine::default())
        .await
        .map_err(map_command_error("Failed to activate world info"))?;

    let (timed_state_committed, chat_revision) = if allow_timed_commit
        && let (Some(compiler), Some(ctx)) = (compiler, standalone_ctx.as_ref())
    {
        compiler
            .commit_standalone_timed_world_info(ctx, activated.next_timed_state.clone())
            .await
            .map_err(map_command_error(
                "Failed to commit standalone timed world info state",
            ))?
    } else {
        (false, None)
    };

    let mut all_items: Vec<_> = activated
        .static_constant_entries
        .iter()
        .chain(activated.ephemeral_dynamic_entries.iter())
        .collect();
    all_items.sort_by(|a, b| {
        a.entry
            .display_order
            .cmp(&b.entry.display_order)
            .then_with(|| a.entry.book_name.cmp(&b.entry.book_name))
            .then_with(|| a.entry.uid.cmp(&b.entry.uid))
    });

    let mut before_entries = Vec::<String>::new();
    let mut after_entries = Vec::<String>::new();
    let mut an_before = Vec::<String>::new();
    let mut an_after = Vec::<String>::new();
    let mut world_info_examples = Vec::<Value>::new();
    let mut depth_groups = Vec::<(i32, i32, Vec<String>)>::new();
    let mut outlet_entries = BTreeMap::<String, Vec<String>>::new();
    let mut entries_json = Vec::<Value>::with_capacity(all_items.len());

    for item in all_items {
        let entry = &item.entry;
        let content = item.rendered_text.clone();
        entries_json.push(json!({
            "world": entry.book_name,
            "uid": entry.uid,
            "comment": entry.comment,
            "key": entry.keys,
            "constant": entry.constant,
            "position": entry.position,
            "depth": entry.depth,
            "role": entry.role,
            "order": entry.display_order,
            "outletName": entry.outlet_name,
            "content": content,
        }));
        if content.is_empty() {
            continue;
        }
        match entry.position {
            0 => before_entries.push(content),
            1 => after_entries.push(content),
            2 => an_before.push(content),
            3 => an_after.push(content),
            4 => {
                if let Some((_, _, list)) = depth_groups
                    .iter_mut()
                    .find(|(d, r, _)| *d == entry.depth && *r == entry.role)
                {
                    list.push(content);
                } else {
                    depth_groups.push((entry.depth, entry.role, vec![content]));
                }
            }
            5 => world_info_examples.push(json!({ "position": 0, "content": content })),
            6 => world_info_examples.push(json!({ "position": 1, "content": content })),
            7 => {
                if !entry.outlet_name.is_empty() {
                    outlet_entries
                        .entry(entry.outlet_name.clone())
                        .or_default()
                        .push(content);
                }
            }
            _ => after_entries.push(content),
        }
    }

    let world_info_before = before_entries.join("\n");
    let world_info_after = after_entries.join("\n");
    let world_info_string = format!("{world_info_before}{world_info_after}");
    let world_info_depth: Vec<Value> = depth_groups
        .into_iter()
        .map(|(depth, role, entries)| {
            json!({
                "depth": depth,
                "role": role,
                "entries": entries,
            })
        })
        .collect();

    Ok(json!({
        "worldInfoString": world_info_string,
        "worldInfoBefore": world_info_before,
        "worldInfoAfter": world_info_after,
        "worldInfoExamples": world_info_examples,
        "worldInfoDepth": world_info_depth,
        "anBefore": an_before,
        "anAfter": an_after,
        "outletEntries": outlet_entries,
        "entries": entries_json,
        "nextTimedState": activated.next_timed_state,
        "timedStateCommitted": timed_state_committed,
        "chatRevision": chat_revision,
    }))
}

fn world_book_summary_dto(meta: WorldBookMeta) -> WorldBookSummaryDto {
    WorldBookSummaryDto {
        name: meta.name,
        display_name: meta.display_name,
        entry_count: meta.entry_count,
        constant_tokens: meta.constant_tokens,
        revision: meta.revision,
        updated_at_ms: meta.updated_at_ms,
    }
}

fn read_global_worldbooks(doc: &JsonDocument) -> Vec<String> {
    if let Ok(Some(nested)) =
        doc.get::<Vec<String>>(&["world_info_settings", "world_info", "globalSelect"])
    {
        return nested;
    }
    doc.get::<Vec<String>>(&["world_info", "globalSelect"])
        .ok()
        .flatten()
        .unwrap_or_default()
}

#[tauri::command]
pub async fn export_world_info_png(
    name: String,
    app_state: State<'_, Arc<AppState>>,
) -> Result<tauri::ipc::Response, CommandError> {
    log_command(format!("export_world_info_png, name: {name}"));
    let bytes = app_state
        .services
        .runtime
        .world_info_engine_service
        .export_world_info_png(&name, None)
        .await
        .map_err(map_command_error("Failed to export world info PNG"))?;
    Ok(tauri::ipc::Response::new(bytes))
}

fn parse_local_embedding_model(
    model_id: Option<&str>,
) -> Result<LocalEmbeddingModel, CommandError> {
    let Some(id) = model_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(LocalEmbeddingModel::default());
    };
    LocalEmbeddingModel::from_id(id).ok_or_else(|| {
        CommandError::BadRequest(format!("Unsupported local embedding model `{id}`"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::borrow::Cow;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use tt_adapter_http::HttpClientPool;
    use tt_adapter_media::{FileAvatarRepository, MediaAvatarImageProcessor};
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
    use tt_application::services::embedding_service::EmbeddingService;
    use tt_application::services::generation_runtime::GenerationRuntime;
    use tt_application::services::llm_connection_service::LlmConnectionService;
    use tt_application::services::prompt_template_service::{
        HostVariableScopeCoordinator, PromptTemplateService,
    };
    use tt_application::services::regex_service::RegexService;
    use tt_application::services::tokenization_service::TokenizationService;
    use tt_domain::errors::DomainError;
    use tt_domain::models::chat::{Chat, ChatMessage};
    use tt_ports::repositories::chat_repository::ChatRepository;
    use tt_ports::repositories::chat_state_repository::ChatStateRepository;
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingRepository, LocalEmbeddingRequest, RemoteEmbeddingBatch,
        RemoteEmbeddingCatalog, RemoteEmbeddingRepository, RemoteEmbeddingRequest,
        VectorRepository,
    };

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

    struct StandaloneTestFixture {
        engine: Arc<WorldInfoEngineService>,
        compiler: Arc<ContextCompilerService>,
        compiled_turn_coordinator: Arc<CompiledTurnCoordinator>,
        chat_repository: Arc<SqliteChatRepository>,
        world_compiler_service: Arc<WorldCompilerService>,
        settings_service: Arc<SettingsService>,
    }

    fn build_standalone_fixture(root: &Path) -> StandaloneTestFixture {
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
                Arc::new(HttpClientPool::new("world_info_commands unit test")),
            ),
        )));
        let world_info_repository = Arc::new(SqliteWorldInfoRepository::new(
            Arc::clone(&library),
            Arc::default(),
            4 * 1024 * 1024,
        ));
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
            tt_domain::ios_policy::resolve_ios_policy_activation_report(
                tt_domain::ios_policy::IosPolicyScope::Ignored,
                None,
                None,
            )
            .expect("ignored ios policy"),
        ));
        let chat_state_service = Arc::new(ChatStateService::new(
            agent_repo as Arc<dyn ChatStateRepository>,
            settings_repository.clone(),
        ));
        let engine = Arc::new(WorldInfoEngineService::new(
            world_info_repository.clone(),
            wi_vector_repo.clone(),
            embedding_service.clone(),
            tokenization_service.clone(),
        ));
        let world_compiler_repository =
            Arc::new(SqliteWorldCompilerRepository::new(Arc::clone(&library)));
        let world_compiler_service = Arc::new(
            WorldCompilerService::new(world_info_repository.clone(), world_compiler_repository)
                .with_vector_recall(wi_vector_repo, embedding_service),
        );
        let settings_service = Arc::new(SettingsService::new(
            Arc::new(FileAvatarRepository::new(default_user.join("User Avatars"))),
            settings_repository.clone(),
            Arc::new(HttpClientPool::new("world_info_commands settings test")),
            chat_repository.clone(),
            Arc::new(GenerationRuntime::new(None, true)),
        ));
        let regex_service = Arc::new(
            RegexService::new(
                settings_repository.clone(),
                character_repository.clone(),
                preset_repository.clone(),
            )
            .with_js_regex_fallback(Arc::new(QuickJsRegexFallback::new())),
        );
        let host_scope_coordinator = Arc::new(HostVariableScopeCoordinator::new());
        let prompt_template_service = Arc::new(
            PromptTemplateService::new(
                Arc::new(QuickJsPromptTemplateEvaluator::new()),
                chat_state_service.clone(),
                world_info_repository,
                character_repository.clone(),
                chat_repository.clone(),
                chat_repository.clone(),
            )
            .with_host_scope_coordinator(host_scope_coordinator.clone()),
        );
        let compiler = Arc::new(ContextCompilerService::new(
            engine.clone(),
            chat_state_service.clone(),
            prompt_template_service,
            regex_service,
            character_repository,
            chat_repository.clone(),
            chat_repository.clone(),
            preset_repository,
            settings_repository,
            tokenization_service,
            llm_connection_service,
        ));
        let compiled_turn_coordinator = Arc::new(CompiledTurnCoordinator::new(
            compiler.clone(),
            chat_state_service,
            host_scope_coordinator,
        ));

        StandaloneTestFixture {
            engine,
            compiler,
            compiled_turn_coordinator,
            chat_repository,
            world_compiler_service,
            settings_service,
        }
    }

    #[tokio::test]
    async fn activate_dry_run_honors_timed_state_without_committing_while_live_commits_and_advances()
     {
        let temp = tempfile::tempdir().expect("tempdir");
        let fixture = build_standalone_fixture(temp.path());

        let mut sticky_entry = WorldEntry::new_default("TimedLore", 1, 0);
        sticky_entry.keys = vec!["flare".to_string()];
        sticky_entry.content = "Sticky flare active".to_string();
        sticky_entry.sticky = Some(2);
        sticky_entry.scan_depth = Some(2);
        sticky_entry.ignore_budget = true;

        let mut cooldown_entry = WorldEntry::new_default("TimedLore", 2, 0);
        cooldown_entry.keys = vec!["echo".to_string()];
        cooldown_entry.content = "Cooldown echo active".to_string();
        cooldown_entry.cooldown = Some(2);
        cooldown_entry.scan_depth = Some(2);
        cooldown_entry.ignore_budget = true;

        fixture
            .engine
            .upsert_entries_batch("TimedLore", vec![sticky_entry, cooldown_entry])
            .await
            .expect("seed TimedLore");

        let mut chat = Chat::new("User", "Alice");
        chat.file_name = Some("timed-session".to_string());
        chat.chat_metadata.integrity = Some("timed-chat-integrity".to_string());
        chat.messages.push(
            serde_json::from_value::<ChatMessage>(json!({
                "name": "User",
                "is_user": true,
                "is_system": false,
                "mes": "flare and echo",
                "send_date": "2026-01-01"
            }))
            .expect("valid message"),
        );
        fixture
            .chat_repository
            .save(&chat)
            .await
            .expect("persist chat");

        let chat_ref = json!({
            "kind": "character",
            "characterId": "Alice",
            "fileName": "timed-session"
        });

        // 1. Dry run activates both entries and reports computed nextTimedState, but NEVER commits.
        let dry_req_1: WorldInfoEngineRequest = serde_json::from_value(json!({
            "action": "activate",
            "books": ["TimedLore"],
            "messages": ["flare and echo"],
            "generationType": "normal",
            "isDryRun": true,
            "chatRef": chat_ref,
            "stableChatId": "timed-chat-integrity"
        }))
        .expect("dry req 1");
        let dry_res_1 = execute_world_info_engine_request_with_context(
            dry_req_1,
            &fixture.engine,
            None,
            Some(&fixture.compiler),
            Some(&fixture.compiled_turn_coordinator),
        )
        .await
        .expect("dry run 1 succeeds");
        assert_eq!(dry_res_1["timedStateCommitted"], json!(false));
        assert_eq!(
            dry_res_1["nextTimedState"]["sticky"]["TimedLore#1"],
            json!(2)
        );
        assert_eq!(
            dry_res_1["nextTimedState"]["cooldown"]["TimedLore#2"],
            json!(2)
        );
        let dry_uids_1: Vec<i64> = dry_res_1["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["uid"].as_i64().unwrap())
            .collect();
        assert_eq!(dry_uids_1, vec![1, 2]);

        // 2. Quiet non-dry run also must NOT commit timed state advancement.
        let quiet_req: WorldInfoEngineRequest = serde_json::from_value(json!({
            "action": "activate",
            "books": ["TimedLore"],
            "messages": ["flare and echo"],
            "generationType": "quiet",
            "isDryRun": false,
            "chatRef": chat_ref,
            "stableChatId": "timed-chat-integrity"
        }))
        .expect("quiet req");
        let quiet_res = execute_world_info_engine_request_with_context(
            quiet_req,
            &fixture.engine,
            None,
            Some(&fixture.compiler),
            Some(&fixture.compiled_turn_coordinator),
        )
        .await
        .expect("quiet run succeeds");
        assert_eq!(quiet_res["timedStateCommitted"], json!(false));

        // 3. Live normal run commits sticky=2 for #1 and cooldown=2 for #2.
        let live_req: WorldInfoEngineRequest = serde_json::from_value(json!({
            "action": "activate",
            "books": ["TimedLore"],
            "messages": ["flare and echo"],
            "generationType": "normal",
            "isDryRun": false,
            "chatRef": chat_ref,
            "stableChatId": "timed-chat-integrity"
        }))
        .expect("live req");
        let live_res = execute_world_info_engine_request_with_context(
            live_req,
            &fixture.engine,
            None,
            Some(&fixture.compiler),
            Some(&fixture.compiled_turn_coordinator),
        )
        .await
        .expect("live run succeeds");
        assert_eq!(live_res["timedStateCommitted"], json!(true));
        assert_eq!(
            live_res["nextTimedState"]["sticky"]["TimedLore#1"],
            json!(2)
        );
        assert_eq!(
            live_res["nextTimedState"]["cooldown"]["TimedLore#2"],
            json!(2)
        );

        // 4. Subsequent dry run with NO "flare" keyword and WITH "echo" keyword:
        //    - #1 MUST still activate via persisted sticky=2;
        //    - #2 MUST be blocked by persisted cooldown=2;
        //    - dry run MUST NOT advance/commit the persisted timers (repeating dry run yields identical state).
        for _ in 0..2 {
            let follow_dry_req: WorldInfoEngineRequest = serde_json::from_value(json!({
                "action": "activate",
                "books": ["TimedLore"],
                "messages": ["echo only"],
                "generationType": "normal",
                "isDryRun": true,
                "chatRef": chat_ref,
                "stableChatId": "timed-chat-integrity"
            }))
            .expect("follow dry req");
            let follow_dry_res = execute_world_info_engine_request_with_context(
                follow_dry_req,
                &fixture.engine,
                None,
                Some(&fixture.compiler),
                Some(&fixture.compiled_turn_coordinator),
            )
            .await
            .expect("follow dry run succeeds");
            assert_eq!(follow_dry_res["timedStateCommitted"], json!(false));
            let uids: Vec<i64> = follow_dry_res["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["uid"].as_i64().unwrap())
                .collect();
            assert_eq!(
                uids,
                vec![1],
                "sticky #1 must activate without keyword and cooldown #2 must be suppressed"
            );
            assert_eq!(
                follow_dry_res["nextTimedState"]["sticky"]["TimedLore#1"],
                json!(1)
            );
            assert_eq!(
                follow_dry_res["nextTimedState"]["cooldown"]["TimedLore#2"],
                json!(1)
            );
        }

        // 5. Subsequent live run commits the decremented timers (2 -> 1).
        let live_req_2: WorldInfoEngineRequest = serde_json::from_value(json!({
            "action": "activate",
            "books": ["TimedLore"],
            "messages": ["echo only"],
            "generationType": "normal",
            "isDryRun": false,
            "chatRef": chat_ref,
            "stableChatId": "timed-chat-integrity"
        }))
        .expect("live req 2");
        let live_res_2 = execute_world_info_engine_request_with_context(
            live_req_2,
            &fixture.engine,
            None,
            Some(&fixture.compiler),
            Some(&fixture.compiled_turn_coordinator),
        )
        .await
        .expect("live run 2 succeeds");
        assert_eq!(live_res_2["timedStateCommitted"], json!(true));
        assert_eq!(
            live_res_2["nextTimedState"]["sticky"]["TimedLore#1"],
            json!(1)
        );
        assert_eq!(
            live_res_2["nextTimedState"]["cooldown"]["TimedLore#2"],
            json!(1)
        );
    }

    #[tokio::test]
    async fn compiler_status_and_compile_book_requests_roundtrip_via_engine_handler() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fixture = build_standalone_fixture(temp.path());

        let mut entry = WorldEntry::new_default("EngineLore", 1, 0);
        entry.comment = "银月之门".to_string();
        entry.keys = vec!["银月之门".to_string()];
        entry.content = "银月之门立于北塔之巅，只有在满月之夜才会回应钥匙共鸣。".to_string();
        fixture
            .engine
            .upsert_entries_batch("EngineLore", vec![entry])
            .await
            .expect("seed EngineLore");

        // 1. Inspect status before compilation.
        let status_req: WorldInfoEngineRequest = serde_json::from_value(json!({
            "action": "compiler_status"
        }))
        .expect("deserialize compiler_status");
        let status_before = execute_world_info_engine_request_inner(
            status_req,
            &fixture.engine,
            WorldInfoEngineCommandContext {
                world_compiler: Some(&fixture.world_compiler_service),
                settings_service: Some(&fixture.settings_service),
                ..Default::default()
            },
        )
        .await
        .expect("compiler_status before compile succeeds");
        assert_eq!(status_before["books"].as_array().unwrap().len(), 1);
        assert_eq!(status_before["llmRouteSource"], json!("unavailable"));
        assert!(status_before["llmRouteLabel"].is_null());
        assert_eq!(status_before["books"][0]["bookName"], json!("EngineLore"));
        assert_eq!(status_before["books"][0]["totalEntries"], json!(1));
        assert_eq!(status_before["books"][0]["uncompiledEntries"], json!(1));
        assert_eq!(status_before["books"][0]["localCompiledEntries"], json!(0));
        assert_eq!(status_before["books"][0]["vectorEligibleUnits"], json!(0));

        // 2. Compile book manually with default flags (useLlm=false, forceRecompile=false, syncVectors=true).
        let compile_req: WorldInfoEngineRequest = serde_json::from_value(json!({
            "action": "compile_book",
            "bookName": "EngineLore"
        }))
        .expect("deserialize compile_book");
        let compile_res = execute_world_info_engine_request_inner(
            compile_req,
            &fixture.engine,
            WorldInfoEngineCommandContext {
                world_compiler: Some(&fixture.world_compiler_service),
                settings_service: Some(&fixture.settings_service),
                ..Default::default()
            },
        )
        .await
        .expect("compile_book succeeds");
        assert_eq!(compile_res["bookName"], json!("EngineLore"));
        assert_eq!(compile_res["entriesCompiledLocal"], json!(1));
        assert_eq!(compile_res["entriesCompiledLlm"], json!(0));
        assert!(compile_res["unitsProduced"].as_u64().unwrap() >= 1);

        // 3. Re-inspect status for EngineLore specifically.
        let status_after_req: WorldInfoEngineRequest = serde_json::from_value(json!({
            "action": "compiler_status",
            "books": ["EngineLore"]
        }))
        .expect("deserialize filtered compiler_status");
        let status_after = execute_world_info_engine_request_inner(
            status_after_req,
            &fixture.engine,
            WorldInfoEngineCommandContext {
                world_compiler: Some(&fixture.world_compiler_service),
                settings_service: Some(&fixture.settings_service),
                ..Default::default()
            },
        )
        .await
        .expect("compiler_status after compile succeeds");
        assert_eq!(status_after["books"][0]["localCompiledEntries"], json!(1));
        assert_eq!(status_after["books"][0]["uncompiledEntries"], json!(0));
        assert!(status_after["books"][0]["compiledUnits"].as_u64().unwrap() >= 1);
        assert!(
            status_after["books"][0]["vectorEligibleUnits"]
                .as_u64()
                .unwrap()
                >= 1
        );
        assert!(
            status_after["books"][0]["vectorizedUnits"]
                .as_u64()
                .unwrap()
                <= status_after["books"][0]["vectorEligibleUnits"]
                    .as_u64()
                    .unwrap()
        );
        assert!(
            status_after["books"][0]["lastCompiledAtMs"]
                .as_i64()
                .unwrap()
                > 0
        );
    }

    #[tokio::test]
    async fn compile_book_command_fails_closed_on_missing_model_and_invalid_secondary_api() {
        use tt_contracts::observability::{RequestDescriptionDto, RequestTransportDto};
        use tt_domain::models::settings::WorldCompilerApi;
        use tt_ports::generation_stream::{GenerationCancelReceiver, GenerationStreamSender};
        use tt_ports::repositories::chat_completion_repository::{
            ChatCompletionApiConfig, ChatCompletionRepository,
            ChatCompletionRepositoryGenerateResponse, ChatCompletionSource,
            ChatCompletionStreamDelta, ChatCompletionWireCodec, ChatCompletionWirePayloadRequest,
            EncodedWirePayload, GenerationCall, WireRequest,
        };
        use tt_ports::repositories::prompt_cache_repository::{
            PromptCacheKey, PromptCacheRepository, PromptDigestSnapshot,
        };

        struct StubPromptCacheRepo;
        #[async_trait]
        impl PromptCacheRepository for StubPromptCacheRepo {
            async fn load_prompt_digests(
                &self,
                _: PromptCacheKey,
            ) -> Result<Option<PromptDigestSnapshot>, DomainError> {
                Ok(None)
            }
            async fn save_prompt_digests(
                &self,
                _: PromptCacheKey,
                _: PromptDigestSnapshot,
            ) -> Result<(), DomainError> {
                Ok(())
            }
        }

        struct StubWireCodec;
        impl ChatCompletionWireCodec for StubWireCodec {
            fn encode_request(
                &self,
                request: ChatCompletionWirePayloadRequest,
            ) -> Result<EncodedWirePayload, DomainError> {
                Ok(EncodedWirePayload {
                    endpoint_path: "/chat/completions".to_string(),
                    body: Value::Object(request.payload),
                })
            }
        }

        struct CountingChatRepo {
            calls: AtomicUsize,
        }
        #[async_trait]
        impl ChatCompletionRepository for CountingChatRepo {
            async fn list_models(
                &self,
                _: ChatCompletionSource,
                _: &ChatCompletionApiConfig,
            ) -> Result<Value, DomainError> {
                Ok(json!({ "data": [] }))
            }
            async fn generate(
                &self,
                _: ChatCompletionSource,
                _: &ChatCompletionApiConfig,
                _: &str,
                _: &Value,
            ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                unreachable!("fail-closed compile_book must never call LLM")
            }
            async fn generate_stream(
                &self,
                _: ChatCompletionSource,
                _: &ChatCompletionApiConfig,
                _: &str,
                _: &Value,
                _: GenerationStreamSender,
                _: GenerationCancelReceiver,
            ) -> Result<(), DomainError> {
                unreachable!()
            }
            async fn generate_with_deltas(
                &self,
                _: ChatCompletionSource,
                _: &ChatCompletionApiConfig,
                _: &str,
                _: &Value,
                _: &mut (dyn FnMut(ChatCompletionStreamDelta) + Send),
            ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
                unreachable!()
            }
            async fn close_provider_session(&self, _: &str) {}
            fn describe_request<'a>(
                &self,
                _: ChatCompletionSource,
                config: &ChatCompletionApiConfig,
                endpoint_path: &str,
                payload: &'a Value,
                _: GenerationCall,
            ) -> Result<WireRequest<'a>, DomainError> {
                Ok(WireRequest {
                    http: RequestDescriptionDto {
                        transport: RequestTransportDto::Http,
                        method: "POST".to_string(),
                        url: format!("{}{endpoint_path}", config.base_url),
                        headers: Vec::new(),
                    },
                    body: Cow::Borrowed(payload),
                })
            }
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let fixture = build_standalone_fixture(temp.path());
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite library");
        let chat_repo = Arc::new(CountingChatRepo {
            calls: AtomicUsize::new(0),
        });
        let chat_service = Arc::new(ChatCompletionService::new(
            chat_repo.clone(),
            Arc::new(StubWireCodec),
            Arc::new(SqliteSecretRepository::new(library)),
            Arc::clone(fixture.settings_service.settings_repository()),
            Arc::new(StubPromptCacheRepo),
            Arc::new(GenerationRuntime::new(None, true)),
            tt_domain::ios_policy::resolve_ios_policy_activation_report(
                tt_domain::ios_policy::IosPolicyScope::Ignored,
                None,
                None,
            )
            .expect("ignored ios policy"),
        ));

        let mut entry = WorldEntry::new_default("FailClosedLore", 1, 0);
        entry.comment = "北境要塞".to_string();
        entry.keys = vec!["北境要塞".to_string()];
        entry.content = "北境要塞驻守冰原边界。".repeat(40);
        fixture
            .engine
            .upsert_entries_batch("FailClosedLore", vec![entry])
            .await
            .expect("seed FailClosedLore");

        // 1. Missing chat model -> unavailable status and BadRequest with 0 LLM calls.
        let compile_missing: WorldInfoEngineRequest = serde_json::from_value(json!({
            "action": "compile_book",
            "bookName": "FailClosedLore",
            "useLlm": true
        }))
        .expect("deserialize compile_book");
        let err_missing = execute_world_info_engine_request_inner(
            compile_missing,
            &fixture.engine,
            WorldInfoEngineCommandContext {
                world_compiler: Some(&fixture.world_compiler_service),
                settings_service: Some(&fixture.settings_service),
                chat_completion_service: Some(chat_service.clone()),
                ..Default::default()
            },
        )
        .await
        .expect_err("missing model must fail closed");
        assert!(matches!(err_missing, CommandError::BadRequest(_)));
        assert_eq!(chat_repo.calls.load(Ordering::SeqCst), 0);

        // 2. Partial/invalid secondary API (missing secret_id) -> invalid_secondary_api status
        //    and BadRequest with 0 LLM calls (even if agent_model_override is set!).
        let settings_repo = fixture.settings_service.settings_repository();
        let mut tt_settings = settings_repo
            .load_tauritavern_settings()
            .await
            .expect("load settings");
        tt_settings.world_compiler.agent_model_override = Some("fallback-model".to_string());
        tt_settings.world_compiler.api = Some(WorldCompilerApi {
            base_url: "https://side.example/v1".to_string(),
            model: "side-model".to_string(),
            secret_id: "".to_string(),
            embedding_model: None,
        });
        settings_repo
            .save_tauritavern_settings(&tt_settings)
            .await
            .expect("save partial secondary api");

        let status_invalid: WorldInfoEngineRequest = serde_json::from_value(json!({
            "action": "compiler_status",
            "books": ["FailClosedLore"]
        }))
        .expect("deserialize compiler_status");
        let status_val = execute_world_info_engine_request_inner(
            status_invalid,
            &fixture.engine,
            WorldInfoEngineCommandContext {
                world_compiler: Some(&fixture.world_compiler_service),
                settings_service: Some(&fixture.settings_service),
                ..Default::default()
            },
        )
        .await
        .expect("compiler_status succeeds");
        assert_eq!(status_val["llmRouteSource"], json!("invalid_secondary_api"));
        assert!(status_val["llmRouteLabel"].is_null());

        let compile_invalid: WorldInfoEngineRequest = serde_json::from_value(json!({
            "action": "compile_book",
            "bookName": "FailClosedLore",
            "useLlm": true
        }))
        .expect("deserialize compile_book");
        let err_invalid = execute_world_info_engine_request_inner(
            compile_invalid,
            &fixture.engine,
            WorldInfoEngineCommandContext {
                world_compiler: Some(&fixture.world_compiler_service),
                settings_service: Some(&fixture.settings_service),
                chat_completion_service: Some(chat_service),
                ..Default::default()
            },
        )
        .await
        .expect_err("invalid partial secondary API must fail closed");
        assert!(matches!(err_invalid, CommandError::BadRequest(_)));
        assert_eq!(chat_repo.calls.load(Ordering::SeqCst), 0);
    }
}
