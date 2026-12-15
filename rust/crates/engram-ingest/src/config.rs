//! Deployment configuration for the native docs ingestion runtime (issue #242,
//! transcript wiring in issue #254).
//!
//! The runtime consumes the deployment-local `projects.toml` subset that the
//! Python CocoIndex flow already uses: `[defaults]` plus
//! `[projects.<name>]`/`[[projects.<name>.sources]]`. Docs sources, the
//! per-project transcript settings, and issue/discussion/board streams are
//! loaded; code configuration belongs to zvec-grep.
//!
//! Parsing mirrors `src/engram/project_config.py` where it affects persisted
//! identity: environment overrides, `~`/environment expansion, roots resolved
//! against the config file, effective branch-qualified source tags, the
//! `-docs` bank fallback, the transcript settings (`transcripts`,
//! `transcript_bank`/`transcripts_bank`, `paths.transcripts_dir`,
//! `workspace_prefixes`), and the source-tag/bank identifier shapes.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use chrono::Utc;

use crate::git_sync::{GitSyncGroup, DEFAULT_GIT_SYNC_SECONDS};
use crate::issue_poll::{
    validate_bank_streams, IssueProvider, IssueStream, DEFAULT_FULL_RECONCILE_INTERVAL_SECS,
    MAX_FULL_RECONCILE_INTERVAL_SECS, MIN_FULL_RECONCILE_INTERVAL_SECS,
};
use crate::issues::GitHubKind;
use crate::transcript_ingest::TranscriptSource;

pub const DEFAULT_HINDSIGHT_URL: &str = "http://localhost:8888";
pub const DEFAULT_PG_DSN: &str = "postgresql://hindsight:hindsight@localhost:5432/hindsight";
pub const DEFAULT_CONFIG_PATH: &str = "~/.engram/projects.toml";
pub const DEFAULT_SCAN_INTERVAL_SECS: u64 = 300;
pub const MIN_SCAN_INTERVAL_SECS: u64 = 1;
pub const MAX_SCAN_INTERVAL_SECS: u64 = 86_400;
pub const DEFAULT_COMMENT_REVALIDATE_INTERVAL_SECS: u64 = 21_600;
pub const MIN_COMMENT_REVALIDATE_INTERVAL_SECS: u64 = 900;
pub const DEFAULT_CONCURRENCY: usize = 1;
pub const MAX_CONCURRENCY: usize = 8;
/// Default retention for append-only ingest audit events (issue #263 / C5).
/// Operators can override it per run with `--audit-retention-days`.
pub const DEFAULT_AUDIT_RETENTION_DAYS: u32 = 90;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read project config {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid project config {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("invalid runtime configuration: {0}")]
    Invalid(String),
    #[error("project {0:?} is not defined in the project config")]
    UnknownProject(String),
}

/// One configured docs root and the bank its memories belong to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocsSource {
    pub project: String,
    /// Effective tag after applying `branch` (`repo@release-v1.2`, ...).
    pub tag: String,
    pub root: PathBuf,
    pub bank_id: String,
    pub docs_include: Vec<String>,
    pub docs_exclude: Vec<String>,
    /// How files under `root` become text before the shared document planner.
    pub document_format: DocumentFormat,
}

/// Python's `document_format` after validation/normalization
/// (`project_config.py`: `"pdf"` or `"markdown"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentFormat {
    Markdown,
    Pdf,
}

/// Provider credentials used by the issue pollers. Both are optional in the
/// library so a docs-only runtime needs no token; the runtime logs and skips a
/// configured stream whose provider token is absent rather than sending an
/// unauthenticated request.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct IssueCredentials {
    pub github_token: Option<String>,
    pub jira_token: Option<String>,
}

impl std::fmt::Debug for IssueCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IssueCredentials")
            .field(
                "github_token",
                &self.github_token.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "jira_token",
                &self.jira_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl IssueCredentials {
    /// `GITHUB_TOKEN` then `GH_TOKEN`; `JIRA_API_TOKEN`. Values are trimmed and
    /// an empty value is treated as absent.
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>) -> Self {
        let read = |names: &[&str]| {
            names.iter().find_map(|name| {
                env(name)
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
            })
        };
        Self {
            github_token: read(&["GITHUB_TOKEN", "GH_TOKEN"]),
            jira_token: read(&["JIRA_API_TOKEN"]),
        }
    }

    pub fn for_provider(&self, provider: IssueProvider) -> Option<&str> {
        match provider {
            IssueProvider::GitHub
            | IssueProvider::GitHubDiscussions
            | IssueProvider::GitHubProjects => self.github_token.as_deref(),
            IssueProvider::Jira => self.jira_token.as_deref(),
        }
    }
}

impl DocumentFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Markdown => "markdown",
            Self::Pdf => "pdf",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeConfig {
    pub config_path: PathBuf,
    pub hindsight_url: String,
    pub database_url: String,
    pub scan_interval: Duration,
    /// Bounded comment staleness for GitHub issue/PR streams. The sweep runs in
    /// every poll mode because comment edits do not move a list ETag.
    pub comment_revalidate_interval: Duration,
    pub concurrency: usize,
    pub allow_empty_root: bool,
    /// Days to retain `engram_ingest.ingest_events` rows (NIST AU-11).
    pub audit_retention_days: u32,
    pub sources: Vec<DocsSource>,
    /// Enabled transcript sources, one per selected project (issue #254).
    pub transcripts: Vec<TranscriptSource>,
    /// Enabled issue/discussion/board streams (issue #273).
    pub issue_streams: Vec<IssueStream>,
    /// Provider credentials for issue polling. Resolved from the process
    /// environment so a shared config never stores a token.
    pub issue_credentials: IssueCredentials,
    /// Configured git-sync groups (#259 / G3). These are inactive until the
    /// explicit `--git-sync` selector is applied.
    pub git_sync: Vec<GitSyncGroup>,
    /// Fail-closed activation flag. `load` leaves this false so library
    /// callers do not start network pulls just because a shared config sets
    /// `git_sync = true`.
    pub git_sync_enabled: bool,
}

impl RuntimeConfig {
    /// Load the runtime subset for the selected projects.
    ///
    /// `config_path` is optional; when absent `ENGRAM_PROJECTS_CONFIG` and then
    /// `~/.engram/projects.toml` are used.
    pub fn load(config_path: Option<&Path>, projects: &[String]) -> Result<Self, ConfigError> {
        Self::load_with_env(config_path, projects, &|name| std::env::var(name).ok())
    }

