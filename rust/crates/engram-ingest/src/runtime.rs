//! Runtime orchestration for the native docs ingestion path (issue #242).
//!
//! `Runtime::start` performs the one-time ledger guard and startup
//! reconciliation, then starts the bank-scoped `WorkerSupervisor` with one
//! shared Hindsight sink. `RuntimeHandle::run` owns the bounded periodic scan
//! and converts SIGINT/SIGTERM cancellation into a worker drain and join.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use postgres::Client;

use crate::audit::AuditMetrics;
use crate::config::{ConfigError, DocsSource, RuntimeConfig};
use crate::git_sync::{GitSync, GitSyncHandle, GitSyncOutcome};
use crate::http::{HttpTransport, ReqwestTransport};
use crate::issue_poll::{
    comment_sweep_due, ingest_issue_stream_with_cancel, record_issue_failure,
    revalidate_issue_comments, IssueIngestError, IssueIngestOutcome, IssuePollStats,
};
use crate::reconcile::{reconcile, Reconciliation};
use crate::scan::{scan_source_with_shutdown, ScanError};
use crate::sink::{HindsightSink, SinkError};
use crate::store::{
    apply_reconciliation, connect, count_drain_jobs, load_issue_cursor, load_manifest, migrate,
    prune_ingest_events_bounded, record_ingest_event, upsert_issue_source, upsert_source,
    ApplySummary, DrainCounts, RecoveryReport, StoreError, AUDIT_PRUNE_RUNTIME_MAX_BATCHES,
};
use crate::transcript::{discover_transcripts, TranscriptError};
use crate::transcript_ingest::{
    ingest_transcript_source_with_discovery, TranscriptIngestError, TranscriptOptions,
    TranscriptSource,
};
use crate::worker::{
    BankConfig, Shutdown, SlotHealth, WorkerConfig, WorkerError, WorkerHandle,
    WorkerMetricsSnapshot, WorkerSupervisor,
};

pub const DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(120);
pub const DRAIN_POLL_INTERVAL: Duration = Duration::from_millis(100);

