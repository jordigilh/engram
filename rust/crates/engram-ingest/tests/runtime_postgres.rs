//! End-to-end runtime harness: real Postgres ledger + mock Hindsight + a real
//! temporary docs root (issue #242).

mod support;

use chrono::{Duration as LedgerDuration, Utc};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use engram_ingest::config::RuntimeConfig;
use engram_ingest::git_sync::{GitPullError, GitRunner, GitSync, GitSyncGroup};
use engram_ingest::runtime::{Runtime, RuntimeError, SourceOutcome};
use engram_ingest::worker::Shutdown;
use engram_ingest::{
    claim_job, connect, count_drain_jobs, ingest_issue_stream, ingest_issue_stream_with_cancel,
    migrate, record_ingest_event, upsert_issue_source, ContentHash, GitHubKind, IngestEvent,
    IssueIngestError, IssueStream,
};
use postgres::Client;
use support::TestServer;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn test_url() -> Option<String> {
    std::env::var("ENGRAM_INGEST_TEST_DATABASE_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
}

struct TempDir(PathBuf);

impl Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl TempDir {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(label: &str) -> TempDir {
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "engram-ingest-runtime-{label}-{}-{unique}",
        std::process::id()
    ));
    std::fs::create_dir(&path).expect("temp dir");
    TempDir(path)
}

fn truncate(client: &mut Client) {
    client
        .batch_execute(
            "SET engram_ingest.audit_retention = 'on';
             TRUNCATE engram_ingest.leases, engram_ingest.jobs,
                      engram_ingest.tombstones, engram_ingest.chunks,
                      engram_ingest.documents, engram_ingest.sources
             RESTART IDENTITY CASCADE;
             RESET engram_ingest.audit_retention",
        )
        .expect("truncate");
}

fn setup() -> Option<(String, Client)> {
    let url = test_url()?;
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    client
        .batch_execute("SET lock_timeout = '5s'")
        .expect("lock timeout");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);
    Some((url, client))
}

fn write_doc(root: &Path, relative: &str, body: &str) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    std::fs::write(path, body).expect("document");
}

fn toml_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn write_config(root: &Path, disorder: &Path, database_url: &str, hindsight_url: &str) -> PathBuf {
    write_config_maybe_transcripts(Some(root), None, disorder, database_url, hindsight_url)
}

fn write_config_maybe_transcripts(
    root: Option<&Path>,
    transcripts_root: Option<&Path>,
    disorder: &Path,
    database_url: &str,
    hindsight_url: &str,
) -> PathBuf {
    let docs = root
        .map(|root| {
            format!(
                r#"
[[projects.example.sources]]
tag = "repo"
root = "{}"
docs_include = ["**/*.md"]
docs_exclude = ["**/vendor/**"]
"#,
                toml_escape(&root.to_string_lossy())
            )
        })
        .unwrap_or_default();
    let transcripts = transcripts_root
        .map(|root| {
            format!(
                r#"transcripts = true
transcript_bank = "example-transcripts"
workspace_prefixes = ["workspace-"]

[projects.example.paths]
transcripts_dir = "{}"
"#,
                toml_escape(&root.to_string_lossy())
            )
        })
        .unwrap_or_default();
    let path = disorder.join("projects.toml");
    let body = format!(
        r#"
[defaults]
hindsight_url = "{}"
pg_dsn = "{}"
scan_interval_seconds = 1
concurrency = 1

[projects.example]
docs_bank = "example-docs"
{}{}"#,
        toml_escape(hindsight_url),
        toml_escape(database_url),
        transcripts,
        docs
    );
    std::fs::write(&path, body).expect("config");
    path
}

fn write_pdf_config(
    root: &Path,
    disorder: &Path,
    database_url: &str,
    hindsight_url: &str,
) -> PathBuf {
    let path = disorder.join("projects.toml");
    let body = format!(
        r#"
[defaults]
hindsight_url = "{}"
pg_dsn = "{}"
scan_interval_seconds = 1
concurrency = 1
allow_empty_root = true

[projects.example]
docs_bank = "example-docs"

[[projects.example.sources]]
tag = "repo"
root = "{}"
docs_include = ["**/*.pdf"]
document_format = "pdf"
"#,
        toml_escape(hindsight_url),
        toml_escape(database_url),
        toml_escape(&root.to_string_lossy())
    );
    std::fs::write(&path, body).expect("config");
    path
}

