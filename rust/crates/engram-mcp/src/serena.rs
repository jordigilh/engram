//! Rust-owned per-workspace Serena supervisor and request routing (issue #286).
//!
//! Ports the routing and lifecycle behavior of `serena_multiplex.py`,
//! `serena_supervisor.py`, and the authorization half of `zvec_policy.py`:
//!
//! - A [`WorkspaceAuthorizer`] accepts only exact configured roots and their
//!   registered linked Git worktrees, and distinguishes a denial (403) from a
//!   timed-out authorization check (typed retry).
//! - A [`SerenaSupervisor`] owns one Serena process/endpoint per workspace,
//!   allocates ports from a base, evicts idle processes, enforces an LRU cap,
//!   and reaps process groups on recycle/stop.
//! - A [`SerenaWorkspaceAdapter`] implements [`BackendAdapter`] so the HTTP
//!   gateway can dispatch the same 17-tool catalog to the workspace's own
//!   upstream, retrying read-only calls after upstream session loss or a
//!   "No active project" result and never replaying a write.
//!
//! The Python multiplex stays runnable as the rollback path until #289.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::Mutex;
use url::Url;

use crate::backend::{BackendAdapter, BackendError};
use crate::error::TypedError;
use crate::registry::SerenaSupervisorSpec;
use crate::serena_freshness::{
    busy_to_backend, drain_spool_for_authorized, GitWorktreeProbe, WorkspaceBusy, WorkspaceRuntime,
    WorkspaceRuntimeConfig, WorktreeProbe,
};

pub const WORKSPACE_QUERY_PARAMETER: &str = "workspace";
pub const AUTH_CHECK_TIMEOUT: Duration = Duration::from_secs(2);
pub const DEFAULT_READY_POLL: Duration = Duration::from_millis(50);
pub const TERMINATE_GRACE: Duration = Duration::from_secs(5);

/// Serena tools that may be retried after an upstream session loss and whose
/// post-call epoch drift is a retryable `workspace_flushing`. This is the
/// Python `serena_workspaces.READ_ONLY_TOOLS` plus the exposed discovery/read
/// tools that the gateway cancellation path also classifies as reads.
/// Everything else is treated as a write and never replayed.
const SERENA_READ_ONLY_TOOLS: [&str; 9] = [
    "search_for_pattern",
    "get_symbols_overview",
    "find_symbol",
    "find_referencing_symbols",
    "find_implementations",
    "find_declaration",
    "get_diagnostics_for_file",
    "list_queryable_projects",
    "query_project",
];

pub fn is_serena_read_only_tool(name: &str) -> bool {
    SERENA_READ_ONLY_TOOLS.contains(&name)
}

/// The Python error contract for `--allowed-root` authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceAuthError {
    /// Genuine denial: the path is not an authorized checkout (HTTP 403).
    Denied(String),
    /// The authorization check itself timed out (typed retry, HTTP 503).
    Timeout,
}

impl WorkspaceAuthError {
    pub fn message(&self) -> &str {
        match self {
            WorkspaceAuthError::Denied(message) => message,
            WorkspaceAuthError::Timeout => "workspace authorization check timed out; retry",
        }
    }
}

#[async_trait]
pub trait WorkspaceAuthorizer: Send + Sync {
    /// Return the canonical authorized workspace, or a typed error.
    async fn authorize(&self, raw_workspace: &str) -> Result<String, WorkspaceAuthError>;
}

/// Exact roots plus their registered linked Git worktrees.
pub struct SerenaWorkspaceAuthorizer {
    roots: Vec<PathBuf>,
    timeout: Duration,
}

impl SerenaWorkspaceAuthorizer {
    pub fn new(roots: &[String]) -> Result<Self, String> {
        if roots.is_empty() {
            return Err("Serena workspace routing requires at least one allowed root".into());
        }
        let mut resolved = Vec::new();
        for root in roots {
            let trimmed = root.trim();
            if trimmed.is_empty() {
                return Err("Serena allowed roots must not be blank".into());
            }
            resolved.push(normalize_path(&expand_home(trimmed)));
        }
        Ok(Self {
            roots: resolved,
            timeout: AUTH_CHECK_TIMEOUT,
        })
    }

    /// Test hook for the bounded authorization check (the deployed value is
    /// two seconds, matching the Python multiplex).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// The first configured root, used as the catalog probe workspace.
    pub fn catalog_workspace(&self) -> Option<String> {
        self.roots
            .first()
            .map(|root| root.to_string_lossy().into_owned())
    }
}

#[async_trait]
impl WorkspaceAuthorizer for SerenaWorkspaceAuthorizer {
    async fn authorize(&self, raw_workspace: &str) -> Result<String, WorkspaceAuthError> {
        let trimmed = raw_workspace.trim();
        if trimmed.is_empty() || !Path::new(trimmed).is_absolute() {
            return Err(WorkspaceAuthError::Denied(
                "workspace must be an absolute authorized checkout path".into(),
            ));
        }
        let started = std::time::Instant::now();
        let requested_path = expand_home(trimmed);
        let canonical = tokio::time::timeout(
            self.timeout,
            tokio::task::spawn_blocking(move || std::fs::canonicalize(requested_path).ok()),
        )
        .await;
        let requested = match canonical {
            Ok(Ok(Some(path))) => path,
            Ok(Ok(None)) => {
                return Err(WorkspaceAuthError::Denied(
                    "workspace is outside the configured Serena root allowlist".into(),
                ))
            }
            Ok(Err(_)) | Err(_) => return Err(WorkspaceAuthError::Timeout),
        };
        if self.roots.iter().any(|root| root == &requested) {
            return Ok(requested.to_string_lossy().into_owned());
        }
        let remaining = self
            .timeout
            .saturating_sub(started.elapsed())
            .max(Duration::from_nanos(1));
        match linked_worktree_of(&requested, &self.roots, remaining).await {
            Ok(true) => Ok(requested.to_string_lossy().into_owned()),
            Ok(false) => Err(WorkspaceAuthError::Denied(
                "workspace is outside the configured Serena root allowlist".into(),
            )),
            Err(()) => Err(WorkspaceAuthError::Timeout),
        }
    }
}

fn expand_home(value: &str) -> PathBuf {
    if value == "~" || value.starts_with("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            let mut path = PathBuf::from(home);
            if let Some(rest) = value.strip_prefix("~/") {
                path.push(rest);
            }
            return path;
        }
    }
    PathBuf::from(value)
}

/// Resolve symlinks when the path exists; otherwise normalize lexically so a
/// non-existent allowlisted root still compares consistently.
fn normalize_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn git_environment() -> Vec<(&'static str, Option<std::ffi::OsString>)> {
    // A caller's GIT_DIR/GIT_WORK_TREE can make an unrelated checkout look
    // like part of an allowed repository. Python strips these for the same
    // reason (issue #204 worktree identity check).
    [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ]
    .into_iter()
    .map(|name| (name, std::env::var_os(name)))
    .collect()
}

async fn git_output(path: &Path, args: &[&str]) -> Option<String> {
    let mut command = tokio::process::Command::new("git");
    command
        .arg("-C")
        .arg(path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for (key, _) in git_environment() {
        command.env_remove(key);
    }
    let output = command.output().await.ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

async fn git_identity(path: &Path) -> Option<(PathBuf, PathBuf)> {
    let output = git_output(path, &["rev-parse", "--show-toplevel", "--git-common-dir"]).await?;
    let mut lines = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let top = PathBuf::from(lines.next()?);
    let common = PathBuf::from(lines.next()?);
    let top = if top.is_absolute() {
        top
    } else {
        path.join(top)
    };
    let common = if common.is_absolute() {
        common
    } else {
        top.join(common)
    };
    Some((
        std::fs::canonicalize(top).ok()?,
        std::fs::canonicalize(common).ok()?,
    ))
}

async fn registered_worktrees(root: &Path) -> HashSet<PathBuf> {
    let Some(output) = git_output(root, &["worktree", "list", "--porcelain"]).await else {
        return HashSet::new();
    };
    output
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .filter_map(|value| std::fs::canonicalize(expand_home(value.trim())).ok())
        .collect()
}

async fn linked_worktree_of(
    requested: &Path,
    roots: &[PathBuf],
    timeout: Duration,
) -> Result<bool, ()> {
    let check = async {
        let Some((requested_top, requested_common)) = git_identity(requested).await else {
            return false;
        };
        if requested_top != requested {
            return false;
        }
        for root in roots {
            let Some((allowed_top, allowed_common)) = git_identity(root).await else {
                continue;
            };
            if allowed_top != *root || allowed_common != requested_common {
                continue;
            }
            if registered_worktrees(root).await.contains(requested) {
                return true;
            }
        }
        false
    };
    match tokio::time::timeout(timeout, check).await {
        Ok(result) => Ok(result),
        Err(_) => Err(()),
    }
}

/// Monotonic seconds, injectable so LRU/TTL behavior is deterministic in tests.
pub trait Clock: Send + Sync {
    fn now(&self) -> f64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> f64 {
        static ORIGIN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        ORIGIN.get_or_init(Instant::now).elapsed().as_secs_f64()
    }
}

#[derive(Debug, Clone)]
pub struct LaunchSpec {
    pub workspace: String,
    pub port: u16,
    pub command: Vec<String>,
    pub env: std::collections::BTreeMap<String, String>,
}

#[async_trait]
pub trait ManagedProcess: Send + Sync {
    fn pid(&self) -> u32;
    fn has_exited(&mut self) -> bool;
    async fn terminate(&mut self);
}

#[async_trait]
pub trait ProcessLauncher: Send + Sync {
    async fn launch(&self, spec: LaunchSpec) -> Result<Box<dyn ManagedProcess>, String>;
}

pub struct TokioProcessLauncher;

struct TokioProcess {
    child: tokio::process::Child,
    pgid: i32,
    exited: bool,
}

impl TokioProcess {
    fn kill_group(&self, signal: i32) {
        if self.pgid > 0 {
            // The child is its own process-group leader (`process_group(0)`),
            // so a negative pgid reaps the whole Serena process tree, including
            // workers that outlived the leader.
            unsafe {
                libc::kill(-self.pgid, signal);
            }
        }
    }
}

impl Drop for TokioProcess {
    fn drop(&mut self) {
        if !self.exited {
            self.kill_group(libc::SIGKILL);
            let _ = self.child.start_kill();
        }
    }
}

#[async_trait]
impl ManagedProcess for TokioProcess {
    fn pid(&self) -> u32 {
        self.child.id().unwrap_or(0)
    }

    fn has_exited(&mut self) -> bool {
        if self.exited {
            return true;
        }
        match self.child.try_wait() {
            Ok(Some(_)) => {
                self.exited = true;
                true
            }
            Ok(None) => false,
            Err(_) => true,
        }
    }

    async fn terminate(&mut self) {
        // Signal the group even when the leader already exited: a worker may
        // still own the endpoint after its leader's death.
        self.kill_group(libc::SIGTERM);
        let leader_exited = self.has_exited();
        if !leader_exited
            && tokio::time::timeout(TERMINATE_GRACE, self.child.wait())
                .await
                .is_err()
        {
            self.kill_group(libc::SIGKILL);
            let _ = self.child.start_kill();
            let _ = self.child.wait().await;
        }
        // Retain group ownership until the group is gone so a leader-first
        // exit cannot leave workers behind.
        self.kill_group(libc::SIGKILL);
        self.exited = true;
    }
}

#[async_trait]
impl ProcessLauncher for TokioProcessLauncher {
    async fn launch(&self, spec: LaunchSpec) -> Result<Box<dyn ManagedProcess>, String> {
        let (program, arguments) = spec
            .command
            .split_first()
            .ok_or_else(|| "Serena supervisor command must not be empty".to_string())?;
        let mut command = tokio::process::Command::new(program);
        command
            .args(arguments)
            .envs(&spec.env)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .process_group(0);
        let child = command
            .spawn()
            .map_err(|error| format!("could not spawn Serena for {}: {error}", spec.workspace))?;
        let pgid = child.id().unwrap_or(0) as i32;
        Ok(Box::new(TokioProcess {
            child,
            pgid,
            exited: false,
        }))
    }
}

/// Request-level liveness: a TCP connect is not proof (a hung Serena keeps
/// its listener open), so every probe performs a bounded MCP `initialize`.
#[async_trait]
pub trait LivenessProbe: Send + Sync {
    async fn alive(&self, url: &Url, timeout: Duration, require_success: bool) -> bool;
}

pub struct McpInitializeProbe {
    client: reqwest::Client,
}

impl Default for McpInitializeProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl McpInitializeProbe {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { client }
    }
}

#[async_trait]
impl LivenessProbe for McpInitializeProbe {
    async fn alive(&self, url: &Url, timeout: Duration, require_success: bool) -> bool {
        let response = self
            .client
            .post(url.clone())
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .timeout(timeout)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": {"name": "serena-supervisor", "version": "0.0.1"}
                }
            }))
            .send()
            .await;
        let Ok(response) = response else {
            return false;
        };
        let status = response.status().as_u16();
        if let Some(session_id) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
        {
            // Readiness must not wait for cleanup; bound the DELETE in a
            // background task instead of spending the caller's budget.
            let client = self.client.clone();
            let delete_url = url.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = client
                        .delete(delete_url)
                        .header("mcp-session-id", session_id)
                        .timeout(Duration::from_secs(2))
                        .send()
                        .await;
                });
            }
        }
        if require_success {
            (200..300).contains(&status)
        } else {
            status < 600
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorError {
    Stopped,
    NoPortAvailable,
    Starting,
    Spawn(String),
    NotReady,
}

impl SupervisorError {
    pub fn message(&self) -> String {
        match self {
            SupervisorError::Stopped => "Serena supervisor is stopped".into(),
            SupervisorError::NoPortAvailable => "no free supervisor ports".into(),
            SupervisorError::Starting => "all Serena process slots are starting; retry".into(),
            SupervisorError::Spawn(message) => message.clone(),
            SupervisorError::NotReady => "Serena did not answer MCP initialize".into(),
        }
    }
}

struct Entry {
    process: Box<dyn ManagedProcess>,
    url: Url,
    port: u16,
    last_used: f64,
    last_probe: f64,
    started_at: f64,
    generation: u64,
    /// Calls currently dispatching through this endpoint. Eviction and LRU
    /// recycling skip in-use entries so a port cannot be handed to another
    /// workspace in the middle of a request.
    in_flight: usize,
}

#[derive(Default)]
struct SupervisorState {
    processes: HashMap<String, Entry>,
    reserved_ports: HashSet<u16>,
    starting: usize,
    stopped: bool,
    next_generation: u64,
}

pub struct SerenaSupervisor {
    command: Vec<String>,
    env: std::collections::BTreeMap<String, String>,
    port_base: u16,
    port_span: u16,
    idle_ttl_s: f64,
    ready_timeout_s: Duration,
    liveness_timeout_s: Duration,
    liveness_cache_s: f64,
    max_processes: Option<usize>,
    launcher: Arc<dyn ProcessLauncher>,
    probe: Arc<dyn LivenessProbe>,
    clock: Arc<dyn Clock>,
    state: Arc<Mutex<SupervisorState>>,
    key_locks: StdMutex<HashMap<String, Arc<Mutex<()>>>>,
}

/// Holds a workspace's process slot for the duration of a call. Dropping the
/// lease releases the in-flight count even when the caller is cancelled.
pub struct SerenaLease {
    state: Arc<Mutex<SupervisorState>>,
    key: String,
    generation: u64,
    released: bool,
}

impl SerenaLease {
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

impl Drop for SerenaLease {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        if let Ok(mut state) = self.state.try_lock() {
            if let Some(entry) = state.processes.get_mut(&self.key) {
                if entry.generation == self.generation {
                    entry.in_flight = entry.in_flight.saturating_sub(1);
                }
            }
            return;
        }
        let state = Arc::clone(&self.state);
        let key = self.key.clone();
        let generation = self.generation;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut state = state.lock().await;
                if let Some(entry) = state.processes.get_mut(&key) {
                    if entry.generation == generation {
                        entry.in_flight = entry.in_flight.saturating_sub(1);
                    }
                }
            });
        }
    }
}

