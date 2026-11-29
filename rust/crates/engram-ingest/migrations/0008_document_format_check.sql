-- Constrain the persisted source format (issue #263 / C9; NIST CM-6, SI-7).
--
-- `sources` is one table for every stream; the supported values are the real
-- formats written by SourceRecord constructors: docs (`markdown`, `pdf`) and
-- non-file streams (`issue`, `transcript`). The docs runtime already validates
-- `document_format` at config load; this constraint makes the database reject
-- any other writer instead of trusting every future caller to repeat that
-- check.
ALTER TABLE engram_ingest.sources
    DROP CONSTRAINT IF EXISTS sources_document_format_check;
ALTER TABLE engram_ingest.sources
    ADD CONSTRAINT sources_document_format_check
    CHECK (document_format IN ('markdown', 'pdf', 'issue', 'transcript'));
