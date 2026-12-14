use serde::{Deserialize, Serialize};
use tt_ports::repositories::chat_repository::{
    ChatSearchResult, PinnedCharacterChat, PinnedGroupChat,
};

pub type ChatSearchResultDto = ChatSearchResult;
pub type PinnedCharacterChatDto = PinnedCharacterChat;
pub type PinnedGroupChatDto = PinnedGroupChat;

/// DTO for renaming a chat
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenameChatDto {
    pub character_name: String,
    pub old_file_name: String,
    pub new_file_name: String,
}

/// DTO for deleting a group chat payload
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteGroupChatDto {
    pub id: String,
}

/// DTO for importing character chats from uploaded files
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportCharacterChatsDto {
    pub character_name: String,
    pub character_display_name: Option<String>,
    pub user_name: Option<String>,
    pub file_path: String,
    pub file_type: String,
}

/// DTO for importing group chats from uploaded files
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportGroupChatDto {
    pub file_path: String,
}

/// DTO for restoring a character chat from a history backup.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreCharacterChatBackupDto {
    pub backup_name: String,
    pub character_name: String,
    pub character_display_name: String,
}

/// DTO for restoring a group chat from a history backup.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreGroupChatBackupDto {
    pub backup_name: String,
}

/// DTO for renaming a group chat file
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenameGroupChatDto {
    pub old_file_name: String,
    pub new_file_name: String,
}
