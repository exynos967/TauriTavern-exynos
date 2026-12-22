use std::path::PathBuf;
use std::sync::Arc;

use tauri::{AppHandle, Emitter, Runtime};

pub use tt_adapter_llm_observability::{
    LLM_API_LOG_EVENT, LlmApiLogStore, LoggingChatCompletionRepository,
    LoggingTextCompletionRepository, preview_chat_completion_request,
};

pub fn new_tauri_llm_api_log_store<R: Runtime>(
    app_handle: AppHandle<R>,
    log_root: PathBuf,
) -> LlmApiLogStore {
    LlmApiLogStore::with_publisher_and_spawner(
        log_root,
        move |entry| {
            let _ = app_handle.emit(LLM_API_LOG_EVENT, entry);
        },
        Arc::new(|fut| {
            tauri::async_runtime::spawn(fut);
        }),
    )
}