/// Owns a starting counter and reserved port until the spawn either publishes
/// an entry or rolls back. Cancellation of `ensure` therefore cannot leak a
/// slot or port.
struct SpawnReservation {
    state: Arc<Mutex<SupervisorState>>,
    port: u16,
    process: Option<Box<dyn ManagedProcess>>,
    active: bool,
}

impl SpawnReservation {
    fn new(state: Arc<Mutex<SupervisorState>>, port: u16) -> Self {
        Self {
            state,
            port,
            process: None,
            active: true,
        }
    }

    async fn rollback(&mut self) {
        if !self.active {
            return;
        }
        if let Some(mut process) = self.process.take() {
            process.terminate().await;
        }
        let mut state = self.state.lock().await;
        state.starting = state.starting.saturating_sub(1);
        state.reserved_ports.remove(&self.port);
        self.active = false;
    }
}

impl Drop for SpawnReservation {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Ok(mut state) = self.state.try_lock() {
            state.starting = state.starting.saturating_sub(1);
            state.reserved_ports.remove(&self.port);
            // Dropping the child closes its process group (TokioProcess).
            self.process.take();
            return;
        }
        let state = Arc::clone(&self.state);
        let port = self.port;
        let process = self.process.take();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Some(mut process) = process {
                    process.terminate().await;
                }
                let mut state = state.lock().await;
                state.starting = state.starting.saturating_sub(1);
                state.reserved_ports.remove(&port);
            });
        }
    }
}

impl SerenaSupervisor {
    pub fn new(
        spec: &SerenaSupervisorSpec,
        launcher: Arc<dyn ProcessLauncher>,
        probe: Arc<dyn LivenessProbe>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, String> {
        if spec.command.is_empty() {
            return Err("Serena supervisor command must not be empty".into());
        }
        let ready_timeout_s = Duration::try_from_secs_f64(spec.ready_timeout_s)
            .map_err(|_| "ready_timeout_s must be a usable duration".to_string())?;
        let liveness_timeout_s = Duration::try_from_secs_f64(spec.liveness_timeout_s)
            .map_err(|_| "liveness_timeout_s must be a usable duration".to_string())?;
        if ready_timeout_s.is_zero() || liveness_timeout_s.is_zero() {
            return Err("readiness/liveness timeouts must be greater than zero".into());
        }
        if spec.ready_timeout_s > crate::registry::MAX_SUPERVISOR_TIMEOUT_S
            || spec.liveness_timeout_s > crate::registry::MAX_SUPERVISOR_TIMEOUT_S
        {
            return Err("readiness/liveness timeouts are impractically large".into());
        }
        Ok(Self {
            command: spec.command.clone(),
            env: spec.env.clone(),
            port_base: spec.port_base,
            port_span: spec.port_span,
            idle_ttl_s: spec.idle_ttl_s,
            ready_timeout_s,
            liveness_timeout_s,
            liveness_cache_s: spec.liveness_cache_s,
            max_processes: spec.max_processes,
            launcher,
            probe,
            clock,
            state: Arc::new(Mutex::new(SupervisorState::default())),
            key_locks: StdMutex::new(HashMap::new()),
        })
    }

    pub fn with_default_runtime(spec: &SerenaSupervisorSpec) -> Result<Self, String> {
        Self::new(
            spec,
            Arc::new(TokioProcessLauncher),
            Arc::new(McpInitializeProbe::new()),
            Arc::new(SystemClock),
        )
    }

    fn key_lock(&self, key: &str) -> Arc<Mutex<()>> {
        let mut locks = self
            .key_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            locks
                .entry(key.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    fn render(&self, workspace: &str, port: u16) -> Vec<String> {
        // Substitute both placeholders in one pass over the original template
        // so a path containing a literal placeholder is never rescanned.
        self.command
            .iter()
            .map(|argument| render_argument(argument, workspace, port))
            .collect()
    }

    fn next_port(
        state: &SupervisorState,
        base: u16,
        span: u16,
        tried: &HashSet<u16>,
    ) -> Option<u16> {
        let used: HashSet<u16> = state
            .processes
            .values()
            .map(|entry| entry.port)
            .chain(state.reserved_ports.iter().copied())
            .chain(tried.iter().copied())
            .collect();
        (0..span)
            .map(|offset| base.saturating_add(offset))
            .find(|port| !used.contains(port))
    }

    async fn wait_ready(&self, url: &Url, process: &mut dyn ManagedProcess) -> bool {
        let Some(deadline) = tokio::time::Instant::now().checked_add(self.ready_timeout_s) else {
            return false;
        };
        while tokio::time::Instant::now() < deadline {
            if process.has_exited() {
                return false;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let probe_timeout = remaining.min(Duration::from_secs(1));
            if self.probe.alive(url, probe_timeout, true).await
                && tokio::time::Instant::now() <= deadline
            {
                return true;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return false;
            }
            tokio::time::sleep(DEFAULT_READY_POLL.min(remaining)).await;
        }
        false
    }

    async fn retire(entry: &mut Entry) {
        entry.process.terminate().await;
    }

    pub async fn ensure(&self, workspace: &str) -> Result<Url, SupervisorError> {
        let key = normalize_path(Path::new(workspace))
            .to_string_lossy()
            .into_owned();
        let lock = self.key_lock(&key);
        let _key_guard = lock.lock().await;

        loop {
            let mut probe: Option<(Url, u64)> = None;
            let mut retire: Option<Entry> = None;
            {
                let mut state = self.state.lock().await;
                if state.stopped {
                    return Err(SupervisorError::Stopped);
                }
                if let Some(entry) = state.processes.get_mut(&key) {
                    if entry.process.has_exited() {
                        if entry.in_flight > 0 {
                            // A caller still owns this endpoint; never recycle
                            // its port underneath the in-flight request.
                            return Err(SupervisorError::Starting);
                        }
                        let entry = state.processes.remove(&key).expect("checked entry");
                        state.reserved_ports.insert(entry.port);
                        retire = Some(entry);
                    } else {
                        let now = self.clock.now();
                        let cold = now - entry.started_at < self.ready_timeout_s.as_secs_f64();
                        if !cold
                            && entry.in_flight == 0
                            && now - entry.last_probe >= self.liveness_cache_s
                        {
                            probe = Some((entry.url.clone(), entry.generation));
                        } else {
                            entry.last_used = now;
                            return Ok(entry.url.clone());
                        }
                    }
                }
            }

            if let Some((url, generation)) = probe {
                // Never probe while holding the global state lock: one hung
                // Serena must not stall every other workspace.
                let alive = self.probe.alive(&url, self.liveness_timeout_s, false).await;
                let mut state = self.state.lock().await;
                let matched = state
                    .processes
                    .get(&key)
                    .is_some_and(|entry| entry.generation == generation);
                if !matched {
                    drop(state);
                    continue;
                }
                let entry = state.processes.get_mut(&key).expect("matched entry");
                entry.last_probe = self.clock.now();
                if alive {
                    entry.last_used = self.clock.now();
                    return Ok(entry.url.clone());
                }
                if entry.in_flight > 0 {
                    // Another caller leased this endpoint while the probe was
                    // running. Never terminate a process under a live lease.
                    entry.last_used = self.clock.now();
                    return Ok(entry.url.clone());
                }
                let entry = state.processes.remove(&key).expect("matched entry");
                state.reserved_ports.insert(entry.port);
                retire = Some(entry);
            }

            if let Some(entry) = retire {
                let _ = spawn_retire(Arc::clone(&self.state), entry).await;
                continue;
            }
            break;
        }

        let mut state = self.state.lock().await;
        let victim = match self.max_processes {
            Some(max) if state.processes.len() + state.starting >= max => {
                let victim_key = state
                    .processes
                    .iter()
                    .filter(|(_, entry)| entry.in_flight == 0)
                    .min_by(|left, right| {
                        left.1
                            .last_used
                            .partial_cmp(&right.1.last_used)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .map(|(key, _)| key.clone());
                match victim_key {
                    Some(victim_key) => state.processes.remove(&victim_key).map(|entry| {
                        // Hold the port until the child has actually exited;
                        // otherwise a concurrent spawn could bind the old
                        // listener's port before it is released.
                        state.reserved_ports.insert(entry.port);
                        (victim_key, entry)
                    }),
                    None => return Err(SupervisorError::Starting),
                }
            }
            _ => None,
        };
        drop(state);

        if let Some((victim_key, victim)) = victim {
            let _ = spawn_retire(Arc::clone(&self.state), victim).await;
            eprintln!("engram-mcp: evicted LRU Serena for {victim_key}");
        }

        let port = {
            let mut state = self.state.lock().await;
            let mut tried = HashSet::new();
            loop {
                let Some(candidate) =
                    Self::next_port(&state, self.port_base, self.port_span, &tried)
                else {
                    return Err(SupervisorError::NoPortAvailable);
                };
                // Prove the port is free before spawning; otherwise an
                // unrelated listener could answer our readiness probe and be
                // mistaken for the process we just launched.
                match std::net::TcpListener::bind(("127.0.0.1", candidate)) {
                    Ok(listener) => {
                        drop(listener);
                        state.reserved_ports.insert(candidate);
                        state.starting += 1;
                        break candidate;
                    }
                    Err(_) => {
                        // A failed bind proves the port is occupied right now,
                        // but it must not stay reserved after the check.
                        tried.insert(candidate);
                    }
                }
            }
        };

        let mut reservation = SpawnReservation::new(Arc::clone(&self.state), port);
        let command = self.render(&key, port);
        match self
            .launcher
            .launch(LaunchSpec {
                workspace: key.clone(),
                port,
                command,
                env: self.env.clone(),
            })
            .await
        {
            Ok(process) => reservation.process = Some(process),
            Err(message) => {
                reservation.rollback().await;
                return Err(SupervisorError::Spawn(message));
            }
        }

        let url = Url::parse(&format!("http://127.0.0.1:{port}/mcp"))
            .map_err(|error| SupervisorError::Spawn(error.to_string()))?;
        if !self
            .wait_ready(
                &url,
                reservation
                    .process
                    .as_deref_mut()
                    .expect("launched process"),
            )
            .await
        {
            reservation.rollback().await;
            return Err(SupervisorError::NotReady);
        }

        let process = reservation.process.take().expect("launched process");
        let now = self.clock.now();
        let mut state = self.state.lock().await;
        if state.stopped {
            drop(state);
            reservation.process = Some(process);
            reservation.rollback().await;
            return Err(SupervisorError::Stopped);
        }
        state.starting = state.starting.saturating_sub(1);
        state.reserved_ports.remove(&port);
        state.next_generation += 1;
        let generation = state.next_generation;
        state.processes.insert(
            key.clone(),
            Entry {
                process,
                url: url.clone(),
                port,
                last_used: now,
                last_probe: now,
                started_at: now,
                generation,
                in_flight: 0,
            },
        );
        reservation.active = false;
        eprintln!("engram-mcp: started Serena for {key} on {port}");
        Ok(url)
    }

    /// Ensure a workspace and pin its endpoint for one in-flight call.
    pub async fn lease(&self, workspace: &str) -> Result<(Url, SerenaLease), SupervisorError> {
        let key = normalize_path(Path::new(workspace))
            .to_string_lossy()
            .into_owned();
        for _ in 0..2 {
            // The ensure call only guarantees a live process exists. Read the
            // URL from the exact entry we increment so an evict/respawn
            // between the two locks cannot return a stale endpoint.
            let _ = self.ensure(workspace).await?;
            let mut state = self.state.lock().await;
            if let Some(entry) = state.processes.get_mut(&key) {
                entry.in_flight += 1;
                let url = entry.url.clone();
                let lease = SerenaLease {
                    state: Arc::clone(&self.state),
                    key: key.clone(),
                    generation: entry.generation,
                    released: false,
                };
                return Ok((url, lease));
            }
        }
        Err(SupervisorError::Starting)
    }

    /// Recycle a workspace process. `Ok(false)` means there was nothing to
    /// recycle; `Err(Starting)` means a live lease still owns the endpoint and
    /// the caller must retry rather than reuse an unproven process.
    pub async fn recycle_checked(&self, workspace: &str) -> Result<bool, SupervisorError> {
        let key = normalize_path(Path::new(workspace))
            .to_string_lossy()
            .into_owned();
        let lock = self.key_lock(&key);
        let _key_guard = lock.lock().await;
        let entry = {
            let mut state = self.state.lock().await;
            let in_flight = state
                .processes
                .get(&key)
                .map(|entry| entry.in_flight)
                .unwrap_or(0);
            if in_flight > 0 {
                return Err(SupervisorError::Starting);
            }
            state.processes.remove(&key).inspect(|entry| {
                state.reserved_ports.insert(entry.port);
            })
        };
        match entry {
            Some(entry) => {
                let _ = spawn_retire(Arc::clone(&self.state), entry).await;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    pub async fn recycle(&self, workspace: &str) -> bool {
        matches!(self.recycle_checked(workspace).await, Ok(true))
    }

    pub async fn endpoint(&self, workspace: &str) -> Option<Url> {
        let key = normalize_path(Path::new(workspace))
            .to_string_lossy()
            .into_owned();
        let mut state = self.state.lock().await;
        let entry = state.processes.get_mut(&key)?;
        if entry.process.has_exited() {
            return None;
        }
        Some(entry.url.clone())
    }

    /// Current live runtime generation without spawning a process. Returns
    /// `None` when no process exists or the supervised process has exited.
    /// Used by the freshness layer to detect a recycle/respawn on admission.
    pub async fn generation(&self, workspace: &str) -> Option<u64> {
        let key = normalize_path(Path::new(workspace))
            .to_string_lossy()
            .into_owned();
        let mut state = self.state.lock().await;
        let entry = state.processes.get_mut(&key)?;
        if entry.process.has_exited() {
            return None;
        }
        Some(entry.generation)
    }

    pub async fn evict_idle(&self) -> Vec<String> {
        let now = self.clock.now();
        let stale: Vec<(String, Entry)> = {
            let mut state = self.state.lock().await;
            let stale_keys: Vec<String> = state
                .processes
                .iter()
                .filter(|(_, entry)| {
                    entry.in_flight == 0 && now - entry.last_used >= self.idle_ttl_s
                })
                .map(|(key, _)| key.clone())
                .collect();
            stale_keys
                .into_iter()
                .filter_map(|key| {
                    state.processes.remove(&key).map(|entry| {
                        state.reserved_ports.insert(entry.port);
                        (key, entry)
                    })
                })
                .collect()
        };
        let keys = stale.iter().map(|(key, _)| key.clone()).collect();
        for (key, entry) in stale {
            let _ = spawn_retire(Arc::clone(&self.state), entry).await;
            eprintln!("engram-mcp: evicted idle Serena for {key}");
        }
        keys
    }

    pub async fn process_count(&self) -> usize {
        self.state.lock().await.processes.len()
    }

    pub async fn stop(&self) {
        let entries: Vec<Entry> = {
            let mut state = self.state.lock().await;
            state.stopped = true;
            state.processes.drain().map(|(_, entry)| entry).collect()
        };
        for mut entry in entries {
            Self::retire(&mut entry).await;
        }
    }
}

fn spawn_retire(
    state: Arc<Mutex<SupervisorState>>,
    mut entry: Entry,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let port = entry.port;
        entry.process.terminate().await;
        state.lock().await.reserved_ports.remove(&port);
    })
}

fn command_is_project_bound(command: &[String]) -> bool {
    command.iter().enumerate().any(|(index, argument)| {
        argument == "--project" && command.get(index + 1).map(String::as_str) == Some("{workspace}")
            || argument == "--project={workspace}"
    })
}

fn render_argument(argument: &str, workspace: &str, port: u16) -> String {
    let mut rendered = String::with_capacity(argument.len());
    let mut rest = argument;
    while let Some(index) = rest.find('{') {
        rendered.push_str(&rest[..index]);
        let candidate = &rest[index..];
        if let Some(tail) = candidate.strip_prefix("{workspace}") {
            rendered.push_str(workspace);
            rest = tail;
        } else if let Some(tail) = candidate.strip_prefix("{port}") {
            rendered.push_str(&port.to_string());
            rest = tail;
        } else {
            rendered.push('{');
            rest = &candidate[1..];
        }
    }
    rendered.push_str(rest);
    rendered
}

static REQUEST_SEQUENCE: AtomicU64 = AtomicU64::new(10);

fn next_request_id() -> u64 {
    REQUEST_SEQUENCE.fetch_add(1, Ordering::Relaxed)
}

struct UpstreamSession {
    id: Option<String>,
    protocol_version: String,
    _cleanup: Option<SessionCleanup>,
}

/// Owns the upstream DELETE as soon as initialize allocates a session, so a
/// failed notification or a cancelled caller cannot leak the upstream session.
struct SessionCleanup {
    client: reqwest::Client,
    url: Url,
    id: String,
    /// Keeps the endpoint pinned until the deferred DELETE finishes.
    lease: Option<SerenaLease>,
}

impl Drop for SessionCleanup {
    fn drop(&mut self) {
        let client = self.client.clone();
        let url = self.url.clone();
        let id = self.id.clone();
        let lease = self.lease.take();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = client
                    .delete(url)
                    .header("mcp-session-id", id)
                    .timeout(Duration::from_secs(2))
                    .send()
                    .await;
                // The lease drops only after the DELETE completes so the
                // supervisor cannot recycle the endpoint mid-cleanup.
                drop(lease);
            });
        }
    }
}

struct UpstreamFailure {
    message: String,
    /// The request may have reached Serena before this failure.
    dispatched: bool,
}

impl UpstreamFailure {
    fn before_dispatch(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            dispatched: false,
        }
    }

    fn dispatched(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            dispatched: true,
        }
    }
}

/// Fences a dispatched write when its future is cancelled or the response is
/// not reconciled. Dropping the guard clears readiness so the next call cannot
/// serve a result under an old epoch.
struct WriteDispatchFence<'a> {
    runtime: &'a WorkspaceRuntime,
    settled: bool,
}

impl Drop for WriteDispatchFence<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.runtime.dispatch_unknown();
        }
    }
}

