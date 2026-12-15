//! Native Engram ingestion core (issue #214).
//!
//! This crate owns the docs and issues halves of the CocoIndex replacement:
//! the Postgres ledger, SHA-256 reconciliation, stable document/chunk IDs,
//! heading-aware Markdown chunking, deterministic synthesis metadata, the
//! Hindsight sink, the bank-scoped worker loop, GitHub/Jira issue
//! serialization/polling, and the docs runtime entrypoint that performs
//! startup/periodic reconciliation and supervises workers. Each issue stream
//! polls a full snapshot, reconciles it into the same ledger, and reuses the
//! worker supervisor for retain and delete jobs.

pub mod audit;
pub mod boards;
pub mod chunking;
pub mod config;
pub mod discussions;
pub mod document;
pub mod git_sync;
pub mod hashing;
pub mod http;
pub mod ids;
pub mod issue_poll;
pub mod issues;
pub mod jobs;
pub mod ledger;
pub mod pdf;
pub mod python_text;
pub mod reconcile;
pub mod runtime;
pub mod scan;
pub mod shadow;
pub mod signals;
pub mod sink;
pub mod stopwords;
pub mod store;
pub mod synthesis;
pub mod transcript;
pub mod transcript_ingest;
pub mod worker;

pub use audit::{
    bounded_detail, retention_cutoff, AuditMetrics, IngestEvent, EVENT_DOCUMENT_REJECTED,
    EVENT_SOURCE_SKIPPED, MAX_DETAIL_BYTES,
};
pub use boards::{
    board_content, board_slug, plan_board, python_now_local_timestamp, Board, BoardItem,
    BOARD_STATUS_ORDER,
};
pub use chunking::{split_fixed_window, split_markdown_sections};
pub use config::{
    DocsSource, DocumentFormat, IssueCredentials, RuntimeConfig, DEFAULT_AUDIT_RETENTION_DAYS,
    DEFAULT_COMMENT_REVALIDATE_INTERVAL_SECS, DEFAULT_SCAN_INTERVAL_SECS,
    MIN_COMMENT_REVALIDATE_INTERVAL_SECS,
};
pub use discussions::{discussion_header, plan_discussion, Discussion, DiscussionComment};
pub use document::{
    file_timestamp_from_metadata_with_offset, format_local_timestamp, plan_document, relative_path,
    RetainCall,
};
pub use git_sync::{
    pullable_roots, GitRunner, GitSync, GitSyncGroup, GitSyncHandle, GitSyncOutcome,
    ProcessGitRunner, DEFAULT_GIT_SYNC_SECONDS, GIT_PULL_TIMEOUT,
};
pub use hashing::{sha256_hex, ContentHash, HashError};
pub use http::{HttpResponse, HttpTransport, ReqwestTransport};
pub use ids::{chunk_document_id, document_base_id, pathlib_suffix, stable_section_key};
pub use issue_poll::{
    apply_snapshot, comment_sweep_due, ingest_issue_stream, ingest_issue_stream_with_cancel,
    poll_board, poll_board_with_cancel, poll_discussions, poll_discussions_with_cancel,
    poll_github, poll_github_with_cancel, poll_github_with_cancel_at, poll_github_with_comments,
    poll_issue_stream, poll_issue_stream_with_cancel, poll_issue_stream_with_cancel_at, poll_jira,
    poll_jira_with_cancel, revalidate_issue_comments, stream_fingerprint, validate_bank_streams,
    CommentSweepStats, IssueIngestError, IssueIngestOutcome, IssuePollOutcome, IssuePollStats,
    IssueProvider, IssueSnapshot, IssueStream, PollError, PollMode,
    DEFAULT_FULL_RECONCILE_INTERVAL_SECS, DEFAULT_GITHUB_API, MAX_FULL_RECONCILE_INTERVAL_SECS,
    MIN_FULL_RECONCILE_INTERVAL_SECS, WATERMARK_SKEW_SECS,
};
pub use issues::{
    adf_to_text, issue_document_id, normalize_github_login, plan_github_issue, plan_jira_issue,
    short_repo, split_issue_sections, GitHubComment, GitHubIssue, GitHubKind, IssueError,
    IssuePlan, JiraComment, JiraIssue, ISSUE_CHUNK_OVERLAP, ISSUE_CHUNK_SIZE,
};
pub use jobs::{Job, JobError, JobState, Lease, MAX_ATTEMPTS};
pub use ledger::{
    is_valid_bank_id, Manifest, ManifestChunk, ManifestDocument, RecordState, SourceRecord,
    ISSUE_LAYOUT_VERSION, LAYOUT_VERSION, TRANSCRIPT_LAYOUT_VERSION,
};
pub use pdf::{render_pages, render_pdf, PdfError};
pub use reconcile::{
    reconcile, reconcile_with_removed_policy, reconcile_with_removed_reason, DeleteReason,
    Reconciliation, ScannedFile, TranscriptWindowMeta,
};
pub use runtime::{PrepareReport, Runtime, RuntimeError, RuntimeHandle, SourceOutcome};
pub use scan::{scan_source, ScanError, ScanReport};
pub use shadow::{
    compare, compare_deletes, compare_ledger, conflict_divergences, expected_deletes,
    manifest_from_scan, merge_conflicts, merge_deletes, parse_oracle, validate_oracle,
    DeleteParity, Divergence, DivergenceKind, ExpectedDelete, ExpectedDeleteReason, FileParity,
    OracleDump, OracleFile, OracleProvenance, OracleRetain, OracleTree, RetainParity, ShadowReport,
};
pub use sink::{
    process_one, process_one_reporting, DeleteOutcome, HindsightSink, ProcessStep, ProcessedJob,
    RetainRequest, SinkError, SinkOutcome,
};
pub use store::{
    apply_comment_sweep_state, apply_reconciliation, claim_job, complete_job, connect,
    count_drain_jobs, count_stranded_expired_leases, delete_issue_comment_rows,
    delete_transcript_watermark, delete_transcript_windows, fail_job, heartbeat_job,
    invalidate_issue_cursor_caches, lease_is_active, load_issue_comment_rows, load_issue_cursor,
    load_issue_state_revision, load_manifest, load_source_revision, load_transcript_watermark,
    load_transcript_watermark_paths, load_transcript_window_owners,
    mark_transcript_invalidation_done, migrate, prune_ingest_events, prune_ingest_events_bounded,
    record_ingest_event, record_issue_cursor_error, recover_expired_leases,
    recover_expired_leases_for_banks, recover_expired_leases_in_bank,
    recover_expired_leases_outside_banks, redrive_dead_transcript_jobs,
    refresh_transcript_watermark, save_issue_cursor, save_issue_cursor_if_current,
    sync_issue_comment_rows, upsert_issue_source, upsert_source, ApplySummary, ClaimedJob,
    DrainCounts, FailDisposition, IssueCommentRow, IssueCursor, PendingInvalidation,
    RecoveryReport, StoreError, TranscriptWatermark, TranscriptWatermarkUpdate,
    AUDIT_PRUNE_BATCH_SIZE, AUDIT_PRUNE_RUNTIME_MAX_BATCHES, RECOVERY_BATCH,
};
pub use synthesis::{
    analyze, split_sentences, synthesize_document, Analysis, Stats, Synthesis, SynthesisError,
};
pub use transcript::{
    discover_transcripts, is_correction, is_instruction, is_system_boilerplate, learning_windows,
    learning_windows_with_detector, parse_messages, prefix_sha256, transcript_id_for_path,
    window_document_id, LearningWindow, RegexSignalDetector, SignalDetector, TranscriptDiscovery,
    TranscriptError, TranscriptFileRef, MAX_TRANSCRIPT_BYTES, WINDOW_CONTEXT,
};
pub use transcript_ingest::{
    ingest_transcript_source, ingest_transcript_source_with_discovery, ContradictionMode,
    ContradictionResolution, ContradictionResolver, MemoryInvalidator, NoopInvalidator,
    ResolutionAction, RetainResolver, TranscriptFileOutcome, TranscriptIngestError,
    TranscriptIngestOutcome, TranscriptOptions, TranscriptSource, TRANSCRIPT_SOURCE_METADATA,
};
pub use worker::{
    BackoffPolicy, BankConfig, Clock, JobDriver, Shutdown, SlotHealth, SlotState, WorkerConfig,
    WorkerError, WorkerHandle, WorkerMetrics, WorkerMetricsSnapshot, WorkerSupervisor,
};
