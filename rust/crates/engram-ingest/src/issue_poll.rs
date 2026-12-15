//! GitHub/Jira issue polling and ledger application (issue #243).
//!
//! Full passes fetch a **complete snapshot**, which is what makes out-of-scope
//! deletion exact: an issue missing from a complete snapshot really did leave
//! scope. Issue #323 adds conditional full passes: a non-empty `page_etags`
//! inventory replays every stored list-page URL with its own `If-None-Match`.
//! Only an all-304 replay is `NotModified`; any 200 (or an unusable URL set)
//! discards the inventory and rebuilds from page 1. An empty map always fetches
//! unconditionally, so a cleared cache can never make a stream vacuous.
//!
//! Comment lists have their own per-page ETag inventory plus the raw payload
//! from the last complete comment snapshot. Comment edits do not move a list
//! page ETag, so the runtime also runs a bounded comment revalidation sweep in
//! every poll mode. A sweep replays stored comment pages, probes for a new
//! trailing page, and rebuilds at most the items that actually changed. It
//! applies additively (`deletions_allowed = false`), never plans
//! `issue_removed`, and never changes the full-pass cursor counters.
//!
//! GitHub streams default to an `updated_at` watermark delta with a 60-second
//! overlap; a delta applies changed items additively and never plans absence
//! deletes. A cold cursor, a fingerprint/limit change, an unreadable watermark,
//! or an elapsed `full_reconcile_interval_seconds` makes the stream eligible for
//! a full pass, which is the only path that deletes absent items.
//!
//! All HTTP access goes through [`HttpTransport`] so tests can script
//! pagination, 304s, rate limits, and failures without a network.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use postgres::Client;
use serde_json::{json, Value};

use crate::boards::{plan_board, python_now_local_timestamp, Board, BoardItem};
use crate::discussions::{plan_discussion, Discussion};
use crate::hashing::ContentHash;
use crate::http::{urls_same_origin, HttpTransport};
use crate::issues::{
    plan_github_issue, plan_jira_issue, short_repo, GitHubIssue, GitHubKind, IssueError, IssuePlan,
    JiraIssue, ISSUE_CHUNK_OVERLAP, ISSUE_CHUNK_SIZE,
};
use crate::ledger::{RecordState, SourceRecord, ISSUE_LAYOUT_VERSION};
use crate::reconcile::{reconcile_with_removed_policy, DeleteReason, Reconciliation, ScannedFile};
use crate::store::{
    apply_comment_sweep_state, apply_reconciliation, invalidate_issue_cursor_caches,
    load_issue_comment_rows, load_issue_cursor_with_state_revision, load_issue_state_revision,
    load_manifest, load_source_revision, record_issue_cursor_error, save_issue_cursor_if_current,
    sync_issue_comment_rows, ApplySummary, IssueCommentRow, IssueCursor, StoreError,
};

pub const DEFAULT_GITHUB_API: &str = "https://api.github.com";
pub const GITHUB_PAGE_SIZE: usize = 100;
pub const JIRA_PAGE_SIZE: usize = 100;
const MAX_PAGES: usize = 1_000;

/// GitHub deltas overlap the stored watermark by this much so an item whose
/// `updated_at` lands on the boundary, or whose provider indexing lags, is
/// never skipped. Re-applying the overlap is idempotent because content
/// hashing drives the ledger (SI-10).
pub const WATERMARK_SKEW_SECS: i64 = 60;
pub const DEFAULT_FULL_RECONCILE_INTERVAL_SECS: i64 = 86_400;
pub const MIN_FULL_RECONCILE_INTERVAL_SECS: i64 = 900;
pub const MAX_FULL_RECONCILE_INTERVAL_SECS: i64 = 604_800;

/// How a stream was polled. `Full` fetches the complete snapshot and may plan
/// `IssueRemoved` deletes; `Delta` only fetches items newer than the stored
/// watermark and never plans absence deletes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PollMode {
    Delta,
    #[default]
    Full,
}

impl PollMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Delta => "delta",
            Self::Full => "full",
        }
    }
}

type IssueMetricKey = (String, String, String, String);
static ISSUE_METRICS: OnceLock<Mutex<BTreeMap<IssueMetricKey, u64>>> = OnceLock::new();

fn issue_metrics() -> &'static Mutex<BTreeMap<IssueMetricKey, u64>> {
    ISSUE_METRICS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn record_issue_metric(metric: &str, stream: &IssueStream, outcome: &str, count: u64) {
    if count == 0 {
        return;
    }
    let key = (
        metric.to_string(),
        stream.provider.as_str().to_string(),
        format!("{}:{}", stream.bank_id, stream.identity()),
        outcome.to_string(),
    );
    *issue_metrics()
        .lock()
        .expect("issue metrics")
        .entry(key)
        .or_default() += count;
}

fn prometheus_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

type IssuePassKey = (String, String, String, String);
static ISSUE_PASS_METRICS: OnceLock<Mutex<BTreeMap<IssuePassKey, u64>>> = OnceLock::new();

fn issue_pass_metrics() -> &'static Mutex<BTreeMap<IssuePassKey, u64>> {
    ISSUE_PASS_METRICS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Record the pages already fetched by a delta attempt that will escalate to a
/// full pass, so the fallback does not hide the first request volume.
fn record_delta_attempt(stream: &IssueStream, stats: &IssuePollStats) {
    let requests_ok = stats
        .pages_requested
        .saturating_sub(stats.pages_not_modified) as u64;
    record_issue_metric(
        "engram_ingest_issue_requests_total",
        stream,
        "ok",
        requests_ok,
    );
    record_issue_metric("engram_ingest_issue_pages_total", stream, "ok", requests_ok);
    record_issue_metric(
        "engram_ingest_issue_pages_total",
        stream,
        "not_modified",
        stats.pages_not_modified as u64,
    );
    record_issue_metric(
        "engram_ingest_issue_comments_total",
        stream,
        "fetched",
        stats
            .comments_requested
            .saturating_sub(stats.comments_not_modified) as u64,
    );
    record_issue_metric(
        "engram_ingest_issue_comments_total",
        stream,
        "not_modified",
        stats.comments_not_modified as u64,
    );
}

/// Record a stream-level failure before/without a poll result (deferred retry,
/// missing credential). It uses the same AU-12 request counter family.
pub(crate) fn record_issue_failure(stream: &IssueStream, outcome: &str) {
    record_issue_metric("engram_ingest_issue_requests_total", stream, outcome, 1);
}

/// AU-12 evidence: record the selected mode and the item change classes for a
/// completed pass. `stream` is the stable stream identity.
pub fn record_issue_pass(
    stream: &IssueStream,
    mode: &str,
    created: u64,
    updated: u64,
    unchanged: u64,
) {
    let identity = format!("{}:{}", stream.bank_id, stream.identity());
    {
        let mut metrics = issue_pass_metrics().lock().expect("issue pass metrics");
        *metrics
            .entry((
                "engram_ingest_issue_poll_mode_total".to_string(),
                identity.clone(),
                mode.to_string(),
                String::new(),
            ))
            .or_default() += 1;
        for (change, count) in [
            ("created", created),
            ("updated", updated),
            ("unchanged", unchanged),
        ] {
            if count > 0 {
                *metrics
                    .entry((
                        "engram_ingest_issue_items_total".to_string(),
                        identity.clone(),
                        mode.to_string(),
                        change.to_string(),
                    ))
                    .or_default() += count;
            }
        }
    }
}

/// Render the issue provider counters required by the AU-12 audit evidence.
pub fn issue_prometheus_metrics() -> String {
    let counters = issue_metrics().lock().expect("issue metrics").clone();
    let mut output = String::from(
        "# HELP engram_ingest_issue_requests_total GitHub issue provider requests by outcome.\n\
         # TYPE engram_ingest_issue_requests_total counter\n\
         # HELP engram_ingest_issue_pages_total GitHub issue list pages by outcome.\n\
         # TYPE engram_ingest_issue_pages_total counter\n\
         # HELP engram_ingest_issue_comments_total GitHub comment page requests by outcome.\n\
         # TYPE engram_ingest_issue_comments_total counter\n",
    );
    for ((metric, provider, stream, outcome), count) in counters {
        output.push_str(&format!(
            "{metric}{{provider=\"{}\",stream=\"{}\",outcome=\"{}\"}} {count}\n",
            prometheus_label(&provider),
            prometheus_label(&stream),
            prometheus_label(&outcome)
        ));
    }
    let pass_counters = issue_pass_metrics()
        .lock()
        .expect("issue pass metrics")
        .clone();
    output.push_str(
        "# HELP engram_ingest_issue_poll_mode_total Issue passes by stream and mode.\n\
         # TYPE engram_ingest_issue_poll_mode_total counter\n\
         # HELP engram_ingest_issue_items_total Issue items by stream, mode and change.\n\
         # TYPE engram_ingest_issue_items_total counter\n",
    );
    for ((metric, stream, mode, change), count) in pass_counters {
        if metric == "engram_ingest_issue_poll_mode_total" {
            output.push_str(&format!(
                "{metric}{{stream=\"{}\",mode=\"{}\"}} {count}\n",
                prometheus_label(&stream),
                prometheus_label(&mode)
            ));
        } else {
            output.push_str(&format!(
                "{metric}{{stream=\"{}\",mode=\"{}\",change=\"{}\"}} {count}\n",
                prometheus_label(&stream),
                prometheus_label(&mode),
                prometheus_label(&change)
            ));
        }
    }
    output
}

#[derive(Debug, thiserror::Error)]
pub enum PollError {
    #[error("HTTP transport failed: {0}")]
    Transport(String),
    #[error("HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("rate limited; retry after {retry_after:?}")]
    RateLimited { retry_after: Option<Duration> },
    #[error("issue source returned more pages than the configured limit {0}")]
    Truncated(usize),
    #[error("invalid HTTP response: {0}")]
    Invalid(String),
    #[error("provider snapshot was unstable: {0}")]
    Unstable(String),
    #[error("poll cancelled by the caller")]
    Cancelled,
    /// An attempted operation (for example a delta that escalated to full)
    /// failed. The mode lets the caller record what it actually tried.
    #[error("{error}")]
    Attempted {
        mode: PollMode,
        error: Box<PollError>,
    },
    #[error(transparent)]
    Issue(#[from] IssueError),
}

impl PollError {
    pub fn attempted_mode(&self) -> Option<PollMode> {
        match self {
            Self::Attempted { mode, .. } => Some(*mode),
            _ => None,
        }
    }

    pub fn is_cancelled(&self) -> bool {
        match self {
            Self::Cancelled => true,
            Self::Attempted { error, .. } => error.is_cancelled(),
            _ => false,
        }
    }
}

impl PollError {
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Transport(_) | Self::RateLimited { .. } | Self::Unstable(_) => true,
            Self::Http { status, .. } => *status >= 500,
            Self::Attempted { error, .. } => error.is_transient(),
            _ => false,
        }
    }

    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::RateLimited { retry_after } => *retry_after,
            Self::Attempted { error, .. } => error.retry_after(),
            _ => None,
        }
    }

    fn from_status(status: u16, headers: &BTreeMap<String, String>, body: Vec<u8>) -> Self {
        let body_text = String::from_utf8_lossy(&body);
        let secondary_rate_limit = body_text.to_lowercase().contains("secondary rate limit");
        if status == 429 || status == 403 {
            let retry_after = headers
                .get("retry-after")
                .and_then(|value| value.parse::<u64>().ok())
                .map(Duration::from_secs);
            let reset_after = headers
                .get("x-ratelimit-reset")
                .and_then(|value| value.parse::<u64>().ok())
                .and_then(|reset| {
                    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
                    reset.checked_sub(now).map(Duration::from_secs)
                });
            let exhausted = headers
                .get("x-ratelimit-remaining")
                .is_some_and(|value| value == "0");
            let mut retry_after = match (retry_after, reset_after) {
                (Some(retry), Some(reset)) => Some(retry.max(reset)),
                (Some(retry), None) => Some(retry),
                (None, Some(reset)) => Some(reset),
                (None, None) => None,
            };
            if status == 403 && secondary_rate_limit && retry_after.is_none() {
                retry_after = Some(Duration::from_secs(60));
            }
            if status == 429 || exhausted || secondary_rate_limit || retry_after.is_some() {
                return Self::RateLimited { retry_after };
            }
        }
        Self::Http {
            status,
            body: body_text.chars().take(300).collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueProvider {
    GitHub,
    Jira,
    GitHubDiscussions,
    GitHubProjects,
}

impl IssueProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GitHub => "github",
            Self::Jira => "jira",
            Self::GitHubDiscussions => "github_discussions",
            Self::GitHubProjects => "github_projects",
        }
    }
}

/// One independently polled issue stream: a GitHub `(repo, item kind)` pair or a
/// Jira JQL stream. One stream maps to one `engram_ingest.sources` row so a
/// failed repo cannot delete another repo's documents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueStream {
    pub project: String,
    pub bank_id: String,
    pub provider: IssueProvider,
    pub source_kind: String,
    pub repo: Option<String>,
    pub github_kind: Option<GitHubKind>,
    pub github_organization: Option<String>,
    pub github_project_number: Option<u64>,
    pub jira_server: Option<String>,
    pub jira_email: Option<String>,
    pub jira_jql: Option<String>,
    /// Deferred Jira query file (read on every poll so edits apply without a
    /// restart, matching `_jql_from_provider` in the Python flow).
    pub jira_jql_file: Option<String>,
    pub jira_jql_template: Option<String>,
    pub jira_project: Option<String>,
    pub document_prefix: Option<String>,
    pub limit: usize,
    /// How stale a full snapshot may get before the next pass must be full
    /// again. Delta passes never change this interval.
    pub full_reconcile_interval_seconds: i64,
    pub chunk_size: usize,
    pub chunk_overlap: usize,
}

impl IssueStream {
    pub fn github(
        project: &str,
        bank_id: &str,
        repo: &str,
        kind: GitHubKind,
        document_prefix: Option<&str>,
        limit: usize,
    ) -> Self {
        Self {
            project: project.to_string(),
            bank_id: bank_id.to_string(),
            provider: IssueProvider::GitHub,
            source_kind: match kind {
                GitHubKind::Issue => "github_issue",
                GitHubKind::Pr => "github_pr",
            }
            .to_string(),
            repo: Some(repo.to_string()),
            github_kind: Some(kind),
            github_organization: None,
            github_project_number: None,
            jira_server: None,
            jira_email: None,
            jira_jql: None,
            jira_jql_file: None,
            jira_jql_template: None,
            jira_project: None,
            document_prefix: document_prefix.map(str::to_string),
            limit,
            full_reconcile_interval_seconds: DEFAULT_FULL_RECONCILE_INTERVAL_SECS,
            chunk_size: ISSUE_CHUNK_SIZE,
            chunk_overlap: ISSUE_CHUNK_OVERLAP,
        }
    }

    pub fn jira(
        project: &str,
        bank_id: &str,
        server: &str,
        email: &str,
        jql: &str,
        jira_project: &str,
        limit: usize,
    ) -> Self {
        Self {
            project: project.to_string(),
            bank_id: bank_id.to_string(),
            provider: IssueProvider::Jira,
            source_kind: "jira_issue".to_string(),
            repo: None,
            github_kind: None,
            github_organization: None,
            github_project_number: None,
            jira_server: Some(server.to_string()),
            jira_email: Some(email.to_string()),
            jira_jql: Some(jql.to_string()),
            jira_jql_file: None,
            jira_jql_template: None,
            jira_project: Some(jira_project.to_string()),
            document_prefix: None,
            limit,
            full_reconcile_interval_seconds: DEFAULT_FULL_RECONCILE_INTERVAL_SECS,
            chunk_size: ISSUE_CHUNK_SIZE,
            chunk_overlap: ISSUE_CHUNK_OVERLAP,
        }
    }

    pub fn with_document_prefix(mut self, prefix: Option<&str>) -> Self {
        self.document_prefix = prefix.map(str::to_string);
        self
    }

    pub fn github_discussions(
        project: &str,
        bank_id: &str,
        repo: &str,
        document_prefix: Option<&str>,
        limit: usize,
    ) -> Self {
        Self {
            project: project.to_string(),
            bank_id: bank_id.to_string(),
            provider: IssueProvider::GitHubDiscussions,
            source_kind: "github_discussion".to_string(),
            repo: Some(repo.to_string()),
            github_kind: None,
            github_organization: None,
            github_project_number: None,
            jira_server: None,
            jira_email: None,
            jira_jql: None,
            jira_jql_file: None,
            jira_jql_template: None,
            jira_project: None,
            document_prefix: document_prefix.map(str::to_string),
            limit,
            full_reconcile_interval_seconds: DEFAULT_FULL_RECONCILE_INTERVAL_SECS,
            chunk_size: ISSUE_CHUNK_SIZE,
            chunk_overlap: ISSUE_CHUNK_OVERLAP,
        }
    }

    pub fn github_project(
        project: &str,
        bank_id: &str,
        organization: &str,
        number: u64,
        document_prefix: Option<&str>,
    ) -> Self {
        Self {
            project: project.to_string(),
            bank_id: bank_id.to_string(),
            provider: IssueProvider::GitHubProjects,
            source_kind: "github_board".to_string(),
            repo: None,
            github_kind: None,
            github_organization: Some(organization.to_string()),
            github_project_number: Some(number),
            jira_server: None,
            jira_email: None,
            jira_jql: None,
            jira_jql_file: None,
            jira_jql_template: None,
            jira_project: None,
            document_prefix: document_prefix.map(str::to_string),
            limit: 0,
            full_reconcile_interval_seconds: DEFAULT_FULL_RECONCILE_INTERVAL_SECS,
            chunk_size: ISSUE_CHUNK_SIZE,
            chunk_overlap: ISSUE_CHUNK_OVERLAP,
        }
    }

    fn effective_prefix(&self) -> &str {
        match self.provider {
            IssueProvider::Jira => self
                .document_prefix
                .as_deref()
                .filter(|prefix| !prefix.is_empty())
                .unwrap_or("jira"),
            IssueProvider::GitHubProjects => self
                .document_prefix
                .as_deref()
                .filter(|prefix| !prefix.is_empty())
                .unwrap_or("board"),
            IssueProvider::GitHub | IssueProvider::GitHubDiscussions => self
                .document_prefix
                .as_deref()
                .filter(|prefix| !prefix.is_empty())
                .unwrap_or(""),
        }
    }

    pub fn identity(&self) -> String {
        let config = match self.provider {
            IssueProvider::GitHub => json!({
                "provider": "github",
                "repo": self.repo.as_deref().unwrap_or("").to_lowercase(),
                "kind": self.github_kind.map(GitHubKind::as_str).unwrap_or("issue"),
                "prefix": self.effective_prefix(),
            }),
            IssueProvider::Jira => json!({
                "provider": "jira",
                "server": self
                    .jira_server
                    .as_deref()
                    .unwrap_or("")
                    .trim_end_matches('/')
                    .to_lowercase(),
                "jql": self.jira_jql.as_deref().unwrap_or(""),
                "jql_file": self.jira_jql_file.as_deref().unwrap_or(""),
                "jql_template": self.jira_jql_template.as_deref().unwrap_or(""),
                "project": self.jira_project.as_deref().unwrap_or(""),
                "prefix": self.effective_prefix(),
            }),
            IssueProvider::GitHubDiscussions => json!({
                "provider": "github_discussion",
                "repo": self.repo.as_deref().unwrap_or("").to_lowercase(),
                "prefix": self.effective_prefix(),
            }),
            IssueProvider::GitHubProjects => json!({
                "provider": "github_board",
                "organization": self
                    .github_organization
                    .as_deref()
                    .unwrap_or("")
                    .to_lowercase(),
                "number": self.github_project_number,
                "prefix": self.effective_prefix(),
            }),
        };
        let digest = ContentHash::of(&serde_json::to_vec(&config).unwrap_or_default());
        let short = digest.to_string();
        let short = short.get(..16).unwrap_or(&short);
        match self.provider {
            IssueProvider::GitHub => format!(
                "github:{}:{}:{short}",
                self.repo.as_deref().unwrap_or("").to_lowercase(),
                self.github_kind.map(GitHubKind::as_str).unwrap_or("issue")
            ),
            IssueProvider::Jira => format!(
                "jira:{}:{}:{short}",
                self.jira_server
                    .as_deref()
                    .unwrap_or("")
                    .trim_end_matches('/')
                    .to_lowercase(),
                self.jira_project.as_deref().unwrap_or("")
            ),
            IssueProvider::GitHubDiscussions => format!(
                "github_discussion:{}:{short}",
                self.repo.as_deref().unwrap_or("").to_lowercase()
            ),
            IssueProvider::GitHubProjects => format!(
                "github_board:{}:{}:{short}",
                self.github_organization
                    .as_deref()
                    .unwrap_or("")
                    .to_lowercase(),
                self.github_project_number.unwrap_or(0)
            ),
        }
    }

    pub fn source_record(&self) -> SourceRecord {
        let identity = self.identity();
        SourceRecord::issue(
            &self.project,
            &identity,
            &identity,
            &self.bank_id,
            &self.source_kind,
        )
    }

