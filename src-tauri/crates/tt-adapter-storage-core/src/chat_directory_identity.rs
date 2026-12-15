use tt_domain::models::filename::sanitize_filename;

/// Normalizes a character stem into the canonical chat owner key used by both
/// `SqliteChatRepository` and `SqliteCharacterRepository`.
pub fn sanitize_chat_dir_key(value: &str, fallback: &str) -> String {
    let sanitized = sanitize_filename(value);
    if sanitized.is_empty() {
        fallback.to_string()
    } else {
        sanitized
    }
}