const SCAN_STATEMENT_TIMEOUT: Duration = Duration::from_secs(30);
const SCAN_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const WORKER_JOIN_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Sink(#[from] SinkError),
    #[error(transparent)]
    Worker(#[from] WorkerError),
    #[error(transparent)]
    Scan(#[from] ScanError),
    #[error("drain timed out with {counts:?} still running")]
    DrainTimeout { counts: DrainCounts },
    #[error("drain finished with failed jobs: {counts:?}")]
    DrainFailed { counts: DrainCounts },
    #[error("drain was cancelled with work still pending: {counts:?}")]
    DrainCancelled { counts: DrainCounts },
    #[error("runtime cancelled during startup")]
    Cancelled,
}

/// What one configured source contributed to a prepare or periodic scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceOutcome {
    Applied {
        project: String,
        tag: String,
        root: String,
        scanned_files: usize,
        summary: ApplySummary,
    },
    Skipped {
        project: String,
        tag: String,
        root: String,
        reason: String,
    },
    Deferred {
        project: String,
        tag: String,
        root: String,
        reason: String,
    },
    Guarded {
        project: String,
        tag: String,
        root: String,
        reason: String,
    },
    /// One transcript source pass: the deterministic detector found learning
    /// windows and the ledger applied them for delivery (issue #254).
    Transcripts {
        project: String,
        tag: String,
        root: String,
        files: usize,
        windows_retained: usize,
        /// Windows withheld this scan because another path already owns their
        /// document id. The owning path retains the content, so this is an
        /// observability signal, not data loss.
        windows_conflicted: usize,
        windows_queued: usize,
        windows_auto_resolved: usize,
        files_skipped: usize,
        /// `path: reason` for each skipped file, in scan order.
        skipped_files: Vec<String>,
        /// True when the discovery walk could not inspect some entries.
        /// Removals are suppressed for that pass, but transcripts in the
        /// unreadable subtree are missing from it, so `--once` reports the
        /// source as incomplete.
        discovery_incomplete: bool,
        transcripts_removed: usize,
    },
}

impl SourceOutcome {
    /// One-shot mode treats a git-overlap deferral as a non-fatal, retryable
    /// condition; keep the check in one place instead of matching display text
    /// at the CLI.
    pub fn is_git_sync_deferral(&self) -> bool {
        matches!(
            self,
            Self::Deferred { reason, .. } if reason.starts_with("git sync changed")
        )
    }

    pub fn label(&self) -> String {
        match self {
            Self::Applied {
                project,
                tag,
                scanned_files,
                summary,
                ..
            } => format!(
                "{project}/{tag}: {scanned_files} scanned, {} files retained ({} chunks), {} deleted, {} tombstoned",
                summary.retained_files,
                summary.retained_chunks,
                summary.deleted_chunks,
                summary.tombstoned_files
            ),
            Self::Skipped {
                project,
                tag,
                reason,
                ..
            } => format!("{project}/{tag}: skipped: {reason}"),
            Self::Deferred {
                project,
                tag,
                reason,
                ..
            } => format!("{project}/{tag}: deferred: {reason}"),
            Self::Guarded {
                project,
                tag,
                reason,
                ..
            } => format!("{project}/{tag}: guarded: {reason}"),
            Self::Transcripts {
                project,
                tag,
                files,
                windows_retained,
                windows_conflicted,
                windows_queued,
                windows_auto_resolved,
                files_skipped,
                skipped_files,
                discovery_incomplete,
                transcripts_removed,
                ..
            } => {
                let mut label = format!(
                    "{project}/{tag}: {files} transcript file(s), {windows_retained} windows \
                     retained ({windows_conflicted} conflicted, {windows_queued} queued, \
                     {windows_auto_resolved} auto-resolved), {files_skipped} file(s) skipped, \
                     {transcripts_removed} transcript(s) removed"
                );
                if *discovery_incomplete {
                    label.push_str("; discovery incomplete (some entries were unreadable)");
                }
                // Keep the per-file detail bounded; the count above carries
                // the full tally.
                for detail in skipped_files.iter().take(5) {
                    label.push_str("; skipped ");
                    label.push_str(detail);
                }
                if skipped_files.len() > 5 {
                    label.push_str(&format!(
                        "; … and {} more skipped file(s)",
                        skipped_files.len() - 5
                    ));
                }
                label
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrepareReport {
    pub outcomes: Vec<SourceOutcome>,
    /// Issue streams that could not run in the startup pass (missing provider
    /// credential, poll/apply error). Empty means every configured stream ran.
    pub issue_failures: Vec<String>,
}

pub struct Runtime {
    config: RuntimeConfig,
    sink: HindsightSink,
    audit: AuditMetrics,
    git_sync: Arc<GitSync>,
    issue_transport: Arc<dyn HttpTransport>,
    /// Per-stream provider retry deadline. A rate-limited stream is skipped
    /// until the provider's Retry-After elapses, so later streams still get a
    /// chance in the current quota window. In-memory: a restart retries.
    issue_retry_after: Mutex<HashMap<i64, Instant>>,
}

impl Runtime {
    pub fn new(config: RuntimeConfig) -> Result<Self, RuntimeError> {
        // The field is public, so validate it here as well as in the CLI setter:
        // an out-of-range window must fail startup, not be logged as a prune
        // failure and silently skip retention.
        if config.audit_retention_days == 0 {
            return Err(RuntimeError::Config(ConfigError::Invalid(
                "audit retention must be at least 1 day".to_string(),
            )));
        }
        if crate::audit::retention_cutoff(Utc::now(), config.audit_retention_days).is_none() {
            return Err(RuntimeError::Config(ConfigError::Invalid(format!(
                "audit retention of {} days is outside the supported date range",
                config.audit_retention_days
            ))));
        }
        let sink = HindsightSink::new(&config.hindsight_url)?;
        let git_sync = Arc::new(GitSync::new(if config.git_sync_enabled {
            config.git_sync.clone()
        } else {
            Vec::new()
        }));
        let issue_transport: Arc<dyn HttpTransport> = Arc::new(
            ReqwestTransport::new(Duration::from_secs(60)).map_err(|error| {
                RuntimeError::Config(ConfigError::Invalid(format!(
                    "cannot build the issue-poll HTTP client: {error}"
                )))
            })?,
        );
        Ok(Self {
            config,
            sink,
            audit: AuditMetrics::default(),
            git_sync,
            issue_transport,
            issue_retry_after: Mutex::new(HashMap::new()),
        })
    }

    pub fn config(&self) -> &RuntimeConfig {
        &self.config
    }

    /// Replace the issue-poll transport. Used by the runtime harness so a
    /// Postgres test never reaches the network.
    pub fn with_issue_transport(mut self, transport: Arc<dyn HttpTransport>) -> Self {
        self.issue_transport = transport;
        self
    }

    /// Replace the configured git-sync owner. Used by embedders and the
    /// runtime harness to inject a deterministic runner.
    pub fn with_git_sync(mut self, git_sync: Arc<GitSync>) -> Self {
        self.git_sync = git_sync;
        self
    }

    /// Prometheus counters for rejected inputs recorded by this process.
    pub fn audit_metrics(&self) -> String {
        self.audit.prometheus()
    }

    /// Fail-loud ledger guard plus the startup scan/apply pass.
    pub fn prepare(&self) -> Result<PrepareReport, RuntimeError> {
        self.prepare_with_shutdown(None)
    }

    fn prepare_with_shutdown(
        &self,
        shutdown: Option<&Shutdown>,
    ) -> Result<PrepareReport, RuntimeError> {
        // Refresh checkouts before the startup scan, matching Python's
        // backfill/live startup pass. This runs before the ledger connection so
        // repository freshness does not depend on Postgres availability.
        log_git_outcomes(&self.git_sync.sync_all(shutdown));
        if shutdown.is_some_and(Shutdown::is_cancelled) {
            return Err(RuntimeError::Cancelled);
        }
        // Migrations get their own connection with the ledger guard's own
        // generous lock budget; the scan connection then gets tight timeouts.
        let mut migration = connect(&self.config.database_url)?;
        migrate(&mut migration)?;
        drop(migration);
        // Prune on the scan connection: it has bounded statement/lock timeouts,
        // unlike the migration connection where `migrate` sets statement_timeout
        // to 0. A large backlog must not delay startup unboundedly.
        let mut client = self.connect_for_scan()?;
        if let Err(error) = self.prune_audit_retention(&mut client) {
            eprintln!("engram-ingest: audit retention prune failed: {error}");
        }
        let outcomes = self.scan_sources(&mut client, shutdown)?;
        let issue_failures = self.poll_issues(&mut client, shutdown);
        Ok(PrepareReport {
            outcomes,
            issue_failures,
        })
    }

    /// One reconciliation pass without a ledger migration. Used by the
    /// periodic loop after `prepare` has already proven the schema.
    pub fn scan_once(&self) -> Result<Vec<SourceOutcome>, RuntimeError> {
        self.scan_once_with_shutdown(None)
    }

    fn scan_once_with_shutdown(
        &self,
        shutdown: Option<&Shutdown>,
    ) -> Result<Vec<SourceOutcome>, RuntimeError> {
        let mut client = self.connect_for_scan()?;
        // AU-11: retention is evaluated on every periodic pass, not only at
        // startup, so a long-running resident process cannot accumulate audit
        // rows past its defined window. Pruning is best-effort: an audit-table
        // lock or statement timeout must not stop the ingestion scan.
        if let Err(error) = self.prune_audit_retention(&mut client) {
            eprintln!("engram-ingest: audit retention prune failed: {error}");
        }
        let outcomes = self.scan_sources(&mut client, shutdown)?;
        for failure in self.poll_issues(&mut client, shutdown) {
            eprintln!("engram-ingest: issue stream failed: {failure}");
        }
        Ok(outcomes)
    }

    /// Poll every configured issue/discussion/board stream. A provider missing
    /// from the environment or a poll/apply error is isolated to that stream:
    /// docs and transcript ingestion keep running, and the next pass retries.
    /// The returned labels are the startup-pass failures, so `--once` can exit
    /// non-zero instead of reporting a clean backfill that skipped issues.
    fn poll_issues(&self, client: &mut Client, shutdown: Option<&Shutdown>) -> Vec<String> {
        let mut failures = Vec::new();
        for stream in &self.config.issue_streams {
            if shutdown.is_some_and(Shutdown::is_cancelled) {
                break;
            }
            let scope = stream
                .repo
                .as_deref()
                .or(stream.github_organization.as_deref())
                .or(stream.jira_project.as_deref())
                .unwrap_or("");
            let label = if scope.is_empty() {
                format!("{}/{}", stream.project, stream.source_kind)
            } else {
                format!("{}/{}:{scope}", stream.project, stream.source_kind)
            };
            // Register the source before the credential check so a skipped
            // stream is visible in the ledger (and to the cutover verifier)
            // instead of disappearing without a trace.
            let source_id = match upsert_issue_source(
                client,
                &stream.source_record(),
                stream.repo.as_deref(),
            ) {
                Ok(source_id) => source_id,
                Err(error) => {
                    let reason = format!("{label}: cannot register source: {error}");
                    eprintln!("engram-ingest: {reason}");
                    failures.push(reason);
                    continue;
                }
            };
            if let Some(deadline) = self
                .issue_retry_after
                .lock()
                .expect("issue retry deadlines")
                .get(&source_id)
                .copied()
            {
                if Instant::now() < deadline {
                    let reason =
                        format!("{label}: deferred until the provider retry delay elapses");
                    record_issue_failure(stream, "deferred");
                    eprintln!("engram-ingest: {reason}");
                    failures.push(reason);
                    continue;
                }
            }
            let Some(token) = self.config.issue_credentials.for_provider(stream.provider) else {
                let reason = format!(
                    "{label}: no {} credential in the environment (GITHUB_TOKEN/GH_TOKEN or \
                     JIRA_API_TOKEN); stream skipped",
                    stream.provider.as_str()
                );
                record_issue_failure(stream, "no_credential");
                eprintln!("engram-ingest: {reason}");
                failures.push(reason);
                continue;
            };
            let cancel = || shutdown.is_some_and(Shutdown::is_cancelled);
            let mut ingest_succeeded = false;
            match ingest_issue_stream_with_cancel(
                client,
                source_id,
                stream,
                self.issue_transport.as_ref(),
                token,
                Utc::now(),
                &cancel,
            ) {
                Ok(IssueIngestOutcome::Applied {
                    summary,
                    cursor,
                    stats,
                }) => {
                    self.issue_retry_after
                        .lock()
                        .expect("issue retry deadlines")
                        .remove(&source_id);
                    eprintln!(
                        "engram-ingest: {label}: {} item(s), {} page(s), {} job(s) created, \
                     {} retained chunk(s), {} deleted; watermark={} delta_items={}; {}",
                        cursor.item_count,
                        cursor.page_count,
                        summary.jobs_created,
                        summary.retained_chunks,
                        summary.deleted_chunks,
                        cursor.last_updated.as_deref().unwrap_or("-"),
                        cursor.last_delta_item_count,
                        issue_stats_suffix(&stats)
                    );
                    ingest_succeeded = true;
                }
                Ok(IssueIngestOutcome::NotModified { cursor, stats }) => {
                    self.issue_retry_after
                        .lock()
                        .expect("issue retry deadlines")
                        .remove(&source_id);
                    eprintln!(
                        "engram-ingest: {label}: not modified ({} item(s), watermark={}); {}",
                        cursor.item_count,
                        cursor.last_updated.as_deref().unwrap_or("-"),
                        issue_stats_suffix(&stats)
                    );
                    ingest_succeeded = true;
                }
                Ok(IssueIngestOutcome::Superseded) => {
                    eprintln!("engram-ingest: {label}: skipped, a newer poll owns the cursor");
                }
                Err(IssueIngestError::Cancelled) => {
                    eprintln!("engram-ingest: {label}: poll cancelled by shutdown");
                    break;
                }
                Err(error) => {
                    if let IssueIngestError::Poll(poll_error) = &error {
                        if let Some(delay) = poll_error.retry_after() {
                            self.issue_retry_after
                                .lock()
                                .expect("issue retry deadlines")
                                .insert(source_id, Instant::now() + delay);
                        }
                    }
                    let reason = format!("{label}: {error}");
                    eprintln!("engram-ingest: issue stream failed: {reason}");
                    failures.push(reason);
                }
            }
            if ingest_succeeded && stream.provider == crate::issue_poll::IssueProvider::GitHub {
                let now = Utc::now();
                let cursor = load_issue_cursor(client, source_id).unwrap_or(None);
                if comment_sweep_due(
                    cursor.as_ref(),
                    self.config.comment_revalidate_interval,
                    now,
                ) {
                    match revalidate_issue_comments(
                        client,
                        source_id,
                        stream,
                        self.issue_transport.as_ref(),
                        token,
                        crate::issue_poll::DEFAULT_GITHUB_API,
                        now,
                        &cancel,
                    ) {
                        Ok(sweep) => eprintln!(
                            "engram-ingest: {label}: comment sweep checked={} rebuilt={} \
                             gone={} errors={} stale={} pruned={}; {}",
                            sweep.items_checked,
                            sweep.items_rebuilt,
                            sweep.items_gone,
                            sweep.item_errors,
                            sweep.stale_skipped,
                            sweep.rows_pruned,
                            issue_stats_suffix(&sweep.requests)
                        ),
                        Err(IssueIngestError::Cancelled) => {
                            eprintln!(
                                "engram-ingest: {label}: comment sweep cancelled by shutdown"
                            );
                            break;
                        }
                        Err(error) => {
                            if let IssueIngestError::Poll(poll_error) = &error {
                                if let Some(delay) = poll_error.retry_after() {
                                    self.issue_retry_after
                                        .lock()
                                        .expect("issue retry deadlines")
                                        .insert(source_id, Instant::now() + delay);
                                }
                            }
                            let reason = format!("{label}: comment sweep failed: {error}");
                            eprintln!("engram-ingest: {reason}");
                            failures.push(reason);
                        }
                    }
                }
            }
        }
        failures
    }

    fn prune_audit_retention(&self, client: &mut Client) -> Result<(), RuntimeError> {
        let cutoff = crate::audit::retention_cutoff(Utc::now(), self.config.audit_retention_days)
            .ok_or_else(|| {
            RuntimeError::Config(ConfigError::Invalid(format!(
                "audit retention of {} days is outside the supported date range",
                self.config.audit_retention_days
            )))
        })?;
        prune_ingest_events_bounded(client, cutoff, Some(AUDIT_PRUNE_RUNTIME_MAX_BATCHES))?;
        Ok(())
    }

    /// Prepare and start serving the configured banks.
    pub fn start(self, shutdown: Shutdown) -> Result<RuntimeHandle, RuntimeError> {
        let run_started = Utc::now();
        let prepared = self.prepare_with_shutdown(Some(&shutdown))?;
        if shutdown.is_cancelled() {
            return Err(RuntimeError::Cancelled);
        }
        let bank_ids = self.config.bank_ids();
        let banks: Vec<BankConfig> = bank_ids
            .iter()
            .map(|bank_id| BankConfig {
                bank_id: bank_id.clone(),
                concurrency: self.config.concurrency,
            })
            .collect();
        let mut worker_config =
            WorkerConfig::new(self.config.database_url.clone(), self.sink.clone(), banks);
        worker_config.owner_prefix = "engram-ingest-runtime".to_string();
        let worker = WorkerSupervisor::start(worker_config)?;
        Ok(RuntimeHandle {
            runtime: self,
            shutdown,
            worker,
            prepared,
            bank_ids,
            run_started,
        })
    }

    fn connect_for_scan(&self) -> Result<Client, RuntimeError> {
        let mut client = connect_with_timeout(&self.config.database_url)?;
        client
            .batch_execute(&format!(
                "SET statement_timeout = '{}ms'; SET lock_timeout = '{}ms'",
                SCAN_STATEMENT_TIMEOUT.as_millis(),
                SCAN_LOCK_TIMEOUT.as_millis()
            ))
            .map_err(StoreError::Postgres)?;
        Ok(client)
    }

    fn scan_sources(
        &self,
        client: &mut Client,
        shutdown: Option<&Shutdown>,
    ) -> Result<Vec<SourceOutcome>, RuntimeError> {
        let mut outcomes = Vec::with_capacity(self.config.sources.len());
        for source in &self.config.sources {
            if shutdown.is_some_and(Shutdown::is_cancelled) {
                break;
            }
            match self.scan_source(client, source, shutdown) {
                Ok(Some(outcome)) => outcomes.push(outcome),
                Ok(None) => break,
                // A source-specific scan failure (for example a path
                // collision) must not stop independent issue streams. The
                // ledger remains usable; record the source and continue.
                Err(RuntimeError::Scan(error)) => outcomes.push(SourceOutcome::Skipped {
                    project: source.project.clone(),
                    tag: source.tag.clone(),
                    root: source.root.to_string_lossy().to_string(),
                    reason: error.to_string(),
                }),
                Err(error) => return Err(error),
            }
        }
        for source in &self.config.transcripts {
            if shutdown.is_some_and(Shutdown::is_cancelled) {
                break;
            }
            match self.ingest_transcripts(client, source)? {
                Some(outcome) => outcomes.push(outcome),
                None => break,
            }
        }
        Ok(outcomes)
    }

    /// One transcript source pass through the shared ledger (issue #254). The
    /// deterministic `RegexSignalDetector` and `RetainResolver` defaults keep
    /// this offline; retain/delete delivery stays with the bank-scoped worker
    /// supervisor, which serves `source.bank_id` because the runtime config
    /// includes transcript banks in `bank_ids()`. The discovery walk is
    /// bounded by the configured root and the per-file read cap; there is no
    /// intra-source cancellation, which the README records as an accepted
    /// bound.
    fn ingest_transcripts(
        &self,
        client: &mut Client,
        source: &TranscriptSource,
    ) -> Result<Option<SourceOutcome>, RuntimeError> {
        let root = source.root.to_string_lossy().to_string();
        let git_state = self.git_sync.scan_state(&source.root);
        let discovery = match discover_transcripts(&source.root, &source.workspace_prefixes) {
            Ok(discovery) => discovery,
            Err(TranscriptError::MissingRoot(_)) => {
                // Python's transcript_main warns and continues on a missing
                // root; keep the existing manifest untouched.
                return Ok(Some(SourceOutcome::Skipped {
                    project: source.project.clone(),
                    tag: source.tag.clone(),
                    root,
                    reason: "transcript root does not exist; leaving the existing manifest \
                             untouched"
                        .to_string(),
                }));
            }
            Err(error) => {
                return Ok(Some(SourceOutcome::Skipped {
                    project: source.project.clone(),
                    tag: source.tag.clone(),
                    root,
                    reason: format!(
                        "transcript scan aborted to protect the manifest from a partial \
                         snapshot: {error}"
                    ),
                }));
            }
        };
        let after_git_state = self.git_sync.scan_state(&source.root);
        if git_state.overlaps(&after_git_state) || after_git_state.stale_dirty() {
            return Ok(Some(SourceOutcome::Deferred {
                project: source.project.clone(),
                tag: source.tag.clone(),
                root,
                reason: "git sync changed the worktree during transcript discovery; \
                         retrying next scan"
                    .to_string(),
            }));
        }
        // An existing root whose complete discovery matches no files while the
        // manifest still has active documents is the transcript shape of an
        // unmounted docs root (usually a workspace_prefixes typo). Guard it
        // exactly like the docs scanner so the pass cannot mass-tombstone
        // every retained window. The same discovery snapshot is applied
        // below, so the guard decision and the plan cannot diverge.
        let discovery_complete = discovery.complete;
        if discovery.files.is_empty() && discovery_complete {
            let source_id = upsert_source(client, &source.record())?;
            let manifest = load_manifest(client, source_id)?;
            let active_documents = manifest
                .documents
                .values()
                .filter(|document| document.state == crate::ledger::RecordState::Active)
                .count();
            if active_documents > 0 && !self.config.allow_empty_root {
                return Ok(Some(SourceOutcome::Guarded {
                    project: source.project.clone(),
                    tag: source.tag.clone(),
                    root,
                    reason: format!(
                        "discovery matched no transcript files while {active_documents} \
                         document(s) are active; fix workspace_prefixes or pass \
                         --allow-empty-root to treat this as a real deletion"
                    ),
                }));
            }
        }
        let outcome = match ingest_transcript_source_with_discovery(
            client,
            source,
            discovery,
            &TranscriptOptions::default(),
            Utc::now(),
        ) {
            Ok(outcome) => outcome,
            Err(TranscriptIngestError::Store(StoreError::StaleReconciliation)) => {
                // Another runtime advanced this source's revision between the
                // manifest load and the apply; the next scan replays the same
                // stable windows. Same contract as the docs path.
                return Ok(Some(SourceOutcome::Deferred {
                    project: source.project.clone(),
                    tag: source.tag.clone(),
                    root,
                    reason: "another apply advanced the source revision; retrying next scan"
                        .to_string(),
                }));
            }
            Err(TranscriptIngestError::Store(error)) => return Err(error.into()),
            Err(TranscriptIngestError::Transcript(error)) => {
                return Ok(Some(SourceOutcome::Skipped {
                    project: source.project.clone(),
                    tag: source.tag.clone(),
                    root,
                    reason: format!(
                        "transcript scan aborted to protect the manifest from a partial \
                         snapshot: {error}"
                    ),
                }));
            }
        };
        let windows_retained = outcome.files.iter().map(|file| file.windows_retained).sum();
        let windows_conflicted = outcome
            .files
            .iter()
            .map(|file| file.windows_conflicted)
            .sum();
        let skipped_files: Vec<String> = outcome
            .files
            .iter()
            .filter_map(|file| {
                file.skipped
                    .as_ref()
                    .map(|reason| format!("{}: {reason}", file.relative_path))
            })
            .collect();
        let files_skipped = skipped_files.len();
        Ok(Some(SourceOutcome::Transcripts {
            project: source.project.clone(),
            tag: source.tag.clone(),
            root,
            files: outcome.files.len(),
            windows_retained,
            windows_conflicted,
            windows_queued: outcome.windows_queued,
            windows_auto_resolved: outcome.windows_auto_resolved,
            files_skipped,
            skipped_files,
            discovery_incomplete: !discovery_complete,
            transcripts_removed: outcome.removed.len(),
        }))
    }

    fn scan_source(
        &self,
        client: &mut Client,
        source: &DocsSource,
        shutdown: Option<&Shutdown>,
    ) -> Result<Option<SourceOutcome>, RuntimeError> {
        let root = source.root.to_string_lossy().to_string();
        let record = crate::ledger::SourceRecord {
            project: source.project.clone(),
            tag: source.tag.clone(),
            root: root.clone(),
            bank_id: source.bank_id.clone(),
            docs_include: source.docs_include.clone(),
            docs_exclude: source.docs_exclude.clone(),
            document_format: source.document_format.as_str().to_string(),
            source_kind: crate::ledger::DEFAULT_SOURCE_KIND.to_string(),
        };
        let source_id = upsert_source(client, &record)?;
        // Capture the revision before the filesystem walk. If another runtime
        // commits during the walk, apply sees the advanced revision and defers
        // this plan instead of deleting a file the other runtime added.
        let manifest = load_manifest(client, source_id)?;
        // A concurrent git pull rewrites the worktree file-by-file. If it
        // overlaps this walk, a file can be transiently absent and look
        // deleted; never reconcile that snapshot into a Hindsight DELETE.
        let git_state = self.git_sync.scan_state(&source.root);
        let (files, report) = match scan_source_with_shutdown(source, shutdown) {
            Ok(result) => result,
            Err(ScanError::Cancelled) => return Ok(None),
            Err(ScanError::MissingRoot(_)) => {
                return Ok(Some(SourceOutcome::Skipped {
                    project: source.project.clone(),
                    tag: source.tag.clone(),
                    root,
                    reason: "root does not exist; leaving the existing manifest untouched"
                        .to_string(),
                }))
            }
            Err(
                error @ (ScanError::Pattern { .. }
                | ScanError::Plan { .. }
                | ScanError::PathCollision(_)),
            ) => return Err(RuntimeError::Scan(error)),
            Err(error) => {
                self.persist_rejection(client, source_id, source, &root, &error)?;
                return Ok(Some(SourceOutcome::Skipped {
                    project: source.project.clone(),
                    tag: source.tag.clone(),
                    root,
                    reason: format!(
                        "scan aborted to protect the manifest from a partial snapshot: {error}"
                    ),
                }));
            }
        };
        let after_git_state = self.git_sync.scan_state(&source.root);
        if git_state.overlaps(&after_git_state) {
            return Ok(Some(SourceOutcome::Deferred {
                project: source.project.clone(),
                tag: source.tag.clone(),
                root,
                reason: "git sync changed the worktree during the scan; retrying next scan"
                    .to_string(),
            }));
        }
        let active_documents = manifest
            .documents
            .values()
            .filter(|document| document.state == crate::ledger::RecordState::Active)
            .count();
        if files.is_empty() && active_documents > 0 && !self.config.allow_empty_root {
            return Ok(Some(SourceOutcome::Guarded {
                project: source.project.clone(),
                tag: source.tag.clone(),
                root,
                reason: format!(
                    "root produced an empty snapshot while {active_documents} document(s) are \
                     active; pass --allow-empty-root to treat this as a real deletion"
                ),
            }));
        }
        let mut plan: Reconciliation = reconcile(&manifest, &files, crate::ledger::LAYOUT_VERSION);
        if after_git_state.stale_dirty() {
            // The deferral TTL expired while a pull was still failing. Allow
            // retains to keep the project fresh, but never turn a possibly
            // partial worktree into Hindsight deletes.
            plan.deletes.clear();
            plan.removed_files.clear();
            plan.stats.deleted_chunks = 0;
            plan.stats.tombstoned_files = 0;
            eprintln!(
                "engram-ingest: git sync still dirty for {}; applying retains without deletes",
                source.root.display()
            );
        }
        match apply_reconciliation(client, source_id, &plan, Utc::now()) {
            Ok(summary) => Ok(Some(SourceOutcome::Applied {
                project: source.project.clone(),
                tag: source.tag.clone(),
                root,
                scanned_files: report.matched_files,
                summary,
            })),
            Err(StoreError::StaleReconciliation) => Ok(Some(SourceOutcome::Deferred {
                project: source.project.clone(),
                tag: source.tag.clone(),
                root,
                reason: "another apply advanced the source revision; retrying next scan"
                    .to_string(),
            })),
            Err(error) => Err(error.into()),
        }
    }

    /// Persist and log one rejected-document audit record. The write happens
    /// before the skip is reported, so the operator never sees a silent
    /// rejection: if the ledger cannot record the event the scan surfaces the
    /// store error instead of downgrading it to a skip (AU-12, ASVS 16.3.4).
    fn persist_rejection(
        &self,
        client: &mut Client,
        source_id: i64,
        source: &DocsSource,
        root: &str,
        error: &ScanError,
    ) -> Result<(), RuntimeError> {
        let Some(event) = error.audit_event() else {
            return Ok(());
        };
        let occurred_at = Utc::now();
        record_ingest_event(client, source_id, &event, occurred_at)?;
        self.audit.record(event.event_type, event.error_class);
        eprintln!(
            "{}",
            event.log_json(&source.project, &source.tag, root, occurred_at)
        );
        if let Some(line) = self
            .audit
            .prometheus_counter_line(event.event_type, event.error_class)
        {
            eprint!("{line}");
        }
        Ok(())
    }
}

fn connect_with_timeout(database_url: &str) -> Result<Client, StoreError> {
    let mut client = connect(database_url)?;
    client.batch_execute(&format!(
        "SET statement_timeout = '{}ms'; SET lock_timeout = '{}ms'",
        SCAN_STATEMENT_TIMEOUT.as_millis(),
        SCAN_LOCK_TIMEOUT.as_millis()
    ))?;
    Ok(client)
}

/// Running runtime. Exposes the worker's shutdown, health, metrics, and
/// startup-recovery views, and owns the periodic scan loop.
pub struct RuntimeHandle {
    runtime: Runtime,
    shutdown: Shutdown,
    worker: WorkerHandle,
    prepared: PrepareReport,
    bank_ids: Vec<String>,
    run_started: chrono::DateTime<Utc>,
}

impl RuntimeHandle {
    pub fn prepared(&self) -> &PrepareReport {
        &self.prepared
    }

    pub fn bank_ids(&self) -> &[String] {
        &self.bank_ids
    }

    /// Configured issue streams served by this runtime. Used by the CLI
    /// startup summary so an issue-only project is not reported as zero.
    pub fn issue_stream_count(&self) -> usize {
        self.runtime.config.issue_streams.len()
    }

    pub fn shutdown(&self) {
        self.shutdown.cancel();
    }

    pub fn health(&self) -> Vec<SlotHealth> {
        self.worker.health()
    }

    pub fn snapshot(&self) -> Vec<WorkerMetricsSnapshot> {
        self.worker.snapshot()
    }

    pub fn metrics(&self) -> String {
        let worker = self.worker.prometheus();
        let audit = self.runtime.audit_metrics();
        let git_sync = self.runtime.git_sync.metrics();
        let issues = crate::issue_poll::issue_prometheus_metrics();
        format!("{worker}{audit}{git_sync}{issues}")
    }

    pub fn audit_metrics(&self) -> String {
        self.runtime.audit_metrics()
    }

    pub fn startup_recovery(&self) -> RecoveryReport {
        self.worker.startup_recovery()
    }

    /// Resident mode: scan on every interval until shutdown, then drain.
    pub fn run(self) -> Result<(), RuntimeError> {
        // Resident mode owns the git-sync scheduler. `--once` uses the forced
        // startup pass and never starts background pulls during drain.
        let git_sync = (!self.runtime.git_sync.is_empty()).then(|| {
            GitSyncHandle::spawn(Arc::clone(&self.runtime.git_sync), self.shutdown.clone())
        });
        let mut failure = None;
        loop {
            if !self.shutdown.sleep(self.runtime.config.scan_interval) {
                break;
            }
            match self.runtime.scan_once_with_shutdown(Some(&self.shutdown)) {
                Ok(outcomes) => log_outcomes(&outcomes),
                Err(RuntimeError::Store(
                    error @ (StoreError::BankChanged(_) | StoreError::ScanConflict(_)),
                )) => {
                    failure = Some(RuntimeError::Store(error));
                    break;
                }
                Err(error) => eprintln!("engram-ingest: periodic scan failed: {error}"),
            }
        }
        if let Some(git_sync) = git_sync {
            git_sync.stop();
        }
        self.finish()?;
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// One-shot mode: wait until no ready-pending job or live lease remains.
    pub fn drain(self, timeout: Duration) -> Result<(), RuntimeError> {
        let deadline = Instant::now() + timeout;
        let mut client = match self.runtime.connect_for_scan() {
            Ok(client) => client,
            Err(error) => {
                let _ = self.finish_inner(None);
                return Err(error);
            }
        };
        // Observe the backlog before checking cancellation, so an immediate
        // SIGTERM cannot report success without knowing whether work remains.
        let initial = match count_drain_jobs(&mut client, &self.bank_ids, self.run_started) {
            Ok(counts) => counts,
            Err(error) => {
                let _ = self.finish_inner(None);
                return Err(error.into());
            }
        };
        let mut last_counts: Option<DrainCounts> = Some(initial);
        loop {
            if self.shutdown.is_cancelled() {
                return self.cancelled_or_finish(last_counts);
            }
            let counts = match count_drain_jobs(&mut client, &self.bank_ids, self.run_started) {
                Ok(counts) => counts,
                Err(error) => {
                    let _ = self.finish_inner(None);
                    return Err(error.into());
                }
            };
            last_counts = Some(counts);
            if counts.dead > 0 {
                let _ = self.finish_inner(None);
                return Err(RuntimeError::DrainFailed { counts });
            }
            if counts.is_empty() {
                break;
            }
            if Instant::now() >= deadline {
                let _ = self.finish_inner(None);
                return Err(RuntimeError::DrainTimeout { counts });
            }
            if !self.shutdown.sleep(DRAIN_POLL_INTERVAL) {
                return self.cancelled_or_finish(last_counts);
            }
        }
        self.finish()
    }

    /// A cancelled one-shot drain is only success when the last observed
    /// snapshot was already empty; resident shutdown keeps its own semantics.
    fn cancelled_or_finish(self, counts: Option<DrainCounts>) -> Result<(), RuntimeError> {
        match counts {
            Some(counts) if counts.is_empty() => self.finish(),
            Some(counts) => {
                let _ = self.finish_inner(None);
                Err(RuntimeError::DrainCancelled { counts })
            }
            None => {
                let counts = DrainCounts::default();
                let _ = self.finish_inner(None);
                Err(RuntimeError::DrainCancelled { counts })
            }
        }
    }

    fn finish(self) -> Result<(), RuntimeError> {
        self.finish_inner(None)
    }

    fn finish_inner(self, failure: Option<RuntimeError>) -> Result<(), RuntimeError> {
        let metrics = self.worker.prometheus();
        let audit = self.runtime.audit_metrics();
        let audit_empty = self.runtime.audit.is_empty();
        let git_sync = self.runtime.git_sync.metrics();
        let issues = crate::issue_poll::issue_prometheus_metrics();
        self.shutdown.cancel();
        self.worker.shutdown();
        let joined = self.worker.join_timeout(WORKER_JOIN_TIMEOUT);
        if !metrics.is_empty() {
            eprintln!("{metrics}");
        }
        if !audit_empty {
            eprintln!("{audit}");
        }
        if !git_sync.is_empty() {
            eprintln!("{git_sync}");
        }
        if issues
            .lines()
            .any(|line| line.starts_with("engram_ingest_issue_"))
        {
            eprintln!("{issues}");
        }
        match (failure, joined) {
            (Some(error), _) => Err(error),
            (None, result) => result.map_err(RuntimeError::Worker),
        }
    }
}

fn log_outcomes(outcomes: &[SourceOutcome]) {
    for outcome in outcomes {
        eprintln!("engram-ingest: {}", outcome.label());
    }
}

fn issue_stats_suffix(stats: &IssuePollStats) -> String {
    format!(
        "mode={} pages_requested={} pages_304={} comments_requested={} comments_304={} \
         comments_gone={} items_changed={}",
        stats.mode,
        stats.pages_requested,
        stats.pages_not_modified,
        stats.comments_requested,
        stats.comments_not_modified,
        stats.comments_gone,
        stats.items_changed
    )
}

fn log_git_outcomes(outcomes: &[GitSyncOutcome]) {
    for outcome in outcomes {
        eprintln!("{}", outcome.log_json());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_rejects_a_directly_assigned_out_of_range_retention_window() {
        for days in [0, u32::MAX] {
            let config = RuntimeConfig {
                config_path: std::path::PathBuf::from("/tmp/projects.toml"),
                hindsight_url: "http://localhost:8888".to_string(),
                database_url: "postgresql://localhost/hindsight".to_string(),
                scan_interval: Duration::from_secs(1),
                comment_revalidate_interval: Duration::from_secs(21_600),
                concurrency: 1,
                allow_empty_root: false,
                audit_retention_days: days,
                sources: Vec::new(),
                transcripts: Vec::new(),
                issue_streams: Vec::new(),
                issue_credentials: crate::config::IssueCredentials::default(),
                git_sync: Vec::new(),
                git_sync_enabled: false,
            };
            assert!(
                matches!(
                    Runtime::new(config),
                    Err(RuntimeError::Config(ConfigError::Invalid(_)))
                ),
                "days={days} must be rejected"
            );
        }
    }

    #[test]
    fn runtime_does_not_activate_configured_git_groups_without_the_selector() {
        let config = RuntimeConfig {
            config_path: std::path::PathBuf::from("/tmp/projects.toml"),
            hindsight_url: "http://localhost:8888".to_string(),
            database_url: "postgresql://localhost/hindsight".to_string(),
            scan_interval: Duration::from_secs(1),
            comment_revalidate_interval: Duration::from_secs(21_600),
            concurrency: 1,
            allow_empty_root: false,
            audit_retention_days: 90,
            sources: Vec::new(),
            transcripts: Vec::new(),
            issue_streams: Vec::new(),
            issue_credentials: crate::config::IssueCredentials::default(),
            git_sync: vec![crate::git_sync::GitSyncGroup {
                project: "example".to_string(),
                interval: Duration::from_secs(60),
                roots: vec![std::path::PathBuf::from("/tmp/repo")],
            }],
            git_sync_enabled: false,
        };
        let runtime = Runtime::new(config).expect("runtime");
        assert!(runtime.git_sync.is_empty());
    }

    #[test]
    fn outcome_labels_are_human_readable() {
        let applied = SourceOutcome::Applied {
            project: "example".to_string(),
            tag: "repo".to_string(),
            root: "/tmp/repo".to_string(),
            scanned_files: 3,
            summary: ApplySummary {
                retained_files: 2,
                retained_chunks: 5,
                deleted_chunks: 1,
                tombstoned_files: 1,
                jobs_created: 7,
                created_files: 1,
                updated_files: 1,
                unchanged_files: 0,
            },
        };
        assert!(applied.label().contains("example/repo"));
        assert!(applied.label().contains("2 files retained"));
        let skipped = SourceOutcome::Skipped {
            project: "example".to_string(),
            tag: "repo".to_string(),
            root: "/tmp/repo".to_string(),
            reason: "missing".to_string(),
        };
        assert!(skipped.label().contains("skipped: missing"));
        let deferred = SourceOutcome::Deferred {
            project: "example".to_string(),
            tag: "repo".to_string(),
            root: "/tmp/repo".to_string(),
            reason: "stale".to_string(),
        };
        assert!(deferred.label().contains("deferred: stale"));
        let guarded = SourceOutcome::Guarded {
            project: "example".to_string(),
            tag: "repo".to_string(),
            root: "/tmp/repo".to_string(),
            reason: "empty".to_string(),
        };
        assert!(guarded.label().contains("guarded: empty"));
        let transcripts = SourceOutcome::Transcripts {
            project: "example".to_string(),
            tag: "transcripts".to_string(),
            root: "/tmp/transcripts".to_string(),
            files: 3,
            windows_retained: 5,
            windows_conflicted: 1,
            windows_queued: 1,
            windows_auto_resolved: 2,
            files_skipped: 1,
            skipped_files: vec![
                "workspace-demo/agent-transcripts/corrupt.jsonl: not UTF-8".to_string()
            ],
            discovery_incomplete: false,
            transcripts_removed: 4,
        };
        let label = transcripts.label();
        assert!(label.contains("example/transcripts"), "{label}");
        assert!(label.contains("3 transcript file(s)"), "{label}");
        assert!(label.contains("5 windows retained"), "{label}");
        assert!(label.contains("1 conflicted"), "{label}");
        assert!(label.contains("1 queued"), "{label}");
        assert!(label.contains("2 auto-resolved"), "{label}");
        assert!(label.contains("1 file(s) skipped"), "{label}");
        assert!(
            label.contains("skipped workspace-demo/agent-transcripts/corrupt.jsonl"),
            "{label}"
        );
        assert!(label.contains("4 transcript(s) removed"), "{label}");

        let incomplete = SourceOutcome::Transcripts {
            project: "example".to_string(),
            tag: "transcripts".to_string(),
            root: "/tmp/transcripts".to_string(),
            files: 3,
            windows_retained: 5,
            windows_conflicted: 1,
            windows_queued: 1,
            windows_auto_resolved: 2,
            files_skipped: 7,
            skipped_files: (0..7)
                .map(|index| format!("workspace-demo/agent-transcripts/{index}.jsonl: reason"))
                .collect(),
            discovery_incomplete: true,
            transcripts_removed: 4,
        };
        let label = incomplete.label();
        assert!(
            label.contains("discovery incomplete (some entries were unreadable)"),
            "{label}"
        );
        assert!(
            label.contains("skipped workspace-demo/agent-transcripts/0.jsonl"),
            "{label}"
        );
        assert!(label.contains("… and 2 more skipped file(s)"), "{label}");
    }

    #[test]
    fn drain_counts_empty_semantics() {
        assert!(DrainCounts::default().is_empty());
        assert!(!DrainCounts {
            pending: 1,
            leased: 0,
            dead: 0,
        }
        .is_empty());
        assert!(!DrainCounts {
            pending: 0,
            leased: 1,
            dead: 0,
        }
        .is_empty());
        assert!(!DrainCounts {
            pending: 0,
            leased: 0,
            dead: 1,
        }
        .is_empty());
    }
}
