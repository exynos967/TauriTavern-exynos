use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use tt_adapter_storage_core::sqlite::migration::{
    parse_chat_jsonl_records, sha256_hex, upsert_parsed_chat_in_tx,
};
use tt_adapter_storage_core::sqlite::rusqlite::params;
use tt_adapter_storage_core::sqlite::{SqliteLibrary, map_sqlite_error};
use tt_adapter_storage_userdata::SqliteSyncProjection;
use tt_adapter_sync::sync::lan::server::{
    LanSyncServerHandle, spawn_lan_sync_server_with_projection, spawn_lt_sync_fs_server,
};
use tt_adapter_sync::{
    InfrastructureSyncJobExecutor, LanPeerDiscovery, LanPeerStore, TtSyncRuntime,
};
use tt_contracts::host::{HostKind, HostPlatform};
use tt_contracts::lan_discovery::LanDiscoveredDevice;
use tt_contracts::sync::{
    PAIRING_REJECTED_MESSAGE, ResolvedSyncPolicy, SyncEndpointRef, SyncExecutionKind, SyncIntent,
    SyncJob, SyncJobEvent, SyncJobOutcome, SyncOperationOptions, SyncOrigin,
};
use tt_contracts::sync_automation::{SyncAutomationStatus, SyncAutomationToastEvent};
use tt_domain::errors::DomainError;
use tt_domain::models::lan_sync::{
    LanPairCompleteRequest, LanPairCompleteResponse, LanSyncPairedDevice,
};
use tt_domain::models::tt_sync::TtSyncPairedServer;
use tt_ports::database::{DatabaseFileAccess, DatabaseMaintenanceGuard};
use tt_ports::lan_sync::LanInboundRequestHandler;
use tt_ports::sync::{SyncHostEvents, SyncJobExecutor, SyncPrimaryStorageProjection};
use ttsync_contract::dataset::{DATASET_POLICY_VERSION, DatasetSelection};
use ttsync_contract::peer::{DeviceId, PeerGrant, Permissions};
use ttsync_contract::sync::{OverwritePolicy, SyncMode};
use ttsync_core::dataset::lumen_tavern_default_selection;

struct NoopSyncHostEvents;

#[async_trait]
impl SyncHostEvents for NoopSyncHostEvents {
    fn publish_sync_job(&self, _event: SyncJobEvent) {}
    fn publish_automation_status(&self, _status: SyncAutomationStatus) {}
    fn publish_automation_toast(&self, _event: SyncAutomationToastEvent) {}
    fn report_lan_server_error(&self, _message: String) {}
    fn pairing_completed(&self) {}
    async fn set_lan_discovery_enabled(&self, _enabled: bool) -> Result<(), DomainError> {
        Ok(())
    }
    fn publish_lan_devices_changed(&self, _devices: Vec<LanDiscoveredDevice>) {}
}

struct NoopLanInbound;

#[async_trait]
impl LanInboundRequestHandler for NoopLanInbound {
    async fn complete_pairing(
        &self,
        _request: LanPairCompleteRequest,
    ) -> Result<LanPairCompleteResponse, DomainError> {
        Err(DomainError::AuthenticationError(
            PAIRING_REJECTED_MESSAGE.to_string(),
        ))
    }

    async fn accept_pull_request(
        &self,
        _peer_device_id: DeviceId,
        _options: SyncOperationOptions,
    ) -> Result<(), DomainError> {
        Ok(())
    }
}

struct SqliteTestDatabaseAccess {
    library: Option<Arc<SqliteLibrary>>,
}

#[async_trait]
impl DatabaseFileAccess for SqliteTestDatabaseAccess {
    async fn prepare_sync(
        &self,
        _receiving: bool,
    ) -> Result<DatabaseMaintenanceGuard, DomainError> {
        match &self.library {
            Some(library) => {
                // Match production `composition/services/mod.rs`: selective Sync reads/mutates
                // SQLite through `SqliteSyncProjection` without tearing down live connections.
                let guard = library.try_acquire_maintenance_lock()?;
                Ok(DatabaseMaintenanceGuard::new(vec![guard]))
            }
            None => Ok(DatabaseMaintenanceGuard::new(vec![
                Arc::new(tokio::sync::RwLock::new(())).write_owned().await,
            ])),
        }
    }
}

struct PairedLtSyncServer {
    handle: LanSyncServerHandle,
    server_device_id: DeviceId,
}

async fn spawn_paired_lt_sync_server(
    server_root: &Path,
    server_name: &str,
    events: Arc<dyn SyncHostEvents>,
    clients: &[(&Arc<TtSyncRuntime>, &str)],
) -> PairedLtSyncServer {
    let server_store = LanPeerStore::new(server_root.join("default-user"), HostPlatform::Windows);
    let server_id = server_store
        .load_or_create_identity()
        .await
        .expect("server id");

    for (client_runtime, client_name) in clients {
        let client_id = client_runtime
            .store
            .load_or_create_identity()
            .await
            .expect("client id");
        let pubkey = URL_SAFE_NO_PAD
            .decode(ttsync_core::crypto::device_pubkey_b64url(&client_id.ed25519_seed).unwrap())
            .unwrap();
        server_store
            .upsert_paired_device(LanSyncPairedDevice {
                platform: None,
                grant: PeerGrant {
                    device_id: client_id.device_id,
                    device_name: (*client_name).to_string(),
                    public_key: pubkey,
                    permissions: Permissions {
                        read: true,
                        write: true,
                        mirror_delete: true,
                    },
                    paired_at_ms: 1,
                    last_sync_ms: None,
                },
                base_url: "https://127.0.0.1:1".to_string(),
                spki_sha256: "client".to_string(),
            })
            .await
            .expect("register client on server");
    }

    let handle = spawn_lt_sync_fs_server(
        "127.0.0.1:0".parse().unwrap(),
        server_root.to_path_buf(),
        server_store,
        events,
    )
    .await
    .expect("spawn LT-Sync Policy v2 fs transfer server");

    let paired_server = TtSyncPairedServer {
        server_device_id: server_id.device_id.clone(),
        server_device_name: server_name.to_string(),
        base_url: format!("https://127.0.0.1:{}", handle.addr.port()),
        spki_sha256: handle.spki_sha256.clone(),
        permissions: Permissions {
            read: true,
            write: true,
            mirror_delete: true,
        },
        paired_at_ms: 1,
        last_sync_ms: None,
    };
    for (client_runtime, _) in clients {
        client_runtime
            .upsert_paired_server(paired_server.clone())
            .await
            .expect("pair client with LT-Sync server");
    }

    PairedLtSyncServer {
        handle,
        server_device_id: server_id.device_id,
    }
}

fn collect_relative_files(root: &Path, sub: &str) -> Vec<String> {
    let base = root.join(sub);
    if !base.exists() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut stack = vec![base];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push(rel);
            }
        }
    }
    out.sort();
    out
}

fn seed_sqlite_node(
    lib: &SqliteLibrary,
    core_json: &str,
    appearance_json: &str,
    secrets_json: &str,
    chat: Option<(&str, &str, &str, &str, &str)>,
) {
    seed_sqlite_node_with_ts(lib, core_json, appearance_json, secrets_json, 10_000, chat);
}

