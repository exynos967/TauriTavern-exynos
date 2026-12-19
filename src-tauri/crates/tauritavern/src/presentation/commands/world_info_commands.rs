use std::collections::HashSet;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tauri::{AppHandle, State};

use crate::app::AppState;
use crate::infrastructure::staging::validate_staged_path;
use crate::presentation::commands::chunk_body::{chunk_bytes_from_request, commit_headers};
use crate::presentation::commands::helpers::{
    log_command, map_command_error, run_json_command, to_json_value,
};
use crate::presentation::errors::CommandError;
use tt_application::dto::world_info_dto::{
    DeleteWorldInfoDto, GetWorldInfoDto, ImportWorldInfoDto, ImportWorldInfoResponseDto,
    NormalizeWorldInfoNameDto, NormalizeWorldInfoNameResponseDto,
};
use tt_application::services::world_info_engine_service::{WorldCatalogQuery, WorldEntryReadSpec};
use tt_contracts::byte_commit::CommitBegin;
use tt_contracts::world_info::{WorldBookSummaryDto, WorldInfoSearchMode};
use tt_domain::models::world_info::{WorldEntry, WorldEntryL1Source};
use tt_ports::repositories::vector_repository::LocalEmbeddingModel;

#[tauri::command]
pub async fn list_world_info(
    app_state: State<'_, Arc<AppState>>,
) -> Result<tauri::ipc::Response, CommandError> {
    let result = app_state
        .services
        .world_info_service
        .list_world_info()
        .await
        .map_err(map_command_error("Failed to list world info"))?;
    Ok(tauri::ipc::Response::new(result.bytes))
}

#[tauri::command]
pub async fn get_world_info(
    dto: GetWorldInfoDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<tauri::ipc::Response, CommandError> {
    log_command(format!("get_world_info, name: {}", dto.name));

    let result = app_state
        .services
        .world_info_service
        .get_world_info(&dto.name)
        .await
        .map_err(map_command_error("Failed to get world info"))?;
    Ok(tauri::ipc::Response::new(result.bytes))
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
        .world_info_service
        .normalize_world_info_name(&dto.name, dto.import_filename)
        .map_err(map_command_error("Failed to normalize world info name"))?;

    Ok(NormalizeWorldInfoNameResponseDto { name })
}

#[tauri::command]
pub async fn begin_world_info_commit(
    app_state: State<'_, Arc<AppState>>,
) -> Result<CommitBegin, CommandError> {
    app_state
        .services
        .world_info_service
        .begin_commit()
        .await
        .map_err(Into::into)
}

#[tauri::command]
pub async fn append_world_info_commit_chunk(
    request: tauri::ipc::Request<'_>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<u64, CommandError> {
    let (session_id, offset) = commit_headers(&request)?;
    let bytes = chunk_bytes_from_request(&request)?;
    app_state
        .services
        .world_info_service
        .append_commit(session_id, offset, &bytes)
        .await
        .map_err(Into::into)
}

#[tauri::command]
pub async fn finish_world_info_commit(
    session_id: String,
    expected_size: u64,
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    app_state
        .services
        .world_info_service
        .finish_commit(&session_id, expected_size)
        .await
        .map_err(Into::into)
}

#[tauri::command]
pub async fn abort_world_info_commit(
    session_id: String,
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    app_state
        .services
        .world_info_service
        .abort_commit(&session_id)
        .await
        .map_err(Into::into)
}

#[tauri::command]
pub async fn delete_world_info(
    dto: DeleteWorldInfoDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    log_command(format!("delete_world_info, name: {}", dto.name));

    app_state
        .services
        .world_info_service
        .delete_world_info(&dto.name)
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
    },
    UpsertEntriesBatch {
        book_name: String,
        entries: Vec<WorldEntry>,
    },
    DeleteEntries {
        book_name: String,
        uids: Vec<i64>,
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
}

fn default_catalog_limit() -> usize {
    50
}

fn default_search_top_k() -> usize {
    10
}

#[tauri::command]
pub async fn world_info_engine_handle(
    request: WorldInfoEngineRequest,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    let engine = &app_state.services.world_info_engine_service;
    match request {
        WorldInfoEngineRequest::ListBooks => {
            log_command("world_info_engine_handle:list_books");
            let books = engine
                .list_books()
                .await
                .map_err(map_command_error("Failed to list world books"))?;
            let summaries: Vec<WorldBookSummaryDto> = books
                .into_iter()
                .map(|b| WorldBookSummaryDto {
                    name: b.name,
                    display_name: b.display_name,
                    entry_count: b.entry_count,
                    revision: b.revision,
                    updated_at_ms: b.updated_at_ms,
                })
                .collect();
            to_json_value(summaries)
        }
        WorldInfoEngineRequest::ListEntries { book_name } => {
            run_json_command(
                "world_info_engine_handle:list_entries",
                "Failed to list world entries",
                engine.list_entries(&book_name),
            )
            .await
        }
        WorldInfoEngineRequest::GetEntry { book_name, uid } => {
            run_json_command(
                "world_info_engine_handle:get_entry",
                "Failed to get world entry",
                engine.get_entry(&book_name, uid),
            )
            .await
        }
        WorldInfoEngineRequest::UpsertEntry { book_name, entry } => {
            run_json_command(
                "world_info_engine_handle:upsert_entry",
                "Failed to upsert world entry",
                engine.upsert_entry(&book_name, *entry),
            )
            .await
        }
        WorldInfoEngineRequest::UpsertEntriesBatch { book_name, entries } => {
            run_json_command(
                "world_info_engine_handle:upsert_entries_batch",
                "Failed to batch upsert world entries",
                engine.upsert_entries_batch(&book_name, entries),
            )
            .await
        }
        WorldInfoEngineRequest::DeleteEntries { book_name, uids } => {
            run_json_command(
                "world_info_engine_handle:delete_entries",
                "Failed to delete world entries",
                engine.delete_entries(&book_name, &uids),
            )
            .await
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
    }
}

#[tauri::command]
pub async fn export_world_info_png(
    name: String,
    app_state: State<'_, Arc<AppState>>,
) -> Result<tauri::ipc::Response, CommandError> {
    log_command(format!("export_world_info_png, name: {name}"));
    let bytes = app_state
        .services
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
