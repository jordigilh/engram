//! Packaged-binary PDF smoke (issue #263 / E5; NIST SA-11).
//!
//! This is the deployment-smoke tier, not a unit test: it runs the compiled
//! `engram-ingest` binary in one-shot mode against a real Postgres ledger, a
//! temporary `projects.toml`, and the committed PDF fixture. The only mocked
//! boundary is Hindsight (the external sink), matching the existing runtime
//! integration tier. It asserts the packaged artifact actually retains a PDF
//! and leaves the ledger rows an operator would inspect.
//!
//! Run with:
//! `cargo test --release -p engram-ingest --test packaged_binary_smoke -- --ignored`
//! and `ENGRAM_INGEST_TEST_DATABASE_URL` pointing at a disposable database
//! named exactly `engram_ingest_test` (the harness refuses any other name).

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use engram_ingest::{connect, migrate};
use postgres::Client;
use support::TestServer;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl std::ops::Deref for TempDir {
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

fn temp_dir(label: &str) -> TempDir {
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "engram-ingest-smoke-{label}-{}-{unique}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).expect("temp dir");
    TempDir(path)
}

fn test_url() -> Option<String> {
    std::env::var("ENGRAM_INGEST_TEST_DATABASE_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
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

fn toml_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn write_config(root: &Path, dir: &Path, database_url: &str, hindsight_url: &str) -> PathBuf {
    let path = dir.join("projects.toml");
    let body = format!(
        r#"
[defaults]
hindsight_url = "{}"
pg_dsn = "{}"
scan_interval_seconds = 1
concurrency = 1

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

#[test]
#[ignore = "deployment smoke: run in the packaged PDF smoke CI job"]
fn packaged_binary_ingests_a_pdf_and_retains_it() {
    let Some(url) = test_url() else {
        eprintln!("ENGRAM_INGEST_TEST_DATABASE_URL is not set; skipping packaged smoke");
        return;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(
        database, "engram_ingest_test",
        "refusing to truncate a database that is not the dedicated engram_ingest_test database"
    );
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);

    let server = TestServer::start(200, Duration::ZERO);
    let root = temp_dir("docs");
    let config_dir = temp_dir("config");
    std::fs::create_dir_all(root.join("manual")).expect("pdf dir");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/pdf/guide.pdf"),
        root.join("manual/guide.pdf"),
    )
    .expect("fixture");
    let config_path = write_config(&root, &config_dir, &url, server.url());

    let output = Command::new(env!("CARGO_BIN_EXE_engram-ingest"))
        .arg("run")
        .arg("--config")
        .arg(&config_path)
        .arg("--project")
        .arg("example")
        .arg("--once")
        .arg("--drain-timeout")
        .arg("60")
        .output()
        .expect("run packaged binary");
    assert!(
        output.status.success(),
        "packaged binary failed: status={:?}\nstdout={}\nstderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let source = client
        .query_one(
            "SELECT id, document_format FROM engram_ingest.sources
              WHERE project = 'example' AND tag = 'repo'",
            &[],
        )
        .expect("source row");
    let source_id: i64 = source.get(0);
    assert_eq!(source.get::<_, String>(1), "pdf");

    let document = client
        .query_one(
            "SELECT relative_path, state, octet_length(content_sha256)
               FROM engram_ingest.documents WHERE source_id = $1",
            &[&source_id],
        )
        .expect("document row");
    assert_eq!(document.get::<_, String>(0), "manual/guide.pdf");
    assert_eq!(document.get::<_, String>(1), "active");
    assert_eq!(document.get::<_, i32>(2), 32);

    let chunks: i64 = client
        .query_one(
            "SELECT count(*) FROM engram_ingest.chunks
              WHERE source_id = $1 AND state = 'active'",
            &[&source_id],
        )
        .expect("chunk count")
        .get(0);
    assert!(chunks > 0, "the packaged binary must retain PDF chunks");

    let requests = server.requests();
    assert!(
        requests.iter().any(|request| {
            request.starts_with("POST") && request.contains("/banks/example-docs/")
        }),
        "expected a retain POST to the configured bank, got {requests:?}"
    );

    truncate(&mut client);
}
