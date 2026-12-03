//! Rust owner for the Python flow's `git-sync` app (issue #259 / G3).
//!
//! `git pull --ff-only --quiet` keeps the configured checkouts fresh. The
//! runner is deliberately conservative:
//!
//! - only roots with a `.git` entry (file or directory) are attempted;
//! - one root failing never fails ingestion;
//! - every attempt has a hard timeout and is killed as a process group so
//!   credential helpers, hooks, and transport children cannot outlive it;
//! - stderr is bounded and credential-redacted before it reaches a log;
//! - a scan that overlaps a pull is deferred by the caller's generation guard.
//!
//! Hooks are intentionally preserved: deployments use `post-merge` and
//! `post-checkout` hooks for Serena invalidation, so the runner inherits the
//! service account's environment and does not disable hooks.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(unix)]
use std::os::unix::io::AsRawFd;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use chrono::Utc;
use regex::Regex;

use crate::worker::Shutdown;

/// Python's `git_sync_seconds` default (`src/engram/project_config.py`).
pub const DEFAULT_GIT_SYNC_SECONDS: u64 = 6 * 60 * 60;
/// Python's `subprocess.run(..., timeout=120)`.
pub const GIT_PULL_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_DETAIL_CHARS: usize = 300;
const MAX_STDERR_BYTES: u64 = 4096;
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// A dirty root retries quickly instead of waiting the full sync interval;
/// otherwise one timeout would stall ingestion for hours.
const DIRTY_RETRY_INTERVAL: Duration = Duration::from_secs(60);
/// Safety valve: after this window a partly rewritten checkout is re-scanned
/// from a fresh snapshot so a persistent timeout cannot stall ingestion
/// forever. The warning is visible in the structured log.
const DIRTY_DEFER_TTL: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSyncGroup {
    pub project: String,
    pub interval: Duration,
    pub roots: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSyncOutcome {
    pub project: String,
    pub root: PathBuf,
    pub error: Option<String>,
    pub skipped: bool,
    pub occurred_at: chrono::DateTime<Utc>,
    pub duration: Duration,
}

impl GitSyncOutcome {
    pub fn label(&self) -> String {
        if self.skipped {
            return format!("git sync {}: skipped (no .git entry)", self.root.display());
        }
        match &self.error {
            None => format!("git sync {}: pulled", self.root.display()),
            Some(error) => format!("git sync {}: failed: {error}", self.root.display()),
        }
    }

    /// Structured, secret-free line for the service log (AU-2/AU-12,
    /// ASVS 16.2.1/16.4.1).
    pub fn log_json(&self) -> String {
        serde_json::json!({
            "event_type": "git_sync",
            "project": self.project,
            "root": self.root.to_string_lossy(),
            "outcome": if self.skipped {
                "skipped"
            } else if self.error.is_none() {
                "success"
            } else {
                "failure"
            },
            "error": self.error,
            "occurred_at": self.occurred_at.to_rfc3339(),
            "duration_ms": self.duration.as_millis() as u64,
        })
        .to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitPullError {
    /// A completed git failure that is known not to have rewritten the
    /// worktree (for example a non-fast-forward refusal).
    Failed(String),
    /// A completed git failure whose checkout may be partially rewritten.
    FailedPartial(String),
    /// The process was killed after the 120 s bound; the checkout may be
    /// partially rewritten.
    TimedOut(String),
    /// Shutdown killed the process; the checkout may be partially rewritten.
    Cancelled,
}

impl std::fmt::Display for GitPullError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(message) | Self::FailedPartial(message) | Self::TimedOut(message) => {
                formatter.write_str(message)
            }
            Self::Cancelled => formatter.write_str("git pull cancelled"),
        }
    }
}

impl GitPullError {
    fn may_be_partial(&self) -> bool {
        matches!(
            self,
            Self::FailedPartial(_) | Self::TimedOut(_) | Self::Cancelled
        )
    }
}

/// Snapshot used by a worktree scan. It covers every configured git root that
/// is equal to or an ancestor of the scanned source root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitScanState {
    generations: Vec<(PathBuf, u64)>,
    pulling: bool,
    dirty: bool,
    /// Dirty longer than the deferral TTL: scan may run, but deletions must be
    /// suppressed until a successful pull proves the worktree is complete.
    stale_dirty: bool,
}

impl GitScanState {
    pub fn overlaps(&self, after: &Self) -> bool {
        self.pulling
            || after.pulling
            || self.dirty
            || after.dirty
            || self.generations != after.generations
    }

    pub fn stale_dirty(&self) -> bool {
        self.stale_dirty
    }
}

/// Injectable boundary so timeout/error isolation is unit-testable without a
/// real remote.
pub trait GitRunner: Send + Sync {
    fn pull(
        &self,
        root: &Path,
        timeout: Duration,
        shutdown: Option<&Shutdown>,
    ) -> Result<(), GitPullError>;
}

pub struct ProcessGitRunner {
    program: OsString,
    env: Vec<(OsString, OsString)>,
}

impl Default for ProcessGitRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessGitRunner {
    pub fn new() -> Self {
        Self {
            program: OsString::from("git"),
            env: Vec::new(),
        }
    }

