use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// Timed WorldInfo state stored inside `ChatStateVersion.scene_working_set_json`.
/// Keys are canonical entry refs (`"{book}#{uid}"`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimedWorldInfoState {
    #[serde(default)]
    pub sticky: BTreeMap<String, i32>,
    #[serde(default)]
    pub cooldown: BTreeMap<String, i32>,
}

/// Persistent `@INJECT` entry stored inside the branch working set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistentInject {
    pub id: String,
    pub content: String,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub static_prefix: bool,
}

/// Unified scene working set persisted per branch/swipe state version.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SceneWorkingSet {
    #[serde(default)]
    pub timed_world_info: TimedWorldInfoState,
    #[serde(default)]
    pub active_anchors: Vec<String>,
    #[serde(default)]
    pub persistent_injects: Vec<PersistentInject>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

/// Immutable branch/swipe state version node in `chat_state_versions`.
///
/// Converges chat/local variables, timed WorldInfo / scene working set, and Agent
/// `persist/` manifests into a single branch-aware version tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatStateVersion {
    pub workspace_key: String,
    pub state_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_state_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default)]
    pub variables: Map<String, Value>,
    #[serde(default)]
    pub scene_working_set: SceneWorkingSet,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persist_manifest_json: Option<String>,
    pub content_digest: String,
    pub created_at_ms: i64,
}

impl ChatStateVersion {
    pub fn empty_root(workspace_key: impl Into<String>, created_at_ms: i64) -> Self {
        let variables = Map::new();
        let scene_working_set = SceneWorkingSet::default();
        let vars_json = "{}";
        let scene_json = serde_json::to_string(&scene_working_set).unwrap_or_else(|_| "{}".into());
        let content_digest = compute_chat_state_digest(vars_json, &scene_json, None);
        Self {
            workspace_key: workspace_key.into(),
            state_id: String::new(),
            parent_state_id: None,
            run_id: None,
            variables,
            scene_working_set,
            persist_manifest_json: None,
            content_digest,
            created_at_ms,
        }
    }

