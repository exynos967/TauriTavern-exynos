use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tauri::State;
use uuid::Uuid;

use super::chat_lifecycle::{commit_jsonl_chat, serialize_jsonl_chat};
use super::chat_window::extract_stable_chat_id;
use super::generation::*;
use crate::app::AppState;
use crate::presentation::commands::chat_completion_compile::chat_locator_lock_key;
use crate::presentation::commands::helpers::{log_command, map_command_error};
use crate::presentation::errors::CommandError as E;
use tt_application::{
    dto::chat_history_dto::{ChatHistoryLocator as Loc, CurrentCommitReason as Reason},
    errors::ApplicationError,
    services::{chat_service::ChatService, prompt_template_service::lock_host_variable_scopes},
};
use tt_contracts::prompt_template::CommittedScopeUpdateDto;
use tt_domain::models::chat_state::*;

const CONCURRENT_CONFLICT: &str =
    "Chat changed concurrently during generation; reload chat before retrying";
const POST_STATE_CONFLICT: &str = "Chat changed concurrently after state commit; reload chat";
const PARTIAL_ERR: &str = "generation_commit.partial_state_committed:";

pub(crate) fn wrap_post_state_error(err: E) -> E {
    match err {
        E::Conflict(msg) => E::Conflict(msg),
        E::InternalServerError(m) if m.starts_with(PARTIAL_ERR) => E::InternalServerError(m),
        other => E::InternalServerError(format!("{PARTIAL_ERR} {other}")),
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitNativeGenerationMessageDto {
    pub character_id: String,
    pub file_name: String,
    pub mode: String,
    #[serde(default)]
    pub target_message_id: Option<usize>,
    #[serde(default)]
    pub stream_id: Option<String>,
    pub name: String,
    pub content: String,
    #[serde(default)]
    pub reasoning: Option<String>,
    #[serde(default)]
    pub state_id: Option<String>,
    #[serde(default)]
    pub send_date: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitNativeGenerationMessageResultDto {
    pub message_id: usize,
    pub swipe_id: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_id: Option<String>,
    pub next_variables: Map<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_global_variables: Option<Map<String, Value>>,
    pub committed_scopes: Vec<CommittedScopeUpdateDto>,
}

type CommitDto = CommitNativeGenerationMessageDto;
type CommitResult = CommitNativeGenerationMessageResultDto;

enum StreamLookup {
    None,
    Cached(CommitResult),
    Pending(PendingCommitMeta),
}

fn non_empty(v: Option<&str>) -> Option<&str> {
    v.map(str::trim).filter(|s| !s.is_empty())
}

fn merge_extra_fields(obj: &mut Map<String, Value>, reasoning: Option<&str>) {
    let extra = obj.entry("extra").or_insert_with(|| json!({}));
    if !extra.is_object() {
        *extra = json!({});
    }
    if let Some(r) = non_empty(reasoning)
        && let Some(m) = extra.as_object_mut()
    {
        m.insert("reasoning".into(), r.into());
    }
}

fn ensure_swipe_info_slot(obj: &mut Map<String, Value>, idx: usize) -> &mut Map<String, Value> {
    let slot = obj.entry("swipe_info").or_insert_with(|| json!([]));
    if !slot.is_array() {
        *slot = json!([]);
    }
    let arr = slot.as_array_mut().expect("arr");
    if arr.len() <= idx {
        arr.resize_with(idx + 1, || json!({}));
    }
    if !arr[idx].is_object() {
        arr[idx] = json!({});
    }
    arr[idx].as_object_mut().expect("obj")
}

fn bind_swipe(rec: &mut Value, swipe: usize, sid: &str) -> Result<(), E> {
    try_set_swipe_state_id(rec, swipe, sid, true)
        .map_err(|e| E::InternalServerError(format!("Failed to bind swipe stateId: {e}")))
}

fn bind_state(rec: &mut Value, swipe: usize, sid: Option<&str>) -> Result<(), E> {
    if let Some(s) = non_empty(sid) {
        set_message_state_id(rec, s);
        bind_swipe(rec, swipe, s)?;
    }
    Ok(())
}

fn request_fingerprint(dto: &CommitDto, cid: &str, file: &str) -> CommitRequestFingerprint {
    CommitRequestFingerprint {
        character_id: cid.into(),
        file_name: file.into(),
        mode: dto.mode.clone(),
        target_message_id: dto.target_message_id,
        name: dto.name.clone(),
        content: dto.content.clone(),
        reasoning: non_empty(dto.reasoning.as_deref()).map(String::from),
    }
}

fn lookup_stream(sid: Option<&str>, fp: &CommitRequestFingerprint) -> Result<StreamLookup, E> {
    let Some(id) = sid else {
        return Ok(StreamLookup::None);
    };
    if let Some(cached) = lookup_completed_commit(id, fp)? {
        return Ok(StreamLookup::Cached(cached));
    }
    let meta = inspect_pending_commit(id)?;
    let bad_chat = (!meta.character_id.is_empty() && meta.character_id != fp.character_id)
        || (!meta.file_name.is_empty() && meta.file_name != fp.file_name);
    if bad_chat {
        let msg = "Pending generation stream does not match target chat";
        return Err(E::Conflict(msg.into()));
    }
    if meta.expected_mode != fp.mode {
        let (exp, got) = (&meta.expected_mode, &fp.mode);
        return Err(E::Conflict(format!(
            "Pending generation stream expects mode '{exp}', got '{got}'"
        )));
    }
    Ok(StreamLookup::Pending(meta))
}

fn verify_pending_snapshot(m: &PendingCommitMeta, rev: i64, id: &str, len: usize) -> Result<(), E> {
    if id != m.stable_chat_id {
        return Err(E::Conflict(CONCURRENT_CONFLICT.into()));
    }
    if m.has_committed_state {
        if m.post_state_chat_revision != Some(rev) || m.post_state_message_count != Some(len) {
            return Err(E::Conflict(POST_STATE_CONFLICT.into()));
        }
    } else if m.compiled_chat_revision.is_some_and(|r| rev != r)
        || m.compiled_message_count.is_some_and(|n| len != n)
    {
        return Err(E::Conflict(CONCURRENT_CONFLICT.into()));
    }
    Ok(())
}

async fn read_rev(chat: &ChatService, cid: &str, file: &str) -> Result<i64, E> {
    match chat.get_chat_payload_tail_lines(cid, file, 1).await {
        Ok(t) => Ok(t.cursor.modified_millis),
        Err(ApplicationError::NotFound(_)) => Ok(0),
        Err(e) => Err(map_command_error("Failed to read chat revision")(e)),
    }
}

async fn load_chat(chat: &ChatService, cid: &str, file: &str) -> Result<(Value, Vec<Value>), E> {
    let err = map_command_error("Failed to load chat for generation commit");
    let payload = chat.get_chat_payload(cid, file).await.map_err(err)?;
    Ok(match payload.split_first() {
        Some((h, rest)) => (h.clone(), rest.to_vec()),
        None => (
            json!({ "user_name": "User", "character_name": cid, "chat_metadata": { "integrity": Uuid::new_v4().to_string() } }),
            Vec::new(),
        ),
    })
}

fn validate_generation_mutation_target(
    messages: &[Value],
    mode: &str,
    target_id: Option<usize>,
) -> Result<(), E> {
    if mode == "chat" {
        return Ok(());
    }
    if mode != "continue" && mode != "regenerate" {
        let msg = format!("Unsupported generation commit mode: '{mode}'");
        return Err(E::BadRequest(msg));
    }
    let idx = target_id
        .ok_or_else(|| E::BadRequest(format!("mode '{mode}' requires targetMessageId")))?;
    let n = messages.len();
    let rec = messages
        .get(idx)
        .ok_or_else(|| E::NotFound(format!("Target message {idx} out of bounds (len={n})")))?;
    if rec["is_user"].as_bool().unwrap_or(false) || rec["is_system"].as_bool().unwrap_or(false) {
        let msg = format!("Cannot {mode} non-assistant floor #{idx}");
        return Err(E::BadRequest(msg));
    }
    if !rec.is_object() {
        let msg = format!("Floor #{idx} is not a JSON object");
        return Err(E::InternalServerError(msg));
    }
    Ok(())
}

pub(crate) struct GenerationMessageMutation<'a> {
    pub(crate) mode: &'a str,
    pub(crate) target_message_id: Option<usize>,
    pub(crate) name: &'a str,
    pub(crate) content: &'a str,
    pub(crate) reasoning: Option<&'a str>,
    pub(crate) state_id: Option<&'a str>,
    pub(crate) send_date: &'a str,
}

pub(crate) fn apply_generation_message_mutation(
    messages: &mut Vec<Value>,
    input: &GenerationMessageMutation<'_>,
) -> Result<(usize, usize), E> {
    validate_generation_mutation_target(messages, input.mode, input.target_message_id)?;
    if input.mode == "chat" {
        let mut rec = json!({
            "name": input.name, "is_user": false, "is_system": false, "role": "assistant",
            "mes": input.content, "swipes": [input.content], "swipe_id": 0, "send_date": input.send_date,
            "extra": {}, "swipe_info": [{ "send_date": input.send_date, "extra": {} }],
        });
        let obj = rec.as_object_mut().expect("obj");
        merge_extra_fields(obj, input.reasoning);
        merge_extra_fields(ensure_swipe_info_slot(obj, 0), input.reasoning);
        bind_state(&mut rec, 0, input.state_id)?;
        messages.push(rec);
        return Ok((messages.len() - 1, 0));
    }

    let idx = input.target_message_id.expect("validated");
    let rec = messages.get_mut(idx).expect("validated");
    let existing = rec["mes"].as_str().unwrap_or_default().to_string();
    let mut swipes = Vec::new();
    if let Some(arr) = rec["swipes"].as_array() {
        swipes.extend(arr.iter().filter_map(Value::as_str).map(String::from));
    }
    if swipes.is_empty() {
        swipes.push(existing.clone());
    }
    let cur = (rec["swipe_id"].as_u64().unwrap_or(0) as usize).min(swipes.len().saturating_sub(1));

    // Backfill current swipe_info slot BEFORE writing the new swipe so old swipe keeps metadata.
    let old_r = rec["extra"]["reasoning"].as_str().map(String::from);
    let old_s = extract_message_state_id_for_swipe(rec, Some(cur));
    let slot = ensure_swipe_info_slot(rec.as_object_mut().expect("obj"), cur);
    if slot.get("extra").and_then(|e| e.get("reasoning")).is_none()
        && let Some(ref r) = old_r
    {
        merge_extra_fields(slot, Some(r));
    }
    if let Some(ref old_sid) = old_s {
        bind_swipe(rec, cur, old_sid)?;
    }

    let (next, final_mes) = if input.mode == "continue" {
        let combined = format!("{existing}{}", input.content);
        swipes[cur] = combined.clone();
        (cur, combined)
    } else {
        swipes.push(input.content.to_string());
        (swipes.len() - 1, input.content.to_string())
    };

    let obj = rec.as_object_mut().expect("obj");
    obj.insert("mes".into(), final_mes.into());
    obj.insert("swipes".into(), json!(swipes));
    obj.insert("swipe_id".into(), json!(next));
    if input.mode == "regenerate" && non_empty(input.reasoning).is_none() {
        if let Some(extra) = obj.get_mut("extra").and_then(Value::as_object_mut) {
            extra.remove("reasoning");
        }
    } else {
        merge_extra_fields(obj, input.reasoning);
    }
    let slot = ensure_swipe_info_slot(obj, next);
    slot.insert("send_date".into(), input.send_date.into());
    merge_extra_fields(slot, input.reasoning);
    bind_state(rec, next, input.state_id)?;
    Ok((idx, next))
}

#[tauri::command]
pub async fn commit_native_generation_message(
    dto: CommitDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<CommitResult, E> {
    commit_native_generation_message_inner(&app_state, dto).await
}

pub(crate) async fn commit_native_generation_message_inner(
    app_state: &AppState,
    dto: CommitDto,
) -> Result<CommitResult, E> {
    let (cid, file) = (dto.character_id.trim(), dto.file_name.trim());
    if cid.is_empty() || file.is_empty() {
        return Err(E::BadRequest(
            "characterId and fileName are required".into(),
        ));
    }
    if dto.content.trim().is_empty() {
        return Err(E::BadRequest("Generated content cannot be empty".into()));
    }
    let sid = non_empty(dto.stream_id.as_deref());
    let fp = request_fingerprint(&dto, cid, file);
    let m = &dto.mode;
    log_command(format!(
        "commit_native_generation_message {cid}/{file} ({m})"
    ));

    // STEP 1 & 2: Validate pending stream / idempotency, then acquire locks BEFORE reading chat.
    let mut lock_keys = match lookup_stream(sid, &fp)? {
        StreamLookup::Cached(cached) => return Ok(cached),
        StreamLookup::Pending(meta) => meta.lock_keys,
        StreamLookup::None => Vec::new(),
    };
    let loc_lock = chat_locator_lock_key(cid, file);
    if !lock_keys.contains(&loc_lock) {
        lock_keys.push(loc_lock);
    }
    let _guards = lock_host_variable_scopes(&lock_keys).await;
    let pending_meta = match lookup_stream(sid, &fp)? {
        StreamLookup::Cached(cached) => return Ok(cached),
        StreamLookup::Pending(meta) => Some(meta),
        StreamLookup::None => None,
    };

    // STEP 3: Pre-state read INSIDE lock to verify revision, identity, count, and target floor.
    let chat = &app_state.services.library.chat_service;
    let wrap_if = |flag: bool| move |e: E| if flag { wrap_post_state_error(e) } else { e };
    let pre = wrap_if(pending_meta.as_ref().is_some_and(|m| m.has_committed_state));
    let (mut header, mut messages) = load_chat(chat, cid, file).await.map_err(pre)?;
    if let Some(ref meta) = pending_meta {
        let rev = read_rev(chat, cid, file).await.map_err(pre)?;
        let actual_id = extract_stable_chat_id(&header, &format!("{cid}/{file}"));
        verify_pending_snapshot(meta, rev, &actual_id, messages.len())?;
    }
    validate_generation_mutation_target(&messages, &dto.mode, dto.target_message_id)
        .map_err(pre)?;

    // STEP 4: Commit deferred compiled state once (or reuse on retry), re-read chat inside lock
    // to preserve SQLite messageVars/stateId projections, then mutate & persist JSONL.
    let post = wrap_if(sid.is_some());
    let outcome = match sid {
        Some(id) => {
            let committed = commit_or_reuse_pending_state(app_state, id).await?;
            let post_rev = read_rev(chat, cid, file).await.map_err(post)?;
            (header, messages) = load_chat(chat, cid, file).await.map_err(post)?;
            record_post_state_chat_snapshot(id, post_rev, messages.len());
            committed
        }
        None => CommittedPendingOutcome::default(),
    };
    let state_id = outcome
        .effective_state_id
        .or_else(|| non_empty(dto.state_id.as_deref()).map(String::from));
    let send_date = non_empty(dto.send_date.as_deref())
        .map(String::from)
        .unwrap_or_else(|| chrono::Utc::now().format("%Y-%m-%d %H:%M").to_string());
    let mutation = GenerationMessageMutation {
        mode: &dto.mode,
        target_message_id: dto.target_message_id,
        name: &dto.name,
        content: &dto.content,
        reasoning: dto.reasoning.as_deref(),
        state_id: state_id.as_deref(),
        send_date: &send_date,
    };
    let (message_id, swipe_id) =
        apply_generation_message_mutation(&mut messages, &mutation).map_err(post)?;

    let bytes = serialize_jsonl_chat(&header, &messages).map_err(post)?;
    let loc = Loc::Character {
        character_id: cid.into(),
        file_name: file.into(),
    };
    let r = Reason::GenerationCheckpoint;
    commit_jsonl_chat(app_state, loc, &bytes, false, r)
        .await
        .map_err(post)?;

    let result = CommitResult {
        message_id,
        swipe_id,
        state_id,
        next_variables: outcome.next_variables,
        next_global_variables: outcome.next_global_variables,
        committed_scopes: outcome.committed_scopes,
    };
    if let Some(id) = sid {
        record_completed_commit(id, fp, result.clone());
        let th = &app_state.services.runtime.tavern_helper_service;
        th.unregister_external_stream(id);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation::commands::native_shell::chat_window::extract_swipe_reasoning as rsn;

    fn st(m: &Value, s: usize) -> Option<String> {
        extract_message_state_id_for_swipe(m, Some(s))
    }

    fn apply(
        msgs: &mut Vec<Value>,
        a: (&str, &str, Option<&str>, Option<&str>),
    ) -> Result<(usize, usize), E> {
        let m = GenerationMessageMutation {
            mode: a.0,
            target_message_id: Some(0),
            name: "Lin",
            content: a.1,
            reasoning: a.2,
            state_id: a.3,
            send_date: "2026-12-20 22:01",
        };
        apply_generation_message_mutation(msgs, &m)
    }

    #[test]
    fn continue_and_regenerate_preserve_existing_extra_and_per_swipe_state_info() {
        let mut msgs = vec![json!({
            "name": "Lin", "is_user": false, "is_system": false, "role": "assistant",
            "mes": "Opening.", "swipes": ["Opening."], "swipe_id": 0, "send_date": "2026-12-20 22:00",
            "extra": {
                "reasoning": "Original", "customExt": { "keep": 42 },
                "tauritavern": { "stateId": "st_0", "messageVars": { "localTag": "v0" } }
            }
        })];
        let p = apply(&mut msgs, ("continue", " More.", None, Some("st_0_cont"))).unwrap();
        let m = &msgs[0];
        assert!(
            p == (0, 0) && m["mes"] == "Opening. More." && m["extra"]["customExt"]["keep"] == 42
        );
        assert_eq!(m["extra"]["tauritavern"]["messageVars"]["localTag"], "v0");
        assert!(
            rsn(m, 0, 0).as_deref() == Some("Original") && st(m, 0).as_deref() == Some("st_0_cont")
        );

        let args = ("regenerate", "Alt.", Some("Alt r"), Some("st_1"));
        let p = apply(&mut msgs, args).unwrap();
        let m = &msgs[0];
        assert!(p == (0, 1) && m["swipes"].as_array().map(Vec::len) == Some(2));
        assert!(st(m, 0).as_deref() == Some("st_0_cont") && st(m, 1).as_deref() == Some("st_1"));
        assert!(
            rsn(m, 0, 1).as_deref() == Some("Original") && rsn(m, 1, 1).as_deref() == Some("Alt r")
        );
    }

    #[test]
    fn regenerate_without_reasoning_clears_stale_top_level_reasoning() {
        let mut msgs = vec![json!({
            "name": "Lin", "is_user": false, "is_system": false, "role": "assistant",
            "mes": "First.", "swipes": ["First."], "swipe_id": 0,
            "extra": { "reasoning": "Swipe 0", "keep": true }
        })];
        let p = apply(&mut msgs, ("regenerate", "Second.", None, None)).unwrap();
        let m = &msgs[0];
        assert!(p == (0, 1) && m["extra"].get("reasoning").is_none() && m["extra"]["keep"] == true);
        assert!(rsn(m, 0, 1).as_deref() == Some("Swipe 0") && rsn(m, 1, 1).is_none());
    }

    #[test]
    fn reject_continue_or_regenerate_on_user_floor() {
        let mut msgs =
            vec![json!({ "name": "User", "is_user": true, "is_system": false, "mes": "Hi" })];
        assert!(matches!(
            apply(&mut msgs, ("regenerate", "Reply", None, None)),
            Err(E::BadRequest(_))
        ));
    }
}
