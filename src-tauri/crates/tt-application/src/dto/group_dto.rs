use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use tt_domain::models::group::Group;

/// DTO for group responses; directly aliases the payload-first domain model.
pub type GroupDto = Group;

/// DTO for creating a new group
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateGroupDto {
    /// Name of the group
    pub name: String,

    /// List of character avatars (filenames) that are members of this group
    #[serde(default)]
    pub members: Vec<String>,

    /// URL or path to the group's avatar image
    #[serde(default)]
    pub avatar_url: Option<String>,

    /// Whether characters can respond to themselves in the group chat
    #[serde(default)]
    pub allow_self_responses: bool,

    /// Strategy for activating characters in the group chat
    #[serde(default)]
    pub activation_strategy: i32,

    /// Mode for generating responses in the group chat
    #[serde(default)]
    pub generation_mode: i32,

    /// List of character avatars (filenames) that are disabled in this group
    #[serde(default)]
    pub disabled_members: Vec<String>,

    /// Metadata for the current chat
    #[serde(default)]
    pub chat_metadata: HashMap<String, serde_json::Value>,

    /// Whether the group is favorited
    #[serde(default)]
    pub fav: bool,

    /// ID of the current chat (optional, will be generated if not provided)
    #[serde(default)]
    pub chat_id: Option<String>,

    /// List of all chat IDs associated with this group (optional)
    #[serde(default)]
    pub chats: Option<Vec<String>>,

    /// Delay in seconds for auto mode
    #[serde(default)]
    pub auto_mode_delay: Option<i32>,

    /// Prefix for joining messages in APPEND mode
    #[serde(default)]
    pub generation_mode_join_prefix: Option<String>,

    /// Suffix for joining messages in APPEND mode
    #[serde(default)]
    pub generation_mode_join_suffix: Option<String>,

    /// Whether to hide muted sprites
    #[serde(default, rename = "hideMutedSprites", alias = "hide_muted_sprites")]
    pub hide_muted_sprites: Option<bool>,

    /// Preserve unknown group JSON fields (payload-first).
    #[serde(default, flatten)]
    pub additional: HashMap<String, Value>,
}

/// DTO for updating a group.
///
/// Note: SillyTavern `groups/edit` writes the full group payload back to disk. For payload-first
/// fidelity, we accept the full `GroupDto` as the update DTO.
pub type UpdateGroupDto = GroupDto;

/// DTO for deleting a group
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteGroupDto {
    /// Unique identifier for the group to delete
    pub id: String,
}