    /// Testable loader with an injected environment lookup.
    pub fn load_with_env(
        config_path: Option<&Path>,
        projects: &[String],
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, ConfigError> {
        if projects.is_empty() {
            return Err(ConfigError::Invalid(
                "select at least one project with --project".to_string(),
            ));
        }
        let path = resolve_config_path(config_path, env)?;
        let raw = std::fs::read_to_string(&path).map_err(|source| ConfigError::Read {
            path: path.clone(),
            source,
        })?;
        let document: ConfigDocument =
            toml::from_str(&raw).map_err(|source| ConfigError::Parse {
                path: path.clone(),
                source,
            })?;

        let base = path.parent().unwrap_or_else(|| Path::new("."));
        let env_hindsight = env("HINDSIGHT_URL").filter(|value| !value.trim().is_empty());
        let env_database = env("COCOINDEX_PG_URL").filter(|value| !value.trim().is_empty());
        let mut sources = Vec::new();
        let mut transcripts = Vec::new();
        let mut issue_streams = Vec::new();
        let mut git_sync = Vec::new();
        let mut hindsight_url: Option<String> = None;
        let mut database_url: Option<String> = None;
        let mut seen_projects = HashSet::new();
        let mut seen_bank_tags: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();

        for project in projects {
            if !seen_projects.insert(project.clone()) {
                continue;
            }
            validate_project_name(project)?;
            let table = document
                .projects
                .get(project)
                .ok_or_else(|| ConfigError::UnknownProject(project.clone()))?;
            let git_sync_enabled = table
                .git_sync
                .or(document.defaults.git_sync)
                .unwrap_or(false);
            let git_sync_seconds = table
                .git_sync_seconds
                .or(document.defaults.git_sync_seconds)
                .unwrap_or(DEFAULT_GIT_SYNC_SECONDS as i64);
            if git_sync_seconds <= 0 {
                return Err(ConfigError::Invalid(format!(
                    "project {project:?} setting 'git_sync_seconds' must be positive"
                )));
            }
            let git_sync_seconds = git_sync_seconds as u64;

            let project_hindsight = table
                .hindsight_url
                .clone()
                .or_else(|| document.defaults.hindsight_url.clone())
                .unwrap_or_else(|| DEFAULT_HINDSIGHT_URL.to_string());
            let project_dsn = table
                .pg_dsn
                .clone()
                .or_else(|| document.defaults.pg_dsn.clone())
                .unwrap_or_else(|| DEFAULT_PG_DSN.to_string());
            if env_hindsight.is_none() {
                merge_runtime_value(
                    &mut hindsight_url,
                    project_hindsight,
                    "hindsight_url",
                    project,
                )?;
            }
            if env_database.is_none() {
                merge_runtime_value(&mut database_url, project_dsn, "pg_dsn", project)?;
            }
            let mut seen_tags = HashSet::new();
            let mut project_sources = Vec::new();
            for (index, source) in table.sources.iter().enumerate() {
                let tag = source
                    .tag
                    .as_deref()
                    .or(source.name.as_deref())
                    .ok_or_else(|| {
                        ConfigError::Invalid(format!(
                            "project {project:?} source {index} must define tag or name"
                        ))
                    })?;
                validate_source_tag(tag, project, index)?;
                if source.docs_include.is_empty() && source.code_include.is_empty() {
                    return Err(ConfigError::Invalid(format!(
                        "project {project:?} source {tag:?} must configure docs or code patterns"
                    )));
                }
                if source.docs_include.is_empty() {
                    // Code-only sources are owned by zvec-grep, not this runtime.
                    continue;
                }
                let format = source
                    .document_format
                    .as_deref()
                    .or(source.docs_format.as_deref())
                    .unwrap_or("markdown")
                    .trim()
                    .to_ascii_lowercase();
                let document_format = match format.as_str() {
                    "markdown" | "md" => DocumentFormat::Markdown,
                    "pdf" => DocumentFormat::Pdf,
                    other => {
                        return Err(ConfigError::Invalid(format!(
                            "project {project:?} source {tag:?} document_format must be \
                             'markdown' or 'pdf', got {other:?}"
                        )))
                    }
                };
                let root = source
                    .root
                    .as_deref()
                    .map(str::trim)
                    .filter(|root| !root.is_empty())
                    .ok_or_else(|| {
                        ConfigError::Invalid(format!(
                            "project {project:?} source {tag:?} root must be a non-empty string"
                        ))
                    })?;
                crate::scan::validate_patterns(&source.docs_include, &source.docs_exclude)
                    .map_err(|error| {
                        ConfigError::Invalid(format!(
                            "project {project:?} source {tag:?} has invalid docs patterns: {error}"
                        ))
                    })?;
                if document_format == DocumentFormat::Pdf {
                    // C8 / SI-10 / ASVS 2.1.1: the PDF processor parses every
                    // included file as PDF, so a broad glob would turn a stray
                    // Markdown or binary file into a source-wide rejection.
                    if let Some(pattern) = source
                        .docs_include
                        .iter()
                        .find(|pattern| !include_targets_only_pdf(pattern))
                    {
                        return Err(ConfigError::Invalid(format!(
                            "project {project:?} source {tag:?} document_format 'pdf' requires \
                             include patterns that match only PDF files; {pattern:?} can match \
                             non-PDF files (use '**/*.pdf' or '**/*.{{pdf,PDF}}')"
                        )));
                    }
                }
                let effective_tag = effective_source_tag(tag, source.branch.as_deref());
                if !seen_tags.insert(effective_tag.clone()) {
                    return Err(ConfigError::Invalid(format!(
                        "project {project:?} has duplicate source tag {effective_tag:?}"
                    )));
                }
                let bank_id = resolve_docs_bank(project, table)?;
                let identity = format!("{project}/{effective_tag}");
                let same_bank = seen_bank_tags.entry(bank_id.clone()).or_default();
                if let Some((existing_tag, previous)) = same_bank
                    .iter()
                    .find(|(existing_tag, _)| tags_ambiguous(existing_tag, &effective_tag))
                {
                    return Err(ConfigError::Invalid(format!(
                        "sources {previous:?} and {identity:?} have ambiguous tags \
                         {existing_tag:?} and {effective_tag:?} in bank {bank_id:?}; both '--' \
                         and path separators are used in Hindsight document ids, so they can \
                         collide"
                    )));
                }
                same_bank.push((effective_tag.clone(), identity));
                project_sources.push(DocsSource {
                    project: project.clone(),
                    tag: effective_tag,
                    root: resolve_root(root, base, env)?,
                    bank_id,
                    docs_include: source.docs_include.clone(),
                    docs_exclude: source.docs_exclude.clone(),
                    document_format,
                });
            }
            let transcript = transcript_source(project, table, &document.defaults, base, env)?;
            if let Some(transcript) = &transcript {
                // The transcript source row is `(project, "transcripts", root)`;
                // a docs source with the same tag and root would alias it in
                // `upsert_source` and flip its source_kind.
                if project_sources
                    .iter()
                    .any(|source| source.tag == transcript.tag && source.root == transcript.root)
                {
                    return Err(ConfigError::Invalid(format!(
                        "project {project:?} has a docs source with tag {:?} on the same root as \
                         paths.transcripts_dir; rename the docs source tag",
                        transcript.tag
                    )));
                }
            }
            let git_roots = if git_sync_enabled {
                git_sync_roots(project, table, base, env)?
            } else {
                Vec::new()
            };
            let project_issues = issue_streams_for(project, table, &document.defaults, base, env)?;
            if project_sources.is_empty() && transcript.is_none() && project_issues.is_empty() {
                return Err(ConfigError::Invalid(format!(
                    "project {project:?} has no docs sources with docs_include patterns, no \
                     enabled transcript source, and no issue sources"
                )));
            }
            sources.extend(project_sources);
            if let Some(transcript) = transcript {
                transcripts.push(transcript);
            }
            issue_streams.extend(project_issues);
            if !git_roots.is_empty() {
                git_sync.push(GitSyncGroup {
                    project: project.clone(),
                    interval: Duration::from_secs(git_sync_seconds),
                    roots: git_roots,
                });
            }
        }

        let scan_interval_secs = document
            .defaults
            .scan_interval_seconds
            .unwrap_or(DEFAULT_SCAN_INTERVAL_SECS);
        if !(MIN_SCAN_INTERVAL_SECS..=MAX_SCAN_INTERVAL_SECS).contains(&scan_interval_secs) {
            return Err(ConfigError::Invalid(format!(
                "scan_interval_seconds must be between {MIN_SCAN_INTERVAL_SECS} and \
                 {MAX_SCAN_INTERVAL_SECS}"
            )));
        }
        let comment_revalidate_secs = document
            .defaults
            .comment_revalidate_interval_seconds
            .unwrap_or(DEFAULT_COMMENT_REVALIDATE_INTERVAL_SECS);
        if comment_revalidate_secs < MIN_COMMENT_REVALIDATE_INTERVAL_SECS {
            return Err(ConfigError::Invalid(format!(
                "comment_revalidate_interval_seconds must be at least \
                 {MIN_COMMENT_REVALIDATE_INTERVAL_SECS}"
            )));
        }
        let concurrency = document.defaults.concurrency.unwrap_or(DEFAULT_CONCURRENCY);
        if concurrency == 0 || concurrency > MAX_CONCURRENCY {
            return Err(ConfigError::Invalid(format!(
                "concurrency must be between 1 and {MAX_CONCURRENCY}"
            )));
        }
        validate_bank_streams(&issue_streams)
            .map_err(|error| ConfigError::Invalid(format!("issue streams: {error}")))?;

        Ok(Self {
            config_path: path,
            hindsight_url: env_hindsight
                .unwrap_or_else(|| hindsight_url.unwrap_or_else(|| DEFAULT_HINDSIGHT_URL.into())),
            database_url: env_database
                .unwrap_or_else(|| database_url.unwrap_or_else(|| DEFAULT_PG_DSN.into())),
            scan_interval: Duration::from_secs(scan_interval_secs),
            comment_revalidate_interval: Duration::from_secs(comment_revalidate_secs),
            concurrency,
            allow_empty_root: document.defaults.allow_empty_root.unwrap_or(false),
            audit_retention_days: DEFAULT_AUDIT_RETENTION_DAYS,
            sources,
            transcripts,
            issue_streams,
            issue_credentials: IssueCredentials::from_env(env),
            git_sync,
            git_sync_enabled: false,
        })
    }

    pub fn with_scan_interval(mut self, interval: Duration) -> Result<Self, ConfigError> {
        let seconds = interval.as_secs();
        if !(MIN_SCAN_INTERVAL_SECS..=MAX_SCAN_INTERVAL_SECS).contains(&seconds) {
            return Err(ConfigError::Invalid(format!(
                "scan interval must be between {MIN_SCAN_INTERVAL_SECS} and \
                 {MAX_SCAN_INTERVAL_SECS} seconds"
            )));
        }
        self.scan_interval = interval;
        Ok(self)
    }

    pub fn with_concurrency(mut self, concurrency: usize) -> Result<Self, ConfigError> {
        if concurrency == 0 || concurrency > MAX_CONCURRENCY {
            return Err(ConfigError::Invalid(format!(
                "concurrency must be between 1 and {MAX_CONCURRENCY}"
            )));
        }
        self.concurrency = concurrency;
        Ok(self)
    }

    pub fn with_allow_empty_root(mut self, allow: bool) -> Self {
        self.allow_empty_root = allow;
        self
    }

    /// Explicit runtime activation: `git_sync = true` only opts a project in;
    /// the service must also pass `--git-sync` (or call this with `true`).
    pub fn with_git_sync_enabled(mut self, enabled: bool) -> Self {
        self.git_sync_enabled = enabled;
        if !enabled {
            self.git_sync.clear();
        }
        self
    }

    /// Activate git-sync only for named projects. Unknown names and an empty
    /// result are configuration errors so a typo cannot silently disable the
    /// very freshness contract git-sync exists to provide.
    pub fn with_git_sync_projects(mut self, projects: &[String]) -> Result<Self, ConfigError> {
        if projects.is_empty() {
            return Err(ConfigError::Invalid(
                "--git-sync-project requires at least one project".to_string(),
            ));
        }
        for project in projects {
            if !self.git_sync.iter().any(|group| &group.project == project) {
                return Err(ConfigError::Invalid(format!(
                    "project {project:?} has no enabled git_sync group"
                )));
            }
        }
        self.git_sync
            .retain(|group| projects.iter().any(|project| project == &group.project));
        self.git_sync_enabled = true;
        Ok(self)
    }

    /// Set audit-event retention (NIST AU-11). Zero is rejected so a misread
    /// flag cannot silently erase the entire audit trail on the next start.
    pub fn with_audit_retention_days(mut self, days: u32) -> Result<Self, ConfigError> {
        if days == 0 {
            return Err(ConfigError::Invalid(
                "audit retention must be at least 1 day".to_string(),
            ));
        }
        if crate::audit::retention_cutoff(Utc::now(), days).is_none() {
            return Err(ConfigError::Invalid(format!(
                "audit retention of {days} days is outside the supported date range"
            )));
        }
        self.audit_retention_days = days;
        Ok(self)
    }

    /// Distinct bank ids in first-seen order for the worker supervisor.
    pub fn bank_ids(&self) -> Vec<String> {
        let mut banks = Vec::new();
        for bank_id in self
            .sources
            .iter()
            .map(|source| &source.bank_id)
            .chain(self.transcripts.iter().map(|source| &source.bank_id))
            .chain(self.issue_streams.iter().map(|stream| &stream.bank_id))
        {
            if !banks.contains(bank_id) {
                banks.push(bank_id.clone());
            }
        }
        banks
    }
}

/// `document_base_id` joins the tag and the path with `--`, and path
/// separators become `--` too. A tag that extends another with one or more
/// hyphens can therefore produce the same id for a different path
/// (repo + -intro vs repo- + intro, or repo + docs/intro vs repo--docs + intro).
fn tags_ambiguous(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    let (shorter, longer) = if left.len() < right.len() {
        (left, right)
    } else {
        (right, left)
    };
    longer
        .strip_prefix(shorter)
        .is_some_and(|suffix| !suffix.is_empty() && (suffix.starts_with("--") || suffix == "-"))
}

fn merge_runtime_value(
    slot: &mut Option<String>,
    value: String,
    field: &str,
    project: &str,
) -> Result<(), ConfigError> {
    match slot {
        Some(existing) if *existing != value => Err(ConfigError::Invalid(format!(
            "selected projects disagree on {field} (project {project:?}); set it once in \
             [defaults] or run one project at a time"
        ))),
        Some(_) => Ok(()),
        None => {
            *slot = Some(value);
            Ok(())
        }
    }
}

/// `effective_source_tag` from `project_config.py`: a branch-qualified source
/// must not collide with the same checkout's main-branch document ids.
pub fn effective_source_tag(tag: &str, branch: Option<&str>) -> String {
    let branch = branch.unwrap_or("").trim();
    if branch.is_empty() || branch == "main" || branch == "default" {
        return tag.to_string();
    }
    if let Some(release) = branch.strip_prefix("release/") {
        return format!("{tag}@release-{release}");
    }
    if is_version_branch(branch) {
        return format!("{tag}@release-{branch}");
    }
    let safe: String = branch
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
                character
            } else {
                '-'
            }
        })
        .collect();
    let safe = safe.trim_matches('-');
    format!(
        "{tag}@branch-{}",
        if safe.is_empty() { "unknown" } else { safe }
    )
}

fn is_version_branch(branch: &str) -> bool {
    let mut characters = branch.chars();
    matches!(characters.next(), Some('v'))
        && characters
            .as_str()
            .split_once('.')
            .is_some_and(|(major, minor)| {
                !major.is_empty()
                    && !minor.is_empty()
                    && major.chars().all(|character| character.is_ascii_digit())
                    && minor.chars().all(|character| character.is_ascii_digit())
            })
}