fn write_transcript(root: &Path, name: &str, messages: &[serde_json::Value]) {
    let dir = root.join("workspace-demo").join("agent-transcripts");
    std::fs::create_dir_all(&dir).expect("transcript dir");
    let body = messages
        .iter()
        .map(|message| serde_json::to_string(message).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(dir.join(format!("{name}.jsonl")), body + "\n").expect("transcript");
}

fn transcript_user(text: &str) -> serde_json::Value {
    serde_json::json!({"role": "user", "message": {"content": text}})
}

fn transcript_assistant(text: &str) -> serde_json::Value {
    serde_json::json!({"role": "assistant", "message": {"content": text}})
}

fn transcript_bank_posts(server: &TestServer) -> usize {
    server
        .requests()
        .iter()
        .filter(|request| {
            request.starts_with("POST") && request.contains("banks/example-transcripts/")
        })
        .count()
}

fn transcript_bank_deletes(server: &TestServer) -> usize {
    server
        .requests()
        .iter()
        .filter(|request| {
            request.starts_with("DELETE") && request.contains("banks/example-transcripts/")
        })
        .count()
}

fn load_config(path: &Path) -> RuntimeConfig {
    RuntimeConfig::load_with_env(Some(path), &["example".to_string()], &|_| None)
        .expect("runtime config")
}

fn count_jobs(client: &mut Client, state: &str) -> i64 {
    client
        .query_one(
            "SELECT count(*) FROM engram_ingest.jobs WHERE state = $1",
            &[&state],
        )
        .expect("job count")
        .get(0)
}

fn active_documents(client: &mut Client) -> i64 {
    client
        .query_one(
            "SELECT count(*) FROM engram_ingest.documents WHERE state = 'active'",
            &[],
        )
        .expect("document count")
        .get(0)
}

fn active_chunks(client: &mut Client) -> i64 {
    client
        .query_one("SELECT count(*) FROM engram_ingest.chunks", &[])
        .expect("chunk count")
        .get(0)
}

fn methods(requests: &[String]) -> Vec<String> {
    requests
        .iter()
        .filter_map(|request| request.split_whitespace().next().map(str::to_string))
        .collect()
}

fn run_and_drain(config: RuntimeConfig) {
    let runtime = Runtime::new(config).expect("runtime");
    let handle = runtime.start(Shutdown::default()).expect("start");
    handle.drain(Duration::from_secs(30)).expect("drain");
}

#[test]
fn ingests_retains_deletes_and_exposes_metrics() {
    let Some((database_url, mut client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let root = temp_dir("docs");
    let disorder = temp_dir("config");
    write_doc(&root, "a.md", "# A\n\nalpha content");
    write_doc(&root, "nested/b.md", "# B\n\nbeta content");
    write_doc(&root, "vendor/skip.md", "# Skip\n\nnot ingested");
    let config_path = write_config(&root, &disorder, &database_url, server.url());

    let runtime = Runtime::new(load_config(&config_path)).expect("runtime");
    let handle = runtime.start(Shutdown::default()).expect("start");
    assert!(matches!(
        handle.prepared().outcomes.as_slice(),
        [SourceOutcome::Applied {
            scanned_files: 2,
            ..
        }]
    ));
    let metrics = handle.metrics();
    assert!(metrics.contains("example-docs"), "metrics: {metrics}");
    assert!(!handle.health().is_empty());
    let _ = handle.startup_recovery();
    handle.drain(Duration::from_secs(30)).expect("drain");

    assert!(count_jobs(&mut client, "succeeded") >= 2);
    assert_eq!(active_documents(&mut client), 2);
    let requests = server.requests();
    assert!(
        methods(&requests)
            .iter()
            .filter(|method| *method == "POST")
            .count()
            >= 2,
        "requests: {requests:?}"
    );

    // A second pass over unchanged files must not enqueue another retain.
    let before_requests = requests.len();
    let before_jobs = count_jobs(&mut client, "succeeded");
    run_and_drain(load_config(&config_path));
    assert_eq!(
        server.requests().len(),
        before_requests,
        "no duplicate retain"
    );
    assert_eq!(count_jobs(&mut client, "succeeded"), before_jobs);

    // Deletion is reconciled into a Hindsight DELETE.
    std::fs::remove_file(root.join("a.md")).expect("remove");
    run_and_drain(load_config(&config_path));
    let requests = server.requests();
    assert!(
        methods(&requests).iter().any(|method| method == "DELETE"),
        "requests: {requests:?}"
    );
    assert_eq!(active_documents(&mut client), 1);
}

#[test]
fn ingests_pdf_with_python_page_contract_and_deletes_it() {
    let Some((database_url, mut client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let root = temp_dir("pdf-docs");
    let disorder = temp_dir("pdf-config");
    std::fs::create_dir_all(root.join("manual")).expect("pdf dir");
    std::fs::write(
        root.join("manual/guide.pdf"),
        include_bytes!("../fixtures/pdf/guide.pdf"),
    )
    .expect("pdf fixture");
    let config_path = write_pdf_config(&root, &disorder, &database_url, server.url());

    let runtime = Runtime::new(load_config(&config_path)).expect("runtime");
    let handle = runtime.start(Shutdown::default()).expect("start");
    assert!(matches!(
        handle.prepared().outcomes.as_slice(),
        [SourceOutcome::Applied {
            scanned_files: 1,
            ..
        }]
    ));
    handle.drain(Duration::from_secs(30)).expect("drain");

    let format: String = client
        .query_one(
            "SELECT document_format FROM engram_ingest.sources WHERE tag = 'repo'",
            &[],
        )
        .expect("source row")
        .get(0);
    assert_eq!(
        format, "pdf",
        "the ledger must record the source's real format"
    );

    let requests = server.requests();
    let posts: Vec<&String> = requests
        .iter()
        .filter(|request| request.starts_with("POST"))
        .collect();
    assert_eq!(posts.len(), 1, "requests: {requests:?}");
    let body = posts[0];
    assert!(
        body.contains("\"document_id\":\"repo--manual--guide\""),
        "{body}"
    );
    assert!(body.contains("--- Page 1 ---"), "{body}");
    assert!(body.contains("--- Page 3 ---"), "{body}");
    assert!(!body.contains("--- Page 2 ---"), "{body}");
    assert!(body.contains("Café"), "non-ASCII text survives: {body}");
    assert!(body.contains("\"timestamp\""), "{body}");

    // Replay of unchanged bytes must not duplicate retains (stable ids/hash).
    let before = server.requests().len();
    run_and_drain(load_config(&config_path));
    assert_eq!(server.requests().len(), before, "no duplicate retain");

    // Source deletion reconciles into a Hindsight DELETE and no active doc.
    std::fs::remove_file(root.join("manual/guide.pdf")).expect("remove pdf");
    run_and_drain(load_config(&config_path));
    assert!(
        methods(&server.requests())
            .iter()
            .any(|method| method == "DELETE"),
        "requests: {:?}",
        server.requests()
    );
    assert_eq!(active_documents(&mut client), 0);
}

#[test]
fn corrupt_pdf_skips_the_source_and_leaves_the_manifest_untouched() {
    let Some((database_url, mut client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let root = temp_dir("broken-pdf-docs");
    let disorder = temp_dir("broken-pdf-config");
    std::fs::create_dir_all(root.join("manual")).expect("pdf dir");
    let pdf_path = root.join("manual/guide.pdf");
    std::fs::write(&pdf_path, include_bytes!("../fixtures/pdf/guide.pdf")).expect("pdf fixture");
    let config_path = write_pdf_config(&root, &disorder, &database_url, server.url());

    // First pass retains the valid document and creates the manifest rows.
    let runtime = Runtime::new(load_config(&config_path)).expect("runtime");
    let handle = runtime.start(Shutdown::default()).expect("start");
    assert!(matches!(
        handle.prepared().outcomes.as_slice(),
        [SourceOutcome::Applied {
            scanned_files: 1,
            ..
        }]
    ));
    handle.drain(Duration::from_secs(30)).expect("drain");
    assert_eq!(active_documents(&mut client), 1);
    let chunks_before = active_chunks(&mut client);
    assert!(chunks_before > 0);
    let requests_before = server.requests().len();

    // A corrupt replacement must skip the snapshot, not reconcile to empty.
    std::fs::write(&pdf_path, include_bytes!("../fixtures/pdf/broken.pdf"))
        .expect("broken fixture");
    let runtime = Runtime::new(load_config(&config_path)).expect("runtime");
    let handle = runtime.start(Shutdown::default()).expect("start");
    let outcomes = &handle.prepared().outcomes;
    assert!(
        matches!(
            outcomes.as_slice(),
            [SourceOutcome::Skipped { reason, .. }]
                if reason.contains("scan aborted") && reason.contains("corrupt page content")
        ),
        "outcomes: {outcomes:?}"
    );
    let audit_metrics = handle.audit_metrics();
    assert!(
        audit_metrics.contains(
            "engram_ingest_audit_events_total{event_type=\"document_rejected\",error_class=\"pdf_parse\"} 1"
        ),
        "{audit_metrics}"
    );
    let event = client
        .query_one(
            "SELECT e.event_type, e.relative_path, e.content_sha256, e.size_bytes,
                    e.error_class, s.project, s.tag, s.document_format
               FROM engram_ingest.ingest_events e
               JOIN engram_ingest.sources s ON s.id = e.source_id",
            &[],
        )
        .expect("audit event row");
    assert_eq!(event.get::<_, String>(0), "document_rejected");
    assert_eq!(event.get::<_, String>(1), "manual/guide.pdf");
    assert_eq!(
        event.get::<_, Vec<u8>>(2),
        ContentHash::of(include_bytes!("../fixtures/pdf/broken.pdf"))
            .as_bytes()
            .to_vec()
    );
    assert_eq!(
        event.get::<_, i64>(3),
        include_bytes!("../fixtures/pdf/broken.pdf").len() as i64
    );
    assert_eq!(event.get::<_, String>(4), "pdf_parse");
    assert_eq!(event.get::<_, String>(5), "example");
    assert_eq!(event.get::<_, String>(6), "repo");
    assert_eq!(event.get::<_, String>(7), "pdf");
    handle.drain(Duration::from_secs(30)).expect("drain");

    assert_eq!(
        active_documents(&mut client),
        1,
        "the previous document must stay active"
    );
    assert_eq!(
        active_chunks(&mut client),
        chunks_before,
        "previous chunks must stay in the manifest"
    );
    let requests_after = server.requests();
    assert_eq!(
        requests_after.len(),
        requests_before,
        "a rejected snapshot must not retain or delete"
    );
    assert!(!methods(&requests_after)
        .iter()
        .any(|method| method == "DELETE"));
}

#[test]
fn restart_resumes_pending_jobs_without_duplicates() {
    let Some((database_url, mut client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let root = temp_dir("resume-docs");
    let disorder = temp_dir("resume-config");
    write_doc(&root, "a.md", "# A\n\nalpha content");
    let config_path = write_config(&root, &disorder, &database_url, server.url());
    let config = load_config(&config_path);

    // First process scans and applies, then exits before a worker exists.
    let report = Runtime::new(config.clone())
        .expect("runtime")
        .prepare()
        .expect("prepare");
    assert!(matches!(
        report.outcomes.as_slice(),
        [SourceOutcome::Applied { .. }]
    ));
    let pending = count_jobs(&mut client, "pending");
    assert!(pending > 0, "prepare should enqueue retain jobs");
    assert!(server.requests().is_empty());

    // A fresh process starts, reconciles nothing new, and drains the old jobs.
    let before_posts = methods(&server.requests())
        .iter()
        .filter(|method| *method == "POST")
        .count();
    let handle = Runtime::new(config)
        .expect("runtime")
        .start(Shutdown::default())
        .expect("start");
    assert!(matches!(
        handle.prepared().outcomes.as_slice(),
        [SourceOutcome::Applied { summary, .. }] if summary.jobs_created == 0
    ));
    handle.drain(Duration::from_secs(30)).expect("drain");
    let after_posts = methods(&server.requests())
        .iter()
        .filter(|method| *method == "POST")
        .count();
    assert_eq!(
        (after_posts - before_posts) as i64,
        pending,
        "the restart must send exactly the pending retains"
    );
    assert_eq!(count_jobs(&mut client, "pending"), 0);
}

#[test]
fn run_exits_on_preexisting_shutdown_after_a_manual_scan() {
    let Some((database_url, _client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let root = temp_dir("shutdown-docs");
    let disorder = temp_dir("shutdown-config");
    write_doc(&root, "a.md", "# A\n\nalpha content");
    let config_path = write_config(&root, &disorder, &database_url, server.url());
    let config = load_config(&config_path);

    let runtime = Runtime::new(config.clone()).expect("runtime");
    let outcomes = runtime.scan_once().expect("scan once");
    assert!(matches!(
        outcomes.as_slice(),
        [SourceOutcome::Applied { .. }]
    ));

    let shutdown = Shutdown::default();
    let handle = runtime.start(shutdown.clone()).expect("start");
    handle.shutdown();
    handle.run().expect("run exits cleanly");
}

#[test]
fn cancelled_once_drain_fails_when_work_was_observed() {
    let Some((database_url, _client)) = setup() else {
        return;
    };
    let server = TestServer::start(500, Duration::ZERO);
    let root = temp_dir("cancel-docs");
    let disorder = temp_dir("cancel-config");
    write_doc(&root, "a.md", "# A\n\nalpha content");
    let config_path = write_config(&root, &disorder, &database_url, server.url());

    let handle = Runtime::new(load_config(&config_path))
        .expect("runtime")
        .start(Shutdown::default())
        .expect("start");
    handle.shutdown();
    let result = handle.drain(Duration::from_secs(10));
    let cancelled = matches!(&result, Err(RuntimeError::DrainCancelled { .. }));
    assert!(
        cancelled,
        "cancelled drain must report the observed backlog: {result:?}"
    );
}

#[test]
fn missing_root_does_not_tombstone_the_manifest() {
    let Some((database_url, mut client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let root = temp_dir("missing-docs");
    let disorder = temp_dir("missing-config");
    write_doc(&root, "a.md", "# A\n\nalpha content");
    let config_path = write_config(&root, &disorder, &database_url, server.url());
    run_and_drain(load_config(&config_path));
    assert_eq!(active_documents(&mut client), 1);
    let requests = server.requests().len();

    std::fs::remove_dir_all(root.path()).expect("remove root");
    let runtime = Runtime::new(load_config(&config_path)).expect("runtime");
    let handle = runtime.start(Shutdown::default()).expect("start");
    assert!(matches!(
        handle.prepared().outcomes.as_slice(),
        [SourceOutcome::Skipped { .. }]
    ));
    handle.drain(Duration::from_secs(10)).expect("drain");

    assert_eq!(active_documents(&mut client), 1, "manifest must survive");
    assert_eq!(server.requests().len(), requests, "no delete must be sent");
}

#[test]
fn empty_root_requires_an_explicit_opt_in() {
    let Some((database_url, mut client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let root = temp_dir("empty-docs");
    let disorder = temp_dir("empty-config");
    write_doc(&root, "a.md", "# A\n\nalpha content");
    let config_path = write_config(&root, &disorder, &database_url, server.url());
    run_and_drain(load_config(&config_path));
    assert_eq!(active_documents(&mut client), 1);

    std::fs::remove_file(root.join("a.md")).expect("empty root");
    let runtime = Runtime::new(load_config(&config_path)).expect("runtime");
    let handle = runtime.start(Shutdown::default()).expect("start");
    assert!(matches!(
        handle.prepared().outcomes.as_slice(),
        [SourceOutcome::Guarded { .. }]
    ));
    handle.drain(Duration::from_secs(10)).expect("drain");
    assert_eq!(active_documents(&mut client), 1, "guard keeps documents");

    let config = load_config(&config_path).with_allow_empty_root(true);
    let handle = Runtime::new(config)
        .expect("runtime")
        .start(Shutdown::default())
        .expect("start");
    handle.drain(Duration::from_secs(30)).expect("drain");
    assert_eq!(active_documents(&mut client), 0);
    let deletes: i64 = client
        .query_one(
            "SELECT count(*) FROM engram_ingest.jobs
              WHERE kind = 'delete' AND state = 'succeeded'",
            &[],
        )
        .expect("delete jobs")
        .get(0);
    assert!(deletes > 0, "opt-in must deliver the deletions");
}

#[test]
fn drain_counts_an_expired_lease_until_recovery() {
    let Some((database_url, mut client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let root = temp_dir("expired-docs");
    let disorder = temp_dir("expired-config");
    write_doc(&root, "a.md", "# A\n\nalpha content");
    let config_path = write_config(&root, &disorder, &database_url, server.url());
    Runtime::new(load_config(&config_path))
        .expect("runtime")
        .prepare()
        .expect("prepare");

    let claimed = claim_job(
        &mut client,
        "example-docs",
        "expired-test",
        LedgerDuration::milliseconds(50),
        Utc::now(),
    )
    .expect("claim")
    .expect("queued job");
    std::thread::sleep(Duration::from_millis(100));
    let counts = count_drain_jobs(&mut client, &["example-docs".to_string()], Utc::now())
        .expect("drain counts");
    assert_eq!(counts.leased, 1, "expired leases are still undelivered");
    assert!(!counts.is_empty());

    // Recovery clears the lease and returns the job to the pending count.
    engram_ingest::recover_expired_leases_for_banks(
        &mut client,
        &["example-docs".to_string()],
        Utc::now(),
    )
    .expect("recover");
    let counts = count_drain_jobs(&mut client, &["example-docs".to_string()], Utc::now())
        .expect("drain counts");
    assert_eq!(counts.leased, 0);
    assert!(counts.pending >= 1);
    assert_eq!(counts.pending as i64, count_jobs(&mut client, "pending"));
    assert_eq!(claimed.kind, "retain");
}

#[test]
fn transcripts_ingest_retain_and_ack_end_to_end() {
    let Some((database_url, mut client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let root = temp_dir("mixed-docs");
    let transcripts = temp_dir("mixed-transcripts");
    let disorder = temp_dir("mixed-config");
    write_doc(&root, "a.md", "# A\n\nalpha content");
    write_transcript(
        &transcripts,
        "session",
        &[
            transcript_assistant("I will use the first approach."),
            transcript_user("No, that's wrong; use the other approach."),
            transcript_assistant("Understood, switching to the other approach."),
        ],
    );
    let config_path = write_config_maybe_transcripts(
        Some(&root),
        Some(&transcripts),
        &disorder,
        &database_url,
        server.url(),
    );

    let runtime = Runtime::new(load_config(&config_path)).expect("runtime");
    let handle = runtime.start(Shutdown::default()).expect("start");
    assert!(matches!(
        handle.prepared().outcomes.as_slice(),
        [
            SourceOutcome::Applied { .. },
            SourceOutcome::Transcripts {
                files: 1,
                windows_retained: 1,
                windows_queued: 0,
                ..
            }
        ]
    ));
    // The transcript bank is served by the same worker supervisor.
    let metrics = handle.metrics();
    assert!(metrics.contains("example-docs"), "metrics: {metrics}");
    assert!(
        metrics.contains("example-transcripts"),
        "metrics: {metrics}"
    );
    handle.drain(Duration::from_secs(30)).expect("drain");

    let posts = transcript_bank_posts(&server);
    assert_eq!(posts, 1, "one window must reach the transcript bank");
    assert!(count_jobs(&mut client, "succeeded") >= 2);

    // A second pass after the ack must not re-retain the same window.
    run_and_drain(load_config(&config_path));
    assert_eq!(
        transcript_bank_posts(&server),
        posts,
        "acked watermark must suppress replay"
    );
}

#[test]
fn transcripts_only_project_ingests_without_docs_sources() {
    let Some((database_url, mut client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let transcripts = temp_dir("only-transcripts");
    let disorder = temp_dir("only-config");
    write_transcript(
        &transcripts,
        "session",
        &[
            transcript_user("No, that's wrong; use the other approach."),
            transcript_assistant("Understood, switching to the other approach."),
        ],
    );
    let config_path = write_config_maybe_transcripts(
        None,
        Some(&transcripts),
        &disorder,
        &database_url,
        server.url(),
    );

    let runtime = Runtime::new(load_config(&config_path)).expect("runtime");
    let handle = runtime.start(Shutdown::default()).expect("start");
    assert!(matches!(
        handle.prepared().outcomes.as_slice(),
        [SourceOutcome::Transcripts {
            files: 1,
            windows_retained: 1,
            ..
        }]
    ));
    assert_eq!(handle.bank_ids(), ["example-transcripts"]);
    handle.drain(Duration::from_secs(30)).expect("drain");
    assert_eq!(transcript_bank_posts(&server), 1);
    assert!(count_jobs(&mut client, "succeeded") >= 1);
}

#[test]
fn missing_transcript_root_is_skipped_without_tombstoning() {
    let Some((database_url, mut client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let transcripts = temp_dir("missing-transcripts");
    let disorder = temp_dir("missing-transcripts-config");
    write_transcript(
        &transcripts,
        "session",
        &[transcript_user("No, that's wrong; use the other approach.")],
    );
    let config_path = write_config_maybe_transcripts(
        None,
        Some(&transcripts),
        &disorder,
        &database_url,
        server.url(),
    );
    run_and_drain(load_config(&config_path));
    let posts = transcript_bank_posts(&server);
    assert_eq!(posts, 1);
    let active: i64 = client
        .query_one(
            "SELECT count(*) FROM engram_ingest.chunks WHERE state = 'active'",
            &[],
        )
        .expect("chunks")
        .get(0);
    assert_eq!(active, 1);

    std::fs::remove_dir_all(transcripts.path()).expect("remove transcript root");
    let runtime = Runtime::new(load_config(&config_path)).expect("runtime");
    let handle = runtime.start(Shutdown::default()).expect("start");
    assert!(matches!(
        handle.prepared().outcomes.as_slice(),
        [SourceOutcome::Skipped { .. }]
    ));
    handle.drain(Duration::from_secs(10)).expect("drain");
    assert_eq!(transcript_bank_posts(&server), posts, "no delete may fire");
    let active: i64 = client
        .query_one(
            "SELECT count(*) FROM engram_ingest.chunks WHERE state = 'active'",
            &[],
        )
        .expect("chunks")
        .get(0);
    assert_eq!(active, 1, "the manifest must survive a missing root");
}

#[test]
fn appended_transcript_messages_ingest_only_new_windows() {
    let Some((database_url, _client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let transcripts = temp_dir("append-transcripts");
    let disorder = temp_dir("append-config");
    write_transcript(
        &transcripts,
        "session",
        &[
            transcript_assistant("I will use the first approach."),
            transcript_user("No, that's wrong; use the other approach."),
        ],
    );
    let config_path = write_config_maybe_transcripts(
        None,
        Some(&transcripts),
        &disorder,
        &database_url,
        server.url(),
    );
    run_and_drain(load_config(&config_path));
    assert_eq!(transcript_bank_posts(&server), 1);

    write_transcript(
        &transcripts,
        "session",
        &[
            transcript_assistant("I will use the first approach."),
            transcript_user("No, that's wrong; use the other approach."),
            transcript_assistant("Understood, switching to the other approach."),
            transcript_user("Don't do that; always run the tests before committing."),
            transcript_assistant("Understood, tests first."),
        ],
    );
    run_and_drain(load_config(&config_path));
    assert_eq!(
        transcript_bank_posts(&server),
        2,
        "only the newly appended signal may be retained"
    );
}

#[test]
fn prefix_typo_does_not_mass_tombstone() {
    let Some((database_url, mut client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let transcripts = temp_dir("typo-transcripts");
    let disorder = temp_dir("typo-config");
    write_transcript(
        &transcripts,
        "session",
        &[transcript_user("No, that's wrong; use the other approach.")],
    );
    let config_path = write_config_maybe_transcripts(
        None,
        Some(&transcripts),
        &disorder,
        &database_url,
        server.url(),
    );
    run_and_drain(load_config(&config_path));
    let posts = transcript_bank_posts(&server);
    assert_eq!(posts, 1);
    let active: i64 = client
        .query_one(
            "SELECT count(*) FROM engram_ingest.chunks WHERE state = 'active'",
            &[],
        )
        .expect("chunks")
        .get(0);
    assert_eq!(active, 1);

    // Rewrite the config with a prefix that matches nothing: the root still
    // exists and discovery is complete, so the guard must fire instead of
    // tombstoning every active window.
    let typo_path = disorder.join("typo.toml");
    std::fs::write(
        &typo_path,
        format!(
            r#"
[defaults]
hindsight_url = "{}"
pg_dsn = "{}"
scan_interval_seconds = 1
concurrency = 1

[projects.example]
transcripts = true
transcript_bank = "example-transcripts"
workspace_prefixes = ["workspace-typo-"]

[projects.example.paths]
transcripts_dir = "{}"
"#,
            toml_escape(server.url()),
            toml_escape(&database_url),
            toml_escape(&transcripts.to_string_lossy())
        ),
    )
    .expect("typo config");

    let runtime = Runtime::new(load_config(&typo_path)).expect("runtime");
    let handle = runtime.start(Shutdown::default()).expect("start");
    assert!(matches!(
        handle.prepared().outcomes.as_slice(),
        [SourceOutcome::Guarded { .. }]
    ));
    handle.drain(Duration::from_secs(10)).expect("drain");
    assert_eq!(transcript_bank_posts(&server), posts, "no delete may fire");
    let active: i64 = client
        .query_one(
            "SELECT count(*) FROM engram_ingest.chunks WHERE state = 'active'",
            &[],
        )
        .expect("chunks")
        .get(0);
    assert_eq!(active, 1, "the guard must keep every window");

    // The explicit opt-in treats the empty discovery as a real deletion.
    let config = load_config(&typo_path).with_allow_empty_root(true);
    let handle = Runtime::new(config)
        .expect("runtime")
        .start(Shutdown::default())
        .expect("start");
    assert!(matches!(
        handle.prepared().outcomes.as_slice(),
        [SourceOutcome::Transcripts { .. }]
    ));
    handle.drain(Duration::from_secs(30)).expect("drain");
    let requests = server.requests();
    assert!(
        methods(&requests).iter().any(|method| *method == "DELETE"),
        "the opt-in must deliver the deletions: {requests:?}"
    );
    let active: i64 = client
        .query_one(
            "SELECT count(*) FROM engram_ingest.chunks WHERE state = 'active'",
            &[],
        )
        .expect("chunks")
        .get(0);
    assert_eq!(active, 0);
}

#[cfg(unix)]
#[test]
fn unreadable_transcript_root_is_skipped() {
    let Some((database_url, _client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let transcripts = temp_dir("unreadable-transcripts");
    let disorder = temp_dir("unreadable-config");
    write_transcript(
        &transcripts,
        "session",
        &[transcript_user("No, that's wrong; use the other approach.")],
    );
    let config_path = write_config_maybe_transcripts(
        None,
        Some(&transcripts),
        &disorder,
        &database_url,
        server.url(),
    );

    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(transcripts.path(), std::fs::Permissions::from_mode(0o000))
        .expect("restrict root");
    // A root user bypasses directory permissions; skip the assertion rather
    // than report a false failure.
    let restricted = std::fs::read_dir(transcripts.path()).is_err();
    let result = std::panic::catch_unwind(|| {
        let runtime = Runtime::new(load_config(&config_path)).expect("runtime");
        let handle = runtime.start(Shutdown::default()).expect("start");
        let skipped = matches!(
            handle.prepared().outcomes.as_slice(),
            [SourceOutcome::Skipped { reason, .. }] if reason.contains("aborted")
        );
        handle.drain(Duration::from_secs(10)).expect("drain");
        skipped
    });
    std::fs::set_permissions(transcripts.path(), std::fs::Permissions::from_mode(0o755))
        .expect("restore root");
    assert!(
        result.is_ok(),
        "runtime must not panic on an unreadable root"
    );
    if restricted {
        assert!(
            result.unwrap(),
            "an unreadable root must be reported as skipped, not fatal"
        );
    }
}

#[cfg(unix)]
#[test]
fn cli_once_fails_when_the_transcript_root_is_missing() {
    let Some((database_url, _client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let transcripts = temp_dir("cli-missing-transcripts");
    let disorder = temp_dir("cli-missing-config");
    write_transcript(
        &transcripts,
        "session",
        &[transcript_user("No, that's wrong; use the other approach.")],
    );
    let config_path = write_config_maybe_transcripts(
        None,
        Some(&transcripts),
        &disorder,
        &database_url,
        server.url(),
    );
    run_and_drain(load_config(&config_path));

    std::fs::remove_dir_all(transcripts.path()).expect("remove transcript root");
    let config = config_path.to_str().expect("config utf8");
    let (status, _stdout, stderr) = run_cli(
        &[
            "run",
            "--config",
            config,
            "--project",
            "example",
            "--once",
            "--drain-timeout",
            "30",
        ],
        Duration::from_secs(30),
    );
    assert!(
        !status.success(),
        "missing transcript root must fail --once"
    );
    assert!(stderr.contains("skipped"), "stderr: {stderr}");
}

#[cfg(unix)]
#[test]
fn cli_once_fails_when_a_transcript_file_is_skipped() {
    let Some((database_url, _client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let transcripts = temp_dir("cli-skipped-transcripts");
    let disorder = temp_dir("cli-skipped-config");
    write_transcript(
        &transcripts,
        "session",
        &[transcript_user("No, that's wrong; use the other approach.")],
    );
    // A second, unreadable transcript file: invalid UTF-8 is skipped per file,
    // which must fail --once instead of looking like a clean backfill.
    std::fs::write(
        transcripts
            .join("workspace-demo")
            .join("agent-transcripts")
            .join("corrupt.jsonl"),
        b"\xff\xfe not utf-8\n",
    )
    .expect("corrupt transcript");
    let config_path = write_config_maybe_transcripts(
        None,
        Some(&transcripts),
        &disorder,
        &database_url,
        server.url(),
    );

    let config = config_path.to_str().expect("config utf8");
    let (status, _stdout, stderr) = run_cli(
        &[
            "run",
            "--config",
            config,
            "--project",
            "example",
            "--once",
            "--drain-timeout",
            "30",
        ],
        Duration::from_secs(30),
    );
    assert!(
        !status.success(),
        "a skipped transcript file must fail --once, stderr: {stderr}"
    );
    assert!(
        stderr.contains("transcript file(s) skipped"),
        "stderr: {stderr}"
    );
    // The startup label names the skipped file.
    assert!(stderr.contains("corrupt.jsonl"), "stderr: {stderr}");
    // The readable file's window was still delivered.
    assert_eq!(transcript_bank_posts(&server), 1);
}

#[cfg(unix)]
#[test]
fn incomplete_discovery_fails_once_but_keeps_the_manifest() {
    let Some((database_url, mut client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let transcripts = temp_dir("incomplete-transcripts");
    let disorder = temp_dir("incomplete-config");
    write_transcript(
        &transcripts,
        "session",
        &[transcript_user("No, that's wrong; use the other approach.")],
    );
    // A nested transcript that is ingested normally first, then hidden by a
    // locked directory: the incomplete pass must not tombstone its active
    // chunk even though discovery can no longer see the file.
    let locked = transcripts
        .join("workspace-demo")
        .join("agent-transcripts")
        .join("locked");
    std::fs::create_dir_all(&locked).expect("locked dir");
    write_transcript(
        &transcripts,
        "locked/hidden",
        &[transcript_user(
            "Don't do that; always run the tests first.",
        )],
    );
    let config_path = write_config_maybe_transcripts(
        None,
        Some(&transcripts),
        &disorder,
        &database_url,
        server.url(),
    );
    run_and_drain(load_config(&config_path));
    let posts = transcript_bank_posts(&server);
    assert_eq!(posts, 2, "both windows must be delivered first");
    let deletes_before = transcript_bank_deletes(&server);
    let active: i64 = client
        .query_one(
            "SELECT count(*) FROM engram_ingest.chunks WHERE state = 'active'",
            &[],
        )
        .expect("chunks")
        .get(0);
    assert_eq!(active, 2);

    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
        .expect("lock directory");
    // A root user bypasses directory permissions; skip the assertions rather
    // than report a false failure.
    let restricted = std::fs::read_dir(&locked).is_err();
    let config = config_path.to_str().expect("config utf8");
    let (status, _stdout, stderr) = run_cli(
        &[
            "run",
            "--config",
            config,
            "--project",
            "example",
            "--once",
            "--drain-timeout",
            "30",
        ],
        Duration::from_secs(30),
    );
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755))
        .expect("unlock directory");
    if restricted {
        assert!(
            !status.success(),
            "an incomplete discovery must fail --once, stderr: {stderr}"
        );
        assert!(stderr.contains("discovery incomplete"), "stderr: {stderr}");
        // No tombstone may have fired for the unreadable subtree: the hidden
        // transcript's chunk stays active and no DELETE request is sent.
        let active: i64 = client
            .query_one(
                "SELECT count(*) FROM engram_ingest.chunks WHERE state = 'active'",
                &[],
            )
            .expect("chunks")
            .get(0);
        assert_eq!(active, 2, "the hidden window must survive the pass");
        let deletes_after = transcript_bank_deletes(&server);
        assert_eq!(
            deletes_after, deletes_before,
            "no delete may fire for the hidden transcript"
        );
        assert_eq!(
            transcript_bank_posts(&server),
            posts,
            "no retain may fire for the hidden transcript"
        );
    }
}

#[cfg(unix)]
fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_engram-ingest")
}

#[cfg(unix)]
#[test]
fn cli_once_fails_when_a_root_is_guarded_or_missing() {
    let Some((database_url, _client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let root = temp_dir("cli-guard-docs");
    let disorder = temp_dir("cli-guard-config");
    write_doc(&root, "a.md", "# A\n\nalpha content");
    let config_path = write_config(&root, &disorder, &database_url, server.url());
    run_and_drain(load_config(&config_path));

    let run_once = || {
        let config = config_path.to_str().expect("config utf8");
        run_cli(
            &[
                "run",
                "--config",
                config,
                "--project",
                "example",
                "--once",
                "--drain-timeout",
                "30",
            ],
            Duration::from_secs(30),
        )
    };

    std::fs::remove_file(root.join("a.md")).expect("empty root");
    let (status, _stdout, stderr) = run_once();
    assert!(!status.success(), "guarded root must fail --once");
    assert!(stderr.contains("guarded"));

    std::fs::remove_dir_all(root.path()).expect("missing root");
    let (status, _stdout, stderr) = run_once();
    assert!(!status.success(), "missing root must fail --once");
    assert!(stderr.contains("skipped"));
}

#[cfg(unix)]
struct ChildGuard(Option<std::process::Child>);

#[cfg(unix)]
impl ChildGuard {
    fn new(child: std::process::Child) -> Self {
        Self(Some(child))
    }

    fn child(&mut self) -> &mut std::process::Child {
        self.0.as_mut().expect("child")
    }

    fn disarm(mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.wait();
        }
    }
}

#[cfg(unix)]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(unix)]
fn wait_for_exit(child: &mut std::process::Child, timeout: Duration) -> std::process::ExitStatus {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("wait") {
            return status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("child did not exit within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Run the CLI with a parent-enforced deadline so a stalled child cannot hold
/// the harness database lock forever.
#[cfg(unix)]
fn run_cli(args: &[&str], timeout: Duration) -> (std::process::ExitStatus, String, String) {
    use std::io::Read as _;
    let child = std::process::Command::new(binary())
        .args(args)
        .env_remove("ENGRAM_PROJECTS_CONFIG")
        .env_remove("HINDSIGHT_URL")
        .env_remove("COCOINDEX_PG_URL")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn binary");
    let mut guard = ChildGuard::new(child);
    let status = wait_for_exit(guard.child(), timeout);
    let mut stdout = String::new();
    let mut stderr = String::new();
    if let Some(mut pipe) = guard.child().stdout.take() {
        let _ = pipe.read_to_string(&mut stdout);
    }
    if let Some(mut pipe) = guard.child().stderr.take() {
        let _ = pipe.read_to_string(&mut stderr);
    }
    guard.disarm();
    (status, stdout, stderr)
}

#[cfg(unix)]
#[test]
fn cli_once_ingests_and_exits_zero() {
    let Some((database_url, mut client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let root = temp_dir("cli-once-docs");
    let disorder = temp_dir("cli-once-config");
    write_doc(&root, "a.md", "# A\n\nalpha content");
    let config_path = write_config(&root, &disorder, &database_url, server.url());

    let config = config_path.to_str().expect("config utf8");
    let (status, _stdout, stderr) = run_cli(
        &[
            "run",
            "--config",
            config,
            "--project",
            "example",
            "--once",
            "--drain-timeout",
            "30",
        ],
        Duration::from_secs(30),
    );
    assert!(status.success(), "stderr: {stderr}");
    assert!(count_jobs(&mut client, "succeeded") >= 1);
    assert!(!server.requests().is_empty());
}

#[cfg(unix)]
#[test]
fn cli_resident_exits_zero_on_sigterm() {
    let Some((database_url, mut client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let root = temp_dir("cli-sigterm-docs");
    let disorder = temp_dir("cli-sigterm-config");
    write_doc(&root, "a.md", "# A\n\nalpha content");
    let config_path = write_config(&root, &disorder, &database_url, server.url());

    let child = std::process::Command::new(binary())
        .args([
            "run",
            "--config",
            config_path.to_str().expect("config utf8"),
            "--project",
            "example",
            "--scan-interval",
            "1",
        ])
        .env_remove("ENGRAM_PROJECTS_CONFIG")
        .env_remove("HINDSIGHT_URL")
        .env_remove("COCOINDEX_PG_URL")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn binary");
    let mut guard = ChildGuard::new(child);

    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while server.requests().is_empty() && std::time::Instant::now() < deadline {
        if guard.child().try_wait().expect("wait").is_some() {
            panic!("resident runtime exited before ingesting");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !server.requests().is_empty(),
        "runtime never called Hindsight"
    );

    let status = std::process::Command::new("kill")
        .args(["-TERM", &guard.child().id().to_string()])
        .status()
        .expect("send SIGTERM");
    assert!(status.success());
    let status = wait_for_exit(guard.child(), Duration::from_secs(30));
    guard.disarm();
    assert!(status.success(), "resident runtime failed on SIGTERM");
    let leased: i64 = client
        .query_one(
            "SELECT count(*) FROM engram_ingest.jobs WHERE state = 'leased'",
            &[],
        )
        .expect("leased count")
        .get(0);
    assert_eq!(leased, 0, "shutdown must drain leases");
}

#[test]
fn periodic_scan_prunes_expired_audit_events_and_still_scans() {
    let Some((database_url, mut client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let root = temp_dir("audit-retention-docs");
    let disorder = temp_dir("audit-retention-config");
    write_doc(&root, "a.md", "# A\n\nalpha content");
    let config_path = write_config(&root, &disorder, &database_url, server.url());
    let runtime = Runtime::new(load_config(&config_path)).expect("runtime");
    let report = runtime.prepare().expect("prepare");
    assert!(matches!(
        report.outcomes.as_slice(),
        [SourceOutcome::Applied { .. }]
    ));

    let source_id: i64 = client
        .query_one(
            "SELECT id FROM engram_ingest.sources WHERE project = 'example' AND tag = 'repo'",
            &[],
        )
        .expect("source")
        .get(0);
    let old_id = record_ingest_event(
        &mut client,
        source_id,
        &IngestEvent::rejected_pdf(
            "old.pdf",
            ContentHash::of(b"old"),
            3,
            "pdf_parse",
            "old failure",
        ),
        Utc::now() - LedgerDuration::days(120),
    )
    .expect("old event");

    let outcomes = runtime.scan_once().expect("periodic scan");
    assert!(matches!(
        outcomes.as_slice(),
        [SourceOutcome::Applied { .. }]
    ));
    let remaining: i64 = client
        .query_one(
            "SELECT count(*) FROM engram_ingest.ingest_events WHERE id = $1",
            &[&old_id],
        )
        .expect("count")
        .get(0);
    assert_eq!(remaining, 0, "the periodic scan must prune expired events");
}

struct AlwaysFailRunner {
    calls: AtomicU64,
}

impl GitRunner for AlwaysFailRunner {
    fn pull(
        &self,
        _root: &Path,
        _timeout: Duration,
        _shutdown: Option<&Shutdown>,
    ) -> Result<(), GitPullError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(GitPullError::Failed("simulated safe failure".to_string()))
    }
}

#[test]
fn a_failed_git_pull_does_not_block_startup_ingestion() {
    let Some((database_url, mut client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let root = temp_dir("git-sync-failure-docs");
    let disorder = temp_dir("git-sync-failure-config");
    write_doc(&root, "a.md", "# A\n\nalpha content");
    std::fs::create_dir_all(root.join(".git")).expect("fake git dir");
    let config_path = write_config(&root, &disorder, &database_url, server.url());
    let mut config = load_config(&config_path);
    let group = GitSyncGroup {
        project: "example".to_string(),
        interval: Duration::from_secs(3600),
        roots: vec![root.path().to_path_buf()],
    };
    config.git_sync = vec![group.clone()];
    config.git_sync_enabled = true;

    let runner = Arc::new(AlwaysFailRunner {
        calls: AtomicU64::new(0),
    });
    let runtime = Runtime::new(config)
        .expect("runtime")
        .with_git_sync(Arc::new(GitSync::with_runner(vec![group], runner.clone())));
    let report = runtime.prepare().expect("prepare");
    assert_eq!(runner.calls.load(Ordering::SeqCst), 1);
    assert!(matches!(
        report.outcomes.as_slice(),
        [SourceOutcome::Applied { .. }]
    ));
    let jobs: i64 = client
        .query_one(
            "SELECT count(*) FROM engram_ingest.jobs WHERE source_id = (
                SELECT id FROM engram_ingest.sources WHERE project = 'example' AND tag = 'repo'
             )",
            &[],
        )
        .expect("jobs")
        .get(0);
    assert!(
        jobs > 0,
        "the failed pull must not suppress the startup scan"
    );
}

struct MutatingRunner {
    calls: AtomicU64,
    doc: PathBuf,
}

impl GitRunner for MutatingRunner {
    fn pull(
        &self,
        _root: &Path,
        _timeout: Duration,
        _shutdown: Option<&Shutdown>,
    ) -> Result<(), GitPullError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            std::fs::remove_file(&self.doc).expect("transient delete");
            Err(GitPullError::TimedOut("simulated timeout".to_string()))
        } else {
            std::fs::write(&self.doc, "# A\n\nalpha content").expect("restore");
            Ok(())
        }
    }
}

#[test]
fn a_scan_overlapping_a_pull_defers_without_tombstoning() {
    let Some((database_url, mut client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let root = temp_dir("git-sync-race-docs");
    let disorder = temp_dir("git-sync-race-config");
    write_doc(&root, "a.md", "# A\n\nalpha content");
    std::fs::create_dir_all(root.join(".git")).expect("fake git dir");
    let config_path = write_config(&root, &disorder, &database_url, server.url());
    let mut config = load_config(&config_path);
    let group = GitSyncGroup {
        project: "example".to_string(),
        interval: Duration::from_secs(3600),
        roots: vec![root.path().to_path_buf()],
    };
    config.git_sync = vec![group.clone()];
    config.git_sync_enabled = true;

    let sync = Arc::new(GitSync::with_runner(
        vec![group],
        Arc::new(MutatingRunner {
            calls: AtomicU64::new(0),
            doc: root.join("a.md"),
        }),
    ));
    let runtime = Runtime::new(config)
        .expect("runtime")
        .with_git_sync(Arc::clone(&sync));

    let outcomes = runtime.scan_once().expect("seed scan");
    assert!(matches!(
        outcomes.as_slice(),
        [SourceOutcome::Applied { .. }]
    ));
    let active_documents: i64 = client
        .query_one(
            "SELECT count(*) FROM engram_ingest.documents WHERE state = 'active'",
            &[],
        )
        .expect("active documents")
        .get(0);
    assert_eq!(active_documents, 1, "the seed scan must retain a.md");

    let outcomes = sync.sync_group(0, None);
    assert!(
        outcomes[0].error.is_some(),
        "first pull simulates a timeout"
    );
    let outcomes = runtime.scan_once().expect("scan");
    assert!(matches!(
        outcomes.as_slice(),
        [SourceOutcome::Deferred { .. }]
    ));
    let tombstones: i64 = client
        .query_one("SELECT count(*) FROM engram_ingest.tombstones", &[])
        .expect("tombstones")
        .get(0);
    assert_eq!(tombstones, 0, "a racing pull must not tombstone documents");
    let still_active: i64 = client
        .query_one(
            "SELECT count(*) FROM engram_ingest.documents WHERE state = 'active'",
            &[],
        )
        .expect("active documents")
        .get(0);
    assert_eq!(
        still_active, 1,
        "the deferred scan must not delete the document"
    );

    let outcomes = sync.sync_group(0, None);
    assert!(outcomes[0].error.is_none(), "second pull restores the file");
    let outcomes = runtime.scan_once().expect("recovery scan");
    assert!(matches!(
        outcomes.as_slice(),
        [SourceOutcome::Applied { .. }]
    ));
}

#[test]
fn cli_prune_audit_enforces_the_retention_window() {
    let Some((database_url, mut client)) = setup() else {
        return;
    };
    let server = TestServer::start(200, Duration::ZERO);
    let root = temp_dir("prune-audit-docs");
    let disorder = temp_dir("prune-audit-config");
    write_doc(&root, "a.md", "# A\n\nalpha content");
    let config_path = write_config(&root, &disorder, &database_url, server.url());
    Runtime::new(load_config(&config_path))
        .expect("runtime")
        .prepare()
        .expect("prepare");
    let source_id: i64 = client
        .query_one(
            "SELECT id FROM engram_ingest.sources WHERE project = 'example' AND tag = 'repo'",
            &[],
        )
        .expect("source")
        .get(0);
    let old_id = record_ingest_event(
        &mut client,
        source_id,
        &IngestEvent::rejected_pdf(
            "old.pdf",
            ContentHash::of(b"old"),
            3,
            "pdf_parse",
            "old failure",
        ),
        Utc::now() - LedgerDuration::days(120),
    )
    .expect("old event");
    let recent_id = record_ingest_event(
        &mut client,
        source_id,
        &IngestEvent::rejected_pdf(
            "recent.pdf",
            ContentHash::of(b"recent"),
            6,
            "pdf_parse",
            "recent failure",
        ),
        Utc::now(),
    )
    .expect("recent event");

    let output = std::process::Command::new(binary())
        .args([
            "prune-audit",
            "--database-url",
            &database_url,
            "--older-than-days",
            "90",
        ])
        .output()
        .expect("run prune-audit");
    assert!(
        output.status.success(),
        "prune-audit failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let remaining: Vec<i64> = client
        .query(
            "SELECT id FROM engram_ingest.ingest_events ORDER BY id",
            &[],
        )
        .expect("remaining")
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(remaining, vec![recent_id]);
    assert!(!remaining.contains(&old_id));
}

#[test]
fn cli_prune_audit_rejects_a_zero_window() {
    let Some((database_url, _client)) = setup() else {
        return;
    };
    let output = std::process::Command::new(binary())
        .args([
            "prune-audit",
            "--database-url",
            &database_url,
            "--older-than-days",
            "0",
        ])
        .output()
        .expect("run prune-audit");
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("at least 1"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

// --- Issue runtime wiring (issue #273) -------------------------------------

use std::collections::BTreeMap;
use std::sync::Mutex;

use engram_ingest::{HttpResponse, HttpTransport, PollError};
use serde_json::Value;

#[derive(Default)]
struct IssueRoutes {
    issue_items: Vec<Value>,
    pull_items: Vec<Value>,
    etag: String,
    fail_fragment: Option<String>,
    requests: Mutex<Vec<String>>,
}

impl IssueRoutes {
    fn with_items(issue_items: Vec<Value>, pull_items: Vec<Value>) -> Self {
        Self {
            issue_items,
            pull_items,
            etag: "\"issue-v1\"".to_string(),
            fail_fragment: None,
            requests: Mutex::new(Vec::new()),
        }
    }

    fn with_etag(mut self, etag: &str) -> Self {
        self.etag = etag.to_string();
        self
    }

    fn failing(mut self, fragment: &str) -> Self {
        self.fail_fragment = Some(fragment.to_string());
        self
    }

    fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn request_urls(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    fn comment_request_count(&self) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|url| url.contains("/comments"))
            .count()
    }
}

impl HttpTransport for IssueRoutes {
    fn get(&self, url: &str, headers: &[(&str, String)]) -> Result<HttpResponse, PollError> {
        self.requests.lock().unwrap().push(url.to_string());
        if self
            .fail_fragment
            .as_deref()
            .is_some_and(|fragment| url.contains(fragment))
        {
            return Ok(HttpResponse {
                status: 500,
                headers: BTreeMap::new(),
                body: b"provider failure".to_vec(),
            });
        }
        let comment_url = url.contains("/comments");
        let path = url.split('?').next().unwrap_or(url);
        let number = if comment_url {
            path.rsplit('/').nth(1)
        } else {
            path.rsplit('/').next()
        }
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
        let expected_etag = if comment_url {
            format!("\"comments-{number}\"")
        } else {
            self.etag.clone()
        };
        if headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("if-none-match") && value == &expected_etag
        }) {
            return Ok(HttpResponse {
                status: 304,
                headers: BTreeMap::new(),
                body: Vec::new(),
            });
        }
        if comment_url {
            let body = if self
                .issue_items
                .iter()
                .chain(self.pull_items.iter())
                .any(|item| item.get("number").and_then(Value::as_u64) == Some(number))
            {
                vec![serde_json::json!({
                    "id": number * 10,
                    "body": "A long enough human comment.",
                    "author_association": "MEMBER",
                    "user": {"login": "alice"}
                })]
            } else {
                Vec::new()
            };
            let mut response_headers = BTreeMap::new();
            response_headers.insert("etag".to_string(), format!("\"comments-{number}\""));
            return Ok(HttpResponse {
                status: 200,
                headers: response_headers,
                body: serde_json::to_vec(&body).unwrap(),
            });
        }
        if !url.contains("/issues?") && !url.contains("/pulls?") {
            let items = if url.contains("/pulls/") {
                &self.pull_items
            } else if url.contains("/issues/") {
                &self.issue_items
            } else {
                return Err(PollError::Invalid(format!("unexpected URL {url}")));
            };
            let item = items
                .iter()
                .find(|item| item.get("number").and_then(Value::as_u64) == Some(number))
                .cloned()
                .ok_or_else(|| PollError::Invalid(format!("no item for {url}")))?;
            return Ok(HttpResponse {
                status: 200,
                headers: BTreeMap::new(),
                body: serde_json::to_vec(&item).unwrap(),
            });
        }
        let (items, etag) = if url.contains("/pulls?") {
            (&self.pull_items, None)
        } else if url.contains("/issues?") {
            (&self.issue_items, Some(self.etag.clone()))
        } else {
            return Err(PollError::Invalid(format!("unexpected URL {url}")));
        };
        let mut response_headers = BTreeMap::new();
        if let Some(etag) = etag {
            response_headers.insert("etag".to_string(), etag);
        }
        Ok(HttpResponse {
            status: 200,
            headers: response_headers,
            body: serde_json::to_vec(items).unwrap(),
        })
    }

    fn post_json(
        &self,
        _url: &str,
        _headers: &[(&str, String)],
        _body: &Value,
    ) -> Result<HttpResponse, PollError> {
        Err(PollError::Invalid("unexpected POST".into()))
    }
}

fn github_issue(number: u64) -> Value {
    serde_json::json!({
        "number": number,
        "title": format!("Issue {number}"),
        "body": "A sufficiently long issue body for parity.",
        "state": "open",
        "labels": [],
        "user": {"login": "alice"},
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-02T00:00:00Z",
        "comments": 0
    })
}

fn github_issue_with_comments(number: u64) -> Value {
    let mut item = github_issue(number);
    item["comments"] = serde_json::json!(1);
    item
}

fn write_issue_config(disorder: &Path, database_url: &str, hindsight_url: &str) -> PathBuf {
    let path = disorder.join("projects.toml");
    let body = format!(
        r#"
[defaults]
hindsight_url = "{}"
pg_dsn = "{}"
scan_interval_seconds = 1
concurrency = 1

[projects.example]
issues_bank = "example-issues"

[[projects.example.issue_sources]]
provider = "github"
repos = ["org/repo"]
item_kinds = ["issue"]
"#,
        toml_escape(hindsight_url),
        toml_escape(database_url)
    );
    std::fs::write(&path, body).expect("config");
    path
}

#[test]
fn runtime_polls_issue_streams_with_dedup_and_replay() {
    let Some((url, mut client)) = setup() else {
        eprintln!("ENGRAM_INGEST_TEST_DATABASE_URL is not set; skipping Postgres harness");
        return;
    };
    let disorder = temp_dir("issues");
    let (sink_url, _sink_log) = support::one_shot(200, "{}");
    let path = write_issue_config(disorder.path(), &url, &sink_url);
    let mut config = load_config(&path);
    config.issue_credentials.github_token = Some("token".to_string());
    let routes = Arc::new(IssueRoutes::with_items(vec![github_issue(1)], Vec::new()));

    let report = Runtime::new(config.clone())
        .expect("runtime")
        .with_issue_transport(routes.clone())
        .prepare()
        .expect("prepare");
    assert!(
        report.issue_failures.is_empty(),
        "{:?}",
        report.issue_failures
    );
    assert_eq!(count_jobs(&mut client, "pending"), 1);

    let cursor = client
        .query_one(
            "SELECT status, item_count FROM engram_ingest.issue_cursors",
            &[],
        )
        .expect("cursor");
    assert_eq!(cursor.get::<_, String>(0), "ok");
    assert_eq!(cursor.get::<_, i32>(1), 1);

    // A matching ETag is a 304: no new jobs and the source is not re-applied.
    client
        .execute(
            "UPDATE engram_ingest.issue_cursors
                SET last_full_scan_at = now() - interval '2 days'",
            &[],
        )
        .expect("force full");
    let report = Runtime::new(config)
        .expect("runtime")
        .with_issue_transport(routes.clone())
        .prepare()
        .expect("prepare");
    assert!(report.issue_failures.is_empty());
    assert_eq!(count_jobs(&mut client, "pending"), 1);
    let cursor_status: String = client
        .query_one("SELECT status FROM engram_ingest.issue_cursors", &[])
        .expect("cursor")
        .get(0);
    assert_eq!(cursor_status, "not_modified");
    assert!(routes.request_count() >= 2);
}

#[test]
fn runtime_reports_a_missing_issue_credential_instead_of_polling() {
    let Some((url, mut client)) = setup() else {
        eprintln!("ENGRAM_INGEST_TEST_DATABASE_URL is not set; skipping Postgres harness");
        return;
    };
    let disorder = temp_dir("issues-no-token");
    let (sink_url, _sink_log) = support::one_shot(200, "{}");
    let path = write_issue_config(disorder.path(), &url, &sink_url);
    let config = load_config(&path);
    let routes = Arc::new(IssueRoutes::with_items(vec![github_issue(1)], Vec::new()));

    let report = Runtime::new(config)
        .expect("runtime")
        .with_issue_transport(routes.clone())
        .prepare()
        .expect("prepare");
    assert_eq!(report.issue_failures.len(), 1);
    assert!(report.issue_failures[0].contains("GITHUB_TOKEN"));
    assert_eq!(routes.request_count(), 0);
    assert_eq!(count_jobs(&mut client, "pending"), 0);
}

fn write_issue_isolation_config(
    disorder: &Path,
    database_url: &str,
    hindsight_url: &str,
    extra: &str,
) -> PathBuf {
    let path = disorder.join("projects.toml");
    let body = format!(
        r#"
[defaults]
hindsight_url = "{}"
pg_dsn = "{}"
scan_interval_seconds = 1
concurrency = 1

[projects.example]
issues_bank = "example-issues"

{extra}
"#,
        toml_escape(hindsight_url),
        toml_escape(database_url)
    );
    std::fs::write(&path, body).expect("config");
    path
}

#[test]
fn one_failed_issue_stream_does_not_block_the_healthy_stream() {
    let Some((url, mut client)) = setup() else {
        eprintln!("ENGRAM_INGEST_TEST_DATABASE_URL is not set; skipping Postgres harness");
        return;
    };
    let disorder = temp_dir("issue-isolation");
    let (sink_url, _sink_log) = support::one_shot(200, "{}");
    let path = write_issue_isolation_config(
        disorder.path(),
        &url,
        &sink_url,
        r#"[[projects.example.issue_sources]]
provider = "github"
repos = ["org/bad", "org/good"]
item_kinds = ["issue"]
"#,
    );
    let mut config = load_config(&path);
    config.issue_credentials.github_token = Some("token".to_string());
    let routes =
        Arc::new(IssueRoutes::with_items(vec![github_issue(1)], Vec::new()).failing("org/bad"));

    let report = Runtime::new(config)
        .expect("runtime")
        .with_issue_transport(routes)
        .prepare()
        .expect("prepare");
    assert_eq!(
        report.issue_failures.len(),
        1,
        "{:?}",
        report.issue_failures
    );
    assert!(
        report.issue_failures[0].contains("provider failure"),
        "{:?}",
        report.issue_failures
    );
    assert_eq!(count_jobs(&mut client, "pending"), 1);
    let sources: i64 = client
        .query_one(
            "SELECT count(*) FROM engram_ingest.sources WHERE source_kind = 'github_issue'",
            &[],
        )
        .expect("sources")
        .get(0);
    assert_eq!(sources, 2, "the failed stream must still be registered");
    let error_cursors: i64 = client
        .query_one(
            "SELECT count(*) FROM engram_ingest.issue_cursors WHERE status = 'error'",
            &[],
        )
        .expect("cursors")
        .get(0);
    assert_eq!(error_cursors, 1);
}

#[test]
fn an_unreadable_jira_query_file_fails_only_that_stream() {
    let Some((url, mut client)) = setup() else {
        eprintln!("ENGRAM_INGEST_TEST_DATABASE_URL is not set; skipping Postgres harness");
        return;
    };
    let disorder = temp_dir("jira-missing-file");
    let (sink_url, _sink_log) = support::one_shot(200, "{}");
    let path = write_issue_isolation_config(
        disorder.path(),
        &url,
        &sink_url,
        r#"[[projects.example.issue_sources]]
provider = "jira"
server = "https://jira.example"
email = "ops@example"
jql_file = "missing-keys.txt"

[[projects.example.issue_sources]]
provider = "github"
repos = ["org/good"]
item_kinds = ["issue"]
"#,
    );
    let mut config = load_config(&path);
    config.issue_credentials.github_token = Some("token".to_string());
    config.issue_credentials.jira_token = Some("jira-token".to_string());
    let routes = Arc::new(IssueRoutes::with_items(vec![github_issue(1)], Vec::new()));

    let report = Runtime::new(config)
        .expect("runtime")
        .with_issue_transport(routes)
        .prepare()
        .expect("prepare");
    assert_eq!(
        report.issue_failures.len(),
        1,
        "{:?}",
        report.issue_failures
    );
    assert!(report.issue_failures[0].contains("cannot read Jira query file"));
    assert_eq!(count_jobs(&mut client, "pending"), 1);
}

#[test]
fn cross_service_repo_short_name_collision_is_rejected() {
    let Some((_url, mut client)) = setup() else {
        eprintln!("ENGRAM_INGEST_TEST_DATABASE_URL is not set; skipping Postgres harness");
        return;
    };
    let first = IssueStream::github(
        "first",
        "shared-issues",
        "alpha/widget",
        GitHubKind::Issue,
        None,
        100,
    );
    upsert_issue_source(&mut client, &first.source_record(), first.repo.as_deref())
        .expect("first source");

    let colliding = IssueStream::github(
        "second",
        "shared-issues",
        "beta/widget",
        GitHubKind::Issue,
        None,
        100,
    );
    let error = upsert_issue_source(
        &mut client,
        &colliding.source_record(),
        colliding.repo.as_deref(),
    )
    .expect_err("collision must be rejected across projects");
    assert!(error.to_string().contains("collide"), "{error}");

    let same_repo = IssueStream::github(
        "third",
        "shared-issues",
        "alpha/widget",
        GitHubKind::Issue,
        None,
        100,
    );
    upsert_issue_source(
        &mut client,
        &same_repo.source_record(),
        same_repo.repo.as_deref(),
    )
    .expect("same repo may share a bank");
}

#[test]
fn cancelled_poll_does_not_apply_or_advance_the_cursor() {
    let Some((_url, mut client)) = setup() else {
        eprintln!("ENGRAM_INGEST_TEST_DATABASE_URL is not set; skipping Postgres harness");
        return;
    };
    let stream = IssueStream::github(
        "example",
        "example-issues",
        "org/repo",
        GitHubKind::Issue,
        None,
        100,
    );
    let source_id =
        upsert_issue_source(&mut client, &stream.source_record(), stream.repo.as_deref())
            .expect("source");
    let seeded = Arc::new(IssueRoutes::with_items(vec![github_issue(1)], Vec::new()));
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        seeded.as_ref(),
        "token",
        Utc::now(),
    )
    .expect("seed ingest");
    client
        .execute(
            "UPDATE engram_ingest.issue_cursors
                SET last_full_scan_at = now() - interval '2 days'",
            &[],
        )
        .expect("force full");
    let cursor_before: String = client
        .query_one(
            "SELECT row_to_json(c)::text FROM engram_ingest.issue_cursors c WHERE source_id = $1",
            &[&source_id],
        )
        .expect("cursor")
        .get(0);
    let jobs_before = count_jobs(&mut client, "pending");

    // The empty page is the dangerous snapshot shape: if it reached apply it
    // would plan deletes for every active document. The final dispatch check
    // must stop it after the response.
    // A different ETag forces a 200 empty snapshot instead of a 304, so the
    // cancellation lands on the pre-apply guard rather than the poll boundary.
    let calls = Arc::new(AtomicUsize::new(0));
    let transport = IssueRoutes::with_items(Vec::new(), Vec::new()).with_etag("\"issue-v2\"");
    let counter = Arc::clone(&calls);
    let error = ingest_issue_stream_with_cancel(
        &mut client,
        source_id,
        &stream,
        &transport,
        "token",
        Utc::now(),
        &|| counter.fetch_add(1, Ordering::SeqCst) >= 4,
    )
    .expect_err("cancelled poll");
    assert!(matches!(error, IssueIngestError::Cancelled), "{error}");
    let cursor_after: String = client
        .query_one(
            "SELECT row_to_json(c)::text FROM engram_ingest.issue_cursors c WHERE source_id = $1",
            &[&source_id],
        )
        .expect("cursor")
        .get(0);
    assert_eq!(cursor_before, cursor_after);
    assert_eq!(count_jobs(&mut client, "pending"), jobs_before);
    let tombstones: i64 = client
        .query_one("SELECT count(*) FROM engram_ingest.tombstones", &[])
        .expect("tombstones")
        .get(0);
    assert_eq!(tombstones, 0);

    // The next non-cancelled start replays the stream and converges without
    // creating new work for unchanged content.
    let replay =
        IssueRoutes::with_items(vec![github_issue(1)], Vec::new()).with_etag("\"issue-v3\"");
    let outcome = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &replay,
        "token",
        Utc::now(),
    )
    .expect("replay");
    assert!(matches!(
        outcome,
        engram_ingest::IssueIngestOutcome::Applied { .. }
    ));
    assert_eq!(count_jobs(&mut client, "pending"), jobs_before);
}

struct CancelOnRequest {
    inner: Arc<IssueRoutes>,
    shutdown: Shutdown,
}

impl engram_ingest::HttpTransport for CancelOnRequest {
    fn get(
        &self,
        url: &str,
        headers: &[(&str, String)],
    ) -> Result<engram_ingest::HttpResponse, engram_ingest::PollError> {
        let response = self.inner.get(url, headers);
        self.shutdown.cancel();
        response
    }

    fn post_json(
        &self,
        url: &str,
        headers: &[(&str, String)],
        body: &serde_json::Value,
    ) -> Result<engram_ingest::HttpResponse, engram_ingest::PollError> {
        self.inner.post_json(url, headers, body)
    }
}

#[test]
fn runtime_start_cancels_mid_poll_and_skips_remaining_streams() {
    let Some((url, mut client)) = setup() else {
        eprintln!("ENGRAM_INGEST_TEST_DATABASE_URL is not set; skipping Postgres harness");
        return;
    };
    let disorder = temp_dir("runtime-cancel");
    let (sink_url, _sink_log) = support::one_shot(200, "{}");
    let path = write_issue_isolation_config(
        disorder.path(),
        &url,
        &sink_url,
        r#"[[projects.example.issue_sources]]
provider = "github"
repos = ["org/one", "org/two"]
item_kinds = ["issue"]
"#,
    );
    let mut config = load_config(&path);
    config.issue_credentials.github_token = Some("token".to_string());
    let shutdown = Shutdown::default();
    let routes = Arc::new(IssueRoutes::with_items(vec![github_issue(1)], Vec::new()));
    let transport = CancelOnRequest {
        inner: routes,
        shutdown: shutdown.clone(),
    };
    let result = Runtime::new(config)
        .expect("runtime")
        .with_issue_transport(Arc::new(transport))
        .start(shutdown);
    let Err(error) = result else {
        panic!("expected cancellation");
    };
    assert!(matches!(error, RuntimeError::Cancelled), "{error}");
    let sources: i64 = client
        .query_one("SELECT count(*) FROM engram_ingest.sources", &[])
        .expect("sources")
        .get(0);
    assert_eq!(sources, 1, "only the first stream was attempted");
    assert_eq!(count_jobs(&mut client, "pending"), 0);
    let cursors: i64 = client
        .query_one("SELECT count(*) FROM engram_ingest.issue_cursors", &[])
        .expect("cursors")
        .get(0);
    assert_eq!(cursors, 0);
}

#[test]
fn two_consecutive_passes_leave_documents_unchanged_under_all_304() {
    let Some((url, mut client)) = setup() else {
        eprintln!("ENGRAM_INGEST_TEST_DATABASE_URL is not set; skipping Postgres harness");
        return;
    };
    let disorder = temp_dir("all-304");
    let (sink_url, _sink_log) = support::one_shot(200, "{}");
    let path = write_issue_config(disorder.path(), &url, &sink_url);
    let mut config = load_config(&path);
    config.issue_credentials.github_token = Some("token".to_string());
    let routes = Arc::new(IssueRoutes::with_items(vec![github_issue(1)], Vec::new()));

    Runtime::new(config.clone())
        .expect("runtime")
        .with_issue_transport(routes.clone())
        .prepare()
        .expect("first prepare");
    let jobs = count_jobs(&mut client, "pending");
    let documents: i64 = client
        .query_one("SELECT count(*) FROM engram_ingest.documents", &[])
        .expect("documents")
        .get(0);
    assert!(jobs > 0);

    client
        .execute(
            "UPDATE engram_ingest.issue_cursors
                SET last_full_scan_at = now() - interval '2 days'",
            &[],
        )
        .expect("force full");
    let report = Runtime::new(config)
        .expect("runtime")
        .with_issue_transport(routes.clone())
        .prepare()
        .expect("second prepare");
    assert!(
        report.issue_failures.is_empty(),
        "{:?}",
        report.issue_failures
    );
    assert_eq!(count_jobs(&mut client, "pending"), jobs);
    let documents_after: i64 = client
        .query_one("SELECT count(*) FROM engram_ingest.documents", &[])
        .expect("documents")
        .get(0);
    assert_eq!(documents_after, documents);
    let status: String = client
        .query_one("SELECT status FROM engram_ingest.issue_cursors", &[])
        .expect("cursor")
        .get(0);
    assert_eq!(status, "not_modified");
    let tombstones: i64 = client
        .query_one("SELECT count(*) FROM engram_ingest.tombstones", &[])
        .expect("tombstones")
        .get(0);
    assert_eq!(tombstones, 0);
}

#[test]
fn revalidation_sweep_runs_during_full_passes() {
    let Some((url, mut client)) = setup() else {
        eprintln!("ENGRAM_INGEST_TEST_DATABASE_URL is not set; skipping Postgres harness");
        return;
    };
    let disorder = temp_dir("comment-sweep");
    let (sink_url, _sink_log) = support::one_shot(200, "{}");
    let path = write_issue_config(disorder.path(), &url, &sink_url);
    let mut config = load_config(&path);
    config.issue_credentials.github_token = Some("token".to_string());
    config.comment_revalidate_interval = Duration::from_secs(900);
    let routes = Arc::new(IssueRoutes::with_items(
        vec![github_issue_with_comments(1)],
        Vec::new(),
    ));

    Runtime::new(config.clone())
        .expect("runtime")
        .with_issue_transport(routes.clone())
        .prepare()
        .expect("seed prepare");
    assert!(routes.comment_request_count() >= 1);
    let jobs = count_jobs(&mut client, "pending");

    // Age the sweep clock so the next otherwise-idle pass is due.
    client
        .execute(
            "UPDATE engram_ingest.issue_cursors
                SET last_comment_sweep_at = now() - interval '1 hour'",
            &[],
        )
        .expect("age sweep clock");
    let routes = Arc::new(IssueRoutes::with_items(
        vec![github_issue_with_comments(1)],
        Vec::new(),
    ));
    client
        .execute(
            "UPDATE engram_ingest.issue_cursors
                SET last_full_scan_at = now() - interval '2 days'",
            &[],
        )
        .expect("force full");
    let report = Runtime::new(config)
        .expect("runtime")
        .with_issue_transport(routes.clone())
        .prepare()
        .expect("sweep prepare");
    assert!(
        report.issue_failures.is_empty(),
        "{:?}",
        report.issue_failures
    );
    assert!(
        routes.comment_request_count() >= 1,
        "sweep must replay stored comment pages"
    );
    assert_eq!(count_jobs(&mut client, "pending"), jobs);
    let swept: bool = client
        .query_one(
            "SELECT last_comment_sweep_at > now() - interval '5 minutes'
               FROM engram_ingest.issue_cursors",
            &[],
        )
        .expect("sweep clock")
        .get(0);
    assert!(swept, "sweep clock must advance after a completed sweep");
    let status: String = client
        .query_one("SELECT status FROM engram_ingest.issue_cursors", &[])
        .expect("cursor")
        .get(0);
    assert_eq!(status, "not_modified");
}

#[test]
fn idle_delta_pass_applies_nothing_and_preserves_item_count() {
    let Some((url, mut client)) = setup() else {
        eprintln!("ENGRAM_INGEST_TEST_DATABASE_URL is not set; skipping Postgres harness");
        return;
    };
    let disorder = temp_dir("issues-idle-delta");
    let (sink_url, _sink_log) = support::one_shot(200, "{}");
    let path = write_issue_config(disorder.path(), &url, &sink_url);
    let mut config = load_config(&path);
    config.issue_credentials.github_token = Some("token".to_string());
    let seeded = Arc::new(IssueRoutes::with_items(vec![github_issue(1)], Vec::new()));
    Runtime::new(config.clone())
        .expect("runtime")
        .with_issue_transport(seeded)
        .prepare()
        .expect("seed prepare");
    let jobs = count_jobs(&mut client, "pending");

    let idle = Arc::new(IssueRoutes::with_items(Vec::new(), Vec::new()));
    let report = Runtime::new(config)
        .expect("runtime")
        .with_issue_transport(idle.clone())
        .prepare()
        .expect("idle prepare");
    assert!(
        report.issue_failures.is_empty(),
        "{:?}",
        report.issue_failures
    );
    assert_eq!(count_jobs(&mut client, "pending"), jobs);
    let cursor = client
        .query_one(
            "SELECT poll_mode, item_count, last_delta_item_count
               FROM engram_ingest.issue_cursors",
            &[],
        )
        .expect("cursor");
    assert_eq!(cursor.get::<_, String>(0), "delta");
    assert_eq!(cursor.get::<_, i32>(1), 1);
    assert_eq!(cursor.get::<_, i32>(2), 0);
    assert!(idle
        .request_urls()
        .iter()
        .any(|url| url.contains("sort=updated") && url.contains("since=")));
}

#[test]
fn periodic_full_pass_tombstones_a_removed_issue() {
    let Some((url, mut client)) = setup() else {
        eprintln!("ENGRAM_INGEST_TEST_DATABASE_URL is not set; skipping Postgres harness");
        return;
    };
    let disorder = temp_dir("issues-periodic-full");
    let (sink_url, _sink_log) = support::one_shot(200, "{}");
    let path = write_issue_config(disorder.path(), &url, &sink_url);
    let mut config = load_config(&path);
    config.issue_credentials.github_token = Some("token".to_string());
    let seeded = Arc::new(IssueRoutes::with_items(vec![github_issue(1)], Vec::new()));
    Runtime::new(config.clone())
        .expect("runtime")
        .with_issue_transport(seeded)
        .prepare()
        .expect("seed prepare");
    client
        .execute(
            "UPDATE engram_ingest.issue_cursors
                SET last_full_scan_at = now() - interval '2 days'",
            &[],
        )
        .expect("force full");
    let empty = Arc::new(IssueRoutes::with_items(Vec::new(), Vec::new()).with_etag("\"issue-v2\""));
    let report = Runtime::new(config)
        .expect("runtime")
        .with_issue_transport(empty)
        .prepare()
        .expect("full prepare");
    assert!(
        report.issue_failures.is_empty(),
        "{:?}",
        report.issue_failures
    );
    let deletes: i64 = client
        .query_one(
            "SELECT count(*) FROM engram_ingest.jobs
              WHERE kind = 'delete' AND hindsight_document_id = 'repo-issue-1'",
            &[],
        )
        .expect("delete job")
        .get(0);
    assert_eq!(deletes, 1);
    let reason: String = client
        .query_one(
            "SELECT reason FROM engram_ingest.tombstones
              WHERE hindsight_document_id = 'repo-issue-1'",
            &[],
        )
        .expect("tombstone")
        .get(0);
    assert_eq!(reason, "issue_removed");
}

#[test]
fn revalidation_sweep_runs_in_delta_mode() {
    let Some((url, mut client)) = setup() else {
        eprintln!("ENGRAM_INGEST_TEST_DATABASE_URL is not set; skipping Postgres harness");
        return;
    };
    let disorder = temp_dir("issues-delta-sweep");
    let (sink_url, _sink_log) = support::one_shot(200, "{}");
    let path = write_issue_config(disorder.path(), &url, &sink_url);
    let mut config = load_config(&path);
    config.issue_credentials.github_token = Some("token".to_string());
    config.comment_revalidate_interval = Duration::from_secs(900);
    let seeded = Arc::new(IssueRoutes::with_items(
        vec![github_issue_with_comments(1)],
        Vec::new(),
    ));
    Runtime::new(config.clone())
        .expect("runtime")
        .with_issue_transport(seeded)
        .prepare()
        .expect("seed prepare");
    client
        .execute(
            "UPDATE engram_ingest.issue_cursors
                SET last_comment_sweep_at = now() - interval '1 hour'",
            &[],
        )
        .expect("age sweep clock");

    // No forced full: the next pass is a delta. The sweep must still run.
    let delta = Arc::new(IssueRoutes::with_items(Vec::new(), Vec::new()));
    let report = Runtime::new(config)
        .expect("runtime")
        .with_issue_transport(delta.clone())
        .prepare()
        .expect("delta prepare");
    assert!(
        report.issue_failures.is_empty(),
        "{:?}",
        report.issue_failures
    );
    let mode: String = client
        .query_one("SELECT poll_mode FROM engram_ingest.issue_cursors", &[])
        .expect("cursor")
        .get(0);
    assert_eq!(mode, "delta");
    assert!(
        delta.comment_request_count() >= 1,
        "the sweep must replay stored comment pages in delta mode"
    );
    let swept: bool = client
        .query_one(
            "SELECT last_comment_sweep_at > now() - interval '5 minutes'
               FROM engram_ingest.issue_cursors",
            &[],
        )
        .expect("sweep clock")
        .get(0);
    assert!(swept);
}