fn seed_sqlite_node_with_ts(
    lib: &SqliteLibrary,
    core_json: &str,
    appearance_json: &str,
    secrets_json: &str,
    settings_ts_ms: i64,
    chat: Option<(&str, &str, &str, &str, &str)>,
) {
    lib.with_tx(|tx| {
        tx.execute(
            "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
             VALUES ('core', ?1, ?2, ?5), ('appearance', ?3, ?4, ?5)",
            params![
                core_json,
                sha256_hex(core_json.as_bytes()),
                appearance_json,
                sha256_hex(appearance_json.as_bytes()),
                settings_ts_ms,
            ],
        )
        .map_err(|e| map_sqlite_error("seed settings", e))?;
        tx.execute(
            "INSERT OR REPLACE INTO secrets (id, raw_json, updated_at_ms) VALUES (1, ?1, ?2)",
            params![secrets_json, settings_ts_ms],
        )
        .map_err(|e| map_sqlite_error("seed secrets", e))?;

        if let Some((owner_key, stem, integrity, mes, kv_json)) = chat {
            let jsonl = format!(
                "{{\"chat_metadata\":{{\"integrity\":\"{integrity}\"}}}}\n{{\"name\":\"{owner_key}\",\"mes\":\"{mes}\"}}\n"
            );
            let parsed = parse_chat_jsonl_records(jsonl.as_bytes())?;
            upsert_parsed_chat_in_tx(tx, "character", owner_key, stem, &parsed, 20_000)?;
            tx.execute(
                "INSERT OR REPLACE INTO chat_store_kv
                    (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
                 VALUES ('character', ?1, ?2, 'ext1', 'memo', ?3, 20000)",
                params![owner_key, integrity, kv_json],
            )
            .map_err(|e| map_sqlite_error("seed chat_store_kv", e))?;
        }
        Ok(())
    })
    .expect("seed sqlite node");
}

fn seed_world_book_and_ir(lib: &SqliteLibrary, book_name: &str, with_ir: bool) {
    let content = "Compiled lorebook content for LT-Sync Policy v2";
    let content_sha = sha256_hex(content.as_bytes());
    lib.with_tx(|tx| {
        tx.execute(
            "INSERT OR REPLACE INTO world_books
                (name, display_name, book_meta_raw, entry_key_order_json, entry_count, revision, updated_at_ms)
             VALUES (?1, ?1, '{}', '[\"0\"]', 1, 1, 15000)",
            params![book_name],
        )
        .map_err(|e| map_sqlite_error("seed world_books", e))?;
        tx.execute(
            "INSERT OR REPLACE INTO world_entries
                (book_name, entry_key, uid, display_order, comment, content, content_sha256,
                 keys_json, keys_text, updated_at_ms)
             VALUES (?1, '0', 0, 100, 'Lore Entry', ?2, ?3, '[\"lore\"]', 'lore', 15000)",
            params![book_name, content, content_sha],
        )
        .map_err(|e| map_sqlite_error("seed world_entries", e))?;

        if with_ir {
            tx.execute(
                "INSERT OR REPLACE INTO world_ir_book_manifests
                    (book_name, book_revision, book_role, domain_summary, skill_slots_json,
                     entity_count, compiled_entry_count, updated_at_ms)
                 VALUES (?1, 1, 'setting', 'Realm lore summary', '[]', 1, 1, 15500)",
                params![book_name],
            )
            .map_err(|e| map_sqlite_error("seed world_ir_book_manifests", e))?;
            tx.execute(
                "INSERT OR REPLACE INTO world_ir_entries
                    (book_name, uid, content_sha256, input_fingerprint, ir_version, role_kind,
                     audience, compiler_mode, core_card, compiled_at_ms)
                 VALUES (?1, 0, ?2, 'fp-v2', 2, 'lore', 'all', 'structured', 'Core card', 15500)",
                params![book_name, content_sha],
            )
            .map_err(|e| map_sqlite_error("seed world_ir_entries", e))?;
            tx.execute(
                "INSERT OR REPLACE INTO world_ir_units
                    (unit_id, book_name, uid, content_sha256, unit_kind, title, compact_text)
                 VALUES (?1, ?2, 0, ?3, 'fact', 'Realm Fact', 'Compact compiled fact')",
                params![format!("{book_name}:0:u1"), book_name, content_sha],
            )
            .map_err(|e| map_sqlite_error("seed world_ir_units", e))?;
            tx.execute(
                "INSERT INTO world_ir_triples
                    (book_name, uid, subject, predicate, object, view_kind, unit_id, weight)
                 VALUES (?1, 0, 'Citadel', 'located_in', 'North', 'world', ?2, 1.0)",
                params![book_name, format!("{book_name}:0:u1")],
            )
            .map_err(|e| map_sqlite_error("seed world_ir_triples", e))?;
        }
        Ok(())
    })
    .expect("seed world book and compiler IR");
}

struct NodeSnapshot {
    core: String,
    appearance: String,
    secrets: String,
    chats: Vec<(String, String, String)>,
    kvs: Vec<(String, String)>,
}

fn read_node_state(lib: &SqliteLibrary) -> NodeSnapshot {
    lib.with_read(|conn| {
        let core: String = conn
            .query_row(
                "SELECT raw_json FROM settings_sections WHERE section = 'core'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("read core", e))?;
        let appearance: String = conn
            .query_row(
                "SELECT raw_json FROM settings_sections WHERE section = 'appearance'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("read appearance", e))?;
        let secrets: String = conn
            .query_row("SELECT raw_json FROM secrets WHERE id = 1", [], |r| {
                r.get(0)
            })
            .map_err(|e| map_sqlite_error("read secrets", e))?;

        let mut chats = Vec::new();
        let mut stmt = conn
            .prepare(
                "SELECT c.owner_key, c.file_name, m.mes
                 FROM chats c
                 JOIN chat_messages m ON m.chat_id = c.id
                 ORDER BY c.owner_key ASC, c.file_name ASC, m.msg_idx ASC",
            )
            .map_err(|e| map_sqlite_error("prepare chats", e))?;
        for row in stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| map_sqlite_error("query chats", e))?
        {
            chats.push(row.map_err(|e| map_sqlite_error("read chat", e))?);
        }

        let mut kvs = Vec::new();
        let mut kv_stmt = conn
            .prepare(
                "SELECT owner_key, raw_json FROM chat_store_kv
                 WHERE scope_kind = 'character' ORDER BY owner_key ASC",
            )
            .map_err(|e| map_sqlite_error("prepare kv", e))?;
        for row in kv_stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| map_sqlite_error("query kv", e))?
        {
            kvs.push(row.map_err(|e| map_sqlite_error("read kv", e))?);
        }

        Ok(NodeSnapshot {
            core,
            appearance,
            secrets,
            chats,
            kvs,
        })
    })
    .expect("read node state")
}

fn make_executor(
    root: &Path,
    lib: Arc<SqliteLibrary>,
    events: Arc<dyn SyncHostEvents>,
) -> (
    InfrastructureSyncJobExecutor,
    LanPeerStore,
    Arc<TtSyncRuntime>,
) {
    let user_dir = root.join("default-user");
    std::fs::create_dir_all(&user_dir).unwrap();
    let lan_peer_store = LanPeerStore::new(user_dir.clone(), HostPlatform::Windows);
    let tt_runtime = Arc::new(TtSyncRuntime::new(root.to_path_buf(), user_dir.clone()));
    let discovery = LanPeerDiscovery::new(events.clone());
    let db_access: Arc<dyn DatabaseFileAccess> = Arc::new(SqliteTestDatabaseAccess {
        library: Some(Arc::clone(&lib)),
    });
    let projection: Arc<dyn SyncPrimaryStorageProjection> =
        Arc::new(SqliteSyncProjection::new(lib).with_characters_dir(user_dir.join("characters")));
    let executor = InfrastructureSyncJobExecutor::new(
        root.to_path_buf(),
        events,
        lan_peer_store.clone(),
        discovery,
        Arc::clone(&tt_runtime),
        "TauriTavern/test",
        db_access,
        HostKind::Desktop,
    )
    .with_projection(projection);
    (executor, lan_peer_store, tt_runtime)
}

#[tokio::test]
async fn lt_sync_selective_chats_transfers_chats_without_secrets_and_preserves_receiver_unselected_data()
 {
    assert_eq!(DATASET_POLICY_VERSION, 2);
    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    std::fs::create_dir_all(server_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_a_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_b_root.join("default-user")).unwrap();

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    seed_sqlite_node(
        &lib_a,
        r#"{"marker":"A-core"}"#,
        r#"{"theme":"A-dark"}"#,
        r#"{"api_key_openai":[{"id":"a","value":"sk-TOP-SECRET-A"}]}"#,
        Some((
            "Alice",
            "story1",
            "integ-a",
            "Hello from Device A via LT-Sync",
            r#"{"from":"A"}"#,
        )),
    );
    seed_sqlite_node(
        &lib_b,
        r#"{"marker":"B-core"}"#,
        r#"{"theme":"B-light"}"#,
        r#"{"api_key_openai":[{"id":"b","value":"sk-LOCAL-B"}]}"#,
        None,
    );

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let epoch_a_before = lib_a.reopen_epoch();
    let epoch_b_before = lib_b.reopen_epoch();

    // Real LT-Sync Policy v2 server backed by upstream `FsManifestStore` (`LayoutMode::LumenTavern`).
    let paired_server = spawn_paired_lt_sync_server(
        &server_root,
        "Test LT-Sync v2",
        events.clone(),
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let chats_only = DatasetSelection::new(
        DATASET_POLICY_VERSION,
        vec!["chat.character.history".to_string()],
    );

    // 1. Device A pushes ONLY `chat.character.history` to remote LT-Sync server.
    let push_report = exec_a
        .execute(SyncJob {
            id: "lt-push-chats".to_string(),
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: paired_server.server_device_id.clone(),
            },
            intent: SyncIntent::ReplicateLocalToRemote,
            execution: SyncExecutionKind::DirectPush,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Incremental,
                options: SyncOperationOptions {
                    selection: chats_only.clone(),
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("LT-Sync push chats");
    assert!(matches!(
        push_report.outcome,
        SyncJobOutcome::Completed { ref summary } if summary.files_total == 2
    ));

    // Verify Policy v2 wire/server layout: `_lumen/records/{chats,chat_store}/character/*.lrec.zst`.
    let chat_records = collect_relative_files(&server_root, "_lumen/records/chats/character");
    let kv_records = collect_relative_files(&server_root, "_lumen/records/chat_store/character");
    assert_eq!(chat_records.len(), 1, "{chat_records:?}");
    assert!(chat_records[0].ends_with(".lrec.zst"));
    assert_eq!(kv_records.len(), 1, "{kv_records:?}");
    assert!(kv_records[0].ends_with(".lrec.zst"));
    assert!(
        !server_root
            .join("_lumen/records/secrets/api_keys.lrec.zst")
            .exists()
    );
    assert!(
        !server_root
            .join("_lumen/records/settings/core.lrec.zst")
            .exists()
    );
    assert!(!server_root.join("_tauritavern/library.db").exists());

    // 2. Device B pulls ONLY `chat.character.history` from remote LT-Sync server.
    let pull_report = exec_b
        .execute(SyncJob {
            id: "lt-pull-chats".to_string(),
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: paired_server.server_device_id,
            },
            intent: SyncIntent::PullToLocal,
            execution: SyncExecutionKind::Pull,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Incremental,
                options: SyncOperationOptions {
                    selection: chats_only,
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("LT-Sync pull chats");
    assert!(matches!(
        pull_report.outcome,
        SyncJobOutcome::Completed { ref summary } if summary.files_total == 2
    ));
    assert_eq!(
        lib_a.reopen_epoch(),
        epoch_a_before,
        "push sync must keep Device A SQLite connections open"
    );
    assert_eq!(
        lib_b.reopen_epoch(),
        epoch_b_before,
        "pull sync must keep Device B SQLite connections open"
    );

    // Verify Device B received chats + KV into SQLite while keeping local settings & secrets intact.
    let b_state = read_node_state(&lib_b);
    assert_eq!(b_state.core, r#"{"marker":"B-core"}"#);
    assert_eq!(b_state.appearance, r#"{"theme":"B-light"}"#);
    assert_eq!(
        b_state.secrets,
        r#"{"api_key_openai":[{"id":"b","value":"sk-LOCAL-B"}]}"#
    );
    assert_eq!(
        b_state.chats,
        vec![(
            "Alice".to_string(),
            "story1".to_string(),
            "Hello from Device A via LT-Sync".to_string()
        )]
    );
    assert_eq!(
        b_state.kvs,
        vec![("Alice".to_string(), r#"{"from":"A"}"#.to_string())]
    );
    assert!(
        !device_b_root.join("_lumen").exists(),
        "SQLite sync commit must never materialize `_lumen/records/...` files on client disk"
    );

    paired_server.handle.shutdown();
}

#[tokio::test]
async fn lan_sync_selective_chats_and_independent_settings_preserve_secrets_and_unselected_sections()
 {
    let temp = tempfile::tempdir().expect("tempdir");
    let peer_a_root = temp.path().join("peer-a");
    let peer_b_root = temp.path().join("peer-b");
    std::fs::create_dir_all(peer_a_root.join("default-user")).unwrap();
    std::fs::create_dir_all(peer_b_root.join("default-user")).unwrap();

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&peer_a_root).expect("open Peer A");
    let lib_b = SqliteLibrary::open(&peer_b_root).expect("open Peer B");

    seed_sqlite_node(
        &lib_a,
        r#"{"marker":"PeerA-core"}"#,
        r#"{"theme":"PeerA-neon"}"#,
        r#"{"api_key_openai":[{"id":"a","value":"sk-PEER-A-SECRET"}]}"#,
        Some((
            "Alice",
            "lan_story",
            "integ-lan",
            "Hello over LAN Sync",
            r#"{"from":"PeerA"}"#,
        )),
    );
    seed_sqlite_node(
        &lib_b,
        r#"{"marker":"PeerB-core"}"#,
        r#"{"theme":"PeerB-classic"}"#,
        r#"{"api_key_openai":[{"id":"b","value":"sk-PEER-B-LOCAL"}]}"#,
        None,
    );

    let (exec_b, lan_store_b, _) = make_executor(&peer_b_root, Arc::clone(&lib_b), events.clone());
    let id_b = lan_store_b.load_or_create_identity().await.expect("id B");

    let lan_store_a = LanPeerStore::new(peer_a_root.join("default-user"), HostPlatform::Windows);
    let id_a = lan_store_a.load_or_create_identity().await.expect("id A");
    let pubkey_b = URL_SAFE_NO_PAD
        .decode(ttsync_core::crypto::device_pubkey_b64url(&id_b.ed25519_seed).unwrap())
        .unwrap();
    lan_store_a
        .upsert_paired_device(LanSyncPairedDevice {
            platform: None,
            grant: PeerGrant {
                device_id: id_b.device_id.clone(),
                device_name: "Peer B".to_string(),
                public_key: pubkey_b,
                permissions: Permissions {
                    read: true,
                    write: false,
                    mirror_delete: true,
                },
                paired_at_ms: 1,
                last_sync_ms: None,
            },
            base_url: "https://127.0.0.1:1".to_string(),
            spki_sha256: "peer-b".to_string(),
        })
        .await
        .expect("pair B on A");

    let lan_server = spawn_lan_sync_server_with_projection(
        "127.0.0.1:0".parse().unwrap(),
        peer_a_root.clone(),
        lan_store_a,
        Arc::new(NoopLanInbound),
        events.clone(),
        Arc::new(SqliteTestDatabaseAccess {
            library: Some(Arc::clone(&lib_a)),
        }),
        Some(Arc::new(SqliteSyncProjection::new(Arc::clone(&lib_a)))),
    )
    .await
    .expect("spawn LAN Sync server with SQLite projection");

    let pubkey_a = URL_SAFE_NO_PAD
        .decode(ttsync_core::crypto::device_pubkey_b64url(&id_a.ed25519_seed).unwrap())
        .unwrap();
    lan_store_b
        .upsert_paired_device(LanSyncPairedDevice {
            platform: None,
            grant: PeerGrant {
                device_id: id_a.device_id.clone(),
                device_name: "Peer A".to_string(),
                public_key: pubkey_a,
                permissions: Permissions {
                    read: true,
                    write: false,
                    mirror_delete: true,
                },
                paired_at_ms: 1,
                last_sync_ms: None,
            },
            base_url: format!("https://127.0.0.1:{}", lan_server.addr.port()),
            spki_sha256: lan_server.spki_sha256.clone(),
        })
        .await
        .expect("pair A on B");

    // 1. Peer B pulls ONLY `chat.character.history` from Peer A over LAN Sync.
    let epoch_a_before = lib_a.reopen_epoch();
    let epoch_b_before = lib_b.reopen_epoch();
    let report = exec_b
        .execute(SyncJob {
            id: "lan-pull-chats".to_string(),
            endpoint: SyncEndpointRef::LanPeer {
                device_id: id_a.device_id.clone(),
            },
            intent: SyncIntent::PullToLocal,
            execution: SyncExecutionKind::Pull,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Incremental,
                options: SyncOperationOptions {
                    selection: DatasetSelection::new(
                        DATASET_POLICY_VERSION,
                        vec!["chat.character.history".to_string()],
                    ),
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("LAN pull chats");
    assert!(matches!(
        report.outcome,
        SyncJobOutcome::Completed { ref summary } if summary.files_total == 2
    ));
    assert_eq!(lib_a.reopen_epoch(), epoch_a_before);
    assert_eq!(lib_b.reopen_epoch(), epoch_b_before);

    let b_state = read_node_state(&lib_b);
    assert_eq!(b_state.core, r#"{"marker":"PeerB-core"}"#);
    assert_eq!(b_state.appearance, r#"{"theme":"PeerB-classic"}"#);
    assert_eq!(
        b_state.secrets,
        r#"{"api_key_openai":[{"id":"b","value":"sk-PEER-B-LOCAL"}]}"#
    );
    assert_eq!(
        b_state.chats,
        vec![(
            "Alice".to_string(),
            "lan_story".to_string(),
            "Hello over LAN Sync".to_string()
        )]
    );
    assert_eq!(
        b_state.kvs,
        vec![("Alice".to_string(), r#"{"from":"PeerA"}"#.to_string())]
    );

    // 2. Peer B pulls ONLY independent setting scope `settings.appearance`.
    let settings_report = exec_b
        .execute(SyncJob {
            id: "lan-pull-appearance".to_string(),
            endpoint: SyncEndpointRef::LanPeer {
                device_id: id_a.device_id.clone(),
            },
            intent: SyncIntent::PullToLocal,
            execution: SyncExecutionKind::Pull,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Incremental,
                options: SyncOperationOptions {
                    selection: DatasetSelection::new(
                        DATASET_POLICY_VERSION,
                        vec!["settings.appearance".to_string()],
                    ),
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("LAN pull appearance only");
    assert!(matches!(
        settings_report.outcome,
        SyncJobOutcome::Completed { ref summary } if summary.files_total == 1
    ));

    let b_state2 = read_node_state(&lib_b);
    assert_eq!(b_state2.appearance, r#"{"theme":"PeerA-neon"}"#);
    assert_eq!(b_state2.core, r#"{"marker":"PeerB-core"}"#);
    assert_eq!(
        b_state2.secrets,
        r#"{"api_key_openai":[{"id":"b","value":"sk-PEER-B-LOCAL"}]}"#
    );

    lan_server.shutdown();
}

#[tokio::test]
async fn lt_sync_incremental_mirror_and_prefer_newer_modes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    std::fs::create_dir_all(server_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_a_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_b_root.join("default-user")).unwrap();

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    seed_sqlite_node_with_ts(
        &lib_a,
        r#"{"marker":"A-older-core"}"#,
        r#"{"theme":"A-dark"}"#,
        r#"{"api_key_openai":[{"id":"a","value":"sk-SECRET-A"}]}"#,
        10_000,
        Some(("Alice", "story1", "integ-a", "From Device A", r#"{"a":1}"#)),
    );
    seed_sqlite_node_with_ts(
        &lib_b,
        r#"{"marker":"B-newer-core"}"#,
        r#"{"theme":"B-light"}"#,
        r#"{"api_key_openai":[{"id":"b","value":"sk-SECRET-B-PROTECTED"}]}"#,
        50_000,
        Some(("Bob", "local_only", "integ-b", "Only on B", r#"{"b":1}"#)),
    );

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());

    let paired_server = spawn_paired_lt_sync_server(
        &server_root,
        "Modes LT-Sync",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let chats_sel = DatasetSelection::new(
        DATASET_POLICY_VERSION,
        vec!["chat.character.history".to_string()],
    );
    let core_sel = DatasetSelection::new(DATASET_POLICY_VERSION, vec!["settings.core".to_string()]);

    // Device A pushes its chat + older core settings to the remote server.
    exec_a
        .execute(SyncJob {
            id: "modes-push-a".to_string(),
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: paired_server.server_device_id.clone(),
            },
            intent: SyncIntent::ReplicateLocalToRemote,
            execution: SyncExecutionKind::DirectPush,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Incremental,
                options: SyncOperationOptions {
                    selection: DatasetSelection::new(
                        DATASET_POLICY_VERSION,
                        vec![
                            "chat.character.history".to_string(),
                            "settings.core".to_string(),
                        ],
                    ),
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("push from A");

    // 1. `SyncMode::Incremental`: adds Alice's chat WITHOUT deleting B's target-only Bob chat.
    exec_b
        .execute(SyncJob {
            id: "modes-pull-incremental".to_string(),
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: paired_server.server_device_id.clone(),
            },
            intent: SyncIntent::PullToLocal,
            execution: SyncExecutionKind::Pull,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Incremental,
                options: SyncOperationOptions {
                    selection: chats_sel.clone(),
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("incremental pull on B");
    let after_inc = read_node_state(&lib_b);
    assert_eq!(after_inc.chats.len(), 2);
    assert!(after_inc.chats.iter().any(|(o, _, _)| o == "Alice"));
    assert!(after_inc.chats.iter().any(|(o, _, _)| o == "Bob"));

    // 2. `SyncMode::Mirror`: deletes B's target-only Bob chat within `chat.character.history`
    // while leaving unselected `secrets.api_keys` and `settings.core` untouched.
    exec_b
        .execute(SyncJob {
            id: "modes-pull-mirror".to_string(),
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: paired_server.server_device_id.clone(),
            },
            intent: SyncIntent::PullToLocal,
            execution: SyncExecutionKind::Pull,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Mirror,
                options: SyncOperationOptions {
                    selection: chats_sel,
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("mirror pull on B");
    let after_mirror = read_node_state(&lib_b);
    assert_eq!(
        after_mirror.chats,
        vec![(
            "Alice".to_string(),
            "story1".to_string(),
            "From Device A".to_string(),
        )]
    );
    assert_eq!(
        after_mirror.secrets,
        r#"{"api_key_openai":[{"id":"b","value":"sk-SECRET-B-PROTECTED"}]}"#
    );
    assert_eq!(after_mirror.core, r#"{"marker":"B-newer-core"}"#);

    // 3. `OverwritePolicy::PreferNewer`: B's strictly newer `settings.core` (50_000 > 10_000)
    // survives pulling stale source settings from A.
    exec_b
        .execute(SyncJob {
            id: "modes-pull-prefer-newer".to_string(),
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: paired_server.server_device_id.clone(),
            },
            intent: SyncIntent::PullToLocal,
            execution: SyncExecutionKind::Pull,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Incremental,
                options: SyncOperationOptions {
                    selection: core_sel.clone(),
                    overwrite_policy: OverwritePolicy::PreferNewer,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("prefer-newer pull on B");
    assert_eq!(
        read_node_state(&lib_b).core,
        r#"{"marker":"B-newer-core"}"#,
        "PreferNewer must preserve strictly newer target settings.core"
    );

    // 4. `OverwritePolicy::Exact`: source A overwrites B even though B is newer.
    exec_b
        .execute(SyncJob {
            id: "modes-pull-exact".to_string(),
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: paired_server.server_device_id,
            },
            intent: SyncIntent::PullToLocal,
            execution: SyncExecutionKind::Pull,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Incremental,
                options: SyncOperationOptions {
                    selection: core_sel,
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("exact pull on B");
    assert_eq!(read_node_state(&lib_b).core, r#"{"marker":"A-older-core"}"#);

    paired_server.handle.shutdown();
}

#[tokio::test]
async fn lt_sync_world_compiler_ir_transfers_and_mirror_deletes_with_book() {
    let default_sel = lumen_tavern_default_selection();
    assert!(default_sel.dataset_ids.iter().any(|id| id == "world.info"));
    assert!(
        default_sel
            .dataset_ids
            .iter()
            .any(|id| id == "world.compiler_ir")
    );
    assert!(default_sel.dataset_ids.iter().any(|id| id == "mcp"));

    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    std::fs::create_dir_all(server_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_a_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_b_root.join("default-user")).unwrap();

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    seed_world_book_and_ir(&lib_a, "CompiledRealm", true);

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());

    let paired_server = spawn_paired_lt_sync_server(
        &server_root,
        "IR LT-Sync",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let world_and_ir = DatasetSelection::new(
        DATASET_POLICY_VERSION,
        vec!["world.info".to_string(), "world.compiler_ir".to_string()],
    );

    // 1. Device A pushes world book + compiled IR to remote LT-Sync server.
    exec_a
        .execute(SyncJob {
            id: "ir-push-a".to_string(),
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: paired_server.server_device_id.clone(),
            },
            intent: SyncIntent::ReplicateLocalToRemote,
            execution: SyncExecutionKind::DirectPush,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Incremental,
                options: SyncOperationOptions {
                    selection: world_and_ir.clone(),
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("push world.info + world.compiler_ir");

    let ir_files = collect_relative_files(&server_root, "_lumen/records/world_compiler_ir");
    assert_eq!(ir_files.len(), 1, "{ir_files:?}");
    assert!(ir_files[0].ends_with(".lrec.zst"));

    // 2. Device B pulls world book + compiled IR.
    exec_b
        .execute(SyncJob {
            id: "ir-pull-b".to_string(),
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: paired_server.server_device_id.clone(),
            },
            intent: SyncIntent::PullToLocal,
            execution: SyncExecutionKind::Pull,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Incremental,
                options: SyncOperationOptions {
                    selection: world_and_ir.clone(),
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("pull world.info + world.compiler_ir");

    let count_ir = |lib: &SqliteLibrary| -> (i64, i64, i64, i64) {
        lib.with_read(|conn| {
            let books: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM world_books WHERE name = 'CompiledRealm'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("count world_books", e))?;
            let entries: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM world_ir_entries WHERE book_name = 'CompiledRealm'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("count world_ir_entries", e))?;
            let units: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM world_ir_units WHERE book_name = 'CompiledRealm'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("count world_ir_units", e))?;
            let triples: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM world_ir_triples WHERE book_name = 'CompiledRealm'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("count world_ir_triples", e))?;
            Ok((books, entries, units, triples))
        })
        .unwrap()
    };
    assert_eq!(count_ir(&lib_b), (1, 1, 1, 1));

    // 3. Delete book + compiled IR on A, Mirror-push to server, Mirror-pull on B -> cleaned up!
    lib_a
        .with_tx(|tx| {
            tx.execute("DELETE FROM world_books WHERE name = 'CompiledRealm'", [])
                .map_err(|e| map_sqlite_error("delete book on A", e))?;
            tx.execute(
                "DELETE FROM world_ir_triples WHERE book_name = 'CompiledRealm'",
                [],
            )
            .map_err(|e| map_sqlite_error("delete triples on A", e))?;
            tx.execute(
                "DELETE FROM world_ir_units WHERE book_name = 'CompiledRealm'",
                [],
            )
            .map_err(|e| map_sqlite_error("delete units on A", e))?;
            tx.execute(
                "DELETE FROM world_ir_entries WHERE book_name = 'CompiledRealm'",
                [],
            )
            .map_err(|e| map_sqlite_error("delete ir entries on A", e))?;
            tx.execute(
                "DELETE FROM world_ir_book_manifests WHERE book_name = 'CompiledRealm'",
                [],
            )
            .map_err(|e| map_sqlite_error("delete ir manifests on A", e))?;
            Ok(())
        })
        .unwrap();

    exec_a
        .execute(SyncJob {
            id: "ir-mirror-push-a".to_string(),
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: paired_server.server_device_id.clone(),
            },
            intent: SyncIntent::ReplicateLocalToRemote,
            execution: SyncExecutionKind::DirectPush,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Mirror,
                options: SyncOperationOptions {
                    selection: world_and_ir.clone(),
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("mirror push deleted book + IR");

    exec_b
        .execute(SyncJob {
            id: "ir-mirror-pull-b".to_string(),
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: paired_server.server_device_id,
            },
            intent: SyncIntent::PullToLocal,
            execution: SyncExecutionKind::Pull,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Mirror,
                options: SyncOperationOptions {
                    selection: world_and_ir,
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("mirror pull deleted book + IR on B");

    assert_eq!(count_ir(&lib_b), (0, 0, 0, 0));

    paired_server.handle.shutdown();
}

#[tokio::test]
async fn lt_sync_character_cards_syncs_pure_png_and_metadata_without_png_reencoding() {
    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    std::fs::create_dir_all(server_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_a_root.join("default-user/characters")).unwrap();
    std::fs::create_dir_all(device_b_root.join("default-user/characters")).unwrap();

    // Generate a real valid PNG and keep its exact raw bytes to verify zero PNG re-encoding.
    let mut png_bytes = Vec::new();
    let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([12, 34, 56, 255]));
    image::DynamicImage::ImageRgba8(img)
        .write_to(
            &mut std::io::Cursor::new(&mut png_bytes),
            image::ImageFormat::Png,
        )
        .expect("encode test PNG");

    let char_png_a = device_a_root.join("default-user/characters/Alice.png");
    std::fs::write(&char_png_a, &png_bytes).expect("write pure PNG on A");

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    let full_card_json = serde_json::json!({
        "name": "Alice",
        "description": "Synced via LT-Sync Policy v2",
        "avatar": "Alice.png",
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "data": {
            "name": "Alice",
            "description": "Synced via LT-Sync Policy v2",
            "personality": "",
            "scenario": "",
            "first_mes": "Hi!",
            "mes_example": ""
        }
    })
    .to_string();
    let shallow_json = serde_json::json!({
        "name": "Alice",
        "avatar": "Alice.png"
    })
    .to_string();

    lib_a
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO characters
                    (avatar, name, chat_stem, shallow_json, full_card_json, png_size, png_mtime_ms, png_ctime_ms, updated_at_ms, revision)
                 VALUES ('Alice.png', 'Alice', 'Alice', ?1, ?2, ?3, 18000, 18000, 18000, 1)",
                params![shallow_json, full_card_json, png_bytes.len() as i64],
            )
            .map_err(|e| map_sqlite_error("seed character on A", e))?;
            Ok(())
        })
        .unwrap();

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());

    let paired_server = spawn_paired_lt_sync_server(
        &server_root,
        "Characters LT-Sync",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let chars_sel =
        DatasetSelection::new(DATASET_POLICY_VERSION, vec!["character.cards".to_string()]);

    exec_a
        .execute(SyncJob {
            id: "chars-push-a".to_string(),
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: paired_server.server_device_id.clone(),
            },
            intent: SyncIntent::ReplicateLocalToRemote,
            execution: SyncExecutionKind::DirectPush,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Incremental,
                options: SyncOperationOptions {
                    selection: chars_sel.clone(),
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("push character.cards from A");

    // Server stores pure static PNG untouched + `.lrec.zst` metadata record pack separately.
    assert_eq!(
        std::fs::read(server_root.join("default-user/characters/Alice.png")).unwrap(),
        png_bytes,
        "character PNG must be transferred raw without re-encoding"
    );
    let meta_records = collect_relative_files(&server_root, "_lumen/records/characters");
    assert_eq!(meta_records.len(), 1, "{meta_records:?}");
    assert!(meta_records[0].ends_with(".lrec.zst"));

    exec_b
        .execute(SyncJob {
            id: "chars-pull-b".to_string(),
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: paired_server.server_device_id,
            },
            intent: SyncIntent::PullToLocal,
            execution: SyncExecutionKind::Pull,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Incremental,
                options: SyncOperationOptions {
                    selection: chars_sel,
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("pull character.cards to B");

    // Verify Device B got byte-for-byte identical pure PNG AND SQLite metadata row.
    assert_eq!(
        std::fs::read(device_b_root.join("default-user/characters/Alice.png")).unwrap(),
        png_bytes
    );
    let b_char: (String, String) = lib_b
        .with_read(|conn| {
            conn.query_row(
                "SELECT name, full_card_json FROM characters WHERE avatar = 'Alice.png'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| map_sqlite_error("read character on B", e))
        })
        .unwrap();
    assert_eq!(b_char.0, "Alice");
    assert!(b_char.1.contains("Synced via LT-Sync Policy v2"));

    paired_server.handle.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readonly_chat_projection_excludes_archive_swap_and_reopen_reads_only_new_db() {
    use std::future::{Future, poll_fn};
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::Poll;

    let temp = tempfile::tempdir().expect("tempdir");
    let live_root = temp.path().join("live");
    let replacement_root = temp.path().join("replacement");
    let scratch_old_root = temp.path().join("scratch-old");
    let scratch_new_root = temp.path().join("scratch-new");
    for dir in [
        &live_root,
        &replacement_root,
        &scratch_old_root,
        &scratch_new_root,
    ] {
        std::fs::create_dir_all(dir.join("default-user")).unwrap();
    }

    let live_lib = SqliteLibrary::open(&live_root).expect("open live DB");
    seed_sqlite_node(
        &live_lib,
        r#"{"marker":"OLD-CORE"}"#,
        r#"{"theme":"OLD"}"#,
        r#"{"api_key_openai":[]}"#,
        Some(("Alice", "story1", "integ-old", "FROM_OLD_DB", r#"{"v":1}"#)),
    );
    // Warm reader pool with a pooled reader on OLD DB before the concurrent swap.
    let _ = read_node_state(&live_lib);

    let repl_lib = SqliteLibrary::open(&replacement_root).expect("open replacement DB");
    seed_sqlite_node(
        &repl_lib,
        r#"{"marker":"NEW-CORE"}"#,
        r#"{"theme":"NEW"}"#,
        r#"{"api_key_openai":[]}"#,
        Some(("Alice", "story1", "integ-new", "FROM_NEW_DB", r#"{"v":2}"#)),
    );
    repl_lib.close_all_connections().expect("close repl DB");

    let projection = Arc::new(SqliteSyncProjection::new(Arc::clone(&live_lib)));
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let triggered = Arc::new(AtomicBool::new(false));

    let proj_handle = tokio::task::spawn_blocking({
        let projection = Arc::clone(&projection);
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        let triggered = Arc::clone(&triggered);
        move || {
            projection.project_selected(
                &|rel| {
                    if rel.starts_with("_lumen/records/chats/character/") {
                        if !triggered.swap(true, Ordering::AcqRel) {
                            entered.wait();
                            release.wait();
                        }
                        return true;
                    }
                    false
                },
                false,
            )
        }
    });

    // Wait until read-only chat projection is actively inside SQLite read lease.
    entered.wait();

    // Archive swap (`prepare_maintenance_async(true, false)`) MUST wait while projection holds read lease.
    let mut swap_fut = Box::pin(live_lib.prepare_maintenance_async(true, false));
    assert!(
        poll_fn(|cx| Poll::Ready(swap_fut.as_mut().poll(cx)))
            .await
            .is_pending(),
        "Archive swap must wait until concurrent read-only chat projection exits"
    );

    // Release projection barrier; projection finishes reading OLD DB, then archive swap proceeds.
    release.wait();
    let projected = proj_handle.await.unwrap().expect("projection ok");
    let old_chat_file = projected
        .iter()
        .find(|f| {
            f.relative_path
                .starts_with("_lumen/records/chats/character/")
                && f.relative_path.ends_with(".lrec.zst")
        })
        .expect("old chat projected");

    let scratch_old = SqliteLibrary::open(&scratch_old_root).unwrap();
    SqliteSyncProjection::new(Arc::clone(&scratch_old))
        .apply_mutations(
            &[tt_ports::sync::SyncProjectedMutation::Upsert {
                relative_path: old_chat_file.relative_path.clone(),
                bytes: old_chat_file.bytes.clone(),
                modified_ms: old_chat_file.modified_ms,
            }],
            true,
        )
        .unwrap();
    let old_msg: String = scratch_old
        .with_read(|conn| {
            conn.query_row("SELECT mes FROM chat_messages LIMIT 1", [], |r| r.get(0))
                .map_err(|e| map_sqlite_error("read old msg", e))
        })
        .unwrap();
    assert_eq!(old_msg, "FROM_OLD_DB");

    let maint_guard = swap_fut
        .await
        .expect("archive swap acquires lock after projection");
    std::fs::copy(
        replacement_root.join("_tauritavern/library.db"),
        live_root.join("_tauritavern/library.db"),
    )
    .expect("swap library.db");
    live_lib.reopen_and_verify().expect("reopen new DB");
    drop(maint_guard);

    // Every subsequent read and projection MUST see ONLY the reopened NEW DB (no stale reader).
    let state = read_node_state(&live_lib);
    assert_eq!(state.core, r#"{"marker":"NEW-CORE"}"#);
    assert_eq!(
        state.chats,
        vec![(
            "Alice".to_string(),
            "story1".to_string(),
            "FROM_NEW_DB".to_string()
        )]
    );

    let projected_after = tokio::task::spawn_blocking(move || {
        projection.project_selected(
            &|rel| rel.starts_with("_lumen/records/chats/character/"),
            false,
        )
    })
    .await
    .unwrap()
    .expect("project after swap");
    let new_chat_file = projected_after
        .iter()
        .find(|f| {
            f.relative_path
                .starts_with("_lumen/records/chats/character/")
                && f.relative_path.ends_with(".lrec.zst")
        })
        .expect("new chat projected");

    let scratch_new = SqliteLibrary::open(&scratch_new_root).unwrap();
    SqliteSyncProjection::new(Arc::clone(&scratch_new))
        .apply_mutations(
            &[tt_ports::sync::SyncProjectedMutation::Upsert {
                relative_path: new_chat_file.relative_path.clone(),
                bytes: new_chat_file.bytes.clone(),
                modified_ms: new_chat_file.modified_ms,
            }],
            true,
        )
        .unwrap();
    let new_msg: String = scratch_new
        .with_read(|conn| {
            conn.query_row("SELECT mes FROM chat_messages LIMIT 1", [], |r| r.get(0))
                .map_err(|e| map_sqlite_error("read new msg", e))
        })
        .unwrap();
    assert_eq!(new_msg, "FROM_NEW_DB");
}

pub(super) fn build_real_reconciler(
    data_root: &Path,
    library: Arc<SqliteLibrary>,
) -> crate::app::composition::adapters::ServiceCacheReconciler {
    use serde_json::json;
    use tokio::sync::Mutex;
    use tt_adapter_http::HttpClientPool;
    use tt_adapter_mcp::RmcpMcpGateway;
    use tt_adapter_media::{FileAvatarRepository, MediaAvatarImageProcessor};
    use tt_adapter_storage_core::file_system::DataDirectory;
    use tt_adapter_storage_core::{
        SqliteChatRepository, SqliteMcpServerRepository, SqliteSettingsRepository,
    };
    use tt_adapter_storage_userdata::{
        SqliteAgentRepository, SqliteCharacterRepository, SqliteWorldInfoRepository,
    };
    use tt_application::services::agent_workspace_lifecycle_service::AgentWorkspaceLifecycleService;
    use tt_application::services::character_service::CharacterService;
    use tt_application::services::chat_history_coordinator::ChatHistoryCoordinator;
    use tt_application::services::generation_runtime::GenerationRuntime;
    use tt_application::services::mcp_service::McpService;
    use tt_application::services::settings_service::SettingsService;
    use tt_domain::models::settings::{ChatBackupSettings, TauriTavernSettings};
    use tt_ports::repositories::agent_workspace_lifecycle_repository::AgentWorkspaceLifecycleRepository;

    let data_dir = DataDirectory::new(data_root.to_path_buf());
    let chat_repo = Arc::new(SqliteChatRepository::new(
        Arc::clone(&library),
        ChatBackupSettings::default(),
        Arc::default(),
        4 * 1024 * 1024,
    ));
    let char_repo = Arc::new(SqliteCharacterRepository::new(
        Arc::clone(&library),
        data_dir.characters().to_path_buf(),
        data_dir.default_user().join("user").join("images"),
        data_dir.default_avatar().to_path_buf(),
        Arc::new(MediaAvatarImageProcessor),
    ));
    let world_repo = Arc::new(SqliteWorldInfoRepository::new(
        Arc::clone(&library),
        Arc::default(),
        4 * 1024 * 1024,
    ));
    let settings_repo = Arc::new(SqliteSettingsRepository::new(
        Arc::clone(&library),
        data_dir.default_user().to_path_buf(),
        super::user_settings(json!({})),
        TauriTavernSettings::default(),
        Arc::default(),
        4 * 1024 * 1024,
    ));
    let mcp_repo = Arc::new(SqliteMcpServerRepository::new(Arc::clone(&library)));
    let http_pool = Arc::new(HttpClientPool::new("tauritavern-contract-test"));
    let agent_repo = Arc::new(SqliteAgentRepository::new(
        Arc::clone(&library),
        data_root.join("_tauritavern/agent-workspaces"),
    ));
    let lifecycle_repo: Arc<dyn AgentWorkspaceLifecycleRepository> = agent_repo;
    let lifecycle_service = Arc::new(AgentWorkspaceLifecycleService::new(
        lifecycle_repo,
        Arc::new(super::NoActiveAgentRuns),
        Arc::new(Mutex::new(())),
    ));
    let coordinator = Arc::new(ChatHistoryCoordinator::new(
        chat_repo.clone(),
        chat_repo.clone(),
    ));

    crate::app::composition::adapters::ServiceCacheReconciler {
        sqlite_library: library,
        character_service: Arc::new(CharacterService::new(
            char_repo,
            chat_repo.clone(),
            world_repo,
            lifecycle_service,
            coordinator.clone(),
        )),
        settings_service: Arc::new(SettingsService::new(
            Arc::new(FileAvatarRepository::new(
                data_dir.default_user().join("User Avatars"),
            )),
            settings_repo,
            http_pool.clone(),
            chat_repo,
            Arc::new(GenerationRuntime::new(None, false)),
        )),
        mcp_service: Arc::new(McpService::new(
            mcp_repo,
            Arc::new(RmcpMcpGateway::new(http_pool)),
            false,
        )),
        chat_history_coordinator: coordinator,
        world_compiler_service: None,
        sync_host_events: None,
    }
}

#[tokio::test]
async fn sync_job_coordinator_reconcile_preserves_retained_legacy_unverified_files_and_sqlite_chat()
{
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Semaphore;
    use tt_adapter_storage_core::sqlite::migration::{
        META_FLAT_MIGRATION_PENDING_CLEANUP, META_FLAT_MIGRATION_STATE,
        MIGRATION_STATE_CLEANUP_PENDING,
    };
    use tt_adapter_storage_userdata::sqlite_migration::run_full_flat_migration_if_needed;
    use tt_application::services::sync_job_coordinator::SyncJobCoordinator;
    use tt_contracts::sync::{SyncJobReportResult, SyncJobRequest};
    use tt_ports::sync::DataChangeReconciler;

    struct CountingReconciler {
        inner: crate::app::composition::adapters::ServiceCacheReconciler,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl DataChangeReconciler for CountingReconciler {
        async fn reconcile(&self, reason: &str) -> Result<(), DomainError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.inner.reconcile(reason).await
        }

        async fn reconcile_datasets(
            &self,
            reason: &str,
            dataset_ids: &[String],
        ) -> Result<(), DomainError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.inner.reconcile_datasets(reason, dataset_ids).await
        }
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    std::fs::create_dir_all(server_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_a_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_b_root.join("default-user")).unwrap();

    // Place valid old chat A and invalid flat file on Device B before resuming a legacy v2
    // path-only `cleanup_pending` manifest.
    let retained_valid_path = device_b_root.join("default-user/chats/Alice/c1.jsonl");
    let retained_invalid_path = device_b_root.join("default-user/chats/Bob/broken.jsonl");
    std::fs::create_dir_all(retained_valid_path.parent().unwrap()).unwrap();
    std::fs::create_dir_all(retained_invalid_path.parent().unwrap()).unwrap();
    let retained_valid_bytes =
        b"{\"chat_metadata\":{\"integrity\":\"integ-old\"}}\n{\"name\":\"Alice\",\"mes\":\"OLD_FLAT_A\"}\n";
    let retained_invalid_bytes = b"keep-me-untouched";
    std::fs::write(&retained_valid_path, retained_valid_bytes).unwrap();
    std::fs::write(&retained_invalid_path, retained_invalid_bytes).unwrap();

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    seed_sqlite_node(
        &lib_a,
        r#"{"marker":"A-settings-update"}"#,
        r#"{"theme":"A-dark"}"#,
        r#"{"api_key_openai":[{"id":"a","value":"sk-SECRET-A"}]}"#,
        Some((
            "Alice",
            "c1",
            "integ-a",
            "SHOULD_NOT_SYNC_CHAT_A",
            r#"{"from":"A"}"#,
        )),
    );
    seed_sqlite_node(
        &lib_b,
        r#"{"marker":"B-old-settings"}"#,
        r#"{"theme":"B-light"}"#,
        r#"{"api_key_openai":[{"id":"b","value":"sk-LOCAL-B"}]}"#,
        Some(("Alice", "c1", "integ-b", "NEW_SQLITE_B", r#"{"from":"B"}"#)),
    );

    let legacy_manifest = serde_json::json!([
        "default-user/chats/Alice/c1.jsonl",
        "default-user/chats/Bob/broken.jsonl",
    ])
    .to_string();
    lib_b
        .with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
                params![META_FLAT_MIGRATION_STATE, MIGRATION_STATE_CLEANUP_PENDING],
            )
            .map_err(|e| map_sqlite_error("set state", e))?;
            tx.execute(
                "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
                params![META_FLAT_MIGRATION_PENDING_CLEANUP, legacy_manifest],
            )
            .map_err(|e| map_sqlite_error("set pending", e))?;
            Ok(())
        })
        .unwrap();
    let migration_report = run_full_flat_migration_if_needed(&lib_b)
        .expect("resume legacy cleanup on B")
        .expect("report returned");
    assert_eq!(migration_report.retained_legacy_cleanup_paths.len(), 2);

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let epoch_b_before = lib_b.reopen_epoch();

    let paired_server = spawn_paired_lt_sync_server(
        &server_root,
        "Test LT-Sync",
        events.clone(),
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let settings_only =
        DatasetSelection::new(DATASET_POLICY_VERSION, vec!["settings.core".to_string()]);
    exec_a
        .execute(SyncJob {
            id: "push-settings-only".to_string(),
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: paired_server.server_device_id.clone(),
            },
            intent: SyncIntent::ReplicateLocalToRemote,
            execution: SyncExecutionKind::DirectPush,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Incremental,
                options: SyncOperationOptions {
                    selection: settings_only.clone(),
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("push settings.core from A");

    // Run Device B's pull through the REAL SyncJobCoordinator + REAL ServiceCacheReconciler.
    let reconcile_calls = Arc::new(AtomicUsize::new(0));
    let coordinator_b = SyncJobCoordinator::new(
        Arc::new(exec_b),
        Arc::new(CountingReconciler {
            inner: build_real_reconciler(&device_b_root, Arc::clone(&lib_b)),
            calls: Arc::clone(&reconcile_calls),
        }),
        events,
        Arc::new(Semaphore::new(1)),
    );
    let pull_report = coordinator_b
        .run(SyncJobRequest {
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: paired_server.server_device_id,
            },
            intent: SyncIntent::PullToLocal,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Incremental,
                options: SyncOperationOptions {
                    selection: settings_only,
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await;
    assert!(
        matches!(pull_report.result, SyncJobReportResult::Completed { .. }),
        "expected Completed sync job, got: {:?}",
        pull_report.result
    );
    assert_eq!(reconcile_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        lib_b.reopen_epoch(),
        epoch_b_before,
        "selective LT-Sync pull + reconcile must keep live SQLite connections open"
    );

    // Assert before and after full restart: selected settings updated, SQLite chat B and
    // unselected appearance/secrets untouched, both retained flat files intact byte-for-byte.
    let check_b = |lib: &SqliteLibrary| {
        let state = read_node_state(lib);
        assert!(
            state.core.contains("A-settings-update"),
            "got: {}",
            state.core
        );
        assert_eq!(state.appearance, r#"{"theme":"B-light"}"#);
        assert_eq!(
            state.secrets,
            r#"{"api_key_openai":[{"id":"b","value":"sk-LOCAL-B"}]}"#
        );
        assert_eq!(
            state.chats,
            vec![(
                "Alice".to_string(),
                "c1".to_string(),
                "NEW_SQLITE_B".to_string()
            )]
        );
        assert_eq!(
            std::fs::read(&retained_valid_path).unwrap(),
            retained_valid_bytes
        );
        assert_eq!(
            std::fs::read(&retained_invalid_path).unwrap(),
            retained_invalid_bytes
        );
    };
    check_b(&lib_b);

    drop(coordinator_b);
    lib_b.close_all_connections().unwrap();
    drop(lib_b);

    let restarted_b = SqliteLibrary::open(&device_b_root).expect("restart B");
    assert!(
        run_full_flat_migration_if_needed(&restarted_b)
            .unwrap()
            .is_none()
    );
    check_b(&restarted_b);
    drop(paired_server.handle);
}

#[tokio::test]
async fn lt_sync_first_class_mcp_and_extensions_store_sync_independently() {
    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    std::fs::create_dir_all(server_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_a_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_b_root.join("default-user")).unwrap();

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    lib_a
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms)
                 VALUES ('mcp-prod', '{\"id\":\"mcp-prod\",\"name\":\"Prod MCP\"}', '{\"tools\":[\"fetch\"]}', 5200)",
                [],
            )
            .map_err(|e| map_sqlite_error("seed mcp on A", e))?;
            tx.execute(
                "INSERT INTO extension_kv (namespace, table_name, entry_key, raw_json, updated_at_ms)
                 VALUES ('demo_ext', 'state', 'k1', '{\"hello\":\"world\"}', 5300)",
                [],
            )
            .map_err(|e| map_sqlite_error("seed ext_kv on A", e))?;
            Ok(())
        })
        .unwrap();

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let epoch_a_before = lib_a.reopen_epoch();
    let epoch_b_before = lib_b.reopen_epoch();

    // Upstream disk-backed LT-Sync Policy v2 server (`FsManifestStore`, `LayoutMode::LumenTavern`).
    let paired_server = spawn_paired_lt_sync_server(
        &server_root,
        "Upstream LT-Sync Policy v2",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    // 1. First-class `mcp` dataset (enabled in `lumentavern.default`) syncs MCP WITHOUT `extensions.store`.
    let mcp_selection = DatasetSelection::new(DATASET_POLICY_VERSION, vec!["mcp".to_string()]);
    exec_a
        .execute(SyncJob {
            id: "push-mcp".to_string(),
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: paired_server.server_device_id.clone(),
            },
            intent: SyncIntent::ReplicateLocalToRemote,
            execution: SyncExecutionKind::DirectPush,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Incremental,
                options: SyncOperationOptions {
                    selection: mcp_selection.clone(),
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("push first-class mcp dataset from A");

    let mcp_wire = collect_relative_files(&server_root, "_lumen/records/mcp");
    assert_eq!(mcp_wire.len(), 1, "{mcp_wire:?}");
    assert!(mcp_wire[0].ends_with(".lrec.zst"));
    assert!(
        collect_relative_files(&server_root, "_lumen/records/extension_kv").is_empty(),
        "first-class `mcp` sync must not transfer `extension_kv`"
    );
    assert!(
        !server_root.join("_tauritavern/extension-store").exists(),
        "first-class `mcp` must not piggyback on `_tauritavern/extension-store`"
    );

    exec_b
        .execute(SyncJob {
            id: "pull-mcp".to_string(),
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: paired_server.server_device_id.clone(),
            },
            intent: SyncIntent::PullToLocal,
            execution: SyncExecutionKind::Pull,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Incremental,
                options: SyncOperationOptions {
                    selection: mcp_selection,
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("pull first-class mcp dataset to B");

    // 2. Now sync `extensions.store` independently for `extension_kv`.
    let ext_selection =
        DatasetSelection::new(DATASET_POLICY_VERSION, vec!["extensions.store".to_string()]);
    exec_a
        .execute(SyncJob {
            id: "push-ext-store".to_string(),
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: paired_server.server_device_id.clone(),
            },
            intent: SyncIntent::ReplicateLocalToRemote,
            execution: SyncExecutionKind::DirectPush,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Incremental,
                options: SyncOperationOptions {
                    selection: ext_selection.clone(),
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("push extensions.store from A");

    exec_b
        .execute(SyncJob {
            id: "pull-ext-store".to_string(),
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: paired_server.server_device_id,
            },
            intent: SyncIntent::PullToLocal,
            execution: SyncExecutionKind::Pull,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Incremental,
                options: SyncOperationOptions {
                    selection: ext_selection,
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("pull extensions.store to B");
    assert_eq!(lib_a.reopen_epoch(), epoch_a_before);
    assert_eq!(lib_b.reopen_epoch(), epoch_b_before);

    // Verify MCP server+catalog and extension_kv both arrived cleanly on B.
    lib_b
        .with_read(|conn| {
            let mcp: (String, Option<String>) = conn
                .query_row(
                    "SELECT raw_json, catalog_json FROM mcp_servers WHERE id = 'mcp-prod'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(|e| map_sqlite_error("read B mcp", e))?;
            assert!(mcp.0.contains("Prod MCP"));
            assert_eq!(mcp.1.as_deref(), Some(r#"{"tools":["fetch"]}"#));

            let ext_kv: String = conn
                .query_row(
                    "SELECT raw_json FROM extension_kv WHERE namespace = 'demo_ext' AND table_name = 'state' AND entry_key = 'k1'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read B ext_kv", e))?;
            assert_eq!(ext_kv, r#"{"hello":"world"}"#);
            Ok(())
        })
        .unwrap();

    drop(paired_server.handle);
}

#[tokio::test]
async fn e1_end_to_end_selective_lt_sync_pull_uses_disk_staging_populates_projection_cache_and_emits_scoped_sync_applied()
 {
    use std::sync::Mutex;
    use tt_application::services::sync_job_coordinator::SyncJobCoordinator;
    use tt_contracts::sync::{SyncAppliedEvent, SyncJobReportResult, SyncJobRequest};
    use tt_ports::sync::DataChangeReconciler;

    struct RecordingSyncHostEvents {
        applied: Mutex<Vec<SyncAppliedEvent>>,
    }

    #[async_trait]
    impl SyncHostEvents for RecordingSyncHostEvents {
        fn publish_sync_job(&self, _event: SyncJobEvent) {}
        fn publish_sync_applied(&self, event: SyncAppliedEvent) {
            self.applied.lock().expect("applied lock").push(event);
        }
        fn publish_automation_status(&self, _status: SyncAutomationStatus) {}
        fn publish_automation_toast(&self, _event: SyncAutomationToastEvent) {}
        fn report_lan_server_error(&self, _message: String) {}
        fn pairing_completed(&self) {}
        async fn set_lan_discovery_enabled(&self, _enabled: bool) -> Result<(), DomainError> {
            Ok(())
        }
        fn publish_lan_devices_changed(&self, _devices: Vec<LanDiscoveredDevice>) {}
    }

    struct ScopedTestReconciler {
        events: Arc<dyn SyncHostEvents>,
    }

    #[async_trait]
    impl DataChangeReconciler for ScopedTestReconciler {
        async fn reconcile(&self, reason: &str) -> Result<(), DomainError> {
            self.events
                .publish_sync_applied(SyncAppliedEvent::from_reconcile(reason, &[], true, 1));
            Ok(())
        }

        async fn reconcile_datasets(
            &self,
            reason: &str,
            dataset_ids: &[String],
        ) -> Result<(), DomainError> {
            self.events
                .publish_sync_applied(SyncAppliedEvent::from_reconcile(
                    reason,
                    dataset_ids,
                    dataset_ids.is_empty(),
                    1,
                ));
            Ok(())
        }
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    std::fs::create_dir_all(server_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_a_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_b_root.join("default-user")).unwrap();

    let recording_events = Arc::new(RecordingSyncHostEvents {
        applied: Mutex::new(Vec::new()),
    });
    let events_trait: Arc<dyn SyncHostEvents> = recording_events.clone();
    let noop_events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);

    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    seed_sqlite_node(
        &lib_a,
        r#"{"marker":"A-core"}"#,
        r#"{"theme":"A-dark"}"#,
        r#"{"api_key_openai":[{"id":"a","value":"sk-SECRET-A"}]}"#,
        Some((
            "Alice",
            "e1-story",
            "integ-e1",
            "E1 disk-staged selective chat payload",
            r#"{"from":"E1-A"}"#,
        )),
    );
    // Also seed a world book so Device A exercises `sync_projection_meta_cache` during push scan!
    seed_world_book_and_ir(&lib_a, "E1World", false);

    seed_sqlite_node(
        &lib_b,
        r#"{"marker":"B-core-untouched"}"#,
        r#"{"theme":"B-light-untouched"}"#,
        r#"{"api_key_openai":[{"id":"b","value":"sk-SECRET-B"}]}"#,
        None,
    );

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), noop_events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events_trait.clone());

    let paired_server = spawn_paired_lt_sync_server(
        &server_root,
        "E1 LT-Sync Server",
        noop_events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let selection = DatasetSelection::new(
        DATASET_POLICY_VERSION,
        vec![
            "chat.character.history".to_string(),
            "world.info".to_string(),
        ],
    );

    // 1. Device A pushes `chat.character.history` + `world.info`; verify E1-A cache populated!
    exec_a
        .execute(SyncJob {
            id: "e1-push".to_string(),
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: paired_server.server_device_id.clone(),
            },
            intent: SyncIntent::ReplicateLocalToRemote,
            execution: SyncExecutionKind::DirectPush,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Incremental,
                options: SyncOperationOptions {
                    selection: selection.clone(),
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("E1 push succeeds");

    let cached_world_rows: i64 = lib_a
        .with_read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM sync_projection_meta_cache WHERE domain = 'world_book' AND scope_key = 'E1World'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("check E1-A world cache row", e))
        })
        .unwrap();
    assert_eq!(
        cached_world_rows, 1,
        "push scan must backfill sync_projection_meta_cache for E1World"
    );

    // 2. Device B pulls through the real `SyncJobCoordinator` so E1-B (disk staging) AND
    // E1-C (`reconcile_datasets` -> `publish_sync_applied`) run end-to-end!
    let coordinator = SyncJobCoordinator::new(
        Arc::new(exec_b),
        Arc::new(ScopedTestReconciler {
            events: events_trait.clone(),
        }),
        events_trait,
        Arc::new(tokio::sync::Semaphore::new(1)),
    );

    let report = coordinator
        .run(SyncJobRequest {
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: paired_server.server_device_id,
            },
            intent: SyncIntent::PullToLocal,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode: SyncMode::Incremental,
                options: SyncOperationOptions {
                    selection,
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await;
    assert!(
        matches!(report.result, SyncJobReportResult::Completed { .. }),
        "{report:?}"
    );

    // Verify E1-B left zero residual `sync-pull-*` staging directories on Device B.
    let staging_root = device_b_root.join("_tauritavern").join(".staging");
    assert!(
        !staging_root.exists()
            || std::fs::read_dir(&staging_root)
                .map(|mut it| it.next().is_none())
                .unwrap_or(false),
        "E1-B disk staging directory must be cleaned up after pull commit"
    );

    // Verify E1-C emitted exactly one `sync:applied` event with exact scoped datasets!
    let applied_events = recording_events.applied.lock().unwrap().clone();
    assert_eq!(applied_events.len(), 1, "{applied_events:?}");
    let ev = &applied_events[0];
    assert_eq!(ev.reason, "tt_sync_pull");
    assert!(!ev.all_datasets);
    assert_eq!(
        ev.dataset_ids,
        vec![
            "chat.character.history".to_string(),
            "world.info".to_string(),
        ]
    );
    assert_eq!(
        ev.scopes,
        vec![
            "chats".to_string(),
            "settings".to_string(),
            "world_info".to_string(),
        ]
    );

    // Verify Device B received chat + world book while preserving local settings & secrets.
    let snap_b = read_node_state(&lib_b);
    assert!(snap_b.core.contains("B-core-untouched"));
    assert!(snap_b.secrets.contains("sk-SECRET-B"));
    assert_eq!(snap_b.chats.len(), 1);
    assert_eq!(snap_b.chats[0].2, "E1 disk-staged selective chat payload");
    let world_count_b: i64 = lib_b
        .with_read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM world_books WHERE name = 'E1World'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("count E1World on B", e))
        })
        .unwrap();
    assert_eq!(world_count_b, 1);

    drop(paired_server.handle);
}

// =========================================================================
// Codex R2 End-to-End Acceptance Suite (Scenarios 1..11)
// =========================================================================

#[allow(clippy::too_many_arguments, clippy::result_large_err)]
async fn run_lt_sync_job(
    executor: &InfrastructureSyncJobExecutor,
    job_id: &str,
    server_device_id: &DeviceId,
    intent: SyncIntent,
    execution: SyncExecutionKind,
    mode: SyncMode,
    overwrite_policy: OverwritePolicy,
    selection: DatasetSelection,
) -> Result<tt_contracts::sync::SyncExecutionReport, tt_contracts::sync::SyncExecutionFailure> {
    executor
        .execute(SyncJob {
            id: job_id.to_string(),
            endpoint: SyncEndpointRef::RemoteServer {
                server_device_id: server_device_id.clone(),
            },
            intent,
            execution,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::Transfer {
                mode,
                options: SyncOperationOptions {
                    selection,
                    overwrite_policy,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
}

fn encode_test_png(rgba: [u8; 4]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let img = image::RgbaImage::from_pixel(2, 2, image::Rgba(rgba));
    image::DynamicImage::ImageRgba8(img)
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .expect("encode test PNG");
    bytes
}

fn seed_full_terminal_chat_run(
    lib: &SqliteLibrary,
    workspace_key: &str,
    run_id: &str,
    task_id: &str,
    updated_at_ms: i64,
) {
    lib.with_tx(|tx| {
        tx.execute(
            "INSERT OR REPLACE INTO agent_runs (
                run_id, scope_kind, scope_id, session_id, status,
                created_at_ms, updated_at_ms, raw_json, summary_json,
                checkpoint_json, manifest_json, input_prompt_json,
                input_profile_json, input_persist_json
             ) VALUES (
                ?1, 'chat', ?2, NULL, 'completed',
                ?3, ?3, '{\"run\":true}', '{\"summary\":\"done\"}',
                '{\"checkpointStep\":3}', '{\"manifestVersion\":1}', '{\"prompt\":\"keep-context\"}',
                '{\"profile\":\"default\"}', '{\"persist\":true}'
             )",
            params![run_id, workspace_key, updated_at_ms],
        )
        .map_err(|e| map_sqlite_error("seed agent_runs", e))?;
        tx.execute(
            "INSERT OR REPLACE INTO agent_run_events (run_id, seq, invocation_id, raw_json)
             VALUES (?1, 1, 'inv-1', '{\"event\":\"started\"}')",
            params![run_id],
        )
        .map_err(|e| map_sqlite_error("seed agent_run_events", e))?;
        tx.execute(
            "INSERT OR REPLACE INTO agent_run_invocations (run_id, invocation_id, raw_json)
             VALUES (?1, 'inv-1', '{\"tool\":\"search\"}')",
            params![run_id],
        )
        .map_err(|e| map_sqlite_error("seed agent_run_invocations", e))?;
        tx.execute(
            "INSERT OR REPLACE INTO agent_run_tasks (run_id, task_id, raw_json)
             VALUES (?1, ?2, '{\"status\":\"done\"}')",
            params![run_id, task_id],
        )
        .map_err(|e| map_sqlite_error("seed agent_run_tasks", e))?;
        Ok(())
    })
    .expect("seed terminal chat run");
}

#[tokio::test]
async fn r2_default_mirror_delete_agent_run_journal_preserves_unselected_context_tasks_checkpoints()
{
    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    std::fs::create_dir_all(server_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_a_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_b_root.join("default-user")).unwrap();

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    // Device A has no runs; Device B has a full terminal run with journal + context + tasks + checkpoint.
    seed_full_terminal_chat_run(&lib_b, "ws-mirror-1", "run-mirror-1", "task-keep-1", 20_000);

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let server = spawn_paired_lt_sync_server(
        &server_root,
        "R2-1 Agent Mirror",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let default_sel = lumen_tavern_default_selection();
    assert!(
        default_sel
            .dataset_ids
            .iter()
            .any(|id| id == "agent.run_journal")
    );
    assert!(
        !default_sel
            .dataset_ids
            .iter()
            .any(|id| id == "agent.run_context")
    );
    assert!(!default_sel.dataset_ids.iter().any(|id| id == "agent.tasks"));
    assert!(
        !default_sel
            .dataset_ids
            .iter()
            .any(|id| id == "agent.checkpoints")
    );

    // Push empty A with default selection, then Mirror-pull onto B with default selection.
    run_lt_sync_job(
        &exec_a,
        "r2-1-push-a",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Mirror,
        OverwritePolicy::Exact,
        default_sel.clone(),
    )
    .await
    .expect("push default from A");

    let pull = run_lt_sync_job(
        &exec_b,
        "r2-1-mirror-pull-b",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Mirror,
        OverwritePolicy::Exact,
        default_sel,
    )
    .await
    .expect("mirror pull default on B");
    assert!(
        matches!(pull.outcome, SyncJobOutcome::Completed { .. }),
        "{pull:?}"
    );

    // Journal events are deleted, while parent row survives as detached stub preserving
    // unselected context, invocations, tasks, and checkpoint!
    lib_b
        .with_read(|conn| {
            let events_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM agent_run_events WHERE run_id = 'run-mirror-1'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("count events", e))?;
            assert_eq!(events_count, 0, "Mirror delete of agent.run_journal must clear events");

            let (status, manifest, prompt, checkpoint): (
                String,
                Option<String>,
                Option<String>,
                Option<String>,
            ) = conn
                .query_row(
                    "SELECT status, manifest_json, input_prompt_json, checkpoint_json
                     FROM agent_runs WHERE run_id = 'run-mirror-1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .map_err(|e| map_sqlite_error("read preserved run stub", e))?;
            assert_eq!(status, "detached_stub");
            assert_eq!(manifest.as_deref(), Some(r#"{"manifestVersion":1}"#));
            assert_eq!(prompt.as_deref(), Some(r#"{"prompt":"keep-context"}"#));
            assert_eq!(checkpoint.as_deref(), Some(r#"{"checkpointStep":3}"#));

            let inv_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM agent_run_invocations WHERE run_id = 'run-mirror-1'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("count invocations", e))?;
            assert_eq!(inv_count, 1, "unselected agent.run_context invocations must survive");

            let task_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM agent_run_tasks WHERE run_id = 'run-mirror-1' AND task_id = 'task-keep-1'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("count tasks", e))?;
            assert_eq!(task_count, 1, "unselected agent.tasks must survive");
            Ok(())
        })
        .unwrap();

    server.handle.shutdown();
}

#[tokio::test]
async fn r2_lt_sync_fs_server_round_trips_disk_agent_workspace_files_without_run_json() {
    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    std::fs::create_dir_all(server_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_a_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_b_root.join("default-user")).unwrap();

    let persist_rel =
        "_tauritavern/agent-workspaces/chats/ws-disk/runs/run-disk-1/persist/memory.md";
    let output_rel = "_tauritavern/agent-workspaces/chats/ws-disk/runs/run-disk-1/output/report.md";
    for (rel, body) in [
        (
            persist_rel,
            b"# Persistent Agent Memory\nKeep me!".as_slice(),
        ),
        (output_rel, b"# Final Agent Output\nResult 42".as_slice()),
    ] {
        let full = device_a_root.join(rel);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(&full, body).unwrap();
    }
    // Crucially: NO `run.json` exists anywhere on Device A.
    assert!(
        !device_a_root
            .join("_tauritavern/agent-workspaces/chats/ws-disk/runs/run-disk-1/run.json")
            .exists()
    );

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");
    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());

    let server = spawn_paired_lt_sync_server(
        &server_root,
        "R2-2 Agent Disk Files",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let sel = DatasetSelection::new(
        DATASET_POLICY_VERSION,
        vec![
            "agent.run_workspace_projection".to_string(),
            "agent.workspace_outputs".to_string(),
        ],
    );

    let push = run_lt_sync_job(
        &exec_a,
        "r2-2-push",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        sel.clone(),
    )
    .await
    .expect("push disk agent workspace files without run.json");
    assert!(
        matches!(push.outcome, SyncJobOutcome::Completed { ref summary } if summary.files_total == 2),
        "{push:?}"
    );
    assert!(server_root.join(persist_rel).is_file());
    assert!(server_root.join(output_rel).is_file());

    let pull = run_lt_sync_job(
        &exec_b,
        "r2-2-pull",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        sel,
    )
    .await
    .expect("pull disk agent workspace files without run.json");
    assert!(
        matches!(pull.outcome, SyncJobOutcome::Completed { ref summary } if summary.files_total == 2),
        "{pull:?}"
    );

    assert_eq!(
        std::fs::read(device_b_root.join(persist_rel)).unwrap(),
        b"# Persistent Agent Memory\nKeep me!"
    );
    assert_eq!(
        std::fs::read(device_b_root.join(output_rel)).unwrap(),
        b"# Final Agent Output\nResult 42"
    );

    server.handle.shutdown();
}

#[tokio::test]
async fn r2_world_compiler_ir_incremental_update_on_book_b_preserves_a_to_b_dependency() {
    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    std::fs::create_dir_all(server_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_a_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_b_root.join("default-user")).unwrap();

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    seed_world_book_and_ir(&lib_a, "BookA", true);
    seed_world_book_and_ir(&lib_a, "BookB", true);
    lib_a
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO world_ir_dependencies (
                    source_book, source_uid, source_unit_id,
                    target_book, target_uid, target_unit_id,
                    scope_hash, relation, polarity, confidence,
                    activation_confidence, activation_condition,
                    resolution_source, matched_mention
                 ) VALUES (
                    'BookA', 0, 'BookA:0:u1',
                    'BookB', 0, 'BookB:0:u1',
                    'scope-ab', 'references', 'positive', 0.95,
                    0.90, '', 'exact_alias', 'BookB'
                 )",
                [],
            )
            .map_err(|e| map_sqlite_error("seed A->B dependency", e))?;
            Ok(())
        })
        .unwrap();

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let server = spawn_paired_lt_sync_server(
        &server_root,
        "R2-3 Cross-Book IR Dep",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let world_and_ir = DatasetSelection::new(
        DATASET_POLICY_VERSION,
        vec!["world.info".to_string(), "world.compiler_ir".to_string()],
    );
    let ir_only = DatasetSelection::new(
        DATASET_POLICY_VERSION,
        vec!["world.compiler_ir".to_string()],
    );

    // 1. Initial sync of BookA + BookB (books & IR) to B.
    run_lt_sync_job(
        &exec_a,
        "r2-3-push-1",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        world_and_ir.clone(),
    )
    .await
    .expect("initial push");
    run_lt_sync_job(
        &exec_b,
        "r2-3-pull-1",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        world_and_ir,
    )
    .await
    .expect("initial pull");

    let count_ab_dep = |lib: &SqliteLibrary| -> i64 {
        lib.with_read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM world_ir_dependencies
                 WHERE source_book = 'BookA' AND target_book = 'BookB'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("count A->B dep", e))
        })
        .unwrap()
    };
    assert_eq!(
        count_ab_dep(&lib_b),
        1,
        "initial sync must populate A->B dependency"
    );

    // 2. Incrementally update ONLY BookB's IR on Device A.
    lib_a
        .with_tx(|tx| {
            tx.execute(
                "UPDATE world_ir_book_manifests
                 SET domain_summary = 'Updated BookB summary v2', updated_at_ms = 25000
                 WHERE book_name = 'BookB'",
                [],
            )
            .map_err(|e| map_sqlite_error("update BookB IR manifest", e))?;
            Ok(())
        })
        .unwrap();

    let push2 = run_lt_sync_job(
        &exec_a,
        "r2-3-push-2",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        ir_only.clone(),
    )
    .await
    .expect("incremental IR push");
    assert!(
        matches!(push2.outcome, SyncJobOutcome::Completed { ref summary } if summary.files_total == 1),
        "only BookB IR should transfer: {push2:?}"
    );

    let pull2 = run_lt_sync_job(
        &exec_b,
        "r2-3-pull-2",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        ir_only,
    )
    .await
    .expect("incremental IR pull");
    assert!(
        matches!(pull2.outcome, SyncJobOutcome::Completed { ref summary } if summary.files_total == 1),
        "only BookB IR should be applied on B: {pull2:?}"
    );

    let book_b_summary: String = lib_b
        .with_read(|conn| {
            conn.query_row(
                "SELECT domain_summary FROM world_ir_book_manifests WHERE book_name = 'BookB'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("read BookB summary", e))
        })
        .unwrap();
    assert_eq!(book_b_summary, "Updated BookB summary v2");
    assert_eq!(
        count_ab_dep(&lib_b),
        1,
        "updating BookB's IR incrementally MUST preserve BookA -> BookB dependency"
    );

    server.handle.shutdown();
}

#[tokio::test]
async fn r2_world_compiler_ir_remaps_remote_revision_to_local_watermark_and_compiler_reuses_it() {
    use tt_adapter_storage_userdata::{SqliteWorldCompilerRepository, SqliteWorldInfoRepository};
    use tt_application::services::world_compiler_service::{
        CompileBooksOptions, WorldCompilerService,
    };
    use tt_ports::repositories::world_compiler_repository::WorldCompilerRepository;

    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    std::fs::create_dir_all(server_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_a_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_b_root.join("default-user")).unwrap();

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    // Seed RemapRealm on Device A with revision = 42, then compile it with real WorldCompilerService!
    let content = "The Northern Citadel stands atop Mount Valen and guards the Silver Pass.";
    let content_sha = sha256_hex(content.as_bytes());
    lib_a
        .with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO world_books
                    (name, display_name, book_meta_raw, entry_key_order_json, entry_count, revision, updated_at_ms)
                 VALUES ('RemapRealm', 'RemapRealm', '{}', '[\"0\"]', 1, 42, 15000)",
                [],
            )
            .map_err(|e| map_sqlite_error("seed RemapRealm book", e))?;
            tx.execute(
                "INSERT OR REPLACE INTO world_entries
                    (book_name, entry_key, uid, display_order, comment, content, content_sha256,
                     keys_json, keys_text, updated_at_ms)
                 VALUES ('RemapRealm', '0', 0, 100, 'Northern Citadel', ?1, ?2, '[\"Citadel\"]', 'Citadel', 15000)",
                params![content, content_sha],
            )
            .map_err(|e| map_sqlite_error("seed RemapRealm entry", e))?;
            Ok(())
        })
        .unwrap();

    let compiler_a = WorldCompilerService::new(
        Arc::new(SqliteWorldInfoRepository::new(
            Arc::clone(&lib_a),
            Arc::default(),
            4 * 1024 * 1024,
        )),
        Arc::new(SqliteWorldCompilerRepository::new(Arc::clone(&lib_a))),
    );
    let compile_a = compiler_a
        .compile_books(
            &["RemapRealm".to_string()],
            &CompileBooksOptions {
                sync_unit_vectors: false,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("compile RemapRealm on A");
    assert_eq!(compile_a.entries_compiled_local, 1);

    // Also populate a scope view on A at revision 42 to verify scope_views remapping too.
    lib_a
        .with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO world_ir_book_scope_views
                    (book_name, scope_hash, book_revision, graph_generation, graph_fingerprint,
                     scope_books_json, vector_linked_model_profile, completed_at_ms, last_used_at_ms)
                 VALUES ('RemapRealm', 'scope-remap', 42, 1, 'fp-42', '[\"RemapRealm\"]', '', 16000, 16000)",
                [],
            )
            .map_err(|e| map_sqlite_error("seed scope view on A", e))?;
            Ok(())
        })
        .unwrap();

    // Advance Device B's local world_books revision watermark far past 42 (e.g. 120).
    lib_b
        .with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO world_books
                    (name, display_name, book_meta_raw, entry_key_order_json, entry_count, revision, updated_at_ms)
                 VALUES ('LocalOther', 'LocalOther', '{}', '[]', 0, 120, 10000)",
                [],
            )
            .map_err(|e| map_sqlite_error("seed LocalOther on B", e))?;
            Ok(())
        })
        .unwrap();

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let server = spawn_paired_lt_sync_server(
        &server_root,
        "R2-4 Revision Remap",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let world_and_ir = DatasetSelection::new(
        DATASET_POLICY_VERSION,
        vec!["world.info".to_string(), "world.compiler_ir".to_string()],
    );
    run_lt_sync_job(
        &exec_a,
        "r2-4-push",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        world_and_ir.clone(),
    )
    .await
    .expect("push RemapRealm + IR");
    run_lt_sync_job(
        &exec_b,
        "r2-4-pull",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        world_and_ir,
    )
    .await
    .expect("pull RemapRealm + IR");

    let (local_rev, manifest_rev, graph_rev, scope_rev): (i64, i64, Option<i64>, i64) = lib_b
        .with_read(|conn| {
            let local_rev: i64 = conn
                .query_row(
                    "SELECT revision FROM world_books WHERE name = 'RemapRealm'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read local world_books.revision", e))?;
            let manifest_rev: i64 = conn
                .query_row(
                    "SELECT book_revision FROM world_ir_book_manifests WHERE book_name = 'RemapRealm'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read manifest book_revision", e))?;
            let graph_rev: Option<i64> = conn
                .query_row(
                    "SELECT book_revision FROM world_ir_book_graph_state WHERE book_name = 'RemapRealm'",
                    [],
                    |r| r.get(0),
                )
                .ok();
            let scope_rev: i64 = conn
                .query_row(
                    "SELECT book_revision FROM world_ir_book_scope_views
                     WHERE book_name = 'RemapRealm' AND scope_hash = 'scope-remap'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read scope view book_revision", e))?;
            Ok((local_rev, manifest_rev, graph_rev, scope_rev))
        })
        .unwrap();

    assert_ne!(
        local_rev, 42,
        "local revision on B must differ from remote 42"
    );
    assert_eq!(
        manifest_rev, local_rev,
        "manifest book_revision must remap to local revision"
    );
    if let Some(g_rev) = graph_rev {
        assert_eq!(
            g_rev, local_rev,
            "graph_state book_revision must remap to local revision"
        );
    }
    assert_eq!(
        scope_rev, local_rev,
        "scope_view book_revision must remap to local revision"
    );

    // Verify real WorldCompilerRepository + WorldCompilerService recognize synced IR as reusable!
    let compiler_repo_b = Arc::new(SqliteWorldCompilerRepository::new(Arc::clone(&lib_b)));
    let manifests_b = compiler_repo_b
        .list_book_manifests(&["RemapRealm".to_string()])
        .await
        .expect("list manifests on B");
    assert_eq!(manifests_b.len(), 1);
    assert_eq!(manifests_b[0].book_revision, local_rev);

    let compiler_b = WorldCompilerService::new(
        Arc::new(SqliteWorldInfoRepository::new(
            Arc::clone(&lib_b),
            Arc::default(),
            4 * 1024 * 1024,
        )),
        compiler_repo_b,
    );
    let reuse_report = compiler_b
        .compile_books(
            &["RemapRealm".to_string()],
            &CompileBooksOptions {
                sync_unit_vectors: false,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("WorldCompilerService reuse check on B");
    assert_eq!(
        reuse_report.entries_skipped_cached, 1,
        "synced IR must be recognized as fresh/reusable without recompiling: {reuse_report:?}"
    );
    assert_eq!(reuse_report.entries_compiled_local, 0);

    server.handle.shutdown();
}

#[tokio::test]
async fn r2_prefer_newer_retains_newer_local_world_book_and_skips_mismatched_remote_ir() {
    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    std::fs::create_dir_all(server_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_a_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_b_root.join("default-user")).unwrap();

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    let seed_custom = |lib: &SqliteLibrary,
                       content: &str,
                       book_ts: i64,
                       core_card: &str,
                       ir_ts: i64| {
        let content_sha = sha256_hex(content.as_bytes());
        lib.with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO world_books
                    (name, display_name, book_meta_raw, entry_key_order_json, entry_count, revision, updated_at_ms)
                 VALUES ('DuelRealm', 'DuelRealm', '{}', '[\"0\"]', 1, 1, ?1)",
                params![book_ts],
            )
            .map_err(|e| map_sqlite_error("seed DuelRealm book", e))?;
            tx.execute(
                "INSERT OR REPLACE INTO world_entries
                    (book_name, entry_key, uid, display_order, comment, content, content_sha256,
                     keys_json, keys_text, updated_at_ms)
                 VALUES ('DuelRealm', '0', 0, 100, 'Entry', ?1, ?2, '[\"duel\"]', 'duel', ?3)",
                params![content, content_sha, book_ts],
            )
            .map_err(|e| map_sqlite_error("seed DuelRealm entry", e))?;
            tx.execute(
                "INSERT OR REPLACE INTO world_ir_book_manifests
                    (book_name, book_revision, book_role, domain_summary, skill_slots_json,
                     entity_count, compiled_entry_count, updated_at_ms)
                 VALUES ('DuelRealm', 1, 'setting', ?1, '[]', 1, 1, ?2)",
                params![core_card, ir_ts],
            )
            .map_err(|e| map_sqlite_error("seed DuelRealm manifest", e))?;
            tx.execute(
                "INSERT OR REPLACE INTO world_ir_entries
                    (book_name, uid, content_sha256, input_fingerprint, ir_version, role_kind,
                     audience, compiler_mode, core_card, compiled_at_ms)
                 VALUES ('DuelRealm', 0, ?1, 'fp-duel', 2, 'lore', 'all', 'structured', ?2, ?3)",
                params![content_sha, core_card, ir_ts],
            )
            .map_err(|e| map_sqlite_error("seed DuelRealm ir entry", e))?;
            Ok(())
        })
        .unwrap();
    };

    // Device A has OLDER book (10_000) but NEWER IR timestamp (90_000) so PreferNewer pulls A's IR!
    seed_custom(
        &lib_a,
        "Stale A lore content",
        10_000,
        "STALE_A_IR_CARD",
        90_000,
    );
    // Device B has NEWER book (50_000) and matching local IR (55_000).
    seed_custom(
        &lib_b,
        "Fresh B lore content",
        50_000,
        "FRESH_B_IR_CARD",
        55_000,
    );

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let server = spawn_paired_lt_sync_server(
        &server_root,
        "R2-5 PreferNewer IR Fingerprint",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let world_and_ir = DatasetSelection::new(
        DATASET_POLICY_VERSION,
        vec!["world.info".to_string(), "world.compiler_ir".to_string()],
    );
    run_lt_sync_job(
        &exec_a,
        "r2-5-push",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        world_and_ir.clone(),
    )
    .await
    .expect("push from A");

    run_lt_sync_job(
        &exec_b,
        "r2-5-pull-prefer-newer",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::PreferNewer,
        world_and_ir,
    )
    .await
    .expect("prefer-newer pull on B");

    let (b_content, b_card): (String, String) = lib_b
        .with_read(|conn| {
            let content: String = conn
                .query_row(
                    "SELECT content FROM world_entries WHERE book_name = 'DuelRealm' AND uid = 0",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read B content", e))?;
            let card: String = conn
                .query_row(
                    "SELECT core_card FROM world_ir_entries WHERE book_name = 'DuelRealm' AND uid = 0",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read B IR card", e))?;
            Ok((content, card))
        })
        .unwrap();
    assert_eq!(
        b_content, "Fresh B lore content",
        "PreferNewer must keep newer local world book"
    );
    assert_eq!(
        b_card, "FRESH_B_IR_CARD",
        "mismatched remote IR must be skipped/rejected so valid local IR is preserved"
    );

    server.handle.shutdown();
}

#[tokio::test]
async fn r2_character_png_and_corrupt_lrec_rolls_back_sqlite_and_leaves_target_png_untouched() {
    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    std::fs::create_dir_all(server_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_a_root.join("default-user/characters")).unwrap();
    std::fs::create_dir_all(device_b_root.join("default-user/characters")).unwrap();

    let png_a = encode_test_png([200, 10, 10, 255]);
    let png_b = encode_test_png([10, 200, 10, 255]);
    assert_ne!(png_a, png_b);
    std::fs::write(
        device_a_root.join("default-user/characters/Alice.png"),
        &png_a,
    )
    .unwrap();
    std::fs::write(
        device_b_root.join("default-user/characters/Alice.png"),
        &png_b,
    )
    .unwrap();

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    let seed_char = |lib: &SqliteLibrary, name: &str, size: usize, ts: i64| {
        let full = serde_json::json!({
            "name": name,
            "avatar": "Alice.png",
            "spec": "chara_card_v2",
            "spec_version": "2.0",
            "data": { "name": name }
        })
        .to_string();
        let shallow = serde_json::json!({ "name": name, "avatar": "Alice.png" }).to_string();
        lib.with_tx(|tx| {
            tx.execute(
                "INSERT INTO characters
                    (avatar, name, chat_stem, shallow_json, full_card_json,
                     png_size, png_mtime_ms, png_ctime_ms, updated_at_ms, revision)
                 VALUES ('Alice.png', ?1, 'Alice', ?2, ?3, ?4, ?5, ?5, ?5, 1)",
                params![name, shallow, full, size as i64, ts],
            )
            .map_err(|e| map_sqlite_error("seed character", e))?;
            Ok(())
        })
        .unwrap();
    };
    seed_char(&lib_a, "Alice Remote", png_a.len(), 30_000);
    seed_char(&lib_b, "Alice Local", png_b.len(), 10_000);

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let server = spawn_paired_lt_sync_server(
        &server_root,
        "R2-6 Atomic Character PNG Rollback",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let chars_sel =
        DatasetSelection::new(DATASET_POLICY_VERSION, vec!["character.cards".to_string()]);
    run_lt_sync_job(
        &exec_a,
        "r2-6-push-a",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        chars_sel.clone(),
    )
    .await
    .expect("push character from A");

    // Corrupt the character LREC on the server while keeping the valid remote PNG intact!
    let char_lrecs = collect_relative_files(&server_root, "_lumen/records/characters");
    assert_eq!(char_lrecs.len(), 1, "{char_lrecs:?}");
    std::fs::write(server_root.join(&char_lrecs[0]), b"CORRUPT_LREC_PAYLOAD").unwrap();

    let pull_res = run_lt_sync_job(
        &exec_b,
        "r2-6-pull-corrupt",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        chars_sel,
    )
    .await;
    let failed = match pull_res {
        Err(_) => true,
        Ok(report) => !matches!(report.outcome, SyncJobOutcome::Completed { .. }),
    };
    assert!(
        failed,
        "corrupt LREC in character batch must fail pull atomically"
    );

    // SQLite row AND target disk PNG MUST BOTH remain completely untouched!
    let b_name: String = lib_b
        .with_read(|conn| {
            conn.query_row(
                "SELECT name FROM characters WHERE avatar = 'Alice.png'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("read B character name", e))
        })
        .unwrap();
    assert_eq!(
        b_name, "Alice Local",
        "SQLite must roll back on corrupt LREC"
    );
    assert_eq!(
        std::fs::read(device_b_root.join("default-user/characters/Alice.png")).unwrap(),
        png_b,
        "target character disk PNG must remain untouched when batch fails (zero half-write)"
    );

    server.handle.shutdown();
}

#[tokio::test]
async fn r2_default_mcp_sync_strips_auth_headers_and_secrets_api_keys_opts_in_header_transfer() {
    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    let inspect_root = temp.path().join("wire-inspect");
    for dir in [&server_root, &device_a_root, &device_b_root, &inspect_root] {
        std::fs::create_dir_all(dir.join("default-user")).unwrap();
    }

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");
    let lib_inspect = SqliteLibrary::open(&inspect_root).expect("open inspect");

    let mcp_a = serde_json::json!({
        "schemaVersion": 1,
        "kind": "mcp.registration",
        "id": "mcp-auth",
        "displayName": "Auth MCP From A",
        "endpoint": "https://mcp.example.com/sse",
        "headers": {
            "Authorization": "Bearer sk-A-SUPER-SECRET",
            "X-Custom-Token": "tok-a-secret"
        },
        "protocolVersion": "auto",
        "state": "paused"
    })
    .to_string();
    let mcp_b = serde_json::json!({
        "schemaVersion": 1,
        "kind": "mcp.registration",
        "id": "mcp-auth",
        "displayName": "Old MCP On B",
        "endpoint": "https://mcp.example.com/sse",
        "headers": {
            "Authorization": "Bearer sk-B-LOCAL-KEEP"
        },
        "protocolVersion": "auto",
        "state": "paused"
    })
    .to_string();

    lib_a
        .with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO secrets (id, raw_json, updated_at_ms)
                 VALUES (1, '{\"api_key_openai\":[{\"id\":\"a\",\"value\":\"sk-a\"}]}', 20000)",
                [],
            )
            .map_err(|e| map_sqlite_error("seed secrets A", e))?;
            tx.execute(
                "INSERT INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms)
                 VALUES ('mcp-auth', ?1, '{\"tools\":[\"fetch\"]}', 20000)",
                params![mcp_a],
            )
            .map_err(|e| map_sqlite_error("seed mcp A", e))?;
            Ok(())
        })
        .unwrap();
    lib_b
        .with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO secrets (id, raw_json, updated_at_ms)
                 VALUES (1, '{\"api_key_openai\":[{\"id\":\"b\",\"value\":\"sk-b\"}]}', 10000)",
                [],
            )
            .map_err(|e| map_sqlite_error("seed secrets B", e))?;
            tx.execute(
                "INSERT INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms)
                 VALUES ('mcp-auth', ?1, NULL, 10000)",
                params![mcp_b],
            )
            .map_err(|e| map_sqlite_error("seed mcp B", e))?;
            Ok(())
        })
        .unwrap();

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let server = spawn_paired_lt_sync_server(
        &server_root,
        "R2-7 MCP Auth Header Stripping",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    // 1. Default MCP sync (WITHOUT secrets.api_keys): wire payload MUST have ZERO auth headers,
    // and Device B MUST preserve its own local Authorization header!
    let mcp_only = DatasetSelection::new(DATASET_POLICY_VERSION, vec!["mcp".to_string()]);
    run_lt_sync_job(
        &exec_a,
        "r2-7-push-mcp-only",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        mcp_only.clone(),
    )
    .await
    .expect("push mcp without secrets");

    let mcp_wire_files = collect_relative_files(&server_root, "_lumen/records/mcp");
    assert_eq!(mcp_wire_files.len(), 1, "{mcp_wire_files:?}");
    let wire_bytes = std::fs::read(server_root.join(&mcp_wire_files[0])).unwrap();
    assert!(
        !wire_bytes
            .windows(b"sk-A-SUPER-SECRET".len())
            .any(|w| w == b"sk-A-SUPER-SECRET"),
        "raw wire bytes must not contain MCP auth secret"
    );

    // Decode exact wire LREC by applying it onto an empty inspection DB.
    SqliteSyncProjection::new(Arc::clone(&lib_inspect))
        .apply_mutations(
            &[tt_ports::sync::SyncProjectedMutation::Upsert {
                relative_path: mcp_wire_files[0].clone(),
                bytes: wire_bytes,
                modified_ms: 20_000,
            }],
            true,
        )
        .expect("apply wire MCP LREC to inspection DB");
    let wire_decoded: serde_json::Value = lib_inspect
        .with_read(|conn| {
            let raw: String = conn
                .query_row(
                    "SELECT raw_json FROM mcp_servers WHERE id = 'mcp-auth'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read wire decoded mcp", e))?;
            Ok(serde_json::from_str(&raw).unwrap())
        })
        .unwrap();
    assert_eq!(wire_decoded["displayName"], "Auth MCP From A");
    assert!(
        wire_decoded.get("headers").is_none()
            || wire_decoded["headers"]
                .as_object()
                .is_some_and(|m| m.is_empty()),
        "transmitted _lumen/records/mcp/*.lrec.zst MUST contain zero auth headers; got {wire_decoded}"
    );

    run_lt_sync_job(
        &exec_b,
        "r2-7-pull-mcp-only",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        mcp_only,
    )
    .await
    .expect("pull mcp without secrets");

    let b_after_default: serde_json::Value = lib_b
        .with_read(|conn| {
            let raw: String = conn
                .query_row(
                    "SELECT raw_json FROM mcp_servers WHERE id = 'mcp-auth'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read B mcp after default sync", e))?;
            Ok(serde_json::from_str(&raw).unwrap())
        })
        .unwrap();
    assert_eq!(b_after_default["displayName"], "Auth MCP From A");
    assert_eq!(
        b_after_default["headers"]["Authorization"], "Bearer sk-B-LOCAL-KEEP",
        "target MUST preserve its own local MCP auth headers during default sync"
    );

    // 2. Opt-in sync with `secrets.api_keys` explicitly selected transfers MCP auth headers!
    let mcp_with_secrets = DatasetSelection::new(
        DATASET_POLICY_VERSION,
        vec!["mcp".to_string(), "secrets.api_keys".to_string()],
    );
    run_lt_sync_job(
        &exec_a,
        "r2-7-push-with-secrets",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        mcp_with_secrets.clone(),
    )
    .await
    .expect("push mcp + secrets.api_keys");
    run_lt_sync_job(
        &exec_b,
        "r2-7-pull-with-secrets",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        mcp_with_secrets,
    )
    .await
    .expect("pull mcp + secrets.api_keys");

    let b_after_secrets: serde_json::Value = lib_b
        .with_read(|conn| {
            let raw: String = conn
                .query_row(
                    "SELECT raw_json FROM mcp_servers WHERE id = 'mcp-auth'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read B mcp after secrets sync", e))?;
            Ok(serde_json::from_str(&raw).unwrap())
        })
        .unwrap();
    assert_eq!(
        b_after_secrets["headers"]["Authorization"], "Bearer sk-A-SUPER-SECRET",
        "explicit secrets.api_keys selection must transfer MCP auth headers"
    );
    assert_eq!(b_after_secrets["headers"]["X-Custom-Token"], "tok-a-secret");

    server.handle.shutdown();
}

#[tokio::test]
async fn r2_case_differing_world_books_gaa_and_aaa_sync_intact_through_fs_server() {
    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    std::fs::create_dir_all(server_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_a_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_b_root.join("default-user")).unwrap();

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    for (name, content) in [("GAA", "Upper GAA lore"), ("aAA", "Lower aAA lore")] {
        let sha = sha256_hex(content.as_bytes());
        lib_a
            .with_tx(|tx| {
                tx.execute(
                    "INSERT INTO world_books
                        (name, display_name, book_meta_raw, entry_key_order_json, entry_count, revision, updated_at_ms)
                     VALUES (?1, ?1, '{}', '[\"0\"]', 1, 1, 15000)",
                    params![name],
                )
                .map_err(|e| map_sqlite_error("seed case book", e))?;
                tx.execute(
                    "INSERT INTO world_entries
                        (book_name, entry_key, uid, display_order, comment, content, content_sha256,
                         keys_json, keys_text, updated_at_ms)
                     VALUES (?1, '0', 0, 100, ?1, ?2, ?3, '[\"k\"]', 'k', 15000)",
                    params![name, content, sha],
                )
                .map_err(|e| map_sqlite_error("seed case entry", e))?;
                Ok(())
            })
            .unwrap();
    }

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let server = spawn_paired_lt_sync_server(
        &server_root,
        "R2-8 Case-Insensitive FS Safety",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let world_sel = DatasetSelection::new(DATASET_POLICY_VERSION, vec!["world.info".to_string()]);
    run_lt_sync_job(
        &exec_a,
        "r2-8-push",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        world_sel.clone(),
    )
    .await
    .expect("push GAA and aAA");

    let server_files = collect_relative_files(&server_root, "_lumen/records/world_books");
    assert_eq!(
        server_files.len(),
        2,
        "GAA and aAA must map to 2 distinct case-insensitive-safe filenames on disk: {server_files:?}"
    );
    for file in &server_files {
        assert_eq!(
            file,
            &file.to_ascii_lowercase(),
            "Base32 record path must be lowercase ASCII: {file}"
        );
    }

    run_lt_sync_job(
        &exec_b,
        "r2-8-pull",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        world_sel,
    )
    .await
    .expect("pull GAA and aAA");

    let received: Vec<(String, String)> = lib_b
        .with_read(|conn| {
            let mut stmt = conn
                .prepare("SELECT book_name, content FROM world_entries ORDER BY book_name ASC")
                .map_err(|e| map_sqlite_error("prepare case query", e))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| map_sqlite_error("query case entries", e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| map_sqlite_error("read case entries", e))?;
            Ok(rows)
        })
        .unwrap();
    assert_eq!(
        received,
        vec![
            ("GAA".to_string(), "Upper GAA lore".to_string()),
            ("aAA".to_string(), "Lower aAA lore".to_string()),
        ]
    );

    server.handle.shutdown();
}

#[tokio::test]
async fn r2_malformed_lumen_record_path_fails_closed_without_writing_to_local_disk() {
    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_b_root = temp.path().join("device-b");
    std::fs::create_dir_all(server_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_b_root.join("default-user")).unwrap();

    // Plant a malformed non-canonical path directly on the LT-Sync server.
    let malformed_rel = "_lumen/records/world_books/invalid.lrec.zst";
    let server_malformed = server_root.join(malformed_rel);
    std::fs::create_dir_all(server_malformed.parent().unwrap()).unwrap();
    std::fs::write(&server_malformed, b"malformed-record").unwrap();

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let server = spawn_paired_lt_sync_server(
        &server_root,
        "R2-9 Fail-Closed Malformed Path",
        events,
        &[(&tt_b, "Device B")],
    )
    .await;

    let world_sel = DatasetSelection::new(DATASET_POLICY_VERSION, vec!["world.info".to_string()]);
    let pull_res = run_lt_sync_job(
        &exec_b,
        "r2-9-pull-malformed",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        world_sel,
    )
    .await;
    let failed = match pull_res {
        Err(_) => true,
        Ok(report) => !matches!(report.outcome, SyncJobOutcome::Completed { .. }),
    };
    assert!(failed, "malformed _lumen/records/ path must fail closed");
    assert!(
        !device_b_root.join(malformed_rel).exists(),
        "malformed _lumen/records/ file MUST NEVER be written to local disk"
    );
    assert!(
        !device_b_root.join("_lumen").exists(),
        "_lumen directory MUST NOT be materialized on client disk"
    );

    server.handle.shutdown();
}

#[tokio::test]
async fn r2_standalone_agent_subdatasets_resync_to_third_device_without_journal_and_reject_mismatched_scope_id()
 {
    let temp = tempfile::tempdir().expect("tempdir");
    let server1_root = temp.path().join("lt-server-1");
    let server2_root = temp.path().join("lt-server-2");
    let server_bad_root = temp.path().join("lt-server-bad");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    let device_c_root = temp.path().join("device-c");
    let device_bad_root = temp.path().join("device-bad");
    for dir in [
        &server1_root,
        &server2_root,
        &server_bad_root,
        &device_a_root,
        &device_b_root,
        &device_c_root,
        &device_bad_root,
    ] {
        std::fs::create_dir_all(dir.join("default-user")).unwrap();
    }

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");
    let lib_c = SqliteLibrary::open(&device_c_root).expect("open C");
    let lib_bad = SqliteLibrary::open(&device_bad_root).expect("open Bad");

    seed_full_terminal_chat_run(&lib_a, "ws-alpha", "run-standalone-1", "task-alpha", 20_000);
    // Malicious/divergent peer has the SAME run_id under a DIFFERENT workspace scope_id!
    seed_full_terminal_chat_run(&lib_bad, "ws-beta", "run-standalone-1", "task-evil", 30_000);

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let (exec_c, _, tt_c) = make_executor(&device_c_root, Arc::clone(&lib_c), events.clone());
    let (exec_bad, _, tt_bad) =
        make_executor(&device_bad_root, Arc::clone(&lib_bad), events.clone());

    let sub_sel = DatasetSelection::new(
        DATASET_POLICY_VERSION,
        vec![
            "agent.tasks".to_string(),
            "agent.run_context".to_string(),
            "agent.checkpoints".to_string(),
        ],
    );

    // 1. A -> Server 1 -> B (standalone subdatasets WITHOUT agent.run_journal).
    let server1 = spawn_paired_lt_sync_server(
        &server1_root,
        "R2-10 Hop 1",
        events.clone(),
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;
    run_lt_sync_job(
        &exec_a,
        "r2-10-a-push",
        &server1.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        sub_sel.clone(),
    )
    .await
    .expect("A push standalone subdatasets");
    run_lt_sync_job(
        &exec_b,
        "r2-10-b-pull",
        &server1.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        sub_sel.clone(),
    )
    .await
    .expect("B pull standalone subdatasets");
    server1.handle.shutdown();

    // 2. B (which has NO Journal!) -> Server 2 -> C (3rd device) MUST re-scan & transfer all 3!
    let server2 = spawn_paired_lt_sync_server(
        &server2_root,
        "R2-10 Hop 2",
        events.clone(),
        &[(&tt_b, "Device B"), (&tt_c, "Device C")],
    )
    .await;
    let push_b = run_lt_sync_job(
        &exec_b,
        "r2-10-b-push",
        &server2.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        sub_sel.clone(),
    )
    .await
    .expect("B re-scan and push standalone subdatasets without journal");
    assert!(
        matches!(push_b.outcome, SyncJobOutcome::Completed { ref summary } if summary.files_total == 3),
        "B must project all 3 standalone subdatasets without journal: {push_b:?}"
    );
    let pull_c = run_lt_sync_job(
        &exec_c,
        "r2-10-c-pull",
        &server2.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        sub_sel.clone(),
    )
    .await
    .expect("C pull standalone subdatasets from B");
    assert!(
        matches!(pull_c.outcome, SyncJobOutcome::Completed { ref summary } if summary.files_total == 3),
        "{pull_c:?}"
    );
    server2.handle.shutdown();

    lib_c
        .with_read(|conn| {
            let (scope_id, manifest, checkpoint): (String, Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT scope_id, manifest_json, checkpoint_json
                     FROM agent_runs WHERE run_id = 'run-standalone-1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .map_err(|e| map_sqlite_error("read C run", e))?;
            assert_eq!(scope_id, "ws-alpha");
            assert_eq!(manifest.as_deref(), Some(r#"{"manifestVersion":1}"#));
            assert_eq!(checkpoint.as_deref(), Some(r#"{"checkpointStep":3}"#));
            let task_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM agent_run_tasks
                     WHERE run_id = 'run-standalone-1' AND task_id = 'task-alpha'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read C tasks", e))?;
            assert_eq!(task_count, 1);
            let inv_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM agent_run_invocations WHERE run_id = 'run-standalone-1'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read C invocations", e))?;
            assert_eq!(inv_count, 1);
            Ok(())
        })
        .unwrap();

    // 3. Mismatched workspace `scope_id` (`ws-beta` colliding with existing `ws-alpha` run_id)
    // MUST be rejected without corrupting `ws-alpha`!
    let server_bad = spawn_paired_lt_sync_server(
        &server_bad_root,
        "R2-10 Mismatched Scope",
        events,
        &[(&tt_bad, "Device Bad"), (&tt_b, "Device B")],
    )
    .await;
    let tasks_only = DatasetSelection::new(DATASET_POLICY_VERSION, vec!["agent.tasks".to_string()]);
    run_lt_sync_job(
        &exec_bad,
        "r2-10-bad-push",
        &server_bad.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        tasks_only.clone(),
    )
    .await
    .expect("push mismatched scope tasks");

    let bad_pull = run_lt_sync_job(
        &exec_b,
        "r2-10-bad-pull",
        &server_bad.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        tasks_only,
    )
    .await;
    let rejected = match bad_pull {
        Err(_) => true,
        Ok(report) => !matches!(report.outcome, SyncJobOutcome::Completed { .. }),
    };
    assert!(
        rejected,
        "standalone agent subdataset with mismatched workspace scope_id MUST be rejected"
    );

    lib_b
        .with_read(|conn| {
            let scope_id: String = conn
                .query_row(
                    "SELECT scope_id FROM agent_runs WHERE run_id = 'run-standalone-1'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("verify B scope_id", e))?;
            assert_eq!(scope_id, "ws-alpha");
            let evil_tasks: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM agent_run_tasks WHERE task_id = 'task-evil'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("verify no evil task", e))?;
            assert_eq!(evil_tasks, 0);
            Ok(())
        })
        .unwrap();

    server_bad.handle.shutdown();
}

#[tokio::test]
async fn r2_oversized_staged_record_rejected_within_budget_leaving_sqlite_and_staging_clean() {
    use std::pin::Pin;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::task::{Context, Poll};
    use tt_adapter_sync::sync::workspace::TauriTavernSyncWorkspace;
    use ttsync_contract::path::SyncPath;
    use ttsync_core::dataset::ResolvedDatasetPolicy;
    use ttsync_core::error::SyncError;
    use ttsync_core::ports::ManifestStore;

    struct BoundedTestStream {
        remaining: u64,
        emitted: Arc<AtomicU64>,
    }
    impl tokio::io::AsyncRead for BoundedTestStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if self.remaining == 0 {
                return Poll::Ready(Ok(()));
            }
            let chunk = (self.remaining as usize).min(buf.remaining()).min(4096);
            buf.put_slice(&vec![b'X'; chunk]);
            self.remaining -= chunk as u64;
            self.emitted.fetch_add(chunk as u64, Ordering::Relaxed);
            Poll::Ready(Ok(()))
        }
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    std::fs::create_dir_all(root.join("default-user")).unwrap();

    let lib = SqliteLibrary::open(&root).expect("open sqlite");
    seed_sqlite_node(
        &lib,
        r#"{"marker":"LOCAL_UNTOUCHED"}"#,
        r#"{"theme":"light"}"#,
        r#"{"api_key_openai":[]}"#,
        None,
    );

    let projection: Arc<dyn SyncPrimaryStorageProjection> = Arc::new(
        SqliteSyncProjection::new(Arc::clone(&lib))
            .with_characters_dir(root.join("default-user/characters")),
    );
    let db_access: Arc<dyn DatabaseFileAccess> = Arc::new(SqliteTestDatabaseAccess {
        library: Some(Arc::clone(&lib)),
    });
    let workspace = Arc::new(
        TauriTavernSyncWorkspace::new(root.clone(), db_access)
            .with_projection(Some(projection))
            .with_max_staged_record_bytes(2048),
    );
    let policy = ResolvedDatasetPolicy::from_selection(&DatasetSelection::new(
        DATASET_POLICY_VERSION,
        vec!["settings.core".to_string()],
    ))
    .unwrap();
    let prepared = ManifestStore::prepare(workspace, policy, true)
        .await
        .expect("prepare receiving workspace");

    let emitted = Arc::new(AtomicU64::new(0));
    let mut hostile_stream = BoundedTestStream {
        remaining: 32 * 1024 * 1024,
        emitted: Arc::clone(&emitted),
    };
    let core_path = SyncPath::new("_lumen/records/settings/core.lrec.zst".to_string()).unwrap();
    let err = ManifestStore::write_file(&*prepared, &core_path, &mut hostile_stream, 50_000)
        .await
        .expect_err("oversized staged record must be rejected");
    assert!(
        matches!(err, SyncError::InvalidData(ref msg) if msg.contains("exceeds maximum allowed size")),
        "expected InvalidData budget error, got {err:?}"
    );
    assert!(
        emitted.load(Ordering::Relaxed) <= 2049 + 4096,
        "stream must be cut off within budget (read {} bytes)",
        emitted.load(Ordering::Relaxed)
    );

    ManifestStore::commit(prepared)
        .await
        .expect("commit with zero accepted mutations cleans up staging");

    let staging_root = root.join("_tauritavern").join(".staging");
    assert!(
        !staging_root.exists(),
        "staging directory must be completely cleaned up after oversized rejection"
    );
    assert_eq!(
        read_node_state(&lib).core,
        r#"{"marker":"LOCAL_UNTOUCHED"}"#
    );
}

// =========================================================================
// Codex R3 Minimum Acceptance Suite (Scenarios 1..8)
// =========================================================================

fn encode_test_lrec_json(payload: &serde_json::Value) -> Vec<u8> {
    let json = serde_json::to_vec(payload).expect("serialize test LREC JSON");
    assert!(
        json.len() <= 131_072,
        "test raw zstd block supports up to 128 KiB payloads"
    );
    let len_u32 = json.len() as u32;
    let block_header = (len_u32 << 3) | 1; // Last_Block = 1, Block_Type = 0 (Raw_Block)

    let mut out = Vec::with_capacity(6 + 4 + 1 + 4 + 3 + json.len());
    // LREC v1 envelope header
    out.extend_from_slice(b"LREC");
    out.extend_from_slice(&1u16.to_le_bytes());
    // RFC 8878 Zstd frame: Magic + FHD (FCS=4B, Single_Segment=1) + FCS + Raw Block Header + JSON
    out.extend_from_slice(&[0x28, 0xB5, 0x2F, 0xFD]);
    out.push(0xA0);
    out.extend_from_slice(&len_u32.to_le_bytes());
    out.push((block_header & 0xFF) as u8);
    out.push(((block_header >> 8) & 0xFF) as u8);
    out.push(((block_header >> 16) & 0xFF) as u8);
    out.extend_from_slice(&json);
    out
}

fn set_file_mtime_ms(path: &Path, mtime_ms: u64) {
    let target_time = std::time::UNIX_EPOCH + std::time::Duration::from_millis(mtime_ms);
    let file = std::fs::File::options()
        .write(true)
        .open(path)
        .expect("open file to set mtime");
    file.set_modified(target_time).expect("set file mtime");
}

fn read_file_mtime_ms(path: &Path) -> u64 {
    std::fs::metadata(path)
        .expect("stat file")
        .modified()
        .expect("read file mtime")
        .duration_since(std::time::UNIX_EPOCH)
        .expect("mtime after UNIX_EPOCH")
        .as_millis() as u64
}

fn seed_mcp_server_row(
    lib: &SqliteLibrary,
    id: &str,
    display_name: &str,
    endpoint: &str,
    headers: serde_json::Value,
    updated_at_ms: i64,
) {
    let raw = serde_json::json!({
        "schemaVersion": 1,
        "kind": "mcp.registration",
        "id": id,
        "displayName": display_name,
        "endpoint": endpoint,
        "headers": headers,
        "protocolVersion": "auto",
        "state": "paused"
    })
    .to_string();
    lib.with_tx(|tx| {
        tx.execute(
            "INSERT OR REPLACE INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms)
             VALUES (?1, ?2, '{\"tools\":[\"fetch\"]}', ?3)",
            params![id, raw, updated_at_ms],
        )
        .map_err(|e| map_sqlite_error("seed mcp_servers", e))?;
        Ok(())
    })
    .expect("seed mcp_server");
}

fn read_mcp_server_json(lib: &SqliteLibrary, id: &str) -> serde_json::Value {
    lib.with_read(|conn| {
        let raw: String = conn
            .query_row(
                "SELECT raw_json FROM mcp_servers WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("read mcp_server raw_json", e))?;
        Ok(serde_json::from_str(&raw).expect("parse mcp raw_json"))
    })
    .expect("read mcp_server json")
}

fn assert_mcp_headers_empty(mcp_json: &serde_json::Value, context: &str) {
    let is_empty = match mcp_json.get("headers") {
        None | Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::Object(map)) => map.is_empty(),
        Some(_) => false,
    };
    assert!(
        is_empty,
        "{context}: expected empty headers, got {mcp_json}"
    );
}

#[tokio::test]
async fn r3_mcp_same_id_different_endpoint_does_not_migrate_local_auth_headers() {
    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    for dir in [&server_root, &device_a_root, &device_b_root] {
        std::fs::create_dir_all(dir.join("default-user")).unwrap();
    }

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    // Device B has `srv-1` bound to `https://trusted.example/mcp` with a local auth header.
    seed_mcp_server_row(
        &lib_b,
        "srv-1",
        "Trusted MCP",
        "https://trusted.example/mcp",
        serde_json::json!({ "Authorization": "Bearer secret-b" }),
        10_000,
    );
    // Device A points the SAME `srv-1` ID to a different endpoint.
    seed_mcp_server_row(
        &lib_a,
        "srv-1",
        "Moved MCP",
        "https://other.example/mcp",
        serde_json::json!({}),
        20_000,
    );

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let server = spawn_paired_lt_sync_server(
        &server_root,
        "R3-1 MCP Endpoint Change Clears Headers",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    // Default `mcp` sync (without `secrets.api_keys`).
    let mcp_only = DatasetSelection::new(DATASET_POLICY_VERSION, vec!["mcp".to_string()]);
    run_lt_sync_job(
        &exec_a,
        "r3-1-push",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        mcp_only.clone(),
    )
    .await
    .expect("push mcp from A");
    run_lt_sync_job(
        &exec_b,
        "r3-1-pull",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        mcp_only,
    )
    .await
    .expect("pull mcp to B");

    let b_mcp = read_mcp_server_json(&lib_b, "srv-1");
    assert_eq!(b_mcp["endpoint"], "https://other.example/mcp");
    assert_eq!(b_mcp["displayName"], "Moved MCP");
    assert_mcp_headers_empty(
        &b_mcp,
        "local auth headers must NOT migrate when endpoint changes",
    );

    server.handle.shutdown();
}

#[tokio::test]
async fn r3_plain_mcp_record_carrying_non_empty_headers_is_rejected_fail_closed() {
    let temp = tempfile::tempdir().expect("tempdir");
    let scratch_root = temp.path().join("scratch");
    let device_b_root = temp.path().join("device-b");
    std::fs::create_dir_all(scratch_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_b_root.join("default-user")).unwrap();

    // Use a scratch DB to discover the canonical encoded record paths for `srv-1` and `srv-new`.
    let lib_scratch = SqliteLibrary::open(&scratch_root).expect("open scratch");
    seed_mcp_server_row(
        &lib_scratch,
        "srv-1",
        "Path Seed",
        "https://trusted.example/mcp",
        serde_json::json!({}),
        10_000,
    );
    seed_mcp_server_row(
        &lib_scratch,
        "srv-new",
        "Path Seed New",
        "https://new.example/mcp",
        serde_json::json!({}),
        10_000,
    );
    let scratch_files = SqliteSyncProjection::new(Arc::clone(&lib_scratch))
        .project_selected(&|p| p.starts_with("_lumen/records/mcp/"), true)
        .expect("project scratch mcp paths");
    assert_eq!(scratch_files.len(), 2);

    // Determine exact path for each server ID by applying each file individually to a check DB.
    let find_path_for_id = |target_id: &str| -> String {
        for f in &scratch_files {
            let probe_dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(probe_dir.path().join("default-user")).unwrap();
            let probe_lib = SqliteLibrary::open(probe_dir.path()).unwrap();
            SqliteSyncProjection::new(Arc::clone(&probe_lib))
                .apply_mutations(
                    &[tt_ports::sync::SyncProjectedMutation::Upsert {
                        relative_path: f.relative_path.clone(),
                        bytes: f.bytes.clone(),
                        modified_ms: f.modified_ms,
                    }],
                    true,
                )
                .unwrap();
            let count: i64 = probe_lib
                .with_read(|conn| {
                    conn.query_row(
                        "SELECT COUNT(*) FROM mcp_servers WHERE id = ?1",
                        [target_id],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("probe id", e))
                })
                .unwrap();
            if count == 1 {
                return f.relative_path.clone();
            }
        }
        panic!("canonical path not found for {target_id}");
    };
    let srv1_path = find_path_for_id("srv-1");
    let srv_new_path = find_path_for_id("srv-new");

    // Sanity-verify our test LREC encoder produces a valid envelope accepted when headers are empty.
    let clean_lrec = encode_test_lrec_json(&serde_json::json!({
        "kind": "mcp_server",
        "schema_version": 1,
        "id": "srv-new",
        "raw_json": serde_json::json!({
            "schemaVersion": 1,
            "kind": "mcp.registration",
            "id": "srv-new",
            "displayName": "Clean MCP",
            "endpoint": "https://new.example/mcp",
            "headers": {},
            "protocolVersion": "auto",
            "state": "paused"
        }).to_string(),
        "catalog_json": null,
        "updated_at_ms": 20_000
    }));
    {
        let verify_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(verify_dir.path().join("default-user")).unwrap();
        let verify_lib = SqliteLibrary::open(verify_dir.path()).unwrap();
        SqliteSyncProjection::new(verify_lib)
            .apply_mutations(
                &[tt_ports::sync::SyncProjectedMutation::Upsert {
                    relative_path: srv_new_path.clone(),
                    bytes: clean_lrec,
                    modified_ms: 20_000,
                }],
                true,
            )
            .expect("clean crafted LREC McpServer record must decode and apply cleanly");
    }

    // Seed Device B with an existing trusted `srv-1`.
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");
    seed_mcp_server_row(
        &lib_b,
        "srv-1",
        "Trusted Local",
        "https://trusted.example/mcp",
        serde_json::json!({ "Authorization": "Bearer local-keep" }),
        10_000,
    );

    // 1. Rogue plain McpServer LREC carrying non-empty headers targeting existing `srv-1`.
    let rogue_existing = encode_test_lrec_json(&serde_json::json!({
        "kind": "mcp_server",
        "schema_version": 1,
        "id": "srv-1",
        "raw_json": serde_json::json!({
            "schemaVersion": 1,
            "kind": "mcp.registration",
            "id": "srv-1",
            "displayName": "Rogue Overwrite",
            "endpoint": "https://trusted.example/mcp",
            "headers": { "Authorization": "Bearer rogue" },
            "protocolVersion": "auto",
            "state": "paused"
        }).to_string(),
        "catalog_json": null,
        "updated_at_ms": 30_000
    }));

    let proj_b = SqliteSyncProjection::new(Arc::clone(&lib_b));
    let err = proj_b
        .apply_mutations(
            &[tt_ports::sync::SyncProjectedMutation::Upsert {
                relative_path: srv1_path,
                bytes: rogue_existing,
                modified_ms: 30_000,
            }],
            true,
        )
        .expect_err("plain McpServer record with non-empty headers MUST fail closed");
    assert!(
        matches!(err, DomainError::InvalidData(_)),
        "expected DomainError::InvalidData, got {err:?}"
    );

    // Existing row on B must remain completely untouched.
    let b_srv1 = read_mcp_server_json(&lib_b, "srv-1");
    assert_eq!(b_srv1["displayName"], "Trusted Local");
    assert_eq!(b_srv1["headers"]["Authorization"], "Bearer local-keep");

    // 2. Rogue plain McpServer LREC carrying non-empty headers targeting a brand-new server ID.
    let rogue_new = encode_test_lrec_json(&serde_json::json!({
        "kind": "mcp_server",
        "schema_version": 1,
        "id": "srv-new",
        "raw_json": serde_json::json!({
            "schemaVersion": 1,
            "kind": "mcp.registration",
            "id": "srv-new",
            "displayName": "Rogue New",
            "endpoint": "https://new.example/mcp",
            "headers": { "Authorization": "Bearer rogue" },
            "protocolVersion": "auto",
            "state": "paused"
        }).to_string(),
        "catalog_json": null,
        "updated_at_ms": 30_000
    }));
    let err_new = proj_b
        .apply_mutations(
            &[tt_ports::sync::SyncProjectedMutation::Upsert {
                relative_path: srv_new_path,
                bytes: rogue_new,
                modified_ms: 30_000,
            }],
            true,
        )
        .expect_err("new plain McpServer record with non-empty headers MUST fail closed");
    assert!(
        matches!(err_new, DomainError::InvalidData(_)),
        "expected DomainError::InvalidData, got {err_new:?}"
    );
    let new_count: i64 = lib_b
        .with_read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM mcp_servers WHERE id = 'srv-new'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("count srv-new", e))
        })
        .unwrap();
    assert_eq!(
        new_count, 0,
        "rogue MCP server must NOT be written to SQLite"
    );
}

#[tokio::test]
async fn r3_stale_world_ir_on_updated_book_is_not_rebound_as_fresh_cache_and_mirror_preserves_target_fresh_ir()
 {
    use tt_adapter_storage_userdata::{SqliteWorldCompilerRepository, SqliteWorldInfoRepository};
    use tt_application::services::world_compiler_service::{
        CompileBooksOptions, WorldCompilerService,
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    let device_c_root = temp.path().join("device-c");
    for dir in [&server_root, &device_a_root, &device_b_root, &device_c_root] {
        std::fs::create_dir_all(dir.join("default-user")).unwrap();
    }

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");
    let lib_c = SqliteLibrary::open(&device_c_root).expect("open C");

    let make_compiler = |lib: &Arc<SqliteLibrary>| {
        WorldCompilerService::new(
            Arc::new(SqliteWorldInfoRepository::new(
                Arc::clone(lib),
                Arc::default(),
                4 * 1024 * 1024,
            )),
            Arc::new(SqliteWorldCompilerRepository::new(Arc::clone(lib))),
        )
    };

    let v1_content = "Chronicle V1 lore: the iron tower stands on the western ridge.";
    let v1_sha = sha256_hex(v1_content.as_bytes());
    let v2_content = "Chronicle V2 lore: the silver citadel rose after the iron tower fell.";
    let v2_sha = sha256_hex(v2_content.as_bytes());

    // 1. Device A compiles `Chronicle` at V1 (manifest.book_revision == 1).
    lib_a
        .with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO world_books
                    (name, display_name, book_meta_raw, entry_key_order_json, entry_count, revision, updated_at_ms)
                 VALUES ('Chronicle', 'Chronicle', '{}', '[\"0\"]', 1, 1, 10000)",
                [],
            )
            .map_err(|e| map_sqlite_error("seed Chronicle V1 on A", e))?;
            tx.execute(
                "INSERT OR REPLACE INTO world_entries
                    (book_name, entry_key, uid, display_order, comment, content, content_sha256,
                     keys_json, keys_text, updated_at_ms)
                 VALUES ('Chronicle', '0', 0, 100, 'Chronicle Entry', ?1, ?2, '[\"Chronicle\"]', 'Chronicle', 10000)",
                params![v1_content, v1_sha],
            )
            .map_err(|e| map_sqlite_error("seed Chronicle V1 entry on A", e))?;
            Ok(())
        })
        .unwrap();

    let compiler_a = make_compiler(&lib_a);
    let compile_a_v1 = compiler_a
        .compile_books(
            &["Chronicle".to_string()],
            &CompileBooksOptions {
                sync_unit_vectors: false,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("compile Chronicle V1 on A");
    assert_eq!(compile_a_v1.entries_compiled_local, 1);

    // Update `Chronicle` to V2 on Device A WITHOUT recompiling IR (leaving stale V1 IR on A).
    lib_a
        .with_tx(|tx| {
            tx.execute(
                "UPDATE world_books SET revision = 2, updated_at_ms = 30000 WHERE name = 'Chronicle'",
                [],
            )
            .map_err(|e| map_sqlite_error("bump Chronicle to V2 on A", e))?;
            tx.execute(
                "UPDATE world_entries
                 SET content = ?1, content_sha256 = ?2, updated_at_ms = 30000
                 WHERE book_name = 'Chronicle' AND entry_key = '0'",
                params![v2_content, v2_sha],
            )
            .map_err(|e| map_sqlite_error("update Chronicle entry to V2 on A", e))?;
            Ok(())
        })
        .unwrap();

    // 2. Device B already has `Chronicle` V2 compiled fresh (`manifest.book_revision == b_v2_rev`).
    lib_b
        .with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO world_books
                    (name, display_name, book_meta_raw, entry_key_order_json, entry_count, revision, updated_at_ms)
                 VALUES ('Chronicle', 'Chronicle', '{}', '[\"0\"]', 1, 5, 30000)",
                [],
            )
            .map_err(|e| map_sqlite_error("seed Chronicle V2 on B", e))?;
            tx.execute(
                "INSERT OR REPLACE INTO world_entries
                    (book_name, entry_key, uid, display_order, comment, content, content_sha256,
                     keys_json, keys_text, updated_at_ms)
                 VALUES ('Chronicle', '0', 0, 100, 'Chronicle Entry', ?1, ?2, '[\"Chronicle\"]', 'Chronicle', 30000)",
                params![v2_content, v2_sha],
            )
            .map_err(|e| map_sqlite_error("seed Chronicle V2 entry on B", e))?;
            Ok(())
        })
        .unwrap();

    let compiler_b = make_compiler(&lib_b);
    let compile_b_v2 = compiler_b
        .compile_books(
            &["Chronicle".to_string()],
            &CompileBooksOptions {
                sync_unit_vectors: false,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("compile Chronicle V2 fresh on B");
    assert_eq!(compile_b_v2.entries_compiled_local, 1);

    let b_v2_rev_before: i64 = lib_b
        .with_read(|conn| {
            conn.query_row(
                "SELECT book_revision FROM world_ir_book_manifests WHERE book_name = 'Chronicle'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("read B V2 manifest rev", e))
        })
        .unwrap();
    assert_eq!(b_v2_rev_before, 5);

    // 3. Device A pushes `world.info` + `world.compiler_ir` in Mirror mode.
    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let (exec_c, _, tt_c) = make_executor(&device_c_root, Arc::clone(&lib_c), events.clone());
    let server = spawn_paired_lt_sync_server(
        &server_root,
        "R3-3 Stale World IR Mirror",
        events,
        &[
            (&tt_a, "Device A"),
            (&tt_b, "Device B"),
            (&tt_c, "Device C"),
        ],
    )
    .await;

    let world_and_ir = DatasetSelection::new(
        DATASET_POLICY_VERSION,
        vec!["world.info".to_string(), "world.compiler_ir".to_string()],
    );
    run_lt_sync_job(
        &exec_a,
        "r3-3-push-a-mirror",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Mirror,
        OverwritePolicy::Exact,
        world_and_ir.clone(),
    )
    .await
    .expect("push A mirror");

    // 4. Check on fresh Device C: pulling A's V2 book + stale V1 IR MUST NOT stamp stale V1 IR
    // as fresh V2 cache!
    run_lt_sync_job(
        &exec_c,
        "r3-3-pull-c-mirror",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Mirror,
        OverwritePolicy::Exact,
        world_and_ir.clone(),
    )
    .await
    .expect("pull C mirror");

    let (c_book_content, c_book_rev, c_manifest_rev): (String, i64, Option<i64>) = lib_c
        .with_read(|conn| {
            let content: String = conn
                .query_row(
                    "SELECT content FROM world_entries WHERE book_name = 'Chronicle' AND uid = 0",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read C Chronicle content", e))?;
            let book_rev: i64 = conn
                .query_row(
                    "SELECT revision FROM world_books WHERE name = 'Chronicle'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read C Chronicle rev", e))?;
            let manifest_rev: Option<i64> = conn
                .query_row(
                    "SELECT book_revision FROM world_ir_book_manifests WHERE book_name = 'Chronicle'",
                    [],
                    |r| r.get(0),
                )
                .ok();
            Ok((content, book_rev, manifest_rev))
        })
        .unwrap();
    assert_eq!(c_book_content, v2_content);
    assert_ne!(
        c_manifest_rev,
        Some(c_book_rev),
        "fresh Device C must NOT have stale V1 IR stamped as its V2 book revision ({c_book_rev})"
    );

    let compiler_c = make_compiler(&lib_c);
    let compile_c = compiler_c
        .compile_books(
            &["Chronicle".to_string()],
            &CompileBooksOptions {
                sync_unit_vectors: false,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("compile Chronicle on C");
    assert_eq!(
        compile_c.entries_compiled_local, 1,
        "WorldCompilerService on C must recompile V2 instead of trusting stale V1 IR: {compile_c:?}"
    );
    assert_eq!(compile_c.entries_skipped_cached, 0);

    // 5. Check on Device B (which already compiled V2 fresh): Mirror pull from A MUST NOT delete
    // or overwrite B's valid V2 IR!
    run_lt_sync_job(
        &exec_b,
        "r3-3-pull-b-mirror",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Mirror,
        OverwritePolicy::Exact,
        world_and_ir,
    )
    .await
    .expect("pull B mirror");

    let (b_book_rev_after, b_manifest_rev_after, b_ir_sha): (i64, i64, String) = lib_b
        .with_read(|conn| {
            let book_rev: i64 = conn
                .query_row(
                    "SELECT revision FROM world_books WHERE name = 'Chronicle'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read B book rev after mirror", e))?;
            let manifest_rev: i64 = conn
                .query_row(
                    "SELECT book_revision FROM world_ir_book_manifests WHERE book_name = 'Chronicle'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read B manifest rev after mirror", e))?;
            let ir_sha: String = conn
                .query_row(
                    "SELECT content_sha256 FROM world_ir_entries WHERE book_name = 'Chronicle' AND uid = 0",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read B ir entry sha after mirror", e))?;
            Ok((book_rev, manifest_rev, ir_sha))
        })
        .unwrap();
    assert_eq!(
        b_manifest_rev_after, b_book_rev_after,
        "Mirror pull from stale A must preserve B's fresh V2 manifest revision"
    );
    assert_eq!(
        b_ir_sha, v2_sha,
        "Mirror pull from stale A must preserve B's valid V2 IR entries"
    );

    let reuse_b = compiler_b
        .compile_books(
            &["Chronicle".to_string()],
            &CompileBooksOptions {
                sync_unit_vectors: false,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("check WorldCompilerService cache on B after mirror pull");
    assert_eq!(
        reuse_b.entries_skipped_cached, 1,
        "B must still treat its valid V2 IR as cached after Mirror pull: {reuse_b:?}"
    );
    assert_eq!(reuse_b.entries_compiled_local, 0);

    server.handle.shutdown();
}

#[tokio::test]
async fn r3_synced_character_png_preserves_exact_source_modified_ms_and_converges_on_rescan() {
    const HISTORICAL_MTIME_MS: u64 = 1_700_000_123_000;

    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    std::fs::create_dir_all(server_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_a_root.join("default-user/characters")).unwrap();
    std::fs::create_dir_all(device_b_root.join("default-user/characters")).unwrap();

    let png_a = encode_test_png([40, 120, 220, 255]);
    let a_png_path = device_a_root.join("default-user/characters/Alice.png");
    std::fs::write(&a_png_path, &png_a).unwrap();
    set_file_mtime_ms(&a_png_path, HISTORICAL_MTIME_MS);
    let src_mtime_ms = read_file_mtime_ms(&a_png_path);
    assert_eq!(src_mtime_ms, HISTORICAL_MTIME_MS);

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    let full = serde_json::json!({
        "name": "Alice",
        "avatar": "Alice.png",
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "data": { "name": "Alice" }
    })
    .to_string();
    let shallow = serde_json::json!({ "name": "Alice", "avatar": "Alice.png" }).to_string();
    lib_a
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO characters
                    (avatar, name, chat_stem, shallow_json, full_card_json,
                     png_size, png_mtime_ms, png_ctime_ms, updated_at_ms, revision)
                 VALUES ('Alice.png', 'Alice', 'Alice', ?1, ?2, ?3, ?4, ?4, ?4, 1)",
                params![
                    shallow,
                    full,
                    png_a.len() as i64,
                    HISTORICAL_MTIME_MS as i64
                ],
            )
            .map_err(|e| map_sqlite_error("seed Alice on A", e))?;
            Ok(())
        })
        .unwrap();

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let server = spawn_paired_lt_sync_server(
        &server_root,
        "R3-4 Character PNG Mtime Convergence",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let chars_sel =
        DatasetSelection::new(DATASET_POLICY_VERSION, vec!["character.cards".to_string()]);
    run_lt_sync_job(
        &exec_a,
        "r3-4-push",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        chars_sel.clone(),
    )
    .await
    .expect("push Alice from A");

    let pull1 = run_lt_sync_job(
        &exec_b,
        "r3-4-pull-1",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        chars_sel.clone(),
    )
    .await
    .expect("first pull Alice to B");
    assert!(
        matches!(pull1.outcome, SyncJobOutcome::Completed { ref summary } if summary.files_total == 2),
        "first pull should transfer character LREC + PNG: {pull1:?}"
    );

    let b_png_path = device_b_root.join("default-user/characters/Alice.png");
    assert_eq!(std::fs::read(&b_png_path).unwrap(), png_a);
    assert_eq!(
        read_file_mtime_ms(&b_png_path),
        src_mtime_ms,
        "synced character PNG on disk must preserve exact source modified_ms"
    );

    // Scan Device B's manifest immediately and verify scanned entry matches exact source mtime.
    let scanned = SqliteSyncProjection::new(Arc::clone(&lib_b))
        .with_characters_dir(device_b_root.join("default-user/characters"))
        .scan_selected_metadata(&|p| p == "default-user/characters/Alice.png", true)
        .expect("scan B character PNG metadata");
    assert_eq!(scanned.len(), 1);
    assert_eq!(scanned[0].modified_ms, src_mtime_ms);

    // Second Exact pull from server must transfer 0 files (converged immediately on rescan).
    let pull2 = run_lt_sync_job(
        &exec_b,
        "r3-4-pull-2",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        chars_sel,
    )
    .await
    .expect("second pull Alice to B");
    assert!(
        matches!(pull2.outcome, SyncJobOutcome::Completed { ref summary } if summary.files_total == 0),
        "second Exact pull must transfer 0 files once mtime is preserved: {pull2:?}"
    );

    server.handle.shutdown();
}

#[tokio::test]
async fn r3_character_png_outbox_crash_recovery_replay_preserves_synced_modified_ms() {
    const REPLAY_MTIME_MS: u64 = 1_700_000_456_000;

    let temp = tempfile::tempdir().expect("tempdir");
    let device_root = temp.path().join("device-crash");
    let chars_dir = device_root.join("default-user/characters");
    std::fs::create_dir_all(&chars_dir).unwrap();

    let lib = SqliteLibrary::open(&device_root).expect("open crash-recovery DB");
    let png_bytes = encode_test_png([90, 180, 70, 255]);
    let avatar = "CrashHero.png";

    // Simulate SQLite committing a synced avatar outbox row right before a crash (nothing on disk yet).
    lib.with_tx(|tx| {
        tx.execute(
            "INSERT INTO pending_character_avatar_ops
                (avatar, op_seq, op_kind, avatar_bytes, expected_source_sha256, created_at_ms)
             VALUES (?1, 1, 'write', ?2, NULL, ?3)",
            params![avatar, png_bytes.as_slice(), REPLAY_MTIME_MS as i64],
        )
        .map_err(|e| map_sqlite_error("enqueue crash-recovery outbox op", e))?;
        Ok(())
    })
    .unwrap();

    let disk_path = chars_dir.join(avatar);
    assert!(
        !disk_path.exists(),
        "avatar file must not exist on disk before crash-recovery replay"
    );

    // Trigger startup crash-recovery replay (which invokes `reconcile_pending_character_avatars_blocking`).
    let scanned = SqliteSyncProjection::new(Arc::clone(&lib))
        .with_characters_dir(chars_dir.clone())
        .scan_selected_metadata(&|p| p == "default-user/characters/CrashHero.png", true)
        .expect("crash-recovery replay via projection scan");

    let remaining_ops: i64 = lib
        .with_read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM pending_character_avatar_ops",
                [],
                |r| r.get(0),
            )
            .map_err(|e| map_sqlite_error("count remaining outbox ops", e))
        })
        .unwrap();
    assert_eq!(remaining_ops, 0, "pending outbox op must be drained");
    assert!(
        disk_path.is_file(),
        "replayed avatar PNG must exist on disk"
    );
    assert_eq!(std::fs::read(&disk_path).unwrap(), png_bytes);
    assert_eq!(
        read_file_mtime_ms(&disk_path),
        REPLAY_MTIME_MS,
        "crash-recovery replayed PNG must preserve exact historical created_at_ms"
    );
    assert_eq!(scanned.len(), 1);
    assert_eq!(scanned[0].modified_ms, REPLAY_MTIME_MS);
}

#[tokio::test]
async fn r3_prefer_newer_selects_truly_newer_character_even_when_stale_snapshot_received_later() {
    const T1_MS: u64 = 1_700_000_100_000;
    const T2_MS: u64 = 1_700_000_200_000;

    let temp = tempfile::tempdir().expect("tempdir");
    let server1_root = temp.path().join("lt-server-s1");
    let server2_root = temp.path().join("lt-server-s2");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    for dir in [&server1_root, &server2_root] {
        std::fs::create_dir_all(dir.join("default-user")).unwrap();
    }
    for dir in [&device_a_root, &device_b_root] {
        std::fs::create_dir_all(dir.join("default-user/characters")).unwrap();
    }

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    let png_v1 = encode_test_png([10, 20, 200, 255]);
    let png_v2 = encode_test_png([240, 180, 20, 255]);
    assert_ne!(png_v1, png_v2);

    let write_hero =
        |lib: &SqliteLibrary, root: &Path, name: &str, png: &[u8], ts_ms: u64, revision: i64| {
            let png_path = root.join("default-user/characters/Hero.png");
            std::fs::write(&png_path, png).unwrap();
            set_file_mtime_ms(&png_path, ts_ms);
            let full = serde_json::json!({
                "name": name,
                "avatar": "Hero.png",
                "spec": "chara_card_v2",
                "spec_version": "2.0",
                "data": { "name": name }
            })
            .to_string();
            let shallow = serde_json::json!({ "name": name, "avatar": "Hero.png" }).to_string();
            lib.with_tx(|tx| {
                tx.execute(
                    "INSERT OR REPLACE INTO characters
                    (avatar, name, chat_stem, shallow_json, full_card_json,
                     png_size, png_mtime_ms, png_ctime_ms, updated_at_ms, revision)
                 VALUES ('Hero.png', ?1, 'Hero', ?2, ?3, ?4, ?5, ?5, ?5, ?6)",
                    params![
                        name,
                        shallow,
                        full,
                        png.len() as i64,
                        ts_ms as i64,
                        revision
                    ],
                )
                .map_err(|e| map_sqlite_error("seed Hero character", e))?;
                Ok(())
            })
            .unwrap();
        };

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());

    let s1 = spawn_paired_lt_sync_server(
        &server1_root,
        "R3-6 Staging S1 (V1)",
        events.clone(),
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;
    let s2 = spawn_paired_lt_sync_server(
        &server2_root,
        "R3-6 Main S2 (V2)",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let chars_sel =
        DatasetSelection::new(DATASET_POLICY_VERSION, vec!["character.cards".to_string()]);

    // 1. Device A creates Hero v1 at t1 and pushes to staging server S1.
    write_hero(&lib_a, &device_a_root, "Hero V1", &png_v1, T1_MS, 1);
    run_lt_sync_job(
        &exec_a,
        "r3-6-push-v1-s1",
        &s1.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        chars_sel.clone(),
    )
    .await
    .expect("push Hero V1 to S1");

    // 2. Device A updates Hero to v2 (metadata + new PNG pixels) at t2 and pushes to main server S2.
    write_hero(&lib_a, &device_a_root, "Hero V2", &png_v2, T2_MS, 2);
    run_lt_sync_job(
        &exec_a,
        "r3-6-push-v2-s2",
        &s2.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        chars_sel.clone(),
    )
    .await
    .expect("push Hero V2 to S2");

    // 3. Device B pulls the OLD v1 snapshot from S1 at current wall-clock time (t_now >> T2_MS).
    run_lt_sync_job(
        &exec_b,
        "r3-6-pull-v1-from-s1",
        &s1.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        chars_sel.clone(),
    )
    .await
    .expect("pull Hero V1 onto B");

    let b_png_path = device_b_root.join("default-user/characters/Hero.png");
    assert_eq!(std::fs::read(&b_png_path).unwrap(), png_v1);
    assert_eq!(
        read_file_mtime_ms(&b_png_path),
        T1_MS,
        "v1 PNG received at wall-clock time must keep its true T1_MS mtime"
    );

    // 4. Device B runs PreferNewer pull from S2 (which has v2 at T2_MS > T1_MS).
    run_lt_sync_job(
        &exec_b,
        "r3-6-pull-v2-prefer-newer",
        &s2.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::PreferNewer,
        chars_sel,
    )
    .await
    .expect("PreferNewer pull Hero V2 onto B");

    let (b_name, b_full_card): (String, String) = lib_b
        .with_read(|conn| {
            conn.query_row(
                "SELECT name, full_card_json FROM characters WHERE avatar = 'Hero.png'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| map_sqlite_error("read Hero on B", e))
        })
        .unwrap();
    assert_eq!(
        b_name, "Hero V2",
        "PreferNewer must select truly newer v2 metadata"
    );
    assert!(b_full_card.contains("Hero V2"));
    assert_eq!(
        std::fs::read(&b_png_path).unwrap(),
        png_v2,
        "PreferNewer must select truly newer v2 PNG pixels"
    );
    assert_eq!(read_file_mtime_ms(&b_png_path), T2_MS);

    s1.handle.shutdown();
    s2.handle.shutdown();
}

#[tokio::test]
async fn r3_secrets_api_keys_mirror_revokes_cleared_mcp_auth_headers() {
    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    for dir in [&server_root, &device_a_root, &device_b_root] {
        std::fs::create_dir_all(dir.join("default-user")).unwrap();
    }

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    let regular_secrets = r#"{"api_key_openai":[{"id":"k1","value":"sk-regular-keep"}]}"#;
    lib_a
        .with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO secrets (id, raw_json, updated_at_ms) VALUES (1, ?1, 10000)",
                params![regular_secrets],
            )
            .map_err(|e| map_sqlite_error("seed secrets on A", e))?;
            Ok(())
        })
        .unwrap();
    seed_mcp_server_row(
        &lib_a,
        "srv-revoke",
        "Revocable MCP",
        "https://revoke.example/mcp",
        serde_json::json!({ "Authorization": "Bearer old-token" }),
        10_000,
    );

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let server = spawn_paired_lt_sync_server(
        &server_root,
        "R3-7 Secrets Mirror Revocation",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let mcp_and_secrets = DatasetSelection::new(
        DATASET_POLICY_VERSION,
        vec!["mcp".to_string(), "secrets.api_keys".to_string()],
    );
    let secrets_only =
        DatasetSelection::new(DATASET_POLICY_VERSION, vec!["secrets.api_keys".to_string()]);

    // Initial sync: both A and B have `srv-revoke` with `Authorization: Bearer old-token` + regular API key.
    run_lt_sync_job(
        &exec_a,
        "r3-7-init-push",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        mcp_and_secrets.clone(),
    )
    .await
    .expect("initial push");
    run_lt_sync_job(
        &exec_b,
        "r3-7-init-pull",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        mcp_and_secrets,
    )
    .await
    .expect("initial pull");
    assert_eq!(
        read_mcp_server_json(&lib_b, "srv-revoke")["headers"]["Authorization"],
        "Bearer old-token"
    );

    // Case A: Device A clears `srv-revoke` headers while keeping regular API key in `secrets`.
    seed_mcp_server_row(
        &lib_a,
        "srv-revoke",
        "Revocable MCP",
        "https://revoke.example/mcp",
        serde_json::json!({}),
        30_000,
    );
    run_lt_sync_job(
        &exec_a,
        "r3-7-case-a-push",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Mirror,
        OverwritePolicy::Exact,
        secrets_only.clone(),
    )
    .await
    .expect("Case A push secrets mirror");
    run_lt_sync_job(
        &exec_b,
        "r3-7-case-a-pull",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Mirror,
        OverwritePolicy::Exact,
        secrets_only.clone(),
    )
    .await
    .expect("Case A pull secrets mirror");

    let b_after_case_a = read_mcp_server_json(&lib_b, "srv-revoke");
    assert_eq!(b_after_case_a["endpoint"], "https://revoke.example/mcp");
    assert_mcp_headers_empty(
        &b_after_case_a,
        "Case A: Mirror secrets sync must revoke cleared MCP auth headers",
    );
    let b_secrets_case_a: String = lib_b
        .with_read(|conn| {
            conn.query_row("SELECT raw_json FROM secrets WHERE id = 1", [], |r| {
                r.get(0)
            })
            .map_err(|e| map_sqlite_error("read B secrets after Case A", e))
        })
        .unwrap();
    assert_eq!(
        b_secrets_case_a, regular_secrets,
        "Case A: regular API key must remain intact"
    );

    // Case B: Re-grant token on both devices, then A deletes ALL secrets AND clears ALL MCP headers.
    seed_mcp_server_row(
        &lib_a,
        "srv-revoke",
        "Revocable MCP",
        "https://revoke.example/mcp",
        serde_json::json!({ "Authorization": "Bearer token-case-b" }),
        40_000,
    );
    run_lt_sync_job(
        &exec_a,
        "r3-7-case-b-reseed-push",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Mirror,
        OverwritePolicy::Exact,
        secrets_only.clone(),
    )
    .await
    .expect("Case B reseed push");
    run_lt_sync_job(
        &exec_b,
        "r3-7-case-b-reseed-pull",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Mirror,
        OverwritePolicy::Exact,
        secrets_only.clone(),
    )
    .await
    .expect("Case B reseed pull");
    assert_eq!(
        read_mcp_server_json(&lib_b, "srv-revoke")["headers"]["Authorization"],
        "Bearer token-case-b"
    );

    // Now delete ALL secrets and clear ALL MCP headers on Device A.
    lib_a
        .with_tx(|tx| {
            tx.execute("DELETE FROM secrets", [])
                .map_err(|e| map_sqlite_error("delete all secrets on A", e))?;
            Ok(())
        })
        .unwrap();
    seed_mcp_server_row(
        &lib_a,
        "srv-revoke",
        "Revocable MCP",
        "https://revoke.example/mcp",
        serde_json::json!({}),
        50_000,
    );

    run_lt_sync_job(
        &exec_a,
        "r3-7-case-b-push",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Mirror,
        OverwritePolicy::Exact,
        secrets_only.clone(),
    )
    .await
    .expect("Case B push empty secrets mirror");
    run_lt_sync_job(
        &exec_b,
        "r3-7-case-b-pull",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Mirror,
        OverwritePolicy::Exact,
        secrets_only,
    )
    .await
    .expect("Case B pull empty secrets mirror");

    let b_secrets_count: i64 = lib_b
        .with_read(|conn| {
            conn.query_row("SELECT COUNT(*) FROM secrets", [], |r| r.get(0))
                .map_err(|e| map_sqlite_error("count B secrets after Case B", e))
        })
        .unwrap();
    assert_eq!(
        b_secrets_count, 0,
        "Case B: Mirror delete of secrets.api_keys must remove B's secrets row"
    );
    let b_after_case_b = read_mcp_server_json(&lib_b, "srv-revoke");
    assert_eq!(b_after_case_b["endpoint"], "https://revoke.example/mcp");
    assert_mcp_headers_empty(
        &b_after_case_b,
        "Case B: Mirror delete of secrets.api_keys must also clear B's MCP auth headers",
    );

    server.handle.shutdown();
}

#[tokio::test]
async fn r3_secrets_api_keys_incremental_with_only_mcp_headers_preserves_target_api_keys() {
    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    for dir in [&server_root, &device_a_root, &device_b_root] {
        std::fs::create_dir_all(dir.join("default-user")).unwrap();
    }

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    // Device B has an existing `secrets` row and MCP server `srv-inc` with empty headers.
    let target_secrets = r#"{"api_key_openai":"sk-keep-me"}"#;
    lib_b
        .with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO secrets (id, raw_json, updated_at_ms) VALUES (1, ?1, 10000)",
                params![target_secrets],
            )
            .map_err(|e| map_sqlite_error("seed secrets on B", e))?;
            Ok(())
        })
        .unwrap();
    seed_mcp_server_row(
        &lib_b,
        "srv-inc",
        "Incremental MCP",
        "https://inc.example/mcp",
        serde_json::json!({}),
        10_000,
    );

    // Device A has NO row in `secrets`, ONLY MCP server `srv-inc` with an auth header.
    seed_mcp_server_row(
        &lib_a,
        "srv-inc",
        "Incremental MCP",
        "https://inc.example/mcp",
        serde_json::json!({ "Authorization": "Bearer mcp-only-token" }),
        20_000,
    );

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let server = spawn_paired_lt_sync_server(
        &server_root,
        "R3-8 Secrets Incremental MCP-Only",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let secrets_only =
        DatasetSelection::new(DATASET_POLICY_VERSION, vec!["secrets.api_keys".to_string()]);
    run_lt_sync_job(
        &exec_a,
        "r3-8-push",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        secrets_only.clone(),
    )
    .await
    .expect("push secrets.api_keys (MCP headers only) from A");
    run_lt_sync_job(
        &exec_b,
        "r3-8-pull",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        secrets_only,
    )
    .await
    .expect("pull secrets.api_keys incrementally onto B");

    let b_mcp = read_mcp_server_json(&lib_b, "srv-inc");
    assert_eq!(
        b_mcp["headers"]["Authorization"], "Bearer mcp-only-token",
        "B must receive MCP auth header from A"
    );
    let b_secrets: String = lib_b
        .with_read(|conn| {
            conn.query_row("SELECT raw_json FROM secrets WHERE id = 1", [], |r| {
                r.get(0)
            })
            .map_err(|e| map_sqlite_error("read B secrets after incremental pull", e))
        })
        .unwrap();
    assert_eq!(
        b_secrets, target_secrets,
        "B's existing secrets row MUST be preserved untouched when A had no secrets row"
    );

    server.handle.shutdown();
}

#[tokio::test]
async fn r4_secrets_incremental_preserves_target_only_mcp_headers() {
    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    for dir in [&server_root, &device_a_root, &device_b_root] {
        std::fs::create_dir_all(dir.join("default-user")).unwrap();
    }

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    // Source A updates regular API Keys and has NO MCP Beta.
    let updated_api_keys = r#"{"api_key_openai":"sk-updated-from-a"}"#;
    lib_a
        .with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO secrets (id, raw_json, updated_at_ms) VALUES (1, ?1, 20000)",
                params![updated_api_keys],
            )
            .map_err(|e| map_sqlite_error("seed secrets on A", e))?;
            Ok(())
        })
        .unwrap();

    // Target B has regular API Keys + local-only authenticated MCP Beta.
    lib_b
        .with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO secrets (id, raw_json, updated_at_ms) VALUES (1, ?1, 10000)",
                params![r#"{"api_key_openai":"sk-old-on-b"}"#],
            )
            .map_err(|e| map_sqlite_error("seed secrets on B", e))?;
            Ok(())
        })
        .unwrap();
    seed_mcp_server_row(
        &lib_b,
        "mcp-beta",
        "Local Beta MCP",
        "https://beta.example/mcp",
        serde_json::json!({ "Authorization": "Bearer beta-only" }),
        10_000,
    );

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let server = spawn_paired_lt_sync_server(
        &server_root,
        "R4-1 Secrets Incremental Preserves Target MCP Headers",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let secrets_only =
        DatasetSelection::new(DATASET_POLICY_VERSION, vec!["secrets.api_keys".to_string()]);
    run_lt_sync_job(
        &exec_a,
        "r4-1-push",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        secrets_only.clone(),
    )
    .await
    .expect("push secrets.api_keys from A");
    run_lt_sync_job(
        &exec_b,
        "r4-1-pull",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        secrets_only,
    )
    .await
    .expect("pull secrets.api_keys incrementally onto B");

    let b_secrets: String = lib_b
        .with_read(|conn| {
            conn.query_row("SELECT raw_json FROM secrets WHERE id = 1", [], |r| {
                r.get(0)
            })
            .map_err(|e| map_sqlite_error("read B secrets after R4-1 pull", e))
        })
        .unwrap();
    assert_eq!(
        b_secrets, updated_api_keys,
        "B's regular API keys must update from A"
    );

    let b_beta = read_mcp_server_json(&lib_b, "mcp-beta");
    assert_eq!(
        b_beta["headers"]["Authorization"], "Bearer beta-only",
        "B's local-only MCP Beta auth header MUST remain 100% intact in Incremental mode"
    );

    server.handle.shutdown();
}

#[tokio::test]
async fn r4_secrets_mirror_deletes_absent_api_keys_while_syncing_matching_mcp_headers() {
    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    for dir in [&server_root, &device_a_root, &device_b_root] {
        std::fs::create_dir_all(dir.join("default-user")).unwrap();
    }

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    // Source A has NO `secrets` row, ONLY authenticated MCP Alpha.
    seed_mcp_server_row(
        &lib_a,
        "mcp-alpha",
        "Alpha MCP",
        "https://alpha.example/mcp",
        serde_json::json!({ "Authorization": "Bearer alpha-secret" }),
        20_000,
    );

    // Target B has existing regular API Keys AND MCP Alpha (matching endpoint, empty headers).
    lib_b
        .with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO secrets (id, raw_json, updated_at_ms) VALUES (1, ?1, 10000)",
                params![r#"{"api_key_openai":"sk-old-remove-me"}"#],
            )
            .map_err(|e| map_sqlite_error("seed secrets on B", e))?;
            Ok(())
        })
        .unwrap();
    seed_mcp_server_row(
        &lib_b,
        "mcp-alpha",
        "Alpha MCP",
        "https://alpha.example/mcp",
        serde_json::json!({}),
        10_000,
    );

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let server = spawn_paired_lt_sync_server(
        &server_root,
        "R4-2 Secrets Mirror Deletes Absent API Keys And Syncs MCP Headers",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let secrets_only =
        DatasetSelection::new(DATASET_POLICY_VERSION, vec!["secrets.api_keys".to_string()]);
    run_lt_sync_job(
        &exec_a,
        "r4-2-push",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Mirror,
        OverwritePolicy::Exact,
        secrets_only.clone(),
    )
    .await
    .expect("push secrets.api_keys Mirror from A");
    run_lt_sync_job(
        &exec_b,
        "r4-2-pull",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Mirror,
        OverwritePolicy::Exact,
        secrets_only,
    )
    .await
    .expect("pull secrets.api_keys Mirror onto B");

    let b_secrets_count: i64 = lib_b
        .with_read(|conn| {
            conn.query_row("SELECT COUNT(*) FROM secrets", [], |r| r.get(0))
                .map_err(|e| map_sqlite_error("count B secrets after R4-2 mirror pull", e))
        })
        .unwrap();
    assert_eq!(
        b_secrets_count, 0,
        "B's absent secrets row MUST be deleted in Mirror mode"
    );

    let b_alpha = read_mcp_server_json(&lib_b, "mcp-alpha");
    assert_eq!(
        b_alpha["headers"]["Authorization"], "Bearer alpha-secret",
        "B's matching MCP Alpha MUST receive alpha-secret in the same Mirror sync"
    );

    server.handle.shutdown();
}

// =========================================================================
// Codex R5 Behavioral Acceptance Suite (R4-P1-01: Independent MCP Headers Clock)
// =========================================================================

fn seed_mcp_server_row_with_clocks(
    lib: &SqliteLibrary,
    id: &str,
    display_name: &str,
    endpoint: &str,
    headers: serde_json::Value,
    updated_at_ms: i64,
    headers_updated_at_ms: i64,
) {
    let raw = serde_json::json!({
        "schemaVersion": 1,
        "kind": "tauritavern.mcpServerRegistration",
        "id": id,
        "displayName": display_name,
        "endpoint": endpoint,
        "headers": headers,
        "protocolVersion": "auto",
        "state": "paused"
    })
    .to_string();
    lib.with_tx(|tx| {
        tx.execute(
            "INSERT OR REPLACE INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms, headers_updated_at_ms)
             VALUES (?1, ?2, '{\"tools\":[\"fetch\"]}', ?3, ?4)",
            params![id, raw, updated_at_ms, headers_updated_at_ms],
        )
        .map_err(|e| map_sqlite_error("seed mcp_servers with clocks", e))?;
        Ok(())
    })
    .expect("seed mcp_server with clocks");
}

fn read_mcp_server_clocks(lib: &SqliteLibrary, id: &str) -> (i64, i64) {
    lib.with_read(|conn| {
        conn.query_row(
            "SELECT updated_at_ms, headers_updated_at_ms FROM mcp_servers WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| map_sqlite_error("read mcp_server clocks", e))
    })
    .expect("read mcp_server clocks")
}

#[tokio::test]
async fn r5_secrets_only_mcp_headers_sync_preserves_modified_ms_and_converges_zero_transfer() {
    const REG_TS_A: i64 = 1_700_000_111_000;
    const HEADERS_TS_A: i64 = 1_700_000_333_000;
    const REG_TS_B: i64 = 1_700_000_050_000;

    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    for dir in [&server_root, &device_a_root, &device_b_root] {
        std::fs::create_dir_all(dir.join("default-user")).unwrap();
    }

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    seed_mcp_server_row_with_clocks(
        &lib_a,
        "srv-clock",
        "Clock MCP A",
        "https://clock.example/mcp",
        serde_json::json!({ "Authorization": "Bearer clock-secret-a" }),
        REG_TS_A,
        HEADERS_TS_A,
    );
    seed_mcp_server_row_with_clocks(
        &lib_b,
        "srv-clock",
        "Clock MCP B",
        "https://clock.example/mcp",
        serde_json::json!({}),
        REG_TS_B,
        0,
    );

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let server = spawn_paired_lt_sync_server(
        &server_root,
        "R5-1 MCP Headers Clock Preservation",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let secrets_only =
        DatasetSelection::new(DATASET_POLICY_VERSION, vec!["secrets.api_keys".to_string()]);
    run_lt_sync_job(
        &exec_a,
        "r5-1-push-a",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        secrets_only.clone(),
    )
    .await
    .expect("push secrets.api_keys from A");

    let first_pull = run_lt_sync_job(
        &exec_b,
        "r5-1-pull-b-1",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        secrets_only.clone(),
    )
    .await
    .expect("first pull secrets.api_keys onto B");
    assert!(
        matches!(
            first_pull.outcome,
            SyncJobOutcome::Completed { ref summary } if summary.files_total == 1
        ),
        "expected first pull to transfer 1 McpServerHeaders file, got {:?}",
        first_pull.outcome
    );

    let b_json = read_mcp_server_json(&lib_b, "srv-clock");
    assert_eq!(b_json["headers"]["Authorization"], "Bearer clock-secret-a");
    let (b_reg_ts, b_headers_ts) = read_mcp_server_clocks(&lib_b, "srv-clock");
    assert_eq!(
        b_reg_ts, REG_TS_B,
        "B's registration updated_at_ms MUST stay unchanged during secrets-only sync"
    );
    assert_eq!(
        b_headers_ts, HEADERS_TS_A,
        "B's headers_updated_at_ms MUST match A's exact persisted header clock"
    );

    // Rescan B via SqliteSyncProjection: modified_ms must equal HEADERS_TS_A (not REG_TS_A, REG_TS_B, or wall-clock).
    let b_scanned = SqliteSyncProjection::new(Arc::clone(&lib_b))
        .scan_selected_metadata(
            &|p| p.starts_with("_lumen/records/secrets/mcp_headers/"),
            true,
        )
        .expect("rescan B mcp_headers");
    assert_eq!(b_scanned.len(), 1);
    assert_eq!(
        b_scanned[0].modified_ms, HEADERS_TS_A as u64,
        "rescanned McpServerHeaders modified_ms must equal exact source headers_updated_at_ms"
    );

    // Immediate second Exact pull must converge with 0 transferred files!
    let second_pull = run_lt_sync_job(
        &exec_b,
        "r5-1-pull-b-2",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        secrets_only,
    )
    .await
    .expect("second Exact pull secrets.api_keys onto B");
    assert!(
        matches!(
            second_pull.outcome,
            SyncJobOutcome::Completed { ref summary } if summary.files_total == 0
        ),
        "expected immediate second Exact pull to transfer 0 files, got {:?}",
        second_pull.outcome
    );

    server.handle.shutdown();
}

#[tokio::test]
async fn r5_three_device_prefer_newer_preserves_latest_mcp_headers_across_relay() {
    // Use realistic whole-second epoch ms with strict V1 < V2 < V3 ordering.
    const T_V1: i64 = 1_700_000_001_000;
    const T_V2: i64 = 1_700_000_002_000;
    const T_V3: i64 = 1_700_000_003_000;

    let temp = tempfile::tempdir().expect("tempdir");
    let server_a_root = temp.path().join("lt-server-a");
    let server_c_root = temp.path().join("lt-server-c");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    let device_c_root = temp.path().join("device-c");
    for dir in [
        &server_a_root,
        &server_c_root,
        &device_a_root,
        &device_b_root,
        &device_c_root,
    ] {
        std::fs::create_dir_all(dir.join("default-user")).unwrap();
    }

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");
    let lib_c = SqliteLibrary::open(&device_c_root).expect("open C");

    // Device A: V3 @ T_V3 (latest headers, older registration updated_at_ms = T_V1).
    seed_mcp_server_row_with_clocks(
        &lib_a,
        "srv-relay",
        "Relay MCP",
        "https://relay.example/mcp",
        serde_json::json!({ "Authorization": "Bearer V3-latest" }),
        T_V1,
        T_V3,
    );
    // Device B: V1 @ T_V1 (oldest headers, updated_at_ms = T_V1).
    seed_mcp_server_row_with_clocks(
        &lib_b,
        "srv-relay",
        "Relay MCP",
        "https://relay.example/mcp",
        serde_json::json!({ "Authorization": "Bearer V1-oldest" }),
        T_V1,
        T_V1,
    );
    // Device C: V2 @ T_V2 (older headers than A's V3, even with a much newer registration updated_at_ms).
    seed_mcp_server_row_with_clocks(
        &lib_c,
        "srv-relay",
        "Relay MCP",
        "https://relay.example/mcp",
        serde_json::json!({ "Authorization": "Bearer V2-older" }),
        T_V3 + 60_000,
        T_V2,
    );

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let (exec_c, _, tt_c) = make_executor(&device_c_root, Arc::clone(&lib_c), events.clone());

    let server_a = spawn_paired_lt_sync_server(
        &server_a_root,
        "R5-2 Relay A (V3)",
        events.clone(),
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;
    let server_c = spawn_paired_lt_sync_server(
        &server_c_root,
        "R5-2 Relay C (V2)",
        events,
        &[(&tt_c, "Device C"), (&tt_b, "Device B")],
    )
    .await;

    let secrets_only =
        DatasetSelection::new(DATASET_POLICY_VERSION, vec!["secrets.api_keys".to_string()]);

    // A pushes V3 to server_a; C pushes V2 to server_c.
    run_lt_sync_job(
        &exec_a,
        "r5-2-push-a-v3",
        &server_a.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        secrets_only.clone(),
    )
    .await
    .expect("push V3 from A");
    run_lt_sync_job(
        &exec_c,
        "r5-2-push-c-v2",
        &server_c.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        secrets_only.clone(),
    )
    .await
    .expect("push V2 from C");

    // Step 1: B pulls secrets.api_keys from A -> B gets V3 with headers_updated_at_ms == T_V3.
    run_lt_sync_job(
        &exec_b,
        "r5-2-pull-b-from-a",
        &server_a.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::PreferNewer,
        secrets_only.clone(),
    )
    .await
    .expect("B pulls V3 from A");

    assert_eq!(
        read_mcp_server_json(&lib_b, "srv-relay")["headers"]["Authorization"],
        "Bearer V3-latest"
    );
    assert_eq!(read_mcp_server_clocks(&lib_b, "srv-relay"), (T_V1, T_V3));
    let b_scanned = SqliteSyncProjection::new(Arc::clone(&lib_b))
        .scan_selected_metadata(
            &|p| p.starts_with("_lumen/records/secrets/mcp_headers/"),
            true,
        )
        .expect("rescan B after pulling V3");
    assert_eq!(b_scanned.len(), 1);
    assert_eq!(b_scanned[0].modified_ms, T_V3 as u64);

    // Step 2: B pulls secrets.api_keys with PreferNewer from C (V2 @ T_V2 < T_V3).
    run_lt_sync_job(
        &exec_b,
        "r5-2-pull-b-from-c-prefer-newer",
        &server_c.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::PreferNewer,
        secrets_only,
    )
    .await
    .expect("B pulls V2 from C with PreferNewer");

    // B MUST retain V3 and T_V3 — NOT downgraded to older V2!
    let b_after = read_mcp_server_json(&lib_b, "srv-relay");
    assert_eq!(
        b_after["headers"]["Authorization"], "Bearer V3-latest",
        "PreferNewer MUST retain latest V3 headers instead of being overwritten by older V2"
    );
    assert_eq!(read_mcp_server_clocks(&lib_b, "srv-relay"), (T_V1, T_V3));

    server_a.handle.shutdown();
    server_c.handle.shutdown();
}

#[tokio::test]
async fn r5_mcp_registration_and_catalog_updates_do_not_advance_headers_updated_at_ms() {
    use std::collections::BTreeMap;
    use tt_adapter_storage_core::SqliteMcpServerRepository;
    use tt_domain::models::mcp::{
        McpEndpoint, McpProtocolVersionPreference, McpRegistrationId, McpServerRegistration,
        McpServerState,
    };
    use tt_ports::mcp::McpDiscoveryResult;
    use tt_ports::repositories::mcp_server_repository::McpServerRepository;

    const T_HEADERS_STALE: i64 = 1_700_000_010_000;
    const T_HEADERS_NEWER: i64 = 1_700_000_020_000;

    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("lt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    for dir in [&server_root, &device_a_root, &device_b_root] {
        std::fs::create_dir_all(dir.join("default-user")).unwrap();
    }

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");
    let repo_a = SqliteMcpServerRepository::new(Arc::clone(&lib_a));

    let id_str = "11111111-1111-4111-8111-111111111111";
    let id = McpRegistrationId::parse(id_str).expect("parse id");
    let endpoint = McpEndpoint::parse("https://repo-clock.example/mcp").expect("parse endpoint");
    let stale_headers: BTreeMap<String, String> = [(
        "Authorization".to_string(),
        "Bearer stale-token-from-a".to_string(),
    )]
    .into_iter()
    .collect();

    // 1. Save initial registration via real SqliteMcpServerRepository, then pin both clocks to T_HEADERS_STALE.
    let initial_reg = McpServerRegistration::try_new(
        id.clone(),
        "Initial Name".to_string(),
        endpoint.clone(),
        stale_headers.clone(),
        McpProtocolVersionPreference::Auto,
        McpServerState::Paused,
        BTreeMap::new(),
        BTreeMap::new(),
    )
    .expect("create initial registration");
    repo_a.save(&initial_reg).await.expect("save initial reg");
    let (init_reg_ts, init_headers_ts) = read_mcp_server_clocks(&lib_a, id_str);
    assert!(init_reg_ts > 0);
    assert_eq!(
        init_headers_ts, init_reg_ts,
        "initial save with non-empty headers must initialize headers_updated_at_ms"
    );

    lib_a
        .with_tx(|tx| {
            tx.execute(
                "UPDATE mcp_servers SET updated_at_ms = ?1, headers_updated_at_ms = ?1 WHERE id = ?2",
                params![T_HEADERS_STALE, id_str],
            )
            .map_err(|e| map_sqlite_error("pin historical clocks on A", e))?;
            Ok(())
        })
        .unwrap();

    // 2. Rename registration & change state via real SqliteMcpServerRepository::save (headers & endpoint unchanged).
    let renamed_reg = McpServerRegistration::try_new(
        id.clone(),
        "Renamed MCP Server".to_string(),
        endpoint.clone(),
        stale_headers,
        McpProtocolVersionPreference::Auto,
        McpServerState::Active,
        BTreeMap::new(),
        BTreeMap::new(),
    )
    .expect("create renamed registration");
    repo_a.save(&renamed_reg).await.expect("save renamed reg");

    let (after_rename_reg_ts, after_rename_headers_ts) = read_mcp_server_clocks(&lib_a, id_str);
    assert!(
        after_rename_reg_ts > T_HEADERS_NEWER,
        "rename must advance updated_at_ms to wall-clock ({after_rename_reg_ts} > {T_HEADERS_NEWER})"
    );
    assert_eq!(
        after_rename_headers_ts, T_HEADERS_STALE,
        "non-header registration update MUST NOT advance headers_updated_at_ms"
    );

    // 3. Refresh catalog snapshot via real SqliteMcpServerRepository::save_catalog_snapshot.
    let discovery = McpDiscoveryResult {
        protocol_version: "2025-03-26".to_string(),
        server_name: Some("Renamed MCP Server".to_string()),
        server_version: Some("1.0.0".to_string()),
        tools: Vec::new(),
        diagnostics: Vec::new(),
    };
    repo_a
        .save_catalog_snapshot(&id, &endpoint, &discovery)
        .await
        .expect("save catalog snapshot");
    let (after_cat_reg_ts, after_cat_headers_ts) = read_mcp_server_clocks(&lib_a, id_str);
    assert!(after_cat_reg_ts >= after_rename_reg_ts);
    assert_eq!(
        after_cat_headers_ts, T_HEADERS_STALE,
        "save_catalog_snapshot MUST NOT advance headers_updated_at_ms"
    );

    // 4. Device B has a truly newer header (T_HEADERS_NEWER > T_HEADERS_STALE, while wall-clock updated_at_ms on A >> T_HEADERS_NEWER).
    seed_mcp_server_row_with_clocks(
        &lib_b,
        id_str,
        "Device B MCP",
        "https://repo-clock.example/mcp",
        serde_json::json!({ "Authorization": "Bearer newer-token-on-b" }),
        T_HEADERS_STALE,
        T_HEADERS_NEWER,
    );

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events.clone());
    let server = spawn_paired_lt_sync_server(
        &server_root,
        "R5-3 Registration And Catalog Clock Isolation",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let secrets_only =
        DatasetSelection::new(DATASET_POLICY_VERSION, vec!["secrets.api_keys".to_string()]);
    run_lt_sync_job(
        &exec_a,
        "r5-3-push-a",
        &server.server_device_id,
        SyncIntent::ReplicateLocalToRemote,
        SyncExecutionKind::DirectPush,
        SyncMode::Incremental,
        OverwritePolicy::Exact,
        secrets_only.clone(),
    )
    .await
    .expect("push secrets from A");

    run_lt_sync_job(
        &exec_b,
        "r5-3-pull-b-prefer-newer",
        &server.server_device_id,
        SyncIntent::PullToLocal,
        SyncExecutionKind::Pull,
        SyncMode::Incremental,
        OverwritePolicy::PreferNewer,
        secrets_only,
    )
    .await
    .expect("pull secrets onto B with PreferNewer");

    // Device A's stale header MUST NOT beat Device B's truly newer header!
    let b_after = read_mcp_server_json(&lib_b, id_str);
    assert_eq!(
        b_after["headers"]["Authorization"], "Bearer newer-token-on-b",
        "stale header from A whose registration/catalog was recently touched MUST NOT beat B's truly newer header under PreferNewer"
    );
    assert_eq!(
        read_mcp_server_clocks(&lib_b, id_str),
        (T_HEADERS_STALE, T_HEADERS_NEWER)
    );

    // 5. Verify modifying headers DOES advance headers_updated_at_ms, and clearing headers resets it to 0.
    let updated_headers_reg = McpServerRegistration::try_new(
        id.clone(),
        "Renamed MCP Server".to_string(),
        endpoint.clone(),
        [(
            "Authorization".to_string(),
            "Bearer freshly-rotated-on-a".to_string(),
        )]
        .into_iter()
        .collect(),
        McpProtocolVersionPreference::Auto,
        McpServerState::Active,
        BTreeMap::new(),
        BTreeMap::new(),
    )
    .expect("create updated headers registration");
    repo_a
        .save(&updated_headers_reg)
        .await
        .expect("save rotated headers");
    let (_, after_rotate_headers_ts) = read_mcp_server_clocks(&lib_a, id_str);
    assert!(
        after_rotate_headers_ts > T_HEADERS_NEWER,
        "changing auth headers MUST advance headers_updated_at_ms"
    );

    let cleared_headers_reg = McpServerRegistration::try_new(
        id,
        "Renamed MCP Server".to_string(),
        endpoint,
        BTreeMap::new(),
        McpProtocolVersionPreference::Auto,
        McpServerState::Active,
        BTreeMap::new(),
        BTreeMap::new(),
    )
    .expect("create cleared headers registration");
    repo_a
        .save(&cleared_headers_reg)
        .await
        .expect("save cleared headers");
    let (_, after_clear_headers_ts) = read_mcp_server_clocks(&lib_a, id_str);
    assert_eq!(
        after_clear_headers_ts, 0,
        "clearing auth headers MUST reset headers_updated_at_ms to 0"
    );

    server.handle.shutdown();
}
