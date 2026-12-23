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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::Mutex;
use url::Url;

use crate::backend::{BackendAdapter, BackendError, ObservedCall};
use crate::error::TypedError;
use crate::registry::SerenaSupervisorSpec;
use crate::serena_freshness::{
    busy_to_backend, drain_spool_for_authorized, GitWorktreeProbe, PrepareError, RecoveryError,
    RecoveryOutcome, WorkspaceBusy, WorkspaceRuntime, WorkspaceRuntimeConfig, WorktreeProbe,
};

pub const WORKSPACE_QUERY_PARAMETER: &str = "workspace";
pub const AUTH_CHECK_TIMEOUT: Duration = Duration::from_secs(2);
/// Successful authorization results are reused for this long. The check runs
/// on every workspace-scoped request (recall, retain, search), and each miss
/// spawns two `git` processes per allowed root plus a canonicalize, so an
/// uncached check is both a per-call tax and a 503 risk when the host is
/// loaded. A short TTL keeps revocation latency bounded.
pub const AUTH_CACHE_TTL: Duration = Duration::from_secs(60);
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
    cache_ttl: Duration,
    cache: StdMutex<HashMap<String, CachedAuthorization>>,
    /// Test-only delay applied after the filesystem check, to exercise the
    /// difference between check-start and insertion-time cache expiry.
    #[cfg(test)]
    test_check_delay: Option<Duration>,
}

