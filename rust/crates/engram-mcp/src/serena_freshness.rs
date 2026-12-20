//! Per-workspace Serena freshness barrier and typed invalidation state (#287).
//!
//! Ports the in-process half of `serena_workspaces.py`:
//!
//! - a [`WorkspaceRuntime`] per canonical workspace with an epoch, a runtime
//!   generation, and a `ready`/`flushing` state;
//! - a FIFO admission gate (every scoped call is serialized; a waiter times out
//!   as typed `workspace_flushing`);
//! - a bounded, worktree-only probe of the resolved HEAD OID, the index, and
//!   the checked-out ref lock;
//! - a shared `flock` write barrier so a mutating tool cannot overlap a git
//!   hook transaction;
//! - durable hook-event application (spool drain, tombstones, dedup) and
//!   runtime-generation loss fencing.
//!
//! The contract and status codes match `docs/SERENA_PER_WORKSPACE_INVALIDATION.md`
//! section 3.4 and the Python multiplex.

use std::collections::{BTreeSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::error::{ErrorKind, TypedError};

pub const PROBE_TIMEOUT: Duration = Duration::from_secs(1);
pub const CALL_QUEUE_TIMEOUT: Duration = Duration::from_secs(30);
pub const ACTIVATION_DEADLINE: Duration = Duration::from_secs(20);
pub const BARRIER_TIMEOUT: Duration = Duration::from_secs(5);
pub const RETRY_AFTER_MS: u64 = 1_000;
pub const DEDUP_WINDOW: usize = 128;

/// Result of one worktree-only mutation probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult {
    pub head: Option<String>,
    pub fingerprint: String,
    pub lock_held: bool,
    pub error: Option<String>,
}

impl ProbeResult {
    fn failed(message: impl Into<String>) -> Self {
        Self {
            head: None,
            fingerprint: String::new(),
            lock_held: false,
            error: Some(message.into()),
        }
    }
}

/// Synchronous worktree probe. Implementations must be bounded by `timeout`
/// and safe to call from a blocking task.
pub trait WorktreeProbe: Send + Sync {
    fn probe(&self, workspace: &Path, timeout: Duration) -> ProbeResult;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct GitWorktreeProbe;

impl WorktreeProbe for GitWorktreeProbe {
    fn probe(&self, workspace: &Path, timeout: Duration) -> ProbeResult {
        probe_worktree(workspace, timeout)
    }
}

/// Probe only this worktree: resolved HEAD OID, index/HEAD locks, and the
/// checked-out branch lock. It never inspects `--git-common-dir`, so sibling
/// worktrees stay isolated.
fn validate_persisted_state(value: &Value) -> Result<(), String> {
    let object = value.as_object().ok_or("state must be a JSON object")?;
    for key in ["git_active", "terminal_transactions"] {
        if let Some(value) = object.get(key) {
            let items = value
                .as_array()
                .ok_or_else(|| format!("{key} must be an array"))?;
            if !items.iter().all(Value::is_string) {
                return Err(format!("{key} entries must be strings"));
            }
        }
    }
    for key in ["last_observed_head", "last_observed_fingerprint"] {
        if let Some(value) = object.get(key) {
            if !value.is_null() && !value.is_string() {
                return Err(format!("{key} must be a string or null"));
            }
        }
    }
    Ok(())
}

fn lock_present(path: &Path) -> Result<bool, std::io::Error> {
    match fs::metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub fn probe_worktree(workspace: &Path, timeout: Duration) -> ProbeResult {
    let Some(head) = run_git(workspace, &["rev-parse", "HEAD"], timeout) else {
        return ProbeResult::failed("git probe failed");
    };
    let Some(git_dir) = run_git(workspace, &["rev-parse", "--git-dir"], timeout) else {
        return ProbeResult {
            head: Some(head),
            fingerprint: String::new(),
            lock_held: false,
            error: Some("cannot resolve git metadata directory".into()),
        };
    };
    let reference = match symbolic_ref_reference(run_git_status(
        workspace,
        &["symbolic-ref", "-q", "HEAD"],
        timeout,
    )) {
        Ok(value) => value,
        Err(()) => {
            return ProbeResult {
                head: Some(head),
                fingerprint: String::new(),
                lock_held: false,
                error: Some("git symbolic-ref probe failed".into()),
            }
        }
    };

    let git_dir = if Path::new(&git_dir).is_absolute() {
        PathBuf::from(&git_dir)
    } else {
        workspace.join(&git_dir)
    };
    let mut parts = vec![head.clone()];
    let mut lock_held = false;
    for name in ["index.lock", "HEAD.lock"] {
        match lock_present(&git_dir.join(name)) {
            Ok(true) => {
                lock_held = true;
                parts.push(format!("lock:{name}"));
            }
            Ok(false) => {}
            Err(error) => {
                return ProbeResult {
                    head: Some(head),
                    fingerprint: String::new(),
                    lock_held: false,
                    error: Some(format!("cannot inspect {name}: {error}")),
                }
            }
        }
    }
    if let Some(reference) = &reference {
        let lock_argument = format!("{reference}.lock");
        let lock_path = match run_git_status(
            workspace,
            &["rev-parse", "--git-path", &lock_argument],
            timeout,
        ) {
            Ok(GitRunStatus::Stdout(lock_path)) => lock_path,
            Ok(_) | Err(()) => {
                return ProbeResult {
                    head: Some(head),
                    fingerprint: String::new(),
                    lock_held: false,
                    error: Some("cannot resolve the checked-out ref lock path".into()),
                }
            }
        };
        let lock_path = if Path::new(&lock_path).is_absolute() {
            PathBuf::from(lock_path)
        } else {
            workspace.join(lock_path)
        };
        match lock_present(&lock_path) {
            Ok(true) => {
                lock_held = true;
                parts.push(format!("lock:{lock_argument}"));
            }
            Ok(false) => {}
            Err(error) => {
                return ProbeResult {
                    head: Some(head),
                    fingerprint: String::new(),
                    lock_held: false,
                    error: Some(format!("cannot inspect {lock_argument}: {error}")),
                }
            }
        }
    }
    parts.push(format!("ref:{}", reference.as_deref().unwrap_or("")));

    ProbeResult {
        head: Some(head),
        fingerprint: parts.join("|"),
        lock_held,
        error: None,
    }
}

/// A typed retryable/uncertain response for the gateway to render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceBusy {
    pub kind: ErrorKind,
    pub workspace: Option<String>,
    pub epoch: Option<u64>,
    pub retry_after_ms: Option<u64>,
    pub retryable: bool,
}

/// A prepare (activation) failure, optionally carrying the honest retry
/// budget the supervisor computed for it. The supervisor's refused-eviction
/// wait (issue #345) can be minutes; a plain message would force the
/// freshness wrap back onto the ~20s activation budget and understate it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrepareError {
    pub message: String,
    pub retry_after_ms: Option<u64>,
}

impl PrepareError {
    pub fn budgetless(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retry_after_ms: None,
        }
    }
}

impl From<&str> for PrepareError {
    fn from(message: &str) -> Self {
        Self::budgetless(message)
    }
}

impl From<String> for PrepareError {
    fn from(message: String) -> Self {
        Self::budgetless(message)
    }
}

impl std::fmt::Display for PrepareError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl WorkspaceBusy {
    pub fn flushing(workspace: impl Into<String>, epoch: Option<u64>) -> Self {
        Self {
            kind: ErrorKind::WorkspaceFlushing,
            workspace: Some(workspace.into()),
            epoch,
            retry_after_ms: Some(RETRY_AFTER_MS),
            retryable: true,
        }
    }

    /// Flushing error with an explicit retry budget. Callers that know how
    /// long recovery actually takes (activation/readiness restarts, queue
    /// waits) must advertise that budget instead of the 1s floor, so client
    /// retry cadence matches reality instead of tight-looping.
    pub fn flushing_with_retry(
        workspace: impl Into<String>,
        epoch: Option<u64>,
        retry_after_ms: u64,
    ) -> Self {
        Self {
            kind: ErrorKind::WorkspaceFlushing,
            workspace: Some(workspace.into()),
            epoch,
            retry_after_ms: Some(retry_after_ms),
            retryable: true,
        }
    }

    pub fn outcome_unknown(workspace: impl Into<String>, epoch: Option<u64>) -> Self {
        Self {
            kind: ErrorKind::OutcomeUnknown,
            workspace: Some(workspace.into()),
            epoch,
            retry_after_ms: None,
            retryable: false,
        }
    }

