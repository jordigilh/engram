//! End-to-end workspace routing for the Rust-owned Serena supervisor (#286).
//!
//! Each fake launcher starts an in-process MCP server on the allocated port,
//! so the gateway exercises the real supervisor, real readiness/liveness
//! probes, real HTTP dispatch, activation serialization, and retry policy
//! without the Python multiplex on :8893.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use engram_mcp::serena::{
    LaunchSpec, ManagedProcess, McpInitializeProbe, ProcessLauncher, SerenaSupervisor, SystemClock,
};
use engram_mcp::{router, Project, SerenaSupervisorSpec, SerenaWorkspaceAdapter};
use serde_json::{json, Value};
use tower::util::ServiceExt;

const SERENA_TOOLS: [&str; 17] = [
    "replace_content",
    "replace_in_files",
    "replace_symbol_body",
    "insert_after_symbol",
    "insert_before_symbol",
    "search_for_pattern",
    "get_symbols_overview",
    "find_symbol",
    "find_referencing_symbols",
    "find_implementations",
    "find_declaration",
    "get_diagnostics_for_file",
    "rename_symbol",
    "safe_delete_symbol",
    "activate_project",
    "list_queryable_projects",
    "query_project",
];

#[derive(Clone, Default)]
struct MockState {
    workspace: String,
    activations: Arc<Mutex<Vec<String>>>,
    calls: Arc<Mutex<Vec<(String, Value)>>>,
    sessions: Arc<AtomicU64>,
    no_active_remaining: Arc<AtomicUsize>,
    session_loss_once: Arc<AtomicBool>,
    initialize_requests: Arc<AtomicUsize>,
}

async fn mock_post(
    State(state): State<MockState>,
    headers: HeaderMap,
    Json(message): Json<Value>,
) -> Response {
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    match method {
        "initialize" => {
            state.initialize_requests.fetch_add(1, Ordering::SeqCst);
            let session = format!("sess-{}", state.sessions.fetch_add(1, Ordering::SeqCst) + 1);
            let mut response = sse(json!({
                "jsonrpc": "2.0",
                "id": message.get("id").cloned().unwrap_or(Value::Null),
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "serverInfo": {"name": "mock-serena", "version": "0.0.1"}
                }
            }));
            response.headers_mut().insert(
                header::HeaderName::from_static("mcp-session-id"),
                header::HeaderValue::from_str(&session).unwrap(),
            );
            response
        }
        "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
        "tools/list" => sse(json!({
            "jsonrpc": "2.0",
            "id": message.get("id").cloned().unwrap_or(Value::Null),
            "result": {
                "tools": SERENA_TOOLS
                    .iter()
                    .map(|name| json!({"name": name, "description": name, "inputSchema": {"type": "object"}}))
                    .collect::<Vec<_>>()
            }
        })),
        "tools/call" => {
            let params = message.get("params").cloned().unwrap_or_default();
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            state
                .calls
                .lock()
                .unwrap()
                .push((name.clone(), arguments.clone()));
            if !headers.contains_key("mcp-session-id") {
                return StatusCode::BAD_REQUEST.into_response();
            }
            if name == "find_symbol"
                && arguments.get("name_path_pattern").and_then(Value::as_str) == Some("SlowReady")
            {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            if name == "find_symbol"
                && arguments.get("name_path_pattern").and_then(Value::as_str) == Some("FailReady")
            {
                return sse(json!({
                    "jsonrpc": "2.0",
                    "id": message.get("id").cloned().unwrap_or(Value::Null),
                    "result": {"content": [{"type": "text", "text": "not ready"}], "isError": true}
                }));
            }
            if name == "find_symbol"
                && arguments.get("name_path_pattern").and_then(Value::as_str) == Some("EmptyReady")
            {
                return sse(json!({
                    "jsonrpc": "2.0",
                    "id": message.get("id").cloned().unwrap_or(Value::Null),
                    "result": {"content": [{"type": "text", "text": "[]"}], "isError": false}
                }));
            }
            match name.as_str() {
                "initial_instructions" => sse(json!({
                    "jsonrpc": "2.0",
                    "id": message.get("id").cloned().unwrap_or(Value::Null),
                    "result": {
                        "content": [{"type": "text", "text": "Your Serena session id is 'internal-1'"}],
                        "isError": false
                    }
                })),
                "activate_project" => {
                    let project = arguments
                        .get("project")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    state.activations.lock().unwrap().push(project.clone());
                    sse(json!({
                        "jsonrpc": "2.0",
                        "id": message.get("id").cloned().unwrap_or(Value::Null),
                        "result": {"content": [{"type": "text", "text": "activated"}], "isError": false}
                    }))
                }
                _ if state.no_active_remaining.load(Ordering::SeqCst) > 0 => {
                    state.no_active_remaining.fetch_sub(1, Ordering::SeqCst);
                    sse(json!({
                        "jsonrpc": "2.0",
                        "id": message.get("id").cloned().unwrap_or(Value::Null),
                        "result": {
                            "content": [{"type": "text", "text": "No active project. Use activate_project."}],
                            "isError": true
                        }
                    }))
                }
                _ if state.session_loss_once.swap(false, Ordering::SeqCst) => {
                    (StatusCode::NOT_FOUND, "missing session id").into_response()
                }
                _ => sse(json!({
                    "jsonrpc": "2.0",
                    "id": message.get("id").cloned().unwrap_or(Value::Null),
                    "result": {
                        "content": [{"type": "text", "text": format!("{}@{}", name, state.workspace)}],
                        "structuredContent": {"workspace": state.workspace, "tool": name},
                        "isError": false
                    }
                })),
            }
        }
        _ => StatusCode::ACCEPTED.into_response(),
    }
}

