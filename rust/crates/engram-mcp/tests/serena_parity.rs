//! Python-vs-Rust Serena multiplex parity harness (issue #289).
//!
//! Replays the frozen Serena tool fixture against two real HTTP services:
//! the Python `engram-serena-multiplex` process and the `engram-mcp` binary,
//! each started on a free test port and pointed at the same deterministic
//! fixture Serena upstream. The read gate is normalized identity (remove the
//! session header and freshness envelope, assert its workspace/backend_errors
//! first); the only allowlisted difference is the `activate_project` text.
//!
//! Ignored by default because it needs the Python package runtime. The
//! `serena-parity` CI job installs that runtime and runs:
//!
//! ```text
//! cargo test -p engram-mcp --test serena_parity -- --ignored --nocapture
//! ```

use std::collections::BTreeMap;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

use reqwest::header::HeaderMap;
use serde_json::{json, Value};
use url::Url;

const PROJECT: &str = "parity";
const FIXTURE_TOOLS: [&str; 17] = [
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

struct ToolCall {
    name: &'static str,
    tool: &'static str,
    kind: &'static str,
    arguments: Value,
}

fn calls() -> Vec<ToolCall> {
    vec![
        call(
            "overview",
            "get_symbols_overview",
            "read",
            json!({"relative_path": "src/widget.go"}),
        ),
        call(
            "find_symbol",
            "find_symbol",
            "read",
            json!({"name_path_pattern": "Widget", "depth": 1}),
        ),
        call(
            "references",
            "find_referencing_symbols",
            "read",
            json!({"name_path_pattern": "Widget", "relative_path": "src/widget.go"}),
        ),
        call(
            "implementations",
            "find_implementations",
            "read",
            json!({"name_path_pattern": "Widget"}),
        ),
        call(
            "declaration",
            "find_declaration",
            "read",
            json!({"name_path_pattern": "Widget"}),
        ),
        call(
            "diagnostics",
            "get_diagnostics_for_file",
            "read",
            json!({"relative_path": "src/widget.go"}),
        ),
        call(
            "pattern",
            "search_for_pattern",
            "read",
            json!({"substring_pattern": "Widget"}),
        ),
        call(
            "list_projects",
            "list_queryable_projects",
            "read",
            json!({}),
        ),
        call(
            "query_project",
            "query_project",
            "read",
            json!({"project": "parity", "tool_name": "get_symbols_overview", "tool_arguments": {}}),
        ),
        call(
            "replace",
            "replace_content",
            "write",
            json!({"relative_path": "src/widget.go", "needle": "Widget", "repl": "Gadget"}),
        ),
        call(
            "insert_after",
            "insert_after_symbol",
            "write",
            json!({"name_path": "Widget", "body": "func Gadget() {}"}),
        ),
        call(
            "rename",
            "rename_symbol",
            "write",
            json!({"name_path": "Widget", "new_name": "Gadget"}),
        ),
        call(
            "replace_in_files",
            "replace_in_files",
            "write",
            json!({"paths": ["src/widget.go"], "needle": "Widget", "repl": "Gadget"}),
        ),
        call(
            "replace_body",
            "replace_symbol_body",
            "write",
            json!({"name_path": "Widget", "body": "func Widget() {}"}),
        ),
        call(
            "insert_before",
            "insert_before_symbol",
            "write",
            json!({"name_path": "Widget", "body": "// before"}),
        ),
        call(
            "safe_delete",
            "safe_delete_symbol",
            "write",
            json!({"name_path": "UnusedWidget"}),
        ),
        call(
            "pattern_overflow",
            "search_for_pattern",
            "read",
            json!({"substring_pattern": "Widget", "max_answer_chars": 1}),
        ),
        call(
            "activate",
            "activate_project",
            "control",
            json!({"project": "parity"}),
        ),
    ]
}

fn call(name: &'static str, tool: &'static str, kind: &'static str, arguments: Value) -> ToolCall {
    ToolCall {
        name,
        tool,
        kind,
        arguments,
    }
}

#[derive(Default)]
struct Observation {
    status: u16,
    payload: Option<Value>,
    error_header: Option<String>,
    retry_after: Option<String>,
    session_present: bool,
    workspace: Option<String>,
}

impl Observation {
    fn comparable(&self) -> Value {
        json!({
            "status": self.status,
            "error_header": self.error_header,
            "retry_after": self.retry_after,
            "session_present": self.session_present,
            "payload": self.payload,
        })
    }

    fn normalized(&self) -> Value {
        let mut value = self.comparable();
        if let Some(object) = value.as_object_mut() {
            object.remove("session_present");
            if let Some(payload) = object.get_mut("payload").and_then(Value::as_object_mut) {
                if let Some(result) = payload.get_mut("result").and_then(Value::as_object_mut) {
                    if let Some(meta) = result.get_mut("_meta").and_then(Value::as_object_mut) {
                        meta.remove("engram_freshness");
                        if meta.is_empty() {
                            result.remove("_meta");
                        }
                    }
                }
            }
        }
        value
    }

    fn freshness_errors(&self) -> Vec<String> {
        let mut errors = Vec::new();
        let Some(result) = self
            .payload
            .as_ref()
            .and_then(|payload| payload.get("result"))
            .and_then(Value::as_object)
        else {
            return errors;
        };
        // tools/list is a catalog response, not a workspace-scoped call.
        let Some(expected) = &self.workspace else {
            return errors;
        };
        let Some(freshness) = result
            .get("_meta")
            .and_then(|meta| meta.get("engram_freshness"))
            .and_then(Value::as_object)
        else {
            errors.push("payload.result._meta.engram_freshness.missing".into());
            return errors;
        };
        if freshness.get("workspace").and_then(Value::as_str) != Some(expected.as_str()) {
            errors.push("payload.result._meta.engram_freshness.workspace".into());
        }
        match freshness.get("backend_errors") {
            Some(Value::Object(map)) if map.is_empty() => {}
            Some(Value::Null) => {}
            _ => errors.push("payload.result._meta.engram_freshness.backend_errors".into()),
        }
        errors
    }
}

struct ResultRow {
    name: &'static str,
    tool: &'static str,
    kind: &'static str,
    normalized_identical: bool,
    raw_identical: bool,
    explained: Vec<String>,
    unexplained: Vec<String>,
}

fn leaves(value: &Value) -> BTreeMap<String, Value> {
    fn walk(value: &Value, path: &str, out: &mut BTreeMap<String, Value>) {
        match value {
            Value::Object(map) => {
                if map.is_empty() && !path.is_empty() {
                    out.insert(path.to_string(), value.clone());
                }
                for (key, child) in map {
                    let child_path = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    walk(child, &child_path, out);
                }
            }
            Value::Array(items) => {
                if items.is_empty() && !path.is_empty() {
                    out.insert(path.to_string(), value.clone());
                }
                for (index, child) in items.iter().enumerate() {
                    walk(child, &format!("{path}[{index}]"), out);
                }
            }
            _ => {
                out.insert(path.to_string(), value.clone());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(value, "", &mut out);
    out
}

fn diff_paths(expected: &Value, actual: &Value) -> Vec<String> {
    let left = leaves(expected);
    let right = leaves(actual);
    let mut paths: Vec<String> = left
        .keys()
        .chain(right.keys())
        .filter(|path| left.get(*path) != right.get(*path))
        .cloned()
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

fn allowed(tool: &str, kind: &str, path: &str) -> Option<&'static str> {
    if kind == "read" || tool != "activate_project" {
        return None;
    }
    if path == "payload.result.content[0].text" {
        return Some("Both multiplexes intercept activate_project as a successful no-op; Python names the project and Rust names the workspace, and neither text is a wire contract.");
    }
    if path == "payload.result.structuredContent.result" {
        return Some("Structured activate_project text mirrors content[0].text; the result shape is identical.");
    }
    None
}

fn parse_payload(body: &[u8]) -> Option<Value> {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return serde_json::from_str(trimmed).ok();
    }
    for event in trimmed.split("\n\n") {
        let data = event
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim_start)
            .collect::<Vec<_>>()
            .join("\n");
        if data.trim().is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str(&data) {
            return Some(value);
        }
    }
    None
}

fn strip_id(mut payload: Value) -> Value {
    if let Some(object) = payload.as_object_mut() {
        object.remove("id");
    }
    payload
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

fn route(base: &str, workspace: &Path) -> String {
    let mut url = Url::parse(&format!("{base}/mcp/{PROJECT}")).expect("route url");
    url.query_pairs_mut()
        .append_pair("workspace", &workspace.to_string_lossy());
    url.to_string()
}

async fn initialize(
    client: &reqwest::Client,
    base: &str,
    workspace: &Path,
) -> (Option<String>, u16) {
    let url = route(base, workspace);
    let response = match client
        .post(&url)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "serena-parity", "version": "0.0.1"},
            },
        }))
        .send()
        .await
    {
        Ok(response) => response,
        Err(_) => return (None, 0),
    };
    let status = response.status().as_u16();
    let session = header(response.headers(), "mcp-session-id");
    let mut notification = client.post(&url).json(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized",
    }));
    if let Some(session) = &session {
        notification = notification.header("mcp-session-id", session);
    }
    let _ = notification.send().await;
    (session, status)
}