    pub fn to_typed(&self) -> TypedError {
        let mut typed = match self.kind {
            ErrorKind::WorkspaceFlushing => TypedError::flushing(),
            ErrorKind::WorkspaceUnbound => TypedError::unbound(),
            ErrorKind::WorkspaceAuthTimeout => TypedError::new(ErrorKind::WorkspaceAuthTimeout),
            ErrorKind::OutcomeUnknown => TypedError::outcome_unknown(self.workspace.clone()),
        };
        if let Some(workspace) = &self.workspace {
            typed = typed.in_workspace(workspace.clone());
        }
        if let Some(epoch) = self.epoch {
            typed = typed.with_epoch(epoch);
        }
        if let Some(retry_after_ms) = self.retry_after_ms {
            typed = typed.with_retry_after_ms(retry_after_ms);
        }
        typed
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspacePhase {
    Ready,
    Flushing,
}

impl WorkspacePhase {
    pub fn as_str(self) -> &'static str {
        match self {
            WorkspacePhase::Ready => "ready",
            WorkspacePhase::Flushing => "flushing",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventOutcome {
    pub applied: bool,
    pub reason: Option<String>,
    pub epoch: u64,
    pub state: WorkspacePhase,
}

/// Result of an operator recovery, returned by `/admin/recover`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryOutcome {
    pub workspace: String,
    pub cleared: Vec<String>,
    pub epoch: u64,
}

/// Recovery refusal. A storage failure is not retryable: retrying cannot make
/// the durable transaction state consistent.
#[derive(Debug)]
pub enum RecoveryError {
    Busy(WorkspaceBusy),
    Storage(String),
}

#[derive(Debug)]
struct WorkspaceState {
    epoch: u64,
    activated_epoch: u64,
    state: WorkspacePhase,
    runtime_generation: u64,
    last_observed_head: Option<String>,
    last_observed_fingerprint: Option<String>,
    last_mutation_id: Option<String>,
    seen_mutations: VecDeque<String>,
    git_active: BTreeSet<String>,
    terminal_transactions: VecDeque<String>,
}

impl WorkspaceState {
    fn new() -> Self {
        Self {
            epoch: 0,
            activated_epoch: 0,
            // Start fail-closed until a probe and readiness proof succeed.
            state: WorkspacePhase::Flushing,
            runtime_generation: 0,
            last_observed_head: None,
            last_observed_fingerprint: None,
            last_mutation_id: None,
            seen_mutations: VecDeque::with_capacity(DEDUP_WINDOW),
            git_active: BTreeSet::new(),
            terminal_transactions: VecDeque::with_capacity(DEDUP_WINDOW),
        }
    }
}

fn remember<T>(queue: &mut VecDeque<T>, value: T) {
    if queue.len() >= DEDUP_WINDOW {
        queue.pop_front();
    }
    queue.push_back(value);
}

#[derive(Debug, Clone)]
pub struct WorkspaceRuntimeConfig {
    pub settle_s: f64,
    pub activation_deadline_s: f64,
    pub queue_timeout_s: f64,
    pub barrier_timeout_s: f64,
    pub probe_timeout_s: f64,
    pub barrier_dir: Option<PathBuf>,
    pub spool_dir: Option<PathBuf>,
}

impl Default for WorkspaceRuntimeConfig {
    fn default() -> Self {
        Self {
            settle_s: 0.0,
            activation_deadline_s: ACTIVATION_DEADLINE.as_secs_f64(),
            queue_timeout_s: CALL_QUEUE_TIMEOUT.as_secs_f64(),
            barrier_timeout_s: BARRIER_TIMEOUT.as_secs_f64(),
            probe_timeout_s: PROBE_TIMEOUT.as_secs_f64(),
            barrier_dir: None,
            spool_dir: None,
        }
    }
}

/// Holds one workspace's FIFO gate plus the epoch/generation snapshot observed
/// after admission. Dropping it releases the gate even on cancellation.
#[derive(Debug)]
pub struct Admission {
    pub epoch: u64,
    pub generation: u64,
    pub probe: ProbeResult,
    _gate: OwnedMutexGuard<()>,
}

/// Shared write barrier for one workspace. Git hooks take the exclusive lock;
/// mutating Serena calls take this shared lock for the dispatch duration.
#[derive(Debug)]
pub struct BarrierGuard {
    file: Option<File>,
}

impl BarrierGuard {
    fn none() -> Self {
        Self { file: None }
    }
}

impl Drop for BarrierGuard {
    fn drop(&mut self) {
        if let Some(file) = &self.file {
            // Best effort: closing the descriptor also releases the lock.
            unsafe {
                libc::flock(file.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

#[derive(Debug, Clone)]
struct WorkspaceBarrier {
    path: PathBuf,
}

impl WorkspaceBarrier {
    fn acquire_shared(&self, timeout: Duration) -> Result<BarrierGuard, ()> {
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&self.path)
            .map_err(|_| ())?;
        let started = Instant::now();
        loop {
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
            if result == 0 {
                return Ok(BarrierGuard { file: Some(file) });
            }
            let would_block = std::io::Error::last_os_error()
                .raw_os_error()
                .is_some_and(|code| code == libc::EWOULDBLOCK || code == libc::EAGAIN);
            if !would_block || started.elapsed() >= timeout {
                return Err(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// One workspace's admission gate, epoch state, barrier, and spool drain.
pub struct WorkspaceRuntime {
    workspace: String,
    probe: Arc<dyn WorktreeProbe>,
    gate: Arc<Mutex<()>>,
    state: StdMutex<WorkspaceState>,
    barrier: Option<WorkspaceBarrier>,
    spool_dir: Option<PathBuf>,
    state_path: Option<PathBuf>,
    state_load_error: StdMutex<Option<String>>,
    activation_deadline: Duration,
    queue_timeout: Duration,
    barrier_timeout: Duration,
    probe_timeout: Duration,
}

impl WorkspaceRuntime {
    /// Retry budget for errors whose recovery is a fresh activation: the
    /// post-eviction restart plus language-server warmup bounded by the
    /// activation deadline.
    fn activation_retry_ms(&self) -> u64 {
        self.activation_deadline.as_millis() as u64
    }

    /// Retry budget for gate-queue waits: the configured queue timeout the
    /// caller already waited out.
    fn queue_retry_ms(&self) -> u64 {
        self.queue_timeout.as_millis() as u64
    }

    pub fn new(
        workspace: impl Into<String>,
        probe: Arc<dyn WorktreeProbe>,
        config: WorkspaceRuntimeConfig,
    ) -> Self {
        let workspace = workspace.into();
        let digest = workspace_digest(&workspace);
        let barrier = config.barrier_dir.as_ref().map(|dir| WorkspaceBarrier {
            path: dir.join(format!("{digest}.lock")),
        });
        let state_path = config
            .spool_dir
            .as_ref()
            .map(|dir| dir.join(".state").join(format!("{digest}.state.json")));
        let runtime = Self {
            workspace,
            probe,
            gate: Arc::new(Mutex::new(())),
            state: StdMutex::new(WorkspaceState::new()),
            barrier,
            spool_dir: config.spool_dir,
            state_path,
            state_load_error: StdMutex::new(None),
            activation_deadline: Duration::try_from_secs_f64(config.activation_deadline_s)
                .unwrap_or(ACTIVATION_DEADLINE),
            queue_timeout: Duration::try_from_secs_f64(config.queue_timeout_s)
                .unwrap_or(CALL_QUEUE_TIMEOUT),
            barrier_timeout: Duration::try_from_secs_f64(config.barrier_timeout_s)
                .unwrap_or(BARRIER_TIMEOUT),
            probe_timeout: Duration::try_from_secs_f64(config.probe_timeout_s)
                .unwrap_or(PROBE_TIMEOUT),
        };
        if let Err(error) = runtime.load_state() {
            *runtime
                .state_load_error
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error);
            runtime.lock_state().state = WorkspacePhase::Flushing;
        }
        runtime
    }

    pub fn workspace(&self) -> &str {
        &self.workspace
    }

    pub fn phase(&self) -> WorkspacePhase {
        self.lock_state().state
    }

    pub fn epoch(&self) -> u64 {
        self.lock_state().epoch
    }

    pub fn runtime_generation(&self) -> u64 {
        self.lock_state().runtime_generation
    }

    pub fn active_transactions(&self) -> Vec<String> {
        self.lock_state().git_active.iter().cloned().collect()
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, WorkspaceState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn load_state(&self) -> Result<(), String> {
        let Some(path) = &self.state_path else {
            return Ok(());
        };
        let contents = match fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(format!(
                    "cannot read persisted workspace state {}: {error}",
                    path.display()
                ))
            }
        };
        let value = serde_json::from_str::<Value>(&contents).map_err(|error| {
            format!(
                "cannot parse persisted workspace state {}: {error}",
                path.display()
            )
        })?;
        validate_persisted_state(&value).map_err(|error| {
            format!(
                "invalid persisted workspace state {}: {error}",
                path.display()
            )
        })?;
        let mut state = self.lock_state();
        state.terminal_transactions = bounded_queue(
            value
                .get("terminal_transactions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string),
        );
        state.git_active = value
            .get("git_active")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        state.last_observed_head = value
            .get("last_observed_head")
            .and_then(Value::as_str)
            .map(str::to_string);
        state.last_observed_fingerprint = value
            .get("last_observed_fingerprint")
            .and_then(Value::as_str)
            .map(str::to_string);
        Ok(())
    }

    fn ensure_state_loaded(&self) -> Result<(), WorkspaceBusy> {
        let unavailable = self
            .state_load_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some();
        if !unavailable {
            return Ok(());
        }
        match self.load_state() {
            Ok(()) => {
                *self
                    .state_load_error
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
                Ok(())
            }
            Err(error) => {
                *self
                    .state_load_error
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error);
                self.lock_state().state = WorkspacePhase::Flushing;
                // State-load I/O failure: immediate retry is genuinely the
                // right cadence; the 1s floor is honest here.
                Err(WorkspaceBusy::flushing(&self.workspace, Some(self.epoch())))
            }
        }
    }

    fn persist(&self, state: &WorkspaceState) -> std::io::Result<()> {
        let Some(path) = &self.state_path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let payload = json!({
            "workspace": self.workspace,
            "terminal_transactions": state.terminal_transactions,
            "git_active": state.git_active,
            "last_observed_head": state.last_observed_head,
            "last_observed_fingerprint": state.last_observed_fingerprint,
        });
        let temporary = path.with_extension("tmp");
        fs::write(&temporary, serde_json::to_vec(&payload)?)?;
        fs::rename(temporary, path)
    }

    async fn probe_now(&self) -> ProbeResult {
        let probe = Arc::clone(&self.probe);
        let workspace = PathBuf::from(&self.workspace);
        let timeout = self.probe_timeout;
        tokio::task::spawn_blocking(move || probe.probe(&workspace, timeout))
            .await
            .unwrap_or_else(|_| ProbeResult::failed("worktree probe task failed"))
    }

    /// Apply one hook event: `begin`, `ref_committed`, `worktree_completed`, or
    /// `aborted`. Bookkeeping rolls back on a persistence failure, but the
    /// advanced epoch and `flushing` state are retained so a read that started
    /// before the mutation is still fenced.
    pub fn apply_event(&self, event: &Value) -> Result<EventOutcome, String> {
        let phase = event.get("phase").and_then(Value::as_str);
        let transaction_id = event.get("transaction_id").and_then(Value::as_str);
        let mutation_id = event.get("mutation_id").and_then(Value::as_str);
        if !matches!(
            phase,
            Some("begin" | "ref_committed" | "worktree_completed" | "aborted")
        ) {
            let state = self.lock_state();
            return Ok(EventOutcome {
                applied: false,
                reason: Some("unknown_phase".into()),
                epoch: state.epoch,
                state: state.state,
            });
        }
        let mut state = self.lock_state();
        if let Some(transaction_id) = transaction_id {
            if state
                .terminal_transactions
                .contains(&transaction_id.to_string())
            {
                return Ok(EventOutcome {
                    applied: false,
                    reason: Some("tombstoned".into()),
                    epoch: state.epoch,
                    state: state.state,
                });
            }
        }
        let snapshot = (
            state.git_active.clone(),
            state.terminal_transactions.clone(),
            state.seen_mutations.clone(),
            state.last_mutation_id.clone(),
        );
        if phase == Some("begin") {
            if let Some(mutation_id) = mutation_id {
                if state.seen_mutations.contains(&mutation_id.to_string()) {
                    return Ok(EventOutcome {
                        applied: false,
                        reason: Some("duplicate".into()),
                        epoch: state.epoch,
                        state: state.state,
                    });
                }
                remember(&mut state.seen_mutations, mutation_id.to_string());
                state.last_mutation_id = Some(mutation_id.to_string());
            }
            if let Some(transaction_id) = transaction_id {
                state.git_active.insert(transaction_id.to_string());
            }
        } else if let Some(transaction_id) = transaction_id {
            state.git_active.remove(transaction_id);
            remember(&mut state.terminal_transactions, transaction_id.to_string());
        }
        state.epoch += 1;
        state.state = WorkspacePhase::Flushing;
        if let Err(error) = self.persist(&state) {
            state.git_active = snapshot.0;
            state.terminal_transactions = snapshot.1;
            state.seen_mutations = snapshot.2;
            state.last_mutation_id = snapshot.3;
            state.state = WorkspacePhase::Flushing;
            return Err(error.to_string());
        }
        Ok(EventOutcome {
            applied: true,
            reason: None,
            epoch: state.epoch,
            state: state.state,
        })
    }

    /// Bump this workspace's epoch, surgically. Returns false on duplicate.
    pub fn invalidate(&self, mutation_id: Option<&str>) -> bool {
        let mut state = self.lock_state();
        if let Some(mutation_id) = mutation_id {
            if state.seen_mutations.contains(&mutation_id.to_string()) {
                return false;
            }
            remember(&mut state.seen_mutations, mutation_id.to_string());
            state.last_mutation_id = Some(mutation_id.to_string());
        }
        state.epoch += 1;
        state.state = WorkspacePhase::Flushing;
        true
    }

    /// Readiness failed after the settle proof; never leave this epoch Ready.
    pub fn mark_flushing(&self) {
        let mut state = self.lock_state();
        state.state = WorkspacePhase::Flushing;
        state.activated_epoch = 0;
    }

    /// Final CAS after the readiness proof. A hook event or generation loss
    /// between settle and readiness aborts instead of marking ready.
    pub fn reconfirm(&self, admission: &Admission) -> Result<(), WorkspaceBusy> {
        let mut state = self.lock_state();
        if !Self::is_ready_for(&state, admission) {
            state.state = WorkspacePhase::Flushing;
            return Err(WorkspaceBusy::flushing_with_retry(
                &self.workspace,
                Some(state.epoch),
                self.activation_retry_ms(),
            ));
        }
        Ok(())
    }

    /// A dispatched write whose outcome/cancellation was not settled. The
    /// next call must re-prove the workspace before serving anything.
    pub fn dispatch_unknown(&self) {
        let mut state = self.lock_state();
        state.epoch += 1;
        state.state = WorkspacePhase::Flushing;
    }

    /// Operator recovery for a stranded `begin` (Python `/admin/recover`).
    ///
    /// Clears every active transaction (or only `transaction_id`) and
    /// tombstones each cleared ID so a delayed/replayed `begin` cannot
    /// resurrect it. Recovery refuses while a git lock is held or the probe
    /// failed unless `force` is explicit; a forced recovery is the operator's
    /// accepted risk after the lock/settle proof is unavailable.
    pub async fn recover(
        &self,
        transaction_id: Option<&str>,
        force: bool,
    ) -> Result<(Vec<String>, u64), RecoveryError> {
        // Intentional parity with `serena_workspaces.py`: the probe runs
        // outside the state lock. A begin completing in the gap is cleared and
        // tombstoned by this recovery; operators use targeted recovery when
        // that is not acceptable. Fixing only Rust would diverge from the
        // differential oracle.
        self.ensure_state_loaded().map_err(RecoveryError::Busy)?;
        let probe = self.probe_now().await;
        if !force && (probe.lock_held || probe.error.is_some()) {
            // Python refuses before touching state. A refused operator call on
            // a Ready workspace must not turn it into a flushing outage.
            return Err(RecoveryError::Busy(WorkspaceBusy::flushing_with_retry(
                &self.workspace,
                Some(self.epoch()),
                self.activation_retry_ms(),
            )));
        }
        let mut state = self.lock_state();
        let snapshot = (
            state.git_active.clone(),
            state.terminal_transactions.clone(),
        );
        let mut cleared: Vec<String> = match transaction_id {
            Some(transaction_id) => vec![transaction_id.to_string()],
            None => state.git_active.iter().cloned().collect(),
        };
        cleared.sort();
        // Bounded exactly like Python's `deque(maxlen=DEDUP_WINDOW)`. A batch
        // larger than the replay window evicts its oldest tombstones; operators
        // should recover targeted transaction ids instead of clearing a very
        // large batch. Changing only Rust would break the differential oracle.
        for item in &cleared {
            state.git_active.remove(item);
            remember(&mut state.terminal_transactions, item.clone());
        }
        state.epoch += 1;
        state.state = WorkspacePhase::Flushing;
        state.activated_epoch = 0;
        if let Err(error) = self.persist(&state) {
            // The durable transaction is still active. Keep the in-memory
            // fence consistent with disk so admission cannot serve while a
            // stranded begin may resurrect after restart.
            state.git_active = snapshot.0;
            state.terminal_transactions = snapshot.1;
            state.state = WorkspacePhase::Flushing;
            eprintln!(
                "engram-mcp: recovery persistence failed for {}: {error}",
                self.workspace
            );
            return Err(RecoveryError::Storage(format!(
                "recovery persistence failed for {}: {error}",
                self.workspace
            )));
        }
        Ok((cleared, state.epoch))
    }

    /// A lost/recycled upstream process clears readiness and fences the old
    /// runtime generation.
    pub fn runtime_lost(&self) {
        let mut state = self.lock_state();
        state.runtime_generation += 1;
        state.state = WorkspacePhase::Flushing;
        state.activated_epoch = 0;
    }

    /// Drain this workspace's pending hook events. Corrupt files are removed;
    /// event files for other workspaces are left for their own drain. A queued
    /// event that cannot be applied (for example a persistence failure) keeps
    /// its file and makes admission fail closed instead of silently dropping a
    /// pending invalidation.
    pub fn drain_spool(&self) -> Result<usize, String> {
        let Some(directory) = &self.spool_dir else {
            return Ok(0);
        };
        let events = read_spool_events(directory, Some(&self.workspace))?;
        let mut applied = 0;
        let mut failures = Vec::new();
        for (event, path) in events {
            match self.apply_event(&event) {
                Ok(_) => {
                    let _ = fs::remove_file(path);
                    applied += 1;
                }
                Err(error) => failures.push(error),
            }
        }
        if failures.is_empty() {
            Ok(applied)
        } else {
            Err(format!(
                "pending invalidation could not be applied: {}",
                failures.join("; ")
            ))
        }
    }

    /// Acquire the FIFO gate and snapshot the post-probe epoch/generation.
    pub async fn admit(&self) -> Result<Admission, WorkspaceBusy> {
        self.admit_internal(false).await
    }

    /// Admission for scoped calls: reconcile the spool after taking the gate
    /// so a hook that queued an event while this call waited cannot be missed.
    pub async fn admit_reconciled(&self) -> Result<Admission, WorkspaceBusy> {
        self.admit_internal(true).await
    }

    async fn admit_internal(&self, reconcile: bool) -> Result<Admission, WorkspaceBusy> {
        let gate = tokio::time::timeout(self.queue_timeout, self.gate.clone().lock_owned())
            .await
            .map_err(|_| {
                WorkspaceBusy::flushing_with_retry(
                    &self.workspace,
                    Some(self.epoch()),
                    self.queue_retry_ms(),
                )
            })?;
        self.ensure_state_loaded()?;
        if reconcile {
            // Spool I/O failure during admission: immediate retry is the
            // right cadence; the 1s floor is honest here.
            self.drain_spool()
                .map_err(|_| WorkspaceBusy::flushing(&self.workspace, Some(self.epoch())))?;
        }
        let probe = self.probe_now().await;
        let (epoch, generation) = self.apply_probe(&probe);
        Ok(Admission {
            epoch,
            generation,
            probe,
            _gate: gate,
        })
    }

    fn apply_probe(&self, probe: &ProbeResult) -> (u64, u64) {
        let mut state = self.lock_state();
        if probe.error.is_some() || probe.lock_held {
            state.state = WorkspacePhase::Flushing;
        } else if state
            .last_observed_fingerprint
            .as_ref()
            .is_some_and(|fingerprint| fingerprint != &probe.fingerprint)
        {
            state.epoch += 1;
            state.state = WorkspacePhase::Flushing;
        }
        state.last_observed_head = probe.head.clone();
        state.last_observed_fingerprint = Some(probe.fingerprint.clone());
        (state.epoch, state.runtime_generation)
    }

    pub fn needs_refresh(&self, admission: &Admission) -> bool {
        let state = self.lock_state();
        state.state != WorkspacePhase::Ready || state.activated_epoch != admission.epoch
    }

    /// Raise typed flushing when a git transaction has already been admitted
    /// for this workspace and no refresh is otherwise needed.
    pub fn check_reconciled(&self, admission: &Admission) -> Result<(), WorkspaceBusy> {
        let mut state = self.lock_state();
        if !state.git_active.is_empty() {
            state.state = WorkspacePhase::Flushing;
            return Err(WorkspaceBusy::flushing_with_retry(
                &self.workspace,
                Some(state.epoch),
                self.activation_retry_ms(),
            ));
        }
        let _ = admission;
        Ok(())
    }

    /// Run the activation path under the epoch/generation CAS and prove the
    /// worktree did not move between the admission probe and the settle probe.
    pub async fn ensure_ready<F>(
        &self,
        admission: &mut Admission,
        prepare: F,
    ) -> Result<(), WorkspaceBusy>
    where
        F: std::future::Future<Output = Result<(), PrepareError>>,
    {
        let probe = self.probe_now().await;
        if probe.lock_held || probe.error.is_some() {
            return Err(WorkspaceBusy::flushing_with_retry(
                &self.workspace,
                Some(admission.epoch),
                self.activation_retry_ms(),
            ));
        }
        if !self.lock_state().git_active.is_empty() {
            return Err(WorkspaceBusy::flushing_with_retry(
                &self.workspace,
                Some(admission.epoch),
                self.activation_retry_ms(),
            ));
        }

        match tokio::time::timeout(self.activation_deadline, prepare).await {
            Ok(Ok(())) => {}
            Ok(Err(failure)) => {
                eprintln!(
                    "engram-mcp: activation failed for {}: {}",
                    self.workspace, failure.message
                );
                // A prepare failure that knows its recovery time (the
                // supervisor's refused-eviction wait) advertises it; every
                // other prepare failure recovers via a fresh activation, so
                // the activation budget is the honest fallback.
                let retry_after_ms = failure
                    .retry_after_ms
                    .unwrap_or_else(|| self.activation_retry_ms());
                return Err(WorkspaceBusy::flushing_with_retry(
                    &self.workspace,
                    Some(admission.epoch),
                    retry_after_ms,
                ));
            }
            Err(_) => {
                eprintln!(
                    "engram-mcp: activation deadline expired for {}",
                    self.workspace
                );
                return Err(WorkspaceBusy::flushing_with_retry(
                    &self.workspace,
                    Some(admission.epoch),
                    self.activation_retry_ms(),
                ));
            }
        }

        let start_generation;
        {
            let mut state = self.lock_state();
            if state.epoch != admission.epoch || !state.git_active.is_empty() {
                state.state = WorkspacePhase::Flushing;
                return Err(WorkspaceBusy::flushing_with_retry(
                    &self.workspace,
                    Some(state.epoch),
                    self.activation_retry_ms(),
                ));
            }
            // A planned supervisor recycle increments the generation while the
            // old process is torn down; bind the proof to the replacement.
            start_generation = state.runtime_generation;
        }

        let settled = self.probe_now().await;
        if settled.lock_held
            || settled.error.is_some()
            || settled.head != probe.head
            || settled.fingerprint != probe.fingerprint
        {
            return Err(WorkspaceBusy::flushing_with_retry(
                &self.workspace,
                Some(admission.epoch),
                self.activation_retry_ms(),
            ));
        }

        {
            let mut state = self.lock_state();
            if state.epoch != admission.epoch
                || state.runtime_generation != start_generation
                || !state.git_active.is_empty()
            {
                state.state = WorkspacePhase::Flushing;
                return Err(WorkspaceBusy::flushing_with_retry(
                    &self.workspace,
                    Some(state.epoch),
                    self.activation_retry_ms(),
                ));
            }
            state.state = WorkspacePhase::Ready;
            state.activated_epoch = admission.epoch;
            state.last_observed_head = settled.head.clone();
            state.last_observed_fingerprint = Some(settled.fingerprint.clone());
        }
        admission.generation = start_generation;
        admission.probe = settled;
        Ok(())
    }

    /// Acquire the shared write barrier, then re-check state and re-probe
    /// immediately before dispatch so a checkout cannot start between the
    /// freshness check and the write.
    pub async fn acquire_write_barrier(
        &self,
        admission: &mut Admission,
    ) -> Result<BarrierGuard, WorkspaceBusy> {
        {
            let mut state = self.lock_state();
            if !Self::is_ready_for(&state, admission) {
                state.state = WorkspacePhase::Flushing;
                return Err(WorkspaceBusy::flushing_with_retry(
                    &self.workspace,
                    Some(state.epoch),
                    self.activation_retry_ms(),
                ));
            }
        }
        let Some(barrier) = self.barrier.clone() else {
            return Ok(BarrierGuard::none());
        };
        let timeout = self.barrier_timeout;
        // Barrier waits are bounded by barrier_timeout (seconds, not the
        // activation budget); the 1s floor is an honest immediate retry.
        let guard = tokio::task::spawn_blocking(move || barrier.acquire_shared(timeout))
            .await
            .map_err(|_| WorkspaceBusy::flushing(&self.workspace, Some(admission.epoch)))?
            .map_err(|_| WorkspaceBusy::flushing(&self.workspace, Some(admission.epoch)))?;

        {
            let mut state = self.lock_state();
            if !Self::is_ready_for(&state, admission) {
                state.state = WorkspacePhase::Flushing;
                return Err(WorkspaceBusy::flushing_with_retry(
                    &self.workspace,
                    Some(state.epoch),
                    self.activation_retry_ms(),
                ));
            }
        }
        let barrier_probe = self.probe_now().await;
        if barrier_probe.lock_held
            || barrier_probe.error.is_some()
            || barrier_probe.head != admission.probe.head
            || barrier_probe.fingerprint != admission.probe.fingerprint
        {
            return Err(WorkspaceBusy::flushing_with_retry(
                &self.workspace,
                Some(admission.epoch),
                self.activation_retry_ms(),
            ));
        }
        {
            let mut state = self.lock_state();
            if !Self::is_ready_for(&state, admission) {
                state.state = WorkspacePhase::Flushing;
                return Err(WorkspaceBusy::flushing_with_retry(
                    &self.workspace,
                    Some(state.epoch),
                    self.activation_retry_ms(),
                ));
            }
        }
        Ok(guard)
    }

    fn is_ready_for(state: &WorkspaceState, admission: &Admission) -> bool {
        state.state == WorkspacePhase::Ready
            && state.epoch == admission.epoch
            && state.activated_epoch == admission.epoch
            && state.runtime_generation == admission.generation
            && state.git_active.is_empty()
    }

    /// Post-call settle: a read whose probe/state changed is discarded as
    /// flushing; a write whose epoch/generation changed is `outcome_unknown`
    /// and never replayed.
    pub async fn finish(
        &self,
        admission: &Admission,
        read_only: bool,
    ) -> Result<(), WorkspaceBusy> {
        // Apply events queued while the call ran before accepting the result.
        // Spool I/O failure: immediate retry is the right cadence; the 1s
        // floor is honest here.
        self.drain_spool()
            .map_err(|_| WorkspaceBusy::flushing(&self.workspace, Some(self.epoch())))?;
        let post = self.probe_now().await;
        let (still_fresh, epoch) = {
            let mut state = self.lock_state();
            if post.error.is_some()
                || post.lock_held
                || post.fingerprint != admission.probe.fingerprint
            {
                state.epoch += 1;
                state.state = WorkspacePhase::Flushing;
            }
            let still_fresh = state.epoch == admission.epoch
                && state.activated_epoch == admission.epoch
                && state.runtime_generation == admission.generation
                && state.state == WorkspacePhase::Ready;
            (still_fresh, state.epoch)
        };
        if still_fresh {
            return Ok(());
        }
        if read_only {
            Err(WorkspaceBusy::flushing_with_retry(
                &self.workspace,
                Some(epoch),
                self.activation_retry_ms(),
            ))
        } else {
            Err(WorkspaceBusy::outcome_unknown(&self.workspace, Some(epoch)))
        }
    }
}

fn bounded_queue<I>(values: I) -> VecDeque<String>
where
    I: IntoIterator<Item = String>,
{
    let mut queue = VecDeque::with_capacity(DEDUP_WINDOW);
    for value in values {
        remember(&mut queue, value);
    }
    queue
}

/// Read pending events without deleting them. Corrupt `*.json` files are
/// removed; non-event JSON (for example persisted state) is left alone.
pub fn read_spool_events(
    directory: &Path,
    workspace: Option<&str>,
) -> Result<Vec<(Value, PathBuf)>, String> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!(
                "cannot scan invalidation spool {}: {error}",
                directory.display()
            ))
        }
    };
    let mut events = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            format!(
                "cannot read invalidation spool entry in {}: {error}",
                directory.display()
            )
        })?;
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        let contents = match fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(format!(
                    "cannot read invalidation event {}: {error}",
                    path.display()
                ))
            }
        };
        let Ok(event) = serde_json::from_str::<Value>(&contents) else {
            let _ = fs::remove_file(&path);
            continue;
        };
        if event.get("phase").and_then(Value::as_str).is_none()
            || event
                .get("transaction_id")
                .and_then(Value::as_str)
                .is_none()
        {
            continue;
        }
        if let Some(workspace) = workspace {
            let event_workspace = event
                .get("workspace")
                .and_then(Value::as_str)
                .map(canonical_workspace);
            if event_workspace.as_deref() != Some(workspace) {
                continue;
            }
        }
        events.push((event, path));
    }
    events.sort_by(|left, right| left.1.cmp(&right.1));
    Ok(events)
}

fn canonical_workspace(workspace: &str) -> String {
    let expanded = if workspace == "~" || workspace.starts_with("~/") {
        std::env::var_os("HOME")
            .map(|home| {
                let mut path = PathBuf::from(home);
                if let Some(rest) = workspace.strip_prefix("~/") {
                    path.push(rest);
                }
                path
            })
            .unwrap_or_else(|| PathBuf::from(workspace))
    } else {
        PathBuf::from(workspace)
    };
    fs::canonicalize(&expanded)
        .unwrap_or(expanded)
        .to_string_lossy()
        .into_owned()
}

/// Stable per-workspace filename prefix. Matches the git-hook broker and the
/// Python multiplex (`sha256(workspace).hexdigest()[:16]`) so both sides open
/// the same barrier and state file.
pub fn workspace_digest(workspace: &str) -> String {
    let digest = Sha256::digest(workspace.as_bytes());
    digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

const GIT_ENV_VARS: [&str; 6] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

fn git_command() -> Command {
    let mut command = Command::new("git");
    // A caller's GIT_DIR/GIT_WORK_TREE can make an unrelated checkout look
    // like the probed worktree. Match the authorizer and Python probe.
    for key in GIT_ENV_VARS {
        command.env_remove(key);
    }
    command
}

fn run_git(workspace: &Path, arguments: &[&str], timeout: Duration) -> Option<String> {
    match run_git_status(workspace, arguments, timeout) {
        Ok(GitRunStatus::Stdout(output)) => Some(output),
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum GitRunStatus {
    Stdout(String),
    Exit(i32),
}

/// `Err(())` means the probe could not be completed (spawn, timeout, signal,
/// or I/O). A normal non-zero exit is preserved so callers can distinguish
/// `symbolic-ref` status 1 (detached HEAD) from status 128/other errors.
fn run_git_status(
    workspace: &Path,
    arguments: &[&str],
    timeout: Duration,
) -> Result<GitRunStatus, ()> {
    let mut command = git_command();
    command
        .arg("-C")
        .arg(workspace)
        .args(arguments)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    let mut child = command.spawn().map_err(|_| ())?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                terminate_group(child.id(), libc::SIGTERM);
                if wait_until(&mut child, Duration::from_millis(250)) {
                    return Err(());
                }
                terminate_group(child.id(), libc::SIGKILL);
                let _ = child.wait();
                return Err(());
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(());
            }
        }
    };
    if !status.success() {
        return status.code().map(GitRunStatus::Exit).ok_or(());
    }
    let mut output = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        stdout.read_to_string(&mut output).map_err(|_| ())?;
    }
    Ok(GitRunStatus::Stdout(output.trim().to_string()))
}

