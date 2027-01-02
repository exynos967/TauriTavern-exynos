use std::collections::BTreeMap;
use std::sync::Arc;

use tt_adapter_storage_core::ALL_SYNC_PRESET_BUCKETS;
use tt_adapter_storage_core::sqlite::SqliteLibrary;
use tt_adapter_storage_core::sqlite::rusqlite::params;
use tt_domain::errors::DomainError;
use tt_ports::sync::{
    SyncPrimaryStorageProjection, SyncProjectedFile, SyncProjectedMutation, SyncStagedPayloadReader,
};

use crate::repositories::character_avatar_outbox::enqueue_pending_avatar_write_in_tx;

use super::envelope::{
    LREC_FORMAT_VERSION, LREC_MAGIC, LumenRecordPayload, MAX_RECORD_COMPRESSED_BYTES,
    MAX_RECORD_UNCOMPRESSED_BYTES, RECORD_SCHEMA_VERSION, decode_record, decode_record_with_limit,
    decode_record_with_limits, encode_record, encode_record_with_limit,
};
use super::key_codec::{KEY_CHUNK_LEN, decode_record_key, encode_record_path};
use super::read_unbound_staged_file_safely_with_limit;
use super::targets::{
    PATH_SECRETS_API_KEYS, PATH_SETTINGS_APPEARANCE, PATH_SETTINGS_CORE, PATH_SETTINGS_LAYOUT,
    PATH_SETTINGS_PERSONA_STATE, PATH_SETTINGS_PRESETS, PREFIX_AGENT_PERSISTENT_STATES,
    PREFIX_AGENT_PROFILES, PREFIX_AGENT_RUNS_CHECKPOINTS, PREFIX_AGENT_RUNS_CONTEXT,
    PREFIX_AGENT_RUNS_JOURNAL, PREFIX_AGENT_RUNS_TASKS, PREFIX_CHARACTER_AVATAR_PNG,
    PREFIX_CHARACTERS, PREFIX_CHAT_BACKUPS, PREFIX_CHAT_STORE_CHARACTER, PREFIX_CHAT_STORE_GROUP,
    PREFIX_CHATS_CHARACTER, PREFIX_CHATS_GROUP, PREFIX_EXTENSION_KV, PREFIX_GROUPS,
    PREFIX_LLM_CONNECTIONS, PREFIX_MCP, PREFIX_MOVING_UI, PREFIX_QUICK_REPLIES,
    PREFIX_SECRETS_MCP_HEADERS, PREFIX_SETTINGS_SNAPSHOTS, PREFIX_THEMES, PREFIX_WORLD_BOOKS,
    PREFIX_WORLD_COMPILER_IR, preset_record_path, preset_slug_for_bucket,
};
use super::{SqliteSyncProjection, world_info};

fn open_test_library() -> (tempfile::TempDir, Arc<SqliteLibrary>) {
    let dir = tempfile::tempdir().expect("create tempdir");
    let lib = SqliteLibrary::open(dir.path()).expect("open sqlite library");
    (dir, lib)
}

fn to_upsert_mutations(files: &[SyncProjectedFile]) -> Vec<SyncProjectedMutation> {
    files
        .iter()
        .map(|f| SyncProjectedMutation::Upsert {
            relative_path: f.relative_path.clone(),
            bytes: f.bytes.clone(),
            modified_ms: f.modified_ms,
        })
        .collect()
}

fn assert_scan_matches_project(
    projection: &SqliteSyncProjection,
    include_path: &(dyn Fn(&str) -> bool + Sync),
) -> Vec<SyncProjectedFile> {
    let projected = projection
        .project_selected(include_path, true)
        .expect("project_selected");
    let scanned = projection
        .scan_selected_metadata(include_path, true)
        .expect("scan_selected_metadata");

    let proj_map: BTreeMap<_, _> = projected
        .iter()
        .map(|f| {
            (
                f.relative_path.as_str(),
                (f.bytes.len() as u64, f.modified_ms),
            )
        })
        .collect();
    let scan_map: BTreeMap<_, _> = scanned
        .iter()
        .map(|e| (e.relative_path.as_str(), (e.size_bytes, e.modified_ms)))
        .collect();
    assert_eq!(
        scan_map, proj_map,
        "scan metadata must match exact projected bytes"
    );

    for file in &projected {
        let read_back = projection
            .read_projected_file(&file.relative_path, true)
            .expect("read_projected_file")
            .unwrap_or_else(|| panic!("missing read_projected_file for {}", file.relative_path));
        assert_eq!(read_back.bytes, file.bytes);
        assert_eq!(read_back.modified_ms, file.modified_ms);
    }
    projected
}

