//! #337: dual-era MCP negotiation over the gateway's Streamable HTTP endpoint.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{to_bytes, Body};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use engram_mcp::backend::{BackendAdapter, BackendError};
use engram_mcp::server::tool_definition;
use engram_mcp::{router, Project, WorkspaceAuthError, WorkspaceAuthorizer};
use serde_json::{json, Value};
use tower::ServiceExt;

struct EchoAdapter;

#[async_trait]
impl BackendAdapter for EchoAdapter {
    async fn list_tools(&self) -> Result<Vec<Value>, BackendError> {
        Ok(vec![
            tool_definition("echo", "Echo"),
            tool_definition("retain", "Retain"),
            tool_definition("nullmeta", "Null meta"),
            tool_definition("nullresult", "Null result"),
            json!({
                "name": "annotated",
                "description": "Annotated",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "region": {"type": "string", "x-mcp-header": "Region"}
                    }
                }
            }),
        ])
    }

    async fn call_tool(&self, name: &str, _arguments: Value) -> Result<Value, BackendError> {
        match name {
            "retain" => Err(BackendError::transient("write outcome disappeared").uncertain()),
            "nullmeta" => Ok(json!({
                "content": [{"type": "text", "text": "echo"}],
                "isError": false,
                "_meta": null
            })),
            "nullresult" => Ok(Value::Null),
            _ => Ok(json!({
                "content": [{"type": "text", "text": "echo"}],
                "isError": false
            })),
        }
    }
}

async fn app() -> Router {
    let project = Project::with_backends("alpha", vec![("echo".into(), Arc::new(EchoAdapter))]);
    project.prewarm().await;
    router([project])
}

async fn post(
    app: &Router,
    body: Value,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, String) {
    post_raw(app, &body.to_string(), headers).await
}

async fn post_raw(
    app: &Router,
    body: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, String) {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/mcp/alpha")
        .header(header::CONTENT_TYPE, "application/json");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(body.to_string())).expect("request"))
        .await
        .expect("router responds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("body");
    (
        status,
        headers,
        String::from_utf8(bytes.to_vec()).expect("utf-8"),
    )
}

fn sse_data(body: &str) -> Value {
    for line in body.lines() {
        if let Some(payload) = line.strip_prefix("data: ") {
            return serde_json::from_str(payload).expect("SSE payload is JSON");
        }
    }
    panic!("no SSE data frame in {body:?}");
}

fn json_body(body: &str) -> Value {
    serde_json::from_str(body).unwrap_or_else(|error| panic!("not JSON: {error}: {body:?}"))
}

fn modern_params(mut params: Value) -> Value {
    params.as_object_mut().expect("params object").insert(
        "_meta".into(),
        json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {}
        }),
    );
    params
}

fn modern_request(method: &str, id: Value, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": modern_params(params)
    })
}

fn modern_headers(method: &'static str) -> Vec<(&'static str, &'static str)> {
    vec![
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", method),
    ]
}

