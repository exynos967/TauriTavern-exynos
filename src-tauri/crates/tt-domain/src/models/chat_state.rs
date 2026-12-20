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

/// Extracts the effective `stateId` for a message at an explicit swipe slot (or active swipe when `None`).
/// For non-active swipe slots, strictly consults `swipe_info[swipe_id]` without leaking the active swipe's
/// top-level `extra` pointer into a sibling swipe.
pub fn extract_message_state_id_for_swipe(
    message: &Value,
    target_swipe: Option<usize>,
) -> Option<String> {
    let active_swipe = message.get("swipe_id").and_then(Value::as_u64).unwrap_or(0) as usize;
    let swipe = target_swipe.unwrap_or(active_swipe);
    if let Some(id) = extract_swipe_state_id(message, swipe) {
        return Some(id);
    }
    if swipe == active_swipe {
        return message.get("extra").and_then(extract_state_id_from_extra);
    }
    None
}

/// Extracts the effective `stateId` for a message, consulting the active `swipe_id`
/// slot in `swipe_info` (defaulting to swipe 0 when `swipe_id` is omitted) first and
/// falling back to top-level `message.extra`.
pub fn extract_message_state_id(message: &Value) -> Option<String> {
    extract_message_state_id_for_swipe(message, None)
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
/// the effective branch state pointer, honoring an optional explicit `target_swipe` on `up_to_index`.
pub fn resolve_effective_state_id_for_swipe(
    messages: &[Value],
    up_to_index: Option<usize>,
    target_swipe: Option<usize>,
) -> Option<String> {
    if messages.is_empty() {
        return None;
    }
    let end = up_to_index
        .map(|i| i.min(messages.len() - 1))
        .unwrap_or(messages.len() - 1);
    if let Some(id) = extract_message_state_id_for_swipe(&messages[end], target_swipe) {
        return Some(id);
    }
    for msg in messages[..end].iter().rev() {
        if let Some(id) = extract_message_state_id(msg) {
            return Some(id);
        }
    }
    None
}

/// Walks backwards from `up_to_index` (inclusive, or last message if `None`) to find
/// the effective branch state pointer for the active swipe path.
pub fn resolve_effective_state_id(
    messages: &[Value],
    up_to_index: Option<usize>,
) -> Option<String> {
    resolve_effective_state_id_for_swipe(messages, up_to_index, None)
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

/// Validates `swipe_id` against host bounds (`MAX_SWIPE_INDEX`) and message swipe count.
/// When `allow_append_next` is true (generation output side-effect commit), allows `swipe_id == valid_count`
/// for the newly generated swipe; otherwise strictly requires an existing swipe (`swipe_id < valid_count`).
pub fn validate_message_swipe_index(
    message: &Value,
    swipe_id: usize,
    allow_append_next: bool,
) -> Result<(), crate::errors::DomainError> {
    if !message.is_object() {
        return Err(crate::errors::DomainError::InvalidData(
            "Target chat message must be a JSON object".to_string(),
        ));
    }
    let valid_count = message_valid_swipe_count(message);
    let upper_exclusive = if allow_append_next {
        valid_count.saturating_add(1).min(MAX_SWIPE_INDEX)
    } else {
        valid_count
    };
    if swipe_id >= MAX_SWIPE_INDEX || swipe_id >= upper_exclusive {
        return Err(crate::errors::DomainError::InvalidData(format!(
            "Swipe index {swipe_id} is out of bounds for message (valid swipe count: {valid_count}, allow_append_next: {allow_append_next}, max: {MAX_SWIPE_INDEX})"
        )));
    }
    Ok(())
}

/// Writes the unified `swipe_info[swipe_id].extra.tauritavern.stateId` pointer with strict
/// host memory bounds and swipe index validation.
pub fn try_set_swipe_state_id(
    message: &mut Value,
    swipe_id: usize,
    state_id: &str,
    allow_append_next: bool,
) -> Result<(), crate::errors::DomainError> {
    validate_message_swipe_index(message, swipe_id, allow_append_next)?;
    let target_len = swipe_id.checked_add(1).ok_or_else(|| {
        crate::errors::DomainError::InvalidData("Swipe index overflow".to_string())
    })?;
    let obj = message.as_object_mut().expect("validated object");
    let swipes = obj
        .entry("swipe_info")
        .or_insert_with(|| Value::Array(Vec::new()));
    if !swipes.is_array() {
        *swipes = Value::Array(Vec::new());
    }
    let arr = swipes.as_array_mut().expect("array");
    if arr.len() < target_len {
        arr.resize_with(target_len, || Value::Object(Map::new()));
    }
    set_message_state_id(&mut arr[swipe_id], state_id);
    Ok(())
}

/// Best-effort bounded writer for `swipe_info[swipe_id].extra.tauritavern.stateId`.
/// Prefer `try_set_swipe_state_id` at untrusted or persistence boundaries.
pub fn set_swipe_state_id(message: &mut Value, swipe_id: usize, state_id: &str) {
    let _ = try_set_swipe_state_id(message, swipe_id, state_id, true);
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

/// Maximum swipe index accepted when writing swipe-scoped message variables.
pub const MAX_SWIPE_INDEX: usize = 1_024;

/// Returns the valid swipe slot count for a message (`swipes.len()` if non-empty,
/// otherwise at least `active_swipe + 1` capped at `MAX_SWIPE_INDEX`).
pub fn message_valid_swipe_count(message: &Value) -> usize {
    let active = active_swipe_index(message);
    let declared = message
        .get("swipes")
        .and_then(Value::as_array)
        .map(Vec::len)
        .filter(|len| *len > 0);
    let count = match declared {
        Some(len) => len.max(active.saturating_add(1)),
        None => active.saturating_add(1).max(1),
    };
    count.min(MAX_SWIPE_INDEX)
}

/// Validates and writes message-scoped variables for a swipe slot without unbounded resizing.
pub fn try_set_swipe_message_vars(
    message: &mut Value,
    swipe_id: usize,
    vars: Map<String, Value>,
    allow_append_next: bool,
) -> Result<(), crate::errors::DomainError> {
    validate_message_swipe_index(message, swipe_id, allow_append_next)?;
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
    let last = if migrate_active && active < MAX_SWIPE_INDEX {
        active.max(swipe_id)
    } else {
        swipe_id
    };
    let target_len = last.checked_add(1).ok_or_else(|| {
        crate::errors::DomainError::InvalidData("Swipe slot index overflow".to_string())
    })?;
    if slots.len() < target_len {
        slots.resize(target_len, Value::Null);
    }
    if migrate_active && active < slots.len() && slots[active].is_null() {
        slots[active] = legacy.unwrap_or_default();
    }
    slots[swipe_id] = Value::Object(vars);
    if let Some(tt) = message
        .pointer_mut(&format!("/swipe_info/{swipe_id}/extra/tauritavern"))
        .and_then(Value::as_object_mut)
    {
        tt.remove("messageVars");
    }
    Ok(())
}

pub fn set_swipe_message_vars(message: &mut Value, swipe_id: usize, vars: Map<String, Value>) {
    let _ = try_set_swipe_message_vars(message, swipe_id, vars, true);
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

pub fn is_system_message(message: &Value) -> bool {
    message
        .get("is_system")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Counts non-system messages up to `up_to_index` (inclusive) to match ST
/// `WorldInfoTimedEffects` `coreChat.length` consistently across commit and compile paths.
pub fn count_effective_timed_scan_messages(
    messages: &[Value],
    up_to_index: Option<usize>,
) -> usize {
    let limit = up_to_index
        .map(|i| i.saturating_add(1).min(messages.len()))
        .unwrap_or(messages.len());
    messages[..limit]
        .iter()
        .filter(|message| !is_system_message(message))
        .count()
}

/// Extracts the canonical (or legacy) projected branch state watermark from `chat_metadata`.
pub fn extract_projected_state_id_from_metadata(chat_metadata: &Value) -> Option<String> {
    let canonical = chat_metadata
        .pointer("/extensions/tauritavern/projectedStateId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(id) = canonical {
        return Some(id.to_owned());
    }
    chat_metadata
        .pointer("/tauritavern/projectedStateId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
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

fn normalize_timed_world_info_key(raw_key: &str) -> String {
    if let Some((book, uid)) = raw_key.rsplit_once('#')
        && !book.is_empty()
        && uid.parse::<i64>().is_ok()
    {
        return raw_key.to_string();
    }
    if let Some((book, uid)) = raw_key.rsplit_once('.')
        && !book.is_empty()
        && uid.parse::<i64>().is_ok()
    {
        return format!("{book}#{uid}");
    }
    raw_key.to_string()
}

fn parse_timed_world_info_turns(value: &Value, current_chat_len: Option<usize>) -> Option<i32> {
    if let Some(n) = value.as_i64() {
        return i32::try_from(n).ok().filter(|&v| v > 0);
    }
    let obj = value.as_object()?;
    let end = obj.get("end").and_then(Value::as_i64)?;
    let start = obj.get("start").and_then(Value::as_i64).unwrap_or(0);
    let protected = obj
        .get("protected")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(chat_len) = current_chat_len {
        let len = i64::try_from(chat_len).ok()?;
        // Align with ST `WorldInfoTimedEffects`: drop unprogressed/rewound unprotected entries
        // (`chat.length <= start && !protected`) and expired entries (`chat.length >= end`).
        if (!protected && len <= start) || len >= end {
            return None;
        }
        return i32::try_from(end.saturating_sub(len))
            .ok()
            .filter(|&v| v > 0);
    }
    i32::try_from(end.saturating_sub(start))
        .ok()
        .filter(|&v| v > 0)
}

fn populated_timed_object(value: Option<&Value>) -> Option<&Map<String, Value>> {
    let map = value.and_then(Value::as_object)?;
    let has_sticky = map
        .get("sticky")
        .and_then(Value::as_object)
        .is_some_and(|m| !m.is_empty());
    let has_cooldown = map
        .get("cooldown")
        .and_then(Value::as_object)
        .is_some_and(|m| !m.is_empty());
    (has_sticky || has_cooldown).then_some(map)
}

fn select_timed_world_info_object(chat_metadata: &Value) -> Option<&Map<String, Value>> {
    // Prefer ST camelCase `timedWorldInfo` only when its `sticky`/`cooldown` actually contain
    // entries (so an empty default `{ sticky: {}, cooldown: {} }` from `ChatMetadata` never
    // shadows canonical `timed_world_info`).
    populated_timed_object(chat_metadata.get("timedWorldInfo"))
        .or_else(|| populated_timed_object(chat_metadata.get("timed_world_info")))
        .or_else(|| {
            chat_metadata
                .get("timed_world_info")
                .and_then(Value::as_object)
        })
        .or_else(|| {
            chat_metadata
                .get("timedWorldInfo")
                .and_then(Value::as_object)
        })
}

/// Extracts `TimedWorldInfoState` from `chat_metadata` (`timed_world_info` or ST `timedWorldInfo`),
/// returning `None` when neither field is present as an object.
pub fn extract_timed_world_info_from_chat_metadata(
    chat_metadata: &Value,
    current_chat_len: Option<usize>,
) -> Option<TimedWorldInfoState> {
    let twi = select_timed_world_info_object(chat_metadata)?;
    let mut timed = TimedWorldInfoState::default();
    if let Some(sticky) = twi.get("sticky").and_then(Value::as_object) {
        for (k, v) in sticky {
            if let Some(turns) = parse_timed_world_info_turns(v, current_chat_len) {
                timed
                    .sticky
                    .insert(normalize_timed_world_info_key(k), turns);
            }
        }
    }
    if let Some(cooldown) = twi.get("cooldown").and_then(Value::as_object) {
        for (k, v) in cooldown {
            if let Some(turns) = parse_timed_world_info_turns(v, current_chat_len) {
                timed
                    .cooldown
                    .insert(normalize_timed_world_info_key(k), turns);
            }
        }
    }
    Some(timed)
}

/// Seeds initial `(variables, SceneWorkingSet)` from an imported ST `.jsonl` `chat_metadata`,
/// optionally interpreting ST `{ start, end, protected }` timed effects against `current_chat_len`.
pub fn seed_state_from_chat_metadata_with_chat_len(
    chat_metadata: &Value,
    current_chat_len: Option<usize>,
) -> (Map<String, Value>, SceneWorkingSet) {
    let variables = chat_metadata
        .get("variables")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let timed = extract_timed_world_info_from_chat_metadata(chat_metadata, current_chat_len)
        .unwrap_or_default();

    let scene = SceneWorkingSet {
        timed_world_info: timed,
        ..Default::default()
    };
    (variables, scene)
}

/// Seeds initial `(variables, SceneWorkingSet)` from an imported ST `.jsonl` `chat_metadata`.
pub fn seed_state_from_chat_metadata(
    chat_metadata: &Value,
) -> (Map<String, Value>, SceneWorkingSet) {
    seed_state_from_chat_metadata_with_chat_len(chat_metadata, None)
}

#[cfg(test)]
mod variable_projection_tests {
    use super::*;

    #[test]
    fn seeds_timed_world_info_from_both_snake_and_st_camel_formats() {
        let camel_meta = json!({
            "timed_world_info": null,
            "timedWorldInfo": {
                "sticky": {
                    "Book#Part.12": { "hash": 123, "start": 4, "end": 7, "protected": false }
                },
                "cooldown": {
                    "Lore.2": { "hash": 456, "start": 4, "end": 6, "protected": true }
                }
            }
        });
        // Without chat length (offline seed): falls back to positive `end - start`.
        let (_, offline_scene) = seed_state_from_chat_metadata(&camel_meta);
        assert_eq!(
            offline_scene.timed_world_info.sticky.get("Book#Part#12"),
            Some(&3)
        );
        assert_eq!(
            offline_scene.timed_world_info.cooldown.get("Lore#2"),
            Some(&2)
        );

        // With ST scan length semantics (`start = 4, end = 7, protected = false` vs `protected = true`):
        let (_, len3) = seed_state_from_chat_metadata_with_chat_len(&camel_meta, Some(3));
        assert!(!len3.timed_world_info.sticky.contains_key("Book#Part#12"));
        assert_eq!(len3.timed_world_info.cooldown.get("Lore#2"), Some(&3));

        let (_, len4) = seed_state_from_chat_metadata_with_chat_len(&camel_meta, Some(4));
        assert!(!len4.timed_world_info.sticky.contains_key("Book#Part#12"));
        assert_eq!(len4.timed_world_info.cooldown.get("Lore#2"), Some(&2));

        let (_, len5) = seed_state_from_chat_metadata_with_chat_len(&camel_meta, Some(5));
        assert_eq!(len5.timed_world_info.sticky.get("Book#Part#12"), Some(&2));
        assert_eq!(len5.timed_world_info.cooldown.get("Lore#2"), Some(&1));

        let (_, len6) = seed_state_from_chat_metadata_with_chat_len(&camel_meta, Some(6));
        assert_eq!(len6.timed_world_info.sticky.get("Book#Part#12"), Some(&1));
        assert!(!len6.timed_world_info.cooldown.contains_key("Lore#2"));

        let (_, len7) = seed_state_from_chat_metadata_with_chat_len(&camel_meta, Some(7));
        assert!(len7.timed_world_info.sticky.is_empty());
        assert!(len7.timed_world_info.cooldown.is_empty());

        let (_, len10) = seed_state_from_chat_metadata_with_chat_len(&camel_meta, Some(10));
        assert!(len10.timed_world_info.sticky.is_empty());
        assert!(len10.timed_world_info.cooldown.is_empty());

        let snake_meta = json!({
            "timed_world_info": {
                "sticky": { "Lore#1": 2 },
                "cooldown": { "Lore#2": 5 }
            }
        });
        let (_, snake_scene) = seed_state_from_chat_metadata_with_chat_len(&snake_meta, Some(5));
        assert_eq!(snake_scene.timed_world_info.sticky.get("Lore#1"), Some(&2));
        assert_eq!(
            snake_scene.timed_world_info.cooldown.get("Lore#2"),
            Some(&5)
        );
    }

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
        assert_eq!(
            extract_projected_state_id_from_metadata(&metadata).as_deref(),
            Some("state-1")
        );
        assert!(!chat_variables_edited(
            metadata["variables"].as_object(),
            Some(&state),
            Some(&state)
        ));

        let mixed_messages = vec![
            json!({ "mes": "m0", "is_system": false }),
            json!({ "mes": "sys", "is_system": true }),
            json!({ "mes": "m1" }),
        ];
        assert_eq!(
            count_effective_timed_scan_messages(&mixed_messages, None),
            2
        );
        assert_eq!(
            count_effective_timed_scan_messages(&mixed_messages, Some(1)),
            1
        );
    }
}
