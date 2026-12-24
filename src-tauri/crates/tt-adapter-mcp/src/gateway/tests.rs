use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use rmcp::{
    model::{JsonObject, ServerResult, Tool},
    service::ServiceError,
};
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::timeout,
};

use tokio_util::sync::CancellationToken;
use tt_adapter_http::HttpClientPool;
use tt_domain::models::endpoint_url::http_origin;
use tt_domain::models::mcp::{McpEndpoint, McpProtocolVersionPreference, McpRequestHeaders};
use tt_ports::mcp::{
    McpCallDiagnostic, McpCallOutcome, McpGateway, McpKnownResponse, McpRejection, McpTextContent,
    McpUnsupportedResponse,
};
use tt_ports::settings::HttpClientPoolRuntime;

use super::{
    DISCOVERY_TIMEOUT, RmcpMcpGateway,
    discovery::{MAX_TOOL_BYTES, validate_tools},
    tool_call::await_call_response,
};

fn gateway(endpoint: &str) -> RmcpMcpGateway {
    let pool = HttpClientPool::new("TauriTavern MCP test");
    pool.allow_user_endpoints(&[http_origin(&endpoint.parse().unwrap()).unwrap()]);
    RmcpMcpGateway::new(Arc::new(pool))
}

fn tool(name: &'static str, schema: Value) -> Tool {
    let schema = schema.as_object().cloned().unwrap_or_default();
    Tool::new_with_raw(
        name,
        Some(Cow::Borrowed("test")),
        Arc::<JsonObject>::new(schema),
    )
}