#[tokio::test]
async fn legacy_client_with_a_version_header_keeps_working() {
    let app = app().await;
    // The installed legacy client offers 2025-11-25 and then sends
    // MCP-Protocol-Version on every later request with no body _meta.
    let (status, headers, body) = post(
        &app,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "legacy", "version": "1"}
            }
        }),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sse_data(&body)["result"]["protocolVersion"], "2024-11-05");
    let session = headers
        .get("mcp-session-id")
        .expect("session id")
        .to_str()
        .expect("ascii")
        .to_string();

    let (status, _, body) = post(
        &app,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        &[
            ("mcp-protocol-version", "2024-11-05"),
            ("mcp-session-id", &session),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(body.is_empty());

    let (status, _, body) = post(
        &app,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        &[
            ("mcp-protocol-version", "2024-11-05"),
            ("mcp-session-id", &session),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let tools = sse_data(&body)["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert!(tools.contains(&"echo".to_string()));
    assert!(sse_data(&body)["result"].get("resultType").is_none());
}

#[tokio::test]
async fn modern_discover_and_tools_list_match_the_pool_sequence() {
    let app = app().await;
    let (status, headers, body) = post(
        &app,
        modern_request(
            "server/discover",
            json!("server-discover-probe-1"),
            json!({}),
        ),
        &modern_headers("server/discover"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get("mcp-session-id").is_none());
    let payload = sse_data(&body);
    assert_eq!(payload["result"]["resultType"], "complete");
    assert_eq!(
        payload["result"]["supportedVersions"],
        json!(["2026-07-28"])
    );
    assert_eq!(payload["result"]["ttlMs"], 0);
    assert_eq!(payload["result"]["cacheScope"], "private");
    assert_eq!(
        payload["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "engram-gateway"
    );

    let (status, headers, body) = post(
        &app,
        modern_request("tools/list", json!(2), json!({})),
        &modern_headers("tools/list"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get("mcp-session-id").is_none());
    let payload = sse_data(&body);
    assert_eq!(payload["result"]["resultType"], "complete");
    assert_eq!(payload["result"]["ttlMs"], 0);
    assert_eq!(payload["result"]["cacheScope"], "private");
    assert!(payload["result"]["tools"].as_array().unwrap().len() >= 2);
    assert_eq!(
        payload["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "engram-gateway"
    );
}

#[tokio::test]
async fn modern_tools_call_is_decorated_without_cache_hints() {
    let app = app().await;
    let (status, _, body) = post(
        &app,
        modern_request(
            "tools/call",
            json!(3),
            json!({"name": "echo", "arguments": {}}),
        ),
        &[
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-method", "tools/call"),
            ("mcp-name", "echo"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let payload = sse_data(&body);
    assert_eq!(payload["result"]["resultType"], "complete");
    assert_eq!(payload["result"]["content"][0]["text"], "echo");
    assert!(payload["result"].get("ttlMs").is_none());
    assert!(payload["result"].get("cacheScope").is_none());
    assert_eq!(
        payload["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "engram-gateway"
    );
}

#[tokio::test]
async fn modern_base64_mcp_name_is_decoded_before_comparison() {
    let app = app().await;
    let (status, _, body) = post(
        &app,
        modern_request(
            "tools/call",
            json!(4),
            json!({"name": "echo", "arguments": {}}),
        ),
        &[
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-method", "tools/call"),
            ("mcp-name", "=?base64?ZWNobw==?="),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sse_data(&body)["result"]["content"][0]["text"], "echo");
}

#[tokio::test]
async fn modern_unknown_tool_is_invalid_params() {
    let app = app().await;
    let (status, _, body) = post(
        &app,
        modern_request(
            "tools/call",
            json!(5),
            json!({"name": "missing", "arguments": {}}),
        ),
        &[
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-method", "tools/call"),
            ("mcp-name", "missing"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"]["code"], -32602);
}

#[tokio::test]
async fn legacy_unknown_tool_remains_an_iserror_result() {
    let app = app().await;
    let (status, headers, _body) = post(
        &app,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let session = headers
        .get("mcp-session-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let (status, _, body) = post(
        &app,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "missing", "arguments": {}}
        }),
        &[("mcp-session-id", &session)],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sse_data(&body)["result"]["isError"], true);
}

#[tokio::test]
async fn modern_typed_write_error_never_emits_the_legacy_code() {
    let app = app().await;
    let (status, _, body) = post(
        &app,
        modern_request(
            "tools/call",
            json!(6),
            json!({"name": "retain", "arguments": {}}),
        ),
        &[
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-method", "tools/call"),
            ("mcp-name", "retain"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let payload = json_body(&body);
    assert_eq!(payload["error"]["code"], -32603);
    assert_ne!(payload["error"]["code"], -32002);
}

#[tokio::test]
async fn modern_unsupported_version_lists_supported_versions() {
    let app = app().await;
    let mut body = modern_request("tools/list", json!(7), json!({}));
    body["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!("1900-01-01");
    let (status, _, response) = post(
        &app,
        body,
        &[
            ("mcp-protocol-version", "1900-01-01"),
            ("mcp-method", "tools/list"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let payload = json_body(&response);
    assert_eq!(payload["error"]["code"], -32022);
    assert_eq!(payload["error"]["data"]["supported"], json!(["2026-07-28"]));
    assert_eq!(payload["error"]["data"]["requested"], "1900-01-01");
}

#[tokio::test]
async fn modern_header_mismatch_is_rejected() {
    let app = app().await;
    let (status, _, response) = post(
        &app,
        modern_request("tools/list", json!(8), json!({})),
        &[
            ("mcp-protocol-version", "2025-11-25"),
            ("mcp-method", "tools/list"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&response)["error"]["code"], -32020);
}

#[tokio::test]
async fn modern_missing_mcp_method_is_rejected() {
    let app = app().await;
    let (status, _, response) = post(
        &app,
        modern_request("tools/list", json!(9), json!({})),
        &[("mcp-protocol-version", "2026-07-28")],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&response)["error"]["code"], -32020);
}

#[tokio::test]
async fn modern_mcp_name_mismatch_is_rejected() {
    let app = app().await;
    let (status, _, response) = post(
        &app,
        modern_request(
            "tools/call",
            json!(10),
            json!({"name": "echo", "arguments": {}}),
        ),
        &[
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-method", "tools/call"),
            ("mcp-name", "retain"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&response)["error"]["code"], -32020);
}

#[tokio::test]
async fn modern_missing_client_capabilities_is_invalid_params() {
    let app = app().await;
    let mut body = modern_request("tools/list", json!(11), json!({}));
    body["params"]["_meta"]
        .as_object_mut()
        .unwrap()
        .remove("io.modelcontextprotocol/clientCapabilities");
    let (status, _, response) = post(&app, body, &modern_headers("tools/list")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&response)["error"]["code"], -32602);
}

#[tokio::test]
async fn modern_invalid_jsonrpc_is_an_invalid_request() {
    let app = app().await;
    let mut body = modern_request("tools/list", json!(12), json!({}));
    body["jsonrpc"] = json!("1.0");
    let (status, _, response) = post(&app, body, &modern_headers("tools/list")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&response)["error"]["code"], -32600);
}

#[tokio::test]
async fn modern_unknown_method_and_ping_are_404_method_not_found() {
    let app = app().await;
    for method in ["unknown/method", "ping"] {
        let (status, headers, response) = post(
            &app,
            modern_request(method, json!(13), json!({})),
            &modern_headers(method),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        assert_eq!(json_body(&response)["error"]["code"], -32601);
    }
}

#[tokio::test]
async fn modern_notification_is_accepted_without_headers_beyond_version() {
    let app = app().await;
    let body = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized",
        "params": modern_params(json!({}))
    });
    let (status, _, response) = post(&app, body, &[("mcp-protocol-version", "2026-07-28")]).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(response.is_empty());
}

#[tokio::test]
async fn modern_sse_sets_no_buffering_header() {
    let app = app().await;
    let (status, headers, _) = post(
        &app,
        modern_request("server/discover", json!(14), json!({})),
        &modern_headers("server/discover"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get("x-accel-buffering")
            .and_then(|value| value.to_str().ok()),
        Some("no")
    );
}

#[tokio::test]
async fn modern_requests_ignore_a_bogus_session_under_required_policy() {
    let app = app().await;
    let (status, _, _) = post(
        &app,
        modern_request("tools/list", json!(15), json!({})),
        &[
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-method", "tools/list"),
            ("mcp-session-id", "bogus"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

struct AllowAllAuthorizer;

#[async_trait]
impl WorkspaceAuthorizer for AllowAllAuthorizer {
    async fn authorize(&self, raw: &str) -> Result<String, WorkspaceAuthError> {
        match raw {
            "allowed" => Ok("/allowed".into()),
            "denied" => Err(WorkspaceAuthError::Denied("not authorized".into())),
            _ => Err(WorkspaceAuthError::Timeout),
        }
    }
}

struct WorkspaceAdapter;

#[async_trait]
impl BackendAdapter for WorkspaceAdapter {
    async fn list_tools(&self) -> Result<Vec<Value>, BackendError> {
        Ok(vec![tool_definition("echo", "Echo")])
    }

    async fn call_tool(&self, _name: &str, _arguments: Value) -> Result<Value, BackendError> {
        Ok(json!({"content": [{"type": "text", "text": "ok"}], "isError": false}))
    }

    fn supports_workspace(&self) -> bool {
        true
    }

    fn workspace_authorizer(&self) -> Option<Arc<dyn WorkspaceAuthorizer>> {
        Some(Arc::new(AllowAllAuthorizer))
    }
}

#[tokio::test]
async fn modern_workspace_authorization_runs_per_request() {
    let project = Project::with_backends(
        "alpha",
        vec![("workspace".into(), Arc::new(WorkspaceAdapter))],
    );
    project.prewarm().await;
    let app = router([project]);

    for (workspace, expected) in [
        ("allowed", StatusCode::OK),
        ("denied", StatusCode::FORBIDDEN),
        ("timeout", StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let mut builder = Request::builder()
            .method("POST")
            .uri(format!("/mcp/alpha?workspace={workspace}"))
            .header(header::CONTENT_TYPE, "application/json");
        for (name, value) in modern_headers("tools/call") {
            builder = builder.header(name, value);
        }
        let response = app
            .clone()
            .oneshot(
                builder
                    .header("mcp-name", "echo")
                    .body(Body::from(
                        modern_request(
                            "tools/call",
                            json!(1),
                            json!({"name": "echo", "arguments": {}}),
                        )
                        .to_string(),
                    ))
                    .expect("request"),
            )
            .await
            .expect("router responds");
        assert_eq!(response.status(), expected, "workspace {workspace}");
    }
}

struct SlowAdapter {
    started: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
}

struct DropGuard(Arc<AtomicBool>);

impl Drop for DropGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl BackendAdapter for SlowAdapter {
    async fn list_tools(&self) -> Result<Vec<Value>, BackendError> {
        Ok(vec![tool_definition("slow", "Slow")])
    }

    async fn call_tool(&self, _name: &str, _arguments: Value) -> Result<Value, BackendError> {
        let _guard = DropGuard(Arc::clone(&self.dropped));
        self.started.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(60)).await;
        Ok(json!({"content": [], "isError": false}))
    }
}

#[tokio::test]
async fn dropping_a_modern_tool_call_future_drops_the_backend_future() {
    let started = Arc::new(AtomicBool::new(false));
    let dropped = Arc::new(AtomicBool::new(false));
    let project = Project::with_backends(
        "alpha",
        vec![(
            "slow".into(),
            Arc::new(SlowAdapter {
                started: Arc::clone(&started),
                dropped: Arc::clone(&dropped),
            }),
        )],
    );
    project.prewarm().await;
    let app = router([project]);

    let mut builder = Request::builder()
        .method("POST")
        .uri("/mcp/alpha")
        .header(header::CONTENT_TYPE, "application/json");
    for (name, value) in modern_headers("tools/call") {
        builder = builder.header(name, value);
    }
    let request = builder
        .header("mcp-name", "slow")
        .body(Body::from(
            modern_request(
                "tools/call",
                json!(1),
                json!({"name": "slow", "arguments": {}}),
            )
            .to_string(),
        ))
        .expect("request");

    let task = tokio::spawn(async move { app.oneshot(request).await });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !started.load(Ordering::SeqCst) {
        assert!(tokio::time::Instant::now() < deadline, "call never started");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    task.abort();
    let _ = task.await;
    // This is a handler-future drop proxy, not a raw-TCP disconnect test: it
    // proves the sessionless path leaves no detached backend work once the
    // request future is gone.
    assert!(
        dropped.load(Ordering::SeqCst),
        "backend future was not dropped"
    );
}

#[tokio::test]
async fn modern_invalid_json_is_a_parse_error() {
    let app = app().await;
    let (status, headers, response) = post_raw(&app, "{", &modern_headers("tools/list")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
    assert_eq!(json_body(&response)["error"]["code"], -32700);
}

#[tokio::test]
async fn modern_duplicate_version_headers_are_rejected() {
    let app = app().await;
    let (status, _, response) = post(
        &app,
        modern_request("tools/list", json!(20), json!({})),
        &[
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-protocol-version", "2025-11-25"),
            ("mcp-method", "tools/list"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&response)["error"]["code"], -32020);
}

#[tokio::test]
async fn modern_oversized_mcp_name_is_rejected() {
    let app = app().await;
    let oversized = "a".repeat(9_000);
    let (status, _, response) = post(
        &app,
        modern_request(
            "tools/call",
            json!(21),
            json!({"name": oversized.clone(), "arguments": {}}),
        ),
        &[
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-method", "tools/call"),
            ("mcp-name", &oversized),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let payload = json_body(&response);
    assert_eq!(payload["error"]["code"], -32020);
    assert!(
        payload["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("too large"),
        "the size guard must be the reason: {payload}"
    );
}

#[tokio::test]
async fn modern_missing_mcp_name_is_rejected() {
    let app = app().await;
    let (status, _, response) = post(
        &app,
        modern_request(
            "tools/call",
            json!(22),
            json!({"name": "echo", "arguments": {}}),
        ),
        &[
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-method", "tools/call"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&response)["error"]["code"], -32020);
}

#[tokio::test]
async fn modern_invalid_ids_are_rejected_with_a_null_error_id() {
    let app = app().await;
    for id in [json!(1.5), json!({}), json!(true)] {
        let (status, _, response) = post(
            &app,
            modern_request("tools/list", id, json!({})),
            &modern_headers("tools/list"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let payload = json_body(&response);
        assert_eq!(payload["error"]["code"], -32600);
        assert!(payload["id"].is_null());
    }
}

#[tokio::test]
async fn modern_unsupported_version_precedes_missing_header_and_capability() {
    let app = app().await;
    let mut body = modern_request("tools/list", json!(23), json!({}));
    body["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!("1900-01-01");
    body["params"]["_meta"]
        .as_object_mut()
        .unwrap()
        .remove("io.modelcontextprotocol/clientCapabilities");
    let (status, _, response) = post(&app, body, &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&response)["error"]["code"], -32022);
}

#[tokio::test]
async fn modern_header_only_request_is_invalid_params() {
    let app = app().await;
    let (status, _, response) = post(
        &app,
        json!({"jsonrpc": "2.0", "id": 24, "method": "tools/list"}),
        &[
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-method", "tools/list"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&response)["error"]["code"], -32602);
}

#[tokio::test]
async fn initialize_ignores_a_duplicate_version_header() {
    let app = app().await;
    let (status, _, body) = post(
        &app,
        json!({"jsonrpc": "2.0", "id": 25, "method": "initialize", "params": {}}),
        &[
            ("mcp-protocol-version", "2024-11-05"),
            ("mcp-protocol-version", "2025-11-25"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sse_data(&body)["result"]["protocolVersion"], "2024-11-05");
}

#[tokio::test]
async fn modern_static_tools_call_is_invalid_params() {
    let app = router([Project::new("alpha")]);
    let (status, _, response) = post(
        &app,
        modern_request(
            "tools/call",
            json!(26),
            json!({"name": "echo", "arguments": {}}),
        ),
        &[
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-method", "tools/call"),
            ("mcp-name", "echo"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&response)["error"]["code"], -32602);
}

#[tokio::test]
async fn modern_missing_tool_name_is_invalid_params() {
    let app = app().await;
    let (status, _, response) = post(
        &app,
        modern_request("tools/call", json!(27), json!({"arguments": {}})),
        &[
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-method", "tools/call"),
            ("mcp-name", "echo"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&response)["error"]["code"], -32602);
}

#[tokio::test]
async fn modern_null_meta_is_normalized_before_decoration() {
    let app = app().await;
    let (status, _, body) = post(
        &app,
        modern_request(
            "tools/call",
            json!(30),
            json!({"name": "nullmeta", "arguments": {}}),
        ),
        &[
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-method", "tools/call"),
            ("mcp-name", "nullmeta"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let result = &sse_data(&body)["result"];
    assert_eq!(
        result["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "engram-gateway"
    );
    assert!(result["_meta"]["engram_freshness"].is_object());
}

#[tokio::test]
async fn modern_non_object_backend_result_is_a_protocol_error() {
    let app = app().await;
    let (status, _, body) = post(
        &app,
        modern_request(
            "tools/call",
            json!(31),
            json!({"name": "nullresult", "arguments": {}}),
        ),
        &[
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-method", "tools/call"),
            ("mcp-name", "nullresult"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sse_data(&body)["error"]["code"], -32603);
}

#[tokio::test]
async fn modern_tools_list_drops_unenforceable_mcp_header_annotations() {
    let app = app().await;
    let (status, _, body) = post(
        &app,
        modern_request("tools/list", json!(32), json!({})),
        &modern_headers("tools/list"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let tools = sse_data(&body)["result"]["tools"]
        .as_array()
        .unwrap()
        .clone();
    let annotated = tools
        .iter()
        .find(|tool| tool["name"] == "annotated")
        .expect("annotated tool");
    assert!(
        annotated["inputSchema"]["properties"]["region"]
            .get("x-mcp-header")
            .is_none(),
        "modern listing must not advertise an unvalidated header annotation"
    );

    // Legacy keeps the relay's schema verbatim.
    let (_, headers, _body) = post(
        &app,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        &[],
    )
    .await;
    let session = headers
        .get("mcp-session-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let (_, _, body) = post(
        &app,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        &[("mcp-session-id", &session)],
    )
    .await;
    let tools = sse_data(&body)["result"]["tools"]
        .as_array()
        .unwrap()
        .clone();
    let annotated = tools
        .iter()
        .find(|tool| tool["name"] == "annotated")
        .expect("annotated tool");
    assert_eq!(
        annotated["inputSchema"]["properties"]["region"]["x-mcp-header"],
        "Region"
    );
}

#[tokio::test]
async fn modern_malformed_metadata_does_not_fall_back_to_legacy() {
    let app = app().await;
    let mut body = modern_request("tools/list", json!(33), json!({}));
    body["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!(20260728);
    let (status, _, response) = post(&app, body, &modern_headers("tools/list")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&response)["error"]["code"], -32602);
}

#[tokio::test]
async fn modern_method_header_without_envelope_is_invalid_params() {
    let app = app().await;
    let (status, _, response) = post(
        &app,
        json!({"jsonrpc": "2.0", "id": 34, "method": "tools/list"}),
        &[("mcp-method", "tools/list")],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&response)["error"]["code"], -32602);
}

#[tokio::test]
async fn modern_non_object_arguments_are_invalid_params() {
    let app = app().await;
    let (status, _, response) = post(
        &app,
        modern_request(
            "tools/call",
            json!(35),
            json!({"name": "echo", "arguments": false}),
        ),
        &[
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-method", "tools/call"),
            ("mcp-name", "echo"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&response)["error"]["code"], -32602);
}

#[tokio::test]
async fn malformed_json_is_rejected_before_workspace_authorization() {
    let project = Project::with_backends(
        "alpha",
        vec![("workspace".into(), Arc::new(WorkspaceAdapter))],
    );
    project.prewarm().await;
    let app = router([project]);
    let mut builder = Request::builder()
        .method("POST")
        .uri("/mcp/alpha?workspace=timeout")
        .header(header::CONTENT_TYPE, "application/json");
    for (name, value) in modern_headers("tools/list") {
        builder = builder.header(name, value);
    }
    let response = app
        .oneshot(builder.body(Body::from("{")).expect("request"))
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    assert_eq!(
        json_body(&String::from_utf8_lossy(&bytes))["error"]["code"],
        -32700
    );
}

#[tokio::test]
async fn legacy_null_meta_passthrough_is_unchanged() {
    let app = app().await;
    let (_, headers, _body) = post(
        &app,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        &[],
    )
    .await;
    let session = headers
        .get("mcp-session-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let (status, _, body) = post(
        &app,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "nullmeta", "arguments": {}}
        }),
        &[("mcp-session-id", &session)],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(sse_data(&body)["result"]["_meta"].is_null());
}
