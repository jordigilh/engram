-- Conditional GitHub issue polling (issue #323).
--
-- `page_etags` is a change detector for a complete full-pass list snapshot:
-- a map from the absolute page URL in the provider's `Link` chain to that
-- page's ETag. An empty map means no conditional replay; it can never make a
-- stream report "not modified".
--
-- `last_comment_sweep_at` is the sweep clock. It is stored on the cursor rather
-- than derived from `issue_comment_etags.updated_at`, because unchanged rows
-- are intentionally never rewritten.

ALTER TABLE engram_ingest.issue_cursors
    ADD COLUMN IF NOT EXISTS page_etags jsonb NOT NULL DEFAULT '{}'::jsonb;

ALTER TABLE engram_ingest.issue_cursors
    ADD COLUMN IF NOT EXISTS last_comment_sweep_at timestamptz;

CREATE TABLE IF NOT EXISTS engram_ingest.issue_comment_etags (
    source_id     bigint NOT NULL REFERENCES engram_ingest.sources(id) ON DELETE CASCADE,
    item_key      text NOT NULL,
    fingerprint   text NOT NULL,
    page_etags    jsonb NOT NULL DEFAULT '{}'::jsonb,
    payload       jsonb NOT NULL,
    comment_count integer,
    updated_at    timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (source_id, item_key)
);

CREATE INDEX IF NOT EXISTS issue_comment_etags_source_idx
    ON engram_ingest.issue_comment_etags (source_id);
