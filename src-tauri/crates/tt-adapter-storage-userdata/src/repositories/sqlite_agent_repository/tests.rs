use std::fs;
use std::path::Path;
use std::sync::Arc;

use chrono::Utc;
use serde_json::{Value, json};

use tt_adapter_storage_core::sqlite::rusqlite::params;
use tt_adapter_storage_core::sqlite::{SqliteLibrary, map_sqlite_error};
use tt_domain::errors::DomainError;
use tt_domain::models::agent::session::{AgentSession, NewAgentSessionMessage};
use tt_domain::models::agent::{
    AgentModelContentPart, AgentModelMessage, AgentModelRole, AgentRun, AgentRunEventLevel,
    AgentRunStatus, AgentRunTarget, AgentToolImage, AgentToolResult, WorkspacePath,
};
use tt_domain::models::tool::ToolId;
use tt_ports::repositories::agent_run_repository::{AgentRunEventReadQuery, AgentRunRepository};
use tt_ports::repositories::agent_session_repository::{
    AgentSessionForkSource, AgentSessionMessageReadQuery, AgentSessionRepository,
};
use tt_ports::repositories::workspace_repository::WorkspaceRepository;
use tt_ports::workspace_fs::{WorkspaceFs, WorkspaceWriteGuard};

use super::SqliteAgentRepository;
use super::prompt_snapshot_migration::{
    META_AGENT_PROMPT_SNAPSHOTS_STRIPPED_V1, migrate_agent_prompt_snapshots,
    strip_agent_prompt_snapshots_in_dir, strip_sqlite_agent_run_prompt_snapshots,
};

fn path(value: &str) -> WorkspacePath {
    WorkspacePath::parse(value).expect("valid workspace path")
}

fn sample_session(id: &str) -> AgentSession {
    AgentSession {
        id: id.into(),
        created_at: Utc::now(),
        title: None,
        last_used_at: None,
        forked_from: None,
    }
}

fn new_message(run_id: &str, message: AgentModelMessage) -> NewAgentSessionMessage {
    NewAgentSessionMessage {
        run_id: run_id.into(),
        message,
        origin: None,
        compaction: None,
    }
}

fn text_message(role: AgentModelRole, text: &str) -> AgentModelMessage {
    AgentModelMessage {
        role,
        parts: vec![AgentModelContentPart::Text { text: text.into() }],
        provider_metadata: Value::Null,
    }
}