#[test]
fn envelope_roundtrip_and_rejects_bad_magic_version_and_zip_bomb() {
    let payload = LumenRecordPayload::Theme {
        schema_version: RECORD_SCHEMA_VERSION,
        name: "Nocturne".to_owned(),
        raw_json: r##"{"bg":"#111111","fg":"#eeeeee"}"##.to_owned(),
        updated_at_ms: 1_700_000_000_000,
    };
    let encoded_a = encode_record(&payload).expect("encode_record A");
    let encoded_b = encode_record(&payload).expect("encode_record B");
    assert_eq!(encoded_a, encoded_b, "encoding must be deterministic");
    assert_eq!(&encoded_a[..4], LREC_MAGIC);
    assert_eq!(
        u16::from_le_bytes([encoded_a[4], encoded_a[5]]),
        LREC_FORMAT_VERSION
    );
    assert_eq!(decode_record(&encoded_a).expect("decode"), payload);

    // Truncated header
    assert!(matches!(
        decode_record(b"LRE"),
        Err(DomainError::InvalidData(_))
    ));

    // Wrong magic
    let mut bad_magic = encoded_a.clone();
    bad_magic[0] = b'X';
    assert!(matches!(
        decode_record(&bad_magic),
        Err(DomainError::InvalidData(_))
    ));

    // Wrong format version
    let mut bad_ver = encoded_a.clone();
    bad_ver[4..6].copy_from_slice(&2u16.to_le_bytes());
    assert!(matches!(
        decode_record(&bad_ver),
        Err(DomainError::InvalidData(_))
    ));

    // Unsupported schema_version inside valid LREC envelope
    let future_payload = LumenRecordPayload::Theme {
        schema_version: 99,
        name: "Future".to_owned(),
        raw_json: "{}".to_owned(),
        updated_at_ms: 1,
    };
    let future_bytes = encode_record(&future_payload).expect("encode future");
    assert!(matches!(
        decode_record(&future_bytes),
        Err(DomainError::InvalidData(_))
    ));

    // Zip-bomb protection: highly compressible 64 KiB JSON rejected under 1024-byte cap
    let big_payload = LumenRecordPayload::Theme {
        schema_version: RECORD_SCHEMA_VERSION,
        name: "Bomb".to_owned(),
        raw_json: format!(r#"{{"pad":"{}"}}"#, "A".repeat(65_536)),
        updated_at_ms: 1,
    };
    let compressed_bomb = encode_record(&big_payload).expect("encode big");
    assert!(
        compressed_bomb.len() < 512,
        "zstd should compress repetitive payload well below 512 bytes"
    );
    assert!(matches!(
        decode_record_with_limit(&compressed_bomb, 1024),
        Err(DomainError::InvalidData(_))
    ));
}

#[test]
fn key_codec_roundtrip_edge_cases_and_malformed_rejection() {
    let tricky_single_keys = [
        "Alice.png",
        "alice.png", // case-sensitivity distinction
        "a/b\\c/../:CON",
        "NUL",
        "角色名_日本語_한국어_🎭",
        "caf\u{00E9}",                   // NFC
        "cafe\u{0301}",                  // NFD
        &"long_key_segment_".repeat(20), // > 300 bytes -> multi-chunk `k_.../k_...`
    ];
    let mut seen_paths = std::collections::HashSet::new();
    for key in tricky_single_keys {
        let path = encode_record_path(PREFIX_WORLD_BOOKS, &[key]);
        assert!(
            seen_paths.insert(path.clone()),
            "distinct key '{key}' must map to a unique path"
        );
        let rest = path
            .strip_prefix(&format!("{PREFIX_WORLD_BOOKS}/"))
            .expect("prefix");
        for seg in rest.strip_suffix(".lrec.zst").unwrap().split('/') {
            assert!(seg.starts_with("k_"));
            assert!(seg.len() <= 2 + KEY_CHUNK_LEN);
        }
        let decoded = decode_record_key::<1>(rest).expect("decode single key");
        assert_eq!(decoded, [key.to_owned()]);
    }

    // Long key must span multiple 180-char `k_` chunks
    let long_key = "x".repeat(260);
    let long_path = encode_record_path(PREFIX_WORLD_BOOKS, &[&long_key]);
    let long_rest = long_path
        .strip_prefix(&format!("{PREFIX_WORLD_BOOKS}/"))
        .unwrap();
    let chunk_count = long_rest.split('/').count();
    assert!(chunk_count >= 2, "expected >=2 chunks, got {chunk_count}");
    assert_eq!(decode_record_key::<1>(long_rest), Some([long_key]));

    // Multi-part key (4 parts)
    let path4 = encode_record_path(
        PREFIX_CHAT_STORE_CHARACTER,
        &["Alice/1", "id:2", "ns\\3", "..CON"],
    );
    let rest4 = path4
        .strip_prefix(&format!("{PREFIX_CHAT_STORE_CHARACTER}/"))
        .unwrap();
    assert_eq!(
        decode_record_key::<4>(rest4),
        Some([
            "Alice/1".to_owned(),
            "id:2".to_owned(),
            "ns\\3".to_owned(),
            "..CON".to_owned(),
        ])
    );
    // Wrong arity rejected
    assert_eq!(decode_record_key::<3>(rest4), None);

    // Malformed / non-canonical inputs rejected
    let valid_a_path = encode_record_path(PREFIX_WORLD_BOOKS, &["a"]);
    let valid_a_rest = valid_a_path
        .strip_prefix(&format!("{PREFIX_WORLD_BOOKS}/"))
        .unwrap();
    assert_eq!(decode_record_key::<1>(valid_a_rest), Some(["a".to_owned()]));
    assert_eq!(decode_record_key::<1>(""), None);
    assert_eq!(decode_record_key::<1>(".lrec.zst"), None);
    assert_eq!(decode_record_key::<1>("k_.lrec.zst"), None);
    assert_eq!(decode_record_key::<1>("bad_prefix.lrec.zst"), None);
    assert_eq!(
        decode_record_key::<1>(valid_a_rest.strip_suffix(".lrec.zst").unwrap()),
        None
    ); // missing .lrec.zst
    assert_eq!(
        decode_record_key::<1>(&valid_a_rest.to_ascii_uppercase()),
        None
    ); // uppercase Base32 rejected
    assert_eq!(decode_record_key::<1>("k_l4rgg==.lrec.zst"), None); // padding '=' rejected
    assert_eq!(decode_record_key::<1>("k_l4rg/k_g.lrec.zst"), None); // non-canonical split < 180
    assert_eq!(decode_record_key::<1>("k_!!!invalid!!!.lrec.zst"), None);
}

#[test]
fn owns_sync_path_accepts_only_valid_lumen_records_and_rejects_disk_pngs() {
    let (dir, lib) = open_test_library();
    let projection = SqliteSyncProjection::new(Arc::clone(&lib));

    // Singletons
    for p in [
        PATH_SETTINGS_CORE,
        PATH_SETTINGS_APPEARANCE,
        PATH_SETTINGS_PRESETS,
        PATH_SETTINGS_LAYOUT,
        PATH_SETTINGS_PERSONA_STATE,
        PATH_SECRETS_API_KEYS,
    ] {
        assert!(projection.owns_sync_path(p), "must own singleton {p}");
    }

    // All variable-key domains
    let valid_paths = vec![
        encode_record_path(PREFIX_CHARACTERS, &["Alice.png"]),
        encode_record_path(PREFIX_CHATS_CHARACTER, &["Alice", "chat_1"]),
        encode_record_path(PREFIX_CHAT_STORE_CHARACTER, &["Alice", "id", "ns", "k"]),
        encode_record_path(PREFIX_GROUPS, &["grp1"]),
        encode_record_path(PREFIX_CHATS_GROUP, &["gchat_1"]),
        encode_record_path(PREFIX_CHAT_STORE_GROUP, &["id", "ns", "k"]),
        encode_record_path(PREFIX_WORLD_BOOKS, &["LoreBook"]),
        encode_record_path(PREFIX_WORLD_COMPILER_IR, &["LoreBook"]),
        encode_record_path(PREFIX_QUICK_REPLIES, &["QR1"]),
        encode_record_path(PREFIX_THEMES, &["Dark"]),
        encode_record_path(PREFIX_MOVING_UI, &["Layout1"]),
        encode_record_path(PREFIX_MCP, &["srv1"]),
        encode_record_path(PREFIX_SECRETS_MCP_HEADERS, &["srv1"]),
        encode_record_path(PREFIX_EXTENSION_KV, &["ns", "tbl", "key"]),
        encode_record_path(PREFIX_CHAT_BACKUPS, &["bak1.jsonl"]),
        encode_record_path(PREFIX_SETTINGS_SNAPSHOTS, &["snap1"]),
        encode_record_path(PREFIX_AGENT_PROFILES, &["prof1"]),
        encode_record_path(PREFIX_LLM_CONNECTIONS, &["conn1"]),
        encode_record_path(PREFIX_AGENT_PERSISTENT_STATES, &["ws1", "st1"]),
        encode_record_path(PREFIX_AGENT_RUNS_JOURNAL, &["ws1", "run1"]),
        encode_record_path(PREFIX_AGENT_RUNS_CONTEXT, &["ws1", "run1"]),
        encode_record_path(PREFIX_AGENT_RUNS_TASKS, &["ws1", "run1"]),
        encode_record_path(PREFIX_AGENT_RUNS_CHECKPOINTS, &["ws1", "run1"]),
    ];
    for p in valid_paths {
        assert!(projection.owns_sync_path(&p), "must own {p}");
    }

    assert_eq!(ALL_SYNC_PRESET_BUCKETS.len(), 8);
    for bucket in ALL_SYNC_PRESET_BUCKETS {
        let slug = preset_slug_for_bucket(bucket).expect("slug for preset bucket");
        let p = preset_record_path(slug, "Default");
        assert!(projection.owns_sync_path(&p), "must own preset {p}");
    }

    // Without characters_dir, character avatar PNGs are NOT owned; legacy non-_lumen paths are NOT owned.
    for rejected in [
        "default-user/characters/Alice.png",
        "default-user/characters/角色.PNG",
        "default-user/characters/Alice/smile.png",
        "default-user/settings.json",
        "default-user/secrets.json",
        "default-user/worlds/Book.json",
        "default-user/worlds/.tauritavern/Book.l1.json",
        "_tauritavern/mcp/registrations/s1.json",
    ] {
        assert!(
            !projection.owns_sync_path(rejected),
            "must NOT own {rejected}"
        );
    }

    // With characters_dir configured, top-level character PNGs ARE owned while subdirectories are NOT.
    let proj_with_chars =
        SqliteSyncProjection::new(lib).with_characters_dir(dir.path().join("characters"));
    assert!(proj_with_chars.owns_sync_path("default-user/characters/Alice.png"));
    assert!(proj_with_chars.owns_sync_path("default-user/characters/角色.PNG"));
    assert!(!proj_with_chars.owns_sync_path("default-user/characters/Alice/smile.png"));
    assert!(!proj_with_chars.owns_sync_path("default-user/characters/notes.txt"));

    // Reserved `_lumen/records` namespace is ALWAYS owned (fail-closed) even when malformed!
    for malformed in [
        "_lumen/records",
        "_lumen/records/unknown/k_l4rgg.lrec.zst",
        "_lumen/records/presets/bogus/k_l4rgg.lrec.zst",
        "_lumen/records/world_books/bad.lrec.zst",
    ] {
        assert!(
            projection.owns_sync_path(malformed),
            "reserved namespace path {malformed} MUST be owned fail-closed"
        );
        assert!(
            matches!(
                projection.read_projected_file(malformed, true),
                Err(DomainError::InvalidData(_))
            ),
            "malformed reserved path {malformed} MUST fail closed on read"
        );
    }
}

#[test]
fn settings_and_secrets_roundtrip_and_opt_in_isolation() {
    let (_d1, src_lib) = open_test_library();
    let (_d2, dst_lib) = open_test_library();

    src_lib
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO settings_sections (section, raw_json, sha256, updated_at_ms) VALUES
                    ('core', '{\"theme\":\"dark\"}', 'h1', 1000),
                    ('appearance', '{\"fontSize\":14}', 'h2', 1100),
                    ('presets', '{\"active\":\"default\"}', 'h3', 1200),
                    ('layout', '{\"sidebar\":true}', 'h4', 1300),
                    ('persona_state', '{\"user\":\"Hero\"}', 'h5', 1400)",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO native_settings (key, raw_json, updated_at_ms) VALUES
                    ('global_variables_v1', '{\"gold\":500}', 1050),
                    ('tauritavern', '{\"locale\":\"zh-CN\"}', 1080),
                    ('dynamic_theme', '{\"accent\":\"#00ffaa\"}', 1150)",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO secrets (id, raw_json, updated_at_ms) VALUES (1, '{\"api_key_openai\":\"sk-secret\"}', 2000)",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    // Pre-seed destination with distinct local secrets & legacy template_global_vars
    dst_lib
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO secrets (id, raw_json, updated_at_ms) VALUES (1, '{\"api_key_openai\":\"sk-local\"}', 500)",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO native_settings (key, raw_json, updated_at_ms) VALUES ('template_global_vars', '{\"stale\":1}', 400)",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    let src_proj = SqliteSyncProjection::new(Arc::clone(&src_lib));
    let dst_proj = SqliteSyncProjection::new(Arc::clone(&dst_lib));

    // Project settings WITHOUT secrets
    let settings_only =
        assert_scan_matches_project(&src_proj, &|p| p.starts_with("_lumen/records/settings/"));
    assert_eq!(settings_only.len(), 5);
    assert!(
        settings_only
            .iter()
            .all(|f| f.relative_path != PATH_SECRETS_API_KEYS)
    );

    dst_proj
        .apply_mutations(&to_upsert_mutations(&settings_only), true)
        .expect("apply settings");

    dst_lib
        .with_read(|conn| {
            let core: String = conn
                .query_row(
                    "SELECT raw_json FROM settings_sections WHERE section = 'core'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(core, r#"{"theme":"dark"}"#);
            let globals: String = conn
                .query_row(
                    "SELECT raw_json FROM native_settings WHERE key = 'global_variables_v1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(globals, r#"{"gold":500}"#);
            let legacy_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM native_settings WHERE key = 'template_global_vars'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                legacy_count, 0,
                "legacy template_global_vars must be cleared"
            );
            let tt: String = conn
                .query_row(
                    "SELECT raw_json FROM native_settings WHERE key = 'tauritavern'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(tt, r#"{"locale":"zh-CN"}"#);
            let dyn_theme: String = conn
                .query_row(
                    "SELECT raw_json FROM native_settings WHERE key = 'dynamic_theme'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(dyn_theme, r##"{"accent":"#00ffaa"}"##);
            // Local secrets untouched!
            let secret: String = conn
                .query_row("SELECT raw_json FROM secrets WHERE id = 1", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(secret, r#"{"api_key_openai":"sk-local"}"#);
            Ok(())
        })
        .unwrap();

    // Now opt-in to secrets explicitly
    let secrets_only = assert_scan_matches_project(&src_proj, &|p| p == PATH_SECRETS_API_KEYS);
    assert_eq!(secrets_only.len(), 1);
    dst_proj
        .apply_mutations(&to_upsert_mutations(&secrets_only), true)
        .expect("apply secrets");
    dst_lib
        .with_read(|conn| {
            let secret: String = conn
                .query_row("SELECT raw_json FROM secrets WHERE id = 1", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(secret, r#"{"api_key_openai":"sk-secret"}"#);
            Ok(())
        })
        .unwrap();
}

#[test]
fn characters_roundtrip_zero_png_reencoding_and_disk_stats_refresh() {
    let (src_dir, src_lib) = open_test_library();
    let (dst_dir, dst_lib) = open_test_library();
    let src_chars_dir = src_dir.path().join("default-user/characters");
    let dst_chars_dir = dst_dir.path().join("default-user/characters");
    std::fs::create_dir_all(&src_chars_dir).unwrap();
    std::fs::create_dir_all(&dst_chars_dir).unwrap();

    let fake_png_bytes = b"\x89PNG\r\n\x1a\nPURE_STATIC_AVATAR_BYTES";
    // Queue a pending outbox avatar on source to confirm outbound scan drains it to disk!
    src_lib
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO characters (
                    avatar, name, chat_stem, shallow_json, full_card_json,
                    png_size, png_mtime_ms, png_ctime_ms, updated_at_ms, revision
                 ) VALUES (
                    'Alice.png', 'Alice', 'Alice - 2026', '{\"name\":\"Alice\"}',
                    '{\"spec\":\"chara_card_v2\",\"data\":{\"name\":\"Alice\"}}',
                    10, 100, 500, 2000, 3
                 )",
                [],
            )
            .unwrap();
            let _ = enqueue_pending_avatar_write_in_tx(tx, "Alice.png", fake_png_bytes, 2000)?;
            Ok(())
        })
        .unwrap();

    let src_proj =
        SqliteSyncProjection::new(Arc::clone(&src_lib)).with_characters_dir(src_chars_dir.clone());
    let projected = assert_scan_matches_project(&src_proj, &|p| {
        p.starts_with(&format!("{PREFIX_CHARACTERS}/"))
    });
    assert_eq!(projected.len(), 1);
    assert_eq!(
        projected[0].relative_path,
        encode_record_path(PREFIX_CHARACTERS, &["Alice.png"])
    );
    // Outbox must have been drained to disk!
    assert_eq!(
        std::fs::read(src_chars_dir.join("Alice.png")).unwrap(),
        fake_png_bytes
    );

    // Pre-place pure PNG on destination disk (as LT-Sync static disk file sync would do)
    let dst_png_bytes = b"\x89PNG\r\n\x1a\nDEST_PURE_PNG_FILE_CONTENT";
    std::fs::write(dst_chars_dir.join("Alice.png"), dst_png_bytes).unwrap();

    let dst_proj =
        SqliteSyncProjection::new(Arc::clone(&dst_lib)).with_characters_dir(dst_chars_dir.clone());
    dst_proj
        .apply_mutations(&to_upsert_mutations(&projected), true)
        .expect("apply character upsert");

    dst_lib
        .with_read(|conn| {
            let (name, chat_stem, png_size, png_mtime_ms, png_ctime_ms): (
                String,
                Option<String>,
                i64,
                i64,
                i64,
            ) = conn
                .query_row(
                    "SELECT name, chat_stem, png_size, png_mtime_ms, png_ctime_ms
                     FROM characters WHERE avatar = 'Alice.png'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .unwrap();
            assert_eq!(name, "Alice");
            assert_eq!(chat_stem.as_deref(), Some("Alice - 2026"));
            assert_eq!(png_size, dst_png_bytes.len() as i64);
            assert!(png_mtime_ms > 0);
            assert_eq!(png_ctime_ms, 500);

            // Outbox MUST remain untouched (0 pending ops)
            let pending_ops: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM pending_character_avatar_ops",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(pending_ops, 0);
            Ok(())
        })
        .unwrap();

    // Pure disk PNG was NEVER touched or re-encoded
    assert_eq!(
        std::fs::read(dst_chars_dir.join("Alice.png")).unwrap(),
        dst_png_bytes
    );

    // Delete character row directly without touching disk PNG or avatar outbox
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Delete {
                relative_path: projected[0].relative_path.clone(),
            }],
            true,
        )
        .expect("delete character");
    dst_lib
        .with_read(|conn| {
            let count: i64 = conn
                .query_row("SELECT COUNT(*) FROM characters", [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 0);
            let pending_ops: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM pending_character_avatar_ops",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(pending_ops, 0);
            Ok(())
        })
        .unwrap();
    assert!(dst_chars_dir.join("Alice.png").exists());
}

#[test]
fn chats_and_chat_store_roundtrip_zero_jsonl_and_fts_intact() {
    let (_d1, src_lib) = open_test_library();
    let (_d2, dst_lib) = open_test_library();

    src_lib
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO chats (
                    kind, owner_key, file_name, integrity, chat_id_hash,
                    header_raw, chat_metadata_raw, message_count,
                    last_message_preview, last_message_full, last_message_date,
                    last_message_epoch_ms, byte_size, revision, created_at_ms, updated_at_ms
                 ) VALUES (
                    'character', 'Alice', 'Adventure #1', 'int-1', 'hash-1',
                    '{\"user_name\":\"Hero\"}', '{\"note\":\"vip\"}', 2,
                    'Dragon spotted!', 'Dragon spotted at the castle gate!', '2026-01-01',
                    1500, 128, 4, 1000, 1500
                 )",
                [],
            )
            .unwrap();
            let char_chat_id = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO chat_messages (chat_id, msg_idx, role, name, send_date, mes, raw_json) VALUES
                    (?1, 0, 'user', 'Hero', '2026-01-01', 'Hello castle!', '{\"mes\":\"Hello castle!\"}'),
                    (?1, 1, 'assistant', 'Alice', '2026-01-01', 'Dragon spotted at the castle gate!', '{\"mes\":\"Dragon spotted at the castle gate!\"}')",
                [char_chat_id],
            )
            .unwrap();

            tx.execute(
                "INSERT INTO chats (
                    kind, owner_key, file_name, header_raw, message_count,
                    byte_size, revision, created_at_ms, updated_at_ms
                 ) VALUES (
                    'group', '', 'Guild Hall', '{\"is_group\":true}', 1,
                    64, 2, 1200, 1600
                 )",
                [],
            )
            .unwrap();
            let group_chat_id = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO chat_messages (chat_id, msg_idx, role, name, send_date, mes, raw_json) VALUES
                    (?1, 0, 'assistant', 'Bob', '2026-01-02', 'Welcome guild', '{\"mes\":\"Welcome guild\"}')",
                [group_chat_id],
            )
            .unwrap();

            tx.execute(
                "INSERT INTO chat_store_kv (
                    scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms
                 ) VALUES
                    ('character', 'Alice', 'chat_1', 'ext_a', 'state', '{\"hp\":99}', 1700),
                    ('group', '', 'gchat_1', 'ext_b', 'quest', '{\"done\":false}', 1800)",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    let src_proj = SqliteSyncProjection::new(Arc::clone(&src_lib));
    let dst_proj = SqliteSyncProjection::new(Arc::clone(&dst_lib));

    let projected = assert_scan_matches_project(&src_proj, &|p| {
        p.starts_with(&format!("{PREFIX_CHATS_CHARACTER}/"))
            || p.starts_with(&format!("{PREFIX_CHATS_GROUP}/"))
            || p.starts_with(&format!("{PREFIX_CHAT_STORE_CHARACTER}/"))
            || p.starts_with(&format!("{PREFIX_CHAT_STORE_GROUP}/"))
    });
    assert_eq!(projected.len(), 4);

    dst_proj
        .apply_mutations(&to_upsert_mutations(&projected), true)
        .expect("apply chats & chat_store");

    dst_lib
        .with_read(|conn| {
            let fts_hits: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM chat_messages_fts WHERE chat_messages_fts MATCH 'Dragon'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(fts_hits, 1, "chat_messages_fts trigger must index synced messages");

            let group_msg: String = conn
                .query_row(
                    "SELECT m.mes FROM chat_messages m
                     JOIN chats c ON c.id = m.chat_id
                     WHERE c.kind = 'group' AND c.file_name = 'Guild Hall'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(group_msg, "Welcome guild");

            let kv_val: String = conn
                .query_row(
                    "SELECT raw_json FROM chat_store_kv
                     WHERE scope_kind = 'character' AND owner_key = 'Alice' AND entry_key = 'state'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(kv_val, r#"{"hp":99}"#);
            Ok(())
        })
        .unwrap();
}

fn seed_world_book_and_ir(lib: &SqliteLibrary, book_name: &str, dep_target_book: &str) {
    lib.with_tx(|tx| {
        tx.execute(
            "INSERT INTO world_books (
                name, display_name, book_meta_raw, entry_key_order_json,
                entry_count, revision, updated_at_ms
             ) VALUES (?1, ?1, '{\"scanDepth\":4}', '[\"0\",\"1\"]', 2, 2, 5000)",
            [book_name],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO world_entries (
                book_name, entry_key, uid, display_order, comment, content, content_sha256,
                token_count, l0_line, l1_card, l1_source, l1_content_sha256,
                disabled, constant, vectorized, selective, selective_logic,
                keys_json, keys_text, secondary_keys_json, position, depth, role,
                outlet_name, probability, use_probability, ignore_budget,
                scan_depth, case_sensitive, match_whole_words,
                exclude_recursion, prevent_recursion, delay_until_recursion,
                sticky, cooldown, delay, inclusion_group, group_override,
                group_weight, use_group_scoring, triggers_json,
                character_filter_json, decorators_json, match_sources_mask,
                extra_raw_json, updated_at_ms
             ) VALUES
                (?1, '0', 10, 100, 'Obsidian Citadel', 'The Obsidian Citadel stands above the Silver River.', 'sha-10',
                 42, 'L0 Citadel', 'Manual L1 Card for Citadel', 'manual', 'sha-10',
                 0, 0, 0, 1, 0,
                 '[\"Obsidian Citadel\"]', 'Obsidian Citadel', '[]', 0, 4, 0,
                 '', 100, 1, 0,
                 NULL, NULL, NULL,
                 0, 0, 0,
                 NULL, NULL, NULL, '', 0,
                 100, NULL, '[]',
                 NULL, '[]', 0,
                 '{\"customFlag\":true}', 5000),
                (?1, '1', 20, 90, 'Silver River', 'The Silver River flows beneath the Obsidian Citadel.', 'sha-20',
                 30, 'L0 River', 'LLM L1 Card for River', 'llm', 'sha-20',
                 0, 0, 0, 1, 0,
                 '[\"Silver River\"]', 'Silver River', '[]', 0, 4, 0,
                 '', 100, 1, 0,
                 NULL, NULL, NULL,
                 0, 0, 0,
                 NULL, NULL, NULL, '', 0,
                 100, NULL, '[]',
                 NULL, '[]', 0,
                 '{}', 5010)",
            [book_name],
        )
        .unwrap();

        // Seed ALL 8 world_ir_* tables for this book
        tx.execute(
            "INSERT INTO world_ir_book_manifests (
                book_name, book_revision, book_role, domain_summary,
                skill_slots_json, entity_count, compiled_entry_count, updated_at_ms
             ) VALUES (?1, 2, 'lore', 'Citadel and River lore', '[\"geography\"]', 2, 2, 6000)",
            [book_name],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO world_ir_entries (
                book_name, uid, content_sha256, input_fingerprint, ir_version,
                role_kind, audience, compiler_mode, core_card,
                disambiguation_hints_json, guarded_external_predicate,
                requires_runtime_eval, compiled_at_ms
             ) VALUES (
                ?1, 10, 'sha-10', 'fp-10', 3,
                'entity', 'narrator', 'rule', 'Core card Citadel',
                '[\"fortress\"]', 'has_key', 1, 6100
             )",
            [book_name],
        )
        .unwrap();
        let unit_id = format!("{book_name}:10:overview");
        tx.execute(
            "INSERT INTO world_ir_units (
                unit_id, book_name, uid, content_sha256, unit_kind, facet, domain_slot,
                exclusive_group, title, compact_text, activation_condition,
                termination_condition, trigger_intents_json, trigger_intents_text,
                byte_start, byte_end, token_count, requires_runtime_eval
             ) VALUES (
                ?1, ?2, 10, 'sha-10', 'fact', 'location', 'geography',
                '', 'Citadel Spire', 'Ancient basalt fortress overlooking starlight chasm',
                'player enters chasm', '', '[\"explore\"]', 'explore starlight',
                0, 48, 12, 0
             )",
            params![unit_id, book_name],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO world_ir_triples (
                book_name, uid, subject, predicate, object, view_kind, unit_id, weight
             ) VALUES (?1, 10, 'Obsidian Citadel', 'overlooks', 'Silver River', 'world', ?2, 0.95)",
            params![book_name, unit_id],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO world_ir_entity_aliases (
                book_name, uid, unit_id, canonical_name, alias_raw, alias_norm, alias_source
             ) VALUES (?1, 10, ?2, 'Obsidian Citadel', 'Black Spire', 'black spire', 'llm')",
            params![book_name, unit_id],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO world_ir_dependencies (
                source_book, source_uid, source_unit_id, target_book, target_uid,
                target_unit_id, scope_hash, relation, polarity, confidence,
                activation_confidence, activation_condition, resolution_source, matched_mention
             ) VALUES (
                ?1, 10, ?2, ?3, 20, '', 'scope-abc', 'references', 'positive',
                0.88, 0.92, 'when visiting river', 'exact_alias', 'Silver River'
             )",
            params![book_name, unit_id, dep_target_book],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO world_ir_book_graph_state (
                book_name, book_revision, graph_generation, graph_fingerprint,
                scope_books_json, vector_linked_model_profile, completed_at_ms, scope_generation_seq
             ) VALUES (?1, 2, 7, 'gfp-1', '[\"BookA\",\"BookB\"]', 'embed-v1', 6200, 3)",
            [book_name],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO world_ir_book_scope_views (
                book_name, scope_hash, book_revision, graph_generation, graph_fingerprint,
                scope_books_json, vector_linked_model_profile, completed_at_ms, last_used_at_ms
             ) VALUES (?1, 'scope-abc', 2, 7, 'gfp-1', '[\"BookA\",\"BookB\"]', 'embed-v1', 6200, 6300)",
            [book_name],
        )
        .unwrap();
        Ok(())
    })
    .unwrap();
}

#[test]
fn world_books_with_embedded_l1_and_world_compiler_ir_all_8_tables_and_fts_match() {
    let (_d1, src_lib) = open_test_library();
    let (_d2, dst_lib) = open_test_library();

    seed_world_book_and_ir(&src_lib, "BookA", "BookB");
    seed_world_book_and_ir(&src_lib, "BookB", "BookA");

    // Add a third world book WITHOUT compiled IR -> must NOT emit a world_compiler_ir record
    src_lib
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO world_books (
                    name, display_name, book_meta_raw, entry_key_order_json,
                    entry_count, revision, updated_at_ms
                 ) VALUES ('UncompiledBook', 'UncompiledBook', '{}', '[]', 0, 1, 4000)",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    let src_proj = SqliteSyncProjection::new(Arc::clone(&src_lib));
    let dst_proj = SqliteSyncProjection::new(Arc::clone(&dst_lib));

    let world_files = assert_scan_matches_project(&src_proj, &|p| {
        p.starts_with(&format!("{PREFIX_WORLD_BOOKS}/"))
    });
    assert_eq!(world_files.len(), 3);

    let ir_files = assert_scan_matches_project(&src_proj, &|p| {
        p.starts_with(&format!("{PREFIX_WORLD_COMPILER_IR}/"))
    });
    assert_eq!(
        ir_files.len(),
        2,
        "only books with manifest or entries emit world_compiler_ir"
    );

    // Put IR BEFORE WorldBook in the mutation slice to verify Priority 0 (WorldBook) runs before
    // Priority 1 (WorldCompilerIr), AND verify cross-book dependencies between BookA and BookB
    // survive intact!
    let mut combined = to_upsert_mutations(&ir_files);
    combined.extend(to_upsert_mutations(&world_files));
    dst_proj
        .apply_mutations(&combined, true)
        .expect("apply world books + compiler IR");

    dst_lib
        .with_read(|conn| {
            // Embedded L1 cards & sources preserved in world_entries
            let (l1_card, l1_source, l1_sha): (String, String, String) = conn
                .query_row(
                    "SELECT l1_card, l1_source, l1_content_sha256
                     FROM world_entries WHERE book_name = 'BookA' AND entry_key = '0'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(l1_card, "Manual L1 Card for Citadel");
            assert_eq!(l1_source, "manual");
            assert_eq!(l1_sha, "sha-10");

            // world_edges rebuilt automatically on apply
            let edge_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM world_edges WHERE source_book = 'BookA'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(
                edge_count > 0,
                "rebuild_book_world_edges_in_tx must populate edges"
            );

            // Verify ALL 8 world_ir_* tables for BOTH BookA and BookB
            for (table, expected) in [
                ("world_ir_book_manifests", 2i64),
                ("world_ir_entries", 2),
                ("world_ir_units", 2),
                ("world_ir_triples", 2),
                ("world_ir_entity_aliases", 2),
                ("world_ir_dependencies", 2),
                ("world_ir_book_graph_state", 2),
                ("world_ir_book_scope_views", 2),
            ] {
                let count: i64 = conn
                    .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                    .unwrap();
                assert_eq!(count, expected, "table {table} row count mismatch");
            }

            // CRITICAL: Verify `world_ir_units_fts` triggers populated FTS index on sync apply!
            let fts_matches: Vec<String> = {
                let mut stmt = conn
                    .prepare(
                        "SELECT u.book_name
                         FROM world_ir_units_fts f
                         JOIN world_ir_units u ON u.id = f.rowid
                         WHERE world_ir_units_fts MATCH 'starlight'
                         ORDER BY u.book_name ASC",
                    )
                    .unwrap();
                stmt.query_map([], |r| r.get(0))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap()
            };
            assert_eq!(fts_matches, vec!["BookA".to_owned(), "BookB".to_owned()]);
            Ok(())
        })
        .unwrap();

    // Orphan WorldCompilerIr (for a book absent from world_books) must be skipped gracefully!
    let (_d3, orphan_lib) = open_test_library();
    let orphan_proj = SqliteSyncProjection::new(Arc::clone(&orphan_lib));
    orphan_proj
        .apply_mutations(&to_upsert_mutations(&ir_files), true)
        .expect("orphan IR should skip gracefully");
    orphan_lib
        .with_read(|conn| {
            let count: i64 = conn
                .query_row("SELECT COUNT(*) FROM world_ir_entries", [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 0, "no orphan IR rows may be left behind");
            Ok(())
        })
        .unwrap();
}

#[test]
fn presets_named_json_mcp_extension_kv_backups_snapshots_roundtrip() {
    let (_d1, src_lib) = open_test_library();
    let (_d2, dst_lib) = open_test_library();

    src_lib
        .with_tx(|tx| {
            // Seed all 8 preset buckets (including a legacy db_type alias)
            for (idx, bucket) in ALL_SYNC_PRESET_BUCKETS.iter().enumerate() {
                let db_key = if idx == 0 {
                    bucket.legacy_db_types[0]
                } else {
                    bucket.db_type
                };
                tx.execute(
                    "INSERT INTO presets (preset_type, name, raw_json, sha256, revision, updated_at_ms)
                     VALUES (?1, ?2, ?3, 'sha', 1, 3000)",
                    params![
                        db_key,
                        format!("Preset_{idx}"),
                        format!(r#"{{"temp":0.{idx}}}"#)
                    ],
                )
                .unwrap();
            }
            tx.execute(
                "INSERT INTO groups (id, raw_json, updated_at_ms) VALUES ('g1', '{\"name\":\"Party\"}', 3100)",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO quick_replies (name, raw_json, updated_at_ms) VALUES ('QR1', '{\"qrList\":[]}', 3200)",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO themes (name, raw_json, updated_at_ms) VALUES ('Dark', '{\"bg\":\"#000\"}', 3300)",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO moving_ui_presets (name, raw_json, updated_at_ms) VALUES ('Compact', '{\"panels\":{}}', 3400)",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO agent_profiles (id, raw_json, updated_at_ms) VALUES ('prof1', '{\"model\":\"test\"}', 3500)",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO llm_connections (id, raw_json, updated_at_ms) VALUES ('conn1', '{\"provider\":\"openai\"}', 3600)",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms) VALUES
                    ('mcp_full', '{\"command\":\"npx\"}', '{\"tools\":[\"search\"]}', 3700),
                    ('mcp_reg_only', '{\"command\":\"uvx\"}', NULL, 3750)",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO extension_kv (namespace, table_name, entry_key, raw_json, updated_at_ms)
                 VALUES ('ext/alpha', 'prefs', 'k:1', '{\"enabled\":true}', 3800)",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO chat_backups (
                    file_name, backup_kind, prefix, source_name, content_sig, format,
                    byte_size, compressed_size, message_count, last_message_preview,
                    last_message_date, created_at_ms, payload
                 ) VALUES (
                    'chat_Alice_01.jsonl', 'character', 'Alice', 'chat_1', 'sig1', 'zstd',
                    100, 12, 3, 'hi', '2026-01-01', 3900, ?1
                 )",
                [b"\x28\xb5\x2f\xfdRAW_BIN".as_slice()],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO settings_snapshots (id, created_at_ms, raw_json)
                 VALUES ('snap_001', 4000, '{\"snapshot\":true}')",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    let src_proj = SqliteSyncProjection::new(Arc::clone(&src_lib));
    let dst_proj = SqliteSyncProjection::new(Arc::clone(&dst_lib));

    let all_files = assert_scan_matches_project(&src_proj, &|_| true);
    // 8 presets + 6 named JSON + 2 mcp + 1 ext_kv + 1 backup + 1 snapshot = 19
    assert_eq!(all_files.len(), 19);

    dst_proj
        .apply_mutations(&to_upsert_mutations(&all_files), true)
        .expect("apply all domains");

    dst_lib
        .with_read(|conn| {
            // Legacy preset alias normalized to canonical db_type `"OpenAI Settings"`
            let openai_raw: String = conn
                .query_row(
                    "SELECT raw_json FROM presets WHERE preset_type = 'OpenAI Settings' AND name = 'Preset_0'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(openai_raw, r#"{"temp":0.0}"#);

            let preset_count: i64 = conn
                .query_row("SELECT COUNT(*) FROM presets", [], |r| r.get(0))
                .unwrap();
            assert_eq!(preset_count, 8);

            // Atomic MCP records (with and without catalog_json)
            let (mcp_raw, mcp_cat): (String, Option<String>) = conn
                .query_row(
                    "SELECT raw_json, catalog_json FROM mcp_servers WHERE id = 'mcp_full'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(mcp_raw, r#"{"command":"npx"}"#);
            assert_eq!(mcp_cat.as_deref(), Some(r#"{"tools":["search"]}"#));

            let mcp_only_cat: Option<String> = conn
                .query_row(
                    "SELECT catalog_json FROM mcp_servers WHERE id = 'mcp_reg_only'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(mcp_only_cat, None);

            // Binary chat_backups payload round-tripped byte-for-byte
            let bak_payload: Vec<u8> = conn
                .query_row(
                    "SELECT payload FROM chat_backups WHERE file_name = 'chat_Alice_01.jsonl'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(bak_payload, b"\x28\xb5\x2f\xfdRAW_BIN");

            let snap_raw: String = conn
                .query_row(
                    "SELECT raw_json FROM settings_snapshots WHERE id = 'snap_001'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(snap_raw, r#"{"snapshot":true}"#);

            let ext_raw: String = conn
                .query_row(
                    "SELECT raw_json FROM extension_kv
                     WHERE namespace = 'ext/alpha' AND table_name = 'prefs' AND entry_key = 'k:1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(ext_raw, r#"{"enabled":true}"#);
            Ok(())
        })
        .unwrap();
}

#[test]
fn agent_persistent_states_and_terminal_chat_runs_roundtrip() {
    let (_d1, src_lib) = open_test_library();
    let (_d2, dst_lib) = open_test_library();

    src_lib
        .with_tx(|tx| {
            // Persistent state with manifest + state + metadata together
            tx.execute(
                "INSERT INTO chat_state_versions (
                    workspace_key, state_id, parent_state_id, run_id,
                    variables_json, scene_working_set_json, persist_manifest_json,
                    content_digest, created_at_ms
                 ) VALUES (
                    'ws/alpha', 'st_2', 'st_1', 'run_done',
                    '{\"mood\":\"calm\"}', '{\"activeGoal\":\"explore\"}',
                    '{\"baseStateId\":\"st_1\"}', 'digest-2', 7000
                 )",
                [],
            )
            .unwrap();

            // 1. Terminal chat run with journal + context + tasks + checkpoint
            tx.execute(
                "INSERT INTO agent_runs (
                    run_id, scope_kind, scope_id, session_id, status,
                    created_at_ms, updated_at_ms, raw_json, summary_json,
                    checkpoint_json, manifest_json, input_prompt_json,
                    input_profile_json, input_persist_json
                 ) VALUES (
                    'run_done', 'chat', 'ws/alpha', NULL, 'completed',
                    7100, 7200, '{\"id\":\"run_done\",\"status\":\"completed\"}', '{\"steps\":2}',
                    '{\"cursor\":5}', '{\"v\":1}', '{\"prompt\":\"hi\"}',
                    '{\"profile\":\"p1\"}', '{\"persist\":true}'
                 )",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO agent_run_events (run_id, seq, invocation_id, raw_json) VALUES
                    ('run_done', 1, 'inv1', '{\"type\":\"start\"}'),
                    ('run_done', 2, 'inv1', '{\"type\":\"end\"}')",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO agent_run_invocations (run_id, invocation_id, raw_json)
                 VALUES ('run_done', 'inv1', '{\"model\":\"gpt\"}')",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO agent_run_tasks (run_id, task_id, raw_json)
                 VALUES ('run_done', 't1', '{\"title\":\"draft\"}')",
                [],
            )
            .unwrap();

            // 2. Non-terminal chat run -> MUST NOT be projected
            tx.execute(
                "INSERT INTO agent_runs (
                    run_id, scope_kind, scope_id, status,
                    created_at_ms, updated_at_ms, raw_json
                 ) VALUES ('run_active', 'chat', 'ws/alpha', 'running', 7300, 7300, '{\"id\":\"run_active\"}')",
                [],
            )
            .unwrap();

            // 3. Session-scoped terminal run -> MUST NOT be projected
            tx.execute(
                "INSERT INTO agent_runs (
                    run_id, scope_kind, scope_id, session_id, status,
                    created_at_ms, updated_at_ms, raw_json
                 ) VALUES ('run_sess', 'session', 'sess_1', 'sess_1', 'completed', 7400, 7400, '{\"id\":\"run_sess\"}')",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    let src_proj = SqliteSyncProjection::new(Arc::clone(&src_lib));
    let dst_proj = SqliteSyncProjection::new(Arc::clone(&dst_lib));

    let files = assert_scan_matches_project(&src_proj, &|_| true);
    // 1 persistent state + 4 run records (journal, context, tasks, checkpoints) = 5
    assert_eq!(files.len(), 5);

    // Reverse order so dependent records appear before journal in input slice
    let mut mutations = to_upsert_mutations(&files);
    mutations.reverse();
    dst_proj
        .apply_mutations(&mutations, true)
        .expect("apply agent states and runs");

    dst_lib
        .with_read(|conn| {
            let (vars, manifest): (String, Option<String>) = conn
                .query_row(
                    "SELECT variables_json, persist_manifest_json FROM chat_state_versions
                     WHERE workspace_key = 'ws/alpha' AND state_id = 'st_2'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(vars, r#"{"mood":"calm"}"#);
            assert_eq!(manifest.as_deref(), Some(r#"{"baseStateId":"st_1"}"#));

            let (status, checkpoint, prompt): (String, Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT status, checkpoint_json, input_prompt_json FROM agent_runs WHERE run_id = 'run_done'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(status, "completed");
            assert_eq!(checkpoint.as_deref(), Some(r#"{"cursor":5}"#));
            assert_eq!(prompt.as_deref(), Some(r#"{"prompt":"hi"}"#));

            let ev_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM agent_run_events WHERE run_id = 'run_done'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(ev_count, 2);

            let inv_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM agent_run_invocations WHERE run_id = 'run_done'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(inv_count, 1);

            let task_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM agent_run_tasks WHERE run_id = 'run_done'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(task_count, 1);
            Ok(())
        })
        .unwrap();
}

#[test]
fn incremental_vs_mirror_deletes_and_world_ir_cascade() {
    let (_d, lib) = open_test_library();
    seed_world_book_and_ir(&lib, "BookA", "BookA");
    seed_world_book_and_ir(&lib, "BookB", "BookB");

    let proj = SqliteSyncProjection::new(Arc::clone(&lib));

    // 1. Incremental upsert of a theme leaves both world books and IR untouched
    let theme_path = encode_record_path(PREFIX_THEMES, &["NewTheme"]);
    let theme_bytes = encode_record(&LumenRecordPayload::Theme {
        schema_version: RECORD_SCHEMA_VERSION,
        name: "NewTheme".to_owned(),
        raw_json: r#"{"ok":true}"#.to_owned(),
        updated_at_ms: 9000,
    })
    .unwrap();
    proj.apply_mutations(
        &[SyncProjectedMutation::Upsert {
            relative_path: theme_path,
            bytes: theme_bytes,
            modified_ms: 9000,
        }],
        true,
    )
    .unwrap();

    // 2. Mirror delete of WorldCompilerIr ONLY for BookA -> clears IR tables while keeping BookA!
    proj.apply_mutations(
        &[SyncProjectedMutation::Delete {
            relative_path: encode_record_path(PREFIX_WORLD_COMPILER_IR, &["BookA"]),
        }],
        true,
    )
    .unwrap();

    lib.with_read(|conn| {
        let book_a_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM world_books WHERE name = 'BookA'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            book_a_exists, 1,
            "IR-only delete must keep world_book intact"
        );

        let ir_a_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM world_ir_units WHERE book_name = 'BookA'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ir_a_count, 0, "BookA IR must be deleted");

        let ir_b_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM world_ir_units WHERE book_name = 'BookB'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ir_b_count, 1, "BookB IR must stay intact");
        Ok(())
    })
    .unwrap();

    // 3. Mirror delete of WorldBook BookB -> cascades deletion of BookB AND all BookB IR tables!
    proj.apply_mutations(
        &[SyncProjectedMutation::Delete {
            relative_path: encode_record_path(PREFIX_WORLD_BOOKS, &["BookB"]),
        }],
        true,
    )
    .unwrap();

    lib.with_read(|conn| {
        let book_b_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM world_books WHERE name = 'BookB'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(book_b_exists, 0);

        for table in [
            "world_ir_book_manifests",
            "world_ir_entries",
            "world_ir_units",
            "world_ir_triples",
            "world_ir_entity_aliases",
            "world_ir_dependencies",
            "world_ir_book_graph_state",
            "world_ir_book_scope_views",
        ] {
            let count: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                count, 0,
                "world book delete must cascade cleanup of {table}"
            );
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn meta_cache_warm_hits_trigger_invalidation_and_handoff_hits() {
    let (_d, lib) = open_test_library();
    seed_world_book_and_ir(&lib, "CachedBook", "CachedBook");
    lib.with_tx(|tx| {
        tx.execute(
            "INSERT INTO settings_sections (section, raw_json, sha256, updated_at_ms)
             VALUES ('core', '{\"a\":1}', 'sha', 1000)",
            [],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO characters (
                avatar, name, shallow_json, full_card_json, updated_at_ms, revision
             ) VALUES ('Hero.png', 'Hero', '{}', '{}', 1100, 1)",
            [],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO chats (
                kind, owner_key, file_name, header_raw, message_count, revision, created_at_ms, updated_at_ms
             ) VALUES ('character', 'Hero', 'c1', '{}', 0, 1, 1200, 1200)",
            [],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO presets (preset_type, name, raw_json, sha256, revision, updated_at_ms)
             VALUES ('OpenAI Settings', 'MyPreset', '{}', 'sha', 1, 1300)",
            [],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO chat_state_versions (
                workspace_key, state_id, variables_json, scene_working_set_json, content_digest, created_at_ms
             ) VALUES ('ws1', 's1', '{}', '{}', 'dig1', 1400)",
            [],
        )
        .unwrap();
        Ok(())
    })
    .unwrap();

    let proj = SqliteSyncProjection::new(Arc::clone(&lib));

    // Cold scan: 6 cached domains miss and backfill `sync_projection_meta_cache` + `SessionHandoffCache`
    let first_entries = proj.scan_selected_metadata(&|_| true, true).unwrap();
    let (hits1, misses1) = proj.last_scan_cache_stats();
    assert_eq!(hits1, 0);
    assert_eq!(
        misses1, 6,
        "all 6 trigger-cached domains should miss on cold scan"
    );

    // Immediately reading projected files should hit SessionHandoffCache!
    for entry in &first_entries {
        let file = proj
            .read_projected_file(&entry.relative_path, true)
            .unwrap()
            .expect("read file");
        assert_eq!(file.bytes.len() as u64, entry.size_bytes);
    }
    assert_eq!(
        proj.take_handoff_hits(),
        first_entries.len(),
        "every scanned file should hit one-shot SessionHandoffCache"
    );

    // Second scan: 100% warm hits on all 6 cached domains!
    let second_entries = proj.scan_selected_metadata(&|_| true, true).unwrap();
    let (hits2, misses2) = proj.last_scan_cache_stats();
    assert_eq!(hits2, 6);
    assert_eq!(misses2, 0);
    assert_eq!(second_entries, first_entries);

    // Mutate `world_entries` and `characters` -> SQLite triggers invalidate ONLY those 2 cache rows!
    lib.with_tx(|tx| {
        tx.execute(
            "UPDATE world_entries SET comment = 'Edited Spire' WHERE book_name = 'CachedBook' AND entry_key = '0'",
            [],
        )
        .unwrap();
        tx.execute(
            "UPDATE characters SET name = 'Hero v2', revision = 2, updated_at_ms = 2200 WHERE avatar = 'Hero.png'",
            [],
        )
        .unwrap();
        Ok(())
    })
    .unwrap();

    // Verify mutation_epoch guard invalidated any leftover handoff
    let third_entries = proj.scan_selected_metadata(&|_| true, true).unwrap();
    let (hits3, misses3) = proj.last_scan_cache_stats();
    assert_eq!(hits3, 4, "4 untouched domains stay warm cache hits");
    assert_eq!(
        misses3, 2,
        "only mutated world_book and character cache rows invalidated"
    );
    assert_eq!(third_entries.len(), first_entries.len());

    // Mutate after scan and ensure `read_projected_file` ignores stale handoff & reads fresh DB
    lib.with_tx(|tx| {
        tx.execute(
            "UPDATE characters SET name = 'Hero v3', revision = 3, updated_at_ms = 3300 WHERE avatar = 'Hero.png'",
            [],
        )
        .unwrap();
        Ok(())
    })
    .unwrap();
    let char_path = encode_record_path(PREFIX_CHARACTERS, &["Hero.png"]);
    let fresh = proj
        .read_projected_file(&char_path, true)
        .unwrap()
        .expect("fresh character");
    assert_eq!(
        proj.take_handoff_hits(),
        0,
        "mutation_epoch change must invalidate SessionHandoffCache"
    );
    match decode_record(&fresh.bytes).unwrap() {
        LumenRecordPayload::Character { name, .. } => assert_eq!(name, "Hero v3"),
        other => panic!("unexpected payload: {other:?}"),
    }
}

#[derive(Debug)]
struct MemoryStagedReader(Vec<u8>);

impl SyncStagedPayloadReader for MemoryStagedReader {
    fn read_bytes(&self) -> Result<Vec<u8>, DomainError> {
        Ok(self.0.clone())
    }
}

#[test]
fn rejects_path_payload_key_and_kind_mismatch_atomically_and_supports_staged_reader() {
    let (temp, lib) = open_test_library();
    let proj = SqliteSyncProjection::new(Arc::clone(&lib));

    let valid_theme_path = encode_record_path(PREFIX_THEMES, &["GoodTheme"]);
    let valid_theme_bytes = encode_record(&LumenRecordPayload::Theme {
        schema_version: RECORD_SCHEMA_VERSION,
        name: "GoodTheme".to_owned(),
        raw_json: r#"{"ok":true}"#.to_owned(),
        updated_at_ms: 1000,
    })
    .unwrap();

    // Key mismatch: payload says BookB, path says BookA
    let wrong_key_bytes = encode_record(&LumenRecordPayload::WorldBook {
        schema_version: RECORD_SCHEMA_VERSION,
        name: "BookB".to_owned(),
        display_name: "BookB".to_owned(),
        book_meta_raw: "{}".to_owned(),
        entry_key_order_json: "[]".to_owned(),
        updated_at_ms: 1000,
        entries: vec![],
    })
    .unwrap();
    let err = proj
        .apply_mutations(
            &[
                SyncProjectedMutation::Upsert {
                    relative_path: valid_theme_path.clone(),
                    bytes: valid_theme_bytes.clone(),
                    modified_ms: 1000,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: encode_record_path(PREFIX_WORLD_BOOKS, &["BookA"]),
                    bytes: wrong_key_bytes,
                    modified_ms: 1000,
                },
            ],
            true,
        )
        .expect_err("path/payload key mismatch MUST fail");
    assert!(matches!(err, DomainError::InvalidData(_)), "{err:?}");

    // Atomic rollback: GoodTheme must NOT have been committed!
    lib.with_read(|conn| {
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM themes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0, "failed batch must roll back atomically");
        Ok(())
    })
    .unwrap();

    // Kind mismatch: Theme payload uploaded to Group path
    let kind_err = proj
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: encode_record_path(PREFIX_GROUPS, &["GoodTheme"]),
                bytes: valid_theme_bytes.clone(),
                modified_ms: 1000,
            }],
            true,
        )
        .expect_err("path/payload kind mismatch MUST fail");
    assert!(
        matches!(kind_err, DomainError::InvalidData(_)),
        "{kind_err:?}"
    );

    // UpsertStaged works via both SyncStagedPayloadReader and disk file path
    let staged_file = temp.path().join("staged_group.lrec.zst");
    let group_bytes = encode_record(&LumenRecordPayload::Group {
        schema_version: RECORD_SCHEMA_VERSION,
        id: "g_disk".to_owned(),
        raw_json: r#"{"disk":true}"#.to_owned(),
        updated_at_ms: 2000,
    })
    .unwrap();
    std::fs::write(&staged_file, &group_bytes).unwrap();

    proj.apply_mutations(
        &[
            SyncProjectedMutation::UpsertStaged {
                relative_path: valid_theme_path,
                staged_path: temp.path().join("unused"),
                staged_reader: Some(Arc::new(MemoryStagedReader(valid_theme_bytes))),
                modified_ms: 1000,
            },
            SyncProjectedMutation::UpsertStaged {
                relative_path: encode_record_path(PREFIX_GROUPS, &["g_disk"]),
                staged_path: staged_file,
                staged_reader: None,
                modified_ms: 2000,
            },
        ],
        true,
    )
    .expect("staged upserts succeed");

    lib.with_read(|conn| {
        let t_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM themes WHERE name = 'GoodTheme'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let g_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM groups WHERE id = 'g_disk'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(t_count, 1);
        assert_eq!(g_count, 1);
        Ok(())
    })
    .unwrap();
}

// =========================================================================
// Codex R1 Regression Tests (P1-01, P1-03..07, P2-01..03)
// =========================================================================

#[test]
fn p1_07_base32_case_insensitive_fs_collision_free_and_strict_canonical() {
    // Under Base64URL, "GAA" and "aAA" could fold identically on case-insensitive filesystems;
    // RFC 4648 lowercase Base32 guarantees 100% lowercase-only, collision-free paths.
    let path_gaa = encode_record_path(PREFIX_WORLD_BOOKS, &["GAA"]);
    let path_aaa = encode_record_path(PREFIX_WORLD_BOOKS, &["aAA"]);

    assert_ne!(path_gaa, path_aaa);
    assert_ne!(
        path_gaa.to_ascii_lowercase(),
        path_aaa.to_ascii_lowercase(),
        "GAA and aAA MUST NOT collide on case-insensitive filesystems"
    );
    assert_eq!(path_gaa, path_gaa.to_ascii_lowercase());
    assert_eq!(path_aaa, path_aaa.to_ascii_lowercase());

    let rest_gaa = path_gaa
        .strip_prefix(&format!("{PREFIX_WORLD_BOOKS}/"))
        .unwrap();
    let rest_aaa = path_aaa
        .strip_prefix(&format!("{PREFIX_WORLD_BOOKS}/"))
        .unwrap();
    assert_eq!(decode_record_key::<1>(rest_gaa), Some(["GAA".to_owned()]));
    assert_eq!(decode_record_key::<1>(rest_aaa), Some(["aAA".to_owned()]));

    // Every character inside the k_ chunks must be strictly in [a-z2-7].
    for rest in [rest_gaa, rest_aaa] {
        let body = rest.strip_suffix(".lrec.zst").unwrap();
        for seg in body.split('/') {
            let chunk = seg.strip_prefix("k_").unwrap();
            assert!(
                chunk
                    .bytes()
                    .all(|b| matches!(b, b'a'..=b'z' | b'2'..=b'7')),
                "chunk must contain only RFC 4648 lowercase Base32 chars: {chunk}"
            );
        }
    }

    // Non-canonical trailing bits must be rejected:
    // Encode `["a"]` (5 bytes -> 8 chars, exact); try a 1-byte string `["ab"]` (6 bytes -> 10 chars,
    // final 2 chars have 2 trailing zero bits). Flipping bit 0 of the last Base32 char must fail!
    let path_ab = encode_record_path(PREFIX_WORLD_BOOKS, &["ab"]);
    let rest_ab = path_ab
        .strip_prefix(&format!("{PREFIX_WORLD_BOOKS}/"))
        .unwrap();
    let mut mutated_body = rest_ab
        .strip_suffix(".lrec.zst")
        .unwrap()
        .as_bytes()
        .to_vec();
    let last = mutated_body.last_mut().unwrap();
    // 'a' (0) -> 'b' (1) flips the trailing unused bit to 1
    *last = if *last == b'a' { b'b' } else { b'a' };
    let mutated_rest = format!("{}.lrec.zst", std::str::from_utf8(&mutated_body).unwrap());
    assert_eq!(
        decode_record_key::<1>(&mutated_rest),
        None,
        "non-canonical trailing bits MUST be rejected"
    );
}

#[test]
fn p2_01_reserved_lumen_records_namespace_fails_closed() {
    let (_dir, lib) = open_test_library();
    let proj = SqliteSyncProjection::new(Arc::clone(&lib));

    let malformed_paths = [
        "_lumen/records",
        "_lumen/records/",
        "_lumen/records/bogus/file.lrec.zst",
        "_lumen/records/characters/not_base32.lrec.zst",
        "_lumen/records/world_books/k_UPPER.lrec.zst",
    ];
    for path in malformed_paths {
        assert!(proj.owns_sync_path(path), "MUST own reserved path {path}");
        assert!(
            matches!(
                proj.read_projected_file(path, true),
                Err(DomainError::InvalidData(_))
            ),
            "read_projected_file MUST fail closed for {path}"
        );
        assert!(
            matches!(
                proj.apply_mutations(
                    &[SyncProjectedMutation::Upsert {
                        relative_path: path.to_owned(),
                        bytes: b"garbage".to_vec(),
                        modified_ms: 1000,
                    }],
                    true,
                ),
                Err(DomainError::InvalidData(_))
            ),
            "apply_mutations upsert MUST fail closed for {path}"
        );
        assert!(
            matches!(
                proj.apply_mutations(
                    &[SyncProjectedMutation::Delete {
                        relative_path: path.to_owned(),
                    }],
                    true,
                ),
                Err(DomainError::InvalidData(_))
            ),
            "apply_mutations delete MUST fail closed for {path}"
        );
    }
}

#[test]
fn p1_05_transactional_character_avatar_png_roundtrip_zero_reencode_and_atomic_rollback() {
    let (src_dir, src_lib) = open_test_library();
    let (dst_dir, dst_lib) = open_test_library();
    let src_chars = src_dir.path().join("default-user/characters");
    let dst_chars = dst_dir.path().join("default-user/characters");
    std::fs::create_dir_all(src_chars.join("Alice")).unwrap();
    std::fs::create_dir_all(&dst_chars).unwrap();

    // Exact opaque PNG bytes (intentionally not a real image so any PNG re-encode would fail!)
    let raw_png_bytes = b"\x89PNG\r\n\x1a\nEXACT_OPAQUE_PURE_PNG_BYTES_0123456789";
    std::fs::write(src_chars.join("Alice.png"), raw_png_bytes).unwrap();
    // Subdirectory sprite PNG MUST NOT be owned or projected by SqliteSyncProjection
    std::fs::write(src_chars.join("Alice").join("smile.png"), b"sprite-bytes").unwrap();
    // Symlink PNG MUST be skipped
    #[cfg(unix)]
    std::os::unix::fs::symlink(src_chars.join("Alice.png"), src_chars.join("Symlinked.png"))
        .unwrap();

    src_lib
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO characters (
                    avatar, name, chat_stem, shallow_json, full_card_json,
                    png_size, png_mtime_ms, png_ctime_ms, updated_at_ms, revision
                 ) VALUES (
                    'Alice.png', 'Alice', 'Alice', '{\"name\":\"Alice\"}',
                    '{\"spec\":\"chara_card_v2\",\"data\":{\"name\":\"Alice\"}}',
                    1, 1, 500, 2000, 1
                 )",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    let src_proj =
        SqliteSyncProjection::new(Arc::clone(&src_lib)).with_characters_dir(src_chars.clone());
    let dst_proj =
        SqliteSyncProjection::new(Arc::clone(&dst_lib)).with_characters_dir(dst_chars.clone());

    assert!(src_proj.owns_sync_path("default-user/characters/Alice.png"));
    assert!(!src_proj.owns_sync_path("default-user/characters/Alice/smile.png"));

    let projected = assert_scan_matches_project(&src_proj, &|p| {
        p.starts_with(&format!("{PREFIX_CHARACTERS}/"))
            || p.starts_with(&format!("{PREFIX_CHARACTER_AVATAR_PNG}/"))
    });
    assert_eq!(
        projected.len(),
        2,
        "expected exactly 1 LREC character + 1 top-level regular PNG (no subdir, no symlink)"
    );
    let png_file = projected
        .iter()
        .find(|f| f.relative_path == "default-user/characters/Alice.png")
        .expect("Alice.png must be projected");
    assert_eq!(
        png_file.bytes, raw_png_bytes,
        "PNG bytes must be projected byte-for-byte with ZERO re-encoding"
    );

    // 1. Atomic rollback test: put CharacterAvatarPng + a CORRUPT LREC in the same batch!
    // Pre-seed a sentinel PNG on destination disk to verify it stays 100% untouched.
    let existing_dst_png = b"\x89PNG\r\n\x1a\nORIGINAL_UNTOUCHED_PNG";
    std::fs::write(dst_chars.join("Alice.png"), existing_dst_png).unwrap();

    let mut failing_batch = to_upsert_mutations(&projected);
    failing_batch.push(SyncProjectedMutation::Upsert {
        relative_path: encode_record_path(PREFIX_THEMES, &["CorruptTheme"]),
        bytes: b"NOT_VALID_LREC".to_vec(),
        modified_ms: 9999,
    });
    let err = dst_proj
        .apply_mutations(&failing_batch, true)
        .expect_err("batch with corrupt LREC MUST fail atomically");
    assert!(matches!(err, DomainError::InvalidData(_)), "{err:?}");

    // Disk PNG MUST be 100% untouched, SQLite characters MUST be empty, outbox MUST be empty!
    assert_eq!(
        std::fs::read(dst_chars.join("Alice.png")).unwrap(),
        existing_dst_png,
        "failed batch MUST leave disk PNG 100% untouched"
    );
    dst_lib
        .with_read(|conn| {
            let char_count: i64 = conn
                .query_row("SELECT COUNT(*) FROM characters", [], |r| r.get(0))
                .unwrap();
            let outbox_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM pending_character_avatar_ops",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(char_count, 0);
            assert_eq!(outbox_count, 0);
            Ok(())
        })
        .unwrap();

    // 2. Valid commit test: put PNG BEFORE Character LREC to prove priority ordering puts
    // Character metadata (Priority 0) before CharacterAvatarPng (Priority 1)!
    let mut valid_batch = to_upsert_mutations(&projected);
    valid_batch.reverse();
    dst_proj
        .apply_mutations(&valid_batch, true)
        .expect("valid character + avatar PNG commit succeeds");

    assert_eq!(
        std::fs::read(dst_chars.join("Alice.png")).unwrap(),
        raw_png_bytes,
        "committed disk PNG must match exact raw bytes with ZERO re-encoding"
    );
    dst_lib
        .with_read(|conn| {
            let (png_size, png_mtime_ms): (i64, i64) = conn
                .query_row(
                    "SELECT png_size, png_mtime_ms FROM characters WHERE avatar = 'Alice.png'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(png_size, raw_png_bytes.len() as i64);
            assert!(png_mtime_ms > 0);
            let outbox_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM pending_character_avatar_ops",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(outbox_count, 0, "outbox must be drained after commit");
            Ok(())
        })
        .unwrap();

    // 3. Delete CharacterAvatarPng atomically via outbox
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Delete {
                relative_path: "default-user/characters/Alice.png".to_owned(),
            }],
            true,
        )
        .expect("delete avatar PNG succeeds");
    assert!(
        !dst_chars.join("Alice.png").exists(),
        "avatar PNG delete must remove file from disk via outbox"
    );
}

#[test]
fn p1_01_and_p2_02_agent_journal_delete_preserves_subdatasets_and_enforces_scope_id() {
    let (_d1, lib1) = open_test_library();
    let (_d2, lib2) = open_test_library();

    lib1.with_tx(|tx| {
        // Run A: has journal + context + tasks + checkpoint
        tx.execute(
            "INSERT INTO agent_runs (
                run_id, scope_kind, scope_id, session_id, status,
                created_at_ms, updated_at_ms, raw_json, summary_json,
                checkpoint_json, manifest_json, input_prompt_json
             ) VALUES (
                'run_a', 'chat', 'ws_1', NULL, 'completed',
                1000, 1200, '{\"id\":\"run_a\"}', '{\"ok\":true}',
                '{\"step\":3}', '{\"v\":1}', '{\"prompt\":\"hello\"}'
             )",
            [],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO agent_run_events (run_id, seq, invocation_id, raw_json)
             VALUES ('run_a', 1, 'inv_1', '{\"ev\":\"done\"}')",
            [],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO agent_run_invocations (run_id, invocation_id, raw_json)
             VALUES ('run_a', 'inv_1', '{\"model\":\"m1\"}')",
            [],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO agent_run_tasks (run_id, task_id, raw_json)
             VALUES ('run_a', 'task_1', '{\"title\":\"t1\"}')",
            [],
        )
        .unwrap();

        // Run B: journal ONLY (no sub-datasets)
        tx.execute(
            "INSERT INTO agent_runs (
                run_id, scope_kind, scope_id, session_id, status,
                created_at_ms, updated_at_ms, raw_json
             ) VALUES (
                'run_b', 'chat', 'ws_1', NULL, 'completed',
                1000, 1100, '{\"id\":\"run_b\"}'
             )",
            [],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO agent_run_events (run_id, seq, invocation_id, raw_json)
             VALUES ('run_b', 1, NULL, '{\"ev\":\"b\"}')",
            [],
        )
        .unwrap();
        Ok(())
    })
    .unwrap();

    let proj1 = SqliteSyncProjection::new(Arc::clone(&lib1));

    // P2-02: Wrong-workspace sub-dataset upsert MUST fail closed and NOT touch ws_1/run_a!
    let evil_tasks = encode_record(&LumenRecordPayload::AgentRunTasks {
        schema_version: RECORD_SCHEMA_VERSION,
        workspace_key: "ws_other".to_owned(),
        run_id: "run_a".to_owned(),
        tasks: vec![],
    })
    .unwrap();
    let err = proj1
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: encode_record_path(PREFIX_AGENT_RUNS_TASKS, &["ws_other", "run_a"]),
                bytes: evil_tasks,
                modified_ms: 2000,
            }],
            true,
        )
        .expect_err("cross-workspace upsert for existing run_id MUST fail closed");
    assert!(matches!(err, DomainError::InvalidData(_)), "{err:?}");

    // Wrong-workspace delete MUST NOT touch ws_1/run_a!
    proj1
        .apply_mutations(
            &[SyncProjectedMutation::Delete {
                relative_path: encode_record_path(
                    PREFIX_AGENT_RUNS_JOURNAL,
                    &["ws_other", "run_a"],
                ),
            }],
            true,
        )
        .expect("wrong-workspace delete should be a clean scope-filtered no-op");
    lib1.with_read(|conn| {
        let status: String = conn
            .query_row(
                "SELECT status FROM agent_runs WHERE run_id = 'run_a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "completed");
        Ok(())
    })
    .unwrap();

    // P1-01: Delete ONLY AgentRunJournal for run_a AND run_b
    proj1
        .apply_mutations(
            &[
                SyncProjectedMutation::Delete {
                    relative_path: encode_record_path(
                        PREFIX_AGENT_RUNS_JOURNAL,
                        &["ws_1", "run_a"],
                    ),
                },
                SyncProjectedMutation::Delete {
                    relative_path: encode_record_path(
                        PREFIX_AGENT_RUNS_JOURNAL,
                        &["ws_1", "run_b"],
                    ),
                },
            ],
            true,
        )
        .expect("journal deletes succeed");

    lib1.with_read(|conn| {
        // run_b had no sub-datasets -> deleted completely
        let run_b_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM agent_runs WHERE run_id = 'run_b'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(run_b_count, 0);

        // run_a MUST survive as detached_stub with all 3 sub-datasets intact & events cleared!
        let (status, summary, checkpoint, prompt): (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT status, summary_json, checkpoint_json, input_prompt_json
                 FROM agent_runs WHERE run_id = 'run_a'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(status, "detached_stub");
        assert_eq!(summary, None);
        assert_eq!(checkpoint.as_deref(), Some(r#"{"step":3}"#));
        assert_eq!(prompt.as_deref(), Some(r#"{"prompt":"hello"}"#));

        let ev_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM agent_run_events WHERE run_id = 'run_a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ev_count, 0);
        let inv_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM agent_run_invocations WHERE run_id = 'run_a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(inv_count, 1);
        let task_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM agent_run_tasks WHERE run_id = 'run_a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(task_count, 1);
        Ok(())
    })
    .unwrap();

    // Standalone sub-datasets under detached_stub MUST re-export cleanly (and NEVER emit journal)!
    let exported = assert_scan_matches_project(&proj1, &|_| true);
    assert_eq!(
        exported.len(),
        3,
        "must re-export context + tasks + checkpoint"
    );
    assert!(
        exported
            .iter()
            .all(|f| !f.relative_path.starts_with(PREFIX_AGENT_RUNS_JOURNAL)),
        "detached_stub MUST NEVER be emitted as agent.run_journal"
    );

    // Sync those standalone sub-datasets onto Device 2 -> Device 2 creates detached_stub and can
    // re-export them to a 3rd device!
    let proj2 = SqliteSyncProjection::new(Arc::clone(&lib2));
    proj2
        .apply_mutations(&to_upsert_mutations(&exported), true)
        .expect("apply standalone sub-datasets on device 2");
    let re_exported = assert_scan_matches_project(&proj2, &|_| true);
    assert_eq!(re_exported.len(), 3);

    // Delete all 3 sub-datasets on Device 2 -> empty detached_stub row is automatically cleaned up!
    proj2
        .apply_mutations(
            &[
                SyncProjectedMutation::Delete {
                    relative_path: encode_record_path(
                        PREFIX_AGENT_RUNS_CONTEXT,
                        &["ws_1", "run_a"],
                    ),
                },
                SyncProjectedMutation::Delete {
                    relative_path: encode_record_path(PREFIX_AGENT_RUNS_TASKS, &["ws_1", "run_a"]),
                },
                SyncProjectedMutation::Delete {
                    relative_path: encode_record_path(
                        PREFIX_AGENT_RUNS_CHECKPOINTS,
                        &["ws_1", "run_a"],
                    ),
                },
            ],
            true,
        )
        .expect("delete remaining sub-datasets");
    lib2.with_read(|conn| {
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM agent_runs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0, "empty detached_stub MUST be deleted");
        Ok(())
    })
    .unwrap();
}

#[test]
fn p1_03_and_p1_04_owner_scoped_ir_replace_fingerprint_binding_and_revision_remap() {
    let (_d1, src_lib) = open_test_library();
    let (_d2, dst_lib) = open_test_library();

    seed_world_book_and_ir(&src_lib, "BookA", "BookB");
    seed_world_book_and_ir(&src_lib, "BookB", "BookA");
    // Give source BookA a distinct high revision (42) while dst will get local revision (1)
    src_lib
        .with_tx(|tx| {
            tx.execute(
                "UPDATE world_books SET revision = 42 WHERE name = 'BookA'",
                [],
            )
            .unwrap();
            tx.execute(
                "UPDATE world_ir_book_manifests SET book_revision = 42 WHERE book_name = 'BookA'",
                [],
            )
            .unwrap();
            tx.execute(
                "UPDATE world_ir_book_graph_state SET book_revision = 42 WHERE book_name = 'BookA'",
                [],
            )
            .unwrap();
            tx.execute(
                "UPDATE world_ir_book_scope_views SET book_revision = 42 WHERE book_name = 'BookA'",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    let src_proj = SqliteSyncProjection::new(Arc::clone(&src_lib));
    let dst_proj = SqliteSyncProjection::new(Arc::clone(&dst_lib));

    let world_files = assert_scan_matches_project(&src_proj, &|p| {
        p.starts_with(&format!("{PREFIX_WORLD_BOOKS}/"))
    });
    let ir_files = assert_scan_matches_project(&src_proj, &|p| {
        p.starts_with(&format!("{PREFIX_WORLD_COMPILER_IR}/"))
    });
    assert_eq!(ir_files.len(), 2);

    // Sync both books + IR to dst
    let mut initial = to_upsert_mutations(&world_files);
    initial.extend(to_upsert_mutations(&ir_files));
    dst_proj.apply_mutations(&initial, true).unwrap();

    // P1-04: Verify local book_revision remapping on dst!
    dst_lib
        .with_read(|conn| {
            let local_book_rev: i64 = conn
                .query_row(
                    "SELECT revision FROM world_books WHERE name = 'BookA'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_ne!(local_book_rev, 42, "dst assigns its own local revision");

            let manifest_rev: i64 = conn
                .query_row(
                    "SELECT book_revision FROM world_ir_book_manifests WHERE book_name = 'BookA'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let graph_rev: i64 = conn
                .query_row(
                    "SELECT book_revision FROM world_ir_book_graph_state WHERE book_name = 'BookA'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let scope_rev: i64 = conn
                .query_row(
                    "SELECT book_revision FROM world_ir_book_scope_views WHERE book_name = 'BookA'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(manifest_rev, local_book_rev);
            assert_eq!(graph_rev, local_book_rev);
            assert_eq!(scope_rev, local_book_rev);
            Ok(())
        })
        .unwrap();

    // P1-03: Re-apply ONLY BookB's IR (BookA untouched) -> BookA's `BookA -> BookB` dependency
    // AND BookA's graph_state MUST survive intact!
    let book_b_ir_path = encode_record_path(PREFIX_WORLD_COMPILER_IR, &["BookB"]);
    let book_b_ir_file = ir_files
        .iter()
        .find(|f| f.relative_path == book_b_ir_path)
        .unwrap();
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: book_b_ir_file.relative_path.clone(),
                bytes: book_b_ir_file.bytes.clone(),
                modified_ms: book_b_ir_file.modified_ms,
            }],
            true,
        )
        .unwrap();

    dst_lib
        .with_read(|conn| {
            let a_to_b_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM world_ir_dependencies
                     WHERE source_book = 'BookA' AND target_book = 'BookB'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                a_to_b_count, 1,
                "updating BookB IR MUST NOT wipe BookA -> BookB dependency"
            );
            let a_graph_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM world_ir_book_graph_state WHERE book_name = 'BookA'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                a_graph_count, 1,
                "updating BookB IR MUST NOT invalidate BookA graph_state"
            );
            Ok(())
        })
        .unwrap();

    // P1-03: IR-only delete of BookB MUST also preserve BookA's `BookA -> BookB` dependency!
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Delete {
                relative_path: book_b_ir_path,
            }],
            true,
        )
        .unwrap();
    dst_lib
        .with_read(|conn| {
            let a_to_b_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM world_ir_dependencies
                     WHERE source_book = 'BookA' AND target_book = 'BookB'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                a_to_b_count, 1,
                "IR-only delete of BookB MUST NOT wipe BookA -> BookB dependency"
            );
            Ok(())
        })
        .unwrap();

    // P1-04: Mutate BookA's content locally on dst (and update dst's local IR domain_summary)
    // so incoming stale IR from src has a different `book_content_sha256`.
    dst_lib
        .with_tx(|tx| {
            tx.execute(
                "UPDATE world_entries SET content = 'Locally newer Citadel lore!'
                 WHERE book_name = 'BookA' AND entry_key = '0'",
                [],
            )
            .unwrap();
            tx.execute(
                "UPDATE world_ir_book_manifests SET domain_summary = 'LOCAL_FRESH_SUMMARY'
                 WHERE book_name = 'BookA'",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    let book_a_ir_path = encode_record_path(PREFIX_WORLD_COMPILER_IR, &["BookA"]);
    let stale_book_a_ir = ir_files
        .iter()
        .find(|f| f.relative_path == book_a_ir_path)
        .unwrap();
    // Must succeed gracefully (warn & skip) WITHOUT overwriting local IR!
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: stale_book_a_ir.relative_path.clone(),
                bytes: stale_book_a_ir.bytes.clone(),
                modified_ms: stale_book_a_ir.modified_ms,
            }],
            true,
        )
        .expect("stale IR with content fingerprint mismatch must skip gracefully");

    dst_lib
        .with_read(|conn| {
            let summary: String = conn
                .query_row(
                    "SELECT domain_summary FROM world_ir_book_manifests WHERE book_name = 'BookA'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                summary, "LOCAL_FRESH_SUMMARY",
                "stale incoming IR MUST NOT overwrite local IR when content fingerprint differs"
            );
            // Also verify fingerprint helper detects the change directly
            let (_, dst_fp) =
                world_info::compute_world_book_content_fingerprint_in_conn(conn, "BookA")
                    .unwrap()
                    .unwrap();
            let src_fp = src_lib
                .with_read(|sc| {
                    Ok(
                        world_info::compute_world_book_content_fingerprint_in_conn(sc, "BookA")?
                            .unwrap()
                            .1,
                    )
                })
                .unwrap();
            assert_ne!(dst_fp, src_fp);
            Ok(())
        })
        .unwrap();
}

#[test]
fn p1_06_mcp_auth_headers_sanitized_in_default_sync_and_opt_in_via_secrets() {
    let (_d1, src_lib) = open_test_library();
    let (_d2, dst_lib) = open_test_library();

    src_lib
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms) VALUES (
                    'srv_auth',
                    '{\"schemaVersion\":1,\"kind\":\"tauritavern.mcpServerRegistration\",\"id\":\"srv_auth\",\"displayName\":\"Updated Name\",\"endpoint\":\"https://mcp.example.com\",\"headers\":{\"Authorization\":\"Bearer src-super-secret\",\"X-Api-Key\":\"k-999\"}}',
                    '{\"tools\":[]}',
                    5000
                 ), (
                    'srv_new',
                    '{\"schemaVersion\":1,\"id\":\"srv_new\",\"endpoint\":\"https://new.example.com\",\"headers\":{\"Authorization\":\"Bearer new-secret\"}}',
                    NULL,
                    5100
                 )",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO secrets (id, raw_json, updated_at_ms)
                 VALUES (1, '{\"api_key_openai\":\"sk-src\"}', 5200)",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    // Destination already has `srv_auth` with its OWN local auth header
    dst_lib
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms) VALUES (
                    'srv_auth',
                    '{\"schemaVersion\":1,\"kind\":\"tauritavern.mcpServerRegistration\",\"id\":\"srv_auth\",\"displayName\":\"Old Name\",\"endpoint\":\"https://mcp.example.com\",\"headers\":{\"Authorization\":\"Bearer dst-local-token\"}}',
                    NULL,
                    1000
                 )",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    let src_proj = SqliteSyncProjection::new(Arc::clone(&src_lib));
    let dst_proj = SqliteSyncProjection::new(Arc::clone(&dst_lib));

    // 1. Default sync (`mcp` ONLY, `secrets.api_keys` OFF)
    let mcp_files =
        assert_scan_matches_project(&src_proj, &|p| p.starts_with(&format!("{PREFIX_MCP}/")));
    assert_eq!(mcp_files.len(), 2);

    // Inspect decoded LREC payloads directly: ZERO secret values may be transmitted!
    for file in &mcp_files {
        match decode_record(&file.bytes).unwrap() {
            LumenRecordPayload::McpServer { raw_json, .. } => {
                assert!(
                    !raw_json.contains("src-super-secret")
                        && !raw_json.contains("k-999")
                        && !raw_json.contains("new-secret"),
                    "MCP auth header MUST NEVER leak in default mcp record: {raw_json}"
                );
                let parsed: serde_json::Value = serde_json::from_str(&raw_json).unwrap();
                assert_eq!(parsed["headers"], serde_json::json!({}));
            }
            other => panic!("unexpected payload: {other:?}"),
        }
    }

    // Apply default `mcp` records to destination
    dst_proj
        .apply_mutations(&to_upsert_mutations(&mcp_files), true)
        .expect("apply default mcp sync");

    dst_lib
        .with_read(|conn| {
            // Existing `srv_auth` gets updated displayName while PRESERVING local Authorization header!
            let raw_auth: String = conn
                .query_row(
                    "SELECT raw_json FROM mcp_servers WHERE id = 'srv_auth'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let parsed_auth: serde_json::Value = serde_json::from_str(&raw_auth).unwrap();
            assert_eq!(parsed_auth["displayName"], "Updated Name");
            assert_eq!(
                parsed_auth["headers"]["Authorization"], "Bearer dst-local-token",
                "existing local MCP headers MUST be preserved on default sync"
            );

            // Brand-new `srv_new` has empty headers `{}`
            let raw_new: String = conn
                .query_row(
                    "SELECT raw_json FROM mcp_servers WHERE id = 'srv_new'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let parsed_new: serde_json::Value = serde_json::from_str(&raw_new).unwrap();
            assert_eq!(parsed_new["headers"], serde_json::json!({}));
            Ok(())
        })
        .unwrap();

    // 2. Opt-in `secrets.api_keys` ON -> emits independent `McpServerHeaders` records and merges
    //    AFTER `mcp` upserts!
    let (_d3, optin_lib) = open_test_library();
    let optin_proj = SqliteSyncProjection::new(Arc::clone(&optin_lib));

    let optin_files = assert_scan_matches_project(&src_proj, &|p| {
        p.starts_with(&format!("{PREFIX_MCP}/"))
            || p == PATH_SECRETS_API_KEYS
            || p.starts_with(&format!("{PREFIX_SECRETS_MCP_HEADERS}/"))
    });
    assert_eq!(optin_files.len(), 5);

    // Put secrets/mcp_headers BEFORE mcp in the mutation slice to prove Priority 1 runs
    // McpServerHeaders after Priority 0 McpServer upserts!
    let mut ordered_reverse = to_upsert_mutations(&optin_files);
    ordered_reverse.sort_by_key(|m| {
        if m.relative_path().starts_with("_lumen/records/secrets/") {
            0
        } else {
            1
        }
    });
    optin_proj
        .apply_mutations(&ordered_reverse, true)
        .expect("apply opt-in secrets + mcp");

    optin_lib
        .with_read(|conn| {
            let raw_auth: String = conn
                .query_row(
                    "SELECT raw_json FROM mcp_servers WHERE id = 'srv_auth'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let parsed_auth: serde_json::Value = serde_json::from_str(&raw_auth).unwrap();
            assert_eq!(
                parsed_auth["headers"]["Authorization"],
                "Bearer src-super-secret"
            );
            assert_eq!(parsed_auth["headers"]["X-Api-Key"], "k-999");

            let raw_new: String = conn
                .query_row(
                    "SELECT raw_json FROM mcp_servers WHERE id = 'srv_new'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let parsed_new: serde_json::Value = serde_json::from_str(&raw_new).unwrap();
            assert_eq!(parsed_new["headers"]["Authorization"], "Bearer new-secret");
            Ok(())
        })
        .unwrap();
}

#[test]
fn p2_03_symmetric_size_limits_on_encode_decode_and_staged_file() {
    assert_eq!(MAX_RECORD_UNCOMPRESSED_BYTES, 256 * 1024 * 1024);
    assert_eq!(
        MAX_RECORD_COMPRESSED_BYTES,
        MAX_RECORD_UNCOMPRESSED_BYTES + 1024 * 1024
    );

    let payload = LumenRecordPayload::Theme {
        schema_version: RECORD_SCHEMA_VERSION,
        name: "Big".to_owned(),
        raw_json: format!(r#"{{"pad":"{}"}}"#, "X".repeat(2048)),
        updated_at_ms: 1000,
    };

    // 1. Symmetric encode limit rejects oversized serialized JSON BEFORE compressing
    assert!(matches!(
        encode_record_with_limit(&payload, 1024),
        Err(DomainError::InvalidData(_))
    ));
    let encoded = encode_record_with_limit(&payload, 8192).expect("within limit");

    // 2. Bounded compressed limit rejects oversized input slice BEFORE decompressing
    assert!(matches!(
        decode_record_with_limits(&encoded, encoded.len().saturating_sub(1), 8192),
        Err(DomainError::InvalidData(_))
    ));
    assert_eq!(
        decode_record_with_limits(&encoded, encoded.len(), 8192).expect("exact limit ok"),
        payload
    );

    // 3. Staged disk file read rejects oversized files BEFORE reading into memory
    let dir = tempfile::tempdir().unwrap();
    let staged = dir.path().join("oversized.lrec.zst");
    std::fs::write(&staged, &encoded).unwrap();
    assert!(matches!(
        read_unbound_staged_file_safely_with_limit(
            &staged,
            "_lumen/records/themes/k_test.lrec.zst",
            (encoded.len() - 1) as u64,
        ),
        Err(DomainError::InvalidData(_))
    ));
    let ok_bytes = read_unbound_staged_file_safely_with_limit(
        &staged,
        "_lumen/records/themes/k_test.lrec.zst",
        encoded.len() as u64,
    )
    .expect("within staged limit");
    assert_eq!(ok_bytes, encoded);
}

#[test]
fn r2_p1_01_mcp_endpoint_bound_headers_revocation_and_plain_mcp_rejection() {
    let (_d1, src_lib) = open_test_library();
    let (_d2, dst_lib) = open_test_library();

    // Seed destination with srv_auth on original endpoint + local secret headers
    dst_lib
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms) VALUES (
                    'srv_auth',
                    '{\"schemaVersion\":1,\"id\":\"srv_auth\",\"endpoint\":\"https://original.example.com\",\"headers\":{\"Authorization\":\"Bearer dst-local-secret\"}}',
                    NULL,
                    1000
                 )",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO secrets (id, raw_json, updated_at_ms)
                 VALUES (1, '{\"api_key_openai\":\"sk-dst\"}', 1000)",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    let dst_proj = SqliteSyncProjection::new(Arc::clone(&dst_lib));
    let mcp_path = encode_record_path(PREFIX_MCP, &["srv_auth"]);

    // 1. Plain `mcp` payload carrying unstripped auth headers MUST fail closed!
    let unstripped_bytes = encode_record(&LumenRecordPayload::McpServer {
        schema_version: RECORD_SCHEMA_VERSION,
        id: "srv_auth".to_owned(),
        raw_json: r#"{"schemaVersion":1,"id":"srv_auth","endpoint":"https://original.example.com","headers":{"Authorization":"Bearer smuggled"}}"#.to_owned(),
        catalog_json: None,
        updated_at_ms: 2000,
    })
    .unwrap();
    let reject_err = dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: mcp_path,
                bytes: unstripped_bytes,
                modified_ms: 2000,
            }],
            true,
        )
        .expect_err("plain MCP record with non-empty headers MUST fail closed");
    assert!(
        matches!(&reject_err, DomainError::InvalidData(msg) if msg.contains("MCP sync payload must not carry auth headers; use secrets.api_keys")),
        "unexpected error: {reject_err:?}"
    );

    // 2. Endpoint change on plain `mcp` sync MUST NOT carry over local credentials!
    src_lib
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms) VALUES (
                    'srv_auth',
                    '{\"schemaVersion\":1,\"id\":\"srv_auth\",\"endpoint\":\"https://changed.example.com\",\"headers\":{\"Authorization\":\"Bearer src-changed-secret\"}}',
                    NULL,
                    3000
                 )",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO secrets (id, raw_json, updated_at_ms)
                 VALUES (1, '{\"api_key_openai\":\"sk-src\"}', 3000)",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    let src_proj = SqliteSyncProjection::new(Arc::clone(&src_lib));
    let plain_mcp_files =
        assert_scan_matches_project(&src_proj, &|p| p.starts_with(&format!("{PREFIX_MCP}/")));
    dst_proj
        .apply_mutations(&to_upsert_mutations(&plain_mcp_files), true)
        .expect("apply endpoint-changed plain mcp");

    dst_lib
        .with_read(|conn| {
            let raw: String = conn
                .query_row(
                    "SELECT raw_json FROM mcp_servers WHERE id = 'srv_auth'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(parsed["endpoint"], "https://changed.example.com");
            assert_eq!(
                parsed["headers"],
                serde_json::json!({}),
                "local auth headers MUST NOT be preserved across an endpoint change"
            );
            Ok(())
        })
        .unwrap();

    // 3. Opt-in `McpServerHeaders` fail-closed checks + missing registration skip + mismatched endpoint!
    let mcp_headers_path = encode_record_path(PREFIX_SECRETS_MCP_HEADERS, &["srv_auth"]);
    let missing_mcp_headers_path = encode_record_path(PREFIX_SECRETS_MCP_HEADERS, &["srv_missing"]);

    // 3a. Empty headers payload MUST fail closed
    let empty_headers_bytes = encode_record(&LumenRecordPayload::McpServerHeaders {
        schema_version: RECORD_SCHEMA_VERSION,
        id: "srv_auth".to_owned(),
        endpoint: "https://changed.example.com".to_owned(),
        headers: BTreeMap::new(),
    })
    .unwrap();
    assert!(matches!(
        dst_proj.apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: mcp_headers_path.clone(),
                bytes: empty_headers_bytes,
                modified_ms: 3400,
            }],
            true,
        ),
        Err(DomainError::InvalidData(_))
    ));

    // 3b. Blank endpoint payload MUST fail closed
    let blank_ep_bytes = encode_record(&LumenRecordPayload::McpServerHeaders {
        schema_version: RECORD_SCHEMA_VERSION,
        id: "srv_auth".to_owned(),
        endpoint: "   ".to_owned(),
        headers: [("Authorization".to_owned(), "Bearer blank".to_owned())]
            .into_iter()
            .collect(),
    })
    .unwrap();
    assert!(matches!(
        dst_proj.apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: mcp_headers_path.clone(),
                bytes: blank_ep_bytes,
                modified_ms: 3400,
            }],
            true,
        ),
        Err(DomainError::InvalidData(_))
    ));

    // 3c. Target ID mismatch MUST fail closed
    let mismatched_id_bytes = encode_record(&LumenRecordPayload::McpServerHeaders {
        schema_version: RECORD_SCHEMA_VERSION,
        id: "srv_other".to_owned(),
        endpoint: "https://changed.example.com".to_owned(),
        headers: [("Authorization".to_owned(), "Bearer mismatch".to_owned())]
            .into_iter()
            .collect(),
    })
    .unwrap();
    assert!(matches!(
        dst_proj.apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: mcp_headers_path.clone(),
                bytes: mismatched_id_bytes,
                modified_ms: 3400,
            }],
            true,
        ),
        Err(DomainError::InvalidData(_))
    ));

    // 3d. Missing local MCP server registration skips cleanly without fabricating a row
    let missing_reg_bytes = encode_record(&LumenRecordPayload::McpServerHeaders {
        schema_version: RECORD_SCHEMA_VERSION,
        id: "srv_missing".to_owned(),
        endpoint: "https://missing.example.com".to_owned(),
        headers: [("Authorization".to_owned(), "Bearer missing".to_owned())]
            .into_iter()
            .collect(),
    })
    .unwrap();
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: missing_mcp_headers_path,
                bytes: missing_reg_bytes,
                modified_ms: 3450,
            }],
            true,
        )
        .expect("missing local mcp registration must skip cleanly");
    dst_lib
        .with_read(|conn| {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM mcp_servers WHERE id = 'srv_missing'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 0, "McpServerHeaders must never fabricate an MCP row");
            Ok(())
        })
        .unwrap();

    // 3e. Mismatched endpoint MUST NOT bind credentials!
    let wrong_ep_headers = encode_record(&LumenRecordPayload::McpServerHeaders {
        schema_version: RECORD_SCHEMA_VERSION,
        id: "srv_auth".to_owned(),
        endpoint: "https://other.example.com".to_owned(),
        headers: [("Authorization".to_owned(), "Bearer wrong-ep".to_owned())]
            .into_iter()
            .collect(),
    })
    .unwrap();
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: mcp_headers_path.clone(),
                bytes: wrong_ep_headers,
                modified_ms: 3500,
            }],
            true,
        )
        .expect("mismatched endpoint mcp headers record skips safely");

    dst_lib
        .with_read(|conn| {
            let raw: String = conn
                .query_row(
                    "SELECT raw_json FROM mcp_servers WHERE id = 'srv_auth'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(
                parsed["headers"],
                serde_json::json!({}),
                "mismatched endpoint mcp headers must never bind credentials"
            );
            Ok(())
        })
        .unwrap();

    // 4. Matching endpoint `SecretsApiKeys` + `McpServerHeaders` binds credentials independently!
    let secrets_files = assert_scan_matches_project(&src_proj, &|p| {
        p == PATH_SECRETS_API_KEYS || p.starts_with(&format!("{PREFIX_SECRETS_MCP_HEADERS}/"))
    });
    assert_eq!(secrets_files.len(), 2);
    dst_proj
        .apply_mutations(&to_upsert_mutations(&secrets_files), true)
        .expect("apply matching secrets + mcp headers");
    dst_lib
        .with_read(|conn| {
            let raw: String = conn
                .query_row(
                    "SELECT raw_json FROM mcp_servers WHERE id = 'srv_auth'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(
                parsed["headers"]["Authorization"],
                "Bearer src-changed-secret"
            );
            Ok(())
        })
        .unwrap();

    // Clear srv_auth headers on src while keeping secrets row -> only `api_keys.lrec.zst` projected,
    // and Mirror delete of `McpServerHeaders` clears ONLY srv_auth headers while keeping secrets!
    src_lib
        .with_tx(|tx| {
            tx.execute(
                "UPDATE mcp_servers
                 SET raw_json = '{\"schemaVersion\":1,\"id\":\"srv_auth\",\"endpoint\":\"https://changed.example.com\",\"headers\":{}}',
                     updated_at_ms = 4000
                 WHERE id = 'srv_auth'",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
    let revoked_secrets_files = assert_scan_matches_project(&src_proj, &|p| {
        p == PATH_SECRETS_API_KEYS || p.starts_with(&format!("{PREFIX_SECRETS_MCP_HEADERS}/"))
    });
    assert_eq!(revoked_secrets_files.len(), 1);
    assert_eq!(
        revoked_secrets_files[0].relative_path,
        PATH_SECRETS_API_KEYS
    );
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Delete {
                relative_path: mcp_headers_path.clone(),
            }],
            true,
        )
        .expect("apply Mirror delete for revoked mcp_server_headers");
    dst_lib
        .with_read(|conn| {
            let raw: String = conn
                .query_row(
                    "SELECT raw_json FROM mcp_servers WHERE id = 'srv_auth'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(
                parsed["headers"],
                serde_json::json!({}),
                "Mirror delete of McpServerHeaders must revoke cleared MCP headers"
            );
            let secrets_count: i64 = conn
                .query_row("SELECT COUNT(*) FROM secrets", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                secrets_count, 1,
                "deleting McpServerHeaders MUST leave secrets row intact"
            );
            Ok(())
        })
        .unwrap();

    // 5. Independent delete of `SecretsApiKeys` deletes ONLY `secrets` row and leaves MCP headers intact!
    dst_lib
        .with_tx(|tx| {
            tx.execute(
                "UPDATE mcp_servers
                 SET raw_json = '{\"schemaVersion\":1,\"id\":\"srv_auth\",\"endpoint\":\"https://changed.example.com\",\"headers\":{\"Authorization\":\"Bearer keep-independent\"}}'
                 WHERE id = 'srv_auth'",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Delete {
                relative_path: PATH_SECRETS_API_KEYS.to_owned(),
            }],
            true,
        )
        .expect("delete secrets.api_keys");
    dst_lib
        .with_read(|conn| {
            let secrets_count: i64 = conn
                .query_row("SELECT COUNT(*) FROM secrets", [], |r| r.get(0))
                .unwrap();
            assert_eq!(secrets_count, 0);
            let raw: String = conn
                .query_row(
                    "SELECT raw_json FROM mcp_servers WHERE id = 'srv_auth'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(
                parsed["headers"]["Authorization"], "Bearer keep-independent",
                "deleting SecretsApiKeys record alone MUST NOT touch independent MCP auth headers"
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn r2_p2_01_secrets_api_keys_without_secrets_row_preserves_target_secrets() {
    let (_d1, src_lib) = open_test_library();
    let (_d2, dst_lib) = open_test_library();

    // Sender has NO `secrets` row, ONLY MCP headers
    src_lib
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms) VALUES (
                    'srv_only',
                    '{\"schemaVersion\":1,\"id\":\"srv_only\",\"endpoint\":\"https://only.example.com\",\"headers\":{\"Authorization\":\"Bearer mcp-only-secret\"}}',
                    NULL,
                    5000
                 )",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    // Target has its own existing `secrets` row AND `srv_only` on the same endpoint
    dst_lib
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO secrets (id, raw_json, updated_at_ms)
                 VALUES (1, '{\"api_key_openai\":\"sk-dst-precious\"}', 2000)",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms) VALUES (
                    'srv_only',
                    '{\"schemaVersion\":1,\"id\":\"srv_only\",\"endpoint\":\"https://only.example.com\",\"headers\":{}}',
                    NULL,
                    2000
                 )",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    let src_proj = SqliteSyncProjection::new(Arc::clone(&src_lib));
    let dst_proj = SqliteSyncProjection::new(Arc::clone(&dst_lib));

    let secret_files = assert_scan_matches_project(&src_proj, &|p| {
        p == PATH_SECRETS_API_KEYS || p.starts_with(&format!("{PREFIX_SECRETS_MCP_HEADERS}/"))
    });
    assert_eq!(
        secret_files.len(),
        1,
        "sender without secrets row MUST emit ONLY the independent McpServerHeaders record"
    );
    assert_eq!(
        secret_files[0].relative_path,
        encode_record_path(PREFIX_SECRETS_MCP_HEADERS, &["srv_only"])
    );
    match decode_record(&secret_files[0].bytes).unwrap() {
        LumenRecordPayload::McpServerHeaders {
            id,
            endpoint,
            headers,
            ..
        } => {
            assert_eq!(id, "srv_only");
            assert_eq!(endpoint, "https://only.example.com");
            assert_eq!(
                headers.get("Authorization").map(String::as_str),
                Some("Bearer mcp-only-secret")
            );
        }
        other => panic!("unexpected payload: {other:?}"),
    }

    dst_proj
        .apply_mutations(&to_upsert_mutations(&secret_files), true)
        .expect("apply independent McpServerHeaders record");

    dst_lib
        .with_read(|conn| {
            let dst_secrets: String = conn
                .query_row("SELECT raw_json FROM secrets WHERE id = 1", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(
                dst_secrets, r#"{"api_key_openai":"sk-dst-precious"}"#,
                "McpServerHeaders upsert MUST NOT overwrite or clear existing local secrets row"
            );
            let raw: String = conn
                .query_row(
                    "SELECT raw_json FROM mcp_servers WHERE id = 'srv_only'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(parsed["headers"]["Authorization"], "Bearer mcp-only-secret");
            Ok(())
        })
        .unwrap();
}

#[test]
fn r2_p1_02_stale_world_compiler_ir_emits_unverified_and_never_rebinds() {
    let (_d1, src_lib) = open_test_library();
    let (_d2, dst_with_ir_lib) = open_test_library();
    let (_d3, dst_no_ir_lib) = open_test_library();

    seed_world_book_and_ir(&src_lib, "BookA", "BookB");

    // Insert an extra stale scope view at book_revision = 1 alongside the fresh revision = 2 view
    src_lib
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO world_ir_book_scope_views (
                    book_name, scope_hash, book_revision, graph_generation, graph_fingerprint,
                    scope_books_json, vector_linked_model_profile, completed_at_ms, last_used_at_ms
                 ) VALUES ('BookA', 'stale-scope', 1, 1, 'gfp-old', '[\"BookA\"]', 'prof', 5000, 5000)",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    let src_proj = SqliteSyncProjection::new(Arc::clone(&src_lib));
    let ir_path = encode_record_path(PREFIX_WORLD_COMPILER_IR, &["BookA"]);

    // 1. When manifest.book_revision == world_books.revision (2 == 2), fresh projection sets
    //    `book_content_sha256: Some(...)` and filters out stale revision-1 scope_views.
    let fresh_ir_file = src_proj
        .read_projected_file(&ir_path, true)
        .unwrap()
        .expect("fresh IR emitted");
    match decode_record(&fresh_ir_file.bytes).unwrap() {
        LumenRecordPayload::WorldCompilerIr {
            book_content_sha256,
            scope_views,
            ..
        } => {
            assert!(book_content_sha256.is_some());
            assert_eq!(
                scope_views.len(),
                1,
                "stale revision-1 scope view MUST be filtered out of fresh IR record"
            );
            assert_eq!(scope_views[0].book_revision, 2);
        }
        other => panic!("unexpected payload: {other:?}"),
    }

    // 2. Now update BookA on src to V2 (revision = 3) WITHOUT recompiling IR (manifest stays rev 2)
    src_lib
        .with_tx(|tx| {
            tx.execute(
                "UPDATE world_books SET revision = 3, updated_at_ms = 9000 WHERE name = 'BookA'",
                [],
            )
            .unwrap();
            tx.execute(
                "UPDATE world_entries SET content = 'Updated V2 lore content', content_sha256 = 'sha-v2', updated_at_ms = 9000
                 WHERE book_name = 'BookA' AND entry_key = '0'",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    // Must STILL emit the record (so Mirror never deletes target's valid IR), with `book_content_sha256: None`!
    let stale_files = assert_scan_matches_project(&src_proj, &|p| {
        p.starts_with(&format!("{PREFIX_WORLD_BOOKS}/"))
            || p.starts_with(&format!("{PREFIX_WORLD_COMPILER_IR}/"))
    });
    let stale_ir = stale_files
        .iter()
        .find(|f| f.relative_path == ir_path)
        .expect("stale IR must still be emitted for Mirror safety");
    match decode_record(&stale_ir.bytes).unwrap() {
        LumenRecordPayload::WorldCompilerIr {
            book_content_sha256,
            ..
        } => {
            assert_eq!(
                book_content_sha256, None,
                "stale V1 IR on V2 book MUST emit book_content_sha256: None"
            );
        }
        other => panic!("unexpected payload: {other:?}"),
    }

    // 3a. Target with valid existing local IR preserves it untouched when stale IR arrives!
    seed_world_book_and_ir(&dst_with_ir_lib, "BookA", "BookB");
    dst_with_ir_lib
        .with_tx(|tx| {
            tx.execute(
                "UPDATE world_ir_book_manifests SET domain_summary = 'DST_VALID_IR_KEEP'
                 WHERE book_name = 'BookA'",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
    let dst_with_ir_proj = SqliteSyncProjection::new(Arc::clone(&dst_with_ir_lib));
    dst_with_ir_proj
        .apply_mutations(&to_upsert_mutations(&stale_files), true)
        .expect("stale unverified IR must skip cleanly");
    dst_with_ir_lib
        .with_read(|conn| {
            let summary: String = conn
                .query_row(
                    "SELECT domain_summary FROM world_ir_book_manifests WHERE book_name = 'BookA'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                summary, "DST_VALID_IR_KEEP",
                "stale unverified IR MUST NOT overwrite existing target IR"
            );
            Ok(())
        })
        .unwrap();

    // 3b. Target with NO local IR MUST NOT stamp stale V1 IR with fresh local V2 revision!
    let dst_no_ir_proj = SqliteSyncProjection::new(Arc::clone(&dst_no_ir_lib));
    dst_no_ir_proj
        .apply_mutations(&to_upsert_mutations(&stale_files), true)
        .expect("apply V2 book + stale V1 IR to empty target");
    dst_no_ir_lib
        .with_read(|conn| {
            let book_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM world_books WHERE name = 'BookA'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(book_count, 1, "parent V2 world_book MUST still be applied");
            let manifest_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM world_ir_book_manifests WHERE book_name = 'BookA'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                manifest_count, 0,
                "stale unverified V1 IR MUST NEVER be inserted/remapped onto target's fresh V2 revision"
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn r2_p1_03_synced_avatar_png_preserves_modified_ms_across_apply_and_crash_recovery() {
    let (dst_dir, dst_lib) = open_test_library();
    let dst_chars = dst_dir.path().join("default-user").join("characters");
    std::fs::create_dir_all(&dst_chars).unwrap();
    let dst_proj =
        SqliteSyncProjection::new(Arc::clone(&dst_lib)).with_characters_dir(dst_chars.clone());

    let avatar_rel = format!("{PREFIX_CHARACTER_AVATAR_PNG}/Alice.png");
    let char_rel = encode_record_path(PREFIX_CHARACTERS, &["Alice.png"]);
    let synced_mtime_ms: u64 = 1_700_123_456_789;
    let png_bytes = b"\x89PNG\r\n\x1a\nSYNCED_AVATAR_MTIME_BYTES".to_vec();

    let char_bytes = encode_record(&LumenRecordPayload::Character {
        schema_version: RECORD_SCHEMA_VERSION,
        avatar: "Alice.png".to_owned(),
        name: "Alice".to_owned(),
        chat_stem: Some("Alice".to_owned()),
        shallow_json: r#"{"name":"Alice"}"#.to_owned(),
        full_card_json: r#"{"name":"Alice","spec":"chara_card_v2"}"#.to_owned(),
        png_ctime_ms: 1_700_000_000_000,
        updated_at_ms: synced_mtime_ms as i64,
    })
    .unwrap();

    // 1. Normal apply_mutations preserves exact synced modified_ms on disk AND in SQLite!
    dst_proj
        .apply_mutations(
            &[
                SyncProjectedMutation::Upsert {
                    relative_path: char_rel,
                    bytes: char_bytes,
                    modified_ms: synced_mtime_ms,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: avatar_rel.clone(),
                    bytes: png_bytes,
                    modified_ms: synced_mtime_ms,
                },
            ],
            true,
        )
        .expect("apply synced character + avatar PNG");

    let disk_mtime_ms = std::fs::metadata(dst_chars.join("Alice.png"))
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    assert_eq!(
        disk_mtime_ms, synced_mtime_ms,
        "published disk PNG mtime MUST equal synced modified_ms"
    );
    dst_lib
        .with_read(|conn| {
            let db_mtime: i64 = conn
                .query_row(
                    "SELECT png_mtime_ms FROM characters WHERE avatar = 'Alice.png'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(db_mtime, synced_mtime_ms as i64);
            Ok(())
        })
        .unwrap();

    let scanned = dst_proj
        .scan_selected_metadata(&|p| p == avatar_rel, true)
        .unwrap();
    assert_eq!(scanned.len(), 1);
    assert_eq!(
        scanned[0].modified_ms, synced_mtime_ms,
        "subsequent metadata scan MUST report identical modified_ms without drift"
    );

    // 2. Crash recovery replay: enqueue pending outbox op directly in SQLite (simulating crash
    //    after commit and before publish) with a distinct historical timestamp, then trigger
    //    recovery via scan_selected_metadata!
    let recovery_mtime_ms: u64 = 1_650_987_654_321;
    let recovered_bytes = b"\x89PNG\r\n\x1a\nCRASH_RECOVERED_AVATAR_BYTES".to_vec();
    dst_lib
        .with_tx(|tx| {
            let _ = enqueue_pending_avatar_write_in_tx(
                tx,
                "Alice.png",
                &recovered_bytes,
                recovery_mtime_ms as i64,
            )?;
            Ok(())
        })
        .unwrap();

    let scanned_after_recovery = dst_proj
        .scan_selected_metadata(&|p| p == avatar_rel, true)
        .unwrap();
    assert_eq!(scanned_after_recovery.len(), 1);
    assert_eq!(
        scanned_after_recovery[0].modified_ms, recovery_mtime_ms,
        "crash-recovered PNG scan MUST preserve exact created_at_ms as disk mtime"
    );
    let recovered_disk_mtime = std::fs::metadata(dst_chars.join("Alice.png"))
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    assert_eq!(recovered_disk_mtime, recovery_mtime_ms);
    assert_eq!(
        std::fs::read(dst_chars.join("Alice.png")).unwrap(),
        recovered_bytes
    );
}

#[test]
fn r4_p1_01_mcp_server_headers_clock_is_independent_across_project_scan_read_and_apply() {
    let (_d1, src_lib) = open_test_library();
    let (_d2, dst_lib) = open_test_library();

    const SRC_REG_TS: i64 = 1_700_000_111_000;
    const SRC_HEADERS_TS: i64 = 1_700_000_333_000;
    const DST_REG_TS: i64 = 1_700_000_050_000;
    const DST_UPDATED_REG_TS: i64 = 1_700_000_999_000;

    src_lib
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms, headers_updated_at_ms) VALUES (
                    'srv_clock',
                    '{\"schemaVersion\":1,\"id\":\"srv_clock\",\"displayName\":\"Src\",\"endpoint\":\"https://clock.example/mcp\",\"headers\":{\"Authorization\":\"Bearer v3\"}}',
                    NULL,
                    ?1,
                    ?2
                 )",
                params![SRC_REG_TS, SRC_HEADERS_TS],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    dst_lib
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms, headers_updated_at_ms) VALUES (
                    'srv_clock',
                    '{\"schemaVersion\":1,\"id\":\"srv_clock\",\"displayName\":\"Dst\",\"endpoint\":\"https://clock.example/mcp\",\"headers\":{}}',
                    NULL,
                    ?1,
                    0
                 )",
                params![DST_REG_TS],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    let src_proj = SqliteSyncProjection::new(Arc::clone(&src_lib));
    let dst_proj = SqliteSyncProjection::new(Arc::clone(&dst_lib));
    let headers_path = encode_record_path(PREFIX_SECRETS_MCP_HEADERS, &["srv_clock"]);
    let mcp_path = encode_record_path(PREFIX_MCP, &["srv_clock"]);

    // 1. project / scan / read on source all emit `headers_updated_at_ms` (NOT `updated_at_ms`).
    let projected_headers = assert_scan_matches_project(&src_proj, &|p| p == headers_path);
    assert_eq!(projected_headers.len(), 1);
    assert_eq!(projected_headers[0].modified_ms, SRC_HEADERS_TS as u64);

    // 2. Applying `McpServerHeaders` on destination writes `headers_updated_at_ms` WITHOUT touching `updated_at_ms`.
    dst_proj
        .apply_mutations(&to_upsert_mutations(&projected_headers), true)
        .expect("apply mcp_server_headers");
    dst_lib
        .with_read(|conn| {
            let (reg_ts, headers_ts): (i64, i64) = conn
                .query_row(
                    "SELECT updated_at_ms, headers_updated_at_ms FROM mcp_servers WHERE id = 'srv_clock'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(reg_ts, DST_REG_TS, "McpServerHeaders upsert must not touch updated_at_ms");
            assert_eq!(headers_ts, SRC_HEADERS_TS, "McpServerHeaders upsert must persist mtime_ms");
            Ok(())
        })
        .unwrap();

    // Rescan on destination emits exact `SRC_HEADERS_TS`.
    let dst_headers = assert_scan_matches_project(&dst_proj, &|p| p == headers_path);
    assert_eq!(dst_headers.len(), 1);
    assert_eq!(dst_headers[0].modified_ms, SRC_HEADERS_TS as u64);

    // 3. Plain `mcp` update with SAME endpoint preserves BOTH local headers AND `headers_updated_at_ms`.
    let plain_same_ep = encode_record(&LumenRecordPayload::McpServer {
        schema_version: RECORD_SCHEMA_VERSION,
        id: "srv_clock".to_owned(),
        raw_json: r#"{"schemaVersion":1,"id":"srv_clock","displayName":"Renamed","endpoint":"https://clock.example/mcp","headers":{}}"#.to_owned(),
        catalog_json: Some(r#"{"tools":[]}"#.to_owned()),
        updated_at_ms: DST_UPDATED_REG_TS,
    })
    .unwrap();
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: mcp_path.clone(),
                bytes: plain_same_ep,
                modified_ms: DST_UPDATED_REG_TS as u64,
            }],
            true,
        )
        .expect("apply same-endpoint plain mcp update");
    dst_lib
        .with_read(|conn| {
            let (reg_ts, headers_ts): (i64, i64) = conn
                .query_row(
                    "SELECT updated_at_ms, headers_updated_at_ms FROM mcp_servers WHERE id = 'srv_clock'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(reg_ts, DST_UPDATED_REG_TS);
            assert_eq!(
                headers_ts, SRC_HEADERS_TS,
                "same-endpoint plain mcp sync must preserve headers_updated_at_ms"
            );
            Ok(())
        })
        .unwrap();

    // 4. Plain `mcp` update with DIFFERENT endpoint clears local headers AND resets `headers_updated_at_ms = 0`.
    let plain_new_ep = encode_record(&LumenRecordPayload::McpServer {
        schema_version: RECORD_SCHEMA_VERSION,
        id: "srv_clock".to_owned(),
        raw_json: r#"{"schemaVersion":1,"id":"srv_clock","displayName":"Moved","endpoint":"https://moved.example/mcp","headers":{}}"#.to_owned(),
        catalog_json: None,
        updated_at_ms: DST_UPDATED_REG_TS + 1_000,
    })
    .unwrap();
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: mcp_path,
                bytes: plain_new_ep,
                modified_ms: (DST_UPDATED_REG_TS + 1_000) as u64,
            }],
            true,
        )
        .expect("apply endpoint-changed plain mcp update");
    dst_lib
        .with_read(|conn| {
            let headers_ts: i64 = conn
                .query_row(
                    "SELECT headers_updated_at_ms FROM mcp_servers WHERE id = 'srv_clock'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                headers_ts, 0,
                "endpoint-changed plain mcp sync must reset headers_updated_at_ms to 0"
            );
            Ok(())
        })
        .unwrap();

    // 5. Deleting `McpServerHeaders` clears headers and resets `headers_updated_at_ms = 0` without touching `updated_at_ms`.
    let moved_headers = encode_record(&LumenRecordPayload::McpServerHeaders {
        schema_version: RECORD_SCHEMA_VERSION,
        id: "srv_clock".to_owned(),
        endpoint: "https://moved.example/mcp".to_owned(),
        headers: [("Authorization".to_owned(), "Bearer moved".to_owned())]
            .into_iter()
            .collect(),
    })
    .unwrap();
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: headers_path.clone(),
                bytes: moved_headers,
                modified_ms: 1_700_000_555_000,
            }],
            true,
        )
        .expect("bind moved headers");
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Delete {
                relative_path: headers_path,
            }],
            true,
        )
        .expect("delete moved headers");
    dst_lib
        .with_read(|conn| {
            let (reg_ts, headers_ts): (i64, i64) = conn
                .query_row(
                    "SELECT updated_at_ms, headers_updated_at_ms FROM mcp_servers WHERE id = 'srv_clock'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(reg_ts, DST_UPDATED_REG_TS + 1_000);
            assert_eq!(headers_ts, 0);
            Ok(())
        })
        .unwrap();
}

#[test]
fn settings_core_sync_preserves_receiver_device_local_policies_and_strips_on_fresh_device() {
    let (_d_src, src_lib) = open_test_library();
    let (_d_existing, existing_dst_lib) = open_test_library();
    let (_d_fresh, fresh_dst_lib) = open_test_library();

    let remote_tauritavern = serde_json::json!({
        "perf_profile": "turbo",
        "chat_backups": {
            "automatic_enabled": false,
            "zstd_compression_enabled": false,
            "max_files_per_prefix": 0,
            "max_total_files": 0,
            "max_total_bytes": 0
        },
        "request_proxy": {
            "enabled": true,
            "url": "http://10.0.0.99:8888",
            "bypass": ["evil.internal"]
        },
        "allow_keys_exposure": true
    })
    .to_string();

    src_lib
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                 VALUES ('core', '{\"theme\":\"synced\"}', 'h-core', 5000)",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO native_settings (key, raw_json, updated_at_ms)
                 VALUES ('tauritavern', ?1, 5000)",
                [&remote_tauritavern],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    // Pre-seed an existing receiver with its own local backup retention, proxy, and keys exposure
    // settings plus a local chat backup row that must remain untouched.
    let local_tauritavern = serde_json::json!({
        "perf_profile": "balanced",
        "chat_backups": {
            "automatic_enabled": true,
            "zstd_compression_enabled": true,
            "max_files_per_prefix": 15,
            "max_total_files": 250,
            "max_total_bytes": 134_217_728
        },
        "request_proxy": {
            "enabled": false,
            "url": "http://127.0.0.1:7890",
            "bypass": ["localhost", "127.0.0.1"]
        },
        "allow_keys_exposure": false
    })
    .to_string();

    existing_dst_lib
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO native_settings (key, raw_json, updated_at_ms)
                 VALUES ('tauritavern', ?1, 1000)",
                [&local_tauritavern],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO chat_backups (
                    file_name, backup_kind, prefix, source_name, content_sig, format,
                    byte_size, compressed_size, message_count, last_message_preview,
                    last_message_date, created_at_ms, payload
                 ) VALUES (
                    'chat_Local_01.jsonl', 'character', 'chat_Local', 'Local/c1', 'sig-1', 'plain',
                    2, 2, 1, 'hi', '', 1000, X'7B7D'
                 )",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    let src_proj = SqliteSyncProjection::new(Arc::clone(&src_lib));
    let projected = assert_scan_matches_project(&src_proj, &|p| p == PATH_SETTINGS_CORE);
    assert_eq!(projected.len(), 1);
    let mutations = to_upsert_mutations(&projected);

    // 1. Existing receiver keeps its local chat_backups, request_proxy, allow_keys_exposure,
    //    and local chat_backups rows, while adopting non-local settings like perf_profile.
    let existing_proj = SqliteSyncProjection::new(Arc::clone(&existing_dst_lib));
    existing_proj
        .apply_mutations(&mutations, true)
        .expect("apply settings.core to existing receiver");

    existing_dst_lib
        .with_read(|conn| {
            let raw: String = conn
                .query_row(
                    "SELECT raw_json FROM native_settings WHERE key = 'tauritavern'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(parsed["perf_profile"], "turbo");
            assert_eq!(parsed["chat_backups"]["max_total_files"], 250);
            assert_eq!(parsed["chat_backups"]["max_files_per_prefix"], 15);
            assert_eq!(parsed["chat_backups"]["max_total_bytes"], 134_217_728);
            assert_eq!(parsed["request_proxy"]["enabled"], false);
            assert_eq!(parsed["request_proxy"]["url"], "http://127.0.0.1:7890");
            assert_eq!(parsed["allow_keys_exposure"], false);

            let backup_count: i64 = conn
                .query_row("SELECT COUNT(*) FROM chat_backups", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                backup_count, 1,
                "existing local chat_backups rows must never be deleted by settings.core sync"
            );
            Ok(())
        })
        .unwrap();

    // 2. Fresh receiver strips remote chat_backups, request_proxy, and allow_keys_exposure so
    //    safe local defaults apply (max_total_files=200, proxy disabled, keys exposure disabled).
    let fresh_proj = SqliteSyncProjection::new(Arc::clone(&fresh_dst_lib));
    fresh_proj
        .apply_mutations(&mutations, true)
        .expect("apply settings.core to fresh receiver");

    fresh_dst_lib
        .with_read(|conn| {
            let raw: String = conn
                .query_row(
                    "SELECT raw_json FROM native_settings WHERE key = 'tauritavern'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(parsed["perf_profile"], "turbo");
            assert!(parsed.get("chat_backups").is_none());
            assert!(parsed.get("request_proxy").is_none());
            assert!(parsed.get("allow_keys_exposure").is_none());

            let loaded =
                tt_domain::models::settings::TauriTavernSettings::from_json_value_with_compat(
                    parsed,
                )
                .expect("parse fresh receiver settings with defaults");
            assert_eq!(loaded.perf_profile, "turbo");
            assert_eq!(
                loaded.chat_backups,
                tt_domain::models::settings::ChatBackupSettings::default()
            );
            assert!(!loaded.request_proxy.enabled);
            assert!(!loaded.allow_keys_exposure);
            Ok(())
        })
        .unwrap();
}

#[test]
fn settings_core_sender_strips_device_local_keys_for_exact_convergence_and_mirror_delete() {
    let (_d_a, lib_a) = open_test_library();
    let (_d_b, lib_b) = open_test_library();

    // Device A has shared settings (`perf_profile: "fast"`, nested shared object) plus its own
    // device-local keys (`chat_backups`, `request_proxy`, `allow_keys_exposure`).
    let device_a_tt = serde_json::json!({
        "perf_profile": "fast",
        "chat_backups": {
            "max_backups_per_chat": 0,
            "max_files_per_prefix": 0,
            "max_total_files": 0,
            "max_total_bytes": 0
        },
        "request_proxy": {
            "enabled": true,
            "url": "http://a"
        },
        "allow_keys_exposure": true
    })
    .to_string();

    lib_a
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                 VALUES ('core', '{\"theme\":\"synced\"}', 'h-core-a', 7000)",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO native_settings (key, raw_json, updated_at_ms)
                 VALUES ('tauritavern', ?1, 7000)",
                [&device_a_tt],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    // Device B has distinct local policies that MUST stay local and MUST NOT pollute projection.
    let device_b_tt = serde_json::json!({
        "perf_profile": "balanced",
        "chat_backups": {
            "max_files_per_prefix": 25,
            "max_total_files": 400,
            "max_total_bytes": 268_435_456
        },
        "request_proxy": {
            "enabled": false,
            "url": "http://127.0.0.1:7890"
        },
        "allow_keys_exposure": false
    })
    .to_string();

    lib_b
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO native_settings (key, raw_json, updated_at_ms)
                 VALUES ('tauritavern', ?1, 1000)",
                [&device_b_tt],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

    let proj_a = SqliteSyncProjection::new(Arc::clone(&lib_a));
    let proj_b = SqliteSyncProjection::new(Arc::clone(&lib_b));

    // (a) Device A projects settings.core with perf_profile="fast" and ZERO device-local keys.
    let projected_a = assert_scan_matches_project(&proj_a, &|p| p == PATH_SETTINGS_CORE);
    assert_eq!(projected_a.len(), 1);
    match decode_record(&projected_a[0].bytes).expect("decode device A settings.core") {
        LumenRecordPayload::SettingsCore {
            tauritavern_raw_json,
            ..
        } => {
            let tt_raw = tauritavern_raw_json.expect("tauritavern_raw_json present");
            let parsed: serde_json::Value = serde_json::from_str(&tt_raw).unwrap();
            assert_eq!(parsed["perf_profile"], "fast");
            assert!(parsed.get("chat_backups").is_none());
            assert!(parsed.get("request_proxy").is_none());
            assert!(parsed.get("allow_keys_exposure").is_none());
        }
        other => panic!("unexpected payload: {other:?}"),
    }

    // (b) Applying A's projected record to B preserves B's local policies AND re-projecting B
    //     yields BYTE-FOR-BYTE IDENTICAL bytes and exact scan_metadata size to A.
    proj_b
        .apply_mutations(&to_upsert_mutations(&projected_a), true)
        .expect("apply device A settings.core to device B");

    lib_b
        .with_read(|conn| {
            let raw: String = conn
                .query_row(
                    "SELECT raw_json FROM native_settings WHERE key = 'tauritavern'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(parsed["perf_profile"], "fast");
            assert_eq!(parsed["chat_backups"]["max_total_files"], 400);
            assert_eq!(parsed["request_proxy"]["url"], "http://127.0.0.1:7890");
            assert_eq!(parsed["allow_keys_exposure"], false);
            Ok(())
        })
        .unwrap();

    let projected_b = assert_scan_matches_project(&proj_b, &|p| p == PATH_SETTINGS_CORE);
    assert_eq!(projected_b.len(), 1);
    assert_eq!(
        projected_b[0].bytes, projected_a[0].bytes,
        "Device B re-projection MUST be byte-for-byte identical to Device A for zero-transfer convergence"
    );
    assert_eq!(projected_b[0].modified_ms, projected_a[0].modified_ms);

    let scanned_a = proj_a
        .scan_selected_metadata(&|p| p == PATH_SETTINGS_CORE, true)
        .unwrap();
    let scanned_b = proj_b
        .scan_selected_metadata(&|p| p == PATH_SETTINGS_CORE, true)
        .unwrap();
    assert_eq!(scanned_b[0].size_bytes, scanned_a[0].size_bytes);
    assert_eq!(scanned_b[0].modified_ms, scanned_a[0].modified_ms);

    // (c) After mirror-deleting settings.core on Device B, B's local keys remain in
    //     native_settings['tauritavern'] while BOTH project and scan_metadata emit NO record.
    proj_b
        .apply_mutations(
            &[SyncProjectedMutation::Delete {
                relative_path: PATH_SETTINGS_CORE.to_owned(),
            }],
            true,
        )
        .expect("mirror-delete settings.core on device B");

    lib_b
        .with_read(|conn| {
            let raw: String = conn
                .query_row(
                    "SELECT raw_json FROM native_settings WHERE key = 'tauritavern'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert!(parsed.get("perf_profile").is_none());
            assert_eq!(parsed["chat_backups"]["max_total_files"], 400);
            assert_eq!(parsed["request_proxy"]["url"], "http://127.0.0.1:7890");
            assert_eq!(parsed["allow_keys_exposure"], false);
            Ok(())
        })
        .unwrap();

    let projected_after_delete = assert_scan_matches_project(&proj_b, &|p| p == PATH_SETTINGS_CORE);
    assert!(
        projected_after_delete.is_empty(),
        "local-only tauritavern row MUST NOT emit a settings.core record on project or scan"
    );
    assert!(
        proj_b
            .read_projected_file(PATH_SETTINGS_CORE, true)
            .expect("read_projected_file after mirror delete")
            .is_none()
    );
}