    /// Test hook: run a stand-in script instead of the real `git` binary.
    pub fn with_program(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            env: Vec::new(),
        }
    }

    /// Test/deployment override for inherited environment keys.
    pub fn with_env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }
}

impl GitRunner for ProcessGitRunner {
    fn pull(
        &self,
        root: &Path,
        timeout: Duration,
        shutdown: Option<&Shutdown>,
    ) -> Result<(), GitPullError> {
        let mut command = Command::new(&self.program);
        command
            .arg("pull")
            .arg("--ff-only")
            .arg("--quiet")
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "/bin/false")
            .env("GIT_EDITOR", "true");
        // A service must never inherit a caller's alternate repository or
        // command-scope config. The checkout under `root` is the only intended
        // target; explicit test/deployment overrides are applied afterwards.
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_CONFIG_") {
                command.env_remove(key);
            }
        }
        for key in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_COMMON_DIR",
        ] {
            command.env_remove(key);
        }
        for (key, value) in &self.env {
            command.env(key, value);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                return Err(GitPullError::Failed(format!("cannot run git: {error}")));
            }
        };
        let mut stderr = child
            .stderr
            .take()
            .expect("stderr is piped for the drain loop");
        set_nonblocking(&stderr).map_err(|error| {
            GitPullError::Failed(format!("cannot set git stderr nonblocking: {error}"))
        })?;
        let mut captured = Vec::new();
        let mut partial_hint = false;
        let deadline = Instant::now() + timeout;
        loop {
            drain_stderr(&mut stderr, &mut captured, &mut partial_hint);
            match child.try_wait() {
                Ok(Some(status)) => {
                    // The child exited; drain whatever is still buffered before
                    // classifying. A descendant may still hold the write end,
                    // but the pipe is nonblocking so this cannot hang.
                    drain_stderr(&mut stderr, &mut captured, &mut partial_hint);
                    let detail = finish_stderr(&captured);
                    return if status.success() {
                        Ok(())
                    } else {
                        Err(classify_failure(
                            format!("git pull exited {status}: {detail}"),
                            partial_hint,
                        ))
                    };
                }
                Ok(None) => {}
                Err(error) => {
                    kill_child(&mut child);
                    let _ = child.wait();
                    return Err(GitPullError::FailedPartial(format!(
                        "cannot wait for git: {error}"
                    )));
                }
            }
            if shutdown.is_some_and(Shutdown::is_cancelled) {
                kill_child(&mut child);
                let _ = child.wait();
                return Err(GitPullError::Cancelled);
            }
            if Instant::now() >= deadline {
                kill_child(&mut child);
                let _ = child.wait();
                return Err(GitPullError::TimedOut(format!(
                    "git pull timed out after {}s",
                    timeout.as_secs()
                )));
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }
}

fn classify_failure(detail: String, partial_hint: bool) -> GitPullError {
    let lower = detail.to_ascii_lowercase();
    // Only failures that can happen while git is rewriting the checkout are
    // treated as partial. Everything else (auth, DNS, non-fast-forward,
    // missing remote) is a completed refusal and leaves the worktree usable.
    // `partial_hint` is computed from the full drained stream, not the bounded
    // display detail, so a write failure after the retained prefix still marks
    // the root dirty.
    let partial = partial_hint
        || lower.contains("unable to write")
        || lower.contains("could not write")
        || lower.contains("unable to create file")
        || lower.contains("unable to unlink")
        || lower.contains("index file")
        || lower.contains("checkout");
    if partial {
        GitPullError::FailedPartial(detail)
    } else {
        GitPullError::Failed(detail)
    }
}

fn contains_partial_hint(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("unable to write")
        || lower.contains("could not write")
        || lower.contains("unable to create file")
        || lower.contains("unable to unlink")
        || lower.contains("index file")
}

fn drain_stderr(pipe: &mut ChildStderr, captured: &mut Vec<u8>, partial_hint: &mut bool) {
    let mut buffer = [0u8; 4096];
    loop {
        match pipe.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                let chunk = &buffer[..read];
                if !*partial_hint {
                    *partial_hint = contains_partial_hint(&String::from_utf8_lossy(chunk));
                }
                if captured.len() < MAX_STDERR_BYTES as usize {
                    let remaining = MAX_STDERR_BYTES as usize - captured.len();
                    captured.extend_from_slice(&chunk[..read.min(remaining)]);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(_) => break,
        }
    }
}

fn finish_stderr(captured: &[u8]) -> String {
    truncate_detail(redact(String::from_utf8_lossy(captured).trim()))
}

#[cfg(unix)]
fn set_nonblocking(pipe: &ChildStderr) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_nonblocking(_pipe: &ChildStderr) -> std::io::Result<()> {
    Ok(())
}

fn kill_child(child: &mut Child) {
    #[cfg(unix)]
    {
        // The child is its own process group (`process_group(0)`), so this
        // reaps hooks, credential helpers, and transport children with it.
        unsafe {
            libc::killpg(child.id() as i32, libc::SIGKILL);
        }
    }
    let _ = child.kill();
}

fn truncate_detail(mut detail: String) -> String {
    if detail.chars().count() > MAX_DETAIL_CHARS {
        detail = detail.chars().take(MAX_DETAIL_CHARS).collect::<String>();
        detail.push('…');
    }
    detail
}

