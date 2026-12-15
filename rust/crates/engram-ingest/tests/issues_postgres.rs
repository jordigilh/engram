//! Postgres + HTTP fixture harness for native issue ingestion (issue #243).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use chrono::Utc;
use engram_ingest::{
    apply_comment_sweep_state, apply_snapshot, connect, ingest_issue_stream,
    invalidate_issue_cursor_caches, load_issue_comment_rows, load_issue_cursor,
    load_issue_state_revision, load_source_revision, migrate, record_issue_cursor_error,
    revalidate_issue_comments, save_issue_cursor, save_issue_cursor_if_current, stream_fingerprint,
    sync_issue_comment_rows, upsert_source, GitHubKind, HttpResponse, HttpTransport, IssueCursor,
    IssueIngestError, IssueIngestOutcome, IssueSnapshot, IssueStream, PollError, StoreError,
    DEFAULT_GITHUB_API,
};
use postgres::Client;
use serde_json::{json, Value};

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
                      engram_ingest.documents, engram_ingest.issue_cursors,
                      engram_ingest.sources
             RESTART IDENTITY CASCADE;
             RESET engram_ingest.audit_retention",
        )
        .expect("truncate");
}

fn response(status: u16, body: Value) -> HttpResponse {
    HttpResponse {
        status,
        headers: BTreeMap::new(),
        body: serde_json::to_vec(&body).unwrap(),
    }
}

fn response_with_headers(status: u16, body: Value, headers: &[(&str, &str)]) -> HttpResponse {
    let mut response = response(status, body);
    for (name, value) in headers {
        response
            .headers
            .insert(name.to_ascii_lowercase(), value.to_string());
    }
    response
}

#[derive(Default)]
struct Routes {
    gets: Mutex<BTreeMap<String, HttpResponse>>,
    posts: Mutex<BTreeMap<String, HttpResponse>>,
    requests: Mutex<Vec<String>>,
    request_headers: Mutex<Vec<BTreeMap<String, String>>>,
    etag_304: Mutex<Option<String>>,
}

impl Routes {
    fn get(mut self, url: &str, response: HttpResponse) -> Self {
        self.gets
            .get_mut()
            .unwrap()
            .insert(url.to_string(), response);
        self
    }

    fn post(mut self, url: &str, response: HttpResponse) -> Self {
        self.posts
            .get_mut()
            .unwrap()
            .insert(url.to_string(), response);
        self
    }

    fn etag_304(mut self, etag: &str) -> Self {
        *self.etag_304.get_mut().unwrap() = Some(etag.to_string());
        self
    }