/// Clears readiness if the task is cancelled while the readiness proof is in
/// flight. `ensure_ready` marks the epoch proven before the probe answers, so
/// without this a cancelled probe would leave the workspace Ready unproven.
struct ReadinessFence<'a> {
    runtime: &'a WorkspaceRuntime,
    committed: bool,
}

impl Drop for ReadinessFence<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.runtime.mark_flushing();
        }
    }
}

enum UpstreamResponse {
    Ok(Value),
    NoActiveProject(Value),
    SessionLost(String),
    /// Transport/server failure; the request may have reached Serena.
    Failed(String),
    /// A definite JSON-RPC/tool error. Never retried or reported as an
    /// unknown outcome, even for writes.
    FailedDefinitive(String),
}

/// One adapter per Serena backend. The gateway dispatches by workspace, and
/// each workspace gets its own supervised Serena endpoint.
pub struct SerenaWorkspaceAdapter {
    supervisor: Arc<SerenaSupervisor>,
    authorizer: Arc<SerenaWorkspaceAuthorizer>,
    catalog_workspace: String,
    activation_required: bool,
    client: reqwest::Client,
    timeout: Duration,
    tools: Mutex<Option<Vec<Value>>>,
    activation_locks: StdMutex<HashMap<String, Arc<Mutex<()>>>>,
    freshness: WorkspaceRuntimeConfig,
    freshness_enabled: bool,
    freshness_probe: Arc<dyn WorktreeProbe>,
    readiness_symbol: Option<String>,
    readiness_file: Option<String>,
    readiness_timeout: Duration,
    runtimes: Arc<StdMutex<HashMap<String, Arc<WorkspaceRuntime>>>>,
    generations: Arc<StdMutex<HashMap<String, u64>>>,
}

impl SerenaWorkspaceAdapter {
    pub fn from_spec(spec: &SerenaSupervisorSpec, timeout_seconds: f64) -> Result<Self, String> {
        let supervisor = SerenaSupervisor::with_default_runtime(spec)?;
        Self::with_supervisor(spec, Arc::new(supervisor), timeout_seconds)
    }

    pub fn with_supervisor(
        spec: &SerenaSupervisorSpec,
        supervisor: Arc<SerenaSupervisor>,
        timeout_seconds: f64,
    ) -> Result<Self, String> {
        Self::with_supervisor_and_state(
            spec,
            supervisor,
            timeout_seconds,
            Arc::new(StdMutex::new(HashMap::new())),
            Arc::new(StdMutex::new(HashMap::new())),
        )
    }