/// Parse one project's transcript settings, mirroring
/// `project_config.py:764-777` on the `[defaults]`-merged settings table:
/// `transcripts` (legacy `transcript_enabled`) enables the source;
/// `transcript_bank` (legacy `transcripts_bank`) is shape-checked whenever it
/// is set, even when transcripts are disabled; the directory comes from
/// `paths.transcripts_dir` (project paths override `[defaults.paths]`) with
/// `~`/environment expansion resolved against the config file.
/// Roots for the Python-compatible git-sync app. This iterates the raw source
/// table so code-only sources (owned by zvec-grep) still keep their checkout
/// fresh, matching `config.sources` in `src/engram/project_config.py`.
fn git_sync_roots(
    project: &str,
    table: &ProjectTable,
    config_dir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<PathBuf>, ConfigError> {
    let mut roots = Vec::new();
    let mut seen = HashSet::new();
    for (index, source) in table.sources.iter().enumerate() {
        let root = source
            .root
            .as_deref()
            .map(str::trim)
            .filter(|root| !root.is_empty())
            .ok_or_else(|| {
                ConfigError::Invalid(format!(
                    "project {project:?} source {index} root must be a non-empty string for \
                     git_sync"
                ))
            })?;
        let root = resolve_root(root, config_dir, env)?;
        // Canonicalize so two projects naming one checkout through a symlink,
        // `..`, or `./` share one pull lock and one generation key.
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        if seen.insert(root.clone()) {
            roots.push(root);
        }
    }
    Ok(roots)
}

fn transcript_source(
    project: &str,
    table: &ProjectTable,
    defaults: &DefaultsTable,
    config_dir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<TranscriptSource>, ConfigError> {
    let enabled = table
        .transcripts
        .or(defaults.transcripts)
        .or(table.transcript_enabled)
        .or(defaults.transcript_enabled)
        .unwrap_or(false);
    let bank = table
        .transcript_bank
        .clone()
        .or(defaults.transcript_bank.clone())
        .or_else(|| {
            table
                .transcripts_bank
                .clone()
                .or(defaults.transcripts_bank.clone())
        })
        .map(|bank| bank.trim().to_string());
    let dir = merged_transcripts_dir(table, defaults);
    if let Some(bank) = &bank {
        validate_bank(bank, project, "transcript_bank")?;
    }
    if let Some(dir) = &dir {
        // Python's settings.path validates the shape whenever the key exists,
        // even when transcripts are disabled.
        if dir.trim().is_empty() {
            return Err(ConfigError::Invalid(format!(
                "project {project:?} path 'transcripts_dir' must be a non-empty string"
            )));
        }
    }
    if !enabled {
        return Ok(None);
    }
    let bank = bank.ok_or_else(|| {
        ConfigError::Invalid(format!(
            "project {project:?} transcripts requires transcript_bank and paths.transcripts_dir"
        ))
    })?;
    let raw_dir = dir.map(|dir| dir.trim().to_string()).ok_or_else(|| {
        ConfigError::Invalid(format!(
            "project {project:?} transcripts requires transcript_bank and paths.transcripts_dir"
        ))
    })?;
    let workspace_prefixes = table
        .workspace_prefixes
        .clone()
        .or_else(|| defaults.workspace_prefixes.clone())
        .unwrap_or_default();
    if workspace_prefixes.is_empty() {
        return Err(ConfigError::Invalid(format!(
            "project {project:?} transcripts requires workspace_prefixes"
        )));
    }
    Ok(Some(TranscriptSource {
        project: project.to_string(),
        tag: "transcripts".to_string(),
        root: resolve_root(&raw_dir, config_dir, env)?,
        bank_id: bank,
        workspace_prefixes,
    }))
}

/// Python's `strings()` on the `[defaults]`-merged table: a scalar is split on
/// commas with blank parts dropped, and list entries are trimmed.
fn merged_transcripts_dir(table: &ProjectTable, defaults: &DefaultsTable) -> Option<String> {
    table
        .paths
        .get("transcripts_dir")
        .or_else(|| defaults.paths.get("transcripts_dir"))
        .map(|value| value.trim().to_string())
}

fn comma_one_or_many<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<StringOrVec>::deserialize(deserializer)?;
    let values = match value {
        None => return Ok(None),
        Some(StringOrVec::One(scalar)) => scalar
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect(),
        Some(StringOrVec::Many(values)) => {
            let trimmed: Vec<String> = values
                .into_iter()
                .map(|value| value.trim().to_string())
                .collect();
            if trimmed.iter().any(|value| value.is_empty()) {
                return Err(serde::de::Error::custom(
                    "prefix arrays must contain non-empty strings",
                ));
            }
            trimmed
        }
    };
    Ok(Some(values))
}

/// `_bank(settings, "issues_bank", "-issues")`: explicit value wins, then the
/// unique `banks` entry ending in `-issues`. `None` means "no issue sources".
fn resolve_issues_bank(
    project: &str,
    table: &ProjectTable,
    defaults: &DefaultsTable,
) -> Result<Option<String>, ConfigError> {
    if let Some(explicit) = table
        .issues_bank
        .as_deref()
        .or(defaults.issues_bank.as_deref())
    {
        let explicit = explicit.trim();
        validate_bank(explicit, project, "issues_bank")?;
        return Ok(Some(explicit.to_string()));
    }
    let banks = if table.banks.is_empty() {
        &defaults.banks
    } else {
        &table.banks
    };
    let matches: Vec<&String> = banks
        .iter()
        .filter(|bank| bank.ends_with("-issues"))
        .collect();
    match matches.as_slice() {
        [] => Ok(None),
        [bank] => {
            validate_bank(bank, project, "issues bank")?;
            Ok(Some((*bank).clone()))
        }
        _ => Err(ConfigError::Invalid(format!(
            "project {project:?} has multiple -issues banks; set issues_bank explicitly"
        ))),
    }
}

/// Build every issue/discussion/board stream for one project, mirroring
/// `project_config.py::_issue_sources` plus the legacy flat `issues_repos` /
/// `pr_repos` / `jira_project` form.
fn issue_streams_for(
    project: &str,
    table: &ProjectTable,
    defaults: &DefaultsTable,
    config_dir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<IssueStream>, ConfigError> {
    // CM-6: one validated interval per project, applied to every stream so the
    // legacy, issue_sources, discussions, board and Jira forms behave alike.
    let interval = full_reconcile_interval(
        project,
        table
            .full_reconcile_interval_seconds
            .or(defaults.full_reconcile_interval_seconds),
    )?;
    let mut streams = issue_streams_for_impl(project, table, defaults, config_dir, env)?;
    for stream in &mut streams {
        stream.full_reconcile_interval_seconds = interval;
    }
    Ok(streams)
}

fn issue_streams_for_impl(
    project: &str,
    table: &ProjectTable,
    defaults: &DefaultsTable,
    config_dir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<IssueStream>, ConfigError> {
    if let Some(provider) = table
        .issue_provider
        .as_deref()
        .or(defaults.issue_provider.as_deref())
    {
        let provider = provider.trim().to_ascii_lowercase();
        if provider != "github" && provider != "jira" {
            return Err(ConfigError::Invalid(format!(
                "project {project:?} issue_provider must be 'github' or 'jira'"
            )));
        }
    }
    let raw_sources = if table.issue_sources.is_empty() {
        &defaults.issue_sources
    } else {
        &table.issue_sources
    };
    let mut streams = Vec::new();
    if raw_sources.is_empty() {
        let issues_repos = table
            .issues_repos
            .clone()
            .or_else(|| defaults.issues_repos.clone())
            .unwrap_or_default();
        let pr_repos = table
            .pr_repos
            .clone()
            .or_else(|| defaults.pr_repos.clone())
            .unwrap_or_default();
        let provider = table
            .issue_provider
            .as_deref()
            .or(defaults.issue_provider.as_deref())
            .map(|value| value.trim().to_ascii_lowercase())
            .unwrap_or_else(|| "github".to_string());
        if provider != "github" && provider != "jira" {
            return Err(ConfigError::Invalid(format!(
                "project {project:?} issue_provider must be 'github' or 'jira'"
            )));
        }
        let jira_configured = provider == "jira"
            || table
                .jira_project
                .as_deref()
                .or(defaults.jira_project.as_deref())
                .is_some();
        if issues_repos.is_empty() && pr_repos.is_empty() && !jira_configured {
            return Ok(streams);
        }
        let bank = resolve_issues_bank(project, table, defaults)?.ok_or_else(|| {
            ConfigError::Invalid(format!(
                "project {project:?} has issue sources but no issues_bank and no banks entry \
                 ending in -issues"
            ))
        })?;
        if !issues_repos.is_empty() && provider != "jira" {
            let kinds = if pr_repos.is_empty() {
                vec![GitHubKind::Issue, GitHubKind::Pr]
            } else {
                vec![GitHubKind::Issue]
            };
            push_github_streams(
                &mut streams,
                project,
                &bank,
                &issues_repos,
                &kinds,
                None,
                10_000,
            );
        }
        if !pr_repos.is_empty() {
            let limit = positive_limit(
                project,
                "pr_limit",
                table.pr_limit.or(defaults.pr_limit),
                10_000,
            )?;
            push_github_streams(
                &mut streams,
                project,
                &bank,
                &pr_repos,
                &[GitHubKind::Pr],
                None,
                limit,
            );
        }
        if jira_configured {
            let jira = JiraSettings::merged(table, defaults)?;
            let limit = positive_limit(
                project,
                "jira_limit",
                table.jira_limit.or(defaults.jira_limit),
                10_000,
            )?;
            if let Some(stream) = jira.into_stream(
                JiraStreamArgs {
                    project,
                    bank: &bank,
                    prefix: None,
                    limit,
                    config_dir,
                    required: provider == "jira",
                },
                env,
            )? {
                streams.push(stream);
            }
        }
        return Ok(streams);
    }

    if raw_sources.is_empty() {
        return Ok(streams);
    }
    let bank = resolve_issues_bank(project, table, defaults)?.ok_or_else(|| {
        ConfigError::Invalid(format!(
            "project {project:?} has issue sources but no issues_bank and no banks entry \
             ending in -issues"
        ))
    })?;
    for (index, raw) in raw_sources.iter().enumerate() {
        let name = raw
            .name
            .clone()
            .unwrap_or_else(|| format!("source-{index}"));
        let provider = raw
            .provider
            .as_deref()
            .or(raw.kind.as_deref())
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                ConfigError::Invalid(format!(
                    "project {project:?} issue source {name:?} requires provider"
                ))
            })?;
        let before = streams.len();
        match provider.as_str() {
            "github" => {
                let repos = raw.repos();
                if repos.is_empty() {
                    return Err(ConfigError::Invalid(format!(
                        "project {project:?} issue source {name:?} requires repos"
                    )));
                }
                let kinds = raw.item_kinds(project, &name)?;
                let limit = positive_limit(project, "limit", raw.limit, 10_000)?;
                push_github_streams(
                    &mut streams,
                    project,
                    &bank,
                    &repos,
                    &kinds,
                    raw.document_prefix.as_deref(),
                    limit,
                );
            }
            "github_discussions" => {
                let repos = raw.repos();
                if repos.is_empty() {
                    return Err(ConfigError::Invalid(format!(
                        "project {project:?} issue source {name:?} requires repos"
                    )));
                }
                let limit = positive_limit(project, "limit", raw.limit, 10_000)?;
                for repo in repos {
                    streams.push(IssueStream::github_discussions(
                        project,
                        &bank,
                        &repo,
                        raw.document_prefix.as_deref(),
                        limit,
                    ));
                }
            }
            "github_projects" => {
                if raw.limit.is_some() {
                    return Err(ConfigError::Invalid(format!(
                        "project {project:?} issue source {name:?} does not support limit; \
                         board snapshots are always complete"
                    )));
                }
                let organization = raw
                    .organization
                    .as_deref()
                    .or(raw.github_organization.as_deref())
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        ConfigError::Invalid(format!(
                            "project {project:?} issue source {name:?} requires organization"
                        ))
                    })?;
                let numbers = raw.project_numbers(project, &name)?;
                if numbers.is_empty() {
                    return Err(ConfigError::Invalid(format!(
                        "project {project:?} issue source {name:?} requires project_numbers"
                    )));
                }
                for number in numbers {
                    streams.push(IssueStream::github_project(
                        project,
                        &bank,
                        organization,
                        number,
                        raw.document_prefix.as_deref(),
                    ));
                }
            }
            "jira" => {
                let jira = JiraSettings::merged_source(raw, table, defaults)?;
                let limit = positive_limit(project, "limit", raw.limit, 10_000)?;
                if let Some(stream) = jira.into_stream(
                    JiraStreamArgs {
                        project,
                        bank: &bank,
                        prefix: raw.document_prefix.as_deref(),
                        limit,
                        config_dir,
                        required: true,
                    },
                    env,
                )? {
                    streams.push(stream);
                }
            }
            other => {
                return Err(ConfigError::Invalid(format!(
                    "project {project:?} issue source {name:?} has unsupported provider {other:?}"
                )))
            }
        }
        for stream in streams.iter_mut().skip(before) {
            apply_chunking(stream, project, &name, raw)?;
        }
    }
    Ok(streams)
}

fn push_github_streams(
    streams: &mut Vec<IssueStream>,
    project: &str,
    bank: &str,
    repos: &[String],
    kinds: &[GitHubKind],
    prefix: Option<&str>,
    limit: usize,
) {
    for repo in repos {
        for kind in kinds {
            streams.push(IssueStream::github(
                project, bank, repo, *kind, prefix, limit,
            ));
        }
    }
}

fn positive_limit(
    project: &str,
    field: &str,
    raw: Option<i64>,
    default: usize,
) -> Result<usize, ConfigError> {
    match raw {
        None => Ok(default),
        Some(value) if value > 0 => Ok(value as usize),
        Some(value) => Err(ConfigError::Invalid(format!(
            "project {project:?} issue source {field} must be positive, got {value}"
        ))),
    }
}

fn full_reconcile_interval(project: &str, raw: Option<i64>) -> Result<i64, ConfigError> {
    let value = raw.unwrap_or(DEFAULT_FULL_RECONCILE_INTERVAL_SECS);
    if !(MIN_FULL_RECONCILE_INTERVAL_SECS..=MAX_FULL_RECONCILE_INTERVAL_SECS).contains(&value) {
        return Err(ConfigError::Invalid(format!(
            "project {project:?} full_reconcile_interval_seconds must be between \
             {MIN_FULL_RECONCILE_INTERVAL_SECS} and {MAX_FULL_RECONCILE_INTERVAL_SECS}, got {value}"
        )));
    }
    Ok(value)
}

fn apply_chunking(
    stream: &mut IssueStream,
    project: &str,
    name: &str,
    raw: &IssueSourceTable,
) -> Result<(), ConfigError> {
    let size = raw.chunk_size.unwrap_or(1200);
    let overlap = raw.chunk_overlap.unwrap_or(300);
    if size <= 0 || overlap <= 0 || overlap >= size {
        return Err(ConfigError::Invalid(format!(
            "project {project:?} issue source {name:?} chunk sizes must be positive and \
             chunk_overlap smaller than chunk_size"
        )));
    }
    stream.chunk_size = size as usize;
    stream.chunk_overlap = overlap as usize;
    Ok(())
}

struct JiraStreamArgs<'a> {
    project: &'a str,
    bank: &'a str,
    prefix: Option<&'a str>,
    limit: usize,
    config_dir: &'a Path,
    required: bool,
}

struct JiraInput<'a> {
    server: Option<&'a str>,
    email: Option<&'a str>,
    jql: Option<&'a str>,
    jql_file: Option<&'a str>,
    template: Option<&'a str>,
    project: Option<&'a str>,
}

/// The merged Jira settings for one provider record. A nested `[jira]` table
/// wins over flat project keys, matching `project_config.py`'s
/// `jira.get(key, settings.get(key))` merge. Per-source flat keys win over a
/// per-source nested table, matching `_issue_sources`.
struct JiraSettings {
    server: Option<String>,
    email: Option<String>,
    jql: Option<String>,
    jql_file: Option<String>,
    template: String,
    project: Option<String>,
}

impl JiraSettings {
    fn merged(table: &ProjectTable, defaults: &DefaultsTable) -> Result<Self, ConfigError> {
        let nested = table.jira.clone().unwrap_or_default();
        let default_nested = defaults.jira.clone().unwrap_or_default();
        Self::build(JiraInput {
            server: nested
                .server
                .as_deref()
                .or(default_nested.server.as_deref())
                .or(table.jira_server.as_deref())
                .or(defaults.jira_server.as_deref()),
            email: nested
                .email
                .as_deref()
                .or(default_nested.email.as_deref())
                .or(table.jira_email.as_deref())
                .or(defaults.jira_email.as_deref()),
            jql: nested
                .jql
                .as_deref()
                .or(default_nested.jql.as_deref())
                .or(table.jira_jql.as_deref())
                .or(defaults.jira_jql.as_deref()),
            jql_file: nested
                .jql_file
                .as_deref()
                .or(default_nested.jql_file.as_deref())
                .or(table.jira_jql_file.as_deref())
                .or(defaults.jira_jql_file.as_deref()),
            template: nested
                .jql_template
                .as_deref()
                .or(default_nested.jql_template.as_deref())
                .or(table.jira_jql_template.as_deref())
                .or(defaults.jira_jql_template.as_deref()),
            project: table
                .jira_project
                .as_deref()
                .or(defaults.jira_project.as_deref())
                .or(nested.project.as_deref())
                .or(nested.tracker_project.as_deref())
                .or(default_nested.project.as_deref())
                .or(default_nested.tracker_project.as_deref()),
        })
    }

    fn merged_source(
        raw: &IssueSourceTable,
        table: &ProjectTable,
        defaults: &DefaultsTable,
    ) -> Result<Self, ConfigError> {
        let fallback = Self::merged(table, defaults)?;
        let nested = raw.jira.clone().unwrap_or_default();
        Self::build(JiraInput {
            server: raw
                .server
                .as_deref()
                .or(nested.server.as_deref())
                .or(fallback.server.as_deref()),
            email: raw
                .email
                .as_deref()
                .or(nested.email.as_deref())
                .or(fallback.email.as_deref()),
            jql: raw
                .jql
                .as_deref()
                .or(nested.jql.as_deref())
                .or(fallback.jql.as_deref()),
            jql_file: raw
                .jql_file
                .as_deref()
                .or(nested.jql_file.as_deref())
                .or(fallback.jql_file.as_deref()),
            template: raw
                .jql_template
                .as_deref()
                .or(nested.jql_template.as_deref())
                .or(Some(fallback.template.as_str())),
            project: raw
                .project
                .as_deref()
                .or(raw.tracker_project.as_deref())
                .or(nested.project.as_deref())
                .or(nested.tracker_project.as_deref())
                .or(fallback.project.as_deref()),
        })
    }

