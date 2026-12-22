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
    LanSyncServerHandle, spawn_lan_sync_server_with_projection,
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

struct PairedTtSyncServer {
    handle: LanSyncServerHandle,
    server_device_id: DeviceId,
}

async fn spawn_paired_tt_sync_server(
    server_root: &Path,
    server_name: &str,
    events: Arc<dyn SyncHostEvents>,
    clients: &[(&Arc<TtSyncRuntime>, &str)],
) -> PairedTtSyncServer {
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

    let handle = spawn_lan_sync_server_with_projection(
        "127.0.0.1:0".parse().unwrap(),
        server_root.to_path_buf(),
        server_store,
        Arc::new(NoopLanInbound),
        events,
        Arc::new(SqliteTestDatabaseAccess { library: None }),
        None,
    )
    .await
    .expect("spawn TT-Sync transfer server");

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
            .expect("pair client with TT-Sync server");
    }

    PairedTtSyncServer {
        handle,
        server_device_id: server_id.device_id,
    }
}

fn seed_sqlite_node(
    lib: &SqliteLibrary,
    core_json: &str,
    appearance_json: &str,
    secrets_json: &str,
    chat: Option<(&str, &str, &str, &str, &str)>,
) {
    lib.with_tx(|tx| {
        tx.execute(
            "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
             VALUES ('core', ?1, ?2, 10000), ('appearance', ?3, ?4, 10000)",
            params![
                core_json,
                sha256_hex(core_json.as_bytes()),
                appearance_json,
                sha256_hex(appearance_json.as_bytes()),
            ],
        )
        .map_err(|e| map_sqlite_error("seed settings", e))?;
        tx.execute(
            "INSERT OR REPLACE INTO secrets (id, raw_json, updated_at_ms) VALUES (1, ?1, 10000)",
            params![secrets_json],
        )
        .map_err(|e| map_sqlite_error("seed secrets", e))?;

        if let Some((owner_key, stem, integrity, mes, kv_json)) = chat {
            let jsonl = format!(
                "{{\"chat_metadata\":{{\"integrity\":\"{integrity}\"}}}}\n{{\"name\":\"{owner_key}\",\"mes\":\"{mes}\"}}\n"
            );
            let parsed = parse_chat_jsonl_records(jsonl.as_bytes())?;
            upsert_parsed_chat_in_tx(tx, "character", owner_key, stem, &parsed, 20000)?;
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
    let tt_runtime = Arc::new(TtSyncRuntime::new(root.to_path_buf(), user_dir));
    let discovery = LanPeerDiscovery::new(events.clone());
    let db_access: Arc<dyn DatabaseFileAccess> = Arc::new(SqliteTestDatabaseAccess {
        library: Some(Arc::clone(&lib)),
    });
    let projection: Arc<dyn SyncPrimaryStorageProjection> =
        Arc::new(SqliteSyncProjection::new(lib));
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
async fn tt_sync_selective_chats_transfers_chats_without_secrets_and_preserves_receiver_unselected_data()
 {
    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("tt-server");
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
            "Hello from Device A via TT-Sync",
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

    // Start a real TT-Sync v2 transfer server backed by `server_root` (no SQLite projection on server).
    let paired_server = spawn_paired_tt_sync_server(
        &server_root,
        "Test TT-Sync",
        events.clone(),
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    let chats_only = DatasetSelection::new(
        DATASET_POLICY_VERSION,
        vec!["chat.character.history".to_string()],
    );

    // 1. Device A pushes ONLY `chat.character.history` to remote TT-Sync server.
    let push_report = exec_a
        .execute(SyncJob {
            id: "tt-push-chats".to_string(),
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
        .expect("TT-Sync push chats");
    assert!(matches!(
        push_report.outcome,
        SyncJobOutcome::Completed { ref summary } if summary.files_total == 2
    ));

    // Verify wire/server artifact isolation: chats & KV uploaded, secrets/settings/library.db absent!
    assert!(
        server_root
            .join("default-user/chats/Alice/story1.jsonl")
            .is_file()
    );
    assert!(
        server_root
            .join("default-user/chats/Alice/.tauritavern/integ-a/ext1/memo.json")
            .is_file()
    );
    assert!(!server_root.join("default-user/secrets.json").exists());
    assert!(!server_root.join("default-user/settings.json").exists());
    assert!(!server_root.join("_tauritavern/library.db").exists());

    // 2. Device B pulls ONLY `chat.character.history` from remote TT-Sync server.
    let pull_report = exec_b
        .execute(SyncJob {
            id: "tt-pull-chats".to_string(),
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
        .expect("TT-Sync pull chats");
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
            "Hello from Device A via TT-Sync".to_string()
        )]
    );
    assert_eq!(
        b_state.kvs,
        vec![("Alice".to_string(), r#"{"from":"A"}"#.to_string())]
    );
    assert!(
        !device_b_root
            .join("default-user/chats/Alice/story1.jsonl")
            .exists(),
        "SQLite sync commit must not leave flat shadow chat files on disk"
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

    // 2. Peer B pulls ONLY independent setting scope `settings.appearance` (per Sync.md:33+).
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readonly_chat_projection_excludes_archive_swap_and_reopen_reads_only_new_db() {
    use std::future::{Future, poll_fn};
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::Poll;

    let temp = tempfile::tempdir().expect("tempdir");
    let live_root = temp.path().join("live");
    let replacement_root = temp.path().join("replacement");
    std::fs::create_dir_all(live_root.join("default-user")).unwrap();
    std::fs::create_dir_all(replacement_root.join("default-user")).unwrap();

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
                    if rel.starts_with("default-user/chats/") {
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
        .find(|f| f.relative_path == "default-user/chats/Alice/story1.jsonl")
        .expect("old chat projected");
    assert!(
        String::from_utf8_lossy(&old_chat_file.bytes).contains("FROM_OLD_DB"),
        "in-flight projection should finish reading pre-swap snapshot"
    );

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
        projection.project_selected(&|rel| rel.starts_with("default-user/chats/"), false)
    })
    .await
    .unwrap()
    .expect("project after swap");
    let new_chat_file = projected_after
        .iter()
        .find(|f| f.relative_path == "default-user/chats/Alice/story1.jsonl")
        .expect("new chat projected");
    assert!(String::from_utf8_lossy(&new_chat_file.bytes).contains("FROM_NEW_DB"));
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
    let server_root = temp.path().join("tt-server");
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

    let paired_server = spawn_paired_tt_sync_server(
        &server_root,
        "Test TT-Sync",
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
        "selective TT-Sync pull + reconcile must keep live SQLite connections open"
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
async fn tt_sync_zero_fork_extensions_store_syncs_tavern_helper_scripts_and_mcp_servers() {
    use tt_domain::models::script::compute_script_sha256;

    let temp = tempfile::tempdir().expect("tempdir");
    let server_root = temp.path().join("tt-server");
    let device_a_root = temp.path().join("device-a");
    let device_b_root = temp.path().join("device-b");
    std::fs::create_dir_all(server_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_a_root.join("default-user")).unwrap();
    std::fs::create_dir_all(device_b_root.join("default-user")).unwrap();

    let events: Arc<dyn SyncHostEvents> = Arc::new(NoopSyncHostEvents);
    let lib_a = SqliteLibrary::open(&device_a_root).expect("open A");
    let lib_b = SqliteLibrary::open(&device_b_root).expect("open B");

    let script_code = "eventOn('message_sent', () => {});";
    let script_sha = compute_script_sha256(script_code);
    lib_a
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO scripts (
                    scope_kind, owner_id, id, parent_id, is_folder, name, enabled,
                    content, content_sha256, approved_sha256, info, button_enabled,
                    buttons_json, data_json, export_with_json, display_order, updated_at_ms
                 ) VALUES
                    ('global', '', 'th-global', NULL, 0, 'Global Helper', 1, ?1, ?2, ?2, 'desc', 1, '[]', '{\"flag\":true}', '{\"data\":true,\"button\":true}', 0, 5000),
                    ('character', 'Seraphina', 'th-char', NULL, 0, 'Char Helper', 1, ?1, ?2, ?2, '', 1, '[{\"name\":\"Act\",\"visible\":true}]', '{}', '{\"data\":true,\"button\":true}', 0, 5100)",
                params![script_code, script_sha],
            )
            .map_err(|e| map_sqlite_error("seed scripts on A", e))?;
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

    // Unmodified disk-backed TT-Sync v2.6.0 server (no projection, upstream dataset policy).
    let paired_server = spawn_paired_tt_sync_server(
        &server_root,
        "Upstream TT-Sync 2.6.0",
        events,
        &[(&tt_a, "Device A"), (&tt_b, "Device B")],
    )
    .await;

    // Standard upstream `extensions.store` dataset (enabled in `tauritavern.default`).
    let selection =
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
                    selection: selection.clone(),
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("push extensions.store from A to unmodified TT-Sync server");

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
                    selection,
                    overwrite_policy: OverwritePolicy::Exact,
                    require_bundle_zstd: true,
                },
            },
        })
        .await
        .expect("pull extensions.store from unmodified TT-Sync server to B");
    assert_eq!(lib_a.reopen_epoch(), epoch_a_before);
    assert_eq!(lib_b.reopen_epoch(), epoch_b_before);

    // Verify scripts (with device-local approved_sha256 stripped), MCP server+catalog, and extension_kv all arrived on B.
    lib_b
        .with_read(|conn| {
            let scripts: Vec<(String, String, String, Option<String>)> = {
                let mut stmt = conn
                    .prepare(
                        "SELECT scope_kind, owner_id, id, approved_sha256
                         FROM scripts ORDER BY scope_kind ASC, owner_id ASC, id ASC",
                    )
                    .map_err(|e| map_sqlite_error("prepare B scripts", e))?;
                stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                    .map_err(|e| map_sqlite_error("query B scripts", e))?
                    .collect::<Result<_, _>>()
                    .map_err(|e| map_sqlite_error("collect B scripts", e))?
            };
            assert_eq!(
                scripts,
                vec![
                    (
                        "character".to_string(),
                        "Seraphina".to_string(),
                        "th-char".to_string(),
                        None,
                    ),
                    (
                        "global".to_string(),
                        "".to_string(),
                        "th-global".to_string(),
                        None,
                    ),
                ]
            );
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
async fn e1_end_to_end_selective_tt_sync_pull_uses_disk_staging_populates_projection_cache_and_emits_scoped_sync_applied()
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
    let server_root = temp.path().join("tt-server");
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
    let world_json = br#"{"entries":{"0":{"uid":0,"key":["e1"],"comment":"E1 Lore","content":"Cached lorebook content"}}}"#;
    let proj_a = SqliteSyncProjection::new(Arc::clone(&lib_a));
    proj_a
        .apply_mutations(
            &[tt_ports::sync::SyncProjectedMutation::Upsert {
                relative_path: "default-user/worlds/E1World.json".to_string(),
                bytes: world_json.to_vec(),
                modified_ms: 15_000,
            }],
            true,
        )
        .expect("seed world book on A");

    seed_sqlite_node(
        &lib_b,
        r#"{"marker":"B-core-untouched"}"#,
        r#"{"theme":"B-light-untouched"}"#,
        r#"{"api_key_openai":[{"id":"b","value":"sk-SECRET-B"}]}"#,
        None,
    );

    let (exec_a, _, tt_a) = make_executor(&device_a_root, Arc::clone(&lib_a), noop_events.clone());
    let (exec_b, _, tt_b) = make_executor(&device_b_root, Arc::clone(&lib_b), events_trait.clone());

    let paired_server = spawn_paired_tt_sync_server(
        &server_root,
        "E1 TT-Sync Server",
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