    /// Build an adapter sharing one process-wide freshness registry. Multiple
    /// project routes that resolve to the same Serena deployment must share
    /// epoch/barrier state, or each would drain the same spool event.
    pub fn with_supervisor_and_state(
        spec: &SerenaSupervisorSpec,
        supervisor: Arc<SerenaSupervisor>,
        timeout_seconds: f64,
        runtimes: Arc<StdMutex<HashMap<String, Arc<WorkspaceRuntime>>>>,
        generations: Arc<StdMutex<HashMap<String, u64>>>,
    ) -> Result<Self, String> {
        let authorizer = Arc::new(SerenaWorkspaceAuthorizer::new(&spec.allowed_roots)?);
        let catalog_workspace = authorizer
            .catalog_workspace()
            .ok_or_else(|| "Serena supervisor requires at least one allowed root".to_string())?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs_f64(timeout_seconds))
            .build()
            .map_err(|error| format!("cannot build Serena HTTP client: {error}"))?;
        if spec.freshness.barrier_dir.is_some() && spec.freshness.spool_dir.is_none() {
            return Err("Serena barrier_dir requires invalidation_spool_dir".into());
        }
        if spec.freshness.spool_dir.is_none()
            && (spec.freshness.readiness_symbol.is_some()
                || spec.freshness.readiness_file.is_some())
        {
            return Err(
                "Serena readiness_symbol/readiness_file require invalidation_spool_dir".into(),
            );
        }
        let freshness_enabled = spec.freshness.spool_dir.is_some();
        if freshness_enabled
            && spec.freshness.readiness_symbol.is_none()
            && spec.freshness.readiness_file.is_none()
        {
            return Err("Serena invalidation requires readiness_symbol or readiness_file".into());
        }
        let freshness = WorkspaceRuntimeConfig {
            settle_s: spec.freshness.settle_s,
            // A recycle may wait for the supervised child to exit and a cold
            // spawn may wait up to ready_timeout_s. A smaller activation
            // deadline would cancel every cold start and livelock the next
            // call on the same recycle.
            // Keep a settle-probe margin on top of the spawn budget too, so a
            // spawn that uses its full deadline still reaches the settle CAS.
            activation_deadline_s: spec.freshness.activation_deadline_s.max(
                spec.ready_timeout_s
                    + TERMINATE_GRACE.as_secs_f64()
                    + spec.freshness.settle_s
                    + 5.0,
            ),
            queue_timeout_s: spec.freshness.queue_timeout_s,
            barrier_timeout_s: spec.freshness.barrier_timeout_s,
            barrier_dir: spec.freshness.barrier_dir.as_deref().map(expand_home),
            spool_dir: spec.freshness.spool_dir.as_deref().map(expand_home),
        };
        let adapter = Self {
            supervisor,
            authorizer,
            catalog_workspace,
            activation_required: !command_is_project_bound(&spec.command),
            client,
            timeout: Duration::from_secs_f64(timeout_seconds),
            tools: Mutex::new(None),
            activation_locks: StdMutex::new(HashMap::new()),
            freshness,
            freshness_enabled,
            freshness_probe: Arc::new(GitWorktreeProbe),
            readiness_symbol: spec.freshness.readiness_symbol.clone(),
            readiness_file: spec.freshness.readiness_file.clone(),
            readiness_timeout: Duration::try_from_secs_f64(spec.freshness.readiness_timeout_s)
                .unwrap_or(Duration::from_secs(120)),
            runtimes,
            generations,
        };
        adapter.drain_spool_on_startup();
        Ok(adapter)
    }

    fn runtime_for(&self, workspace: &str) -> Arc<WorkspaceRuntime> {
        let mut runtimes = self
            .runtimes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(runtimes.entry(workspace.to_string()).or_insert_with(|| {
            Arc::new(WorkspaceRuntime::new(
                workspace,
                Arc::clone(&self.freshness_probe),
                self.freshness.clone(),
            ))
        }))
    }

    fn drain_spool_on_startup(&self) {
        let Some(directory) = &self.freshness.spool_dir else {
            return;
        };
        let roots = self.authorizer.roots().to_vec();
        let applied = drain_spool_for_authorized(directory, &roots, &mut |workspace| {
            self.runtime_for(workspace)
        });
        if applied > 0 {
            eprintln!("engram-mcp: drained {applied} startup Serena invalidation event(s)");
        }
    }

    /// Reconcile a supervisor recycle/respawn with this workspace's runtime
    /// generation so a lost upstream clears readiness before serving.
    async fn reconcile_generation(
        &self,
        runtime: &WorkspaceRuntime,
        workspace: &str,
    ) -> Result<(), BackendError> {
        let current = self.supervisor.generation(workspace).await;
        let mut generations = self
            .generations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = generations.get(workspace).copied();
        match current {
            Some(generation) => {
                if previous.is_some_and(|previous| previous != generation) {
                    runtime.runtime_lost();
                }
                generations.insert(workspace.to_string(), generation);
            }
            None => {
                if previous.is_some() {
                    // The supervised process exited since the last admission.
                    // Keep the last generation so a concurrent admission that
                    // pins a replacement still observes the change and aborts.
                    runtime.runtime_lost();
                } else {
                    generations.remove(workspace);
                }
            }
        }
        Ok(())
    }

    async fn remember_generation(&self, workspace: &str) {
        let current = self.supervisor.generation(workspace).await;
        let mut generations = self
            .generations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match current {
            Some(generation) => {
                generations.insert(workspace.to_string(), generation);
            }
            None => {
                generations.remove(workspace);
            }
        }
    }

    /// A lease that resolves to a different process generation means the
    /// supervisor recycled the upstream mid-call. Clear readiness immediately
    /// so the post-call settle never returns a result from an unproven runtime.
    fn observe_generation(
        &self,
        runtime: &WorkspaceRuntime,
        workspace: &str,
        generation: u64,
    ) -> bool {
        let previous = self
            .generations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(workspace.to_string(), generation);
        if previous.is_some_and(|previous| previous != generation) {
            runtime.runtime_lost();
            return true;
        }
        false
    }

    async fn prepare_workspace(
        &self,
        runtime: &WorkspaceRuntime,
        workspace: &str,
    ) -> Result<(), String> {
        let recycled = self
            .supervisor
            .recycle_checked(workspace)
            .await
            .map_err(|error| error.message())?;
        if recycled {
            runtime.runtime_lost();
        }
        let (_url, _lease) = self
            .supervisor
            .lease(workspace)
            .await
            .map_err(|error| error.message())?;
        if self.freshness.settle_s > 0.0 {
            let settle = Duration::try_from_secs_f64(self.freshness.settle_s)
                .map_err(|_| "settle_s is not a representable duration".to_string())?;
            tokio::time::sleep(settle).await;
        }
        self.remember_generation(workspace).await;
        Ok(())
    }

    fn readiness_result_present(result: &Value) -> bool {
        let text = result_message(result);
        let text = text.trim();
        !text.is_empty() && !matches!(text, "[]" | "{}" | "null")
    }

    async fn readiness_call(
        &self,
        url: &Url,
        workspace: &str,
        lease: Option<SerenaLease>,
    ) -> Result<(), UpstreamFailure> {
        let (name, arguments) = if let Some(symbol) = &self.readiness_symbol {
            (
                "find_symbol",
                json!({"name_path_pattern": symbol, "depth": 0}),
            )
        } else if let Some(file) = &self.readiness_file {
            ("get_symbols_overview", json!({"relative_path": file}))
        } else {
            return Ok(());
        };
        match self
            .call_once_with_timeout(
                url,
                workspace,
                name,
                arguments,
                self.activation_required,
                self.readiness_timeout,
                lease,
            )
            .await?
        {
            UpstreamResponse::Ok(result)
                if result.get("isError").and_then(Value::as_bool) != Some(true)
                    && Self::readiness_result_present(&result) =>
            {
                Ok(())
            }
            UpstreamResponse::Ok(result) => Err(UpstreamFailure::before_dispatch(format!(
                "{name} readiness probe failed or returned no symbols: {}",
                result_message(&result)
            ))),
            UpstreamResponse::NoActiveProject(result) => {
                Err(UpstreamFailure::before_dispatch(format!(
                    "{name} readiness probe had no active project: {}",
                    result_message(&result)
                )))
            }
            UpstreamResponse::SessionLost(message)
            | UpstreamResponse::Failed(message)
            | UpstreamResponse::FailedDefinitive(message) => {
                Err(UpstreamFailure::before_dispatch(message))
            }
        }
    }

    pub fn authorizer(&self) -> Arc<SerenaWorkspaceAuthorizer> {
        Arc::clone(&self.authorizer)
    }

    pub fn supervisor(&self) -> Arc<SerenaSupervisor> {
        Arc::clone(&self.supervisor)
    }

    pub fn activation_required(&self) -> bool {
        self.activation_required
    }

    fn activation_lock(&self, workspace: &str) -> Arc<Mutex<()>> {
        let mut locks = self
            .activation_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            locks
                .entry(workspace.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    fn headers(&self, session: Option<&UpstreamSession>) -> reqwest::header::HeaderMap {
        use reqwest::header::{HeaderName, HeaderValue, ACCEPT, CONTENT_TYPE};
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        if let Some(session) = session {
            if let Some(id) = session.id.as_deref().filter(|id| !id.is_empty()) {
                if let Ok(value) = HeaderValue::from_str(id) {
                    headers.insert(HeaderName::from_static("mcp-session-id"), value);
                }
            }
            if let Ok(value) = HeaderValue::from_str(&session.protocol_version) {
                headers.insert(HeaderName::from_static("mcp-protocol-version"), value);
            }
        }
        headers
    }

    async fn post(
        &self,
        url: &Url,
        payload: &Value,
        session: Option<&UpstreamSession>,
        dispatched_on_failure: bool,
        timeout: Duration,
    ) -> Result<(reqwest::StatusCode, reqwest::header::HeaderMap, Vec<u8>), UpstreamFailure> {
        let failure = |message: String| {
            if dispatched_on_failure {
                UpstreamFailure::dispatched(message)
            } else {
                UpstreamFailure::before_dispatch(message)
            }
        };
        let response = self
            .client
            .post(url.clone())
            .headers(self.headers(session))
            .timeout(timeout)
            .json(payload)
            .send()
            .await
            .map_err(|error| {
                failure(format!(
                    "Serena HTTP transport failed: {}",
                    error.without_url()
                ))
            })?;
        let status = response.status();
        let headers = response.headers().clone();
        let body = response
            .bytes()
            .await
            .map_err(|error| failure(format!("Serena response read failed: {error}")))?
            .to_vec();
        Ok((status, headers, body))
    }

    async fn open(
        &self,
        url: &Url,
        mut lease: Option<SerenaLease>,
        timeout: Duration,
    ) -> Result<(UpstreamSession, Option<SerenaLease>), UpstreamFailure> {
        let response = self
            .post(
                url,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": {},
                        "clientInfo": {"name": "engram-supervisor", "version": "0.0.1"}
                    }
                }),
                None,
                false,
                timeout,
            )
            .await?;
        if !response.0.is_success() {
            return Err(UpstreamFailure::before_dispatch(format!(
                "Serena initialize failed with HTTP {}",
                response.0.as_u16()
            )));
        }
        let session_id = header_value(&response.1, "mcp-session-id");
        let cleanup = session_id.as_ref().map(|id| SessionCleanup {
            client: self.client.clone(),
            url: url.clone(),
            id: id.clone(),
            lease: lease.take(),
        });
        let mut session = UpstreamSession {
            id: session_id,
            protocol_version: "2024-11-05".into(),
            _cleanup: cleanup,
        };
        let body = parse_rpc(&response.2, 1, "initialize")?;
        if let Some(version) = body.get("protocolVersion").and_then(Value::as_str) {
            session.protocol_version = version.to_string();
        }
        let notification = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        let (status, _, _) = self
            .post(url, &notification, Some(&session), false, timeout)
            .await?;
        if !status.is_success() {
            return Err(UpstreamFailure::before_dispatch(format!(
                "Serena initialized notification failed with HTTP {}",
                status.as_u16()
            )));
        }
        Ok((session, lease))
    }

    async fn serena_session_id(
        &self,
        url: &Url,
        session: &UpstreamSession,
        timeout: Duration,
    ) -> Option<String> {
        let call = json!({
            "jsonrpc": "2.0",
            "id": next_request_id(),
            "method": "tools/call",
            "params": {"name": "initial_instructions", "arguments": {}}
        });
        let Ok((status, _, body)) = self.post(url, &call, Some(session), false, timeout).await
        else {
            return None;
        };
        if !status.is_success() {
            return None;
        }
        let text = result_text(&body);
        parse_serena_session_id(&text)
    }

    async fn activate(
        &self,
        url: &Url,
        session: &UpstreamSession,
        workspace: &str,
        serena_session_id: Option<String>,
        timeout: Duration,
    ) -> Result<(), UpstreamFailure> {
        let mut arguments = json!({"project": workspace});
        if let Some(serena_session_id) = serena_session_id {
            arguments["session"] = json!(serena_session_id);
        }
        let call_id = next_request_id();
        let call = json!({
            "jsonrpc": "2.0",
            "id": call_id,
            "method": "tools/call",
            "params": {"name": "activate_project", "arguments": arguments}
        });
        let (status, _, body) = self.post(url, &call, Some(session), false, timeout).await?;
        if !status.is_success() {
            return Err(UpstreamFailure::before_dispatch(format!(
                "activate_project failed with HTTP {}",
                status.as_u16()
            )));
        }
        let parsed = parse_rpc(&body, call_id, "activate_project")?;
        if parsed.get("isError").and_then(Value::as_bool) == Some(true) {
            return Err(UpstreamFailure::before_dispatch(format!(
                "activate_project failed: {}",
                result_message(&parsed)
            )));
        }
        Ok(())
    }

    async fn readiness_for_workspace(
        &self,
        runtime: &WorkspaceRuntime,
        workspace: &str,
    ) -> Result<(), UpstreamFailure> {
        let (url, lease) = self
            .supervisor
            .lease(workspace)
            .await
            .map_err(|error| UpstreamFailure::before_dispatch(error.message()))?;
        if self.observe_generation(runtime, workspace, lease.generation()) {
            return Err(UpstreamFailure::before_dispatch(
                "Serena process was replaced during the readiness probe",
            ));
        }
        self.readiness_call(&url, workspace, Some(lease)).await
    }

    async fn call_once(
        &self,
        url: &Url,
        workspace: &str,
        name: &str,
        arguments: Value,
        activate: bool,
        lease: SerenaLease,
    ) -> Result<UpstreamResponse, UpstreamFailure> {
        self.call_once_with_timeout(
            url,
            workspace,
            name,
            arguments,
            activate,
            self.timeout,
            Some(lease),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_once_with_timeout(
        &self,
        url: &Url,
        workspace: &str,
        name: &str,
        arguments: Value,
        activate: bool,
        timeout: Duration,
        lease: Option<SerenaLease>,
    ) -> Result<UpstreamResponse, UpstreamFailure> {
        let (session, _fallback_lease) = self.open(url, lease, timeout).await?;
        let outcome = async {
            if activate {
                let serena_session_id = self.serena_session_id(url, &session, timeout).await;
                self.activate(url, &session, workspace, serena_session_id, timeout)
                    .await?;
            }
            let call_id = next_request_id();
            let call = json!({
                "jsonrpc": "2.0",
                "id": call_id,
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            });
            let (status, _, body) = self.post(url, &call, Some(&session), true, timeout).await?;
            if !status.is_success() {
                if is_session_loss(status.as_u16(), &body) {
                    return Ok(UpstreamResponse::SessionLost(format!(
                        "Serena session lost (HTTP {})",
                        status.as_u16()
                    )));
                }
                let code = status.as_u16();
                let message = format!("Serena returned HTTP {code}");
                if matches!(code, 408 | 425 | 429) {
                    // These statuses reject before executing the tool, so a
                    // retry is safe for writes and must not be reported as an
                    // unknown outcome.
                    return Err(UpstreamFailure::before_dispatch(message));
                }
                return Ok(if status.is_server_error() {
                    UpstreamResponse::Failed(message)
                } else {
                    UpstreamResponse::FailedDefinitive(message)
                });
            }
            let result = match parse_rpc(&body, call_id, name) {
                Ok(result) => result,
                Err(failure) => {
                    return if failure.message.contains("JSON-RPC error") {
                        Ok(UpstreamResponse::FailedDefinitive(failure.message))
                    } else {
                        Ok(UpstreamResponse::Failed(failure.message))
                    }
                }
            };
            if result.get("isError").and_then(Value::as_bool) == Some(true)
                && result_message(&result).contains("No active project")
            {
                return Ok(UpstreamResponse::NoActiveProject(result));
            }
            Ok(UpstreamResponse::Ok(result))
        }
        .await;
        outcome
    }

    async fn call_tool_scoped(
        &self,
        workspace: &str,
        name: &str,
        arguments: Value,
    ) -> Result<Value, BackendError> {
        if name == "activate_project" {
            return Ok(intercept_activate_project(workspace));
        }
        let read_only = is_serena_read_only_tool(name);
        if !self.freshness_enabled {
            // Python only probes/epoch-fences when invalidation is configured.
            // Unconfigured #286 deployments keep their historical behavior.
            return self
                .forward_scoped(None, workspace, name, arguments, read_only)
                .await;
        }
        let runtime = self.runtime_for(workspace);
        self.reconcile_generation(&runtime, workspace).await?;
        let drain_runtime = Arc::clone(&runtime);
        match tokio::task::spawn_blocking(move || drain_runtime.drain_spool()).await {
            Ok(Ok(_)) => {}
            Ok(Err(message)) => {
                return Err(BackendError::transient(message).typed(
                    TypedError::flushing()
                        .in_workspace(workspace.to_string())
                        .with_epoch(runtime.epoch()),
                ));
            }
            Err(_) => {
                return Err(
                    BackendError::transient("Serena invalidation spool drain task failed").typed(
                        TypedError::flushing()
                            .in_workspace(workspace.to_string())
                            .with_epoch(runtime.epoch()),
                    ),
                );
            }
        }

        let mut admission = runtime.admit().await.map_err(busy_to_backend)?;
        if runtime.needs_refresh(&admission) {
            let prepare = self.prepare_workspace(&runtime, workspace);
            runtime
                .ensure_ready(&mut admission, prepare)
                .await
                .map_err(busy_to_backend)?;
            if self.readiness_symbol.is_some() || self.readiness_file.is_some() {
                let mut readiness_fence = ReadinessFence {
                    runtime: &runtime,
                    committed: false,
                };
                let readiness = tokio::time::timeout(
                    self.readiness_timeout,
                    self.readiness_for_workspace(&runtime, workspace),
                )
                .await;
                match readiness {
                    Ok(Ok(())) => {
                        runtime.reconfirm(&admission).map_err(busy_to_backend)?;
                        readiness_fence.committed = true;
                    }
                    Ok(Err(error)) => {
                        runtime.mark_flushing();
                        return Err(BackendError::transient(error.message).typed(
                            TypedError::flushing()
                                .in_workspace(workspace.to_string())
                                .with_epoch(runtime.epoch()),
                        ));
                    }
                    Err(_) => {
                        runtime.mark_flushing();
                        return Err(BackendError::transient(format!(
                            "Serena readiness probe timed out for {workspace}"
                        ))
                        .typed(
                            TypedError::flushing()
                                .in_workspace(workspace.to_string())
                                .with_epoch(runtime.epoch()),
                        ));
                    }
                }
            }
        } else {
            runtime
                .check_reconciled(&admission)
                .map_err(busy_to_backend)?;
        }

        // Pin the proven process for the whole dispatch. Without this lease a
        // process exit between readiness and forward could let the write land
        // on a replacement that was never readiness-proven.
        let (_pinned_url, pinned_lease) =
            self.supervisor.lease(workspace).await.map_err(|error| {
                BackendError::transient(format!(
                    "could not pin Serena for {workspace}: {}",
                    error.message()
                ))
                .typed(
                    TypedError::flushing()
                        .in_workspace(workspace.to_string())
                        .with_epoch(runtime.epoch()),
                )
            })?;
        if self.observe_generation(&runtime, workspace, pinned_lease.generation()) {
            return Err(busy_to_backend(WorkspaceBusy::flushing(
                workspace,
                Some(runtime.epoch()),
            )));
        }

        // A write holds the shared git barrier across dispatch. Git hooks hold
        // the exclusive side, so a checkout cannot start between the freshness
        // recheck and the write.
        let barrier = if read_only {
            None
        } else {
            Some(
                runtime
                    .acquire_write_barrier(&mut admission)
                    .await
                    .map_err(busy_to_backend)?,
            )
        };
        let mut write_fence = (!read_only).then(|| WriteDispatchFence {
            runtime: &runtime,
            settled: false,
        });
        let outcome = self
            .forward_scoped(Some(&runtime), workspace, name, arguments, read_only)
            .await;
        drop(barrier);

        match outcome {
            Ok(value) => {
                runtime
                    .finish(&admission, read_only)
                    .await
                    .map_err(busy_to_backend)?;
                if let Some(fence) = &mut write_fence {
                    fence.settled = true;
                }
                Ok(value)
            }
            // A definite/uncertain upstream failure propagates as-is; Python
            // does not run the settle proof after a raised forward.
            Err(error) => Err(error),
        }
    }

    async fn forward_scoped(
        &self,
        runtime: Option<&WorkspaceRuntime>,
        workspace: &str,
        name: &str,
        arguments: Value,
        read_only: bool,
    ) -> Result<Value, BackendError> {
        // Project-agnostic tools name their target in their own arguments and
        // never need the process's active project (Python forwards them
        // untouched).
        let project_agnostic = matches!(name, "query_project" | "list_queryable_projects");
        let mut attempts = 0;
        loop {
            attempts += 1;
            // Re-lease for every attempt: a retry must resolve the current
            // endpoint for this workspace, never reuse a URL whose process
            // exited and whose port may now belong to another workspace.
            let (url, lease) = match self.supervisor.lease(workspace).await {
                Ok(leased) => leased,
                Err(error) => {
                    let retryable = !matches!(error, SupervisorError::Stopped);
                    if attempts < 2 && retryable {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        continue;
                    }
                    return Err(BackendError::transient(format!(
                        "could not start Serena for {workspace}: {}",
                        error.message()
                    ))
                    .typed(TypedError::flushing().in_workspace(workspace.to_string())));
                }
            };
            if let Some(runtime) = runtime {
                if self.observe_generation(runtime, workspace, lease.generation()) {
                    // The supervisor replaced the process after admission.
                    // Never dispatch against an unproven generation; the next
                    // call refreshes and re-proves it.
                    return Err(busy_to_backend(WorkspaceBusy::flushing(
                        workspace,
                        Some(runtime.epoch()),
                    )));
                }
            }
            let outcome = if self.activation_required && !project_agnostic {
                let lock = self.activation_lock(workspace);
                let _guard = lock.lock().await;
                self.call_once(&url, workspace, name, arguments.clone(), true, lease)
                    .await
            } else {
                self.call_once(&url, workspace, name, arguments.clone(), false, lease)
                    .await
            };

            let failure = match outcome {
                Ok(UpstreamResponse::Ok(result)) => return Ok(result),
                // "No active project" is a definite non-execution: retry any
                // tool once (the next attempt reopens and re-activates when
                // the process is not pinned), then relay Serena's tool error.
                Ok(UpstreamResponse::NoActiveProject(_result)) if attempts < 2 => {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                }
                Ok(UpstreamResponse::NoActiveProject(result)) => return Ok(result),
                Ok(UpstreamResponse::SessionLost(_message)) if attempts < 2 && read_only => {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                }
                Ok(UpstreamResponse::SessionLost(message)) => {
                    return Err(uncertain_or_transient(read_only, workspace, message))
                }
                Ok(UpstreamResponse::FailedDefinitive(message)) => {
                    return Err(BackendError::permanent(message))
                }
                Ok(UpstreamResponse::Failed(message)) => UpstreamFailure::dispatched(message),
                Err(failure) => failure,
            };

            // A failure before dispatch (spawn/open/activate) is always safe to
            // retry once: nothing reached the tool. A dispatched failure is
            // only replayed for read-only tools.
            if attempts < 2 && (!failure.dispatched || read_only) {
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
            return Err(if failure.dispatched {
                uncertain_or_transient(read_only, workspace, failure.message)
            } else {
                // Nothing reached Serena; a write is safe to retry later and
                // must not be reported as an unknown outcome.
                BackendError::transient(failure.message)
            });
        }
    }

    async fn fetch_tools(&self, url: &Url, lease: SerenaLease) -> Result<Vec<Value>, BackendError> {
        let (session, _fallback_lease) =
            self.open(url, Some(lease), self.timeout)
                .await
                .map_err(|failure| {
                    BackendError::transient(format!(
                        "Serena tools/list session failed: {}",
                        failure.message
                    ))
                })?;
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            pages += 1;
            if pages > 100 {
                return Err(BackendError::permanent(
                    "Serena tools/list exceeded the pagination limit",
                ));
            }
            let params = cursor
                .as_ref()
                .map(|cursor| json!({"cursor": cursor}))
                .unwrap_or_else(|| json!({}));
            let request_id = next_request_id();
            let request = json!({
                "jsonrpc": "2.0",
                "id": request_id,
                "method": "tools/list",
                "params": params
            });
            let response = self
                .post(url, &request, Some(&session), false, self.timeout)
                .await;
            let (status, _, body) = match response {
                Ok(response) => response,
                Err(failure) => {
                    return Err(BackendError::transient(format!(
                        "Serena tools/list failed: {}",
                        failure.message
                    )));
                }
            };
            if !status.is_success() {
                return Err(BackendError::transient(format!(
                    "Serena tools/list returned HTTP {}",
                    status.as_u16()
                )));
            }
            let result = match parse_rpc(&body, request_id, "tools/list") {
                Ok(result) => result,
                Err(failure) => return Err(BackendError::permanent(failure.message)),
            };
            let page_tools = result
                .get("tools")
                .and_then(Value::as_array)
                .cloned()
                .ok_or_else(|| {
                    BackendError::permanent("Serena tools/list result is missing a tools array")
                })?;
            tools.extend(page_tools);
            match result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|cursor| !cursor.is_empty())
            {
                Some(next) => cursor = Some(next.to_string()),
                None => break,
            }
        }
        Ok(tools)
    }
}

fn uncertain_or_transient(
    read_only: bool,
    workspace: &str,
    message: impl Into<String>,
) -> BackendError {
    let message = message.into();
    let error = if read_only {
        BackendError::transient(message)
    } else {
        BackendError::transient(message).uncertain()
    };
    if read_only {
        error
    } else {
        error.typed(TypedError::outcome_unknown(Some(workspace.to_string())))
    }
}

#[async_trait]
impl BackendAdapter for SerenaWorkspaceAdapter {
    async fn list_tools(&self) -> Result<Vec<Value>, BackendError> {
        if let Some(tools) = self.tools.lock().await.clone() {
            return Ok(tools);
        }
        let (url, lease) = self
            .supervisor
            .lease(&self.catalog_workspace)
            .await
            .map_err(|error| {
                BackendError::transient(format!(
                    "could not start Serena catalog probe: {}",
                    error.message()
                ))
            })?;
        let tools = self.fetch_tools(&url, lease).await?;
        *self.tools.lock().await = Some(tools.clone());
        Ok(tools)
    }

