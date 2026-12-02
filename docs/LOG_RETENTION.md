# Gateway JSONL retention and query contract

Issue: [#279](https://github.com/jordigilh/engram/issues/279).

The gateway-owned JSONL families listed below are bounded by **300 MiB and
30 days per family, whichever binds first**. A family is one active file
plus its archives:

```
gateway-calls.jsonl
gateway-calls.jsonl.20261201T000000Z
gateway-calls.jsonl.20261201T000000Z-1
```

Rotation happens only between records. The writer serializes the
read-decide-append-rotate sequence with an advisory `flock` on
`.gateway-calls.jsonl.lock`, writes one complete line, then renames the
active file when the family needs room. An archive therefore always ends at
a newline. If a crash leaves a torn final line, the next append repairs it by
truncating back to the last complete newline before writing.

Files are created `0600` inside `0700` directories. The active file rotates
once it would pass half the family cap, so archives can coexist instead of
one full active file flushing history on every write. The oldest whole
archive is deleted first when either bound binds. Age is enforced per
record as well: if an active file's oldest `ts`/`timestamp`/`date` is past
the window, expired lines are compacted out at the next append, so sparse
traffic cannot stretch retention.

## Owners and schemas

| Family | Writer | `schema_version` |
|---|---|---|
| `gateway-calls.jsonl` | `engram.pipeline.engram_gateway._log_gateway_call` | `gateway-calls.v1` |
| `zvec-cocoindex-shadow.jsonl` | `engram.pipeline.zvec_policy.append_shadow_jsonl` | `zvec-cocoindex-shadow.v2` |
| `effectiveness-report.jsonl` | `engram.pipeline.nightly_learn.write_effectiveness_report` | `effectiveness-report.v1` |
| `opencode-nudges.jsonl` | `opencode-plugin/log-rotation.ts` via `index.ts` | `opencode-nudges.v1` |

Functional queues and retry backlogs in the same directory are **not**
audit logs and are never rotated or cleaned by this policy:
`contradictions-pending.jsonl`, `contradictions-auto-resolved.jsonl`,
`fallback-retained.jsonl`, `recall-signals.jsonl`, caches and `.bak` copies.
The cleanup CLI hard-excludes them even if an operator widens `--include`.

The rotation implementation is `src/engram/pipeline/log_rotation.py`; the
plugin mirrors it in `opencode-plugin/log-rotation.ts` (serialized inside
the plugin process, where metrics are best-effort and must never block a
session). The gateway, which owns the authoritative usage record, uses the
cross-process `flock`.

### `gateway-calls.v1`

```json
{"schema_version":"gateway-calls.v1","ts":"2026-12-01T15:30:00","project":"praxis-grid","backend":"docs","tool":"docs_recall","is_error":false,"result_chars":1200,"est_tokens":287}
```

`ts` is UTC seconds. `est_tokens` is a tiktoken `cl100k_base` estimate, not
a billed count.

### `zvec-cocoindex-shadow.v2`

`v2` makes the breaking change from #279 explicit: `arguments.query` and
`arguments.queries` are retained as text, while source/response content
stays redacted. Credential-shaped substrings in a query (bearer tokens,
`sk-…`, GitHub/AWS keys, `api_key=…`) are replaced with
`[redacted-secret]`.

```json
{"schema_version":"zvec-cocoindex-shadow.v2","id":"…","timestamp":"2026-12-01T15:30:00+00:00","tool":"zvec_grep_search","arguments":{"root":"/src/repo","query":"resource normalization","limit":10},"primary":{"engine":"zvec-grep","elapsed_ms":42.1,"response":{"redacted":true,"items":3}},"shadow":{"engine":"cocoindex","elapsed_ms":81.0,"response":{"redacted":true,"items":2}},"workspace":"/src/repo","branch":"main","commit":"abc123","dirty":false,"comparison":{"reference_engine":"cocoindex","status":"compared"},"redaction":"query-clear-response-redacted-v2"}
```

Consumers filtering on `schema_version == "zvec-cocoindex-shadow.v1"` must
accept `v2`; the v1 `query` field was an object such as
`{"redacted":true,"chars":24}`, so query analysis over old and new records
should coalesce both shapes.

### `effectiveness-report.v1`

The existing report object plus `schema_version`. Only the first line of a
multi-day aggregation may predate the field; consumers treat a missing
version as `effectiveness-report.v1`.

### `opencode-nudges.v1`

Nudge and engram-tool-use events now carry `schema_version`; all previous
fields (`kind`, `ts`, `sessionID`, …) are unchanged.

## One-time cleanup (issue #279)

The cleanup command is read-only unless `--apply` is passed. It prints the
exact deletion/truncation list, oldest first per family.

```sh
# Review the proposed cut for managed JSONL families (safe, no writes)
python3 -m engram.maintenance.prune_logs --dry-run

# Include service *.log files for the reviewed one-time backlog cut
python3 -m engram.maintenance.prune_logs --dry-run --include-service-logs

# Machine-readable list for the PR / change ticket
python3 -m engram.maintenance.prune_logs --include-service-logs --json > /tmp/engram-log-cut.json

# Execute the reviewed list (stop writers for any truncate action first)
python3 -m engram.maintenance.prune_logs --apply --include-service-logs
```

Only the four allowlisted families above are considered by default.
Service `*.log` files (the bulk of the 8.8 GB one-time backlog) need the
explicit `--include-service-logs` opt-in; an operator can widen further with
`--include`. Functional state files and `.bak` copies are hard-excluded.
Whole files older than 30 days
are deleted. If a family is still over 300 MiB, whole archives are deleted
oldest-first; a single oversized active file is rewritten to its newest
whole-line tail and the plan marks it `requires_writer_restart`. Symlinks
are ignored. `--include`/`--exclude` widen or narrow the scope explicitly.
Nothing is deleted or truncated before `--apply`.

**Upgrade authorization.** Deploying a build that contains this change
authorizes the writers to enforce the 300 MiB / 30 day bound on pre-existing
records in their own families, because the alternative is leaving the
unbounded backlog in place. The reviewed dry-run cut above is the rollback
artifact for that decision. If pre-upgrade content must be preserved for
forensics, copy or archive it before deploying; running the cleanup CLI first
is optional for the writer path but required for service `*.log` files.

## Query cookbook

Top 10 query roots in the last 7 days (archives included):

```sh
jq -r 'select((.timestamp | sub("\\.[0-9]+";"") | sub("\\+00:00$";"Z") | fromdateiso8601) >= (now - 7*86400)) | (.arguments.root // .workspace // empty)' \
  ~/.engram/logs/zvec-cocoindex-shadow.jsonl* | sort | uniq -c | sort -rn | head -10
```

Same question in DuckDB:

```sh
duckdb -c "SELECT coalesce(json_extract_string(arguments, '$.root'), workspace) AS root, count(*) AS calls FROM read_json_auto('$HOME/.engram/logs/zvec-cocoindex-shadow.jsonl*') WHERE timestamp::TIMESTAMPTZ > now() - INTERVAL 7 DAY GROUP BY 1 ORDER BY 2 DESC LIMIT 10;"
```

Per-day/per-tool gateway usage and latency (DuckDB):

```sh
duckdb -c "SELECT ts::DATE AS day, backend, tool, count(*) AS calls, avg(est_tokens) AS avg_tokens FROM read_json_auto('$HOME/.engram/logs/gateway-calls.jsonl*') GROUP BY 1,2,3 ORDER BY 1 DESC, 4 DESC;"
```

All queries use the stable `schema_version` contract above; the archive glob
keeps rotated records in the answer.

## Control mapping

| Objective | Behavior | Evidence |
|---|---|---|
| FedRAMP AU-9 (audit information protection) | `0600` files / `0700` dirs, locked whole-line rotation, torn-tail repair, symlink refusal | `tests/test_log_rotation.py::test_append_creates_private_directory_and_file_with_one_complete_record`, `::test_rotation_preserves_every_whole_jsonl_record`, `::test_a_torn_final_line_is_repaired_before_the_next_append`, `::test_a_symlinked_log_path_is_refused` |
| FedRAMP AU-11 (audit retention) | 300 MiB / 30 days per family, injected-clock tests | `::test_rotation_preserves_every_whole_jsonl_record`, `::test_archives_older_than_retention_are_removed`, `::test_idle_active_file_is_dropped_when_older_than_retention`, `tests/test_engram_gateway.py::TestGatewayCallMetricsLogging::test_sustained_calls_stay_within_injected_size_and_age_bounds` |
| FedRAMP AU-12 / OWASP ASVS 16.1.1 | complete records, stable `schema_version`, query text retained | `tests/test_zvec_policy.py::test_redaction_keeps_query_text_and_redacts_content_and_response`, `::test_append_shadow_jsonl_keeps_query_and_redacts_content_with_private_modes` |
| OWASP ASVS 16.3.3 / 16.4.1 (log protection) | credential-shaped query values masked; response bodies redacted | `tests/test_zvec_policy.py::test_query_secrets_are_masked_without_dropping_surrounding_query_text` |
| OWASP ASVS 16.3.4 (log retention/processing) | one-time cleanup is dry-run by default and lists every action | `tests/test_prune_logs.py` |
