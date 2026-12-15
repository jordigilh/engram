//! Postgres implementation of the ingestion ledger.
//!
//! The store is synchronous: ingestion workers own a `postgres::Client` and
//! call these functions from their worker thread. All multi-row mutations run
//! in one transaction, and job claims use `FOR UPDATE SKIP LOCKED`.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, Utc};
use postgres::{Client, NoTls};
use serde_json::Value;

use crate::audit::IngestEvent;
use crate::hashing::{ContentHash, HashError};
use crate::issues::short_repo;
use crate::jobs::RETRY_BASE_MS;
use crate::ledger::{
    is_valid_bank_id, Manifest, ManifestChunk, ManifestDocument, RecordState, SourceRecord,
    MIGRATIONS,
};
use crate::reconcile::Reconciliation;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Postgres(#[from] postgres::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Hash(#[from] HashError),
    #[error("the job lease is not held by this owner")]
    LeaseNotHeld,
    #[error("unknown ledger state: {0}")]
    InvalidState(String),
    #[error("ledger schema is missing {0}; recreate the unreleased engram_ingest schema")]
    MigrationMismatch(String),
    #[error("ledger schema guard: {0}")]
    MigrationGuard(String),
    #[error("source bank id {0:?} is not a valid Hindsight bank id")]
    InvalidBank(String),
    #[error("source bank id cannot change from {0:?} to another bank")]
    BankChanged(String),
    #[error("scan has conflicting live paths for document id {0}")]
    ScanConflict(String),
    #[error("reconciliation is based on an obsolete source revision; reload the manifest")]
    StaleReconciliation,
    #[error("the provider snapshot predates a newer ledger commit for this source")]
    StaleSnapshot,
}

/// Recovery selection window. Startup and runtime passes use the same value so
/// the pagination loop and SQL limits cannot drift apart.
pub const RECOVERY_BATCH: usize = 500;

/// Counts from one recovery pass. `stranded` leases belong to a bank that is
/// not configured in the running worker; they are requeued without consuming an
/// attempt so repeated restarts cannot exhaust their retry budget.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub requeued: usize,
    pub dead: usize,
    pub stranded: usize,
    pub scanned: usize,
}

impl RecoveryReport {
    pub fn is_empty(self) -> bool {
        self.requeued == 0 && self.dead == 0 && self.stranded == 0
    }

    pub fn merge(&mut self, other: Self) {
        self.requeued += other.requeued;
        self.dead += other.dead;
        self.stranded += other.stranded;
        self.scanned += other.scanned;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailDisposition {
    RetryScheduled,
    Dead,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplySummary {
    pub retained_files: usize,
    pub retained_chunks: usize,
    pub deleted_chunks: usize,
    pub tombstoned_files: usize,
    pub jobs_created: usize,
    /// Item classification for audit metrics.
    pub created_files: usize,
    pub updated_files: usize,
    pub unchanged_files: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClaimedJob {
    pub job_id: i64,
    pub owner: String,
    pub token: String,
    pub bank_id: String,
    pub kind: String,
    pub payload: Value,
    pub expires_at: DateTime<Utc>,
}

pub fn connect(url: &str) -> Result<Client, StoreError> {
    Ok(Client::connect(url, NoTls)?)
}

pub fn migrate(client: &mut Client) -> Result<(), StoreError> {
    // The v3 DDL and the NOT NULL guard take ACCESS EXCLUSIVE locks. A live
    // writer may briefly block them, so migrations get a generous lock and
    // statement budget separate from the worker statement timeouts.
    client.batch_execute("SET lock_timeout = '60s'; SET statement_timeout = 0")?;
    let mut transaction = client.transaction()?;
    transaction.execute("SELECT pg_advisory_xact_lock($1)", &[&918_274_i64])?;
    transaction.batch_execute(
        "CREATE SCHEMA IF NOT EXISTS engram_ingest;
         CREATE TABLE IF NOT EXISTS engram_ingest.schema_migrations (
             version bigint PRIMARY KEY,
             applied_at timestamptz NOT NULL DEFAULT now()
         );",
    )?;
    let applied: Vec<i64> = transaction
        .query("SELECT version FROM engram_ingest.schema_migrations", &[])?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    let known: std::collections::BTreeSet<i64> = MIGRATIONS
        .iter()
        .map(|migration| migration.version)
        .collect();
    if let Some(unknown) = applied.iter().find(|version| !known.contains(version)) {
        return Err(StoreError::MigrationMismatch(format!(
            "database records unembedded migration version {unknown}"
        )));
    }
    for migration in MIGRATIONS {
        if applied.contains(&migration.version) {
            continue;
        }
        transaction.batch_execute(migration.sql)?;
        transaction.execute(
            "INSERT INTO engram_ingest.schema_migrations (version) VALUES ($1)",
            &[&migration.version],
        )?;
    }
    transaction.commit()?;

    // v3 deliberately adds the bank columns as nullable so this guard can fail
    // cleanly when an existing source has no explicit bank. The operator sets
    // it in their own connection and reruns migrate().
    enforce_bank_columns(client)?;

    // `CREATE TABLE IF NOT EXISTS` cannot upgrade a table created by an
    // earlier, unreleased shape of this migration. Fail loudly instead of
    // failing later in `load_manifest`.
    for (table, column) in [
        ("chunks", "source_id"),
        ("chunks", "generation"),
        ("chunks", "retain_revision"),
        ("chunks", "last_retain_sha256"),
        ("jobs", "dedupe_key"),
        ("jobs", "generation"),
        ("jobs", "last_error_class"),
        ("jobs", "bank_id"),
        ("leases", "token"),
        ("sources", "revision"),
        ("sources", "last_plan_fingerprint"),
        ("sources", "bank_id"),
        ("sources", "source_kind"),
        ("issue_cursors", "etag"),
        ("issue_cursors", "fingerprint"),
        ("issue_cursors", "status"),
        ("issue_cursors", "page_etags"),
        ("issue_cursors", "last_comment_sweep_at"),
        ("issue_cursors", "state_revision"),
        ("issue_cursors", "poll_mode"),
        ("issue_cursors", "last_full_scan_at"),
        ("issue_cursors", "last_delta_item_count"),
        ("issue_cursors", "effective_limit"),
        ("issue_comment_etags", "source_id"),
        ("issue_comment_etags", "item_key"),
        ("issue_comment_etags", "fingerprint"),
        ("issue_comment_etags", "page_etags"),
        ("issue_comment_etags", "payload"),
        ("issue_comment_etags", "comment_count"),
        ("tombstones", "generation"),
        ("transcript_watermarks", "message_count"),
        ("transcript_watermarks", "relative_path"),
        ("transcript_watermarks", "prefix_sha256"),
        ("transcript_watermarks", "observed_message_count"),
        ("transcript_watermarks", "observed_prefix_sha256"),
        ("transcript_windows", "transcript_id"),
        ("transcript_windows", "relative_path"),
        ("transcript_windows", "status"),
        ("transcript_windows", "invalidation_state"),
    ] {
        let exists: bool = client
            .query_one(
                "SELECT EXISTS (
                     SELECT 1 FROM information_schema.columns
                      WHERE table_schema = 'engram_ingest'
                        AND table_name = $1 AND column_name = $2)",
                &[&table, &column],
            )?
            .get(0);
        if !exists {
            return Err(StoreError::MigrationMismatch(format!("{table}.{column}")));
        }
    }
    // Column presence is not enough: dedupe and isolation rely on the unique
    // constraints and the partial lease index, which `CREATE TABLE IF NOT
    // EXISTS` does not add to a pre-existing table.
    for (table, constraint) in [
        ("documents", "documents_source_path_key"),
        ("chunks", "chunks_source_document_key"),
        ("chunks", "chunks_document_chunk_key"),
        ("jobs", "jobs_source_dedupe_key"),
        ("sources", "sources_bank_id_format"),
        ("sources", "sources_source_kind_check"),
        ("tombstones", "tombstones_reason_check"),
        ("jobs", "jobs_bank_id_format"),
        ("tombstones", "tombstones_generation_key"),
        ("issue_cursors", "issue_cursors_poll_mode_check"),
    ] {
        let exists: bool = client
            .query_one(
                "SELECT EXISTS (
                     SELECT 1 FROM pg_constraint c
                       JOIN pg_class t ON t.oid = c.conrelid
                       JOIN pg_namespace n ON n.oid = t.relnamespace
                      WHERE n.nspname = 'engram_ingest'
                        AND t.relname = $1 AND c.conname = $2)",
                &[&table, &constraint],
            )?
            .get(0);
        if !exists {
            return Err(StoreError::MigrationMismatch(format!(
                "{table} constraint {constraint}"
            )));
        }
    }
    let source_kind_definition: Option<String> = client
        .query_opt(
            "SELECT pg_get_constraintdef(c.oid)
               FROM pg_constraint c
               JOIN pg_class t ON t.oid = c.conrelid
               JOIN pg_namespace n ON n.oid = t.relnamespace
              WHERE n.nspname = 'engram_ingest'
                AND t.relname = 'sources'
                AND c.conname = 'sources_source_kind_check'",
            &[],
        )?
        .map(|row| row.get(0));
    let source_kind_definition = source_kind_definition.ok_or_else(|| {
        StoreError::MigrationMismatch("sources.sources_source_kind_check".to_string())
    })?;
    if !source_kind_definition.contains("github_discussion")
        || !source_kind_definition.contains("github_board")
        || !source_kind_definition.contains("transcript")
    {
        return Err(StoreError::MigrationMismatch(
            "sources_source_kind_check is missing discussion/board/transcript kinds".to_string(),
        ));
    }
    let tombstone_reason_definition: Option<String> = client
        .query_opt(
            "SELECT pg_get_constraintdef(c.oid)
               FROM pg_constraint c
               JOIN pg_class t ON t.oid = c.conrelid
               JOIN pg_namespace n ON n.oid = t.relnamespace
              WHERE n.nspname = 'engram_ingest'
                AND t.relname = 'tombstones'
                AND c.conname = 'tombstones_reason_check'",
            &[],
        )?
        .map(|row| row.get(0));
    let tombstone_reason_definition = tombstone_reason_definition.ok_or_else(|| {
        StoreError::MigrationMismatch("tombstones.tombstones_reason_check".to_string())
    })?;
    if !tombstone_reason_definition.contains("transcript_removed") {
        return Err(StoreError::MigrationMismatch(
            "tombstones_reason_check is missing transcript_removed".to_string(),
        ));
    }
    for table in ["sources", "jobs"] {
        let not_null: bool = client
            .query_one(
                "SELECT a.attnotnull
                   FROM pg_attribute a
                   JOIN pg_class t ON t.oid = a.attrelid
                   JOIN pg_namespace n ON n.oid = t.relnamespace
                  WHERE n.nspname = 'engram_ingest'
                    AND t.relname = $1 AND a.attname = 'bank_id'",
                &[&table],
            )?
            .get(0);
        if !not_null {
            return Err(StoreError::MigrationMismatch(format!(
                "{table}.bank_id must be NOT NULL"
            )));
        }
    }
    for index in [
        "jobs_bank_pending_idx",
        "jobs_one_leased_per_bank_document_idx",
        "transcript_windows_watermark_idx",
    ] {
        let exists: bool = client
            .query_one(
                "SELECT EXISTS (
                     SELECT 1 FROM pg_indexes
                      WHERE schemaname = 'engram_ingest'
                        AND indexname = $1)",
                &[&index],
            )?
            .get(0);
        if !exists {
            return Err(StoreError::MigrationMismatch(index.to_string()));
        }
    }
    let lease_index_shape: bool = client
        .query_one(
            r#"SELECT COALESCE((
                   SELECT i.indisunique
                      AND i.indisvalid
                      AND i.indnkeyatts = 2
                      AND i.indrelid = 'engram_ingest.jobs'::regclass
                      AND pg_get_expr(i.indpred, i.indrelid) = '(state = ''leased''::text)'
                      AND (
                          SELECT array_agg(a.attname ORDER BY k.ord)
                            FROM unnest(i.indkey) WITH ORDINALITY k(attnum, ord)
                            JOIN pg_attribute a
                              ON a.attrelid = i.indrelid AND a.attnum = k.attnum
                           WHERE k.ord <= i.indnkeyatts
                      ) = ARRAY['bank_id', 'hindsight_document_id']::name[]
                     FROM pg_index i
                     JOIN pg_class c ON c.oid = i.indexrelid
                     JOIN pg_namespace n ON n.oid = c.relnamespace
                    WHERE n.nspname = 'engram_ingest'
                      AND c.relname = 'jobs_one_leased_per_bank_document_idx'
               ), false)"#,
            &[],
        )?
        .get(0);
    if !lease_index_shape {
        return Err(StoreError::MigrationMismatch(
            "jobs_one_leased_per_bank_document_idx shape".to_string(),
        ));
    }
    Ok(())
}