fn redact(text: &str) -> String {
    static PATTERNS: OnceLock<(Regex, Regex, Regex, Regex)> = OnceLock::new();
    let (url_userinfo, bearer, basic, secret) = PATTERNS.get_or_init(|| {
        (
            Regex::new(r"(?i)([a-z][a-z0-9+.-]*://)[^/\s@]+@").expect("url userinfo regex"),
            Regex::new(r"(?i)(bearer\s+)[A-Za-z0-9._~+/\-]+=*").expect("bearer regex"),
            Regex::new(r"(?i)(basic\s+)[A-Za-z0-9+/=]+").expect("basic regex"),
            Regex::new(
                r"(?i)(^|[^A-Za-z0-9])(token|password|passwd|secret|authorization)(\s*[:=]\s*)(\S+)",
            )
            .expect("secret regex"),
        )
    });
    let text = url_userinfo.replace_all(text, "$1***@");
    // Scheme-specific rules must run before the generic secret rule; otherwise
    // it consumes the scheme word and leaves the credential visible.
    let text = bearer.replace_all(&text, "$1***");
    let text = basic.replace_all(&text, "$1***");
    secret.replace_all(&text, "$1$2$3***").into_owned()
}

/// Roots that may be pulled: deduplicated in input order, and only those with
/// a `.git` entry. A linked worktree/submodule has a `.git` file, so `exists`
/// (not `is_dir`) is required.
/// A pull can rewrite files under a scanned root and a nested pull can
/// rewrite files an ancestor scan sees, so both directions matter.
fn paths_overlap(a: &Path, b: &Path) -> bool {
    let a = std::fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let b = std::fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    a.starts_with(&b) || b.starts_with(&a)
}

pub fn pullable_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    roots
        .iter()
        .filter(|root| root.join(".git").exists())
        .filter(|root| seen.insert((*root).clone()))
        .cloned()
        .collect()
}

#[derive(Debug, Default)]
struct ProjectMetrics {
    success: u64,
    failure: u64,
    skipped: u64,
    last_success: Option<i64>,
}

#[derive(Debug, Default)]
struct GitSyncMetrics {
    projects: Mutex<BTreeMap<String, ProjectMetrics>>,
}

impl GitSyncMetrics {
    fn record(&self, project: &str, success: bool) {
        let mut projects = self
            .projects
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let metrics = projects.entry(project.to_string()).or_default();
        if success {
            metrics.success = metrics.success.saturating_add(1);
        } else {
            metrics.failure = metrics.failure.saturating_add(1);
        }
    }

    fn record_skipped(&self, project: &str) {
        let mut projects = self
            .projects
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let metrics = projects.entry(project.to_string()).or_default();
        metrics.skipped = metrics.skipped.saturating_add(1);
    }

    /// The age gauge is only meaningful when every root in the project
    /// succeeded; otherwise a healthy root would mask a persistently failing
    /// one.
    fn record_pass_success(&self, project: &str, now: i64) {
        let mut projects = self
            .projects
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        projects
            .entry(project.to_string())
            .or_default()
            .last_success = Some(now);
    }

    fn prometheus(&self) -> String {
        let projects = self
            .projects
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut output = String::new();
        if projects.is_empty() {
            return output;
        }
        output.push_str(
            "# TYPE engram_ingest_git_sync_total counter\n\
             # TYPE engram_ingest_git_sync_last_success_timestamp_seconds gauge\n",
        );
        for (project, metrics) in projects.iter() {
            let label = escape_label(project);
            output.push_str(&format!(
                "engram_ingest_git_sync_total{{project=\"{label}\",outcome=\"success\"}} {}\n",
                metrics.success
            ));
            output.push_str(&format!(
                "engram_ingest_git_sync_total{{project=\"{label}\",outcome=\"failure\"}} {}\n",
                metrics.failure
            ));
            output.push_str(&format!(
                "engram_ingest_git_sync_total{{project=\"{label}\",outcome=\"skipped\"}} {}\n",
                metrics.skipped
            ));
            if let Some(last_success) = metrics.last_success {
                output.push_str(&format!(
                    "engram_ingest_git_sync_last_success_timestamp_seconds{{project=\"{label}\"}} {last_success}\n"
                ));
            }
        }
        output
    }
}

fn escape_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// Shared git-sync state. Groups are immutable; the generation counters let a
/// concurrent scan detect that a pull overlapped its worktree walk and defer
/// the affected project instead of deleting documents for a transiently
/// missing file.
pub struct GitSync {
    groups: Vec<GitSyncGroup>,
    runner: Arc<dyn GitRunner>,
    /// Per-root generation: a pull on root B must not defer a scan of A.
    generations: Mutex<HashMap<PathBuf, Arc<AtomicU64>>>,
    /// One in-process writer per root even when two projects list the same
    /// checkout. Cross-process safety remains a single-writer deployment rule.
    root_locks: Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
    /// A timeout or shutdown kill can leave a partially rewritten checkout.
    /// Keep scans deferred for that root until a later pull completes or the
    /// bounded deferral window expires.
    dirty: Mutex<HashMap<PathBuf, Instant>>,
    metrics: GitSyncMetrics,
}