async fn mock_delete() -> StatusCode {
    StatusCode::OK
}

fn sse(value: Value) -> Response {
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        format!("event: message\ndata: {value}\n\n"),
    )
        .into_response()
}

struct MockProcess {
    pid: u32,
    abort: tokio::task::JoinHandle<()>,
    alive: bool,
}

#[async_trait]
impl ManagedProcess for MockProcess {
    fn pid(&self) -> u32 {
        self.pid
    }

    fn has_exited(&mut self) -> bool {
        !self.alive
    }

    async fn terminate(&mut self) {
        if self.alive {
            self.abort.abort();
            // Await the aborted server task so the listener is actually
            // dropped before the supervisor hands the port to a respawn.
            let handle = std::mem::replace(&mut self.abort, tokio::spawn(async {}));
            let _ = handle.await;
            self.alive = false;
        }
    }
}

struct MockLauncher {
    next_pid: AtomicU64,
    launches: Mutex<Vec<LaunchSpec>>,
    states: Mutex<HashMap<String, MockState>>,
    no_active: Vec<String>,
    no_active_twice: Vec<String>,
    session_loss: Vec<String>,
}

impl MockLauncher {
    fn new(no_active: &[&str], session_loss: &[&str], no_active_twice: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            next_pid: AtomicU64::new(500),
            launches: Mutex::new(Vec::new()),
            states: Mutex::new(HashMap::new()),
            no_active: no_active.iter().map(|value| value.to_string()).collect(),
            no_active_twice: no_active_twice
                .iter()
                .map(|value| value.to_string())
                .collect(),
            session_loss: session_loss.iter().map(|value| value.to_string()).collect(),
        })
    }

    fn launch_count(&self) -> usize {
        self.launches.lock().unwrap().len()
    }

    fn state(&self, workspace: &str) -> Option<MockState> {
        self.states.lock().unwrap().get(workspace).cloned()
    }
}

#[async_trait]
impl ProcessLauncher for MockLauncher {
    async fn launch(&self, spec: LaunchSpec) -> Result<Box<dyn ManagedProcess>, String> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", spec.port))
            .await
            .map_err(|error| format!("mock listen failed: {error}"))?;
        let state = MockState {
            workspace: spec.workspace.clone(),
            no_active_remaining: Arc::new(AtomicUsize::new(
                if self
                    .no_active_twice
                    .iter()
                    .any(|value| value == &spec.workspace)
                {
                    2
                } else if self.no_active.iter().any(|value| value == &spec.workspace) {
                    1
                } else {
                    0
                },
            )),
            session_loss_once: Arc::new(AtomicBool::new(
                self.session_loss
                    .iter()
                    .any(|value| value == &spec.workspace),
            )),
            ..Default::default()
        };
        self.states
            .lock()
            .unwrap()
            .insert(spec.workspace.clone(), state.clone());
        self.launches.lock().unwrap().push(spec.clone());
        let app = Router::new()
            .route("/mcp", post(mock_post).delete(mock_delete))
            .with_state(state);
        let abort = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Box::new(MockProcess {
            pid: self.next_pid.fetch_add(1, Ordering::SeqCst) as u32,
            abort,
            alive: true,
        }))
    }
}

const GIT_ENV_VARS: [&str; 6] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

fn strip_git_environment(command: &mut std::process::Command) {
    for key in GIT_ENV_VARS {
        command.env_remove(key);
    }
}

fn temp_dir(label: &str) -> std::path::PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "engram-286-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    // Freshness admission probes the worktree, so every fixture workspace is a
    // real git checkout with a resolved HEAD (production workspaces are too).
    let git = |args: &[&str]| {
        let mut command = std::process::Command::new("git");
        command.arg("-C").arg(&path).args(args);
        strip_git_environment(&mut command);
        assert!(command
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success());
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    git(&["commit", "-q", "--allow-empty", "-m", "init"]);
    std::fs::canonicalize(path).unwrap()
}

fn next_test_port() -> u16 {
    // Allocate from a file-locked counter so lib/integration test binaries
    // running concurrently under llvm-cov cannot pick overlapping spans.
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::unix::io::AsRawFd;
    let path = std::env::temp_dir().join("engram-mcp-test-port-counter");
    loop {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .unwrap();
        assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) }, 0);
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        let mut base = text.trim().parse::<u32>().unwrap_or(20_000);
        if !(20_000..49_000).contains(&base) {
            base = 20_000;
        }
        let next = base + 40;
        file.set_len(0).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        write!(file, "{next}").unwrap();
        unsafe {
            libc::flock(file.as_raw_fd(), libc::LOCK_UN);
        }
        let mut guards = Vec::new();
        let mut free = true;
        for offset in 0..20 {
            match std::net::TcpListener::bind(("127.0.0.1", base as u16 + offset)) {
                Ok(guard) => guards.push(guard),
                Err(_) => {
                    free = false;
                    break;
                }
            }
        }
        drop(guards);
        if free {
            return base as u16;
        }
    }
}

fn specification(roots: &[std::path::PathBuf], port_base: u16) -> SerenaSupervisorSpec {
    SerenaSupervisorSpec {
        command: vec![
            "serena".into(),
            "--transport".into(),
            "streamable-http".into(),
            "--port".into(),
            "{port}".into(),
        ],
        env: BTreeMap::new(),
        allowed_roots: roots
            .iter()
            .map(|root| root.to_string_lossy().into_owned())
            .collect(),
        port_base,
        port_span: 20,
        idle_ttl_s: 1_800.0,
        max_processes: Some(3),
        ready_timeout_s: 5.0,
        liveness_timeout_s: 2.0,
        liveness_cache_s: 30.0,
        freshness: Default::default(),
    }
}

