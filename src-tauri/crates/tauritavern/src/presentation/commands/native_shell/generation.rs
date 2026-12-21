use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Map, Value};
use tauri::{State, WebviewWindow};
use tokio::sync::watch;

use crate::app::AppState;
use crate::presentation::commands::chat_completion_compile::*;
use crate::presentation::commands::helpers::{
    log_command, map_command_error, normalize_request_id,
};
use crate::presentation::commands::native_shell::generation_commit::CommitNativeGenerationMessageResultDto as CommitResultDto;
use crate::presentation::commands::user_endpoint_access::ensure_user_endpoint_access;
use crate::presentation::errors::CommandError as E;
use tt_application::{
    errors::ApplicationError,
    services::{
        context_compiler_service::CompiledContext, tavern_helper_service::TavernHelperService,
    },
};
use tt_contracts::{observability::PromptProvenanceDto, prompt_template::CommittedScopeUpdateDto};
use tt_domain::models::agent::AgentChatRef;

const CACHE_TTL: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone, Default)]
pub(crate) struct CommittedPendingOutcome {
    pub(crate) effective_state_id: Option<String>,
    pub(crate) next_variables: Map<String, Value>,
    pub(crate) next_global_variables: Option<Map<String, Value>>,
    pub(crate) committed_scopes: Vec<CommittedScopeUpdateDto>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CommitRequestFingerprint {
    pub character_id: String,
    pub file_name: String,
    pub mode: String,
    pub target_message_id: Option<usize>,
    pub name: String,
    pub content: String,
    pub reasoning: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PendingCommitMeta {
    pub(crate) stable_chat_id: String,
    pub(crate) character_id: String,
    pub(crate) file_name: String,
    pub(crate) expected_mode: String,
    pub(crate) lock_keys: Vec<String>,
    pub(crate) compiled_chat_revision: Option<i64>,
    pub(crate) compiled_message_count: Option<usize>,
    pub(crate) post_state_chat_revision: Option<i64>,
    pub(crate) post_state_message_count: Option<usize>,
    pub(crate) has_committed_state: bool,
}

pub(crate) struct PendingCompiledCommit {
    pub(crate) meta: PendingCommitMeta,
    pub(crate) preview: bool,
    pub(crate) compiled: Arc<CompiledContext>,
    pub(crate) committed_state: Option<CommittedPendingOutcome>,
    service_cancel_rx: watch::Receiver<bool>,
    created_at: Instant,
}

type MapLock<V> = LazyLock<Mutex<HashMap<String, V>>>;
type CompletedEntry = (Instant, CommitRequestFingerprint, CommitResultDto);
static PENDING_COMPILED_COMMITS: MapLock<PendingCompiledCommit> = LazyLock::new(Default::default);
static CANCELLED_STREAM_IDS: MapLock<Instant> = LazyLock::new(Default::default);
static IN_FLIGHT_COMPILES: MapLock<watch::Sender<bool>> = LazyLock::new(Default::default);
static COMPLETED_STREAM_COMMITS: MapLock<CompletedEntry> = LazyLock::new(Default::default);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledChatStreamStartDto {
    pub stream_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_state_id: Option<String>,
    pub next_variables: Map<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_global_variables: Option<Map<String, Value>>,
    pub committed_scopes: Vec<CommittedScopeUpdateDto>,
    pub provenance: PromptProvenanceDto,
}

struct InFlightCompileGuard<'a>(&'a TavernHelperService, String, bool);
impl Drop for InFlightCompileGuard<'_> {
    fn drop(&mut self) {
        lock(&IN_FLIGHT_COMPILES).remove(&self.1);
        if self.2 {
            self.0.unregister_external_stream(&self.1);
        }
    }
}

