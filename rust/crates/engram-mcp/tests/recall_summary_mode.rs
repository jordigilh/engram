//! End-to-end proof that `ENGRAM_RECALL_SUMMARY_MODE` is honored by the
//! gateway router, not only by the shaping function.
//!
//! This lives in its own integration-test binary because the mode is read from
//! the process environment at router construction. Cargo runs each integration
//! test binary in a separate process, so setting the variable here cannot leak
//! into other suites.

use axum::body::{to_bytes, Body};
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use engram_mcp::{build_project_adapters, router, Project, Registry, RECALL_SUMMARY_MODE_ENV};
use serde_json::{json, Value};
use tower::ServiceExt;

#[derive(Clone)]
struct MockBackend {
    call_result: Value,
}

async fn mock_post(
    State(state): State<MockBackend>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let Some(id) = body.get("id").cloned() else {
        return (StatusCode::ACCEPTED, Json(Value::Null));
    };
    let method = body["method"].as_str().unwrap_or("");
    let result = match method {
        "initialize" => json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "serverInfo": {"name": "recall-mode-mock", "version": "1"}
        }),
        "tools/list" => json!({
            "tools": [{
                "name": "recall",
                "description": "recall",
                "inputSchema": {"type": "object"}
            }]
        }),
        "tools/call" => state.call_result.clone(),
        _ => return (StatusCode::ACCEPTED, Json(Value::Null)),
    };
    (
        StatusCode::OK,
        Json(json!({"jsonrpc": "2.0", "id": id, "result": result})),
    )
}

async fn spawn_mock(call_result: Value) -> String {
    let app = Router::new()
        .route("/mcp", post(mock_post))
        .with_state(MockBackend { call_result });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("ephemeral listener");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("mock server");
    });
    format!("http://{address}/mcp")
}

async fn gateway(call_result: Value) -> Router {
    let url = spawn_mock(call_result).await;
    let registry = Registry::parse_str(&format!(
        r#"
[instances.alpha.backends.docs]
kind = "http"
url = "{url}"
"#
    ))
    .expect("registry");
    let adapters = build_project_adapters("alpha", registry.get("alpha").expect("instance"))
        .expect("adapters");
    let project = Project::with_backends("alpha", adapters);
    project.prewarm().await;
    router([project])
}

async fn call(app: &Router, session: Option<&str>, body: Value) -> (StatusCode, String) {
    let mut builder = Request::builder().method("POST").uri("/mcp/alpha");
    if let Some(session) = session {
        builder = builder.header("mcp-session-id", session);
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(body.to_string())).expect("request"))
        .await
        .expect("router responds");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("bounded body");
    (status, String::from_utf8_lossy(&bytes).to_string())
}

fn sse_data(body: &str) -> Value {
    for line in body.lines() {
        if let Some(payload) = line.strip_prefix("data: ") {
            return serde_json::from_str(payload).expect("SSE JSON");
        }
    }
    panic!("no SSE data in {body:?}");
}

async fn initialize(app: &Router) -> String {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp/alpha")
                .body(Body::from(
                    json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}).to_string(),
                ))
                .expect("request"),
        )
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::OK);
    response
        .headers()
        .get("mcp-session-id")
        .expect("session")
        .to_str()
        .expect("ascii")
        .to_string()
}

async fn recall_summary(app: &Router) -> Option<String> {
    let session = initialize(app).await;
    let (status, body) = call(
        app,
        Some(&session),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "docs_recall", "arguments": {"query": "x"}}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let result = &sse_data(&body)["result"];
    result["structuredContent"]["results"][0]
        .get("summary")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn file_level_only_recall() -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": json!({
                "results": [{
                    "id": "memory-1",
                    "metadata": {"key_sentences": "whole-file summary"}
                }]
            }).to_string()
        }],
        "isError": false
    })
}

struct EnvGuard {
    previous: Option<String>,
}

impl EnvGuard {
    fn set(value: &str) -> Self {
        let previous = std::env::var(RECALL_SUMMARY_MODE_ENV).ok();
        std::env::set_var(RECALL_SUMMARY_MODE_ENV, value);
        Self { previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(value) => std::env::set_var(RECALL_SUMMARY_MODE_ENV, value),
            None => std::env::remove_var(RECALL_SUMMARY_MODE_ENV),
        }
    }
}

#[tokio::test]
async fn gateway_honors_the_recall_summary_mode_environment_variable() {
    std::env::remove_var(RECALL_SUMMARY_MODE_ENV);
    let default_gateway = gateway(file_level_only_recall()).await;
    assert_eq!(
        recall_summary(&default_gateway).await,
        None,
        "default chunk mode must drop file-level key_sentences"
    );

    let _guard = EnvGuard::set("key_sentences");
    assert_eq!(
        recall_summary(&default_gateway).await,
        None,
        "the mode is captured at router construction; a later env change must not affect it"
    );

    let explicit_gateway = gateway(file_level_only_recall()).await;
    assert_eq!(
        recall_summary(&explicit_gateway).await.as_deref(),
        Some("whole-file summary"),
        "explicit mode must be read from the environment at router construction"
    );
}