async fn observe(
    client: &reqwest::Client,
    base: &str,
    workspace: &Path,
    session: Option<&str>,
    request: Value,
) -> Observation {
    let url = route(base, workspace);
    let mut builder = client.post(&url).json(&request);
    if let Some(session) = session {
        builder = builder.header("mcp-session-id", session);
    }
    let response = builder.send().await.expect("tool request");
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = response.bytes().await.expect("response body");
    Observation {
        status,
        payload: parse_payload(&body).map(strip_id),
        error_header: header(&headers, "x-engram-error"),
        retry_after: header(&headers, "retry-after"),
        session_present: headers.contains_key("mcp-session-id"),
        workspace: Some(workspace.to_string_lossy().into_owned()),
    }
}

async fn replay(
    client: &reqwest::Client,
    base: &str,
    workspace: &Path,
    calls: &[ToolCall],
) -> BTreeMap<&'static str, Observation> {
    let (session, status) = initialize(client, base, workspace).await;
    assert_eq!(status, 200, "initialize failed with HTTP {status}");
    assert!(session.is_some(), "initialize returned no mcp-session-id");
    let mut observations = BTreeMap::new();
    for (index, call) in calls.iter().enumerate() {
        let observation = observe(
            client,
            base,
            workspace,
            session.as_deref(),
            json!({
                "jsonrpc": "2.0",
                "id": 10 + index,
                "method": "tools/call",
                "params": {"name": call.tool, "arguments": call.arguments},
            }),
        )
        .await;
        observations.insert(call.name, observation);
    }
    observations
}

