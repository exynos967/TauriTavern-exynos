use std::collections::BTreeSet;

use serde_json::{Map, Value};
use tt_contracts::prompt_template::CommittedScopeUpdateDto;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::preset::PresetType;
use tt_domain::models::settings::revision::{
    GlobalVariableOp, SettingsRevisionTransition, try_apply_global_variable_ops,
    validate_variable_payload_size,
};
use tt_domain::models::tavern_helper::{
    extract_character_tavern_variables, tavern_helper_value_to_map,
};
use tt_ports::repositories::character_repository::CharacterRepository;
use tt_ports::repositories::preset_repository::PresetRepository;

use crate::errors::ApplicationError;

use super::PromptTemplateService;
use super::loaders::{load_optional_character, load_preset_json_and_variables};
use super::output_side_effects::{DrainedOutputAux, PendingOutputAuxVariables};
use super::scope_coordinator::{
    character_scope_lock_key, global_scope_lock_key, preset_scope_lock_key,
};

const MAX_APPLIED_OUTPUT_KEYS_PER_ASSET: usize = 64;

fn record_applied_output_key(
    keys: &mut Vec<String>,
    idempotency_key: &str,
    protected_pending_keys: &BTreeSet<String>,
) {
    if !keys.iter().any(|k| k == idempotency_key) {
        keys.push(idempotency_key.to_string());
    }
    // Prune oldest completed keys down to `MAX_APPLIED_OUTPUT_KEYS_PER_ASSET`, but NEVER evict
    // an idempotency key that still has an unfinished outbox (`pending_aux_json IS NOT NULL`) in
    // SQLite (or the currently executing key), preventing duplicate non-idempotent replay after
    // 64+ intervening operations on the same character or preset (P1-R8-06).
    let mut excess = keys.len().saturating_sub(MAX_APPLIED_OUTPUT_KEYS_PER_ASSET);
    if excess > 0 {
        keys.retain(|k| {
            if excess == 0 || k == idempotency_key || protected_pending_keys.contains(k) {
                true
            } else {
                excess -= 1;
                false
            }
        });
    }
}