    fn build(input: JiraInput<'_>) -> Result<Self, ConfigError> {
        let template = input
            .template
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("key in ({keys}) order by updated desc")
            .to_string();
        let jql_file = input
            .jql_file
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        Ok(Self {
            server: input
                .server
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            email: input
                .email
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            jql: input
                .jql
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            jql_file,
            template,
            project: input
                .project
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
        })
    }

    fn into_stream(
        self,
        args: JiraStreamArgs<'_>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Option<IssueStream>, ConfigError> {
        let project = args.project;
        let (server, email) = match (self.server, self.email) {
            (Some(server), Some(email)) => (server, email),
            _ if args.required => {
                return Err(ConfigError::Invalid(format!(
                    "project {project:?} Jira source requires server and email"
                )))
            }
            _ => return Ok(None),
        };
        // Python prefers an explicit JQL, then a project-derived query, and
        // only then the configured file (`_jql_from_provider`).
        let jql = self.jql.or_else(|| {
            self.project
                .as_ref()
                .map(|project| format!("project = {project} order by created desc"))
        });
        if jql.is_none() && self.jql_file.is_none() {
            return Err(ConfigError::Invalid(format!(
                "project {project:?} Jira source requires jql, jql_file, or project"
            )));
        }
        // A file-driven query must consume the keys. A template that ignores
        // `{keys}` would turn a scoped key list into a project-wide query.
        if jql.is_none() && self.jql_file.is_some() && !self.template.contains("{keys}") {
            return Err(ConfigError::Invalid(format!(
                "project {project:?} jira_jql_template must contain {{keys}} when jql_file is used"
            )));
        }
        let jql_file = self
            .jql_file
            .as_deref()
            .map(|raw| resolve_root(raw, args.config_dir, env))
            .transpose()?
            .map(|path| path.to_string_lossy().to_string());
        let tracker = self
            .project
            .clone()
            .or_else(|| jql.as_deref().and_then(derive_jira_project))
            .unwrap_or_else(|| "jira".to_string());
        let mut stream = IssueStream::jira(
            args.project,
            args.bank,
            &server,
            &email,
            jql.as_deref().unwrap_or(""),
            &tracker,
            args.limit,
        )
        .with_document_prefix(args.prefix);
        stream.jira_jql = jql;
        stream.jira_jql_file = jql_file;
        stream.jira_jql_template = Some(self.template);
        Ok(Some(stream))
    }
}

fn derive_jira_project(jql: &str) -> Option<String> {
    let project = regex::Regex::new(r#"(?i)\bproject\s*=\s*"?([A-Z][A-Z0-9_-]*)"#).ok()?;
    if let Some(captures) = project.captures(jql) {
        return captures.get(1).map(|value| value.as_str().to_string());
    }
    let key = regex::Regex::new(r"\b([A-Z][A-Z0-9_]+)-\d+\b").ok()?;
    key.captures(jql)
        .and_then(|captures| captures.get(1))
        .map(|value| value.as_str().to_string())
}

fn resolve_docs_bank(project: &str, table: &ProjectTable) -> Result<String, ConfigError> {
    if let Some(explicit) = table.docs_bank.as_deref() {
        let explicit = explicit.trim();
        validate_bank(explicit, project, "docs_bank")?;
        return Ok(explicit.to_string());
    }
    let matches: Vec<&String> = table
        .banks
        .iter()
        .filter(|bank| bank.ends_with("-docs"))
        .collect();
    match matches.as_slice() {
        [] => Err(ConfigError::Invalid(format!(
            "project {project:?} has docs sources but no docs_bank and no banks entry ending in -docs"
        ))),
        [bank] => {
            validate_bank(bank, project, "docs bank")?;
            Ok((*bank).clone())
        }
        _ => Err(ConfigError::Invalid(format!(
            "project {project:?} has multiple -docs banks; set docs_bank explicitly"
        ))),
    }
}

fn validate_project_name(project: &str) -> Result<(), ConfigError> {
    let mut characters = project.chars();
    let valid_start = characters
        .next()
        .is_some_and(|character| character.is_ascii_alphanumeric());
    let valid_rest = characters
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-'));
    if !valid_start || !valid_rest {
        return Err(ConfigError::Invalid(format!(
            "invalid project name {project:?}"
        )));
    }
    Ok(())
}

/// C8 / SI-10 / ASVS 2.1.1: a PDF source must restrict every include pattern
/// to PDF extensions. The check is deliberately syntactic and conservative:
/// take the final dot-segment (`pdf` or `{pdf,PDF}`) and accept it only when
/// every alternative is `pdf` case-insensitively. An operator who needs
/// wildcards, character classes, or alternation outside the extension must
/// spell the patterns so the extension stays inspectable; a false rejection is
/// safer than handing Markdown or binary files to the PDF parser.
fn include_targets_only_pdf(pattern: &str) -> bool {
    let trimmed = pattern.trim().trim_end_matches('/');
    let Some((_, extension)) = trimmed.rsplit_once('.') else {
        return false;
    };
    let braced = extension
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'));
    let alternatives: Vec<&str> = match braced {
        Some(inner) => inner.split(',').collect(),
        None => vec![extension],
    };
    let mut seen = false;
    for alternative in alternatives {
        seen = true;
        let candidate = alternative.trim();
        if !candidate.eq_ignore_ascii_case("pdf") {
            return false;
        }
    }
    seen
}

fn validate_source_tag(tag: &str, project: &str, index: usize) -> Result<(), ConfigError> {
    let mut characters = tag.chars();
    let valid_start = characters
        .next()
        .is_some_and(|character| character.is_ascii_alphanumeric());
    let valid_rest = characters.all(|character| {
        character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '@' | '-')
    });
    if !valid_start || !valid_rest {
        return Err(ConfigError::Invalid(format!(
            "project {project:?} source {index} tag must match \
             ^[A-Za-z0-9][A-Za-z0-9._@-]*$, got {tag:?}"
        )));
    }
    Ok(())
}

fn validate_bank(bank: &str, project: &str, label: &str) -> Result<(), ConfigError> {
    let mut characters = bank.chars();
    let valid_start = characters
        .next()
        .is_some_and(|character| character.is_ascii_alphanumeric());
    let valid_rest = characters
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-'));
    let valid = !bank.is_empty() && bank.len() <= 128 && valid_start && valid_rest;
    if !valid {
        return Err(ConfigError::Invalid(format!(
            "project {project:?} {label} {bank:?} is not path-segment safe"
        )));
    }
    Ok(())
}

fn resolve_config_path(
    config_path: Option<&Path>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<PathBuf, ConfigError> {
    let expanded = match config_path {
        Some(path) => match path.to_str() {
            Some(text) => expand_path(text, env),
            None => path.to_path_buf(),
        },
        None => {
            let selected =
                env("ENGRAM_PROJECTS_CONFIG").unwrap_or_else(|| DEFAULT_CONFIG_PATH.to_string());
            expand_path(&selected, env)
        }
    };
    Ok(if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .map_err(|source| ConfigError::Read {
                path: expanded.clone(),
                source,
            })?
            .join(expanded)
    })
}

