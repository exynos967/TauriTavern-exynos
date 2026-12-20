use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::app::{AppState, HostEnvironment, StartupProfile};
use crate::infrastructure::{
    agent_extension_tools::AgentExtensionTools,
    assets::{BundledResources, normalize_resource_relative_path},
    logging::llm_api_logs::LlmApiLogStore,
    paths::{RuntimeMode, RuntimePaths},
};
use crate::presentation::commands::{
    chat_completion_compile::{CompileChatContextDto, into_compile_request},
    native_shell::{
        chat_lifecycle::*,
        generation::*,
        generation_commit::{
            CommitNativeGenerationMessageDto as CommitDto,
            commit_native_generation_message_inner as run, wrap_post_state_error,
        },
    },
};
use crate::presentation::errors::CommandError as E;
use tt_adapter_http::HttpClientPool;
use tt_adapter_storage_core::commit_stage::PageGeneration;
use tt_application::dto::{
    character_dto::CreateCharacterDto,
    chat_history_dto::{ChatHistoryLocator as Loc, CurrentCommitReason},
};
use tt_contracts::{
    lan_discovery::LanDiscoveredDevice, sync::SyncJobEvent, sync_automation::*, tavern_helper::*,
    vector::LocalModelDownloadEvent,
};
use tt_domain::{
    errors::DomainError as DE,
    models::{agent::AgentChatRef, chat_state::*, preset::PresetType},
};
use tt_ports::{
    data_archive::{
        DataArchiveFileGateway as Gw, ExportArchiveExecutionRequest as Exp,
        ImportArchiveExecutionRequest as Imp, UserBackupArchiveTarget as Bak,
    },
    lan_sync::{LanPairingApprovalRequest as Pair, PairingApproval},
    repositories::vector_repository::LocalModelDownloadEventPublisher,
    sync::SyncHostEvents,
};

struct StubHost;
fn no() -> DE {
    DE::InternalError("unavailable".into())
}
impl BundledResources for StubHost {
    fn read_bytes(&self, rel: &str) -> Result<Vec<u8>, DE> {
        let norm = normalize_resource_relative_path(rel)?;
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        std::fs::read(root.join(&norm)).map_err(|e| DE::NotFound(format!("{norm}: {e}")))
    }
}
#[async_trait]
impl Gw for StubHost {
    fn prepare_incoming_import_archive_path(&self) -> Result<PathBuf, DE> {
        Err(no())
    }
    fn prepare_import_archive(&self, _: &Path, _: bool, _: &str) -> Result<Imp, DE> {
        Err(no())
    }
    fn prepare_export_archive(&self, _: &str, _: &[PathBuf]) -> Result<Exp, DE> {
        Err(no())
    }
    fn prepare_user_backup_archive(&self, _: &str, _: bool, _: &[PathBuf]) -> Result<Bak, DE> {
        Err(no())
    }
    fn cleanup_directory(&self, _: &Path) {}
    fn cleanup_export(&self, _: &Path) -> Result<(), DE> {
        Ok(())
    }
    async fn initialize_data_root(&self, _: &Path) -> Result<(), DE> {
        Err(no())
    }
}
#[async_trait]
impl SyncHostEvents for StubHost {
    fn publish_sync_job(&self, _: SyncJobEvent) {}
    fn publish_automation_status(&self, _: SyncAutomationStatus) {}
    fn publish_automation_toast(&self, _: SyncAutomationToastEvent) {}
    fn report_lan_server_error(&self, _: String) {}
    fn pairing_completed(&self) {}
    async fn set_lan_discovery_enabled(&self, _: bool) -> Result<(), DE> {
        Err(no())
    }
    fn publish_lan_devices_changed(&self, _: Vec<LanDiscoveredDevice>) {}
}
impl LocalModelDownloadEventPublisher for StubHost {
    fn publish_local_model_download(&self, _: LocalModelDownloadEvent) {}
}
#[async_trait]
impl PairingApproval for StubHost {
    async fn request(&self, _: Pair) -> Result<bool, DE> {
        Err(no())
    }
    async fn claim(&self, _: &str) -> Result<Pair, DE> {
        Err(no())
    }
    async fn confirm(&self, _: &str, _: bool) -> Result<(), DE> {
        Err(no())
    }
    async fn cancel_all(&self) {}
}