async fn create_session_run(
    repo: &SqliteAgentRepository,
    session_id: &str,
    run_id: &str,
) -> (AgentRun, Arc<dyn WorkspaceFs>) {
    let run = AgentRun {
        id: run_id.into(),
        workspace_id: session_id.into(),
        target: AgentRunTarget::Session {
            session_id: session_id.into(),
        },
        profile_id: None,
        status: AgentRunStatus::Created,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    repo.create_run(&run).await.expect("create session run");
    let files = repo
        .open_filesystem(run_id)
        .await
        .expect("open run filesystem");
    (run, files)
}

#[test]
fn past_snapshots_lose_only_their_messages_and_are_migrated_once() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let write = |relative: &str, text: &str| {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    let read_json = |relative: &str| -> Value {
        serde_json::from_slice(&fs::read(root.join(relative)).unwrap()).unwrap()
    };

    let messages = json!([{ "role": "user", "content": "hello" }]);
    let kept = json!({
        "generationParameters": { "model": "m" },
        "frozenRunInputSnapshot": { "promptInputs": { "messages": messages } }
    });
    let mut stored = kept.clone();
    stored["messages"] = messages.clone();
    let session = "sessions/s/runs/r/input/prompt_snapshot.json";
    let child = "chats/c/runs/r/input/invocations/i/prompt_snapshot.json";
    let legacy = "chats/c/runs/r/input/prompt_snapshot.json";
    let damaged = "chats/c/runs/damaged/input/prompt_snapshot.json";
    write(session, &stored.to_string());
    write(child, &stored.to_string());
    write(
        legacy,
        &json!({ "chatCompletionPayload": { "model": "m", "messages": messages } }).to_string(),
    );
    write(damaged, "{");

    migrate_agent_prompt_snapshots(root).unwrap();
    assert_eq!(read_json(session), kept);
    assert_eq!(read_json(child), kept);
    assert_eq!(
        read_json(legacy),
        json!({ "chatCompletionPayload": { "model": "m" } })
    );
    assert_eq!(fs::read_to_string(root.join(damaged)).unwrap(), "{");

    // Marker prevents a second pass from re-scanning.
    write(session, &stored.to_string());
    migrate_agent_prompt_snapshots(root).unwrap();
    assert_eq!(read_json(session), stored);

    // Direct `strip_agent_prompt_snapshots_in_dir` ignores the marker (used for staged archives).
    strip_agent_prompt_snapshots_in_dir(root).unwrap();
    assert_eq!(read_json(session), kept);
}

#[test]
fn sqlite_prompt_snapshot_migration_strips_messages_once_and_preserves_damaged_rows() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let library = SqliteLibrary::open(temp.path()).expect("open sqlite");

    let messages = json!([{ "role": "user", "content": "hello" }]);
    let kept = json!({
        "generationParameters": { "model": "m" },
        "frozenRunInputSnapshot": { "promptInputs": { "messages": messages } }
    });
    let mut stored = kept.clone();
    stored["messages"] = messages.clone();
    let legacy = json!({
        "chatCompletionPayload": { "model": "m", "messages": messages }
    });

    let insert_run = |run_id: &str, input_prompt_json: Option<&str>| {
        library
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO agent_runs (
                        run_id, scope_kind, scope_id, session_id, status,
                        created_at_ms, updated_at_ms, raw_json, input_prompt_json
                    ) VALUES (?1, 'chat', 'ws1', NULL, 'completed', 100, 100, '{}', ?2)",
                    params![run_id, input_prompt_json],
                )
                .map_err(|e| map_sqlite_error("insert test agent_run", e))?;
                Ok(())
            })
            .unwrap();
    };

    insert_run("run_modern", Some(&stored.to_string()));
    insert_run("run_legacy", Some(&legacy.to_string()));
    insert_run("run_damaged", Some("{"));
    insert_run("run_null", None);

    strip_sqlite_agent_run_prompt_snapshots(&library).unwrap();

    let read_prompt = |run_id: &str| -> Option<String> {
        library
            .with_read(|conn| {
                conn.query_row(
                    "SELECT input_prompt_json FROM agent_runs WHERE run_id = ?1",
                    [run_id],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read input_prompt_json", e))
            })
            .unwrap()
    };

    assert_eq!(
        serde_json::from_str::<Value>(&read_prompt("run_modern").unwrap()).unwrap(),
        kept
    );
    assert_eq!(
        serde_json::from_str::<Value>(&read_prompt("run_legacy").unwrap()).unwrap(),
        json!({ "chatCompletionPayload": { "model": "m" } })
    );
    assert_eq!(read_prompt("run_damaged").as_deref(), Some("{"));
    assert_eq!(read_prompt("run_null"), None);
    assert_eq!(
        library
            .get_meta(META_AGENT_PROMPT_SNAPSHOTS_STRIPPED_V1)
            .unwrap()
            .as_deref(),
        Some("1")
    );

    // One-shot gate: writing a new row with messages is skipped on subsequent calls.
    insert_run("run_after", Some(&stored.to_string()));
    strip_sqlite_agent_run_prompt_snapshots(&library).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&read_prompt("run_after").unwrap()).unwrap(),
        stored
    );
}

#[tokio::test]
async fn session_fork_copies_only_the_results_its_messages_name() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let repository = SqliteAgentRepository::new(lib, temp.path().join("agent-workspaces"));
    repository
        .create_session(&sample_session("session_a"), None)
        .await
        .unwrap();
    let (_, files) = create_session_run(&repository, "session_a", "run_a").await;
    let image = "tool-results/run_a/inv/capture-1.png";
    let long = "long-results/run_a/inv/report.txt";
    let unnamed = "tool-results/run_a/inv/write.json";
    for result in [image, long, unnamed] {
        files
            .write_text(&path(result), result, WorkspaceWriteGuard::Unchecked)
            .await
            .unwrap();
    }
    files
        .write_text(
            &path("work/note.md"),
            "shared",
            WorkspaceWriteGuard::Unchecked,
        )
        .await
        .unwrap();

    let mut result = AgentToolResult::new(
        "call".into(),
        ToolId::builtin("workspace.list_files").unwrap(),
        "Listed.".into(),
        json!({}),
    );
    result.images = vec![AgentToolImage {
        path: image.into(),
        mime_type: "image/png".into(),
    }];
    result.resource_refs = [long, "long-results/run_a", "long-results/run_a/gone.txt"]
        .map(String::from)
        .into();
    let message = AgentModelMessage {
        role: AgentModelRole::Tool,
        parts: vec![AgentModelContentPart::ToolResult { result }],
        provider_metadata: json!({}),
    };
    repository
        .append_session_message("session_a", None, new_message("run_a", message.clone()))
        .await
        .unwrap();

    let source = AgentSessionForkSource {
        session_id: "session_a".into(),
        before_seq: None,
    };
    repository
        .create_session(&sample_session("session_b"), Some(&source))
        .await
        .unwrap();
    let forked_messages = repository
        .read_session_messages(
            "session_b",
            AgentSessionMessageReadQuery {
                before_seq: None,
                limit: 10,
            },
        )
        .await
        .unwrap();
    assert_eq!(forked_messages.len(), 1);
    assert!(forked_messages[0].forked);

    repository.delete_session("session_a").await.unwrap();
    let fork = repository
        .open_session_filesystem("session_b")
        .await
        .unwrap();
    assert_eq!(
        fork.read_text(&path("work/note.md")).await.unwrap().text,
        "shared"
    );
    for result in [image, long] {
        assert_eq!(fork.read_text(&path(result)).await.unwrap().text, result);
    }
    assert!(matches!(
        fork.read_text(&path(unnamed)).await,
        Err(DomainError::NotFound(_))
    ));

    create_session_run(&repository, "session_b", "run_b").await;
    repository
        .append_session_message("session_b", Some(1), new_message("run_b", message))
        .await
        .unwrap();
    for result in [image, long] {
        assert!(matches!(
            fork.read_text(&path(result)).await,
            Err(DomainError::NotFound(_))
        ));
    }
}