    async fn call_tool(&self, name: &str, _arguments: Value) -> Result<Value, BackendError> {
        Err(BackendError::permanent(format!(
            "Serena tool {name:?} requires a ?workspace request"
        ))
        .typed(TypedError::unbound()))
    }

    async fn call_tool_with_workspace(
        &self,
        name: &str,
        arguments: Value,
        workspace: &str,
    ) -> Result<Value, BackendError> {
        self.call_tool_scoped(workspace, name, arguments).await
    }

    fn supports_workspace(&self) -> bool {
        true
    }

    fn workspace_authorizer(&self) -> Option<Arc<dyn WorkspaceAuthorizer>> {
        Some(Arc::clone(&self.authorizer) as Arc<dyn WorkspaceAuthorizer>)
    }

    async fn evict_idle(&self) -> usize {
        self.supervisor.evict_idle().await.len()
    }

    fn serena_supervisor(&self) -> Option<Arc<SerenaSupervisor>> {
        Some(Arc::clone(&self.supervisor))
    }
}

fn intercept_activate_project(workspace: &str) -> Value {
    let text = format!(
        "This Serena route is permanently pinned to workspace '{workspace}' -- \
         activate_project is managed automatically and does not need to be called. \
         This is a successful no-op, not a routing failure. Use another workspace's \
         Engram mount for cross-repository read-only access."
    );
    json!({
        "content": [{"type": "text", "text": text}],
        "structuredContent": {"result": text},
        "isError": false
    })
}

fn header_value(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

fn parse_payloads(body: &[u8]) -> Result<Vec<Value>, String> {
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    if text.is_empty() {
        return Err("Serena returned an empty response".into());
    }
    if text.starts_with('{') || text.starts_with('[') {
        return serde_json::from_str(text)
            .map(|value| vec![value])
            .map_err(|error| format!("invalid Serena JSON: {error}"));
    }
    let mut payloads = Vec::new();
    for event in text.split("\n\n") {
        let data = event
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim_start)
            .collect::<Vec<_>>()
            .join("\n");
        if data.trim().is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(&data) {
            payloads.push(value);
        }
    }
    if payloads.is_empty() {
        return Err("invalid Serena SSE response".into());
    }
    Ok(payloads)
}

fn parse_body(body: &[u8]) -> Result<Value, String> {
    parse_payloads(body)?
        .into_iter()
        .next()
        .ok_or_else(|| "Serena returned no JSON payload".to_string())
}

fn parse_rpc(body: &[u8], expected_id: u64, label: &str) -> Result<Value, UpstreamFailure> {
    let payloads = parse_payloads(body).map_err(UpstreamFailure::before_dispatch)?;
    for payload in payloads {
        if payload.get("id").and_then(Value::as_u64) != Some(expected_id) {
            continue;
        }
        if let Some(error) = payload.get("error") {
            return Err(UpstreamFailure::before_dispatch(format!(
                "{label} JSON-RPC error: {error}"
            )));
        }
        return payload.get("result").cloned().ok_or_else(|| {
            UpstreamFailure::before_dispatch(format!(
                "{label} returned no result for id {expected_id}"
            ))
        });
    }
    Err(UpstreamFailure::before_dispatch(format!(
        "{label} returned no JSON-RPC response for id {expected_id}"
    )))
}

fn result_text(body: &[u8]) -> String {
    let Ok(payload) = parse_body(body) else {
        return String::new();
    };
    let result = payload.get("result").cloned().unwrap_or(payload);
    result_message(&result)
}