fn symbolic_ref_reference(result: Result<GitRunStatus, ()>) -> Result<Option<String>, ()> {
    match result {
        Ok(GitRunStatus::Stdout(output)) => Ok(Some(output).filter(|value| !value.is_empty())),
        Ok(GitRunStatus::Exit(1)) => Ok(None),
        Ok(GitRunStatus::Exit(_)) | Err(()) => Err(()),
    }
}

fn terminate_group(pid: u32, signal: i32) {
    unsafe {
        libc::killpg(pid as i32, signal);
    }
}

fn wait_until(child: &mut std::process::Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => return true,
        }
    }
    false
}

/// Startup/spool-drain helper used by the adapter. It applies every event for
/// an already-authorized workspace and deletes successfully applied files.
pub fn drain_spool_for_authorized(
    spool_dir: &Path,
    authorized_roots: &[PathBuf],
    runtime_for: &mut dyn FnMut(&str) -> Arc<WorkspaceRuntime>,
) -> Result<usize, String> {
    let mut applied = 0;
    for (event, path) in read_spool_events(spool_dir, None)? {
        let Some(workspace) = event.get("workspace").and_then(Value::as_str) else {
            continue;
        };
        let workspace = canonical_workspace(workspace);
        let root = PathBuf::from(&workspace);
        if !authorized_roots.iter().any(|allowed| allowed == &root) {
            continue;
        }
        let runtime = runtime_for(&workspace);
        if runtime.apply_event(&event).is_ok() {
            let _ = fs::remove_file(path);
            applied += 1;
        }
    }
    Ok(applied)
}

