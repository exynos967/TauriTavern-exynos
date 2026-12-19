use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tt_domain::models::chat_state::{ChatStateVersion, SceneWorkingSet};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatStateVersionDto {
    pub workspace_key: String,
    pub state_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_state_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub variables: Map<String, Value>,
    pub scene_working_set: SceneWorkingSet,
    pub has_persist_manifest: bool,
    pub content_digest: String,
    pub created_at_ms: i64,
}

impl From<ChatStateVersion> for ChatStateVersionDto {
    fn from(v: ChatStateVersion) -> Self {
        Self {
            workspace_key: v.workspace_key,
            state_id: v.state_id,
            parent_state_id: v.parent_state_id,
            run_id: v.run_id,
            variables: v.variables,
            scene_working_set: v.scene_working_set,
            has_persist_manifest: v.persist_manifest_json.is_some(),
            content_digest: v.content_digest,
            created_at_ms: v.created_at_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatStatePruneResultDto {
    pub workspace_key: String,
    pub removed_state_ids: Vec<String>,
}