fn resolve_root(
    raw: &str,
    config_dir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<PathBuf, ConfigError> {
    let expanded = expand_path(raw.trim(), env);
    if expanded.as_os_str().is_empty() {
        return Err(ConfigError::Invalid(
            "a source root expands to an empty path".to_string(),
        ));
    }
    Ok(if expanded.is_absolute() {
        expanded
    } else {
        config_dir.join(expanded)
    })
}

fn expand_path(raw: &str, env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    let expanded_vars = expand_vars(raw, env);
    if expanded_vars == "~" {
        if let Some(home) = env("HOME") {
            return PathBuf::from(home);
        }
    }
    if let Some(rest) = expanded_vars.strip_prefix("~/") {
        if let Some(home) = env("HOME") {
            return PathBuf::from(home).join(rest.trim_start_matches('/'));
        }
    }
    PathBuf::from(expanded_vars)
}

fn expand_vars(raw: &str, env: &dyn Fn(&str) -> Option<String>) -> String {
    let mut output = String::with_capacity(raw.len());
    let mut characters = raw.char_indices().peekable();
    while let Some((_, character)) = characters.next() {
        if character != '$' {
            output.push(character);
            continue;
        }
        let Some((_, next)) = characters.peek().copied() else {
            output.push('$');
            continue;
        };
        if next == '{' {
            characters.next();
            let mut name = String::new();
            let mut closed = false;
            for (_, value) in characters.by_ref() {
                if value == '}' {
                    closed = true;
                    break;
                }
                name.push(value);
            }
            if closed {
                if let Some(value) = env(&name) {
                    output.push_str(&value);
                } else {
                    output.push_str("${");
                    output.push_str(&name);
                    output.push('}');
                }
                continue;
            }
            output.push_str("${");
            output.push_str(&name);
            continue;
        }
        if next.is_ascii_alphabetic() || next == '_' {
            let mut name = String::new();
            while let Some((_, value)) = characters.peek().copied() {
                if value.is_ascii_alphanumeric() || value == '_' {
                    name.push(value);
                    characters.next();
                } else {
                    break;
                }
            }
            if let Some(value) = env(&name) {
                output.push_str(&value);
            } else {
                output.push('$');
                output.push_str(&name);
            }
            continue;
        }
        output.push('$');
    }
    output
}

#[derive(Debug, Default, Deserialize)]
struct ConfigDocument {
    #[serde(default)]
    defaults: DefaultsTable,
    #[serde(default)]
    projects: BTreeMap<String, ProjectTable>,
}

#[derive(Debug, Default, Deserialize)]
struct DefaultsTable {
    hindsight_url: Option<String>,
    pg_dsn: Option<String>,
    scan_interval_seconds: Option<u64>,
    comment_revalidate_interval_seconds: Option<u64>,
    /// Periodic full reconcile for GitHub issue/PR streams (issue #324).
    full_reconcile_interval_seconds: Option<i64>,
    concurrency: Option<usize>,
    allow_empty_root: Option<bool>,
    git_sync: Option<bool>,
    git_sync_seconds: Option<i64>,
    #[serde(default)]
    transcripts: Option<bool>,
    #[serde(default)]
    transcript_enabled: Option<bool>,
    #[serde(default)]
    transcript_bank: Option<String>,
    #[serde(default)]
    transcripts_bank: Option<String>,
    #[serde(default, deserialize_with = "comma_one_or_many")]
    workspace_prefixes: Option<Vec<String>>,
    #[serde(default)]
    paths: BTreeMap<String, String>,
    // Issue settings may live in [defaults]; Python merges them into every
    // project, including a defaults-level `issue_sources` array.
    #[serde(default)]
    issue_sources: Vec<IssueSourceTable>,
    issues_bank: Option<String>,
    #[serde(default, deserialize_with = "one_or_many")]
    banks: Vec<String>,
    #[serde(default, deserialize_with = "comma_one_or_many")]
    issues_repos: Option<Vec<String>>,
    #[serde(default, deserialize_with = "comma_one_or_many")]
    pr_repos: Option<Vec<String>>,
    issue_provider: Option<String>,
    jira: Option<JiraTable>,
    jira_server: Option<String>,
    jira_email: Option<String>,
    jira_jql: Option<String>,
    jira_jql_file: Option<String>,
    jira_jql_template: Option<String>,
    jira_project: Option<String>,
    jira_limit: Option<i64>,
    pr_limit: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
struct ProjectTable {
    #[serde(default)]
    docs_bank: Option<String>,
    #[serde(default)]
    issues_bank: Option<String>,
    #[serde(default, deserialize_with = "one_or_many")]
    banks: Vec<String>,
    hindsight_url: Option<String>,
    pg_dsn: Option<String>,
    git_sync: Option<bool>,
    git_sync_seconds: Option<i64>,
    #[serde(default)]
    sources: Vec<SourceTable>,
    #[serde(default)]
    issue_sources: Vec<IssueSourceTable>,
    #[serde(default, deserialize_with = "comma_one_or_many")]
    issues_repos: Option<Vec<String>>,
    #[serde(default, deserialize_with = "comma_one_or_many")]
    pr_repos: Option<Vec<String>>,
    issue_provider: Option<String>,
    jira: Option<JiraTable>,
    jira_server: Option<String>,
    jira_email: Option<String>,
    jira_jql: Option<String>,
    jira_jql_file: Option<String>,
    jira_jql_template: Option<String>,
    jira_project: Option<String>,
    jira_limit: Option<i64>,
    pr_limit: Option<i64>,
    full_reconcile_interval_seconds: Option<i64>,
    #[serde(default)]
    transcripts: Option<bool>,
    #[serde(default)]
    transcript_enabled: Option<bool>,
    #[serde(default)]
    transcript_bank: Option<String>,
    #[serde(default)]
    transcripts_bank: Option<String>,
    #[serde(default, deserialize_with = "comma_one_or_many")]
    workspace_prefixes: Option<Vec<String>>,
    #[serde(default)]
    paths: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct JiraTable {
    server: Option<String>,
    email: Option<String>,
    jql: Option<String>,
    jql_file: Option<String>,
    jql_template: Option<String>,
    project: Option<String>,
    tracker_project: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct IssueSourceTable {
    provider: Option<String>,
    kind: Option<String>,
    name: Option<String>,
    #[serde(default, deserialize_with = "comma_one_or_many")]
    repos: Option<Vec<String>>,
    #[serde(default, deserialize_with = "comma_one_or_many")]
    issues_repos: Option<Vec<String>>,
    #[serde(default, deserialize_with = "comma_one_or_many")]
    item_kinds: Option<Vec<String>>,
    #[serde(default, deserialize_with = "comma_one_or_many")]
    kinds: Option<Vec<String>>,
    limit: Option<i64>,
    server: Option<String>,
    email: Option<String>,
    jql: Option<String>,
    jql_file: Option<String>,
    jql_template: Option<String>,
    project: Option<String>,
    tracker_project: Option<String>,
    jira: Option<JiraTable>,
    organization: Option<String>,
    github_organization: Option<String>,
    #[serde(default, deserialize_with = "int_one_or_many")]
    project_numbers: Vec<i64>,
    #[serde(default, deserialize_with = "int_one_or_many")]
    numbers: Vec<i64>,
    chunk_size: Option<i64>,
    chunk_overlap: Option<i64>,
    document_prefix: Option<String>,
}

impl IssueSourceTable {
    fn repos(&self) -> Vec<String> {
        self.repos
            .clone()
            .or_else(|| self.issues_repos.clone())
            .unwrap_or_default()
    }

    fn project_numbers(&self, project: &str, name: &str) -> Result<Vec<u64>, ConfigError> {
        let raw = if self.project_numbers.is_empty() {
            &self.numbers
        } else {
            &self.project_numbers
        };
        if let Some(value) = raw
            .iter()
            .find(|value| **value <= 0 || **value > i32::MAX as i64)
        {
            return Err(ConfigError::Invalid(format!(
                "project {project:?} issue source {name:?} project_numbers must be between 1 \
                 and {}, got {value}",
                i32::MAX
            )));
        }
        Ok(raw.iter().map(|value| *value as u64).collect())
    }

    fn item_kinds(&self, project: &str, name: &str) -> Result<Vec<GitHubKind>, ConfigError> {
        let raw = self.item_kinds.clone().or_else(|| self.kinds.clone());
        let Some(values) = raw else {
            return Ok(vec![GitHubKind::Issue, GitHubKind::Pr]);
        };
        if values.is_empty() {
            return Err(ConfigError::Invalid(format!(
                "project {project:?} issue source {name:?} item_kinds must be a non-empty \
                 string array"
            )));
        }
        let mut kinds = Vec::new();
        for value in values {
            match value.trim().to_ascii_lowercase().as_str() {
                "issue" => kinds.push(GitHubKind::Issue),
                "pr" => kinds.push(GitHubKind::Pr),
                other => {
                    return Err(ConfigError::Invalid(format!(
                        "project {project:?} issue source {name:?} item_kinds must contain \
                         issue and/or pr, got {other:?}"
                    )))
                }
            }
        }
        Ok(kinds)
    }
}

#[derive(Debug, Default, Deserialize)]
struct SourceTable {
    tag: Option<String>,
    name: Option<String>,
    root: Option<String>,
    branch: Option<String>,
    #[serde(default, deserialize_with = "one_or_many")]
    docs_include: Vec<String>,
    #[serde(default, deserialize_with = "one_or_many")]
    docs_exclude: Vec<String>,
    #[serde(default, deserialize_with = "one_or_many")]
    code_include: Vec<String>,
    document_format: Option<String>,
    docs_format: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum StringOrVec {
    One(String),
    Many(Vec<String>),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum IntOrVec {
    One(i64),
    Many(Vec<i64>),
}

fn int_one_or_many<'de, D>(deserializer: D) -> Result<Vec<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match Option::<IntOrVec>::deserialize(deserializer)? {
        None => Ok(Vec::new()),
        Some(IntOrVec::One(value)) => Ok(vec![value]),
        Some(IntOrVec::Many(values)) => Ok(values),
    }
}

fn one_or_many<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<StringOrVec>::deserialize(deserializer)?;
    let values = match value {
        None => Vec::new(),
        Some(StringOrVec::One(value)) => {
            if value.trim().is_empty() {
                Vec::new()
            } else {
                vec![value.trim().to_string()]
            }
        }
        Some(StringOrVec::Many(values)) => values
            .into_iter()
            .map(|value| value.trim().to_string())
            .collect(),
    };
    if values.iter().any(|value| value.is_empty()) {
        return Err(serde::de::Error::custom(
            "pattern and bank arrays must contain non-empty strings",
        ));
    }
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::ops::Deref;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl Deref for TempDir {
        type Target = Path;

        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir() -> TempDir {
        for _ in 0..100 {
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "engram-ingest-config-{}-{unique}",
                std::process::id()
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => return TempDir(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("temp dir: {error}"),
            }
        }
        panic!("could not create a unique config fixture");
    }

    fn env_map(values: &[(&str, &str)]) -> HashMap<String, String> {
        values
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    fn write_config(body: &str) -> (TempDir, PathBuf) {
        let dir = temp_dir();
        let path = dir.join("projects.toml");
        std::fs::write(&path, body).expect("config");
        (dir, path)
    }

    fn load(
        path: &Path,
        projects: &[&str],
        env: &HashMap<String, String>,
    ) -> Result<RuntimeConfig, ConfigError> {
        let projects: Vec<String> = projects.iter().map(|value| value.to_string()).collect();
        let lookup = |key: &str| env.get(key).cloned();
        RuntimeConfig::load_with_env(Some(path), &projects, &lookup)
    }

    fn valid_config() -> &'static str {
        r#"
[defaults]
hindsight_url = "http://sink:8888"
pg_dsn = "postgresql://db/engram"
scan_interval_seconds = 60
concurrency = 2

[projects.example]
docs_bank = "example-docs"

[[projects.example.sources]]
tag = "repo"
root = "checkout"
docs_include = ["**/*.md"]
docs_exclude = ["**/vendor/**"]
"#
    }

    #[test]
    fn git_sync_merges_defaults_and_collects_docs_and_code_only_roots() {
        let (_dir, path) = write_config(
            r#"
[defaults]
git_sync = true
git_sync_seconds = 600

[projects.example]
docs_bank = "example-docs"

[[projects.example.sources]]
tag = "docs"
root = "checkout"
docs_include = ["**/*.md"]

[[projects.example.sources]]
tag = "code"
root = "code-checkout"
code_include = ["**/*.go"]
"#,
        );
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert_eq!(config.git_sync.len(), 1);
        assert_eq!(config.git_sync[0].project, "example");
        assert_eq!(config.git_sync[0].interval, Duration::from_secs(600));
        assert_eq!(config.git_sync[0].roots.len(), 2);
        assert!(config.git_sync[0].roots[0].ends_with("checkout"));
        assert!(config.git_sync[0].roots[1].ends_with("code-checkout"));
    }

    #[test]
    fn git_sync_project_override_disables_the_default() {
        let (_dir, path) = write_config(
            r#"
[defaults]
git_sync = true

[projects.example]
docs_bank = "example-docs"
git_sync = false

[[projects.example.sources]]
tag = "docs"
root = "checkout"
docs_include = ["**/*.md"]
"#,
        );
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert!(config.git_sync.is_empty());
    }

    #[test]
    fn git_sync_negative_default_can_be_replaced_by_a_valid_project_value() {
        let (_dir, path) = write_config(
            r#"
[defaults]
git_sync_seconds = -1

[projects.example]
docs_bank = "example-docs"
git_sync = true
git_sync_seconds = 600

[[projects.example.sources]]
tag = "docs"
root = "checkout"
docs_include = ["**/*.md"]
"#,
        );
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert_eq!(config.git_sync[0].interval, Duration::from_secs(600));
    }

    #[test]
    fn git_sync_rejects_zero_seconds_even_when_disabled() {
        let (_dir, path) = write_config(
            r#"
[projects.example]
docs_bank = "example-docs"
git_sync = false
git_sync_seconds = 0

[[projects.example.sources]]
tag = "docs"
root = "checkout"
docs_include = ["**/*.md"]
"#,
        );
        let error = load(&path, &["example"], &HashMap::new()).expect_err("zero");
        assert!(error.to_string().contains("git_sync_seconds"), "{error}");
    }

    #[test]
    fn git_sync_rejects_a_code_only_source_without_a_root() {
        let (_dir, path) = write_config(
            r#"
[projects.example]
docs_bank = "example-docs"
git_sync = true

[[projects.example.sources]]
tag = "docs"
root = "checkout"
docs_include = ["**/*.md"]

[[projects.example.sources]]
tag = "code"
code_include = ["**/*.go"]
"#,
        );
        let error = load(&path, &["example"], &HashMap::new()).expect_err("root");
        assert!(error.to_string().contains("git_sync"), "{error}");
    }

    #[test]
    fn with_git_sync_enabled_false_clears_configured_groups() {
        let (_dir, path) = write_config(
            r#"
[projects.example]
docs_bank = "example-docs"
git_sync = true

[[projects.example.sources]]
tag = "docs"
root = "checkout"
docs_include = ["**/*.md"]
"#,
        );
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert!(!config.git_sync_enabled, "load must be fail-closed");
        assert_eq!(config.git_sync.len(), 1);
        let enabled = config.clone().with_git_sync_enabled(true);
        assert!(enabled.git_sync_enabled);
        assert_eq!(enabled.git_sync.len(), 1);
        let disabled = enabled.with_git_sync_enabled(false);
        assert!(!disabled.git_sync_enabled);
        assert!(disabled.git_sync.is_empty());
    }

    #[test]
    fn git_sync_project_activation_filters_and_rejects_unknown_names() {
        let (_dir, path) = write_config(
            r#"
[projects.one]
docs_bank = "one-docs"
git_sync = true

[[projects.one.sources]]
tag = "one"
root = "one"
docs_include = ["**/*.md"]

[projects.two]
docs_bank = "two-docs"
git_sync = true

[[projects.two.sources]]
tag = "two"
root = "two"
docs_include = ["**/*.md"]
"#,
        );
        let config = load(&path, &["one", "two"], &HashMap::new()).expect("load");
        let active = config
            .clone()
            .with_git_sync_projects(&["one".to_string()])
            .expect("one");
        assert!(active.git_sync_enabled);
        assert_eq!(active.git_sync.len(), 1);
        assert_eq!(active.git_sync[0].project, "one");
        assert!(config
            .with_git_sync_projects(&["missing".to_string()])
            .is_err());
    }

    #[test]
    fn loads_docs_sources_and_resolves_relative_roots() {
        let (dir, path) = write_config(valid_config());
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert_eq!(config.hindsight_url, "http://sink:8888");
        assert_eq!(config.database_url, "postgresql://db/engram");
        assert_eq!(config.scan_interval, Duration::from_secs(60));
        assert_eq!(config.concurrency, 2);
        assert_eq!(config.sources.len(), 1);
        assert_eq!(config.sources[0].tag, "repo");
        assert_eq!(config.sources[0].root, dir.join("checkout"));
        assert_eq!(config.sources[0].bank_id, "example-docs");
        assert_eq!(config.bank_ids(), vec!["example-docs".to_string()]);
    }

    #[test]
    fn accepts_tag_name_and_string_patterns() {
        let (_dir, path) = write_config(
            r#"
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
name = "repo"
root = "/tmp/repo"
docs_include = "**/*.md"
docs_exclude = "**/vendor/**"
"#,
        );
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert_eq!(config.sources[0].tag, "repo");
        assert_eq!(config.sources[0].docs_include, vec!["**/*.md"]);
        assert_eq!(config.sources[0].docs_exclude, vec!["**/vendor/**"]);
    }

    #[test]
    fn falls_back_to_unique_docs_bank() {
        let (_dir, path) = write_config(
            r#"
[projects.example]
banks = ["example-issues", "example-docs"]
[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
docs_include = ["**/*.md"]
"#,
        );
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert_eq!(config.sources[0].bank_id, "example-docs");
    }

    #[test]
    fn rejects_ambiguous_or_missing_docs_bank() {
        let (_dir, ambiguous) = write_config(
            r#"
[projects.example]
banks = ["a-docs", "b-docs"]
[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
docs_include = ["**/*.md"]
"#,
        );
        let error = load(&ambiguous, &["example"], &HashMap::new()).expect_err("ambiguous");
        assert!(error.to_string().contains("multiple -docs banks"));

        let (_dir, missing) = write_config(
            r#"
[projects.example]
[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
docs_include = ["**/*.md"]
"#,
        );
        let error = load(&missing, &["example"], &HashMap::new()).expect_err("missing");
        assert!(error.to_string().contains("no docs_bank"));
    }

    #[test]
    fn environment_overrides_defaults() {
        let (_dir, path) = write_config(valid_config());
        let env = env_map(&[
            ("HINDSIGHT_URL", "http://env-sink:9999"),
            ("COCOINDEX_PG_URL", "postgresql://env/db"),
        ]);
        let config = load(&path, &["example"], &env).expect("load");
        assert_eq!(config.hindsight_url, "http://env-sink:9999");
        assert_eq!(config.database_url, "postgresql://env/db");
    }

    #[test]
    fn uses_config_from_environment_when_no_flag() {
        let (_dir, path) = write_config(valid_config());
        let env = env_map(&[("ENGRAM_PROJECTS_CONFIG", path.to_str().expect("utf8"))]);
        let lookup = |key: &str| env.get(key).cloned();
        let config =
            RuntimeConfig::load_with_env(None, &["example".to_string()], &lookup).expect("load");
        assert_eq!(config.config_path, path);
    }

    #[test]
    fn expands_tilde_and_variables_in_roots() {
        let (_dir, path) = write_config(
            r#"
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
tag = "repo"
root = "$WORKSPACE/~/docs"
docs_include = ["**/*.md"]
"#,
        );
        let env = env_map(&[("WORKSPACE", "/workspace")]);
        let config = load(&path, &["example"], &env).expect("load");
        assert_eq!(config.sources[0].root, PathBuf::from("/workspace/~/docs"));

        let (_dir, path) = write_config(
            r#"
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
tag = "repo"
root = "~/docs"
docs_include = ["**/*.md"]
"#,
        );
        let env = env_map(&[("HOME", "/home/operator")]);
        let config = load(&path, &["example"], &env).expect("load");
        assert_eq!(config.sources[0].root, PathBuf::from("/home/operator/docs"));
    }

    #[test]
    fn applies_effective_branch_tags() {
        assert_eq!(effective_source_tag("repo", None), "repo");
        assert_eq!(effective_source_tag("repo", Some("main")), "repo");
        assert_eq!(
            effective_source_tag("repo", Some("release/v1.2")),
            "repo@release-v1.2"
        );
        assert_eq!(
            effective_source_tag("repo", Some("v2.0")),
            "repo@release-v2.0"
        );
        assert_eq!(
            effective_source_tag("repo", Some("feature/foo bar")),
            "repo@branch-feature-foo-bar"
        );
        assert_eq!(
            effective_source_tag("repo", Some("///")),
            "repo@branch-unknown"
        );
        assert!(!is_version_branch("v1.2.3"));
        assert!(!is_version_branch("version1.2"));
    }

    #[test]
    fn branch_sources_get_distinct_effective_tags() {
        let (_dir, path) = write_config(
            r#"
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
docs_include = ["**/*.md"]
[[projects.example.sources]]
tag = "repo"
branch = "release/v1.2"
root = "/tmp/repo-v1.2"
docs_include = ["**/*.md"]
"#,
        );
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert_eq!(config.sources[0].tag, "repo");
        assert_eq!(config.sources[1].tag, "repo@release-v1.2");
    }

    #[test]
    fn rejects_duplicate_effective_tags() {
        let (_dir, path) = write_config(
            r#"
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
tag = "repo"
root = "/tmp/a"
docs_include = ["**/*.md"]
[[projects.example.sources]]
tag = "repo"
root = "/tmp/b"
docs_include = ["**/*.md"]
"#,
        );
        let error = load(&path, &["example"], &HashMap::new()).expect_err("duplicate");
        assert!(error.to_string().contains("duplicate source tag"));
    }

    #[test]
    fn accepts_pdf_format_and_defaults_to_markdown() {
        let (_dir, pdf) = write_config(
            r#"
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
tag = "manual"
root = "/tmp/manual"
docs_include = ["**/*.pdf"]
document_format = "PDF"
"#,
        );
        let config = load(&pdf, &["example"], &HashMap::new()).expect("pdf is supported");
        assert_eq!(config.sources[0].document_format, DocumentFormat::Pdf);
        assert_eq!(config.sources[0].document_format.as_str(), "pdf");

        let (_dir, implicit) = write_config(valid_config());
        let config = load(&implicit, &["example"], &HashMap::new()).expect("load");
        assert_eq!(
            config.sources[0].document_format,
            DocumentFormat::Markdown,
            "an omitted document_format keeps the Python default"
        );

        let (_dir, alias) = write_config(
            r#"
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
docs_include = ["**/*.md"]
docs_format = "md"
"#,
        );
        let config = load(&alias, &["example"], &HashMap::new()).expect("alias");
        assert_eq!(config.sources[0].document_format, DocumentFormat::Markdown);
    }

    #[test]
    fn pdf_sources_reject_include_patterns_that_can_match_non_pdf_files() {
        for pattern in [
            "**/*",
            "**/*.md",
            "docs/**",
            "*",
            "**/*.*pdf",
            "**/*.pdf,pdf",
        ] {
            let (_dir, path) = write_config(&format!(
                r#"
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
tag = "manual"
root = "/tmp/manual"
docs_include = ["{pattern}"]
document_format = "pdf"
"#
            ));
            let error = load(&path, &["example"], &HashMap::new()).expect_err(pattern);
            assert!(
                error
                    .to_string()
                    .contains("include patterns that match only PDF files"),
                "{pattern}: {error}"
            );
        }

        // Unbalanced braces are rejected too; the glob validator may report
        // them before the PDF-extension guard, so only require an error.
        for pattern in ["**/*.{pdf,PDF", "**/*.pdf}"] {
            let (_dir, path) = write_config(&format!(
                r#"
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
tag = "manual"
root = "/tmp/manual"
docs_include = ["{pattern}"]
document_format = "pdf"
"#
            ));
            load(&path, &["example"], &HashMap::new()).expect_err(pattern);
        }

        for pattern in ["**/*.pdf", "**/*.PDF", "**/*.{pdf,PDF}", "docs/manual.pdf"] {
            let (_dir, path) = write_config(&format!(
                r#"
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
tag = "manual"
root = "/tmp/manual"
docs_include = ["{pattern}"]
document_format = "pdf"
"#
            ));
            load(&path, &["example"], &HashMap::new()).expect(pattern);
        }

        // Markdown sources keep accepting broad patterns: the guard exists
        // only because the PDF processor parses every included file as PDF.
        let (_dir, markdown) = write_config(
            r#"
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
docs_include = ["**/*"]
"#,
        );
        load(&markdown, &["example"], &HashMap::new()).expect("markdown broad include");
    }

    #[test]
    fn rejects_unknown_formats() {
        let (_dir, other) = write_config(
            r#"
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
docs_include = ["**/*.md"]
document_format = "html"
"#,
        );
        let error = load(&other, &["example"], &HashMap::new()).expect_err("format");
        assert!(error.to_string().contains("document_format"));
        assert!(error.to_string().contains("'markdown' or 'pdf'"));
    }

    #[test]
    fn rejects_unknown_or_empty_project_selection() {
        let (_dir, path) = write_config(valid_config());
        let error = load(&path, &["missing"], &HashMap::new()).expect_err("unknown");
        assert!(matches!(error, ConfigError::UnknownProject(_)));
        let error = load(&path, &[], &HashMap::new()).expect_err("empty");
        assert!(error.to_string().contains("--project"));
    }

    #[test]
    fn rejects_project_without_docs_sources() {
        let (_dir, path) = write_config(
            r#"
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
code_include = ["**/*.rs"]
"#,
        );
        let error = load(&path, &["example"], &HashMap::new()).expect_err("no docs");
        assert!(error.to_string().contains("no docs sources"));
    }

    #[test]
    fn rejects_source_without_any_patterns() {
        let (_dir, path) = write_config(
            r#"
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
"#,
        );
        let error = load(&path, &["example"], &HashMap::new()).expect_err("no patterns");
        assert!(error.to_string().contains("docs or code patterns"));
    }

    #[test]
    fn rejects_invalid_tags_banks_and_intervals() {
        let (_dir, tag) = write_config(
            r#"
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
tag = "-bad"
root = "/tmp/repo"
docs_include = ["**/*.md"]
"#,
        );
        let error = load(&tag, &["example"], &HashMap::new()).expect_err("tag");
        assert!(error.to_string().contains("tag must match"));

        let (_dir, bank) = write_config(
            r#"
[projects.example]
docs_bank = "../escape"
[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
docs_include = ["**/*.md"]
"#,
        );
        let error = load(&bank, &["example"], &HashMap::new()).expect_err("bank");
        assert!(error.to_string().contains("not path-segment safe"));

        let (_dir, interval) = write_config(
            r#"
[defaults]
scan_interval_seconds = 0
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
docs_include = ["**/*.md"]
"#,
        );
        let error = load(&interval, &["example"], &HashMap::new()).expect_err("interval");
        assert!(error.to_string().contains("scan_interval_seconds"));

        let (_dir, concurrency) = write_config(
            r#"
[defaults]
concurrency = 9
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
docs_include = ["**/*.md"]
"#,
        );
        let error = load(&concurrency, &["example"], &HashMap::new()).expect_err("concurrency");
        assert!(error.to_string().contains("concurrency"));
    }

    #[test]
    fn rejects_conflicting_project_runtime_values() {
        let (_dir, path) = write_config(
            r#"
[projects.a]
hindsight_url = "http://a"
docs_bank = "a-docs"
[[projects.a.sources]]
tag = "repo"
root = "/tmp/a"
docs_include = ["**/*.md"]
[projects.b]
hindsight_url = "http://b"
docs_bank = "b-docs"
[[projects.b.sources]]
tag = "repo"
root = "/tmp/b"
docs_include = ["**/*.md"]
"#,
        );
        let error = load(&path, &["a", "b"], &HashMap::new()).expect_err("conflict");
        assert!(error.to_string().contains("disagree on hindsight_url"));
    }

    #[test]
    fn rejects_empty_or_whitespace_root() {
        let (_dir, path) = write_config(
            r#"
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
tag = "repo"
root = "   "
docs_include = ["**/*.md"]
"#,
        );
        let error = load(&path, &["example"], &HashMap::new()).expect_err("root");
        assert!(error
            .to_string()
            .contains("root must be a non-empty string"));
    }

    #[test]
    fn rejects_invalid_docs_patterns_at_load_time() {
        let (_dir, path) = write_config(
            r#"
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
docs_include = ["["]
"#,
        );
        let error = load(&path, &["example"], &HashMap::new()).expect_err("pattern");
        assert!(error.to_string().contains("invalid docs patterns"));
    }

    #[test]
    fn reads_allow_empty_root() {
        let (_dir, path) = write_config(
            r#"
[defaults]
allow_empty_root = true
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
docs_include = ["**/*.md"]
"#,
        );
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert!(config.allow_empty_root);
        let config = config.with_allow_empty_root(false);
        assert!(!config.allow_empty_root);
    }

    #[test]
    fn environment_override_skips_project_conflict() {
        let (_dir, path) = write_config(
            r#"
[projects.a]
hindsight_url = "http://a"
docs_bank = "shared-docs"
[[projects.a.sources]]
tag = "a"
root = "/tmp/a"
docs_include = ["**/*.md"]
[projects.b]
hindsight_url = "http://b"
docs_bank = "shared-docs"
[[projects.b.sources]]
tag = "b"
root = "/tmp/b"
docs_include = ["**/*.md"]
"#,
        );
        let env = env_map(&[("HINDSIGHT_URL", "http://override")]);
        let config = load(&path, &["a", "b"], &env).expect("override resolves conflict");
        assert_eq!(config.hindsight_url, "http://override");
    }

    #[test]
    fn rejects_bank_and_tag_collisions_across_projects() {
        let (_dir, path) = write_config(
            r#"
[projects.a]
docs_bank = "shared-docs"
[[projects.a.sources]]
tag = "repo"
root = "/tmp/a"
docs_include = ["**/*.md"]
[projects.b]
docs_bank = "shared-docs"
[[projects.b.sources]]
tag = "repo"
root = "/tmp/b"
docs_include = ["**/*.md"]
"#,
        );
        let error = load(&path, &["a", "b"], &HashMap::new()).expect_err("collision");
        assert!(error.to_string().contains("ambiguous tags"));
    }

    #[test]
    fn rejects_root_that_expands_to_empty() {
        let (_dir, path) = write_config(
            r#"
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
tag = "repo"
root = "$EMPTY"
docs_include = ["**/*.md"]
"#,
        );
        let env = env_map(&[("EMPTY", "")]);
        let error = load(&path, &["example"], &env).expect_err("empty expansion");
        assert!(error.to_string().contains("empty path"));
    }

    #[test]
    fn tilde_with_repeated_separator_stays_under_home() {
        let (_dir, path) = write_config(
            r#"
[projects.example]
docs_bank = "example-docs"
[[projects.example.sources]]
tag = "repo"
root = "~//docs"
docs_include = ["**/*.md"]
"#,
        );
        let env = env_map(&[("HOME", "/home/operator")]);
        let config = load(&path, &["example"], &env).expect("load");
        assert_eq!(config.sources[0].root, PathBuf::from("/home/operator/docs"));
    }

    #[test]
    fn rejects_ambiguous_tags_in_one_bank() {
        let (_dir, path) = write_config(
            r#"
[projects.a]
docs_bank = "shared-docs"
[[projects.a.sources]]
tag = "repo"
root = "/tmp/a"
docs_include = ["**/*.md"]
[projects.b]
docs_bank = "shared-docs"
[[projects.b.sources]]
tag = "repo--docs"
root = "/tmp/b"
docs_include = ["**/*.md"]
"#,
        );
        let error = load(&path, &["a", "b"], &HashMap::new()).expect_err("ambiguous tags");
        assert!(error.to_string().contains("ambiguous tags"));
        assert!(error.to_string().contains("collide"));

        let (_dir, hyphen) = write_config(
            r#"
[projects.a]
docs_bank = "shared-docs"
[[projects.a.sources]]
tag = "repo"
root = "/tmp/a"
docs_include = ["**/*.md"]
[projects.b]
docs_bank = "shared-docs"
[[projects.b.sources]]
tag = "repo-"
root = "/tmp/b"
docs_include = ["**/*.md"]
"#,
        );
        let error = load(&hyphen, &["a", "b"], &HashMap::new()).expect_err("hyphen suffix");
        assert!(error.to_string().contains("ambiguous tags"));
    }

    #[test]
    fn allows_non_ambiguous_tag_prefixes_in_one_bank() {
        let (_dir, path) = write_config(
            r#"
[projects.a]
docs_bank = "shared-docs"
[[projects.a.sources]]
tag = "repo"
root = "/tmp/a"
docs_include = ["**/*.md"]
[projects.b]
docs_bank = "shared-docs"
[[projects.b.sources]]
tag = "repo2"
root = "/tmp/b"
docs_include = ["**/*.md"]
"#,
        );
        let config = load(&path, &["a", "b"], &HashMap::new()).expect("distinct tags");
        assert_eq!(config.sources.len(), 2);
    }

    #[test]
    fn constructor_overrides_validate_bounds() {
        let (_dir, path) = write_config(valid_config());
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        let config = config
            .with_scan_interval(Duration::from_secs(5))
            .expect("interval")
            .with_concurrency(4)
            .expect("concurrency")
            .with_audit_retention_days(30)
            .expect("retention");
        assert_eq!(config.scan_interval, Duration::from_secs(5));
        assert_eq!(config.concurrency, 4);
        assert_eq!(config.audit_retention_days, 30);
        assert!(config.clone().with_scan_interval(Duration::ZERO).is_err());
        assert!(config.clone().with_concurrency(0).is_err());
        assert!(config.clone().with_audit_retention_days(0).is_err());
        assert!(config.with_audit_retention_days(u32::MAX).is_err());
    }

    #[test]
    fn comment_revalidate_interval_defaults_and_enforces_the_floor() {
        let (_dir, path) = write_config(valid_config());
        let config = load(&path, &["example"], &HashMap::new()).expect("default");
        assert_eq!(
            config.comment_revalidate_interval,
            Duration::from_secs(DEFAULT_COMMENT_REVALIDATE_INTERVAL_SECS)
        );

        let body = format!(
            "{}\n",
            valid_config().replace(
                "scan_interval_seconds = 60",
                "scan_interval_seconds = 60\ncomment_revalidate_interval_seconds = 899"
            )
        );
        let (_dir, path) = write_config(&body);
        let error = load(&path, &["example"], &HashMap::new()).expect_err("too short");
        assert!(error
            .to_string()
            .contains("comment_revalidate_interval_seconds"));
    }

    #[test]
    fn reports_read_and_parse_errors() {
        let dir = temp_dir();
        let missing = dir.join("missing.toml");
        let error = RuntimeConfig::load(Some(&missing), &["example".to_string()])
            .expect_err("missing file");
        assert!(matches!(error, ConfigError::Read { .. }));

        let bad = dir.join("bad.toml");
        std::fs::write(&bad, "not = [valid").expect("write");
        let error = RuntimeConfig::load(Some(&bad), &["example".to_string()]).expect_err("parse");
        assert!(matches!(error, ConfigError::Parse { .. }));
    }

    fn transcript_config(body: &str) -> String {
        format!(
            r#"
[defaults]
hindsight_url = "http://sink:8888"
pg_dsn = "postgresql://db/engram"
{body}"#
        )
    }

    #[test]
    fn loads_enabled_transcript_sources() {
        let (dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
docs_bank = "example-docs"
transcripts = true
transcript_bank = "example-transcripts"
workspace_prefixes = ["Users-jgil-example-"]

[projects.example.paths]
transcripts_dir = "transcripts-root"

[[projects.example.sources]]
tag = "repo"
root = "checkout"
docs_include = ["**/*.md"]
"#,
        ));
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert_eq!(config.sources.len(), 1);
        assert_eq!(config.transcripts.len(), 1);
        let transcript = &config.transcripts[0];
        assert_eq!(transcript.project, "example");
        assert_eq!(transcript.tag, "transcripts");
        assert_eq!(transcript.root, dir.join("transcripts-root"));
        assert_eq!(transcript.bank_id, "example-transcripts");
        assert_eq!(
            transcript.workspace_prefixes,
            vec!["Users-jgil-example-".to_string()]
        );
        assert_eq!(
            config.bank_ids(),
            vec![
                "example-docs".to_string(),
                "example-transcripts".to_string()
            ]
        );
    }

    #[test]
    fn accepts_legacy_transcript_keys() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
transcript_enabled = true
transcripts_bank = "example-transcripts"
workspace_prefixes = "Users-jgil-example-"

[projects.example.paths]
transcripts_dir = "/tmp/transcripts"
"#,
        ));
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert_eq!(config.transcripts.len(), 1);
        assert_eq!(config.transcripts[0].bank_id, "example-transcripts");
        assert_eq!(
            config.transcripts[0].workspace_prefixes,
            vec!["Users-jgil-example-".to_string()]
        );
        assert!(config.sources.is_empty());
        assert_eq!(config.bank_ids(), vec!["example-transcripts".to_string()]);
    }

    #[test]
    fn project_paths_override_default_paths() {
        let (_dir, project_wins) = write_config(&transcript_config(
            r#"
[defaults.paths]
transcripts_dir = "/tmp/defaults-transcripts"

[projects.example]
transcripts = true
transcript_bank = "example-transcripts"
workspace_prefixes = ["Users-jgil-example-"]

[projects.example.paths]
transcripts_dir = "/tmp/project-transcripts"
"#,
        ));
        let config = load(&project_wins, &["example"], &HashMap::new()).expect("load");
        assert_eq!(
            config.transcripts[0].root,
            PathBuf::from("/tmp/project-transcripts")
        );

        let (_dir, defaults_used) = write_config(&transcript_config(
            r#"
[defaults.paths]
transcripts_dir = "/tmp/defaults-transcripts"

[projects.example]
transcripts = true
transcript_bank = "example-transcripts"
workspace_prefixes = ["Users-jgil-example-"]
"#,
        ));
        let config = load(&defaults_used, &["example"], &HashMap::new()).expect("load");
        assert_eq!(
            config.transcripts[0].root,
            PathBuf::from("/tmp/defaults-transcripts")
        );
    }

    #[test]
    fn expands_tilde_and_variables_in_transcripts_dir() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
transcripts = true
transcript_bank = "example-transcripts"
workspace_prefixes = ["Users-jgil-example-"]

[projects.example.paths]
transcripts_dir = "$WORKSPACE/~/transcripts"
"#,
        ));
        let env = env_map(&[("WORKSPACE", "/workspace")]);
        let config = load(&path, &["example"], &env).expect("load");
        assert_eq!(
            config.transcripts[0].root,
            PathBuf::from("/workspace/~/transcripts")
        );

        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
transcripts = true
transcript_bank = "example-transcripts"
workspace_prefixes = ["Users-jgil-example-"]

[projects.example.paths]
transcripts_dir = "~/transcripts"
"#,
        ));
        let env = env_map(&[("HOME", "/home/operator")]);
        let config = load(&path, &["example"], &env).expect("load");
        assert_eq!(
            config.transcripts[0].root,
            PathBuf::from("/home/operator/transcripts")
        );
    }

    #[test]
    fn rejects_enabled_transcripts_missing_requirements() {
        let (_dir, no_bank) = write_config(&transcript_config(
            r#"
[projects.example]
docs_bank = "example-docs"
transcripts = true

[projects.example.paths]
transcripts_dir = "/tmp/transcripts"

[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
docs_include = ["**/*.md"]
"#,
        ));
        let error = load(&no_bank, &["example"], &HashMap::new()).expect_err("no bank");
        assert!(error.to_string().contains("requires transcript_bank"));

        let (_dir, no_dir) = write_config(&transcript_config(
            r#"
[projects.example]
docs_bank = "example-docs"
transcripts = true
transcript_bank = "example-transcripts"
workspace_prefixes = ["Users-jgil-example-"]

[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
docs_include = ["**/*.md"]
"#,
        ));
        let error = load(&no_dir, &["example"], &HashMap::new()).expect_err("no dir");
        assert!(error.to_string().contains("paths.transcripts_dir"));

        let (_dir, no_prefixes) = write_config(&transcript_config(
            r#"
[projects.example]
docs_bank = "example-docs"
transcripts = true
transcript_bank = "example-transcripts"

[projects.example.paths]
transcripts_dir = "/tmp/transcripts"
"#,
        ));
        let error = load(&no_prefixes, &["example"], &HashMap::new()).expect_err("no prefixes");
        assert!(error.to_string().contains("workspace_prefixes"));
    }

    #[test]
    fn validates_transcript_bank_even_when_disabled() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
docs_bank = "example-docs"
transcript_bank = "../escape"

[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
docs_include = ["**/*.md"]
"#,
        ));
        let error = load(&path, &["example"], &HashMap::new()).expect_err("unsafe bank");
        assert!(error.to_string().contains("not path-segment safe"));
    }

    #[test]
    fn disabled_transcripts_load_no_transcript_sources() {
        let (_dir, path) = write_config(valid_config());
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert!(config.transcripts.is_empty());
        assert_eq!(config.bank_ids(), vec!["example-docs".to_string()]);
    }

    #[test]
    fn transcripts_only_project_is_valid() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