async fn real_app(root: &Path) -> AppState {
    let rp = RuntimePaths::new(RuntimeMode::Standard, root.to_path_buf());
    let (prof, db) = StartupProfile::load_with_progress(&rp.data_root, &|_| {}).expect("profile");
    let s = Arc::new(StubHost);
    let env = HostEnvironment {
        http_client_pool: Arc::new(HttpClientPool::new(crate::product::USER_AGENT)),
        page_generation: Arc::new(PageGeneration::default()),
        llm_api_log_store: Arc::new(LlmApiLogStore::with_publisher(rp.log_root.clone(), |_| {})),
        agent_extension_tools: Arc::new(AgentExtensionTools::default()),
        bundled_resources: s.clone(),
        generation_background_runtime: None,
        data_archive_file_gateway: s.clone(),
        sync_host_events: s.clone(),
        pairing_approval: s.clone(),
        local_model_download_events: s,
        startup_status: Arc::new(|_| {}),
    };
    AppState::new(env, rp, prof, db).await.expect("AppState")
}

fn j<T: serde::de::DeserializeOwned>(v: Value) -> T {
    serde_json::from_value(v).unwrap()
}

fn msg(name: &str, user: bool, mes: &str) -> Value {
    let role = if user { "user" } else { "assistant" };
    json!({ "name": name, "is_user": user, "is_system": false, "role": role, "mes": mes, "swipes": [mes], "swipe_id": 0, "extra": {} })
}

fn cref(cid: &str, file: &str) -> AgentChatRef {
    AgentChatRef::Character {
        character_id: cid.into(),
        file_name: file.into(),
    }
}

async fn tail_rev(app: &AppState, cid: &str, file: &str) -> (i64, usize) {
    let ch = &app.services.library.chat_service;
    let t = ch.get_chat_payload_tail_lines(cid, file, 1).await.unwrap();
    (
        t.cursor.modified_millis,
        t.cursor.offset as usize + t.lines.len(),
    )
}

async fn save_chat(app: &AppState, cid: &str, file: &str, hdr: &Value, msgs: &[Value]) {
    let bytes = serialize_jsonl_chat(hdr, msgs).unwrap();
    let loc = Loc::Character {
        character_id: cid.into(),
        file_name: file.into(),
    };
    let r = CurrentCommitReason::Mutation;
    commit_jsonl_chat(app, loc, &bytes, true, r).await.unwrap();
}

async fn seed_compile(
    app: &AppState,
    ids: (&str, &str, &str, &str),
    ejs: &str,
    msgs: &[Value],
    cancel_rx: Option<tokio::sync::watch::Receiver<bool>>,
) {
    let ((cid, file, stable, sid), lib) = (ids, &app.services.library);
    let card = json!({ "spec": "chara_card_v2", "spec_version": "2.0", "name": cid, "first_mes": "Hi", "data": { "name": cid, "first_mes": "Hi" } });
    let c = CreateCharacterDto {
        card_json: card.to_string(),
        file_name: None,
        primary_lorebook: None,
    };
    lib.character_service.create_character(c).await.unwrap();
    let hdr = json!({ "user_name": "Traveler", "character_name": cid, "chat_metadata": { "integrity": stable } });
    save_chat(app, cid, file, &hdr, msgs).await;
    let preset = json!({
        "prompts": [{ "identifier": "main", "name": "Main", "role": "system", "content": ejs, "enabled": true }, { "identifier": "chatHistory", "marker": true, "enabled": true }],
        "prompt_order": [{ "character_id": 100001, "order": [{ "identifier": "main", "enabled": true }, { "identifier": "chatHistory", "enabled": true }] }]
    });
    let (ps, pj) = (&lib.preset_service, preset.to_string());
    ps.save_preset("R4P", &PresetType::OpenAI, &pj)
        .await
        .unwrap();
    let cdto: CompileChatContextDto = j(json!({
        "chatRef": cref(cid, file), "stableChatId": stable, "presetName": "R4P", "modelId": "gpt-4o",
        "userName": "Traveler", "includeWorldInfo": false, "evaluateEjs": true, "characterId": cid
    }));
    let (cc, cr) = (
        &app.services.runtime.context_compiler_service,
        into_compile_request(cdto, false),
    );
    let compiled = cc.compile_chat_context(cr).await.unwrap();
    let (rev, cnt) = tail_rev(app, cid, file).await;
    let mut meta = PendingCommitMeta::default();
    (meta.stable_chat_id, meta.character_id) = (stable.into(), cid.into());
    (meta.file_name, meta.expected_mode) = (file.into(), "chat".into());
    (meta.compiled_chat_revision, meta.compiled_message_count) = (Some(rev), Some(cnt));
    stash_compiled_for_test(sid, meta, compiled, cancel_rx);
}