async fn catalog(client: &reqwest::Client, base: &str, workspace: &Path) -> Observation {
    let (session, status) = initialize(client, base, workspace).await;
    assert_eq!(status, 200, "catalog initialize failed with HTTP {status}");
    assert!(
        session.is_some(),
        "catalog initialize returned no mcp-session-id"
    );
    let url = route(base, workspace);
    let mut builder = client.post(&url).json(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {},
    }));
    if let Some(session) = &session {
        builder = builder.header("mcp-session-id", session);
    }
    let response = builder.send().await.expect("catalog request");
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = response.bytes().await.expect("catalog body");
    Observation {
        status,
        payload: parse_payload(&body).map(strip_id),
        error_header: header(&headers, "x-engram-error"),
        retry_after: header(&headers, "retry-after"),
        session_present: headers.contains_key("mcp-session-id"),
        workspace: None,
    }
}

fn validate_observation(call: &ToolCall, observation: &Observation) {
    assert_eq!(
        observation.status, 200,
        "{} returned HTTP {}",
        call.name, observation.status
    );
    let payload = observation
        .payload
        .as_ref()
        .unwrap_or_else(|| panic!("{} returned no JSON-RPC payload", call.name));
    assert!(
        payload.get("error").is_none(),
        "{} returned a JSON-RPC error: {payload}",
        call.name
    );
    let result = payload
        .get("result")
        .unwrap_or_else(|| panic!("{} returned no result: {payload}", call.name));
    if call.kind == "read" {
        assert_eq!(
            result.get("isError"),
            Some(&Value::Bool(false)),
            "{} read result is an error: {result}",
            call.name
        );
    }
}