transcripts = true
transcript_bank = "example-transcripts"
workspace_prefixes = ["Users-jgil-example-"]

[projects.example.paths]
transcripts_dir = "/tmp/transcripts"
"#,
        ));
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert!(config.sources.is_empty());
        assert_eq!(config.transcripts.len(), 1);
    }

    #[test]
    fn rejects_docs_source_aliasing_the_transcript_identity() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
docs_bank = "example-docs"
transcripts = true
transcript_bank = "example-transcripts"
workspace_prefixes = ["Users-jgil-example-"]

[projects.example.paths]
transcripts_dir = "shared-root"

[[projects.example.sources]]
tag = "transcripts"
root = "shared-root"
docs_include = ["**/*.md"]
"#,
        ));
        let error = load(&path, &["example"], &HashMap::new()).expect_err("alias");
        assert!(error.to_string().contains("same root as"));
    }

    #[test]
    fn rejects_non_boolean_transcripts_setting() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
docs_bank = "example-docs"
transcripts = "yes"

[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
docs_include = ["**/*.md"]
"#,
        ));
        let error = load(&path, &["example"], &HashMap::new()).expect_err("non-bool");
        assert!(matches!(error, ConfigError::Parse { .. }));
    }

    #[test]
    fn two_projects_may_share_a_transcript_bank() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.a]