fn req(cid: &str, file: &str, mode: &str, sid: &str, tgt: Option<usize>, txt: &str) -> CommitDto {
    j(json!({
        "characterId": cid, "fileName": file, "mode": mode, "targetMessageId": tgt,
        "streamId": sid, "name": cid, "content": txt, "sendDate": "2026-12-20 22:10"
    }))
}

#[tokio::test]
async fn native_shell_commit_preserves_ejs_message_vars_and_guards_recovery() {
    let _g = TEST_GLOBAL_CANCEL_GUARD.read().await;
    let tmp = tempfile::tempdir().unwrap();
    let app = real_app(tmp.path()).await;
    let chat = &app.services.library.chat_service;
    let th = &app.services.runtime.tavern_helper_service;

    // 1) R4-P0-02 + R4-P1-02: EJS chat+messageVars survive SQLite commit; fingerprint enforced.
    let ids = ("Alice", "alice_r4.jsonl", "stable-r4-commit", "r4_commit_1");
    let (cid, file, stable, sid) = ids;
    let ejs = "You are {{char}}. <% setvar('mood', 'resolved'); setvar('clueFound', true, { scope: 'message' }); %>";
    seed_compile(&app, ids, ejs, &[msg("Traveler", true, "Inspect.")], None).await;

    let d = req(cid, file, "chat", sid, None, "Vault unlocked.");
    let res = run(&app, d.clone()).await.expect("commit");
    assert!((res.message_id, res.swipe_id) == (1, 0) && res.state_id.is_some());
    assert_eq!(res.next_variables.get("mood"), Some(&json!("resolved")));

    let rows = chat.get_chat_payload(cid, file).await.unwrap();
    assert_eq!(rows.len(), 3);
    let m0 = extract_message_vars(&rows[1]);
    let s0 = extract_swipe_message_vars(&rows[1], Some(0));
    assert!(m0.get("clueFound") == Some(&json!(true)) && s0.get("clueFound") == Some(&json!(true)));
    let f1_sid = extract_message_state_id_for_swipe(&rows[2], Some(0));
    assert!(rows[2]["mes"] == "Vault unlocked." && f1_sid == res.state_id);

    let ctx: TavernChatContextDto =
        j(json!({ "chatRef": cref(cid, file), "stableChatId": stable, "characterId": cid }));
    let opt0 = TavernVariableOptionDto::default();
    let cv = th.get_variables(&ctx, &opt0).await.unwrap();
    assert_eq!(cv.variables.get("mood"), Some(&json!("resolved")));
    let mopt: TavernVariableOptionDto =
        j(json!({ "type": "message", "message_id": 0, "swipe_id": 0 }));
    let mv = th.get_variables(&ctx, &mopt).await.unwrap();
    assert_eq!(mv.variables.get("clueFound"), Some(&json!(true)));

    let dup = run(&app, d.clone()).await.expect("idempotent replay");
    assert!((dup.message_id, dup.swipe_id) == (1, 0) && dup.state_id == res.state_id);
    assert_eq!(chat.get_chat_payload(cid, file).await.unwrap().len(), 3);

    let mut diff = d;
    diff.content = "Tampered".into();
    assert!(matches!(run(&app, diff).await, Err(E::Conflict(_))));

    // 2) R4-P1-02: Mode binding mismatch & post-state concurrent edit during partial recovery.
    let ids2 = ("Bob", "bob_r4.jsonl", "stable-r4-rec", "r4_recovery_1");
    let (cid2, file2, _, sid2) = ids2;
    let msgs2 = [msg("Traveler", true, "Ping"), msg(cid2, false, "Pong")];
    seed_compile(&app, ids2, "<% setvar('step', 1); %>Hi", &msgs2, None).await;
    let bad = req(cid2, file2, "regenerate", sid2, Some(1), "Regen");
    assert!(matches!(run(&app, bad).await, Err(E::Conflict(_))));

    let _ = commit_or_reuse_pending_state(&app, sid2).await.unwrap();
    let (post_rev, post_cnt) = tail_rev(&app, cid2, file2).await;
    record_post_state_chat_snapshot(sid2, post_rev, post_cnt);

    let rows2 = chat.get_chat_payload(cid2, file2).await.unwrap();
    let mut edited = rows2[1..].to_vec();
    edited.push(msg("Traveler", true, "Concurrent"));
    save_chat(&app, cid2, file2, &rows2[0], &edited).await;

    let retry = req(cid2, file2, "chat", sid2, None, "Late reply");
    let err = run(&app, retry).await.unwrap_err();
    assert!(matches!(err, E::Conflict(ref m) if m.contains("after state commit")));
}