    /// Returns the disk directory state ID referenced by `persist_manifest_json`, if any.
    /// When a non-Agent turn forks a state version from an earlier Agent state without
    /// changing `persist/` files, `persist_manifest_json` retains the original manifest's
    /// `stateId` so disk files are shared without copying and protected during GC.
    pub fn persist_disk_state_id(&self) -> Option<String> {
        let raw = self.persist_manifest_json.as_deref()?;
        let parsed: Value = serde_json::from_str(raw).ok()?;
        parsed
            .get("stateId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    }
}

/// Computes the deterministic SHA-256 content digest across the three versioned state parts.
pub fn compute_chat_state_digest(
    variables_json: &str,
    scene_working_set_json: &str,
    persist_manifest_json: Option<&str>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"v1:vars:");
    hasher.update((variables_json.len() as u64).to_le_bytes());
    hasher.update(variables_json.as_bytes());
    hasher.update(b":scene:");
    hasher.update((scene_working_set_json.len() as u64).to_le_bytes());
    hasher.update(scene_working_set_json.as_bytes());
    hasher.update(b":persist:");
    if let Some(manifest) = persist_manifest_json {
        hasher.update(b"1:");
        hasher.update((manifest.len() as u64).to_le_bytes());
        hasher.update(manifest.as_bytes());
    } else {
        hasher.update(b"0");
    }
    hex_lower(&hasher.finalize())
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Extracts the committed `stateId` pointer from a message or swipe `extra` object.
/// Prefers unified `extra.tauritavern.stateId` and falls back to legacy
/// `extra.tauritavern.agent.persistStateId` (ignoring `persistStateStatus == "not_committed"`).
pub fn extract_state_id_from_extra(extra: &Value) -> Option<String> {
    if let Some(id) = extra
        .pointer("/tauritavern/stateId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(id.to_owned());
    }
    let agent = extra
        .pointer("/tauritavern/agent")
        .and_then(Value::as_object)?;
    let status = agent
        .get("persistStateStatus")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    if status == "not_committed" {
        return None;
    }
    agent
        .get("persistStateId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// Extracts the effective `stateId` for a message, consulting the active `swipe_id`
/// slot in `swipe_info` (defaulting to swipe 0 when `swipe_id` is omitted) first and
/// falling back to top-level `message.extra`.
pub fn extract_message_state_id(message: &Value) -> Option<String> {
    let active_swipe = message.get("swipe_id").and_then(Value::as_u64).unwrap_or(0) as usize;
    if let Some(id) = extract_swipe_state_id(message, active_swipe) {
        return Some(id);
    }
    message.get("extra").and_then(extract_state_id_from_extra)
}

pub fn extract_swipe_state_id(message: &Value, swipe_id: usize) -> Option<String> {
    message
        .get("swipe_info")
        .and_then(Value::as_array)
        .and_then(|swipes| swipes.get(swipe_id))
        .and_then(|slot| slot.get("extra"))
        .and_then(extract_state_id_from_extra)
}

/// Walks backwards from `up_to_index` (inclusive, or last message if `None`) to find
/// the effective branch state pointer for the active swipe path.
pub fn resolve_effective_state_id(
    messages: &[Value],
    up_to_index: Option<usize>,
) -> Option<String> {
    if messages.is_empty() {
        return None;
    }
    let end = up_to_index
        .map(|i| i.min(messages.len() - 1))
        .unwrap_or(messages.len() - 1);
    for msg in messages[..=end].iter().rev() {
        if let Some(id) = extract_message_state_id(msg) {
            return Some(id);
        }
    }
    None
}

/// Collects every `stateId` reachable from any message or any `swipe_info[*]` slot.
pub fn collect_reachable_state_ids(messages: &[Value]) -> BTreeSet<String> {
    let mut retained = BTreeSet::new();
    for msg in messages {
        if let Some(id) = msg.get("extra").and_then(extract_state_id_from_extra) {
            retained.insert(id);
        }
        if let Some(swipes) = msg.get("swipe_info").and_then(Value::as_array) {
            for slot in swipes {
                if let Some(id) = slot.get("extra").and_then(extract_state_id_from_extra) {
                    retained.insert(id);
                }
            }
        }
    }
    retained
}

/// Writes the unified `extra.tauritavern.stateId` pointer onto a message.
pub fn set_message_state_id(message: &mut Value, state_id: &str) {
    let Some(obj) = message.as_object_mut() else {
        return;
    };
    let extra = obj
        .entry("extra")
        .or_insert_with(|| Value::Object(Map::new()));
    if !extra.is_object() {
        *extra = Value::Object(Map::new());
    }
    let tt = extra
        .as_object_mut()
        .expect("object")
        .entry("tauritavern")
        .or_insert_with(|| Value::Object(Map::new()));
    if !tt.is_object() {
        *tt = Value::Object(Map::new());
    }
    tt.as_object_mut()
        .expect("object")
        .insert("stateId".to_string(), Value::String(state_id.to_owned()));
}

/// Writes the unified `swipe_info[swipe_id].extra.tauritavern.stateId` pointer.
pub fn set_swipe_state_id(message: &mut Value, swipe_id: usize, state_id: &str) {
    let Some(obj) = message.as_object_mut() else {
        return;
    };
    let swipes = obj
        .entry("swipe_info")
        .or_insert_with(|| Value::Array(Vec::new()));
    if !swipes.is_array() {
        *swipes = Value::Array(Vec::new());
    }
    let arr = swipes.as_array_mut().expect("array");
    while arr.len() <= swipe_id {
        arr.push(Value::Object(Map::new()));
    }
    set_message_state_id(&mut arr[swipe_id], state_id);
}

fn active_swipe_index(message: &Value) -> usize {
    message
        .get("swipe_id")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0)
}

fn any_swipe_has_message_vars(message: &Value) -> bool {
    message
        .get("swipe_info")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().any(|slot| {
                slot.pointer("/extra/tauritavern/messageVars")
                    .and_then(Value::as_object)
                    .is_some()
            })
        })
}

pub fn extract_swipe_message_vars(message: &Value, swipe_id: Option<usize>) -> Map<String, Value> {
    let active_swipe = active_swipe_index(message);
    let target_swipe = swipe_id.unwrap_or(active_swipe);
    if let Some(vars) = message
        .get("variables")
        .and_then(Value::as_array)
        .and_then(|slots| slots.get(target_swipe))
        .and_then(Value::as_object)
    {
        return vars.clone();
    }
    if let Some(vars) = message
        .get("swipe_info")
        .and_then(Value::as_array)
        .and_then(|arr| arr.get(target_swipe))
        .and_then(|slot| slot.pointer("/extra/tauritavern/messageVars"))
        .and_then(Value::as_object)
    {
        return vars.clone();
    }
    if target_swipe == active_swipe && !any_swipe_has_message_vars(message) {
        return message
            .pointer("/extra/tauritavern/messageVars")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
    }
    Map::new()
}

/// Reads message-scoped variables for the active swipe.
pub fn extract_message_vars(message: &Value) -> Map<String, Value> {
    extract_swipe_message_vars(message, None)
}

pub fn set_swipe_message_vars(message: &mut Value, swipe_id: usize, vars: Map<String, Value>) {
    if !message.is_object() {
        return;
    }
    let active = active_swipe_index(message);
    let legacy = message
        .pointer_mut("/extra/tauritavern")
        .and_then(Value::as_object_mut)
        .and_then(|tt| tt.remove("messageVars"));
    let migrate_active = legacy.is_some() && !any_swipe_has_message_vars(message);
    if !message["variables"].is_array() {
        message["variables"] = json!([]);
    }
    let slots = message["variables"].as_array_mut().expect("array");
    let last = if migrate_active {
        active.max(swipe_id)
    } else {
        swipe_id
    };
    if slots.len() <= last {
        slots.resize(last + 1, Value::Null);
    }
    if migrate_active && slots[active].is_null() {
        slots[active] = legacy.unwrap_or_default();
    }
    slots[swipe_id] = Value::Object(vars);
    if let Some(tt) = message
        .pointer_mut(&format!("/swipe_info/{swipe_id}/extra/tauritavern"))
        .and_then(Value::as_object_mut)
    {
        tt.remove("messageVars");
    }
}

/// Writes message-scoped variables onto the message's active swipe.
pub fn set_message_vars(message: &mut Value, vars: Map<String, Value>) {
    let active_swipe = active_swipe_index(message);
    set_swipe_message_vars(message, active_swipe, vars);
}

pub fn chat_workspace_key(kind: &str, stable_chat_id: &str) -> String {
    let identity = json!({ "kind": kind, "stableChatId": stable_chat_id });
    let digest = Sha256::digest(identity.to_string().as_bytes());
    format!("chat_{}", hex_lower(&digest[..8]))
}

/// Compare an incoming ST snapshot against the branch it was actually projected from.
/// A stale snapshot on a swipe change is not an edit on the newly selected branch.
pub fn chat_variables_edited(
    incoming: Option<&Map<String, Value>>,
    projected: Option<&ChatStateVersion>,
    effective: Option<&ChatStateVersion>,
) -> bool {
    let Some(vars) = incoming else { return false };
    if let Some(base) = projected.or(effective) {
        return vars != &base.variables && effective.is_none_or(|state| vars != &state.variables);
    }
    !vars.is_empty()
}

pub fn project_chat_variables(state: &ChatStateVersion, meta: &mut Value) {
    meta["variables"] = Value::Object(state.variables.clone());
    meta["extensions"]["tauritavern"]["projectedStateId"] = json!(state.state_id);
}

/// Projects effective `ChatStateVersion` into ST `.jsonl` header `chat_metadata` on export.
pub fn project_state_to_chat_metadata(state: &ChatStateVersion, chat_metadata: &mut Value) {
    if !chat_metadata.is_object() {
        *chat_metadata = Value::Object(Map::new());
    }
    project_chat_variables(state, chat_metadata);
    let meta = chat_metadata.as_object_mut().expect("object");
    if !state.scene_working_set.timed_world_info.sticky.is_empty()
        || !state.scene_working_set.timed_world_info.cooldown.is_empty()
    {
        meta.insert(
            "timed_world_info".to_string(),
            json!({
                "sticky": state.scene_working_set.timed_world_info.sticky,
                "cooldown": state.scene_working_set.timed_world_info.cooldown,
            }),
        );
    }
}

/// Seeds initial `(variables, SceneWorkingSet)` from an imported ST `.jsonl` `chat_metadata`.
pub fn seed_state_from_chat_metadata(
    chat_metadata: &Value,
) -> (Map<String, Value>, SceneWorkingSet) {
    let variables = chat_metadata
        .get("variables")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut timed = TimedWorldInfoState::default();
    if let Some(twi) = chat_metadata
        .get("timed_world_info")
        .and_then(Value::as_object)
    {
        if let Some(sticky) = twi.get("sticky").and_then(Value::as_object) {
            for (k, v) in sticky {
                if let Some(n) = v.as_i64() {
                    timed.sticky.insert(k.clone(), n as i32);
                }
            }
        }
        if let Some(cooldown) = twi.get("cooldown").and_then(Value::as_object) {
            for (k, v) in cooldown {
                if let Some(n) = v.as_i64() {
                    timed.cooldown.insert(k.clone(), n as i32);
                }
            }
        }
    }

    let scene = SceneWorkingSet {
        timed_world_info: timed,
        ..Default::default()
    };
    (variables, scene)
}

#[cfg(test)]
mod variable_projection_tests {
    use super::*;

    #[test]
    fn message_variables_are_swipe_indexed_and_chat_projection_is_watermarked() {
        let mut message = json!({"swipe_id": 1, "variables": [ {"mood":"calm"} ]});
        let mut vars = Map::new();
        vars.insert("mood".into(), json!("alert"));
        set_swipe_message_vars(&mut message, 1, vars.clone());
        assert_eq!(extract_swipe_message_vars(&message, Some(1)), vars);
        assert_eq!(message["variables"][1]["mood"], "alert");

        let state = ChatStateVersion {
            variables: vars.clone(),
            state_id: "state-1".into(),
            ..ChatStateVersion::empty_root("chat", 1)
        };
        let mut metadata = json!({});
        project_chat_variables(&state, &mut metadata);
        assert_eq!(metadata["variables"]["mood"], "alert");
        assert_eq!(
            metadata["extensions"]["tauritavern"]["projectedStateId"],
            "state-1"
        );
        assert!(!chat_variables_edited(
            metadata["variables"].as_object(),
            Some(&state),
            Some(&state)
        ));
    }
}