/// Add the v3 bank columns as nullable, then make them NOT NULL once every
/// existing row has an explicit value. The fast path skips the table locks on
/// every later startup.
fn enforce_bank_columns(client: &mut Client) -> Result<(), StoreError> {
    let ready: bool = client
        .query_one(
            "SELECT COALESCE(bool_and(a.attnotnull), false)
               FROM pg_attribute a
               JOIN pg_class t ON t.oid = a.attrelid
               JOIN pg_namespace n ON n.oid = t.relnamespace
              WHERE n.nspname = 'engram_ingest'
                AND t.relname IN ('sources', 'jobs')
                AND a.attname = 'bank_id'
                AND NOT a.attisdropped",
            &[],
        )?
        .get(0);
    if ready {
        return Ok(());
    }

    let mut transaction = client.transaction()?;
    transaction.batch_execute("SET LOCAL lock_timeout = '60s'")?;
    transaction.execute("SELECT pg_advisory_xact_lock($1)", &[&918_274_i64])?;
    transaction.batch_execute(
        "LOCK TABLE engram_ingest.sources, engram_ingest.jobs IN ACCESS EXCLUSIVE MODE",
    )?;

    let null_sources: i64 = transaction
        .query_one(
            "SELECT count(*) FROM engram_ingest.sources WHERE bank_id IS NULL",
            &[],
        )?
        .get(0);
    if null_sources > 0 {
        transaction.rollback()?;
        return Err(StoreError::MigrationGuard(format!(
            "sources.bank_id is unset for {null_sources} source(s); set it explicitly, then rerun migrate()"
        )));
    }

    // The bank-wide unique index may block the bank backfill if two sources
    // produce the same bank document. Drop it, backfill, dedupe, then rebuild.
    transaction.batch_execute(
        "DROP INDEX IF EXISTS engram_ingest.jobs_one_leased_per_bank_document_idx",
    )?;
    let backfill = transaction.execute(
        "UPDATE engram_ingest.jobs j
            SET bank_id = s.bank_id
           FROM engram_ingest.sources s
          WHERE j.source_id = s.id
            AND j.bank_id IS NULL",
        &[],
    );
    if let Err(error) = backfill {
        if error.code() == Some(&postgres::error::SqlState::UNIQUE_VIOLATION) {
            transaction.rollback()?;
            return Err(StoreError::MigrationGuard(
                "duplicate leased jobs for one bank document; rerun migrate() to requeue the surplus"
                    .to_string(),
            ));
        }
        return Err(StoreError::Postgres(error));
    }
    let null_jobs: i64 = transaction
        .query_one(
            "SELECT count(*) FROM engram_ingest.jobs WHERE bank_id IS NULL",
            &[],
        )?
        .get(0);
    if null_jobs > 0 {
        transaction.rollback()?;
        return Err(StoreError::MigrationGuard(format!(
            "jobs.bank_id is unset for {null_jobs} job(s); rerun migrate() after sources.bank_id is set"
        )));
    }

    // v4 could not build the bank-wide lease index while bank ids were NULL.
    // Now that the backfill is complete, refuse to revoke live duplicate
    // leases (that would let a stale in-flight write overtake a requeued job).
    let live_duplicates: i64 = transaction
        .query_one(
            "SELECT count(*) FROM (
                 SELECT 1
                   FROM engram_ingest.jobs j
                   JOIN engram_ingest.leases l ON l.job_id = j.id
                  WHERE j.state = 'leased'
                    AND l.expires_at > now()
                  GROUP BY j.bank_id, j.hindsight_document_id
                 HAVING count(*) > 1
             ) duplicates",
            &[],
        )?
        .get(0);
    if live_duplicates > 0 {
        transaction.rollback()?;
        return Err(StoreError::MigrationGuard(format!(
            "live duplicate leases exist for {live_duplicates} bank document(s); stop ingest workers, let leases expire or drain them, then rerun migrate()"
        )));
    }

    transaction.batch_execute(
        "WITH ranked AS (
             SELECT j.id, l.expires_at,
                    row_number() OVER (
                        PARTITION BY j.bank_id, j.hindsight_document_id
                        ORDER BY (l.expires_at > now()) DESC, j.id ASC
                    ) AS rank
               FROM engram_ingest.jobs j
               JOIN engram_ingest.leases l ON l.job_id = j.id
              WHERE j.state = 'leased'
         ),
         deleted AS (
             DELETE FROM engram_ingest.leases l
              USING ranked r
              WHERE l.job_id = r.id AND r.rank > 1 AND r.expires_at <= now()
             RETURNING l.job_id
         )
         UPDATE engram_ingest.jobs j
            SET state = 'pending', run_after = now(),
                last_error = 'duplicate lease requeued by bank-document migration',
                last_error_class = 'transient', updated_at = now()
           FROM deleted d
          WHERE j.id = d.job_id;
         CREATE UNIQUE INDEX IF NOT EXISTS jobs_one_leased_per_bank_document_idx
             ON engram_ingest.jobs (bank_id, hindsight_document_id)
             WHERE state = 'leased';
         DROP INDEX IF EXISTS engram_ingest.jobs_one_leased_per_document_idx;",
    )?;

    let error = transaction
        .batch_execute(
            "ALTER TABLE engram_ingest.sources ALTER COLUMN bank_id SET NOT NULL;
             ALTER TABLE engram_ingest.jobs ALTER COLUMN bank_id SET NOT NULL;",
        )
        .err();
    if let Some(error) = error {
        if error.code() == Some(&postgres::error::SqlState::NOT_NULL_VIOLATION) {
            transaction.rollback()?;
            return Err(StoreError::MigrationGuard(
                "a concurrent writer inserted a null bank id; rerun migrate()".to_string(),
            ));
        }
        return Err(StoreError::Postgres(error));
    }
    transaction.commit()?;
    Ok(())
}

pub fn upsert_source(client: &mut Client, source: &SourceRecord) -> Result<i64, StoreError> {
    if !is_valid_bank_id(&source.bank_id) {
        return Err(StoreError::InvalidBank(source.bank_id.clone()));
    }
    let mut transaction = client.transaction()?;
    let row = transaction.query_opt(
        "INSERT INTO engram_ingest.sources
             (project, tag, root, bank_id, docs_include, docs_exclude, document_format, source_kind)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         ON CONFLICT (project, tag, root) DO UPDATE SET
             docs_include = EXCLUDED.docs_include,
             docs_exclude = EXCLUDED.docs_exclude,
             document_format = EXCLUDED.document_format,
             source_kind = EXCLUDED.source_kind,
             updated_at = now()
         WHERE engram_ingest.sources.bank_id = EXCLUDED.bank_id
         RETURNING id",
        &[
            &source.project,
            &source.tag,
            &source.root,
            &source.bank_id,
            &source.docs_include,
            &source.docs_exclude,
            &source.document_format,
            &source.source_kind,
        ],
    )?;
    let Some(row) = row else {
        let existing: Option<String> = transaction
            .query_opt(
                "SELECT bank_id FROM engram_ingest.sources
                  WHERE project = $1 AND tag = $2 AND root = $3",
                &[&source.project, &source.tag, &source.root],
            )?
            .map(|row| row.get(0));
        transaction.rollback()?;
        return Err(StoreError::BankChanged(
            existing.unwrap_or_else(|| "<unknown>".to_string()),
        ));
    };
    let id = row.get(0);
    transaction.commit()?;
    Ok(id)
}

/// Append one ingest audit event (issue #263 / C5). The table trigger refuses
/// updates and ordinary deletes; retention goes through [`prune_ingest_events`].
/// Register one issue stream after proving that no other project in the same
/// bank already owns a repository that shortens to the same document-id stem.
///
/// `short_repo` keeps only the last path segment, so `alpha/widget` and
/// `beta/widget` would both produce `widget-issue-1`. Config validation can
/// only see the streams selected by one process; two per-project services can
/// share a bank. This check is ledger-backed and takes a transaction-scoped
/// advisory lock on the bank + short name, so concurrent starts cannot both
/// pass before either inserts.
pub fn upsert_issue_source(
    client: &mut Client,
    source: &SourceRecord,
    repo: Option<&str>,
) -> Result<i64, StoreError> {
    let Some(repo) = repo.filter(|repo| !repo.is_empty()) else {
        return upsert_source(client, source);
    };
    let short = short_repo(repo);
    let lock_key = format!("{}:{}", source.bank_id, short);
    client.batch_execute("BEGIN")?;
    let result = (|| {
        client.execute(
            "SELECT pg_advisory_xact_lock(hashtext($1)::bigint)",
            &[&lock_key],
        )?;
        let existing = client.query(
            "SELECT root FROM engram_ingest.sources
              WHERE bank_id = $1 AND project <> $2
                AND source_kind IN ('github_issue', 'github_pr', 'github_discussion')",
            &[&source.bank_id, &source.project],
        )?;
        for row in existing {
            let root: String = row.get(0);
            let Some(existing_repo) = repo_from_source_root(&root) else {
                continue;
            };
            if short_repo(&existing_repo).eq_ignore_ascii_case(&short)
                && !existing_repo.eq_ignore_ascii_case(repo)
            {
                return Err(StoreError::ScanConflict(format!(
                    "repositories {existing_repo:?} and {repo:?} in bank {:?} both shorten to                      {short:?}; their document ids would collide",
                    source.bank_id
                )));
            }
        }
        upsert_source(client, source)
    })();
    match result {
        Ok(id) => {
            client.batch_execute("COMMIT")?;
            Ok(id)
        }
        Err(error) => {
            let _ = client.batch_execute("ROLLBACK");
            Err(error)
        }
    }
}

fn repo_from_source_root(root: &str) -> Option<String> {
    let rest = root
        .strip_prefix("github:")
        .or_else(|| root.strip_prefix("github_discussion:"))?;
    let repo = rest.split(':').next().unwrap_or("");
    (!repo.is_empty()).then(|| repo.to_string())
}