impl GitSync {
    pub fn new(groups: Vec<GitSyncGroup>) -> Self {
        Self::with_runner(groups, Arc::new(ProcessGitRunner::new()))
    }

    pub fn with_runner(groups: Vec<GitSyncGroup>, runner: Arc<dyn GitRunner>) -> Self {
        let mut generations = HashMap::new();
        let mut root_locks = HashMap::new();
        for group in &groups {
            for root in &group.roots {
                generations
                    .entry(root.clone())
                    .or_insert_with(|| Arc::new(AtomicU64::new(0)));
                root_locks
                    .entry(root.clone())
                    .or_insert_with(|| Arc::new(Mutex::new(())));
            }
        }
        Self {
            groups,
            runner,
            generations: Mutex::new(generations),
            root_locks: Mutex::new(root_locks),
            dirty: Mutex::new(HashMap::new()),
            metrics: GitSyncMetrics::default(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    pub fn generation(&self, root: &Path) -> u64 {
        self.root_generation(root)
            .map(|generation| generation.load(Ordering::SeqCst))
            .unwrap_or(0)
    }

    /// An odd generation means a pull is in flight. A scan defers when either
    /// sample is odd, or when the generation changed between samples.
    pub fn is_pulling(&self, root: &Path) -> bool {
        self.generation(root) % 2 == 1
    }

    fn root_generation(&self, root: &Path) -> Option<Arc<AtomicU64>> {
        self.generations
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(root)
            .cloned()
    }

    fn overlapping_locks(&self, root: &Path) -> Vec<Arc<Mutex<()>>> {
        let mut locks: Vec<(PathBuf, Arc<Mutex<()>>)> = self
            .root_locks
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .filter(|(candidate, _)| paths_overlap(root, candidate))
            .map(|(path, lock)| (path.clone(), Arc::clone(lock)))
            .collect();
        locks.sort_by(|left, right| left.0.cmp(&right.0));
        locks.into_iter().map(|(_, lock)| lock).collect()
    }

    fn root_dirty(&self, root: &Path) -> bool {
        self.dirty
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains_key(root)
    }

    /// Snapshot all git roots that can affect a scan of `scan_root`. A parent
    /// checkout pull can remove files under a nested docs root, so exact-path
    /// comparison is not enough.
    pub fn scan_state(&self, scan_root: &Path) -> GitScanState {
        let mut generations = Vec::new();
        let mut pulling = false;
        let mut dirty = false;
        {
            let guards = self
                .generations
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            for (root, generation) in guards.iter() {
                if paths_overlap(scan_root, root) {
                    let value = generation.load(Ordering::SeqCst);
                    pulling |= value % 2 == 1;
                    generations.push((root.clone(), value));
                }
            }
        }
        let mut stale_dirty = false;
        {
            let guards = self.dirty.lock().unwrap_or_else(|error| error.into_inner());
            for (root, since) in guards.iter() {
                if paths_overlap(scan_root, root) {
                    if since.elapsed() < DIRTY_DEFER_TTL {
                        dirty = true;
                    } else {
                        stale_dirty = true;
                    }
                }
            }
        }
        generations.sort();
        GitScanState {
            generations,
            pulling,
            dirty,
            stale_dirty,
        }
    }

    pub fn interval(&self, index: usize) -> Duration {
        self.groups[index].interval
    }

    /// True when any root in the group was left by a timeout/shutdown kill and
    /// has not yet completed a successful pull.
    pub fn group_dirty(&self, index: usize) -> bool {
        self.groups[index]
            .roots
            .iter()
            .any(|root| self.root_dirty(root))
    }

    pub fn group_count(&self) -> usize {
        self.groups.len()
    }

    pub fn sync_all(&self, shutdown: Option<&Shutdown>) -> Vec<GitSyncOutcome> {
        if self.groups.is_empty() {
            return Vec::new();
        }
        if self.groups.len() == 1 {
            return self.sync_group(0, shutdown);
        }
        // Python runs one git-sync thread per project. Run projects
        // concurrently so an unreachable remote cannot serialize startup for
        // every other project.
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..self.groups.len())
                .map(|index| scope.spawn(move || self.sync_group(index, shutdown)))
                .collect();
            handles
                .into_iter()
                .flat_map(|handle| handle.join().unwrap_or_default())
                .collect()
        })
    }