    fn saw_if_none_match(&self) -> bool {
        self.request_headers
            .lock()
            .unwrap()
            .iter()
            .any(|headers| headers.contains_key("if-none-match"))
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl HttpTransport for Routes {
    fn get(&self, url: &str, headers: &[(&str, String)]) -> Result<HttpResponse, PollError> {
        self.requests.lock().unwrap().push(url.to_string());
        self.request_headers.lock().unwrap().push(
            headers
                .iter()
                .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
                .collect(),
        );
        if let Some(etag) = self.etag_304.lock().unwrap().as_ref() {
            let matches = headers
                .iter()
                .any(|(name, value)| name.eq_ignore_ascii_case("if-none-match") && value == etag);
            if matches {
                return Ok(HttpResponse {
                    status: 304,
                    headers: BTreeMap::new(),
                    body: Vec::new(),
                });
            }
        }
        self.gets
            .lock()
            .unwrap()
            .get(url)
            .cloned()
            .ok_or_else(|| PollError::Invalid(format!("no route for {url}")))
    }

    fn post_json(
        &self,
        url: &str,
        _headers: &[(&str, String)],
        _body: &Value,
    ) -> Result<HttpResponse, PollError> {
        self.requests.lock().unwrap().push(url.to_string());
        self.posts
            .lock()
            .unwrap()
            .get(url)
            .cloned()
            .ok_or_else(|| PollError::Invalid(format!("no POST route for {url}")))
    }
}

fn github_list_url() -> String {
    "https://api.github.com/repos/org/repo/issues?state=all&per_page=100&sort=created&direction=desc"
        .to_string()
}

fn github_list_url_for(per_page: u64) -> String {
    format!(
        "https://api.github.com/repos/org/repo/issues?state=all&per_page={per_page}&sort=created&direction=desc"
    )
}

fn github_comments_url(number: u64) -> String {
    format!("https://api.github.com/repos/org/repo/issues/{number}/comments?per_page=100")
}

fn github_item_url(number: u64) -> String {
    format!("https://api.github.com/repos/org/repo/issues/{number}")
}

fn github_item(number: u64, state: &str, labels: &[&str], comments: u64) -> Value {
    json!({
        "number": number,
        "title": format!("Issue {number}"),
        "body": "A sufficiently long issue body for parity.",
        "state": state,
        "labels": labels.iter().map(|label| json!({"name": label})).collect::<Vec<_>>(),
        "user": {"login": "alice"},
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-02T00:00:00Z",
        "comments": comments
    })
}

/// Existing #323 tests exercise full-pass cache replay; after a successful full
/// the next ingest is a delta, so explicitly force the full pass under test.
/// Backdate the clock instead of nulling it: a NULL clock is the post-upgrade
/// bootstrap, which intentionally disables page-ETag replay.
fn force_full_poll(client: &mut Client, source_id: i64) {
    client
        .execute(
            "UPDATE engram_ingest.issue_cursors
                SET last_full_scan_at = now() - interval '2 days'
              WHERE source_id = $1",
            &[&source_id],
        )
        .expect("force full poll");
}

fn seed_source(client: &mut Client, stream: &IssueStream) -> i64 {
    upsert_source(client, &stream.source_record()).expect("source")
}

fn job_rows(client: &mut Client) -> Vec<(String, String, Value)> {
    client
        .query(
            "SELECT kind, hindsight_document_id, payload
               FROM engram_ingest.jobs ORDER BY id",
            &[],
        )
        .expect("jobs")
        .into_iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect()
}

#[test]
fn github_snapshot_replay_edit_delete_and_etag() {
    let Some(url) = test_url() else {
        eprintln!("ENGRAM_INGEST_TEST_DATABASE_URL is not set; skipping Postgres harness");
        return;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);

    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default()
        .get(
            &github_list_url(),
            response_with_headers(
                200,
                json!([
                    github_item(1, "open", &["bug"], 1),
                    github_item(2, "open", &[], 0)
                ]),
                &[("etag", "\"v1\"")],
            ),
        )
        .get(
            &github_comments_url(1),
            response(
                200,
                json!([{
                    "id": 9,
                    "body": "A long enough human comment.",
                    "author_association": "MEMBER",
                    "user": {"login": "alice[bot]"}
                }]),
            ),
        );

    let first = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("first ingest");
    let IssueIngestOutcome::Applied {
        summary, cursor, ..
    } = first
    else {
        panic!("expected an applied snapshot");
    };
    assert!(summary.jobs_created >= 3);
    assert_eq!(cursor.status, "ok");
    assert_eq!(cursor.etag.as_deref(), Some("\"v1\""));
    assert_eq!(cursor.page_count, 1);
    let rows = job_rows(&mut client);
    let docs: Vec<&str> = rows
        .iter()
        .map(|(_, document, _)| document.as_str())
        .collect();
    assert!(docs.contains(&"repo-issue-1"));
    assert!(docs.contains(&"repo-issue-1-comment0"));
    assert!(docs.contains(&"repo-issue-2"));
    let comment = rows
        .iter()
        .find(|(_, document, _)| document == "repo-issue-1-comment0")
        .unwrap();
    assert_eq!(comment.2["metadata"]["kind"], "issue");
    assert_eq!(comment.2["metadata"]["state"], "open");
    assert_eq!(comment.2["tags"], json!(["open", "issue", "repo", "bug"]));

    // Replay with the same snapshot and a matching ETag is a 304 and creates no
    // jobs.
    let routes = routes.etag_304("\"v1\"");
    force_full_poll(&mut client, source_id);
    let replay = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("replay");
    let IssueIngestOutcome::NotModified { cursor, .. } = replay else {
        panic!("expected not modified");
    };
    assert_eq!(cursor.status, "not_modified");
    assert_eq!(job_rows(&mut client).len(), rows.len());

    // A state/label edit re-retains the same ids with new metadata.
    let routes = Routes::default()
        .get(
            &github_list_url(),
            response(
                200,
                json!([
                    github_item(1, "closed", &["bug", "verified"], 1),
                    github_item(2, "open", &[], 0)
                ]),
            ),
        )
        .get(
            &github_comments_url(1),
            response(
                200,
                json!([{
                    "id": 9,
                    "body": "A long enough human comment.",
                    "author_association": "MEMBER",
                    "user": {"login": "alice[bot]"}
                }]),
            ),
        );
    force_full_poll(&mut client, source_id);
    let edited = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("edited ingest");
    let IssueIngestOutcome::Applied { summary, .. } = edited else {
        panic!("expected an applied snapshot");
    };
    assert!(summary.jobs_created >= 2);
    let rows = job_rows(&mut client);
    let latest = rows
        .iter()
        .rev()
        .find(|(_, document, _)| document == "repo-issue-1")
        .unwrap();
    assert_eq!(latest.2["metadata"]["state"], "closed");
    assert_eq!(
        latest.2["tags"],
        json!(["closed", "issue", "repo", "bug", "verified"])
    );

    // Removing issue 2 tombstones it and enqueues a delete with the issue reason.
    let routes = Routes::default()
        .get(
            &github_list_url(),
            response(
                200,
                json!([github_item(1, "closed", &["bug", "verified"], 1)]),
            ),
        )
        .get(
            &github_comments_url(1),
            response(
                200,
                json!([{
                    "id": 9,
                    "body": "A long enough human comment.",
                    "author_association": "MEMBER",
                    "user": {"login": "alice[bot]"}
                }]),
            ),
        );
    force_full_poll(&mut client, source_id);
    let removed = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("delete ingest");
    let IssueIngestOutcome::Applied { summary, .. } = removed else {
        panic!("expected an applied snapshot");
    };
    assert!(summary.deleted_chunks >= 1);
    let outcome = client
        .query_one(
            "SELECT kind FROM engram_ingest.jobs
              WHERE hindsight_document_id = 'repo-issue-2' AND kind = 'delete'",
            &[],
        )
        .expect("delete job");
    assert_eq!(outcome.get::<_, String>(0), "delete");
    let reason: String = client
        .query_one(
            "SELECT reason FROM engram_ingest.tombstones
              WHERE hindsight_document_id = 'repo-issue-2'",
            &[],
        )
        .expect("tombstone")
        .get(0);
    assert_eq!(reason, "issue_removed");
}

#[test]
fn github_failure_does_not_delete_and_records_the_cursor_error() {
    let Some(url) = test_url() else {
        return;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default().get(
        &github_list_url(),
        response_with_headers(
            200,
            json!([github_item(1, "open", &[], 0)]),
            &[("etag", "\"list-v1\"")],
        ),
    );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed snapshot");
    let before = job_rows(&mut client).len();
    let routes = Routes::default().get(
        &github_list_url(),
        response(500, json!({"message": "boom"})),
    );
    force_full_poll(&mut client, source_id);
    let error = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .unwrap_err();
    assert!(matches!(error, IssueIngestError::Poll(_)));
    assert_eq!(job_rows(&mut client).len(), before);
    let cursor: IssueCursor = {
        let row = client
            .query_one(
                "SELECT status, last_error FROM engram_ingest.issue_cursors WHERE source_id = $1",
                &[&source_id],
            )
            .expect("cursor");
        IssueCursor {
            status: row.get(0),
            last_error: row.get(1),
            ..IssueCursor::default()
        }
    };
    assert_eq!(cursor.status, "error");
    assert!(cursor.last_error.unwrap().contains("500"));
    let cursor = load_issue_cursor(&mut client, source_id)
        .expect("cursor")
        .expect("cursor row");
    assert!(
        cursor.page_etags.is_empty(),
        "a failed pass must clear the page-ETag cache"
    );
}

#[test]
fn page_etags_are_cleared_on_rate_limit_and_truncation() {
    let Some(url) = test_url() else {
        return;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 1);
    let source_id = seed_source(&mut client, &stream);
    let cached = || IssueCursor {
        fingerprint: Some(stream_fingerprint(&stream)),
        page_etags: BTreeMap::from([(github_list_url_for(1), "\"list-v1\"".to_string())]),
        status: "ok".to_string(),
        ..IssueCursor::default()
    };

    save_issue_cursor(&mut client, source_id, &cached(), Utc::now()).expect("cursor");
    let routes = Routes::default().get(
        &github_list_url_for(1),
        response_with_headers(
            429,
            json!({"message": "slow down"}),
            &[("retry-after", "9")],
        ),
    );
    let error = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect_err("rate limited");
    assert!(matches!(
        error,
        IssueIngestError::Poll(PollError::RateLimited { .. })
    ));
    assert!(load_issue_cursor(&mut client, source_id)
        .expect("cursor")
        .expect("row")
        .page_etags
        .is_empty());

    save_issue_cursor(&mut client, source_id, &cached(), Utc::now()).expect("cursor");
    let page_two = format!("{}&page=2", github_list_url_for(1));
    let mut first = response(200, json!([github_item(1, "open", &[], 0)]));
    first
        .headers
        .insert("link".to_string(), format!("<{page_two}>; rel=\"next\""));
    let routes = Routes::default().get(&github_list_url_for(1), first).get(
        &page_two,
        response(200, json!([github_item(2, "open", &[], 0)])),
    );
    let error = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect_err("truncated");
    assert!(matches!(
        error,
        IssueIngestError::Poll(PollError::Truncated(1))
    ));
    assert!(load_issue_cursor(&mut client, source_id)
        .expect("cursor")
        .expect("row")
        .page_etags
        .is_empty());
}

#[test]
fn jira_snapshot_runs_through_the_same_ledger() {
    let Some(url) = test_url() else {
        return;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);
    let stream = IssueStream::jira(
        "p",
        "p-issues",
        "https://jira.example",
        "a@example.com",
        "project = EX",
        "EX",
        100,
    );
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default().post(
        "https://jira.example/rest/api/3/search/jql",
        response(
            200,
            json!({
                "issues": [{
                    "key": "EX-1",
                    "fields": {
                        "summary": "A Jira story",
                        "description": {"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Description"}]}]},
                        "status": {"name": "Open"},
                        "issuetype": {"name": "Story"},
                        "labels": ["backend"],
                        "reporter": {"displayName": "Bob"},
                        "created": "2026-01-01T00:00:00.000+0000",
                        "updated": "2026-01-02T00:00:00.000+0000",
                        "parent": {"key": "EX-0"},
                        "comment": {"total": 1, "comments": [{"id": "1", "author": {"displayName": "Alice"}, "body": {"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "A long enough Jira comment."}]}]}}]}
                    }
                }],
                "isLast": true
            }),
        ),
    );
    let outcome = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("jira ingest");
    let IssueIngestOutcome::Applied { summary, .. } = outcome else {
        panic!("expected an applied snapshot");
    };
    assert!(summary.jobs_created >= 2);
    let rows = job_rows(&mut client);
    let docs: Vec<&str> = rows
        .iter()
        .map(|(_, document, _)| document.as_str())
        .collect();
    assert!(docs.contains(&"jira-EX-1"));
    assert!(docs.contains(&"jira-EX-1-comment0"));
    let header = rows
        .iter()
        .find(|(_, document, _)| document == "jira-EX-1")
        .unwrap();
    assert_eq!(header.2["metadata"]["tracker"], "jira");
    assert_eq!(header.2["metadata"]["project"], "EX");
    assert_eq!(
        header.2["tags"],
        json!(["open", "story", "jira", "backend", "EX-0"])
    );
}

#[test]
fn migration_v5_is_rerunnable_against_populated_rows() {
    let Some(url) = test_url() else {
        return;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    save_issue_cursor(
        &mut client,
        source_id,
        &IssueCursor {
            etag: Some("\"v1\"".to_string()),
            fingerprint: Some("fingerprint".to_string()),
            status: "ok".to_string(),
            ..IssueCursor::default()
        },
        Utc::now(),
    )
    .expect("cursor");
    client
        .execute(
            "DELETE FROM engram_ingest.schema_migrations WHERE version >= 5",
            &[],
        )
        .expect("drop migration marker");
    migrate(&mut client).expect("reapply v5-v7");
    let kind: String = client
        .query_one(
            "SELECT source_kind FROM engram_ingest.sources WHERE id = $1",
            &[&source_id],
        )
        .expect("source kind")
        .get(0);
    assert_eq!(kind, "github_issue");
    let row = client
        .query_one(
            "SELECT etag, fingerprint FROM engram_ingest.issue_cursors WHERE source_id = $1",
            &[&source_id],
        )
        .expect("cursor survived");
    assert_eq!(row.get::<_, Option<String>>(0).as_deref(), Some("\"v1\""));
    assert_eq!(
        row.get::<_, Option<String>>(1).as_deref(),
        Some("fingerprint")
    );
}

#[test]
fn pr_stream_uses_pulls_and_deletes_on_removal() {
    let Some(url) = test_url() else {
        return;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Pr, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let pulls_url = "https://api.github.com/repos/org/repo/pulls?state=all&per_page=100&sort=created&direction=desc";
    let comments_url = "https://api.github.com/repos/org/repo/issues/9/comments?per_page=100";
    let mut pr = github_item(9, "closed", &[], 0);
    pr["state"] = json!("closed");
    pr["merged_at"] = json!("2026-01-03T00:00:00Z");
    let routes = Routes::default()
        .get(pulls_url, response(200, json!([pr])))
        .get(
            comments_url,
            response(
                200,
                json!([{
                    "id": 1,
                    "body": "A long enough PR comment.",
                    "author_association": "MEMBER",
                    "user": {"login": "alice"}
                }]),
            ),
        );
    let outcome = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("pr ingest");
    let IssueIngestOutcome::Applied {
        summary, cursor, ..
    } = outcome
    else {
        panic!("expected applied");
    };
    assert!(summary.jobs_created >= 2);
    assert_eq!(cursor.item_count, 1);
    let rows = job_rows(&mut client);
    let header = rows
        .iter()
        .find(|(_, document, _)| document == "repo-pr-9")
        .unwrap();
    assert_eq!(header.2["metadata"]["state"], "merged");
    assert!(routes.requests()[0].contains("/pulls"));

    let routes = Routes::default().get(pulls_url, response(200, json!([])));
    force_full_poll(&mut client, source_id);
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("delete pr");
    let reason: String = client
        .query_one(
            "SELECT reason FROM engram_ingest.tombstones WHERE hindsight_document_id = 'repo-pr-9'",
            &[],
        )
        .expect("tombstone")
        .get(0);
    assert_eq!(reason, "issue_removed");
}

#[test]
fn fingerprint_change_after_a_failed_poll_does_not_reuse_the_old_etag() {
    let Some(url) = test_url() else {
        return;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default().get(
        &github_list_url(),
        response_with_headers(
            200,
            json!([github_item(1, "open", &[], 0)]),
            &[("etag", "\"v1\"")],
        ),
    );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed");

    let mut changed = stream.clone();
    changed.chunk_size = 900;
    let routes = Routes::default().get(
        &github_list_url(),
        response(500, json!({"message": "boom"})),
    );
    let error = ingest_issue_stream(
        &mut client,
        source_id,
        &changed,
        &routes,
        "token",
        Utc::now(),
    )
    .unwrap_err();
    assert!(matches!(error, IssueIngestError::Poll(_)));
    let stored: Option<String> = client
        .query_one(
            "SELECT fingerprint FROM engram_ingest.issue_cursors WHERE source_id = $1",
            &[&source_id],
        )
        .expect("cursor")
        .get(0);
    assert_eq!(stored, Some(stream_fingerprint(&stream)));

    let routes = Routes::default().get(
        &github_list_url(),
        response(200, json!([github_item(1, "open", &[], 0)])),
    );
    ingest_issue_stream(
        &mut client,
        source_id,
        &changed,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("changed config ingest");
    assert!(!routes.saw_if_none_match());
}

#[test]
fn an_older_snapshot_cannot_delete_a_newer_issue() {
    let Some(url) = test_url() else {
        return;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let base_revision = load_source_revision(&mut client, source_id).expect("revision");

    let routes = Routes::default().get(
        &github_list_url(),
        response(200, json!([github_item(1, "open", &[], 0)])),
    );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("newer poll");

    let empty = IssueSnapshot {
        plans: Vec::new(),
        page_count: 1,
        item_count: 0,
        etag: None,
        last_updated: None,
        deletions_allowed: true,
        ..IssueSnapshot::default()
    };
    let error = apply_snapshot(&mut client, source_id, &empty, base_revision, Utc::now())
        .expect_err("old snapshot must be rejected");
    assert!(matches!(error, StoreError::StaleSnapshot));
    let state: String = client
        .query_one(
            "SELECT state FROM engram_ingest.documents
              WHERE source_id = $1 AND relative_path = 'issue/1'",
            &[&source_id],
        )
        .expect("newer issue")
        .get(0);
    assert_eq!(state, "active");
}

#[test]
fn idle_pass_records_not_modified_and_applies_nothing() {
    let Some(url) = test_url() else {
        return;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default()
        .get(
            &github_list_url(),
            response_with_headers(
                200,
                json!([github_item(1, "open", &[], 1)]),
                &[("etag", "\"list-v1\"")],
            ),
        )
        .get(
            &github_comments_url(1),
            response_with_headers(
                200,
                json!([{
                    "id": 9,
                    "body": "A long enough human comment.",
                    "author_association": "MEMBER",
                    "user": {"login": "alice"}
                }]),
                &[("etag", "\"comments-v1\"")],
            ),
        );
    let IssueIngestOutcome::Applied { .. } = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed") else {
        panic!("expected applied seed");
    };
    let before = job_rows(&mut client).len();
    let rows_before = load_issue_comment_rows(&mut client, source_id).expect("rows");

    let routes = routes.etag_304("\"list-v1\"");
    force_full_poll(&mut client, source_id);
    let outcome = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("idle pass");
    let IssueIngestOutcome::NotModified { cursor, .. } = outcome else {
        panic!("expected not modified");
    };
    assert_eq!(cursor.status, "not_modified");
    assert_eq!(job_rows(&mut client).len(), before);
    assert_eq!(
        load_issue_comment_rows(&mut client, source_id).expect("rows"),
        rows_before
    );
    let status: String = client
        .query_one(
            "SELECT status FROM engram_ingest.issue_cursors WHERE source_id = $1",
            &[&source_id],
        )
        .expect("cursor")
        .get(0);
    assert_eq!(status, "not_modified");
}

#[test]
fn comment_304_replay_keeps_the_last_plan_fingerprint() {
    let Some(url) = test_url() else {
        return;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default()
        .get(
            &github_list_url(),
            response(200, json!([github_item(1, "open", &[], 1)])),
        )
        .get(
            &github_comments_url(1),
            response_with_headers(
                200,
                json!([{
                    "id": 9,
                    "body": "A long enough human comment.",
                    "author_association": "MEMBER",
                    "user": {"login": "alice"}
                }]),
                &[("etag", "\"comments-v1\"")],
            ),
        );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed");
    let jobs = job_rows(&mut client).len();
    let fingerprint: Option<Vec<u8>> = client
        .query_one(
            "SELECT last_plan_fingerprint FROM engram_ingest.sources WHERE id = $1",
            &[&source_id],
        )
        .expect("fingerprint")
        .get(0);

    // The list page is a 200 (no list ETag was stored), but the comment page
    // replays the stored payload with a 304.
    let routes = Routes::default()
        .get(
            &github_list_url(),
            response(200, json!([github_item(1, "open", &[], 1)])),
        )
        .etag_304("\"comments-v1\"");
    force_full_poll(&mut client, source_id);
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("comment replay");
    assert_eq!(job_rows(&mut client).len(), jobs);
    let after: Option<Vec<u8>> = client
        .query_one(
            "SELECT last_plan_fingerprint FROM engram_ingest.sources WHERE id = $1",
            &[&source_id],
        )
        .expect("fingerprint")
        .get(0);
    assert_eq!(after, fingerprint);
}

#[test]
fn unchanged_items_report_zero_items_changed() {
    let Some(url) = test_url() else {
        return;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default().get(
        &github_list_url(),
        response_with_headers(
            200,
            json!([github_item(1, "open", &[], 0)]),
            &[("etag", "\"v1\"")],
        ),
    );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed");
    let routes = Routes::default().get(
        &github_list_url(),
        response_with_headers(
            200,
            json!([github_item(1, "open", &[], 0)]),
            &[("etag", "\"v2\"")],
        ),
    );
    force_full_poll(&mut client, source_id);
    let outcome = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("unchanged pass");
    let IssueIngestOutcome::Applied { stats, .. } = outcome else {
        panic!("expected applied pass");
    };
    assert_eq!(stats.items_changed, 0);
}

#[test]
fn sweep_prunes_a_gone_row_without_planning_deletes() {
    let Some(url) = test_url() else {
        return;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default()
        .get(
            &github_list_url(),
            response_with_headers(
                200,
                json!([github_item(1, "open", &[], 1)]),
                &[("etag", "\"list-v1\"")],
            ),
        )
        .get(
            &github_comments_url(1),
            response_with_headers(
                200,
                json!([{
                    "id": 9,
                    "body": "A long enough human comment.",
                    "author_association": "MEMBER",
                    "user": {"login": "alice"}
                }]),
                &[("etag", "\"comments-v1\"")],
            ),
        );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed");
    let jobs = job_rows(&mut client).len();
    let gone = Routes::default()
        .get(
            &github_comments_url(1),
            response(
                200,
                json!([{
                    "id": 9,
                    "body": "A changed comment body that is long enough.",
                    "author_association": "MEMBER",
                    "user": {"login": "alice"}
                }]),
            ),
        )
        .get(
            &github_item_url(1),
            response(404, json!({"message": "gone"})),
        );
    let stats = revalidate_issue_comments(
        &mut client,
        source_id,
        &stream,
        &gone,
        "token",
        DEFAULT_GITHUB_API,
        Utc::now(),
        &|| false,
    )
    .expect("gone item must not fail the sweep");
    assert_eq!(stats.items_gone, 1);
    assert_eq!(
        load_issue_comment_rows(&mut client, source_id)
            .expect("rows")
            .len(),
        0
    );
    assert_eq!(job_rows(&mut client).len(), jobs);
    assert!(
        load_issue_cursor(&mut client, source_id)
            .expect("cursor")
            .expect("row")
            .page_etags
            .is_empty(),
        "a gone sweep must force the next full list rebuild"
    );
    let tombstones: i64 = client
        .query_one("SELECT count(*) FROM engram_ingest.tombstones", &[])
        .expect("tombstones")
        .get(0);
    assert_eq!(tombstones, 0);
}

#[test]
fn sweep_rebuilds_one_item_additively() {
    let Some(url) = test_url() else {
        return;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default()
        .get(
            &github_list_url(),
            response(200, json!([github_item(1, "open", &[], 1)])),
        )
        .get(
            &github_comments_url(1),
            response_with_headers(
                200,
                json!([{
                    "id": 9,
                    "body": "A long enough human comment.",
                    "author_association": "MEMBER",
                    "user": {"login": "alice"}
                }]),
                &[("etag", "\"comments-v1\"")],
            ),
        );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed");
    let jobs = job_rows(&mut client).len();
    let cursor_before = load_issue_cursor(&mut client, source_id)
        .expect("cursor")
        .expect("seeded cursor");

    let edited = json!([{
        "id": 9,
        "body": "An edited comment body that is long enough.",
        "author_association": "MEMBER",
        "user": {"login": "alice"}
    }]);
    let routes = Routes::default()
        .get(&github_comments_url(1), response(200, edited))
        .get(
            &github_item_url(1),
            response(200, github_item(1, "open", &[], 1)),
        );
    let stats = revalidate_issue_comments(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        DEFAULT_GITHUB_API,
        Utc::now(),
        &|| false,
    )
    .expect("sweep rebuild");
    assert_eq!(stats.items_rebuilt, 1);
    assert!(job_rows(&mut client).len() > jobs);
    let cursor_after = load_issue_cursor(&mut client, source_id)
        .expect("cursor")
        .expect("cursor after sweep");
    assert_eq!(cursor_after.item_count, cursor_before.item_count);
    assert_eq!(cursor_after.page_count, cursor_before.page_count);
    let tombstones: i64 = client
        .query_one("SELECT count(*) FROM engram_ingest.tombstones", &[])
        .expect("tombstones")
        .get(0);
    assert_eq!(tombstones, 0);
    let rows = load_issue_comment_rows(&mut client, source_id).expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].payload[0]["body"],
        json!("An edited comment body that is long enough.")
    );
}

#[test]
fn empty_poll_bumps_state_token_and_stale_sweep_write_is_rejected() {
    let Some(url) = test_url() else {
        return;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default()
        .get(
            &github_list_url(),
            response_with_headers(
                200,
                json!([github_item(1, "open", &[], 1)]),
                &[("etag", "\"list-v1\"")],
            ),
        )
        .get(
            &github_comments_url(1),
            response_with_headers(
                200,
                json!([{
                    "id": 9,
                    "body": "A long enough human comment.",
                    "author_association": "MEMBER",
                    "user": {"login": "alice"}
                }]),
                &[("etag", "\"comments-v1\"")],
            ),
        );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed");
    let token = load_issue_state_revision(&mut client, source_id).expect("token");
    let revision = load_source_revision(&mut client, source_id).expect("revision");
    let cursor = load_issue_cursor(&mut client, source_id)
        .expect("cursor")
        .expect("row");

    // Simulate an empty-reconciliation full poll: it still writes comment rows
    // and the cursor without bumping sources.revision.
    assert!(sync_issue_comment_rows(
        &mut client,
        source_id,
        &[],
        &BTreeSet::new(),
        false,
        Utc::now(),
        token,
    )
    .expect("empty poll rows")
    .is_some());
    save_issue_cursor(&mut client, source_id, &cursor, Utc::now()).expect("empty poll cursor");
    assert!(load_issue_state_revision(&mut client, source_id).expect("token") > token);
    assert_eq!(
        load_source_revision(&mut client, source_id).expect("revision"),
        revision
    );

    let stale = vec!["issue:1".to_string()];
    let error =
        apply_comment_sweep_state(&mut client, source_id, token, true, &stale, &[], Utc::now())
            .expect_err("stale sweep must be rejected");
    assert!(matches!(error, StoreError::StaleSnapshot));
    assert_eq!(
        load_issue_comment_rows(&mut client, source_id)
            .expect("rows")
            .len(),
        1
    );
    assert!(!load_issue_cursor(&mut client, source_id)
        .expect("cursor")
        .expect("row")
        .page_etags
        .is_empty());

    // A sweep that captures the current token can write, and a second sweep
    // capturing the bumped token also succeeds.
    for _ in 0..2 {
        let current = load_issue_state_revision(&mut client, source_id).expect("token");
        apply_comment_sweep_state(&mut client, source_id, current, false, &[], &[], Utc::now())
            .expect("current sweep");
    }
}

#[test]
fn concurrent_full_poll_wins_over_a_blocked_sweep_write() {
    let Some(url) = test_url() else {
        return;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default()
        .get(
            &github_list_url(),
            response_with_headers(
                200,
                json!([github_item(1, "open", &[], 1)]),
                &[("etag", "\"list-v1\"")],
            ),
        )
        .get(
            &github_comments_url(1),
            response_with_headers(
                200,
                json!([{
                    "id": 9,
                    "body": "The old comment body.",
                    "author_association": "MEMBER",
                    "user": {"login": "alice"}
                }]),
                &[("etag", "\"comments-v1\"")],
            ),
        );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed");
    force_full_poll(&mut client, source_id);

    // Deterministic synchronization: a trigger pauses the real full poll while
    // it holds the cursor row lock, notifies the test, and then waits on an
    // advisory lock. The sweep starts, captures the old token, and blocks on the
    // same cursor row. Releasing the advisory lock lets the poll commit first.
    client
        .batch_execute(
            "CREATE OR REPLACE FUNCTION engram_ingest.test_pause_poll()
             RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 IF current_setting('application_name') = 'test-poll'
                    AND coalesce(current_setting('engram.test_poll_paused', true), '') <> 'on'
                 THEN
                     PERFORM set_config('engram.test_poll_paused', 'on', false);
                     PERFORM pg_advisory_lock(111222333);
                     PERFORM pg_advisory_xact_lock(987654321);
                 END IF;
                 RETURN NEW;
             END $$;
             DROP TRIGGER IF EXISTS test_pause_poll ON engram_ingest.issue_cursors;
             CREATE TRIGGER test_pause_poll BEFORE UPDATE ON engram_ingest.issue_cursors
                 FOR EACH ROW EXECUTE FUNCTION engram_ingest.test_pause_poll();",
        )
        .expect("pause trigger");

    let mut observer = connect(&url).expect("observer");
    observer
        .execute("SELECT pg_advisory_lock(987654321)", &[])
        .expect("observer lock");

    let thread_url = url.clone();
    let thread_stream = stream.clone();
    let poll = std::thread::spawn(move || {
        let mut poll_client = connect(&thread_url).expect("poll connect");
        poll_client
            .execute("SET application_name = 'test-poll'", &[])
            .expect("poll name");
        let routes = Routes::default()
            .get(
                &github_list_url(),
                response_with_headers(
                    200,
                    json!([github_item(1, "open", &[], 1)]),
                    &[("etag", "\"list-v2\"")],
                ),
            )
            .get(
                &github_comments_url(1),
                response_with_headers(
                    200,
                    json!([{
                        "id": 9,
                        "body": "The newer comment body.",
                        "author_association": "MEMBER",
                        "user": {"login": "alice"}
                    }]),
                    &[("etag", "\"comments-v2\"")],
                ),
            );
        ingest_issue_stream(
            &mut poll_client,
            source_id,
            &thread_stream,
            &routes,
            "token",
            Utc::now(),
        )
        .expect("full poll")
    });

    loop {
        let paused: bool = observer
            .query_one(
                "SELECT EXISTS (
                     SELECT 1 FROM pg_locks
                      WHERE locktype = 'advisory' AND objid = 111222333)",
                &[],
            )
            .expect("poll pause state")
            .get(0);
        if paused {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let thread_url = url.clone();
    let thread_stream = stream.clone();
    let sweep = std::thread::spawn(move || {
        let mut sweep_client = connect(&thread_url).expect("sweep connect");
        sweep_client
            .execute("SET application_name = 'test-sweep'", &[])
            .expect("sweep name");
        let transport = Routes::default().etag_304("\"comments-v1\"");
        revalidate_issue_comments(
            &mut sweep_client,
            source_id,
            &thread_stream,
            &transport,
            "token",
            DEFAULT_GITHUB_API,
            Utc::now(),
            &|| false,
        )
        .expect("sweep result")
    });

    // Wait until the sweep is actually blocked on the poll's cursor row lock.
    loop {
        let waiting: bool = observer
            .query_one(
                "SELECT EXISTS (
                     SELECT 1 FROM pg_stat_activity
                      WHERE application_name = 'test-sweep'
                        AND wait_event_type = 'Lock')",
                &[],
            )
            .expect("sweep lock state")
            .get(0);
        if waiting {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    observer
        .execute("SELECT pg_advisory_unlock(987654321)", &[])
        .expect("release poll");

    poll.join().expect("poll join");
    let stats = sweep.join().expect("sweep join");
    assert!(stats.stale_skipped >= 1);
    let rows = load_issue_comment_rows(&mut client, source_id).expect("rows");
    assert_eq!(rows[0].payload[0]["body"], json!("The newer comment body."));
    let cursor = load_issue_cursor(&mut client, source_id)
        .expect("cursor")
        .expect("row");
    assert!(cursor.page_etags.values().any(|etag| etag == "\"list-v2\""));
    assert!(rows[0]
        .page_etags
        .values()
        .any(|etag| etag == "\"comments-v2\""));

    observer
        .batch_execute(
            "DROP TRIGGER IF EXISTS test_pause_poll ON engram_ingest.issue_cursors;
             DROP FUNCTION IF EXISTS engram_ingest.test_pause_poll();",
        )
        .expect("cleanup trigger");
}

#[test]
fn cancelled_sweep_is_not_reported_as_a_stream_failure() {
    let Some(url) = test_url() else {
        return;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default()
        .get(
            &github_list_url(),
            response(200, json!([github_item(1, "open", &[], 1)])),
        )
        .get(
            &github_comments_url(1),
            response_with_headers(
                200,
                json!([{
                    "id": 9,
                    "body": "A long enough human comment.",
                    "author_association": "MEMBER",
                    "user": {"login": "alice"}
                }]),
                &[("etag", "\"comments-v1\"")],
            ),
        );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed");
    let error = revalidate_issue_comments(
        &mut client,
        source_id,
        &stream,
        &Routes::default(),
        "token",
        DEFAULT_GITHUB_API,
        Utc::now(),
        &|| true,
    )
    .expect_err("cancelled sweep");
    assert!(matches!(error, IssueIngestError::Cancelled), "{error}");
}

#[test]
fn migration_v10_is_rerunnable_against_populated_rows() {
    let Some(url) = test_url() else {
        return;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    save_issue_cursor(
        &mut client,
        source_id,
        &IssueCursor {
            fingerprint: Some(stream_fingerprint(&stream)),
            page_etags: BTreeMap::from([(github_list_url(), "\"list-v1\"".to_string())]),
            status: "ok".to_string(),
            ..IssueCursor::default()
        },
        Utc::now(),
    )
    .expect("cursor");
    client
        .execute(
            "INSERT INTO engram_ingest.issue_comment_etags
                 (source_id, item_key, fingerprint, page_etags, payload, comment_count)
             VALUES ($1, 'issue:1', $2, '{}'::jsonb, '[]'::jsonb, 0)",
            &[&source_id, &stream_fingerprint(&stream)],
        )
        .expect("comment row");
    client
        .execute(
            "UPDATE engram_ingest.issue_cursors SET state_revision = 7 WHERE source_id = $1",
            &[&source_id],
        )
        .expect("mark state revision");
    let state_revision: i64 = client
        .query_one(
            "SELECT state_revision FROM engram_ingest.issue_cursors WHERE source_id = $1",
            &[&source_id],
        )
        .expect("state revision")
        .get(0);
    client
        .execute(
            "DELETE FROM engram_ingest.schema_migrations WHERE version >= 10",
            &[],
        )
        .expect("drop migration marker");
    migrate(&mut client).expect("reapply v10-v11");
    let cursor = load_issue_cursor(&mut client, source_id)
        .expect("cursor")
        .expect("cursor survived");
    assert_eq!(
        client
            .query_one(
                "SELECT state_revision FROM engram_ingest.issue_cursors WHERE source_id = $1",
                &[&source_id],
            )
            .expect("state revision survived")
            .get::<_, i64>(0),
        state_revision
    );
    assert_eq!(
        cursor
            .page_etags
            .get(&github_list_url())
            .map(String::as_str),
        Some("\"list-v1\"")
    );
    assert_eq!(
        load_issue_comment_rows(&mut client, source_id)
            .expect("rows")
            .len(),
        1
    );
}

#[test]
fn comment_rows_are_pruned_after_a_complete_snapshot() {
    let Some(url) = test_url() else {
        return;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let comment = json!([{
        "id": 9,
        "body": "A long enough human comment.",
        "author_association": "MEMBER",
        "user": {"login": "alice"}
    }]);
    let routes = Routes::default()
        .get(
            &github_list_url(),
            response(
                200,
                json!([
                    github_item(1, "open", &[], 1),
                    github_item(2, "open", &[], 1)
                ]),
            ),
        )
        .get(&github_comments_url(1), response(200, comment.clone()))
        .get(&github_comments_url(2), response(200, comment));
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed both rows");
    assert_eq!(
        load_issue_comment_rows(&mut client, source_id)
            .expect("rows")
            .len(),
        2
    );

    let routes = Routes::default()
        .get(
            &github_list_url(),
            response(200, json!([github_item(1, "open", &[], 1)])),
        )
        .get(
            &github_comments_url(1),
            response(
                200,
                json!([{
                    "id": 9,
                    "body": "A long enough human comment.",
                    "author_association": "MEMBER",
                    "user": {"login": "alice"}
                }]),
            ),
        );
    force_full_poll(&mut client, source_id);
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("complete snapshot");
    let rows = load_issue_comment_rows(&mut client, source_id).expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].item_key, "issue:1");
}

#[test]
fn comment_rows_survive_an_incomplete_snapshot() {
    let Some(url) = test_url() else {
        return;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let comment = json!([{
        "id": 9,
        "body": "A long enough human comment.",
        "author_association": "MEMBER",
        "user": {"login": "alice"}
    }]);
    let routes = Routes::default()
        .get(
            &github_list_url(),
            response(
                200,
                json!([
                    github_item(1, "open", &[], 1),
                    github_item(2, "open", &[], 1)
                ]),
            ),
        )
        .get(&github_comments_url(1), response(200, comment.clone()))
        .get(&github_comments_url(2), response(200, comment));
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed both rows");
    assert_eq!(
        load_issue_comment_rows(&mut client, source_id)
            .expect("rows")
            .len(),
        2
    );

    let token = load_issue_state_revision(&mut client, source_id).expect("token");
    assert!(sync_issue_comment_rows(
        &mut client,
        source_id,
        &[],
        &BTreeSet::new(),
        false,
        Utc::now(),
        token,
    )
    .expect("incomplete snapshot")
    .is_some());
    assert_eq!(
        load_issue_comment_rows(&mut client, source_id)
            .expect("rows")
            .len(),
        2,
        "an unstable snapshot must not prune comment rows"
    );
}

#[test]
fn comment_rows_cascade_when_a_source_is_deleted() {
    let Some(url) = test_url() else {
        return;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default()
        .get(
            &github_list_url(),
            response(200, json!([github_item(1, "open", &[], 1)])),
        )
        .get(
            &github_comments_url(1),
            response(
                200,
                json!([{
                    "id": 9,
                    "body": "A long enough human comment.",
                    "author_association": "MEMBER",
                    "user": {"login": "alice"}
                }]),
            ),
        );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed");
    assert_eq!(
        load_issue_comment_rows(&mut client, source_id)
            .expect("rows")
            .len(),
        1
    );
    client
        .execute(
            "DELETE FROM engram_ingest.sources WHERE id = $1",
            &[&source_id],
        )
        .expect("delete source");
    let count: i64 = client
        .query_one(
            "SELECT count(*) FROM engram_ingest.issue_comment_etags WHERE source_id = $1",
            &[&source_id],
        )
        .expect("count")
        .get(0);
    assert_eq!(count, 0);
}

// --- delta polling against the ledger (issue #324) -------------------------

fn github_delta_url() -> String {
    "https://api.github.com/repos/org/repo/issues?state=all&per_page=100&sort=updated&direction=desc&since=2026-01-01T23:59:00Z"
        .to_string()
}

fn setup_delta_client() -> Option<(String, Client)> {
    let Some(url) = test_url() else {
        eprintln!("ENGRAM_INGEST_TEST_DATABASE_URL is not set; skipping Postgres harness");
        return None;
    };
    let mut client = connect(&url).expect("connect");
    let database: String = client
        .query_one("SELECT current_database()", &[])
        .expect("database name")
        .get(0);
    assert_eq!(database, "engram_ingest_test");
    client
        .execute("SELECT pg_advisory_lock($1)", &[&918_273_i64])
        .expect("harness lock");
    migrate(&mut client).expect("migrate");
    truncate(&mut client);
    Some((url, client))
}

#[test]
fn delta_then_full_tombstones_a_removed_issue() {
    let Some((_url, mut client)) = setup_delta_client() else {
        return;
    };
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default().get(
        &github_list_url(),
        response(
            200,
            json!([
                github_item(1, "open", &[], 0),
                github_item(2, "open", &[], 0)
            ]),
        ),
    );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed full");
    let routes = Routes::default()
        .get(
            &github_delta_url(),
            response(200, json!([github_item(1, "open", &[], 0)])),
        )
        .get(&github_comments_url(1), response(200, json!([])));
    let IssueIngestOutcome::Applied { cursor, .. } = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("delta") else {
        panic!("expected delta");
    };
    assert_eq!(cursor.poll_mode, "delta");
    assert_eq!(cursor.item_count, 2);
    let tombstones: i64 = client
        .query_one("SELECT count(*) FROM engram_ingest.tombstones", &[])
        .expect("tombstones")
        .get(0);
    assert_eq!(tombstones, 0);

    force_full_poll(&mut client, source_id);
    let routes = Routes::default().get(
        &github_list_url(),
        response(200, json!([github_item(1, "open", &[], 0)])),
    );
    let IssueIngestOutcome::Applied { cursor, .. } = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("full") else {
        panic!("expected full");
    };
    assert_eq!(cursor.poll_mode, "full");
    assert_eq!(cursor.item_count, 1);
    let reason: String = client
        .query_one(
            "SELECT reason FROM engram_ingest.tombstones WHERE hindsight_document_id = 'repo-issue-2'",
            &[],
        )
        .expect("tombstone")
        .get(0);
    assert_eq!(reason, "issue_removed");
}

#[test]
fn full_interval_elapsed_and_null_full_scan_force_full() {
    let Some((_url, mut client)) = setup_delta_client() else {
        return;
    };
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default().get(
        &github_list_url(),
        response(200, json!([github_item(1, "open", &[], 0)])),
    );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed full");

    // NULL last_full_scan_at (upgrade) runs full once, then the next pass delta.
    client
        .execute(
            "UPDATE engram_ingest.issue_cursors SET last_full_scan_at = NULL WHERE source_id = $1",
            &[&source_id],
        )
        .expect("emulate upgrade");
    let routes = Routes::default().get(
        &github_list_url(),
        response(200, json!([github_item(1, "open", &[], 0)])),
    );
    let IssueIngestOutcome::Applied { cursor, .. } = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("upgrade full") else {
        panic!("expected full");
    };
    assert_eq!(cursor.poll_mode, "full");
    assert_eq!(cursor.effective_limit, Some(100));

    let routes = Routes::default()
        .get(
            &github_delta_url(),
            response(200, json!([github_item(1, "open", &[], 0)])),
        )
        .get(&github_comments_url(1), response(200, json!([])));
    let IssueIngestOutcome::Applied { cursor, .. } = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("delta") else {
        panic!("expected delta");
    };
    assert_eq!(cursor.poll_mode, "delta");

    // The interval alone forces full again.
    client
        .execute(
            "UPDATE engram_ingest.issue_cursors
                SET last_full_scan_at = now() - interval '2 days' WHERE source_id = $1",
            &[&source_id],
        )
        .expect("age full scan");
    let routes = Routes::default().get(
        &github_list_url(),
        response(200, json!([github_item(1, "open", &[], 0)])),
    );
    let IssueIngestOutcome::Applied { cursor, .. } = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("interval full") else {
        panic!("expected full");
    };
    assert_eq!(cursor.poll_mode, "full");
}

#[test]
fn delta_does_not_advance_watermark_on_rate_limit() {
    let Some((_url, mut client)) = setup_delta_client() else {
        return;
    };
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default().get(
        &github_list_url(),
        response(200, json!([github_item(1, "open", &[], 0)])),
    );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed full");
    let before = load_issue_cursor(&mut client, source_id)
        .expect("cursor")
        .expect("row");

    let mut limited = response(429, json!({"message": "rate limited"}));
    limited
        .headers
        .insert("x-ratelimit-remaining".to_string(), "0".to_string());
    let routes = Routes::default().get(&github_delta_url(), limited);
    let error = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect_err("rate limited");
    assert!(matches!(error, IssueIngestError::Poll(_)));
    let after = load_issue_cursor(&mut client, source_id)
        .expect("cursor")
        .expect("row");
    assert_eq!(after.last_updated, before.last_updated);
    assert_eq!(after.status, "error");
    assert_eq!(after.poll_mode, "delta");
    assert!(after.page_etags.is_empty());

    // Retry stays in delta.
    let routes = Routes::default()
        .get(
            &github_delta_url(),
            response(200, json!([github_item(1, "open", &[], 0)])),
        )
        .get(&github_comments_url(1), response(200, json!([])));
    let IssueIngestOutcome::Applied { cursor, .. } = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("delta retry") else {
        panic!("expected delta");
    };
    assert_eq!(cursor.poll_mode, "delta");
}

#[test]
fn limit_or_fingerprint_change_forces_full_and_invalidates_watermark() {
    let Some((_url, mut client)) = setup_delta_client() else {
        return;
    };
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default().get(
        &github_list_url(),
        response(200, json!([github_item(1, "open", &[], 0)])),
    );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed full");

    let mut older = github_item(1, "open", &[], 0);
    older["updated_at"] = json!("2026-01-01T12:00:00Z");
    let changed = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 50);
    let routes = Routes::default().get(&github_list_url_for(50), response(200, json!([older])));
    let IssueIngestOutcome::Applied { cursor, .. } = ingest_issue_stream(
        &mut client,
        source_id,
        &changed,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("limit full") else {
        panic!("expected full");
    };
    assert_eq!(cursor.poll_mode, "full");
    assert_eq!(cursor.effective_limit, Some(50));
    assert_eq!(cursor.last_updated.as_deref(), Some("2026-01-01T12:00:00Z"));
    assert!(
        !routes.saw_if_none_match(),
        "forced full must not replay page ETags"
    );

    client
        .execute(
            "UPDATE engram_ingest.issue_cursors SET fingerprint = 'stale' WHERE source_id = $1",
            &[&source_id],
        )
        .expect("stale fingerprint");
    let routes = Routes::default().get(
        &github_list_url_for(50),
        response(200, json!([github_item(1, "open", &[], 0)])),
    );
    let IssueIngestOutcome::Applied { cursor, .. } = ingest_issue_stream(
        &mut client,
        source_id,
        &changed,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("fingerprint full") else {
        panic!("expected full");
    };
    assert_eq!(cursor.poll_mode, "full");
}

#[test]
fn page_etags_survive_an_idle_delta_and_clear_after_a_changed_delta() {
    let Some((_url, mut client)) = setup_delta_client() else {
        return;
    };
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default().get(
        &github_list_url(),
        response_with_headers(
            200,
            json!([github_item(1, "open", &[], 0)]),
            &[("etag", "\"list-v1\"")],
        ),
    );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed full");
    let seeded = load_issue_cursor(&mut client, source_id)
        .expect("cursor")
        .expect("row");
    assert!(
        !seeded.page_etags.is_empty(),
        "the seed must establish a full-list ETag cache"
    );

    // Idle delta: the boundary item is re-fetched but unchanged, so the full
    // list cache must survive.
    let routes = Routes::default()
        .get(
            &github_delta_url(),
            response(200, json!([github_item(1, "open", &[], 0)])),
        )
        .get(&github_comments_url(1), response(200, json!([])));
    let IssueIngestOutcome::Applied { cursor, .. } = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("idle delta") else {
        panic!("expected delta");
    };
    assert_eq!(cursor.poll_mode, "delta");
    assert!(
        !cursor.page_etags.is_empty(),
        "an unchanged delta must preserve the full-list ETag map"
    );

    // The next full pass can replay the preserved map.
    force_full_poll(&mut client, source_id);
    let routes = Routes::default().etag_304("\"list-v1\"");
    let IssueIngestOutcome::NotModified { cursor, .. } = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("full 304") else {
        panic!("expected not modified");
    };
    assert_eq!(cursor.poll_mode, "full");
    assert!(cursor.last_full_scan_at.is_some());

    // A changed delta invalidates the map so the next full pass gets a body.
    let routes = Routes::default()
        .get(
            &github_delta_url(),
            response(200, json!([github_item(1, "closed", &[], 0)])),
        )
        .get(&github_comments_url(1), response(200, json!([])));
    let IssueIngestOutcome::Applied { cursor, .. } = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("changed delta") else {
        panic!("expected delta");
    };
    assert!(cursor.page_etags.is_empty());
}

#[test]
fn not_modified_full_advances_the_reconcile_clock() {
    let Some((_url, mut client)) = setup_delta_client() else {
        return;
    };
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default().get(
        &github_list_url(),
        response_with_headers(
            200,
            json!([github_item(1, "open", &[], 0)]),
            &[("etag", "\"list-v1\"")],
        ),
    );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed full");
    force_full_poll(&mut client, source_id);
    let routes = Routes::default().etag_304("\"list-v1\"");
    let IssueIngestOutcome::NotModified { cursor, .. } = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("304") else {
        panic!("expected not modified");
    };
    assert_eq!(cursor.poll_mode, "full");
    assert!(cursor.last_full_scan_at.is_some());
}

#[test]
fn migration_v12_backfills_existing_rows() {
    let Some((_url, mut client)) = setup_delta_client() else {
        return;
    };
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    save_issue_cursor(
        &mut client,
        source_id,
        &IssueCursor {
            status: "ok".to_string(),
            ..IssueCursor::default()
        },
        Utc::now(),
    )
    .expect("seed cursor");
    client
        .batch_execute(
            "ALTER TABLE engram_ingest.issue_cursors
                 DROP CONSTRAINT IF EXISTS issue_cursors_poll_mode_check;
             ALTER TABLE engram_ingest.issue_cursors
                 DROP COLUMN poll_mode,
                 DROP COLUMN last_full_scan_at,
                 DROP COLUMN last_delta_item_count,
                 DROP COLUMN effective_limit;
             DELETE FROM engram_ingest.schema_migrations WHERE version = 12;",
        )
        .expect("remove v12 columns");
    migrate(&mut client).expect("reapply v12");
    let row = client
        .query_one(
            "SELECT poll_mode, last_full_scan_at, last_delta_item_count, effective_limit
               FROM engram_ingest.issue_cursors WHERE source_id = $1",
            &[&source_id],
        )
        .expect("backfilled row");
    assert_eq!(row.get::<_, String>(0), "full");
    assert_eq!(row.get::<_, Option<chrono::DateTime<chrono::Utc>>>(1), None);
    assert_eq!(row.get::<_, i32>(2), 0);
    assert_eq!(row.get::<_, Option<i32>>(3), None);
    let error = client
        .execute(
            "UPDATE engram_ingest.issue_cursors SET poll_mode = 'bogus' WHERE source_id = $1",
            &[&source_id],
        )
        .expect_err("CHECK must reject an unknown mode");
    assert_eq!(error.code().map(|code| code.code()), Some("23514"));
}

#[test]
fn failed_escalated_full_records_the_attempted_mode() {
    let Some((_url, mut client)) = setup_delta_client() else {
        return;
    };
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default().get(
        &github_list_url(),
        response(200, json!([github_item(1, "open", &[], 0)])),
    );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed full");
    // The delta returns more items than the saved full count, forcing a full
    // escalation; that full request then fails.
    let routes = Routes::default()
        .get(
            &github_delta_url(),
            response(
                200,
                json!([
                    github_item(1, "open", &[], 0),
                    github_item(2, "open", &[], 0)
                ]),
            ),
        )
        .get(
            &github_list_url(),
            response(500, json!({"message": "boom"})),
        );
    let error = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect_err("escalated full fails");
    assert!(matches!(error, IssueIngestError::Poll(_)));
    let cursor = load_issue_cursor(&mut client, source_id)
        .expect("cursor")
        .expect("row");
    assert_eq!(cursor.status, "error");
    assert_eq!(cursor.poll_mode, "full");
}

#[test]
fn fenced_cursor_writes_preserve_a_newer_cursor() {
    let Some((_url, mut client)) = setup_delta_client() else {
        return;
    };
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let now = Utc::now();
    let mut page_etags = BTreeMap::new();
    page_etags.insert(github_list_url(), "\"list-v1\"".to_string());
    let newer = IssueCursor {
        last_updated: Some("2026-01-02T00:00:00Z".to_string()),
        page_etags,
        status: "ok".to_string(),
        last_full_scan_at: Some(now),
        poll_mode: "full".to_string(),
        ..IssueCursor::default()
    };
    save_issue_cursor(&mut client, source_id, &newer, now).expect("newer cursor");
    let revision = load_issue_state_revision(&mut client, source_id).expect("revision");

    record_issue_cursor_error(
        &mut client,
        source_id,
        now + chrono::Duration::seconds(5),
        "stale failure",
        "full",
        true,
        revision + 1,
    )
    .expect("fenced error");
    let applied = save_issue_cursor_if_current(
        &mut client,
        source_id,
        &IssueCursor {
            last_updated: Some("2026-01-01T00:00:00Z".to_string()),
            status: "ok".to_string(),
            ..IssueCursor::default()
        },
        now + chrono::Duration::seconds(5),
        revision + 1,
    )
    .expect("fenced save");
    assert!(!applied);
    assert!(invalidate_issue_cursor_caches(
        &mut client,
        source_id,
        now + chrono::Duration::seconds(5),
        revision + 1,
    )
    .expect("fenced invalidation")
    .is_none());

    let cursor = load_issue_cursor(&mut client, source_id)
        .expect("cursor")
        .expect("row");
    assert_eq!(cursor.status, "ok");
    assert_eq!(cursor.last_updated.as_deref(), Some("2026-01-02T00:00:00Z"));
    assert!(!cursor.page_etags.is_empty());
}

#[test]
fn cold_start_applies_and_advances_three_fenced_revisions() {
    let Some((_url, mut client)) = setup_delta_client() else {
        return;
    };
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default().get(
        &github_list_url(),
        response(200, json!([github_item(1, "open", &[], 0)])),
    );
    let IssueIngestOutcome::Applied { cursor, .. } = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("cold start") else {
        panic!("expected an applied snapshot");
    };
    assert_eq!(cursor.status, "ok");
    assert_eq!(
        load_issue_state_revision(&mut client, source_id).expect("revision"),
        3,
        "invalidate, comment sync, and the final save each advance one revision"
    );
}

#[test]
fn upgrade_row_at_revision_zero_applies_and_advances() {
    let Some((_url, mut client)) = setup_delta_client() else {
        return;
    };
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    save_issue_cursor(
        &mut client,
        source_id,
        &IssueCursor {
            fingerprint: Some(stream_fingerprint(&stream)),
            last_updated: Some("2026-01-01T00:00:00Z".to_string()),
            status: "ok".to_string(),
            ..IssueCursor::default()
        },
        Utc::now(),
    )
    .expect("pre-upgrade cursor");
    assert_eq!(
        load_issue_state_revision(&mut client, source_id).expect("revision"),
        0
    );
    let routes = Routes::default().get(
        &github_list_url(),
        response(200, json!([github_item(1, "open", &[], 0)])),
    );
    let IssueIngestOutcome::Applied { cursor, .. } = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("upgrade full") else {
        panic!("expected an applied snapshot");
    };
    assert!(
        cursor.page_etags.is_empty(),
        "the bootstrap must fetch bodies"
    );
    assert_eq!(
        load_issue_state_revision(&mut client, source_id).expect("revision"),
        3
    );
}

#[test]
fn cold_error_writes_are_revision_bumped_and_not_overwritten() {
    let Some((_url, mut client)) = setup_delta_client() else {
        return;
    };
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let now = Utc::now();
    record_issue_cursor_error(
        &mut client,
        source_id,
        now,
        "first failure",
        "full",
        true,
        0,
    )
    .expect("first cold failure");
    assert_eq!(
        load_issue_state_revision(&mut client, source_id).expect("revision"),
        1
    );
    record_issue_cursor_error(
        &mut client,
        source_id,
        now,
        "second failure",
        "delta",
        false,
        0,
    )
    .expect("stale cold failure");
    let cursor = load_issue_cursor(&mut client, source_id)
        .expect("cursor")
        .expect("row");
    assert_eq!(cursor.poll_mode, "full");
    assert_eq!(cursor.last_error.as_deref(), Some("first failure"));
    record_issue_cursor_error(
        &mut client,
        source_id,
        now,
        "second failure",
        "delta",
        false,
        1,
    )
    .expect("current failure");
    let cursor = load_issue_cursor(&mut client, source_id)
        .expect("cursor")
        .expect("row");
    assert_eq!(cursor.poll_mode, "delta");
    assert_eq!(
        load_issue_state_revision(&mut client, source_id).expect("revision"),
        2
    );
}

#[test]
fn sync_comment_rows_rejects_a_stale_revision() {
    let Some((_url, mut client)) = setup_delta_client() else {
        return;
    };
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    save_issue_cursor(&mut client, source_id, &IssueCursor::default(), Utc::now()).expect("cursor");
    assert!(sync_issue_comment_rows(
        &mut client,
        source_id,
        &[],
        &BTreeSet::new(),
        false,
        Utc::now(),
        1,
    )
    .expect("stale sync")
    .is_none());
    assert_eq!(
        load_issue_state_revision(&mut client, source_id).expect("revision"),
        0
    );
    assert!(sync_issue_comment_rows(
        &mut client,
        source_id,
        &[],
        &BTreeSet::new(),
        false,
        Utc::now(),
        0,
    )
    .expect("current sync")
    .is_some());
    assert_eq!(
        load_issue_state_revision(&mut client, source_id).expect("revision"),
        1
    );
}

#[test]
fn delta_rate_limit_preserves_the_full_page_etag_cache() {
    let Some((_url, mut client)) = setup_delta_client() else {
        return;
    };
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default().get(
        &github_list_url(),
        response_with_headers(
            200,
            json!([github_item(1, "open", &[], 0)]),
            &[("etag", "\"list-v1\"")],
        ),
    );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed full");
    let before = load_issue_cursor(&mut client, source_id)
        .expect("cursor")
        .expect("row");
    assert!(!before.page_etags.is_empty());

    let mut limited = response(429, json!({"message": "rate limited"}));
    limited
        .headers
        .insert("retry-after".to_string(), "9".to_string());
    let routes = Routes::default().get(&github_delta_url(), limited);
    let error = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect_err("rate limited delta");
    assert!(matches!(error, IssueIngestError::Poll(_)));
    let after = load_issue_cursor(&mut client, source_id)
        .expect("cursor")
        .expect("row");
    assert_eq!(after.status, "error");
    assert_eq!(after.poll_mode, "delta");
    assert_eq!(after.page_etags, before.page_etags);
}

#[test]
fn post_upgrade_bootstrap_ignores_the_page_etag_cache() {
    let Some((_url, mut client)) = setup_delta_client() else {
        return;
    };
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default().get(
        &github_list_url(),
        response_with_headers(
            200,
            json!([github_item(1, "open", &[], 0)]),
            &[("etag", "\"list-v1\"")],
        ),
    );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed full");
    client
        .execute(
            "UPDATE engram_ingest.issue_cursors
                SET last_full_scan_at = NULL, effective_limit = NULL
              WHERE source_id = $1",
            &[&source_id],
        )
        .expect("emulate v11 cursor");

    let routes = Routes::default().etag_304("\"list-v1\"").get(
        &github_list_url(),
        response_with_headers(
            200,
            json!([github_item(1, "open", &[], 0)]),
            &[("etag", "\"list-v2\"")],
        ),
    );
    let IssueIngestOutcome::Applied { cursor, .. } = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("bootstrap full") else {
        panic!("a bootstrap full must fetch bodies");
    };
    assert!(!routes.saw_if_none_match());
    assert!(cursor.page_etags.is_empty());
}

#[test]
fn final_cursor_save_losing_the_fence_keeps_the_newer_cursor() {
    let Some((_url, mut client)) = setup_delta_client() else {
        return;
    };
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default().get(
        &github_list_url(),
        response(200, json!([github_item(1, "open", &[], 0)])),
    );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed full");
    force_full_poll(&mut client, source_id);

    client
        .batch_execute(
            "CREATE OR REPLACE FUNCTION engram_ingest.test_final_sentinel()
             RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 IF OLD.status = 'applying' AND NEW.status = 'applying'
                    AND OLD.state_revision <> NEW.state_revision THEN
                     NEW.last_updated := '2027-01-01T00:00:00Z';
                     NEW.page_etags := '{\"sentinel\":\"1\"}'::jsonb;
                 END IF;
                 RETURN NEW;
             END $$;
             CREATE OR REPLACE FUNCTION engram_ingest.test_final_suppress()
             RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 IF OLD.status = 'applying' AND NEW.status = 'ok' THEN
                     RETURN NULL;
                 END IF;
                 RETURN NEW;
             END $$;
             DROP TRIGGER IF EXISTS test_final_sentinel ON engram_ingest.issue_cursors;
             DROP TRIGGER IF EXISTS test_final_suppress ON engram_ingest.issue_cursors;
             CREATE TRIGGER test_final_sentinel
                 BEFORE UPDATE ON engram_ingest.issue_cursors
                 FOR EACH ROW
                 WHEN (current_setting('application_name') = 'test-final-save')
                 EXECUTE FUNCTION engram_ingest.test_final_sentinel();
             CREATE TRIGGER test_final_suppress
                 BEFORE UPDATE ON engram_ingest.issue_cursors
                 FOR EACH ROW
                 WHEN (current_setting('application_name') = 'test-final-save')
                 EXECUTE FUNCTION engram_ingest.test_final_suppress();",
        )
        .expect("final-save triggers");
    client
        .execute("SET application_name = 'test-final-save'", &[])
        .expect("test application name");

    let routes = Routes::default().get(
        &github_list_url(),
        response(200, json!([github_item(1, "closed", &[], 0)])),
    );
    let IssueIngestOutcome::Applied { cursor, .. } = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("fenced full") else {
        panic!("the documents were applied even though the cursor save lost");
    };
    assert_eq!(cursor.last_updated.as_deref(), Some("2027-01-01T00:00:00Z"));
    assert_eq!(
        cursor.page_etags.get("sentinel").map(String::as_str),
        Some("1")
    );

    client
        .batch_execute(
            "DROP TRIGGER IF EXISTS test_final_sentinel ON engram_ingest.issue_cursors;
             DROP TRIGGER IF EXISTS test_final_suppress ON engram_ingest.issue_cursors;
             DROP FUNCTION IF EXISTS engram_ingest.test_final_sentinel();
             DROP FUNCTION IF EXISTS engram_ingest.test_final_suppress();",
        )
        .expect("drop final-save triggers");
}

struct SequenceTransport {
    responses: Mutex<VecDeque<HttpResponse>>,
}

impl HttpTransport for SequenceTransport {
    fn get(&self, url: &str, _headers: &[(&str, String)]) -> Result<HttpResponse, PollError> {
        self.responses
            .lock()
            .expect("sequence")
            .pop_front()
            .ok_or_else(|| PollError::Invalid(format!("no sequenced response for {url}")))
    }

    fn post_json(
        &self,
        url: &str,
        _headers: &[(&str, String)],
        _body: &Value,
    ) -> Result<HttpResponse, PollError> {
        Err(PollError::Invalid(format!(
            "unexpected POST in sequence for {url}"
        )))
    }
}

struct BumpOnce {
    routes: Routes,
    client: Mutex<Client>,
    source_id: i64,
    bumped: Mutex<bool>,
}

impl HttpTransport for BumpOnce {
    fn get(&self, url: &str, headers: &[(&str, String)]) -> Result<HttpResponse, PollError> {
        let mut bumped = self.bumped.lock().expect("bump flag");
        if !*bumped {
            *bumped = true;
            self.client
                .lock()
                .expect("bump client")
                .execute(
                    "UPDATE engram_ingest.issue_cursors
                        SET state_revision = state_revision + 1
                      WHERE source_id = $1",
                    &[&self.source_id],
                )
                .expect("bump revision");
        }
        drop(bumped);
        HttpTransport::get(&self.routes, url, headers)
    }

    fn post_json(
        &self,
        url: &str,
        headers: &[(&str, String)],
        body: &Value,
    ) -> Result<HttpResponse, PollError> {
        HttpTransport::post_json(&self.routes, url, headers, body)
    }
}

#[test]
fn pre_apply_fence_loss_returns_superseded_without_applying() {
    let Some((url, mut client)) = setup_delta_client() else {
        return;
    };
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default().get(
        &github_list_url(),
        response(200, json!([github_item(1, "open", &[], 0)])),
    );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed full");
    let before = load_issue_cursor(&mut client, source_id)
        .expect("cursor")
        .expect("row");
    let jobs_before = job_rows(&mut client).len();

    let bump_client = connect(&url).expect("bump connection");
    let transport = BumpOnce {
        routes: Routes::default()
            .get(
                &github_delta_url(),
                response(200, json!([github_item(1, "open", &[], 0)])),
            )
            .get(&github_comments_url(1), response(200, json!([]))),
        client: Mutex::new(bump_client),
        source_id,
        bumped: Mutex::new(false),
    };
    let outcome = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &transport,
        "token",
        Utc::now(),
    )
    .expect("superseded poll");
    assert!(matches!(outcome, IssueIngestOutcome::Superseded));
    assert_eq!(job_rows(&mut client).len(), jobs_before);
    let after = load_issue_cursor(&mut client, source_id)
        .expect("cursor")
        .expect("row");
    assert_eq!(after.last_updated, before.last_updated);
    assert_eq!(
        load_issue_state_revision(&mut client, source_id).expect("revision"),
        4,
        "the concurrent bump wins and the stale pass writes nothing"
    );
}

#[test]
fn unstable_full_walk_keeps_the_last_verified_counts() {
    let Some((_url, mut client)) = setup_delta_client() else {
        return;
    };
    let stream = IssueStream::github("p", "p-issues", "org/repo", GitHubKind::Issue, None, 100);
    let source_id = seed_source(&mut client, &stream);
    let routes = Routes::default().get(
        &github_list_url(),
        response(
            200,
            json!([
                github_item(1, "open", &[], 0),
                github_item(2, "open", &[], 0),
                github_item(3, "open", &[], 0)
            ]),
        ),
    );
    ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &routes,
        "token",
        Utc::now(),
    )
    .expect("seed full");
    let seeded = load_issue_cursor(&mut client, source_id)
        .expect("cursor")
        .expect("row");
    assert_eq!(seeded.item_count, 3);
    force_full_poll(&mut client, source_id);

    let page_two = format!("{}&page=2", github_list_url());
    let mut first_page = response(200, json!([github_item(1, "open", &[], 0)]));
    first_page
        .headers
        .insert("link".to_string(), format!("<{page_two}>; rel=\"next\""));
    let mut first_page_again = response(200, json!([github_item(1, "open", &[], 0)]));
    first_page_again
        .headers
        .insert("link".to_string(), format!("<{page_two}>; rel=\"next\""));
    // The first walk sees one item; the verification walk sees two. The
    // sequence transport preserves both walks instead of URL-keyed overwrites.
    let transport = SequenceTransport {
        responses: Mutex::new(VecDeque::from([
            first_page,
            response(200, json!([])),
            first_page_again,
            response(200, json!([github_item(2, "open", &[], 0)])),
        ])),
    };
    let IssueIngestOutcome::Applied { cursor, .. } = ingest_issue_stream(
        &mut client,
        source_id,
        &stream,
        &transport,
        "token",
        Utc::now(),
    )
    .expect("unstable full") else {
        panic!("expected an applied snapshot");
    };
    assert_eq!(
        cursor.item_count, 3,
        "an unverified walk must not replace the last verified count"
    );
    assert_eq!(
        cursor.page_count, 1,
        "an unverified walk must not replace the last verified page count"
    );
}