pub fn record_ingest_event(
    client: &mut Client,
    source_id: i64,
    event: &IngestEvent,
    occurred_at: DateTime<Utc>,
) -> Result<i64, StoreError> {
    let content_sha256 = event.content_sha256.map(|hash| hash.as_bytes().to_vec());
    let event_type = event.event_type;
    let error_class = event.error_class;
    let row = client.query_one(
        "INSERT INTO engram_ingest.ingest_events
             (source_id, event_type, relative_path, content_sha256, size_bytes,
              error_class, detail, occurred_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         RETURNING id",
        &[
            &source_id,
            &event_type,
            &event.relative_path,
            &content_sha256,
            &event.size_bytes,
            &error_class,
            &event.detail,
            &occurred_at,
        ],
    )?;
    Ok(row.get(0))
}

/// Maximum rows removed per retention transaction. Each batch commits, so a
/// large backlog makes progress even if a later batch hits the statement
/// timeout (issue #263 review).
pub const AUDIT_PRUNE_BATCH_SIZE: i64 = 1_000;
/// Per-batch statement budget; below the scan connection's 30 s timeout.
const AUDIT_PRUNE_STATEMENT_TIMEOUT: &str = "25s";

/// Maximum batches the runtime prunes per startup or periodic pass. Each batch
/// is bounded; one batch bounds total prune time for the pass and leaves the
/// rest of the backlog for the next pass (issue #263 review).
pub const AUDIT_PRUNE_RUNTIME_MAX_BATCHES: u64 = 1;

/// Delete audit events older than `before` in bounded batches. This is the
/// supported delete path (NIST AU-11; ASVS 14.2.7): each batch enters the
/// trigger's cooperative retention window in its own transaction. Split-role
/// deployments call this from the `prune-audit` subcommand under a role that
/// holds DELETE; the trigger is not an authorization boundary by itself.
/// This variant drains the full backlog and is intended for operator tooling.
pub fn prune_ingest_events(client: &mut Client, before: DateTime<Utc>) -> Result<u64, StoreError> {
    prune_ingest_events_bounded(client, before, None)
}

/// [`prune_ingest_events`] with an optional batch limit. The runtime passes
/// [`AUDIT_PRUNE_RUNTIME_MAX_BATCHES`] so one pass has a bounded total cost;
/// the next scan resumes the backlog.
pub fn prune_ingest_events_bounded(
    client: &mut Client,
    before: DateTime<Utc>,
    max_batches: Option<u64>,
) -> Result<u64, StoreError> {
    if max_batches == Some(0) {
        return Ok(0);
    }
    let mut total = 0u64;
    let mut batches = 0u64;
    loop {
        let mut transaction = client.transaction()?;
        transaction.batch_execute(&format!(
            "SET LOCAL engram_ingest.audit_retention = 'on';
             SET LOCAL statement_timeout = '{AUDIT_PRUNE_STATEMENT_TIMEOUT}';
             SET LOCAL lock_timeout = '5s'"
        ))?;
        let deleted = transaction.execute(
            "DELETE FROM engram_ingest.ingest_events
              WHERE id IN (
                  SELECT id FROM engram_ingest.ingest_events
                   WHERE occurred_at < $1
                   ORDER BY id
                   LIMIT $2
              )",
            &[&before, &AUDIT_PRUNE_BATCH_SIZE],
        )?;
        transaction.commit()?;
        total += deleted;
        batches += 1;
        if deleted < AUDIT_PRUNE_BATCH_SIZE as u64 {
            break;
        }
        if max_batches.is_some_and(|limit| batches >= limit) {
            break;
        }
    }
    Ok(total)
}

pub fn load_source_revision(client: &mut Client, source_id: i64) -> Result<i64, StoreError> {
    Ok(client
        .query_one(
            "SELECT revision FROM engram_ingest.sources WHERE id = $1",
            &[&source_id],
        )?
        .get(0))
}

pub fn load_manifest(client: &mut Client, source_id: i64) -> Result<Manifest, StoreError> {
    let mut manifest = Manifest::default();
    // Documents and chunks must come from one committed snapshot; the default
    // READ COMMITTED would let a concurrent apply split them across two states.
    let mut transaction = client.transaction()?;
    transaction.batch_execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")?;
    manifest.revision = transaction
        .query_one(
            "SELECT revision FROM engram_ingest.sources WHERE id = $1",
            &[&source_id],
        )?
        .get(0);
    let document_rows = transaction.query(
        "SELECT relative_path, content_sha256, size_bytes, layout_version, state
           FROM engram_ingest.documents
          WHERE source_id = $1
          ORDER BY relative_path",
        &[&source_id],
    )?;
    for row in document_rows {
        let relative_path: String = row.get(0);
        let hash: Vec<u8> = row.get(1);
        let state: String = row.get(4);
        manifest.documents.insert(
            relative_path.clone(),
            ManifestDocument {
                relative_path,
                content_sha256: ContentHash::from_bytes(&hash)?,
                size_bytes: row.get(2),
                layout_version: row.get(3),
                state: RecordState::parse(&state)
                    .ok_or_else(|| StoreError::InvalidState(state.clone()))?,
            },
        );
    }

    let chunk_rows = transaction.query(
        "SELECT d.relative_path, c.hindsight_document_id, c.chunk_key,
                c.content_sha256, c.ordinal, c.state, c.generation
           FROM engram_ingest.chunks c
           JOIN engram_ingest.documents d ON d.id = c.document_id
          WHERE d.source_id = $1
          ORDER BY d.relative_path, c.ordinal",
        &[&source_id],
    )?;
    for row in chunk_rows {
        let document_path: String = row.get(0);
        let hindsight_document_id: String = row.get(1);
        let hash: Vec<u8> = row.get(3);
        let state: String = row.get(5);
        manifest.chunks.insert(
            hindsight_document_id.clone(),
            ManifestChunk {
                document_path,
                hindsight_document_id,
                chunk_key: row.get(2),
                content_sha256: ContentHash::from_bytes(&hash)?,
                ordinal: row.get(4),
                generation: row.get(6),
                state: RecordState::parse(&state)
                    .ok_or_else(|| StoreError::InvalidState(state.clone()))?,
            },
        );
    }
    transaction.commit()?;
    Ok(manifest)
}

pub fn apply_reconciliation(
    client: &mut Client,
    source_id: i64,
    reconciliation: &Reconciliation,
    now: DateTime<Utc>,
) -> Result<ApplySummary, StoreError> {
    if reconciliation.is_empty() {
        return Ok(ApplySummary::default());
    }
    if let Some(conflict) = reconciliation.conflicts.first() {
        return Err(StoreError::ScanConflict(
            conflict.hindsight_document_id.clone(),
        ));
    }
    let mut transaction = client.transaction()?;
    let revision_row = transaction.query_one(
        "SELECT revision, last_plan_fingerprint, bank_id
           FROM engram_ingest.sources WHERE id = $1 FOR UPDATE",
        &[&source_id],
    )?;
    let revision: i64 = revision_row.get(0);
    let last_fingerprint: Option<Vec<u8>> = revision_row.get(1);
    let bank_id: String = revision_row.get(2);
    let fingerprint = plan_fingerprint(reconciliation)?;
    if revision != reconciliation.base_revision {
        let is_immediate_replay = revision == reconciliation.base_revision + 1
            && last_fingerprint.as_deref() == Some(fingerprint.as_bytes());
        transaction.rollback()?;
        if is_immediate_replay {
            return Ok(ApplySummary::default());
        }
        return Err(StoreError::StaleReconciliation);
    }
    let mut summary = ApplySummary {
        retained_files: reconciliation.retain.len(),
        retained_chunks: 0,
        deleted_chunks: reconciliation.deletes.len(),
        tombstoned_files: reconciliation.removed_files.len(),
        jobs_created: 0,
        created_files: 0,
        updated_files: 0,
        unchanged_files: reconciliation.stats.unchanged_files,
    };

    for file in &reconciliation.retain {
        let document_id: i64 = transaction
            .query_one(
                "INSERT INTO engram_ingest.documents
                     (source_id, relative_path, content_sha256, size_bytes, layout_version, state)
                 VALUES ($1, $2, $3, $4, $5, 'active')
                 ON CONFLICT (source_id, relative_path) DO UPDATE SET
                     content_sha256 = EXCLUDED.content_sha256,
                     size_bytes = EXCLUDED.size_bytes,
                     layout_version = EXCLUDED.layout_version,
                     state = 'active',
                     tombstoned_at = NULL,
                     updated_at = $6
                 RETURNING id",
                &[
                    &source_id,
                    &file.relative_path,
                    &file.content_sha256.as_bytes().to_vec(),
                    &file.size_bytes,
                    &reconciliation.layout_version,
                    &now,
                ],
            )?
            .get(0);

        for (ordinal, call) in file.calls.iter().enumerate() {
            let payload = serde_json::json!({
                "document_id": call.document_id,
                "content": call.content,
                "metadata": call.metadata,
                "tags": call.tags,
                "timestamp": call.timestamp,
            });
            let payload_hash = ContentHash::of(&serde_json::to_vec(&payload)?);
            // Generation changes on content/resurrection (delete ordering);
            // retain_revision changes whenever the payload differs from the
            // last applied payload, so A->B->A enqueues the final A while a
            // replay of the same reconciliation stays a no-op.
            let row = transaction.query_one(
                "INSERT INTO engram_ingest.chunks
                     (source_id, document_id, hindsight_document_id, chunk_key,
                      content_sha256, ordinal, generation, retain_revision,
                      last_retain_sha256, state)
                 VALUES ($1, $2, $3, $4, $5, $6, 1, 1, $7, 'active')
                 ON CONFLICT (source_id, hindsight_document_id) DO UPDATE SET
                     document_id = EXCLUDED.document_id,
                     chunk_key = EXCLUDED.chunk_key,
                     content_sha256 = EXCLUDED.content_sha256,
                     ordinal = EXCLUDED.ordinal,
                     generation = CASE
                         WHEN chunks.content_sha256 = EXCLUDED.content_sha256
                              AND chunks.state = 'active'
                         THEN chunks.generation
                         ELSE chunks.generation + 1
                     END,
                     retain_revision = CASE
                         WHEN chunks.last_retain_sha256 IS NOT DISTINCT FROM EXCLUDED.last_retain_sha256
                              AND chunks.state = 'active'
                         THEN chunks.retain_revision
                         ELSE chunks.retain_revision + 1
                     END,
                     last_retain_sha256 = EXCLUDED.last_retain_sha256,
                     state = 'active',
                     tombstoned_at = NULL
                 RETURNING generation, retain_revision",
                &[
                    &source_id,
                    &document_id,
                    &call.document_id,
                    &call.chunk_key,
                    &call.content_sha256.as_bytes().to_vec(),
                    &(ordinal as i32),
                    &payload_hash.as_bytes().to_vec(),
                ],
            )?;
            let generation: i32 = row.get(0);
            let retain_revision: i32 = row.get(1);
            let dedupe_key = format!(
                "retain:{}:{}:{}",
                call.document_id, retain_revision, payload_hash
            );
            let inserted = transaction.execute(
                "INSERT INTO engram_ingest.jobs
                     (source_id, bank_id, kind, hindsight_document_id, dedupe_key, generation, payload, state, run_after)
                 VALUES ($1, $2, 'retain', $3, $4, $5, $6, 'pending', $7)
                 ON CONFLICT (source_id, dedupe_key) DO NOTHING",
                &[
                    &source_id,
                    &bank_id,
                    &call.document_id,
                    &dedupe_key,
                    &generation,
                    &payload,
                    &now,
                ],
            )?;
            summary.retained_chunks += 1;
            summary.jobs_created += inserted as usize;
        }
    }

    // Window ownership is recorded even for a withheld (queued) correction, so
    // a later scan cannot re-run contradiction resolution or duplicate the
    // pending-review entry while an unrelated job blocks the watermark.
    for (document_id, meta) in &reconciliation.transcript_windows {
        transaction.execute(
            "INSERT INTO engram_ingest.transcript_windows
                 (source_id, hindsight_document_id, transcript_id, relative_path,
                  message_count, signal_index, status, invalidate_memory_id,
                  invalidate_reason, invalidation_state, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9,
                     CASE WHEN $8::text IS NULL THEN 'none' ELSE 'pending' END, $10)
             ON CONFLICT (source_id, hindsight_document_id) DO UPDATE SET
                 transcript_id = EXCLUDED.transcript_id,
                 relative_path = EXCLUDED.relative_path,
                 message_count = EXCLUDED.message_count,
                 signal_index = EXCLUDED.signal_index,
                 status = EXCLUDED.status,
                 invalidate_memory_id = CASE
                     WHEN engram_ingest.transcript_windows.invalidation_state = 'pending'
                     THEN engram_ingest.transcript_windows.invalidate_memory_id
                     ELSE COALESCE(
                         EXCLUDED.invalidate_memory_id,
                         engram_ingest.transcript_windows.invalidate_memory_id
                     )
                 END,
                 invalidate_reason = CASE
                     WHEN engram_ingest.transcript_windows.invalidation_state = 'pending'
                     THEN engram_ingest.transcript_windows.invalidate_reason
                     ELSE COALESCE(
                         EXCLUDED.invalidate_reason,
                         engram_ingest.transcript_windows.invalidate_reason
                     )
                 END,
                 invalidation_state = CASE
                     WHEN engram_ingest.transcript_windows.invalidation_state IN ('done', 'pending')
                     THEN engram_ingest.transcript_windows.invalidation_state
                     WHEN EXCLUDED.invalidate_memory_id IS NOT NULL THEN 'pending'
                     ELSE engram_ingest.transcript_windows.invalidation_state
                 END,
                 updated_at = EXCLUDED.updated_at",
            &[
                &source_id,
                document_id,
                &meta.transcript_id,
                &meta.relative_path,
                &meta.message_count,
                &meta.signal_index,
                &meta.status,
                &meta.invalidate_memory_id,
                &meta.invalidate_reason,
                &now,
            ],
        )?;
    }

    for document_id in &reconciliation.transcript_window_deletes {
        transaction.execute(
            "DELETE FROM engram_ingest.transcript_windows
              WHERE source_id = $1 AND hindsight_document_id = $2
                AND invalidation_state <> 'pending'",
            &[&source_id, document_id],
        )?;
    }

    for (document_id, signal_index) in &reconciliation.transcript_signal_updates {
        transaction.execute(
            "UPDATE engram_ingest.transcript_windows
                SET signal_index = $3, updated_at = $4
              WHERE source_id = $1 AND hindsight_document_id = $2",
            &[&source_id, document_id, signal_index, &now],
        )?;
    }

    for delete in &reconciliation.deletes {
        // A stale plan (loaded before a concurrent retain changed the chunk)
        // must not tombstone the newer generation or queue a sink delete.
        let updated = transaction.execute(
            "UPDATE engram_ingest.chunks
                SET state = 'tombstoned', tombstoned_at = $3
              WHERE source_id = $1 AND hindsight_document_id = $2
                AND generation = $4 AND state = 'active'",
            &[
                &source_id,
                &delete.hindsight_document_id,
                &now,
                &delete.generation,
            ],
        )?;
        if updated == 0 {
            continue;
        }
        transaction.execute(
            "DELETE FROM engram_ingest.transcript_windows
              WHERE source_id = $1 AND hindsight_document_id = $2
                AND invalidation_state <> 'pending'",
            &[&source_id, &delete.hindsight_document_id],
        )?;
        transaction.execute(
            "INSERT INTO engram_ingest.tombstones
                 (source_id, document_id, hindsight_document_id, relative_path, reason, generation)
             SELECT $1, c.document_id, c.hindsight_document_id, $3, $4, $5
               FROM engram_ingest.chunks c
              WHERE c.source_id = $1 AND c.hindsight_document_id = $2
             ON CONFLICT (source_id, hindsight_document_id, reason, generation) DO NOTHING",
            &[
                &source_id,
                &delete.hindsight_document_id,
                &delete.relative_path,
                &delete.reason.as_str(),
                &delete.generation,
            ],
        )?;
        let payload = serde_json::json!({
            "document_id": delete.hindsight_document_id,
            "reason": delete.reason.as_str(),
        });
        let dedupe_key = format!(
            "delete:{}:{}:{}",
            delete.hindsight_document_id, delete.generation, delete.content_sha256
        );
        let inserted = transaction.execute(
            "INSERT INTO engram_ingest.jobs
                 (source_id, bank_id, kind, hindsight_document_id, dedupe_key, generation, payload, state, run_after)
             VALUES ($1, $2, 'delete', $3, $4, $5, $6, 'pending', $7)
             ON CONFLICT (source_id, dedupe_key) DO NOTHING",
            &[
                &source_id,
                &bank_id,
                &delete.hindsight_document_id,
                &dedupe_key,
                &delete.generation,
                &payload,
                &now,
            ],
        )?;
        summary.jobs_created += inserted as usize;
    }

    transaction.execute(
        "UPDATE engram_ingest.sources
            SET revision = revision + 1, last_plan_fingerprint = $2, updated_at = $3
          WHERE id = $1",
        &[&source_id, &fingerprint.as_bytes().to_vec(), &now],
    )?;

    for path in &reconciliation.removed_files {
        transaction.execute(
            "UPDATE engram_ingest.documents
                SET state = 'tombstoned', tombstoned_at = $3, updated_at = $3
              WHERE source_id = $1 AND relative_path = $2",
            &[&source_id, path, &now],
        )?;
    }

    transaction.commit()?;
    Ok(summary)
}

fn plan_fingerprint(reconciliation: &Reconciliation) -> Result<ContentHash, StoreError> {
    let retain: Vec<Value> = reconciliation
        .retain
        .iter()
        .map(|file| {
            serde_json::json!({
                "path": file.relative_path,
                "sha": file.content_sha256.to_string(),
                "calls": file.calls.iter().map(|call| serde_json::json!({
                    "document_id": call.document_id,
                    "chunk_key": call.chunk_key,
                    "sha": call.content_sha256.to_string(),
                    "metadata": call.metadata,
                    "tags": call.tags,
                    "timestamp": call.timestamp,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    let deletes: Vec<Value> = reconciliation
        .deletes
        .iter()
        .map(|delete| {
            serde_json::json!({
                "document_id": delete.hindsight_document_id,
                "chunk_key": delete.chunk_key,
                "generation": delete.generation,
                "sha": delete.content_sha256.to_string(),
                "reason": delete.reason.as_str(),
            })
        })
        .collect();
    let value = serde_json::json!({
        "base_revision": reconciliation.base_revision,
        "layout_version": reconciliation.layout_version,
        "retain": retain,
        "deletes": deletes,
        "removed_files": reconciliation.removed_files,
        "transcript_windows": reconciliation.transcript_windows,
        "transcript_window_deletes": reconciliation.transcript_window_deletes,
        "transcript_signal_updates": reconciliation.transcript_signal_updates,
    });
    Ok(ContentHash::of(&serde_json::to_vec(&value)?))
}

pub fn claim_job(
    client: &mut Client,
    bank_id: &str,
    owner: &str,
    ttl: Duration,
    now: DateTime<Utc>,
) -> Result<Option<ClaimedJob>, StoreError> {
    // A concurrent claim for the same document can lose the partial unique
    // index race; retry so the caller transparently picks another job.
    let mut contention = None;
    for _ in 0..3 {
        match try_claim_job(client, bank_id, owner, ttl, now) {
            Ok(result) => return Ok(result),
            Err(StoreError::Postgres(error))
                if error.code() == Some(&postgres::error::SqlState::UNIQUE_VIOLATION) =>
            {
                contention = Some(StoreError::Postgres(error));
            }
            Err(error) => return Err(error),
        }
    }
    // Persistent contention is a ledger problem, not an empty queue. Surface it
    // so the slot backs off and records a ledger error.
    match contention {
        Some(error) => Err(error),
        None => Ok(None),
    }
}

fn try_claim_job(
    client: &mut Client,
    bank_id: &str,
    owner: &str,
    ttl: Duration,
    now: DateTime<Utc>,
) -> Result<Option<ClaimedJob>, StoreError> {
    let mut transaction = client.transaction()?;
    let row = transaction.query_opt(
        "SELECT j.id, j.kind, j.payload, j.bank_id
           FROM engram_ingest.jobs j
          WHERE j.bank_id = $2
            AND j.state = 'pending' AND j.run_after <= $1
            AND NOT EXISTS (
                SELECT 1
                  FROM engram_ingest.jobs leased
                 WHERE leased.bank_id = j.bank_id
                   AND leased.hindsight_document_id = j.hindsight_document_id
                   AND leased.state = 'leased'
            )
            AND NOT EXISTS (
                SELECT 1
                  FROM engram_ingest.jobs earlier
                 WHERE earlier.bank_id = j.bank_id
                   AND earlier.hindsight_document_id = j.hindsight_document_id
                   AND earlier.id < j.id
                   AND earlier.state IN ('pending', 'leased')
            )
          ORDER BY j.id
          FOR UPDATE SKIP LOCKED
          LIMIT 1",
        &[&now, &bank_id],
    )?;
    let Some(row) = row else {
        transaction.commit()?;
        return Ok(None);
    };
    let job_id: i64 = row.get(0);
    let kind: String = row.get(1);
    let payload: Value = row.get(2);
    let job_bank_id: String = row.get(3);
    let expires_at = now + ttl;
    let token = crate::jobs::new_claim_token();
    transaction.execute(
        "UPDATE engram_ingest.jobs
            SET state = 'leased', updated_at = $2
          WHERE id = $1 AND state = 'pending'",
        &[&job_id, &now],
    )?;
    transaction.execute(
        "INSERT INTO engram_ingest.leases (job_id, owner, token, expires_at, heartbeat_at)
         VALUES ($1, $2, $3, $4, $5)",
        &[&job_id, &owner, &token, &expires_at, &now],
    )?;
    transaction.commit()?;
    Ok(Some(ClaimedJob {
        job_id,
        owner: owner.to_string(),
        token,
        bank_id: job_bank_id,
        kind,
        payload,
        expires_at,
    }))
}

pub fn complete_job(
    client: &mut Client,
    job_id: i64,
    token: &str,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    let mut transaction = client.transaction()?;
    let updated = transaction.execute(
        "UPDATE engram_ingest.jobs j
            SET state = 'succeeded',
                updated_at = $3,
                last_sink_operation = CASE WHEN j.kind = 'delete' THEN 'delete' ELSE 'retain' END
           FROM engram_ingest.leases l
          WHERE l.job_id = j.id AND j.id = $1 AND j.state = 'leased' AND l.token = $2
            AND l.expires_at > $3",
        &[&job_id, &token, &now],
    )?;
    if updated == 0 {
        transaction.rollback()?;
        return Err(StoreError::LeaseNotHeld);
    }
    transaction.execute(
        "UPDATE engram_ingest.tombstones t
            SET sink_deleted_at = $2
           FROM engram_ingest.jobs j
          WHERE j.id = $1
            AND j.kind = 'delete'
            AND t.source_id = j.source_id
            AND t.hindsight_document_id = j.hindsight_document_id
            AND t.generation = j.generation
            AND t.sink_deleted_at IS NULL",
        &[&job_id, &now],
    )?;
    transaction.execute(
        "DELETE FROM engram_ingest.leases WHERE job_id = $1 AND token = $2",
        &[&job_id, &token],
    )?;
    transaction.commit()?;
    Ok(())
}

pub fn heartbeat_job(
    client: &mut Client,
    job_id: i64,
    token: &str,
    ttl: Duration,
    now: DateTime<Utc>,
) -> Result<DateTime<Utc>, StoreError> {
    let expires_at = now + ttl;
    let updated = client.execute(
        "UPDATE engram_ingest.leases
            SET expires_at = $3, heartbeat_at = $4
          WHERE job_id = $1 AND token = $2 AND expires_at > $4",
        &[&job_id, &token, &expires_at, &now],
    )?;
    if updated == 0 {
        return Err(StoreError::LeaseNotHeld);
    }
    Ok(expires_at)
}

/// True while the claim's opaque token still owns an unexpired lease. Used
/// immediately before a Hindsight mutation so a paused worker cannot dispatch a
/// stale operation after another worker recovered the job.
pub fn lease_is_active(
    client: &mut Client,
    job_id: i64,
    token: &str,
    now: DateTime<Utc>,
) -> Result<bool, StoreError> {
    let row = client.query_opt(
        "SELECT 1 FROM engram_ingest.leases
          WHERE job_id = $1 AND token = $2 AND expires_at > $3",
        &[&job_id, &token, &now],
    )?;
    Ok(row.is_some())
}

/// Startup recovery across every bank. Configured-bank accounting includes the
/// attempt increment that eventually marks a permanently crashing job `dead`.
pub fn recover_expired_leases(
    client: &mut Client,
    now: DateTime<Utc>,
) -> Result<RecoveryReport, StoreError> {
    recover_expired_leases_filtered(client, now, None, None, None)
}

/// Recovery used by a running worker: only this bank's leases, with normal
/// attempt accounting.
pub fn recover_expired_leases_in_bank(
    client: &mut Client,
    bank_id: &str,
    now: DateTime<Utc>,
) -> Result<RecoveryReport, StoreError> {
    recover_expired_leases_filtered(client, now, Some(bank_id), None, None)
}

/// Startup recovery for a multi-bank worker. Leases for banks that are not in
/// `configured_banks` are requeued without consuming an attempt, so a bank that
/// was temporarily removed from config cannot exhaust its retry budget while no
/// worker is serving it.
pub fn recover_expired_leases_for_banks(
    client: &mut Client,
    configured_banks: &[String],
    now: DateTime<Utc>,
) -> Result<RecoveryReport, StoreError> {
    let configured: BTreeSet<&str> = configured_banks.iter().map(String::as_str).collect();
    recover_expired_leases_filtered(client, now, None, Some(&configured), None)
}

/// Startup recovery restricted to banks that are not configured in this worker.
/// Those leases are stranded: requeue them without consuming an attempt.
pub fn recover_expired_leases_outside_banks(
    client: &mut Client,
    configured_banks: &[String],
    now: DateTime<Utc>,
) -> Result<RecoveryReport, StoreError> {
    let configured: BTreeSet<&str> = configured_banks.iter().map(String::as_str).collect();
    let excluded = configured_banks.to_vec();
    recover_expired_leases_filtered(client, now, None, Some(&configured), Some(&excluded))
}

/// Expired leases still held by banks outside the worker config. Used for the
/// startup stranded gauge after the bounded recovery loop finishes.
pub fn count_stranded_expired_leases(
    client: &mut Client,
    configured_banks: &[String],
    now: DateTime<Utc>,
) -> Result<i64, StoreError> {
    let configured = configured_banks.to_vec();
    let row = client.query_one(
        "SELECT count(*)
           FROM engram_ingest.jobs j
           JOIN engram_ingest.leases l ON l.job_id = j.id
          WHERE j.state = 'leased'
            AND l.expires_at <= $1
            AND j.bank_id <> ALL($2)",
        &[&now, &configured],
    )?;
    Ok(row.get(0))
}

/// Drain counters for the one-shot runtime (`--once`).
///
/// `pending` includes future-dated retries so a normal backoff is waited out
/// rather than reported as a clean drain. `leased` counts every leased job, even
/// an expired one that startup recovery has not reached yet, so a dead-slot
/// backlog cannot look like a clean drain. `dead` counts terminal jobs marked
/// dead since the run started, including jobs that startup recovery or an early
/// worker failure killed before drain polling began; older dead rows from a
/// previous run do not fail this backfill.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DrainCounts {
    pub pending: u64,
    pub leased: u64,
    pub dead: u64,
}

impl DrainCounts {
    pub fn is_empty(self) -> bool {
        self.pending == 0 && self.leased == 0 && self.dead == 0
    }
}

pub fn count_drain_jobs(
    client: &mut Client,
    banks: &[String],
    since: DateTime<Utc>,
) -> Result<DrainCounts, StoreError> {
    if banks.is_empty() {
        return Ok(DrainCounts::default());
    }
    let banks = banks.to_vec();
    let mut transaction = client.transaction()?;
    transaction.batch_execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")?;
    let pending = transaction.query_one(
        "SELECT count(*)
           FROM engram_ingest.jobs
          WHERE bank_id = ANY($1)
            AND state = 'pending'",
        &[&banks],
    )?;
    let leased = transaction.query_one(
        "SELECT count(*)
           FROM engram_ingest.jobs
          WHERE bank_id = ANY($1)
            AND state = 'leased'",
        &[&banks],
    )?;
    let dead = transaction.query_one(
        "SELECT count(*)
           FROM engram_ingest.jobs
          WHERE bank_id = ANY($2)
            AND state = 'dead'
            AND updated_at >= $1",
        &[&since, &banks],
    )?;
    transaction.commit()?;
    Ok(DrainCounts {
        pending: pending.get::<_, i64>(0).max(0) as u64,
        leased: leased.get::<_, i64>(0).max(0) as u64,
        dead: dead.get::<_, i64>(0).max(0) as u64,
    })
}

fn recover_expired_leases_filtered(
    client: &mut Client,
    now: DateTime<Utc>,
    bank_filter: Option<&str>,
    configured_banks: Option<&BTreeSet<&str>>,
    excluded_banks: Option<&Vec<String>>,
) -> Result<RecoveryReport, StoreError> {
    let mut transaction = client.transaction()?;
    let sql = if bank_filter.is_some() {
        format!(
            "SELECT j.id, j.attempts, j.max_attempts, j.bank_id
               FROM engram_ingest.jobs j
               JOIN engram_ingest.leases l ON l.job_id = j.id
              WHERE j.state = 'leased' AND l.expires_at <= $1 AND j.bank_id = $2
              ORDER BY j.id
              LIMIT {RECOVERY_BATCH}
              FOR UPDATE OF j SKIP LOCKED"
        )
    } else if excluded_banks.is_some() {
        format!(
            "SELECT j.id, j.attempts, j.max_attempts, j.bank_id
               FROM engram_ingest.jobs j
               JOIN engram_ingest.leases l ON l.job_id = j.id
              WHERE j.state = 'leased' AND l.expires_at <= $1
                AND j.bank_id <> ALL($2)
              ORDER BY j.id
              LIMIT {RECOVERY_BATCH}
              FOR UPDATE OF j SKIP LOCKED"
        )
    } else {
        format!(
            "SELECT j.id, j.attempts, j.max_attempts, j.bank_id
               FROM engram_ingest.jobs j
               JOIN engram_ingest.leases l ON l.job_id = j.id
              WHERE j.state = 'leased' AND l.expires_at <= $1
              ORDER BY j.id
              LIMIT {RECOVERY_BATCH}
              FOR UPDATE OF j SKIP LOCKED"
        )
    };
    let rows = if let Some(bank_id) = bank_filter {
        transaction.query(&sql, &[&now, &bank_id])?
    } else if let Some(excluded) = excluded_banks {
        transaction.query(&sql, &[&now, &excluded])?
    } else {
        transaction.query(&sql, &[&now])?
    };
    let mut report = RecoveryReport::default();
    for row in rows {
        report.scanned += 1;
        let job_id: i64 = row.get(0);
        let attempts: i32 = row.get(1);
        let max_attempts: i32 = row.get(2);
        let bank_id: String = row.get(3);
        // A heartbeat may have extended the lease after the SELECT. Only the
        // transaction that actually removes the still-expired lease may requeue
        // the job; otherwise a live worker would lose its lease.
        let deleted = transaction.execute(
            "DELETE FROM engram_ingest.leases
              WHERE job_id = $1 AND expires_at <= $2",
            &[&job_id, &now],
        )?;
        if deleted == 0 {
            continue;
        }

        let stranded = configured_banks.is_some_and(|banks| !banks.contains(bank_id.as_str()));
        if stranded {
            transaction.execute(
                "UPDATE engram_ingest.jobs
                    SET state = 'pending', run_after = $2,
                        last_error = 'lease expired (bank not configured)',
                        last_error_class = 'transient', updated_at = $2
                  WHERE id = $1",
                &[&job_id, &now],
            )?;
            report.stranded += 1;
            continue;
        }

        let next_attempts = attempts + 1;
        let dead = next_attempts >= max_attempts;
        let shift = attempts.clamp(0, 31);
        let run_after = now + Duration::milliseconds(RETRY_BASE_MS.saturating_mul(1_i64 << shift));
        transaction.execute(
            "UPDATE engram_ingest.jobs
                SET state = $2, attempts = $3, run_after = $4,
                    last_error = 'lease expired', last_error_class = 'transient',
                    updated_at = $5
              WHERE id = $1",
            &[
                &job_id,
                &(if dead { "dead" } else { "pending" }),
                &next_attempts,
                &run_after,
                &now,
            ],
        )?;
        if dead {
            report.dead += 1;
        } else {
            report.requeued += 1;
        }
    }
    transaction.commit()?;
    Ok(report)
}

pub fn fail_job(
    client: &mut Client,
    job_id: i64,
    token: &str,
    now: DateTime<Utc>,
    error_class: &str,
    error: &str,
) -> Result<FailDisposition, StoreError> {
    let mut transaction = client.transaction()?;
    let row = transaction.query_opt(
        "SELECT j.attempts, j.max_attempts
           FROM engram_ingest.jobs j
           JOIN engram_ingest.leases l ON l.job_id = j.id
          WHERE j.id = $1 AND j.state = 'leased' AND l.token = $2
            AND l.expires_at > $3
          FOR UPDATE",
        &[&job_id, &token, &now],
    )?;
    let Some(row) = row else {
        transaction.rollback()?;
        return Err(StoreError::LeaseNotHeld);
    };
    let attempts: i32 = row.get(0);
    let max_attempts: i32 = row.get(1);
    let next_attempts = attempts + 1;
    let dead = next_attempts >= max_attempts;
    let shift = attempts.clamp(0, 31);
    let run_after = now + Duration::milliseconds(RETRY_BASE_MS.saturating_mul(1_i64 << shift));
    transaction.execute(
        "UPDATE engram_ingest.jobs
            SET state = $2, attempts = $3, run_after = $4,
                last_error = $5, last_error_class = $6, updated_at = $7
          WHERE id = $1",
        &[
            &job_id,
            &(if dead { "dead" } else { "pending" }),
            &next_attempts,
            &run_after,
            &error,
            &error_class,
            &now,
        ],
    )?;
    transaction.execute(
        "DELETE FROM engram_ingest.leases WHERE job_id = $1 AND token = $2",
        &[&job_id, &token],
    )?;
    transaction.commit()?;
    Ok(if dead {
        FailDisposition::Dead
    } else {
        FailDisposition::RetryScheduled
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueCursor {
    pub etag: Option<String>,
    pub fingerprint: Option<String>,
    pub last_updated: Option<String>,
    pub last_polled_at: Option<DateTime<Utc>>,
    pub item_count: i32,
    pub page_count: i32,
    pub last_error: Option<String>,
    pub status: String,
    /// Full-pass list ETags keyed by the absolute page URL from the `Link`
    /// chain. Empty means conditional replay is disabled.
    pub page_etags: BTreeMap<String, String>,
    /// Last time a full pass or comment revalidation sweep refreshed comment
    /// state. `None` makes the sweep due immediately.
    pub last_comment_sweep_at: Option<DateTime<Utc>>,
    /// `delta` or `full`; the default is `full` so a cursor created on an
    /// error path satisfies the migration CHECK.
    pub poll_mode: String,
    /// NULL forces the next pass to be full (for example after upgrade).
    pub last_full_scan_at: Option<DateTime<Utc>>,
    pub last_delta_item_count: i32,
    /// The stream limit observed by the last pass; a mismatch forces full.
    pub effective_limit: Option<i32>,
}

impl Default for IssueCursor {
    fn default() -> Self {
        Self {
            etag: None,
            fingerprint: None,
            last_updated: None,
            last_polled_at: None,
            item_count: 0,
            page_count: 0,
            last_error: None,
            status: "idle".to_string(),
            page_etags: BTreeMap::new(),
            last_comment_sweep_at: None,
            poll_mode: "full".to_string(),
            last_full_scan_at: None,
            last_delta_item_count: 0,
            effective_limit: None,
        }
    }
}

/// One item's conditional comment state. The payload is the raw comment array
/// from the last complete comment snapshot; replaying it is what makes a 304
/// byte-identical for reconciliation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IssueCommentRow {
    pub item_key: String,
    pub fingerprint: String,
    pub page_etags: BTreeMap<String, String>,
    pub payload: Vec<Value>,
    pub comment_count: Option<i32>,
}

fn issue_cursor_from_row(row: &postgres::Row) -> IssueCursor {
    IssueCursor {
        etag: row.get(0),
        fingerprint: row.get(1),
        last_updated: row.get(2),
        last_polled_at: row.get(3),
        item_count: row.get(4),
        page_count: row.get(5),
        last_error: row.get(6),
        status: row.get(7),
        // A malformed cache is a cache miss, never a stream failure: the next
        // unconditional poll replaces it. Only the map is discarded.
        page_etags: json_string_map(row.get::<_, Value>(8), "issue_cursors.page_etags")
            .unwrap_or_default(),
        last_comment_sweep_at: row.get(9),
        poll_mode: row.get(10),
        last_full_scan_at: row.get(11),
        last_delta_item_count: row.get(12),
        effective_limit: row.get(13),
    }
}

const ISSUE_CURSOR_COLUMNS: &str =
    "etag, fingerprint, last_updated, last_polled_at, item_count, page_count, \
     last_error, status, page_etags, last_comment_sweep_at, poll_mode, last_full_scan_at, \
     last_delta_item_count, effective_limit";

/// Read the cursor and the revision it belongs to in one statement. Fencing a
/// write with a revision read by a second query can pair an old cursor with a
/// newer revision and authorize a stale write.
pub fn load_issue_cursor_with_state_revision(
    client: &mut Client,
    source_id: i64,
) -> Result<(Option<IssueCursor>, i64), StoreError> {
    let sql = format!(
        "SELECT {ISSUE_CURSOR_COLUMNS}, state_revision
           FROM engram_ingest.issue_cursors
          WHERE source_id = $1"
    );
    let row = client.query_opt(&sql, &[&source_id])?;
    Ok(match row {
        Some(row) => (Some(issue_cursor_from_row(&row)), row.get(14)),
        None => (None, 0),
    })
}

pub fn load_issue_cursor(
    client: &mut Client,
    source_id: i64,
) -> Result<Option<IssueCursor>, StoreError> {
    Ok(load_issue_cursor_with_state_revision(client, source_id)?.0)
}

pub fn load_issue_state_revision(client: &mut Client, source_id: i64) -> Result<i64, StoreError> {
    Ok(client
        .query_opt(
            "SELECT state_revision FROM engram_ingest.issue_cursors WHERE source_id = $1",
            &[&source_id],
        )?
        .map(|row| row.get(0))
        .unwrap_or(0))
}

/// Unfenced cursor write. Production ingest paths must use
/// [`save_issue_cursor_if_current`]; this remains for test/migration seed data
/// and embedders that deliberately own the row.
pub fn save_issue_cursor(
    client: &mut Client,
    source_id: i64,
    cursor: &IssueCursor,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    client.execute(
        "INSERT INTO engram_ingest.issue_cursors
             (source_id, etag, fingerprint, last_updated, last_polled_at, item_count, page_count, last_error, status,
              page_etags, last_comment_sweep_at,
              poll_mode, last_full_scan_at, last_delta_item_count, effective_limit, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
         ON CONFLICT (source_id) DO UPDATE SET
             etag = EXCLUDED.etag,
             fingerprint = EXCLUDED.fingerprint,
             last_updated = EXCLUDED.last_updated,
             last_polled_at = EXCLUDED.last_polled_at,
             item_count = EXCLUDED.item_count,
             page_count = EXCLUDED.page_count,
             last_error = EXCLUDED.last_error,
             status = EXCLUDED.status,
             page_etags = EXCLUDED.page_etags,
             last_comment_sweep_at = EXCLUDED.last_comment_sweep_at,
             poll_mode = EXCLUDED.poll_mode,
             last_full_scan_at = EXCLUDED.last_full_scan_at,
             last_delta_item_count = EXCLUDED.last_delta_item_count,
             effective_limit = EXCLUDED.effective_limit,
             state_revision = engram_ingest.issue_cursors.state_revision + 1,
             updated_at = EXCLUDED.updated_at",
        &[
            &source_id,
            &cursor.etag,
            &cursor.fingerprint,
            &cursor.last_updated,
            &cursor.last_polled_at,
            &cursor.item_count,
            &cursor.page_count,
            &cursor.last_error,
            &cursor.status,
            &json_object(&cursor.page_etags),
            &cursor.last_comment_sweep_at,
            &cursor.poll_mode,
            &cursor.last_full_scan_at,
            &cursor.last_delta_item_count,
            &cursor.effective_limit,
            &now,
        ],
    )?;
    Ok(())
}

/// Save only if the cursor still has the state revision read at poll start.
/// Returns false when a newer attempt committed first; the caller must not
/// treat that as an apply failure.
pub fn save_issue_cursor_if_current(
    client: &mut Client,
    source_id: i64,
    cursor: &IssueCursor,
    now: DateTime<Utc>,
    expected_state_revision: i64,
) -> Result<bool, StoreError> {
    let updated = client.execute(
        "INSERT INTO engram_ingest.issue_cursors
             (source_id, etag, fingerprint, last_updated, last_polled_at, item_count, page_count, last_error, status,
              page_etags, last_comment_sweep_at,
              poll_mode, last_full_scan_at, last_delta_item_count, effective_limit, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
         ON CONFLICT (source_id) DO UPDATE SET
             etag = EXCLUDED.etag,
             fingerprint = EXCLUDED.fingerprint,
             last_updated = EXCLUDED.last_updated,
             last_polled_at = EXCLUDED.last_polled_at,
             item_count = EXCLUDED.item_count,
             page_count = EXCLUDED.page_count,
             last_error = EXCLUDED.last_error,
             status = EXCLUDED.status,
             page_etags = EXCLUDED.page_etags,
             last_comment_sweep_at = EXCLUDED.last_comment_sweep_at,
             poll_mode = EXCLUDED.poll_mode,
             last_full_scan_at = EXCLUDED.last_full_scan_at,
             last_delta_item_count = EXCLUDED.last_delta_item_count,
             effective_limit = EXCLUDED.effective_limit,
             state_revision = engram_ingest.issue_cursors.state_revision + 1,
             updated_at = EXCLUDED.updated_at
         WHERE engram_ingest.issue_cursors.state_revision = $17",
        &[
            &source_id,
            &cursor.etag,
            &cursor.fingerprint,
            &cursor.last_updated,
            &cursor.last_polled_at,
            &cursor.item_count,
            &cursor.page_count,
            &cursor.last_error,
            &cursor.status,
            &json_object(&cursor.page_etags),
            &cursor.last_comment_sweep_at,
            &cursor.poll_mode,
            &cursor.last_full_scan_at,
            &cursor.last_delta_item_count,
            &cursor.effective_limit,
            &now,
            &expected_state_revision,
        ],
    )?;
    Ok(updated > 0)
}

/// Clear conditional caches before apply without rewriting cursor state. This
/// is the pre-apply write: it must not restore a watermark read earlier.
///
/// Returns the revision this attempt acquired. `None` means another attempt
/// advanced the cursor (or the source vanished) and this snapshot must not be
/// applied. The update branch fences an existing row; the insert branch covers
/// only a cold source (`expected == 0`), and its `ON CONFLICT DO NOTHING` gives
/// a concurrent creator the win.
pub fn invalidate_issue_cursor_caches(
    client: &mut Client,
    source_id: i64,
    now: DateTime<Utc>,
    expected_state_revision: i64,
) -> Result<Option<i64>, StoreError> {
    let updated = client.query_opt(
        "UPDATE engram_ingest.issue_cursors
            SET etag = NULL,
                page_etags = '{}'::jsonb,
                status = 'applying',
                last_polled_at = $2,
                updated_at = $2,
                state_revision = state_revision + 1
          WHERE source_id = $1 AND state_revision = $3
          RETURNING state_revision",
        &[&source_id, &now, &expected_state_revision],
    )?;
    if let Some(row) = updated {
        return Ok(Some(row.get(0)));
    }
    if expected_state_revision != 0 {
        return Ok(None);
    }
    let created = client.query_opt(
        "INSERT INTO engram_ingest.issue_cursors
             (source_id, etag, page_etags, status, last_polled_at, updated_at, state_revision)
         VALUES ($1, NULL, '{}'::jsonb, 'applying', $2, $2, 1)
         ON CONFLICT (source_id) DO NOTHING
         RETURNING state_revision",
        &[&source_id, &now],
    )?;
    Ok(created.map(|row| row.get(0)))
}

/// Record a failed pass without rewriting cursor fields another run may have
/// advanced. A stale failure write must never move the watermark, page ETags or
/// `last_full_scan_at` backward. Each recorded failure advances the revision so
/// a second failure based on the same old revision cannot replace this attempt's
/// mode; a stale failure may therefore be dropped entirely, which is intended.
pub fn record_issue_cursor_error(
    client: &mut Client,
    source_id: i64,
    now: DateTime<Utc>,
    error: &str,
    attempted_mode: &str,
    clear_conditional_cache: bool,
    expected_state_revision: i64,
) -> Result<(), StoreError> {
    let updated = client.execute(
        "UPDATE engram_ingest.issue_cursors
            SET status = 'error', last_error = $2, last_polled_at = $3,
                poll_mode = $4,
                etag = CASE WHEN $5 THEN NULL ELSE etag END,
                page_etags = CASE WHEN $5 THEN '{}'::jsonb ELSE page_etags END,
                state_revision = state_revision + 1,
                updated_at = $3
          WHERE source_id = $1 AND state_revision = $6",
        &[
            &source_id,
            &error,
            &now,
            &attempted_mode,
            &clear_conditional_cache,
            &expected_state_revision,
        ],
    )?;
    if updated == 0 && expected_state_revision == 0 {
        // Cold source. Insert at revision 1 so two concurrent cold failures do
        // not both match revision 0; never overwrite a newer attempt.
        client.execute(
            "INSERT INTO engram_ingest.issue_cursors
                 (source_id, status, last_error, last_polled_at, poll_mode, state_revision, updated_at)
             SELECT $1, 'error', $2, $3, $4, 1, $3
              WHERE EXISTS (SELECT 1 FROM engram_ingest.sources WHERE id = $1)
             ON CONFLICT (source_id) DO NOTHING",
            &[&source_id, &error, &now, &attempted_mode],
        )?;
    }
    Ok(())
}

/// Atomically apply one sweep's cache/row/clock changes against the cursor's
/// DB-managed state token. A full poll that commits during the sweep bumps the
/// token and makes this write stale.
#[allow(clippy::too_many_arguments)]
pub fn apply_comment_sweep_state(
    client: &mut Client,
    source_id: i64,
    expected_state_revision: i64,
    clear_page_etags: bool,
    stale_keys: &[String],
    upserts: &[IssueCommentRow],
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    let mut transaction = client.transaction()?;
    transaction.execute(
        "INSERT INTO engram_ingest.issue_cursors (source_id, status)
         VALUES ($1, 'idle')
         ON CONFLICT (source_id) DO NOTHING",
        &[&source_id],
    )?;
    let state_revision: i64 = transaction
        .query_one(
            "SELECT state_revision FROM engram_ingest.issue_cursors
              WHERE source_id = $1 FOR UPDATE",
            &[&source_id],
        )?
        .get(0);
    if state_revision != expected_state_revision {
        transaction.rollback()?;
        return Err(StoreError::StaleSnapshot);
    }
    if clear_page_etags {
        transaction.execute(
            "UPDATE engram_ingest.issue_cursors
                SET page_etags = '{}'::jsonb
              WHERE source_id = $1",
            &[&source_id],
        )?;
    }
    if !stale_keys.is_empty() {
        transaction.execute(
            "DELETE FROM engram_ingest.issue_comment_etags
              WHERE source_id = $1 AND item_key = ANY($2)",
            &[&source_id, &stale_keys],
        )?;
    }
    for row in upserts {
        transaction.execute(
            "INSERT INTO engram_ingest.issue_comment_etags
                 (source_id, item_key, fingerprint, page_etags, payload, comment_count, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (source_id, item_key) DO UPDATE SET
                 fingerprint = EXCLUDED.fingerprint,
                 page_etags = EXCLUDED.page_etags,
                 payload = EXCLUDED.payload,
                 comment_count = EXCLUDED.comment_count,
                 updated_at = EXCLUDED.updated_at",
            &[
                &source_id,
                &row.item_key,
                &row.fingerprint,
                &json_object(&row.page_etags),
                &Value::Array(row.payload.clone()),
                &row.comment_count,
                &now,
            ],
        )?;
    }
    transaction.execute(
        "UPDATE engram_ingest.issue_cursors
            SET last_comment_sweep_at = $2,
                state_revision = state_revision + 1,
                updated_at = $2
          WHERE source_id = $1",
        &[&source_id, &now],
    )?;
    transaction.commit()?;
    Ok(())
}

fn json_object(map: &BTreeMap<String, String>) -> Value {
    Value::Object(
        map.iter()
            .map(|(key, value)| (key.clone(), Value::String(value.clone())))
            .collect(),
    )
}

fn json_string_map(value: Value, context: &str) -> Result<BTreeMap<String, String>, StoreError> {
    let Some(object) = value.as_object() else {
        return Err(StoreError::InvalidState(format!(
            "{context} is not a JSON object"
        )));
    };
    object
        .iter()
        .map(|(key, value)| {
            value
                .as_str()
                .map(|value| (key.clone(), value.to_string()))
                .ok_or_else(|| {
                    StoreError::InvalidState(format!("{context}[{key:?}] is not a string"))
                })
        })
        .collect()
}

pub fn load_issue_comment_rows(
    client: &mut Client,
    source_id: i64,
) -> Result<Vec<IssueCommentRow>, StoreError> {
    let mut invalid = Vec::new();
    let rows = client
        .query(
            "SELECT item_key, fingerprint, page_etags, payload, comment_count
               FROM engram_ingest.issue_comment_etags
              WHERE source_id = $1
              ORDER BY item_key",
            &[&source_id],
        )?
        .into_iter()
        .filter_map(|row| {
            let item_key: String = row.get(0);
            let payload = row.get::<_, Value>(3);
            let Some(payload) = payload.as_array().cloned() else {
                invalid.push(item_key);
                return None;
            };
            let Ok(page_etags) = json_string_map(row.get(2), "issue_comment_etags.page_etags")
            else {
                invalid.push(item_key);
                return None;
            };
            Some(IssueCommentRow {
                item_key,
                fingerprint: row.get(1),
                page_etags,
                payload,
                comment_count: row.get(4),
            })
        })
        .collect();
    if !invalid.is_empty() {
        // A corrupt row is a cache miss, not a stream failure. Prune it so the
        // next complete pass rewrites it.
        delete_issue_comment_rows(client, source_id, &invalid)?;
    }
    Ok(rows)
}

pub fn delete_issue_comment_rows(
    client: &mut Client,
    source_id: i64,
    item_keys: &[String],
) -> Result<(), StoreError> {
    if item_keys.is_empty() {
        return Ok(());
    }
    client.execute(
        "DELETE FROM engram_ingest.issue_comment_etags
          WHERE source_id = $1 AND item_key = ANY($2)",
        &[&source_id, &item_keys],
    )?;
    Ok(())
}

/// Reconcile the comment-row inventory for a complete list snapshot: upsert
/// only rows this pass fetched or refreshed, and prune every row whose item key
/// is absent from `keep`. Reused rows are kept without a rewrite, so an
/// unchanged item does not produce a row write on every applied pass. Pruning
/// is independent of whether the pass planned document deletes.
pub fn sync_issue_comment_rows(
    client: &mut Client,
    source_id: i64,
    rows: &[IssueCommentRow],
    keep: &BTreeSet<String>,
    prune: bool,
    now: DateTime<Utc>,
    expected_state_revision: i64,
) -> Result<Option<i64>, StoreError> {
    let mut transaction = client.transaction()?;
    // Acquire the cursor row first. The sweep takes the same row lock first;
    // taking it here keeps both writers in one lock order. Only the attempt
    // that owns the revision may write comment rows.
    let bumped = transaction.query_opt(
        "UPDATE engram_ingest.issue_cursors
            SET state_revision = state_revision + 1, updated_at = $2
          WHERE source_id = $1 AND state_revision = $3
          RETURNING state_revision",
        &[&source_id, &now, &expected_state_revision],
    )?;
    let state_revision = match bumped.map(|row| row.get::<_, i64>(0)) {
        Some(revision) => revision,
        None if expected_state_revision == 0 => {
            let created = transaction.query_opt(
                "INSERT INTO engram_ingest.issue_cursors
                     (source_id, status, state_revision, updated_at)
                 VALUES ($1, 'idle', 1, $2)
                 ON CONFLICT (source_id) DO NOTHING
                 RETURNING state_revision",
                &[&source_id, &now],
            )?;
            let Some(created) = created else {
                transaction.rollback()?;
                return Ok(None);
            };
            created.get::<_, i64>(0)
        }
        None => {
            transaction.rollback()?;
            return Ok(None);
        }
    };
    for row in rows {
        transaction.execute(
            "INSERT INTO engram_ingest.issue_comment_etags
                 (source_id, item_key, fingerprint, page_etags, payload, comment_count, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (source_id, item_key) DO UPDATE SET
                 fingerprint = EXCLUDED.fingerprint,
                 page_etags = EXCLUDED.page_etags,
                 payload = EXCLUDED.payload,
                 comment_count = EXCLUDED.comment_count,
                 updated_at = EXCLUDED.updated_at",
            &[
                &source_id,
                &row.item_key,
                &row.fingerprint,
                &json_object(&row.page_etags),
                &Value::Array(row.payload.clone()),
                &row.comment_count,
                &now,
            ],
        )?;
    }
    if prune {
        let keep: Vec<String> = keep.iter().cloned().collect();
        transaction.execute(
            "DELETE FROM engram_ingest.issue_comment_etags
              WHERE source_id = $1 AND NOT (item_key = ANY($2))",
            &[&source_id, &keep],
        )?;
    }
    transaction.commit()?;
    Ok(Some(state_revision))
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TranscriptWatermark {
    pub message_count: i32,
    pub prefix_sha256: Option<Vec<u8>>,
    pub observed_message_count: i32,
    pub observed_prefix_sha256: Option<Vec<u8>>,
    pub last_processed: Option<DateTime<Utc>>,
}

pub fn load_transcript_watermark(
    client: &mut Client,
    source_id: i64,
    relative_path: &str,
) -> Result<Option<TranscriptWatermark>, StoreError> {
    let row = client.query_opt(
        "SELECT message_count, prefix_sha256, observed_message_count,
                observed_prefix_sha256, last_processed
           FROM engram_ingest.transcript_watermarks
          WHERE source_id = $1 AND relative_path = $2",
        &[&source_id, &relative_path],
    )?;
    Ok(row.map(|row| TranscriptWatermark {
        message_count: row.get(0),
        prefix_sha256: row.get(1),
        observed_message_count: row.get(2),
        observed_prefix_sha256: row.get(3),
        last_processed: row.get(4),
    }))
}

#[derive(Debug, Clone, Copy)]
pub struct TranscriptWatermarkUpdate<'a> {
    pub relative_path: &'a str,
    pub transcript_id: &'a str,
    pub message_count: i32,
    pub prefix_sha256: &'a [u8],
    pub observed_message_count: i32,
    pub observed_prefix_sha256: &'a [u8],
    pub expected_observed: Option<(i32, &'a [u8])>,
    pub hold_ack: bool,
    pub reset: bool,
}

/// Advance the ack watermark after a scan. The scan count and its parsed-prefix
/// hash only apply when no transcript retain job is pending, leased, or dead;
/// otherwise the watermark stops at the last contiguously-acknowledged window so
/// a failed retain can never be skipped.
pub fn refresh_transcript_watermark(
    client: &mut Client,
    source_id: i64,
    update: TranscriptWatermarkUpdate<'_>,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    let mut transaction = client.transaction()?;
    advance_transcript_watermark_transaction(&mut transaction, source_id, update, now)?;
    transaction.commit()?;
    Ok(())
}

pub fn delete_transcript_watermark(
    client: &mut Client,
    source_id: i64,
    relative_path: &str,
) -> Result<(), StoreError> {
    client.execute(
        "DELETE FROM engram_ingest.transcript_watermarks
          WHERE source_id = $1 AND relative_path = $2",
        &[&source_id, &relative_path],
    )?;
    Ok(())
}

/// Window document ids already planned for one transcript, with the owning
/// relative path. A present row means the window is either retained or
/// deliberately withheld, so a replay must not re-run contradiction resolution
/// or enqueue it again.
pub fn load_transcript_window_owners(
    client: &mut Client,
    source_id: i64,
    transcript_id: &str,
) -> Result<BTreeMap<String, String>, StoreError> {
    let rows = client.query(
        "SELECT w.hindsight_document_id, w.relative_path
           FROM engram_ingest.transcript_windows w
           LEFT JOIN engram_ingest.chunks c
             ON c.source_id = w.source_id
            AND c.hindsight_document_id = w.hindsight_document_id
            AND c.state = 'active'
          WHERE w.source_id = $1 AND w.transcript_id = $2
            AND (w.status = 'queued' OR c.id IS NOT NULL)",
        &[&source_id, &transcript_id],
    )?;
    Ok(rows
        .into_iter()
        .map(|row| (row.get::<_, String>(0), row.get::<_, String>(1)))
        .collect())
}

/// Signal occurrences already planned for one path. The rendered window id can
/// change when an append grows the tail context, so replay dedupe also needs the
/// stable signal position.
pub fn load_transcript_signal_indices(
    client: &mut Client,
    source_id: i64,
    relative_path: &str,
) -> Result<BTreeSet<i32>, StoreError> {
    let rows = client.query(
        "SELECT w.signal_index
           FROM engram_ingest.transcript_windows w
           LEFT JOIN engram_ingest.chunks c
             ON c.source_id = w.source_id
            AND c.hindsight_document_id = w.hindsight_document_id
            AND c.state = 'active'
          WHERE w.source_id = $1 AND w.relative_path = $2
            AND (w.status = 'queued' OR c.id IS NOT NULL)",
        &[&source_id, &relative_path],
    )?;
    Ok(rows.into_iter().map(|row| row.get::<_, i32>(0)).collect())
}

pub fn load_transcript_ownership_paths(
    client: &mut Client,
    source_id: i64,
) -> Result<BTreeSet<String>, StoreError> {
    let rows = client.query(
        "SELECT DISTINCT relative_path
           FROM engram_ingest.transcript_windows
          WHERE source_id = $1",
        &[&source_id],
    )?;
    Ok(rows
        .into_iter()
        .map(|row| row.get::<_, String>(0))
        .collect())
}

/// Remove a path's watermark and ownership atomically. Pending live
/// invalidations outlive the window so a failed PATCH can still be retried.
pub fn delete_transcript_state(
    client: &mut Client,
    source_id: i64,
    relative_path: &str,
) -> Result<(), StoreError> {
    let mut transaction = client.transaction()?;
    transaction.execute(
        "DELETE FROM engram_ingest.transcript_windows
          WHERE source_id = $1 AND relative_path = $2
            AND invalidation_state <> 'pending'",
        &[&source_id, &relative_path],
    )?;
    transaction.execute(
        "DELETE FROM engram_ingest.transcript_watermarks
          WHERE source_id = $1 AND relative_path = $2",
        &[&source_id, &relative_path],
    )?;
    transaction.commit()?;
    Ok(())
}

/// Requeue terminal transcript jobs, serialized against reconciliation by
/// locking the source row. A retain is requeued only while its chunk is active
/// at the job generation; a delete only while its chunk is still tombstoned at
/// that generation. A restore therefore cannot be raced by an old delete.
pub fn redrive_dead_transcript_jobs(
    client: &mut Client,
    source_id: i64,
    now: DateTime<Utc>,
) -> Result<u64, StoreError> {
    let mut transaction = client.transaction()?;
    transaction.query_one(
        "SELECT id FROM engram_ingest.sources WHERE id = $1 FOR UPDATE",
        &[&source_id],
    )?;
    let updated = transaction.execute(
        "UPDATE engram_ingest.jobs j
            SET state = 'pending', attempts = 0, run_after = $2, updated_at = $2
          WHERE j.source_id = $1 AND j.state = 'dead'
            AND (
                (j.kind = 'retain' AND EXISTS (
                    SELECT 1 FROM engram_ingest.chunks c
                     WHERE c.source_id = j.source_id
                       AND c.hindsight_document_id = j.hindsight_document_id
                       AND c.state = 'active'
                       AND c.generation = j.generation
                ))
                OR (j.kind = 'delete' AND EXISTS (
                    SELECT 1 FROM engram_ingest.chunks c
                     WHERE c.source_id = j.source_id
                       AND c.hindsight_document_id = j.hindsight_document_id
                       AND c.state = 'tombstoned'
                       AND c.generation = j.generation
                ))
            )",
        &[&source_id, &now],
    )?;
    transaction.commit()?;
    Ok(updated)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingInvalidation {
    pub document_id: String,
    pub transcript_id: String,
    pub bank_id: String,
    pub memory_id: String,
    pub reason: String,
}

/// Live-mode invalidations recorded with the retain plan but not acknowledged
/// yet. The ingest loop retries them after a successful ledger apply, so a crash
/// between apply and the PATCH cannot lose or repeat a successful invalidation.
pub fn load_pending_transcript_invalidations(
    client: &mut Client,
    source_id: i64,
) -> Result<Vec<PendingInvalidation>, StoreError> {
    let rows = client.query(
        "SELECT w.hindsight_document_id, w.transcript_id, s.bank_id,
                w.invalidate_memory_id, w.invalidate_reason
           FROM engram_ingest.transcript_windows w
           JOIN engram_ingest.sources s ON s.id = w.source_id
          WHERE w.source_id = $1
            AND w.invalidation_state = 'pending'
            AND w.invalidate_memory_id IS NOT NULL",
        &[&source_id],
    )?;
    Ok(rows
        .into_iter()
        .map(|row| PendingInvalidation {
            document_id: row.get(0),
            transcript_id: row.get(1),
            bank_id: row.get(2),
            memory_id: row.get(3),
            reason: row
                .get::<_, Option<String>>(4)
                .unwrap_or_else(|| "superseded".to_string()),
        })
        .collect())
}

pub fn mark_transcript_invalidation_done(
    client: &mut Client,
    source_id: i64,
    document_id: &str,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    client.execute(
        "UPDATE engram_ingest.transcript_windows
            SET invalidation_state = 'done', updated_at = $3
          WHERE source_id = $1 AND hindsight_document_id = $2
            AND invalidation_state = 'pending'",
        &[&source_id, &document_id, &now],
    )?;
    client.execute(
        "DELETE FROM engram_ingest.transcript_windows w
          WHERE w.source_id = $1 AND w.hindsight_document_id = $2
            AND w.invalidation_state = 'done'
            AND w.status = 'retained'
            AND NOT EXISTS (
                SELECT 1 FROM engram_ingest.chunks c
                 WHERE c.source_id = w.source_id
                   AND c.hindsight_document_id = w.hindsight_document_id
                   AND c.state = 'active'
            )",
        &[&source_id, &document_id],
    )?;
    Ok(())
}

pub fn load_transcript_watermark_paths(
    client: &mut Client,
    source_id: i64,
) -> Result<BTreeSet<String>, StoreError> {
    let rows = client.query(
        "SELECT relative_path
           FROM engram_ingest.transcript_watermarks
          WHERE source_id = $1",
        &[&source_id],
    )?;
    Ok(rows
        .into_iter()
        .map(|row| row.get::<_, String>(0))
        .collect())
}

pub fn delete_transcript_windows(
    client: &mut Client,
    source_id: i64,
    relative_path: &str,
) -> Result<(), StoreError> {
    client.execute(
        "DELETE FROM engram_ingest.transcript_windows
          WHERE source_id = $1 AND relative_path = $2",
        &[&source_id, &relative_path],
    )?;
    Ok(())
}

/// Compute the highest watermark that all earlier transcript jobs acknowledge.
/// A pending/leased/dead job at message count N blocks every watermark >= N.
fn advance_transcript_watermark_transaction(
    transaction: &mut postgres::Transaction<'_>,
    source_id: i64,
    update: TranscriptWatermarkUpdate<'_>,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    let TranscriptWatermarkUpdate {
        relative_path,
        transcript_id,
        message_count: scanned_message_count,
        prefix_sha256,
        observed_message_count,
        observed_prefix_sha256,
        expected_observed,
        hold_ack,
        reset,
    } = update;
    // Serialize with any concurrent scan for this path. If the observed
    // snapshot changed since this scan read it, another scan already published
    // a newer view; do not overwrite it with stale state.
    // Serialize the missing-row insert and every update for this path. Without
    // a row to lock, two first scans could otherwise both pass the None check
    // and let the older insert overwrite the newer snapshot.
    transaction.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 918_274))",
        &[&format!("{source_id}:{relative_path}")],
    )?;
    let current = transaction.query_opt(
        "SELECT message_count, observed_message_count, observed_prefix_sha256
           FROM engram_ingest.transcript_watermarks
          WHERE source_id = $1 AND relative_path = $2
          FOR UPDATE",
        &[&source_id, &relative_path],
    )?;
    let stale = match (&current, expected_observed) {
        (Some(row), Some((expected_count, expected_prefix))) => {
            let current_count: i32 = row.get(1);
            let current_prefix: Option<Vec<u8>> = row.get(2);
            current_count != expected_count || current_prefix.as_deref() != Some(expected_prefix)
        }
        (Some(_), None) => true,
        (None, Some(_)) => true,
        (None, None) => false,
    };
    if stale {
        return Ok(());
    }
    let row = transaction.query_one(
        "SELECT MAX(blocked) AS blocked,
                COALESCE(MAX(count) FILTER (
                    WHERE state = 'succeeded' AND (blocked IS NULL OR count < blocked)
                ), 0) AS safe
           FROM (
                SELECT w.message_count AS count,
                       j.state,
                       MIN(w.message_count) FILTER (
                           WHERE j.state <> 'succeeded'
                       ) OVER () AS blocked
                  FROM engram_ingest.jobs j
                  JOIN engram_ingest.transcript_windows w
                    ON w.source_id = j.source_id
                   AND w.hindsight_document_id = j.hindsight_document_id
                  JOIN engram_ingest.chunks c
                    ON c.source_id = j.source_id
                   AND c.hindsight_document_id = j.hindsight_document_id
                   AND c.generation = j.generation
                 WHERE j.source_id = $1
                   AND j.kind = 'retain'
                   AND w.relative_path = $2
           ) jobs",
        &[&source_id, &relative_path],
    )?;
    let blocked: Option<i32> = row.get(0);
    let acked: i32 = row.get(1);
    // While a retain blocks acknowledgement, keep the stored count and hash
    // untouched so they always describe the same prefix. The next unblocked
    // scan advances both together.
    let current_count: i32 = current.as_ref().map(|row| row.get(0)).unwrap_or(0);
    let effective_reset = reset && blocked.is_none() && !hold_ack;
    let candidate = if hold_ack {
        current_count
    } else if blocked.is_none() {
        if effective_reset {
            scanned_message_count
        } else {
            acked.max(scanned_message_count)
        }
    } else {
        0
    };
    let new_prefix: Option<&[u8]> = if blocked.is_none()
        && !hold_ack
        && (effective_reset || candidate == scanned_message_count)
    {
        Some(prefix_sha256)
    } else {
        None
    };
    transaction.execute(
        "INSERT INTO engram_ingest.transcript_watermarks
             (source_id, relative_path, transcript_id, message_count, prefix_sha256,
              observed_message_count, observed_prefix_sha256, last_processed, updated_at)
         VALUES ($1, $2, $3, $4, $5, $7, $8, $6, $6)
         ON CONFLICT (source_id, relative_path) DO UPDATE SET
             transcript_id = EXCLUDED.transcript_id,
             observed_message_count = CASE
                 WHEN $10 THEN EXCLUDED.observed_message_count
                 ELSE engram_ingest.transcript_watermarks.observed_message_count
             END,
             observed_prefix_sha256 = CASE
                 WHEN $10 THEN EXCLUDED.observed_prefix_sha256
                 ELSE engram_ingest.transcript_watermarks.observed_prefix_sha256
             END,
             message_count = CASE
                 WHEN $9 THEN EXCLUDED.message_count
                 ELSE GREATEST(
                     engram_ingest.transcript_watermarks.message_count,
                     EXCLUDED.message_count
                 )
             END,
             prefix_sha256 = CASE
                 WHEN $9 OR EXCLUDED.message_count
                      >= engram_ingest.transcript_watermarks.message_count
                 THEN COALESCE(
                     EXCLUDED.prefix_sha256,
                     engram_ingest.transcript_watermarks.prefix_sha256
                 )
                 ELSE engram_ingest.transcript_watermarks.prefix_sha256
             END,
             last_processed = CASE
                 WHEN $9 OR EXCLUDED.message_count
                      > engram_ingest.transcript_watermarks.message_count
                 THEN EXCLUDED.last_processed
                 ELSE engram_ingest.transcript_watermarks.last_processed
             END,
             updated_at = EXCLUDED.updated_at",
        &[
            &source_id,
            &relative_path,
            &transcript_id,
            &candidate,
            &new_prefix,
            &now,
            &observed_message_count,
            &observed_prefix_sha256,
            &effective_reset,
            &blocked.is_none(),
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_declares_every_ledger_table() {
        for table in [
            "schema_migrations",
            "sources",
            "documents",
            "chunks",
            "jobs",
            "leases",
            "tombstones",
            "issue_cursors",
            "issue_comment_etags",
            "transcript_watermarks",
            "transcript_windows",
            "ingest_events",
        ] {
            assert!(
                MIGRATIONS
                    .iter()
                    .any(|migration| migration.sql.contains(&format!("engram_ingest.{table}"))),
                "missing {table}"
            );
        }
    }

    #[test]
    fn every_migration_version_is_ordered_and_unique() {
        assert!(MIGRATIONS
            .windows(2)
            .all(|pair| pair[0].version < pair[1].version));
        assert_eq!(
            MIGRATIONS.last().map(|migration| migration.version),
            Some(12)
        );
    }

    #[test]
    fn issue_etag_json_helpers_round_trip_and_reject_non_string_values() {
        let map = BTreeMap::from([
            ("https://api.github.com/a".to_string(), "\"a\"".to_string()),
            ("https://api.github.com/b".to_string(), "\"b\"".to_string()),
        ]);
        let value = json_object(&map);
        assert_eq!(json_string_map(value, "test").expect("round trip"), map);
        assert!(matches!(
            json_string_map(Value::Array(Vec::new()), "test"),
            Err(StoreError::InvalidState(_))
        ));
        assert!(matches!(
            json_string_map(serde_json::json!({"https://api.github.com/a": 1}), "test"),
            Err(StoreError::InvalidState(_))
        ));
    }

    #[test]
    fn bank_ids_are_path_segment_safe() {
        assert!(is_valid_bank_id("kubernaut-docs"));
        assert!(is_valid_bank_id("hindsight_docs.v2"));
        assert!(!is_valid_bank_id(""));
        assert!(!is_valid_bank_id("with space"));
        assert!(!is_valid_bank_id("slash/inside"));
        assert!(!is_valid_bank_id("."));
        assert!(!is_valid_bank_id(".."));
        assert!(!is_valid_bank_id(&"a".repeat(129)));
    }
}