transcripts = true
transcript_bank = "shared-transcripts"
workspace_prefixes = ["Users-jgil-a-"]

[projects.a.paths]
transcripts_dir = "/tmp/transcripts-a"

[projects.b]
transcripts = true
transcript_bank = "shared-transcripts"
workspace_prefixes = ["Users-jgil-b-"]

[projects.b.paths]
transcripts_dir = "/tmp/transcripts-b"
"#,
        ));
        let config = load(&path, &["a", "b"], &HashMap::new()).expect("load");
        assert_eq!(config.transcripts.len(), 2);
        assert_eq!(config.bank_ids(), vec!["shared-transcripts".to_string()]);
    }

    #[test]
    fn transcript_settings_fall_back_to_defaults() {
        let (_dir, path) = write_config(
            r#"
[defaults]
hindsight_url = "http://sink:8888"
pg_dsn = "postgresql://db/engram"
transcripts = true
transcript_bank = "defaults-transcripts"
workspace_prefixes = ["Users-jgil-defaults-"]

[defaults.paths]
transcripts_dir = "/tmp/defaults-transcripts"

[projects.example]
"#,
        );
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        let transcript = &config.transcripts[0];
        assert_eq!(transcript.bank_id, "defaults-transcripts");
        assert_eq!(transcript.root, PathBuf::from("/tmp/defaults-transcripts"));
        assert_eq!(
            transcript.workspace_prefixes,
            vec!["Users-jgil-defaults-".to_string()]
        );

        // A project value wins over [defaults].
        let (_dir, path) = write_config(
            r#"
[defaults]
hindsight_url = "http://sink:8888"
pg_dsn = "postgresql://db/engram"
transcripts = true
transcript_bank = "defaults-transcripts"
workspace_prefixes = ["Users-jgil-defaults-"]

[projects.example]
transcript_bank = "project-transcripts"
workspace_prefixes = ["Users-jgil-project-"]

[projects.example.paths]
transcripts_dir = "/tmp/project-transcripts"
"#,
        );
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        let transcript = &config.transcripts[0];
        assert_eq!(transcript.bank_id, "project-transcripts");
        assert_eq!(transcript.root, PathBuf::from("/tmp/project-transcripts"));
        assert_eq!(
            transcript.workspace_prefixes,
            vec!["Users-jgil-project-".to_string()]
        );
    }

    #[test]
    fn scalar_workspace_prefixes_comma_split_like_python() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
transcripts = true
transcript_bank = "example-transcripts"
workspace_prefixes = " Users-jgil-a- , Users-jgil-b- ,"

[projects.example.paths]
transcripts_dir = "/tmp/transcripts"
"#,
        ));
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert_eq!(
            config.transcripts[0].workspace_prefixes,
            vec!["Users-jgil-a-".to_string(), "Users-jgil-b-".to_string()]
        );

        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
transcripts = true
transcript_bank = "example-transcripts"
workspace_prefixes = ["Users-jgil-a-", " Users-jgil-b- "]

[projects.example.paths]
transcripts_dir = "/tmp/transcripts"
"#,
        ));
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert_eq!(
            config.transcripts[0].workspace_prefixes,
            vec!["Users-jgil-a-".to_string(), "Users-jgil-b-".to_string()]
        );

        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
transcripts = true
transcript_bank = "example-transcripts"
workspace_prefixes = ["Users-jgil-a-", ""]

[projects.example.paths]
transcripts_dir = "/tmp/transcripts"
"#,
        ));
        let error = load(&path, &["example"], &HashMap::new()).expect_err("empty entry");
        assert!(matches!(error, ConfigError::Parse { .. }));
    }

    #[test]
    fn rejects_blank_transcripts_dir_even_when_disabled() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
docs_bank = "example-docs"

[projects.example.paths]
transcripts_dir = "   "

[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
docs_include = ["**/*.md"]
"#,
        ));
        let error = load(&path, &["example"], &HashMap::new()).expect_err("blank dir");
        assert!(error.to_string().contains("transcripts_dir"));
    }

    #[test]
    fn loads_explicit_issue_sources_for_every_provider() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
docs_bank = "example-docs"
issues_bank = "example-issues"

