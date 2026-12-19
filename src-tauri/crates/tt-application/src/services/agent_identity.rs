use crate::errors::ApplicationError;
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::chat_state::chat_workspace_key;

pub fn workspace_id_for_stable_chat_id(
    chat_ref: &AgentChatRef,
    stable_chat_id: &str,
) -> Result<String, ApplicationError> {
    let kind = match chat_ref {
        AgentChatRef::Character { .. } => "character",
        AgentChatRef::Group { .. } => "group",
    };
    Ok(chat_workspace_key(kind, stable_chat_id))
}

pub(crate) fn validate_stable_chat_id(raw: &str) -> Result<String, ApplicationError> {
    if raw.is_empty() {
        return Err(ApplicationError::ValidationError(
            "agent.stable_chat_id_required: stableChatId is required".to_string(),
        ));
    }
    Ok(raw.to_string())
}