struct CachedAuthorization {
    workspace: String,
    expires: Instant,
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
            cache_ttl: AUTH_CACHE_TTL,
            cache: StdMutex::new(HashMap::new()),
            #[cfg(test)]
            test_check_delay: None,
        })
    }

    /// Test hook for the bounded authorization check (the deployed value is
    /// configurable through `auth_timeout_s` and defaults to five seconds).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Override how long a successful authorization stays cached. A zero TTL
    /// disables the cache.
    pub fn with_cache_ttl(mut self, cache_ttl: Duration) -> Self {
        self.cache_ttl = cache_ttl;
        self
    }

    #[cfg(test)]
    pub fn with_check_delay(mut self, delay: Duration) -> Self {
        self.test_check_delay = Some(delay);
        self
    }

    fn cached(&self, key: &str) -> Option<String> {
        if self.cache_ttl.is_zero() {
            return None;
        }
        let cache = self.cache.lock().ok()?;
        let entry = cache.get(key)?;
        (entry.expires > Instant::now()).then(|| entry.workspace.clone())
    }

    fn remember(&self, key: &str, workspace: &str, observed_at: Instant) {
        if self.cache_ttl.is_zero() {
            return;
        }
        if let Ok(mut cache) = self.cache.lock() {
            let now = Instant::now();
            cache.retain(|_, entry| entry.expires > now);
            cache.insert(
                key.to_string(),
                CachedAuthorization {
                    workspace: workspace.to_string(),
                    // Expiry is measured from when the check observed the
                    // filesystem, not from insertion, so a slow check cannot
                    // extend the revocation bound past the promised TTL.
                    expires: observed_at + self.cache_ttl,
                },
            );
        }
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
        if let Some(cached) = self.cached(trimmed) {
            return Ok(cached);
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
        let authorized = if self.roots.iter().any(|root| root == &requested) {
            requested.to_string_lossy().into_owned()
        } else {
            let remaining = self
                .timeout
                .saturating_sub(started.elapsed())
                .max(Duration::from_nanos(1));
            match linked_worktree_of(&requested, &self.roots, remaining).await {
                Ok(true) => requested.to_string_lossy().into_owned(),
                Ok(false) => {
                    return Err(WorkspaceAuthError::Denied(
                        "workspace is outside the configured Serena root allowlist".into(),
                    ))
                }
                Err(()) => return Err(WorkspaceAuthError::Timeout),
            }
        };
        #[cfg(test)]
        if let Some(delay) = self.test_check_delay {
            tokio::time::sleep(delay).await;
        }
        self.remember(trimmed, &authorized, started);
        Ok(authorized)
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
            let _ = tokio::time::timeout(TERMINATE_GRACE, self.child.wait()).await;
        }
        // Retain group ownership until the group is gone so a leader-first
        // exit cannot leave workers behind. The final wait is bounded: a child
        // that cannot be reaped must not hold shutdown/recovery forever.
        self.kill_group(libc::SIGKILL);
        let _ = tokio::time::timeout(TERMINATE_GRACE, self.child.wait()).await;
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
        let session_id = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        // A 200 header is not liveness: a stalled process can send headers
        // and stop before the JSON-RPC body. The request timeout bounds this
        // read; only a matching initialize result counts.
        let body = response.text().await.unwrap_or_default();
        if let Some(session_id) = session_id {
            let _ = self
                .client
                .delete(url.clone())
                .header("mcp-session-id", session_id)
                .timeout(Duration::from_secs(2))
                .send()
                .await;
        }
        let has_initialize_result = parse_payloads(body.as_bytes())
            .map(|payloads| {
                payloads.iter().any(|payload| {
                    payload.get("id").and_then(Value::as_u64) == Some(1)
                        && payload.get("result").is_some()
                })
            })
            .unwrap_or(false);
        if require_success {
            (200..300).contains(&status) && has_initialize_result
        } else {
            status < 600 && has_initialize_result
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorError {
    Stopped,
    NoPortAvailable,
    Starting,
    /// Every process slot holds a live workspace served more recently than
    /// `lru_min_age_s`, so eviction is refused. The carried budget is the
    /// oldest idle incumbent's remaining time to eligibility — the honest
    /// retry hint for a newcomer, which can be minutes (not the ~20s spawn
    /// budget that plain `Starting` implies).
    EvictionRefused {
        retry_after_ms: u64,
    },
    Spawn(String),
    NotReady,
    /// The caller's per-call wait budget (issue #353) ran out while waiting
    /// for workspace availability: the per-workspace key lock, the activation
    /// lock, or the pre-spawn check (remaining budget below one spawn cost).
    /// The carried budget is the resolved call-wait timeout — upper-bound
    /// honest: never shorter than actual recovery.
    WaitBudgetExceeded {
        retry_after_ms: u64,
    },
    /// The workspace observed `restart_loop_threshold` consecutive failed
    /// starts and is inside the restart-loop cooldown. The carried budget is
    /// the cooldown (`ready_timeout_s + TERMINATE_GRACE + 5`), after which
    /// exactly one spawn attempt is permitted.
    RestartLoop {
        retry_after_ms: u64,
    },
}

impl SupervisorError {
    pub fn message(&self) -> String {
        match self {
            SupervisorError::Stopped => "Serena supervisor is stopped".into(),
            SupervisorError::NoPortAvailable => "no free supervisor ports".into(),
            SupervisorError::Starting => "all Serena process slots are busy; retry".into(),
            SupervisorError::EvictionRefused { retry_after_ms } => format!(
                "all Serena process slots hold recently served workspaces; retry in {}s",
                std::cmp::max(1, retry_after_ms.div_ceil(1000))
            ),
            SupervisorError::Spawn(message) => message.clone(),
            SupervisorError::NotReady => "Serena did not answer MCP initialize".into(),
            SupervisorError::WaitBudgetExceeded { retry_after_ms } => format!(
                "Serena call-wait budget exceeded while waiting for the workspace; retry in {}s",
                std::cmp::max(1, retry_after_ms.div_ceil(1000))
            ),
            SupervisorError::RestartLoop { retry_after_ms } => format!(
                "Serena restart loop detected for this workspace; retry in {}s",
                std::cmp::max(1, retry_after_ms.div_ceil(1000))
            ),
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

/// A retired process whose endpoint may still be referenced by a lease that
/// has not connected yet. Its port stays reserved until those leases drop.
struct RetiredLease {
    port: u16,
    in_flight: usize,
    /// Recovery/termination finished; the last lease may now release the port.
    cleanup_done: bool,
}

/// Per-call wait budget for the Serena tool-call path (issue #353). Bounds
/// only the *waits* for workspace availability — the per-workspace key lock,
/// the activation lock, and the cold-spawn pre-check — never the warm fast
/// path, and never by cancelling an in-flight spawn. The deadline spans the
/// adapter's retry attempts for one client call.
#[derive(Clone)]
pub struct CallWaitBudget {
    deadline: tokio::time::Instant,
    /// The spawn's actual consumption for the pre-spawn check (issue #353):
    /// `ready_timeout_s + TERMINATE_GRACE + settle_s` — eviction grace,
    /// readiness wait, and the post-lease settle sleep. The additional +5s
    /// probe margin of the budget floor is *not* part of this comparison:
    /// it is the slack that guarantees a fresh caller (budget == floor)
    /// always affords exactly one cold spawn even after the sub-second
    /// pre-check overhead. A caller whose remaining budget is below the
    /// spawn's own cost is refused before spending anything.
    spawn_cost: Duration,
    retry_after_ms: u64,
}

impl CallWaitBudget {
    /// `call_wait` is the resolved budget (`max(explicit, spawn_cost)`);
    /// `retry_after_ms` advertises that same budget — upper-bound honest:
    /// never shorter than actual recovery.
    pub fn new(call_wait: Duration, spawn_cost: Duration) -> Self {
        debug_assert!(call_wait >= spawn_cost);
        Self {
            deadline: tokio::time::Instant::now() + call_wait,
            spawn_cost,
            retry_after_ms: call_wait.as_millis() as u64,
        }
    }

    fn remaining(&self) -> Duration {
        self.deadline
            .saturating_duration_since(tokio::time::Instant::now())
    }

    /// A copy with the pre-spawn affordability cost reduced by the
    /// termination grace: the caller has already recycled this workspace's
    /// process, so a replacement spawn cannot charge the eviction grace
    /// again (CodeRabbit, PR #354 — do not charge completed teardown
    /// against the remaining spawn cost). Callers that did not recycle keep
    /// the full cost: their cold start may still need to evict another
    /// process.
    ///
    /// Overshoot bound: if the recycled process exited instantly (the grace
    /// was never consumed) and the replacement then evicts a peer under cap
    /// pressure, the call can overshoot its deadline by at most
    /// 2 x TERMINATE_GRACE. This is accepted under the budget's documented
    /// invariant: the budget is admission control, and a spawn that has
    /// started is never cancelled; `retry_after_ms` still advertises the
    /// full call-wait budget.
    fn relaxed_after_teardown(&self) -> Self {
        Self {
            deadline: self.deadline,
            spawn_cost: self.spawn_cost.saturating_sub(TERMINATE_GRACE),
            retry_after_ms: self.retry_after_ms,
        }
    }
}

#[derive(Default)]
struct SupervisorState {
    processes: HashMap<String, Entry>,
    retiring: HashMap<(String, u64), RetiredLease>,
    reserved_ports: HashSet<u16>,
    starting: usize,
    /// Hung enteries whose cleanup/recovery task is still being registered or
    /// running. Shutdown waits for this count to reach zero.
    retirements: usize,
    stopped: bool,
    next_generation: u64,
    /// Consecutive failed starts per workspace, counted only on budgeted
    /// call paths (issue #353): explicit `Spawn`/`NotReady` returns, plus
    /// young deaths observed at the entry fast path or preserved by a
    /// budgeted cap-pressure reclaim of another workspace's exited young
    /// entry (issue #363). Cancellation-induced rollbacks,
    /// `NoPortAvailable`, `Starting`, `EvictionRefused`, and `Stopped`
    /// never count; unbudgeted callers (prewarm, evict_idle, watchdog)
    /// never count. The counter counts failed
    /// *starts*, not failed calls: one call may increment it twice.
    failed_starts: HashMap<String, u32>,
    /// Restart-loop cooldown expiry (`clock.now()` timestamp) per workspace.
    /// The tool-call refusal gate is the conjunction
    /// `failed_starts >= threshold && now < restart_loop_until`, so a
    /// post-cooldown attempt is permitted without any transition write; a
    /// new failure re-arms the window, a successful insert clears both maps
    /// (unless a fresh young-death marker says the cycle is still live,
    /// #363), and a live entry that survives past the restart window also
    /// clears both maps at its next touch (a proven healthy run interrupts
    /// the consecutive-failure accounting, CodeRabbit PR #364). The gate is
    /// consulted only once the warm fast path cannot serve, and identically
    /// by the tool-call and `tools/list` catalog lanes — the catalog lane
    /// must stay a recovery path when the catalog has never been fetched
    /// (CodeRabbit, PR #364).
    restart_loop_until: HashMap<String, f64>,
    /// `clock.now()` timestamp of the last young death observed on a
    /// budgeted path (issue #363) — at the entry fast path or via a
    /// budgeted cap-pressure reclaim of another workspace's exited young
    /// entry. A successful insert inside one restart-loop window of a
    /// young death keeps the accounting (the replacement spawning cleanly
    /// must not erase the cycle it is part of, including across calls and
    /// other removal paths); an entry that survives past the window clears
    /// the marker (together with the failure count) — its death would be
    /// normal lifecycle, not a failed start.
    young_death_at: HashMap<String, f64>,
}

type RecoveryTask = (u64, tokio::task::JoinHandle<()>);

pub struct SerenaSupervisor {
    command: Vec<String>,
    recovery_command: Vec<String>,
    env: std::collections::BTreeMap<String, String>,
    port_base: u16,
    port_span: u16,
    idle_ttl_s: f64,
    /// Minimum `last_used` age before a workspace is eligible as the LRU
    /// victim under process-cap pressure (see `SerenaSupervisorSpec`).
    lru_min_age_s: f64,
    ready_timeout_s: Duration,
    liveness_timeout_s: Duration,
    liveness_cache_s: f64,
    max_processes: Option<usize>,
    /// Consecutive failed starts before restart-loop refusal (issue #353).
    restart_loop_threshold: u32,
    /// Restart-loop cooldown: `ready_timeout_s + TERMINATE_GRACE + 5`.
    restart_cooldown: Duration,
    launcher: Arc<dyn ProcessLauncher>,
    probe: Arc<dyn LivenessProbe>,
    clock: Arc<dyn Clock>,
    state: Arc<Mutex<SupervisorState>>,
    key_locks: StdMutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Workspaces whose deployment recovery hook is still running. `ensure`
    /// refuses to spawn a replacement until the hook clears this marker.
    recovering: Arc<StdMutex<HashSet<String>>>,
    /// Cleanup tasks owned by `stop()` so shutdown cannot return while a
    /// recovery hook or port release is still running.
    recoveries: Arc<StdMutex<HashMap<String, RecoveryTask>>>,
    recovery_seq: AtomicU64,
    stopped: Arc<AtomicBool>,
    watchdog: StdMutex<Option<tokio::task::JoinHandle<()>>>,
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

fn release_lease(state: &mut SupervisorState, key: &str, generation: u64) {
    let retired_key = (key.to_string(), generation);
    if let Some(retired) = state.retiring.get_mut(&retired_key) {
        retired.in_flight = retired.in_flight.saturating_sub(1);
        if retired.in_flight == 0 && retired.cleanup_done {
            let port = retired.port;
            state.retiring.remove(&retired_key);
            state.reserved_ports.remove(&port);
        }
        return;
    }
    if let Some(entry) = state.processes.get_mut(key) {
        if entry.generation == generation {
            entry.in_flight = entry.in_flight.saturating_sub(1);
        }
    }
}

impl Drop for SerenaLease {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        if let Ok(mut state) = self.state.try_lock() {
            release_lease(&mut state, &self.key, self.generation);
            return;
        }
        let state = Arc::clone(&self.state);
        let key = self.key.clone();
        let generation = self.generation;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut state = state.lock().await;
                release_lease(&mut state, &key, generation);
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
        if spec.restart_loop_threshold == 0 {
            return Err("restart_loop_threshold must be at least 1".to_string());
        }
        let restart_cooldown = ready_timeout_s + TERMINATE_GRACE + Duration::from_secs(5);
        Ok(Self {
            command: spec.command.clone(),
            recovery_command: spec.recovery_command.clone(),
            env: spec.env.clone(),
            port_base: spec.port_base,
            port_span: spec.port_span,
            idle_ttl_s: spec.idle_ttl_s,
            lru_min_age_s: spec.lru_min_age_s,
            ready_timeout_s,
            liveness_timeout_s,
            liveness_cache_s: spec.liveness_cache_s,
            max_processes: spec.max_processes,
            restart_loop_threshold: spec.restart_loop_threshold,
            restart_cooldown,
            launcher,
            probe,
            clock,
            state: Arc::new(Mutex::new(SupervisorState::default())),
            key_locks: StdMutex::new(HashMap::new()),
            recovering: Arc::new(StdMutex::new(HashSet::new())),
            recoveries: Arc::new(StdMutex::new(HashMap::new())),
            recovery_seq: AtomicU64::new(1),
            stopped: Arc::new(AtomicBool::new(false)),
            watchdog: StdMutex::new(None),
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

    /// Start the periodic liveness sweep. Python's `serena_liveness.py` runs
    /// out of band; this is the in-process equivalent for supervised
    /// workspaces so an idle hung child is detected within the configured
    /// cache interval even when no caller arrives.
    pub fn start_watchdog(self: &Arc<Self>, interval: Duration) {
        if interval.is_zero() || tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let mut watchdog = self
            .watchdog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if watchdog.is_some() {
            return;
        }
        let weak = Arc::downgrade(self);
        *watchdog = Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                let Some(supervisor) = weak.upgrade() else {
                    return;
                };
                supervisor.probe_all().await;
            }
        }));
    }

    /// Retire a hung entry and, when configured, run the deployment recovery
    /// hook. The port reservation and `recovering` marker stay set until both
    /// termination and the hook finish, so no replacement or sibling can be
    /// targeted by a stale workspace/port/pid command. The task owns cleanup,
    /// so cancelling the caller cannot leak the port.
    fn begin_recovery(&self, key: &str, entry: Entry) {
        let workspace = key.to_string();
        let port = entry.port;
        let generation = entry.generation;
        let retired_key = (workspace.clone(), generation);
        // A reaped child reports pid 0. Never render `{pid}` as 0: `kill 0`
        // signals the caller's whole process group, including the gateway.
        let pid = entry.process.pid();
        let pid = (pid != 0).then_some(pid);
        let command = self.recovery_command.clone();
        let targets_pid = command.iter().any(|argument| argument.contains("{pid}"));
        let run_hook = !command.is_empty()
            && !self.stopped.load(Ordering::SeqCst)
            && !(targets_pid && pid.is_none());
        self.recovering
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(workspace.clone());
        let recovering = Arc::clone(&self.recovering);
        let recoveries = Arc::clone(&self.recoveries);
        let state = Arc::clone(&self.state);
        let stopped = Arc::clone(&self.stopped);
        let task_workspace = workspace.clone();
        let token = self.recovery_seq.fetch_add(1, Ordering::SeqCst);
        let mut recovery_tasks = self
            .recoveries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let handle = tokio::spawn(async move {
            // Run the hook while the retired child still owns its PID, like
            // Python's --on-hang watchdog. Afterwards terminate reaps it. If
            // shutdown started meanwhile, skip the hook.
            if run_hook && !stopped.load(Ordering::SeqCst) {
                Self::run_recovery_command_command(command, &task_workspace, port, pid).await;
            }
            let mut entry = entry;
            entry.process.terminate().await;
            {
                let mut state = state.lock().await;
                state.retirements = state.retirements.saturating_sub(1);
                // Keep the port until both cleanup and every stale lease are
                // done. With no stale lease, cleanup releases it now.
                let release_now = match state.retiring.get_mut(&retired_key) {
                    Some(retired) => {
                        retired.cleanup_done = true;
                        retired.in_flight == 0
                    }
                    None => true,
                };
                if release_now {
                    state.retiring.remove(&retired_key);
                    state.reserved_ports.remove(&port);
                }
            }
            recovering
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&task_workspace);
            let mut tasks = recoveries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if tasks
                .get(&task_workspace)
                .is_some_and(|(registered, _)| *registered == token)
            {
                tasks.remove(&task_workspace);
            }
        });
        recovery_tasks.insert(workspace, (token, handle));
    }

    async fn retire_hung_locked(&self, key: &str, generation: u64) -> bool {
        let entry = {
            let mut state = self.state.lock().await;
            if state.stopped {
                return false;
            }
            let matched = state
                .processes
                .get(key)
                .is_some_and(|entry| entry.generation == generation);
            if !matched {
                return false;
            }
            let entry = state.processes.remove(key).expect("matched entry");
            state.reserved_ports.insert(entry.port);
            if entry.in_flight > 0 {
                state.retiring.insert(
                    (key.to_string(), entry.generation),
                    RetiredLease {
                        port: entry.port,
                        in_flight: entry.in_flight,
                        cleanup_done: false,
                    },
                );
            }
            state.retirements += 1;
            entry
        };
        self.begin_recovery(key, entry);
        true
    }

    async fn probe_all(&self) {
        type ProbeCandidate = (String, u64, Url);
        type ExitedEntry = (String, u64);
        let (candidates, exited): (Vec<ProbeCandidate>, Vec<ExitedEntry>) = {
            let mut state = self.state.lock().await;
            if state.stopped {
                return;
            }
            let now = self.clock.now();
            let mut candidates = Vec::new();
            let mut exited = Vec::new();
            for (key, entry) in &mut state.processes {
                if entry.process.has_exited() {
                    exited.push((key.clone(), entry.generation));
                    continue;
                }
                let cold = now - entry.started_at < self.ready_timeout_s.as_secs_f64();
                if !cold && now - entry.last_probe >= self.liveness_cache_s {
                    candidates.push((key.clone(), entry.generation, entry.url.clone()));
                }
            }
            (candidates, exited)
        };
        for (key, generation) in exited {
            let lock = self.key_lock(&key);
            let _guard = lock.lock().await;
            let entry = {
                let mut state = self.state.lock().await;
                if state.stopped {
                    continue;
                }
                if state
                    .processes
                    .get(&key)
                    .is_some_and(|entry| entry.generation == generation)
                {
                    let entry = state.processes.remove(&key).expect("matched entry");
                    state.reserved_ports.insert(entry.port);
                    if entry.in_flight > 0 {
                        state.retiring.insert(
                            (key.clone(), entry.generation),
                            RetiredLease {
                                port: entry.port,
                                in_flight: entry.in_flight,
                                cleanup_done: false,
                            },
                        );
                    }
                    Some(entry)
                } else {
                    None
                }
            };
            if let Some(entry) = entry {
                self.begin_recovery(&key, entry);
            }
        }
        // Probe due workspaces concurrently: one hung workspace must not delay
        // detection of another by its full timeout.
        let probes = candidates
            .into_iter()
            .map(|(key, generation, url)| async move {
                // Serialize with ensure's probe for this workspace. Re-check after
                // acquiring the lock: another caller may have just proved it.
                let lock = self.key_lock(&key);
                let _guard = lock.lock().await;
                let still_due = {
                    let mut state = self.state.lock().await;
                    let now = self.clock.now();
                    match state.processes.get_mut(&key) {
                        Some(entry)
                            if entry.generation == generation
                                && now - entry.last_probe >= self.liveness_cache_s =>
                        {
                            !entry.process.has_exited()
                        }
                        _ => false,
                    }
                };
                if !still_due {
                    return;
                }
                let alive = self.probe.alive(&url, self.liveness_timeout_s, false).await;
                {
                    let mut state = self.state.lock().await;
                    if let Some(entry) = state.processes.get_mut(&key) {
                        if entry.generation == generation {
                            entry.last_probe = self.clock.now();
                        }
                    }
                }
                if !alive {
                    let _ = self.retire_hung_locked(&key, generation).await;
                }
            });
        futures::future::join_all(probes).await;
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
        excluded: &HashSet<u16>,
    ) -> Option<u16> {
        let used: HashSet<u16> = state
            .processes
            .values()
            .map(|entry| entry.port)
            .chain(state.reserved_ports.iter().copied())
            .collect();
        (0..span)
            .map(|offset| base.saturating_add(offset))
            .find(|port| !used.contains(port) && !excluded.contains(port))
    }

    async fn wait_ready(&self, url: &Url, process: &mut dyn ManagedProcess) -> bool {
        let deadline = tokio::time::Instant::now() + self.ready_timeout_s;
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

    /// Run the deployment recovery argv after a bounded liveness failure.
    /// This is the Rust equivalent of Python's `--on-hang` command: the
    /// supervisor still retires and respawns the child, so a failing command
    /// cannot leave the workspace permanently hung.
    async fn run_recovery_command_command(
        command: Vec<String>,
        workspace: &str,
        port: u16,
        pid: Option<u32>,
    ) {
        let Some((program, arguments)) = command.split_first() else {
            return;
        };
        let program = render_argument_with_pid(program, workspace, port, pid);
        let arguments: Vec<String> = arguments
            .iter()
            .map(|argument| render_argument_with_pid(argument, workspace, port, pid))
            .collect();
        eprintln!(
            "engram-mcp: Serena liveness failed for {workspace}; running recovery command {program:?}"
        );
        let mut command = tokio::process::Command::new(&program);
        command
            .args(&arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .process_group(0);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                eprintln!("engram-mcp: Serena recovery command failed for {workspace}: {error}");
                return;
            }
        };
        let pgid = child.id().unwrap_or(0) as i32;
        match tokio::time::timeout(Duration::from_secs(60), child.wait()).await {
            Ok(Ok(status)) if status.success() => {
                eprintln!("engram-mcp: Serena recovery command succeeded for {workspace}");
            }
            Ok(Ok(status)) => {
                eprintln!(
                    "engram-mcp: Serena recovery command exited with {status} for {workspace}"
                );
            }
            Ok(Err(error)) => {
                eprintln!("engram-mcp: Serena recovery command failed for {workspace}: {error}");
            }
            Err(_) => {
                // The hook owns a process group, so a timed-out helper cannot
                // outlive the recovery and hold the Serena port.
                if pgid > 0 {
                    unsafe {
                        libc::kill(-pgid, libc::SIGKILL);
                    }
                }
                let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
                eprintln!("engram-mcp: Serena recovery command timed out for {workspace}");
            }
        }
        // A successful leader can still leave workers in its process group.
        // Reap the whole group so a replacement is never started alongside it.
        if pgid > 0 {
            unsafe {
                libc::kill(-pgid, libc::SIGTERM);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }

    async fn retire(entry: &mut Entry) {
        entry.process.terminate().await;
    }

    /// Count one failed start and arm the restart-loop cooldown when the
    /// threshold is reached. Only budgeted call paths (tool calls and the
    /// `tools/list` catalog lane) count here: explicit `Spawn`/`NotReady`
    /// returns, plus young deaths observed at the entry fast path (issue
    /// #363 — an entry younger than the restart window dying is a start
    /// that readiness already blessed and lost). All reads/writes of both
    /// maps happen under the state mutex and per-key spawns are serialized
    /// by the key lock, so the threshold crossing is atomic.
    async fn record_failed_start(&self, key: &str) {
        self.record_start_failure(key, false).await;
    }

    /// Count a young death and mark it (issue #363): the accounting clear
    /// on a later successful insert is suppressed while the marker is
    /// fresh (inside one restart-loop window), so start-then-die cycles
    /// accumulate across calls and other removal paths instead of erasing
    /// on the first clean respawn.
    async fn record_young_death(&self, key: &str) {
        self.record_start_failure(key, true).await;
    }

    /// Shared accounting for one failed start — threshold arming, plus the
    /// young-death marker insert when requested — under a single state
    /// lock, so the threshold crossing is atomic.
    async fn record_start_failure(&self, key: &str, young_death: bool) {
        let now = self.clock.now();
        let mut state = self.state.lock().await;
        Self::record_start_failure_locked(
            &mut state,
            key,
            now,
            young_death,
            self.restart_loop_threshold,
            self.restart_cooldown.as_secs_f64(),
        );
    }

    /// Lock-held core of the failed-start accounting. The cap-pressure
    /// pre-pass calls this inline under the state lock so the observation
    /// lands atomically with the entry's removal: a concurrent budgeted
    /// call for the reclaimed key cannot insert-and-clear between the
    /// removal and the recording (CodeRabbit, PR #364 round 3).
    fn record_start_failure_locked(
        state: &mut SupervisorState,
        key: &str,
        now: f64,
        young_death: bool,
        threshold: u32,
        cooldown_secs: f64,
    ) {
        if young_death {
            state.young_death_at.insert(key.to_string(), now);
        }
        let count = state.failed_starts.entry(key.to_string()).or_insert(0);
        *count += 1;
        if *count >= threshold {
            state
                .restart_loop_until
                .insert(key.to_string(), now + cooldown_secs);
        }
    }

    /// Fresh young-death marker for this key: an insert now is part of a
    /// live start-then-die cycle and must not clear the accounting.
    /// Callers must hold the state lock.
    fn young_death_fresh(state: &SupervisorState, key: &str, now: f64, window: f64) -> bool {
        state
            .young_death_at
            .get(key)
            .copied()
            .is_some_and(|observed| now - observed < window)
    }

    /// The restart-loop refusal gate (issues #353/#363): the conjunction
    /// `failed_starts >= threshold && now < restart_loop_until` — once the
    /// cooldown expires the gate opens without any transition write, so
    /// exactly one spawn attempt is permitted; a new failure re-arms the
    /// window via `record_failed_start` and the carried budget is the full
    /// cooldown (an upper bound, never shorter than actual recovery), not
    /// the remaining window. Both the tool-call lane and the `tools/list`
    /// catalog lane use the same conjunction: a permanently-latched probe
    /// would leave a never-fetched catalog unrecoverable until a gateway
    /// restart, because unroutable serena tools cannot reach the tool-call
    /// lane that clears it (CodeRabbit, PR #364). Probes stay bounded and
    /// self-limiting: at most one spawn per cooldown window per requester
    /// budget.
    async fn restart_loop_refusal(&self, key: &str) -> Option<u64> {
        let state = self.state.lock().await;
        let count = state.failed_starts.get(key).copied().unwrap_or(0);
        if count < self.restart_loop_threshold {
            return None;
        }
        let now = self.clock.now();
        match state.restart_loop_until.get(key).copied() {
            Some(until) if now < until => Some(self.restart_cooldown.as_millis() as u64),
            _ => None,
        }
    }

    pub async fn ensure(&self, workspace: &str) -> Result<Url, SupervisorError> {
        self.ensure_with_budget(workspace, None).await
    }

    /// Ensure a workspace process, bounded by the caller's per-call wait
    /// budget (issue #353). With `None` (prewarm, lifecycle) the behavior
    /// is exactly the historical unbounded form. The budget bounds only the
    /// key-lock acquisition wait and the cold-spawn pre-check; it never
    /// cancels a spawn the caller already started, so the
    /// rollback-kill-restart-loop hazard cannot occur. Budgeted callers
    /// (tool calls and the `tools/list` catalog lane, #363) also count
    /// failed starts — explicit `Spawn`/`NotReady` and young deaths — and
    /// consult the restart-loop gate once the entry fast path cannot serve.
    pub async fn ensure_with_budget(
        &self,
        workspace: &str,
        budget: Option<&CallWaitBudget>,
    ) -> Result<Url, SupervisorError> {
        let key = normalize_path(Path::new(workspace))
            .to_string_lossy()
            .into_owned();
        let lock = self.key_lock(&key);
        let _key_guard = match budget {
            // The warm fast path never consults the budget: tokio's Timeout
            // polls the lock once before the deadline, so a free lock is
            // acquired instantly even with zero remaining, while a lock held
            // by a peer's in-flight spawn refuses at the deadline.
            Some(budget) => {
                match tokio::time::timeout(budget.remaining(), Arc::clone(&lock).lock_owned()).await
                {
                    Ok(guard) => guard,
                    Err(_) => {
                        return Err(SupervisorError::WaitBudgetExceeded {
                            retry_after_ms: budget.retry_after_ms,
                        })
                    }
                }
            }
            None => Arc::clone(&lock).lock_owned().await,
        };

        loop {
            if self
                .recovering
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains(&key)
            {
                return Err(SupervisorError::Starting);
            }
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
                        let started_at = entry.started_at;
                        let cold = now - started_at < self.ready_timeout_s.as_secs_f64();
                        let probe_due = !cold && now - entry.last_probe >= self.liveness_cache_s;
                        let url = entry.url.clone();
                        let generation = entry.generation;
                        let mut warm_return = false;
                        if probe_due {
                            probe = Some((url.clone(), generation));
                        } else {
                            entry.last_used = now;
                            warm_return = true;
                        }
                        // A live entry that outlived the restart-loop window
                        // has proven itself: clear the young-death marker
                        // AND the carried failure count — a healthy run
                        // this long interrupts the consecutive-failure
                        // accounting, so a later single failure counts
                        // fresh instead of tripping a stale near-threshold
                        // count (#363, CodeRabbit PR #364 round 2). Its
                        // eventual death is normal lifecycle.
                        if now - started_at >= self.restart_cooldown.as_secs_f64() {
                            state.young_death_at.remove(&key);
                            state.failed_starts.remove(&key);
                            state.restart_loop_until.remove(&key);
                        }
                        if warm_return {
                            return Ok(url);
                        }
                    }
                }
            }

            if let Some((url, generation)) = probe {
                // Never probe while holding the global state lock: one hung
                // Serena must not stall every other workspace.
                let alive = self.probe.alive(&url, self.liveness_timeout_s, false).await;
                let mut state = self.state.lock().await;
                if state.stopped {
                    return Err(SupervisorError::Stopped);
                }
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
                // A hung listener must be recycled even while a request is
                // leased to it: that request is exactly the hang this probe
                // exists to break. The lease release later is generation-
                // checked and becomes a no-op.
                let entry = state.processes.remove(&key).expect("matched entry");
                state.reserved_ports.insert(entry.port);
                if entry.in_flight > 0 {
                    state.retiring.insert(
                        (key.clone(), entry.generation),
                        RetiredLease {
                            port: entry.port,
                            in_flight: entry.in_flight,
                            cleanup_done: false,
                        },
                    );
                }
                state.retirements += 1;
                drop(state);
                // Termination, optional hook, port release and marker removal
                // are owned by one detached task. Every ensure for this
                // workspace returns Starting until it finishes.
                self.begin_recovery(&key, entry);
                return Err(SupervisorError::Starting);
            }

            if let Some(entry) = retire {
                // Young death on a budgeted path (issue #363): an entry
                // younger than the restart-loop window dying is a start
                // that readiness already blessed and lost. Register the
                // detached retirement cleanup BEFORE any accounting await,
                // so request cancellation cannot strand the reserved port
                // (CodeRabbit, PR #364); the count is best-effort after
                // it. An established process dying is normal lifecycle —
                // not counted, and its replacement's insert clears as
                // before. Unbudgeted callers (prewarm, lifecycle) never
                // count.
                let died_young = budget.is_some()
                    && self.clock.now() - entry.started_at < self.restart_cooldown.as_secs_f64();
                let _ = spawn_retire(Arc::clone(&self.state), entry).await;
                if died_young {
                    self.record_young_death(&key).await;
                }
                continue;
            }

            // Restart-loop gate (issues #353/#363), consulted only once the
            // fast path above cannot serve: a warm entry must never be
            // refused by accounting (a young-death cycle can leave a live
            // entry with an armed cooldown). Both lanes use the same
            // cooldown-window conjunction, so the catalog probe remains a
            // recovery path when the catalog has never been fetched.
            if budget.is_some() {
                if let Some(retry_after_ms) = self.restart_loop_refusal(&key).await {
                    return Err(SupervisorError::RestartLoop { retry_after_ms });
                }
            }

            // Pre-spawn affordability check (issue #353): placed after the
            // entry fast path (a warm entry returns above and never consults
            // the budget) but before any reclaim/eviction work, so a refused
            // caller never evicts or terminates a peer first. Runs under the
            // key lock. A caller that cannot afford one full spawn
            // (eviction grace + readiness + settle are all inside
            // `spawn_cost`) fails fast; a peer's in-flight spawn is never
            // cancelled. A caller that has already completed its own
            // teardown passes with the grace-relaxed cost
            // (`CallWaitBudget::relaxed_after_teardown`).
            if let Some(budget) = budget {
                if budget.remaining() < budget.spawn_cost {
                    return Err(SupervisorError::WaitBudgetExceeded {
                        retry_after_ms: budget.retry_after_ms,
                    });
                }
            }
            // A cap-pressure newcomer must not be stalled by another
            // workspace's exited-but-not-yet-swept entry: the age-gated
            // victim search below would skip it while it is young, even
            // though its process is gone and its slot is dead weight.
            // Reclaim exited idle entries first (mirroring the fast-path
            // reclaim above: remove + reserve the port, never touching
            // state.retiring), then re-run the loop so the cap pressure is
            // re-evaluated with fresh counts before any live incumbent is
            // considered as a victim. The freed slot is usable by the next
            // loop pass because spawn_retire is awaited (releasing the port
            // reservation) before the retry, below.
            // `has_exited` is a non-blocking try_wait, so calling it per
            // entry here is safe under the state lock, unlike the socket
            // liveness probe which must never run while holding it.
            if let Some(max) = self.max_processes {
                let mut reclaimed: Vec<Entry> = Vec::new();
                {
                    let mut state = self.state.lock().await;
                    if state.processes.len() + state.starting + state.retiring.len() >= max {
                        let now = self.clock.now();
                        let mut exited: Vec<String> = Vec::new();
                        for (key, entry) in state.processes.iter_mut() {
                            if entry.in_flight == 0 && entry.process.has_exited() {
                                exited.push(key.clone());
                            }
                        }
                        for key in exited {
                            if let Some(entry) = state.processes.remove(&key) {
                                state.reserved_ports.insert(entry.port);
                                // A budgeted caller reclaiming another
                                // workspace's exited YOUNG entry preserves
                                // the pending young-death observation for
                                // that key, recorded ATOMICALLY WITH THE
                                // REMOVAL under this lock (CodeRabbit, PR
                                // #364 round 3): a concurrent budgeted
                                // call for the reclaimed key cannot
                                // insert-and-clear between the removal
                                // and the recording. Unbudgeted sweeps
                                // (evict_idle, watchdog) stay exempt from
                                // counting; established entries dying are
                                // normal lifecycle either way.
                                if budget.is_some()
                                    && now - entry.started_at < self.restart_cooldown.as_secs_f64()
                                {
                                    Self::record_start_failure_locked(
                                        &mut state,
                                        &key,
                                        now,
                                        true,
                                        self.restart_loop_threshold,
                                        self.restart_cooldown.as_secs_f64(),
                                    );
                                }
                                reclaimed.push(entry);
                            }
                        }
                    }
                }
                if !reclaimed.is_empty() {
                    // Start every entry's cleanup before the first await:
                    // spawn_retire spawns its task eagerly, so all
                    // terminations and port releases are in flight before
                    // this future can be cancelled between awaits. A
                    // cancellation here abandons the wait, never the
                    // cleanup. Awaiting the handles before the loop retry
                    // keeps port reuse deterministic. The accounting
                    // already landed under the lock above; there is no
                    // await between the removal, the recording, and this
                    // cleanup registration.
                    let mut handles = Vec::with_capacity(reclaimed.len());
                    for entry in reclaimed {
                        handles.push(spawn_retire(Arc::clone(&self.state), entry));
                    }
                    for handle in handles {
                        let _ = handle.await;
                    }
                    continue;
                }
            }
            break;
        }

        let mut state = self.state.lock().await;
        let victim = match self.max_processes {
            Some(max) if state.processes.len() + state.starting + state.retiring.len() >= max => {
                // Evict only an idle LIVE entry that has been unused for at
                // least lru_min_age_s. A younger entry belongs to a session
                // that was served recently: evicting it forces a full
                // restart + language-server warmup on its next call, which
                // is the thrash cycle issue #344 diagnosed. (Exited entries
                // never reach this search: the pre-pass above already
                // reclaimed them.) When every live idle entry is younger
                // than the threshold, refuse instead: the caller surfaces a
                // typed busy error whose retry budget is the oldest idle
                // incumbent's remaining time to eligibility (issue #345),
                // and an incumbent becomes evictable as soon as it ages
                // past the threshold.
                let now = self.clock.now();
                let victim_key = state
                    .processes
                    .iter()
                    .filter(|(_, entry)| {
                        entry.in_flight == 0 && now - entry.last_used >= self.lru_min_age_s
                    })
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
                    None => {
                        // Three distinct "no victim" causes. (a) A slot is
                        // starting or retiring: pressure may relieve itself
                        // in milliseconds, so plain Starting (the spawn-
                        // budget wait) is the honest hint — an lru-derived
                        // budget of up to lru_min_age_s would overstate it.
                        // (b) Idle entries exist but all are younger than
                        // lru_min_age_s: the honest budget is the oldest
                        // idle incumbent's remaining time to eligibility
                        // (bounded by the threshold itself), rounded up per
                        // the #346 contract. (c) Nothing is idle at all: a
                        // call is about to finish and plain Starting is
                        // accurate.
                        if state.starting > 0 || !state.retiring.is_empty() {
                            return Err(SupervisorError::Starting);
                        }
                        let oldest_idle_last_used = state
                            .processes
                            .iter()
                            .filter(|(_, entry)| entry.in_flight == 0)
                            .map(|(_, entry)| entry.last_used)
                            .fold(None::<f64>, |acc, last_used| {
                                Some(match acc {
                                    Some(min) => min.min(last_used),
                                    None => last_used,
                                })
                            });
                        return match oldest_idle_last_used {
                            Some(oldest) => {
                                let max_idle_age = (now - oldest).max(0.0);
                                let wait = self.lru_min_age_s - max_idle_age;
                                let bounded = wait.clamp(0.0, self.lru_min_age_s);
                                Err(SupervisorError::EvictionRefused {
                                    retry_after_ms: (bounded * 1000.0).ceil() as u64,
                                })
                            }
                            None => Err(SupervisorError::Starting),
                        };
                    }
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
            let mut unavailable = HashSet::new();
            loop {
                let Some(candidate) =
                    Self::next_port(&state, self.port_base, self.port_span, &unavailable)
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
                        // An external listener owns this port. Exclude it for
                        // this allocation attempt only, so a later launch can
                        // retry it after the listener exits.
                        unavailable.insert(candidate);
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
                if budget.is_some() {
                    self.record_failed_start(&key).await;
                }
                return Err(SupervisorError::Spawn(message));
            }
        }

        let url = match Url::parse(&format!("http://127.0.0.1:{port}/mcp")) {
            Ok(url) => url,
            Err(error) => {
                reservation.rollback().await;
                if budget.is_some() {
                    self.record_failed_start(&key).await;
                }
                return Err(SupervisorError::Spawn(error.to_string()));
            }
        };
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
            if budget.is_some() {
                self.record_failed_start(&key).await;
            }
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
        // A working start ends any restart-loop accounting for this key —
        // unless a fresh young-death marker says this insert is part of a
        // live start-then-die cycle (#363, CodeRabbit PR #364): the marker
        // survives other removal paths and call boundaries, so a
        // replacement spawning cleanly cannot erase a cycle it did not
        // observe. Prewarm and other unbudgeted inserts keep their
        // always-clear form (the historical escape hatch); a stale marker
        // (older than one restart window) is dropped with the clear.
        let young_death_fresh_now = budget.is_some()
            && Self::young_death_fresh(
                &state,
                &key,
                self.clock.now(),
                self.restart_cooldown.as_secs_f64(),
            );
        if !young_death_fresh_now {
            state.young_death_at.remove(&key);
            state.failed_starts.remove(&key);
            state.restart_loop_until.remove(&key);
        }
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
        self.lease_internal(workspace, None).await
    }

    /// Lease bounded by the caller's per-call wait budget (issue #353). The
    /// budget is the tool-call path's equivalent of the freshness queue's
    /// `CALL_QUEUE_TIMEOUT` discipline: waits for a starting/restarting
    /// instance fail fast with an honest, retryable budget instead of
    /// queueing through entire restart cycles.
    pub async fn lease_with_budget(
        &self,
        workspace: &str,
        budget: &CallWaitBudget,
    ) -> Result<(Url, SerenaLease), SupervisorError> {
        self.lease_internal(workspace, Some(budget)).await
    }

    async fn lease_internal(
        &self,
        workspace: &str,
        budget: Option<&CallWaitBudget>,
    ) -> Result<(Url, SerenaLease), SupervisorError> {
        let key = normalize_path(Path::new(workspace))
            .to_string_lossy()
            .into_owned();
        for _ in 0..2 {
            // The ensure call only guarantees a live process exists. Read the
            // URL from the exact entry we increment so an evict/respawn
            // between the two locks cannot return a stale endpoint.
            let _ = self.ensure_with_budget(workspace, budget).await?;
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
        self.recycle_checked_with_budget(workspace, None).await
    }

    /// Recycle with the freshness path's per-workspace key-lock wait bounded
    /// by the caller's budget (issue #363): a peer's in-flight spawn can no
    /// longer stall the recycle indefinitely. The lock wait is capped so a
    /// full spawn still fits afterwards: the reserve is the entire
    /// `spawn_cost`, covering both the post-teardown relaxed pre-check
    /// (`spawn_cost - TERMINATE_GRACE`) and the termination grace the
    /// awaited teardown itself consumes. A caller refused here never tears
    /// anything down — the refusal happens before the recycle.
    pub async fn recycle_checked_with_budget(
        &self,
        workspace: &str,
        budget: Option<&CallWaitBudget>,
    ) -> Result<bool, SupervisorError> {
        let key = normalize_path(Path::new(workspace))
            .to_string_lossy()
            .into_owned();
        let lock = self.key_lock(&key);
        let _key_guard = match budget {
            // Mirror the ensure gate's poll-once semantics: a free lock is
            // acquired instantly even with nothing remaining to reserve.
            Some(budget) => {
                let wait = budget.remaining().saturating_sub(budget.spawn_cost);
                match tokio::time::timeout(wait, Arc::clone(&lock).lock_owned()).await {
                    Ok(guard) => guard,
                    Err(_) => {
                        return Err(SupervisorError::WaitBudgetExceeded {
                            retry_after_ms: budget.retry_after_ms,
                        })
                    }
                }
            }
            None => Arc::clone(&lock).lock_owned().await,
        };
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
        // Make shutdown final first: no new recovery hook may start, and every
        // in-flight cleanup task is awaited so its port and marker are gone.
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(watchdog) = self
            .watchdog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            watchdog.abort();
        }
        // Fence ensure/probe_all before waiting for recovery tasks: both paths
        // check this state under the lock, so no new recovery can be inserted
        // after the drain below.
        {
            let mut state = self.state.lock().await;
            state.stopped = true;
        }
        loop {
            let recoveries: Vec<tokio::task::JoinHandle<()>> = self
                .recoveries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .drain()
                .map(|(_, (_, handle))| handle)
                .collect();
            if recoveries.is_empty() {
                // Yield once so a task that was already past its stopped
                // check can publish itself before the final drain.
                tokio::task::yield_now().await;
                if self
                    .recoveries
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .is_empty()
                {
                    let idle = {
                        let state = self.state.lock().await;
                        state.retirements == 0 && state.retiring.is_empty()
                    };
                    if idle {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                continue;
            }
            for handle in recoveries {
                let _ = handle.await;
            }
        }
        let entries: Vec<Entry> = {
            let mut state = self.state.lock().await;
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
    render_argument_with_pid(argument, workspace, port, None)
}

fn render_argument_with_pid(
    argument: &str,
    workspace: &str,
    port: u16,
    pid: Option<u32>,
) -> String {
    // PID 0 means "the current process group" to kill(2); never render it.
    let pid = pid.filter(|pid| *pid != 0);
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
        } else if let Some(pid) = pid {
            if let Some(tail) = candidate.strip_prefix("{pid}") {
                rendered.push_str(&pid.to_string());
                rest = tail;
            } else {
                rendered.push('{');
                rest = &candidate[1..];
            }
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
    /// Keeps the endpoint generation pinned until the detached DELETE ends.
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
                let _lease = lease;
                let _ = client
                    .delete(url)
                    .header("mcp-session-id", id)
                    .timeout(Duration::from_secs(2))
                    .send()
                    .await;
            });
        }
    }
}

struct UpstreamFailure {
    message: String,
    /// The request may have reached Serena before this failure.
    dispatched: bool,
    /// A supervisor-computed recovery budget carried through the failure
    /// (CodeRabbit, PR #354): the readiness lease's WaitBudgetExceeded,
    /// RestartLoop, or EvictionRefused error knows its own honest retry
    /// delay, which the freshness wrap must advertise instead of falling
    /// back to the activation budget. `None` on failures that carry no
    /// budget; callers fall back to `activation_retry_ms()`.
    retry_after_ms: Option<u64>,
}

impl UpstreamFailure {
    fn before_dispatch(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            dispatched: false,
            retry_after_ms: None,
        }
    }

    fn dispatched(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            dispatched: true,
            retry_after_ms: None,
        }
    }

    fn before_dispatch_with_retry(message: impl Into<String>, retry_after_ms: u64) -> Self {
        Self {
            message: message.into(),
            dispatched: false,
            retry_after_ms: Some(retry_after_ms),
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
    watchdog_interval: Duration,
    /// Cap startup prewarm at the supervisor process budget so a large
    /// allowlist cannot spawn-and-evict the same slots repeatedly.
    prewarm_limit: usize,
    /// Resolved per-call wait budget (issue #353):
    /// `max(explicit call_wait_timeout_s, ready_timeout_s + TERMINATE_GRACE +
    /// settle_s + 5)` — one full restart+warmup cycle. Bounds the tool-call
    /// path's waits for workspace availability; the freshness path keeps its
    /// own queue/activation budgets.
    call_wait: Duration,
    /// One spawn cost (`ready_timeout_s + TERMINATE_GRACE + settle_s`),
    /// independent of an explicit `call_wait_timeout_s`. Passed to the
    /// supervisor's pre-spawn check as the minimum remaining budget a caller
    /// must have before starting a cold spawn; the budget floor's +5s probe
    /// margin is deliberately excluded so a fresh caller always passes.
    spawn_cost: Duration,
    /// Startup-prewarm allowlist (issue #355): `None` prewarms every allowed
    /// root (unchanged default); `Some(set)` prewarms only the listed roots
    /// (an empty set prewarms nothing). Prewarm-only — authorization still
    /// comes from `allowed_roots`, and excluded roots spawn on demand.
    prewarm_roots: Option<HashSet<PathBuf>>,
    /// Workspaces whose prewarm has been started and not yet adopted by a
    /// first activation. Adoption is one-shot even when readiness fails.
    prewarmed: Arc<StdMutex<HashSet<String>>>,
    runtimes: Arc<StdMutex<HashMap<String, Arc<WorkspaceRuntime>>>>,
    generations: Arc<StdMutex<HashMap<String, u64>>>,
}

impl SerenaWorkspaceAdapter {
    /// Retry budget for flushing errors whose recovery is a fresh
    /// activation/readiness cycle: the floored activation deadline in
    /// `self.freshness` (spawn budget + terminate grace + settle margin).
    /// Callers advertise this instead of TypedError's 1s floor so client
    /// retry cadence matches the actual restart + language-server warmup.
    /// Resolved through the same Duration conversion `WorkspaceRuntime` uses,
    /// so extreme or programmatically-invalid values fall back to the
    /// documented default instead of saturating or truncating differently.
    fn activation_retry_ms(&self) -> u64 {
        Duration::try_from_secs_f64(self.freshness.activation_deadline_s)
            .unwrap_or(crate::serena_freshness::ACTIVATION_DEADLINE)
            .as_millis() as u64
    }

    /// Honest retry budget for a supervisor lease failure: the refused-
    /// eviction wait when the supervisor computed one (issue #345), otherwise
    /// the activation budget.
    fn supervisor_retry_ms(&self, error: &SupervisorError) -> u64 {
        match error {
            SupervisorError::EvictionRefused { retry_after_ms }
            | SupervisorError::WaitBudgetExceeded { retry_after_ms }
            | SupervisorError::RestartLoop { retry_after_ms } => *retry_after_ms,
            _ => self.activation_retry_ms(),
        }
    }

    /// Map a catalog-lane supervisor failure to an explicit, retryable
    /// backend error (issue #363). Budget-carrying refusals are typed
    /// `workspace_flushing` with the gate's honest retry budget; every other
    /// failure keeps the historical transient form with the activation
    /// budget appended to the message, because the tools/list aggregation
    /// carries only the message string into `backend_errors` — the typed
    /// payload never reaches this lane's response.
    fn catalog_probe_error(&self, error: SupervisorError) -> BackendError {
        let message = format!("could not start Serena catalog probe: {}", error.message());
        match &error {
            SupervisorError::EvictionRefused { retry_after_ms }
            | SupervisorError::WaitBudgetExceeded { retry_after_ms }
            | SupervisorError::RestartLoop { retry_after_ms } => BackendError::transient(message)
                .typed(
                    TypedError::flushing()
                        .in_workspace(self.catalog_workspace.clone())
                        .with_retry_after_ms(*retry_after_ms),
                ),
            _ => {
                let retry_after_ms = self.supervisor_retry_ms(&error);
                BackendError::transient(format!(
                    "{message}; retry in {}s",
                    std::cmp::max(1, retry_after_ms.div_ceil(1000))
                ))
            }
        }
    }

    /// Convert a supervisor error into a prepare failure, carrying the
    /// refused-eviction budget through to the freshness wrap. The call-wait
    /// and restart-loop budgets (issue #353) are carried the same way: each
    /// gate advertises its own recovery budget instead of falling back to
    /// the activation deadline.
    fn prepare_error(error: SupervisorError) -> PrepareError {
        match error {
            SupervisorError::EvictionRefused { retry_after_ms } => {
                let message = SupervisorError::EvictionRefused { retry_after_ms }.message();
                PrepareError {
                    message,
                    retry_after_ms: Some(retry_after_ms),
                }
            }
            SupervisorError::WaitBudgetExceeded { retry_after_ms }
            | SupervisorError::RestartLoop { retry_after_ms } => PrepareError {
                message: error.message(),
                retry_after_ms: Some(retry_after_ms),
            },
            other => PrepareError::budgetless(other.message()),
        }
    }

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
            Arc::new(StdMutex::new(HashSet::new())),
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
        prewarmed: Arc<StdMutex<HashSet<String>>>,
    ) -> Result<Self, String> {
        let authorizer = Arc::new(
            SerenaWorkspaceAuthorizer::new(&spec.allowed_roots)?
                .with_timeout(Duration::from_secs_f64(spec.auth_timeout_s)),
        );
        let catalog_workspace = authorizer
            .catalog_workspace()
            .ok_or_else(|| "Serena supervisor requires at least one allowed root".to_string())?;
        let prewarm_roots = match &spec.prewarm_roots {
            Some(entries) => {
                let mut resolved = HashSet::new();
                for entry in entries {
                    let normalized = normalize_path(&expand_home(entry.trim()));
                    if !authorizer.roots().contains(&normalized) {
                        return Err(format!(
                            "Serena prewarm_roots entry {entry:?} must appear in allowed_roots"
                        ));
                    }
                    resolved.insert(normalized);
                }
                Some(resolved)
            }
            None => None,
        };
        // Issue #355 / CodeRabbit PR #357: Project::prewarm runs the catalog
        // refresh (list_tools leases this workspace) BEFORE workspace
        // prewarm, so the probe's process holds a slot under
        // `max_processes` with `lru_min_age_s` eviction protection while
        // prewarm runs. With a nonempty allowlist, probe an allowlisted
        // root so the catalog probe cannot strand the budget on an
        // excluded root and refuse the allowlisted roots' prewarm. `None`
        // and an empty allowlist keep the first allowed root, unchanged.
        // The probe result is workspace-independent: the catalog is cached
        // once per backend route and served for every workspace already.
        let catalog_workspace = match &prewarm_roots {
            Some(allowed) if !allowed.is_empty() => authorizer
                .roots()
                .iter()
                .find(|root| allowed.contains(*root))
                .map(|root| root.to_string_lossy().into_owned())
                .unwrap_or(catalog_workspace),
            _ => catalog_workspace,
        };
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
        let spool_dir = spec.freshness.spool_dir.as_deref().map(expand_home);
        let barrier_dir = spec
            .freshness
            .barrier_dir
            .as_deref()
            .map(expand_home)
            .or_else(|| spool_dir.as_ref().map(|spool| spool.join(".barrier")));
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
            probe_timeout_s: spec.freshness.probe_timeout_s,
            barrier_dir,
            spool_dir,
        };
        // Per-call wait budget (issue #353). The spawn cost is what a cold
        // spawn actually consumes (readiness + eviction grace + settle); the
        // resolved call-wait budget is max(explicit, spawn cost + 5s probe
        // margin), so a budget smaller than one spawn is unexpressible by
        // design while a fresh caller always affords exactly one cold spawn.
        // Defense-in-depth: registry validation caps every Duration-consuming
        // component (settle_s and the queue/activation/barrier/readiness/
        // probe/ready/liveness timeouts, plus the explicit call-wait, all at
        // MAX_SUPERVISOR_TIMEOUT_S; `liveness_cache_s` and `lru_min_age_s`
        // are float-compared and uncapped); only the floored sums below can
        // exceed the cap, by amounts trivially Instant-safe. A pathological
        // programmatic spec could still overflow Duration resolution; the
        // fallback below degrades to ACTIVATION_DEADLINE — accepted, since
        // only direct code construction can express it.
        let spawn_cost_s =
            spec.ready_timeout_s + TERMINATE_GRACE.as_secs_f64() + spec.freshness.settle_s;
        let spawn_cost = Duration::try_from_secs_f64(spawn_cost_s)
            .unwrap_or(crate::serena_freshness::ACTIVATION_DEADLINE);
        let call_wait_timeout_s = spec
            .call_wait_timeout_s
            .unwrap_or(spawn_cost_s + 5.0)
            .max(spawn_cost_s + 5.0);
        let call_wait = Duration::try_from_secs_f64(call_wait_timeout_s).unwrap_or(spawn_cost);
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
            watchdog_interval: Duration::try_from_secs_f64(spec.liveness_cache_s)
                .unwrap_or(Duration::from_secs(30)),
            prewarm_limit: spec
                .max_processes
                .unwrap_or(SerenaSupervisorSpec::DEFAULT_MAX_PROCESSES),
            call_wait,
            spawn_cost,
            prewarm_roots,
            prewarmed,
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
        match drain_spool_for_authorized(directory, &roots, &mut |workspace| {
            self.runtime_for(workspace)
        }) {
            Ok(applied) if applied > 0 => {
                eprintln!("engram-mcp: drained {applied} startup Serena invalidation event(s)");
            }
            Ok(_) => {}
            Err(error) => {
                eprintln!("engram-mcp: startup Serena spool drain failed (will retry on admission): {error}");
            }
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
        budget: &CallWaitBudget,
    ) -> Result<(), PrepareError> {
        // A clean first activation may reuse the process startup prewarm
        // already launched. A refresh after any observed mutation still
        // recycles, because the LSP must be restarted for freshness.
        let first_activation = runtime.epoch() == 0 && runtime.active_transactions().is_empty();
        // Adoption is one-shot and consumed even if readiness later fails, so
        // the next attempt always recycles a process that already failed
        // activation. A marker inserted before the prewarm await also adopts
        // an in-flight startup.
        let adopt_prewarm = first_activation
            && self
                .prewarmed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(workspace);
        let mut recycled = false;
        if !adopt_prewarm {
            self.prewarmed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(workspace);
            // Refuse before tearing down a live process: a caller that cannot
            // afford the upcoming teardown + replacement must not strand the
            // workspace cold (CodeRabbit PR #354, fresh-eyes round). The full
            // spawn cost is charged here because the teardown grace is still
            // upcoming; the post-teardown lease below charges the
            // grace-relaxed cost.
            if budget.remaining() < budget.spawn_cost {
                return Err(PrepareError {
                    message: SupervisorError::WaitBudgetExceeded {
                        retry_after_ms: budget.retry_after_ms,
                    }
                    .message(),
                    retry_after_ms: Some(budget.retry_after_ms),
                });
            }
            recycled = self
                .supervisor
                .recycle_checked_with_budget(workspace, Some(budget))
                .await
                .map_err(Self::prepare_error)?;
            if recycled {
                runtime.runtime_lost();
            }
        }
        // The recycle already spent the termination grace on this workspace's
        // teardown, so the replacement spawn cannot charge the eviction grace
        // again (CodeRabbit, PR #354): relax the pre-spawn affordability
        // cost. Callers that did not recycle (recycled == false, or the
        // adopt-prewarm path) keep the full cost — their cold start may
        // still need to evict a peer.
        let budget = if recycled {
            budget.relaxed_after_teardown()
        } else {
            budget.clone()
        };
        let (_url, _lease) = self
            .supervisor
            .lease_with_budget(workspace, &budget)
            .await
            .map_err(Self::prepare_error)?;
        if self.freshness.settle_s > 0.0 {
            let settle = Duration::try_from_secs_f64(self.freshness.settle_s).map_err(|_| {
                PrepareError::budgetless("settle_s is not a representable duration")
            })?;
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

    /// The retry budget for a readiness failure: the supervisor-computed
    /// value carried through `UpstreamFailure` when there is one, the
    /// activation budget otherwise (CodeRabbit, PR #354). Kept as a named
    /// helper so the typed-response consumption is pinned by tests and its
    /// absence is dead code the clippy gate catches.
    fn readiness_retry_ms(&self, failure: &UpstreamFailure) -> u64 {
        failure
            .retry_after_ms
            .unwrap_or_else(|| self.activation_retry_ms())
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
        timeout: Duration,
        mut lease: Option<SerenaLease>,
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
        budget: &CallWaitBudget,
    ) -> Result<(), UpstreamFailure> {
        let (url, lease) = self
            .supervisor
            .lease_with_budget(workspace, budget)
            .await
            .map_err(|error| {
                // Carry the supervisor's own recovery budget (call-wait,
                // restart-loop cooldown, or refused-eviction wait) so the
                // freshness wrap advertises it instead of the activation
                // budget (CodeRabbit, PR #354).
                UpstreamFailure::before_dispatch_with_retry(
                    error.message(),
                    self.supervisor_retry_ms(&error),
                )
            })?;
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
        let (session, _fallback_lease) = self.open(url, timeout, lease).await?;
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
        serving_generation: &mut Option<u64>,
    ) -> Result<Value, BackendError> {
        if name == "activate_project" {
            return Ok(intercept_activate_project(workspace));
        }
        let read_only = is_serena_read_only_tool(name);
        // One budget spans the whole client call (issue #353): admission,
        // activation, readiness, pinning, and the adapter's ≤2 forward
        // attempts all draw from it. It bounds only the *waits* for
        // workspace availability — never the warm fast path and never the
        // upstream tool execution itself (that stays governed by
        // `timeout_seconds`).
        let budget = CallWaitBudget::new(self.call_wait, self.spawn_cost);
        if !self.freshness_enabled {
            // Python only probes/epoch-fences when invalidation is configured.
            // Unconfigured #286 deployments keep their historical behavior.
            return self
                .forward_scoped(
                    None,
                    workspace,
                    name,
                    arguments,
                    read_only,
                    serving_generation,
                    None,
                    &budget,
                )
                .await;
        }
        let runtime = self.runtime_for(workspace);
        self.reconcile_generation(&runtime, workspace).await?;
        let mut admission = runtime.admit_reconciled().await.map_err(busy_to_backend)?;
        if runtime.needs_refresh(&admission) {
            let prepare = self.prepare_workspace(&runtime, workspace, &budget);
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
                    self.readiness_for_workspace(&runtime, workspace, &budget),
                )
                .await;
                match readiness {
                    Ok(Ok(())) => {
                        runtime.reconfirm(&admission).map_err(busy_to_backend)?;
                        readiness_fence.committed = true;
                    }
                    Ok(Err(error)) => {
                        runtime.mark_flushing();
                        // A readiness failure that knows its recovery budget
                        // (the readiness lease's supervisor error) advertises
                        // it; every other readiness failure recovers via a
                        // fresh activation, so the activation budget is the
                        // honest fallback (CodeRabbit, PR #354).
                        let retry_after_ms = self.readiness_retry_ms(&error);
                        return Err(BackendError::transient(error.message).typed(
                            TypedError::flushing()
                                .in_workspace(workspace.to_string())
                                .with_epoch(runtime.epoch())
                                .with_retry_after_ms(retry_after_ms),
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
                                .with_epoch(runtime.epoch())
                                .with_retry_after_ms(self.activation_retry_ms()),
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
        let (_pinned_url, pinned_lease) = self
            .supervisor
            .lease_with_budget(workspace, &budget)
            .await
            .map_err(|error| {
                BackendError::transient(format!(
                    "could not pin Serena for {workspace}: {}",
                    error.message()
                ))
                .typed(
                    TypedError::flushing()
                        .in_workspace(workspace.to_string())
                        .with_epoch(runtime.epoch())
                        .with_retry_after_ms(self.supervisor_retry_ms(&error)),
                )
            })?;
        if self.observe_generation(&runtime, workspace, pinned_lease.generation()) {
            return Err(busy_to_backend(WorkspaceBusy::flushing_with_retry(
                workspace,
                Some(runtime.epoch()),
                self.activation_retry_ms(),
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
            .forward_scoped(
                Some(&runtime),
                workspace,
                name,
                arguments,
                read_only,
                serving_generation,
                Some(pinned_lease.generation()),
                &budget,
            )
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

    #[allow(clippy::too_many_arguments)]
    async fn forward_scoped(
        &self,
        runtime: Option<&WorkspaceRuntime>,
        workspace: &str,
        name: &str,
        arguments: Value,
        read_only: bool,
        serving_generation: &mut Option<u64>,
        expected_generation: Option<u64>,
        budget: &CallWaitBudget,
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
            let (url, lease) = self
                .supervisor
                .lease_with_budget(workspace, budget)
                .await
                .map_err(|error| {
                    BackendError::transient(format!(
                        "could not start Serena for {workspace}: {}",
                        error.message()
                    ))
                    .typed(
                        TypedError::flushing()
                            .in_workspace(workspace.to_string())
                            .with_retry_after_ms(self.supervisor_retry_ms(&error)),
                    )
                })?;
            if expected_generation.is_some_and(|expected| lease.generation() != expected) {
                return Err(busy_to_backend(WorkspaceBusy::flushing_with_retry(
                    workspace,
                    Some(0),
                    self.activation_retry_ms(),
                )));
            }
            if let Some(runtime) = runtime {
                if self.observe_generation(runtime, workspace, lease.generation()) {
                    // The supervisor replaced the process after admission.
                    // Never dispatch against an unproven generation; the next
                    // call refreshes and re-proves it.
                    return Err(busy_to_backend(WorkspaceBusy::flushing_with_retry(
                        workspace,
                        Some(runtime.epoch()),
                        self.activation_retry_ms(),
                    )));
                }
            }
            let outcome = if self.activation_required && !project_agnostic {
                let lock = self.activation_lock(workspace);
                // The activation lock is the last unbounded queue on the call
                // path (issue #353): a peer's activate_project can hold it
                // for a full cold start. A caller whose budget cannot cover
                // the wait fails fast with the honest retry budget instead
                // of queueing through the peer's restart cycle.
                let _guard =
                    match tokio::time::timeout(budget.remaining(), Arc::clone(&lock).lock_owned())
                        .await
                    {
                        Ok(guard) => guard,
                        Err(_) => {
                            return Err(busy_to_backend(WorkspaceBusy::flushing_with_retry(
                                workspace,
                                runtime.map(|runtime| runtime.epoch()),
                                budget.retry_after_ms,
                            )))
                        }
                    };
                // The process may have retired while this call waited for the
                // activation lock. Never connect to a URL whose generation is
                // no longer current; its port may already be reused.
                if self.supervisor.generation(workspace).await != Some(lease.generation()) {
                    return Err(busy_to_backend(WorkspaceBusy::flushing_with_retry(
                        workspace,
                        Some(0),
                        self.activation_retry_ms(),
                    )));
                }
                *serving_generation = Some(lease.generation());
                self.call_once(&url, workspace, name, arguments.clone(), true, lease)
                    .await
            } else {
                if self.supervisor.generation(workspace).await != Some(lease.generation()) {
                    return Err(busy_to_backend(WorkspaceBusy::flushing_with_retry(
                        workspace,
                        Some(0),
                        self.activation_retry_ms(),
                    )));
                }
                *serving_generation = Some(lease.generation());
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
            self.open(url, self.timeout, Some(lease))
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
        // The catalog lane is budgeted like a tool call (issue #363): one
        // wait budget spans the lease's waits, so a cycling catalog
        // workspace fails fast with a typed, retryable error instead of
        // chaining unbounded key-lock waits and spawns behind the
        // serialized refresh. The lane shares the tool-call restart-loop
        // gate (cooldown-window conjunction, one attempt per window), so
        // it stays a recovery path when the catalog has never been
        // fetched — a latched probe would leave a cold catalog
        // unrecoverable until a gateway restart (CodeRabbit, PR #364).
        let budget = CallWaitBudget::new(self.call_wait, self.spawn_cost);
        let (url, lease) = self
            .supervisor
            .lease_with_budget(&self.catalog_workspace, &budget)
            .await
            .map_err(|error| self.catalog_probe_error(error))?;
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
        let mut serving_generation = None;
        self.call_tool_scoped(workspace, name, arguments, &mut serving_generation)
            .await
    }

    async fn call_tool_with_workspace_observed(
        &self,
        name: &str,
        arguments: Value,
        workspace: &str,
    ) -> ObservedCall {
        let mut serving_generation = None;
        let result = self
            .call_tool_scoped(workspace, name, arguments, &mut serving_generation)
            .await;
        ObservedCall {
            result,
            upstream_generation: serving_generation,
        }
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

    async fn prewarm_workspaces(&self) -> Vec<(String, String)> {
        let mut failures = Vec::new();
        // The prewarm allowlist (issue #355) only narrows which authorized
        // roots get a startup instance; authorization and on-demand spawns
        // are unchanged. Filter before the budget cap so excluded roots do
        // not consume `prewarm_limit` slots.
        for root in self
            .authorizer
            .roots()
            .iter()
            .filter(|root| {
                self.prewarm_roots
                    .as_ref()
                    .is_none_or(|allowed| allowed.contains(*root))
            })
            .take(self.prewarm_limit)
        {
            let workspace = root.to_string_lossy().into_owned();
            // Mark before the await so a call arriving during startup adopts
            // the in-flight prewarm instead of recycling it.
            self.prewarmed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(workspace.clone());
            if let Err(error) = self.supervisor.ensure(&workspace).await {
                self.prewarmed
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&workspace);
                failures.push((workspace, error.message()));
            }
        }
        failures
    }

    fn start_watchdog(&self) {
        Arc::clone(&self.supervisor).start_watchdog(self.watchdog_interval);
    }

    fn admin_identity(&self) -> Option<[usize; 4]> {
        Some([
            Arc::as_ptr(&self.supervisor) as usize,
            Arc::as_ptr(&self.runtimes) as usize,
            Arc::as_ptr(&self.generations) as usize,
            Arc::as_ptr(&self.prewarmed) as usize,
        ])
    }

    fn needs_admin_token(&self) -> bool {
        self.freshness_enabled
    }

    async fn shutdown(&self) {
        // Flush durable invalidation events before the process owner stops, so
        // a mutation observed just before shutdown is not lost by the next
        // process generation. Existing runtimes cover authorized linked
        // worktrees as well as configured roots.
        let existing: Vec<Arc<WorkspaceRuntime>> = self
            .runtimes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect();
        for runtime in existing {
            match runtime.drain_spool() {
                Ok(applied) if applied > 0 => eprintln!(
                    "engram-mcp: flushed {applied} Serena invalidation event(s) for {} at shutdown",
                    runtime.workspace()
                ),
                Ok(_) => {}
                Err(error) => eprintln!(
                    "engram-mcp: could not flush Serena invalidation events for {} at shutdown: {error}",
                    runtime.workspace()
                ),
            }
        }
        self.supervisor.stop().await;
    }

    async fn upstream_generation(&self, workspace: &str) -> Option<u64> {
        // Prefer the live process. If it died during the call, report the last
        // generation this adapter observed so the failure still identifies the
        // upstream that served it instead of a null generation.
        match self.supervisor.generation(workspace).await {
            Some(generation) => Some(generation),
            None => self
                .generations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(workspace)
                .copied(),
        }
    }

    async fn apply_workspace_event(&self, event: &Value) -> Result<Option<Value>, BackendError> {
        if !self.freshness_enabled {
            return Ok(None);
        }
        let workspace = event
            .get("workspace")
            .and_then(Value::as_str)
            .ok_or_else(|| BackendError::permanent("workspace is required"))?;
        let runtime = self.runtime_for(workspace);
        let outcome = runtime
            .apply_event(event)
            .map_err(BackendError::permanent)?;
        Ok(Some(json!({
            "workspace": runtime.workspace(),
            "epoch": outcome.epoch,
            "state": outcome.state.as_str(),
            "applied": outcome.applied,
            "reason": outcome.reason,
        })))
    }

    async fn recover_workspace(
        &self,
        workspace: &str,
        transaction_id: Option<&str>,
        force: bool,
    ) -> Result<Option<RecoveryOutcome>, BackendError> {
        if !self.freshness_enabled {
            return Ok(None);
        }
        let runtime = self.runtime_for(workspace);
        let (cleared, epoch) = runtime
            .recover(transaction_id, force)
            .await
            .map_err(|error| match error {
                RecoveryError::Busy(busy) => busy_to_backend(busy),
                RecoveryError::Storage(message) => BackendError::permanent(message),
            })?;
        Ok(Some(RecoveryOutcome {
            workspace: runtime.workspace().to_string(),
            cleared,
            epoch,
        }))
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
        /// Issue #363 cells: the process reports itself exited from this
        /// instant on, simulating a start-then-die cycle (readiness passed,
        /// the process died young).
        die_at: Option<std::time::Instant>,
    }

    #[async_trait]
    impl ManagedProcess for FakeProcess {
        fn pid(&self) -> u32 {
            self.pid
        }

        fn has_exited(&mut self) -> bool {
            !self.alive.load(Ordering::SeqCst)
                || self
                    .die_at
                    .is_some_and(|die_at| std::time::Instant::now() >= die_at)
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
        /// Issue #363 cells: when nonzero, every launched process dies on
        /// its own this many milliseconds after launch.
        die_after_ms: AtomicU64,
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

        fn set_die_after_ms(&self, ms: u64) {
            self.die_after_ms.store(ms, Ordering::SeqCst);
        }

        /// Mark the most recently launched process exited (an established
        /// process dying, for the transient-death guard cell).
        fn kill_latest(&self) {
            self.alive
                .lock()
                .unwrap()
                .last()
                .expect("a live process to kill")
                .store(false, Ordering::SeqCst);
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
            let die_after_ms = self.die_after_ms.load(Ordering::SeqCst);
            Ok(Box::new(FakeProcess {
                pid,
                alive,
                terminated: Arc::clone(&self.terminated),
                die_at: (die_after_ms > 0).then(|| {
                    std::time::Instant::now() + std::time::Duration::from_millis(die_after_ms)
                }),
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
            recovery_command: Vec::new(),
            env: Default::default(),
            allowed_roots: vec!["/workspace".into()],
            port_base: unit_port_base(),
            port_span: 10,
            auth_timeout_s: 5.0,
            idle_ttl_s: 30.0,
            // Keep the guard out of the way by default in unit tests; tests
            // that exercise the preference set it explicitly.
            lru_min_age_s: 0.0,
            max_processes: Some(3),
            prewarm_roots: None,
            ready_timeout_s: 1.0,
            liveness_timeout_s: 1.0,
            liveness_cache_s: 5.0,
            call_wait_timeout_s: None,
            restart_loop_threshold: SerenaSupervisorSpec::DEFAULT_RESTART_LOOP_THRESHOLD,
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
    async fn authorizer_reuses_a_cached_success_across_calls() {
        let root = temp_dir("cache-repo");
        let authorizer = SerenaWorkspaceAuthorizer::new(&[root.to_string_lossy().into_owned()])
            .unwrap()
            .with_timeout(Duration::from_secs(10));
        let first = authorizer.authorize(root.to_str().unwrap()).await.unwrap();
        // Removing the checkout makes a fresh check fail, so a second success
        // proves the cached result was served instead of re-running the probe.
        std::fs::remove_dir_all(&root).unwrap();
        let second = authorizer.authorize(root.to_str().unwrap()).await.unwrap();
        assert_eq!(first, second);
    }

    #[tokio::test]
    async fn authorizer_cache_expires_so_revocation_takes_effect() {
        let root = temp_dir("cache-expiry-repo");
        let authorizer = SerenaWorkspaceAuthorizer::new(&[root.to_string_lossy().into_owned()])
            .unwrap()
            .with_timeout(Duration::from_secs(10))
            .with_cache_ttl(Duration::from_millis(10));
        authorizer.authorize(root.to_str().unwrap()).await.unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(matches!(
            authorizer.authorize(root.to_str().unwrap()).await,
            Err(WorkspaceAuthError::Denied(_))
        ));
    }

    #[tokio::test]
    async fn authorizer_cache_can_be_disabled() {
        let root = temp_dir("cache-off-repo");
        let authorizer = SerenaWorkspaceAuthorizer::new(&[root.to_string_lossy().into_owned()])
            .unwrap()
            .with_timeout(Duration::from_secs(10))
            .with_cache_ttl(Duration::ZERO);
        authorizer.authorize(root.to_str().unwrap()).await.unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert!(matches!(
            authorizer.authorize(root.to_str().unwrap()).await,
            Err(WorkspaceAuthError::Denied(_))
        ));
    }

    #[tokio::test]
    async fn cached_authorization_expiry_is_measured_from_the_check_start() {
        let authorizer = SerenaWorkspaceAuthorizer::new(&["/workspace".into()])
            .unwrap()
            .with_cache_ttl(Duration::from_secs(60));
        // A check that started before the TTL window must not be served even
        // though it is being inserted now. Skip only on a process whose uptime
        // is shorter than the window (not reachable on CI).
        let Some(observed_at) = Instant::now().checked_sub(Duration::from_secs(61)) else {
            return;
        };
        authorizer.remember("/workspace", "/workspace", observed_at);
        assert!(authorizer.cached("/workspace").is_none());

        authorizer.remember("/workspace", "/workspace", Instant::now());
        assert_eq!(
            authorizer.cached("/workspace").as_deref(),
            Some("/workspace")
        );
    }

    #[tokio::test]
    async fn authorize_records_expiry_from_the_start_of_the_check() {
        let root = temp_dir("auth-expiry-origin");
        let authorizer = SerenaWorkspaceAuthorizer::new(&[root.to_string_lossy().into_owned()])
            .unwrap()
            .with_timeout(Duration::from_secs(10))
            .with_cache_ttl(Duration::from_millis(20))
            .with_check_delay(Duration::from_millis(80));
        authorizer.authorize(root.to_str().unwrap()).await.unwrap();
        // The check began more than the TTL ago, so the entry is already
        // expired. Insertion-time expiry would still serve it here.
        assert!(authorizer.cached(root.to_str().unwrap()).is_none());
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
        // The allocator skips a port another test already bound, so assert the
        // command carries the endpoint's own port instead of assuming the
        // first two candidates were free.
        let alpha_port = alpha.port().expect("alpha port").to_string();
        let beta_port = beta.port().expect("beta port").to_string();
        assert!(launches[0].command.contains(&alpha_port));
        assert!(launches[1].command.contains(&beta_port));
    }

    #[tokio::test]
    async fn supervisor_evicts_the_least_recently_used_workspace_at_the_cap() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.max_processes = Some(2);
        settings.lru_min_age_s = 2.0;
        let supervisor = supervised(&settings, launcher.clone(), probe, clock.clone());

        let alpha = supervisor.ensure("/workspace/alpha").await.unwrap();
        let beta = supervisor.ensure("/workspace/beta").await.unwrap();
        clock.advance(3.0);
        assert_eq!(supervisor.ensure("/workspace/alpha").await.unwrap(), alpha);
        clock.advance(1.0);
        let gamma = supervisor.ensure("/workspace/gamma").await.unwrap();
        assert_eq!(supervisor.process_count().await, 2);
        // beta (age 4s) is past lru_min_age_s = 2s and is the victim. This
        // test pins the LRU ordering only: here the min-age-eligible victim
        // coincides with the plain-LRU victim; the guard's refusal behavior
        // is pinned by the two dedicated lru_min_age_guard_* tests.
        assert_eq!(gamma, beta);
        assert_eq!(supervisor.endpoint("/workspace/beta").await, None);
        assert!(launcher.terminated.lock().unwrap().contains(&101));
        assert_eq!(supervisor.endpoint("/workspace/alpha").await, Some(alpha));
    }

    #[tokio::test]
    async fn lru_min_age_guard_refuses_to_evict_a_fresh_workspace() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.max_processes = Some(2);
        settings.lru_min_age_s = 100.0;
        let supervisor = supervised(&settings, launcher.clone(), probe, clock.clone());

        let alpha = supervisor.ensure("/workspace/alpha").await.unwrap();
        let beta = supervisor.ensure("/workspace/beta").await.unwrap();
        clock.advance(1.0);
        // Both entries are younger than lru_min_age_s: the guard refuses to
        // evict either, and the third workspace gets the refused-eviction
        // wait (issue #345), not the spawn-budget Starting.
        let error = supervisor.ensure("/workspace/gamma").await.unwrap_err();
        assert_eq!(
            error,
            SupervisorError::EvictionRefused {
                retry_after_ms: 99_000
            },
            "{error:?}"
        );
        assert_eq!(supervisor.process_count().await, 2);
        assert_eq!(supervisor.endpoint("/workspace/alpha").await, Some(alpha));
        assert_eq!(supervisor.endpoint("/workspace/beta").await, Some(beta));
    }

    #[tokio::test]
    async fn refused_eviction_carries_the_incumbent_age_budget() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.max_processes = Some(1);
        settings.lru_min_age_s = 100.0;
        let supervisor = supervised(&settings, launcher.clone(), probe, clock.clone());

        supervisor.ensure("/workspace/alpha").await.unwrap();
        clock.advance(40.0);
        // alpha is 40s old: the newcomer's honest wait is 60s to alpha's
        // eligibility, not the ~20s spawn budget.
        let error = supervisor.ensure("/workspace/beta").await.unwrap_err();
        assert_eq!(
            error,
            SupervisorError::EvictionRefused {
                retry_after_ms: 60_000
            },
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn refusal_budget_is_bounded_by_lru_min_age() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.max_processes = Some(1);
        settings.lru_min_age_s = 100.0;
        let supervisor = supervised(&settings, launcher.clone(), probe, clock.clone());

        supervisor.ensure("/workspace/alpha").await.unwrap();
        clock.advance(1.0);
        // alpha is ~0s old: the wait is the full threshold, never more.
        let error = supervisor.ensure("/workspace/beta").await.unwrap_err();
        assert_eq!(
            error,
            SupervisorError::EvictionRefused {
                retry_after_ms: 99_000
            },
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn all_in_flight_pressure_keeps_plain_starting() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.max_processes = Some(1);
        settings.lru_min_age_s = 100.0;
        let supervisor = supervised(&settings, launcher.clone(), probe, clock.clone());

        supervisor.ensure("/workspace/alpha").await.unwrap();
        let (_url, lease) = supervisor.lease("/workspace/alpha").await.unwrap();
        // No idle entries at all: a call is about to finish, so the
        // spawn-budget Starting wait is accurate and the refused-eviction
        // variant must not fire.
        let error = supervisor.ensure("/workspace/beta").await.unwrap_err();
        assert_eq!(error, SupervisorError::Starting, "{error:?}");
        drop(lease);
    }

    #[tokio::test]
    async fn pressure_from_a_starting_slot_keeps_plain_starting() {
        // Mixed state: one live young incumbent plus one pending spawn
        // counts toward the cap, but the pending slot may free in
        // milliseconds — the lru-derived refuse budget would overstate the
        // wait, so plain Starting (spawn budget) is the honest hint.
        let launcher = Arc::new(PendingOnceLauncher {
            blocked: AtomicBool::new(false),
            next_pid: AtomicU32::new(700),
            entered: Arc::new(tokio::sync::Notify::new()),
        });
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.max_processes = Some(2);
        settings.lru_min_age_s = 100.0;
        let supervisor = Arc::new(supervised(&settings, launcher.clone(), probe, clock));

        let pending = Arc::clone(&supervisor);
        let handle = tokio::spawn(async move { pending.ensure("/workspace/alpha").await });
        // Alpha's launch never resolves: the slot sits in `starting`.
        launcher.entered.notified().await;
        // Beta spawns normally (the launcher blocks only once) and holds the
        // second slot, young.
        supervisor.ensure("/workspace/beta").await.unwrap();
        // Gamma hits the cap: 1 live process + 1 starting. Pressure may
        // relieve itself when alpha's launch resolves, so the refused-
        // eviction variant must not fire.
        let error = supervisor.ensure("/workspace/gamma").await.unwrap_err();
        assert_eq!(error, SupervisorError::Starting, "{error:?}");
        handle.abort();
        let _ = handle.await;
    }

    #[test]
    fn refusal_message_names_the_real_wait() {
        let message = SupervisorError::EvictionRefused {
            retry_after_ms: 60_000,
        }
        .message();
        assert!(message.contains("recently served"), "{message}");
        assert!(message.contains("retry in 60s"), "{message}");
        // Sub-second budgets keep the one-second floor; round-up matches the
        // #346 div_ceil contract.
        let ceil = SupervisorError::EvictionRefused {
            retry_after_ms: 60_500,
        }
        .message();
        assert!(ceil.contains("retry in 61s"), "{ceil}");
    }

    #[tokio::test]
    async fn lru_min_age_guard_evicts_once_an_entry_ages_past_the_threshold() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.max_processes = Some(2);
        settings.lru_min_age_s = 100.0;
        let supervisor = supervised(&settings, launcher.clone(), probe, clock.clone());

        let alpha = supervisor.ensure("/workspace/alpha").await.unwrap();
        clock.advance(50.0);
        // beta is served last; alpha is protected only until it ages past
        // the threshold.
        let beta = supervisor.ensure("/workspace/beta").await.unwrap();
        clock.advance(60.0);
        // alpha is now 110s old (>= 100), beta is 60s old: alpha is the only
        // eligible victim even though it is not the least-recently-used
        // candidate under a plain-LRU comparison with beta's stamp.
        let gamma = supervisor.ensure("/workspace/gamma").await.unwrap();
        assert_eq!(gamma, alpha);
        assert_eq!(supervisor.endpoint("/workspace/alpha").await, None);
        assert_eq!(supervisor.endpoint("/workspace/beta").await, Some(beta));
    }

    #[tokio::test]
    async fn a_newcomer_takes_the_slot_of_an_exited_young_entry_at_the_cap() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.max_processes = Some(1);
        settings.lru_min_age_s = 100.0;
        let supervisor = supervised(&settings, launcher.clone(), probe, clock.clone());

        let alpha = supervisor.ensure("/workspace/alpha").await.unwrap();
        // alpha's child exits while its entry is young and still counted
        // toward the cap; the age guard alone would skip it until the
        // watchdog sweep, leaving the newcomer blocked on Starting.
        launcher.alive.lock().unwrap()[0].store(false, Ordering::SeqCst);
        let beta = supervisor.ensure("/workspace/beta").await.unwrap();
        // The pre-pass reclaims alpha's dead slot: the newcomer spawns, the
        // retire is awaited before port allocation so the port is reused
        // deterministically, and no live entry was evicted (there is none).
        assert_eq!(beta, alpha);
        assert!(launcher.terminated.lock().unwrap().contains(&100));
        assert_eq!(supervisor.endpoint("/workspace/alpha").await, None);
        assert_eq!(supervisor.process_count().await, 1);
    }

    #[tokio::test]
    async fn a_relieved_cap_does_not_evict_a_live_aged_incumbent() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.max_processes = Some(2);
        settings.lru_min_age_s = 100.0;
        let supervisor = supervised(&settings, launcher.clone(), probe, clock.clone());

        let alpha = supervisor.ensure("/workspace/alpha").await.unwrap();
        clock.advance(200.0);
        // beta is young; alpha is aged and, being alive, would be the
        // age-eligible victim if pressure were not relieved first.
        let beta = supervisor.ensure("/workspace/beta").await.unwrap();
        launcher.alive.lock().unwrap()[1].store(false, Ordering::SeqCst);
        let gamma = supervisor.ensure("/workspace/gamma").await.unwrap();
        // The pre-pass reclaims only beta's exited entry; the re-evaluated
        // cap is relieved, so the live aged alpha is not evicted.
        assert_eq!(gamma, beta);
        assert_eq!(supervisor.endpoint("/workspace/alpha").await, Some(alpha));
        assert_eq!(supervisor.endpoint("/workspace/beta").await, None);
        assert!(launcher.terminated.lock().unwrap().contains(&101));
    }

    #[tokio::test]
    async fn an_exited_entry_with_an_in_flight_lease_is_not_reclaimed() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.max_processes = Some(1);
        settings.lru_min_age_s = 100.0;
        let supervisor = supervised(&settings, launcher.clone(), probe, clock.clone());

        let alpha = supervisor.ensure("/workspace/alpha").await.unwrap();
        let (_url, lease) = supervisor.lease("/workspace/alpha").await.unwrap();
        // The child exits while a caller still owns the endpoint: the
        // pre-pass must not recycle the slot underneath the in-flight
        // request, mirroring the fast path's protection.
        launcher.alive.lock().unwrap()[0].store(false, Ordering::SeqCst);
        let error = supervisor.ensure("/workspace/beta").await.unwrap_err();
        assert!(matches!(error, SupervisorError::Starting));
        drop(lease);
        // Once the lease drains, the pre-pass reclaims the dead slot.
        let beta = supervisor.ensure("/workspace/beta").await.unwrap();
        assert_eq!(beta, alpha);
    }

    struct ExitedOnFlagBlockingProcess {
        pid: u32,
        exited: Arc<AtomicBool>,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Semaphore>,
        terminated: Arc<StdMutex<Vec<u32>>>,
    }

    #[async_trait]
    impl ManagedProcess for ExitedOnFlagBlockingProcess {
        fn pid(&self) -> u32 {
            self.pid
        }

        fn has_exited(&mut self) -> bool {
            self.exited.load(Ordering::SeqCst)
        }

        async fn terminate(&mut self) {
            self.entered.notify_one();
            let _permit = self.release.acquire().await.unwrap();
            self.terminated.lock().unwrap().push(self.pid);
        }
    }

    struct ExitedOnFlagBlockingLauncher {
        next_pid: AtomicU32,
        flags: StdMutex<Vec<Arc<AtomicBool>>>,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Semaphore>,
        terminated: Arc<StdMutex<Vec<u32>>>,
    }

    #[async_trait]
    impl ProcessLauncher for ExitedOnFlagBlockingLauncher {
        async fn launch(&self, _spec: LaunchSpec) -> Result<Box<dyn ManagedProcess>, String> {
            let exited = Arc::new(AtomicBool::new(false));
            self.flags.lock().unwrap().push(Arc::clone(&exited));
            Ok(Box::new(ExitedOnFlagBlockingProcess {
                pid: self.next_pid.fetch_add(1, Ordering::SeqCst),
                exited,
                entered: Arc::clone(&self.entered),
                release: Arc::clone(&self.release),
                terminated: Arc::clone(&self.terminated),
            }))
        }
    }

    #[tokio::test]
    async fn a_cancelled_pre_pass_still_retires_every_reclaimed_entry() {
        // Cancellation between retirements must not leak port reservations
        // or skip cleanup: every removed entry's retire task is started
        // before the first await.
        let launcher = Arc::new(ExitedOnFlagBlockingLauncher {
            next_pid: AtomicU32::new(900),
            flags: StdMutex::new(Vec::new()),
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Semaphore::new(0)),
            terminated: Arc::new(StdMutex::new(Vec::new())),
        });
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.max_processes = Some(2);
        settings.lru_min_age_s = 100.0;
        let supervisor = Arc::new(supervised(&settings, launcher.clone(), probe, clock));

        supervisor.ensure("/workspace/alpha").await.unwrap();
        supervisor.ensure("/workspace/beta").await.unwrap();
        // Both children "exit" while young; their retirements block on the
        // release semaphore.
        for flag in launcher.flags.lock().unwrap().iter() {
            flag.store(true, Ordering::SeqCst);
        }
        let pending = Arc::clone(&supervisor);
        let handle = tokio::spawn(async move { pending.ensure("/workspace/gamma").await });
        // The first retirement has started and is blocked.
        launcher.entered.notified().await;
        // Cancel the newcomer mid-retirement.
        handle.abort();
        let _ = handle.await;
        // Release both blocked terminations: with the eager-start fix both
        // detached tasks run to completion and release both ports. Without
        // it, only the first entry was ever handed to spawn_retire.
        launcher.release.add_permits(2);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if launcher.terminated.lock().unwrap().len() == 2 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "retire tasks did not complete after cancellation"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let terminated = launcher.terminated.lock().unwrap().clone();
        assert!(
            terminated.contains(&900),
            "first entry retired: {terminated:?}"
        );
        assert!(
            terminated.contains(&901),
            "second entry retired: {terminated:?}"
        );
        {
            let state = supervisor.state.lock().await;
            assert!(
                state.reserved_ports.is_empty(),
                "cancellation leaked a port reservation"
            );
        }
        // The reclaimed slots are usable again.
        supervisor.ensure("/workspace/gamma").await.unwrap();
        supervisor.ensure("/workspace/delta").await.unwrap();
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
        assert_eq!(
            supervisor.ensure("/workspace/alpha").await,
            Err(SupervisorError::Starting)
        );
        let mut second = Err(SupervisorError::Starting);
        for _ in 0..100 {
            second = supervisor.ensure("/workspace/alpha").await;
            if second.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(first, second.expect("replacement becomes ready"));
        assert_eq!(launcher.launches().len(), 2);
        assert_eq!(launcher.terminated.lock().unwrap().len(), 1);
        assert!(supervisor.recycle("/workspace/alpha").await);
        assert!(!supervisor.recycle("/workspace/alpha").await);
    }

    #[tokio::test]
    async fn a_hung_workspace_runs_the_deployment_recovery_command_before_respawn() {
        let marker = std::env::temp_dir().join(format!(
            "engram-recovery-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&marker);
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.recovery_command = vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf recovered > \"$1\"".into(),
            "sh".into(),
            marker.to_string_lossy().into_owned(),
        ];
        let supervisor = supervised(
            &settings,
            launcher.clone(),
            Arc::clone(&probe),
            clock.clone(),
        );
        supervisor.ensure("/workspace/alpha").await.unwrap();
        clock.advance(10.0);
        *probe.fail_at_call.lock().unwrap() = Some(2);
        assert_eq!(
            supervisor.ensure("/workspace/alpha").await,
            Err(SupervisorError::Starting)
        );
        for _ in 0..100 {
            if marker.exists() && supervisor.ensure("/workspace/alpha").await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "recovered");
        assert_eq!(launcher.launches().len(), 2);
        let _ = std::fs::remove_file(&marker);
    }

    #[tokio::test]
    async fn a_retired_port_stays_reserved_until_its_lease_drops() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let supervisor = supervised(
            &spec(&["serena", "--port", "{port}"]),
            launcher,
            Arc::clone(&probe),
            clock.clone(),
        );
        supervisor.ensure("/workspace/alpha").await.unwrap();
        let (url, lease) = supervisor.lease("/workspace/alpha").await.unwrap();
        let port = url.port().unwrap();
        clock.advance(10.0);
        *probe.fail_at_call.lock().unwrap() = Some(2);
        assert_eq!(
            supervisor.ensure("/workspace/alpha").await,
            Err(SupervisorError::Starting)
        );
        assert!(
            supervisor
                .state
                .lock()
                .await
                .retiring
                .contains_key(&("/workspace/alpha".to_string(), 1)),
            "retired generation with a live lease must keep its port"
        );
        drop(lease);
        for _ in 0..100 {
            if !supervisor.state.lock().await.reserved_ports.contains(&port) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!supervisor.state.lock().await.reserved_ports.contains(&port));
    }

    #[tokio::test]
    async fn watchdog_retirement_keeps_the_port_for_a_live_lease() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let supervisor = supervised(
            &spec(&["serena", "--port", "{port}"]),
            launcher,
            Arc::clone(&probe),
            clock.clone(),
        );
        supervisor.ensure("/workspace/alpha").await.unwrap();
        let (_url, lease) = supervisor.lease("/workspace/alpha").await.unwrap();
        clock.advance(10.0);
        *probe.fail_at_call.lock().unwrap() = Some(2);
        supervisor.probe_all().await;
        assert!(supervisor
            .state
            .lock()
            .await
            .retiring
            .contains_key(&("/workspace/alpha".to_string(), 1)));
        assert_eq!(lease.generation(), 1);
        drop(lease);
    }

    #[tokio::test]
    async fn a_hung_listener_is_recycled_even_while_a_request_is_leased() {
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
        supervisor.ensure("/workspace/alpha").await.unwrap();
        let (_url, lease) = supervisor.lease("/workspace/alpha").await.unwrap();
        clock.advance(10.0);
        // Probe call 1 proved readiness; call 2 is the warm probe during the
        // live lease and must recycle rather than hand back the hung URL.
        *probe.fail_at_call.lock().unwrap() = Some(2);
        assert_eq!(
            supervisor.ensure("/workspace/alpha").await,
            Err(SupervisorError::Starting)
        );
        for _ in 0..100 {
            if supervisor.ensure("/workspace/alpha").await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(launcher.launches().len(), 2);
        assert_eq!(launcher.terminated.lock().unwrap().len(), 1);
        assert_eq!(lease.generation(), 1);
        drop(lease);
    }

    #[tokio::test]
    async fn the_watchdog_detects_an_idle_hung_listener_without_a_call() {
        let marker = std::env::temp_dir().join(format!(
            "engram-watchdog-recovery-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&marker);
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.recovery_command = vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf recovered > \"$1\"".into(),
            "sh".into(),
            marker.to_string_lossy().into_owned(),
        ];
        let supervisor = Arc::new(supervised(
            &settings,
            launcher.clone(),
            Arc::clone(&probe),
            clock.clone(),
        ));
        supervisor.ensure("/workspace/alpha").await.unwrap();
        clock.advance(10.0);
        *probe.fail_at_call.lock().unwrap() = Some(2);
        supervisor.start_watchdog(Duration::from_millis(10));
        for _ in 0..100 {
            if supervisor.process_count().await == 0
                && launcher.terminated.lock().unwrap().len() == 1
                && std::fs::read_to_string(&marker).ok().as_deref() == Some("recovered")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(supervisor.process_count().await, 0);
        assert_eq!(launcher.terminated.lock().unwrap().len(), 1);
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "recovered");
        let _ = std::fs::remove_file(&marker);
    }

    #[tokio::test]
    async fn the_watchdog_retires_an_idle_exited_child() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let supervisor = Arc::new(supervised(
            &spec(&["serena", "--port", "{port}"]),
            launcher.clone(),
            Arc::clone(&probe),
            FakeClock::new(),
        ));
        supervisor.ensure("/workspace/alpha").await.unwrap();
        launcher.alive.lock().unwrap()[0].store(false, Ordering::SeqCst);
        supervisor.probe_all().await;
        for _ in 0..100 {
            if supervisor.process_count().await == 0
                && launcher.terminated.lock().unwrap().len() == 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(supervisor.process_count().await, 0);
        assert_eq!(launcher.terminated.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn shutdown_owns_and_drains_an_in_flight_recovery() {
        let launcher = FakeLauncher::new();
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.recovery_command = vec!["/bin/sh".into(), "-c".into(), "sleep 0.05".into()];
        let supervisor = supervised(
            &settings,
            launcher.clone(),
            Arc::clone(&probe),
            clock.clone(),
        );
        supervisor.ensure("/workspace/alpha").await.unwrap();
        clock.advance(10.0);
        *probe.fail_at_call.lock().unwrap() = Some(2);
        assert_eq!(
            supervisor.ensure("/workspace/alpha").await,
            Err(SupervisorError::Starting)
        );
        supervisor.stop().await;
        assert_eq!(supervisor.process_count().await, 0);
        assert!(supervisor.recovering.lock().unwrap().is_empty());
        assert_eq!(launcher.terminated.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn watchdog_start_is_idempotent_and_survives_a_stopped_supervisor() {
        let launcher = FakeLauncher::new();
        let supervisor = Arc::new(supervised(
            &spec(&["serena", "--port", "{port}"]),
            launcher,
            Arc::new(FakeProbe::default()),
            FakeClock::new(),
        ));
        supervisor.start_watchdog(Duration::ZERO);
        supervisor.start_watchdog(Duration::from_millis(10));
        supervisor.start_watchdog(Duration::from_millis(10));
        assert!(!supervisor.retire_hung_locked("/workspace/absent", 0).await);
        supervisor.stop().await;
        assert!(!supervisor.retire_hung_locked("/workspace/alpha", 0).await);
        // A sweep after stop must return without probing or panicking.
        supervisor.probe_all().await;

        let dropped = Arc::new(supervised(
            &spec(&["serena", "--port", "{port}"]),
            FakeLauncher::new(),
            Arc::new(FakeProbe::default()),
            FakeClock::new(),
        ));
        dropped.start_watchdog(Duration::from_millis(5));
        drop(dropped);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    #[tokio::test]
    async fn recovery_command_reaps_workers_after_the_leader_exits() {
        let dir = temp_dir("recovery-worker");
        let pidfile = dir.join("worker.pid");
        let script = format!("sleep 30 & echo $! > {}", pidfile.display());
        SerenaSupervisor::run_recovery_command_command(
            vec!["/bin/sh".into(), "-c".into(), script],
            "/workspace/alpha",
            20_000,
            None,
        )
        .await;
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if unsafe { libc::kill(pid, 0) } != 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("recovery worker {pid} survived leader exit");
    }

    #[tokio::test]
    async fn recovery_command_spawn_and_exit_failures_never_panic() {
        for command in [
            vec!["/nonexistent/serena-recovery".to_string()],
            vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "exit 3".to_string(),
            ],
        ] {
            SerenaSupervisor::run_recovery_command_command(
                command,
                "/workspace/alpha",
                19_000,
                Some(42),
            )
            .await;
        }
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

    #[test]
    fn next_port_skips_ports_occupied_externally_for_this_scan_only() {
        let state = SupervisorState::default();
        let excluded = HashSet::from([20_000, 20_001]);
        assert_eq!(
            SerenaSupervisor::next_port(&state, 20_000, 3, &excluded),
            Some(20_002)
        );
        assert_eq!(
            SerenaSupervisor::next_port(&state, 20_000, 3, &HashSet::new()),
            Some(20_000)
        );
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
        let prewarmed = Arc::new(StdMutex::new(HashSet::new()));
        let first = SerenaWorkspaceAdapter::with_supervisor_and_state(
            &settings,
            Arc::clone(&supervisor),
            5.0,
            Arc::clone(&runtimes),
            Arc::clone(&generations),
            Arc::clone(&prewarmed),
        )
        .unwrap();
        let second = SerenaWorkspaceAdapter::with_supervisor_and_state(
            &settings,
            supervisor,
            5.0,
            runtimes,
            generations,
            prewarmed,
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
    fn supervisor_retry_ms_prefers_the_refused_budget_and_falls_back_to_activation() {
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.freshness.activation_deadline_s = 20.0;
        let adapter = SerenaWorkspaceAdapter::from_spec(&settings, 5.0).unwrap();
        assert_eq!(
            adapter.supervisor_retry_ms(&SupervisorError::EvictionRefused {
                retry_after_ms: 45_000
            }),
            45_000,
            "the refused-eviction wait must be advertised verbatim"
        );
        assert_eq!(
            adapter.supervisor_retry_ms(&SupervisorError::Starting),
            20_000,
            "every other supervisor wait recovers via a fresh activation"
        );
        // The prepare conversion carries the refused budget through to the
        // freshness wrap (issue #345's threading path).
        let carried = SerenaWorkspaceAdapter::prepare_error(SupervisorError::EvictionRefused {
            retry_after_ms: 45_000,
        });
        assert_eq!(carried.retry_after_ms, Some(45_000));
        assert!(carried.message.contains("recently served"));
        let budgetless = SerenaWorkspaceAdapter::prepare_error(SupervisorError::NotReady);
        assert_eq!(budgetless.retry_after_ms, None);
    }

    /// A launcher whose `launch` blocks on a gate, simulating a Serena cold
    /// start that holds the supervisor key lock while warming up.
    struct GatedLauncher {
        release: Arc<tokio::sync::Notify>,
        launched: Arc<AtomicBool>,
        terminated: Arc<StdMutex<Vec<u32>>>,
    }

    #[async_trait]
    impl ProcessLauncher for GatedLauncher {
        async fn launch(&self, _spec: LaunchSpec) -> Result<Box<dyn ManagedProcess>, String> {
            self.launched.store(true, Ordering::SeqCst);
            self.release.notified().await;
            Ok(Box::new(FakeProcess {
                pid: 7,
                alive: Arc::new(AtomicBool::new(true)),
                terminated: Arc::clone(&self.terminated),
                die_at: None,
            }))
        }
    }

    fn alive_probe() -> Arc<FakeProbe> {
        Arc::new(FakeProbe {
            alive: AtomicBool::new(true),
            calls: AtomicUsize::new(0),
            fail_at_call: StdMutex::new(None),
        })
    }

    fn never_ready_probe() -> Arc<FakeProbe> {
        Arc::new(FakeProbe {
            alive: AtomicBool::new(false),
            calls: AtomicUsize::new(0),
            fail_at_call: StdMutex::new(None),
        })
    }

    // Cell (b) + (f), issue #353: a caller queued behind a peer's in-flight
    // spawn must fail fast within its budget, must not kill the peer's
    // spawn, and once the peer finishes a fresh call must succeed warm.
    #[tokio::test]
    async fn lease_with_budget_fails_fast_behind_a_peer_spawn_without_killing_it() {
        let launcher = Arc::new(GatedLauncher {
            release: Arc::new(tokio::sync::Notify::new()),
            launched: Arc::new(AtomicBool::new(false)),
            terminated: Arc::new(StdMutex::new(Vec::new())),
        });
        let clock = FakeClock::new();
        let settings = spec(&["serena", "--port", "{port}"]);
        let supervisor = Arc::new(supervised(
            &settings,
            Arc::clone(&launcher),
            alive_probe(),
            clock,
        ));

        // The peer starts an unbudgeted ensure and parks inside launch().
        let peer = {
            let supervisor = Arc::clone(&supervisor);
            tokio::spawn(async move { supervisor.ensure("/workspace").await })
        };
        while !launcher.launched.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        // The budgeted caller cannot afford to queue behind the peer's
        // warmup: it must fail within its own budget, not hang (issue #353).
        let budget = CallWaitBudget::new(Duration::from_millis(150), Duration::from_millis(100));
        let outcome = tokio::time::timeout(
            Duration::from_secs(2),
            supervisor.lease_with_budget("/workspace", &budget),
        )
        .await
        .expect("the queued caller must return within the hang guard");
        match outcome {
            Err(SupervisorError::WaitBudgetExceeded { retry_after_ms }) => {
                assert_eq!(
                    retry_after_ms, 150,
                    "the carried budget is the resolved call-wait budget"
                );
            }
            Err(other) => panic!("expected WaitBudgetExceeded, got {other:?}"),
            Ok(_) => panic!("a queued caller behind a peer spawn must not succeed"),
        }
        // The refusal never touched the peer's spawn: one launch, still
        // parked, no termination.
        assert!(launcher.launched.load(Ordering::SeqCst));
        assert!(
            launcher.terminated.lock().unwrap().is_empty(),
            "the peer's spawn must not be killed by the refused caller"
        );

        // Positive recovery: the peer finishes, the entry is inserted, and a
        // fresh budgeted call succeeds warm (no livelock, no respawn).
        launcher.release.notify_one();
        peer.await.expect("peer task").expect("peer ensure");
        let fresh = CallWaitBudget::new(Duration::from_millis(150), Duration::from_millis(100));
        let (url, lease) = supervisor
            .lease_with_budget("/workspace", &fresh)
            .await
            .expect("a warm call after recovery must succeed");
        assert_eq!(url.port(), Some(port_base_of(&settings)));
        drop(lease);
    }

    fn port_base_of(settings: &SerenaSupervisorSpec) -> u16 {
        settings.port_base
    }

    // Cell (e), issue #353: the warm fast path never consults the budget —
    // an expired budget must not manufacture a failure on a ready entry.
    #[tokio::test]
    async fn warm_fast_path_ignores_an_expired_call_wait_budget() {
        let launcher = FakeLauncher::new();
        let clock = FakeClock::new();
        let settings = spec(&["serena", "--port", "{port}"]);
        let supervisor = supervised(&settings, Arc::clone(&launcher), alive_probe(), clock);
        supervisor.ensure("/workspace").await.expect("warm start");

        let budget = CallWaitBudget::new(Duration::from_millis(1), Duration::from_millis(1));
        tokio::time::sleep(Duration::from_millis(5)).await; // budget expired
        let warm = tokio::time::timeout(
            Duration::from_secs(2),
            supervisor.lease_with_budget("/workspace", &budget),
        )
        .await
        .expect("hang guard: a warm lease must not wait on the budget")
        .expect("a warm entry must be leasable with an expired budget");
        drop(warm);
        assert_eq!(launcher.launches().len(), 1, "no respawn on the fast path");
    }

    // Cell (c), issue #353: N consecutive failed starts trip a fail-fast
    // restart-loop refusal with an actionable budget; the refusal is a
    // cooldown, not a latch; success clears the accounting.
    #[tokio::test]
    async fn restart_loop_fail_fast_after_consecutive_failed_starts() {
        let launcher = FakeLauncher::new();
        let probe = never_ready_probe();
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.restart_loop_threshold = 3;
        settings.ready_timeout_s = 0.05;
        let supervisor = Arc::new(supervised(
            &settings,
            Arc::clone(&launcher),
            Arc::clone(&probe),
            Arc::clone(&clock),
        ));
        let budget = CallWaitBudget::new(Duration::from_secs(60), Duration::from_millis(50));

        // Threshold consecutive NotReady starts.
        for _ in 0..3 {
            match supervisor
                .ensure_with_budget("/workspace", Some(&budget))
                .await
            {
                Err(SupervisorError::NotReady) => {}
                other => panic!("expected NotReady, got {other:?}"),
            }
        }
        assert_eq!(launcher.launches().len(), 3);

        // The gate refuses without spawning, with the cooldown as the budget:
        // ready(0.05) + TERMINATE_GRACE(5) + 5 = 10.05s.
        let launches_before = launcher.launches().len();
        match supervisor
            .ensure_with_budget("/workspace", Some(&budget))
            .await
            .unwrap_err()
        {
            SupervisorError::RestartLoop { retry_after_ms } => {
                assert_eq!(retry_after_ms, 10_050, "cooldown = ready + grace + margin");
            }
            other => panic!("expected RestartLoop, got {other:?}"),
        }
        assert_eq!(
            launcher.launches().len(),
            launches_before,
            "no spawn attempt during the cooldown"
        );

        // Cooldown expiry permits exactly one attempt; its failure re-arms a
        // fresh window (the conjunction gate needs no transition write).
        clock.advance(11.0);
        match supervisor
            .ensure_with_budget("/workspace", Some(&budget))
            .await
            .unwrap_err()
        {
            SupervisorError::NotReady => {}
            other => panic!("expected the post-cooldown attempt, got {other:?}"),
        }
        assert_eq!(launcher.launches().len(), launches_before + 1);
        match supervisor
            .ensure_with_budget("/workspace", Some(&budget))
            .await
            .unwrap_err()
        {
            SupervisorError::RestartLoop { retry_after_ms } => assert_eq!(retry_after_ms, 10_050),
            other => panic!("expected a re-armed cooldown, got {other:?}"),
        }

        // Recovery: the upstream becomes healthy; after the cooldown the
        // start succeeds and clears the accounting, so later calls are
        // gated only by live health again.
        probe.alive.store(true, Ordering::SeqCst);
        clock.advance(11.0);
        supervisor
            .ensure_with_budget("/workspace", Some(&budget))
            .await
            .expect("a healthy post-cooldown start must succeed");
        supervisor
            .ensure_with_budget("/workspace", Some(&budget))
            .await
            .expect("success must clear the restart-loop accounting");
    }

    // Issue #363 cell (a): the tools/list catalog lane is bounded — a
    // catalog workspace whose key lock is held (a peer's in-flight spawn)
    // must not stall tools/list beyond the call-wait budget, and the
    // refusal is a typed, retryable flushing error carrying the resolved
    // budget verbatim.
    #[tokio::test(start_paused = true)]
    async fn catalog_lane_waits_are_bounded_by_the_call_wait_budget() {
        let launcher = FakeLauncher::new();
        let settings = spec(&["serena", "--port", "{port}"]);
        let supervisor = Arc::new(supervised(
            &settings,
            Arc::clone(&launcher),
            alive_probe(),
            FakeClock::new(),
        ));
        let adapter =
            SerenaWorkspaceAdapter::with_supervisor(&settings, Arc::clone(&supervisor), 2.0)
                .unwrap();
        // spec(): ready_timeout 1.0 → spawn cost 6s, call-wait budget 11s.
        assert_eq!(adapter.call_wait, Duration::from_secs(11));

        // A peer holds the catalog workspace's key lock forever (an
        // in-flight spawn that never completes), and signals acquisition.
        let key = normalize_path(Path::new(&adapter.catalog_workspace))
            .to_string_lossy()
            .into_owned();
        let lock = supervisor.key_lock(&key);
        let entered = Arc::new(tokio::sync::Notify::new());
        let entered_holder = Arc::clone(&entered);
        tokio::spawn(async move {
            let _guard = lock.lock_owned().await;
            entered_holder.notify_one();
            std::future::pending::<()>().await
        });
        entered.notified().await;

        let error = adapter.list_tools().await.expect_err("bounded refusal");
        assert!(
            error
                .message
                .contains("could not start Serena catalog probe"),
            "{error:?}"
        );
        assert!(error.message.contains("retry in"), "{error:?}");
        let typed = error.typed.expect("typed flushing envelope");
        assert_eq!(typed.kind, crate::error::ErrorKind::WorkspaceFlushing);
        assert_eq!(typed.retry_after_ms, Some(11_000));
        // The refusal never spawned: the peer keeps the slot.
        assert!(launcher.launches().is_empty());
    }

    // Issue #363 cell (b): a cycling catalog workspace fails the tools/list
    // probe fast with a typed, retryable restart-loop budget, and the probe
    // lane shares the tool-call conjunction — after the cooldown expires
    // the probe itself is permitted exactly one spawn attempt, so a
    // never-fetched catalog stays a recovery path instead of needing a
    // gateway restart (CodeRabbit, PR #364).
    #[tokio::test]
    async fn catalog_lane_restart_loop_is_bounded_and_recovery_is_reachable() {
        let launcher = FakeLauncher::new();
        let probe = never_ready_probe();
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.restart_loop_threshold = 1;
        settings.ready_timeout_s = 0.05;
        let supervisor = Arc::new(supervised(
            &settings,
            Arc::clone(&launcher),
            Arc::clone(&probe),
            Arc::clone(&clock),
        ));
        let adapter =
            SerenaWorkspaceAdapter::with_supervisor(&settings, Arc::clone(&supervisor), 2.0)
                .unwrap();

        // The first list_tools pays one spawn; NotReady reaches the
        // threshold (1) and propagates out of the lease — bounded, with the
        // activation budget appended to the message (budgetless variants
        // keep the historical transient form, #363).
        let error = adapter.list_tools().await.expect_err("cycling catalog");
        assert!(
            error
                .message
                .contains("could not start Serena catalog probe"),
            "{error:?}"
        );
        assert!(
            error.message.contains("did not answer MCP initialize"),
            "{error:?}"
        );
        assert!(error.message.contains("retry in"), "{error:?}");
        assert!(error.typed.is_none(), "budgetless refusals stay untyped");
        let launches_after_first = launcher.launches().len();
        assert_eq!(launches_after_first, 1);

        // Inside the cooldown window the probe is refused without spawning:
        // typed flushing with the honest cooldown budget.
        let error = adapter.list_tools().await.expect_err("window refusal");
        assert!(error.message.contains("restart loop"), "{error:?}");
        let typed = error.typed.expect("typed flushing envelope");
        assert_eq!(typed.kind, crate::error::ErrorKind::WorkspaceFlushing);
        // cooldown = ready(0.05) + TERMINATE_GRACE(5) + 5 = 10.05s
        assert_eq!(typed.retry_after_ms, Some(10_050));
        assert_eq!(launcher.launches().len(), launches_after_first);

        // After the cooldown the probe lane gets its one permitted attempt
        // — the recovery path the cold catalog needs — and its failure
        // re-arms the window for both lanes.
        clock.advance(11.0);
        let error = adapter
            .list_tools()
            .await
            .expect_err("post-cooldown attempt");
        assert!(
            error.message.contains("did not answer MCP initialize"),
            "{error:?}"
        );
        assert_eq!(
            launcher.launches().len(),
            launches_after_first + 1,
            "the probe must reach the post-cooldown spawn attempt"
        );
        let error = adapter.list_tools().await.expect_err("re-armed window");
        assert!(error.message.contains("restart loop"), "{error:?}");
        assert_eq!(launcher.launches().len(), launches_after_first + 1);

        // The tool-call lane keeps the #353 conjunction: it is also
        // permitted exactly one attempt after the next cooldown expiry.
        clock.advance(11.0);
        let budget = CallWaitBudget::new(Duration::from_secs(60), Duration::from_millis(50));
        match supervisor
            .ensure_with_budget("/workspace", Some(&budget))
            .await
        {
            Err(SupervisorError::NotReady) => {}
            other => panic!("expected the post-cooldown attempt, got {other:?}"),
        }
        assert_eq!(launcher.launches().len(), launches_after_first + 2);
    }

    // Issue #363 + CodeRabbit PR #364: a young death observed in one call
    // must keep the accounting when a LATER call's replacement spawns
    // cleanly — the young-death marker survives removal paths and call
    // boundaries, so an armed cycle cannot be erased by a clean respawn
    // that never observed the death.
    #[tokio::test]
    async fn a_clean_replacement_across_calls_keeps_the_cycle_counted() {
        let launcher = FakeLauncher::new();
        launcher.set_die_after_ms(50);
        let probe = alive_probe();
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.restart_loop_threshold = 5;
        let supervisor = Arc::new(supervised(
            &settings,
            Arc::clone(&launcher),
            Arc::clone(&probe),
            Arc::clone(&clock),
        ));
        let budget = CallWaitBudget::new(Duration::from_secs(60), Duration::from_millis(50));

        supervisor
            .ensure_with_budget("/workspace", Some(&budget))
            .await
            .expect("first start");
        tokio::time::sleep(Duration::from_millis(80)).await; // dies young

        // The observing call counts the young death and its replacement
        // start fails readiness — no insert, so nothing can clear.
        probe.alive.store(false, Ordering::SeqCst);
        match supervisor
            .ensure_with_budget("/workspace", Some(&budget))
            .await
        {
            Err(SupervisorError::NotReady) => {}
            other => panic!("expected NotReady, got {other:?}"),
        }

        // The NEXT call spawns cleanly. Without the marker, this insert
        // would erase the accumulated cycle; with it, the accounting
        // persists across the call boundary.
        probe.alive.store(true, Ordering::SeqCst);
        supervisor
            .ensure_with_budget("/workspace", Some(&budget))
            .await
            .expect("clean replacement");
        let key = normalize_path(Path::new("/workspace"))
            .to_string_lossy()
            .into_owned();
        let state = supervisor.state.lock().await;
        assert_eq!(
            state.failed_starts.get(&key).copied(),
            Some(2),
            "the young death and the failed replacement both persist"
        );
        drop(state);
    }

    // Issue #363 + CodeRabbit PR #364: an entry that survives past the
    // restart-loop window has proven itself — its eventual death is normal
    // lifecycle and clears the accounting, not a failed start.
    #[tokio::test]
    async fn a_proven_entry_clears_the_young_death_marker() {
        let launcher = FakeLauncher::new();
        let probe = alive_probe();
        let clock = FakeClock::new();
        let settings = spec(&["serena", "--port", "{port}"]);
        let supervisor = Arc::new(supervised(
            &settings,
            Arc::clone(&launcher),
            probe,
            Arc::clone(&clock),
        ));
        let budget = CallWaitBudget::new(Duration::from_secs(60), Duration::from_millis(50));
        let key = normalize_path(Path::new("/workspace"))
            .to_string_lossy()
            .into_owned();

        supervisor
            .ensure_with_budget("/workspace", Some(&budget))
            .await
            .expect("first start");
        launcher.kill_latest(); // young death
        supervisor
            .ensure_with_budget("/workspace", Some(&budget))
            .await
            .expect("replacement");
        {
            let state = supervisor.state.lock().await;
            assert_eq!(
                state.failed_starts.get(&key).copied(),
                Some(1),
                "the young death is counted and the insert suppressed"
            );
        }

        // The replacement survives past the window: the next budgeted call
        // clears the marker AND the carried count (a proven healthy run
        // interrupts the consecutive-failure accounting, CodeRabbit PR
        // #364 round 2) — and a later death of this now-aged entry is
        // normal lifecycle whose replacement clears everything.
        clock.advance(12.0);
        supervisor
            .ensure_with_budget("/workspace", Some(&budget))
            .await
            .expect("warm serve clears the marker");
        {
            let state = supervisor.state.lock().await;
            assert!(
                !state.failed_starts.contains_key(&key),
                "a proven healthy run clears the carried failure count"
            );
        }
        launcher.kill_latest(); // established death
        supervisor
            .ensure_with_budget("/workspace", Some(&budget))
            .await
            .expect("replacement after an established death");
        let state = supervisor.state.lock().await;
        assert!(!state.failed_starts.contains_key(&key));
        assert!(!state.restart_loop_until.contains_key(&key));
        assert!(!state.young_death_at.contains_key(&key));
    }

    // CodeRabbit PR #364: a budgeted cap-pressure reclaim of another
    // workspace's exited YOUNG entry preserves the pending young-death
    // observation — the reclaimed workspace's later clean replacement does
    // not erase a cycle it never observed.
    #[tokio::test]
    async fn cap_pressure_reclaim_preserves_another_workspaces_young_death() {
        let launcher = FakeLauncher::new();
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.allowed_roots = vec!["/alpha".into(), "/beta".into()];
        settings.max_processes = Some(1);
        let supervisor = Arc::new(supervised(
            &settings,
            Arc::clone(&launcher),
            alive_probe(),
            Arc::clone(&clock),
        ));
        let budget = CallWaitBudget::new(Duration::from_secs(60), Duration::from_millis(50));
        let beta_key = normalize_path(Path::new("/beta"))
            .to_string_lossy()
            .into_owned();

        // beta holds the single slot, then dies young.
        supervisor.ensure("/beta").await.expect("beta start");
        launcher.kill_latest();

        // alpha's budgeted call hits cap pressure and reclaims beta's
        // exited young entry: the pre-pass must record beta's young death.
        supervisor
            .ensure_with_budget("/alpha", Some(&budget))
            .await
            .expect("alpha start after reclaim");
        {
            let state = supervisor.state.lock().await;
            assert_eq!(
                state.failed_starts.get(&beta_key).copied(),
                Some(1),
                "the reclaim preserves beta's pending young death"
            );
            assert!(
                state.young_death_at.contains_key(&beta_key),
                "the young-death marker survives the removal path"
            );
        }

        // beta's later clean replacement insert is suppressed by the
        // preserved marker: the cycle count is not erased.
        supervisor
            .ensure_with_budget("/beta", Some(&budget))
            .await
            .expect("beta replacement");
        {
            let state = supervisor.state.lock().await;
            assert_eq!(
                state.failed_starts.get(&beta_key).copied(),
                Some(1),
                "the clean replacement does not erase the preserved cycle"
            );
        }
    }

    // Boundary: reclaiming an ESTABLISHED (aged past the restart window)
    // exited entry records nothing — normal lifecycle.
    #[tokio::test]
    async fn cap_pressure_reclaim_of_an_established_entry_counts_nothing() {
        let launcher = FakeLauncher::new();
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.allowed_roots = vec!["/alpha".into(), "/beta".into()];
        settings.max_processes = Some(1);
        let supervisor = Arc::new(supervised(
            &settings,
            Arc::clone(&launcher),
            alive_probe(),
            Arc::clone(&clock),
        ));
        let budget = CallWaitBudget::new(Duration::from_secs(60), Duration::from_millis(50));
        let beta_key = normalize_path(Path::new("/beta"))
            .to_string_lossy()
            .into_owned();

        supervisor.ensure("/beta").await.expect("beta start");
        clock.advance(20.0); // past the restart window (11s)
        launcher.kill_latest();
        supervisor
            .ensure_with_budget("/alpha", Some(&budget))
            .await
            .expect("alpha start after reclaim");
        let state = supervisor.state.lock().await;
        assert!(
            !state.failed_starts.contains_key(&beta_key),
            "an established death is normal lifecycle"
        );
        assert!(!state.young_death_at.contains_key(&beta_key));
    }

    // Exemption: an UNBUDGETED caller's pre-pass reclaim records nothing
    // (sweeps stay exempt from counting).
    #[tokio::test]
    async fn an_unbudgeted_reclaim_records_no_young_death() {
        let launcher = FakeLauncher::new();
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.allowed_roots = vec!["/alpha".into(), "/beta".into()];
        settings.max_processes = Some(1);
        let supervisor = Arc::new(supervised(
            &settings,
            Arc::clone(&launcher),
            alive_probe(),
            Arc::clone(&clock),
        ));
        let beta_key = normalize_path(Path::new("/beta"))
            .to_string_lossy()
            .into_owned();

        supervisor.ensure("/beta").await.expect("beta start");
        launcher.kill_latest();
        // Unbudgeted (prewarm-shaped): the reclaim must not count.
        supervisor.ensure("/alpha").await.expect("alpha start");
        let state = supervisor.state.lock().await;
        assert!(
            !state.failed_starts.contains_key(&beta_key),
            "unbudgeted callers never count"
        );
        assert!(!state.young_death_at.contains_key(&beta_key));
    }

    // CodeRabbit PR #364 round 3: the young-death observation must land
    // atomically with the pre-pass removal, so a concurrent budgeted
    // replacement for the reclaimed key — spawning while the retirement is
    // still blocked — cannot insert-and-clear a cycle it never observed.
    struct GatedRetireProcess {
        inner: FakeProcess,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl ManagedProcess for GatedRetireProcess {
        fn pid(&self) -> u32 {
            self.inner.pid()
        }

        fn has_exited(&mut self) -> bool {
            self.inner.has_exited()
        }

        async fn terminate(&mut self) {
            self.release.notified().await;
            self.inner.terminate().await;
        }
    }

    struct GatedRetireLauncher {
        next_pid: AtomicU32,
        release: Arc<tokio::sync::Notify>,
        alive: StdMutex<Vec<Arc<AtomicBool>>>,
        terminated: Arc<StdMutex<Vec<u32>>>,
    }

    #[async_trait]
    impl ProcessLauncher for GatedRetireLauncher {
        async fn launch(&self, _spec: LaunchSpec) -> Result<Box<dyn ManagedProcess>, String> {
            let pid = self.next_pid.fetch_add(1, Ordering::SeqCst);
            let alive = Arc::new(AtomicBool::new(true));
            self.alive.lock().unwrap().push(Arc::clone(&alive));
            Ok(Box::new(GatedRetireProcess {
                inner: FakeProcess {
                    pid,
                    alive,
                    terminated: Arc::clone(&self.terminated),
                    die_at: None,
                },
                release: Arc::clone(&self.release),
            }))
        }
    }

    #[tokio::test]
    async fn concurrent_replacement_during_a_blocked_reclaim_keeps_the_count() {
        let launcher = Arc::new(GatedRetireLauncher {
            next_pid: AtomicU32::new(300),
            release: Arc::new(tokio::sync::Notify::new()),
            alive: StdMutex::new(Vec::new()),
            terminated: Arc::new(StdMutex::new(Vec::new())),
        });
        let probe = alive_probe();
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.allowed_roots = vec!["/alpha".into(), "/beta".into()];
        settings.max_processes = Some(1);
        // Refuse live-victim eviction so alpha's post-reclaim pass cannot
        // evict beta's replacement; the refusal is the expected outcome.
        settings.lru_min_age_s = 1000.0;
        settings.restart_loop_threshold = 3;
        let supervisor = Arc::new(supervised(
            &settings,
            Arc::clone(&launcher),
            probe,
            Arc::clone(&clock),
        ));
        let budget = CallWaitBudget::new(Duration::from_secs(60), Duration::from_millis(50));
        let beta_key = normalize_path(Path::new("/beta"))
            .to_string_lossy()
            .into_owned();

        // beta holds the single slot, then dies young.
        supervisor.ensure("/beta").await.expect("beta start");
        launcher
            .alive
            .lock()
            .unwrap()
            .last()
            .expect("beta process")
            .store(false, Ordering::SeqCst);

        // alpha's budgeted call reclaims beta's dead entry; the retirement
        // parks inside terminate() on the gate.
        let alpha_task = {
            let supervisor = Arc::clone(&supervisor);
            let budget = budget.clone();
            tokio::spawn(
                async move { supervisor.ensure_with_budget("/alpha", Some(&budget)).await },
            )
        };
        tokio::time::sleep(Duration::from_millis(100)).await;

        // A concurrent budgeted beta call spawns a clean replacement while
        // the reclaim is still mid-retirement. The young death recorded at
        // removal must survive this insert.
        supervisor
            .ensure_with_budget("/beta", Some(&budget))
            .await
            .expect("beta replacement during the blocked reclaim");
        {
            let state = supervisor.state.lock().await;
            assert_eq!(
                state.failed_starts.get(&beta_key).copied(),
                Some(1),
                "the young death recorded at removal survives the concurrent insert"
            );
            assert!(state.young_death_at.contains_key(&beta_key));
        }

        // Release the blocked retirement; alpha completes (its own spawn is
        // refused by the LRU guard now that beta's replacement holds the
        // slot — proving the reclaim actually parked on the gate).
        launcher.release.notify_one();
        match alpha_task.await.expect("alpha task") {
            Err(SupervisorError::EvictionRefused { .. }) => {}
            other => panic!("expected EvictionRefused after the reclaim, got {other:?}"),
        }
    }

    // Issue #363 cell (c): a start-then-die cycle arms the restart loop —
    // a process that passed readiness and died young is a failed start, and
    // the replacement's clean spawn must not erase the cycle.
    #[tokio::test]
    async fn young_death_after_ready_arms_the_restart_loop() {
        let launcher = FakeLauncher::new();
        launcher.set_die_after_ms(50);
        let clock = FakeClock::new();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.restart_loop_threshold = 3;
        let supervisor = Arc::new(supervised(
            &settings,
            Arc::clone(&launcher),
            alive_probe(),
            clock,
        ));
        let budget = CallWaitBudget::new(Duration::from_secs(60), Duration::from_millis(50));

        supervisor
            .ensure_with_budget("/workspace", Some(&budget))
            .await
            .expect("first start");

        for attempt in 0..8 {
            // die_after elapses: the readiness-blessed process is now dead.
            tokio::time::sleep(Duration::from_millis(80)).await;
            match supervisor
                .ensure_with_budget("/workspace", Some(&budget))
                .await
            {
                Err(SupervisorError::RestartLoop { retry_after_ms }) => {
                    assert_eq!(retry_after_ms, 11_000, "cooldown = ready + grace + margin");
                    return;
                }
                Ok(_) => continue,
                other => panic!("unexpected outcome at attempt {attempt}: {other:?}"),
            }
        }
        panic!("a start-then-die cycle never armed the restart loop");
    }

    // Issue #363 guard: an established process dying is normal lifecycle —
    // not counted, the replacement clears the accounting, no cooldown.
    #[tokio::test]
    async fn an_established_process_death_does_not_arm_the_restart_loop() {
        let launcher = FakeLauncher::new();
        let clock = FakeClock::new();
        let settings = spec(&["serena", "--port", "{port}"]);
        let supervisor = Arc::new(supervised(
            &settings,
            Arc::clone(&launcher),
            alive_probe(),
            Arc::clone(&clock),
        ));
        let budget = CallWaitBudget::new(Duration::from_secs(60), Duration::from_millis(50));

        supervisor
            .ensure_with_budget("/workspace", Some(&budget))
            .await
            .expect("first start");
        // The process is now older than the restart-loop window (11s).
        clock.advance(20.0);
        launcher.kill_latest();

        supervisor
            .ensure_with_budget("/workspace", Some(&budget))
            .await
            .expect("respawn after an established death");
        let key = normalize_path(Path::new("/workspace"))
            .to_string_lossy()
            .into_owned();
        let state = supervisor.state.lock().await;
        assert!(!state.failed_starts.contains_key(&key));
        assert!(!state.restart_loop_until.contains_key(&key));
        drop(state);
        supervisor
            .ensure_with_budget("/workspace", Some(&budget))
            .await
            .expect("no cooldown after a transient death");
    }

    // Issue #363 cell (d): the freshness path's recycle wait is bounded — a
    // peer holding the workspace key lock can no longer stall the recycle
    // indefinitely, and the refusal tears nothing down.
    #[tokio::test]
    async fn recycle_wait_is_bounded_by_the_call_wait_budget() {
        let launcher = FakeLauncher::new();
        let settings = spec(&["serena", "--port", "{port}"]);
        let supervisor = Arc::new(supervised(
            &settings,
            Arc::clone(&launcher),
            alive_probe(),
            FakeClock::new(),
        ));
        supervisor.ensure("/workspace").await.expect("warm start");

        let key = normalize_path(Path::new("/workspace"))
            .to_string_lossy()
            .into_owned();
        let lock = supervisor.key_lock(&key);
        let entered = Arc::new(tokio::sync::Notify::new());
        let entered_holder = Arc::clone(&entered);
        tokio::spawn(async move {
            let _guard = lock.lock_owned().await;
            entered_holder.notify_one();
            std::future::pending::<()>().await
        });
        entered.notified().await;

        let budget = CallWaitBudget::new(Duration::from_millis(150), Duration::from_millis(100));
        let started = std::time::Instant::now();
        match supervisor
            .recycle_checked_with_budget("/workspace", Some(&budget))
            .await
        {
            Err(SupervisorError::WaitBudgetExceeded { retry_after_ms }) => {
                assert_eq!(
                    retry_after_ms, 150,
                    "the carried budget is the resolved call-wait budget"
                );
            }
            other => panic!("expected WaitBudgetExceeded, got {other:?}"),
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the refusal is fast, not a hang"
        );
        // The live entry is untouched: the refusal happened before any
        // teardown.
        assert!(supervisor.endpoint("/workspace").await.is_some());
    }

    // Cell (d), issue #353: budget resolution and predicate equality — the
    // advertised retry budget is exactly the gate's own budget.
    #[test]
    fn call_wait_budgets_carry_exact_retry_budgets() {
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.ready_timeout_s = 30.0;
        settings.freshness.settle_s = 10.0;
        // An explicit value below the floor is raised to the floor:
        // spawn cost = 30 + 5 + 10 = 45s, budget = 45 + 5 = 50s.
        settings.call_wait_timeout_s = Some(1.0);
        let adapter = SerenaWorkspaceAdapter::from_spec(&settings, 5.0).unwrap();
        assert_eq!(adapter.spawn_cost, Duration::from_secs(45));
        assert_eq!(adapter.call_wait, Duration::from_secs(50));
        assert_eq!(
            adapter.supervisor_retry_ms(&SupervisorError::WaitBudgetExceeded {
                retry_after_ms: 50_000
            }),
            50_000,
            "the call-wait budget is advertised verbatim"
        );
        assert_eq!(
            adapter.supervisor_retry_ms(&SupervisorError::RestartLoop {
                retry_after_ms: 40_000
            }),
            40_000,
            "the restart-loop cooldown is advertised verbatim"
        );
        let carried = SerenaWorkspaceAdapter::prepare_error(SupervisorError::WaitBudgetExceeded {
            retry_after_ms: 50_000,
        });
        assert_eq!(carried.retry_after_ms, Some(50_000));
        assert!(carried.message.contains("call-wait budget"));
        let loop_carried = SerenaWorkspaceAdapter::prepare_error(SupervisorError::RestartLoop {
            retry_after_ms: 40_000,
        });
        assert_eq!(loop_carried.retry_after_ms, Some(40_000));
        assert!(loop_carried.message.contains("restart loop"));

        // An explicit value above the floor is honored; spawn cost is
        // independent of the explicit budget (round-3 convergence fix).
        settings.call_wait_timeout_s = Some(200.0);
        let adapter = SerenaWorkspaceAdapter::from_spec(&settings, 5.0).unwrap();
        assert_eq!(adapter.call_wait, Duration::from_secs(200));
        assert_eq!(adapter.spawn_cost, Duration::from_secs(45));
    }

    // Cell (h), issue #353: a fresh caller with the default budget always
    // affords exactly one cold spawn — the floor's probe margin keeps the
    // pre-spawn check from refusing every default-config cold start. The
    // budget values are derived from the adapter's real resolution for the
    // same spec so the margin arithmetic cannot drift silently.
    #[tokio::test(start_paused = true)]
    async fn default_budget_affords_a_fresh_cold_start() {
        let launcher = FakeLauncher::new();
        let clock = FakeClock::new();
        let settings = spec(&["serena", "--port", "{port}"]);
        let supervisor = supervised(&settings, Arc::clone(&launcher), alive_probe(), clock);
        let adapter = SerenaWorkspaceAdapter::with_supervisor(
            &settings,
            Arc::new(supervised(
                &settings,
                FakeLauncher::new(),
                alive_probe(),
                FakeClock::new(),
            )),
            5.0,
        )
        .unwrap();
        // Default resolution for ready=1.0, settle=0: spawn cost 6s
        // (ready + grace), budget 11s (spawn cost + the 5s margin).
        assert_eq!(adapter.spawn_cost, Duration::from_secs(6));
        assert_eq!(adapter.call_wait, Duration::from_secs(11));
        let budget = CallWaitBudget::new(adapter.call_wait, adapter.spawn_cost);
        supervisor
            .lease_with_budget("/workspace", &budget)
            .await
            .expect("a fresh default-budget caller must afford one cold spawn");
        assert_eq!(launcher.launches().len(), 1);
    }

    // Cell (a), issue #353: a caller queued behind a peer's activate_project
    // must fail fast with a typed, retryable flushing error whose
    // Retry-After is the resolved call-wait budget — not hang for the
    // peer's whole cold start (the 23.4-minute incident shape).
    #[tokio::test(start_paused = true)]
    async fn activation_lock_wait_is_bounded_by_the_call_wait_budget() {
        let root = temp_dir("callwait-activation");
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.allowed_roots = vec![root.to_string_lossy().into_owned()];
        settings.ready_timeout_s = 0.05;
        // No invalidation_spool_dir: freshness stays disabled, matching the
        // incident route's path through forward_scoped.
        let launcher = FakeLauncher::new();
        let clock = FakeClock::new();
        let launcher_dyn: Arc<dyn ProcessLauncher> = launcher.clone();
        let supervisor = Arc::new(
            SerenaSupervisor::new(&settings, launcher_dyn, alive_probe(), clock)
                .expect("supervisor"),
        );
        let adapter = SerenaWorkspaceAdapter::with_supervisor(&settings, supervisor, 5.0).unwrap();
        let workspace = root.to_string_lossy().into_owned();

        // A peer holds the activation lock for the whole probe window.
        let lock = adapter.activation_lock(&workspace);
        let _guard = lock.lock_owned().await;

        let mut serving = None;
        let outcome = tokio::time::timeout(
            adapter.call_wait * 2,
            adapter.call_tool_scoped(&workspace, "find_symbol", json!({}), &mut serving),
        )
        .await
        .expect("the queued caller must return within the hang guard");
        let error = outcome.expect_err("the queued caller must fail, not succeed");
        let typed = error
            .typed
            .expect("the bounded wait must surface a typed error");
        assert_eq!(
            typed.kind,
            crate::error::ErrorKind::WorkspaceFlushing,
            "the bounded wait is a retryable 503 flushing error"
        );
        assert_eq!(
            typed.retry_after_ms,
            Some(adapter.call_wait.as_millis() as u64),
            "Retry-After is the resolved call-wait budget"
        );
        assert!(typed.kind.retryable());
    }

    /// A process whose `terminate` blocks for a configurable window,
    /// simulating teardown that consumes the termination grace.
    struct SlowTerminateProcess {
        inner: FakeProcess,
        terminate_delay: Duration,
    }

    #[async_trait]
    impl ManagedProcess for SlowTerminateProcess {
        fn pid(&self) -> u32 {
            self.inner.pid()
        }

        fn has_exited(&mut self) -> bool {
            self.inner.has_exited()
        }

        async fn terminate(&mut self) {
            tokio::time::sleep(self.terminate_delay).await;
            self.inner.terminate().await;
        }
    }

    struct SlowTerminateLauncher {
        delay: Duration,
        launches: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ProcessLauncher for SlowTerminateLauncher {
        async fn launch(&self, _spec: LaunchSpec) -> Result<Box<dyn ManagedProcess>, String> {
            self.launches.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(SlowTerminateProcess {
                inner: FakeProcess {
                    pid: 11,
                    alive: Arc::new(AtomicBool::new(true)),
                    terminated: Arc::new(StdMutex::new(Vec::new())),
                    die_at: None,
                },
                terminate_delay: self.delay,
            }))
        }
    }

    fn freshness_settings(root: &std::path::Path) -> SerenaSupervisorSpec {
        let spool = temp_dir("freshness-spool");
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.allowed_roots = vec![root.to_string_lossy().into_owned()];
        settings.ready_timeout_s = 30.0;
        settings.freshness.settle_s = 0.0;
        settings.freshness.spool_dir = Some(spool.to_string_lossy().into_owned());
        settings.freshness.readiness_symbol = Some("Ready".into());
        settings
    }

    // CodeRabbit, PR #354: a completed teardown must not be charged against
    // the replacement spawn. Default resolution for ready=30, settle=0:
    // spawn cost 35s, budget 40s. A 6s teardown leaves 34s remaining — below
    // the full cost (pre-fix refusal) but above the grace-relaxed 30s.
    #[tokio::test(start_paused = true)]
    async fn a_completed_teardown_is_not_charged_against_the_replacement_spawn() {
        let root = temp_dir("teardown-relax");
        let settings = freshness_settings(&root);
        let launcher = SlowTerminateLauncher {
            delay: Duration::from_secs(6),
            launches: Arc::new(AtomicUsize::new(0)),
        };
        let supervisor = Arc::new(supervised(
            &settings,
            Arc::new(launcher),
            alive_probe(),
            FakeClock::new(),
        ));
        let adapter =
            SerenaWorkspaceAdapter::with_supervisor(&settings, Arc::clone(&supervisor), 5.0)
                .unwrap();
        let workspace = root.to_string_lossy().into_owned();
        supervisor.ensure(&workspace).await.expect("warm start");

        let runtime = adapter.runtime_for(&workspace);
        let budget = CallWaitBudget::new(adapter.call_wait, adapter.spawn_cost);
        assert_eq!(adapter.spawn_cost, Duration::from_secs(35));
        assert_eq!(adapter.call_wait, Duration::from_secs(40));
        adapter
            .prepare_workspace(&runtime, &workspace, &budget)
            .await
            .expect("a completed teardown must not be charged against the replacement spawn");
        assert_eq!(
            supervisor.process_count().await,
            1,
            "the replacement spawn must have started"
        );
    }

    // Guard cell for the relaxation: a teardown that outruns even the
    // relaxed cost is still refused — the relaxation cannot degrade into
    // "never refuse".
    #[tokio::test(start_paused = true)]
    async fn a_teardown_longer_than_the_relaxed_cost_is_still_refused() {
        let root = temp_dir("teardown-guard");
        let settings = freshness_settings(&root);
        let launcher = SlowTerminateLauncher {
            delay: Duration::from_secs(12),
            launches: Arc::new(AtomicUsize::new(0)),
        };
        let supervisor = Arc::new(supervised(
            &settings,
            Arc::new(launcher),
            alive_probe(),
            FakeClock::new(),
        ));
        let adapter =
            SerenaWorkspaceAdapter::with_supervisor(&settings, Arc::clone(&supervisor), 5.0)
                .unwrap();
        let workspace = root.to_string_lossy().into_owned();
        supervisor.ensure(&workspace).await.expect("warm start");

        let runtime = adapter.runtime_for(&workspace);
        let budget = CallWaitBudget::new(adapter.call_wait, adapter.spawn_cost);
        // 40s budget - 12s teardown = 28s remaining < relaxed 30s.
        match adapter
            .prepare_workspace(&runtime, &workspace, &budget)
            .await
        {
            Err(failure) => assert_eq!(
                failure.retry_after_ms,
                Some(40_000),
                "the refusal advertises the full call-wait budget"
            ),
            Ok(()) => panic!("a teardown that outruns the relaxed cost must still be refused"),
        }
        assert_eq!(
            supervisor.process_count().await,
            0,
            "no replacement spawn may start from a refused caller"
        );
    }

    // CodeRabbit PR #354 fresh-eyes round: a caller that cannot afford the
    // upcoming teardown + replacement must refuse BEFORE tearing down the
    // live process — the workspace stays warm for the next caller.
    #[tokio::test(start_paused = true)]
    async fn an_unaffordable_prepare_refuses_before_tearing_down_a_live_process() {
        let root = temp_dir("prepare-prerefuse");
        let settings = freshness_settings(&root);
        let launcher = SlowTerminateLauncher {
            delay: Duration::from_secs(6),
            launches: Arc::new(AtomicUsize::new(0)),
        };
        let supervisor = Arc::new(supervised(
            &settings,
            Arc::new(launcher),
            alive_probe(),
            FakeClock::new(),
        ));
        let adapter =
            SerenaWorkspaceAdapter::with_supervisor(&settings, Arc::clone(&supervisor), 5.0)
                .unwrap();
        let workspace = root.to_string_lossy().into_owned();
        supervisor.ensure(&workspace).await.expect("warm start");

        let runtime = adapter.runtime_for(&workspace);
        let budget = CallWaitBudget::new(adapter.call_wait, adapter.spawn_cost);
        // Spend 6s of the 40s budget: the remaining 34s cannot cover the
        // full 35s spawn cost (teardown grace + readiness), so prepare must
        // refuse without recycling the live process.
        tokio::time::sleep(Duration::from_secs(6)).await;
        match adapter
            .prepare_workspace(&runtime, &workspace, &budget)
            .await
        {
            Err(failure) => assert_eq!(failure.retry_after_ms, Some(40_000)),
            Ok(()) => panic!("an unaffordable prepare must be refused"),
        }
        assert_eq!(
            supervisor.process_count().await,
            1,
            "the live process must not be torn down by a refused caller"
        );
    }

    // CodeRabbit, PR #354: the relaxed cost subtracts only the termination
    // grace; the deadline and advertised budget are unchanged.
    #[test]
    fn relaxed_after_teardown_subtracts_only_the_grace() {
        let budget = CallWaitBudget::new(Duration::from_secs(40), Duration::from_secs(35));
        let relaxed = budget.relaxed_after_teardown();
        assert_eq!(relaxed.spawn_cost, Duration::from_secs(30));
        assert_eq!(relaxed.retry_after_ms, budget.retry_after_ms);
        // The clone-everything-else path keeps the full cost.
        assert_eq!(budget.clone().spawn_cost, Duration::from_secs(35));
    }

    // CodeRabbit, PR #354: a readiness lease failure carries the
    // supervisor's own budget instead of falling back to the activation
    // default. With an explicit 60s call budget, the activation fallback
    // would advertise the wrong (40s) value.
    #[tokio::test(start_paused = true)]
    async fn readiness_lease_failure_carries_the_call_wait_budget() {
        let root = temp_dir("readiness-budget");
        let mut settings = freshness_settings(&root);
        settings.call_wait_timeout_s = Some(60.0);
        let supervisor = Arc::new(supervised(
            &settings,
            FakeLauncher::new(),
            alive_probe(),
            FakeClock::new(),
        ));
        let adapter =
            SerenaWorkspaceAdapter::with_supervisor(&settings, Arc::clone(&supervisor), 5.0)
                .unwrap();
        let workspace = root.to_string_lossy().into_owned();
        assert_eq!(adapter.call_wait, Duration::from_secs(60));

        // A peer holds the workspace's key lock (keyed by the canonical
        // path, exactly as ensure normalizes it): the readiness lease fails
        // with WaitBudgetExceeded carrying the resolved call-wait budget.
        let key = normalize_path(std::path::Path::new(&workspace))
            .to_string_lossy()
            .into_owned();
        let lock = adapter.supervisor().key_lock(&key);
        let _guard = lock.lock_owned().await;
        let runtime = adapter.runtime_for(&workspace);
        let budget = CallWaitBudget::new(adapter.call_wait, adapter.spawn_cost);
        let failure = adapter
            .readiness_for_workspace(&runtime, &workspace, &budget)
            .await
            .expect_err("a queued readiness lease must fail fast");
        assert_eq!(
            failure.retry_after_ms,
            Some(60_000),
            "the readiness lease's supervisor budget must be carried, not replaced by the activation default"
        );
        assert!(failure.message.contains("retry in 60s"));
        // Second-layer pin: the typed-response consumption (not just the
        // UpstreamFailure layer) prefers the carried budget and falls back
        // to the activation budget for budgetless failures.
        assert_eq!(adapter.readiness_retry_ms(&failure), 60_000);
        let budgetless = UpstreamFailure::before_dispatch("Serena session lost");
        assert_eq!(
            adapter.readiness_retry_ms(&budgetless),
            adapter.activation_retry_ms(),
            "a budgetless readiness failure falls back to the activation budget"
        );
    }

    #[test]
    fn programmatic_invalidation_derives_the_default_barrier_directory() {
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.freshness.spool_dir = Some("/tmp/engram-spool".into());
        settings.freshness.readiness_symbol = Some("Ready".into());
        let adapter = SerenaWorkspaceAdapter::from_spec(&settings, 5.0).unwrap();
        assert_eq!(
            adapter.freshness.barrier_dir,
            Some(PathBuf::from("/tmp/engram-spool/.barrier"))
        );

        settings.freshness.barrier_dir = Some("/tmp/explicit-barrier".into());
        let adapter = SerenaWorkspaceAdapter::from_spec(&settings, 5.0).unwrap();
        assert_eq!(
            adapter.freshness.barrier_dir,
            Some(PathBuf::from("/tmp/explicit-barrier"))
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
        assert_eq!(
            render_argument_with_pid("{pid}:{workspace}:{port}", "/ws", 7, Some(42)),
            "42:/ws:7"
        );
        assert_eq!(render_argument_with_pid("{pid}", "/ws", 7, None), "{pid}");
        assert_eq!(
            render_argument_with_pid("{pid}", "/ws", 7, Some(0)),
            "{pid}",
            "pid 0 would signal the gateway's process group"
        );
        assert_eq!(
            render_argument_with_pid("{unknown}-{pid}", "/ws", 7, Some(42)),
            "{unknown}-42"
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
    }

    async fn scripted_post(
        axum::extract::State(state): axum::extract::State<ScriptState>,
        axum::Json(message): axum::Json<Value>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        state.posts.fetch_add(1, Ordering::SeqCst);
        let request_id = message.get("id").cloned();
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

    async fn scripted_delete() -> axum::http::StatusCode {
        axum::http::StatusCode::OK
    }

    struct ScriptedLauncher {
        state: ScriptState,
        next_pid: AtomicU32,
        specs: StdMutex<Vec<LaunchSpec>>,
    }

    impl ScriptedLauncher {
        fn new(responses: Vec<ScriptedResponse>) -> Arc<Self> {
            Arc::new(Self {
                state: ScriptState {
                    responses: Arc::new(StdMutex::new(responses.into())),
                    posts: Arc::new(AtomicUsize::new(0)),
                },
                next_pid: AtomicU32::new(900),
                specs: StdMutex::new(Vec::new()),
            })
        }

        fn launches(&self) -> Vec<LaunchSpec> {
            self.specs.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ProcessLauncher for ScriptedLauncher {
        async fn launch(&self, spec: LaunchSpec) -> Result<Box<dyn ManagedProcess>, String> {
            self.specs.lock().unwrap().push(spec.clone());
            // Coverage instrumentation slows teardown enough that the previous
            // listener can still own the port for a few milliseconds after a
            // planned recycle. Retry briefly instead of failing the scenario.
            let mut listener = None;
            for attempt in 0..100 {
                match tokio::net::TcpListener::bind(("127.0.0.1", spec.port)).await {
                    Ok(bound) => {
                        listener = Some(bound);
                        break;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AddrInUse && attempt < 99 => {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Err(error) => return Err(error.to_string()),
                }
            }
            let listener = listener.expect("bind loop returns or errors");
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
        let root = temp_dir("scripted");
        let port_base = next_script_port();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.allowed_roots = vec![root.to_string_lossy().into_owned()];
        settings.port_base = port_base;
        // A few candidates absorb a listener still releasing its port under
        // coverage instrumentation without needing an exact port assertion.
        settings.port_span = 8;
        let launcher = ScriptedLauncher::new(responses);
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
    async fn admin_events_require_a_workspace_and_shutdown_flushes_the_spool() {
        let root = std::fs::canonicalize(temp_dir("admin-unit")).unwrap();
        let spool = std::env::temp_dir().join(format!(
            "engram-admin-spool-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&spool).unwrap();
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.allowed_roots = vec![root.to_string_lossy().into_owned()];
        settings.freshness.spool_dir = Some(spool.to_string_lossy().into_owned());
        settings.freshness.readiness_symbol = Some("Ready".into());
        let supervisor = Arc::new(
            SerenaSupervisor::new(
                &settings,
                ScriptedLauncher::new(Vec::new()),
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
        assert!(adapter.needs_admin_token());
        adapter.start_watchdog();
        let error = adapter.apply_workspace_event(&json!({})).await.unwrap_err();
        assert!(error.message.contains("workspace is required"));

        let runtime = adapter.runtime_for(&root.to_string_lossy());
        std::fs::write(
            spool.join("pending.json"),
            json!({
                "version": 1,
                "workspace": root.to_string_lossy(),
                "mutation_id": "m1",
                "transaction_id": "t1",
                "phase": "begin",
            })
            .to_string(),
        )
        .unwrap();
        adapter.shutdown().await;
        assert!(!spool.join("pending.json").exists());
        assert_eq!(runtime.epoch(), 1);
        assert_eq!(supervisor.process_count().await, 0);
        let _ = std::fs::remove_dir_all(&spool);
    }

    #[tokio::test]
    async fn startup_prewarm_is_capped_by_the_process_budget() {
        let alpha = temp_dir("prewarm-alpha");
        let beta = temp_dir("prewarm-beta");
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.allowed_roots = vec![
            alpha.to_string_lossy().into_owned(),
            beta.to_string_lossy().into_owned(),
        ];
        settings.max_processes = Some(1);
        let supervisor = Arc::new(
            SerenaSupervisor::new(
                &settings,
                ScriptedLauncher::new(Vec::new()),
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
        assert!(adapter.prewarm_workspaces().await.is_empty());
        assert_eq!(supervisor.process_count().await, 1);
        supervisor.stop().await;
    }

    fn two_root_spec(alpha: &Path, beta: &Path) -> SerenaSupervisorSpec {
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.allowed_roots = vec![
            alpha.to_string_lossy().into_owned(),
            beta.to_string_lossy().into_owned(),
        ];
        settings
    }

    #[tokio::test]
    async fn startup_prewarm_spawns_only_roots_listed_in_prewarm_roots() {
        let alpha = temp_dir("prewarm-skip-alpha");
        let beta = temp_dir("prewarm-skip-beta");
        let mut settings = two_root_spec(&alpha, &beta);
        settings.prewarm_roots = Some(vec![beta.to_string_lossy().into_owned()]);
        let launcher = FakeLauncher::new();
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
        let adapter =
            SerenaWorkspaceAdapter::with_supervisor(&settings, Arc::clone(&supervisor), 2.0)
                .unwrap();
        assert!(adapter.prewarm_workspaces().await.is_empty());
        assert_eq!(supervisor.process_count().await, 1);
        let launched = launcher.launches();
        assert_eq!(
            launched
                .iter()
                .map(|spec| spec.workspace.clone())
                .collect::<Vec<_>>(),
            vec![std::fs::canonicalize(&beta)
                .unwrap_or_else(|_| beta.clone())
                .to_string_lossy()
                .into_owned()],
            "the excluded root must not consume a startup prewarm slot"
        );
        supervisor.stop().await;
    }

    #[tokio::test]
    async fn prewarm_exclusion_applies_before_the_budget_cap() {
        // With max_processes = 1 and prewarm_roots = [beta], the cap must not
        // select alpha first (take-before-filter would prewarm nothing, since
        // alpha is excluded); beta must get the single budget slot.
        let alpha = temp_dir("prewarm-cap-alpha");
        let beta = temp_dir("prewarm-cap-beta");
        let mut settings = two_root_spec(&alpha, &beta);
        settings.max_processes = Some(1);
        settings.prewarm_roots = Some(vec![beta.to_string_lossy().into_owned()]);
        let launcher = FakeLauncher::new();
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
        let adapter =
            SerenaWorkspaceAdapter::with_supervisor(&settings, Arc::clone(&supervisor), 2.0)
                .unwrap();
        assert!(adapter.prewarm_workspaces().await.is_empty());
        assert_eq!(supervisor.process_count().await, 1);
        assert_eq!(
            launcher
                .launches()
                .iter()
                .map(|spec| spec.workspace.clone())
                .collect::<Vec<_>>(),
            vec![std::fs::canonicalize(&beta)
                .unwrap_or_else(|_| beta.clone())
                .to_string_lossy()
                .into_owned()],
            "the only budget slot must go to the allowlisted root, not the first allowed root"
        );
        supervisor.stop().await;
    }

    #[tokio::test]
    async fn prewarm_roots_empty_disables_startup_prewarm_entirely() {
        // Scope: workspace prewarm only. The tools/list catalog probe on the
        // first allowed root is not part of prewarm_workspaces and still
        // spawns through Project::prewarm -> refresh() -> list_tools.
        let alpha = temp_dir("prewarm-none-alpha");
        let beta = temp_dir("prewarm-none-beta");
        let mut settings = two_root_spec(&alpha, &beta);
        settings.prewarm_roots = Some(Vec::new());
        let launcher = FakeLauncher::new();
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
        let adapter =
            SerenaWorkspaceAdapter::with_supervisor(&settings, Arc::clone(&supervisor), 2.0)
                .unwrap();
        assert!(adapter.prewarm_workspaces().await.is_empty());
        assert_eq!(supervisor.process_count().await, 0);
        assert!(launcher.launches().is_empty());
        supervisor.stop().await;
    }

    #[test]
    fn prewarm_roots_entry_outside_allowed_roots_fails_closed() {
        let alpha = temp_dir("prewarm-strict-alpha");
        let mut settings = spec(&["serena", "--port", "{port}"]);
        settings.allowed_roots = vec![alpha.to_string_lossy().into_owned()];
        settings.prewarm_roots = Some(vec!["/not/an/allowed/root".into()]);
        let error = SerenaWorkspaceAdapter::from_spec(&settings, 2.0)
            .err()
            .expect("adapter construction must fail");
        assert!(error.contains("must appear in allowed_roots"), "{error}");
    }

    #[tokio::test]
    async fn prewarm_exclusion_still_authorizes_and_serves_the_excluded_root_on_demand() {
        let alpha = temp_dir("prewarm-ondemand-alpha");
        let beta = temp_dir("prewarm-ondemand-beta");
        let mut settings = two_root_spec(&alpha, &beta);
        settings.prewarm_roots = Some(vec![beta.to_string_lossy().into_owned()]);
        settings.port_base = next_script_port();
        settings.port_span = 8;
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
                launcher.clone(),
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
        // The excluded root remains authorized: allowed_roots still gates
        // every ?workspace request (the exclusion is prewarm-only).
        adapter
            .authorizer
            .authorize(&alpha.to_string_lossy())
            .await
            .unwrap();
        assert!(adapter.prewarm_workspaces().await.is_empty());
        assert_eq!(supervisor.process_count().await, 1);
        // A tool call against the excluded root spawns on demand and is
        // served, instead of being prewarmed at startup.
        let result = adapter
            .call_tool_with_workspace(
                "find_symbol",
                json!({"name_path_pattern": "Foo"}),
                &alpha.to_string_lossy(),
            )
            .await
            .unwrap();
        assert_eq!(result["content"][0]["text"], "found");
        assert_eq!(supervisor.process_count().await, 2);
        supervisor.stop().await;
    }

    // CodeRabbit, PR #357: Project::prewarm runs the catalog refresh
    // (list_tools leases the catalog workspace) BEFORE workspace prewarm.
    // With a one-slot budget, eviction protection, and prewarm_roots=[beta],
    // probing the first allowed root (alpha) would strand the only slot on
    // an excluded root and refuse beta's prewarm. The probe must target an
    // allowlisted root instead.
    #[tokio::test]
    async fn catalog_probe_cannot_strand_the_prewarm_allowlist_s_last_slot() {
        let alpha = temp_dir("prewarm-catalog-alpha");
        let beta = temp_dir("prewarm-catalog-beta");
        let mut settings = two_root_spec(&alpha, &beta);
        settings.prewarm_roots = Some(vec![beta.to_string_lossy().into_owned()]);
        settings.max_processes = Some(1);
        // Eviction protection ON: a probe-spawned alpha could never be
        // evicted for beta's prewarm within the test window.
        settings.lru_min_age_s = 900.0;
        settings.port_base = next_script_port();
        settings.port_span = 8;
        let launcher = ScriptedLauncher::new(vec![
            ok(1, json!({})),
            raw(202, ""),
            ok(2, json!({"tools": [{"name": "find_symbol"}]})),
        ]);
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
        let adapter =
            SerenaWorkspaceAdapter::with_supervisor(&settings, Arc::clone(&supervisor), 2.0)
                .unwrap();
        let project = crate::server::Project::with_backends(
            "demo",
            vec![(
                "serena".into(),
                Arc::new(adapter) as Arc<dyn crate::backend::BackendAdapter>,
            )],
        );
        // The full startup sequence: catalog refresh first, then workspace
        // prewarm, at the one-slot budget.
        project.prewarm().await;
        let launched = launcher.launches();
        assert_eq!(
            launched
                .iter()
                .map(|spec| spec.workspace.clone())
                .collect::<Vec<_>>(),
            vec![std::fs::canonicalize(&beta)
                .unwrap_or_else(|_| beta.clone())
                .to_string_lossy()
                .into_owned()],
            "the catalog probe must use an allowlisted root, not alpha"
        );
        assert_eq!(
            supervisor.process_count().await,
            1,
            "beta's prewarm must reuse the probe's process slot"
        );
        supervisor.stop().await;
    }

    #[tokio::test]
    async fn generation_falls_back_to_the_last_observed_process() {
        let (adapter, _) = scripted_adapter(Vec::new()).await;
        adapter
            .generations
            .lock()
            .unwrap()
            .insert("/workspace/alpha".into(), 9);
        assert_eq!(
            adapter.upstream_generation("/workspace/alpha").await,
            Some(9)
        );
        assert_eq!(adapter.upstream_generation("/workspace/never").await, None);
    }

    #[tokio::test]
    async fn admin_recovery_is_unavailable_without_freshness() {
        let (adapter, _) = scripted_adapter(Vec::new()).await;
        assert!(!adapter.needs_admin_token());
        assert!(adapter
            .recover_workspace("/workspace/alpha", None, false)
            .await
            .unwrap()
            .is_none());
        assert!(adapter
            .apply_workspace_event(&json!({"workspace": "/workspace/alpha"}))
            .await
            .unwrap()
            .is_none());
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
    async fn catalog_reports_a_supervisor_spawn_failure() {
        let launcher = FakeLauncher::new();
        launcher.fail.store(true, Ordering::SeqCst);
        let probe = Arc::new(FakeProbe::default());
        probe.alive.store(true, Ordering::SeqCst);
        let supervisor = Arc::new(supervised(
            &spec(&["serena", "--port", "{port}"]),
            launcher,
            probe,
            FakeClock::new(),
        ));
        let adapter = SerenaWorkspaceAdapter::with_supervisor(
            &spec(&["serena", "--port", "{port}"]),
            supervisor,
            2.0,
        )
        .unwrap();
        let error = adapter.list_tools().await.unwrap_err();
        assert!(error.transient);
        assert!(error
            .message
            .contains("could not start Serena catalog probe"));
    }

    #[tokio::test]
    async fn observed_workspace_calls_report_the_serving_generation() {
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
            ok(
                4,
                json!({"content": [{"type": "text", "text": "found"}], "isError": false}),
            ),
        ])
        .await;
        let observed = adapter
            .call_tool_with_workspace_observed(
                "find_symbol",
                json!({"name_path_pattern": "Foo"}),
                "/workspace/alpha",
            )
            .await;
        assert!(observed.result.is_ok(), "{:?}", observed.result);
        assert_eq!(observed.upstream_generation, Some(1));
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
    fn tools_list_rpc_skips_a_preceding_notification() {
        let body = b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"tools\":[{\"name\":\"find_symbol\"}]}}\n\n";
        let result = match parse_rpc(body, 7, "tools/list") {
            Ok(result) => result,
            Err(error) => panic!("{}", error.message),
        };
        assert_eq!(result["tools"][0]["name"], "find_symbol");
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
        assert!(parse_rpc(br#"{"jsonrpc":"2.0","id":1}"#, 1, "label").is_err());
        assert_eq!(result_text(b""), "");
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
                die_at: None,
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
        let mut worker: Option<i32> = None;
        for _ in 0..100 {
            if let Ok(text) = std::fs::read_to_string(&pidfile) {
                if let Ok(pid) = text.trim().parse() {
                    worker = Some(pid);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let worker = worker.expect("worker pid file with a parseable pid");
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
}