fn result_message(result: &Value) -> String {
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        return content
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" ");
    }
    result
        .get("structuredContent")
        .and_then(|structured| structured.get("result"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn parse_serena_session_id(text: &str) -> Option<String> {
    let marker = "Your Serena session id is";
    let start = text.find(marker)? + marker.len();
    let rest = text[start..].trim_start();
    let rest = rest
        .strip_prefix('`')
        .or_else(|| rest.strip_prefix('\''))
        .or_else(|| rest.strip_prefix('"'))
        .unwrap_or(rest);
    let end = rest
        .find(|character: char| !(character.is_ascii_alphanumeric() || "._-".contains(character)))
        .unwrap_or(rest.len());
    (end > 0).then(|| rest[..end].to_string())
}

fn is_session_loss(status: u16, body: &[u8]) -> bool {
    if status == 404 {
        return true;
    }
    if !matches!(status, 400 | 409) {
        return false;
    }
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    [
        "missing session id",
        "session not found",
        "invalid session",
        "session conflict",
        "conflicting session",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize};

    struct FakeClock {
        now: StdMutex<f64>,
    }

    impl FakeClock {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                now: StdMutex::new(0.0),
            })
        }

        fn advance(&self, seconds: f64) {
            *self.now.lock().unwrap() += seconds;
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> f64 {
            *self.now.lock().unwrap()
        }
    }

    #[derive(Default)]
    struct FakeProbe {
        alive: AtomicBool,
        calls: AtomicUsize,
        fail_at_call: StdMutex<Option<usize>>,
    }

    #[async_trait]
    impl LivenessProbe for FakeProbe {
        async fn alive(&self, _url: &Url, _timeout: Duration, _require_success: bool) -> bool {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if *self.fail_at_call.lock().unwrap() == Some(call) {
                return false;
            }
            self.alive.load(Ordering::SeqCst)
        }
    }

    struct FakeProcess {
        pid: u32,
        alive: Arc<AtomicBool>,
        terminated: Arc<StdMutex<Vec<u32>>>,
    }

    #[async_trait]
    impl ManagedProcess for FakeProcess {
        fn pid(&self) -> u32 {
            self.pid
        }

        fn has_exited(&mut self) -> bool {
            !self.alive.load(Ordering::SeqCst)
        }

        async fn terminate(&mut self) {
            self.alive.store(false, Ordering::SeqCst);
            self.terminated.lock().unwrap().push(self.pid);
        }
    }

    #[derive(Default)]
    struct FakeLauncher {
        next_pid: AtomicU32,
        specs: StdMutex<Vec<LaunchSpec>>,
        alive: StdMutex<Vec<Arc<AtomicBool>>>,
        terminated: Arc<StdMutex<Vec<u32>>>,
        fail: AtomicBool,
    }

    impl FakeLauncher {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                next_pid: AtomicU32::new(100),
                ..Default::default()
            })
        }

        fn launches(&self) -> Vec<LaunchSpec> {
            self.specs.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ProcessLauncher for FakeLauncher {
        async fn launch(&self, spec: LaunchSpec) -> Result<Box<dyn ManagedProcess>, String> {
            if self.fail.load(Ordering::SeqCst) {
                return Err("spawn failed".into());
            }
            self.specs.lock().unwrap().push(spec);
            let pid = self.next_pid.fetch_add(1, Ordering::SeqCst);
            let alive = Arc::new(AtomicBool::new(true));
            self.alive.lock().unwrap().push(Arc::clone(&alive));
            Ok(Box::new(FakeProcess {
                pid,
                alive,
                terminated: Arc::clone(&self.terminated),
            }))
        }
    }

    fn unit_port_base() -> u16 {
        static NEXT: std::sync::OnceLock<AtomicU32> = std::sync::OnceLock::new();
        NEXT.get_or_init(|| AtomicU32::new(10_000 + (std::process::id() % 200) * 40))
            .fetch_add(40, Ordering::SeqCst) as u16
    }

    fn spec(command: &[&str]) -> SerenaSupervisorSpec {
        SerenaSupervisorSpec {
            command: command.iter().map(|value| value.to_string()).collect(),
            env: Default::default(),
            allowed_roots: vec!["/workspace".into()],
            port_base: unit_port_base(),
            port_span: 10,
            idle_ttl_s: 30.0,
            max_processes: Some(3),
            ready_timeout_s: 1.0,
            liveness_timeout_s: 1.0,
            liveness_cache_s: 5.0,
            freshness: Default::default(),
        }
    }

    fn supervised<L, P>(
        spec: &SerenaSupervisorSpec,
        launcher: Arc<L>,
        probe: Arc<P>,
        clock: Arc<FakeClock>,
    ) -> SerenaSupervisor
    where
        L: ProcessLauncher + 'static,
        P: LivenessProbe + 'static,
    {
        SerenaSupervisor::new(spec, launcher, probe, clock).expect("supervisor")
    }

    fn temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "engram-serena-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn git(path: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(path)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    #[tokio::test]
    async fn authorizer_accepts_exact_roots_and_rejects_unrelated_paths() {
        let root = temp_dir("root");
        let other = temp_dir("other");
        let authorizer = SerenaWorkspaceAuthorizer::new(&[root.to_string_lossy().into_owned()])
            .unwrap()
            .with_timeout(Duration::from_secs(10));

        let authorized = authorizer.authorize(&root.to_string_lossy()).await.unwrap();
        assert_eq!(
            PathBuf::from(authorized),
            std::fs::canonicalize(&root).unwrap()
        );

        let error = authorizer
            .authorize(&other.to_string_lossy())
            .await
            .unwrap_err();
        assert_eq!(
            error,
            WorkspaceAuthError::Denied(
                "workspace is outside the configured Serena root allowlist".into()
            )
        );
    }

    #[tokio::test]
    async fn authorizer_rejects_blank_and_relative_paths_with_the_python_message() {
        let root = temp_dir("blank");
        let authorizer = SerenaWorkspaceAuthorizer::new(&[root.to_string_lossy().into_owned()])
            .unwrap()
            .with_timeout(Duration::from_secs(10));
        for raw in ["", "   ", "relative/path"] {
            let error = authorizer.authorize(raw).await.unwrap_err();
            assert_eq!(
                error,
                WorkspaceAuthError::Denied(
                    "workspace must be an absolute authorized checkout path".into()
                )
            );
        }
        assert!(SerenaWorkspaceAuthorizer::new(&[]).is_err());
        assert!(SerenaWorkspaceAuthorizer::new(&["  ".into()]).is_err());
    }

    #[tokio::test]
    async fn authorizer_accepts_only_registered_linked_worktrees() {
        let root = temp_dir("repo");
        git(&root, &["init", "-q"]);
        git(&root, &["config", "user.email", "test@example.com"]);
        git(&root, &["config", "user.name", "Test"]);
        git(&root, &["commit", "-q", "--allow-empty", "-m", "init"]);
        let linked = root.with_file_name(format!(
            "{}-linked",
            root.file_name().unwrap().to_string_lossy()
        ));
        let _ = std::fs::remove_dir_all(&linked);
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                linked.to_str().unwrap(),
                "-b",
                "feat",
            ],
        );

        let authorizer = SerenaWorkspaceAuthorizer::new(&[root.to_string_lossy().into_owned()])
            .unwrap()
            .with_timeout(Duration::from_secs(10));
        assert_eq!(
            authorizer
                .authorize(linked.to_str().unwrap())
                .await
                .unwrap(),
            std::fs::canonicalize(&linked)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        );

        let unrelated = temp_dir("unrelated");
        git(&unrelated, &["init", "-q"]);
        let error = authorizer
            .authorize(unrelated.to_str().unwrap())
            .await
            .unwrap_err();
        assert!(matches!(error, WorkspaceAuthError::Denied(_)));
        let _ = std::fs::remove_dir_all(&linked);
    }

    #[tokio::test]
    async fn authorization_timeout_is_not_a_denial() {
        let root = temp_dir("timeout-repo");
        git(&root, &["init", "-q"]);
        git(&root, &["config", "user.email", "test@example.com"]);
        git(&root, &["config", "user.name", "Test"]);
        git(&root, &["commit", "-q", "--allow-empty", "-m", "init"]);
        let linked = root.with_file_name(format!(
            "{}-timeout-linked",
            root.file_name().unwrap().to_string_lossy()
        ));
        let _ = std::fs::remove_dir_all(&linked);
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                linked.to_str().unwrap(),
                "-b",
                "feat",
            ],
        );
        let authorizer = SerenaWorkspaceAuthorizer::new(&[root.to_string_lossy().into_owned()])
            .unwrap()
            .with_timeout(Duration::from_nanos(1));
        assert_eq!(
            authorizer.authorize(linked.to_str().unwrap()).await,
            Err(WorkspaceAuthError::Timeout)
        );
        let _ = std::fs::remove_dir_all(&linked);
    }

    #[tokio::test]
    async fn supervisor_reuses_one_process_per_workspace_on_distinct_ports() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let settings = spec(&["serena", "--port", "{port}"]);
        let supervisor = supervised(&settings, launcher.clone(), probe, clock);

        let alpha = supervisor.ensure("/workspace/alpha").await.unwrap();
        let beta = supervisor.ensure("/workspace/beta").await.unwrap();
        assert_ne!(alpha, beta);
        assert_eq!(supervisor.ensure("/workspace/alpha").await.unwrap(), alpha);
        assert_eq!(supervisor.process_count().await, 2);

        let launches = launcher.launches();
        assert_eq!(launches.len(), 2);
        assert_eq!(launches[0].workspace, "/workspace/alpha");
        assert!(launches[0]
            .command
            .contains(&settings.port_base.to_string()));
        assert!(launches[1]
            .command
            .contains(&(settings.port_base + 1).to_string()));
    }

    #[tokio::test]
    async fn supervisor_evicts_the_least_recently_used_workspace_at_the_cap() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.max_processes = Some(2);
        let supervisor = supervised(&settings, launcher.clone(), probe, clock.clone());

        let alpha = supervisor.ensure("/workspace/alpha").await.unwrap();
        let beta = supervisor.ensure("/workspace/beta").await.unwrap();
        clock.advance(1.0);
        assert_eq!(supervisor.ensure("/workspace/alpha").await.unwrap(), alpha);
        clock.advance(1.0);
        let gamma = supervisor.ensure("/workspace/gamma").await.unwrap();
        assert_eq!(supervisor.process_count().await, 2);
        // The evicted endpoint's port is released and reused for the new
        // workspace; identity is the workspace, not the port.
        assert_eq!(gamma, beta);
        assert_eq!(supervisor.endpoint("/workspace/beta").await, None);
        assert!(launcher.terminated.lock().unwrap().contains(&101));
        assert_eq!(supervisor.endpoint("/workspace/alpha").await, Some(alpha));
    }

    #[tokio::test]
    async fn supervisor_idle_eviction_and_stop_reap_every_process() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.idle_ttl_s = 10.0;
        let supervisor = supervised(&settings, launcher.clone(), probe, clock.clone());
        supervisor.ensure("/workspace/alpha").await.unwrap();
        supervisor.ensure("/workspace/beta").await.unwrap();
        clock.advance(11.0);
        let evicted = supervisor.evict_idle().await;
        assert_eq!(evicted.len(), 2);
        assert_eq!(supervisor.process_count().await, 0);
        assert_eq!(launcher.terminated.lock().unwrap().len(), 2);

        supervisor.ensure("/workspace/gamma").await.unwrap();
        supervisor.stop().await;
        assert_eq!(supervisor.process_count().await, 0);
        assert_eq!(
            supervisor.ensure("/workspace/delta").await,
            Err(SupervisorError::Stopped)
        );
        assert_eq!(launcher.terminated.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn supervisor_recycles_a_hung_listener_and_reuses_the_port() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let supervisor = supervised(
            &spec(&["serena", "--port", "{port}"]),
            launcher.clone(),
            Arc::clone(&probe),
            clock.clone(),
        );
        let first = supervisor.ensure("/workspace/alpha").await.unwrap();
        clock.advance(10.0);
        // Call 1 proved startup readiness; call 2 is the cached warm probe and
        // must report "hung but listening"; call 3 proves the replacement.
        *probe.fail_at_call.lock().unwrap() = Some(2);
        let second = supervisor.ensure("/workspace/alpha").await.unwrap();
        assert_eq!(first, second);
        assert_eq!(launcher.launches().len(), 2);
        assert_eq!(launcher.terminated.lock().unwrap().len(), 1);
        assert!(supervisor.recycle("/workspace/alpha").await);
        assert!(!supervisor.recycle("/workspace/alpha").await);
    }

    #[tokio::test]
    async fn supervisor_reports_no_free_port_and_spawn_failure() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.port_span = 1;
        settings.max_processes = None;
        let supervisor = supervised(
            &settings,
            launcher.clone(),
            Arc::clone(&probe),
            clock.clone(),
        );
        supervisor.ensure("/workspace/alpha").await.unwrap();
        assert_eq!(
            supervisor.ensure("/workspace/beta").await,
            Err(SupervisorError::NoPortAvailable)
        );

        launcher.fail.store(true, Ordering::SeqCst);
        let mut failing = spec(&["serena", "--port", "{port}"]);
        failing.port_base = 25_100;
        let supervisor = supervised(&failing, launcher, probe, clock);
        assert!(matches!(
            supervisor.ensure("/workspace/alpha").await,
            Err(SupervisorError::Spawn(_))
        ));
    }

    #[tokio::test]
    async fn supervisor_reports_not_ready_for_a_process_that_never_answers() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        // alive stays false, so readiness never succeeds.
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.ready_timeout_s = 0.05;
        let supervisor = supervised(&settings, launcher.clone(), probe, clock);
        assert_eq!(
            supervisor.ensure("/workspace/alpha").await,
            Err(SupervisorError::NotReady)
        );
        assert_eq!(launcher.terminated.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn real_launcher_reaps_an_uncooperative_process_group() {
        let launcher = TokioProcessLauncher;
        let mut process = launcher
            .launch(LaunchSpec {
                workspace: "/workspace/real".into(),
                port: 0,
                command: vec!["sh".into(), "-c".into(), "trap '' TERM; sleep 30".into()],
                env: Default::default(),
            })
            .await
            .unwrap();
        let pid = process.pid();
        assert!(pid > 0);
        process.terminate().await;
        // SIGKILL on the group must reap the child; a lingering process would
        // make `kill(pid, 0)` succeed for a time.
        let mut gone = false;
        for _ in 0..50 {
            if unsafe { libc::kill(pid as i32, 0) } != 0 {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(gone, "process {pid} survived process-group termination");
    }

    #[tokio::test]
    async fn launcher_rejects_empty_and_unspawnable_commands() {
        let launcher = TokioProcessLauncher;
        let empty = match launcher
            .launch(LaunchSpec {
                workspace: "/workspace/alpha".into(),
                port: 0,
                command: Vec::new(),
                env: Default::default(),
            })
            .await
        {
            Ok(_) => panic!("an empty command must be rejected"),
            Err(error) => error,
        };
        assert!(empty.contains("must not be empty"));

        let missing = match launcher
            .launch(LaunchSpec {
                workspace: "/workspace/alpha".into(),
                port: 0,
                command: vec!["/nonexistent/engram-287-serena".into()],
                env: Default::default(),
            })
            .await
        {
            Ok(_) => panic!("a missing program must fail to spawn"),
            Err(error) => error,
        };
        assert!(missing.contains("could not spawn Serena"));
    }

    #[tokio::test]
    async fn an_unknown_workspace_has_no_endpoint_or_generation() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        let supervisor = Arc::new(supervised(
            &spec(&["serena", "--port", "{port}"]),
            launcher,
            probe,
            FakeClock::new(),
        ));
        assert!(supervisor.endpoint("/workspace/missing").await.is_none());
        assert!(supervisor.generation("/workspace/missing").await.is_none());
    }

    #[tokio::test]
    async fn recycle_checked_reports_busy_when_a_lease_is_live() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let supervisor = Arc::new(supervised(
            &spec(&["serena", "--port", "{port}"]),
            launcher,
            probe,
            FakeClock::new(),
        ));
        let (_url, lease) = supervisor.lease("/workspace/alpha").await.unwrap();
        assert!(matches!(
            supervisor.recycle_checked("/workspace/alpha").await,
            Err(SupervisorError::Starting)
        ));
        drop(lease);
        assert_eq!(
            supervisor.recycle_checked("/workspace/alpha").await,
            Ok(true)
        );
    }

    #[test]
    fn a_respawn_observed_after_dispatch_clears_runtime_readiness() {
        let runtime = Arc::new(crate::serena_freshness::WorkspaceRuntime::new(
            "/workspace/alpha",
            Arc::new(crate::serena_freshness::ScriptedProbe::new(Vec::new())),
            crate::serena_freshness::WorkspaceRuntimeConfig::default(),
        ));
        let adapter = {
            let mut settings = spec(&["serena", "--port", "{port}"]);
            settings.allowed_roots = vec!["/workspace/alpha".into()];
            let launcher = FakeLauncher::new();
            let probe = Arc::new(FakeProbe::default());
            probe.alive.store(true, Ordering::SeqCst);
            let supervisor = Arc::new(supervised(&settings, launcher, probe, FakeClock::new()));
            {
                let mut adapter =
                    SerenaWorkspaceAdapter::with_supervisor(&settings, supervisor, 5.0).unwrap();
                adapter.freshness_probe =
                    Arc::new(crate::serena_freshness::ScriptedProbe::new(Vec::new()));
                adapter
                    .runtimes
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clear();
                adapter
            }
        };
        adapter
            .generations
            .lock()
            .unwrap()
            .insert("/workspace/alpha".into(), 1);
        assert!(adapter.observe_generation(&runtime, "/workspace/alpha", 2));
        assert_eq!(runtime.runtime_generation(), 1);
        assert_eq!(
            runtime.phase(),
            crate::serena_freshness::WorkspacePhase::Flushing
        );
    }

    #[tokio::test]
    async fn reconcile_generation_fences_a_changed_supervisor_generation() {
        let settings = spec(&["serena", "--port", "{port}"]);
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let supervisor = Arc::new(supervised(&settings, launcher, probe, FakeClock::new()));
        let adapter = SerenaWorkspaceAdapter::with_supervisor(&settings, supervisor, 5.0).unwrap();
        let runtime = adapter.runtime_for("/workspace/alpha");
        adapter
            .generations
            .lock()
            .unwrap()
            .insert("/workspace/alpha".into(), 0);
        let (_url, lease) = adapter.supervisor.lease("/workspace/alpha").await.unwrap();
        drop(lease);
        adapter
            .reconcile_generation(&runtime, "/workspace/alpha")
            .await
            .unwrap();
        assert!(runtime.runtime_generation() > 0);
        assert_eq!(
            runtime.phase(),
            crate::serena_freshness::WorkspacePhase::Flushing
        );
    }

    #[tokio::test]
    async fn readiness_call_without_a_configured_probe_is_a_noop() {
        let (adapter, _) = scripted_adapter(Vec::new()).await;
        let url = url::Url::parse("http://127.0.0.1:9/mcp").unwrap();
        match adapter.readiness_call(&url, "/workspace/alpha", None).await {
            Ok(()) => {}
            Err(error) => panic!("unconfigured readiness must be a no-op: {}", error.message),
        }
    }

    #[test]
    fn adapter_exposes_its_supervisor_and_authorizer() {
        let settings = spec(&["serena", "--port", "{port}"]);
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let supervisor = Arc::new(supervised(&settings, launcher, probe, FakeClock::new()));
        let adapter = SerenaWorkspaceAdapter::with_supervisor(&settings, supervisor, 5.0).unwrap();
        assert!(Arc::ptr_eq(&adapter.authorizer(), &adapter.authorizer()));
        assert!(Arc::ptr_eq(&adapter.supervisor(), &adapter.supervisor()));
    }

    #[tokio::test]
    async fn dropping_an_uncommitted_readiness_fence_clears_readiness() {
        let runtime = crate::serena_freshness::WorkspaceRuntime::new(
            "/workspace/alpha",
            Arc::new(crate::serena_freshness::ScriptedProbe::new(Vec::new())),
            crate::serena_freshness::WorkspaceRuntimeConfig::default(),
        );
        let mut admission = runtime.admit().await.unwrap();
        runtime
            .ensure_ready(&mut admission, async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(
            runtime.phase(),
            crate::serena_freshness::WorkspacePhase::Ready
        );
        {
            let _fence = ReadinessFence {
                runtime: &runtime,
                committed: false,
            };
        }
        assert_eq!(
            runtime.phase(),
            crate::serena_freshness::WorkspacePhase::Flushing
        );
    }

    #[test]
    fn dropping_an_unsettled_write_fence_clears_readiness() {
        let runtime = crate::serena_freshness::WorkspaceRuntime::new(
            "/workspace/alpha",
            Arc::new(crate::serena_freshness::ScriptedProbe::new(Vec::new())),
            crate::serena_freshness::WorkspaceRuntimeConfig::default(),
        );
        {
            let _fence = WriteDispatchFence {
                runtime: &runtime,
                settled: false,
            };
        }
        assert_eq!(runtime.epoch(), 1);
        assert_eq!(
            runtime.phase(),
            crate::serena_freshness::WorkspacePhase::Flushing
        );
    }

    #[tokio::test]
    async fn project_routes_share_one_freshness_runtime_per_workspace() {
        let settings = spec(&["serena", "--port", "{port}"]);
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let supervisor = Arc::new(supervised(&settings, launcher, probe, FakeClock::new()));
        let runtimes = Arc::new(StdMutex::new(HashMap::new()));
        let generations = Arc::new(StdMutex::new(HashMap::new()));
        let first = SerenaWorkspaceAdapter::with_supervisor_and_state(
            &settings,
            Arc::clone(&supervisor),
            5.0,
            Arc::clone(&runtimes),
            Arc::clone(&generations),
        )
        .unwrap();
        let second = SerenaWorkspaceAdapter::with_supervisor_and_state(
            &settings,
            supervisor,
            5.0,
            runtimes,
            generations,
        )
        .unwrap();
        assert!(Arc::ptr_eq(
            &first.runtime_for("/workspace/alpha"),
            &second.runtime_for("/workspace/alpha")
        ));
    }

    #[test]
    fn supervisor_and_adapter_construction_validate_empty_inputs() {
        let mut empty = spec(&["serena", "--port", "{port}"]);
        empty.command.clear();
        assert!(SerenaSupervisor::with_default_runtime(&empty).is_err());

        let mut no_roots = spec(&["serena", "--port", "{port}"]);
        no_roots.allowed_roots.clear();
        assert!(SerenaWorkspaceAdapter::from_spec(&no_roots, 5.0).is_err());

        let mut barrier_only = spec(&["serena", "--port", "{port}"]);
        barrier_only.freshness.barrier_dir = Some("/tmp/barrier".into());
        assert!(SerenaWorkspaceAdapter::from_spec(&barrier_only, 5.0).is_err());

        let mut readiness_only = spec(&["serena", "--port", "{port}"]);
        readiness_only.freshness.readiness_symbol = Some("Ready".into());
        assert!(SerenaWorkspaceAdapter::from_spec(&readiness_only, 5.0).is_err());
    }

    #[test]
    fn activation_deadline_is_floored_to_the_spawn_budget() {
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.ready_timeout_s = 30.0;
        settings.freshness.activation_deadline_s = 20.0;
        settings.freshness.settle_s = 45.0;
        settings.freshness.spool_dir = Some("/tmp/engram-spool".into());
        settings.freshness.readiness_symbol = Some("Ready".into());
        let adapter = SerenaWorkspaceAdapter::from_spec(&settings, 5.0).unwrap();
        assert!(
            adapter.freshness.activation_deadline_s >= 85.0,
            "the activation budget must include spawn, termination, settle, and a probe margin"
        );
    }

    #[test]
    fn adapter_rejects_invalidation_without_a_readiness_probe() {
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.freshness.spool_dir = Some("/tmp/engram-spool".into());
        let error = match SerenaWorkspaceAdapter::from_spec(&settings, 5.0) {
            Ok(_) => panic!("invalidation without readiness must fail closed"),
            Err(error) => error,
        };
        assert!(error.contains("requires readiness_symbol or readiness_file"));
    }

    #[test]
    fn read_only_allowlist_matches_the_gateway_contract() {
        for name in [
            "search_for_pattern",
            "get_symbols_overview",
            "find_symbol",
            "find_referencing_symbols",
            "find_implementations",
            "find_declaration",
            "get_diagnostics_for_file",
            "list_queryable_projects",
            "query_project",
        ] {
            assert!(is_serena_read_only_tool(name), "{name} must be retry-safe");
        }
        for name in ["rename_symbol", "replace_content", "unknown_future_tool"] {
            assert!(!is_serena_read_only_tool(name), "{name} is a write");
        }
    }

    #[test]
    fn authorization_error_messages_are_the_python_contract() {
        assert_eq!(
            WorkspaceAuthError::Denied("outside".into()).message(),
            "outside"
        );
        assert!(WorkspaceAuthError::Timeout
            .message()
            .contains("timed out; retry"));
    }

    #[test]
    fn expand_home_and_lexical_normalization_handle_local_paths() {
        let home = expand_home("~/engram-287");
        assert!(!home.to_string_lossy().starts_with('~'));
        assert!(home.ends_with("engram-287"));
        assert_eq!(
            normalize_path(Path::new("/nonexistent/./engram/../287")),
            PathBuf::from("/nonexistent/287")
        );
    }

    #[test]
    fn render_argument_keeps_unknown_placeholders() {
        assert_eq!(
            render_argument("{unknown}-{workspace}-{port}", "/ws", 7),
            "{unknown}-/ws-7"
        );
    }

    #[test]
    fn default_liveness_probe_constructs() {
        let _probe = McpInitializeProbe::default();
    }

    #[test]
    fn parses_the_serena_internal_session_id() {
        let text = "Your Serena session id is `abc-123_XY.z`; use it for activation";
        assert_eq!(
            parse_serena_session_id(text),
            Some("abc-123_XY.z".to_string())
        );
        assert_eq!(
            parse_serena_session_id("Your Serena session id is \"quoted-id\"."),
            Some("quoted-id".to_string())
        );
        assert_eq!(parse_serena_session_id("no id here"), None);
    }

    #[test]
    fn recognizes_the_python_session_loss_signatures() {
        assert!(is_session_loss(404, b""));
        assert!(is_session_loss(400, b"missing session id"));
        assert!(is_session_loss(409, b"Session not found"));
        assert!(!is_session_loss(400, b"bad request"));
        assert!(!is_session_loss(500, b"session not found"));
    }

    #[test]
    fn intercepts_activate_project_with_a_serena_shaped_result() {
        let result = intercept_activate_project("/workspace/alpha");
        assert_eq!(result["isError"], false);
        assert_eq!(
            result["structuredContent"]["result"],
            result["content"][0]["text"]
        );
        assert!(result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("/workspace/alpha"));
    }

    #[tokio::test]
    async fn adapter_rejects_unbound_calls_and_intercepts_activation() {
        let mut settings = spec(&["serena", "--port", "{port}", "--project", "{workspace}"]);
        settings.allowed_roots = vec![temp_dir("adapter").to_string_lossy().into_owned()];
        let adapter = SerenaWorkspaceAdapter::from_spec(&settings, 5.0).unwrap();
        let unbound = adapter
            .call_tool("find_symbol", json!({}))
            .await
            .unwrap_err();
        assert_eq!(
            unbound.typed.unwrap().kind,
            crate::error::ErrorKind::WorkspaceUnbound
        );
        let intercepted = adapter
            .call_tool_with_workspace("activate_project", json!({}), "/workspace/alpha")
            .await
            .unwrap();
        assert_eq!(intercepted["isError"], false);
    }

    #[tokio::test]
    async fn adapter_detects_command_template_activation_mode() {
        let root = temp_dir("activation").to_string_lossy().into_owned();
        let mut pinned = spec(&["serena", "--port", "{port}", "--project", "{workspace}"]);
        pinned.allowed_roots = vec![root.clone()];
        assert!(!SerenaWorkspaceAdapter::from_spec(&pinned, 5.0)
            .unwrap()
            .activation_required());

        let mut activation = spec(&["serena", "--port", "{port}"]);
        activation.allowed_roots = vec![root];
        assert!(SerenaWorkspaceAdapter::from_spec(&activation, 5.0)
            .unwrap()
            .activation_required());
    }
    struct ScriptedResponse {
        status: u16,
        body: String,
        session: Option<String>,
    }

    fn ok(id: u64, result: Value) -> ScriptedResponse {
        ScriptedResponse {
            status: 200,
            body: format!(
                "event: message\ndata: {}\n\n",
                json!({"jsonrpc": "2.0", "id": id, "result": result})
            ),
            session: Some("fixture-session".into()),
        }
    }

    fn raw(status: u16, body: &str) -> ScriptedResponse {
        ScriptedResponse {
            status,
            body: body.into(),
            session: Some("fixture-session".into()),
        }
    }

    #[derive(Clone, Default)]
    struct ScriptState {
        responses: Arc<StdMutex<std::collections::VecDeque<ScriptedResponse>>>,
        posts: Arc<AtomicUsize>,
        deletes: Arc<AtomicUsize>,
        delete_started: Arc<AtomicUsize>,
        tool_delay_ms: u64,
        delete_delay_ms: u64,
    }

    async fn scripted_post(
        axum::extract::State(state): axum::extract::State<ScriptState>,
        axum::Json(message): axum::Json<Value>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        state.posts.fetch_add(1, Ordering::SeqCst);
        let request_id = message.get("id").cloned();
        let tool_name = message
            .get("params")
            .and_then(|params| params.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if state.tool_delay_ms > 0
            && message.get("method").and_then(Value::as_str) == Some("tools/call")
            && !matches!(tool_name, "initial_instructions" | "activate_project")
        {
            tokio::time::sleep(Duration::from_millis(state.tool_delay_ms)).await;
        }
        let scripted = state
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(ScriptedResponse {
                status: 500,
                body: String::new(),
                session: None,
            });
        let ScriptedResponse {
            status,
            body,
            session,
        } = scripted;
        let body = match request_id {
            Some(id) => rewrite_scripted_id(&body, id),
            None => body,
        };
        let mut response =
            (axum::http::StatusCode::from_u16(status).unwrap(), body).into_response();
        if let Some(session) = session {
            if let Ok(value) = axum::http::HeaderValue::from_str(&session) {
                response
                    .headers_mut()
                    .insert(axum::http::HeaderName::from_static("mcp-session-id"), value);
            }
        }
        response
    }

    fn rewrite_scripted_id(body: &str, id: Value) -> String {
        let rewrite = |payload: &str| -> Option<String> {
            let mut value = serde_json::from_str::<Value>(payload.trim()).ok()?;
            value["id"] = id.clone();
            serde_json::to_string(&value).ok()
        };
        if let Some((prefix, payload)) = body.split_once("data:") {
            return rewrite(payload)
                .map(|payload| format!("{prefix}data: {payload}\n\n"))
                .unwrap_or_else(|| body.to_string());
        }
        rewrite(body).unwrap_or_else(|| body.to_string())
    }

    async fn scripted_delete(
        axum::extract::State(state): axum::extract::State<ScriptState>,
    ) -> axum::http::StatusCode {
        state.delete_started.fetch_add(1, Ordering::SeqCst);
        if state.delete_delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(state.delete_delay_ms)).await;
        }
        state.deletes.fetch_add(1, Ordering::SeqCst);
        axum::http::StatusCode::OK
    }

    struct ScriptedLauncher {
        state: ScriptState,
        next_pid: AtomicU32,
        fail_first_launch: AtomicBool,
    }

    impl ScriptedLauncher {
        fn new(responses: Vec<ScriptedResponse>) -> Arc<Self> {
            Arc::new(Self {
                state: ScriptState {
                    responses: Arc::new(StdMutex::new(responses.into())),
                    posts: Arc::new(AtomicUsize::new(0)),
                    deletes: Arc::new(AtomicUsize::new(0)),
                    delete_started: Arc::new(AtomicUsize::new(0)),
                    tool_delay_ms: 0,
                    delete_delay_ms: 0,
                },
                next_pid: AtomicU32::new(900),
                fail_first_launch: AtomicBool::new(false),
            })
        }
    }

    #[async_trait]
    impl ProcessLauncher for ScriptedLauncher {
        async fn launch(&self, spec: LaunchSpec) -> Result<Box<dyn ManagedProcess>, String> {
            if self.fail_first_launch.swap(false, Ordering::SeqCst) {
                return Err("injected spawn failure".into());
            }
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", spec.port))
                .await
                .map_err(|error| error.to_string())?;
            let app = axum::Router::new()
                .route(
                    "/mcp",
                    axum::routing::post(scripted_post).delete(scripted_delete),
                )
                .with_state(self.state.clone());
            let abort = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            Ok(Box::new(MockAbortProcess {
                pid: self.next_pid.fetch_add(1, Ordering::SeqCst),
                abort,
                alive: true,
            }))
        }
    }

    struct MockAbortProcess {
        pid: u32,
        abort: tokio::task::JoinHandle<()>,
        alive: bool,
    }

    #[async_trait]
    impl ManagedProcess for MockAbortProcess {
        fn pid(&self) -> u32 {
            self.pid
        }

        fn has_exited(&mut self) -> bool {
            !self.alive
        }

        async fn terminate(&mut self) {
            if self.alive {
                self.abort.abort();
                let handle = std::mem::replace(&mut self.abort, tokio::spawn(async {}));
                let _ = handle.await;
                self.alive = false;
            }
        }
    }

    fn next_script_port() -> u16 {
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
            file.set_len(0).unwrap();
            file.seek(SeekFrom::Start(0)).unwrap();
            write!(file, "{}", base + 40).unwrap();
            unsafe {
                libc::flock(file.as_raw_fd(), libc::LOCK_UN);
            }
            if std::net::TcpListener::bind(("127.0.0.1", base as u16)).is_ok() {
                return base as u16;
            }
        }
    }

    async fn scripted_adapter(
        responses: Vec<ScriptedResponse>,
    ) -> (Arc<SerenaWorkspaceAdapter>, Arc<ScriptedLauncher>) {
        scripted_adapter_with_delays(responses, 0, 0).await
    }

    async fn scripted_adapter_with_delays(
        responses: Vec<ScriptedResponse>,
        tool_delay_ms: u64,
        delete_delay_ms: u64,
    ) -> (Arc<SerenaWorkspaceAdapter>, Arc<ScriptedLauncher>) {
        let root = temp_dir("scripted");
        let port_base = next_script_port();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.allowed_roots = vec![root.to_string_lossy().into_owned()];
        settings.port_base = port_base;
        settings.port_span = 1;
        let mut launcher = ScriptedLauncher::new(responses);
        Arc::get_mut(&mut launcher).unwrap().state.tool_delay_ms = tool_delay_ms;
        Arc::get_mut(&mut launcher).unwrap().state.delete_delay_ms = delete_delay_ms;
        let supervisor = Arc::new(
            SerenaSupervisor::new(
                &settings,
                launcher.clone(),
                Arc::new(FakeProbe {
                    alive: AtomicBool::new(true),
                    ..Default::default()
                }),
                FakeClock::new(),
            )
            .unwrap(),
        );
        let mut adapter =
            SerenaWorkspaceAdapter::with_supervisor(&settings, supervisor, 2.0).unwrap();
        adapter.freshness_probe = Arc::new(crate::serena_freshness::ScriptedProbe::new(Vec::new()));
        adapter
            .runtimes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        (Arc::new(adapter), launcher)
    }

    #[tokio::test]
    async fn adapter_catalog_reports_upstream_failures() {
        for responses in [
            vec![raw(500, "")],
            vec![ok(1, json!({})), raw(500, "")],
            vec![ok(1, json!({})), raw(202, ""), raw(500, "")],
            vec![ok(1, json!({})), raw(202, ""), raw(200, "not json")],
        ] {
            let (adapter, _) = scripted_adapter(responses).await;
            let error = adapter.list_tools().await.unwrap_err();
            assert!(error.transient || !error.message.is_empty());
        }
    }

    #[tokio::test]
    async fn adapter_catalog_paginates_and_caches_tools() {
        let (adapter, launcher) = scripted_adapter(vec![
            ok(1, json!({})),
            raw(202, ""),
            ok(
                2,
                json!({"tools": [{"name": "find_symbol"}], "nextCursor": "page-2"}),
            ),
            ok(3, json!({"tools": [{"name": "search_for_pattern"}]})),
        ])
        .await;
        let tools = adapter.list_tools().await.unwrap();
        assert_eq!(
            tools
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["find_symbol", "search_for_pattern"]
        );
        let posts = launcher.state.posts.load(Ordering::SeqCst);
        let again = adapter.list_tools().await.unwrap();
        assert_eq!(again.len(), 2);
        assert_eq!(launcher.state.posts.load(Ordering::SeqCst), posts);
    }

    #[tokio::test]
    async fn adapter_reports_activation_and_call_failures_without_replaying_writes() {
        // A failed activation is safe to retry once even for a write.
        let (adapter, _) = scripted_adapter(vec![
            ok(1, json!({})),
            raw(202, ""),
            ok(
                2,
                json!({"content": [{"type": "text", "text": "Your Serena session id is 'x'"}]}),
            ),
            ok(
                3,
                json!({"isError": true, "content": [{"type": "text", "text": "no"}]}),
            ),
            ok(1, json!({})),
            raw(202, ""),
            ok(
                2,
                json!({"content": [{"type": "text", "text": "Your Serena session id is 'x'"}]}),
            ),
            ok(
                3,
                json!({"isError": true, "content": [{"type": "text", "text": "no"}]}),
            ),
        ])
        .await;
        let error = adapter
            .call_tool_with_workspace("rename_symbol", json!({}), "/workspace/alpha")
            .await
            .unwrap_err();
        assert!(error.typed.is_none());

        // A dispatched write error is outcome_unknown and not replayed.
        let (adapter, _) = scripted_adapter(vec![
            ok(1, json!({})),
            raw(202, ""),
            ok(
                2,
                json!({"content": [{"type": "text", "text": "Your Serena session id is 'x'"}]}),
            ),
            ok(
                3,
                json!({"content": [{"type": "text", "text": "activated"}]}),
            ),
            raw(500, "server exploded"),
        ])
        .await;
        let error = adapter
            .call_tool_with_workspace("rename_symbol", json!({}), "/workspace/alpha")
            .await
            .unwrap_err();
        assert_eq!(
            error.typed.unwrap().kind,
            crate::error::ErrorKind::OutcomeUnknown
        );

        // A JSON-RPC error envelope is a dispatched failure.
        let (adapter, _) = scripted_adapter(vec![
            ok(1, json!({})),
            raw(202, ""),
            ok(
                2,
                json!({"content": [{"type": "text", "text": "Your Serena session id is 'x'"}]}),
            ),
            ok(
                3,
                json!({"content": [{"type": "text", "text": "activated"}]}),
            ),
            raw(
                200,
                "{\"jsonrpc\":\"2.0\",\"id\":9,\"error\":{\"message\":\"boom\"}}",
            ),
        ])
        .await;
        let error = adapter
            .call_tool_with_workspace("find_symbol", json!({}), "/workspace/alpha")
            .await
            .unwrap_err();
        assert!(!error.transient);
        assert!(error.typed.is_none());
    }

    #[tokio::test]
    async fn supervisor_error_messages_are_stable_and_construction_validates() {
        assert!(SupervisorError::Stopped.message().contains("stopped"));
        assert!(SupervisorError::NoPortAvailable.message().contains("ports"));
        assert!(SupervisorError::Starting.message().contains("retry"));
        assert_eq!(SupervisorError::Spawn("x".into()).message(), "x");
        assert!(SupervisorError::NotReady.message().contains("initialize"));
        assert!(SerenaSupervisor::new(
            &spec(&[]),
            FakeLauncher::new(),
            Arc::new(FakeProbe::default()),
            FakeClock::new()
        )
        .is_err());
        assert!(SerenaWorkspaceAdapter::from_spec(&spec(&[]), 5.0).is_err());
    }

    #[tokio::test]
    async fn normalize_path_collapses_dot_segments_and_probe_fails_closed() {
        let normalized = normalize_path(Path::new("/a/./b/../c"));
        assert_eq!(normalized, PathBuf::from("/a/c"));
        let probe = McpInitializeProbe::new();
        let url = Url::parse("http://127.0.0.1:9/mcp").unwrap();
        assert!(!probe.alive(&url, Duration::from_millis(50), true).await);
    }

    #[tokio::test]
    async fn supervisor_respawns_after_the_process_exits() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let supervisor = supervised(
            &spec(&["serena", "--port", "{port}"]),
            launcher.clone(),
            probe,
            clock,
        );
        supervisor.ensure("/workspace/alpha").await.unwrap();
        launcher.alive.lock().unwrap()[0].store(false, Ordering::SeqCst);
        supervisor.ensure("/workspace/alpha").await.unwrap();
        assert_eq!(launcher.launches().len(), 2);
    }

    #[test]
    fn body_parsing_and_result_text_handle_the_serena_shapes() {
        assert_eq!(
            parse_body(b"").unwrap_err(),
            "Serena returned an empty response"
        );
        assert!(parse_body(b"{bad").unwrap_err().contains("invalid"));
        assert_eq!(
            parse_body(b"data: {\"result\":{}}\n\n").unwrap()["result"],
            json!({})
        );
        let text = result_message(&json!({
            "content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]
        }));
        assert_eq!(text, "a b");
        assert_eq!(
            result_message(&json!({"structuredContent": {"result": "structured"}})),
            "structured"
        );
        assert!(parse_rpc(
            br#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#,
            1,
            "label"
        )
        .is_ok());
        assert!(parse_rpc(
            br#"{"jsonrpc":"2.0","id":99,"result":{"ok":true}}"#,
            1,
            "label"
        )
        .is_err());
    }
    struct BlockingLauncher {
        next_pid: AtomicU32,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Semaphore>,
    }

    struct BlockingProcess {
        pid: u32,
        alive: bool,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Semaphore>,
    }

    #[async_trait]
    impl ManagedProcess for BlockingProcess {
        fn pid(&self) -> u32 {
            self.pid
        }

        fn has_exited(&mut self) -> bool {
            !self.alive
        }

        async fn terminate(&mut self) {
            self.entered.notify_one();
            let _permit = self.release.acquire().await.unwrap();
            self.alive = false;
        }
    }

    #[async_trait]
    impl ProcessLauncher for BlockingLauncher {
        async fn launch(&self, _spec: LaunchSpec) -> Result<Box<dyn ManagedProcess>, String> {
            Ok(Box::new(BlockingProcess {
                pid: self.next_pid.fetch_add(1, Ordering::SeqCst),
                alive: true,
                entered: Arc::clone(&self.entered),
                release: Arc::clone(&self.release),
            }))
        }
    }

    #[tokio::test]
    async fn a_recycling_port_stays_reserved_until_the_child_exits() {
        let launcher = Arc::new(BlockingLauncher {
            next_pid: AtomicU32::new(700),
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Semaphore::new(0)),
        });
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.port_span = 2;
        settings.max_processes = None;
        let supervisor = Arc::new(supervised(&settings, launcher.clone(), probe, clock));
        let alpha = supervisor.ensure("/workspace/alpha").await.unwrap();
        assert_eq!(alpha.port(), Some(settings.port_base));

        let recycling = Arc::clone(&supervisor);
        let handle = tokio::spawn(async move { recycling.recycle("/workspace/alpha").await });
        launcher.entered.notified().await;

        // While alpha's child is still shutting down its port must not be
        // handed to beta.
        let beta = supervisor.ensure("/workspace/beta").await.unwrap();
        assert_eq!(beta.port(), Some(settings.port_base + 1));

        launcher.release.add_permits(1);
        assert!(handle.await.unwrap());
        let gamma = supervisor.ensure("/workspace/gamma").await.unwrap();
        assert_eq!(gamma.port(), Some(settings.port_base));
    }
    struct PendingOnceLauncher {
        blocked: AtomicBool,
        next_pid: AtomicU32,
        entered: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl ProcessLauncher for PendingOnceLauncher {
        async fn launch(&self, _spec: LaunchSpec) -> Result<Box<dyn ManagedProcess>, String> {
            if !self.blocked.swap(true, Ordering::SeqCst) {
                self.entered.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(Box::new(FakeProcess {
                pid: self.next_pid.fetch_add(1, Ordering::SeqCst),
                alive: Arc::new(AtomicBool::new(true)),
                terminated: Arc::new(StdMutex::new(Vec::new())),
            }))
        }
    }

    #[tokio::test]
    async fn cancelling_a_spawn_releases_the_slot_and_port() {
        let launcher = Arc::new(PendingOnceLauncher {
            blocked: AtomicBool::new(false),
            next_pid: AtomicU32::new(800),
            entered: Arc::new(tokio::sync::Notify::new()),
        });
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.port_span = 1;
        settings.max_processes = Some(1);
        let supervisor = Arc::new(supervised(&settings, launcher.clone(), probe, clock));

        let pending = Arc::clone(&supervisor);
        let handle = tokio::spawn(async move { pending.ensure("/workspace/alpha").await });
        // Wait until the task reaches the never-resolving launcher call.
        launcher.entered.notified().await;
        handle.abort();
        let _ = handle.await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        {
            let state = supervisor.state.lock().await;
            assert_eq!(state.starting, 0, "cancellation leaked a starting slot");
            assert!(
                state.reserved_ports.is_empty(),
                "cancellation leaked a port"
            );
            assert!(state.processes.is_empty());
        }
        // The same port must be allocatable again, proving the rollback.
        let url = supervisor.ensure("/workspace/alpha").await.unwrap();
        assert_eq!(url.port(), Some(settings.port_base));
    }
    #[tokio::test]
    async fn a_leased_workspace_is_not_lru_evicted_mid_call() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.max_processes = Some(1);
        settings.port_span = 2;
        let supervisor = supervised(&settings, launcher, probe, clock);

        let (alpha_url, lease) = supervisor.lease("/workspace/alpha").await.unwrap();
        // B cannot evict alpha while alpha is dispatching.
        assert_eq!(
            supervisor.ensure("/workspace/beta").await,
            Err(SupervisorError::Starting)
        );
        assert_eq!(
            supervisor.endpoint("/workspace/alpha").await,
            Some(alpha_url)
        );

        drop(lease);
        // The lease release is asynchronous.
        for _ in 0..50 {
            if supervisor.ensure("/workspace/beta").await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("beta could not evict the released alpha lease");
    }

    struct BlockingProbe {
        gate: Arc<tokio::sync::Semaphore>,
        entered: Arc<tokio::sync::Notify>,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl LivenessProbe for BlockingProbe {
        async fn alive(&self, _url: &Url, _timeout: Duration, _require_success: bool) -> bool {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call == 3 {
                self.entered.notify_one();
                let _permit = self.gate.acquire().await.unwrap();
            }
            true
        }
    }

    #[tokio::test]
    async fn a_hung_liveness_probe_does_not_block_other_workspaces() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(BlockingProbe {
            gate: Arc::new(tokio::sync::Semaphore::new(0)),
            entered: Arc::new(tokio::sync::Notify::new()),
            calls: AtomicUsize::new(0),
        });
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.max_processes = None;
        settings.liveness_cache_s = 1.0;
        let supervisor = Arc::new(supervised(
            &settings,
            launcher,
            Arc::clone(&probe),
            clock.clone(),
        ));
        supervisor.ensure("/workspace/alpha").await.unwrap();
        supervisor.ensure("/workspace/beta").await.unwrap();
        clock.advance(2.0);

        let hung = Arc::clone(&supervisor);
        let pending = tokio::spawn(async move { hung.ensure("/workspace/alpha").await });
        probe.entered.notified().await;
        // Probe call 3 (alpha's warm probe) is now blocked. A new workspace
        // must still spawn because the state lock is not held across the probe.
        let gamma = tokio::time::timeout(
            Duration::from_millis(300),
            supervisor.ensure("/workspace/gamma"),
        )
        .await
        .expect("another workspace must not wait behind a hung probe")
        .unwrap();
        assert_eq!(gamma.port(), Some(settings.port_base + 2));

        probe.gate.add_permits(1);
        pending.await.unwrap().unwrap();
    }
    #[tokio::test]
    async fn an_exited_leased_process_is_not_replaced_until_the_call_releases_it() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let supervisor = supervised(
            &spec(&["serena", "--port", "{port}"]),
            launcher.clone(),
            probe,
            clock,
        );
        let (_url, lease) = supervisor.lease("/workspace/alpha").await.unwrap();
        launcher.alive.lock().unwrap()[0].store(false, Ordering::SeqCst);
        assert_eq!(
            supervisor.ensure("/workspace/alpha").await,
            Err(SupervisorError::Starting)
        );
        drop(lease);
        for _ in 0..50 {
            if supervisor.ensure("/workspace/alpha").await.is_ok() {
                assert_eq!(launcher.launches().len(), 2);
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("an exited process was not replaced after its lease released");
    }

    struct ReadyGateProbe {
        gate: Arc<tokio::sync::Semaphore>,
        entered: Arc<tokio::sync::Notify>,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl LivenessProbe for ReadyGateProbe {
        async fn alive(&self, _url: &Url, _timeout: Duration, _require_success: bool) -> bool {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                self.entered.notify_one();
                let _permit = self.gate.acquire().await.unwrap();
            }
            true
        }
    }

    #[tokio::test]
    async fn stop_during_spawn_rolls_back_the_slot_exactly_once() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(ReadyGateProbe {
            gate: Arc::new(tokio::sync::Semaphore::new(0)),
            entered: Arc::new(tokio::sync::Notify::new()),
            calls: AtomicUsize::new(0),
        });
        let clock = FakeClock::new();
        let supervisor = Arc::new(supervised(
            &spec(&["serena", "--port", "{port}"]),
            launcher,
            Arc::clone(&probe),
            clock,
        ));
        let pending = Arc::clone(&supervisor);
        let handle = tokio::spawn(async move { pending.ensure("/workspace/alpha").await });
        probe.entered.notified().await;
        supervisor.stop().await;
        probe.gate.add_permits(1);
        assert_eq!(handle.await.unwrap(), Err(SupervisorError::Stopped));
        let state = supervisor.state.lock().await;
        assert_eq!(state.starting, 0);
        assert!(state.reserved_ports.is_empty());
        assert!(state.processes.is_empty());
    }

    #[tokio::test]
    async fn a_lease_dropped_outside_the_runtime_still_releases_the_entry() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let supervisor = Arc::new(supervised(
            &spec(&["serena", "--port", "{port}"]),
            launcher,
            probe,
            clock,
        ));
        let (_url, lease) = supervisor.lease("/workspace/alpha").await.unwrap();
        std::thread::spawn(move || drop(lease)).join().unwrap();
        let state = supervisor.state.lock().await;
        assert_eq!(
            state.processes.get("/workspace/alpha").unwrap().in_flight,
            0
        );
    }
    #[tokio::test]
    async fn a_throttled_write_is_retried_without_outcome_unknown() {
        let (adapter, _) = scripted_adapter(vec![
            ok(1, json!({})),
            raw(202, ""),
            ok(
                2,
                json!({"content": [{"type": "text", "text": "Your Serena session id is 'x'"}]}),
            ),
            ok(
                3,
                json!({"content": [{"type": "text", "text": "activated"}]}),
            ),
            raw(429, "slow down"),
            ok(1, json!({})),
            raw(202, ""),
            ok(
                2,
                json!({"content": [{"type": "text", "text": "Your Serena session id is 'x'"}]}),
            ),
            ok(
                3,
                json!({"content": [{"type": "text", "text": "activated"}]}),
            ),
            ok(
                4,
                json!({"content": [{"type": "text", "text": "renamed"}], "isError": false}),
            ),
        ])
        .await;
        let result = adapter
            .call_tool_with_workspace("rename_symbol", json!({}), "/workspace/alpha")
            .await
            .expect("a 429 before execution must be retried");
        assert_eq!(result["isError"], false);
    }
    #[tokio::test]
    async fn terminating_a_dead_leader_still_reaps_its_worker_group() {
        let dir = temp_dir("leader-exit");
        let script = dir.join("leader.sh");
        let pidfile = dir.join("worker.pid");
        std::fs::write(&script, "#!/bin/sh\nsleep 30 &\necho $! > \"$1\"\nexit 0\n").unwrap();
        let launcher = TokioProcessLauncher;
        let mut process = launcher
            .launch(LaunchSpec {
                workspace: "/workspace/leader".into(),
                port: 0,
                command: vec![
                    "sh".into(),
                    script.to_string_lossy().into_owned(),
                    pidfile.to_string_lossy().into_owned(),
                ],
                env: Default::default(),
            })
            .await
            .unwrap();
        for _ in 0..100 {
            if pidfile.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let worker: i32 = std::fs::read_to_string(&pidfile)
            .expect("worker pid file")
            .trim()
            .parse()
            .unwrap();
        process.terminate().await;
        let mut gone = false;
        for _ in 0..50 {
            if unsafe { libc::kill(worker, 0) } != 0 {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            gone,
            "worker {worker} survived leader exit and group cleanup"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[tokio::test]
    async fn an_occupied_port_is_skipped_before_spawning() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let settings = spec(&["serena", "--port", "{port}"]);
        let occupied = std::net::TcpListener::bind(("127.0.0.1", settings.port_base)).unwrap();
        let supervisor = supervised(&settings, launcher, probe, clock);
        let url = supervisor.ensure("/workspace/alpha").await.unwrap();
        assert_eq!(url.port(), Some(settings.port_base + 1));
        drop(occupied);
    }

    #[tokio::test]
    async fn unusable_durations_are_rejected_without_panicking() {
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.ready_timeout_s = f64::NAN;
        assert!(SerenaSupervisor::new(
            &settings,
            FakeLauncher::new(),
            Arc::new(FakeProbe::default()),
            FakeClock::new()
        )
        .is_err());
        for value in [1e30, 1e19, 1e-20] {
            settings.ready_timeout_s = value;
            assert!(
                SerenaSupervisor::new(
                    &settings,
                    FakeLauncher::new(),
                    Arc::new(FakeProbe::default()),
                    FakeClock::new()
                )
                .is_err(),
                "ready_timeout_s={value} must be rejected"
            );
        }
        settings.ready_timeout_s = 1.0;
        settings.liveness_timeout_s = f64::INFINITY;
        assert!(SerenaSupervisor::new(
            &settings,
            FakeLauncher::new(),
            Arc::new(FakeProbe::default()),
            FakeClock::new()
        )
        .is_err());
    }
    #[tokio::test]
    async fn a_failed_initialized_notification_still_deletes_the_upstream_session() {
        let (adapter, launcher) = scripted_adapter(vec![ok(1, json!({})), raw(500, "")]).await;
        let error = adapter.list_tools().await.unwrap_err();
        assert!(
            error.message.contains("initialized notification"),
            "{error:?}"
        );
        for _ in 0..500 {
            if launcher.state.deletes.load(Ordering::SeqCst) > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("upstream session was not deleted after notification failure");
    }

    #[tokio::test]
    async fn a_tools_list_error_does_not_poison_the_catalog_cache() {
        let (adapter, _) = scripted_adapter(vec![
            ok(1, json!({})),
            raw(202, ""),
            raw(
                200,
                "{\"jsonrpc\":\"2.0\",\"id\":3,\"error\":{\"code\":-32000,\"message\":\"boom\"}}",
            ),
            ok(1, json!({})),
            raw(202, ""),
            ok(2, json!({"tools": [{"name": "find_symbol"}]})),
        ])
        .await;
        let error = adapter.list_tools().await.unwrap_err();
        assert!(error.message.contains("JSON-RPC error"), "{error:?}");
        let tools = adapter.list_tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "find_symbol");
    }
    #[tokio::test]
    async fn cancellation_keeps_the_lease_until_the_deferred_delete_finishes() {
        let (adapter, launcher) = scripted_adapter_with_delays(
            vec![
                ok(1, json!({})),
                raw(202, ""),
                ok(
                    2,
                    json!({"content": [{"type": "text", "text": "Your Serena session id is 'x'"}]}),
                ),
                ok(
                    3,
                    json!({"content": [{"type": "text", "text": "activated"}]}),
                ),
                ok(
                    4,
                    json!({"content": [{"type": "text", "text": "slow"}], "isError": false}),
                ),
            ],
            1_000,
            300,
        )
        .await;
        let call = {
            let adapter = Arc::clone(&adapter);
            tokio::spawn(async move {
                adapter
                    .call_tool_with_workspace("find_symbol", json!({}), "/workspace/alpha")
                    .await
            })
        };
        for _ in 0..500 {
            if launcher.state.posts.load(Ordering::SeqCst) >= 5 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        call.abort();
        assert!(
            call.await
                .expect_err("aborted call must not complete")
                .is_cancelled(),
            "the spawned call must be cancelled, not finish normally"
        );

        for _ in 0..500 {
            if launcher.state.delete_started.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(launcher.state.delete_started.load(Ordering::SeqCst), 1);
        // DELETE is still in flight, so the cleanup-owned lease must keep the
        // endpoint pinned and recycle must refuse.
        assert!(!adapter.supervisor().recycle("/workspace/alpha").await);

        for _ in 0..500 {
            if launcher.state.deletes.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(launcher.state.deletes.load(Ordering::SeqCst), 1);
        for _ in 0..500 {
            if adapter.supervisor().recycle("/workspace/alpha").await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("endpoint stayed pinned after the deferred DELETE completed");
    }
    #[tokio::test]
    async fn a_failed_bind_does_not_reserve_the_only_port_forever() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.port_span = 1;
        let occupied = std::net::TcpListener::bind(("127.0.0.1", settings.port_base)).unwrap();
        let supervisor = supervised(&settings, launcher, probe, clock);
        assert_eq!(
            supervisor.ensure("/workspace/alpha").await,
            Err(SupervisorError::NoPortAvailable)
        );
        drop(occupied);
        assert_eq!(
            supervisor.ensure("/workspace/alpha").await.unwrap().port(),
            Some(settings.port_base)
        );
    }

    #[tokio::test]
    async fn a_recoverable_spawn_failure_is_retried() {
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.port_span = 2;
        let root = temp_dir("spawn-retry");
        settings.allowed_roots = vec![root.to_string_lossy().into_owned()];
        let launcher = ScriptedLauncher::new(vec![
            ok(1, json!({})),
            raw(202, ""),
            ok(
                2,
                json!({"content": [{"type": "text", "text": "Your Serena session id is 'x'"}]}),
            ),
            ok(
                3,
                json!({"content": [{"type": "text", "text": "activated"}]}),
            ),
            ok(
                4,
                json!({"content": [{"type": "text", "text": "found"}], "isError": false}),
            ),
        ]);
        let supervisor = Arc::new(
            SerenaSupervisor::new(
                &settings,
                launcher,
                Arc::new(FakeProbe {
                    alive: AtomicBool::new(true),
                    ..Default::default()
                }),
                FakeClock::new(),
            )
            .unwrap(),
        );
        let adapter =
            SerenaWorkspaceAdapter::with_supervisor(&settings, Arc::clone(&supervisor), 2.0)
                .unwrap();
        // Occupy the first candidate so the first launcher bind fails and the
        // retry has to select the next port.
        let occupied = std::net::TcpListener::bind(("127.0.0.1", settings.port_base)).unwrap();
        let result = adapter
            .call_tool_with_workspace("find_symbol", json!({}), "/workspace/alpha")
            .await;
        drop(occupied);
        assert!(
            result.is_ok(),
            "recoverable spawn failure must retry: {result:?}"
        );
        assert_eq!(
            supervisor
                .endpoint("/workspace/alpha")
                .await
                .unwrap()
                .port(),
            Some(settings.port_base + 1)
        );
    }

    #[tokio::test]
    async fn a_tools_page_without_a_tools_array_is_not_cached() {
        let (adapter, _) = scripted_adapter(vec![
            ok(1, json!({})),
            raw(202, ""),
            ok(2, json!({})),
            ok(1, json!({})),
            raw(202, ""),
            ok(2, json!({"tools": []})),
        ])
        .await;
        let error = adapter.list_tools().await.unwrap_err();
        assert!(error.message.contains("tools array"), "{error:?}");
        let tools = adapter.list_tools().await.unwrap();
        assert!(tools.is_empty());
    }
}
