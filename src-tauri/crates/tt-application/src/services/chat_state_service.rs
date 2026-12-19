use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::{Map, Value};
use uuid::Uuid;

use crate::errors::ApplicationError;
use tt_domain::models::chat_state::{
    ChatStateVersion, SceneWorkingSet, collect_reachable_state_ids, compute_chat_state_digest,
    project_state_to_chat_metadata, resolve_effective_state_id, seed_state_from_chat_metadata,
};
use tt_ports::repositories::chat_state_repository::{
    AtomicOutputSideEffectCommit, AtomicOutputSideEffectOutcome, ChatStateRepository,
};
use tt_ports::repositories::settings_repository::SettingsRepository;

/// Key in `native_settings` storing global template/TavernHelper variables.
pub const TEMPLATE_GLOBAL_VARS_NATIVE_KEY: &str = "template_global_vars";

/// Single source of truth for branch/swipe-aware chat state versions:
/// chat/local variables, timed WorldInfo / scene working set, and Agent `persist/` manifests.
pub struct ChatStateService {
    state_repository: Arc<dyn ChatStateRepository>,
    settings_repository: Arc<dyn SettingsRepository>,
}

impl ChatStateService {
    pub fn new(
        state_repository: Arc<dyn ChatStateRepository>,
        settings_repository: Arc<dyn SettingsRepository>,
    ) -> Self {
        Self {
            state_repository,
            settings_repository,
        }
    }

    pub async fn get_state(
        &self,
        workspace_key: &str,
        state_id: &str,
    ) -> Result<Option<ChatStateVersion>, ApplicationError> {
        Ok(self
            .state_repository
            .get_state(workspace_key, state_id)
            .await?)
    }

    pub async fn list_states(
        &self,
        workspace_key: &str,
    ) -> Result<Vec<ChatStateVersion>, ApplicationError> {
        Ok(self.state_repository.list_states(workspace_key).await?)
    }

    /// Resolves the effective branch state for `messages[..=up_to_index]`.
    ///
    /// Walks backwards from `up_to_index` (or the final message) along the active `swipe_id`
    /// path. When a committed `stateId` pointer is found, loads that immutable version;
    /// otherwise seeds an uncommitted root state from `fallback_chat_metadata` (if any).
    pub async fn resolve_effective_state(
        &self,
        workspace_key: &str,
        messages: &[Value],
        up_to_index: Option<usize>,
        fallback_chat_metadata: Option<&Value>,
    ) -> Result<ChatStateVersion, ApplicationError> {
        if let Some(state_id) = resolve_effective_state_id(messages, up_to_index)
            && let Some(found) = self
                .state_repository
                .get_state(workspace_key, &state_id)
                .await?
        {
            return Ok(found);
        }

        let now = chrono::Utc::now().timestamp_millis();
        let mut root = ChatStateVersion::empty_root(workspace_key, now);
        if let Some(meta) = fallback_chat_metadata {
            let (vars, scene) = seed_state_from_chat_metadata(meta);
            let vars_json = serde_json::to_string(&vars).unwrap_or_else(|_| "{}".into());
            let scene_json = serde_json::to_string(&scene).unwrap_or_else(|_| "{}".into());
            root.variables = vars;
            root.scene_working_set = scene;
            root.content_digest = compute_chat_state_digest(&vars_json, &scene_json, None);
        }
        Ok(root)
    }

