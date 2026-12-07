# Metrics and Monitoring

## Overview

The Rust runtime exposes two current observability surfaces:

1. **Gateway call log** — per-tool latency, outcome, and token estimates from
   `engram-mcp`.
2. **Native ingestion logs and metrics** — per-source scans, issue polls, job
   drains, retries, and git-sync outcomes from `engram-ingest`.

The Python maintenance/report/dashboard pipeline was removed in #308. Its
effectiveness definitions are preserved at the end of this document as a
historical measurement guide only; none of its commands are runnable.

## Gateway Call Log

The Rust gateway writes one JSON line per backend call to:

```text
~/.engram/logs/gateway-calls.jsonl
```

Example row:

```json
{
  "schema_version": "gateway-calls.v1",
  "ts": "2026-08-30T15:30:00Z",
  "project": "praxis-grid",
  "backend": "docs",
  "tool": "docs_recall",
  "is_error": false,
  "result_chars": 1200,
  "est_tokens": 287,
  "latency_ms": 240,
  "outcome": "ok"
}
```

Rust rows add `latency_ms` and `outcome` (`ok`, `tool_error`, or `error`).
Workspace-routed Serena calls add `workspace` and `upstream_generation`.
Operator recovery and invalidation audit rows go to
`~/.engram/logs/serena-admin-audit.jsonl` (override with
`ENGRAM_SERENA_ADMIN_AUDIT_LOG`).

`est_tokens` is a tiktoken (`cl100k_base`) estimate, not a billed count.
Anthropic does not publish an open tokenizer, so it is the closest available
stand-in for Claude-backed sessions, not an exact match.

Log retention is covered in [LOG_RETENTION.md](LOG_RETENTION.md): 300 MiB /
30 days per family.

### Inspecting gateway usage

```bash
# Recent calls with latency and outcome
tail -50 ~/.engram/logs/gateway-calls.jsonl \
  | jq -c '{ts,project,backend,tool,outcome,latency_ms,est_tokens}'

# Error rate in the current log. Both `error` and `tool_error` count as errors.
jq -s '{total: length,
        errors: (map(select(.outcome == "error" or .outcome == "tool_error")) | length),
        error_rate: ((map(select(.outcome == "error" or .outcome == "tool_error")) | length)
                     / (if length == 0 then 1 else length end))}' \
  ~/.engram/logs/gateway-calls.jsonl

# Slowest recent calls
tail -500 ~/.engram/logs/gateway-calls.jsonl \
  | jq -s 'sort_by(.latency_ms) | reverse | .[:10] | .[] | {tool,latency_ms,outcome}'
```

## Native Ingestion

`engram-ingest` writes per-project stdout/stderr logs:

```text
~/.engram/logs/engram-ingest-<project>-stdout.log
~/.engram/logs/engram-ingest-<project>-stderr.log
```

The process prints the startup reconciliation summary and a Prometheus snapshot
only when it finishes; resident mode does not publish a live metrics snapshot.
Use the logs for live observation. The summary fields (`scanned_files`,
`matched_files`, etc.) are internal, not literal log keys. Watch these emitted
signals:

| Signal | Meaning |
|---|---|
| `engram-ingest: <project>/<tag>: … scanned, … retained …, … deleted, … tombstoned` | Docs/PDF source outcome |
| `engram-ingest: <label>: <N> item(s), <P> page(s), …` | Issue stream applied |
| `engram-ingest: <label>: not modified (<N> item(s))` | Issue stream used its cursor/ETag |
| `engram-ingest: issue stream failed: …` | Provider error or rate limit; retried later |
| `engram-ingest: … stream skipped` | Missing credential or provider configuration |
| `engram_ingest_git_sync_*` | Only in the shutdown snapshot, not live |

A rate-limited stream is not data loss. A guarded empty source is deliberate:
an unmounted bind mount must not tombstone a bank. `--once` exits non-zero for
either condition so an automated backfill cannot claim success.

### Inspecting ingestion