    pub fn sync_group(&self, index: usize, shutdown: Option<&Shutdown>) -> Vec<GitSyncOutcome> {
        let group = &self.groups[index];
        let mut outcomes = Vec::with_capacity(group.roots.len());
        let mut all_success = true;
        let mut attempted = 0usize;
        let mut cancelled_pass = false;
        let mut seen = HashSet::new();
        for root in &group.roots {
            if !seen.insert(root.clone()) {
                continue;
            }
            if shutdown.is_some_and(Shutdown::is_cancelled) {
                cancelled_pass = true;
                break;
            }
            if !root.join(".git").exists() {
                self.dirty
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .remove(root);
                self.metrics.record_skipped(&group.project);
                outcomes.push(GitSyncOutcome {
                    project: group.project.clone(),
                    root: root.clone(),
                    error: None,
                    skipped: true,
                    occurred_at: Utc::now(),
                    duration: Duration::ZERO,
                });
                continue;
            }
            let locks = self.overlapping_locks(root);
            if locks.is_empty() {
                continue;
            }
            let _guards: Vec<_> = locks
                .iter()
                .map(|lock| lock.lock().unwrap_or_else(|error| error.into_inner()))
                .collect();
            if shutdown.is_some_and(Shutdown::is_cancelled) {
                cancelled_pass = true;
                break;
            }
            let generation = self
                .root_generation(root)
                .unwrap_or_else(|| Arc::new(AtomicU64::new(0)));
            generation.fetch_add(1, Ordering::SeqCst);
            attempted += 1;
            let started = Instant::now();
            let result = self.runner.pull(root, GIT_PULL_TIMEOUT, shutdown);
            let occurred_at = Utc::now();
            let cancelled = matches!(result, Err(GitPullError::Cancelled));
            let error = match &result {
                Ok(()) => {
                    self.dirty
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .remove(root);
                    None
                }
                Err(error) => {
                    if error.may_be_partial() {
                        self.dirty
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .entry(root.clone())
                            .or_insert_with(Instant::now);
                    }
                    Some(error.to_string())
                }
            };
            if !cancelled {
                self.metrics.record(&group.project, error.is_none());
            }
            if error.is_some() {
                all_success = false;
            }
            generation.fetch_add(1, Ordering::SeqCst);
            outcomes.push(GitSyncOutcome {
                project: group.project.clone(),
                root: root.clone(),
                error,
                skipped: false,
                occurred_at,
                duration: started.elapsed(),
            });
        }
        if all_success && !cancelled_pass && attempted > 0 {
            self.metrics
                .record_pass_success(&group.project, Utc::now().timestamp());
        }
        outcomes
    }

    pub fn metrics(&self) -> String {
        self.metrics.prometheus()
    }
}

/// Resident scheduler: one thread per project so a slow pull cannot delay
/// another project's cadence. The initial pull is performed by the runtime
/// before this handle starts; each thread then sleeps the configured interval
/// after its previous pass, matching Python's thread loop.
pub struct GitSyncHandle {
    shutdown: Shutdown,
    joins: Vec<JoinHandle<()>>,
}

impl GitSyncHandle {
    pub fn spawn(sync: Arc<GitSync>, shutdown: Shutdown) -> Self {
        let mut joins = Vec::with_capacity(sync.group_count());
        for index in 0..sync.group_count() {
            let sync = Arc::clone(&sync);
            let shutdown = shutdown.clone();
            joins.push(std::thread::spawn(move || loop {
                let interval = if sync.group_dirty(index) {
                    sync.interval(index).min(DIRTY_RETRY_INTERVAL)
                } else {
                    sync.interval(index)
                };
                if !shutdown.sleep(interval) {
                    break;
                }
                for outcome in sync.sync_group(index, Some(&shutdown)) {
                    eprintln!("{}", outcome.log_json());
                }
            }));
        }
        Self { shutdown, joins }
    }