async fn initialize(app: &Router, project: &str, workspace: &std::path::Path) -> String {
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri(format!(
                    "/mcp/{project}?workspace={}",
                    urlencoding(&workspace.to_string_lossy())
                ))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_string()
}

async fn call_tool(
    app: &Router,
    project: &str,
    session: &str,
    workspace: Option<&std::path::Path>,
    id: u64,
    name: &str,
    arguments: Value,
) -> (StatusCode, HeaderMap, Value) {
    let uri = match workspace {
        Some(workspace) => format!(
            "/mcp/{project}?workspace={}",
            urlencoding(&workspace.to_string_lossy())
        ),
        None => format!("/mcp/{project}"),
    };
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .header("mcp-session-id", session)
                .body(axum::body::Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "method": "tools/call",
                        "params": {"name": name, "arguments": arguments}
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&body);
    let payload = text
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .map(|data| serde_json::from_str(data.trim()).unwrap())
        .or_else(|| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!({}));
    (status, headers, payload)
}

fn urlencoding(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

async fn gateway(
    spec: &SerenaSupervisorSpec,
    launcher: Arc<MockLauncher>,
) -> (Router, Arc<SerenaSupervisor>) {
    gateway_with_timeout(spec, launcher, 5.0).await
}

async fn gateway_with_timeout(
    spec: &SerenaSupervisorSpec,
    launcher: Arc<MockLauncher>,
    timeout_seconds: f64,
) -> (Router, Arc<SerenaSupervisor>) {
    let supervisor = Arc::new(
        SerenaSupervisor::new(
            spec,
            launcher,
            Arc::new(McpInitializeProbe::new()),
            Arc::new(SystemClock),
        )
        .unwrap(),
    );
    let adapter: Arc<dyn engram_mcp::BackendAdapter> = Arc::new(
        SerenaWorkspaceAdapter::with_supervisor(spec, Arc::clone(&supervisor), timeout_seconds)
            .unwrap(),
    );
    let project = Project::with_backends("family", vec![("serena".into(), adapter)]);
    project.prewarm().await;
    (router([project]), supervisor)
}

#[tokio::test]
async fn two_worktrees_get_distinct_upstreams_and_do_not_move_each_other() {
    let alpha = temp_dir("alpha");
    let beta = temp_dir("beta");
    let spec = specification(&[alpha.clone(), beta.clone()], next_test_port());
    let launcher = MockLauncher::new(&[], &[], &[]);
    let (app, supervisor) = gateway(&spec, Arc::clone(&launcher)).await;

    let session_alpha = initialize(&app, "family", &alpha).await;
    let session_beta = initialize(&app, "family", &beta).await;
    let (status, _, payload) = call_tool(
        &app,
        "family",
        &session_beta,
        Some(&beta),
        2,
        "find_symbol",
        json!({"name_path_pattern": "Foo"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["result"]["isError"], false);

    let (status, _, payload) = call_tool(
        &app,
        "family",
        &session_alpha,
        Some(&alpha),
        3,
        "find_symbol",
        json!({"name_path_pattern": "Bar"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["result"]["isError"], false);

    // Catalog prewarm spawned alpha; beta got its own process and port.
    // Freshness admission may recycle the process once (planned recycle), so
    // assert distinct endpoints rather than an exact spawn count.
    assert!(launcher.launch_count() >= 2);
    let alpha_endpoint = supervisor.endpoint(alpha.to_str().unwrap()).await.unwrap();
    let beta_endpoint = supervisor.endpoint(beta.to_str().unwrap()).await.unwrap();
    assert_ne!(alpha_endpoint, beta_endpoint);

    let alpha_state = launcher.state(alpha.to_str().unwrap()).unwrap();
    let beta_state = launcher.state(beta.to_str().unwrap()).unwrap();
    assert_eq!(
        *alpha_state.activations.lock().unwrap(),
        vec![alpha.to_string_lossy().into_owned()]
    );
    assert_eq!(
        *beta_state.activations.lock().unwrap(),
        vec![beta.to_string_lossy().into_owned()]
    );
    // Each process only ever served its own workspace call.
    assert_eq!(
        alpha_state
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == "find_symbol")
            .count(),
        1
    );
    assert_eq!(
        beta_state
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == "find_symbol")
            .count(),
        1
    );
}

#[tokio::test]
async fn the_seventeen_serena_tools_are_exposed_through_the_rust_gateway() {
    let alpha = temp_dir("catalog");
    let spec = specification(std::slice::from_ref(&alpha), next_test_port());
    let launcher = MockLauncher::new(&[], &[], &[]);
    let (app, _) = gateway(&spec, launcher).await;
    let session = initialize(&app, "family", &alpha).await;
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/mcp/family")
                .header("content-type", "application/json")
                .header("mcp-session-id", &session)
                .body(axum::body::Body::from(
                    json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&body);
    let payload: Value = text
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .map(|data| serde_json::from_str(data.trim()).unwrap())
        .unwrap();
    let names: Vec<&str> = payload["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 17, "{names:?}");
    for expected in SERENA_TOOLS {
        assert!(names.contains(&expected), "missing {expected}: {names:?}");
    }
}

#[tokio::test]
async fn a_read_retries_once_on_no_active_project_and_session_loss() {
    let alpha = temp_dir("retry-alpha");
    let beta = temp_dir("retry-beta");
    let spec = specification(&[alpha.clone(), beta.clone()], next_test_port());
    let launcher = MockLauncher::new(&[beta.to_str().unwrap()], &[alpha.to_str().unwrap()], &[]);
    let (app, _) = gateway(&spec, Arc::clone(&launcher)).await;
    let session_alpha = initialize(&app, "family", &alpha).await;
    let session_beta = initialize(&app, "family", &beta).await;

    // alpha's first find_symbol loses the upstream session; the read is
    // replayed on a fresh session.
    let (status, _, payload) = call_tool(
        &app,
        "family",
        &session_alpha,
        Some(&alpha),
        2,
        "find_symbol",
        json!({"name_path_pattern": "Foo"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    assert_eq!(payload["result"]["isError"], false, "{payload}");
    assert_eq!(
        launcher
            .state(alpha.to_str().unwrap())
            .unwrap()
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == "find_symbol")
            .count(),
        2
    );

    // beta's first call reports "No active project"; the adapter re-activates
    // and retries the read.
    let (status, _, payload) = call_tool(
        &app,
        "family",
        &session_beta,
        Some(&beta),
        3,
        "get_symbols_overview",
        json!({"relative_path": "src/lib.rs"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["result"]["isError"], false);
    let beta_state = launcher.state(beta.to_str().unwrap()).unwrap();
    assert_eq!(beta_state.activations.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_write_after_session_loss_is_never_replayed() {
    let alpha = temp_dir("write-alpha");
    let spec = specification(std::slice::from_ref(&alpha), next_test_port());
    let launcher = MockLauncher::new(&[], &[alpha.to_str().unwrap()], &[]);
    let (app, _) = gateway(&spec, Arc::clone(&launcher)).await;
    let session = initialize(&app, "family", &alpha).await;
    let (status, headers, payload) = call_tool(
        &app,
        "family",
        &session,
        Some(&alpha),
        2,
        "rename_symbol",
        json!({"name_path": "Foo", "new_name": "Bar"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{headers:?} {payload}");
    assert_eq!(headers["x-engram-error"], "outcome_unknown", "{payload}");
    assert_eq!(payload["error"]["data"]["kind"], "outcome_unknown");
    assert_eq!(
        launcher
            .state(alpha.to_str().unwrap())
            .unwrap()
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == "rename_symbol")
            .count(),
        1,
        "a write must not be replayed"
    );
}

#[tokio::test]
async fn activate_project_is_intercepted_and_project_discovery_is_forwarded() {
    let alpha = temp_dir("intercept");
    let spec = specification(std::slice::from_ref(&alpha), next_test_port());
    let launcher = MockLauncher::new(&[], &[], &[]);
    let (app, _) = gateway(&spec, Arc::clone(&launcher)).await;
    let session = initialize(&app, "family", &alpha).await;

    let (status, _, payload) = call_tool(
        &app,
        "family",
        &session,
        Some(&alpha),
        2,
        "activate_project",
        json!({"project": "/somewhere/else"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload["result"]["structuredContent"]["result"],
        payload["result"]["content"][0]["text"]
    );
    let state = launcher.state(alpha.to_str().unwrap()).unwrap();
    assert!(
        !state
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|(name, _)| name == "activate_project"),
        "activate_project must be answered locally"
    );

    // Project-agnostic tools are forwarded untouched and never activate the
    // process's active project (Python parity).
    let (status, _, payload) = call_tool(
        &app,
        "family",
        &session,
        Some(&alpha),
        3,
        "query_project",
        json!({"project": "other"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["result"]["isError"], false);
    // Freshness admission may have recycled the upstream; read the current
    // process state after the call.
    let state = launcher.state(alpha.to_str().unwrap()).unwrap();
    assert!(state
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|(name, _)| name == "query_project"));
    assert_eq!(state.activations.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn the_supervisor_works_after_the_catalog_refresh_and_evicts_idle_processes() {
    let alpha = temp_dir("idle-alpha");
    let beta = temp_dir("idle-beta");
    let gamma = temp_dir("idle-gamma");
    let mut spec = specification(
        &[alpha.clone(), beta.clone(), gamma.clone()],
        next_test_port(),
    );
    spec.idle_ttl_s = 0.05;
    let launcher = MockLauncher::new(&[], &[], &[]);
    let (app, supervisor) = gateway(&spec, Arc::clone(&launcher)).await;
    let session = initialize(&app, "family", &alpha).await;
    let (status, _, _) = call_tool(
        &app,
        "family",
        &session,
        Some(&alpha),
        2,
        "find_symbol",
        json!({"name_path_pattern": "Foo"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    tokio::time::sleep(Duration::from_millis(120)).await;
    // Request admission performs the idle sweep (Python parity); no manual
    // `evict_idle` call. Initializing a third workspace evicts alpha and beta.
    let _ = initialize(&app, "family", &gamma).await;
    assert_eq!(supervisor.endpoint(alpha.to_str().unwrap()).await, None);
    assert_eq!(supervisor.endpoint(beta.to_str().unwrap()).await, None);
    assert!(supervisor.process_count().await <= 1);
    supervisor.stop().await;
    assert_eq!(supervisor.process_count().await, 0);
}

#[tokio::test]
async fn a_real_spawned_process_serves_each_workspace_and_is_reaped() {
    if std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("python3 unavailable; skipping real spawn test");
        return;
    }
    if std::process::Command::new("pgrep")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("pgrep unavailable; skipping real spawn test");
        return;
    }
    let alpha = temp_dir("spawn-alpha");
    let beta = temp_dir("spawn-beta");
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mock_serena_http.py");
    let mut spec = specification(&[alpha.clone(), beta.clone()], next_test_port());
    spec.command = vec![
        "python3".into(),
        fixture.to_string_lossy().into_owned(),
        "--port".into(),
        "{port}".into(),
        "--workspace".into(),
        "{workspace}".into(),
    ];
    let supervisor = Arc::new(SerenaSupervisor::with_default_runtime(&spec).unwrap());
    let adapter: Arc<dyn engram_mcp::BackendAdapter> = Arc::new(
        SerenaWorkspaceAdapter::with_supervisor(&spec, Arc::clone(&supervisor), 5.0).unwrap(),
    );
    let project = Project::with_backends("family", vec![("serena".into(), adapter)]);
    project.prewarm().await;
    let app = router([project]);

    let session_alpha = initialize(&app, "family", &alpha).await;
    let (status, _, payload) = call_tool(
        &app,
        "family",
        &session_alpha,
        Some(&alpha),
        2,
        "find_symbol",
        json!({"name_path_pattern": "Foo"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(payload["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("find_symbol@"));

    let session_beta = initialize(&app, "family", &beta).await;
    let (status, _, _payload) = call_tool(
        &app,
        "family",
        &session_beta,
        Some(&beta),
        3,
        "find_symbol",
        json!({"name_path_pattern": "Bar"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(supervisor.process_count().await, 2);
    assert_ne!(
        supervisor.endpoint(alpha.to_str().unwrap()).await,
        supervisor.endpoint(beta.to_str().unwrap()).await
    );

    supervisor.stop().await;
    assert_eq!(supervisor.process_count().await, 0);
    tokio::time::sleep(Duration::from_millis(150)).await;
    let alpha_marker = alpha.file_name().unwrap().to_string_lossy().into_owned();
    let beta_marker = beta.file_name().unwrap().to_string_lossy().into_owned();
    let inspection = std::process::Command::new("pgrep")
        .args([
            "-fl",
            &format!("mock_serena_http.py.*({alpha_marker}|{beta_marker})"),
        ])
        .output()
        .expect("pgrep must be available for the orphan check");
    let leftovers = String::from_utf8_lossy(&inspection.stdout).into_owned();
    match inspection.status.code() {
        Some(1) if leftovers.trim().is_empty() => {}
        Some(0) => panic!("orphaned Serena fixtures: {leftovers}"),
        Some(code) => panic!("pgrep failed with status {code}: {leftovers}"),
        None => panic!("pgrep was terminated: {leftovers}"),
    }
}

fn git(path: &std::path::Path, args: &[&str]) {
    let mut command = std::process::Command::new("git");
    command.arg("-C").arg(path).args(args);
    strip_git_environment(&mut command);
    let status = command.status().unwrap();
    assert!(status.success(), "git {args:?} failed");
}

#[tokio::test]
async fn a_registered_linked_worktree_routes_to_its_own_upstream() {
    let repo = temp_dir("linked-repo");
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let linked = repo.with_file_name(format!(
        "{}-linked",
        repo.file_name().unwrap().to_string_lossy()
    ));
    let _ = std::fs::remove_dir_all(&linked);
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            linked.to_str().unwrap(),
            "-b",
            "feat",
        ],
    );
    let linked = std::fs::canonicalize(&linked).unwrap();

    // Only the main checkout is an exact allowed root; the linked worktree
    // must be authorized through the Git worktree identity check.
    let spec = specification(std::slice::from_ref(&repo), next_test_port());
    let launcher = MockLauncher::new(&[], &[], &[]);
    let (app, supervisor) = gateway(&spec, Arc::clone(&launcher)).await;

    let session_repo = initialize(&app, "family", &repo).await;
    let (status, _, _) = call_tool(
        &app,
        "family",
        &session_repo,
        Some(&repo),
        2,
        "find_symbol",
        json!({"name_path_pattern": "Foo"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let session_linked = initialize(&app, "family", &linked).await;
    let (status, _, payload) = call_tool(
        &app,
        "family",
        &session_linked,
        Some(&linked),
        3,
        "find_symbol",
        json!({"name_path_pattern": "Bar"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload["result"]["structuredContent"]["workspace"],
        linked.to_string_lossy().as_ref()
    );
    assert_ne!(
        supervisor.endpoint(repo.to_str().unwrap()).await,
        supervisor.endpoint(linked.to_str().unwrap()).await
    );
    supervisor.stop().await;
    let _ = std::fs::remove_dir_all(&linked);
}

#[tokio::test]
async fn a_write_that_reports_no_active_project_twice_is_not_outcome_unknown() {
    let alpha = temp_dir("write-no-active");
    let spec = specification(std::slice::from_ref(&alpha), next_test_port());
    let launcher = MockLauncher::new(&[], &[], &[alpha.to_str().unwrap()]);
    let (app, _) = gateway(&spec, Arc::clone(&launcher)).await;
    let session = initialize(&app, "family", &alpha).await;
    let (status, headers, payload) = call_tool(
        &app,
        "family",
        &session,
        Some(&alpha),
        2,
        "rename_symbol",
        json!({"name_path": "Foo", "new_name": "Bar"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["result"]["isError"], true);
    assert!(!headers.contains_key("x-engram-error"));
    assert_eq!(
        launcher
            .state(alpha.to_str().unwrap())
            .unwrap()
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == "rename_symbol")
            .count(),
        2
    );
}

// ---------------------------------------------------------------------------
// Freshness barrier / typed invalidation (#287)
// ---------------------------------------------------------------------------

fn plain_temp_dir(label: &str) -> std::path::PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "engram-287-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    std::fs::canonicalize(path).unwrap()
}

#[tokio::test]
async fn a_commit_in_one_worktree_refreshes_only_that_workspace() {
    let alpha = temp_dir("fresh-alpha");
    let beta = temp_dir("fresh-beta");
    let mut spec = specification(&[alpha.clone(), beta.clone()], next_test_port());
    spec.freshness.spool_dir = Some(plain_temp_dir("fresh-spool").to_string_lossy().into_owned());
    spec.freshness.readiness_symbol = Some("Ready".into());
    let launcher = MockLauncher::new(&[], &[], &[]);
    let (app, supervisor) = gateway(&spec, Arc::clone(&launcher)).await;
    let session_alpha = initialize(&app, "family", &alpha).await;
    let session_beta = initialize(&app, "family", &beta).await;

    for (session, workspace, id) in [
        (&session_alpha, &alpha, 2_u64),
        (&session_beta, &beta, 3_u64),
    ] {
        let (status, _, p) = call_tool(
            &app,
            "family",
            session,
            Some(workspace),
            id,
            "find_symbol",
            json!({"name_path_pattern": "Foo"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(p["result"]["isError"], false);
    }
    let alpha_generation = supervisor.generation(alpha.to_str().unwrap()).await;
    let beta_generation = supervisor.generation(beta.to_str().unwrap()).await;

    git(&alpha, &["commit", "-q", "--allow-empty", "-m", "change"]);
    let started = std::time::Instant::now();
    let (status, _, p) = call_tool(
        &app,
        "family",
        &session_alpha,
        Some(&alpha),
        4,
        "find_symbol",
        json!({"name_path_pattern": "Foo"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(p["result"]["isError"], false);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(30),
        "A must refresh within the 30 s acceptance window"
    );
    assert_ne!(
        supervisor.generation(alpha.to_str().unwrap()).await,
        alpha_generation,
        "A's process is re-proven after its HEAD moved"
    );
    assert_eq!(
        supervisor.generation(beta.to_str().unwrap()).await,
        beta_generation,
        "B's process and generation are untouched"
    );

    let launches_before_beta = launcher.launch_count();
    let (status, _, p) = call_tool(
        &app,
        "family",
        &session_beta,
        Some(&beta),
        5,
        "find_symbol",
        json!({"name_path_pattern": "Foo"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(p["result"]["isError"], false);
    assert_eq!(
        launcher.launch_count(),
        launches_before_beta,
        "B must not be restarted by A's commit"
    );
    supervisor.stop().await;
}

#[tokio::test]
async fn a_write_during_a_git_hook_barrier_returns_typed_flushing() {
    let alpha = temp_dir("barrier-alpha");
    let barrier_dir = plain_temp_dir("barrier");
    let mut spec = specification(std::slice::from_ref(&alpha), next_test_port());
    spec.freshness.spool_dir = Some(
        plain_temp_dir("barrier-spool")
            .to_string_lossy()
            .into_owned(),
    );
    spec.freshness.barrier_dir = Some(barrier_dir.to_string_lossy().into_owned());
    spec.freshness.barrier_timeout_s = 0.1;
    spec.freshness.readiness_symbol = Some("Ready".into());
    let launcher = MockLauncher::new(&[], &[], &[]);
    let (app, supervisor) = gateway(&spec, Arc::clone(&launcher)).await;
    let session = initialize(&app, "family", &alpha).await;
    let (status, _, _) = call_tool(
        &app,
        "family",
        &session,
        Some(&alpha),
        2,
        "find_symbol",
        json!({"name_path_pattern": "Foo"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let lock_path = barrier_dir.join(format!(
        "{}.lock",
        engram_mcp::serena_freshness::workspace_digest(alpha.to_str().unwrap())
    ));
    let hook = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    use std::os::unix::io::AsRawFd;
    assert_eq!(
        unsafe { libc::flock(hook.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );

    let (status, headers, payload) = call_tool(
        &app,
        "family",
        &session,
        Some(&alpha),
        3,
        "rename_symbol",
        json!({"name_path": "Foo", "new_name": "Bar"}),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers["x-engram-error"], "workspace_flushing");
    assert_eq!(headers["retry-after"], "1");
    assert_eq!(payload["error"]["code"], -32002);
    assert_eq!(payload["error"]["data"]["kind"], "workspace_flushing");
    assert_eq!(
        payload["error"]["data"]["retryable"], true,
        "barrier timeout is retryable and never a hung call"
    );
    assert_eq!(
        launcher
            .state(alpha.to_str().unwrap())
            .unwrap()
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == "rename_symbol")
            .count(),
        0,
        "a write must not be dispatched while the hook barrier is held"
    );
    unsafe {
        libc::flock(hook.as_raw_fd(), libc::LOCK_UN);
    }
    supervisor.stop().await;
}

#[tokio::test]
async fn a_lost_hook_spool_event_is_reconciled_on_the_next_admission() {
    let alpha = temp_dir("spool-alpha");
    let spool = plain_temp_dir("spool");
    let mut spec = specification(std::slice::from_ref(&alpha), next_test_port());
    spec.freshness.spool_dir = Some(spool.to_string_lossy().into_owned());
    spec.freshness.readiness_symbol = Some("Ready".into());
    let launcher = MockLauncher::new(&[], &[], &[]);
    let (app, supervisor) = gateway(&spec, Arc::clone(&launcher)).await;
    let session = initialize(&app, "family", &alpha).await;

    let begin = spool.join("begin.json");
    std::fs::write(
        &begin,
        json!({
            "version": 1,
            "workspace": alpha,
            "mutation_id": "m1",
            "transaction_id": "t1",
            "phase": "begin"
        })
        .to_string(),
    )
    .unwrap();
    let (status, headers, payload) = call_tool(
        &app,
        "family",
        &session,
        Some(&alpha),
        2,
        "find_symbol",
        json!({"name_path_pattern": "Foo"}),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers["x-engram-error"], "workspace_flushing");
    assert_eq!(payload["error"]["data"]["kind"], "workspace_flushing");
    assert!(!begin.exists(), "the drained event is the durable record");

    let completed = spool.join("completed.json");
    std::fs::write(
        &completed,
        json!({
            "version": 1,
            "workspace": alpha,
            "mutation_id": "m1",
            "transaction_id": "t1",
            "phase": "ref_committed"
        })
        .to_string(),
    )
    .unwrap();
    let (status, _, payload) = call_tool(
        &app,
        "family",
        &session,
        Some(&alpha),
        3,
        "find_symbol",
        json!({"name_path_pattern": "Foo"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["result"]["isError"], false);
    assert!(!completed.exists());
    assert!(spool.join(".state").is_dir(), "tombstones are persisted");
    supervisor.stop().await;
}

#[tokio::test]
async fn consecutive_reads_without_a_mutation_do_not_recycle_the_upstream() {
    let alpha = temp_dir("steady-alpha");
    let mut spec = specification(std::slice::from_ref(&alpha), next_test_port());
    spec.freshness.spool_dir = Some(
        plain_temp_dir("steady-spool")
            .to_string_lossy()
            .into_owned(),
    );
    spec.freshness.readiness_symbol = Some("Ready".into());
    let launcher = MockLauncher::new(&[], &[], &[]);
    let (app, supervisor) = gateway(&spec, Arc::clone(&launcher)).await;
    let session = initialize(&app, "family", &alpha).await;
    let (status, _, _) = call_tool(
        &app,
        "family",
        &session,
        Some(&alpha),
        2,
        "find_symbol",
        json!({"name_path_pattern": "Foo"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let launches = launcher.launch_count();
    let generation = supervisor.generation(alpha.to_str().unwrap()).await;
    for id in 3..6 {
        let (status, _, payload) = call_tool(
            &app,
            "family",
            &session,
            Some(&alpha),
            id,
            "find_symbol",
            json!({"name_path_pattern": "Foo"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["result"]["isError"], false);
    }
    assert_eq!(launcher.launch_count(), launches);
    assert_eq!(
        supervisor.generation(alpha.to_str().unwrap()).await,
        generation,
        "an unchanged worktree must reuse the proven process"
    );
    supervisor.stop().await;
}

#[tokio::test]
async fn an_unconfigured_workspace_is_not_probed_or_fenced() {
    let alpha = plain_temp_dir("non-git");
    let spec = specification(std::slice::from_ref(&alpha), next_test_port());
    assert!(spec.freshness.spool_dir.is_none());
    let launcher = MockLauncher::new(&[], &[], &[]);
    let (app, supervisor) = gateway(&spec, Arc::clone(&launcher)).await;
    let session = initialize(&app, "family", &alpha).await;
    let (status, _, payload) = call_tool(
        &app,
        "family",
        &session,
        Some(&alpha),
        2,
        "find_symbol",
        json!({"name_path_pattern": "Foo"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    assert_eq!(payload["result"]["isError"], false);
    supervisor.stop().await;
}

#[tokio::test]
async fn a_freshness_enabled_write_is_dispatched_once_and_served() {
    let alpha = temp_dir("fresh-write");
    let mut spec = specification(std::slice::from_ref(&alpha), next_test_port());
    spec.freshness.spool_dir = Some(
        plain_temp_dir("fresh-write-spool")
            .to_string_lossy()
            .into_owned(),
    );
    spec.freshness.readiness_symbol = Some("Ready".into());
    let launcher = MockLauncher::new(&[], &[], &[]);
    let (app, supervisor) = gateway(&spec, Arc::clone(&launcher)).await;
    let session = initialize(&app, "family", &alpha).await;

    let (status, _, _) = call_tool(
        &app,
        "family",
        &session,
        Some(&alpha),
        2,
        "find_symbol",
        json!({"name_path_pattern": "Foo"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, headers, payload) = call_tool(
        &app,
        "family",
        &session,
        Some(&alpha),
        3,
        "rename_symbol",
        json!({"name_path": "Foo", "new_name": "Bar"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{headers:?} {payload}");
    assert_eq!(payload["result"]["isError"], false);
    assert_eq!(
        launcher
            .state(alpha.to_str().unwrap())
            .unwrap()
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == "rename_symbol")
            .count(),
        1,
        "a settled write is dispatched exactly once"
    );
    supervisor.stop().await;
}

#[tokio::test]
async fn readiness_has_its_own_budget_after_a_slow_cold_spawn() {
    let alpha = temp_dir("slow-readiness");
    let mut spec = specification(std::slice::from_ref(&alpha), next_test_port());
    spec.ready_timeout_s = 30.0;
    spec.freshness.activation_deadline_s = 20.0;
    spec.freshness.readiness_timeout_s = 5.0;
    spec.freshness.readiness_symbol = Some("SlowReady".into());
    spec.freshness.spool_dir = Some(
        plain_temp_dir("slow-readiness-spool")
            .to_string_lossy()
            .into_owned(),
    );
    let launcher = MockLauncher::new(&[], &[], &[]);
    let (app, supervisor) = gateway(&spec, Arc::clone(&launcher)).await;
    let session = initialize(&app, "family", &alpha).await;
    let started = std::time::Instant::now();
    let (status, _, payload) = call_tool(
        &app,
        "family",
        &session,
        Some(&alpha),
        2,
        "find_symbol",
        json!({"name_path_pattern": "Foo"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    assert!(started.elapsed() >= Duration::from_millis(250));
    assert!(started.elapsed() < Duration::from_secs(30));
    supervisor.stop().await;
}

#[tokio::test]
async fn an_empty_readiness_result_returns_typed_flushing() {
    let alpha = temp_dir("readiness-empty");
    let mut spec = specification(std::slice::from_ref(&alpha), next_test_port());
    spec.freshness.spool_dir = Some(
        plain_temp_dir("readiness-empty-spool")
            .to_string_lossy()
            .into_owned(),
    );
    spec.freshness.readiness_symbol = Some("EmptyReady".into());
    let launcher = MockLauncher::new(&[], &[], &[]);
    let (app, supervisor) = gateway(&spec, Arc::clone(&launcher)).await;
    let session = initialize(&app, "family", &alpha).await;
    let (status, headers, payload) = call_tool(
        &app,
        "family",
        &session,
        Some(&alpha),
        2,
        "find_symbol",
        json!({"name_path_pattern": "Foo"}),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers["x-engram-error"], "workspace_flushing");
    assert_eq!(payload["error"]["data"]["kind"], "workspace_flushing");
    supervisor.stop().await;
}

#[tokio::test]
async fn a_readiness_tool_error_returns_typed_flushing() {
    let alpha = temp_dir("readiness-tool-error");
    let mut spec = specification(std::slice::from_ref(&alpha), next_test_port());
    spec.freshness.spool_dir = Some(
        plain_temp_dir("readiness-tool-error-spool")
            .to_string_lossy()
            .into_owned(),
    );
    spec.freshness.readiness_symbol = Some("FailReady".into());
    let launcher = MockLauncher::new(&[], &[], &[]);
    let (app, supervisor) = gateway(&spec, Arc::clone(&launcher)).await;
    let session = initialize(&app, "family", &alpha).await;
    let (status, headers, payload) = call_tool(
        &app,
        "family",
        &session,
        Some(&alpha),
        2,
        "find_symbol",
        json!({"name_path_pattern": "Foo"}),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers["x-engram-error"], "workspace_flushing");
    assert_eq!(payload["error"]["data"]["kind"], "workspace_flushing");
    supervisor.stop().await;
}

#[tokio::test]
async fn readiness_can_probe_a_file_instead_of_a_symbol() {
    let alpha = temp_dir("readiness-file");
    let mut spec = specification(std::slice::from_ref(&alpha), next_test_port());
    spec.freshness.spool_dir = Some(
        plain_temp_dir("readiness-file-spool")
            .to_string_lossy()
            .into_owned(),
    );
    spec.freshness.readiness_file = Some("src/lib.rs".into());
    spec.freshness.settle_s = 0.01;
    let launcher = MockLauncher::new(&[], &[], &[]);
    let (app, supervisor) = gateway(&spec, Arc::clone(&launcher)).await;
    let session = initialize(&app, "family", &alpha).await;
    let (status, _, payload) = call_tool(
        &app,
        "family",
        &session,
        Some(&alpha),
        2,
        "find_symbol",
        json!({"name_path_pattern": "Foo"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    supervisor.stop().await;
}

#[tokio::test]
async fn a_failed_readiness_probe_returns_typed_flushing() {
    let alpha = temp_dir("readiness-fail");
    let mut spec = specification(std::slice::from_ref(&alpha), next_test_port());
    spec.freshness.spool_dir = Some(
        plain_temp_dir("readiness-fail-spool")
            .to_string_lossy()
            .into_owned(),
    );
    spec.freshness.readiness_symbol = Some("Ready".into());
    let launcher = MockLauncher::new(&[alpha.to_str().unwrap()], &[], &[]);
    let (app, supervisor) = gateway(&spec, Arc::clone(&launcher)).await;
    let session = initialize(&app, "family", &alpha).await;
    let (status, headers, payload) = call_tool(
        &app,
        "family",
        &session,
        Some(&alpha),
        2,
        "find_symbol",
        json!({"name_path_pattern": "Foo"}),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers["x-engram-error"], "workspace_flushing");
    assert_eq!(payload["error"]["data"]["kind"], "workspace_flushing");
    assert_eq!(payload["error"]["data"]["retryable"], true);
    supervisor.stop().await;
}

#[tokio::test]
async fn a_readiness_timeout_returns_typed_flushing_with_an_epoch() {
    let alpha = temp_dir("readiness-timeout");
    let mut spec = specification(std::slice::from_ref(&alpha), next_test_port());
    spec.freshness.spool_dir = Some(
        plain_temp_dir("readiness-timeout-spool")
            .to_string_lossy()
            .into_owned(),
    );
    spec.freshness.readiness_symbol = Some("SlowReady".into());
    spec.freshness.readiness_timeout_s = 0.05;
    let launcher = MockLauncher::new(&[], &[], &[]);
    let (app, supervisor) = gateway(&spec, Arc::clone(&launcher)).await;
    let session = initialize(&app, "family", &alpha).await;
    let (status, headers, payload) = call_tool(
        &app,
        "family",
        &session,
        Some(&alpha),
        2,
        "find_symbol",
        json!({"name_path_pattern": "Foo"}),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers["x-engram-error"], "workspace_flushing");
    assert_eq!(payload["error"]["data"]["kind"], "workspace_flushing");
    assert!(payload["error"]["data"]["epoch"].is_u64());
    supervisor.stop().await;
}

#[tokio::test]
async fn readiness_uses_its_budget_instead_of_the_general_http_timeout() {
    let alpha = temp_dir("readiness-budget");
    let mut spec = specification(std::slice::from_ref(&alpha), next_test_port());
    spec.freshness.spool_dir = Some(
        plain_temp_dir("readiness-budget-spool")
            .to_string_lossy()
            .into_owned(),
    );
    spec.freshness.readiness_symbol = Some("SlowReady".into());
    spec.freshness.readiness_timeout_s = 2.0;
    let launcher = MockLauncher::new(&[], &[], &[]);
    let (app, supervisor) = gateway_with_timeout(&spec, Arc::clone(&launcher), 0.05).await;
    let session = initialize(&app, "family", &alpha).await;
    let (status, _, payload) = call_tool(
        &app,
        "family",
        &session,
        Some(&alpha),
        2,
        "find_symbol",
        json!({"name_path_pattern": "Foo"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    supervisor.stop().await;
}
