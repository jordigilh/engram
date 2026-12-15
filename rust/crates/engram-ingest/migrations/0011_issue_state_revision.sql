-- Serialize comment-sweep state writes with full polls (issue #323 review).
--
-- `sources.revision` only changes when reconciliation writes documents. A full
-- poll with an empty reconciliation can still replace comment rows and the
-- list-page ETag inventory, so the sweep uses a separate DB-managed token on
-- the cursor.

ALTER TABLE engram_ingest.issue_cursors
    ADD COLUMN IF NOT EXISTS state_revision bigint NOT NULL DEFAULT 0;