    pub fn stop(self) {
        self.shutdown.cancel();
        let deadline = Instant::now() + Duration::from_secs(10);
        for join in self.joins {
            while !join.is_finished() {
                if Instant::now() >= deadline {
                    eprintln!("engram-ingest: git sync thread did not stop in 10s; detaching");
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = join.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "engram-git-sync-{name}-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("temp dir");
        path
    }

    #[cfg(unix)]
    fn script(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("git");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("script");
        let mut permissions = std::fs::metadata(&path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).expect("chmod");
        path
    }

    /// Wait until the helper script has recorded its pid. Reading immediately
    /// after the pull races a loaded machine: the kill can land before the
    /// shell reached the `echo`.
    #[cfg(unix)]
    fn wait_for_pid_file(path: &Path) -> i32 {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(text) = std::fs::read_to_string(path) {
                if let Ok(pid) = text.trim().parse() {
                    return pid;
                }
            }
            assert!(
                Instant::now() < deadline,
                "pid file was never written: {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Poll for the group kill instead of assuming it has completed after a
    /// fixed sleep.
    #[cfg(unix)]
    fn wait_until_dead(pid: i32) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if unsafe { libc::kill(pid, 0) } != 0 {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "pid {pid} survived the process-group kill"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    struct FakeRunner {
        calls: Mutex<Vec<PathBuf>>,
        fail: Option<PathBuf>,
    }

    impl GitRunner for FakeRunner {
        fn pull(
            &self,
            root: &Path,
            _timeout: Duration,
            _shutdown: Option<&Shutdown>,
        ) -> Result<(), GitPullError> {
            self.calls.lock().unwrap().push(root.to_path_buf());
            if self.fail.as_deref() == Some(root) {
                Err(GitPullError::Failed("simulated failure".to_string()))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn pullable_roots_dedupes_and_accepts_git_files() {
        let base = temp_dir("roots");
        let plain = base.join("plain");
        let worktree = base.join("worktree");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(plain.join(".git")).unwrap();
        std::fs::write(worktree.join(".git"), "gitdir: elsewhere\n").unwrap();
        let missing = base.join("missing");
        let roots = vec![plain.clone(), worktree.clone(), plain.clone(), missing];
        assert_eq!(pullable_roots(&roots), vec![plain, worktree]);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn sync_all_dedupes_roots_and_isolates_failures() {
        let base = temp_dir("sync");
        let one = base.join("one");
        let two = base.join("two");
        for root in [&one, &two] {
            std::fs::create_dir_all(root.join(".git")).unwrap();
        }
        let runner = Arc::new(FakeRunner {
            calls: Mutex::new(Vec::new()),
            fail: Some(two.clone()),
        });
        let sync = GitSync::with_runner(
            vec![GitSyncGroup {
                project: "demo".to_string(),
                interval: Duration::from_secs(60),
                roots: vec![one.clone(), two.clone(), one.clone()],
            }],
            runner.clone(),
        );
        let outcomes = sync.sync_all(None);
        assert_eq!(outcomes.len(), 2);
        assert!(outcomes[0].error.is_none());
        assert!(outcomes[1].error.as_deref().unwrap().contains("simulated"));
        assert_eq!(
            *runner.calls.lock().unwrap(),
            vec![one.clone(), two.clone()]
        );
        assert!(sync.generation(&one) >= 2);
        assert!(sync.generation(&two) >= 2);
        assert!(sync.metrics().contains("outcome=\"failure\""));
        assert!(
            !sync
                .metrics()
                .lines()
                .any(|line| line
                    .starts_with("engram_ingest_git_sync_last_success_timestamp_seconds{")),
            "a partially failing project must not advance the freshness gauge"
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn generation_changes_when_a_pull_runs() {
        let base = temp_dir("generation");
        let root = base.join("repo");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let runner = Arc::new(FakeRunner {
            calls: Mutex::new(Vec::new()),
            fail: None,
        });
        let sync = GitSync::with_runner(
            vec![GitSyncGroup {
                project: "demo".to_string(),
                interval: Duration::from_secs(60),
                roots: vec![root.clone()],
            }],
            runner,
        );
        assert_eq!(sync.generation(&root), 0);
        let _ = sync.sync_all(None);
        assert!(sync.generation(&root) >= 2);
        assert_eq!(sync.generation(Path::new("/other")), 0);
        assert!(sync.metrics().lines().any(|line| {
            line.starts_with("engram_ingest_git_sync_last_success_timestamp_seconds{")
        }));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn redacts_credentials_and_bounds_detail() {
        let text = "fatal: https://user:token@example.com/repo denied token=abc Bearer xyz";
        let redacted = redact(text);
        assert!(!redacted.contains("user:token"));
        assert!(!redacted.contains("abc"));
        assert!(!redacted.contains("xyz"));
        let header = redact("Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.signature"); // # notsecret
        assert!(!header.contains("eyJhbGci"), "{header}");
        assert!(header.contains("Authorization: ***"), "{header}");
        let query = redact("https://host/repo?private_token=glpat-secret&x=1");
        assert!(!query.contains("glpat-secret"), "{query}");
        let basic = redact("Authorization: Basic dXNlcjpwYXNz");
        assert!(!basic.contains("dXNlcjpwYXNz"), "{basic}");
        let ssh = redact("ssh://user:secret@example.com/repo");
        assert!(!ssh.contains("secret"), "{ssh}");
        let long = "x".repeat(MAX_DETAIL_CHARS + 20);
        let bounded = truncate_detail(long);
        assert_eq!(bounded.chars().count(), MAX_DETAIL_CHARS + 1);
        assert!(bounded.ends_with('…'));
    }

    #[test]
    fn outcome_labels_and_empty_sync_are_stable() {
        let success = GitSyncOutcome {
            project: "demo".to_string(),
            root: PathBuf::from("/repo"),
            error: None,
            skipped: false,
            occurred_at: Utc::now(),
            duration: Duration::from_millis(5),
        };
        assert!(success.label().contains("pulled"));
        let logged = success.log_json();
        assert!(logged.contains("\"outcome\":\"success\""));
        assert!(logged.contains("\"occurred_at\""));
        assert!(logged.contains("\"duration_ms\":5"));
        let failure = GitSyncOutcome {
            error: Some("boom".to_string()),
            ..success
        };
        assert!(failure.label().contains("failed: boom"));

        let runner = Arc::new(FakeRunner {
            calls: Mutex::new(Vec::new()),
            fail: None,
        });
        let sync = GitSync::with_runner(Vec::new(), runner.clone());
        assert!(sync.is_empty());
        assert_eq!(sync.group_count(), 0);
        assert!(sync.sync_all(None).is_empty());
        assert!(sync.metrics().is_empty());
    }

    #[test]
    fn a_group_without_git_entries_reports_a_skipped_root() {
        let base = temp_dir("no-git");
        let runner = Arc::new(FakeRunner {
            calls: Mutex::new(Vec::new()),
            fail: None,
        });
        let sync = GitSync::with_runner(
            vec![GitSyncGroup {
                project: "demo".to_string(),
                interval: Duration::from_secs(60),
                roots: vec![base.clone()],
            }],
            runner.clone(),
        );
        let outcomes = sync.sync_all(None);
        assert_eq!(outcomes.len(), 1);
        assert!(outcomes[0].skipped);
        assert!(outcomes[0].label().contains("skipped"));
        assert!(runner.calls.lock().unwrap().is_empty());
        assert!(sync.metrics().contains("outcome=\"skipped\"} 1"));
        assert!(sync.metrics().contains("outcome=\"failure\"} 0"));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn generation_parity_marks_an_in_flight_pull() {
        let base = temp_dir("in-flight");
        let root = base.join("repo");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let runner = Arc::new(FakeRunner {
            calls: Mutex::new(Vec::new()),
            fail: None,
        });
        let sync = GitSync::with_runner(
            vec![GitSyncGroup {
                project: "demo".to_string(),
                interval: Duration::from_secs(60),
                roots: vec![root.clone()],
            }],
            runner,
        );
        assert!(!sync.is_pulling(&root));
        let generation = sync.root_generation(&root).expect("generation");
        generation.fetch_add(1, Ordering::SeqCst);
        assert!(sync.is_pulling(&root));
        generation.fetch_add(1, Ordering::SeqCst);
        assert!(!sync.is_pulling(&root));
        let _ = std::fs::remove_dir_all(base);
    }

    struct ConcurrencyRunner {
        current: AtomicU64,
        maximum: AtomicU64,
        calls: AtomicU64,
    }

    impl GitRunner for ConcurrencyRunner {
        fn pull(
            &self,
            _root: &Path,
            _timeout: Duration,
            _shutdown: Option<&Shutdown>,
        ) -> Result<(), GitPullError> {
            let current = self.current.fetch_add(1, Ordering::SeqCst) + 1;
            self.maximum.fetch_max(current, Ordering::SeqCst);
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(20));
            self.current.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn two_projects_sharing_a_root_do_not_pull_concurrently() {
        let base = temp_dir("shared-root");
        let root = base.join("repo");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let runner = Arc::new(ConcurrencyRunner {
            current: AtomicU64::new(0),
            maximum: AtomicU64::new(0),
            calls: AtomicU64::new(0),
        });
        let sync = GitSync::with_runner(
            vec![
                GitSyncGroup {
                    project: "one".to_string(),
                    interval: Duration::from_secs(60),
                    roots: vec![root.clone()],
                },
                GitSyncGroup {
                    project: "two".to_string(),
                    interval: Duration::from_secs(60),
                    roots: vec![root],
                },
            ],
            runner.clone(),
        );
        let outcomes = sync.sync_all(None);
        assert_eq!(outcomes.len(), 2);
        assert_eq!(runner.calls.load(Ordering::SeqCst), 2);
        assert_eq!(runner.maximum.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(base);
    }

    struct PartialRunner;

    impl GitRunner for PartialRunner {
        fn pull(
            &self,
            _root: &Path,
            _timeout: Duration,
            _shutdown: Option<&Shutdown>,
        ) -> Result<(), GitPullError> {
            Err(GitPullError::TimedOut("timed out".to_string()))
        }
    }

    #[test]
    fn scan_state_covers_nested_roots_and_stays_dirty_after_a_partial_pull() {
        let base = temp_dir("nested");
        let parent = base.join("repo");
        let child = parent.join("docs");
        std::fs::create_dir_all(parent.join(".git")).unwrap();
        std::fs::create_dir_all(&child).unwrap();
        let before = GitSync::with_runner(
            vec![GitSyncGroup {
                project: "demo".to_string(),
                interval: Duration::from_secs(60),
                roots: vec![parent.clone()],
            }],
            Arc::new(PartialRunner),
        );
        let before_state = before.scan_state(&child);
        let _ = before.sync_all(None);
        let after_state = before.scan_state(&child);
        assert!(after_state.dirty);
        assert!(before.group_dirty(0));
        assert!(before_state.overlaps(&after_state));
        let first_dirty = *before.dirty.lock().unwrap().get(&parent).expect("dirty");
        let _ = before.sync_all(None);
        let second_dirty = *before.dirty.lock().unwrap().get(&parent).expect("dirty");
        assert_eq!(
            first_dirty, second_dirty,
            "repeated partial failures must not reset the deferral TTL"
        );
        assert!(!before.scan_state(&base.join("other")).dirty);
        assert!(!before.metrics().lines().any(|line| {
            line.starts_with("engram_ingest_git_sync_last_success_timestamp_seconds{")
        }));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn completed_failure_is_partial_only_when_git_did_not_refuse_up_front() {
        assert!(matches!(
            classify_failure(
                "fatal: Not possible to fast-forward, aborting.".to_string(),
                false
            ),
            GitPullError::Failed(_)
        ));
        assert!(matches!(
            classify_failure(
                "error: Your local changes would be overwritten".to_string(),
                false
            ),
            GitPullError::Failed(_)
        ));
        assert!(matches!(
            classify_failure(
                "fatal: not a git repository (or any parent)".to_string(),
                false
            ),
            GitPullError::Failed(_)
        ));
        assert!(matches!(
            classify_failure("Permission denied (publickey).".to_string(), false),
            GitPullError::Failed(_)
        ));
        assert!(matches!(
            classify_failure("fatal: unable to write new index file".to_string(), false),
            GitPullError::FailedPartial(_)
        ));
        assert!(matches!(
            classify_failure("truncated".to_string(), true),
            GitPullError::FailedPartial(_)
        ));
    }

    #[test]
    fn scan_state_includes_a_nested_git_root_under_the_scan_root() {
        let base = temp_dir("descendant");
        let parent = base.join("repo");
        let child = parent.join("services");
        std::fs::create_dir_all(child.join(".git")).unwrap();
        let sync = GitSync::with_runner(
            vec![GitSyncGroup {
                project: "demo".to_string(),
                interval: Duration::from_secs(60),
                roots: vec![child.clone()],
            }],
            Arc::new(PartialRunner),
        );
        let _ = sync.sync_all(None);
        assert!(sync.scan_state(&parent).dirty);
        assert!(sync.scan_state(&child).dirty);
        let _ = std::fs::remove_dir_all(base);
    }

    #[cfg(unix)]
    #[test]
    fn scan_state_resolves_symlink_aliases() {
        use std::os::unix::fs::symlink;
        let base = temp_dir("symlink");
        let real = base.join("real");
        let alias = base.join("alias");
        std::fs::create_dir_all(real.join(".git")).unwrap();
        symlink(&real, &alias).unwrap();
        let sync = GitSync::with_runner(
            vec![GitSyncGroup {
                project: "demo".to_string(),
                interval: Duration::from_secs(60),
                roots: vec![real],
            }],
            Arc::new(PartialRunner),
        );
        let _ = sync.sync_all(None);
        assert!(sync.scan_state(&alias).dirty);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn resident_handle_runs_due_groups_and_stops() {
        let base = temp_dir("handle");
        let root = base.join("repo");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let runner = Arc::new(FakeRunner {
            calls: Mutex::new(Vec::new()),
            fail: None,
        });
        let sync = Arc::new(GitSync::with_runner(
            vec![GitSyncGroup {
                project: "demo".to_string(),
                interval: Duration::from_millis(10),
                roots: vec![root],
            }],
            runner.clone(),
        ));
        let shutdown = Shutdown::default();
        let handle = GitSyncHandle::spawn(sync, shutdown);
        for _ in 0..100 {
            if !runner.calls.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        handle.stop();
        assert!(!runner.calls.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(base);
    }

    #[cfg(unix)]
    #[test]
    fn process_runner_reports_a_missing_program() {
        let base = temp_dir("missing");
        let runner = ProcessGitRunner::with_program(base.join("does-not-exist"));
        let error = runner
            .pull(&base, Duration::from_secs(1), None)
            .expect_err("spawn")
            .to_string();
        assert!(error.contains("cannot run git"), "{error}");
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn prometheus_labels_escape_quotes_and_backslashes() {
        assert_eq!(escape_label("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
    }

    #[cfg(unix)]
    #[test]
    fn process_runner_times_out_and_kills_the_group() {
        let base = temp_dir("timeout");
        let pid_path = base.join("pid");
        let program = script(&base, &format!("echo $$ > {}; sleep 5", pid_path.display()));
        let runner = ProcessGitRunner::with_program(program);
        let started = Instant::now();
        // Generous enough that the child writes its pid before the timeout
        // fires even when the full suite is running in parallel.
        let error = runner
            .pull(&base, Duration::from_millis(2_000), None)
            .expect_err("timeout")
            .to_string();
        assert!(error.contains("timed out"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(10));
        let pid = wait_for_pid_file(&pid_path);
        wait_until_dead(pid);
        let _ = std::fs::remove_dir_all(base);
    }

    #[cfg(unix)]
    #[test]
    fn process_runner_cancels_an_in_flight_pull() {
        let base = temp_dir("cancel");
        let pid_path = base.join("pid");
        let program = script(&base, &format!("echo $$ > {}; sleep 5", pid_path.display()));
        let runner = ProcessGitRunner::with_program(program);
        let shutdown = Shutdown::default();
        let cancel = shutdown.clone();
        let cancel_path = pid_path.clone();
        std::thread::spawn(move || {
            // Cancel only after the child has started, so a loaded machine
            // cannot kill it before it records its pid.
            let deadline = Instant::now() + Duration::from_secs(10);
            while !cancel_path.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            cancel.cancel();
        });
        let started = Instant::now();
        let error = runner
            .pull(&base, Duration::from_secs(5), Some(&shutdown))
            .expect_err("cancel")
            .to_string();
        assert!(error.contains("cancelled"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(10));
        let pid = wait_for_pid_file(&pid_path);
        wait_until_dead(pid);
        let _ = std::fs::remove_dir_all(base);
    }

    #[cfg(unix)]
    #[test]
    fn process_runner_does_not_deadlock_on_large_stderr() {
        let base = temp_dir("stderr");
        let program = script(&base, "printf '%100000s' '' | tr ' ' x >&2; exit 1");
        let runner = ProcessGitRunner::with_program(program);
        let error = runner
            .pull(&base, Duration::from_secs(5), None)
            .expect_err("nonzero")
            .to_string();
        assert!(error.contains("git pull exited"), "{error}");
        assert!(error.chars().count() < 400, "{error}");
        let _ = std::fs::remove_dir_all(base);
    }
}
