//! `engram-ingest` process entrypoint (issue #242).

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use chrono::Utc;
use clap::{Parser, Subcommand};
use engram_ingest::audit::retention_cutoff;
use engram_ingest::config::{RuntimeConfig, DEFAULT_AUDIT_RETENTION_DAYS};
use engram_ingest::runtime::{Runtime, RuntimeError, DEFAULT_DRAIN_TIMEOUT};
use engram_ingest::signals;
use engram_ingest::worker::Shutdown;
use engram_ingest::{connect, prune_ingest_events};

#[derive(Debug, Parser)]
#[command(
    name = "engram-ingest",
    version,
    about = "Native Engram docs ingestion runtime (scan, reconcile, worker supervisor)"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the resident docs ingestion loop.
    Run(RunArgs),
    /// Delete audit events older than the retention window.
    ///
    /// This is the supported path for a deployment that denies DELETE to the
    /// runtime role: run it under a separate retention role.
    PruneAudit(PruneAuditArgs),
}

#[derive(Debug, Parser)]
struct RunArgs {
    /// Path to projects.toml. Defaults to ENGRAM_PROJECTS_CONFIG or
    /// ~/.engram/projects.toml.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Project to ingest. Repeat for multiple projects.
    #[arg(long = "project", required = true)]
    projects: Vec<String>,
    /// Scan once, drain ready jobs, then exit.
    #[arg(long)]
    once: bool,
    /// Seconds between bounded reconciliation scans.
    #[arg(long)]
    scan_interval: Option<u64>,
    /// Worker slots per bank (1..=8).
    #[arg(long)]
    concurrency: Option<usize>,
    /// Maximum seconds to wait for the one-shot drain.
    #[arg(long, default_value_t = DEFAULT_DRAIN_TIMEOUT.as_secs())]
    drain_timeout: u64,
    /// Allow an empty existing root to delete every active document.
    #[arg(long)]
    allow_empty_root: bool,
    /// Activate git-sync for every selected project that sets
    /// `git_sync = true`.
    ///
    /// This is explicit so a shared config does not start network pulls for a
    /// project whose Python service did not select the git-sync app.
    #[arg(long)]
    git_sync: bool,
    /// Activate git-sync only for this project. Repeat for multiple projects;
    /// use this instead of --git-sync for a mixed multi-project runtime.
    #[arg(long = "git-sync-project")]
    git_sync_projects: Vec<String>,
    /// Days to retain append-only ingest audit events (default 90).
    #[arg(long)]
    audit_retention_days: Option<u32>,
}

