# Rust gateway JSONL retention contract

Issue: [#279](https://github.com/jordigilh/engram/issues/279). This is the
Rust production path (`rust/crates/engram-mcp`); the Python gateway is
deprecated.

## Bounds

`gateway-calls.jsonl` is one family: the active file plus archives named
`gateway-calls.jsonl.<YYYYMMDDTHHMMSSZ>[-N]`. The family is capped at
**300 MiB or 30 days, whichever binds first**.

- Appends are serialized with an advisory `flock` on
  `.gateway-calls.jsonl.lock`.
- Rotation renames only at complete-line boundaries; a torn final line is
  truncated back to the last newline before the next append.
- Age is enforced per record (`ts`, `timestamp`, or `date`), so sparse
  traffic cannot stretch retention.
- An archive that spans the cutoff is compacted, not deleted wholesale.
- Archive generations are monotonic and sorted numerically.
- Files are created `0600`; created directories are `0700`.
- `ENGRAM_LOG_MAX_BYTES` and `ENGRAM_LOG_RETENTION_DAYS` override the
  defaults for tests/deployments.

## Record schema

`gateway-calls.v1`:

```json
{"schema_version":"gateway-calls.v1","ts":"2026-12-01T15:30:00Z","project":"praxis-grid","backend":"docs","tool":"docs_recall","is_error":false,"result_chars":1200,"est_tokens":287}
```

`ts` is RFC 3339 UTC with an explicit `Z` (FedRAMP AU-8, ASVS 16.2.2).

## Query cookbook

Per-day/per-tool usage and latency (DuckDB):

```sh
duckdb -c "SELECT ts::TIMESTAMPTZ::DATE AS day, backend, tool, count(*) AS calls, avg(est_tokens) AS avg_tokens FROM read_json_auto('$HOME/.engram/logs/gateway-calls.jsonl*') GROUP BY 1,2,3 ORDER BY 1 DESC, 4 DESC;"
```

Top backends in the last 7 days:

```sh
jq -r 'select((.ts | fromdateiso8601) >= (now - 7*86400)) | .backend' \
  ~/.engram/logs/gateway-calls.jsonl* | sort | uniq -c | sort -rn | head -10
```

## Control mapping

| Objective | Behavior | Evidence |
|---|---|---|
| FedRAMP AU-8 | RFC 3339 `Z` timestamps | `log_rotation::timestamp`, `metrics::tests::result_chars_counts_characters_not_bytes` |
| FedRAMP AU-9 | `0600`/`0700`, flock, whole-line rotation, torn-tail repair, symlink-free active path | `log_rotation::tests` |
| FedRAMP AU-11 / SI-12 | 300 MiB/30 days, per-record age, archive compaction | `rotation_keeps_every_whole_record_within_cap`, `sparse_records_age_out_of_the_active_file`, `archive_spanning_cutoff_keeps_fresh_records` |
| FedRAMP AU-12 | stable `schema_version`, complete records | `metrics::tests` |
| OWASP ASVS 15.4.1/15.4.2 | atomic rename, flock, concurrency test | `concurrent_appends_keep_every_line_whole` |
| OWASP ASVS 16.2.2/16.4.2 | UTC offset, private modes | `timestamp_has_explicit_utc_offset`, `appends_private_file_and_complete_record` |