    async fn build_next_state_version(
        &self,
        workspace_key: &str,
        parent_state_id: Option<&str>,
        run_id: Option<&str>,
        variables: Map<String, Value>,
        scene_working_set: SceneWorkingSet,
        persist_manifest_json: Option<String>,
    ) -> Result<ChatStateVersion, ApplicationError> {
        let normalized_parent = parent_state_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let inherited_manifest = match (persist_manifest_json, normalized_parent.as_deref()) {
            (Some(explicit), _) => Some(explicit),
            (None, Some(pid)) => {
                let parent = self
                    .state_repository
                    .get_state(workspace_key, pid)
                    .await?
                    .ok_or_else(|| {
                        ApplicationError::NotFound(format!(
                            "Parent branch state `{pid}` not found in workspace `{workspace_key}`"
                        ))
                    })?;
                parent.persist_manifest_json
            }
            (None, None) => None,
        };

        let vars_json = serde_json::to_string(&variables).map_err(|e| {
            ApplicationError::ValidationError(format!("Failed to serialize chat variables: {e}"))
        })?;
        let scene_json = serde_json::to_string(&scene_working_set).map_err(|e| {
            ApplicationError::ValidationError(format!("Failed to serialize scene working set: {e}"))
        })?;
        let digest =
            compute_chat_state_digest(&vars_json, &scene_json, inherited_manifest.as_deref());

        Ok(ChatStateVersion {
            workspace_key: workspace_key.to_owned(),
            state_id: Uuid::new_v4().to_string(),
            parent_state_id: normalized_parent,
            run_id: run_id.map(ToOwned::to_owned),
            variables,
            scene_working_set,
            persist_manifest_json: inherited_manifest,
            content_digest: digest,
            created_at_ms: chrono::Utc::now().timestamp_millis(),
        })
    }

    fn serialize_global_variables_update(
        global_variables_update: Option<Map<String, Value>>,
    ) -> Result<Option<(String, String)>, ApplicationError> {
        match global_variables_update {
            Some(vars) => {
                let raw = serde_json::to_string(&Value::Object(vars)).map_err(|e| {
                    ApplicationError::ValidationError(format!(
                        "Serialize template_global_vars: {e}"
                    ))
                })?;
                Ok(Some((TEMPLATE_GLOBAL_VARS_NATIVE_KEY.to_string(), raw)))
            }
            None => Ok(None),
        }
    }

    /// Commits a new immutable `ChatStateVersion` derived from `parent_state_id`.
    ///
    /// When `persist_manifest_json` is `None`, automatically preserves the parent's
    /// `persist_manifest_json` so normal turns never lose Agent `persist/` file ownership.
    /// If the resulting triple `(variables, scene_working_set, persist_manifest_json)` has
    /// the same `content_digest` as `parent_state_id`, idempotently returns the parent version.
    pub async fn commit_next_state(
        &self,
        workspace_key: &str,
        parent_state_id: Option<&str>,
        run_id: Option<&str>,
        variables: Map<String, Value>,
        scene_working_set: SceneWorkingSet,
        persist_manifest_json: Option<String>,
    ) -> Result<ChatStateVersion, ApplicationError> {
        let version = self
            .build_next_state_version(
                workspace_key,
                parent_state_id,
                run_id,
                variables,
                scene_working_set,
                persist_manifest_json,
            )
            .await?;
        Ok(self.state_repository.commit_state(version).await?)
    }

    /// Atomically persists any variable/scene-working-set mutations produced during real
    /// context compilation (global-only, branch-only, or combined inside one SQLite write tx).
    pub async fn commit_compiled_context_state(
        &self,
        effective_state: &ChatStateVersion,
        next_variables: Map<String, Value>,
        next_scene_working_set: SceneWorkingSet,
        next_global_variables: Option<Map<String, Value>>,
    ) -> Result<Option<ChatStateVersion>, ApplicationError> {
        let branch_changed = next_variables != effective_state.variables
            || next_scene_working_set != effective_state.scene_working_set;
        if !branch_changed && next_global_variables.is_none() {
            return Ok(None);
        }

        let version = if branch_changed {
            let parent_id =
                (!effective_state.state_id.is_empty()).then_some(effective_state.state_id.as_str());
            Some(
                self.build_next_state_version(
                    &effective_state.workspace_key,
                    parent_id,
                    None,
                    next_variables,
                    next_scene_working_set,
                    None,
                )
                .await?,
            )
        } else {
            None
        };
        let global_update = Self::serialize_global_variables_update(next_global_variables)?;
        Ok(self
            .state_repository
            .commit_state_and_globals(version, global_update)
            .await?)
    }