    fn validate(&self) -> Result<(), PollError> {
        if self.provider != IssueProvider::GitHubProjects && self.limit == 0 {
            return Err(PollError::Invalid("issue limit must be positive".into()));
        }
        match self.provider {
            IssueProvider::GitHub => {
                if self.repo.as_deref().unwrap_or("").is_empty() {
                    return Err(PollError::Invalid("GitHub stream needs a repo".into()));
                }
                if self.github_kind.is_none() {
                    return Err(PollError::Invalid("GitHub stream needs a kind".into()));
                }
            }
            IssueProvider::GitHubDiscussions => {
                let repo = self.repo.as_deref().unwrap_or("");
                if repo
                    .split_once('/')
                    .filter(|(owner, name)| !owner.is_empty() && !name.is_empty())
                    .is_none()
                {
                    return Err(PollError::Invalid(
                        "GitHub discussion stream needs owner/name".into(),
                    ));
                }
            }
            IssueProvider::GitHubProjects => {
                if self.github_organization.as_deref().unwrap_or("").is_empty() {
                    return Err(PollError::Invalid(
                        "GitHub project stream needs an organization".into(),
                    ));
                }
                if self.github_project_number.unwrap_or(0) == 0 {
                    return Err(PollError::Invalid(
                        "GitHub project stream needs a project number".into(),
                    ));
                }
            }
            IssueProvider::Jira => {
                for (name, value) in [
                    ("server", self.jira_server.as_deref()),
                    ("email", self.jira_email.as_deref()),
                    ("project", self.jira_project.as_deref()),
                ] {
                    if value.unwrap_or("").is_empty() {
                        return Err(PollError::Invalid(format!("Jira stream needs {name}")));
                    }
                }
                let has_jql = self
                    .jira_jql
                    .as_deref()
                    .is_some_and(|value| !value.trim().is_empty());
                let has_file = self
                    .jira_jql_file
                    .as_deref()
                    .is_some_and(|value| !value.trim().is_empty());
                if !has_jql && !has_file {
                    return Err(PollError::Invalid(
                        "Jira stream needs jql or jql_file".into(),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Reject stream sets that would share Hindsight document ids in one bank.
///
/// GitHub ids include the short repo and kind, so one prefix can serve several
/// repositories. Jira ids are `{prefix}-{key}` and a JQL cannot be proven
/// disjoint, so two Jira streams in the same bank must use different prefixes.
pub fn validate_bank_streams(streams: &[IssueStream]) -> Result<(), PollError> {
    let mut identities: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut jira_prefixes: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut discussion_scopes: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
    let mut board_scopes: BTreeMap<String, BTreeSet<(String, u64)>> = BTreeMap::new();
    let mut repo_short_names: BTreeMap<(String, String), String> = BTreeMap::new();
    for stream in streams {
        stream.validate()?;
        if matches!(
            stream.provider,
            IssueProvider::GitHub | IssueProvider::GitHubDiscussions
        ) {
            if let Some(repo) = stream.repo.as_deref().filter(|repo| !repo.is_empty()) {
                let short = short_repo(repo).to_ascii_lowercase();
                let key = (stream.bank_id.clone(), short.clone());
                if let Some(existing) = repo_short_names.insert(key, repo.to_string()) {
                    if !existing.eq_ignore_ascii_case(repo) {
                        return Err(PollError::Invalid(format!(
                            "repositories {existing:?} and {repo:?} in bank {} both shorten to                              {short:?}; their document ids would collide",
                            stream.bank_id
                        )));
                    }
                }
            }
        }
        if !identities
            .entry(stream.bank_id.clone())
            .or_default()
            .insert(stream.identity())
        {
            return Err(PollError::Invalid(format!(
                "duplicate issue stream identity in bank {}",
                stream.bank_id
            )));
        }
        if stream.provider == IssueProvider::Jira
            && !jira_prefixes
                .entry(stream.bank_id.clone())
                .or_default()
                .insert(stream.effective_prefix().to_string())
        {
            return Err(PollError::Invalid(format!(
                "two Jira streams in bank {} share the document prefix {:?}",
                stream.bank_id,
                stream.effective_prefix()
            )));
        }
        if stream.provider == IssueProvider::GitHubDiscussions {
            let scope = (
                stream.effective_prefix().to_string(),
                short_repo(stream.repo.as_deref().unwrap_or("")),
            );
            if !discussion_scopes
                .entry(stream.bank_id.clone())
                .or_default()
                .insert(scope.clone())
            {
                return Err(PollError::Invalid(format!(
                    "two discussion streams in bank {} share prefix {:?} and repo {:?}",
                    stream.bank_id, scope.0, scope.1
                )));
            }
        }
        if stream.provider == IssueProvider::GitHubProjects {
            let scope = (
                stream.effective_prefix().to_string(),
                stream.github_project_number.unwrap_or(0),
            );
            if !board_scopes
                .entry(stream.bank_id.clone())
                .or_default()
                .insert(scope.clone())
            {
                return Err(PollError::Invalid(format!(
                    "two board streams in bank {} share prefix {:?} and number {}",
                    stream.bank_id, scope.0, scope.1
                )));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IssuePollStats {
    pub mode: &'static str,
    pub pages_requested: usize,
    pub pages_not_modified: usize,
    pub comments_requested: usize,
    pub comments_not_modified: usize,
    pub comments_gone: usize,
    pub items_changed: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IssueSnapshot {
    pub plans: Vec<IssuePlan>,
    pub page_count: usize,
    pub item_count: usize,
    pub etag: Option<String>,
    pub last_updated: Option<String>,
    /// False when a multi-page page sequence could not be proven stable; the
    /// snapshot may still retain changed issues but must not delete absent ones.
    pub deletions_allowed: bool,
    /// Full-pass list ETags keyed by the absolute page URL. Empty disables
    /// conditional replay.
    pub page_etags: BTreeMap<String, String>,
    /// Per-item comment rows written or refreshed by this complete snapshot.
    /// Reused rows are named by `comment_row_keys` instead of being rewritten.
    pub comment_rows: Vec<IssueCommentRow>,
    /// Item keys whose comment inventory must survive this snapshot. Rows not
    /// in this set are pruned.
    pub comment_row_keys: BTreeSet<String>,
    pub stats: IssuePollStats,
    pub mode: PollMode,
    /// `stream.limit` observed by this pass. A later mismatch forces a full pass.
    pub effective_limit: i32,
    /// Matched items fetched by a delta; always 0 for a full pass.
    pub delta_item_count: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssuePollOutcome {
    NotModified(IssuePollStats),
    Snapshot(IssueSnapshot),
}

impl IssueSnapshot {
    pub fn scan(&self) -> Vec<ScannedFile> {
        self.plans
            .iter()
            .map(|plan| ScannedFile {
                relative_path: plan.relative_path.clone(),
                content_sha256: plan.snapshot_sha256,
                size_bytes: plan.size_bytes,
                calls: plan.calls.clone(),
            })
            .collect()
    }

    pub fn reconciliation(&self, manifest: &crate::ledger::Manifest) -> Reconciliation {
        reconcile_with_removed_policy(
            manifest,
            &self.scan(),
            ISSUE_LAYOUT_VERSION,
            DeleteReason::IssueRemoved,
            self.deletions_allowed,
        )
    }
}

pub fn poll_issue_stream(
    transport: &dyn HttpTransport,
    token: &str,
    stream: &IssueStream,
    cursor: Option<&IssueCursor>,
) -> Result<IssuePollOutcome, PollError> {
    poll_issue_stream_with_cancel(transport, token, stream, cursor, &|| false)
}

/// Cancellable poll entrypoint. `cancel` is checked before every provider
/// request and before a snapshot is returned; a cancelled poll never yields a
/// partial snapshot.
pub fn poll_issue_stream_with_cancel(
    transport: &dyn HttpTransport,
    token: &str,
    stream: &IssueStream,
    cursor: Option<&IssueCursor>,
    cancel: &dyn Fn() -> bool,
) -> Result<IssuePollOutcome, PollError> {
    poll_issue_stream_with_state_at(
        transport,
        token,
        DEFAULT_GITHUB_API,
        stream,
        cursor,
        &[],
        Utc::now(),
        cancel,
    )
}

/// Delta-aware stream poll with persisted comment rows and an explicit clock.
#[allow(clippy::too_many_arguments)]
pub(crate) fn poll_issue_stream_with_state_at(
    transport: &dyn HttpTransport,
    token: &str,
    api_base: &str,
    stream: &IssueStream,
    cursor: Option<&IssueCursor>,
    comment_rows: &[IssueCommentRow],
    now: DateTime<Utc>,
    cancel: &dyn Fn() -> bool,
) -> Result<IssuePollOutcome, PollError> {
    check_cancel(cancel)?;
    stream.validate()?;
    let outcome = match stream.provider {
        IssueProvider::GitHub => poll_github_with_state_at(
            transport,
            token,
            api_base,
            stream,
            cursor,
            comment_rows,
            now,
            cancel,
        ),
        IssueProvider::Jira => poll_jira_with_cancel(transport, token, stream, cursor, cancel),
        IssueProvider::GitHubDiscussions => {
            poll_discussions_with_cancel(transport, token, stream, cursor, cancel)
        }
        IssueProvider::GitHubProjects => poll_board_with_cancel(transport, token, stream, cancel),
    }?;
    check_cancel(cancel)?;
    Ok(outcome)
}

/// Public delta-aware entrypoint for tests and embedders without ledger rows.
pub fn poll_issue_stream_with_cancel_at(
    transport: &dyn HttpTransport,
    token: &str,
    stream: &IssueStream,
    cursor: Option<&IssueCursor>,
    cancel: &dyn Fn() -> bool,
    now: DateTime<Utc>,
) -> Result<IssuePollOutcome, PollError> {
    poll_issue_stream_with_state_at(
        transport,
        token,
        DEFAULT_GITHUB_API,
        stream,
        cursor,
        &[],
        now,
        cancel,
    )
}

fn check_cancel(cancel: &dyn Fn() -> bool) -> Result<(), PollError> {
    if cancel() {
        Err(PollError::Cancelled)
    } else {
        Ok(())
    }
}

pub fn poll_github(
    transport: &dyn HttpTransport,
    token: &str,
    api_base: &str,
    stream: &IssueStream,
    cursor: Option<&IssueCursor>,
) -> Result<IssuePollOutcome, PollError> {
    poll_github_with_cancel(transport, token, api_base, stream, cursor, &|| false)
}

pub fn poll_github_with_cancel(
    transport: &dyn HttpTransport,
    token: &str,
    api_base: &str,
    stream: &IssueStream,
    cursor: Option<&IssueCursor>,
    cancel: &dyn Fn() -> bool,
) -> Result<IssuePollOutcome, PollError> {
    poll_github_with_state_at(
        transport,
        token,
        api_base,
        stream,
        cursor,
        &[],
        Utc::now(),
        cancel,
    )
}

/// GitHub poll with the caller's persisted comment inventory. Existing callers
/// that do not have a ledger use [`poll_github_with_cancel`].
pub fn poll_github_with_comments(
    transport: &dyn HttpTransport,
    token: &str,
    api_base: &str,
    stream: &IssueStream,
    cursor: Option<&IssueCursor>,
    comment_rows: &[IssueCommentRow],
    cancel: &dyn Fn() -> bool,
) -> Result<IssuePollOutcome, PollError> {
    poll_github_with_state_at(
        transport,
        token,
        api_base,
        stream,
        cursor,
        comment_rows,
        Utc::now(),
        cancel,
    )
}

/// Delta-aware GitHub poll with an explicit clock. Tests use this to make the
/// full-reconcile interval and the future-watermark guard deterministic.
pub fn poll_github_with_cancel_at(
    transport: &dyn HttpTransport,
    token: &str,
    api_base: &str,
    stream: &IssueStream,
    cursor: Option<&IssueCursor>,
    cancel: &dyn Fn() -> bool,
    now: DateTime<Utc>,
) -> Result<IssuePollOutcome, PollError> {
    poll_github_with_state_at(transport, token, api_base, stream, cursor, &[], now, cancel)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn poll_github_with_state_at(
    transport: &dyn HttpTransport,
    token: &str,
    api_base: &str,
    stream: &IssueStream,
    cursor: Option<&IssueCursor>,
    comment_rows: &[IssueCommentRow],
    now: DateTime<Utc>,
    cancel: &dyn Fn() -> bool,
) -> Result<IssuePollOutcome, PollError> {
    let decision = github_poll_decision(stream, cursor, now);
    match decision.mode {
        PollMode::Delta => {
            let cursor = cursor.expect("delta mode requires a cursor with a watermark");
            poll_github_delta(
                transport,
                token,
                api_base,
                stream,
                cursor,
                comment_rows,
                now,
                decision,
                cancel,
            )
        }
        PollMode::Full => {
            let mut outcome = poll_github_with_state(
                transport,
                token,
                api_base,
                stream,
                cursor,
                comment_rows,
                decision.allow_page_etags,
                now,
                cancel,
            )?;
            if let IssuePollOutcome::Snapshot(snapshot) = &mut outcome {
                snapshot.mode = PollMode::Full;
                snapshot.last_updated = merge_watermark(
                    cursor,
                    // An unstable multi-page walk cannot prove it saw every
                    // changed item, so never advance the watermark over it.
                    snapshot
                        .deletions_allowed
                        .then_some(snapshot.last_updated.as_deref())
                        .flatten()
                        .and_then(parse_timestamp),
                    decision.invalidate_watermark,
                    now,
                );
            }
            Ok(outcome)
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn poll_github_with_state(
    transport: &dyn HttpTransport,
    token: &str,
    api_base: &str,
    stream: &IssueStream,
    cursor: Option<&IssueCursor>,
    comment_rows: &[IssueCommentRow],
    allow_page_etags: bool,
    now: DateTime<Utc>,
    cancel: &dyn Fn() -> bool,
) -> Result<IssuePollOutcome, PollError> {
    let repo = stream
        .repo
        .as_deref()
        .ok_or_else(|| PollError::Invalid("GitHub stream needs a repo".into()))?;
    let kind = stream
        .github_kind
        .ok_or_else(|| PollError::Invalid("GitHub stream needs a kind".into()))?;
    let headers = github_headers(token);
    let is_pr_stream = kind == GitHubKind::Pr;
    let fingerprint = stream_fingerprint(stream);
    let per_page = GITHUB_PAGE_SIZE.min(stream.limit.max(1));
    let endpoint = if is_pr_stream { "pulls" } else { "issues" };
    let initial_url = format!(
        "{}/repos/{repo}/{endpoint}?state=all&per_page={per_page}&sort=created&direction=desc",
        api_base.trim_end_matches('/')
    );
    let mut stats = IssuePollStats {
        // Full passes stay full even when a forced pass disables page ETags.
        mode: "full",
        ..IssuePollStats::default()
    };

    // Full passes only: replay the stored URL set with each page's own ETag.
    // An empty or unusable map always falls through to an unconditional build.
    if allow_page_etags {
        if let Some(pages) = cursor
            .filter(|cursor| cursor.fingerprint.as_deref() == Some(fingerprint.as_str()))
            .map(|cursor| &cursor.page_etags)
            .filter(|pages| !pages.is_empty())
        {
            let usable = pages
                .keys()
                .all(|url| github_list_page_url(url, api_base, repo, endpoint, per_page));
            if usable {
                let mut all_not_modified = true;
                for (url, etag) in pages {
                    check_cancel(cancel)?;
                    stats.pages_requested += 1;
                    let mut request_headers = headers.clone();
                    request_headers.push(("If-None-Match", etag.clone()));
                    let response = transport.get(url, &request_headers)?;
                    match response.status {
                        304 => stats.pages_not_modified += 1,
                        200 | 404 | 410 => {
                            all_not_modified = false;
                            break;
                        }
                        status => {
                            return Err(PollError::from_status(
                                status,
                                &response.headers,
                                response.body,
                            ))
                        }
                    }
                }
                if all_not_modified {
                    check_cancel(cancel)?;
                    record_issue_metric(
                        "engram_ingest_issue_requests_total",
                        stream,
                        "not_modified",
                        stats.pages_not_modified as u64,
                    );
                    record_issue_metric(
                        "engram_ingest_issue_pages_total",
                        stream,
                        "not_modified",
                        stats.pages_not_modified as u64,
                    );
                    return Ok(IssuePollOutcome::NotModified(stats));
                }
            }
        }
    }

    let mut url = initial_url.clone();
    let mut visited = BTreeSet::from([initial_url.clone()]);
    let mut items: Vec<Value> = Vec::new();
    let mut page_count = 0usize;
    let mut matched_count = 0usize;
    let mut first_etag: Option<String> = None;
    let mut last_updated: Option<String> = None;
    let mut page_etags: BTreeMap<String, String> = BTreeMap::new();
    let mut every_page_had_etag = true;

    loop {
        check_cancel(cancel)?;
        page_count += 1;
        if page_count > MAX_PAGES {
            return Err(PollError::Truncated(stream.limit));
        }
        stats.pages_requested += 1;
        let response = transport.get(&url, &headers)?;
        if response.status != 200 {
            return Err(PollError::from_status(
                response.status,
                &response.headers,
                response.body,
            ));
        }
        match response.header("etag").map(str::to_string) {
            Some(etag) => {
                page_etags.insert(url.clone(), etag.clone());
                if page_count == 1 {
                    first_etag = Some(etag);
                }
            }
            None => every_page_had_etag = false,
        }
        let page: Vec<Value> = serde_json::from_slice(&response.body)
            .map_err(|error| PollError::Invalid(error.to_string()))?;
        for item in &page {
            if is_pr_stream || item.get("pull_request").is_none() {
                match item
                    .get("updated_at")
                    .and_then(Value::as_str)
                    .and_then(parse_timestamp)
                {
                    Some(updated) if updated <= now + watermark_skew() => {
                        let observed = last_updated
                            .as_deref()
                            .and_then(parse_timestamp)
                            .map_or(updated, |current| current.max(updated));
                        last_updated = Some(format_timestamp(observed));
                    }
                    Some(_) => {}
                    None => {}
                }
                matched_count += 1;
                if matched_count > stream.limit {
                    return Err(PollError::Truncated(stream.limit));
                }
            }
        }
        items.extend(page);
        let next = response.header("link").and_then(next_link);
        let Some(next) = next else {
            break;
        };
        url = canonical_page_link(
            &next,
            api_base,
            repo,
            endpoint,
            per_page,
            PageLink::List,
            &mut visited,
        )?;
    }

    // Never cache a partial page inventory.
    if !every_page_had_etag || page_etags.len() != page_count {
        page_etags.clear();
    }

    // Offset-based pages have no snapshot token. Run a second full pass and
    // require the ordered issue identities to match before deleting absent
    // issues; a shift between pages makes the two passes disagree. Membership
    // (numbers) proves absence deletes; versions (number, updated_at) also gate
    // the watermark so an edit seen only by the verification walk cannot be
    // excluded by a later cutoff.
    let (deletions_allowed, versions_stable) = if page_count <= 1 {
        (true, true)
    } else {
        let first_versions = github_identity_versions(&items, is_pr_stream);
        match fetch_github_identities(
            transport,
            &initial_url,
            &headers,
            api_base,
            repo,
            is_pr_stream,
            stream.limit,
            per_page,
            &mut stats,
            cancel,
        ) {
            Ok(second_versions) => {
                let first_numbers: Vec<u64> =
                    first_versions.iter().map(|(number, _)| *number).collect();
                let second_numbers: Vec<u64> =
                    second_versions.iter().map(|(number, _)| *number).collect();
                let membership_stable = first_numbers == second_numbers;
                (membership_stable, first_versions == second_versions)
            }
            Err(PollError::Truncated(_)) => (false, false),
            Err(error) => return Err(error),
        }
    };
    // A shifted or truncated identity pass proves the list was not stable. A
    // cached 304 replay for that list could suppress the repair pass forever,
    // so never persist an inventory unless this snapshot is stable. A
    // version-only change must also clear it: the first walk may be older than
    // the list's current state.
    if !deletions_allowed || !versions_stable {
        page_etags.clear();
    }

    let (plans, comment_rows_out, comment_row_keys) = plan_github_items(
        transport,
        api_base,
        &headers,
        repo,
        stream,
        kind,
        is_pr_stream,
        &fingerprint,
        &items,
        comment_rows,
        false,
        &mut stats,
        cancel,
    )?;

    // A delta-mode pass must not seed a cache that a later full pass could
    // replay as an all-304 no-op. Comment-page 404s are handled by rewriting
    // that item's row with no page ETags, so the sweep retries it.
    if !allow_page_etags {
        page_etags.clear();
    }
    stats.items_changed = plans.len();
    record_issue_metric(
        "engram_ingest_issue_comments_total",
        stream,
        "gone",
        stats.comments_gone as u64,
    );
    let requests_ok = stats
        .pages_requested
        .saturating_sub(stats.pages_not_modified) as u64;
    record_issue_metric(
        "engram_ingest_issue_requests_total",
        stream,
        "ok",
        requests_ok,
    );
    record_issue_metric(
        "engram_ingest_issue_requests_total",
        stream,
        "not_modified",
        stats.pages_not_modified as u64,
    );
    record_issue_metric("engram_ingest_issue_pages_total", stream, "ok", requests_ok);
    record_issue_metric(
        "engram_ingest_issue_pages_total",
        stream,
        "not_modified",
        stats.pages_not_modified as u64,
    );
    record_issue_metric(
        "engram_ingest_issue_comments_total",
        stream,
        "fetched",
        stats
            .comments_requested
            .saturating_sub(stats.comments_not_modified) as u64,
    );
    record_issue_metric(
        "engram_ingest_issue_comments_total",
        stream,
        "not_modified",
        stats.comments_not_modified as u64,
    );
    check_cancel(cancel)?;
    Ok(IssuePollOutcome::Snapshot(IssueSnapshot {
        plans,
        page_count,
        item_count: matched_count,
        etag: if page_count == 1 { first_etag } else { None },
        // A version-unstable walk never advances the watermark; the full arm's
        // merge keeps the prior value so the next delta repairs the edit.
        last_updated: if versions_stable { last_updated } else { None },
        deletions_allowed,
        page_etags,
        comment_rows: comment_rows_out,
        comment_row_keys,
        stats,
        mode: PollMode::Full,
        effective_limit: i32::try_from(stream.limit).unwrap_or(i32::MAX),
        delta_item_count: 0,
    }))
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn plan_github_items(
    transport: &dyn HttpTransport,
    api_base: &str,
    headers: &[(&str, String)],
    repo: &str,
    stream: &IssueStream,
    kind: GitHubKind,
    is_pr_stream: bool,
    fingerprint: &str,
    items: &[Value],
    comment_rows: &[IssueCommentRow],
    force_comments: bool,
    stats: &mut IssuePollStats,
    cancel: &dyn Fn() -> bool,
) -> Result<(Vec<IssuePlan>, Vec<IssueCommentRow>, BTreeSet<String>), PollError> {
    let comments_url = format!("{}/repos/{repo}/issues", api_base.trim_end_matches('/'));
    let mut plans = Vec::new();
    let mut comment_rows_out = Vec::new();
    let mut comment_row_keys = BTreeSet::new();
    let comment_rows_by_key: BTreeMap<(&str, &str), &IssueCommentRow> = comment_rows
        .iter()
        .map(|row| ((row.item_key.as_str(), row.fingerprint.as_str()), row))
        .collect();
    let comment_rows_by_item: BTreeMap<&str, &IssueCommentRow> = comment_rows
        .iter()
        .map(|row| (row.item_key.as_str(), row))
        .collect();
    for item in items.iter() {
        check_cancel(cancel)?;
        let is_pr = is_pr_stream || item.get("pull_request").is_some();
        if (kind == GitHubKind::Pr) != is_pr {
            continue;
        }
        let number = item
            .get("number")
            .and_then(Value::as_u64)
            .ok_or_else(|| PollError::Invalid("issue without number".into()))?;
        let item_kind = if is_pr {
            GitHubKind::Pr
        } else {
            GitHubKind::Issue
        };
        let item_key = format!("{}:{number}", item_kind.as_str());
        // `/pulls` has no comment count; `/issues` exposes it for issues.
        let item_comment_count = if is_pr {
            None
        } else {
            item.get("comments")
                .and_then(Value::as_u64)
                .map(|count| count as i32)
        };
        let should_fetch_comments = force_comments || is_pr || item_comment_count.unwrap_or(0) > 0;
        let comments = if !should_fetch_comments {
            Vec::new()
        } else {
            let row = comment_rows_by_key
                .get(&(item_key.as_str(), fingerprint))
                .copied();
            match github_comments_conditional(
                transport,
                api_base,
                headers,
                &comments_url,
                repo,
                number,
                row,
                item_comment_count,
                stats,
                cancel,
            )? {
                CommentFetch::Reused(payload) => {
                    comment_row_keys.insert(item_key);
                    payload
                }
                CommentFetch::Fetched {
                    comments,
                    page_etags,
                    comment_count,
                } => {
                    comment_row_keys.insert(item_key.clone());
                    comment_rows_out.push(IssueCommentRow {
                        item_key,
                        fingerprint: fingerprint.to_string(),
                        page_etags,
                        payload: comments.clone(),
                        comment_count,
                    });
                    comments
                }
                CommentFetch::Gone => {
                    // A gone comment page must not fail the stream or delete the
                    // item. Keep the previous payload when available, prune the
                    // invalid row, and force the next pass to rebuild instead of
                    // 304-ing the list cache and never repairing the item.
                    eprintln!(
                        "engram-ingest: {repo}#{number}: comment state gone; keeping cached \
                         comments, forcing a sweep retry"
                    );
                    stats.comments_gone += 1;
                    let previous =
                        row.or_else(|| comment_rows_by_item.get(item_key.as_str()).copied());
                    if let Some(previous) = previous {
                        comment_row_keys.insert(item_key.clone());
                        comment_rows_out.push(IssueCommentRow {
                            item_key: item_key.clone(),
                            fingerprint: fingerprint.to_string(),
                            page_etags: BTreeMap::new(),
                            payload: previous.payload.clone(),
                            comment_count: if is_pr {
                                None
                            } else {
                                item_comment_count.or(previous.comment_count)
                            },
                        });
                        previous.payload.clone()
                    } else {
                        Vec::new()
                    }
                }
            }
        };
        let issue = GitHubIssue::from_rest(item, item_kind, &comments)?;
        plans.push(plan_github_issue(
            &issue,
            repo,
            stream.document_prefix.as_deref(),
            stream.chunk_size,
            stream.chunk_overlap,
        )?);
    }
    Ok((plans, comment_rows_out, comment_row_keys))
}

// --- delta polling (issue #324) -------------------------------------------

fn watermark_skew() -> chrono::Duration {
    chrono::Duration::seconds(WATERMARK_SKEW_SECS)
}

fn stream_limit_i32(stream: &IssueStream) -> i32 {
    i32::try_from(stream.limit).unwrap_or(i32::MAX)
}

fn parse_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|value| value.with_timezone(&Utc))
}

fn format_timestamp(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GithubPollDecision {
    pub mode: PollMode,
    pub allow_page_etags: bool,
    pub invalidate_watermark: bool,
}

/// Decide full vs delta for a GitHub stream from the stored cursor. Every
/// uncertain cursor state escalates to `full`; other providers always take a
/// full snapshot. A forced/invalidated full disables page-ETag replay so the
/// reconcile always sees a body.
pub(crate) fn github_poll_decision(
    stream: &IssueStream,
    cursor: Option<&IssueCursor>,
    now: DateTime<Utc>,
) -> GithubPollDecision {
    if stream.provider != IssueProvider::GitHub {
        // Jira, discussions and boards only take full snapshots. The decision
        // is still consulted for error bookkeeping, so keep its mode truthful.
        return GithubPollDecision {
            mode: PollMode::Full,
            allow_page_etags: true,
            invalidate_watermark: false,
        };
    }
    let Some(cursor) = cursor else {
        return GithubPollDecision {
            mode: PollMode::Full,
            allow_page_etags: true,
            invalidate_watermark: false,
        };
    };
    let mut force_full = false;
    let mut allow_page_etags = true;
    let mut invalidate_watermark = false;
    if cursor.last_full_scan_at.is_none() {
        // The post-upgrade bootstrap must fetch bodies: an all-304 replay would
        // mark the full pass complete without reconciling the list or comments.
        force_full = true;
        allow_page_etags = false;
    }
    let fingerprint = stream_fingerprint(stream);
    if cursor.fingerprint.as_deref() != Some(fingerprint.as_str()) {
        force_full = true;
        allow_page_etags = false;
        invalidate_watermark = true;
    }
    if let Some(previous_limit) = cursor.effective_limit {
        if previous_limit != stream_limit_i32(stream) {
            force_full = true;
            allow_page_etags = false;
            invalidate_watermark = true;
        }
    } else {
        // Not yet observed (first pass after the 0012 upgrade): fetch bodies.
        force_full = true;
        allow_page_etags = false;
    }
    if let Some(last_full) = cursor.last_full_scan_at {
        let elapsed = now.signed_duration_since(last_full).num_seconds();
        if elapsed < 0 || elapsed >= stream.full_reconcile_interval_seconds {
            force_full = true;
        }
    }
    match cursor.last_updated.as_deref() {
        None => force_full = true,
        Some(raw) => match DateTime::parse_from_rfc3339(raw) {
            Ok(value) if value.with_timezone(&Utc) <= now + watermark_skew() => {}
            _ => {
                // SI-10: a malformed watermark, or one more than the 60s clock
                // skew in the future, cannot bound a delta.
                force_full = true;
                allow_page_etags = false;
                invalidate_watermark = true;
            }
        },
    }
    if cursor.status == "error" && cursor.poll_mode == PollMode::Full.as_str() {
        // Retry the full operation that failed (for example a delta that
        // escalated). The interval full is not starved because a successful
        // retry clears the error status.
        force_full = true;
        allow_page_etags = false;
    }
    GithubPollDecision {
        mode: if force_full {
            PollMode::Full
        } else {
            PollMode::Delta
        },
        allow_page_etags: allow_page_etags && force_full,
        invalidate_watermark,
    }
}

/// Merge the stored watermark with the max timestamp this pass observed.
/// A full pass that invalidated the old watermark starts from the observation
/// instead. A future provider value never advances the watermark (SI-10).
fn merge_watermark(
    cursor: Option<&IssueCursor>,
    observed: Option<DateTime<Utc>>,
    invalidate_watermark: bool,
    now: DateTime<Utc>,
) -> Option<String> {
    let previous = (!invalidate_watermark)
        .then(|| cursor.and_then(|cursor| cursor.last_updated.as_deref()))
        .flatten()
        .and_then(parse_timestamp)
        .filter(|value| *value <= now + watermark_skew());
    let observed = observed.filter(|value| *value <= now + watermark_skew());
    match (previous, observed) {
        (Some(previous), Some(observed)) => Some(format_timestamp(previous.max(observed))),
        (Some(previous), None) => Some(format_timestamp(previous)),
        (None, Some(observed)) => Some(format_timestamp(observed)),
        (None, None) => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn poll_github_delta(
    transport: &dyn HttpTransport,
    token: &str,
    api_base: &str,
    stream: &IssueStream,
    cursor: &IssueCursor,
    comment_rows: &[IssueCommentRow],
    now: DateTime<Utc>,
    _decision: GithubPollDecision,
    cancel: &dyn Fn() -> bool,
) -> Result<IssuePollOutcome, PollError> {
    let repo = stream
        .repo
        .as_deref()
        .ok_or_else(|| PollError::Invalid("GitHub stream needs a repo".into()))?;
    let kind = stream
        .github_kind
        .ok_or_else(|| PollError::Invalid("GitHub stream needs a kind".into()))?;
    let Some(watermark) = cursor.last_updated.as_deref().and_then(parse_timestamp) else {
        return escalate_delta_to_full(
            transport,
            token,
            api_base,
            stream,
            cursor,
            comment_rows,
            now,
            cancel,
        );
    };
    let cutoff = watermark - watermark_skew();
    let headers = github_headers(token);
    let is_pr_stream = kind == GitHubKind::Pr;
    let per_page = GITHUB_PAGE_SIZE.min(stream.limit.max(1));
    let endpoint = if is_pr_stream { "pulls" } else { "issues" };
    let mut url = format!(
        "{}/repos/{repo}/{endpoint}?state=all&per_page={per_page}&sort=updated&direction=desc",
        api_base.trim_end_matches('/')
    );
    if !is_pr_stream {
        url.push_str("&since=");
        url.push_str(&format_timestamp(cutoff));
    }
    let initial_url = url.clone();
    let mut visited = BTreeSet::from([url.clone()]);
    let mut items: Vec<Value> = Vec::new();
    let mut page_count = 0usize;
    let mut matched_count = 0usize;
    let mut observed: Option<DateTime<Utc>> = None;
    let mut stats = IssuePollStats {
        mode: "delta",
        ..IssuePollStats::default()
    };

    loop {
        check_cancel(cancel)?;
        page_count += 1;
        if page_count > MAX_PAGES {
            record_delta_attempt(stream, &stats);
            return escalate_delta_to_full(
                transport,
                token,
                api_base,
                stream,
                cursor,
                comment_rows,
                now,
                cancel,
            );
        }
        stats.pages_requested += 1;
        let response = transport.get(&url, &headers)?;
        if response.status != 200 {
            return Err(PollError::from_status(
                response.status,
                &response.headers,
                response.body,
            ));
        }
        let page: Vec<Value> = serde_json::from_slice(&response.body)
            .map_err(|error| PollError::Invalid(error.to_string()))?;
        let mut page_oldest: Option<DateTime<Utc>> = None;
        for item in &page {
            let Some(updated) = item
                .get("updated_at")
                .and_then(Value::as_str)
                .and_then(parse_timestamp)
            else {
                record_delta_attempt(stream, &stats);
                return escalate_delta_to_full(
                    transport,
                    token,
                    api_base,
                    stream,
                    cursor,
                    comment_rows,
                    now,
                    cancel,
                );
            };
            if updated > now + watermark_skew() {
                record_delta_attempt(stream, &stats);
                return escalate_delta_to_full(
                    transport,
                    token,
                    api_base,
                    stream,
                    cursor,
                    comment_rows,
                    now,
                    cancel,
                );
            }
            page_oldest = Some(page_oldest.map_or(updated, |current| current.min(updated)));
            if !is_pr_stream && item.get("pull_request").is_some() {
                continue;
            }
            if updated < cutoff {
                continue;
            }
            matched_count += 1;
            if matched_count > stream.limit {
                record_delta_attempt(stream, &stats);
                return escalate_delta_to_full(
                    transport,
                    token,
                    api_base,
                    stream,
                    cursor,
                    comment_rows,
                    now,
                    cancel,
                );
            }
            observed = Some(observed.map_or(updated, |current| current.max(updated)));
            items.push(item.clone());
        }
        let stop = page_oldest.is_some_and(|oldest| oldest < cutoff);
        let Some(next) = response.header("link").and_then(next_link) else {
            break;
        };
        if stop {
            break;
        }
        url = canonical_page_link(
            &next,
            api_base,
            repo,
            endpoint,
            per_page,
            PageLink::DeltaList,
            &mut visited,
        )?;
    }

    if matched_count as i64 > i64::from(cursor.item_count) {
        record_delta_attempt(stream, &stats);
        return escalate_delta_to_full(
            transport,
            token,
            api_base,
            stream,
            cursor,
            comment_rows,
            now,
            cancel,
        );
    }

    let stable = if page_count <= 1 {
        true
    } else {
        let first: Vec<(u64, DateTime<Utc>)> = items
            .iter()
            .filter(|item| is_pr_stream || item.get("pull_request").is_none())
            .filter_map(|item| {
                let number = item.get("number").and_then(Value::as_u64)?;
                let updated = item
                    .get("updated_at")
                    .and_then(Value::as_str)
                    .and_then(parse_timestamp)?;
                Some((number, updated))
            })
            .collect();
        match fetch_github_delta_identities(
            transport,
            &initial_url,
            &headers,
            api_base,
            repo,
            endpoint,
            per_page,
            is_pr_stream,
            cutoff,
            stream.limit,
            &mut stats,
            cancel,
        ) {
            Ok(second) => first == second,
            Err(PollError::Truncated(_)) => false,
            Err(error) => return Err(error),
        }
    };

    if !stable {
        // A partial unstable delta must not be applied; fetch the complete
        // snapshot instead.
        record_delta_attempt(stream, &stats);
        return escalate_delta_to_full(
            transport,
            token,
            api_base,
            stream,
            cursor,
            comment_rows,
            now,
            cancel,
        );
    }

    let (plans, comment_rows_out, comment_row_keys) = plan_github_items(
        transport,
        api_base,
        &headers,
        repo,
        stream,
        kind,
        is_pr_stream,
        &stream_fingerprint(stream),
        &items,
        comment_rows,
        true,
        &mut stats,
        cancel,
    )?;
    stats.items_changed = plans.len();
    record_issue_metric(
        "engram_ingest_issue_comments_total",
        stream,
        "gone",
        stats.comments_gone as u64,
    );
    let requests_ok = stats
        .pages_requested
        .saturating_sub(stats.pages_not_modified) as u64;
    record_issue_metric(
        "engram_ingest_issue_requests_total",
        stream,
        "ok",
        requests_ok,
    );
    record_issue_metric("engram_ingest_issue_pages_total", stream, "ok", requests_ok);
    record_issue_metric(
        "engram_ingest_issue_pages_total",
        stream,
        "not_modified",
        stats.pages_not_modified as u64,
    );
    record_issue_metric(
        "engram_ingest_issue_comments_total",
        stream,
        "fetched",
        stats
            .comments_requested
            .saturating_sub(stats.comments_not_modified) as u64,
    );
    record_issue_metric(
        "engram_ingest_issue_comments_total",
        stream,
        "not_modified",
        stats.comments_not_modified as u64,
    );
    check_cancel(cancel)?;
    Ok(IssuePollOutcome::Snapshot(IssueSnapshot {
        plans,
        page_count,
        item_count: matched_count,
        etag: None,
        last_updated: merge_watermark(
            Some(cursor),
            stable.then_some(observed).flatten(),
            false,
            now,
        ),
        deletions_allowed: false,
        page_etags: BTreeMap::new(),
        comment_rows: comment_rows_out,
        comment_row_keys,
        stats,
        mode: PollMode::Delta,
        effective_limit: stream_limit_i32(stream),
        delta_item_count: matched_count as i32,
    }))
}

#[allow(clippy::too_many_arguments)]
fn fetch_github_delta_identities(
    transport: &dyn HttpTransport,
    initial_url: &str,
    headers: &[(&str, String)],
    api_base: &str,
    repo: &str,
    endpoint: &str,
    per_page: usize,
    is_pr_stream: bool,
    cutoff: DateTime<Utc>,
    limit: usize,
    stats: &mut IssuePollStats,
    cancel: &dyn Fn() -> bool,
) -> Result<Vec<(u64, DateTime<Utc>)>, PollError> {
    let mut identities = Vec::new();
    let mut url = initial_url.to_string();
    let mut visited = BTreeSet::from([url.clone()]);
    for _ in 0..MAX_PAGES {
        check_cancel(cancel)?;
        stats.pages_requested += 1;
        let response = transport.get(&url, headers)?;
        if response.status != 200 {
            return Err(PollError::from_status(
                response.status,
                &response.headers,
                response.body,
            ));
        }
        let page: Vec<Value> = serde_json::from_slice(&response.body)
            .map_err(|error| PollError::Invalid(error.to_string()))?;
        let mut page_oldest: Option<DateTime<Utc>> = None;
        for item in &page {
            let Some(updated) = item
                .get("updated_at")
                .and_then(Value::as_str)
                .and_then(parse_timestamp)
            else {
                continue;
            };
            page_oldest = Some(page_oldest.map_or(updated, |current| current.min(updated)));
            if !is_pr_stream && item.get("pull_request").is_some() {
                continue;
            }
            if updated < cutoff {
                continue;
            }
            if let (Some(number), Some(updated)) = (
                item.get("number").and_then(Value::as_u64),
                item.get("updated_at")
                    .and_then(Value::as_str)
                    .and_then(parse_timestamp),
            ) {
                identities.push((number, updated));
            }
            if identities.len() > limit {
                return Err(PollError::Truncated(limit));
            }
        }
        let stop = page_oldest.is_some_and(|oldest| oldest < cutoff);
        let Some(next) = response.header("link").and_then(next_link) else {
            return Ok(identities);
        };
        if stop {
            return Ok(identities);
        }
        url = canonical_page_link(
            &next,
            api_base,
            repo,
            endpoint,
            per_page,
            PageLink::DeltaList,
            &mut visited,
        )?;
    }
    Err(PollError::Truncated(limit))
}

#[allow(clippy::too_many_arguments)]
fn escalate_delta_to_full(
    transport: &dyn HttpTransport,
    token: &str,
    api_base: &str,
    stream: &IssueStream,
    cursor: &IssueCursor,
    comment_rows: &[IssueCommentRow],
    now: DateTime<Utc>,
    cancel: &dyn Fn() -> bool,
) -> Result<IssuePollOutcome, PollError> {
    // A truncated or malformed delta is never partially applied: fetch the
    // complete snapshot instead, with page-ETag replay disabled.
    let mut outcome = match poll_github_with_state(
        transport,
        token,
        api_base,
        stream,
        Some(cursor),
        comment_rows,
        false,
        now,
        cancel,
    ) {
        Ok(outcome) => outcome,
        Err(PollError::Cancelled) => return Err(PollError::Cancelled),
        Err(error) => {
            return Err(PollError::Attempted {
                mode: PollMode::Full,
                error: Box::new(error),
            })
        }
    };
    if let IssuePollOutcome::Snapshot(snapshot) = &mut outcome {
        snapshot.mode = PollMode::Full;
        // The escalation path bypasses the normal Full arm's merge; apply the
        // same max/future/unstable rules so a forced full cannot regress the
        // watermark or advance over an unproven walk.
        snapshot.last_updated = merge_watermark(
            Some(cursor),
            snapshot
                .deletions_allowed
                .then_some(snapshot.last_updated.as_deref())
                .flatten()
                .and_then(parse_timestamp),
            false,
            now,
        );
    }
    Ok(outcome)
}

pub fn stream_fingerprint(stream: &IssueStream) -> String {
    let value = json!({
        "provider": stream.provider.as_str(),
        "prefix": stream.effective_prefix(),
        "limit": stream.limit,
        "chunk_size": stream.chunk_size,
        "chunk_overlap": stream.chunk_overlap,
        "issue_layout_version": ISSUE_LAYOUT_VERSION,
    });
    ContentHash::of(&serde_json::to_vec(&value).unwrap_or_default()).to_string()
}

type GithubIdentityVersion = (u64, Option<DateTime<Utc>>);

fn github_identity_versions(items: &[Value], is_pr_stream: bool) -> Vec<GithubIdentityVersion> {
    items
        .iter()
        .filter(|item| is_pr_stream || item.get("pull_request").is_none())
        .filter_map(|item| {
            let number = item.get("number").and_then(Value::as_u64)?;
            let updated = item
                .get("updated_at")
                .and_then(Value::as_str)
                .and_then(parse_timestamp);
            Some((number, updated))
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn fetch_github_identities(
    transport: &dyn HttpTransport,
    initial_url: &str,
    headers: &[(&str, String)],
    api_base: &str,
    repo: &str,
    is_pr_stream: bool,
    limit: usize,
    per_page: usize,
    stats: &mut IssuePollStats,
    cancel: &dyn Fn() -> bool,
) -> Result<Vec<GithubIdentityVersion>, PollError> {
    let mut identities = Vec::new();
    let mut url = initial_url.to_string();
    let mut visited = BTreeSet::from([url.clone()]);
    for _ in 0..MAX_PAGES {
        check_cancel(cancel)?;
        stats.pages_requested += 1;
        let response = transport.get(&url, headers)?;
        if response.status != 200 {
            return Err(PollError::from_status(
                response.status,
                &response.headers,
                response.body,
            ));
        }
        let page: Vec<Value> = serde_json::from_slice(&response.body)
            .map_err(|error| PollError::Invalid(error.to_string()))?;
        identities.extend(github_identity_versions(&page, is_pr_stream));
        if identities.len() > limit {
            return Err(PollError::Truncated(limit));
        }
        let Some(next) = response.header("link").and_then(next_link) else {
            return Ok(identities);
        };
        url = canonical_page_link(
            &next,
            api_base,
            repo,
            if is_pr_stream { "pulls" } else { "issues" },
            per_page,
            PageLink::List,
            &mut visited,
        )?;
    }
    Err(PollError::Truncated(limit))
}

fn query_pairs_map(url: &reqwest::Url) -> Option<BTreeMap<String, String>> {
    let mut pairs = BTreeMap::new();
    for (name, value) in url.query_pairs() {
        if pairs
            .insert(name.into_owned(), value.into_owned())
            .is_some()
        {
            return None;
        }
    }
    Some(pairs)
}

fn valid_page_query(pairs: &BTreeMap<String, String>, per_page: usize) -> bool {
    pairs
        .get("per_page")
        .and_then(|value| value.parse::<usize>().ok())
        == Some(per_page)
        && pairs
            .get("page")
            .map(|page| page.parse::<u32>().is_ok_and(|page| page > 0))
            .unwrap_or(true)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PageLink {
    List,
    Comments,
    DeltaList,
}

#[allow(clippy::too_many_arguments)]
fn canonical_page_link(
    next: &str,
    api_base: &str,
    repo: &str,
    suffix: &str,
    per_page: usize,
    kind: PageLink,
    visited: &mut BTreeSet<String>,
) -> Result<String, PollError> {
    let (Ok(mut url), Ok(base)) = (reqwest::Url::parse(next), reqwest::Url::parse(api_base)) else {
        return Err(PollError::Invalid(format!(
            "refusing to follow an invalid GitHub page URL: {next}"
        )));
    };
    if !urls_same_origin(&url, &base) || url.fragment().is_some() {
        return Err(PollError::Invalid(format!(
            "refusing to follow a GitHub page outside the provider origin: {next}"
        )));
    }
    let prefix = base.path().trim_end_matches('/');
    let canonical_path = format!("{prefix}/repos/{repo}/{suffix}");
    let id_prefix = format!("{prefix}/repositories/");
    let id_form = url
        .path()
        .strip_prefix(&id_prefix)
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(id, tail)| {
            !id.is_empty()
                && id != "0"
                && id.bytes().all(|byte| byte.is_ascii_digit())
                && tail == suffix
        });
    if url.path() != canonical_path && !id_form {
        return Err(PollError::Invalid(format!(
            "refusing to follow a GitHub page with an unexpected path: {next}"
        )));
    }
    let Some(pairs) = query_pairs_map(&url) else {
        return Err(PollError::Invalid(format!(
            "refusing to follow a GitHub page with duplicate query parameters: {next}"
        )));
    };
    let query_allowed = match kind {
        PageLink::List => {
            pairs.get("state").map(String::as_str) == Some("all")
                && pairs.get("sort").map(String::as_str) == Some("created")
                && pairs.get("direction").map(String::as_str) == Some("desc")
                && pairs.keys().all(|key| {
                    matches!(
                        key.as_str(),
                        "state" | "sort" | "direction" | "per_page" | "page" | "after" | "before"
                    )
                })
        }
        PageLink::Comments => pairs
            .keys()
            .all(|key| matches!(key.as_str(), "per_page" | "page" | "after" | "before")),
        PageLink::DeltaList => {
            pairs.get("state").map(String::as_str) == Some("all")
                && pairs.get("sort").map(String::as_str) == Some("updated")
                && pairs.get("direction").map(String::as_str) == Some("desc")
                && pairs.keys().all(|key| {
                    matches!(
                        key.as_str(),
                        "state"
                            | "sort"
                            | "direction"
                            | "per_page"
                            | "page"
                            | "since"
                            | "after"
                            | "before"
                    )
                })
        }
    };
    if !query_allowed || !valid_page_query(&pairs, per_page) {
        return Err(PollError::Invalid(format!(
            "refusing to follow a GitHub page with an unexpected query: {next}"
        )));
    }
    let query = url.query().map(str::to_string);
    url.set_path(&canonical_path);
    url.set_query(query.as_deref());
    url.set_fragment(None);
    let canonical = url.to_string();
    if !visited.insert(canonical.clone()) {
        return Err(PollError::Invalid(format!(
            "refusing to follow a repeated GitHub page URL: {canonical}"
        )));
    }
    Ok(canonical)
}

fn github_list_page_url(
    url: &str,
    api_base: &str,
    repo: &str,
    endpoint: &str,
    per_page: usize,
) -> bool {
    let (Ok(url), Ok(base)) = (reqwest::Url::parse(url), reqwest::Url::parse(api_base)) else {
        return false;
    };
    let Some(pairs) = query_pairs_map(&url) else {
        return false;
    };
    let prefix = base.path().trim_end_matches('/');
    urls_same_origin(&url, &base)
        && url.path() == format!("{prefix}/repos/{repo}/{endpoint}")
        && url.fragment().is_none()
        && pairs.get("state").map(String::as_str) == Some("all")
        && pairs.get("sort").map(String::as_str) == Some("created")
        && pairs.get("direction").map(String::as_str) == Some("desc")
        && pairs.keys().all(|key| {
            matches!(
                key.as_str(),
                "state" | "sort" | "direction" | "per_page" | "page" | "after" | "before"
            )
        })
        && valid_page_query(&pairs, per_page)
}

fn comment_page_url(url: &str, api_base: &str, repo: &str, number: u64) -> bool {
    let (Ok(url), Ok(base)) = (reqwest::Url::parse(url), reqwest::Url::parse(api_base)) else {
        return false;
    };
    let Some(pairs) = query_pairs_map(&url) else {
        return false;
    };
    let prefix = base.path().trim_end_matches('/');
    urls_same_origin(&url, &base)
        && url.path() == format!("{prefix}/repos/{repo}/issues/{number}/comments")
        && url.fragment().is_none()
        && pairs
            .keys()
            .all(|key| matches!(key.as_str(), "per_page" | "page" | "after" | "before"))
        && valid_page_query(&pairs, GITHUB_PAGE_SIZE)
}

fn comment_page_number(url: &str) -> Option<u32> {
    let url = reqwest::Url::parse(url).ok()?;
    let page = url
        .query_pairs()
        .find(|(name, _)| name == "page")
        .and_then(|(_, value)| value.parse::<u32>().ok())
        .unwrap_or(1);
    (page > 0).then_some(page)
}

enum CommentFetch {
    Reused(Vec<Value>),
    Fetched {
        comments: Vec<Value>,
        page_etags: BTreeMap<String, String>,
        comment_count: Option<i32>,
    },
    Gone,
}

#[allow(clippy::too_many_arguments)]
fn github_comments_conditional(
    transport: &dyn HttpTransport,
    api_base: &str,
    headers: &[(&str, String)],
    comments_root: &str,
    repo: &str,
    number: u64,
    row: Option<&IssueCommentRow>,
    item_comment_count: Option<i32>,
    stats: &mut IssuePollStats,
    cancel: &dyn Fn() -> bool,
) -> Result<CommentFetch, PollError> {
    let base_url = format!("{comments_root}/{number}/comments");
    let first_url = format!("{base_url}?per_page={GITHUB_PAGE_SIZE}");
    if let Some(row) = row.filter(|row| !row.page_etags.is_empty()) {
        let usable = row
            .page_etags
            .keys()
            .all(|url| comment_page_url(url, api_base, repo, number));
        // `pr` rows carry no provider comment count; only issue rows enforce
        // rule 1.
        let count_mismatch = item_comment_count != row.comment_count;
        if usable && !count_mismatch {
            let mut all_not_modified = true;
            for (url, etag) in &row.page_etags {
                check_cancel(cancel)?;
                stats.comments_requested += 1;
                let mut request_headers = headers.to_vec();
                request_headers.push(("If-None-Match", etag.clone()));
                let response = transport.get(url, &request_headers)?;
                match response.status {
                    304 => stats.comments_not_modified += 1,
                    200 => {
                        all_not_modified = false;
                        break;
                    }
                    404 | 410 => return Ok(CommentFetch::Gone),
                    status => {
                        return Err(PollError::from_status(
                            status,
                            &response.headers,
                            response.body,
                        ))
                    }
                }
            }
            // Rule 2: a full last page can hide a brand-new trailing page, so
            // probe page=last+1 unconditionally.
            if all_not_modified
                && !row.payload.is_empty()
                && row.payload.len() % GITHUB_PAGE_SIZE == 0
            {
                let last_page = row
                    .page_etags
                    .keys()
                    .filter_map(|url| comment_page_number(url))
                    .max()
                    .unwrap_or(1);
                let probe = format!(
                    "{base_url}?per_page={GITHUB_PAGE_SIZE}&page={}",
                    last_page.saturating_add(1)
                );
                check_cancel(cancel)?;
                stats.comments_requested += 1;
                let response = transport.get(&probe, headers)?;
                match response.status {
                    200 => {
                        let page: Vec<Value> = serde_json::from_slice(&response.body)
                            .map_err(|error| PollError::Invalid(error.to_string()))?;
                        if !page.is_empty() {
                            all_not_modified = false;
                        }
                    }
                    304 => {}
                    404 | 410 => return Ok(CommentFetch::Gone),
                    status => {
                        return Err(PollError::from_status(
                            status,
                            &response.headers,
                            response.body,
                        ))
                    }
                }
            }
            if all_not_modified {
                return Ok(CommentFetch::Reused(row.payload.clone()));
            }
        }
    }
    let (comments, page_etags) = match github_comments_snapshot(
        transport, api_base, headers, &first_url, repo, number, stats, cancel,
    ) {
        Ok(snapshot) => snapshot,
        Err(PollError::Http {
            status: 404 | 410, ..
        }) => return Ok(CommentFetch::Gone),
        Err(error) => return Err(error),
    };
    Ok(CommentFetch::Fetched {
        comments,
        page_etags,
        comment_count: item_comment_count,
    })
}

#[allow(clippy::too_many_arguments)]
fn github_comments_snapshot(
    transport: &dyn HttpTransport,
    api_base: &str,
    headers: &[(&str, String)],
    first_url: &str,
    repo: &str,
    number: u64,
    stats: &mut IssuePollStats,
    cancel: &dyn Fn() -> bool,
) -> Result<(Vec<Value>, BTreeMap<String, String>), PollError> {
    let mut url = first_url.to_string();
    let mut visited = BTreeSet::from([url.clone()]);
    let mut comments = Vec::new();
    let mut page_etags = BTreeMap::new();
    let mut every_page_had_etag = true;
    for _ in 0..MAX_PAGES {
        check_cancel(cancel)?;
        stats.comments_requested += 1;
        let response = transport.get(&url, headers)?;
        if response.status != 200 {
            return Err(PollError::from_status(
                response.status,
                &response.headers,
                response.body,
            ));
        }
        match response.header("etag").map(str::to_string) {
            Some(etag) => {
                page_etags.insert(url.clone(), etag);
            }
            None => every_page_had_etag = false,
        }
        let page: Vec<Value> = serde_json::from_slice(&response.body)
            .map_err(|error| PollError::Invalid(error.to_string()))?;
        comments.extend(page);
        match response.header("link").and_then(next_link) {
            Some(next) => {
                url = canonical_page_link(
                    &next,
                    api_base,
                    repo,
                    &format!("issues/{number}/comments"),
                    GITHUB_PAGE_SIZE,
                    PageLink::Comments,
                    &mut visited,
                )?;
            }
            None => {
                if !every_page_had_etag {
                    page_etags.clear();
                }
                return Ok((comments, page_etags));
            }
        }
    }
    Err(PollError::Truncated(GITHUB_PAGE_SIZE))
}

#[cfg(test)]
fn github_comments(
    transport: &dyn HttpTransport,
    api_base: &str,
    headers: &[(&str, String)],
    repo: &str,
    number: u64,
    cancel: &dyn Fn() -> bool,
) -> Result<Vec<Value>, PollError> {
    let first_url = format!(
        "{}/repos/{repo}/issues/{number}/comments?per_page={GITHUB_PAGE_SIZE}",
        api_base.trim_end_matches('/')
    );
    let mut stats = IssuePollStats::default();
    Ok(github_comments_snapshot(
        transport, api_base, headers, &first_url, repo, number, &mut stats, cancel,
    )?
    .0)
}

fn github_headers(token: &str) -> Vec<(&'static str, String)> {
    vec![
        ("Accept", "application/vnd.github+json".to_string()),
        ("X-GitHub-Api-Version", "2022-11-28".to_string()),
        ("User-Agent", "engram-ingest".to_string()),
        ("Authorization", format!("Bearer {token}")),
    ]
}

fn next_link(header: &str) -> Option<String> {
    header.split(',').find_map(|part| {
        let part = part.trim();
        if !part.ends_with("rel=\"next\"") {
            return None;
        }
        let start = part.find('<')? + 1;
        let end = part.find('>')?;
        (end > start).then(|| part[start..end].to_string())
    })
}

/// Resolve a Jira stream's query. An explicit JQL (or a project-derived one)
/// wins; otherwise the configured file is read on every poll so editing the
/// key list takes effect without a service restart, matching Python's
/// `_jql_from_provider`. A read/parse failure is a stream-level poll error.
fn effective_jira_jql(stream: &IssueStream) -> Result<String, PollError> {
    if let Some(jql) = stream
        .jira_jql
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Ok(jql.to_string());
    }
    let path = stream
        .jira_jql_file
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| PollError::Invalid("Jira stream needs jql or jql_file".into()))?;
    let content = std::fs::read_to_string(path).map_err(|error| {
        PollError::Invalid(format!("cannot read Jira query file {path}: {error}"))
    })?;
    let keys: Vec<&str> = content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    if keys.is_empty() {
        return Err(PollError::Invalid(format!(
            "Jira query file {path} has no keys"
        )));
    }
    let template = stream
        .jira_jql_template
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("key in ({keys}) order by updated desc");
    Ok(template.replace("{keys}", &keys.join(", ")))
}

pub fn poll_jira(
    transport: &dyn HttpTransport,
    token: &str,
    stream: &IssueStream,
    cursor: Option<&IssueCursor>,
) -> Result<IssuePollOutcome, PollError> {
    poll_jira_with_cancel(transport, token, stream, cursor, &|| false)
}

pub fn poll_jira_with_cancel(
    transport: &dyn HttpTransport,
    token: &str,
    stream: &IssueStream,
    _cursor: Option<&IssueCursor>,
    cancel: &dyn Fn() -> bool,
) -> Result<IssuePollOutcome, PollError> {
    let server = stream
        .jira_server
        .as_deref()
        .ok_or_else(|| PollError::Invalid("Jira stream needs a server".into()))?;
    let email = stream
        .jira_email
        .as_deref()
        .ok_or_else(|| PollError::Invalid("Jira stream needs an email".into()))?;
    let resolved_jql = effective_jira_jql(stream)?;
    let jql = resolved_jql.as_str();
    let endpoint = format!("{}/rest/api/3/search/jql", server.trim_end_matches('/'));
    let auth = base64_basic(email, token);
    let headers = vec![
        ("Content-Type", "application/json".to_string()),
        ("Accept", "application/json".to_string()),
        ("Authorization", format!("Basic {auth}")),
    ];
    let fields = [
        "summary",
        "description",
        "status",
        "issuetype",
        "priority",
        "labels",
        "reporter",
        "created",
        "updated",
        "comment",
        "parent",
    ];
    let mut items: Vec<Value> = Vec::new();
    let mut next_page_token: Option<String> = None;
    let mut requested_tokens = BTreeSet::new();
    let mut page_count = 0usize;
    let mut last_updated: Option<String> = None;

    loop {
        check_cancel(cancel)?;
        page_count += 1;
        if page_count > MAX_PAGES {
            return Err(PollError::Truncated(stream.limit));
        }
        let remaining = stream.limit.saturating_sub(items.len());
        let mut payload = json!({
            "jql": jql,
            "maxResults": remaining.min(JIRA_PAGE_SIZE),
            "fields": fields,
        });
        if let Some(token) = &next_page_token {
            payload["nextPageToken"] = Value::String(token.clone());
        }
        let response = transport.post_json(&endpoint, &headers, &payload)?;
        if response.status != 200 {
            return Err(PollError::from_status(
                response.status,
                &response.headers,
                response.body,
            ));
        }
        let document: Value = serde_json::from_slice(&response.body)
            .map_err(|error| PollError::Invalid(error.to_string()))?;
        let Some(page) = document.get("issues").and_then(Value::as_array) else {
            return Err(PollError::Invalid(
                "Jira response is missing the issues array".into(),
            ));
        };
        let page = page.clone();
        let is_last = match document.get("isLast") {
            Some(value) => Some(
                value
                    .as_bool()
                    .ok_or_else(|| PollError::Invalid("Jira isLast must be a boolean".into()))?,
            ),
            None => None,
        };
        let token = document
            .get("nextPageToken")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .map(str::to_string);
        if page.is_empty() {
            if is_last == Some(true) {
                break;
            }
            if let Some(token) = token {
                if !requested_tokens.insert(token.clone()) {
                    return Err(PollError::Invalid(
                        "Jira repeated a nextPageToken that was already used".into(),
                    ));
                }
                next_page_token = Some(token);
                continue;
            }
            return Err(PollError::Invalid(
                "Jira returned an empty page without a next token".into(),
            ));
        }
        for item in &page {
            if let Some(updated) = item.pointer("/fields/updated").and_then(Value::as_str) {
                last_updated = Some(match last_updated {
                    Some(current) if current.as_str() >= updated => current,
                    _ => updated.to_string(),
                });
            }
        }
        items.extend(page);
        if is_last == Some(true) {
            break;
        }
        if is_last == Some(false) && token.is_none() {
            return Err(PollError::Invalid(
                "Jira pagination reported more pages without nextPageToken".into(),
            ));
        }
        let Some(token) = token else {
            break;
        };
        if items.len() >= stream.limit {
            return Err(PollError::Truncated(stream.limit));
        }
        if !requested_tokens.insert(token.clone()) {
            return Err(PollError::Invalid(
                "Jira repeated a nextPageToken that was already used".into(),
            ));
        }
        next_page_token = Some(token);
    }

    if items.len() > stream.limit {
        return Err(PollError::Truncated(stream.limit));
    }
    let project = stream
        .jira_project
        .as_deref()
        .ok_or_else(|| PollError::Invalid("Jira stream needs a project".into()))?;
    let mut plans = Vec::new();
    for item in &items {
        let issue = JiraIssue::from_search(item)?;
        plans.push(plan_jira_issue(
            &issue,
            project,
            stream.document_prefix.as_deref(),
            stream.chunk_size,
            stream.chunk_overlap,
        )?);
    }
    check_cancel(cancel)?;
    Ok(IssuePollOutcome::Snapshot(IssueSnapshot {
        plans,
        page_count,
        item_count: items.len(),
        etag: None,
        last_updated,
        deletions_allowed: true,
        stats: IssuePollStats {
            mode: "full",
            items_changed: items.len(),
            ..IssuePollStats::default()
        },
        effective_limit: stream_limit_i32(stream),
        ..IssueSnapshot::default()
    }))
}

fn base64_basic(email: &str, token: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let input = format!("{email}:{token}");
    let bytes = input.as_bytes();
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        output.push(TABLE[(triple >> 18) as usize & 63] as char);
        output.push(TABLE[(triple >> 12) as usize & 63] as char);
        output.push(if chunk.len() > 1 {
            TABLE[(triple >> 6) as usize & 63] as char
        } else {
            '='
        });
        output.push(if chunk.len() > 2 {
            TABLE[triple as usize & 63] as char
        } else {
            '='
        });
    }
    output
}

const GRAPHQL_URL: &str = "https://api.github.com/graphql";

const DISCUSSIONS_QUERY: &str = r#"
query($owner: String!, $name: String!, $first: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    discussions(first: $first, after: $after, orderBy: {field: UPDATED_AT, direction: DESC}) {
      pageInfo { hasNextPage endCursor }
      nodes {
        number title body category { name } author { login }
        createdAt updatedAt
        comments(first: 20) { nodes { author { login } body authorAssociation } }
      }
    }
  }
}
"#;

const DISCUSSION_NUMBERS_QUERY: &str = r#"
query($owner: String!, $name: String!, $first: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    discussions(first: $first, after: $after, orderBy: {field: UPDATED_AT, direction: DESC}) {
      pageInfo { hasNextPage endCursor }
      nodes { number }
    }
  }
}
"#;

const PROJECTS_QUERY: &str = r#"
query($org: String!, $number: Int!, $after: String) {
  organization(login: $org) { projectV2(number: $number) {
    title shortDescription items(first: 100, after: $after) {
      pageInfo { hasNextPage endCursor }
      nodes { content {
        ... on Issue { number title url state repository { name } }
        ... on PullRequest { number title url state repository { name } }
      } fieldValues(first: 10) { nodes {
        ... on ProjectV2ItemFieldSingleSelectValue { name field { ... on ProjectV2FieldCommon { name } } }
      } }
    }
  } }
} }
"#;

fn github_graphql_headers(token: &str) -> Vec<(&'static str, String)> {
    vec![
        ("Accept", "application/json".to_string()),
        ("Content-Type", "application/json".to_string()),
        ("User-Agent", "engram-ingest".to_string()),
        ("Authorization", format!("Bearer {token}")),
    ]
}

fn github_graphql(
    transport: &dyn HttpTransport,
    token: &str,
    query: &str,
    variables: Value,
) -> Result<Value, PollError> {
    let response = transport.post_json(
        GRAPHQL_URL,
        &github_graphql_headers(token),
        &json!({"query": query, "variables": variables}),
    )?;
    if response.status != 200 {
        return Err(PollError::from_status(
            response.status,
            &response.headers,
            response.body,
        ));
    }
    let document: Value = serde_json::from_slice(&response.body)
        .map_err(|error| PollError::Invalid(error.to_string()))?;
    if let Some(errors) = document.get("errors").and_then(Value::as_array) {
        if !errors.is_empty() {
            let rate_limited = errors.iter().any(|error| {
                error.get("type").and_then(Value::as_str) == Some("RATE_LIMITED")
                    || error
                        .get("message")
                        .and_then(Value::as_str)
                        .is_some_and(|message| message.to_lowercase().contains("rate limit"))
            });
            if rate_limited {
                return Err(PollError::RateLimited {
                    retry_after: Some(Duration::from_secs(60)),
                });
            }
            let first = errors
                .first()
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("unknown GraphQL error");
            return Err(PollError::Invalid(format!(
                "GitHub GraphQL returned errors: {first}"
            )));
        }
    }
    Ok(document)
}

fn page_has_next(block: &Value, what: &str) -> Result<bool, PollError> {
    let page_info = block
        .get("pageInfo")
        .filter(|value| value.is_object())
        .ok_or_else(|| PollError::Invalid(format!("{what} pageInfo is missing")))?;
    page_info
        .get("hasNextPage")
        .and_then(Value::as_bool)
        .ok_or_else(|| PollError::Invalid(format!("{what} hasNextPage is missing")))
}

pub fn poll_discussions(
    transport: &dyn HttpTransport,
    token: &str,
    stream: &IssueStream,
    cursor: Option<&IssueCursor>,
) -> Result<IssuePollOutcome, PollError> {
    poll_discussions_with_cancel(transport, token, stream, cursor, &|| false)
}

pub fn poll_discussions_with_cancel(
    transport: &dyn HttpTransport,
    token: &str,
    stream: &IssueStream,
    _cursor: Option<&IssueCursor>,
    cancel: &dyn Fn() -> bool,
) -> Result<IssuePollOutcome, PollError> {
    let repo = stream
        .repo
        .as_deref()
        .ok_or_else(|| PollError::Invalid("discussion stream needs a repo".into()))?;
    let (owner, name) = repo
        .split_once('/')
        .filter(|(owner, name)| !owner.is_empty() && !name.is_empty())
        .ok_or_else(|| PollError::Invalid(format!("invalid GitHub repo {repo:?}")))?;
    let mut discussions: Vec<Discussion> = Vec::new();
    let mut page_count = 0usize;
    let mut after = Value::Null;
    let mut cursors = BTreeSet::new();
    let mut last_updated: Option<String> = None;
    let mut truncated = false;

    loop {
        check_cancel(cancel)?;
        page_count += 1;
        if page_count > MAX_PAGES {
            return Err(PollError::Truncated(stream.limit));
        }
        let remaining = stream.limit.saturating_sub(discussions.len());
        if remaining == 0 {
            truncated = true;
            break;
        }
        let document = github_graphql(
            transport,
            token,
            DISCUSSIONS_QUERY,
            json!({
                "owner": owner,
                "name": name,
                "first": remaining.min(100),
                "after": after,
            }),
        )?;
        let repository = document
            .pointer("/data/repository")
            .filter(|value| !value.is_null())
            .ok_or_else(|| PollError::Invalid("GitHub GraphQL returned no repository".into()))?;
        let block = repository
            .get("discussions")
            .filter(|value| value.is_object())
            .ok_or_else(|| PollError::Invalid("GitHub GraphQL returned no discussions".into()))?;
        let nodes = block
            .get("nodes")
            .and_then(Value::as_array)
            .ok_or_else(|| PollError::Invalid("discussion nodes are missing".into()))?;
        for node in nodes {
            if !node.is_object() {
                continue;
            }
            let discussion = Discussion::from_graphql(node)?;
            if !discussion.updated_at.is_empty() {
                let updated = discussion.updated_at.clone();
                last_updated = Some(match last_updated {
                    Some(current) if current.as_str() >= updated.as_str() => current,
                    _ => updated,
                });
            }
            discussions.push(discussion);
            if discussions.len() > stream.limit {
                return Err(PollError::Truncated(stream.limit));
            }
        }
        let has_next = page_has_next(block, "discussion")?;
        if !has_next {
            break;
        }
        let cursor = block
            .pointer("/pageInfo/endCursor")
            .and_then(Value::as_str)
            .filter(|cursor| !cursor.is_empty())
            .ok_or_else(|| PollError::Invalid("discussion page has no endCursor".into()))?;
        if !cursors.insert(cursor.to_string()) {
            return Err(PollError::Invalid(
                "GitHub repeated a discussion page cursor".into(),
            ));
        }
        after = Value::String(cursor.to_string());
        if discussions.len() >= stream.limit {
            truncated = true;
            break;
        }
    }

    let deletions_allowed = if truncated {
        false
    } else if page_count <= 1 {
        true
    } else {
        let identities: Vec<u64> = discussions.iter().map(|item| item.number).collect();
        match fetch_discussion_numbers(transport, token, owner, name, stream.limit, cancel) {
            Ok(second) => identities == second,
            Err(PollError::Truncated(_)) => false,
            Err(error) => return Err(error),
        }
    };
    let plans = discussions
        .iter()
        .map(|item| {
            plan_discussion(
                item,
                repo,
                stream.document_prefix.as_deref(),
                stream.chunk_size,
                stream.chunk_overlap,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    check_cancel(cancel)?;
    Ok(IssuePollOutcome::Snapshot(IssueSnapshot {
        plans,
        page_count,
        item_count: discussions.len(),
        etag: None,
        last_updated,
        deletions_allowed,
        stats: IssuePollStats {
            mode: "full",
            items_changed: discussions.len(),
            ..IssuePollStats::default()
        },
        effective_limit: stream_limit_i32(stream),
        ..IssueSnapshot::default()
    }))
}

fn fetch_discussion_numbers(
    transport: &dyn HttpTransport,
    token: &str,
    owner: &str,
    name: &str,
    limit: usize,
    cancel: &dyn Fn() -> bool,
) -> Result<Vec<u64>, PollError> {
    let mut numbers = Vec::new();
    let mut after = Value::Null;
    let mut cursors = BTreeSet::new();
    for _ in 0..MAX_PAGES {
        check_cancel(cancel)?;
        let remaining = limit.saturating_sub(numbers.len());
        if remaining == 0 {
            return Err(PollError::Truncated(limit));
        }
        let document = github_graphql(
            transport,
            token,
            DISCUSSION_NUMBERS_QUERY,
            json!({
                "owner": owner,
                "name": name,
                "first": remaining.min(100),
                "after": after,
            }),
        )?;
        let repository = document
            .pointer("/data/repository")
            .filter(|value| !value.is_null())
            .ok_or_else(|| PollError::Invalid("GitHub GraphQL returned no repository".into()))?;
        let block = repository
            .get("discussions")
            .filter(|value| value.is_object())
            .ok_or_else(|| PollError::Invalid("GitHub GraphQL returned no discussions".into()))?;
        for node in block
            .get("nodes")
            .and_then(Value::as_array)
            .ok_or_else(|| PollError::Invalid("discussion nodes are missing".into()))?
        {
            if !node.is_object() {
                continue;
            }
            numbers.push(
                node.get("number")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| PollError::Invalid("discussion without number".into()))?,
            );
            if numbers.len() > limit {
                return Err(PollError::Truncated(limit));
            }
        }
        if !page_has_next(block, "discussion")? {
            return Ok(numbers);
        }
        let cursor = block
            .pointer("/pageInfo/endCursor")
            .and_then(Value::as_str)
            .filter(|cursor| !cursor.is_empty())
            .ok_or_else(|| PollError::Invalid("discussion page has no endCursor".into()))?;
        if !cursors.insert(cursor.to_string()) {
            return Err(PollError::Invalid(
                "GitHub repeated a discussion page cursor".into(),
            ));
        }
        after = Value::String(cursor.to_string());
    }
    Err(PollError::Truncated(limit))
}

struct BoardPass {
    title: String,
    description: String,
    items: Vec<BoardItem>,
    page_count: usize,
}

fn fetch_board_pass(
    transport: &dyn HttpTransport,
    token: &str,
    organization: &str,
    number: u64,
    cancel: &dyn Fn() -> bool,
) -> Result<BoardPass, PollError> {
    let mut items: Vec<BoardItem> = Vec::new();
    let mut title = String::new();
    let mut description = String::new();
    let mut after = Value::Null;
    let mut cursors = BTreeSet::new();
    let mut page_count = 0usize;

    loop {
        check_cancel(cancel)?;
        page_count += 1;
        if page_count > MAX_PAGES {
            return Err(PollError::Truncated(MAX_PAGES));
        }
        let document = github_graphql(
            transport,
            token,
            PROJECTS_QUERY,
            json!({"org": organization, "number": number, "after": after}),
        )?;
        let project = document
            .pointer("/data/organization/projectV2")
            .filter(|value| !value.is_null())
            .ok_or_else(|| {
                PollError::Invalid(format!(
                    "GitHub project {organization}/{number} was not returned"
                ))
            })?;
        if title.is_empty() {
            title = project
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
        }
        if let Some(short) = project
            .get("shortDescription")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            description = short.to_string();
        }
        let block = project
            .get("items")
            .filter(|value| value.is_object())
            .ok_or_else(|| PollError::Invalid("project items are missing".into()))?;
        for node in block
            .get("nodes")
            .and_then(Value::as_array)
            .ok_or_else(|| PollError::Invalid("project item nodes are missing".into()))?
        {
            if !node.is_object() {
                continue;
            }
            items.push(BoardItem::from_graphql(node));
        }
        if !page_has_next(block, "project")? {
            break;
        }
        let cursor = block
            .pointer("/pageInfo/endCursor")
            .and_then(Value::as_str)
            .filter(|cursor| !cursor.is_empty())
            .ok_or_else(|| PollError::Invalid("project page has no endCursor".into()))?;
        if !cursors.insert(cursor.to_string()) {
            return Err(PollError::Invalid(
                "GitHub repeated a project page cursor".into(),
            ));
        }
        after = Value::String(cursor.to_string());
    }
    if title.is_empty() {
        return Err(PollError::Invalid(format!(
            "GitHub project {organization}/{number} has no title"
        )));
    }
    Ok(BoardPass {
        title,
        description,
        items,
        page_count,
    })
}

pub fn poll_board(
    transport: &dyn HttpTransport,
    token: &str,
    stream: &IssueStream,
) -> Result<IssuePollOutcome, PollError> {
    poll_board_with_cancel(transport, token, stream, &|| false)
}

pub fn poll_board_with_cancel(
    transport: &dyn HttpTransport,
    token: &str,
    stream: &IssueStream,
    cancel: &dyn Fn() -> bool,
) -> Result<IssuePollOutcome, PollError> {
    let organization = stream
        .github_organization
        .as_deref()
        .ok_or_else(|| PollError::Invalid("board stream needs an organization".into()))?;
    let number = stream
        .github_project_number
        .ok_or_else(|| PollError::Invalid("board stream needs a project number".into()))?;
    let first = fetch_board_pass(transport, token, organization, number, cancel)?;
    // Offset-based item pages have no snapshot token; require a second
    // identical pass before replacing the board document. Two identical empty
    // passes are a confirmed empty board, not a transient partial page.
    check_cancel(cancel)?;
    let second = fetch_board_pass(transport, token, organization, number, cancel)?;
    if first.title != second.title
        || first.description != second.description
        || first.items != second.items
    {
        return Err(PollError::Unstable(format!(
            "GitHub project {organization}/{number} changed between stability passes"
        )));
    }
    let board = Board {
        number,
        organization: organization.to_string(),
        title: first.title,
        description: first.description,
        items: first.items,
    };
    let plan = plan_board(
        &board,
        stream.document_prefix.as_deref(),
        Some(python_now_local_timestamp()),
    )?;
    check_cancel(cancel)?;
    Ok(IssuePollOutcome::Snapshot(IssueSnapshot {
        item_count: board.items.len(),
        plans: vec![plan],
        page_count: first.page_count + second.page_count,
        etag: None,
        last_updated: None,
        deletions_allowed: true,
        stats: IssuePollStats {
            mode: "full",
            items_changed: 1,
            ..IssuePollStats::default()
        },
        effective_limit: stream_limit_i32(stream),
        ..IssueSnapshot::default()
    }))
}

fn changed_item_count(
    client: &mut Client,
    source_id: i64,
    plans: &[IssuePlan],
) -> Result<usize, StoreError> {
    let manifest = load_manifest(client, source_id)?;
    Ok(plans
        .iter()
        .filter(|plan| {
            if plan.calls.is_empty() {
                return false;
            }
            match manifest.documents.get(&plan.relative_path) {
                Some(document) => {
                    document.state != RecordState::Active
                        || document.content_sha256 != plan.snapshot_sha256
                        || document.layout_version != ISSUE_LAYOUT_VERSION
                }
                None => true,
            }
        })
        .count())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssueIngestOutcome {
    NotModified {
        cursor: IssueCursor,
        stats: IssuePollStats,
    },
    Applied {
        summary: ApplySummary,
        cursor: IssueCursor,
        stats: IssuePollStats,
    },
    /// A newer attempt owned the cursor before this pass applied anything.
    /// Nothing was written; the next pass replays the stream. This is not a
    /// failure.
    Superseded,
}

#[derive(Debug, thiserror::Error)]
pub enum IssueIngestError {
    #[error(transparent)]
    Poll(#[from] PollError),
    #[error(transparent)]
    Store(#[from] StoreError),
    /// Shutdown arrived mid-poll. Nothing was applied and the cursor is
    /// unchanged, so the next start replays the stream.
    #[error("issue poll cancelled by the caller")]
    Cancelled,
}

/// Poll one stream, reconcile its full snapshot, enqueue ledger jobs, and only
/// then advance the cursor. A crash after apply is safe: replay is a no-op
/// because the ledger already converged. A crash before the cursor save simply
/// re-polls the same snapshot.
pub fn ingest_issue_stream(
    client: &mut Client,
    source_id: i64,
    stream: &IssueStream,
    transport: &dyn HttpTransport,
    token: &str,
    now: DateTime<Utc>,
) -> Result<IssueIngestOutcome, IssueIngestError> {
    ingest_issue_stream_with_cancel(client, source_id, stream, transport, token, now, &|| false)
}

pub fn ingest_issue_stream_with_cancel(
    client: &mut Client,
    source_id: i64,
    stream: &IssueStream,
    transport: &dyn HttpTransport,
    token: &str,
    now: DateTime<Utc>,
    cancel: &dyn Fn() -> bool,
) -> Result<IssueIngestOutcome, IssueIngestError> {
    let (previous, cursor_revision) = load_issue_cursor_with_state_revision(client, source_id)?;
    let source_revision = load_source_revision(client, source_id)?;
    let fingerprint = stream_fingerprint(stream);
    let comment_rows = if stream.provider == IssueProvider::GitHub {
        load_issue_comment_rows(client, source_id)?
    } else {
        Vec::new()
    };
    let decision = github_poll_decision(stream, previous.as_ref(), now);
    let outcome = match poll_issue_stream_with_state_at(
        transport,
        token,
        DEFAULT_GITHUB_API,
        stream,
        previous.as_ref(),
        &comment_rows,
        now,
        cancel,
    ) {
        Ok(outcome) => outcome,
        Err(PollError::Cancelled) => return Err(IssueIngestError::Cancelled),
        Err(error) => {
            if error.is_cancelled() {
                return Err(IssueIngestError::Cancelled);
            }
            let attempted = error.attempted_mode().unwrap_or(decision.mode);
            record_issue_cursor_error(
                client,
                source_id,
                now,
                &error.to_string(),
                attempted.as_str(),
                attempted == PollMode::Full,
                cursor_revision,
            )?;
            record_issue_metric("engram_ingest_issue_requests_total", stream, "error", 1);
            return Err(IssueIngestError::Poll(error));
        }
    };
    match outcome {
        IssuePollOutcome::NotModified(stats) => {
            let mut cursor = previous.unwrap_or_default();
            cursor.last_polled_at = Some(now);
            cursor.fingerprint = Some(fingerprint);
            cursor.status = "not_modified".to_string();
            cursor.last_error = None;
            if stats.mode == PollMode::Full.as_str() {
                cursor.last_full_scan_at = Some(now);
                cursor.poll_mode = PollMode::Full.as_str().to_string();
                cursor.effective_limit = Some(stream_limit_i32(stream));
                cursor.last_delta_item_count = 0;
            }
            let cursor = if save_issue_cursor_if_current(
                client,
                source_id,
                &cursor,
                now,
                cursor_revision,
            )? {
                cursor
            } else {
                match load_issue_cursor_with_state_revision(client, source_id)? {
                    (Some(newer), _) => newer,
                    // The source vanished between the 304 and the save.
                    (None, _) => return Ok(IssueIngestOutcome::Superseded),
                }
            };
            record_issue_pass(stream, stats.mode, 0, 0, 0);
            Ok(IssueIngestOutcome::NotModified { cursor, stats })
        }
        IssuePollOutcome::Snapshot(mut snapshot) => {
            if cancel() {
                return Err(IssueIngestError::Cancelled);
            }
            snapshot.stats.items_changed = changed_item_count(client, source_id, &snapshot.plans)?;
            // Drop the old inventory before applying. A newer attempt's cursor
            // must survive; if it won, this snapshot is not applied at all.
            let Some(apply_revision) =
                invalidate_issue_cursor_caches(client, source_id, now, cursor_revision)?
            else {
                return Ok(IssueIngestOutcome::Superseded);
            };
            let summary = match apply_snapshot(client, source_id, &snapshot, source_revision, now) {
                Ok(summary) => summary,
                Err(error) => {
                    let _ = record_issue_cursor_error(
                        client,
                        source_id,
                        now,
                        &error.to_string(),
                        snapshot.mode.as_str(),
                        snapshot.mode == PollMode::Full,
                        apply_revision,
                    );
                    return Err(IssueIngestError::Store(error));
                }
            };
            let prior = previous.unwrap_or_default();
            let full = snapshot.mode == PollMode::Full;
            // Only a verified full pass owns the counts and the reconcile clock.
            let full_complete = full && snapshot.deletions_allowed;
            let items_changed = snapshot.stats.items_changed;
            let cursor = IssueCursor {
                etag: if full { snapshot.etag } else { prior.etag },
                fingerprint: Some(fingerprint),
                last_updated: snapshot.last_updated,
                last_polled_at: Some(now),
                // A delta never shrinks the full count it is layered on.
                item_count: if full_complete {
                    snapshot.item_count as i32
                } else {
                    prior.item_count
                },
                page_count: if full_complete {
                    snapshot.page_count as i32
                } else {
                    prior.page_count
                },
                last_error: None,
                status: "ok".to_string(),
                // Only a full pass owns the list cache. An idle delta keeps it
                // so #323 can still replay; a delta that changed items clears it
                // because a later 304 could hide removals.
                page_etags: if full {
                    snapshot.page_etags
                } else if items_changed == 0 {
                    prior.page_etags
                } else {
                    BTreeMap::new()
                },
                last_comment_sweep_at: if snapshot.deletions_allowed {
                    Some(now)
                } else {
                    prior.last_comment_sweep_at
                },
                poll_mode: snapshot.mode.as_str().to_string(),
                last_full_scan_at: if full_complete {
                    Some(now)
                } else {
                    prior.last_full_scan_at
                },
                last_delta_item_count: snapshot.delta_item_count,
                effective_limit: Some(snapshot.effective_limit),
            };
            let expected_revision = if stream.provider == IssueProvider::GitHub {
                match sync_issue_comment_rows(
                    client,
                    source_id,
                    &snapshot.comment_rows,
                    &snapshot.comment_row_keys,
                    // A delta only knows its changed items and must not prune the
                    // rest of the comment inventory.
                    full && snapshot.deletions_allowed,
                    now,
                    apply_revision,
                ) {
                    Ok(Some(revision)) => revision,
                    Ok(None) => {
                        // Documents were applied; a newer attempt owns the
                        // cursor. Return that cursor, never overwrite it.
                        let cursor = match load_issue_cursor_with_state_revision(client, source_id)?
                        {
                            (Some(newer), _) => newer,
                            (None, _) => cursor,
                        };
                        let stats = snapshot.stats;
                        record_issue_pass(
                            stream,
                            stats.mode,
                            summary.created_files as u64,
                            summary.updated_files as u64,
                            summary.unchanged_files as u64,
                        );
                        return Ok(IssueIngestOutcome::Applied {
                            summary,
                            cursor,
                            stats,
                        });
                    }
                    Err(error) => {
                        let _ = record_issue_cursor_error(
                            client,
                            source_id,
                            now,
                            &error.to_string(),
                            snapshot.mode.as_str(),
                            snapshot.mode == PollMode::Full,
                            apply_revision,
                        );
                        return Err(IssueIngestError::Store(error));
                    }
                }
            } else {
                apply_revision
            };
            let cursor = if save_issue_cursor_if_current(
                client,
                source_id,
                &cursor,
                now,
                expected_revision,
            )? {
                cursor
            } else {
                // Documents are applied. Keep the newer attempt's cursor.
                match load_issue_cursor_with_state_revision(client, source_id)? {
                    (Some(newer), _) => newer,
                    (None, _) => cursor,
                }
            };
            let stats = snapshot.stats;
            record_issue_pass(
                stream,
                stats.mode,
                summary.created_files as u64,
                summary.updated_files as u64,
                summary.unchanged_files as u64,
            );
            Ok(IssueIngestOutcome::Applied {
                summary,
                cursor,
                stats,
            })
        }
    }
}

pub fn apply_snapshot(
    client: &mut Client,
    source_id: i64,
    snapshot: &IssueSnapshot,
    base_revision: i64,
    now: DateTime<Utc>,
) -> Result<ApplySummary, StoreError> {
    let manifest = load_manifest(client, source_id)?;
    if manifest.revision != base_revision {
        return Err(StoreError::StaleSnapshot);
    }
    let reconciliation = snapshot.reconciliation(&manifest);
    match apply_reconciliation(client, source_id, &reconciliation, now) {
        Ok(mut summary) => {
            summary.unchanged_files = reconciliation.stats.unchanged_files;
            let mut created = 0;
            let mut updated = 0;
            if summary.retained_files > 0 {
                for file in &reconciliation.retain {
                    match manifest.documents.get(&file.relative_path) {
                        Some(document) if document.state == RecordState::Active => updated += 1,
                        _ => created += 1,
                    }
                }
            }
            summary.created_files = created;
            summary.updated_files = updated;
            Ok(summary)
        }
        Err(StoreError::StaleReconciliation) => Err(StoreError::StaleSnapshot),
        Err(error) => Err(error),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommentSweepStats {
    pub items_checked: usize,
    pub items_rebuilt: usize,
    pub items_gone: usize,
    pub item_errors: usize,
    pub stale_skipped: usize,
    pub rows_pruned: usize,
    pub requests: IssuePollStats,
}

#[derive(Debug, Default)]
struct CommentSweepPlan {
    snapshot: Option<IssueSnapshot>,
    upserts: Vec<IssueCommentRow>,
    gone: Vec<String>,
    pruned: Vec<String>,
    errors: Vec<String>,
    stats: CommentSweepStats,
}

/// Decide whether the bounded comment revalidation sweep is due. A missing
/// clock is due immediately; the clock is only advanced by a completed full
/// pass or a completed sweep.
pub fn comment_sweep_due(
    cursor: Option<&IssueCursor>,
    interval: Duration,
    now: DateTime<Utc>,
) -> bool {
    let Some(last) = cursor.and_then(|cursor| cursor.last_comment_sweep_at) else {
        return true;
    };
    match now.signed_duration_since(last).to_std() {
        Ok(elapsed) => elapsed >= interval,
        // A clock in the future, or an elapsed duration outside the std range,
        // is treated as due. An oversized configured interval is not due.
        Err(_) => now < last,
    }
}

/// Revalidate stored comment pages for one stream. Comment edits do not move a
/// list page ETag or `updated_at`, so this sweep is the bounded-staleness
/// control in every poll mode. It rebuilds only items whose stored comment
/// pages changed or whose last page is full and has a new trailing page.
#[allow(clippy::too_many_arguments)]
pub fn revalidate_issue_comments(
    client: &mut Client,
    source_id: i64,
    stream: &IssueStream,
    transport: &dyn HttpTransport,
    token: &str,
    api_base: &str,
    now: DateTime<Utc>,
    cancel: &dyn Fn() -> bool,
) -> Result<CommentSweepStats, IssueIngestError> {
    if stream.provider != IssueProvider::GitHub {
        return Ok(CommentSweepStats::default());
    }
    if cancel() {
        return Err(IssueIngestError::Cancelled);
    }
    // Capture both version tokens before observing comment rows or provider
    // content. `state_revision` guards comment rows + page_etags; the document
    // revision guards `apply_snapshot`. They are independent counters.
    let expected_state_revision = load_issue_state_revision(client, source_id)?;
    let base_revision = load_source_revision(client, source_id)?;
    let rows = load_issue_comment_rows(client, source_id)?;
    let mut plan =
        match plan_comment_revalidation(transport, token, api_base, stream, &rows, cancel) {
            Ok(plan) => plan,
            Err(PollError::Cancelled) => return Err(IssueIngestError::Cancelled),
            Err(error) => return Err(IssueIngestError::Poll(error)),
        };
    if cancel() {
        return Err(IssueIngestError::Cancelled);
    }
    record_issue_metric(
        "engram_ingest_issue_comments_total",
        stream,
        "revalidated",
        plan.stats.items_rebuilt as u64,
    );
    record_issue_metric(
        "engram_ingest_issue_comments_total",
        stream,
        "gone",
        plan.stats.items_gone as u64,
    );
    record_issue_metric(
        "engram_ingest_issue_comments_total",
        stream,
        "not_modified",
        plan.stats.requests.comments_not_modified as u64,
    );
    record_issue_metric(
        "engram_ingest_issue_comments_total",
        stream,
        "fetched",
        plan.stats
            .requests
            .comments_requested
            .saturating_sub(plan.stats.requests.comments_not_modified) as u64,
    );
    if let Some(snapshot) = &plan.snapshot {
        match apply_snapshot(client, source_id, snapshot, base_revision, now) {
            Ok(_) => {}
            Err(StoreError::StaleSnapshot) => {
                plan.stats.stale_skipped += 1;
                return Ok(plan.stats);
            }
            Err(error) => return Err(IssueIngestError::Store(error)),
        }
    }
    let mut stale = plan.gone.clone();
    stale.extend(plan.pruned.iter().cloned());
    // One transaction checks the DB-managed state token under a row lock, then
    // clears the list cache only for a gone item, rewrites comment rows and
    // advances the sweep clock. A full poll that committed during the sweep
    // bumps the token and makes this write a benign skip.
    match apply_comment_sweep_state(
        client,
        source_id,
        expected_state_revision,
        !plan.gone.is_empty(),
        &stale,
        &plan.upserts,
        now,
    ) {
        Ok(()) => Ok(plan.stats),
        Err(StoreError::StaleSnapshot) => {
            plan.stats.stale_skipped += 1;
            Ok(plan.stats)
        }
        Err(error) => Err(IssueIngestError::Store(error)),
    }
}

fn plan_comment_revalidation(
    transport: &dyn HttpTransport,
    token: &str,
    api_base: &str,
    stream: &IssueStream,
    rows: &[IssueCommentRow],
    cancel: &dyn Fn() -> bool,
) -> Result<CommentSweepPlan, PollError> {
    let mut plan = CommentSweepPlan::default();
    plan.stats.requests.mode = "sweep";
    if stream.provider != IssueProvider::GitHub {
        return Ok(plan);
    }
    let repo = stream
        .repo
        .as_deref()
        .ok_or_else(|| PollError::Invalid("GitHub stream needs a repo".into()))?;
    let kind = stream
        .github_kind
        .ok_or_else(|| PollError::Invalid("GitHub stream needs a kind".into()))?;
    let headers = github_headers(token);
    let fingerprint = stream_fingerprint(stream);
    let comments_root = format!("{}/repos/{repo}/issues", api_base.trim_end_matches('/'));
    let mut plans = Vec::new();

    for row in rows {
        check_cancel(cancel)?;
        plan.stats.items_checked += 1;
        if row.fingerprint != fingerprint {
            plan.pruned.push(row.item_key.clone());
            continue;
        }
        let Some((kind_text, number_text)) = row.item_key.split_once(':') else {
            plan.pruned.push(row.item_key.clone());
            continue;
        };
        let Ok(number) = number_text.parse::<u64>() else {
            plan.pruned.push(row.item_key.clone());
            continue;
        };
        let item_kind = match kind_text {
            "issue" => GitHubKind::Issue,
            "pr" => GitHubKind::Pr,
            _ => {
                plan.pruned.push(row.item_key.clone());
                continue;
            }
        };
        if item_kind != kind {
            plan.pruned.push(row.item_key.clone());
            continue;
        }

        let result = (|| -> Result<(), PollError> {
            let mut rebuild = row.page_etags.is_empty();
            if !rebuild {
                let usable = row
                    .page_etags
                    .keys()
                    .all(|url| comment_page_url(url, api_base, repo, number));
                if !usable {
                    rebuild = true;
                } else {
                    let mut all_not_modified = true;
                    for (url, etag) in &row.page_etags {
                        check_cancel(cancel)?;
                        plan.stats.requests.comments_requested += 1;
                        let mut request_headers = headers.clone();
                        request_headers.push(("If-None-Match", etag.clone()));
                        let response = transport.get(url, &request_headers)?;
                        match response.status {
                            304 => plan.stats.requests.comments_not_modified += 1,
                            200 => {
                                all_not_modified = false;
                                break;
                            }
                            404 | 410 => {
                                // The item may still exist; rebuilding its item
                                // payload below decides whether the row is gone.
                                all_not_modified = false;
                                break;
                            }
                            status => {
                                return Err(PollError::from_status(
                                    status,
                                    &response.headers,
                                    response.body,
                                ))
                            }
                        }
                    }
                    rebuild = !all_not_modified;
                    if all_not_modified
                        && !row.payload.is_empty()
                        && row.payload.len() % GITHUB_PAGE_SIZE == 0
                    {
                        let last_page = row
                            .page_etags
                            .keys()
                            .filter_map(|url| comment_page_number(url))
                            .max()
                            .unwrap_or(1);
                        let probe = format!(
                            "{comments_root}/{number}/comments?per_page={GITHUB_PAGE_SIZE}&page={}",
                            last_page.saturating_add(1)
                        );
                        check_cancel(cancel)?;
                        plan.stats.requests.comments_requested += 1;
                        let response = transport.get(&probe, &headers)?;
                        match response.status {
                            200 => {
                                let page: Vec<Value> = serde_json::from_slice(&response.body)
                                    .map_err(|error| PollError::Invalid(error.to_string()))?;
                                if !page.is_empty() {
                                    rebuild = true;
                                }
                            }
                            304 => {}
                            404 | 410 => {
                                // A gone trailing page is a change signal; the
                                // item fetch below distinguishes a gone item from a
                                // gone comment page.
                                rebuild = true;
                            }
                            status => {
                                return Err(PollError::from_status(
                                    status,
                                    &response.headers,
                                    response.body,
                                ))
                            }
                        }
                    }
                }
            }
            if !rebuild {
                return Ok(());
            }

            let item_url = format!(
                "{}/repos/{repo}/{}/{number}",
                api_base.trim_end_matches('/'),
                if item_kind == GitHubKind::Pr {
                    "pulls"
                } else {
                    "issues"
                }
            );
            check_cancel(cancel)?;
            let item_response = transport.get(&item_url, &headers)?;
            match item_response.status {
                404 | 410 => {
                    record_issue_metric("engram_ingest_issue_requests_total", stream, "error", 1);
                    plan.gone.push(row.item_key.clone());
                    plan.stats.items_gone += 1;
                    return Ok(());
                }
                200 => {
                    record_issue_metric("engram_ingest_issue_requests_total", stream, "ok", 1);
                }
                status => {
                    return Err(PollError::from_status(
                        status,
                        &item_response.headers,
                        item_response.body,
                    ))
                }
            }
            let item: Value = serde_json::from_slice(&item_response.body)
                .map_err(|error| PollError::Invalid(error.to_string()))?;
            let comment_count = if item_kind == GitHubKind::Issue {
                item.get("comments")
                    .and_then(Value::as_u64)
                    .map(|count| count as i32)
            } else {
                None
            };
            let first_url =
                format!("{comments_root}/{number}/comments?per_page={GITHUB_PAGE_SIZE}");
            let (comments, page_etags) = match github_comments_snapshot(
                transport,
                api_base,
                &headers,
                &first_url,
                repo,
                number,
                &mut plan.stats.requests,
                cancel,
            ) {
                Ok(snapshot) => snapshot,
                Err(PollError::Http {
                    status: 404 | 410, ..
                }) => {
                    // The item still exists but its comments endpoint is gone.
                    // Keep the last known row so reconciliation does not delete
                    // indexed comments; a later sweep retries it.
                    eprintln!(
                        "engram-ingest: {}: comment state gone; keeping cached row",
                        row.item_key
                    );
                    plan.stats.requests.comments_gone += 1;
                    record_issue_metric("engram_ingest_issue_comments_total", stream, "gone", 1);
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
            let issue = GitHubIssue::from_rest(&item, item_kind, &comments)?;
            plans.push(plan_github_issue(
                &issue,
                repo,
                stream.document_prefix.as_deref(),
                stream.chunk_size,
                stream.chunk_overlap,
            )?);
            plan.upserts.push(IssueCommentRow {
                item_key: row.item_key.clone(),
                fingerprint: fingerprint.clone(),
                page_etags,
                payload: comments,
                comment_count,
            });
            plan.stats.items_rebuilt += 1;
            Ok(())
        })();
        match result {
            Ok(()) => {}
            Err(PollError::Cancelled) => return Err(PollError::Cancelled),
            Err(error @ PollError::RateLimited { .. }) => return Err(error),
            Err(error) => plan.errors.push(error.to_string()),
        }
    }

    plan.stats.item_errors = plan.errors.len();
    plan.stats.requests.items_changed = plans.len();
    plan.stats.rows_pruned = plan.pruned.len();
    if !plans.is_empty() {
        plan.snapshot = Some(IssueSnapshot {
            plans,
            page_count: 0,
            item_count: 0,
            etag: None,
            last_updated: None,
            // The sweep is additive only: issue removal stays a full-pass
            // concern, and a gone row is pruned without planning deletes.
            deletions_allowed: false,
            page_etags: BTreeMap::new(),
            comment_row_keys: plan
                .upserts
                .iter()
                .map(|row| row.item_key.clone())
                .collect(),
            comment_rows: plan.upserts.clone(),
            stats: plan.stats.requests.clone(),
            mode: PollMode::Full,
            effective_limit: 0,
            delta_item_count: 0,
        });
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::HttpResponse;
    use std::sync::Mutex;

    #[derive(Default)]
    struct ScriptedTransport {
        responses: Mutex<Vec<Result<HttpResponse, PollError>>>,
        requests: Mutex<Vec<(String, BTreeMap<String, String>)>>,
        post_bodies: Mutex<Vec<Value>>,
    }

    impl ScriptedTransport {
        fn new(responses: Vec<HttpResponse>) -> Self {
            Self {
                responses: Mutex::new(responses.into_iter().map(Ok).collect()),
                requests: Mutex::new(Vec::new()),
                post_bodies: Mutex::new(Vec::new()),
            }
        }

        fn with_errors(responses: Vec<Result<HttpResponse, PollError>>) -> Self {
            Self {
                responses: Mutex::new(responses),
                requests: Mutex::new(Vec::new()),
                post_bodies: Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<(String, BTreeMap<String, String>)> {
            self.requests.lock().unwrap().clone()
        }

        fn post_bodies(&self) -> Vec<Value> {
            self.post_bodies.lock().unwrap().clone()
        }
    }

    impl HttpTransport for ScriptedTransport {
        fn get(&self, url: &str, headers: &[(&str, String)]) -> Result<HttpResponse, PollError> {
            self.requests.lock().unwrap().push((
                url.to_string(),
                headers
                    .iter()
                    .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
                    .collect(),
            ));
            self.responses.lock().unwrap().remove(0)
        }

        fn post_json(
            &self,
            url: &str,
            headers: &[(&str, String)],
            body: &Value,
        ) -> Result<HttpResponse, PollError> {
            self.post_bodies.lock().unwrap().push(body.clone());
            self.get(url, headers)
        }
    }

    fn response(status: u16, body: Value) -> HttpResponse {
        let body = serde_json::to_vec(&body).unwrap();
        HttpResponse {
            status,
            headers: BTreeMap::new(),
            body,
        }
    }

    fn github_item(number: u64, updated: &str) -> Value {
        json!({
            "number": number,
            "title": format!("Issue {number}"),
            "body": "A sufficiently long body for parity.",
            "state": "open",
            "labels": [],
            "user": {"login": "alice"},
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": updated,
            "comments": 0
        })
    }

    fn github_item_with_comments(number: u64, updated: &str, comments: u64) -> Value {
        let mut item = github_item(number, updated);
        item["comments"] = json!(comments);
        item
    }

    fn stream() -> IssueStream {
        IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100)
    }

    fn jira_stream() -> IssueStream {
        IssueStream::jira(
            "p",
            "p-issues",
            "https://jira.example",
            "a@example.com",
            "project = EX",
            "EX",
            100,
        )
    }

    #[test]
    fn github_paginates_and_records_the_page_count() {
        let mut first = response(200, json!([github_item(1, "2026-01-02T00:00:00Z")]));
        first.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/issues?state=all&per_page=100&sort=created&direction=desc&page=2>; rel=\"next\"".to_string(),
        );
        let mut first_again = response(200, json!([github_item(1, "2026-01-02T00:00:00Z")]));
        first_again.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/issues?state=all&per_page=100&sort=created&direction=desc&page=2>; rel=\"next\"".to_string(),
        );
        let transport = ScriptedTransport::new(vec![
            first,
            response(200, json!([github_item(2, "2026-01-03T00:00:00Z")])),
            first_again,
            response(200, json!([github_item(2, "2026-01-03T00:00:00Z")])),
        ]);
        let outcome = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            None,
        )
        .unwrap();
        let IssuePollOutcome::Snapshot(snapshot) = outcome else {
            panic!("expected snapshot");
        };
        assert_eq!(snapshot.page_count, 2);
        assert_eq!(snapshot.item_count, 2);
        assert_eq!(snapshot.etag, None);
        assert!(snapshot.deletions_allowed);
        assert_eq!(
            snapshot.last_updated.as_deref(),
            Some("2026-01-03T00:00:00Z")
        );
        let requests = transport.requests();
        assert!(requests[1].0.ends_with("page=2"));
    }

    #[test]
    fn github_etag_304_is_not_modified_for_a_single_page() {
        let mut not_modified = HttpResponse {
            status: 304,
            headers: BTreeMap::new(),
            body: Vec::new(),
        };
        not_modified
            .headers
            .insert("etag".to_string(), "\"abc\"".to_string());
        let transport = ScriptedTransport::new(vec![not_modified]);
        let cursor = IssueCursor {
            etag: Some("\"abc\"".to_string()),
            fingerprint: Some(stream_fingerprint(&stream())),
            page_count: 1,
            page_etags: BTreeMap::from([(list_url(), "\"abc\"".to_string())]),
            last_full_scan_at: Some(at("2026-01-02T00:00:00Z")),
            effective_limit: Some(stream_limit_i32(&stream())),
            ..IssueCursor::default()
        };
        let outcome = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
        )
        .unwrap();
        assert!(matches!(outcome, IssuePollOutcome::NotModified(_)));
        let requests = transport.requests();
        assert_eq!(
            requests[0].1.get("if-none-match").map(String::as_str),
            Some("\"abc\"")
        );
    }

    #[test]
    fn github_multi_page_snapshots_do_not_store_an_etag() {
        let mut first = response(200, json!([github_item(1, "2026-01-02T00:00:00Z")]));
        first
            .headers
            .insert("etag".to_string(), "\"abc\"".to_string());
        first.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/issues?state=all&per_page=100&sort=created&direction=desc&page=2>; rel=\"next\"".to_string(),
        );
        let mut first_again = response(200, json!([github_item(1, "2026-01-02T00:00:00Z")]));
        first_again.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/issues?state=all&per_page=100&sort=created&direction=desc&page=2>; rel=\"next\"".to_string(),
        );
        let transport = ScriptedTransport::new(vec![
            first,
            response(200, json!([github_item(2, "2026-01-03T00:00:00Z")])),
            first_again,
            response(200, json!([github_item(2, "2026-01-03T00:00:00Z")])),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            None,
        )
        .unwrap() else {
            panic!("expected snapshot");
        };
        assert_eq!(snapshot.etag, None);
    }

    #[test]
    fn github_limit_truncation_is_an_error_not_a_delete() {
        let mut first = response(200, json!([github_item(1, "2026-01-02T00:00:00Z")]));
        first.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/issues?state=all&per_page=1&sort=created&direction=desc&page=2>; rel=\"next\"".to_string(),
        );
        let transport = ScriptedTransport::new(vec![
            first,
            response(200, json!([github_item(2, "2026-01-03T00:00:00Z")])),
        ]);
        let mut stream = stream();
        stream.limit = 1;
        let error =
            poll_github(&transport, "token", "https://api.github.com", &stream, None).unwrap_err();
        assert!(matches!(error, PollError::Truncated(1)));
    }

    #[test]
    fn rate_limit_is_transient_and_carries_retry_after() {
        let mut response = HttpResponse {
            status: 429,
            headers: BTreeMap::new(),
            body: b"{}".to_vec(),
        };
        response
            .headers
            .insert("retry-after".to_string(), "7".to_string());
        let transport = ScriptedTransport::new(vec![response]);
        let error = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            None,
        )
        .unwrap_err();
        assert!(error.is_transient());
        assert_eq!(error.retry_after(), Some(Duration::from_secs(7)));
    }

    #[test]
    fn provider_failure_aborts_before_a_snapshot_is_returned() {
        let transport =
            ScriptedTransport::with_errors(vec![Err(PollError::Transport("timeout".to_string()))]);
        let error = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            None,
        )
        .unwrap_err();
        assert!(error.is_transient());
    }

    #[test]
    fn github_filters_prs_out_of_issue_streams() {
        let issue = github_item(1, "2026-01-02T00:00:00Z");
        let mut pr = github_item(2, "2026-01-03T00:00:00Z");
        pr["pull_request"] = json!({"merged_at": null});
        let transport = ScriptedTransport::new(vec![response(200, json!([issue, pr]))]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            None,
        )
        .unwrap() else {
            panic!("expected snapshot");
        };
        assert_eq!(snapshot.item_count, 1);
        assert_eq!(snapshot.plans.len(), 1);
        assert_eq!(snapshot.plans[0].relative_path, "issue/1");
    }

    #[test]
    fn jira_paginates_with_next_page_token() {
        let transport = ScriptedTransport::new(vec![
            response(
                200,
                json!({
                    "issues": [{"key": "EX-1", "fields": {"summary": "S", "description": {"type": "doc", "content": []}, "status": {"name": "Open"}, "issuetype": {"name": "Story"}, "created": "2026-01-01T00:00:00.000+0000", "updated": "2026-01-02T00:00:00.000+0000"}}],
                    "isLast": false,
                    "nextPageToken": "next"
                }),
            ),
            response(
                200,
                json!({
                    "issues": [{"key": "EX-2", "fields": {"summary": "S2", "description": {"type": "doc", "content": []}, "status": {"name": "Done"}, "issuetype": {"name": "Task"}, "created": "2026-01-01T00:00:00.000+0000", "updated": "2026-01-03T00:00:00.000+0000"}}],
                    "isLast": true
                }),
            ),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) =
            poll_jira(&transport, "token", &jira_stream(), None).unwrap()
        else {
            panic!("expected snapshot");
        };
        assert_eq!(snapshot.page_count, 2);
        assert_eq!(snapshot.item_count, 2);
        assert_eq!(
            snapshot.last_updated.as_deref(),
            Some("2026-01-03T00:00:00.000+0000")
        );
    }

    #[test]
    fn jira_limit_truncation_is_an_error() {
        let transport = ScriptedTransport::new(vec![response(
            200,
            json!({
                "issues": [{"key": "EX-1", "fields": {"summary": "S", "description": {"type": "doc", "content": []}, "status": {"name": "Open"}, "issuetype": {"name": "Story"}}}],
                "isLast": false,
                "nextPageToken": "next"
            }),
        )]);
        let mut stream = jira_stream();
        stream.limit = 1;
        let error = poll_jira(&transport, "token", &stream, None).unwrap_err();
        assert!(matches!(error, PollError::Truncated(1)));
    }

    #[test]
    fn poll_entrypoints_wrap_and_route_every_provider() {
        let transport = ScriptedTransport::new(vec![response(200, json!([]))]);
        let IssuePollOutcome::Snapshot(snapshot) =
            poll_issue_stream(&transport, "token", &stream(), None).unwrap()
        else {
            panic!("expected snapshot");
        };
        assert_eq!(snapshot.page_count, 1);

        for stream in [stream(), jira_stream(), discussion_stream(), board_stream()] {
            let error = poll_issue_stream_with_cancel(&transport, "token", &stream, None, &|| true)
                .expect_err("cancel before the first request");
            assert!(matches!(error, PollError::Cancelled));
        }
    }

    #[test]
    fn provider_entrypoint_checks_cancel_before_returning_not_modified() {
        let transport = ScriptedTransport::new(vec![HttpResponse {
            status: 304,
            headers: BTreeMap::new(),
            body: Vec::new(),
        }]);
        let cursor = IssueCursor {
            etag: Some("\"v1\"".to_string()),
            fingerprint: Some(stream_fingerprint(&stream())),
            page_count: 1,
            page_etags: BTreeMap::from([(list_url(), "\"v1\"".to_string())]),
            last_full_scan_at: Some(at("2026-01-02T00:00:00Z")),
            effective_limit: Some(stream_limit_i32(&stream())),
            ..Default::default()
        };
        let cancel = || !transport.requests().is_empty();
        let error = poll_github_with_cancel(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
            &cancel,
        )
        .expect_err("cancel before a 304 result");
        assert!(matches!(error, PollError::Cancelled));
    }

    #[test]
    fn provider_entrypoint_checks_cancel_before_returning_a_snapshot() {
        let transport = ScriptedTransport::new(vec![response(200, json!([]))]);
        let cancel = || !transport.requests().is_empty();
        let error = poll_github_with_cancel(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            None,
            &cancel,
        )
        .expect_err("cancel after the empty page");
        assert!(matches!(error, PollError::Cancelled));
    }

    #[test]
    fn cancellation_after_an_empty_page_returns_no_snapshot() {
        let transport = ScriptedTransport::new(vec![response(200, json!([]))]);
        let cancel = || !transport.requests().is_empty();
        let error = poll_issue_stream_with_cancel(&transport, "token", &stream(), None, &cancel)
            .expect_err("cancel after the empty page");
        assert!(matches!(error, PollError::Cancelled));
    }

    #[test]
    fn board_cancellation_stops_inside_the_second_pass() {
        let transport = ScriptedTransport::new(vec![
            response(200, board_page(vec![board_node(130, "Done")], false, None)),
            response(
                200,
                board_page(vec![board_node(130, "Done")], true, Some("c1")),
            ),
            response(200, board_page(vec![board_node(131, "Next")], false, None)),
        ]);
        let cancel = || transport.requests().len() >= 2;
        let error = poll_board_with_cancel(&transport, "token", &board_stream(), &cancel)
            .expect_err("cancel inside the stability pass");
        assert!(matches!(error, PollError::Cancelled));
        assert_eq!(transport.requests().len(), 2);
    }

    #[test]
    fn comment_pagination_is_cancellable() {
        let mut comments = response(
            200,
            json!([{"id": 1, "body": "A long enough comment.", "author_association": "MEMBER", "user": {"login": "alice"}}]),
        );
        comments.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/issues/1/comments?per_page=100&page=2>; rel=\"next\"".to_string(),
        );
        let transport = ScriptedTransport::new(vec![
            response(
                200,
                json!([github_item_with_comments(1, "2026-01-02T00:00:00Z", 1)]),
            ),
            comments,
        ]);
        let cancel = || transport.requests().len() >= 2;
        let error = poll_github_with_cancel(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            None,
            &cancel,
        )
        .expect_err("cancel between comment pages");
        assert!(matches!(error, PollError::Cancelled));
        assert_eq!(transport.requests().len(), 2);
    }

    #[test]
    fn discussion_identity_pass_is_cancellable() {
        let transport = ScriptedTransport::new(vec![
            response(
                200,
                discussions_page(vec![discussion_node(2)], true, Some("c1")),
            ),
            response(200, discussions_page(vec![discussion_node(1)], false, None)),
            response(
                200,
                discussions_page(vec![discussion_node(2)], true, Some("c1")),
            ),
        ]);
        let cancel = || transport.requests().len() >= 3;
        let error =
            poll_discussions_with_cancel(&transport, "token", &discussion_stream(), None, &cancel)
                .expect_err("cancel inside the identity pass");
        assert!(matches!(error, PollError::Cancelled));
        assert_eq!(transport.requests().len(), 3);
    }

    #[test]
    fn github_cancellation_stops_before_the_next_page() {
        let mut first = response(200, json!([github_item(1, "2026-01-02T00:00:00Z")]));
        first.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/issues?state=all&per_page=100&sort=created&direction=desc&page=2>; rel=\"next\"".to_string(),
        );
        let transport = ScriptedTransport::new(vec![
            first,
            response(200, json!([github_item(2, "2026-01-03T00:00:00Z")])),
        ]);
        let cancel = || !transport.requests().is_empty();
        let error = poll_github_with_cancel(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            None,
            &cancel,
        )
        .expect_err("cancel after the first page");
        assert!(matches!(error, PollError::Cancelled));
        assert_eq!(transport.requests().len(), 1);
    }

    #[test]
    fn board_cancellation_stops_before_the_second_pass() {
        let transport = ScriptedTransport::new(vec![response(
            200,
            board_page(vec![board_node(130, "Done")], false, None),
        )]);
        let cancel = || !transport.requests().is_empty();
        let error = poll_board_with_cancel(&transport, "token", &board_stream(), &cancel)
            .expect_err("cancel before the stability pass");
        assert!(matches!(error, PollError::Cancelled));
        assert_eq!(transport.requests().len(), 1);
    }

    #[test]
    fn github_identity_pass_cancellation_is_checked_before_its_first_request() {
        let mut first = response(200, json!([github_item(1, "2026-01-02T00:00:00Z")]));
        first.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/issues?state=all&per_page=100&sort=created&direction=desc&page=2>; rel=\"next\"".to_string(),
        );
        // Two pages complete the first pass; no response is needed after the
        // cancellation check in the identity pass.
        let transport = ScriptedTransport::new(vec![
            first,
            response(200, json!([github_item(2, "2026-01-03T00:00:00Z")])),
        ]);
        let cancel = || transport.requests().len() >= 2;
        let error = poll_github_with_cancel(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            None,
            &cancel,
        )
        .expect_err("cancel before the identity pass");
        assert!(matches!(error, PollError::Cancelled));
        assert_eq!(transport.requests().len(), 2);
    }

    #[test]
    fn jira_cancellation_stops_before_the_next_page() {
        let transport = ScriptedTransport::new(vec![
            response(
                200,
                json!({"issues": [], "isLast": false, "nextPageToken": "next"}),
            ),
            response(200, json!({"issues": [], "isLast": true})),
        ]);
        let cancel = || !transport.requests().is_empty();
        let error = poll_jira_with_cancel(&transport, "token", &jira_stream(), None, &cancel)
            .expect_err("cancel after the first page");
        assert!(matches!(error, PollError::Cancelled));
        assert_eq!(transport.requests().len(), 1);
    }

    #[test]
    fn discussion_cancellation_stops_before_the_next_page() {
        let transport = ScriptedTransport::new(vec![response(
            200,
            discussions_page(vec![discussion_node(1)], true, Some("c1")),
        )]);
        let cancel = || !transport.requests().is_empty();
        let error =
            poll_discussions_with_cancel(&transport, "token", &discussion_stream(), None, &cancel)
                .expect_err("cancel after the first page");
        assert!(matches!(error, PollError::Cancelled));
        assert_eq!(transport.requests().len(), 1);
    }

    #[test]
    fn github_comments_cancellation_stops_before_the_request() {
        let transport = ScriptedTransport::default();
        let cancel = || true;
        let error = github_comments(
            &transport,
            "https://api.github.com",
            &github_headers("token"),
            "org/repo",
            1,
            &cancel,
        )
        .expect_err("cancel before the comment request");
        assert!(matches!(error, PollError::Cancelled));
        assert!(transport.requests().is_empty());
    }

    #[test]
    fn next_link_parser_handles_multiple_relations() {
        let header =
            "<https://api.github.com/a>; rel=\"prev\", <https://api.github.com/b>; rel=\"next\"";
        assert_eq!(
            next_link(header).as_deref(),
            Some("https://api.github.com/b")
        );
        assert_eq!(next_link("<https://x>; rel=\"last\""), None);
    }

    #[test]
    fn source_identity_is_stable_per_stream() {
        let github = stream();
        assert!(github.identity().starts_with("github:org/repo:issue:"));
        let record = github.source_record();
        assert_eq!(record.source_kind, "github_issue");
        assert_eq!(record.document_format, "issue");
        let jira = jira_stream();
        assert!(jira.identity().starts_with("jira:https://jira.example:EX:"));
        let mut other = jira.clone();
        other.jira_jql = Some("project = OTHER".to_string());
        assert_ne!(jira.identity(), other.identity());
    }

    #[test]
    fn streams_validate_required_fields() {
        let mut github = stream();
        github.repo = None;
        assert!(matches!(github.validate(), Err(PollError::Invalid(_))));
        let mut jira = jira_stream();
        jira.jira_jql = None;
        assert!(matches!(jira.validate(), Err(PollError::Invalid(_))));
    }

    #[test]
    fn graphql_queries_are_brace_balanced() {
        for (name, query) in [
            ("DISCUSSIONS_QUERY", DISCUSSIONS_QUERY),
            ("PROJECTS_QUERY", PROJECTS_QUERY),
        ] {
            let mut depth = 0i32;
            for character in query.chars() {
                match character {
                    '{' => depth += 1,
                    '}' => depth -= 1,
                    _ => {}
                }
                assert!(depth >= 0, "{name} closes a block before opening it");
            }
            assert_eq!(depth, 0, "{name} is not brace-balanced");
        }
    }

    #[test]
    fn jira_query_file_is_read_at_poll_time_and_skips_comments() {
        let dir = std::env::temp_dir().join(format!(
            "engram-ingest-jql-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("keys.txt");
        std::fs::write(&path, "# comment\nABC-1\n\nABC-2\n").expect("keys");
        let mut stream = jira_stream();
        stream.jira_jql = None;
        stream.jira_jql_file = Some(path.to_string_lossy().to_string());
        stream.jira_jql_template = Some("key in ({keys}) order by updated desc".to_string());
        assert_eq!(
            effective_jira_jql(&stream).unwrap(),
            "key in (ABC-1, ABC-2) order by updated desc"
        );
        // Editing the file is observed on the next poll without a restart.
        std::fs::write(&path, "ABC-3\n").expect("keys");
        assert_eq!(
            effective_jira_jql(&stream).unwrap(),
            "key in (ABC-3) order by updated desc"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn base64_matches_standard_encoding() {
        assert_eq!(base64_basic("a@b.c", "token"), "YUBiLmM6dG9rZW4=");
        assert_eq!(base64_basic("ab", "c"), "YWI6Yw==");
    }

    #[test]
    fn transient_classification_and_retry_after_cover_all_variants() {
        assert!(PollError::Transport("x".into()).is_transient());
        assert!(PollError::RateLimited { retry_after: None }.is_transient());
        assert!(PollError::Unstable("changed".into()).is_transient());
        assert!(PollError::Http {
            status: 500,
            body: String::new()
        }
        .is_transient());
        assert!(!PollError::Http {
            status: 404,
            body: String::new()
        }
        .is_transient());
        assert!(!PollError::Invalid("x".into()).is_transient());
        assert_eq!(
            PollError::Http {
                status: 404,
                body: String::new()
            }
            .retry_after(),
            None
        );
    }

    #[test]
    fn status_classification_handles_rate_limit_variants() {
        let mut exhausted = BTreeMap::new();
        exhausted.insert("x-ratelimit-remaining".to_string(), "0".to_string());
        assert!(matches!(
            PollError::from_status(403, &exhausted, Vec::new()),
            PollError::RateLimited { .. }
        ));
        let mut retry = BTreeMap::new();
        retry.insert("retry-after".to_string(), "9".to_string());
        assert!(matches!(
            PollError::from_status(403, &retry, Vec::new()),
            PollError::RateLimited {
                retry_after: Some(_)
            }
        ));
        assert!(matches!(
            PollError::from_status(403, &BTreeMap::new(), Vec::new()),
            PollError::Http { status: 403, .. }
        ));
        let secondary = PollError::from_status(
            403,
            &BTreeMap::new(),
            b"You have exceeded a secondary rate limit".to_vec(),
        );
        assert!(secondary.is_transient());
        assert_eq!(secondary.retry_after(), Some(Duration::from_secs(60)));
        let body = "x".repeat(400);
        let error = PollError::from_status(500, &BTreeMap::new(), body.into_bytes());
        match error {
            PollError::Http { body, .. } => assert_eq!(body.chars().count(), 300),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn github_comments_paginate() {
        let mut comments_page = response(
            200,
            json!([{
                "id": 1,
                "body": "A long enough first comment.",
                "author_association": "MEMBER",
                "user": {"login": "alice"}
            }]),
        );
        comments_page.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/issues/1/comments?per_page=100&page=2>; rel=\"next\"".to_string(),
        );
        let transport = ScriptedTransport::new(vec![
            response(
                200,
                json!([github_item_with_comments(1, "2026-01-02T00:00:00Z", 1)]),
            ),
            comments_page,
            response(
                200,
                json!([{
                    "id": 2,
                    "body": "A long enough second comment.",
                    "author_association": "OWNER",
                    "user": {"login": "bob"}
                }]),
            ),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            None,
        )
        .unwrap() else {
            panic!("expected snapshot");
        };
        assert_eq!(snapshot.plans.len(), 1);
        assert_eq!(snapshot.plans[0].calls.len(), 3);
        assert_eq!(
            snapshot.plans[0].calls[2].document_id,
            "repo-issue-1-comment1"
        );
    }

    #[test]
    fn github_comment_fetch_failure_aborts_the_snapshot() {
        let transport = ScriptedTransport::new(vec![
            response(
                200,
                json!([github_item_with_comments(1, "2026-01-02T00:00:00Z", 1)]),
            ),
            response(500, json!({"message": "comments"})),
        ]);
        let error = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            None,
        )
        .unwrap_err();
        assert!(matches!(error, PollError::Http { status: 500, .. }));
    }

    #[test]
    fn jira_http_and_parse_failures_are_poll_errors() {
        let transport = ScriptedTransport::new(vec![response(500, json!({"message": "boom"}))]);
        let error = poll_jira(&transport, "token", &jira_stream(), None).unwrap_err();
        assert!(matches!(error, PollError::Http { status: 500, .. }));

        let transport = ScriptedTransport::new(vec![HttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: b"not json".to_vec(),
        }]);
        let error = poll_jira(&transport, "token", &jira_stream(), None).unwrap_err();
        assert!(matches!(error, PollError::Invalid(_)));
    }

    #[test]
    fn provider_names_and_pr_streams() {
        assert_eq!(IssueProvider::GitHub.as_str(), "github");
        assert_eq!(IssueProvider::Jira.as_str(), "jira");
        let pr = IssueStream::github("p", "b", "o/r", GitHubKind::Pr, Some("gh"), 10)
            .with_document_prefix(Some("gh"));
        assert_eq!(pr.source_kind, "github_pr");
        assert_eq!(pr.document_prefix.as_deref(), Some("gh"));
    }

    #[test]
    fn validation_rejects_zero_limit_and_missing_kind() {
        let mut zero = stream();
        zero.limit = 0;
        assert!(matches!(zero.validate(), Err(PollError::Invalid(_))));
        let mut missing_kind = stream();
        missing_kind.github_kind = None;
        assert!(matches!(
            missing_kind.validate(),
            Err(PollError::Invalid(_))
        ));
    }

    #[test]
    fn invalid_json_list_is_a_poll_error() {
        let transport = ScriptedTransport::new(vec![HttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: b"not json".to_vec(),
        }]);
        let error = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            None,
        )
        .unwrap_err();
        assert!(matches!(error, PollError::Invalid(_)));
    }

    #[test]
    fn pr_streams_use_pulls_and_read_top_level_merged_at() {
        let mut pr = github_item(1, "2026-01-02T00:00:00Z");
        pr["merged_at"] = json!("2026-01-03T00:00:00Z");
        pr["state"] = json!("closed");
        let transport =
            ScriptedTransport::new(vec![response(200, json!([pr])), response(200, json!([]))]);
        let mut pr_stream = stream();
        pr_stream.github_kind = Some(GitHubKind::Pr);
        pr_stream.source_kind = "github_pr".to_string();
        let IssuePollOutcome::Snapshot(snapshot) = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &pr_stream,
            None,
        )
        .unwrap() else {
            panic!("expected snapshot");
        };
        assert!(transport.requests()[0].0.contains("/pulls"));
        assert_eq!(snapshot.item_count, 1);
        assert_eq!(snapshot.plans[0].calls[0].metadata["state"], "merged");
    }

    #[test]
    fn issue_limit_counts_only_issues_not_prs() {
        let mut pr = github_item(2, "2026-01-03T00:00:00Z");
        pr["pull_request"] = json!({"merged_at": null});
        let mut issue_stream = stream();
        issue_stream.limit = 1;
        let transport = ScriptedTransport::new(vec![response(
            200,
            json!([github_item(1, "2026-01-02T00:00:00Z"), pr]),
        )]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &issue_stream,
            None,
        )
        .unwrap() else {
            panic!("expected snapshot");
        };
        assert_eq!(snapshot.item_count, 1);
        assert_eq!(snapshot.plans.len(), 1);
    }

    #[test]
    fn jira_missing_issues_is_invalid_not_an_empty_snapshot() {
        let transport = ScriptedTransport::new(vec![response(200, json!({"isLast": true}))]);
        let error = poll_jira(&transport, "token", &jira_stream(), None).unwrap_err();
        assert!(matches!(error, PollError::Invalid(_)));
    }

    #[test]
    fn jira_false_is_last_without_a_token_is_invalid() {
        let transport = ScriptedTransport::new(vec![response(
            200,
            json!({
                "issues": [{"key": "EX-1", "fields": {"summary": "S", "description": {"type": "doc", "content": []}, "status": {"name": "Open"}, "issuetype": {"name": "Story"}}}],
                "isLast": false
            }),
        )]);
        let error = poll_jira(&transport, "token", &jira_stream(), None).unwrap_err();
        assert!(matches!(error, PollError::Invalid(_)));
    }

    #[test]
    fn cross_origin_next_link_is_rejected() {
        let mut first = response(200, json!([github_item(1, "2026-01-02T00:00:00Z")]));
        first.headers.insert(
            "link".to_string(),
            "<https://evil.example/next>; rel=\"next\"".to_string(),
        );
        let transport = ScriptedTransport::new(vec![first]);
        let error = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            None,
        )
        .unwrap_err();
        assert!(matches!(error, PollError::Invalid(_)));
    }

    #[test]
    fn cross_origin_comment_link_is_rejected() {
        let mut comments_page = response(
            200,
            json!([{
                "id": 1,
                "body": "A long enough first comment.",
                "author_association": "MEMBER",
                "user": {"login": "alice"}
            }]),
        );
        comments_page.headers.insert(
            "link".to_string(),
            "<https://evil.example/comments-next>; rel=\"next\"".to_string(),
        );
        let transport = ScriptedTransport::new(vec![
            response(
                200,
                json!([github_item_with_comments(1, "2026-01-02T00:00:00Z", 1)]),
            ),
            comments_page,
        ]);
        let error = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            None,
        )
        .unwrap_err();
        assert!(matches!(error, PollError::Invalid(_)));
    }

    #[test]
    fn jira_empty_page_with_a_token_continues() {
        let transport = ScriptedTransport::new(vec![
            response(
                200,
                json!({"issues": [], "isLast": false, "nextPageToken": "next"}),
            ),
            response(
                200,
                json!({
                    "issues": [{"key": "EX-1", "fields": {"summary": "S", "description": {"type": "doc", "content": []}, "status": {"name": "Open"}, "issuetype": {"name": "Story"}, "updated": "2026-01-02T00:00:00.000+0000"}}],
                    "isLast": true
                }),
            ),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) =
            poll_jira(&transport, "token", &jira_stream(), None).unwrap()
        else {
            panic!("expected snapshot");
        };
        assert_eq!(snapshot.item_count, 1);
        assert_eq!(snapshot.page_count, 2);
    }

    #[test]
    fn jira_empty_page_without_a_token_is_invalid() {
        let transport =
            ScriptedTransport::new(vec![response(200, json!({"issues": [], "isLast": false}))]);
        let error = poll_jira(&transport, "token", &jira_stream(), None).unwrap_err();
        assert!(matches!(error, PollError::Invalid(_)));
    }

    #[test]
    fn jira_non_boolean_is_last_is_invalid() {
        let transport =
            ScriptedTransport::new(vec![response(200, json!({"issues": [], "isLast": "yes"}))]);
        let error = poll_jira(&transport, "token", &jira_stream(), None).unwrap_err();
        assert!(matches!(error, PollError::Invalid(_)));
    }

    #[test]
    fn jira_default_and_explicit_prefix_share_identity() {
        let default = jira_stream();
        let explicit = jira_stream().with_document_prefix(Some("jira"));
        assert_eq!(default.identity(), explicit.identity());
        assert_eq!(stream_fingerprint(&default), stream_fingerprint(&explicit));
    }

    #[test]
    fn unstable_multi_page_snapshot_disables_deletions() {
        let mut first = response(200, json!([github_item(1, "2026-01-02T00:00:00Z")]));
        first
            .headers
            .insert("etag".to_string(), "\"p1\"".to_string());
        first.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/issues?state=all&per_page=100&sort=created&direction=desc&page=2>; rel=\"next\"".to_string(),
        );
        let mut first_again = response(200, json!([github_item(1, "2026-01-02T00:00:00Z")]));
        first_again.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/issues?state=all&per_page=100&sort=created&direction=desc&page=2>; rel=\"next\"".to_string(),
        );
        let mut second = response(200, json!([github_item(2, "2026-01-03T00:00:00Z")]));
        second
            .headers
            .insert("etag".to_string(), "\"p2\"".to_string());
        let transport = ScriptedTransport::new(vec![
            first,
            second,
            first_again,
            response(200, json!([github_item(99, "2026-01-04T00:00:00Z")])),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            None,
        )
        .unwrap() else {
            panic!("expected snapshot");
        };
        assert!(!snapshot.deletions_allowed);
        assert!(
            snapshot.page_etags.is_empty(),
            "an unstable snapshot must not cache page ETags"
        );
    }

    #[test]
    fn repeated_jira_continuation_token_is_rejected() {
        let transport = ScriptedTransport::new(vec![
            response(
                200,
                json!({"issues": [], "isLast": false, "nextPageToken": "same"}),
            ),
            response(
                200,
                json!({"issues": [], "isLast": false, "nextPageToken": "same"}),
            ),
        ]);
        let error = poll_jira(&transport, "token", &jira_stream(), None).unwrap_err();
        assert!(matches!(error, PollError::Invalid(_)));
    }

    #[test]
    fn bank_streams_reject_shared_jira_prefixes_and_duplicate_identities() {
        let a = jira_stream();
        let b = jira_stream();
        assert!(validate_bank_streams(&[a.clone(), b]).is_err());
        let b = jira_stream().with_document_prefix(Some("other"));
        assert!(validate_bank_streams(&[a, b]).is_ok());
        let first = stream();
        let second = stream();
        assert!(validate_bank_streams(&[first, second]).is_err());
    }

    #[test]
    fn rate_limit_reset_is_used_when_retry_after_is_absent() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut headers = BTreeMap::new();
        headers.insert("x-ratelimit-remaining".to_string(), "0".to_string());
        headers.insert("x-ratelimit-reset".to_string(), (now + 60).to_string());
        let error = PollError::from_status(403, &headers, Vec::new());
        let retry = error.retry_after().expect("reset deadline");
        assert!(retry >= Duration::from_secs(55) && retry <= Duration::from_secs(60));
    }

    fn discussion_node(number: u64) -> Value {
        json!({
            "number": number,
            "title": format!("Discussion {number}"),
            "body": "A sufficiently long discussion body for parity.",
            "category": {"name": "Ideas"},
            "author": {"login": "alice"},
            "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-02T00:00:00Z",
            "comments": {"nodes": []}
        })
    }

    fn discussions_page(nodes: Vec<Value>, has_next: bool, cursor: Option<&str>) -> Value {
        json!({
            "data": {"repository": {"discussions": {
                "pageInfo": {"hasNextPage": has_next, "endCursor": cursor},
                "nodes": nodes
            }}}
        })
    }

    fn discussion_stream() -> IssueStream {
        IssueStream::github_discussions("p", "p-issues", "praxis-proxy/praxis", None, 100)
    }

    #[test]
    fn discussion_polling_produces_the_python_ids() {
        let transport = ScriptedTransport::new(vec![response(
            200,
            discussions_page(vec![discussion_node(1562)], false, None),
        )]);
        let IssuePollOutcome::Snapshot(snapshot) =
            poll_discussions(&transport, "token", &discussion_stream(), None).unwrap()
        else {
            panic!("expected snapshot");
        };
        assert_eq!(snapshot.item_count, 1);
        assert_eq!(
            snapshot.plans[0].calls[0].document_id,
            "praxis-discussion-1562"
        );
        assert_eq!(snapshot.plans[0].calls[0].metadata["kind"], "discussion");
        assert!(snapshot.deletions_allowed);
    }

    #[test]
    fn discussion_pagination_requires_matching_two_passes_for_deletes() {
        let transport = ScriptedTransport::new(vec![
            response(
                200,
                discussions_page(vec![discussion_node(2)], true, Some("c1")),
            ),
            response(200, discussions_page(vec![discussion_node(1)], false, None)),
            response(
                200,
                discussions_page(vec![discussion_node(2)], true, Some("c1")),
            ),
            response(200, discussions_page(vec![discussion_node(1)], false, None)),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) =
            poll_discussions(&transport, "token", &discussion_stream(), None).unwrap()
        else {
            panic!("expected snapshot");
        };
        assert_eq!(snapshot.page_count, 2);
        assert!(snapshot.deletions_allowed);
        let bodies = transport.post_bodies();
        assert_eq!(bodies[0]["variables"]["first"], 100);
        assert!(bodies[0]["variables"]["after"].is_null());
        assert_eq!(bodies[1]["variables"]["after"], "c1");

        let transport = ScriptedTransport::new(vec![
            response(
                200,
                discussions_page(vec![discussion_node(2)], true, Some("c1")),
            ),
            response(200, discussions_page(vec![discussion_node(1)], false, None)),
            response(
                200,
                discussions_page(vec![discussion_node(2)], true, Some("c1")),
            ),
            response(
                200,
                discussions_page(vec![discussion_node(99)], false, None),
            ),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) =
            poll_discussions(&transport, "token", &discussion_stream(), None).unwrap()
        else {
            panic!("expected snapshot");
        };
        assert!(!snapshot.deletions_allowed);
    }

    #[test]
    fn discussion_limit_truncation_disables_deletes_without_failing() {
        let mut stream = discussion_stream();
        stream.limit = 1;
        let transport = ScriptedTransport::new(vec![response(
            200,
            discussions_page(vec![discussion_node(2)], true, Some("c1")),
        )]);
        let IssuePollOutcome::Snapshot(snapshot) =
            poll_discussions(&transport, "token", &stream, None).unwrap()
        else {
            panic!("expected snapshot");
        };
        assert_eq!(snapshot.item_count, 1);
        assert!(!snapshot.deletions_allowed);
    }

    #[test]
    fn graphql_errors_and_null_repository_are_not_empty_snapshots() {
        let transport = ScriptedTransport::new(vec![response(
            200,
            json!({"errors": [{"type": "RATE_LIMITED", "message": "slow down"}]}),
        )]);
        let error = poll_discussions(&transport, "token", &discussion_stream(), None).unwrap_err();
        assert!(matches!(error, PollError::RateLimited { .. }));

        let transport = ScriptedTransport::new(vec![response(
            200,
            json!({"errors": [{"message": "You have exceeded a secondary rate limit"}]}),
        )]);
        let error = poll_discussions(&transport, "token", &discussion_stream(), None).unwrap_err();
        assert!(matches!(error, PollError::RateLimited { .. }));

        let transport = ScriptedTransport::new(vec![response(
            200,
            json!({"errors": [{"type": "NOT_FOUND", "message": "missing"}], "data": {"repository": null}}),
        )]);
        let error = poll_discussions(&transport, "token", &discussion_stream(), None).unwrap_err();
        assert!(matches!(error, PollError::Invalid(_)));

        let transport =
            ScriptedTransport::new(vec![response(200, json!({"data": {"repository": null}}))]);
        let error = poll_discussions(&transport, "token", &discussion_stream(), None).unwrap_err();
        assert!(matches!(error, PollError::Invalid(_)));
    }

    #[test]
    fn missing_page_info_is_not_a_complete_snapshot() {
        let transport = ScriptedTransport::new(vec![response(
            200,
            json!({"data": {"repository": {"discussions": {"nodes": []}}}}),
        )]);
        let error = poll_discussions(&transport, "token", &discussion_stream(), None).unwrap_err();
        assert!(matches!(error, PollError::Invalid(_)));

        let transport = ScriptedTransport::new(vec![response(
            200,
            json!({"data": {"organization": {"projectV2": {
                "title": "Board",
                "items": {"nodes": []}
            }}}}),
        )]);
        let error = poll_board(&transport, "token", &board_stream()).unwrap_err();
        assert!(matches!(error, PollError::Invalid(_)));
    }

    #[test]
    fn null_connection_nodes_are_skipped() {
        let transport = ScriptedTransport::new(vec![response(
            200,
            discussions_page(vec![Value::Null], false, None),
        )]);
        let IssuePollOutcome::Snapshot(snapshot) =
            poll_discussions(&transport, "token", &discussion_stream(), None).unwrap()
        else {
            panic!("expected snapshot");
        };
        assert_eq!(snapshot.item_count, 0);
        assert!(snapshot.plans.is_empty());

        let transport = ScriptedTransport::new(vec![
            response(200, board_page(vec![Value::Null], false, None)),
            response(200, board_page(vec![Value::Null], false, None)),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) =
            poll_board(&transport, "token", &board_stream()).unwrap()
        else {
            panic!("expected snapshot");
        };
        assert_eq!(snapshot.item_count, 0);
        assert!(snapshot.plans[0].calls[0]
            .content
            .contains("Total items: 0"));
    }

    #[test]
    fn second_pass_truncation_disables_deletes_without_failing() {
        let mut stream = discussion_stream();
        stream.limit = 2;
        let transport = ScriptedTransport::new(vec![
            response(
                200,
                discussions_page(vec![discussion_node(2)], true, Some("c1")),
            ),
            response(200, discussions_page(vec![discussion_node(1)], false, None)),
            response(
                200,
                discussions_page(
                    vec![discussion_node(2), discussion_node(1)],
                    true,
                    Some("c2"),
                ),
            ),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) =
            poll_discussions(&transport, "token", &stream, None).unwrap()
        else {
            panic!("expected snapshot");
        };
        assert_eq!(snapshot.item_count, 2);
        assert!(!snapshot.deletions_allowed);
    }

    fn board_node(number: u64, status: &str) -> Value {
        json!({
            "content": {"number": number, "title": format!("Item {number}"), "repository": {"name": "praxis"}},
            "fieldValues": {"nodes": [{"name": status, "field": {"name": "Status"}}]}
        })
    }

    fn board_page(nodes: Vec<Value>, has_next: bool, cursor: Option<&str>) -> Value {
        json!({
            "data": {"organization": {"projectV2": {
                "title": "Praxis Policy Engine (PPE)",
                "shortDescription": null,
                "items": {
                    "pageInfo": {"hasNextPage": has_next, "endCursor": cursor},
                    "nodes": nodes
                }
            }}}
        })
    }

    fn board_stream() -> IssueStream {
        IssueStream::github_project("p", "p-issues", "praxis-proxy", 9, None)
    }

    #[test]
    fn board_polling_paginates_and_keeps_the_one_document_contract() {
        let transport = ScriptedTransport::new(vec![
            response(
                200,
                board_page(vec![board_node(130, "Done")], true, Some("c1")),
            ),
            response(200, board_page(vec![board_node(131, "Next")], false, None)),
            response(
                200,
                board_page(vec![board_node(130, "Done")], true, Some("c1")),
            ),
            response(200, board_page(vec![board_node(131, "Next")], false, None)),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) =
            poll_board(&transport, "token", &board_stream()).unwrap()
        else {
            panic!("expected snapshot");
        };
        assert_eq!(snapshot.item_count, 2);
        assert_eq!(snapshot.page_count, 4);
        assert_eq!(snapshot.plans.len(), 1);
        assert_eq!(
            snapshot.plans[0].calls[0].document_id,
            "board-9-praxis-policy-engine-(ppe)"
        );
        assert!(snapshot.plans[0].calls[0]
            .content
            .contains("Total items: 2"));
        assert!(snapshot.plans[0].calls[0]
            .content
            .contains("## Status: Next (1)"));
        let bodies = transport.post_bodies();
        assert!(bodies[0]["variables"]["after"].is_null());
        assert_eq!(bodies[1]["variables"]["after"], "c1");
    }

    #[test]
    fn board_changed_between_stability_passes_is_an_error() {
        let transport = ScriptedTransport::new(vec![
            response(200, board_page(vec![board_node(130, "Done")], false, None)),
            response(200, board_page(vec![board_node(131, "Next")], false, None)),
        ]);
        let error = poll_board(&transport, "token", &board_stream()).unwrap_err();
        assert!(matches!(error, PollError::Unstable(_)));
    }

    #[test]
    fn two_identical_empty_passes_confirm_an_empty_board() {
        let transport = ScriptedTransport::new(vec![
            response(200, board_page(Vec::new(), false, None)),
            response(200, board_page(Vec::new(), false, None)),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) =
            poll_board(&transport, "token", &board_stream()).unwrap()
        else {
            panic!("expected snapshot");
        };
        assert_eq!(snapshot.item_count, 0);
        assert!(snapshot.plans[0].calls[0]
            .content
            .contains("Total items: 0"));
    }

    #[test]
    fn board_missing_project_or_title_is_an_error() {
        let transport = ScriptedTransport::new(vec![response(
            200,
            json!({"data": {"organization": {"projectV2": null}}}),
        )]);
        let error = poll_board(&transport, "token", &board_stream()).unwrap_err();
        assert!(matches!(error, PollError::Invalid(_)));

        let transport = ScriptedTransport::new(vec![response(
            200,
            json!({"data": {"organization": {"projectV2": {"title": "", "items": {"pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": []}}}}}),
        )]);
        let error = poll_board(&transport, "token", &board_stream()).unwrap_err();
        assert!(matches!(error, PollError::Invalid(_)));
    }

    #[test]
    fn new_stream_scopes_are_checked_for_bank_disjointness() {
        let a = discussion_stream();
        let b = discussion_stream().with_document_prefix(Some("other"));
        assert!(validate_bank_streams(&[a, b]).is_ok());
        let a = discussion_stream();
        let b = discussion_stream();
        assert!(validate_bank_streams(&[a, b]).is_err());

        let a = board_stream();
        let b = IssueStream::github_project("p", "p-issues", "other-org", 9, None);
        assert!(validate_bank_streams(&[a.clone(), b]).is_err());
        let b = IssueStream::github_project("p", "p-issues", "other-org", 10, None);
        assert!(validate_bank_streams(&[a, b]).is_ok());
    }

    #[test]
    fn provider_names_include_the_graphql_providers() {
        assert_eq!(
            IssueProvider::GitHubDiscussions.as_str(),
            "github_discussions"
        );
        assert_eq!(IssueProvider::GitHubProjects.as_str(), "github_projects");
    }

    #[test]
    fn discussion_and_board_validation_errors_are_explicit() {
        let mut discussion = discussion_stream();
        discussion.repo = Some("missing-owner".to_string());
        assert!(matches!(discussion.validate(), Err(PollError::Invalid(_))));
        let mut board = board_stream();
        board.github_organization = None;
        assert!(matches!(board.validate(), Err(PollError::Invalid(_))));
        let mut board = board_stream();
        board.github_project_number = Some(0);
        assert!(matches!(board.validate(), Err(PollError::Invalid(_))));
    }

    #[test]
    fn snapshot_scan_and_empty_reconciliation_are_pure() {
        let plan = IssuePlan {
            relative_path: "discussion/1".to_string(),
            snapshot_sha256: ContentHash::of(b"snapshot"),
            size_bytes: 8,
            calls: Vec::new(),
        };
        let snapshot = IssueSnapshot {
            plans: vec![plan],
            page_count: 1,
            item_count: 1,
            etag: None,
            last_updated: None,
            deletions_allowed: true,
            ..IssueSnapshot::default()
        };
        let scan = snapshot.scan();
        assert_eq!(scan.len(), 1);
        assert_eq!(scan[0].relative_path, "discussion/1");
        assert!(snapshot
            .reconciliation(&crate::ledger::Manifest::default())
            .is_empty());
    }

    fn not_modified() -> HttpResponse {
        HttpResponse {
            status: 304,
            headers: BTreeMap::new(),
            body: Vec::new(),
        }
    }

    fn with_etag(mut response: HttpResponse, etag: &str) -> HttpResponse {
        response
            .headers
            .insert("etag".to_string(), etag.to_string());
        response
    }

    fn with_next(mut response: HttpResponse, next: &str) -> HttpResponse {
        response
            .headers
            .insert("link".to_string(), format!("<{next}>; rel=\"next\""));
        response
    }

    fn list_url() -> String {
        "https://api.github.com/repos/org/repo/issues?state=all&per_page=100&sort=created&direction=desc"
            .to_string()
    }

    fn list_page_url(page: u32) -> String {
        format!("{}&page={page}", list_url())
    }

    fn id_list_page_url(page: u32) -> String {
        format!(
            "https://api.github.com/repositories/42/issues?state=all&per_page=100&sort=created&direction=desc&page={page}"
        )
    }

    fn comment_url(number: u64, page: u32) -> String {
        format!(
            "https://api.github.com/repos/org/repo/issues/{number}/comments?per_page=100&page={page}"
        )
    }

    fn comment(id: u64, body: &str) -> Value {
        json!({
            "id": id,
            "body": body,
            "author_association": "MEMBER",
            "user": {"login": "alice"}
        })
    }

    #[test]
    fn full_pass_replays_stored_page_urls_and_all_304_is_not_modified() {
        let first = list_url();
        let second = list_page_url(2);
        let transport = ScriptedTransport::new(vec![not_modified(), not_modified()]);
        let cursor = IssueCursor {
            fingerprint: Some(stream_fingerprint(&stream())),
            page_count: 2,
            page_etags: BTreeMap::from([
                (first.clone(), "\"p1\"".to_string()),
                (second.clone(), "\"p2\"".to_string()),
            ]),
            last_full_scan_at: Some(at("2026-01-02T00:00:00Z")),
            effective_limit: Some(stream_limit_i32(&stream())),
            ..IssueCursor::default()
        };
        let outcome = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
        )
        .unwrap();
        let IssuePollOutcome::NotModified(stats) = outcome else {
            panic!("all stored pages were 304");
        };
        assert_eq!(stats.pages_requested, 2);
        assert_eq!(stats.pages_not_modified, 2);
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].1.get("if-none-match").map(String::as_str),
            Some("\"p1\"")
        );
        assert_eq!(
            requests[1].1.get("if-none-match").map(String::as_str),
            Some("\"p2\"")
        );
    }

    #[test]
    fn repository_id_links_are_canonicalized_for_replay() {
        let id_next = id_list_page_url(2);
        let mut first = with_etag(
            response(200, json!([github_item(1, "2026-01-02T00:00:00Z")])),
            "\"p1\"",
        );
        first
            .headers
            .insert("link".to_string(), format!("<{id_next}>; rel=\"next\""));
        let second = with_etag(
            response(200, json!([github_item(2, "2026-01-03T00:00:00Z")])),
            "\"p2\"",
        );
        let mut first_again = response(200, json!([github_item(1, "2026-01-02T00:00:00Z")]));
        first_again
            .headers
            .insert("link".to_string(), format!("<{id_next}>; rel=\"next\""));
        let transport = ScriptedTransport::new(vec![
            first,
            second,
            first_again,
            response(200, json!([github_item(2, "2026-01-03T00:00:00Z")])),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            None,
        )
        .unwrap() else {
            panic!("expected snapshot");
        };
        assert!(snapshot
            .page_etags
            .keys()
            .all(|url| !url.contains("/repositories/")));
        assert!(snapshot.page_etags.contains_key(&list_page_url(2)));
        assert!(
            snapshot.deletions_allowed,
            "identity pass must follow the canonicalized ID link"
        );
        let cursor = IssueCursor {
            fingerprint: Some(stream_fingerprint(&stream())),
            page_etags: snapshot.page_etags,
            last_full_scan_at: Some(at("2026-01-02T00:00:00Z")),
            effective_limit: Some(stream_limit_i32(&stream())),
            ..IssueCursor::default()
        };
        let replay = ScriptedTransport::new(vec![not_modified(), not_modified()]);
        let outcome = poll_github(
            &replay,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
        )
        .unwrap();
        assert!(matches!(outcome, IssuePollOutcome::NotModified(_)));
        assert_eq!(replay.requests().len(), 2);
    }

    #[test]
    fn cursor_pagination_links_are_followed() {
        let next = "https://api.github.com/repos/org/repo/issues?state=all&per_page=100&sort=created&direction=desc&after=Y3Vyc29yOnYyOpLPAAAB&page=2";
        let transport = ScriptedTransport::new(vec![
            with_next(
                response(200, json!([github_item(1, "2026-01-02T00:00:00Z")])),
                next,
            ),
            response(200, json!([github_item(2, "2026-01-03T00:00:00Z")])),
            with_next(
                response(200, json!([github_item(1, "2026-01-02T00:00:00Z")])),
                next,
            ),
            response(200, json!([github_item(2, "2026-01-03T00:00:00Z")])),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            None,
        )
        .unwrap() else {
            panic!("expected a snapshot");
        };
        assert_eq!(snapshot.page_count, 2);
        assert_eq!(snapshot.item_count, 2);
    }

    #[test]
    fn comment_repository_id_link_is_canonicalized_for_replay() {
        let id_next =
            "https://api.github.com/repositories/42/issues/1/comments?per_page=100&page=2";
        let mut comments = with_etag(
            response(200, json!([comment(1, "A long enough first comment.")])),
            "\"c1\"",
        );
        comments
            .headers
            .insert("link".to_string(), format!("<{id_next}>; rel=\"next\""));
        let transport = ScriptedTransport::new(vec![
            response(
                200,
                json!([github_item_with_comments(1, "2026-01-02T00:00:00Z", 2)]),
            ),
            comments,
            with_etag(
                response(200, json!([comment(2, "A long enough second comment.")])),
                "\"c2\"",
            ),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            None,
        )
        .unwrap() else {
            panic!("expected snapshot");
        };
        let row = &snapshot.comment_rows[0];
        assert!(row
            .page_etags
            .keys()
            .all(|url| !url.contains("/repositories/")));
        assert!(row
            .page_etags
            .keys()
            .any(|url| url.ends_with("comments?per_page=100&page=2")));
    }

    #[test]
    fn stored_repository_id_page_url_is_never_replayed() {
        let transport = ScriptedTransport::new(vec![with_etag(
            response(200, json!([github_item(1, "2026-01-02T00:00:00Z")])),
            "\"v1\"",
        )]);
        let cursor = IssueCursor {
            fingerprint: Some(stream_fingerprint(&stream())),
            page_etags: BTreeMap::from([(id_list_page_url(2), "\"legacy\"".to_string())]),
            ..IssueCursor::default()
        };
        let outcome = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
        )
        .unwrap();
        let requests = transport.requests();
        assert_eq!(requests[0].0, list_url());
        assert_eq!(requests[0].1.get("if-none-match"), None);
        let IssuePollOutcome::Snapshot(snapshot) = outcome else {
            panic!("expected rebuild snapshot");
        };
        assert!(snapshot
            .page_etags
            .keys()
            .all(|url| !url.contains("/repositories/")));
    }

    #[test]
    fn repository_id_link_with_wrong_endpoint_is_rejected() {
        let mut first = response(200, json!([github_item(1, "2026-01-02T00:00:00Z")]));
        first.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repositories/42/pulls?state=all&per_page=100&sort=created&direction=desc&page=2>; rel=\"next\"".to_string(),
        );
        let transport = ScriptedTransport::new(vec![first]);
        let error = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            None,
        )
        .unwrap_err();
        assert!(matches!(error, PollError::Invalid(_)));
        assert_eq!(transport.requests().len(), 1);
    }

    #[test]
    fn comment_repository_id_link_with_wrong_number_is_rejected() {
        let mut comments = response(200, json!([comment(1, "A long enough comment.")]));
        comments.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repositories/42/issues/999/comments?per_page=100&page=2>; rel=\"next\"".to_string(),
        );
        let transport = ScriptedTransport::new(vec![
            response(
                200,
                json!([github_item_with_comments(1, "2026-01-02T00:00:00Z", 2)]),
            ),
            comments,
        ]);
        let error = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            None,
        )
        .unwrap_err();
        assert!(matches!(error, PollError::Invalid(_)));
        assert_eq!(transport.requests().len(), 2);
        assert!(!transport
            .requests()
            .iter()
            .any(|(url, _)| url.contains("/issues/999/")));
    }

    #[test]
    fn empty_page_etags_always_fetches_unconditionally() {
        let transport = ScriptedTransport::new(vec![with_etag(response(200, json!([])), "\"v1\"")]);
        let cursor = IssueCursor {
            fingerprint: Some(stream_fingerprint(&stream())),
            page_count: 1,
            page_etags: BTreeMap::new(),
            etag: Some("\"v1\"".to_string()),
            ..IssueCursor::default()
        };
        let outcome = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
        )
        .unwrap();
        assert!(matches!(outcome, IssuePollOutcome::Snapshot(_)));
        assert_eq!(transport.requests()[0].1.get("if-none-match"), None);
    }

    #[test]
    fn one_changed_page_refetches_every_page() {
        let first = list_url();
        let second = list_page_url(2);
        let transport = ScriptedTransport::new(vec![
            not_modified(),
            response(200, json!([github_item(2, "2026-01-03T00:00:00Z")])),
            with_next(
                with_etag(
                    response(200, json!([github_item(1, "2026-01-02T00:00:00Z")])),
                    "\"p1\"",
                ),
                &second,
            ),
            with_etag(
                response(200, json!([github_item(2, "2026-01-03T00:00:00Z")])),
                "\"p2\"",
            ),
            with_next(
                response(200, json!([github_item(1, "2026-01-02T00:00:00Z")])),
                &second,
            ),
            response(200, json!([github_item(2, "2026-01-03T00:00:00Z")])),
        ]);
        let cursor = IssueCursor {
            fingerprint: Some(stream_fingerprint(&stream())),
            page_count: 2,
            page_etags: BTreeMap::from([
                (first, "\"p1\"".to_string()),
                (second, "\"p2\"".to_string()),
            ]),
            last_full_scan_at: Some(at("2026-01-02T00:00:00Z")),
            effective_limit: Some(stream_limit_i32(&stream())),
            ..IssueCursor::default()
        };
        let outcome = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
        )
        .unwrap();
        let IssuePollOutcome::Snapshot(snapshot) = outcome else {
            panic!("one changed page rebuilds the snapshot");
        };
        assert_eq!(snapshot.page_count, 2);
        assert_eq!(snapshot.item_count, 2);
        assert_eq!(snapshot.page_etags.len(), 2);
        let requests = transport.requests();
        assert_eq!(
            requests[2].1.get("if-none-match"),
            None,
            "rebuild pages are unconditional"
        );
    }

    #[test]
    fn changed_page_url_set_invalidates_page_etags() {
        let first = list_url();
        let next = list_page_url(2);
        let transport = ScriptedTransport::new(vec![
            response(200, json!([github_item(1, "2026-01-02T00:00:00Z")])),
            with_next(
                with_etag(
                    response(200, json!([github_item(1, "2026-01-02T00:00:00Z")])),
                    "\"p1\"",
                ),
                &next,
            ),
            with_etag(
                response(200, json!([github_item(2, "2026-01-03T00:00:00Z")])),
                "\"p2\"",
            ),
            with_next(
                response(200, json!([github_item(1, "2026-01-02T00:00:00Z")])),
                &next,
            ),
            response(200, json!([github_item(2, "2026-01-03T00:00:00Z")])),
        ]);
        let cursor = IssueCursor {
            fingerprint: Some(stream_fingerprint(&stream())),
            page_count: 1,
            page_etags: BTreeMap::from([(first.clone(), "\"p1\"".to_string())]),
            last_full_scan_at: Some(at("2026-01-02T00:00:00Z")),
            effective_limit: Some(stream_limit_i32(&stream())),
            ..IssueCursor::default()
        };
        let outcome = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
        )
        .unwrap();
        let IssuePollOutcome::Snapshot(snapshot) = outcome else {
            panic!("a 200 on a stored page rebuilds");
        };
        assert_eq!(snapshot.page_count, 2);
        assert!(snapshot.page_etags.contains_key(&first));
        assert!(snapshot.page_etags.contains_key(&next));
    }

    #[test]
    fn invalid_stored_page_url_is_never_replayed() {
        let transport = ScriptedTransport::new(vec![with_etag(
            response(200, json!([github_item(1, "2026-01-02T00:00:00Z")])),
            "\"v1\"",
        )]);
        let cursor = IssueCursor {
            fingerprint: Some(stream_fingerprint(&stream())),
            page_etags: BTreeMap::from([(
                "https://evil.example/steal".to_string(),
                "\"bad\"".to_string(),
            )]),
            ..IssueCursor::default()
        };
        poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
        )
        .unwrap();
        assert_eq!(transport.requests()[0].0, list_url());
    }

    #[test]
    fn comment_page_etags_all_304_reuses_payload_for_identical_plan() {
        let stream = stream();
        let fingerprint = stream_fingerprint(&stream);
        let payload = vec![comment(1, "A long enough human comment.")];
        let cursor = IssueCursor::default();
        let row = IssueCommentRow {
            item_key: "issue:1".to_string(),
            fingerprint: fingerprint.clone(),
            page_etags: BTreeMap::from([(comment_url(1, 1), "\"c1\"".to_string())]),
            payload: payload.clone(),
            comment_count: Some(1),
        };
        let expected = plan_github_issue(
            &GitHubIssue::from_rest(
                &github_item_with_comments(1, "2026-01-02T00:00:00Z", 1),
                GitHubKind::Issue,
                &payload,
            )
            .unwrap(),
            "org/repo",
            None,
            stream.chunk_size,
            stream.chunk_overlap,
        )
        .unwrap();
        let transport = ScriptedTransport::new(vec![
            response(
                200,
                json!([github_item_with_comments(1, "2026-01-02T00:00:00Z", 1)]),
            ),
            not_modified(),
        ]);
        let outcome = poll_github_with_comments(
            &transport,
            "token",
            "https://api.github.com",
            &stream,
            Some(&cursor),
            &[row],
            &|| false,
        )
        .unwrap();
        let IssuePollOutcome::Snapshot(snapshot) = outcome else {
            panic!("snapshot");
        };
        assert_eq!(snapshot.plans[0].snapshot_sha256, expected.snapshot_sha256);
        assert!(snapshot.comment_row_keys.contains("issue:1"));
        assert!(
            snapshot.comment_rows.is_empty(),
            "a reused row is not rewritten"
        );
        assert_eq!(
            transport.requests()[1]
                .1
                .get("if-none-match")
                .map(String::as_str),
            Some("\"c1\"")
        );
    }

    #[test]
    fn comment_on_later_page_changes_only_that_page_and_refetches_all_comment_pages() {
        let stream = stream();
        let first = comment_url(1, 1);
        let second = comment_url(1, 2);
        let row = IssueCommentRow {
            item_key: "issue:1".to_string(),
            fingerprint: stream_fingerprint(&stream),
            page_etags: BTreeMap::from([
                (first.clone(), "\"c1\"".to_string()),
                (second.clone(), "\"c2\"".to_string()),
            ]),
            payload: vec![comment(1, "A long enough human comment.")],
            comment_count: Some(2),
        };
        let transport = ScriptedTransport::new(vec![
            response(
                200,
                json!([github_item_with_comments(1, "2026-01-02T00:00:00Z", 2)]),
            ),
            not_modified(),
            response(200, json!([comment(2, "A changed later-page comment.")])),
            with_next(
                with_etag(
                    response(200, json!([comment(1, "A long enough human comment.")])),
                    "\"c1\"",
                ),
                &second,
            ),
            with_etag(
                response(200, json!([comment(2, "A changed later-page comment.")])),
                "\"c2\"",
            ),
        ]);
        let outcome = poll_github_with_comments(
            &transport,
            "token",
            "https://api.github.com",
            &stream,
            None,
            &[row],
            &|| false,
        )
        .unwrap();
        let IssuePollOutcome::Snapshot(snapshot) = outcome else {
            panic!("snapshot");
        };
        assert_eq!(snapshot.comment_rows[0].payload.len(), 2);
        assert_eq!(snapshot.comment_rows[0].page_etags.len(), 2);
        assert!(snapshot.plans[0]
            .calls
            .iter()
            .any(|call| call.document_id.ends_with("-comment1")));
    }

    #[test]
    fn appended_comment_on_a_new_trailing_page_triggers_a_refetch() {
        let stream = stream();
        let first = comment_url(1, 1);
        let payload = (1..=GITHUB_PAGE_SIZE as u64)
            .map(|id| comment(id, "A full-page comment body."))
            .collect::<Vec<_>>();
        let row = IssueCommentRow {
            item_key: "issue:1".to_string(),
            fingerprint: stream_fingerprint(&stream),
            page_etags: BTreeMap::from([(first.clone(), "\"c1\"".to_string())]),
            payload,
            comment_count: Some(GITHUB_PAGE_SIZE as i32),
        };
        let mut page_one = vec![];
        for id in 1..=GITHUB_PAGE_SIZE as u64 {
            page_one.push(comment(id, "A full-page comment body."));
        }
        let transport = ScriptedTransport::new(vec![
            response(
                200,
                json!([github_item_with_comments(
                    1,
                    "2026-01-02T00:00:00Z",
                    GITHUB_PAGE_SIZE as u64
                )]),
            ),
            not_modified(),
            response(200, json!([comment(101, "A brand-new trailing comment.")])),
            with_next(
                with_etag(response(200, json!(page_one)), "\"c1\""),
                &second_comment_url(1),
            ),
            with_etag(
                response(200, json!([comment(101, "A brand-new trailing comment.")])),
                "\"c2\"",
            ),
        ]);
        let outcome = poll_github_with_comments(
            &transport,
            "token",
            "https://api.github.com",
            &stream,
            None,
            &[row],
            &|| false,
        )
        .unwrap();
        let IssuePollOutcome::Snapshot(snapshot) = outcome else {
            panic!("snapshot");
        };
        assert_eq!(snapshot.comment_rows[0].payload.len(), GITHUB_PAGE_SIZE + 1);
        assert!(transport
            .requests()
            .iter()
            .any(|(url, _)| url.contains("page=2")));
    }

    fn second_comment_url(number: u64) -> String {
        format!(
            "https://api.github.com/repos/org/repo/issues/{number}/comments?per_page=100&page=2"
        )
    }

    #[test]
    fn comment_revalidation_sweep_rebuilds_one_item_additively() {
        let stream = stream();
        let row = IssueCommentRow {
            item_key: "issue:1".to_string(),
            fingerprint: stream_fingerprint(&stream),
            page_etags: BTreeMap::from([(comment_url(1, 1), "\"c1\"".to_string())]),
            payload: vec![comment(1, "A long enough human comment.")],
            comment_count: Some(1),
        };
        let transport = ScriptedTransport::new(vec![
            response(200, json!([comment(1, "An edited comment body.")])),
            response(
                200,
                json!(github_item_with_comments(1, "2026-01-02T00:00:00Z", 1)),
            ),
            with_etag(
                response(200, json!([comment(1, "An edited comment body.")])),
                "\"c2\"",
            ),
        ]);
        let plan = plan_comment_revalidation(
            &transport,
            "token",
            "https://api.github.com",
            &stream,
            &[row],
            &|| false,
        )
        .unwrap();
        assert_eq!(plan.stats.items_rebuilt, 1);
        let snapshot = plan.snapshot.expect("rebuild snapshot");
        assert!(!snapshot.deletions_allowed);
        assert_eq!(snapshot.plans.len(), 1);
        assert_eq!(plan.upserts.len(), 1);
    }

    #[test]
    fn sweep_fetches_pulls_endpoint_for_pr_items_and_keeps_merged_state() {
        let mut stream = stream();
        stream.github_kind = Some(GitHubKind::Pr);
        stream.source_kind = "github_pr".to_string();
        let row = IssueCommentRow {
            item_key: "pr:9".to_string(),
            fingerprint: stream_fingerprint(&stream),
            page_etags: BTreeMap::from([(comment_url(9, 1), "\"c1\"".to_string())]),
            payload: Vec::new(),
            comment_count: None,
        };
        let mut pr = github_item(9, "2026-01-02T00:00:00Z");
        pr["state"] = json!("closed");
        pr["merged_at"] = json!("2026-01-03T00:00:00Z");
        let transport = ScriptedTransport::new(vec![
            response(200, json!([])),
            response(200, json!(pr)),
            with_etag(response(200, json!([])), "\"empty\""),
        ]);
        let plan = plan_comment_revalidation(
            &transport,
            "token",
            "https://api.github.com",
            &stream,
            &[row],
            &|| false,
        )
        .unwrap();
        let snapshot = plan.snapshot.expect("pr rebuild snapshot");
        assert_eq!(snapshot.plans[0].calls[0].metadata["state"], "merged");
        assert!(transport
            .requests()
            .iter()
            .any(|(url, _)| url.ends_with("/pulls/9")));
        assert!(!transport
            .requests()
            .iter()
            .any(|(url, _)| url.ends_with("/issues/9")));
    }

    #[test]
    fn gone_item_prunes_its_row_without_failing_the_stream() {
        let stream = stream();
        let row = IssueCommentRow {
            item_key: "issue:1".to_string(),
            fingerprint: stream_fingerprint(&stream),
            page_etags: BTreeMap::from([(comment_url(1, 1), "\"c1\"".to_string())]),
            payload: vec![comment(1, "A long enough human comment.")],
            comment_count: Some(1),
        };
        let transport = ScriptedTransport::new(vec![
            response(200, json!([comment(1, "A changed comment body.")])),
            HttpResponse {
                status: 404,
                headers: BTreeMap::new(),
                body: b"gone".to_vec(),
            },
        ]);
        let plan = plan_comment_revalidation(
            &transport,
            "token",
            "https://api.github.com",
            &stream,
            &[row],
            &|| false,
        )
        .unwrap();
        assert_eq!(plan.gone, vec!["issue:1".to_string()]);
        assert_eq!(plan.stats.items_gone, 1);
        assert!(plan.snapshot.is_none());
    }

    #[test]
    fn gone_comment_page_keeps_the_item_without_disabling_deletions() {
        let transport = ScriptedTransport::new(vec![
            with_etag(
                response(
                    200,
                    json!([github_item_with_comments(1, "2026-01-02T00:00:00Z", 1)]),
                ),
                "\"list-v1\"",
            ),
            HttpResponse {
                status: 404,
                headers: BTreeMap::new(),
                body: b"gone".to_vec(),
            },
        ]);
        let stream = stream();
        let row = IssueCommentRow {
            item_key: "issue:1".to_string(),
            fingerprint: stream_fingerprint(&stream),
            page_etags: BTreeMap::from([(comment_url(1, 1), "\"c1\"".to_string())]),
            payload: vec![comment(1, "The previously stored comment body.")],
            comment_count: Some(1),
        };
        let IssuePollOutcome::Snapshot(snapshot) = poll_github_with_comments(
            &transport,
            "token",
            "https://api.github.com",
            &stream,
            None,
            &[row],
            &|| false,
        )
        .unwrap() else {
            panic!("gone comments must not fail the snapshot");
        };
        assert_eq!(snapshot.plans.len(), 1);
        assert!(snapshot.deletions_allowed);
        assert_eq!(snapshot.stats.comments_gone, 1);
        assert!(
            snapshot.comment_row_keys.contains("issue:1"),
            "the last known comment row must survive a transient 404"
        );
        assert!(snapshot.plans[0]
            .calls
            .iter()
            .any(|call| call.content.contains("The previously stored comment body.")));
        assert!(
            !snapshot.page_etags.is_empty(),
            "a comment-page 404 must not disable list replay"
        );
        let row = snapshot
            .comment_rows
            .iter()
            .find(|row| row.item_key == "issue:1")
            .expect("kept row is rewritten");
        assert!(row.page_etags.is_empty(), "the sweep must retry it");
        assert_eq!(row.payload.len(), 1);
    }

    #[test]
    fn first_comment_on_a_zero_comment_pr_is_caught_by_the_sweep() {
        let mut stream = stream();
        stream.github_kind = Some(GitHubKind::Pr);
        stream.source_kind = "github_pr".to_string();
        let row = IssueCommentRow {
            item_key: "pr:9".to_string(),
            fingerprint: stream_fingerprint(&stream),
            page_etags: BTreeMap::from([(comment_url(9, 1), "\"empty\"".to_string())]),
            payload: Vec::new(),
            comment_count: None,
        };
        let mut pr = github_item(9, "2026-01-02T00:00:00Z");
        pr["state"] = json!("open");
        let transport = ScriptedTransport::new(vec![
            response(200, json!([comment(1, "The first PR comment.")])),
            response(200, json!(pr)),
            with_etag(
                response(200, json!([comment(1, "The first PR comment.")])),
                "\"c1\"",
            ),
        ]);
        let plan = plan_comment_revalidation(
            &transport,
            "token",
            "https://api.github.com",
            &stream,
            &[row],
            &|| false,
        )
        .unwrap();
        assert_eq!(plan.stats.items_rebuilt, 1);
        assert_eq!(plan.upserts[0].payload.len(), 1);
    }

    #[test]
    fn page_etags_are_cleared_on_truncation_and_fingerprint_change() {
        let mut limited = stream();
        limited.limit = 1;
        let mut first = response(200, json!([github_item(1, "2026-01-02T00:00:00Z")]));
        first.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/issues?state=all&per_page=1&sort=created&direction=desc&page=2>; rel=\"next\"".to_string(),
        );
        let transport = ScriptedTransport::new(vec![
            response(200, json!([])),
            first,
            response(200, json!([github_item(2, "2026-01-03T00:00:00Z")])),
        ]);
        let cursor = IssueCursor {
            fingerprint: Some(stream_fingerprint(&limited)),
            page_etags: BTreeMap::from([(
                "https://api.github.com/repos/org/repo/issues?state=all&per_page=1&sort=created&direction=desc".to_string(),
                "\"v1\"".to_string(),
            )]),
            last_full_scan_at: Some(at("2026-01-02T00:00:00Z")),
            effective_limit: Some(stream_limit_i32(&limited)),
            ..IssueCursor::default()
        };
        let error = poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &limited,
            Some(&cursor),
        )
        .unwrap_err();
        assert!(matches!(error, PollError::Truncated(1)));

        let mut changed = stream();
        changed.limit = 2;
        assert_ne!(stream_fingerprint(&limited), stream_fingerprint(&changed));
        let transport = ScriptedTransport::new(vec![with_etag(
            response(200, json!([github_item(1, "2026-01-02T00:00:00Z")])),
            "\"v2\"",
        )]);
        poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &changed,
            Some(&cursor),
        )
        .unwrap();
        assert_eq!(transport.requests()[0].1.get("if-none-match"), None);
    }

    #[test]
    fn comment_sweep_due_handles_missing_future_and_oversized_clocks() {
        let now = Utc::now();
        assert!(comment_sweep_due(None, Duration::from_secs(900), now));
        let cursor = IssueCursor {
            last_comment_sweep_at: Some(now - chrono::Duration::seconds(1)),
            ..IssueCursor::default()
        };
        assert!(!comment_sweep_due(Some(&cursor), Duration::MAX, now));
        let future = IssueCursor {
            last_comment_sweep_at: Some(now + chrono::Duration::hours(1)),
            ..IssueCursor::default()
        };
        assert!(comment_sweep_due(
            Some(&future),
            Duration::from_secs(900),
            now
        ));
    }

    #[test]
    fn sweep_item_failure_does_not_abort_healthy_items() {
        let stream = stream();
        let first = IssueCommentRow {
            item_key: "issue:1".to_string(),
            fingerprint: stream_fingerprint(&stream),
            page_etags: BTreeMap::from([(comment_url(1, 1), "\"c1\"".to_string())]),
            payload: vec![comment(1, "A long enough human comment.")],
            comment_count: Some(1),
        };
        let second = IssueCommentRow {
            item_key: "issue:2".to_string(),
            fingerprint: stream_fingerprint(&stream),
            page_etags: BTreeMap::from([(comment_url(2, 1), "\"c2\"".to_string())]),
            payload: vec![comment(2, "Another long enough comment.")],
            comment_count: Some(1),
        };
        let transport = ScriptedTransport::new(vec![
            response(500, json!({"message": "boom"})),
            not_modified(),
        ]);
        let plan = plan_comment_revalidation(
            &transport,
            "token",
            "https://api.github.com",
            &stream,
            &[first, second],
            &|| false,
        )
        .unwrap();
        assert_eq!(plan.stats.items_checked, 2);
        assert_eq!(plan.stats.item_errors, 1);
    }

    #[test]
    fn issue_metrics_render_prometheus_counters() {
        let unique = IssueStream::github(
            "request-metric-test",
            "request-metric-test-issues",
            "org/request-metric",
            GitHubKind::Issue,
            None,
            100,
        );
        record_issue_metric("engram_ingest_issue_requests_total", &unique, "ok", 2);
        let identity = format!("{}:{}", unique.bank_id, unique.identity());
        let text = issue_prometheus_metrics();
        assert!(text.contains("engram_ingest_issue_requests_total"));
        assert!(text.contains("provider=\"github\""));
        assert!(text.contains("outcome=\"ok\""));
        assert!(text.contains(&format!("stream=\"{identity}\"")));
    }

    #[test]
    fn limit_change_changes_the_stream_fingerprint() {
        let mut raised = stream();
        raised.limit = 500;
        assert_ne!(stream_fingerprint(&stream()), stream_fingerprint(&raised));
    }

    #[test]
    fn fingerprint_change_disables_the_etag_fast_path() {
        let response = response(200, json!([github_item(1, "2026-01-02T00:00:00Z")]));
        let transport = ScriptedTransport::new(vec![response]);
        let cursor = IssueCursor {
            etag: Some("\"abc\"".to_string()),
            fingerprint: Some("different".to_string()),
            page_count: 1,
            ..IssueCursor::default()
        };
        let mut stream = stream();
        stream.document_prefix = Some("changed".to_string());
        poll_github(
            &transport,
            "token",
            "https://api.github.com",
            &stream,
            Some(&cursor),
        )
        .unwrap();
        assert_eq!(transport.requests()[0].1.get("if-none-match"), None);
    }
    fn pr_stream() -> IssueStream {
        IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Pr, None, 100)
    }

    fn at(raw: &str) -> DateTime<Utc> {
        parse_timestamp(raw).expect("timestamp")
    }

    fn cursor_for(stream: &IssueStream, watermark: &str, item_count: i32) -> IssueCursor {
        IssueCursor {
            fingerprint: Some(stream_fingerprint(stream)),
            last_updated: Some(watermark.to_string()),
            last_full_scan_at: Some(at("2026-01-02T00:00:00Z")),
            effective_limit: Some(stream_limit_i32(stream)),
            item_count,
            poll_mode: "full".to_string(),
            ..IssueCursor::default()
        }
    }

    fn empty_comments() -> HttpResponse {
        response(200, json!([]))
    }

    fn manifest_from_plans(plans: &[IssuePlan]) -> crate::ledger::Manifest {
        use crate::ledger::{Manifest, ManifestChunk, ManifestDocument, RecordState};
        let mut manifest = Manifest::default();
        for plan in plans {
            manifest.documents.insert(
                plan.relative_path.clone(),
                ManifestDocument {
                    relative_path: plan.relative_path.clone(),
                    content_sha256: plan.snapshot_sha256,
                    size_bytes: plan.size_bytes,
                    layout_version: ISSUE_LAYOUT_VERSION,
                    state: RecordState::Active,
                },
            );
            for (ordinal, call) in plan.calls.iter().enumerate() {
                manifest.chunks.insert(
                    call.document_id.clone(),
                    ManifestChunk {
                        document_path: plan.relative_path.clone(),
                        hindsight_document_id: call.document_id.clone(),
                        chunk_key: call.chunk_key.clone(),
                        content_sha256: call.content_sha256,
                        ordinal: ordinal as i32,
                        generation: 1,
                        state: RecordState::Active,
                    },
                );
            }
        }
        manifest
    }

    #[test]
    fn issues_delta_uses_since_and_stops_at_the_watermark() {
        let now = at("2026-01-02T01:00:00Z");
        let watermark = "2026-01-02T00:00:00Z";
        let cursor = cursor_for(&stream(), watermark, 2);
        let mut page = response(
            200,
            json!([
                github_item(2, "2026-01-02T00:10:00Z"),
                github_item(1, "2026-01-01T22:00:00Z")
            ]),
        );
        page.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/issues?page=2>; rel=\"next\"".to_string(),
        );
        let transport = ScriptedTransport::new(vec![page, empty_comments()]);
        let outcome = poll_github_with_cancel_at(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
            &|| false,
            now,
        )
        .unwrap();
        let IssuePollOutcome::Snapshot(snapshot) = outcome else {
            panic!("expected a delta snapshot");
        };
        assert_eq!(snapshot.mode, PollMode::Delta);
        assert_eq!(snapshot.item_count, 1);
        assert_eq!(snapshot.plans.len(), 1);
        assert_eq!(snapshot.plans[0].relative_path, "issue/2");
        assert!(!snapshot.deletions_allowed);
        assert_eq!(snapshot.etag, None);
        let url = &transport.requests()[0].0;
        assert!(url.contains("sort=updated"));
        assert!(url.contains("since=2026-01-01T23:59:00Z"), "{url}");
        assert_eq!(
            transport.requests().len(),
            2,
            "a page older than the cutoff must stop before the linked next page"
        );
    }

    #[test]
    fn pr_delta_stops_client_side_at_the_watermark() {
        let now = at("2026-01-02T01:00:00Z");
        let cursor = cursor_for(&pr_stream(), "2026-01-02T00:00:00Z", 5);
        let mut page = response(
            200,
            json!([
                github_item(7, "2026-01-02T00:05:00Z"),
                github_item(8, "2026-01-01T23:58:00Z")
            ]),
        );
        page.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/pulls?page=2>; rel=\"next\"".to_string(),
        );
        let transport = ScriptedTransport::new(vec![page, empty_comments()]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github_with_cancel_at(
            &transport,
            "token",
            "https://api.github.com",
            &pr_stream(),
            Some(&cursor),
            &|| false,
            now,
        )
        .unwrap() else {
            panic!("expected a delta snapshot");
        };
        assert_eq!(snapshot.mode, PollMode::Delta);
        assert_eq!(snapshot.plans.len(), 1);
        assert_eq!(snapshot.plans[0].relative_path, "pr/7");
        let requests = transport.requests();
        assert_eq!(requests.len(), 2, "must not follow the next page");
        assert!(requests[0].0.contains("sort=updated"));
        assert!(!requests[0].0.contains("since="));
        assert!(requests[1].0.contains("/issues/7/comments"));
    }

    #[test]
    fn delta_suppresses_issue_removed_but_keeps_chunk_deletes() {
        let comments = vec![json!({
            "id": 1,
            "user": {"login": "bob"},
            "body": "A sufficiently long comment body for parity.",
            "author_association": "MEMBER"
        })];
        let item = github_item(2, "2026-01-02T00:00:00Z");
        let issue = GitHubIssue::from_rest(&item, GitHubKind::Issue, &comments).unwrap();
        let full = plan_github_issue(&issue, "org/repo", None, 1200, 300).unwrap();
        assert!(full.calls.len() > 1, "fixture needs a comment chunk");
        let absent = GitHubIssue::from_rest(
            &github_item(9, "2026-01-02T00:00:00Z"),
            GitHubKind::Issue,
            &[],
        )
        .unwrap();
        let absent = plan_github_issue(&absent, "org/repo", None, 1200, 300).unwrap();
        let manifest = manifest_from_plans(&[full.clone(), absent]);
        let mut changed = full;
        changed.calls.pop();
        changed.snapshot_sha256 = ContentHash::of(b"changed");
        let snapshot = IssueSnapshot {
            plans: vec![changed],
            page_count: 1,
            item_count: 1,
            etag: None,
            last_updated: None,
            deletions_allowed: false,
            page_etags: BTreeMap::new(),
            comment_rows: Vec::new(),
            comment_row_keys: BTreeSet::new(),
            stats: IssuePollStats {
                mode: "delta",
                ..IssuePollStats::default()
            },
            mode: PollMode::Delta,
            effective_limit: 100,
            delta_item_count: 1,
        };
        let reconciliation = snapshot.reconciliation(&manifest);
        assert!(reconciliation.removed_files.is_empty());
        assert!(reconciliation
            .deletes
            .iter()
            .all(|delete| delete.reason == DeleteReason::ChunkRemoved));
        assert!(!reconciliation.deletes.is_empty());
    }

    #[test]
    fn watermark_advances_to_the_max_observed_updated_at_not_wall_clock() {
        let now = at("2026-01-02T01:00:00Z");
        let cursor = cursor_for(&stream(), "2026-01-02T00:00:00Z", 2);
        let transport = ScriptedTransport::new(vec![
            response(200, json!([github_item(2, "2026-01-02T00:10:00Z")])),
            empty_comments(),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github_with_cancel_at(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
            &|| false,
            now,
        )
        .unwrap() else {
            panic!("expected a delta snapshot");
        };
        assert_eq!(
            snapshot.last_updated.as_deref(),
            Some("2026-01-02T00:10:00Z")
        );
    }

    #[test]
    fn empty_delta_keeps_the_previous_watermark() {
        let now = at("2026-01-02T01:00:00Z");
        let cursor = cursor_for(&stream(), "2026-01-02T00:00:00Z", 4);
        let transport = ScriptedTransport::new(vec![response(200, json!([]))]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github_with_cancel_at(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
            &|| false,
            now,
        )
        .unwrap() else {
            panic!("expected a delta snapshot");
        };
        assert_eq!(snapshot.item_count, 0);
        assert_eq!(snapshot.delta_item_count, 0);
        assert_eq!(
            snapshot.last_updated.as_deref(),
            Some("2026-01-02T00:00:00Z")
        );
    }

    #[test]
    fn boundary_item_at_the_watermark_is_not_skipped() {
        let now = at("2026-01-02T01:00:00Z");
        let cursor = cursor_for(&stream(), "2026-01-02T00:00:00Z", 2);
        let transport = ScriptedTransport::new(vec![
            response(200, json!([github_item(3, "2026-01-02T00:00:00Z")])),
            empty_comments(),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github_with_cancel_at(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
            &|| false,
            now,
        )
        .unwrap() else {
            panic!("expected a delta snapshot");
        };
        assert_eq!(snapshot.plans.len(), 1);
        assert_eq!(snapshot.plans[0].relative_path, "issue/3");
    }

    #[test]
    fn malformed_or_future_watermark_falls_back_to_full() {
        let now = at("2026-01-03T00:00:00Z");
        for watermark in ["not-a-timestamp", "2999-01-01T00:00:00Z"] {
            let mut cursor = cursor_for(&stream(), watermark, 2);
            cursor.last_full_scan_at = Some(now - chrono::Duration::hours(1));
            cursor.last_updated = Some(watermark.to_string());
            let transport = ScriptedTransport::new(vec![response(
                200,
                json!([github_item(2, "2026-01-01T12:00:00Z")]),
            )]);
            let IssuePollOutcome::Snapshot(snapshot) = poll_github_with_cancel_at(
                &transport,
                "token",
                "https://api.github.com",
                &stream(),
                Some(&cursor),
                &|| false,
                now,
            )
            .unwrap() else {
                panic!("expected a full snapshot for {watermark}");
            };
            assert_eq!(snapshot.mode, PollMode::Full, "{watermark}");
            assert!(transport.requests()[0].0.contains("sort=created"));
            assert_eq!(
                snapshot.last_updated.as_deref(),
                Some("2026-01-01T12:00:00Z"),
                "{watermark} must invalidate the stored watermark"
            );
        }
    }

    #[test]
    fn rate_limited_delta_retries_as_delta_not_full() {
        let now = at("2026-01-02T01:00:00Z");
        let cursor = cursor_for(&stream(), "2026-01-02T00:00:00Z", 2);
        let mut limited = response(429, json!({"message": "rate limited"}));
        limited
            .headers
            .insert("x-ratelimit-remaining".to_string(), "0".to_string());
        let transport = ScriptedTransport::new(vec![
            limited,
            response(200, json!([github_item(2, "2026-01-02T00:10:00Z")])),
            empty_comments(),
        ]);
        let error = poll_github_with_cancel_at(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
            &|| false,
            now,
        )
        .expect_err("first pass is rate limited");
        assert!(matches!(error, PollError::RateLimited { .. }));
        let IssuePollOutcome::Snapshot(snapshot) = poll_github_with_cancel_at(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
            &|| false,
            now,
        )
        .unwrap() else {
            panic!("retry must stay in delta");
        };
        assert_eq!(snapshot.mode, PollMode::Delta);
        let requests = transport.requests();
        assert!(requests[0].0.contains("since="));
        assert!(requests[1].0.contains("since="));
    }

    #[test]
    fn truncated_delta_escalates_to_full_without_applying() {
        let now = at("2026-01-02T01:00:00Z");
        let mut stream = stream();
        stream.limit = 2;
        let cursor = cursor_for(&stream, "2026-01-02T00:00:00Z", 10);
        let transport = ScriptedTransport::new(vec![
            response(
                200,
                json!([
                    github_item(1, "2026-01-02T00:10:00Z"),
                    github_item(2, "2026-01-02T00:20:00Z"),
                    github_item(3, "2026-01-02T00:30:00Z")
                ]),
            ),
            response(200, json!([github_item(4, "2026-01-02T00:40:00Z")])),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github_with_cancel_at(
            &transport,
            "token",
            "https://api.github.com",
            &stream,
            Some(&cursor),
            &|| false,
            now,
        )
        .unwrap() else {
            panic!("expected an escalated full snapshot");
        };
        assert_eq!(snapshot.mode, PollMode::Full);
        assert_eq!(snapshot.delta_item_count, 0);
        assert_eq!(snapshot.plans.len(), 1, "delta partial data must not apply");
        assert_eq!(snapshot.plans[0].relative_path, "issue/4");
        let requests = transport.requests();
        assert!(requests[0].0.contains("since="));
        assert!(requests[1].0.contains("sort=created"));
    }

    #[test]
    fn limit_change_forces_full_and_invalidates_the_watermark() {
        let now = at("2026-01-03T00:00:00Z");
        let mut stream = stream();
        stream.limit = 100;
        let mut cursor = cursor_for(&stream, "2026-01-02T00:00:00Z", 2);
        cursor.last_full_scan_at = Some(now - chrono::Duration::hours(1));
        cursor.effective_limit = Some(50);
        let transport = ScriptedTransport::new(vec![response(
            200,
            json!([github_item(2, "2026-01-01T12:00:00Z")]),
        )]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github_with_cancel_at(
            &transport,
            "token",
            "https://api.github.com",
            &stream,
            Some(&cursor),
            &|| false,
            now,
        )
        .unwrap() else {
            panic!("expected full");
        };
        assert_eq!(snapshot.mode, PollMode::Full);
        assert!(transport.requests()[0].0.contains("sort=created"));
        assert_eq!(
            snapshot.last_updated.as_deref(),
            Some("2026-01-01T12:00:00Z"),
            "an invalidated watermark must not be merged with the old value"
        );
    }

    #[test]
    fn fingerprint_change_forces_full_and_invalidates_the_watermark() {
        let now = at("2026-01-03T00:00:00Z");
        let mut cursor = cursor_for(&stream(), "2026-01-02T00:00:00Z", 2);
        cursor.last_full_scan_at = Some(now - chrono::Duration::hours(1));
        cursor.fingerprint = Some("stale".to_string());
        let transport = ScriptedTransport::new(vec![response(
            200,
            json!([github_item(2, "2026-01-01T12:00:00Z")]),
        )]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github_with_cancel_at(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
            &|| false,
            now,
        )
        .unwrap() else {
            panic!("expected full");
        };
        assert_eq!(snapshot.mode, PollMode::Full);
        assert!(transport.requests()[0].0.contains("sort=created"));
        assert_eq!(
            snapshot.last_updated.as_deref(),
            Some("2026-01-01T12:00:00Z")
        );
    }

    #[test]
    fn delta_changed_count_larger_than_the_full_count_escalates() {
        let now = at("2026-01-02T01:00:00Z");
        let cursor = cursor_for(&stream(), "2026-01-02T00:00:00Z", 1);
        let transport = ScriptedTransport::new(vec![
            response(
                200,
                json!([
                    github_item(1, "2026-01-02T00:10:00Z"),
                    github_item(2, "2026-01-02T00:20:00Z")
                ]),
            ),
            response(200, json!([github_item(1, "2026-01-02T00:10:00Z")])),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github_with_cancel_at(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
            &|| false,
            now,
        )
        .unwrap() else {
            panic!("expected full");
        };
        assert_eq!(snapshot.mode, PollMode::Full);
        assert_eq!(snapshot.delta_item_count, 0);
    }

    #[test]
    fn full_pass_at_the_interval_forces_reconcile() {
        let now = at("2026-01-03T00:00:00Z");
        let mut cursor = cursor_for(&stream(), "2026-01-02T00:00:00Z", 2);
        cursor.last_full_scan_at = Some(now - chrono::Duration::seconds(86_399));
        assert_eq!(
            github_poll_decision(&stream(), Some(&cursor), now).mode,
            PollMode::Delta
        );
        cursor.last_full_scan_at = Some(now - chrono::Duration::seconds(86_400));
        assert_eq!(
            github_poll_decision(&stream(), Some(&cursor), now).mode,
            PollMode::Full
        );
    }

    #[test]
    fn unstable_multi_page_delta_escalates_to_full() {
        let now = at("2026-01-02T01:00:00Z");
        let cursor = cursor_for(&stream(), "2026-01-02T00:00:00Z", 10);
        let delta_link = "<https://api.github.com/repos/org/repo/issues?state=all&per_page=100&sort=updated&direction=desc&since=2026-01-01T23:59:00Z&page=2>; rel=\"next\"";
        let full_link = "<https://api.github.com/repos/org/repo/issues?state=all&per_page=100&sort=created&direction=desc&page=2>; rel=\"next\"";
        let mut first = response(200, json!([github_item(1, "2026-01-02T00:10:00Z")]));
        first
            .headers
            .insert("link".to_string(), delta_link.to_string());
        let mut first_again = response(200, json!([github_item(1, "2026-01-02T00:10:00Z")]));
        first_again
            .headers
            .insert("link".to_string(), delta_link.to_string());
        let mut full_one = response(200, json!([github_item(1, "2026-01-02T00:10:00Z")]));
        full_one
            .headers
            .insert("link".to_string(), full_link.to_string());
        let mut full_one_again = response(200, json!([github_item(1, "2026-01-02T00:10:00Z")]));
        full_one_again
            .headers
            .insert("link".to_string(), full_link.to_string());
        let transport = ScriptedTransport::new(vec![
            first,
            response(200, json!([github_item(2, "2026-01-02T00:05:00Z")])),
            first_again,
            response(200, json!([github_item(3, "2026-01-02T00:05:00Z")])),
            full_one,
            response(200, json!([github_item(2, "2026-01-02T00:05:00Z")])),
            full_one_again,
            response(200, json!([github_item(2, "2026-01-02T00:05:00Z")])),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github_with_cancel_at(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
            &|| false,
            now,
        )
        .unwrap() else {
            panic!("expected a full snapshot");
        };
        assert_eq!(snapshot.mode, PollMode::Full);
        assert!(snapshot.deletions_allowed);
        assert_eq!(snapshot.plans.len(), 2);
        assert_eq!(
            snapshot.last_updated.as_deref(),
            Some("2026-01-02T00:10:00Z"),
            "the escalated stable full advances normally"
        );
    }

    #[test]
    fn stable_multi_page_delta_advances_the_watermark() {
        let now = at("2026-01-02T01:00:00Z");
        let cursor = cursor_for(&stream(), "2026-01-02T00:00:00Z", 10);
        let mut first = response(200, json!([github_item(1, "2026-01-02T00:10:00Z")]));
        first.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/issues?state=all&per_page=100&sort=updated&direction=desc&since=2026-01-01T23:59:00Z&page=2>; rel=\"next\"".to_string(),
        );
        let mut first_again = response(200, json!([github_item(1, "2026-01-02T00:10:00Z")]));
        first_again.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/issues?state=all&per_page=100&sort=updated&direction=desc&since=2026-01-01T23:59:00Z&page=2>; rel=\"next\"".to_string(),
        );
        let transport = ScriptedTransport::new(vec![
            first,
            response(200, json!([github_item(2, "2026-01-02T00:05:00Z")])),
            first_again,
            response(200, json!([github_item(2, "2026-01-02T00:05:00Z")])),
            empty_comments(),
            empty_comments(),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github_with_cancel_at(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
            &|| false,
            now,
        )
        .unwrap() else {
            panic!("expected a delta snapshot");
        };
        assert_eq!(snapshot.page_count, 2);
        assert_eq!(
            snapshot.last_updated.as_deref(),
            Some("2026-01-02T00:10:00Z"),
            "a stable multi-page delta advances to the max observed timestamp"
        );
    }

    #[test]
    fn stable_multi_page_pr_delta_advances_without_walking_the_repo() {
        let now = at("2026-01-02T01:00:00Z");
        let cursor = cursor_for(&pr_stream(), "2026-01-02T00:00:00Z", 10);
        let mut page_one = response(200, json!([github_item(1, "2026-01-02T00:10:00Z")]));
        page_one.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/pulls?state=all&per_page=100&sort=updated&direction=desc&page=2>; rel=\"next\"".to_string(),
        );
        let mut page_one_again = response(200, json!([github_item(1, "2026-01-02T00:10:00Z")]));
        page_one_again.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/pulls?state=all&per_page=100&sort=updated&direction=desc&page=2>; rel=\"next\"".to_string(),
        );
        let mut page_two = response(
            200,
            json!([
                github_item(2, "2026-01-02T00:05:00Z"),
                github_item(3, "2026-01-01T23:58:00Z")
            ]),
        );
        page_two.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/pulls?page=3>; rel=\"next\"".to_string(),
        );
        let mut page_two_again = page_two.clone();
        page_two_again
            .headers
            .insert("etag".to_string(), "\"ignored\"".to_string());
        let transport = ScriptedTransport::new(vec![
            page_one,
            page_two,
            page_one_again,
            page_two_again,
            empty_comments(),
            empty_comments(),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github_with_cancel_at(
            &transport,
            "token",
            "https://api.github.com",
            &pr_stream(),
            Some(&cursor),
            &|| false,
            now,
        )
        .unwrap() else {
            panic!("expected a delta snapshot");
        };
        assert_eq!(snapshot.page_count, 2);
        assert_eq!(snapshot.plans.len(), 2);
        assert_eq!(
            snapshot.last_updated.as_deref(),
            Some("2026-01-02T00:10:00Z"),
            "a stable PR window advances the watermark"
        );
        let requests = transport.requests();
        assert_eq!(
            requests.len(),
            6,
            "the stability walk must stop at the delta cutoff, not walk the repo: {requests:?}"
        );
    }

    #[test]
    fn unstable_full_pass_keeps_the_previous_watermark() {
        let now = at("2026-01-02T01:00:00Z");
        let mut cursor = cursor_for(&stream(), "2026-01-02T00:00:00Z", 10);
        cursor.last_full_scan_at = None;
        let mut first = response(200, json!([github_item(1, "2026-01-02T00:10:00Z")]));
        first.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/issues?state=all&per_page=100&sort=created&direction=desc&page=2>; rel=\"next\"".to_string(),
        );
        let mut first_again = response(200, json!([github_item(1, "2026-01-02T00:10:00Z")]));
        first_again.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/issues?state=all&per_page=100&sort=created&direction=desc&page=2>; rel=\"next\"".to_string(),
        );
        let transport = ScriptedTransport::new(vec![
            first,
            response(200, json!([github_item(2, "2026-01-02T00:20:00Z")])),
            first_again,
            response(200, json!([github_item(3, "2026-01-02T00:30:00Z")])),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github_with_cancel_at(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
            &|| false,
            now,
        )
        .unwrap() else {
            panic!("expected a full snapshot");
        };
        assert!(!snapshot.deletions_allowed);
        assert_eq!(
            snapshot.last_updated.as_deref(),
            Some("2026-01-02T00:00:00Z"),
            "an unstable full walk must not advance the watermark"
        );
    }

    #[test]
    fn version_only_full_walk_keeps_the_previous_watermark() {
        let now = at("2026-01-02T01:00:00Z");
        let mut cursor = cursor_for(&stream(), "2026-01-02T00:00:00Z", 10);
        cursor.last_full_scan_at = None;
        let mut first = response(200, json!([github_item(1, "2026-01-02T00:10:00Z")]));
        first.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/issues?state=all&per_page=100&sort=created&direction=desc&page=2>; rel=\"next\"".to_string(),
        );
        let mut first_again = response(200, json!([github_item(1, "2026-01-02T00:15:00Z")]));
        first_again.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/issues?state=all&per_page=100&sort=created&direction=desc&page=2>; rel=\"next\"".to_string(),
        );
        let transport = ScriptedTransport::new(vec![
            first,
            response(200, json!([github_item(2, "2026-01-02T00:20:00Z")])),
            first_again,
            response(200, json!([github_item(2, "2026-01-02T00:20:00Z")])),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github_with_cancel_at(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
            &|| false,
            now,
        )
        .unwrap() else {
            panic!("expected a full snapshot");
        };
        assert!(
            snapshot.deletions_allowed,
            "membership is stable even when a version changed"
        );
        assert_eq!(
            snapshot.last_updated.as_deref(),
            Some("2026-01-02T00:00:00Z"),
            "an edit seen only by the verification walk must not advance the watermark"
        );
        assert!(
            snapshot.page_etags.is_empty(),
            "a version-unstable walk must not seed a replay cache"
        );
    }

    #[test]
    fn escalation_full_does_not_advance_over_an_unstable_walk() {
        let now = at("2026-01-02T01:00:00Z");
        let mut stream = stream();
        stream.limit = 2;
        let cursor = cursor_for(&stream, "2026-01-02T00:00:00Z", 10);
        let mut page_one = response(200, json!([github_item(1, "2026-01-02T00:10:00Z")]));
        page_one.headers.insert(
            "link".to_string(),
            "<https://api.github.com/repos/org/repo/issues?state=all&per_page=2&sort=created&direction=desc&page=2>; rel=\"next\"".to_string(),
        );
        let mut page_one_again = page_one.clone();
        page_one_again.headers.remove("etag");
        let transport = ScriptedTransport::new(vec![
            // delta triggers truncation
            response(
                200,
                json!([
                    github_item(1, "2026-01-02T00:10:00Z"),
                    github_item(2, "2026-01-02T00:20:00Z"),
                    github_item(3, "2026-01-02T00:30:00Z")
                ]),
            ),
            // escalated full walk, unstable second identity pass
            page_one,
            response(200, json!([github_item(2, "2026-01-02T00:20:00Z")])),
            page_one_again,
            response(200, json!([github_item(4, "2026-01-02T00:30:00Z")])),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github_with_cancel_at(
            &transport,
            "token",
            "https://api.github.com",
            &stream,
            Some(&cursor),
            &|| false,
            now,
        )
        .unwrap() else {
            panic!("expected escalated full");
        };
        assert_eq!(snapshot.mode, PollMode::Full);
        assert!(!snapshot.deletions_allowed);
        assert_eq!(
            snapshot.last_updated.as_deref(),
            Some("2026-01-02T00:00:00Z"),
            "an unstable escalated full must not advance the watermark"
        );
    }

    #[test]
    fn escalated_full_ignores_a_future_observation() {
        let now = at("2026-01-02T01:00:00Z");
        let cursor = cursor_for(&stream(), "2026-01-02T00:00:00Z", 10);
        let transport = ScriptedTransport::new(vec![
            // delta sees a future item and escalates
            response(200, json!([github_item(1, "2999-01-01T00:00:00Z")])),
            // full also only sees the future item
            response(200, json!([github_item(1, "2999-01-01T00:00:00Z")])),
        ]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github_with_cancel_at(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
            &|| false,
            now,
        )
        .unwrap() else {
            panic!("expected escalated full");
        };
        assert_eq!(snapshot.mode, PollMode::Full);
        assert_eq!(
            snapshot.last_updated.as_deref(),
            Some("2026-01-02T00:00:00Z"),
            "a future observation must not advance the watermark"
        );
    }

    #[test]
    fn full_pass_keeps_a_valid_timestamp_beside_a_future_one() {
        let now = at("2026-01-02T12:00:00Z");
        let mut cursor = cursor_for(&stream(), "2026-01-02T00:00:00Z", 2);
        cursor.last_updated = None;
        cursor.last_full_scan_at = Some(now - chrono::Duration::hours(1));
        let transport = ScriptedTransport::new(vec![response(
            200,
            json!([
                github_item(1, "2026-01-02T11:59:00Z"),
                github_item(2, "2026-01-02T12:02:00Z")
            ]),
        )]);
        let IssuePollOutcome::Snapshot(snapshot) = poll_github_with_cancel_at(
            &transport,
            "token",
            "https://api.github.com",
            &stream(),
            Some(&cursor),
            &|| false,
            now,
        )
        .unwrap() else {
            panic!("expected a full snapshot");
        };
        assert_eq!(
            snapshot.last_updated.as_deref(),
            Some("2026-01-02T11:59:00Z"),
            "a future timestamp must not discard the valid past observation"
        );
    }

    #[test]
    fn upgrade_with_null_effective_limit_fetches_bodies() {
        let now = at("2026-01-03T00:00:00Z");
        let mut cursor = cursor_for(&stream(), "2026-01-02T00:00:00Z", 2);
        cursor.last_full_scan_at = Some(now - chrono::Duration::hours(1));
        cursor.effective_limit = None;
        let decision = github_poll_decision(&stream(), Some(&cursor), now);
        assert_eq!(decision.mode, PollMode::Full);
        assert!(
            !decision.allow_page_etags,
            "the post-upgrade bootstrap must fetch list bodies"
        );
        assert!(!decision.invalidate_watermark);
    }

    #[test]
    fn null_full_scan_disables_page_etags() {
        let now = at("2026-01-03T00:00:00Z");
        let mut cursor = cursor_for(&stream(), "2026-01-02T00:00:00Z", 2);
        cursor.last_full_scan_at = None;
        cursor.page_etags.insert(
            "https://api.github.com/repos/org/repo/issues?state=all&per_page=100&sort=created&direction=desc".to_string(),
            "\"list-v1\"".to_string(),
        );
        let decision = github_poll_decision(&stream(), Some(&cursor), now);
        assert_eq!(decision.mode, PollMode::Full);
        assert!(!decision.allow_page_etags);
    }

    #[test]
    fn pass_metrics_record_mode_and_change_labels() {
        let unique = IssueStream::github(
            "metric-test",
            "metric-test-issues",
            "org/metric",
            GitHubKind::Issue,
            None,
            100,
        );
        record_issue_pass(&unique, "delta", 1, 2, 3);
        let identity = format!("{}:{}", unique.bank_id, unique.identity());
        let metrics = issue_pass_metrics().lock().expect("metrics");
        let get = |metric: &str, change: &str| {
            metrics
                .get(&(
                    metric.to_string(),
                    identity.clone(),
                    "delta".to_string(),
                    change.to_string(),
                ))
                .copied()
                .unwrap_or_default()
        };
        assert_eq!(get("engram_ingest_issue_poll_mode_total", ""), 1);
        assert_eq!(get("engram_ingest_issue_items_total", "created"), 1);
        assert_eq!(get("engram_ingest_issue_items_total", "updated"), 2);
        assert_eq!(get("engram_ingest_issue_items_total", "unchanged"), 3);
    }

    #[test]
    fn failed_full_retries_full_even_before_the_interval() {
        let now = at("2026-01-02T01:00:00Z");
        let mut cursor = cursor_for(&stream(), "2026-01-02T00:00:00Z", 2);
        cursor.status = "error".to_string();
        cursor.poll_mode = "full".to_string();
        cursor.last_full_scan_at = Some(now - chrono::Duration::seconds(60));
        let decision = github_poll_decision(&stream(), Some(&cursor), now);
        assert_eq!(decision.mode, PollMode::Full);
        assert!(!decision.allow_page_etags);
    }

    #[test]
    fn non_github_streams_always_decide_full() {
        let now = at("2026-01-02T01:00:00Z");
        let stream = jira_stream();
        let cursor = cursor_for(&stream, "2026-01-02T00:00:00Z", 2);
        let decision = github_poll_decision(&stream, Some(&cursor), now);
        assert_eq!(decision.mode, PollMode::Full);
        assert!(decision.allow_page_etags);
        assert!(!decision.invalidate_watermark);
    }

    #[test]
    fn attempted_error_delegates_mode_and_retry_metadata() {
        let error = PollError::Attempted {
            mode: PollMode::Full,
            error: Box::new(PollError::RateLimited {
                retry_after: Some(Duration::from_secs(9)),
            }),
        };
        assert_eq!(error.attempted_mode(), Some(PollMode::Full));
        assert_eq!(error.retry_after(), Some(Duration::from_secs(9)));
        assert!(error.is_transient());
        assert!(!error.is_cancelled());

        let cancelled = PollError::Attempted {
            mode: PollMode::Delta,
            error: Box::new(PollError::Cancelled),
        };
        assert!(cancelled.is_cancelled());
    }
}