#[tokio::test]
async fn slash_abort_cancels_inflight_and_pending_native_compiled_stream() {
    let _g = TEST_GLOBAL_CANCEL_GUARD.read().await;
    let tmp = tempfile::tempdir().unwrap();
    let app = real_app(tmp.path()).await;
    let th = &app.services.runtime.tavern_helper_service;

    let ids = ("Eve", "eve_r5.jsonl", "stable-r5-abort", "ns_slash_abort_1");
    let (cid, file, stable, sid) = ids;
    let rx = th.register_external_stream_with_cancel(sid);
    let m = [msg("Traveler", true, "Go")];
    seed_compile(
        &app,
        ids,
        "<% setvar('aborted', true); %>Hi",
        &m,
        Some(rx.clone()),
    )
    .await;
    assert!(!*rx.borrow() && inspect_pending_commit(sid).is_ok());

    let ctx: TavernChatContextDto =
        j(json!({ "chatRef": cref(cid, file), "stableChatId": stable, "characterId": cid }));
    let slash = th
        .trigger_slash(&ctx, "/abort")
        .await
        .expect("slash /abort");
    assert!(*rx.borrow() && slash.pipe.contains(sid));

    let err = run(&app, req(cid, file, "chat", sid, None, "Late"))
        .await
        .unwrap_err();
    assert!(matches!(err, E::Conflict(ref m) if m.to_ascii_lowercase().contains("cancelled")));

    let rx2 = th.register_external_stream_with_cancel("ns_stop_by_id_2");
    let stopped = th.stop_generation_by_id("ns_stop_by_id_2").await.unwrap();
    assert!(*rx2.borrow() && stopped.stopped_ids.iter().any(|id| id == "ns_stop_by_id_2"));
}

#[tokio::test]
async fn post_state_commit_re_read_failure_returns_partial_state_committed_error() {
    const P: &str = "generation_commit.partial_state_committed:";
    let _g = TEST_GLOBAL_CANCEL_GUARD.read().await;
    assert!(
        matches!(wrap_post_state_error(E::Conflict("c".into())), E::Conflict(ref m) if m == "c")
    );
    let w = wrap_post_state_error(E::NotFound("missing".into()));
    assert!(matches!(w, E::InternalServerError(ref m) if m.contains(P)));
    let once = wrap_post_state_error(E::InternalServerError(format!("{P} aux")));
    assert!(matches!(once, E::InternalServerError(ref m) if m == &format!("{P} aux")));

    let tmp = tempfile::tempdir().unwrap();
    let app = real_app(tmp.path()).await;
    let (chat, ps) = (
        &app.services.library.chat_service,
        &app.services.library.preset_service,
    );

    // 1) Real SQLite post-state re-read failure (chat deleted right after state commit).
    let ids = ("Cara", "cara_r5.jsonl", "stable-r5-reread", "r5_reread_1");
    let (cid, file, _, sid) = ids;
    let m = [msg("Traveler", true, "Ping")];
    seed_compile(&app, ids, "<% setvar('phase', 'committed'); %>Hi", &m, None).await;
    let _ = commit_or_reuse_pending_state(&app, sid).await.unwrap();
    chat.delete_chat(cid, file).await.unwrap();
    let err = run(&app, req(cid, file, "chat", sid, None, "Reply"))
        .await
        .unwrap_err();
    assert!(matches!(err, E::InternalServerError(ref m) if m.contains(P)));

    // 2) Real SQLite auxiliary variable commit failure after primary state commit.
    let ids2 = ("Dana", "dana_r5.jsonl", "stable-r5-aux", "r5_aux_1");
    let (cid2, file2, _, sid2) = ids2;
    let ejs2 = "<% setvar('mood', 'saved'); setvar('pFlag', true, { scope: 'preset' }); %>Hi";
    seed_compile(&app, ids2, ejs2, &m, None).await;
    ps.delete_preset("R4P", &PresetType::OpenAI).await.unwrap();
    let err2 = run(&app, req(cid2, file2, "chat", sid2, None, "Reply"))
        .await
        .unwrap_err();
    assert!(
        matches!(err2, E::InternalServerError(ref m) if m.contains(P) && m.contains("auxiliary variable"))
    );
}
