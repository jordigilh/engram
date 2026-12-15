-- Incremental GitHub issue/PR polling (issue #324; NIST SI-10, AU-12, CM-6).
--
-- A delta pass fetches only items newer than `last_updated` and never plans
-- IssueRemoved deletes. `last_full_scan_at` is NULL for every existing row so
-- the first pass after upgrade is a complete snapshot; a full pass then records
-- its completion and the observed stream limit. `effective_limit` is nullable
-- only because it is first observed by that full pass.
--
-- #323 landed first and owns migrations 0010/0011; this takes 0012.
ALTER TABLE engram_ingest.issue_cursors
    ADD COLUMN IF NOT EXISTS poll_mode text NOT NULL DEFAULT 'full'
        CHECK (poll_mode IN ('delta', 'full')),
    ADD COLUMN IF NOT EXISTS last_full_scan_at timestamptz,
    ADD COLUMN IF NOT EXISTS last_delta_item_count integer NOT NULL DEFAULT 0
        CHECK (last_delta_item_count >= 0),
    ADD COLUMN IF NOT EXISTS effective_limit integer;