    pub async fn get_output_side_effect_state(
        &self,
        workspace_key: &str,
        idempotency_key: &str,
    ) -> Result<Option<ChatStateVersion>, ApplicationError> {
        Ok(self
            .state_repository
            .get_output_side_effect_state(workspace_key, idempotency_key)
            .await?)
    }

    /// Atomically commits AI output side effects inside a single SQLite write transaction:
    /// checks/registers the unique `(workspace_key, idempotency_key)`, optionally updates
    /// global variables in `native_settings`, and commits the next `ChatStateVersion`.
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_output_side_effect_atomic(
        &self,
        workspace_key: &str,
        idempotency_key: &str,
        parent_state_id: Option<&str>,
        run_id: Option<&str>,
        variables: Map<String, Value>,
        scene_working_set: SceneWorkingSet,
        persist_manifest_json: Option<String>,
        global_variables_update: Option<Map<String, Value>>,
    ) -> Result<AtomicOutputSideEffectOutcome, ApplicationError> {
        let version = self
            .build_next_state_version(
                workspace_key,
                parent_state_id,
                run_id,
                variables,
                scene_working_set,
                persist_manifest_json,
            )
            .await?;
        let global_update = Self::serialize_global_variables_update(global_variables_update)?;

        Ok(self
            .state_repository
            .commit_output_side_effect_atomic(AtomicOutputSideEffectCommit {
                workspace_key: workspace_key.to_owned(),
                idempotency_key: idempotency_key.to_owned(),
                version,
                global_variables_update: global_update,
            })
            .await?)
    }

    /// Forks a chat's reachable state versions (and any referenced `persist/` disk trees)
    /// from `source_workspace_key` into `target_workspace_key`.
    pub async fn fork_chat_states(
        &self,
        source_workspace_key: &str,
        target_workspace_key: &str,
        kept_messages: &[Value],
    ) -> Result<usize, ApplicationError> {
        let reachable = collect_reachable_state_ids(kept_messages);
        let filter = if reachable.is_empty() {
            None
        } else {
            Some(&reachable)
        };
        Ok(self
            .state_repository
            .copy_states(source_workspace_key, target_workspace_key, filter)
            .await?)
    }

    /// Sweeps all state versions and on-disk `persistent-states/` directories not reachable
    /// from any message or swipe slot in `messages`.
    pub async fn prune_chat_states(
        &self,
        workspace_key: &str,
        messages: &[Value],
    ) -> Result<Vec<String>, ApplicationError> {
        let retained = collect_reachable_state_ids(messages);
        self.prune_with_retained_ids(workspace_key, &retained).await
    }

    pub async fn prune_with_retained_ids(
        &self,
        workspace_key: &str,
        retained: &BTreeSet<String>,
    ) -> Result<Vec<String>, ApplicationError> {
        Ok(self
            .state_repository
            .prune_unreachable_states(workspace_key, retained)
            .await?)
    }

    pub async fn get_global_variables(&self) -> Result<Map<String, Value>, ApplicationError> {
        let Some(raw) = self
            .settings_repository
            .load_native_json(TEMPLATE_GLOBAL_VARS_NATIVE_KEY)
            .await?
        else {
            return Ok(Map::new());
        };
        let parsed: Value = serde_json::from_str(&raw).map_err(|e| {
            ApplicationError::InternalError(format!("Invalid template_global_vars JSON: {e}"))
        })?;
        Ok(parsed.as_object().cloned().unwrap_or_default())
    }

    pub async fn set_global_variables(
        &self,
        vars: Map<String, Value>,
    ) -> Result<(), ApplicationError> {
        let global_update = Self::serialize_global_variables_update(Some(vars))?;
        self.state_repository
            .commit_state_and_globals(None, global_update)
            .await?;
        Ok(())
    }

    /// Projects the effective branch state into an ST `.jsonl` header's `chat_metadata` for export.
    pub fn project_to_st_chat_metadata(state: &ChatStateVersion, chat_metadata: &mut Value) {
        project_state_to_chat_metadata(state, chat_metadata);
    }
}