/// Atomically applies incremental character variable ops with strict fallible bounds checking AND
/// per-asset idempotency key deduplication stored inside `data.extensions.tauritavern.appliedOutputKeys`
/// in the exact same card write (prevents duplicate array deletion on retry after outbox update
/// failure, P1-R7-08, P1-R7-09, P1-R8-06).
pub(super) async fn apply_character_tavern_variable_ops_idempotent(
    character_repository: &dyn CharacterRepository,
    character_stem: &str,
    ops: &[GlobalVariableOp],
    idempotency_key: &str,
    protected_pending_keys: &BTreeSet<String>,
) -> Result<(Map<String, Value>, bool), ApplicationError> {
    let raw_card = character_repository
        .read_character_card_json(character_stem)
        .await?;
    let mut doc = JsonDocument::parse(raw_card.as_bytes()).map_err(|err| {
        ApplicationError::InternalError(format!(
            "Failed to parse character card `{character_stem}`: {err}"
        ))
    })?;
    let mut applied_keys: Vec<String> = doc
        .get::<Vec<String>>(&["data", "extensions", "tauritavern", "appliedOutputKeys"])
        .ok()
        .flatten()
        .unwrap_or_default();
    let existing_th = doc
        .get::<Value>(&["data", "extensions", "tavern_helper"])
        .ok()
        .flatten();
    let mut section = existing_th
        .as_ref()
        .and_then(tavern_helper_value_to_map)
        .unwrap_or_default();
    let mut variables: Map<String, Value> = section
        .get("variables")
        .or_else(|| section.get("variales"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if applied_keys.iter().any(|k| k == idempotency_key) {
        return Ok((variables, false));
    }
    try_apply_global_variable_ops(&mut variables, ops)?;
    validate_variable_payload_size(&variables)?;
    record_applied_output_key(&mut applied_keys, idempotency_key, protected_pending_keys);
    section.remove("variales");
    section.insert("variables".to_string(), Value::Object(variables.clone()));
    doc.object_entry(&["data", "extensions"])
        .map_err(|err| {
            ApplicationError::InternalError(format!(
                "Failed to update character extensions object: {err}"
            ))
        })?
        .set("tavern_helper", &Value::Object(section));
    doc.object_entry(&["data", "extensions", "tauritavern"])
        .map_err(|err| {
            ApplicationError::InternalError(format!(
                "Failed to update character tauritavern extensions object: {err}"
            ))
        })?
        .set(
            "appliedOutputKeys",
            &Value::Array(applied_keys.into_iter().map(Value::String).collect()),
        );
    character_repository
        .write_character_card_json(character_stem, &doc.to_string(), None, None)
        .await?;
    Ok((variables, true))
}

/// Atomically applies incremental preset variable ops with strict fallible bounds checking AND
/// per-asset idempotency key deduplication stored inside `extensions.tauritavern.appliedOutputKeys`
/// in the exact same preset write (P1-R7-08, P1-R7-09, P1-R8-06).
pub(super) async fn apply_preset_tavern_variable_ops_idempotent(
    preset_repository: &dyn PresetRepository,
    preset_name: &str,
    ops: &[GlobalVariableOp],
    idempotency_key: &str,
    protected_pending_keys: &BTreeSet<String>,
) -> Result<(Map<String, Value>, bool), ApplicationError> {
    let mut doc = match preset_repository
        .get_preset(preset_name, &PresetType::OpenAI)
        .await?
    {
        Some(doc) => doc,
        None => preset_repository
            .get_default_preset(preset_name, &PresetType::OpenAI)
            .await?
            .ok_or_else(|| {
                ApplicationError::NotFound(format!("Preset `{preset_name}` not found"))
            })?,
    };
    let mut applied_keys: Vec<String> = doc
        .get::<Vec<String>>(&["extensions", "tauritavern", "appliedOutputKeys"])
        .ok()
        .flatten()
        .unwrap_or_default();
    let existing_th = doc
        .get::<Value>(&["extensions", "tavern_helper"])
        .ok()
        .flatten();
    let mut section = existing_th
        .as_ref()
        .and_then(tavern_helper_value_to_map)
        .unwrap_or_default();
    let mut variables: Map<String, Value> = section
        .get("variables")
        .or_else(|| section.get("variales"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if applied_keys.iter().any(|k| k == idempotency_key) {
        return Ok((variables, false));
    }
    try_apply_global_variable_ops(&mut variables, ops)?;
    validate_variable_payload_size(&variables)?;
    record_applied_output_key(&mut applied_keys, idempotency_key, protected_pending_keys);
    section.remove("variales");
    section.insert("variables".to_string(), Value::Object(variables.clone()));
    doc.object_entry(&["extensions"])
        .map_err(|err| {
            ApplicationError::InternalError(format!("Invalid preset extensions object: {err}"))
        })?
        .set("tavern_helper", &Value::Object(section));
    doc.object_entry(&["extensions", "tauritavern"])
        .map_err(|err| {
            ApplicationError::InternalError(format!(
                "Invalid preset tauritavern extensions object: {err}"
            ))
        })?
        .set(
            "appliedOutputKeys",
            &Value::Array(applied_keys.into_iter().map(Value::String).collect()),
        );
    preset_repository
        .save_preset(preset_name, &PresetType::OpenAI, doc)
        .await?;
    Ok((variables, true))
}

pub(crate) async fn persist_character_tavern_variables(
    character_repository: &dyn CharacterRepository,
    character_stem: &str,
    variables: &Map<String, Value>,
) -> Result<(), ApplicationError> {
    validate_variable_payload_size(variables)?;
    let raw_card = character_repository
        .read_character_card_json(character_stem)
        .await?;
    let mut doc = JsonDocument::parse(raw_card.as_bytes()).map_err(|err| {
        ApplicationError::InternalError(format!(
            "Failed to parse character card `{character_stem}`: {err}"
        ))
    })?;
    let existing_th = doc
        .get::<Value>(&["data", "extensions", "tavern_helper"])
        .ok()
        .flatten();
    let mut section = existing_th
        .as_ref()
        .and_then(tavern_helper_value_to_map)
        .unwrap_or_default();
    section.remove("variales");
    section.insert("variables".to_string(), Value::Object(variables.clone()));
    doc.object_entry(&["data", "extensions"])
        .map_err(|err| {
            ApplicationError::InternalError(format!(
                "Failed to update character extensions object: {err}"
            ))
        })?
        .set("tavern_helper", &Value::Object(section));
    character_repository
        .write_character_card_json(character_stem, &doc.to_string(), None, None)
        .await?;
    Ok(())
}

pub(crate) async fn persist_preset_tavern_variables(
    preset_repository: &dyn PresetRepository,
    preset_name: &str,
    variables: &Map<String, Value>,
) -> Result<(), ApplicationError> {
    validate_variable_payload_size(variables)?;
    let mut doc = match preset_repository
        .get_preset(preset_name, &PresetType::OpenAI)
        .await?
    {
        Some(doc) => doc,
        None => preset_repository
            .get_default_preset(preset_name, &PresetType::OpenAI)
            .await?
            .ok_or_else(|| {
                ApplicationError::NotFound(format!("Preset `{preset_name}` not found"))
            })?,
    };
    let existing_th = doc
        .get::<Value>(&["extensions", "tavern_helper"])
        .ok()
        .flatten();
    let mut section = existing_th
        .as_ref()
        .and_then(tavern_helper_value_to_map)
        .unwrap_or_default();
    section.remove("variales");
    section.insert("variables".to_string(), Value::Object(variables.clone()));
    doc.object_entry(&["extensions"])
        .map_err(|err| {
            ApplicationError::InternalError(format!("Invalid preset extensions object: {err}"))
        })?
        .set("tavern_helper", &Value::Object(section));
    preset_repository
        .save_preset(preset_name, &PresetType::OpenAI, doc)
        .await?;
    Ok(())
}

impl PromptTemplateService {
    pub(super) async fn drain_pending_output_aux(
        &self,
        workspace_key: &str,
        idempotency_key: &str,
        pending_raw: &str,
    ) -> Result<DrainedOutputAux, ApplicationError> {
        let pending: PendingOutputAuxVariables =
            serde_json::from_str(pending_raw).map_err(|e| {
                ApplicationError::InternalError(format!("Corrupt pending_aux_json outbox: {e}"))
            })?;
        let mut lock_keys = Vec::new();
        if pending.has_global_recovery() {
            lock_keys.push(global_scope_lock_key());
        }
        if let Some(stem) = pending.character_stem() {
            lock_keys.push(character_scope_lock_key(stem));
        }
        if let Some(preset_name) = pending.preset_name() {
            lock_keys.push(preset_scope_lock_key(preset_name));
        }
        for (scope, target) in &pending.completed_scopes {
            match scope.as_str() {
                "character" => lock_keys.push(character_scope_lock_key(target)),
                "preset" => lock_keys.push(preset_scope_lock_key(target)),
                _ => {}
            }
        }
        let _guards = self.host_scope_coordinator.lock_scopes(&lock_keys).await;
        self.drain_pending_output_aux_locked(workspace_key, idempotency_key, pending_raw, true)
            .await
    }

    pub(super) async fn drain_pending_output_aux_locked(
        &self,
        workspace_key: &str,
        idempotency_key: &str,
        pending_raw: &str,
        include_stored_global: bool,
    ) -> Result<DrainedOutputAux, ApplicationError> {
        let mut pending: PendingOutputAuxVariables =
            serde_json::from_str(pending_raw).map_err(|e| {
                ApplicationError::InternalError(format!("Corrupt pending_aux_json outbox: {e}"))
            })?;
        let recovered_transition = pending.settings_revision_transition.clone();
        let need_global_recovery = include_stored_global && pending.has_global_recovery();
        let recovered_chat_revision = include_stored_global
            .then_some(pending.chat_revision)
            .flatten();
        let mut committed = Vec::new();
        let mut mutated_pending = false;

        // Load active pending outbox keys from SQLite so per-asset FIFO pruning NEVER evicts an
        // idempotency key that still has an unfinished outbox awaiting retry (P1-R8-06).
        let protected_pending_keys =
            if pending.character_ops.is_some() || pending.preset_ops.is_some() {
                self.chat_state_service
                    .list_pending_output_side_effect_keys()
                    .await?
            } else {
                BTreeSet::new()
            };

        // 1. Drain Character scope with strict fallible ops replay + per-asset idempotency key
        // persisted in the same card write (prevents duplicate array deletion on retry AND aborts
        // on bounds violation, P1-R6-08, P1-R7-08, P1-R7-09, P1-R8-06).
        if pending.has_character() {
            let (stem, next_vars, applied_now) =
                if let Some((stem, ops)) = pending.character_ops.clone() {
                    let (vars, applied) = apply_character_tavern_variable_ops_idempotent(
                        self.character_repository.as_ref(),
                        &stem,
                        &ops,
                        idempotency_key,
                        &protected_pending_keys,
                    )
                    .await?;
                    (stem, vars, applied)
                } else {
                    let (stem, vars) = pending
                        .character
                        .clone()
                        .expect("character snapshot present");
                    persist_character_tavern_variables(
                        self.character_repository.as_ref(),
                        &stem,
                        &vars,
                    )
                    .await?;
                    (stem, vars, true)
                };
            let scope_key = format!("character:{stem}");
            let rev = if applied_now {
                self.host_scope_coordinator
                    .advance_scope_revision(&scope_key)
            } else {
                self.host_scope_coordinator
                    .current_scope_revision(&scope_key)
            };
            committed.push(CommittedScopeUpdateDto {
                scope: "character".to_string(),
                scope_key,
                revision: rev,
                variables: next_vars,
                resolved_message_id: None,
                resolved_swipe_id: None,
            });
            if !pending
                .completed_scopes
                .iter()
                .any(|(s, t)| s == "character" && t == &stem)
            {
                pending
                    .completed_scopes
                    .push(("character".to_string(), stem));
            }
            pending.character_ops = None;
            pending.character = None;
            mutated_pending = true;
            if pending.has_preset() || need_global_recovery || recovered_chat_revision.is_some() {
                let remaining = serde_json::to_string(&pending)
                    .map_err(|e| ApplicationError::InternalError(e.to_string()))?;
                self.chat_state_service
                    .update_output_side_effect_pending_aux(
                        workspace_key,
                        idempotency_key,
                        Some(remaining),
                    )
                    .await?;
            }
        }

        // 2. Drain Preset scope with strict fallible ops replay + per-asset idempotency key
        // persisted in the same preset write (P1-R6-08, P1-R7-08, P1-R7-09).
        if pending.has_preset() {
            let (preset_name, next_vars, applied_now) = if let Some((preset_name, ops)) =
                pending.preset_ops.clone()
            {
                if let Some(repo) = &self.preset_repository {
                    let (vars, applied) = apply_preset_tavern_variable_ops_idempotent(
                        repo.as_ref(),
                        &preset_name,
                        &ops,
                        idempotency_key,
                        &protected_pending_keys,
                    )
                    .await?;
                    (preset_name, vars, applied)
                } else {
                    (preset_name, Map::new(), false)
                }
            } else {
                let (preset_name, vars) = pending.preset.clone().expect("preset snapshot present");
                if let Some(repo) = &self.preset_repository {
                    persist_preset_tavern_variables(repo.as_ref(), &preset_name, &vars).await?;
                }
                (preset_name, vars, true)
            };
            let scope_key = format!("preset:{preset_name}");
            let rev = if applied_now {
                self.host_scope_coordinator
                    .advance_scope_revision(&scope_key)
            } else {
                self.host_scope_coordinator
                    .current_scope_revision(&scope_key)
            };
            committed.push(CommittedScopeUpdateDto {
                scope: "preset".to_string(),
                scope_key,
                revision: rev,
                variables: next_vars,
                resolved_message_id: None,
                resolved_swipe_id: None,
            });
            if !pending
                .completed_scopes
                .iter()
                .any(|(s, t)| s == "preset" && t == &preset_name)
            {
                pending
                    .completed_scopes
                    .push(("preset".to_string(), preset_name));
            }
            pending.preset_ops = None;
            pending.preset = None;
            mutated_pending = true;
            if need_global_recovery || recovered_chat_revision.is_some() {
                let remaining = serde_json::to_string(&pending)
                    .map_err(|e| ApplicationError::InternalError(e.to_string()))?;
                self.chat_state_service
                    .update_output_side_effect_pending_aux(
                        workspace_key,
                        idempotency_key,
                        Some(remaining),
                    )
                    .await?;
            }
        }

        // 3. Re-hydrate any scopes completed during an earlier partial attempt that failed before
        // returning to the caller (WITHOUT re-saving, P1-R7-07) so final `committedScopes` is complete.
        for (scope, target) in &pending.completed_scopes {
            let scope_key = format!("{scope}:{target}");
            if committed.iter().any(|c| c.scope_key == scope_key) {
                continue;
            }
            let vars = match scope.as_str() {
                "character" => load_optional_character(self.character_repository.as_ref(), target)
                    .await?
                    .map(|c| extract_character_tavern_variables(c.data.extensions.as_map()))
                    .unwrap_or_default(),
                "preset" => match &self.preset_repository {
                    Some(repo) => {
                        load_preset_json_and_variables(repo.as_ref(), target)
                            .await?
                            .1
                    }
                    None => Map::new(),
                },
                _ => continue,
            };
            committed.push(CommittedScopeUpdateDto {
                scope: scope.clone(),
                scope_key: scope_key.clone(),
                revision: self
                    .host_scope_coordinator
                    .current_scope_revision(&scope_key),
                variables: vars,
                resolved_message_id: None,
                resolved_swipe_id: None,
            });
        }

        // 4. Recover authoritative globals + settings revision from ONE single `StoredUserSettings`
        // read (fail-fast, never `.ok()`) BEFORE clearing the outbox row (P1-R6-07).
        let mut effective_transition = None;
        let mut effective_globals = None;
        if need_global_recovery {
            let (authoritative_globals, latest_revision) = self
                .chat_state_service
                .get_global_variables_and_revision()
                .await?;
            let rev = self.host_scope_coordinator.current_scope_revision("global");
            committed.push(CommittedScopeUpdateDto {
                scope: "global".to_string(),
                scope_key: "global".to_string(),
                revision: rev,
                variables: authoritative_globals.clone(),
                resolved_message_id: None,
                resolved_swipe_id: None,
            });
            effective_globals = Some(authoritative_globals);
            effective_transition = recovered_transition.map(|tr| SettingsRevisionTransition {
                previous: tr.previous,
                current: latest_revision,
            });
        }

        // 5. Clear `pending_aux_json` ONLY AFTER all auxiliary writes, prior-scope re-hydration,
        // AND authoritative global recovery succeeded (P1-R6-07, P1-R7-07).
        if mutated_pending
            || need_global_recovery
            || recovered_chat_revision.is_some()
            || !pending.completed_scopes.is_empty()
            || (!pending.has_character() && !pending.has_preset())
        {
            self.chat_state_service
                .update_output_side_effect_pending_aux(workspace_key, idempotency_key, None)
                .await?;
        }
        Ok(DrainedOutputAux {
            committed_scopes: committed,
            settings_revision_transition: effective_transition,
            global_variables: effective_globals,
            chat_revision: recovered_chat_revision,
        })
    }
}