fn compare(
    calls: &[ToolCall],
    python: &BTreeMap<&'static str, Observation>,
    rust: &BTreeMap<&'static str, Observation>,
) -> Vec<ResultRow> {
    calls
        .iter()
        .map(|call| {
            let python_observation = python.get(call.name).expect("python observation");
            let rust_observation = rust.get(call.name).expect("rust observation");
            validate_observation(call, python_observation);
            validate_observation(call, rust_observation);
            let mut normalized = diff_paths(
                &python_observation.normalized(),
                &rust_observation.normalized(),
            );
            normalized.extend(rust_observation.freshness_errors());
            let raw = diff_paths(
                &python_observation.comparable(),
                &rust_observation.comparable(),
            );
            let mut explained = Vec::new();
            let mut unexplained = Vec::new();
            for path in normalized {
                if let Some(reason) = allowed(call.tool, call.kind, &path) {
                    explained.push(format!("{path}: {reason}"));
                } else {
                    unexplained.push(path);
                }
            }
            ResultRow {
                name: call.name,
                tool: call.tool,
                kind: call.kind,
                normalized_identical: unexplained.is_empty()
                    && diff_paths(
                        &python_observation.normalized(),
                        &rust_observation.normalized(),
                    )
                    .is_empty(),
                raw_identical: raw.is_empty(),
                explained,
                unexplained,
            }
        })
        .collect()
}

fn report(results: &[ResultRow]) -> String {
    let reads: Vec<&ResultRow> = results.iter().filter(|row| row.kind == "read").collect();
    let identical = reads.iter().filter(|row| row.normalized_identical).count();
    let raw = results.iter().filter(|row| row.raw_identical).count();
    let unexplained: usize = results.iter().map(|row| row.unexplained.len()).sum();
    let explained: usize = results.iter().map(|row| row.explained.len()).sum();
    let mut text = format!(
        "# Serena Python/Rust multiplex parity report\n\n\
         - Read-tool normalized identity: {identical}/{} ({:.1}%)\n\
         - Raw wire-identical calls (all kinds): {raw}/{}\n\
         - Unexplained differences: {unexplained}\n\
         - Explained differences: {explained}\n\n\
         | Call | Tool | Kind | Normalized-identical | Raw-identical | Explained | Unexplained |\n\
         | --- | --- | --- | --- | --- | --- | --- |\n",
        reads.len(),
        if reads.is_empty() {
            0.0
        } else {
            identical as f64 / reads.len() as f64 * 100.0
        },
        results.len()
    );
    for row in results {
        text.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} |\n",
            row.name,
            row.tool,
            row.kind,
            if row.normalized_identical {
                "yes"
            } else {
                "no"
            },
            if row.raw_identical { "yes" } else { "no" },
            row.explained.len(),
            row.unexplained.len()
        ));
    }
    let ratio = if reads.is_empty() {
        0.0
    } else {
        identical as f64 / reads.len() as f64
    };
    if unexplained == 0 && ratio >= 0.95 {
        text.push_str("\nResult: PASS\n");
    } else {
        text.push_str("\nResult: FAIL\n");
        for row in results {
            for path in &row.unexplained {
                text.push_str(&format!("- unexplained {} {path}\n", row.tool));
            }
        }
    }
    text
}

fn free_ports(count: usize) -> Vec<u16> {
    let mut listeners = Vec::new();
    for _ in 0..count {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind free port");
        listeners.push(listener);
    }
    listeners
        .iter()
        .map(|listener| listener.local_addr().expect("local addr").port())
        .collect()
}

struct ChildGuard {
    child: Child,
}

impl ChildGuard {
    fn new(mut command: Command) -> Self {
        #[cfg(unix)]
        {
            command.process_group(0);
        }
        let child = command.spawn().expect("child process");
        Self { child }
    }

    fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::killpg(self.child.id() as i32, libc::SIGKILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct TempGuard {
    path: PathBuf,
}

impl TempGuard {
    fn new(path: PathBuf) -> Self {
        std::fs::create_dir_all(&path).expect("temp dir");
        Self { path }
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

async fn wait_for_mcp(
    client: &reqwest::Client,
    base: &str,
    workspace: &Path,
    child: &mut ChildGuard,
    label: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if let Some(status) = child.child_mut().try_wait().expect("child status") {
            panic!("{label} exited before readiness: {status}");
        }
        let (session, status) = initialize(client, base, workspace).await;
        if status == 200 && session.is_some() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{label} did not answer MCP initialize on {base}");
}

fn wait_for_port(port: u16, child: &mut Child, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().expect("child status") {
            panic!("{label} exited before readiness: {status}");
        }
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("{label} did not listen on {port}");
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .expect("repo root")
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the Python multiplex runtime; run in the serena-parity CI job"]
async fn python_and_rust_multiplexes_match_the_fixture() {
    let root = repo_root();
    let fixture = root.join("rust/crates/engram-mcp/tests/fixtures/mock_serena_http.py");
    let python = std::env::var("PYTHON").unwrap_or_else(|_| "python3".into());
    let workspace =
        std::env::temp_dir().join(format!("engram-serena-parity-{}", std::process::id()));
    let _workspace_guard = TempGuard::new(workspace.clone());
    let ports = free_ports(3);
    let (fixture_port, python_port, rust_port) = (ports[0], ports[1], ports[2]);
    let fixture_url = format!("http://127.0.0.1:{fixture_port}/mcp");

    let mut fixture_command = Command::new(&python);
    fixture_command
        .arg(&fixture)
        .args([
            "--port",
            &fixture_port.to_string(),
            "--workspace",
            &workspace.to_string_lossy(),
            "--project",
            &workspace.to_string_lossy(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut fixture_child = ChildGuard::new(fixture_command);
    wait_for_port(fixture_port, fixture_child.child_mut(), "fixture");

    let config = workspace.join("native-instances.toml");
    std::fs::write(
        &config,
        format!(
            "[instances.\"{PROJECT}\".backends.serena]\nkind = \"http\"\nurl = \"{fixture_url}\"\nworkspace_routing = true\n"
        ),
    )
    .expect("config");

    let env_pythonpath = format!(
        "{}:{}",
        root.join("src").display(),
        std::env::var("PYTHONPATH").unwrap_or_default()
    );
    let mut python_command = Command::new(&python);
    python_command
        .args([
            "-m",
            "engram.pipeline.serena_multiplex",
            "--host",
            "127.0.0.1",
            "--port",
            &python_port.to_string(),
            "--project",
            PROJECT,
            "--allowed-root",
            &workspace.to_string_lossy(),
            "--require-workspace",
            "off",
            "--workspace-upstream",
            &format!("{}={fixture_url}", workspace.to_string_lossy()),
        ])
        .env("PYTHONPATH", env_pythonpath)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut python_child = ChildGuard::new(python_command);

    let mut rust_command = Command::new(env!("CARGO_BIN_EXE_engram-mcp"));
    rust_command
        .args([
            "--host",
            "127.0.0.1",
            "--port",
            &rust_port.to_string(),
            "--config",
            &config.to_string_lossy(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut rust_child = ChildGuard::new(rust_command);

    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(10))
        .build()
        .expect("parity HTTP client");
    wait_for_port(python_port, python_child.child_mut(), "python multiplex");
    wait_for_port(rust_port, rust_child.child_mut(), "rust gateway");
    wait_for_mcp(
        &client,
        &format!("http://127.0.0.1:{python_port}"),
        &workspace,
        &mut python_child,
        "python multiplex",
    )
    .await;
    wait_for_mcp(
        &client,
        &format!("http://127.0.0.1:{rust_port}"),
        &workspace,
        &mut rust_child,
        "rust gateway",
    )
    .await;
    let calls = calls();
    let python_observations = replay(
        &client,
        &format!("http://127.0.0.1:{python_port}"),
        &workspace,
        &calls,
    )
    .await;
    let rust_observations = replay(
        &client,
        &format!("http://127.0.0.1:{rust_port}"),
        &workspace,
        &calls,
    )
    .await;
    let python_catalog = catalog(
        &client,
        &format!("http://127.0.0.1:{python_port}"),
        &workspace,
    )
    .await;
    let rust_catalog = catalog(
        &client,
        &format!("http://127.0.0.1:{rust_port}"),
        &workspace,
    )
    .await;

    let mut results = compare(&calls, &python_observations, &rust_observations);
    let catalog_call = ToolCall {
        name: "catalog",
        tool: "tools/list",
        kind: "catalog",
        arguments: Value::Null,
    };
    let catalog_python = BTreeMap::from([("catalog", python_catalog)]);
    let catalog_rust = BTreeMap::from([("catalog", rust_catalog)]);
    results.extend(compare(&[catalog_call], &catalog_python, &catalog_rust));

    let text = report(&results);
    println!("{text}");
    if let Ok(path) = std::env::var("SERENA_PARITY_REPORT") {
        let path = PathBuf::from(path);
        let path = if path.is_absolute() {
            path
        } else {
            repo_root().join(path)
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(path, &text).expect("write report");
    }

    let reads: Vec<&ResultRow> = results.iter().filter(|row| row.kind == "read").collect();
    let identical = reads.iter().filter(|row| row.normalized_identical).count();
    let ratio = if reads.is_empty() {
        0.0
    } else {
        identical as f64 / reads.len() as f64
    };
    assert!(ratio >= 0.95, "{text}");
    assert!(
        results.iter().all(|row| row.unexplained.is_empty()),
        "{text}"
    );
    let tools: std::collections::BTreeSet<&str> = calls.iter().map(|call| call.tool).collect();
    assert_eq!(tools.len(), FIXTURE_TOOLS.len());
    for tool in FIXTURE_TOOLS {
        assert!(tools.contains(tool), "fixture is missing {tool}");
    }
}

#[test]
fn a_failed_tool_response_is_rejected_even_on_both_sides() {
    let call = ToolCall {
        name: "find_symbol",
        tool: "find_symbol",
        kind: "read",
        arguments: Value::Null,
    };
    let failed = Observation {
        status: 503,
        payload: Some(json!({"detail": "upstream unavailable"})),
        ..Observation::default()
    };
    assert!(std::panic::catch_unwind(|| validate_observation(&call, &failed)).is_err());
}

#[test]
fn a_missing_freshness_envelope_is_rejected() {
    let failed = Observation {
        status: 200,
        payload: Some(json!({"result": {"content": [], "isError": false}})),
        workspace: Some("/tmp/ws".into()),
        ..Observation::default()
    };
    assert!(failed
        .freshness_errors()
        .iter()
        .any(|path| path.ends_with(".missing")));
}

#[test]
fn compare_rejects_two_identical_failed_observations() {
    let call = ToolCall {
        name: "find_symbol",
        tool: "find_symbol",
        kind: "read",
        arguments: Value::Null,
    };
    let failed = Observation {
        status: 503,
        payload: Some(json!({"detail": "upstream unavailable"})),
        ..Observation::default()
    };
    let python = BTreeMap::from([("find_symbol", failed)]);
    let rust = BTreeMap::from([(
        "find_symbol",
        Observation {
            status: 503,
            payload: Some(json!({"detail": "upstream unavailable"})),
            ..Observation::default()
        },
    )]);
    assert!(std::panic::catch_unwind(|| compare(&[call], &python, &rust)).is_err());
}

#[test]
fn validate_rejects_jsonrpc_error_missing_result_and_iserror() {
    let call = ToolCall {
        name: "find_symbol",
        tool: "find_symbol",
        kind: "read",
        arguments: Value::Null,
    };
    for payload in [
        json!({"error": {"code": -32603, "message": "boom"}}),
        json!({"jsonrpc": "2.0"}),
        json!({"result": {"content": [], "isError": true}}),
    ] {
        let observation = Observation {
            status: 200,
            payload: Some(payload),
            ..Observation::default()
        };
        assert!(std::panic::catch_unwind(|| validate_observation(&call, &observation)).is_err());
    }
}