#[tokio::test]
async fn session_edit_keeps_runs_referenced_before_cut_and_deletes_unreferenced_local_runs() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let ws_root = temp.path().join("agent-workspaces");
    let repository = SqliteAgentRepository::new(lib, ws_root.clone());

    repository
        .create_session(&sample_session("sess_src"), None)
        .await
        .unwrap();
    let (_, src_files) = create_session_run(&repository, "sess_src", "run_1").await;
    repository
        .append_event("run_1", AgentRunEventLevel::Info, "started", json!({}))
        .await
        .unwrap();
    src_files
        .write_text(
            &path("tool-results/run_1/inv/r1.txt"),
            "r1",
            WorkspaceWriteGuard::Unchecked,
        )
        .await
        .unwrap();
    // run_1 owns seq 1 and seq 2.
    repository
        .append_session_message(
            "sess_src",
            None,
            new_message("run_1", text_message(AgentModelRole::User, "q1")),
        )
        .await
        .unwrap();
    repository
        .append_session_message(
            "sess_src",
            None,
            new_message("run_1", text_message(AgentModelRole::Assistant, "a1")),
        )
        .await
        .unwrap();

    // run_2 owns seq 3.
    let (_, run2_files) = create_session_run(&repository, "sess_src", "run_2").await;
    repository
        .append_event("run_2", AgentRunEventLevel::Info, "started", json!({}))
        .await
        .unwrap();
    run2_files
        .write_text(
            &path("tool-results/run_2/inv/r2.txt"),
            "r2",
            WorkspaceWriteGuard::Unchecked,
        )
        .await
        .unwrap();
    repository
        .append_session_message(
            "sess_src",
            None,
            new_message("run_2", text_message(AgentModelRole::User, "q2")),
        )
        .await
        .unwrap();

    // Cut at seq 2: run_1 is STILL referenced by seq 1, so run_1 and its files/events stay;
    // run_2 has no remaining messages, so run_2, its events, its run dir, and its results are deleted.
    create_session_run(&repository, "sess_src", "run_3").await;
    let appended = repository
        .append_session_message(
            "sess_src",
            Some(2),
            new_message("run_3", text_message(AgentModelRole::User, "edited")),
        )
        .await
        .unwrap();
    assert_eq!(appended.seq, 2);
    assert!(!appended.forked);

    assert!(repository.load_run("run_1").await.is_ok());
    assert_eq!(
        repository
            .read_events(
                "run_1",
                AgentRunEventReadQuery {
                    after_seq: None,
                    before_seq: None,
                    limit: 100,
                    invocation_id: None,
                },
            )
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        src_files
            .read_text(&path("tool-results/run_1/inv/r1.txt"))
            .await
            .unwrap()
            .text,
        "r1"
    );

    assert!(matches!(
        repository.load_run("run_2").await,
        Err(DomainError::NotFound(_))
    ));
    assert!(!Path::new(&ws_root.join("sessions/sess_src/runs/run_2")).exists());
    assert!(matches!(
        src_files
            .read_text(&path("tool-results/run_2/inv/r2.txt"))
            .await,
        Err(DomainError::NotFound(_))
    ));
}
