use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::{Map, Value};
use uuid::Uuid;

use crate::errors::ApplicationError;
use tt_domain::models::chat_state::{
    ChatStateVersion, SceneWorkingSet, collect_reachable_state_ids, compute_chat_state_digest,
    count_effective_timed_scan_messages, extract_projected_state_id_from_metadata,
    project_state_to_chat_metadata, resolve_effective_state_id_for_swipe,
    seed_state_from_chat_metadata_with_chat_len,
};
use tt_domain::models::settings::revision::{
    GlobalVariablesUpdate, SettingsRevisionTransition, UserSettingsRevision,
};
use tt_ports::repositories::chat_state_repository::{
    AtomicOutputSideEffectCommit, AtomicOutputSideEffectOutcome, ChatStateBinding,
    ChatStateCommitOutcome, ChatStateRepository, OutputSideEffectRecord,
};
use tt_ports::repositories::settings_repository::SettingsRepository;

/// Authoritative response returned by `ChatStateService::patch_global_variables`.
/// Exposes both `transition` and top-level `previous`/`current` for revision compatibility,
/// alongside the post-transaction merged `variables` map.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GlobalVariablesPatchResultDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous: Option<UserSettingsRevision>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<UserSettingsRevision>,
    pub transition: Option<SettingsRevisionTransition>,
    pub variables: Map<String, Value>,
}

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
        self.resolve_effective_state_for_swipe(
            workspace_key,
            messages,
            up_to_index,
            None,
            fallback_chat_metadata,
        )
        .await
    }

    /// Resolves the effective branch state for `messages[..=up_to_index]` honoring an optional
    /// explicit `target_swipe` on `messages[up_to_index]` (never leaking the active swipe's state
    /// into a non-active sibling swipe).
    pub async fn resolve_effective_state_for_swipe(
        &self,
        workspace_key: &str,
        messages: &[Value],
        up_to_index: Option<usize>,
        target_swipe: Option<usize>,
        fallback_chat_metadata: Option<&Value>,
    ) -> Result<ChatStateVersion, ApplicationError> {
        if let Some(state_id) =
            resolve_effective_state_id_for_swipe(messages, up_to_index, target_swipe)
            && let Some(found) = self
                .state_repository
                .get_state(workspace_key, &state_id)
                .await?
        {
            return Ok(found);
        }

        let now = chrono::Utc::now().timestamp_millis();
        let mut root = ChatStateVersion::empty_root(workspace_key, now);
        // Only seed an uncommitted root state from `chat_metadata` when the metadata is a legacy
        // unprojected ST header. If `projectedStateId` is set, the metadata mirrors a committed
        // branch (e.g. a sibling excluded by `up_to_index` during REGENERATE) and must NOT leak
        // into an uncommitted root prefix.
        if let Some(meta) = fallback_chat_metadata
            && extract_projected_state_id_from_metadata(meta).is_none()
        {
            let effective_len = count_effective_timed_scan_messages(messages, up_to_index);
            let (vars, scene) =
                seed_state_from_chat_metadata_with_chat_len(meta, Some(effective_len));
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
        binding: Option<ChatStateBinding>,
        effective_state: &ChatStateVersion,
        next_variables: Map<String, Value>,
        next_scene_working_set: SceneWorkingSet,
        next_global_variables: Option<GlobalVariablesUpdate>,
    ) -> Result<ChatStateCommitOutcome, ApplicationError> {
        let branch_changed = next_variables != effective_state.variables
            || next_scene_working_set != effective_state.scene_working_set;
        let has_global_update = match &next_global_variables {
            Some(GlobalVariablesUpdate::Patch(ops)) => !ops.is_empty(),
            Some(GlobalVariablesUpdate::PatchTopLevel { set, delete }) => {
                !set.is_empty() || !delete.is_empty()
            }
            Some(GlobalVariablesUpdate::ReplaceAll(_)) => true,
            None => false,
        };
        let has_message_binding = binding
            .as_ref()
            .is_some_and(|b| b.message_variables.is_some());
        if !branch_changed && !has_global_update && !has_message_binding {
            return Ok(ChatStateCommitOutcome::default());
        }
        let global_update = has_global_update.then_some(next_global_variables).flatten();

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

        Ok(self
            .state_repository
            .commit_state_and_globals(version, binding, global_update)
            .await?)
    }

    /// Atomically updates only a single message swipe's `variables` slot inside one SQLite write tx.
    pub async fn commit_message_variables_only(
        &self,
        binding: ChatStateBinding,
    ) -> Result<(), ApplicationError> {
        self.state_repository
            .commit_state_and_globals(None, Some(binding), None)
            .await?;
        Ok(())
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

    pub async fn get_output_side_effect_record(
        &self,
        workspace_key: &str,
        idempotency_key: &str,
    ) -> Result<Option<OutputSideEffectRecord>, ApplicationError> {
        Ok(self
            .state_repository
            .get_output_side_effect_record(workspace_key, idempotency_key)
            .await?)
    }

    pub async fn update_output_side_effect_pending_aux(
        &self,
        workspace_key: &str,
        idempotency_key: &str,
        pending_aux_json: Option<String>,
    ) -> Result<(), ApplicationError> {
        Ok(self
            .state_repository
            .update_output_side_effect_pending_aux(workspace_key, idempotency_key, pending_aux_json)
            .await?)
    }

    pub async fn list_pending_output_side_effect_keys(
        &self,
    ) -> Result<BTreeSet<String>, ApplicationError> {
        Ok(self
            .state_repository
            .list_pending_output_side_effect_keys()
            .await?)
    }

    /// Atomically commits AI output side effects inside a single SQLite write transaction:
    /// checks/registers the unique `(workspace_key, idempotency_key)`, optionally updates
    /// global variables in user settings, and commits the next `ChatStateVersion`.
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
        global_variables_update: Option<GlobalVariablesUpdate>,
        binding: ChatStateBinding,
        pending_aux_json: Option<String>,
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

        Ok(self
            .state_repository
            .commit_output_side_effect_atomic(AtomicOutputSideEffectCommit {
                workspace_key: workspace_key.to_owned(),
                idempotency_key: idempotency_key.to_owned(),
                version,
                global_variables_update,
                binding: Some(binding),
                pending_aux_json,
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

    pub async fn prune_persisted_chat_states(
        &self,
        chat_ref: &tt_domain::models::agent::AgentChatRef,
        stable_chat_id: &str,
    ) -> Result<Vec<String>, ApplicationError> {
        Ok(self
            .state_repository
            .prune_unreachable_states_for_chat(chat_ref, stable_chat_id)
            .await?)
    }

    pub async fn get_global_variables(&self) -> Result<Map<String, Value>, ApplicationError> {
        Ok(self.settings_repository.load_global_variables().await?)
    }

    /// Reads both the authoritative global variable map AND the matching `UserSettingsRevision`
    /// from one single consistent read snapshot (fail-fast, P1-R6-07).
    pub async fn get_global_variables_and_revision(
        &self,
    ) -> Result<
        (
            Map<String, Value>,
            tt_domain::models::settings::revision::UserSettingsRevision,
        ),
        ApplicationError,
    > {
        Ok(self
            .settings_repository
            .load_global_variables_and_revision()
            .await?)
    }

    pub async fn set_global_variables(
        &self,
        vars: Map<String, Value>,
    ) -> Result<Option<SettingsRevisionTransition>, ApplicationError> {
        let outcome = self
            .state_repository
            .commit_state_and_globals(None, None, Some(GlobalVariablesUpdate::ReplaceAll(vars)))
            .await?;
        Ok(outcome.settings_revision_transition)
    }

    /// Atomically applies literal top-level global-variable mutations (`set` and `delete`)
    /// inside a single SQLite write transaction without splitting dotted/bracketed keys or
    /// clobbering concurrent updates to disjoint keys.
    pub async fn patch_global_variables(
        &self,
        set: Map<String, Value>,
        delete: Vec<String>,
    ) -> Result<GlobalVariablesPatchResultDto, ApplicationError> {
        let outcome = self
            .state_repository
            .commit_state_and_globals(
                None,
                None,
                Some(GlobalVariablesUpdate::PatchTopLevel { set, delete }),
            )
            .await?;
        let transition = outcome.settings_revision_transition;
        let variables = match outcome.global_variables {
            Some(vars) => vars,
            None => self.settings_repository.load_global_variables().await?,
        };
        Ok(GlobalVariablesPatchResultDto {
            previous: transition.as_ref().map(|t| t.previous.clone()),
            current: transition.as_ref().map(|t| t.current.clone()),
            transition,
            variables,
        })
    }

    /// Projects the effective branch state into an ST `.jsonl` header's `chat_metadata` for export.
    pub fn project_to_st_chat_metadata(state: &ChatStateVersion, chat_metadata: &mut Value) {
        project_state_to_chat_metadata(state, chat_metadata);
    }
}