```bash
# One-shot backfill with a non-zero exit on skipped/guarded sources.
# Direct invocations need provider tokens; the wrapper fills them from gh/Keychain.
export GITHUB_TOKEN="${GITHUB_TOKEN:-$(gh auth token)}"
~/.engram/bin/engram-ingest run \
  --project <project> --config ~/.engram/projects.toml \
  --once --drain-timeout 120

# Or, after the service helper installed the wrapper:
# ~/.engram/run-engram-ingest.sh run --project <project> --once --drain-timeout 120

# Resident service health
# macOS
launchctl print "gui/$(id -u)/io.vectorize.engram-ingest.<project>"
# Linux
systemctl --user status engram-ingest-<project>.service

tail -50 ~/.engram/logs/engram-ingest-<project>-stderr.log
```

## Hindsight Health

```bash
curl -fsS http://localhost:8888/health
curl -fsS http://localhost:8888/v1/default/banks
```

Recall latency and response size (`result_chars`) are visible in the gateway
log rows for recall tools. The Hindsight proxy (`engram-proxy`) re-reads
`~/.engram/state/active-backend.port` per connection, so a blue/green restart
does not change the client-visible port.

## Historical: Python effectiveness guide

> **Not operational.** The following concepts came from the removed Python
> `engram-nightly-learn` and `engram.maintenance.report` pipeline. They are
> retained so the metrics definitions and past reports remain interpretable.
> There is no `python3 -m engram...` command, no `~/.engram/venv` requirement,
> and no dashboard generator in the current runtime.

### Historical metric definitions

| Metric | Formula | What it measured |
|--------|---------|-----------------|
| **Hit Rate** | hits / total_calls | Retrieval quality |
| **Correction Rate** | corrections / sessions | How often the user corrected the assistant |
| **Reduction %** | 1 - (rate_with / rate_without) | Fewer corrections when recall is active |
| **Recall Adoption %** | sessions_with_recall / total_sessions | Fraction of sessions using memory |
| **Proactive Recall %** | proactive_sessions / total_sessions | Recall without a user prompt |
| **Context Loading Cost** | chars_before_first_productive_action / 4 | Orientation tokens before real work |
| **Productivity Density** | productive_actions / (total_tokens / 1000) | Productive actions per 1K tokens |
| **Rework Ratio** | rework_tokens / total_tokens | Tokens spent on correction loops |
| **First Productive Turn** | Turn index of first productive action | Ramp-up speed |
| **Recall Latency** | ms per recall call | Interactive performance |
| **Result Count** | chunks returned per recall | Context coverage |

### Historical healthy indicators

- Hindsight hit rate above 70%; Serena hit rate above 90%.
- Correction reduction above 30% after two or more weeks.
- Recall adoption above 50%, proactive recall above 30%.
- Rework below 10%; first productive turn below 3.
- Recall latency below 2000 ms.

### Historical warning signs

- Hit rate below 50%: queries too broad or bank content stale.
- Recall adoption below 30%: plugin route or rule not triggering.
- Rework above 20%: repeated correction loops.
- Latency above 5000 ms: database or bank-size problem.

### Historical memory triage

The retired Python pipeline classified and removed ephemeral, snapshot,
short, near-duplicate, repeated-fact, and stale memories. Its log was
`~/.engram/logs/triage-report.jsonl`. The Rust runtime does not run this
triage phase; retained content stays until an operator removes it through the
Hindsight API or restores a Postgres backup.

### Historical log files

| File | Writer (retired) |
|---|---|
| `~/.engram/logs/effectiveness-report.jsonl` | Python maintenance job |
| `~/.engram/logs/recall-signals.jsonl` | Python maintenance job |
| `~/.engram/logs/triage-report.jsonl` | Python triage |
| `~/.engram/logs/fallback-retained.jsonl` | Python fallback extractor |
| `~/.engram/logs/YYYY-MM-DD.json` | Python daily report |

Current files are `gateway-calls.jsonl`, `serena-admin-audit.jsonl`, and the
`engram-ingest-<project>-{stdout,stderr}.log` pair.