async fn wait_watch_true(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() && !*rx.borrow() {
            std::future::pending::<()>().await;
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn put<V>(m: &Mutex<HashMap<String, V>>, k: String, v: V, cap: usize, ts: fn(&V) -> Instant) {
    let (mut map, now) = (lock(m), Instant::now());
    map.retain(|_, i| now.duration_since(ts(i)) < CACHE_TTL);
    if map.len() >= cap
        && !map.contains_key(&k)
        && let Some(old) = map
            .iter()
            .min_by_key(|(_, i)| ts(i))
            .map(|(id, _)| id.clone())
    {
        map.remove(&old);
    }
    map.insert(k, v);
}

fn get<V: Clone>(m: &Mutex<HashMap<String, V>>, k: &str, ts: fn(&V) -> Instant) -> Option<V> {
    let (mut map, now) = (lock(m), Instant::now());
    if let Some(v) = map.get(k).filter(|v| now.duration_since(ts(v)) < CACHE_TTL) {
        return Some(v.clone());
    }
    map.remove(k);
    None
}

fn is_cancelled(sid: &str) -> bool {
    get(&CANCELLED_STREAM_IDS, sid, |t| *t).is_some()
}

fn with_pending<T>(sid: &str, f: impl FnOnce(&PendingCompiledCommit) -> T) -> Result<T, E> {
    if is_cancelled(sid) {
        return Err(E::Conflict("Generation stream was cancelled".into()));
    }
    let (mut map, now) = (lock(&PENDING_COMPILED_COMMITS), Instant::now());
    map.retain(|_, i| now.duration_since(i.created_at) < CACHE_TTL);
    let msg = "Pending compiled generation state is missing or expired";
    let pending = map.get(sid).ok_or_else(|| E::Conflict(msg.into()))?;
    if *pending.service_cancel_rx.borrow() {
        map.remove(sid);
        drop(map);
        put(&CANCELLED_STREAM_IDS, sid.into(), now, 256, |t| *t);
        return Err(E::Conflict("Generation stream was cancelled".into()));
    }
    Ok(f(pending))
}

pub fn cancel_pending_or_inflight_compiled_stream(stream_id: &str) -> bool {
    let k = stream_id.trim();
    if k.is_empty() {
        return false;
    }
    put(&CANCELLED_STREAM_IDS, k.into(), Instant::now(), 256, |t| *t);
    let pending = lock(&PENDING_COMPILED_COMMITS).remove(k).is_some();
    let inflight = lock(&IN_FLIGHT_COMPILES).remove(k).is_some_and(|tx| {
        let _ = tx.send(true);
        true
    });
    pending || inflight
}

pub fn cancel_all_pending_and_inflight_compiled_streams() -> Vec<String> {
    let inflight: Vec<_> = lock(&IN_FLIGHT_COMPILES).drain().collect();
    let (now, mut ids, mut seen) = (Instant::now(), Vec::new(), HashSet::new());
    let mut mark = |id: String| {
        put(&CANCELLED_STREAM_IDS, id.clone(), now, 256, |t| *t);
        if seen.insert(id.clone()) {
            ids.push(id);
        }
    };
    for (id, tx) in inflight {
        mark(id);
        let _ = tx.send(true);
    }
    let drained: Vec<_> = lock(&PENDING_COMPILED_COMMITS).drain().collect();
    for (id, _) in drained {
        mark(id);
    }
    ids
}

#[allow(dead_code)]
pub fn discard_pending_compiled_stream(stream_id: &str) {
    let _ = cancel_pending_or_inflight_compiled_stream(stream_id);
}

pub(crate) fn lookup_completed_commit(
    sid: &str,
    fp: &CommitRequestFingerprint,
) -> Result<Option<CommitResultDto>, E> {
    let Some((_, stored, res)) = get(&COMPLETED_STREAM_COMMITS, sid, |e| e.0) else {
        return Ok(None);
    };
    if stored == *fp {
        return Ok(Some(res));
    }
    let m = "Generation stream was already committed with different parameters";
    Err(E::Conflict(m.into()))
}

pub(crate) fn record_completed_commit(
    sid: &str,
    fp: CommitRequestFingerprint,
    res: CommitResultDto,
) {
    let entry = (Instant::now(), fp, res);
    put(&COMPLETED_STREAM_COMMITS, sid.into(), entry, 128, |e| e.0);
    lock(&PENDING_COMPILED_COMMITS).remove(sid);
}

pub(crate) fn record_post_state_chat_snapshot(sid: &str, rev: i64, msg_count: usize) {
    if let Some(item) = lock(&PENDING_COMPILED_COMMITS).get_mut(sid) {
        item.meta.post_state_chat_revision = Some(rev);
        item.meta.post_state_message_count = Some(msg_count);
    }
}

#[cfg(test)]
pub(crate) static TEST_GLOBAL_CANCEL_GUARD: LazyLock<tokio::sync::RwLock<()>> =
    LazyLock::new(|| tokio::sync::RwLock::new(()));

#[cfg(test)]
pub(crate) fn stash_compiled_for_test(
    sid: &str,
    meta: PendingCommitMeta,
    c: CompiledContext,
    cancel_rx: Option<watch::Receiver<bool>>,
) {
    let e = PendingCompiledCommit {
        meta,
        preview: false,
        compiled: Arc::new(c),
        committed_state: None,
        service_cancel_rx: cancel_rx.unwrap_or_else(|| watch::channel(false).1),
        created_at: Instant::now(),
    };
    let m = &PENDING_COMPILED_COMMITS;
    put(m, sid.into(), e, 64, |i| i.created_at);
}

pub(crate) fn inspect_pending_commit(stream_id: &str) -> Result<PendingCommitMeta, E> {
    with_pending(stream_id, |i| {
        let mut meta = i.meta.clone();
        meta.has_committed_state = i.committed_state.is_some();
        meta
    })
}

pub(crate) async fn commit_or_reuse_pending_state(
    app_state: &AppState,
    stream_id: &str,
) -> Result<CommittedPendingOutcome, E> {
    let (stable_id, preview, c) = match with_pending(stream_id, |i| {
        i.committed_state
            .clone()
            .ok_or_else(|| (i.meta.stable_chat_id.clone(), i.preview, i.compiled.clone()))
    })? {
        Ok(cached) => return Ok(cached),
        Err(parts) => parts,
    };
    let (committed, committed_scopes) =
        commit_compiled_context_state_and_scopes(app_state, &stable_id, preview, &c).await?;
    let eff = committed.state.as_ref().unwrap_or(&c.effective_state);
    let ng = committed
        .global_variables
        .or_else(|| c.next_global_variables.clone());
    let outcome = CommittedPendingOutcome {
        effective_state_id: (!eff.state_id.is_empty()).then_some(eff.state_id.clone()),
        next_variables: c.next_variables.clone(),
        next_global_variables: ng,
        committed_scopes,
    };
    if let Some(item) = lock(&PENDING_COMPILED_COMMITS).get_mut(stream_id) {
        item.committed_state = Some(outcome.clone());
    }
    Ok(outcome)
}

#[tauri::command]
pub async fn start_compiled_chat_completion_stream(
    stream_id: String,
    mut dto: CompileChatContextDto,
    locale: String,
    window: WebviewWindow,
    app_state: State<'_, Arc<AppState>>,
) -> Result<CompiledChatStreamStartDto, E> {
    let sid = normalize_request_id(&stream_id)?;
    let (preview, svc) = (dto.read_only_preview, &app_state.services);
    let rt = &svc.runtime.generation_runtime;
    let th = &svc.runtime.tavern_helper_service;
    log_command(format!("start_compiled_chat_completion_stream {sid}"));

    let (tx, mut rx) = watch::channel(false);
    lock(&IN_FLIGHT_COMPILES).insert(sid.clone(), tx);
    let mut guard = InFlightCompileGuard(th, sid.clone(), false);
    let err_pre = || E::Conflict("Generation stream was cancelled before start".into());
    if is_cancelled(&sid) {
        return Err(err_pre());
    }
    let mut svc_rx = th.register_external_stream_with_cancel(&sid);
    guard.2 = true;
    if is_cancelled(&sid) || *rx.borrow() || *svc_rx.borrow() {
        return Err(err_pre());
    }

    let expected_mode = match (dto.continue_mode, dto.generation_type.as_str()) {
        (true, _) | (_, "continue") => "continue",
        (_, "regenerate") => "regenerate",
        _ => "chat",
    }
    .to_string();
    let (cid, file): (String, String) = match &dto.chat_ref {
        AgentChatRef::Character {
            character_id,
            file_name,
        } => (character_id.trim().into(), file_name.trim().into()),
        _ => Default::default(),
    };
    let cc = &svc.providers.chat_completion_service;
    let err_c = || E::Conflict("Generation stream was cancelled during compile".into());
    let prepare = async {
        let res = resolve_compile_identities_and_locks(&mut dto, preview, &app_state).await?;
        let cc_svc = &svc.runtime.context_compiler_service;
        let comp = cc_svc
            .compile_chat_context(into_compile_request(dto, preview))
            .await?;
        let (rev, count) = if !preview && !cid.is_empty() && !file.is_empty() {
            let chat = &svc.library.chat_service;
            match chat.get_chat_payload_tail_lines(&cid, &file, 1).await {
                Ok(t) => (
                    Some(t.cursor.modified_millis),
                    Some(t.cursor.offset as usize + t.lines.len()),
                ),
                Err(ApplicationError::NotFound(_)) => (Some(0), Some(0)),
                Err(e) => return Err(map_command_error("Failed to snapshot chat revision")(e)),
            }
        } else {
            (None, None)
        };
        drop(res._guards);
        let build_err = map_command_error("Failed to build compiled stream request");
        let req = comp
            .to_chat_completion_request_dto(true)
            .map_err(build_err)?;
        let ep = cc.resolve_generate_user_endpoint(&req)?;
        let access = &svc.platform.user_endpoint_access_service;
        ensure_user_endpoint_access(ep.as_ref(), &locale, &window, access).await?;
        let meta = PendingCommitMeta {
            stable_chat_id: res.stable_chat_id,
            character_id: cid,
            file_name: file,
            expected_mode,
            lock_keys: res.lock_keys,
            compiled_chat_revision: rev,
            compiled_message_count: count,
            ..Default::default()
        };
        Ok((meta, comp, req))
    };
    let (meta, comp, req) = tokio::select! {
        biased;
        _ = wait_watch_true(&mut rx) => return Err(err_c()),
        _ = wait_watch_true(&mut svc_rx) => return Err(err_c()),
        res = prepare => res?,
    };

    if is_cancelled(&sid) || *rx.borrow() || *svc_rx.borrow() {
        return Err(err_c());
    }
    let start_err = map_command_error("Failed to start compiled stream");
    cc.start_stream(sid.clone(), req).await.map_err(start_err)?;
    if is_cancelled(&sid) || *rx.borrow() || *svc_rx.borrow() {
        let _ = rt.close_stream(&sid).await;
        return Err(err_c());
    }

    let comp = Arc::new(comp);
    if !preview {
        let entry = PendingCompiledCommit {
            meta,
            preview: false,
            compiled: comp.clone(),
            committed_state: None,
            service_cancel_rx: svc_rx,
            created_at: Instant::now(),
        };
        let pending = &PENDING_COMPILED_COMMITS;
        put(pending, sid.clone(), entry, 64, |i| i.created_at);
        let cancelled = is_cancelled(&sid)
            || lock(pending)
                .get(&sid)
                .is_some_and(|e| *e.service_cancel_rx.borrow());
        if cancelled {
            lock(pending).remove(&sid);
            let _ = rt.close_stream(&sid).await;
            return Err(err_c());
        }
    }
    guard.2 = false;
    let eff_id = &comp.effective_state.state_id;
    Ok(CompiledChatStreamStartDto {
        stream_id: sid,
        effective_state_id: (!eff_id.is_empty()).then(|| eff_id.clone()),
        next_variables: comp.next_variables.clone(),
        next_global_variables: comp.next_global_variables.clone(),
        committed_scopes: Vec::new(),
        provenance: comp.provenance.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_conflict<T>(r: Result<T, E>) -> bool {
        matches!(r, Err(E::Conflict(_)))
    }

    #[tokio::test]
    async fn cancel_inflight_missing_and_completed_commit_idempotency() {
        let _g = TEST_GLOBAL_CANCEL_GUARD.read().await;
        let (sid, (tx, rx)) = ("r3_test_cancel_inflight_stream", watch::channel(false));
        lock(&IN_FLIGHT_COMPILES).insert(sid.into(), tx);
        assert!(cancel_pending_or_inflight_compiled_stream(sid) && *rx.borrow());
        assert!(
            is_conflict(inspect_pending_commit(sid))
                && is_conflict(inspect_pending_commit("r3_missing"))
        );

        let cid = "r3_test_completed_commit_idempotent";
        let mut fp = CommitRequestFingerprint::default();
        (fp.character_id, fp.file_name) = ("Alice".into(), "chat.jsonl".into());
        (fp.mode, fp.content) = ("chat".into(), "Hello".into());
        let mut res = CommitResultDto::default();
        (res.message_id, res.swipe_id, res.state_id) = (5, 2, Some("st_cached_5".into()));
        record_completed_commit(cid, fp.clone(), res);
        let a = lookup_completed_commit(cid, &fp).unwrap().unwrap();
        let b = lookup_completed_commit(cid, &fp).unwrap().unwrap();
        assert!(
            a.message_id == 5 && b.swipe_id == 2 && b.state_id.as_deref() == Some("st_cached_5")
        );
        let mut other = fp;
        other.content = "Tampered".into();
        assert!(is_conflict(lookup_completed_commit(cid, &other)));
    }

    #[tokio::test]
    async fn cancel_all_signals_suspended_inflight_compile_before_start_stream() {
        let _g = TEST_GLOBAL_CANCEL_GUARD.write().await;
        let (sid, (tx, rx)) = ("r4_test_stop_all_inflight_compile", watch::channel(false));
        lock(&IN_FLIGHT_COMPILES).insert(sid.into(), tx);
        let cancelled = cancel_all_pending_and_inflight_compiled_streams();
        assert!(*rx.borrow() && cancelled.iter().any(|id| id == sid));
        assert!(is_conflict(inspect_pending_commit(sid)));
    }
}
