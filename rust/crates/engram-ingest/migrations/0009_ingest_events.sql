-- Append-only ingest audit events (issue #263 / C5; NIST AU-2, AU-3, AU-9,
-- AU-11, AU-12; ASVS 16.2.1, 16.3.3, 16.3.4, 16.4.2).
--
-- A rejected PDF currently aborts the whole source snapshot so the manifest is
-- never partially applied. This table records why that pass was skipped:
-- source identity, relative path, SHA-256 of the rejected bytes, error class,
-- bounded detail, and a UTC timestamp. Rows are append-only; retention uses
-- `prune_ingest_events`, which is the only delete path.
CREATE TABLE IF NOT EXISTS engram_ingest.ingest_events (
    id              bigserial PRIMARY KEY,
    source_id       bigint NOT NULL
                        REFERENCES engram_ingest.sources(id) ON DELETE CASCADE,
    event_type      text NOT NULL
                        CHECK (event_type IN ('source_skipped', 'document_rejected')),
    relative_path   text,
    content_sha256  bytea
                        CHECK (content_sha256 IS NULL OR octet_length(content_sha256) = 32),
    size_bytes      bigint CHECK (size_bytes IS NULL OR size_bytes >= 0),
    error_class     text NOT NULL
                        CHECK (error_class ~ '^[a-z0-9_]{1,64}$'),
    detail          text NOT NULL,
    occurred_at     timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS ingest_events_source_time_idx
    ON engram_ingest.ingest_events (source_id, occurred_at DESC);

CREATE INDEX IF NOT EXISTS ingest_events_time_idx
    ON engram_ingest.ingest_events (occurred_at);

-- AU-9: protect audit information from modification. Updates are always
-- refused. Deletes are refused unless the caller entered the retention window
-- with `SET LOCAL engram_ingest.audit_retention = 'on'`; the supported path is
-- `prune_ingest_events`. This is a cooperative guard, not an authorization
-- boundary: tamper resistance additionally needs the runtime role to be denied
-- UPDATE/DELETE/TRUNCATE on this table, with a separate retention role.
CREATE OR REPLACE FUNCTION engram_ingest.ingest_events_append_only()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        RAISE EXCEPTION 'engram_ingest.ingest_events is append-only';
    END IF;
    IF current_setting('engram_ingest.audit_retention', true) IS DISTINCT FROM 'on' THEN
        RAISE EXCEPTION
            'engram_ingest.ingest_events is append-only; use prune_ingest_events for retention';
    END IF;
    RETURN OLD;
END;
$$;

DROP TRIGGER IF EXISTS ingest_events_append_only ON engram_ingest.ingest_events;
CREATE TRIGGER ingest_events_append_only
    BEFORE UPDATE OR DELETE ON engram_ingest.ingest_events
    FOR EACH ROW
    EXECUTE FUNCTION engram_ingest.ingest_events_append_only();

-- Row triggers do not fire for TRUNCATE, which would otherwise erase the whole
-- audit table without the retention path (AU-9). Retention tooling and the
-- test harness enter the same explicit window.
CREATE OR REPLACE FUNCTION engram_ingest.ingest_events_no_truncate()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF current_setting('engram_ingest.audit_retention', true) IS DISTINCT FROM 'on' THEN
        RAISE EXCEPTION
            'engram_ingest.ingest_events cannot be truncated; use prune_ingest_events for retention';
    END IF;
    RETURN NULL;
END;
$$;

DROP TRIGGER IF EXISTS ingest_events_no_truncate ON engram_ingest.ingest_events;
CREATE TRIGGER ingest_events_no_truncate
    BEFORE TRUNCATE ON engram_ingest.ingest_events
    FOR EACH STATEMENT
    EXECUTE FUNCTION engram_ingest.ingest_events_no_truncate();
