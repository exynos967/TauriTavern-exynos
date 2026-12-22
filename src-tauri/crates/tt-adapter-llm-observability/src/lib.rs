mod chat_completion_repository;
mod files;
mod readable;
mod recording;
mod request;
mod store;
mod types;

pub use chat_completion_repository::LoggingChatCompletionRepository;
pub use request::preview_chat_completion_request;
pub use store::{AsyncTaskSpawner, LlmApiLogStore};

pub const LLM_API_LOG_EVENT: &str = "tauritavern-llm-api-log";