#[test]
fn invalid_and_duplicate_tools_are_isolated_without_hiding_healthy_tools() {
    let mut oversized = tool("oversized", json!({ "type": "object" }));
    oversized.description = Some(Cow::Owned("x".repeat(MAX_TOOL_BYTES)));
    let mut invalid_output = tool("invalid-output", json!({ "type": "object" }));
    invalid_output.output_schema = Some(Arc::new(Map::from_iter([(
        "type".to_string(),
        json!("not-a-json-schema-type"),
    )])));
    let tools = vec![
        tool("healthy", json!({ "type": "object" })),
        tool("broken", json!({ "type": "not-a-json-schema-type" })),
        tool(
            "remote",
            json!({ "$ref": "https://example.com/schema.json" }),
        ),
        tool("duplicate", json!({ "type": "object" })),
        tool("duplicate", json!({ "type": "object" })),
        invalid_output,
        oversized,
    ];

    let (tools, diagnostics) = validate_tools(tools);

    assert_eq!(tools.len(), 2);
    assert!(
        tools
            .iter()
            .any(|tool| tool.native_name == "invalid-output" && tool.output_schema.is_none())
    );
    assert_eq!(diagnostics.len(), 5);
    assert!(
        diagnostics
            .iter()
            .any(|item| item.code == "mcp.tool_input_schema_invalid"
                && item.native_name.as_deref() == Some("remote"))
    );
    assert!(
        diagnostics
            .iter()
            .any(|item| item.code == "mcp.tool_duplicate_name")
    );
    assert!(
        diagnostics
            .iter()
            .any(|item| item.code == "mcp.tool_size_limit")
    );
    assert!(
        diagnostics
            .iter()
            .any(|item| item.code == "mcp.tool_output_schema_invalid")
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FixtureMode {
    Modern,
    ModernNoToolsCapability,
    ModernListToolsError,
    ModernListToolsHang,
    ModernServerError,
    ModernRateLimited,
    ModernUnauthorized,
    ModernInsufficientScope,
    ModernInputRequired,
    ModernCreateTask,
    ModernOtherResult,
    ModernRichDiagnostics,
    ModernUnavailable,
    ModernHang,
    ModernDisconnect,
    ModernMalformed,
    ModernInvalidHeader,
    LegacySse,
    LegacyTypescript,
    LegacyPython,
    LegacyPlainText,
}

impl FixtureMode {
    fn is_modern(self) -> bool {
        matches!(
            self,
            Self::Modern
                | Self::ModernNoToolsCapability
                | Self::ModernListToolsError
                | Self::ModernListToolsHang
                | Self::ModernServerError
                | Self::ModernRateLimited
                | Self::ModernUnauthorized
                | Self::ModernInsufficientScope
                | Self::ModernInputRequired
                | Self::ModernCreateTask
                | Self::ModernOtherResult
                | Self::ModernRichDiagnostics
                | Self::ModernUnavailable
                | Self::ModernHang
                | Self::ModernDisconnect
                | Self::ModernMalformed
                | Self::ModernInvalidHeader
        )
    }

    fn is_legacy(self) -> bool {
        matches!(
            self,
            Self::LegacySse | Self::LegacyTypescript | Self::LegacyPython | Self::LegacyPlainText
        )
    }
}

#[derive(Debug)]
struct FixtureRequest {
    headers: HashMap<String, String>,
    body: Value,
}

#[tokio::test]
async fn unapproved_endpoints_are_refused_before_connecting() {
    let gateway = RmcpMcpGateway::new(Arc::new(HttpClientPool::new("TauriTavern MCP test")));
    let endpoint = McpEndpoint::parse("http://127.0.0.1:9/mcp").unwrap();

    let error = gateway
        .discover_tools(
            &endpoint,
            &McpRequestHeaders::default(),
            McpProtocolVersionPreference::Auto,
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("requires approval"), "{error}");

    let outcome = gateway
        .call_tool(
            &endpoint,
            &McpRequestHeaders::default(),
            McpProtocolVersionPreference::Auto,
            "first",
            Map::new(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(
        matches!(outcome, McpCallOutcome::NotSent(ref issue) if issue.message.contains("requires approval"))
    );
}

#[tokio::test]
async fn streamable_http_fixture_covers_modern_lifecycle_and_full_pagination() {
    let (endpoint, _, server) = spawn_fixture(FixtureMode::Modern).await;

    let result = gateway(&endpoint)
        .discover_tools(
            &McpEndpoint::parse(endpoint).unwrap(),
            &McpRequestHeaders::default(),
            McpProtocolVersionPreference::Auto,
        )
        .await
        .unwrap();
    server.abort();

    assert_eq!(result.protocol_version, "2026-07-28");
    assert_eq!(result.server_name.as_deref(), Some("fixture-modern"));
    assert_eq!(
        result
            .tools
            .iter()
            .map(|tool| tool.native_name.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
}

#[tokio::test]
async fn discovery_retries_legacy_after_finite_sse_method_not_found() {
    let (endpoint, _, server) = spawn_fixture(FixtureMode::LegacySse).await;

    let result = gateway(&endpoint)
        .discover_tools(
            &McpEndpoint::parse(endpoint).unwrap(),
            &McpRequestHeaders::default(),
            McpProtocolVersionPreference::Auto,
        )
        .await
        .unwrap();
    server.abort();

    assert_eq!(result.protocol_version, "2025-11-25");
    assert_eq!(result.server_name.as_deref(), Some("fixture-legacy"));
    assert_eq!(result.tools[0].native_name, "legacy_tool");
}

#[tokio::test]
async fn auto_discovery_accepts_sessionless_http_rejections_from_legacy_servers() {
    for mode in [
        FixtureMode::LegacyTypescript,
        FixtureMode::LegacyPython,
        FixtureMode::LegacyPlainText,
    ] {
        let (endpoint, _, server) = spawn_fixture(mode).await;

        let result = gateway(&endpoint)
            .discover_tools(
                &McpEndpoint::parse(endpoint).unwrap(),
                &McpRequestHeaders::default(),
                McpProtocolVersionPreference::Auto,
            )
            .await
            .unwrap();
        server.abort();

        assert_eq!(result.protocol_version, "2025-11-25");
        assert_eq!(result.server_name.as_deref(), Some("fixture-legacy"));
        assert_eq!(result.tools[0].native_name, "legacy_tool");
    }
}

#[tokio::test]
async fn fixed_legacy_version_initializes_without_discovering() {
    let (endpoint, captured, server) = spawn_fixture(FixtureMode::LegacyPython).await;

    let result = gateway(&endpoint)
        .discover_tools(
            &McpEndpoint::parse(endpoint).unwrap(),
            &McpRequestHeaders::default(),
            McpProtocolVersionPreference::V2025_11_25,
        )
        .await
        .unwrap();
    server.abort();

    assert_eq!(result.protocol_version, "2025-11-25");
    assert_eq!(result.tools[0].native_name, "legacy_tool");
    let requests = captured.lock().unwrap();
    assert_eq!(requests[0].body["method"], "initialize");
    assert!(
        requests
            .iter()
            .all(|request| request.body["method"] != "server/discover")
    );
}

#[tokio::test]
async fn fixed_modern_version_never_falls_back_to_legacy_initialization() {
    for mode in [FixtureMode::LegacyPython, FixtureMode::LegacySse] {
        let (endpoint, captured, server) = spawn_fixture(mode).await;
        let result = gateway(&endpoint)
            .discover_tools(
                &McpEndpoint::parse(endpoint).unwrap(),
                &McpRequestHeaders::default(),
                McpProtocolVersionPreference::V2026_07_28,
            )
            .await;
        server.abort();

        assert!(result.is_err());
        let requests = captured.lock().unwrap();
        assert_eq!(requests[0].body["method"], "server/discover");
        assert!(
            requests
                .iter()
                .all(|request| request.body["method"] != "initialize")
        );
    }
}

#[tokio::test]
async fn fixed_version_rejects_a_different_negotiated_version_before_listing_tools() {
    let (endpoint, captured, server) = spawn_fixture(FixtureMode::LegacyPython).await;
    let error = gateway(&endpoint)
        .discover_tools(
            &McpEndpoint::parse(endpoint).unwrap(),
            &McpRequestHeaders::default(),
            McpProtocolVersionPreference::V2025_06_18,
        )
        .await
        .unwrap_err();
    server.abort();

    let message = error.to_string();
    assert!(message.contains("2025-11-25"), "{message}");
    assert!(message.contains("2025-06-18"), "{message}");
    assert!(
        captured
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.body["method"] != "tools/list")
    );
}

#[tokio::test]
async fn modern_call_sends_custom_and_standard_headers_and_preserves_arguments() {
    let (endpoint, captured, server) = spawn_fixture(FixtureMode::Modern).await;
    let request_headers = McpRequestHeaders::from(BTreeMap::from([(
        "x-api-key".to_string(),
        "fixture-secret".to_string(),
    )]));
    let arguments =
        serde_json::from_str(r#"{"region":"us-east-1","exact":9007199254740993}"#).unwrap();

    let outcome = gateway(&endpoint)
        .call_tool(
            &McpEndpoint::parse(endpoint).unwrap(),
            &request_headers,
            McpProtocolVersionPreference::Auto,
            "first",
            arguments,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    server.abort();

    let McpCallOutcome::KnownResponse(McpKnownResponse::ToolResult(result)) = outcome else {
        panic!("expected a known tool result");
    };
    assert!(result.is_error);
    assert_eq!(result.text[0].text, "fixture tool error");
    assert_eq!(result.text[0].index, 0);
    assert_eq!(result.images.len(), 1);
    assert_eq!(result.images[0].index, 1);
    assert_eq!(result.images[0].mime_type, "image/png");
    assert_eq!(result.images[0].data, "encoded");

    let requests = captured.lock().unwrap();
    assert!(requests.iter().all(|request| {
        request.headers.get("x-api-key").map(String::as_str) == Some("fixture-secret")
    }));
    let call = requests
        .iter()
        .find(|request| request.body["method"] == "tools/call")
        .expect("tools/call request");
    assert_eq!(call.body["params"]["arguments"]["region"], "us-east-1");
    assert_eq!(
        call.body["params"]["arguments"]["exact"].to_string(),
        "9007199254740993"
    );
    assert_eq!(
        call.headers.get("mcp-method").map(String::as_str),
        Some("tools/call")
    );
    assert_eq!(
        call.headers.get("mcp-name").map(String::as_str),
        Some("first")
    );
    assert_eq!(
        call.headers.get("mcp-param-region").map(String::as_str),
        Some("us-east-1")
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.body["method"] == "tools/list")
            .count(),
        1
    );
}

#[tokio::test]
async fn json_rpc_tool_error_is_a_known_response() {
    let (endpoint, _, server) = spawn_fixture(FixtureMode::ModernServerError).await;

    let outcome = gateway(&endpoint)
        .call_tool(
            &McpEndpoint::parse(endpoint).unwrap(),
            &McpRequestHeaders::default(),
            McpProtocolVersionPreference::Auto,
            "first",
            Map::from_iter([("region".to_string(), json!("us-east-1"))]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    server.abort();

    let McpCallOutcome::KnownResponse(McpKnownResponse::ServerError(error)) = outcome else {
        panic!("expected a known JSON-RPC error");
    };
    assert_eq!(error.code, -32602);
    assert_eq!(error.message, "fixture invalid params");
    assert_eq!(error.data, Some(json!({ "field": "region" })));
}

#[tokio::test]
async fn rate_limit_and_authorization_refusals_are_known_rejections() {
    for (mode, http_status, retry_after) in [
        (FixtureMode::ModernRateLimited, 429, Some("30")),
        (FixtureMode::ModernUnauthorized, 401, None),
    ] {
        let (endpoint, _, server) = spawn_fixture(mode).await;
        let outcome = gateway(&endpoint)
            .call_tool(
                &McpEndpoint::parse(endpoint).unwrap(),
                &McpRequestHeaders::default(),
                McpProtocolVersionPreference::Auto,
                "first",
                Map::from_iter([("region".to_string(), json!("us-east-1"))]),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        server.abort();

        assert_eq!(
            outcome,
            McpCallOutcome::KnownResponse(McpKnownResponse::Rejected(McpRejection {
                http_status,
                retry_after: retry_after.map(str::to_owned),
            }))
        );
    }
}

#[tokio::test]
async fn invalid_http_headers_make_the_call_not_sent() {
    for (name, code) in [
        ("invalid name", "mcp.call_headers_invalid"),
        ("Accept", "mcp.call_initialize_failed"),
    ] {
        let (endpoint, captured, server) = spawn_fixture(FixtureMode::Modern).await;
        let headers = McpRequestHeaders::from(BTreeMap::from([(
            name.to_string(),
            "application/json".to_string(),
        )]));
        let outcome = gateway(&endpoint)
            .call_tool(
                &McpEndpoint::parse(endpoint).unwrap(),
                &headers,
                McpProtocolVersionPreference::Auto,
                "first",
                Map::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        server.abort();

        assert!(matches!(outcome, McpCallOutcome::NotSent(ref issue) if issue.code == code));
        assert!(
            captured
                .lock()
                .unwrap()
                .iter()
                .all(|request| request.body["method"] != "tools/call")
        );
    }
}

#[tokio::test]
async fn invalid_standard_header_annotation_makes_the_target_not_sent() {
    let (endpoint, captured, server) = spawn_fixture(FixtureMode::ModernInvalidHeader).await;

    let outcome = gateway(&endpoint)
        .call_tool(
            &McpEndpoint::parse(endpoint).unwrap(),
            &McpRequestHeaders::default(),
            McpProtocolVersionPreference::Auto,
            "first",
            Map::from_iter([("region".to_string(), json!("us-east-1"))]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    server.abort();

    assert!(matches!(outcome, McpCallOutcome::NotSent(_)));
    assert!(
        captured
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.body["method"] != "tools/call")
    );
}

#[tokio::test]
async fn cancelling_after_tools_call_returns_unknown() {
    let (endpoint, captured, server) = spawn_fixture(FixtureMode::ModernHang).await;
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let call = tokio::spawn(async move {
        gateway(&endpoint)
            .call_tool(
                &McpEndpoint::parse(endpoint).unwrap(),
                &McpRequestHeaders::default(),
                McpProtocolVersionPreference::Auto,
                "first",
                Map::from_iter([("region".to_string(), json!("us-east-1"))]),
                task_cancel,
            )
            .await
    });
    timeout(Duration::from_secs(2), async {
        loop {
            if captured
                .lock()
                .unwrap()
                .iter()
                .any(|request| request.body["method"] == "tools/call")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    cancel.cancel();
    let outcome = timeout(Duration::from_secs(3), call)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    server.abort();

    let McpCallOutcome::OutcomeUnknown(issue) = outcome else {
        panic!("expected unknown outcome after commit");
    };
    assert_eq!(issue.code, "mcp.call_cancelled");
}

#[tokio::test]
async fn disconnect_malformed_and_unavailable_responses_after_commit_are_unknown() {
    for mode in [
        FixtureMode::ModernDisconnect,
        FixtureMode::ModernMalformed,
        FixtureMode::ModernUnavailable,
    ] {
        let (endpoint, _, server) = spawn_fixture(mode).await;
        let outcome = gateway(&endpoint)
            .call_tool(
                &McpEndpoint::parse(endpoint).unwrap(),
                &McpRequestHeaders::default(),
                McpProtocolVersionPreference::Auto,
                "first",
                Map::from_iter([("region".to_string(), json!("us-east-1"))]),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        server.abort();

        assert!(matches!(outcome, McpCallOutcome::OutcomeUnknown(_)));
    }
}

#[tokio::test(start_paused = true)]
async fn committed_call_timeout_is_unknown_and_stops_local_io() {
    let cancel = CancellationToken::new();
    let outcome = await_call_response(
        std::future::pending::<Result<ServerResult, ServiceError>>(),
        &cancel,
    )
    .await;

    let McpCallOutcome::OutcomeUnknown(issue) = outcome else {
        panic!("expected unknown outcome after timeout");
    };
    assert_eq!(issue.code, "mcp.call_timeout");
    assert!(cancel.is_cancelled());
}

#[tokio::test]
async fn preflight_missing_tools_capability_fails_before_listing_or_calling() {
    let (endpoint, captured, server) = spawn_fixture(FixtureMode::ModernNoToolsCapability).await;

    let outcome = gateway(&endpoint)
        .call_tool(
            &McpEndpoint::parse(endpoint).unwrap(),
            &McpRequestHeaders::default(),
            McpProtocolVersionPreference::Auto,
            "first",
            Map::new(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    server.abort();

    let McpCallOutcome::NotSent(issue) = outcome else {
        panic!("expected NotSent when tools capability is missing, got {outcome:?}");
    };
    assert_eq!(issue.code, "mcp.call_tools_capability_missing");
    let requests = captured.lock().unwrap();
    assert!(requests.iter().all(|request| !matches!(
        request.body["method"].as_str(),
        Some("tools/list" | "tools/call")
    )));
}

#[tokio::test]
async fn preflight_absent_tool_and_metadata_error_fail_before_sending_tools_call() {
    let (endpoint, captured, server) = spawn_fixture(FixtureMode::Modern).await;
    let outcome = gateway(&endpoint)
        .call_tool(
            &McpEndpoint::parse(endpoint).unwrap(),
            &McpRequestHeaders::default(),
            McpProtocolVersionPreference::Auto,
            "not_advertised",
            Map::new(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    server.abort();

    let McpCallOutcome::NotSent(issue) = outcome else {
        panic!("expected NotSent for absent tool, got {outcome:?}");
    };
    assert_eq!(issue.code, "mcp.call_tool_unavailable");
    assert!(
        captured
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.body["method"] != "tools/call")
    );

    let (endpoint, captured, server) = spawn_fixture(FixtureMode::ModernListToolsError).await;
    let outcome = gateway(&endpoint)
        .call_tool(
            &McpEndpoint::parse(endpoint).unwrap(),
            &McpRequestHeaders::default(),
            McpProtocolVersionPreference::Auto,
            "first",
            Map::new(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    server.abort();

    let McpCallOutcome::NotSent(issue) = outcome else {
        panic!("expected NotSent when preflight tools/list fails, got {outcome:?}");
    };
    assert_eq!(issue.code, "mcp.call_metadata_failed");
    assert!(
        captured
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.body["method"] != "tools/call")
    );
}

#[tokio::test]
async fn preflight_cancellation_during_tools_list_fails_not_sent_without_calling_tool() {
    let (endpoint, captured, list_arrived, server) =
        spawn_fixture_with_list_signal(FixtureMode::ModernListToolsHang).await;
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let call = tokio::spawn(async move {
        gateway(&endpoint)
            .call_tool(
                &McpEndpoint::parse(endpoint).unwrap(),
                &McpRequestHeaders::default(),
                McpProtocolVersionPreference::Auto,
                "first",
                Map::new(),
                task_cancel,
            )
            .await
    });

    timeout(Duration::from_secs(2), list_arrived)
        .await
        .expect("preflight tools/list should reach fixture")
        .expect("fixture should signal tools/list arrival");
    cancel.cancel();

    let outcome = timeout(Duration::from_secs(3), call)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    server.abort();

    let McpCallOutcome::NotSent(issue) = outcome else {
        panic!("expected NotSent on preflight cancellation, got {outcome:?}");
    };
    assert_eq!(issue.code, "mcp.call_cancelled_before_send");
    assert!(
        captured
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.body["method"] != "tools/call")
    );
}

#[tokio::test]
async fn preflight_timeout_during_tools_list_fails_not_sent_and_cancels_token() {
    let (endpoint, captured, list_arrived, server) =
        spawn_fixture_with_list_signal(FixtureMode::ModernListToolsHang).await;
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let call = tokio::spawn(async move {
        gateway(&endpoint)
            .call_tool(
                &McpEndpoint::parse(endpoint).unwrap(),
                &McpRequestHeaders::default(),
                McpProtocolVersionPreference::Auto,
                "first",
                Map::new(),
                task_cancel,
            )
            .await
    });

    timeout(Duration::from_secs(2), list_arrived)
        .await
        .expect("preflight tools/list should reach fixture")
        .expect("fixture should signal tools/list arrival");
    tokio::time::pause();
    tokio::time::advance(DISCOVERY_TIMEOUT + Duration::from_secs(1)).await;

    let outcome = call.await.unwrap().unwrap();
    server.abort();

    let McpCallOutcome::NotSent(issue) = outcome else {
        panic!("expected NotSent on preflight metadata timeout, got {outcome:?}");
    };
    assert_eq!(issue.code, "mcp.call_metadata_timeout");
    assert!(cancel.is_cancelled());
    assert!(
        captured
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.body["method"] != "tools/call")
    );
}

#[tokio::test]
async fn input_required_create_task_and_403_insufficient_scope_map_to_known_responses() {
    let (endpoint, _, server) = spawn_fixture(FixtureMode::ModernInputRequired).await;
    let outcome = gateway(&endpoint)
        .call_tool(
            &McpEndpoint::parse(endpoint).unwrap(),
            &McpRequestHeaders::default(),
            McpProtocolVersionPreference::Auto,
            "first",
            Map::from_iter([("region".to_string(), json!("us-east-1"))]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    server.abort();
    assert_eq!(
        outcome,
        McpCallOutcome::KnownResponse(McpKnownResponse::Unsupported(McpUnsupportedResponse {
            response_type: "input_required".to_string(),
            message: "The server requested additional input; TauriTavern did not continue the call"
                .to_string(),
        }))
    );

    let (endpoint, _, server) = spawn_fixture(FixtureMode::ModernCreateTask).await;
    let outcome = gateway(&endpoint)
        .call_tool(
            &McpEndpoint::parse(endpoint).unwrap(),
            &McpRequestHeaders::default(),
            McpProtocolVersionPreference::Auto,
            "first",
            Map::from_iter([("region".to_string(), json!("us-east-1"))]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    server.abort();
    assert_eq!(
        outcome,
        McpCallOutcome::KnownResponse(McpKnownResponse::Unsupported(McpUnsupportedResponse {
            response_type: "task".to_string(),
            message: "The server created a task; TauriTavern did not poll or continue it"
                .to_string(),
        }))
    );

    let (endpoint, _, server) = spawn_fixture(FixtureMode::ModernOtherResult).await;
    let outcome = gateway(&endpoint)
        .call_tool(
            &McpEndpoint::parse(endpoint).unwrap(),
            &McpRequestHeaders::default(),
            McpProtocolVersionPreference::Auto,
            "first",
            Map::from_iter([("region".to_string(), json!("us-east-1"))]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    server.abort();
    assert_eq!(
        outcome,
        McpCallOutcome::KnownResponse(McpKnownResponse::Unsupported(McpUnsupportedResponse {
            response_type: "other".to_string(),
            message: "The server returned a response type that TauriTavern does not support"
                .to_string(),
        }))
    );

    let (endpoint, _, server) = spawn_fixture(FixtureMode::ModernInsufficientScope).await;
    let outcome = gateway(&endpoint)
        .call_tool(
            &McpEndpoint::parse(endpoint).unwrap(),
            &McpRequestHeaders::default(),
            McpProtocolVersionPreference::Auto,
            "first",
            Map::from_iter([("region".to_string(), json!("us-east-1"))]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    server.abort();
    assert_eq!(
        outcome,
        McpCallOutcome::KnownResponse(McpKnownResponse::Rejected(McpRejection {
            http_status: 403,
            retry_after: None,
        }))
    );
}

#[tokio::test]
async fn unsupported_content_blocks_and_result_meta_produce_exact_diagnostics() {
    let (endpoint, _, server) = spawn_fixture(FixtureMode::ModernRichDiagnostics).await;

    let outcome = gateway(&endpoint)
        .call_tool(
            &McpEndpoint::parse(endpoint).unwrap(),
            &McpRequestHeaders::default(),
            McpProtocolVersionPreference::Auto,
            "first",
            Map::from_iter([("region".to_string(), json!("us-east-1"))]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    server.abort();

    let McpCallOutcome::KnownResponse(McpKnownResponse::ToolResult(result)) = outcome else {
        panic!("expected ToolResult, got {outcome:?}");
    };
    assert!(!result.is_error);
    assert_eq!(
        result.text,
        vec![McpTextContent {
            index: 0,
            text: "supported text".to_string(),
        }]
    );
    assert_eq!(
        result.diagnostics,
        vec![
            McpCallDiagnostic {
                code: "mcp.call_content_unsupported".to_string(),
                message: "Audio content (audio/wav, 8 encoded bytes) is not supported".to_string(),
                content_index: Some(1),
            },
            McpCallDiagnostic {
                code: "mcp.call_content_unsupported".to_string(),
                message: "Embedded resource content (11 encoded bytes) is not supported"
                    .to_string(),
                content_index: Some(2),
            },
            McpCallDiagnostic {
                code: "mcp.call_content_unsupported".to_string(),
                message: "Embedded resource content (8 encoded bytes) is not supported".to_string(),
                content_index: Some(3),
            },
            McpCallDiagnostic {
                code: "mcp.call_content_unsupported".to_string(),
                message: "Resource link (2048 bytes) is not supported".to_string(),
                content_index: Some(4),
            },
            McpCallDiagnostic {
                code: "mcp.call_content_unsupported".to_string(),
                message: "Resource link content is not supported".to_string(),
                content_index: Some(5),
            },
            McpCallDiagnostic {
                code: "mcp.call_metadata_unsupported".to_string(),
                message: "Result metadata is not supported".to_string(),
                content_index: None,
            },
        ]
    );
}

async fn spawn_fixture(
    mode: FixtureMode,
) -> (
    String,
    Arc<StdMutex<Vec<FixtureRequest>>>,
    tokio::task::JoinHandle<()>,
) {
    let (endpoint, captured, _, server) = spawn_fixture_with_list_signal(mode).await;
    (endpoint, captured, server)
}

async fn spawn_fixture_with_list_signal(
    mode: FixtureMode,
) -> (
    String,
    Arc<StdMutex<Vec<FixtureRequest>>>,
    oneshot::Receiver<()>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
    let captured = Arc::new(StdMutex::new(Vec::new()));
    let captured_requests = captured.clone();
    let (list_arrived_tx, list_arrived_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut list_arrived_tx = Some(list_arrived_tx);
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let Ok((http_method, headers, request)) = read_http_request(&mut stream).await else {
                return;
            };
            captured_requests.lock().unwrap().push(FixtureRequest {
                headers,
                body: request.clone(),
            });
            let method = request.get("method").and_then(Value::as_str);
            if mode == FixtureMode::ModernListToolsHang && method == Some("tools/list") {
                if let Some(tx) = list_arrived_tx.take() {
                    let _ = tx.send(());
                }
                std::future::pending::<()>().await;
            }
            if mode == FixtureMode::ModernHang && method == Some("tools/call") {
                std::future::pending::<()>().await;
            }
            if mode == FixtureMode::ModernDisconnect && method == Some("tools/call") {
                continue;
            }
            let (status, content_type, headers, body) =
                fixture_response(mode, &http_method, &request);
            write_http_response(&mut stream, status, content_type, headers, body)
                .await
                .unwrap();
        }
    });
    (endpoint, captured, list_arrived_rx, server)
}

fn fixture_response(
    mode: FixtureMode,
    http_method: &str,
    request: &Value,
) -> (
    u16,
    &'static str,
    Vec<(&'static str, &'static str)>,
    Vec<u8>,
) {
    if http_method == "DELETE" {
        return (204, "application/json", Vec::new(), Vec::new());
    }
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    if mode == FixtureMode::ModernMalformed && method == "tools/call" {
        return (200, "application/json", Vec::new(), b"not-json".to_vec());
    }
    let (status, content_type, headers, body) = match (mode, method) {
        (FixtureMode::ModernNoToolsCapability, "server/discover") => (
            200,
            "application/json",
            Vec::new(),
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "resultType": "complete",
                    "supportedVersions": ["2026-07-28"],
                    "capabilities": {},
                    "ttlMs": 0,
                    "cacheScope": "private"
                }
            })),
        ),
        (mode, "server/discover") if mode.is_modern() => (
            200,
            "application/json",
            Vec::new(),
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "resultType": "complete",
                    "supportedVersions": ["2026-07-28", "2025-11-25"],
                    "capabilities": { "tools": {} },
                "_meta": {
                    "io.modelcontextprotocol/serverInfo": {
                        "name": "fixture-modern",
                        "version": "1.0"
                    }
                },
                    "ttlMs": 0,
                    "cacheScope": "private"
                }
            })),
        ),
        (FixtureMode::ModernListToolsError, "tools/list") => (
            400,
            "application/json",
            Vec::new(),
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32603,
                    "message": "metadata store unavailable"
                }
            })),
        ),
        (mode, "tools/list") if mode.is_modern() => {
            let cursor = request.pointer("/params/cursor").and_then(Value::as_str);
            let (name, next_cursor) = if cursor == Some("page-2") {
                ("second", None)
            } else {
                ("first", Some("page-2"))
            };
            let input_schema = if name == "first" {
                json!({
                    "type": "object",
                    "properties": {
                        "region": {
                            "type": "string",
                            "x-mcp-header": if mode == FixtureMode::ModernInvalidHeader { "" } else { "Region" }
                        }
                    }
                })
            } else {
                json!({ "type": "object" })
            };
            (
                200,
                "application/json",
                Vec::new(),
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "resultType": "complete",
                        "tools": [{
                            "name": name,
                            "description": "fixture tool",
                            "inputSchema": input_schema
                        }],
                        "nextCursor": next_cursor,
                        "ttlMs": 0,
                        "cacheScope": "private"
                    }
                })),
            )
        }
        (FixtureMode::ModernServerError, "tools/call") => (
            400,
            "application/json",
            Vec::new(),
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32602,
                    "message": "fixture invalid params",
                    "data": { "field": "region" }
                }
            })),
        ),
        (FixtureMode::ModernRateLimited, "tools/call") => (
            429,
            "application/json",
            vec![("Retry-After", "30")],
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32000, "message": "fixture rate limited" }
            })),
        ),
        (FixtureMode::ModernUnauthorized, "tools/call") => (
            401,
            "application/json",
            vec![("WWW-Authenticate", "Bearer error=\"invalid_token\"")],
            None,
        ),
        (FixtureMode::ModernInsufficientScope, "tools/call") => (
            403,
            "application/json",
            vec![(
                "WWW-Authenticate",
                "Bearer error=\"insufficient_scope\", scope=\"tools:write\"",
            )],
            None,
        ),
        (FixtureMode::ModernInputRequired, "tools/call") => (
            200,
            "application/json",
            Vec::new(),
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "resultType": "input_required",
                    "requestState": "opaque-server-state"
                }
            })),
        ),
        (FixtureMode::ModernCreateTask, "tools/call") => (
            200,
            "application/json",
            Vec::new(),
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "resultType": "task",
                    "taskId": "task-1",
                    "status": "working",
                    "createdAt": "2026-01-01T00:00:00Z",
                    "lastUpdatedAt": "2026-01-01T00:00:00Z",
                    "ttlMs": null
                }
            })),
        ),
        (FixtureMode::ModernOtherResult, "tools/call") => (
            200,
            "application/json",
            Vec::new(),
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {}
            })),
        ),
        (FixtureMode::ModernRichDiagnostics, "tools/call") => (
            200,
            "application/json",
            Vec::new(),
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "resultType": "complete",
                    "content": [
                        { "type": "text", "text": "supported text" },
                        { "type": "audio", "data": "UklGRg==", "mimeType": "audio/wav" },
                        {
                            "type": "resource",
                            "resource": {
                                "uri": "file:///note.txt",
                                "mimeType": "text/plain",
                                "text": "hello world"
                            }
                        },
                        {
                            "type": "resource",
                            "resource": {
                                "uri": "file:///blob.bin",
                                "mimeType": "application/octet-stream",
                                "blob": "AQIDBA=="
                            }
                        },
                        {
                            "type": "resource_link",
                            "uri": "file:///report.pdf",
                            "name": "report.pdf",
                            "size": 2048
                        },
                        {
                            "type": "resource_link",
                            "uri": "file:///unknown.bin",
                            "name": "unknown.bin"
                        }
                    ],
                    "_meta": { "traceId": "trace-1" },
                    "isError": false
                }
            })),
        ),
        (FixtureMode::ModernUnavailable, "tools/call") => (
            503,
            "text/plain",
            Vec::new(),
            Some(json!("Service Unavailable")),
        ),
        (mode, "tools/call") if mode.is_modern() => (
            200,
            "application/json",
            Vec::new(),
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "resultType": "complete",
                    "content": [
                        { "type": "text", "text": "fixture tool error" },
                        { "type": "image", "data": "encoded", "mimeType": "image/png" }
                    ],
                    "structuredContent": { "received": true },
                    "isError": true
                }
            })),
        ),
        (FixtureMode::LegacySse, "server/discover") => (
            200,
            "text/event-stream",
            Vec::new(),
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": "Method not found" }
            })),
        ),
        (FixtureMode::LegacyTypescript, "server/discover") => (
            400,
            "application/json",
            Vec::new(),
            Some(json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": {
                    "code": -32000,
                    "message": "Bad Request: Server not initialized"
                }
            })),
        ),
        (FixtureMode::LegacyPython, "server/discover") => (
            400,
            "application/json",
            Vec::new(),
            Some(json!({
                "jsonrpc": "2.0",
                "id": "server-error",
                "error": { "code": -32600, "message": "Bad Request: Missing session ID" }
            })),
        ),
        (FixtureMode::LegacyPlainText, "server/discover") => {
            (400, "text/plain", Vec::new(), Some(json!("Bad Request")))
        }
        (mode, "initialize") if mode.is_legacy() => (
            200,
            "application/json",
            vec![("Mcp-Session-Id", "fixture-session")],
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "fixture-legacy", "version": "1.0" }
                }
            })),
        ),
        (mode, "notifications/initialized") if mode.is_legacy() => {
            (202, "application/json", Vec::new(), None)
        }
        (mode, "tools/list") if mode.is_legacy() => (
            200,
            "application/json",
            Vec::new(),
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": [{
                        "name": "legacy_tool",
                        "inputSchema": { "type": "object" }
                    }]
                }
            })),
        ),
        _ => (
            404,
            "application/json",
            Vec::new(),
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": "Method not found" }
            })),
        ),
    };
    let body = body
        .map(|value| match content_type {
            "text/event-stream" => format!("event: message\ndata: {value}\n\n").into_bytes(),
            "text/plain" => value.as_str().unwrap().as_bytes().to_vec(),
            _ => serde_json::to_vec(&value).unwrap(),
        })
        .unwrap_or_default();
    (status, content_type, headers, body)
}

async fn read_http_request(
    stream: &mut TcpStream,
) -> std::io::Result<(String, HashMap<String, String>, Value)> {
    let mut bytes = Vec::new();
    let header_end = loop {
        let mut chunk = [0u8; 1024];
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
        }
        bytes.extend_from_slice(&chunk[..read]);
        if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let header = String::from_utf8_lossy(&bytes[..header_end]);
    let method = header.split_whitespace().next().unwrap_or("").to_string();
    let headers = header
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_string()))
        .collect::<HashMap<_, _>>();
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    while bytes.len() < header_end + content_length {
        let mut chunk = [0u8; 1024];
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    let body = if content_length == 0 {
        Value::Null
    } else {
        serde_json::from_slice(&bytes[header_end..header_end + content_length])
            .map_err(std::io::Error::other)?
    };
    Ok((method, headers, body))
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    headers: Vec<(&str, &str)>,
    body: Vec<u8>,
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        404 => "Not Found",
        _ => "Error",
    };
    let mut response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        response.push_str(&format!("{name}: {value}\r\n"));
    }
    response.push_str("\r\n");
    stream.write_all(response.as_bytes()).await?;
    stream.write_all(&body).await
}