/// Map a runtime busy error to the adapter's typed backend error.
pub fn busy_to_backend(busy: WorkspaceBusy) -> crate::backend::BackendError {
    let typed = busy.to_typed();
    crate::backend::BackendError::permanent(typed.message()).typed(typed)
}

#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};

/// Test seam: a probe that returns a scripted sequence and records calls.
#[cfg(test)]
#[derive(Default)]
pub struct ScriptedProbe {
    results: StdMutex<VecDeque<ProbeResult>>,
    fallback: StdMutex<Option<ProbeResult>>,
    calls: AtomicBool,
}

#[cfg(test)]
impl ScriptedProbe {
    pub fn new(results: Vec<ProbeResult>) -> Self {
        Self {
            results: StdMutex::new(results.into()),
            fallback: StdMutex::new(None),
            calls: AtomicBool::new(false),
        }
    }

    pub fn with_fallback(self, fallback: ProbeResult) -> Self {
        *self
            .fallback
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(fallback);
        self
    }

    pub fn called(&self) -> bool {
        self.calls.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
impl WorktreeProbe for ScriptedProbe {
    fn probe(&self, _workspace: &Path, _timeout: Duration) -> ProbeResult {
        self.calls.store(true, Ordering::SeqCst);
        if let Some(result) = self
            .results
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()
        {
            return result;
        }
        self.fallback
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .unwrap_or(ProbeResult {
                head: Some("head".into()),
                fingerprint: "head|ref:refs/heads/main".into(),
                lock_held: false,
                error: None,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Write;
    use std::sync::atomic::AtomicUsize;

    const TEST_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

    fn probe(head: &str, lock: bool) -> ProbeResult {
        ProbeResult {
            head: Some(head.into()),
            fingerprint: format!("{head}|ref:refs/heads/main"),
            lock_held: lock,
            error: None,
        }
    }

    fn runtime(probe: Arc<dyn WorktreeProbe>) -> WorkspaceRuntime {
        WorkspaceRuntime::new(
            "/tmp/ws",
            probe,
            WorkspaceRuntimeConfig {
                queue_timeout_s: 0.1,
                ..Default::default()
            },
        )
    }

    #[test]
    fn invalidate_bumps_only_this_workspace_and_dedups() {
        let first = runtime(Arc::new(ScriptedProbe::new(vec![probe("a", false)])));
        assert!(first.invalidate(Some("m1")));
        let epoch = first.epoch();
        assert!(!first.invalidate(Some("m1")));
        assert_eq!(first.epoch(), epoch);

        let second = runtime(Arc::new(ScriptedProbe::new(vec![probe("a", false)])));
        assert!(second.invalidate(Some("m1")));
        assert_eq!(second.epoch(), 1);
        assert_eq!(first.epoch(), epoch);
    }

    #[test]
    fn ready_state_is_fail_closed_and_requires_a_refresh() {
        let runtime = runtime(Arc::new(ScriptedProbe::new(vec![probe("a", false)])));
        assert_eq!(runtime.phase(), WorkspacePhase::Flushing);
        assert_eq!(runtime.runtime_generation(), 0);
        assert_eq!(runtime.active_transactions(), Vec::<String>::new());
    }

    #[test]
    fn events_tombstone_terminal_transactions_and_dedup_begin() {
        let runtime = runtime(Arc::new(ScriptedProbe::new(vec![probe("a", false)])));
        let begin = json!({
            "workspace": "/tmp/ws",
            "mutation_id": "m1",
            "transaction_id": "t1",
            "phase": "begin"
        });
        let first = runtime.apply_event(&begin).unwrap();
        assert!(first.applied);
        assert_eq!(first.epoch, 1);
        assert_eq!(first.state, WorkspacePhase::Flushing);
        let duplicate = runtime.apply_event(&begin).unwrap();
        assert!(!duplicate.applied);
        assert_eq!(duplicate.reason.as_deref(), Some("duplicate"));
        assert_eq!(runtime.epoch(), 1);

        let terminal = json!({
            "workspace": "/tmp/ws",
            "mutation_id": "m1",
            "transaction_id": "t1",
            "phase": "ref_committed"
        });
        assert!(runtime.apply_event(&terminal).unwrap().applied);
        let replay = runtime.apply_event(&terminal).unwrap();
        assert!(!replay.applied);
        assert_eq!(replay.reason.as_deref(), Some("tombstoned"));
    }

    #[tokio::test]
    async fn recover_clears_and_tombstones_a_stranded_begin() {
        let runtime = runtime(Arc::new(ScriptedProbe::new(vec![probe("a", false)])));
        for (transaction, mutation) in [("t1", "m1"), ("t2", "m2")] {
            runtime
                .apply_event(&json!({
                    "workspace": "/tmp/ws",
                    "mutation_id": mutation,
                    "transaction_id": transaction,
                    "phase": "begin"
                }))
                .unwrap();
        }
        let epoch = runtime.epoch();
        let (cleared, _) = runtime.recover(None, false).await.unwrap();
        assert_eq!(cleared, vec!["t1".to_string(), "t2".to_string()]);
        assert_eq!(runtime.epoch(), epoch + 1);
        assert_eq!(runtime.phase(), WorkspacePhase::Flushing);
        assert!(runtime.active_transactions().is_empty());
        // A replayed begin is tombstoned, not resurrected.
        let replay = runtime
            .apply_event(&json!({
                "workspace": "/tmp/ws",
                "mutation_id": "m1",
                "transaction_id": "t1",
                "phase": "begin"
            }))
            .unwrap();
        assert!(!replay.applied);
        assert_eq!(replay.reason.as_deref(), Some("tombstoned"));
    }

    #[tokio::test]
    async fn recover_can_target_one_transaction() {
        let runtime = runtime(Arc::new(ScriptedProbe::new(vec![probe("a", false)])));
        runtime
            .apply_event(&json!({
                "workspace": "/tmp/ws",
                "mutation_id": "m1",
                "transaction_id": "t1",
                "phase": "begin"
            }))
            .unwrap();
        runtime
            .apply_event(&json!({
                "workspace": "/tmp/ws",
                "mutation_id": "m2",
                "transaction_id": "t2",
                "phase": "begin"
            }))
            .unwrap();
        let (cleared, _) = runtime.recover(Some("t1"), false).await.unwrap();
        assert_eq!(cleared, vec!["t1".to_string()]);
        assert_eq!(runtime.active_transactions(), vec!["t2".to_string()]);
    }

    #[tokio::test]
    async fn recovery_refuses_a_held_git_lock_unless_forced() {
        struct LockedProbe;
        impl WorktreeProbe for LockedProbe {
            fn probe(&self, _workspace: &Path, _timeout: Duration) -> ProbeResult {
                probe("a", true)
            }
        }
        let runtime = runtime(Arc::new(LockedProbe));
        let RecoveryError::Busy(busy) = runtime.recover(None, false).await.unwrap_err() else {
            panic!("a held lock must be a retryable busy refusal");
        };
        assert_eq!(busy.kind, crate::error::ErrorKind::WorkspaceFlushing);
        assert_eq!(runtime.phase(), WorkspacePhase::Flushing);

        // An explicit operator override is the documented recovery path.
        let (cleared, _) = runtime.recover(None, true).await.unwrap();
        assert!(cleared.is_empty());
    }

    #[tokio::test]
    async fn recovery_persistence_failure_keeps_the_transaction_active() {
        let directory = std::env::temp_dir().join(format!(
            "engram-288-recover-persist-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&directory).unwrap();
        let runtime = WorkspaceRuntime::new(
            "/tmp/ws",
            Arc::new(ScriptedProbe::new(vec![probe("a", false)])),
            WorkspaceRuntimeConfig {
                spool_dir: Some(directory.clone()),
                ..Default::default()
            },
        );
        runtime
            .apply_event(&json!({
                "workspace": "/tmp/ws",
                "mutation_id": "m1",
                "transaction_id": "t1",
                "phase": "begin"
            }))
            .unwrap();
        let state_path = runtime.state_path.clone().unwrap();
        fs::remove_file(&state_path).unwrap();
        fs::create_dir_all(&state_path).unwrap();
        let error = runtime.recover(None, false).await.unwrap_err();
        assert!(matches!(error, RecoveryError::Storage(_)), "{error:?}");
        assert_eq!(runtime.active_transactions(), vec!["t1".to_string()]);
        assert_eq!(runtime.phase(), WorkspacePhase::Flushing);
        let _ = fs::remove_dir_all(&directory);
    }

    #[tokio::test]
    async fn refused_recovery_leaves_a_ready_workspace_ready() {
        struct ToggleProbe {
            locked: std::sync::atomic::AtomicBool,
        }
        impl WorktreeProbe for ToggleProbe {
            fn probe(&self, _workspace: &Path, _timeout: Duration) -> ProbeResult {
                probe("a", self.locked.load(std::sync::atomic::Ordering::SeqCst))
            }
        }
        let probe = Arc::new(ToggleProbe {
            locked: std::sync::atomic::AtomicBool::new(false),
        });
        let runtime = WorkspaceRuntime::new(
            "/tmp/ws",
            probe.clone(),
            WorkspaceRuntimeConfig {
                queue_timeout_s: 0.1,
                ..Default::default()
            },
        );
        let mut admission = runtime.admit().await.unwrap();
        runtime
            .ensure_ready(&mut admission, async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(runtime.phase(), WorkspacePhase::Ready);
        probe
            .locked
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let RecoveryError::Busy(busy) = runtime.recover(None, false).await.unwrap_err() else {
            panic!("a refused recovery must be a busy refusal");
        };
        assert_eq!(busy.kind, crate::error::ErrorKind::WorkspaceFlushing);
        assert_eq!(runtime.phase(), WorkspacePhase::Ready);
    }

    #[test]
    fn persistence_failure_keeps_the_epoch_and_flushing_fence() {
        let directory = std::env::temp_dir().join(format!(
            "engram-287-persist-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&directory).unwrap();
        // A directory where the state file's parent should be makes persist
        // fail deterministically.
        fs::create_dir_all(directory.join(".state")).unwrap();
        let runtime = WorkspaceRuntime::new(
            "/tmp/ws",
            Arc::new(ScriptedProbe::new(vec![probe("a", false)])),
            WorkspaceRuntimeConfig {
                spool_dir: Some(directory.join("missing-parent")),
                ..Default::default()
            },
        );
        // Replace the state path with an unwritable directory after load.
        let state_path = runtime.state_path.clone().unwrap();
        fs::create_dir_all(&state_path).unwrap();
        let begin = json!({
            "workspace": "/tmp/ws",
            "mutation_id": "m1",
            "transaction_id": "t1",
            "phase": "begin"
        });
        assert!(runtime.apply_event(&begin).is_err());
        assert_eq!(runtime.epoch(), 1);
        assert_eq!(runtime.phase(), WorkspacePhase::Flushing);
        assert!(runtime.active_transactions().is_empty());
    }

    #[test]
    fn spool_read_ignores_state_files_and_removes_corrupt_entries() {
        let directory = std::env::temp_dir().join(format!(
            "engram-287-spool-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(directory.join(".state")).unwrap();
        fs::write(
            directory.join("event.json"),
            json!({
                "workspace": "/tmp/ws",
                "mutation_id": "m1",
                "transaction_id": "t1",
                "phase": "begin"
            })
            .to_string(),
        )
        .unwrap();
        fs::write(directory.join("corrupt.json"), "{not json").unwrap();
        fs::write(
            directory.join(".state/state.json"),
            json!({"workspace": "/tmp/ws", "phase": "begin"}).to_string(),
        )
        .unwrap();
        let events = read_spool_events(&directory, Some("/tmp/ws")).unwrap();
        assert_eq!(events.len(), 1);
        assert!(!directory.join("corrupt.json").exists());
        assert!(directory.join(".state/state.json").exists());
    }

    #[test]
    fn typed_busy_errors_match_the_python_contract() {
        let flushing = WorkspaceBusy::flushing("/ws", Some(3));
        let typed = flushing.to_typed();
        assert_eq!(typed.kind, ErrorKind::WorkspaceFlushing);
        assert_eq!(typed.epoch, Some(3));
        assert_eq!(typed.retry_after_ms, Some(1_000));
        assert!(typed.kind.retryable());
        assert_eq!(typed.kind.http_status(), 503);

        let unknown = WorkspaceBusy::outcome_unknown("/ws", Some(4)).to_typed();
        assert_eq!(unknown.kind, ErrorKind::OutcomeUnknown);
        assert_eq!(unknown.kind.http_status(), 409);
        assert!(!unknown.kind.retryable());
    }

    #[test]
    fn worktree_probe_detects_head_drift_and_locks() {
        let directory = std::env::temp_dir().join(format!(
            "engram-287-git-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&directory).unwrap();
        let run = |args: &[&str]| {
            assert!(git_command()
                .arg("-C")
                .arg(&directory)
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success());
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "test"]);
        fs::write(directory.join("a.txt"), "a").unwrap();
        run(&["add", "a.txt"]);
        run(&["commit", "-qm", "init"]);

        let before = probe_worktree(&directory, TEST_PROBE_TIMEOUT);
        assert!(before.error.is_none());
        assert!(!before.lock_held);
        let status = git_command()
            .arg("-C")
            .arg(&directory)
            .args(["status", "--porcelain"])
            .output()
            .unwrap();
        assert!(status.status.success());
        let after = probe_worktree(&directory, TEST_PROBE_TIMEOUT);
        assert_eq!(before.fingerprint, after.fingerprint);

        fs::File::create(directory.join(".git/index.lock"))
            .unwrap()
            .write_all(b"")
            .unwrap();
        let locked = probe_worktree(&directory, TEST_PROBE_TIMEOUT);
        assert!(locked.lock_held);
        assert!(locked.fingerprint.contains("lock:index.lock"));
    }

    #[tokio::test]
    async fn read_after_invalidation_refreshes_then_serves() {
        let probe = Arc::new(ScriptedProbe::new(vec![
            probe("a", false),
            probe("a", false),
            probe("a", false),
            probe("a", false),
        ]));
        let runtime = Arc::new(runtime(probe));
        let refreshes = Arc::new(AtomicUsize::new(0));

        let first = {
            let runtime = Arc::clone(&runtime);
            let refreshes = Arc::clone(&refreshes);
            async move {
                let mut admission = runtime.admit().await.unwrap();
                assert!(runtime.needs_refresh(&admission));
                runtime
                    .ensure_ready(&mut admission, async {
                        refreshes.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    })
                    .await
                    .unwrap();
                runtime.finish(&admission, true).await.unwrap();
            }
        };
        first.await;
        assert_eq!(refreshes.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.phase(), WorkspacePhase::Ready);
    }

    #[tokio::test]
    async fn epoch_change_mid_call_is_flushing_for_reads_and_unknown_for_writes() {
        let runtime = Arc::new(runtime(Arc::new(ScriptedProbe::new(vec![
            probe("a", false),
            probe("a", false),
            probe("a", false),
            probe("a", false),
            probe("a", false),
        ]))));
        for (index, (read_only, expected)) in [
            (true, ErrorKind::WorkspaceFlushing),
            (false, ErrorKind::OutcomeUnknown),
        ]
        .into_iter()
        .enumerate()
        {
            runtime.invalidate(Some(&format!("mid-{index}")));
            let mut admission = runtime.admit().await.unwrap();
            runtime
                .ensure_ready(&mut admission, async { Ok(()) })
                .await
                .unwrap();
            runtime.invalidate(Some(&format!("during-{index}")));
            let error = runtime.finish(&admission, read_only).await.unwrap_err();
            assert_eq!(error.kind, expected);
            assert_eq!(error.retryable, read_only);
        }
    }

    #[tokio::test]
    async fn lock_held_probe_never_forwards() {
        let runtime = runtime(Arc::new(ScriptedProbe::new(vec![
            probe("a", false),
            probe("a", true),
        ])));
        let mut admission = runtime.admit().await.unwrap();
        let error = runtime
            .ensure_ready(&mut admission, async { Ok(()) })
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::WorkspaceFlushing);
    }

    #[tokio::test]
    async fn queue_wait_is_bounded_and_returns_typed_flushing() {
        let runtime = Arc::new(runtime(Arc::new(ScriptedProbe::new(vec![]))));
        let _held = runtime.gate.clone().lock_owned().await;
        let error = runtime.admit().await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::WorkspaceFlushing);
        // The retry budget is the queue timeout the caller just waited out
        // (the runtime() helper sets queue_timeout_s = 0.1), not the 1s floor:
        // a client that already queued must not be told to retry immediately.
        assert_eq!(error.retry_after_ms, Some(100));
    }

    #[tokio::test]
    async fn activation_failure_stays_flushing_and_never_marks_ready() {
        let runtime = runtime(Arc::new(ScriptedProbe::new(vec![
            probe("a", false),
            probe("a", false),
        ])));
        let mut admission = runtime.admit().await.unwrap();
        let error = runtime
            .ensure_ready(&mut admission, async { Err("restart unavailable".into()) })
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::WorkspaceFlushing);
        assert_eq!(runtime.phase(), WorkspacePhase::Flushing);
    }

    #[tokio::test]
    async fn activation_failure_carries_activation_budget() {
        // The default runtime uses ACTIVATION_DEADLINE (20s): a prepare
        // failure must advertise that recovery floor, not the 1s floor, so a
        // client's retry cadence matches the restart it must wait out.
        let runtime = runtime(Arc::new(ScriptedProbe::new(vec![
            probe("a", false),
            probe("a", false),
        ])));
        let mut admission = runtime.admit().await.unwrap();
        let error = runtime
            .ensure_ready(&mut admission, async { Err("restart unavailable".into()) })
            .await
            .unwrap_err();
        assert_eq!(
            error.retry_after_ms,
            Some(ACTIVATION_DEADLINE.as_millis() as u64)
        );

        // Deadline expiry (the long-warmup timeout) advertises the same
        // budget: recovery is a fresh activation either way. Uses a tiny
        // deadline so the timeout fires in milliseconds, not 20 wall seconds.
        let expired = WorkspaceRuntime::new(
            "/tmp/ws",
            Arc::new(ScriptedProbe::new(vec![
                probe("a", false),
                probe("a", false),
            ])),
            WorkspaceRuntimeConfig {
                queue_timeout_s: 0.1,
                activation_deadline_s: 0.05,
                ..Default::default()
            },
        );
        let mut admission = expired.admit().await.unwrap();
        let error = expired
            .ensure_ready(&mut admission, async {
                tokio::time::sleep(ACTIVATION_DEADLINE * 2).await;
                Ok(())
            })
            .await
            .unwrap_err();
        assert_eq!(error.retry_after_ms, Some(50));
    }

    #[tokio::test]
    async fn write_barrier_cas_failure_carries_activation_budget() {
        // A state change between admission and the write barrier must
        // advertise the activation budget: the caller's recovery is a fresh
        // activation, not a 1s immediate retry.
        let barrier_dir = std::env::temp_dir().join(format!(
            "engram-344-barrier-budget-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&barrier_dir).unwrap();
        let runtime = WorkspaceRuntime::new(
            "/tmp/ws",
            Arc::new(ScriptedProbe::new(vec![
                probe("a", false),
                probe("a", false),
                probe("a", false),
            ])),
            WorkspaceRuntimeConfig {
                queue_timeout_s: 0.1,
                barrier_dir: Some(barrier_dir.clone()),
                ..Default::default()
            },
        );
        let mut admission = runtime.admit().await.unwrap();
        runtime
            .ensure_ready(&mut admission, async { Ok(()) })
            .await
            .unwrap();
        // An invalidation lands between readiness and the barrier: the CAS
        // fails and the flushing error carries the activation budget.
        runtime
            .apply_event(&json!({
                "phase": "begin",
                "transaction_id": "t1",
            }))
            .unwrap();
        let error = runtime
            .acquire_write_barrier(&mut admission)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::WorkspaceFlushing);
        assert_eq!(
            error.retry_after_ms,
            Some(ACTIVATION_DEADLINE.as_millis() as u64)
        );
        let _ = fs::remove_dir_all(&barrier_dir);
    }

    #[tokio::test]
    async fn ensure_ready_with_an_active_git_transaction_carries_activation_budget() {
        let runtime = runtime(Arc::new(ScriptedProbe::new(vec![
            probe("a", false),
            probe("a", false),
        ])));
        let mut admission = runtime.admit().await.unwrap();
        runtime
            .apply_event(&json!({
                "phase": "begin",
                "transaction_id": "t1",
            }))
            .unwrap();
        // An active git transaction blocks activation; the flushing error
        // carries the activation budget.
        let error = runtime
            .ensure_ready(&mut admission, async { Ok(()) })
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::WorkspaceFlushing);
        assert_eq!(
            error.retry_after_ms,
            Some(ACTIVATION_DEADLINE.as_millis() as u64)
        );
    }

    #[tokio::test]
    async fn runtime_loss_fences_the_next_generation() {
        let runtime = runtime(Arc::new(ScriptedProbe::new(vec![probe("a", false)])));
        runtime.runtime_lost();
        assert_eq!(runtime.runtime_generation(), 1);
        assert_eq!(runtime.phase(), WorkspacePhase::Flushing);
    }

    #[test]
    fn barrier_shared_lock_blocks_exclusive_hook_lock() {
        let directory = std::env::temp_dir().join(format!(
            "engram-287-barrier-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("barrier.lock");
        let barrier = WorkspaceBarrier { path: path.clone() };
        let guard = barrier.acquire_shared(Duration::from_millis(100)).unwrap();
        let exclusive = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .unwrap();
        let result = unsafe { libc::flock(exclusive.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_ne!(result, 0);
        drop(guard);
        let result = unsafe { libc::flock(exclusive.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(result, 0);
    }

    #[tokio::test]
    async fn write_barrier_times_out_when_a_hook_holds_the_exclusive_lock() {
        let directory = std::env::temp_dir().join(format!(
            "engram-287-hook-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join(format!("{}.lock", workspace_digest("/tmp/ws")));
        let runtime = Arc::new(WorkspaceRuntime::new(
            "/tmp/ws",
            Arc::new(ScriptedProbe::new(vec![
                probe("a", false),
                probe("a", false),
                probe("a", false),
            ])),
            WorkspaceRuntimeConfig {
                barrier_dir: Some(directory),
                barrier_timeout_s: 0.1,
                ..Default::default()
            },
        ));
        let hook = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(hook.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        let mut admission = runtime.admit().await.unwrap();
        runtime
            .ensure_ready(&mut admission, async { Ok(()) })
            .await
            .unwrap();
        let error = runtime
            .acquire_write_barrier(&mut admission)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::WorkspaceFlushing);
        assert_eq!(error.workspace.as_deref(), Some("/tmp/ws"));
    }

    #[tokio::test]
    async fn write_rejects_head_drift_before_dispatch() {
        let directory = std::env::temp_dir().join(format!(
            "engram-287-drift-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&directory).unwrap();
        let runtime = Arc::new(WorkspaceRuntime::new(
            "/tmp/ws",
            Arc::new(ScriptedProbe::new(vec![
                probe("a", false),
                probe("a", false),
                probe("a", false),
                probe("b", false),
            ])),
            WorkspaceRuntimeConfig {
                barrier_dir: Some(directory),
                ..Default::default()
            },
        ));
        let mut admission = runtime.admit().await.unwrap();
        runtime
            .ensure_ready(&mut admission, async { Ok(()) })
            .await
            .unwrap();
        let error = runtime
            .acquire_write_barrier(&mut admission)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::WorkspaceFlushing);
    }

    #[test]
    fn startup_drain_applies_only_authorized_workspaces() {
        let directory = std::env::temp_dir().join(format!(
            "engram-287-startup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&directory).unwrap();
        let allowed = directory.join("allowed");
        let outside = directory.join("outside");
        fs::create_dir_all(&allowed).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let event = |workspace: &Path, transaction: &str| {
            json!({
                "workspace": workspace,
                "mutation_id": transaction,
                "transaction_id": transaction,
                "phase": "begin"
            })
        };
        fs::write(
            directory.join("allowed.json"),
            event(&allowed, "t1").to_string(),
        )
        .unwrap();
        fs::write(
            directory.join("outside.json"),
            event(&outside, "t2").to_string(),
        )
        .unwrap();
        let mut runtimes: HashMap<String, Arc<WorkspaceRuntime>> = HashMap::new();
        let mut runtime_for = |workspace: &str| {
            Arc::clone(runtimes.entry(workspace.to_string()).or_insert_with(|| {
                Arc::new(WorkspaceRuntime::new(
                    workspace,
                    Arc::new(ScriptedProbe::new(vec![])),
                    WorkspaceRuntimeConfig::default(),
                ))
            }))
        };
        let applied = drain_spool_for_authorized(
            &directory,
            &[fs::canonicalize(&allowed).unwrap()],
            &mut runtime_for,
        )
        .unwrap();
        assert_eq!(applied, 1);
        assert!(!directory.join("allowed.json").exists());
        assert!(directory.join("outside.json").exists());
    }
}

#[cfg(test)]
mod extra_tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const TEST_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

    fn unique_dir(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "engram-287-extra-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn probe(head: &str, lock: bool) -> ProbeResult {
        ProbeResult {
            head: Some(head.into()),
            fingerprint: format!("{head}|ref:refs/heads/main"),
            lock_held: lock,
            error: None,
        }
    }

    fn runtime(probe: Arc<dyn WorktreeProbe>, workspace: &str) -> WorkspaceRuntime {
        WorkspaceRuntime::new(
            workspace,
            probe,
            WorkspaceRuntimeConfig {
                queue_timeout_s: 0.1,
                ..Default::default()
            },
        )
    }

    #[test]
    fn probe_git_commands_strip_hostile_git_environment() {
        let command = git_command();
        for key in GIT_ENV_VARS {
            assert!(
                command
                    .get_envs()
                    .any(|(name, value)| name == key && value.is_none()),
                "{key} must be removed from the probe environment"
            );
        }
    }

    #[test]
    fn workspace_digest_matches_the_python_and_hook_filename_prefix() {
        assert_eq!(workspace_digest("/tmp/ws"), "b011ea26cc731e1a");
    }

    #[test]
    fn unbound_and_ready_helpers_are_typed() {
        let typed = WorkspaceBusy {
            kind: ErrorKind::WorkspaceUnbound,
            workspace: None,
            epoch: None,
            retry_after_ms: None,
            retryable: false,
        }
        .to_typed();
        assert_eq!(typed.kind, ErrorKind::WorkspaceUnbound);
        assert_eq!(WorkspacePhase::Ready.as_str(), "ready");
        assert_eq!(WorkspacePhase::Flushing.as_str(), "flushing");
    }

    #[test]
    fn lock_inspection_distinguishes_absence_from_io_errors() {
        let directory = unique_dir("lock-inspection");
        let file = directory.join("not-a-dir");
        fs::write(&file, b"x").unwrap();
        assert!(!lock_present(&directory.join("missing.lock")).unwrap());
        assert!(lock_present(&file).unwrap());
        assert!(lock_present(&file.join("child.lock")).is_err());
    }

    #[test]
    fn probe_of_a_missing_worktree_fails_closed() {
        let result = probe_worktree(
            Path::new("/nonexistent/engram-287-worktree"),
            TEST_PROBE_TIMEOUT,
        );
        assert!(result.error.is_some());
        assert!(result.fingerprint.is_empty());
    }

    #[test]
    fn only_symbolic_ref_status_one_is_a_detached_head() {
        assert_eq!(
            symbolic_ref_reference(Ok(GitRunStatus::Stdout("refs/heads/main".into()))),
            Ok(Some("refs/heads/main".into()))
        );
        assert_eq!(symbolic_ref_reference(Ok(GitRunStatus::Exit(1))), Ok(None));
        assert!(symbolic_ref_reference(Ok(GitRunStatus::Exit(128))).is_err());
        assert!(symbolic_ref_reference(Err(())).is_err());
    }

    #[test]
    fn probe_accepts_a_detached_head_but_still_checks_index_locks() {
        let directory = unique_dir("detached");
        let git = |args: &[&str]| {
            assert!(git_command()
                .arg("-C")
                .arg(&directory)
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success());
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "test"]);
        git(&["commit", "-q", "--allow-empty", "-m", "init"]);
        git(&["checkout", "-q", "--detach"]);
        let result = probe_worktree(&directory, TEST_PROBE_TIMEOUT);
        assert!(result.error.is_none());
        assert!(result.fingerprint.ends_with("ref:"));
        fs::File::create(directory.join(".git/index.lock"))
            .unwrap()
            .write_all(b"")
            .unwrap();
        assert!(probe_worktree(&directory, TEST_PROBE_TIMEOUT).lock_held);
    }

    #[test]
    fn probe_detects_head_and_checked_out_ref_locks() {
        let directory = unique_dir("locks");
        let git = |args: &[&str]| {
            assert!(git_command()
                .arg("-C")
                .arg(&directory)
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success());
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "test"]);
        git(&["commit", "-q", "--allow-empty", "-m", "init"]);
        let head_lock = directory.join(".git/HEAD.lock");
        fs::File::create(&head_lock)
            .unwrap()
            .write_all(b"")
            .unwrap();
        let result = probe_worktree(&directory, TEST_PROBE_TIMEOUT);
        assert!(result.lock_held);
        assert!(result.fingerprint.contains("lock:HEAD.lock"));
        fs::remove_file(&head_lock).unwrap();

        let reference = git_command()
            .arg("-C")
            .arg(&directory)
            .args(["symbolic-ref", "-q", "HEAD"])
            .output()
            .unwrap();
        let reference = String::from_utf8_lossy(&reference.stdout)
            .trim()
            .to_string();
        let ref_lock = directory.join(".git").join(format!("{reference}.lock"));
        fs::create_dir_all(ref_lock.parent().unwrap()).unwrap();
        fs::File::create(&ref_lock).unwrap().write_all(b"").unwrap();
        let result = probe_worktree(&directory, TEST_PROBE_TIMEOUT);
        assert!(result.lock_held);
        assert!(result
            .fingerprint
            .contains(&format!("lock:{reference}.lock")));
    }

    #[test]
    fn dedup_window_evicts_the_oldest_mutation() {
        let runtime = runtime(Arc::new(ScriptedProbe::new(vec![])), "/tmp/ws-dedup-window");
        for index in 0..DEDUP_WINDOW + 2 {
            assert!(runtime.invalidate(Some(&format!("m-{index}"))));
        }
        assert!(runtime.invalidate(Some("m-0")));
    }

    #[test]
    fn auth_timeout_maps_to_the_typed_envelope() {
        let typed = WorkspaceBusy {
            kind: ErrorKind::WorkspaceAuthTimeout,
            workspace: None,
            epoch: None,
            retry_after_ms: None,
            retryable: true,
        }
        .to_typed();
        assert_eq!(typed.kind, ErrorKind::WorkspaceAuthTimeout);
        assert_eq!(typed.kind.http_status(), 503);
    }

    #[test]
    fn unusable_runtime_durations_fall_back_to_defaults() {
        let runtime = WorkspaceRuntime::new(
            "/tmp/ws-unusable-durations",
            Arc::new(ScriptedProbe::new(vec![])),
            WorkspaceRuntimeConfig {
                activation_deadline_s: f64::NAN,
                queue_timeout_s: f64::NAN,
                barrier_timeout_s: f64::NAN,
                ..Default::default()
            },
        );
        assert_eq!(runtime.phase(), WorkspacePhase::Flushing);
    }

    #[test]
    fn drain_spool_without_configuration_is_a_noop() {
        let runtime = runtime(Arc::new(ScriptedProbe::new(vec![])), "/tmp/ws-no-spool");
        assert_eq!(runtime.drain_spool(), Ok(0));
    }

    #[test]
    fn a_pending_event_that_cannot_persist_blocks_the_drain() {
        let directory = unique_dir("drain-failure");
        let runtime = WorkspaceRuntime::new(
            "/tmp/ws-drain-failure",
            Arc::new(ScriptedProbe::new(vec![])),
            WorkspaceRuntimeConfig {
                spool_dir: Some(directory.clone()),
                ..Default::default()
            },
        );
        let state_path = runtime.state_path.clone().unwrap();
        fs::create_dir_all(&state_path).unwrap();
        let event = directory.join("event.json");
        fs::write(
            &event,
            json!({
                "workspace": "/tmp/ws-drain-failure",
                "mutation_id": "m1",
                "transaction_id": "t1",
                "phase": "begin"
            })
            .to_string(),
        )
        .unwrap();
        let error = runtime.drain_spool().unwrap_err();
        assert!(error.contains("could not be applied"));
        assert!(event.exists(), "a failed event stays replayable");
    }

    #[tokio::test]
    async fn recovery_refuses_when_the_state_file_cannot_be_loaded() {
        let directory = unique_dir("recover-bad-state");
        let runtime = WorkspaceRuntime::new(
            "/tmp/ws-recover-bad-state",
            Arc::new(ScriptedProbe::new(vec![])),
            WorkspaceRuntimeConfig {
                spool_dir: Some(directory.clone()),
                ..Default::default()
            },
        );
        let state_path = runtime.state_path.clone().unwrap();
        fs::create_dir_all(state_path.parent().unwrap()).unwrap();
        fs::write(&state_path, "{not json").unwrap();
        let unavailable = WorkspaceRuntime::new(
            "/tmp/ws-recover-bad-state",
            Arc::new(ScriptedProbe::new(vec![])),
            WorkspaceRuntimeConfig {
                spool_dir: Some(directory),
                ..Default::default()
            },
        );
        assert!(matches!(
            unavailable.recover(None, true).await,
            Err(RecoveryError::Busy(_))
        ));
    }

    #[tokio::test]
    async fn malformed_persisted_state_types_block_admission() {
        let directory = unique_dir("bad-state-types");
        let runtime = WorkspaceRuntime::new(
            "/tmp/ws-bad-state-types",
            Arc::new(ScriptedProbe::new(vec![])),
            WorkspaceRuntimeConfig {
                spool_dir: Some(directory.clone()),
                ..Default::default()
            },
        );
        let state_path = runtime.state_path.clone().unwrap();
        fs::create_dir_all(state_path.parent().unwrap()).unwrap();
        fs::write(
            &state_path,
            r#"{"git_active":"t1","terminal_transactions":[]}"#,
        )
        .unwrap();
        let unavailable = WorkspaceRuntime::new(
            "/tmp/ws-bad-state-types",
            Arc::new(ScriptedProbe::new(vec![])),
            WorkspaceRuntimeConfig {
                spool_dir: Some(directory),
                ..Default::default()
            },
        );
        assert_eq!(
            unavailable.admit().await.unwrap_err().kind,
            ErrorKind::WorkspaceFlushing
        );
    }

    #[tokio::test]
    async fn an_unreadable_state_file_blocks_admission_until_it_is_fixed() {
        let directory = unique_dir("bad-state");
        let runtime = WorkspaceRuntime::new(
            "/tmp/ws-bad-state",
            Arc::new(ScriptedProbe::new(vec![])),
            WorkspaceRuntimeConfig {
                spool_dir: Some(directory.clone()),
                ..Default::default()
            },
        );
        let state_path = runtime.state_path.clone().unwrap();
        fs::create_dir_all(state_path.parent().unwrap()).unwrap();
        fs::write(&state_path, "{not json").unwrap();
        let unavailable = WorkspaceRuntime::new(
            "/tmp/ws-bad-state",
            Arc::new(ScriptedProbe::new(vec![])),
            WorkspaceRuntimeConfig {
                spool_dir: Some(directory.clone()),
                ..Default::default()
            },
        );
        let error = unavailable.admit().await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::WorkspaceFlushing);

        fs::write(&state_path, "{}").unwrap();
        let admission = unavailable.admit().await.unwrap();
        drop(admission);
        assert_eq!(unavailable.epoch(), 0);
    }

    #[test]
    fn state_load_without_a_file_starts_fail_closed() {
        let directory = unique_dir("no-state");
        let runtime = WorkspaceRuntime::new(
            "/tmp/ws-no-state",
            Arc::new(ScriptedProbe::new(vec![])),
            WorkspaceRuntimeConfig {
                spool_dir: Some(directory),
                ..Default::default()
            },
        );
        assert_eq!(runtime.epoch(), 0);
        assert_eq!(runtime.phase(), WorkspacePhase::Flushing);
    }

    #[test]
    fn canonical_workspace_expands_a_home_prefix() {
        let expanded = canonical_workspace("~/engram-287-missing-checkout");
        assert!(!expanded.starts_with('~'), "{expanded}");
        assert!(expanded.ends_with("engram-287-missing-checkout"));
    }

    #[test]
    fn probe_worktree_handles_a_relative_git_directory() {
        let result = probe_worktree(Path::new("."), TEST_PROBE_TIMEOUT);
        assert!(result.error.is_none());
        assert!(result.fingerprint.contains("ref:"));
    }

    #[tokio::test]
    async fn a_huge_barrier_timeout_does_not_overflow_the_deadline() {
        let directory = unique_dir("large-barrier-timeout");
        let runtime = WorkspaceRuntime::new(
            "/tmp/ws-large-barrier",
            Arc::new(ScriptedProbe::new(vec![])),
            WorkspaceRuntimeConfig {
                barrier_dir: Some(directory),
                barrier_timeout_s: 1e19,
                ..Default::default()
            },
        );
        let mut admission = runtime.admit().await.unwrap();
        runtime
            .ensure_ready(&mut admission, async { Ok(()) })
            .await
            .unwrap();
        assert!(runtime.acquire_write_barrier(&mut admission).await.is_ok());
    }

    #[tokio::test]
    async fn post_call_reconciliation_applies_an_event_queued_during_the_call() {
        let directory = unique_dir("post-call-event");
        let runtime = WorkspaceRuntime::new(
            "/tmp/ws-post-call",
            Arc::new(ScriptedProbe::new(vec![])),
            WorkspaceRuntimeConfig {
                spool_dir: Some(directory.clone()),
                ..Default::default()
            },
        );
        let mut admission = runtime.admit().await.unwrap();
        runtime
            .ensure_ready(&mut admission, async { Ok(()) })
            .await
            .unwrap();
        fs::write(
            directory.join("begin.json"),
            json!({
                "workspace": "/tmp/ws-post-call",
                "mutation_id": "m1",
                "transaction_id": "t1",
                "phase": "begin"
            })
            .to_string(),
        )
        .unwrap();
        let error = runtime.finish(&admission, true).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::WorkspaceFlushing);
    }

    #[tokio::test]
    async fn the_settled_fingerprint_is_recorded_for_the_next_admission() {
        let runtime = runtime(
            Arc::new(ScriptedProbe::new(vec![
                probe("a", false),
                probe("b", false),
                probe("b", false),
                probe("b", false),
            ])),
            "/tmp/ws-settled-fingerprint",
        );
        let mut admission = runtime.admit().await.unwrap();
        runtime
            .ensure_ready(&mut admission, async { Ok(()) })
            .await
            .unwrap();
        let expected_epoch = admission.epoch;
        drop(admission);
        let next = runtime.admit().await.unwrap();
        assert!(!runtime.needs_refresh(&next));
        assert_eq!(next.epoch, expected_epoch);
    }

    #[tokio::test]
    async fn readiness_failure_reconfirmation_never_leaves_ready() {
        let runtime = Arc::new(runtime(
            Arc::new(ScriptedProbe::new(vec![])),
            "/tmp/ws-reconfirm",
        ));
        let mut admission = runtime.admit().await.unwrap();
        runtime
            .ensure_ready(&mut admission, async { Ok(()) })
            .await
            .unwrap();
        runtime.mark_flushing();
        let error = runtime.reconfirm(&admission).unwrap_err();
        assert_eq!(error.kind, ErrorKind::WorkspaceFlushing);
        assert_eq!(runtime.phase(), WorkspacePhase::Flushing);
    }

    #[test]
    fn dispatch_unknown_advances_the_epoch_and_flushes() {
        let runtime = runtime(Arc::new(ScriptedProbe::new(vec![])), "/tmp/ws-dispatch");
        runtime.dispatch_unknown();
        assert_eq!(runtime.epoch(), 1);
        assert_eq!(runtime.phase(), WorkspacePhase::Flushing);
    }

    #[test]
    fn unknown_phase_is_rejected_without_an_epoch_bump() {
        let runtime = runtime(Arc::new(ScriptedProbe::new(vec![])), "/tmp/ws-phase");
        let outcome = runtime
            .apply_event(&json!({"phase": "nonsense", "transaction_id": "t"}))
            .unwrap();
        assert!(!outcome.applied);
        assert_eq!(outcome.reason.as_deref(), Some("unknown_phase"));
        assert_eq!(runtime.epoch(), 0);
    }

    #[test]
    fn persisted_tombstones_and_active_transactions_survive_a_reload() {
        let directory = unique_dir("reload");
        let config = || WorkspaceRuntimeConfig {
            spool_dir: Some(directory.clone()),
            ..Default::default()
        };
        let first = WorkspaceRuntime::new(
            "/tmp/ws-reload",
            Arc::new(ScriptedProbe::new(vec![])),
            config(),
        );
        first
            .apply_event(&json!({
                "phase": "begin",
                "mutation_id": "m1",
                "transaction_id": "t1"
            }))
            .unwrap();
        first
            .apply_event(&json!({
                "phase": "ref_committed",
                "mutation_id": "m1",
                "transaction_id": "t1"
            }))
            .unwrap();
        drop(first);

        let second = WorkspaceRuntime::new(
            "/tmp/ws-reload",
            Arc::new(ScriptedProbe::new(vec![])),
            config(),
        );
        let replay = second
            .apply_event(&json!({
                "phase": "begin",
                "mutation_id": "m1",
                "transaction_id": "t1"
            }))
            .unwrap();
        assert!(!replay.applied);
        assert_eq!(replay.reason.as_deref(), Some("tombstoned"));
        assert!(second.active_transactions().is_empty());
        assert_eq!(second.workspace(), "/tmp/ws-reload");
    }

    #[test]
    fn spool_scan_fails_closed_when_the_directory_cannot_be_read() {
        let directory = unique_dir("spool-not-dir");
        let file = directory.join("not-a-directory");
        fs::write(&file, b"x").unwrap();
        let error = read_spool_events(&file, None).unwrap_err();
        assert!(error.contains("cannot scan invalidation spool"));
    }

    #[test]
    fn spool_scan_skips_other_workspaces_and_non_event_json() {
        let directory = unique_dir("scan");
        fs::write(
            directory.join("other.json"),
            json!({
                "workspace": "/tmp/other",
                "transaction_id": "t1",
                "phase": "begin"
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            directory.join("not-event.json"),
            json!({"workspace": "/tmp/ws-scan"}).to_string(),
        )
        .unwrap();
        let events = read_spool_events(&directory, Some("/tmp/ws-scan")).unwrap();
        assert!(events.is_empty());
        assert!(directory.join("other.json").exists());
        assert!(directory.join("not-event.json").exists());
        assert!(read_spool_events(Path::new("/nonexistent/spool"), None)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn scripted_probe_fallback_is_returned_after_the_script() {
        let probe = ScriptedProbe::new(vec![probe("a", false)]).with_fallback(probe("b", false));
        assert_eq!(
            probe.probe(Path::new("/tmp/ws"), TEST_PROBE_TIMEOUT).head,
            Some("a".into())
        );
        assert_eq!(
            probe.probe(Path::new("/tmp/ws"), TEST_PROBE_TIMEOUT).head,
            Some("b".into())
        );
        assert!(probe.called());
    }

    #[test]
    fn barrier_open_failure_is_reported() {
        let directory = unique_dir("barrier-open");
        let file = directory.join("not-a-dir");
        fs::File::create(&file).unwrap().write_all(b"").unwrap();
        let barrier = WorkspaceBarrier {
            path: file.join("barrier.lock"),
        };
        assert!(barrier.acquire_shared(Duration::from_millis(10)).is_err());
    }

    #[tokio::test]
    async fn active_transaction_blocks_a_ready_admission() {
        let runtime = runtime(Arc::new(ScriptedProbe::new(vec![])), "/tmp/ws-active");
        runtime
            .apply_event(&json!({
                "phase": "begin",
                "mutation_id": "m1",
                "transaction_id": "t1"
            }))
            .unwrap();
        let admission = runtime.admit().await.unwrap();
        let error = runtime.check_reconciled(&admission).unwrap_err();
        assert_eq!(error.kind, ErrorKind::WorkspaceFlushing);
        assert_eq!(runtime.phase(), WorkspacePhase::Flushing);
    }

    #[tokio::test]
    async fn ensure_ready_refuses_an_active_git_transaction() {
        let runtime = runtime(
            Arc::new(ScriptedProbe::new(vec![probe("a", false)])),
            "/tmp/ws-ensure-active",
        );
        runtime
            .apply_event(&json!({
                "phase": "begin",
                "mutation_id": "m1",
                "transaction_id": "t1"
            }))
            .unwrap();
        let mut admission = runtime.admit().await.unwrap();
        let error = runtime
            .ensure_ready(&mut admission, async { Ok(()) })
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::WorkspaceFlushing);
    }

    #[tokio::test]
    async fn ensure_ready_times_out_a_hung_activation() {
        let runtime = WorkspaceRuntime::new(
            "/tmp/ws-activation-timeout",
            Arc::new(ScriptedProbe::new(vec![])),
            WorkspaceRuntimeConfig {
                activation_deadline_s: 0.01,
                ..Default::default()
            },
        );
        let mut admission = runtime.admit().await.unwrap();
        let error = runtime
            .ensure_ready(&mut admission, async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                Ok(())
            })
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::WorkspaceFlushing);
    }

    #[tokio::test]
    async fn ensure_ready_rejects_an_epoch_change_during_prepare() {
        let runtime = Arc::new(runtime(
            Arc::new(ScriptedProbe::new(vec![])),
            "/tmp/ws-ensure-epoch",
        ));
        let mut admission = runtime.admit().await.unwrap();
        let error = {
            let handle = Arc::clone(&runtime);
            runtime
                .ensure_ready(&mut admission, async move {
                    handle.invalidate(Some("during-prepare"));
                    Ok(())
                })
                .await
                .unwrap_err()
        };
        assert_eq!(error.kind, ErrorKind::WorkspaceFlushing);
        assert_eq!(runtime.phase(), WorkspacePhase::Flushing);
    }

    #[tokio::test]
    async fn planned_recycle_generation_is_bound_to_the_replacement_process() {
        let runtime = Arc::new(runtime(
            Arc::new(ScriptedProbe::new(vec![])),
            "/tmp/ws-ensure-generation",
        ));
        let mut admission = runtime.admit().await.unwrap();
        {
            let handle = Arc::clone(&runtime);
            runtime
                .ensure_ready(&mut admission, async move {
                    handle.runtime_lost();
                    Ok(())
                })
                .await
                .unwrap();
        }
        // A planned supervisor recycle increments the generation while the old
        // process is torn down; the proof binds to the replacement.
        assert_eq!(admission.generation, runtime.runtime_generation());
        assert_eq!(runtime.phase(), WorkspacePhase::Ready);
    }

    #[tokio::test]
    async fn ensure_ready_rejects_a_locked_settle_probe() {
        let runtime = runtime(
            Arc::new(ScriptedProbe::new(vec![
                probe("a", false),
                probe("a", false),
                probe("a", true),
            ])),
            "/tmp/ws-settle-lock",
        );
        let mut admission = runtime.admit().await.unwrap();
        let error = runtime
            .ensure_ready(&mut admission, async { Ok(()) })
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::WorkspaceFlushing);
    }

    struct HookProbe {
        inner: ScriptedProbe,
        trigger: usize,
        calls: AtomicUsize,
        runtime: StdMutex<Option<Arc<WorkspaceRuntime>>>,
        action: fn(&WorkspaceRuntime),
    }

    impl HookProbe {
        fn new(trigger: usize, action: fn(&WorkspaceRuntime)) -> Arc<Self> {
            Arc::new(Self {
                inner: ScriptedProbe::new(Vec::new()),
                trigger,
                calls: AtomicUsize::new(0),
                runtime: StdMutex::new(None),
                action,
            })
        }
    }

    impl WorktreeProbe for HookProbe {
        fn probe(&self, workspace: &Path, timeout: Duration) -> ProbeResult {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call == self.trigger {
                if let Some(runtime) = self
                    .runtime
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .as_ref()
                {
                    (self.action)(runtime);
                }
            }
            self.inner.probe(workspace, timeout)
        }
    }

    #[tokio::test]
    async fn a_generation_lost_between_prepare_and_settle_aborts_the_cas() {
        let probe = HookProbe::new(3, WorkspaceRuntime::runtime_lost);
        let runtime = Arc::new(WorkspaceRuntime::new(
            "/tmp/ws-hook-generation",
            probe.clone(),
            WorkspaceRuntimeConfig::default(),
        ));
        *probe
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&runtime));
        let mut admission = runtime.admit().await.unwrap();
        let error = runtime
            .ensure_ready(&mut admission, async { Ok(()) })
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::WorkspaceFlushing);
        assert_eq!(
            runtime.phase(),
            WorkspacePhase::Flushing,
            "a lost generation must never be marked ready"
        );
    }

    #[tokio::test]
    async fn an_invalidation_during_the_barrier_probe_aborts_before_dispatch() {
        let probe = HookProbe::new(6, |runtime| {
            runtime.invalidate(Some("hook-during-barrier"));
        });
        let directory = unique_dir("hook-barrier");
        let runtime = Arc::new(WorkspaceRuntime::new(
            "/tmp/ws-hook-barrier",
            probe.clone(),
            WorkspaceRuntimeConfig {
                barrier_dir: Some(directory),
                ..Default::default()
            },
        ));
        *probe
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&runtime));
        let mut admission = runtime.admit().await.unwrap();
        runtime
            .ensure_ready(&mut admission, async { Ok(()) })
            .await
            .unwrap();
        runtime.finish(&admission, true).await.unwrap();
        drop(admission);

        let mut admission = runtime.admit().await.unwrap();
        let error = runtime
            .acquire_write_barrier(&mut admission)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::WorkspaceFlushing);
    }

    #[tokio::test]
    async fn write_barrier_is_optional_without_a_configured_directory() {
        let runtime = runtime(Arc::new(ScriptedProbe::new(vec![])), "/tmp/ws-no-barrier");
        let mut admission = runtime.admit().await.unwrap();
        runtime
            .ensure_ready(&mut admission, async { Ok(()) })
            .await
            .unwrap();
        assert!(runtime.acquire_write_barrier(&mut admission).await.is_ok());
    }

    #[tokio::test]
    async fn finish_probe_error_fences_a_read() {
        let runtime = runtime(
            Arc::new(ScriptedProbe::new(vec![
                probe("a", false),
                probe("a", false),
                probe("a", false),
                ProbeResult::failed("probe failed"),
            ])),
            "/tmp/ws-finish-error",
        );
        let mut admission = runtime.admit().await.unwrap();
        runtime
            .ensure_ready(&mut admission, async { Ok(()) })
            .await
            .unwrap();
        let error = runtime.finish(&admission, true).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::WorkspaceFlushing);
        assert!(runtime.epoch() > admission.epoch);
    }
}