[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
docs_include = ["**/*.md"]

[[projects.example.issue_sources]]
provider = "github"
repos = ["org/one", "org/two"]
item_kinds = ["issue", "pr"]
limit = 500

[[projects.example.issue_sources]]
provider = "github_discussions"
repos = ["org/one"]
limit = 50

[[projects.example.issue_sources]]
provider = "github_projects"
organization = "org"
project_numbers = [2, 7]

[[projects.example.issue_sources]]
provider = "jira"
server = "https://jira.example"
email = "ops@example"
jql = "project = ABC order by created desc"
project = "ABC"
chunk_size = 900
chunk_overlap = 100
"#,
        ));
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert_eq!(config.issue_streams.len(), 8);
        let github: Vec<_> = config
            .issue_streams
            .iter()
            .filter(|stream| stream.provider == IssueProvider::GitHub)
            .collect();
        assert_eq!(github.len(), 4);
        assert!(github.iter().all(|stream| stream.limit == 500));
        assert_eq!(
            github
                .iter()
                .filter(|stream| stream.github_kind == Some(GitHubKind::Pr))
                .count(),
            2
        );
        let discussions = config
            .issue_streams
            .iter()
            .find(|stream| stream.provider == IssueProvider::GitHubDiscussions)
            .expect("discussion stream");
        assert_eq!(discussions.limit, 50);
        let boards: Vec<_> = config
            .issue_streams
            .iter()
            .filter(|stream| stream.provider == IssueProvider::GitHubProjects)
            .collect();
        assert_eq!(boards.len(), 2);
        assert_eq!(boards[0].github_project_number, Some(2));
        assert_eq!(boards[1].github_project_number, Some(7));
        let jira = config
            .issue_streams
            .iter()
            .find(|stream| stream.provider == IssueProvider::Jira)
            .expect("jira stream");
        assert_eq!(jira.bank_id, "example-issues");
        assert_eq!(jira.chunk_size, 900);
        assert_eq!(jira.chunk_overlap, 100);
        assert_eq!(jira.jira_project.as_deref(), Some("ABC"));
        assert_eq!(
            config.bank_ids(),
            vec!["example-docs".to_string(), "example-issues".to_string()]
        );
    }

    #[test]
    fn legacy_issue_keys_build_github_and_pr_streams() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
issues_bank = "example-issues"
issues_repos = ["org/issues"]
pr_repos = ["org/pulls"]
pr_limit = 250

[projects.example.paths]
transcripts_dir = "/tmp/transcripts"
"#,
        ));
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert_eq!(config.issue_streams.len(), 2);
        assert_eq!(config.issue_streams[0].bank_id, "example-issues");
        let prs: Vec<_> = config
            .issue_streams
            .iter()
            .filter(|stream| stream.github_kind == Some(GitHubKind::Pr))
            .collect();
        assert_eq!(prs.len(), 1);
        assert_eq!(prs[0].repo.as_deref(), Some("org/pulls"));
        assert_eq!(prs[0].limit, 250);
    }

    #[test]
    fn jira_jql_file_expands_keys_and_ignores_comments() {
        let dir = temp_dir();
        let jql = dir.join("jira-keys.txt");
        std::fs::write(&jql, "# comment\nABC-1\n\nABC-2\n").expect("jql");
        let path = dir.join("projects.toml");
        std::fs::write(
            &path,
            format!(
                r#"
[projects.example]
issues_bank = "example-issues"

[[projects.example.issue_sources]]
provider = "jira"
server = "https://jira.example"
email = "ops@example"
jql_file = "{}"
jql_template = "key in ({{keys}}) order by updated desc"
"#,
                jql.display()
            ),
        )
        .expect("config");
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        let jira = &config.issue_streams[0];
        assert_eq!(jira.jira_jql, None);
        assert_eq!(
            jira.jira_jql_file.as_deref(),
            Some(jql.to_string_lossy().as_ref())
        );
        assert_eq!(
            jira.jira_jql_template.as_deref(),
            Some("key in ({keys}) order by updated desc")
        );
    }

    #[test]
    fn rejects_issue_sources_without_an_issues_bank() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
docs_bank = "example-docs"

[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
docs_include = ["**/*.md"]

[[projects.example.issue_sources]]
provider = "github"
repos = ["org/repo"]
"#,
        ));
        let error = load(&path, &["example"], &HashMap::new()).expect_err("bank required");
        assert!(error.to_string().contains("issues_bank"));
    }

    #[test]
    fn nested_jira_table_wins_over_flat_project_keys() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
issues_bank = "example-issues"
jira_server = "https://flat.example"
jira_email = "flat@example"
jira_jql = "project = FLAT order by created desc"

[projects.example.jira]
server = "https://nested.example"
email = "nested@example"
jql = "project = NESTED order by created desc"

[[projects.example.issue_sources]]
provider = "jira"
"#,
        ));
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        let jira = &config.issue_streams[0];
        assert_eq!(jira.jira_server.as_deref(), Some("https://nested.example"));
        assert_eq!(jira.jira_email.as_deref(), Some("nested@example"));
        assert_eq!(
            jira.jira_jql.as_deref(),
            Some("project = NESTED order by created desc")
        );
    }

    #[test]
    fn defaults_nested_jira_wins_over_project_flat_keys() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[defaults.jira]
server = "https://defaults-nested.example"
email = "defaults-nested@example"
jql = "project = DEFAULTS order by created desc"

[projects.example]
issues_bank = "example-issues"
jira_server = "https://project-flat.example"
jira_email = "project-flat@example"
jira_jql = "project = FLAT order by created desc"

[[projects.example.issue_sources]]
provider = "jira"
"#,
        ));
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        let jira = &config.issue_streams[0];
        assert_eq!(
            jira.jira_server.as_deref(),
            Some("https://defaults-nested.example")
        );
        assert_eq!(jira.jira_email.as_deref(), Some("defaults-nested@example"));
        assert_eq!(
            jira.jira_jql.as_deref(),
            Some("project = DEFAULTS order by created desc")
        );
    }

    #[test]
    fn rejects_non_positive_project_numbers() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
issues_bank = "example-issues"

[[projects.example.issue_sources]]
provider = "github_projects"
organization = "org"
project_numbers = [0]
"#,
        ));
        let error = load(&path, &["example"], &HashMap::new()).expect_err("invalid number");
        assert!(error.to_string().contains("project_numbers"));
    }

    #[test]
    fn full_reconcile_interval_defaults_and_project_override_apply_to_every_stream() {
        let (_dir, path) = write_config(
            r#"
[defaults]
hindsight_url = "http://sink:8888"
pg_dsn = "postgresql://db/engram"
full_reconcile_interval_seconds = 1200

[projects.example]
issues_bank = "example-issues"

[[projects.example.issue_sources]]
provider = "github"
repos = ["org/repo"]
item_kinds = ["issue", "pr"]
"#,
        );
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert_eq!(config.issue_streams.len(), 2);
        assert!(config
            .issue_streams
            .iter()
            .all(|stream| stream.full_reconcile_interval_seconds == 1200));

        let (_dir, path) = write_config(
            r#"
[defaults]
hindsight_url = "http://sink:8888"
pg_dsn = "postgresql://db/engram"
full_reconcile_interval_seconds = 1200

[projects.example]
issues_bank = "example-issues"
full_reconcile_interval_seconds = 900

[[projects.example.issue_sources]]
provider = "github"
repos = ["org/repo"]
item_kinds = ["issue", "pr"]
"#,
        );
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert!(config
            .issue_streams
            .iter()
            .all(|stream| stream.full_reconcile_interval_seconds == 900));
    }

    #[test]
    fn full_reconcile_interval_rejects_values_outside_the_supported_range() {
        for value in ["899", "604801"] {
            let (_dir, path) = write_config(&format!(
                r#"
[defaults]
hindsight_url = "http://sink:8888"
pg_dsn = "postgresql://db/engram"
full_reconcile_interval_seconds = {value}

[projects.example]
issues_bank = "example-issues"

[[projects.example.issue_sources]]
provider = "github"
repos = ["org/repo"]
item_kinds = ["issue"]
"#
            ));
            let error = load(&path, &["example"], &HashMap::new()).expect_err("range");
            assert!(
                error
                    .to_string()
                    .contains("full_reconcile_interval_seconds"),
                "{error}"
            );
        }
    }

    #[test]
    fn defaults_supply_issue_settings_when_the_project_omits_them() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
docs_bank = "example-docs"

[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
docs_include = ["**/*.md"]
"#,
        ));
        // transcript_config only emits [defaults]; append issue defaults above
        let body = std::fs::read_to_string(&path).unwrap().replace(
            "[defaults]",
            "[defaults]\nissues_bank = \"default-issues\"\nissues_repos = [\"org/default\"]\n",
        );
        std::fs::write(&path, body).unwrap();
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert_eq!(config.issue_streams.len(), 2);
        assert!(config
            .issue_streams
            .iter()
            .all(|stream| stream.bank_id == "default-issues"));
    }

    #[test]
    fn scalar_project_numbers_are_accepted_for_board_streams() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
issues_bank = "example-issues"

[[projects.example.issue_sources]]
provider = "github_projects"
organization = "org"
project_numbers = 2
"#,
        ));
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert_eq!(config.issue_streams.len(), 1);
        assert_eq!(config.issue_streams[0].github_project_number, Some(2));
    }

    #[test]
    fn docs_only_project_does_not_resolve_an_ambiguous_issue_bank() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
docs_bank = "example-docs"
banks = ["a-issues", "b-issues"]

[[projects.example.sources]]
tag = "repo"
root = "/tmp/repo"
docs_include = ["**/*.md"]
"#,
        ));
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert!(config.issue_streams.is_empty());
    }

    #[test]
    fn inherited_jira_project_does_not_block_github_streams() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
issues_bank = "example-issues"
issues_repos = ["org/repo"]
"#,
        ));
        let body = std::fs::read_to_string(&path)
            .unwrap()
            .replace("[defaults]", "[defaults]\njira_project = \"ABC\"\n");
        std::fs::write(&path, body).unwrap();
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert_eq!(config.issue_streams.len(), 2);
        assert!(config
            .issue_streams
            .iter()
            .all(|stream| stream.provider == IssueProvider::GitHub));
    }

    #[test]
    fn source_jql_file_overrides_an_unexpandable_inherited_default() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
issues_bank = "example-issues"
jira_server = "https://jira.example"
jira_email = "ops@example"

[[projects.example.issue_sources]]
provider = "jira"
jql_file = "keys.txt"
"#,
        ));
        let body = std::fs::read_to_string(&path).unwrap().replace(
            "[defaults]",
            "[defaults.jira]\njql_file = \"$UNSET_EMPTY\"\n",
        );
        std::fs::write(&path, body).unwrap();
        let config = load(&path, &["example"], &HashMap::new()).expect("load");
        assert!(config.issue_streams[0]
            .jira_jql_file
            .as_deref()
            .unwrap()
            .ends_with("keys.txt"));
    }

    #[test]
    fn rejects_a_jira_template_that_ignores_the_key_file() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
issues_bank = "example-issues"

[[projects.example.issue_sources]]
provider = "jira"
server = "https://jira.example"
email = "ops@example"
jql_file = "keys.txt"
jql_template = "project = ABC"
"#,
        ));
        let error = load(&path, &["example"], &HashMap::new()).expect_err("template");
        assert!(error.to_string().contains("{keys}"));
    }

    #[test]
    fn rejects_repositories_that_shorten_to_the_same_document_id() {
        let (_dir, path) = write_config(&transcript_config(
            r#"
[projects.example]
issues_bank = "example-issues"

[[projects.example.issue_sources]]
provider = "github"
repos = ["alpha/widget", "beta/widget"]
"#,
        ));
        let error = load(&path, &["example"], &HashMap::new()).expect_err("collision");
        assert!(error.to_string().contains("collide"));
    }

    #[test]
    fn rejects_a_board_limit_and_out_of_range_project_numbers() {
        for body in [
            r#"
[[projects.example.issue_sources]]
provider = "github_projects"
organization = "org"
project_numbers = [2]
limit = 50
"#,
            r#"
[[projects.example.issue_sources]]
provider = "github_projects"
organization = "org"
project_numbers = [2147483648]
"#,
        ] {
            let (_dir, path) = write_config(&transcript_config(&format!(
                r#"
[projects.example]
issues_bank = "example-issues"
{body}"#
            )));
            assert!(
                load(&path, &["example"], &HashMap::new()).is_err(),
                "invalid board source must be rejected: {body}"
            );
        }
    }

    #[test]
    fn rejects_ambiguous_issue_kinds_and_chunk_sizes() {
        for body in [
            r#"
[[projects.example.issue_sources]]
provider = "github"
repos = ["org/repo"]
item_kinds = ["discussion"]
"#,
            r#"
[[projects.example.issue_sources]]
provider = "github"
repos = ["org/repo"]
chunk_size = 100
chunk_overlap = 100
"#,
        ] {
            let (_dir, path) = write_config(&transcript_config(&format!(
                r#"
[projects.example]
issues_bank = "example-issues"
{body}"#
            )));
            assert!(
                load(&path, &["example"], &HashMap::new()).is_err(),
                "invalid issue source must be rejected: {body}"
            );
        }
    }

    #[test]
    fn reads_provider_tokens_from_the_environment_only() {
        let env = env_map(&[
            ("GITHUB_TOKEN", "  gh-token  "),
            ("JIRA_API_TOKEN", "jira-token"),
        ]);
        let credentials = IssueCredentials::from_env(&|key| env.get(key).cloned());
        assert_eq!(credentials.github_token.as_deref(), Some("gh-token"));
        assert_eq!(credentials.jira_token.as_deref(), Some("jira-token"));
        assert_eq!(
            credentials.for_provider(IssueProvider::GitHubDiscussions),
            Some("gh-token")
        );
        assert_eq!(
            credentials.for_provider(IssueProvider::Jira),
            Some("jira-token")
        );
        let debug = format!("{credentials:?}");
        assert!(!debug.contains("gh-token"));
        assert!(!debug.contains("jira-token"));

        let empty = env_map(&[("GITHUB_TOKEN", "   ")]);
        let credentials = IssueCredentials::from_env(&|key| empty.get(key).cloned());
        assert_eq!(credentials.github_token, None);
    }
}
