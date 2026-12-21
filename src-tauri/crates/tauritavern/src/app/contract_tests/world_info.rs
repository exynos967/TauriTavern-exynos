use super::*;
use tt_application::services::world_info_service::WorldInfoService;

#[tokio::test]
async fn world_info_document_replacement_preserves_text_and_rejects_invalid_updates() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let library = SqliteLibrary::open(root).expect("open sqlite library");
    let service = WorldInfoService::new(Arc::new(SqliteWorldInfoRepository::new(
        library,
        Arc::default(),
        4 * 1024 * 1024,
    )));
    let json = r#"{ "z":9007199254740993,"entries":{},"originalData":{"b":"你好 👋","a":1,"opaque":"\ud800"} }"#;
    let request = format!(
        r#"{{"name":false,"data":null,"extra":{{"data":"unrelated }}"}},"data": {json}, "name":" 世界 "}}"#
    );
    let session = service.begin_commit().await.unwrap();
    let mut offset = 0;
    for bytes in request.as_bytes().chunks(7) {
        offset = service
            .append_commit(&session.session_id, offset, bytes)
            .await
            .unwrap();
    }
    service
        .finish_commit(&session.session_id, offset)
        .await
        .unwrap();
    assert_eq!(
        service.get_world_info(" 世界 ").await.unwrap().bytes,
        json.as_bytes()
    );

    // A complete body must not be published if the enclosing request is malformed.
    let invalid = r#"{"name":" 世界 ","data":{"entries":{}},}"#.as_bytes();
    let session = service.begin_commit().await.unwrap();
    let size = service
        .append_commit(&session.session_id, 0, invalid)
        .await
        .unwrap();
    assert!(
        service
            .finish_commit(&session.session_id, size)
            .await
            .is_err()
    );
    assert_eq!(
        service.get_world_info(" 世界 ").await.unwrap().bytes,
        json.as_bytes()
    );
    let staging = root.join("_tauritavern/.staging/world-info");
    if staging.exists() {
        assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn world_info_service_open_json_streams_atomic_snapshot_and_guards_delete() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let library = SqliteLibrary::open(temp.path()).expect("open sqlite library");
    let service = WorldInfoService::new(Arc::new(SqliteWorldInfoRepository::new(
        library,
        Arc::default(),
        4 * 1024 * 1024,
    )));

    // Missing book opens as None (caller maps to revision 0).
    assert!(
        service
            .open_world_info_json("Missing")
            .await
            .unwrap()
            .is_none()
    );

    // Create book at revision 0 -> lands at revision 1.
    let v1 =
        r#"{"name":"AtomicLore","data":{"entries":{"0":{"uid":0,"key":["a"],"content":"v1"}}}}"#;
    let session = service
        .begin_commit_with_expected_revision(Some(0))
        .await
        .unwrap();
    let size = service
        .append_commit(&session.session_id, 0, v1.as_bytes())
        .await
        .unwrap();
    let commit1 = service
        .finish_commit_with_revision(&session.session_id, size)
        .await
        .unwrap();
    assert_eq!(commit1.revision, 1);

    // Open byte stream + revision atomically and drain in small chunks.
    let (mut reader, rev) = service
        .open_world_info_json("AtomicLore")
        .await
        .unwrap()
        .expect("book should exist");
    assert_eq!(rev, 1);
    let mut streamed = Vec::new();
    loop {
        let chunk = reader.read_chunk(13).await.unwrap();
        if chunk.is_empty() {
            break;
        }
        streamed.extend_from_slice(&chunk);
    }
    assert!(
        String::from_utf8(streamed)
            .unwrap()
            .contains("\"content\":\"v1\"")
    );

    // Update revision 1 -> 2, then stale delete at revision 1 must return Conflict.
    let v2 =
        r#"{"name":"AtomicLore","data":{"entries":{"0":{"uid":0,"key":["a"],"content":"v2"}}}}"#;
    let session2 = service
        .begin_commit_with_expected_revision(Some(1))
        .await
        .unwrap();
    let size2 = service
        .append_commit(&session2.session_id, 0, v2.as_bytes())
        .await
        .unwrap();
    let commit2 = service
        .finish_commit_with_revision(&session2.session_id, size2)
        .await
        .unwrap();
    assert_eq!(commit2.revision, 2);

    let err = service
        .delete_world_info_with_revision("AtomicLore", Some(1))
        .await
        .expect_err("stale delete must fail with Conflict");
    assert!(matches!(
        err,
        tt_application::errors::ApplicationError::Conflict(_)
    ));

    // Delete with matching revision 2 succeeds and subsequent open returns None.
    service
        .delete_world_info_with_revision("AtomicLore", Some(2))
        .await
        .expect("matching revision delete succeeds");
    assert!(
        service
            .open_world_info_json("AtomicLore")
            .await
            .unwrap()
            .is_none()
    );
}