#[derive(Debug, Parser)]
struct PruneAuditArgs {
    /// Postgres connection string for the ledger.
    #[arg(long)]
    database_url: String,
    /// Delete audit events older than this many days.
    #[arg(long, default_value_t = DEFAULT_AUDIT_RETENTION_DAYS)]
    older_than_days: u32,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("engram-ingest: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    match cli.command {
        Command::Run(args) => {
            let mut config = RuntimeConfig::load(args.config.as_deref(), &args.projects)?;
            if let Some(seconds) = args.scan_interval {
                config = config.with_scan_interval(Duration::from_secs(seconds))?;
            }
            if let Some(concurrency) = args.concurrency {
                config = config.with_concurrency(concurrency)?;
            }
            if args.allow_empty_root {
                config = config.with_allow_empty_root(true);
            }
            if let Some(days) = args.audit_retention_days {
                config = config.with_audit_retention_days(days)?;
            }
            if !args.git_sync_projects.is_empty() {
                config = config.with_git_sync_projects(&args.git_sync_projects)?;
            } else {
                if !args.git_sync && !config.git_sync.is_empty() {
                    let projects: Vec<&str> = config
                        .git_sync
                        .iter()
                        .map(|group| group.project.as_str())
                        .collect();
                    eprintln!(
                        "engram-ingest: git_sync is configured but inactive \
                         (pass --git-sync or --git-sync-project): {}",
                        projects.join(", ")
                    );
                }
                config = config.with_git_sync_enabled(args.git_sync);
            }
            if args.git_sync && config.git_sync.is_empty() {
                eprintln!(
                    "engram-ingest: --git-sync was passed but no selected project has an \
                     enabled git_sync group; no repositories will be pulled"
                );
            }

            let runtime = Runtime::new(config)?;
            let shutdown = Shutdown::default();
            let _signals = signals::install(shutdown.clone())?;
            let handle = match runtime.start(shutdown) {
                Ok(handle) => handle,
                Err(RuntimeError::Cancelled) if args.once => {
                    return Err(std::io::Error::other(
                        "startup was cancelled before every configured source and issue                          stream was attempted; rerun the one-shot ingestion",
                    )
                    .into())
                }
                Err(RuntimeError::Cancelled) => return Ok(()),
                Err(error) => return Err(error.into()),
            };
            for outcome in handle.prepared().outcomes.iter() {
                eprintln!("engram-ingest: startup {}", outcome.label());
            }
            eprintln!(
                "engram-ingest: serving {} bank(s) from {} source(s)",
                handle.bank_ids().len(),
                handle.prepared().outcomes.len() + handle.issue_stream_count()
            );
            let incomplete: Vec<String> = handle
                .prepared()
                .issue_failures
                .iter()
                .cloned()
                .chain(handle.prepared().outcomes.iter().filter_map(|outcome| {
                    if outcome.is_git_sync_deferral() {
                        // A failed/partial git pull is isolated and does not
                        // make a one-shot backfill fail; rerun after the pull
                        // recovers. The source was not applied.
                        eprintln!(
                            "engram-ingest: source not applied; git sync changed the \
                                     worktree; rerun after the pull recovers"
                        );
                        return None;
                    }
                    match outcome {
                        engram_ingest::runtime::SourceOutcome::Guarded { project, tag, .. } => {
                            Some(format!("{project}/{tag} (guarded)"))
                        }
                        engram_ingest::runtime::SourceOutcome::Skipped {
                            project,
                            tag,
                            reason,
                            ..
                        } => Some(format!("{project}/{tag} (skipped: {reason})")),
                        engram_ingest::runtime::SourceOutcome::Deferred {
                            project, tag, ..
                        } => Some(format!("{project}/{tag} (deferred)")),
                        engram_ingest::runtime::SourceOutcome::Transcripts {
                            project,
                            tag,
                            files_skipped,
                            discovery_incomplete,
                            ..
                        } if *files_skipped > 0 || *discovery_incomplete => {
                            let mut reasons = Vec::new();
                            if *files_skipped > 0 {
                                reasons.push(format!("{files_skipped} transcript file(s) skipped"));
                            }
                            if *discovery_incomplete {
                                reasons.push("transcript discovery incomplete".to_string());
                            }
                            Some(format!("{project}/{tag} ({})", reasons.join("; ")))
                        }
                        _ => None,
                    }
                }))
                .collect();

            if args.once {
                handle.drain(Duration::from_secs(args.drain_timeout))?;
                if !incomplete.is_empty() {
                    return Err(std::io::Error::other(format!(
                        "{} configured source/stream(s) were not fully applied ({}); fix the \
                         source root, provider credential, or stream configuration; pass \
                         --allow-empty-root only when an empty root is a genuine deletion",
                        incomplete.len(),
                        incomplete.join(", ")
                    ))
                    .into());
                }
            } else {
                handle.run()?;
            }
            Ok(())
        }
        Command::PruneAudit(args) => {
            if args.older_than_days == 0 {
                return Err(std::io::Error::other("--older-than-days must be at least 1").into());
            }
            let cutoff = retention_cutoff(Utc::now(), args.older_than_days).ok_or_else(|| {
                std::io::Error::other(format!(
                    "--older-than-days {} is outside the supported date range",
                    args.older_than_days
                ))
            })?;
            let mut client = connect(&args.database_url)?;
            let deleted = prune_ingest_events(&mut client, cutoff)?;
            eprintln!("engram-ingest: pruned {deleted} audit event(s) older than {cutoff}");
            Ok(())
        }
    }
}
