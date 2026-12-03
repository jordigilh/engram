# Metrics and Effectiveness Monitoring

## Overview

Engram tracks four categories of metrics to evaluate whether the memory system
reduces mistakes and improves productivity:

1. **MCP Usage** — How often each tool is called and whether it returns useful results
2. **Effectiveness** — Correlation between recall usage and correction rates
3. **Proactive Recall** — Whether the agent uses memory autonomously without user prompting
4. **Recall Quality** — Latency and result counts from maintenance health probes

## Token and Cost Side Effects

Engram's primary goal is developer effectiveness — more accurate reviews and
feature work, grounded in the current corpus, with fewer exploratory sweeps
to get there (see the main [README](../README.md)'s "What it solves" and "Key
features"). Lower token consumption follows directly from that (fewer
sweeps, fewer correction loops to redo work) — it's a measured consequence,
not the reason Engram exists. The numbers below quantify that side effect.

**Engram's own operating cost** (configured retain extraction during explicit
maintenance may use an LLM; manual mental-model generation is agent-authored;
recall and CocoIndex sync are local and free):

| Operation | Model | Frequency | Cost |
|-----------|-------|-----------|------|
| Recall | Local (no LLM) | Every response | $0 |
| Retain | Haiku 4.5 | Per maintenance run | Varies |
| CocoIndex sync | Local (no LLM) | Continuous | $0 |

**≈ $0.12 per reference full learning cycle**; actual cost depends on the
number of windows and configured models in the maintenance run.

**Where that shows up in session token cost** (fewer exploration sweeps +
fewer correction loops, not a change to the productive work itself):

| Phase | Without Engram | With Engram |
|-------|---------------|-------------|
| Context loading (exploration/education) | ~8,400 tokens | ~200 tokens |
| Corrections (rework) | ~3.2/session × ~5K each | ~0.8/session × ~5K each |
| Productive work | Same | Same |
| **Total session cost** | **~62K tokens** | **~45K tokens** |

At 5 sessions/day over a month, this translates to:

- **~17K fewer tokens/session** in wasted context loading and corrections
- **~1.7M tokens/month saved** (20 working days × 5 sessions)
- At Sonnet pricing (~$15/M tokens): **~$25/month saved** for **$3.60/month** cost

## Data Collection

### Real-time: Client Hook (optional Cursor integration)

A `afterMCPExecution` hook logs every MCP tool call as it happens:

```
~/.engram/logs/mcp-calls.jsonl
```

Each line contains:
```json
{
  "ts": "2026-06-11T15:30:00",
  "server": "hindsight",
  "tool": "recall",
  "hit": true,
  "result_chars": 1200,
  "duration_ms": 850,
  "is_error": false
}
```

**Hit/miss classification:**
- `hit = true`: result contained >10 characters of content
- `hit = false`: empty result, error, or no useful content returned

### Real-time: Gateway Call Log (token estimates)

`~/.engram/logs/mcp-calls.jsonl` above is written client-side by a Cursor
hook, whose `afterMCPExecution` payload usually omits the actual response
text (`result_chars` is best-effort and frequently 0 -- see
`cursor/hooks/log-mcp-calls.sh`'s own comment). For any repo routed through
`engram-gateway` (`src/engram/pipeline/engram_gateway.py`), a second,
gateway-owned log fills that gap, since the gateway sees the real,
un-redacted response for every backend it proxies:

```
~/.engram/logs/gateway-calls.jsonl
```

Each line contains:
```json
{
  "schema_version": "gateway-calls.v1",
  "ts": "2026-08-30T15:30:00Z",
  "project": "praxis-grid",
  "backend": "docs",
  "tool": "docs_recall",
  "is_error": false,
  "result_chars": 1200,
  "est_tokens": 287
}
```

The Rust gateway's call rows add `latency_ms` and `outcome` (`ok`,
`tool_error`, or `error`); the Python gateway still writes the original fields
only. Workspace-routed Serena calls in the Rust gateway additionally carry
`workspace` (the requested checkout) and `upstream_generation` (supervisor
process generation, so a recycle/respawn is visible). Operator recovery and
invalidation audit rows are written to
`~/.engram/logs/serena-admin-audit.jsonl` (override with
`ENGRAM_SERENA_ADMIN_AUDIT_LOG`).

The Rust gateway covers this format at 300 MiB / 30 days per family; see
[LOG_RETENTION.md](LOG_RETENTION.md).

`est_tokens` is a **tiktoken (cl100k_base) estimate**, not an exact billed
count: Anthropic doesn't publish an open tokenizer, so this is the closest
widely-available stand-in for Claude-backed agent sessions, not an exact
match. There is currently no local, real-time surface (Cursor hook, CLI, or
SDK) that reports actual per-tool-call token usage -- real backend-reported
counts only exist via the Team-plan Admin API or Enterprise OTel export,
both at per-turn (not per-tool-call) granularity and neither queryable
synchronously from a hook.

`python3 -m engram.maintenance.report` (the on-demand CLI report, not
`engram-nightly-learn`'s
LLM-calling pipeline) rolls this up into a "GATEWAY MCP CALL TOKEN USAGE"
section: total/average tokens, and a per-tool breakdown ranked by token
consumption. Pure local aggregation over the JSONL file above -- no LLM
call involved.

### Response-Shaping Spike

The experimental lexical JSON-whitespace compactor lives in
`spike/response_shaping.py` and is not imported or invoked by the production
gateway. The live benchmark found that Hindsight already returns compact JSON,
so the spike produced `0.0%` savings while adding unnecessary response-scan
work. See `docs/MCP_RESPONSE_SHAPING_BENCHMARK.md` for the findings.

If a future model-facing compaction strategy is developed, it should remain a
separate experiment until it demonstrates useful semantic reduction on real
traffic and preserves identifiers, provenance, paths, lines, graph edges,
diagnostics, and evidence.

### Maintenance: Effectiveness Analysis

An `engram-nightly-learn` run produces two outputs:

**Daily report** (`~/.engram/logs/YYYY-MM-DD.json`):
- Corrections detected per transcript
- Instructions detected
- Token usage for retain extraction
- Bank stats (nodes, documents, links)
- Recall probe latency and results

**Effectiveness report** (`~/.engram/logs/effectiveness-report.jsonl`):
- Per-server call counts and hit rates
- Correction rate comparison (sessions with recall vs. without)
- Estimated correction reduction percentage
- Proactive recall rate (sessions where agent recalls without user prompting)
- Per-turn recall density
- Session length proxy (message count)

## Metrics Definitions

| Metric | Formula | What it measures |
|--------|---------|-----------------|
| **Hit Rate** | hits / total_calls | Retrieval quality — are queries returning relevant content? |
| **Correction Rate** | corrections / sessions | How often you need to correct the assistant |
| **Reduction %** | 1 - (rate_with / rate_without) | Improvement from memory: fewer corrections when recall is active |
| **Recall Adoption %** | sessions_with_recall / total_sessions | What fraction of sessions use memory at all |
| **Proactive Recall %** | proactive_sessions / total_sessions | Sessions where agent recalled without user mentioning memory |
| **Per-turn Recall %** | turns_with_recall / total_turns | Density of recall usage within sessions |
| **Context Loading Cost** | chars_before_first_productive_action / 4 | Tokens consumed to orient the agent before real work starts |
| **Productivity Density** | productive_actions / (total_tokens / 1000) | Productive actions per 1K tokens — higher is better |
| **Rework Ratio** | rework_tokens / total_tokens | Fraction of tokens wasted on correction loops — lower is better |
| **Rework %** | rework_ratio × 100 | Same as rework ratio, expressed as percentage |
| **Rework Tokens** | Σ(post-correction segment / 2) | Estimated tokens wasted redoing work after each user correction |
| **First Productive Turn** | Turn index of first productive action | How quickly the agent starts real work — lower is better |
| **Recall Latency** | ms per recall call | Performance health — should be <2s for good UX |
| **Result Count** | chunks returned per recall | Coverage — more results = richer context |
| **Triage Flagged %** | flagged / total_memories | Memory hygiene: what fraction of stored memories is noise |
| **Triage Deletable** | documents where all memories are flagged | Cleanup yield: documents safe to remove entirely |

## Generating Reports

### Quick summary (last 7 days)

```bash
python3 -m engram.maintenance.report
```

### Extended period

```bash
python3 -m engram.maintenance.report --days 30
```

### Machine-readable (for dashboards or scripts)

```bash
python3 -m engram.maintenance.report --json
python3 -m engram.maintenance.report --csv
```

### Example output

```
======================================================================
  ENGRAM EFFECTIVENESS REPORT — Last 7 days
  Generated: 2026-06-11 18:51
======================================================================

  MCP USAGE BY SERVER
  ------------------------------------------------------------------
  Server                           Calls    Hits  Misses  Hit Rate
  ------------------------------------------------------------------
  hindsight                           45      38       7     84.4%
  engram gateway                      32      28       4     87.5%
  project code search                 18      14       4     77.8%
  Serena                              67      63       4     94.0%
  ------------------------------------------------------------------
  TOTAL                              162     143      19     88.3%

  EFFECTIVENESS (Corrections Reduction)
  ------------------------------------------------------------------
  Sessions with recall:       12  (avg 0.83 corrections/session)
  Sessions without recall:     8  (avg 3.25 corrections/session)
  Estimated correction reduction: 74.5%

  PROACTIVE RECALL (Is the agent using memory without being asked?)
  ------------------------------------------------------------------
  Recall adoption:     60.0% of sessions use recall
  Proactive recall:    45.0% of sessions recall without user prompting
  Per-turn recall:      1.2% of agent turns include a recall call

  Healthy: Agent is proactively recalling in most sessions.

  SESSION DISTRIBUTION (How sessions break down by size)
  ------------------------------------------------------------------
  Bucket              With Recall    Without Recall     Total
  ------------------------------------------------------------------
  Trivial (<5K)                 5                 3         8
  Small (5-15K)                 4                 2         6
  Medium (15-100K)              6                 1         7
  Large (>100K)                 3                 0         3
  ------------------------------------------------------------------

  RECALL SESSION STATS (Non-trivial sessions with recall)
  ------------------------------------------------------------------
  Sessions:                   13
  Corrections/session:      0.83
  Rework %:                  4.2%
  Productivity density:    0.3100  (productive actions per 1K tokens)
  First productive turn:     2.3

  WEEKLY TREND (Recall sessions only, from epoch)
  ------------------------------------------------------------------
  Epoch: 2026-06-26 (0 days ago)
  Stabilization window: 7 days remaining

  Week         Sessions  Corr/Sess  Rework%  ProdDensity   1st Prod
  ------------------------------------------------------------------
  2026-W26           13       0.83     4.2%       0.3100        2.3
  ------------------------------------------------------------------

   RECALL PROBE QUALITY (Maintenance Health Check)
  ------------------------------------------------------------------
  Bank                            Probes  Avg Latency  Avg Results
  ------------------------------------------------------------------
  shared-memory                        7      850ms         22.3
  <project>-docs                      14      1200ms        31.5
  <project>-issues                     7      1900ms         9.0

  MENTAL MODELS
  ------------------------------------------------------------------
  Bank                      Model                      Content    Refreshed
  ------------------------------------------------------------------
  shared-memory             coding-conventions          5838 ch   2026-06-12
  shared-memory             testing-methodology         8236 ch   2026-06-12
  <project>-docs            project-architecture         9937 ch   2026-06-12
   <project>-issues          active-priorities           8501 ch   2026-06-13
  ------------------------------------------------------------------
  Total synthesized knowledge: 94,174 characters across 9 models
======================================================================
```

## Interpreting Results

### Healthy indicators

- **Hit rate > 70%** for hindsight banks (recall is finding relevant memories)
- **Hit rate > 90%** for Serena (type queries should almost always succeed)
- **Correction reduction > 30%** after 2+ weeks of data
- **Recall adoption > 50%**: The agent is using memory in most sessions
- **Proactive recall > 30%**: The agent initiates recall without user prompting
- **Rework % < 10%**: Less than 10% of tokens are wasted on correction loops
- **Productivity density trending up**: More productive actions per token over time
- **First productive turn < 3**: Agent starts real work quickly with recalled context
- **Recall latency < 2000ms** (local embeddings should be fast)

### Warning signs

- **Hit rate < 50%**: Queries may be too broad or bank content is stale
- **Correction rate increasing**: New patterns not being captured — check maintenance logs
- **Recall adoption < 30%**: The OpenCode plugin/rule may not be triggering — check its route and policy
- **Proactive recall 0%**: Agent only recalls when user explicitly asks — rule wording may need strengthening
- **Rework % > 20%**: Significant tokens going to correction loops — investigate content quality
- **Productivity density declining week over week**: Agent efficiency is degrading — check for content staleness
- **First productive turn > 5**: Agent is slow to start work — rule or recall content may need improvement
- **Latency > 5000ms**: Database may need optimization or bank is too large
- **Zero Serena calls**: Agent may not be using code intelligence — check the gateway route

### Actions

- **Low hit rate on project docs/issues**: Check the configured CocoIndex flow and
  `gh auth status`; use the [Issue Ingestion](ISSUE_INGESTION.md) guide for a
  scoped backfill
- **High corrections with recall active**: Retained patterns may be outdated — have the agent recall current facts and review the relevant manual model
- **Mental models stale**: Have the agent recall current facts, regenerate the Markdown, and replace it with `docs_manual_mental_model` or `issues_manual_mental_model`
- **Low proactive recall**: Strengthen the `alwaysApply` rule wording, ensure it says "ALWAYS recall before starting work"
- **gopls not being used**: Check the Serena/OpenCode gateway route and restart the language-server daemon

## Memory Triage

The maintenance run includes a triage phase that identifies and removes low-value
memories to keep the knowledge graph clean and retrieval relevant.

### What gets flagged

| Category | Description |
|----------|-------------|
| **Ephemeral** | Assistant/user action narration, CI status, build results — transient facts with no lasting value |
| **Snapshot** | Point-in-time state ("running v1.4.0-rc3", "waiting for X") that becomes stale |
| **Short** | Memories under 80 characters that lack sufficient context |
| **Near-duplicate** | Memories with >85% text similarity (keeps the newer one) |
| **Repeated-fact** | The same factual claim restated 3+ times (keeps the most recent) |
| **Stale** | Flagged memories older than 14 days |

Memories containing valuable patterns (architecture decisions, ADRs, conventions,
root-cause explanations) are protected from classification even if they match
ephemeral patterns.

### Rearrange strategy

Hindsight stores memories grouped under documents. The triage script handles
both fully-flagged and mixed documents:

- **Fully flagged documents** (all memories are noise): deleted outright.
- **Mixed documents** (some flagged, some valuable): *rearranged* — the
  original document is deleted and only the valuable memories are re-retained
  through the bank's chunks configuration (verbatim storage, with no LLM
  re-extraction cost).
  Each re-retained memory gets a unique `document_id` to satisfy the batch API
  constraint (no duplicate `document_id` values per batch).

### Running manually

```bash
# Dry-run (report only)
python3 -m engram.pipeline.triage_memories

# Apply deletions
python3 -m engram.pipeline.triage_memories --apply

# JSON output for scripting
python3 -m engram.pipeline.triage_memories --json

# Adjust stale threshold
python3 -m engram.pipeline.triage_memories --stale-days 7
```

### Recovery after data loss

If triage (or any operation) causes unexpected memory loss, use the recovery
script to rebuild the bank from transcripts:

```bash
# Dry-run: show how many windows would be re-extracted
python3 -m engram.maintenance.recover_memories

# Apply: reset watermarks, reprocess all transcripts
python3 -m engram.maintenance.recover_memories --apply

# Limit to last N days of transcripts
python3 -m engram.maintenance.recover_memories --apply --max-age 30
```

The recovery script backs up `watermarks.json` and `retained-hashes.json`
before resetting them, then re-extracts all corrections and instructions via
the normal Haiku pipeline. Watermarks are restored after recovery so the
maintenance run doesn't double-process.

### Healthy indicators

- **Flagged % decreasing over time**: The retain pipeline is producing cleaner content
- **Deletable docs per run < 5**: Most noise is mixed with valuable content (expected)
- **Ephemeral count stable or declining**: The LLM extraction is learning to skip narration
- **Re-retained count matches kept count**: All valuable memories survived rearrange

### Warning signs

- **Re-retained < kept**: Some re-retain batches failed — check for API errors in logs
- **Memory count drops sharply after triage**: Rearrange may have failed — run `python3 -m engram.maintenance.recover_memories`

### Triage log

Results are appended to `~/.engram/logs/triage-report.jsonl` with per-run breakdowns.

## Fallback Extraction Backlog

`engram-nightly-learn`'s `retain_windows()` calls hindsight-api to run its
server-side (Haiku-based) extraction on every correction/instruction window.
Before GitHub issue #5, a transient failure of that call (Vertex AI outage,
timeout, network blip) silently dropped the window — the bare `except
Exception` logged an error and moved on, with no recovery path.

`fallback_extract.py` closes that gap: `HTTPError`/`URLError`/`TimeoutError`
specifically (not every exception — see its module docstring) are now
buffered locally as a cheap, offline heuristic extraction (entity/topic/
salience regexes, no LLM call) instead of being lost outright.

### Checking the backlog

```bash
python3 -m engram.maintenance.report
```

surfaces a `FALLBACK-EXTRACTED (Vertex AI unavailable on hindsight-api)`
section whenever the backlog is nonzero (see `count_fallback_backlog()`).

### Reprocessing

Once hindsight-api's Vertex AI dependency has recovered, retry every
buffered entry against the real extraction pipeline:

```bash
~/.engram/venv/bin/engram-nightly-learn --mode reprocess-fallback
```

Entries that succeed are removed from the backlog; entries that still fail
remain buffered for the next pass.

### Healthy indicators

- **Backlog at or near 0**: hindsight-api's retain path is healthy
- **Backlog shrinks after `--mode reprocess-fallback`**: recovery is working as designed

### Warning signs

- **Backlog growing across multiple maintenance runs**: Vertex AI or
  hindsight-api may be down/misconfigured — check hindsight-api's own logs,
  not just this repo's
- **`--mode reprocess-fallback` leaves `still_failing` unchanged run over
  run**: the underlying outage hasn't actually resolved yet

## Log File Locations

| File | Content | Written by |
|------|---------|-----------|
| `~/.engram/logs/mcp-calls.jsonl` | Real-time MCP call log | Gateway hook |
| `~/.engram/logs/effectiveness-report.jsonl` | Effectiveness metrics | `engram-nightly-learn` |
| `~/.engram/logs/recall-signals.jsonl` | Bank stats + recall probes | `engram-nightly-learn` |
| `~/.engram/logs/triage-report.jsonl` | Memory triage results | `engram-nightly-learn` |
| `~/.engram/logs/fallback-retained.jsonl` | Locally-buffered windows whose retain call to hindsight-api failed transiently | `fallback_extract.py` (via `engram-nightly-learn`) |
| `~/.engram/logs/YYYY-MM-DD.json` | Full run report | `engram-nightly-learn` |

## CocoIndex-Aware Metrics

With CocoIndex integration, three additional metric dimensions become available.

### Hybrid Search Quality

The code index uses hybrid search (dense + BM25 via RRF fusion). Track search
mode effectiveness to understand which retrieval method contributes most:

| Mode | Best for | Watch for |
|------|----------|-----------|
| `hybrid` (default) | General queries mixing concepts and identifiers | Should outperform either mode alone |
| `dense` | "How does X work?" — conceptual, natural-language queries | Low scores = embedding model may need upgrade |
| `bm25` | "ParseConfig" — exact identifier lookup | No results = tsvector may not be populated (check trigger) |

To compare modes manually:

```bash
~/.engram/venv/bin/engram-search-configured --project kubernaut --config ~/.engram/projects.toml --query "reconciler error handling" --mode hybrid
~/.engram/venv/bin/engram-search-configured --project kubernaut --config ~/.engram/projects.toml --query "reconciler error handling" --mode dense
~/.engram/venv/bin/engram-search-configured --project kubernaut --config ~/.engram/projects.toml --query "ParseConfig" --mode bm25
```

**Healthy indicators:**
- Hybrid mode returns more diverse results than either mode alone
- BM25 mode finds exact identifiers that dense mode misses
- Dense mode finds conceptually related code that BM25 misses

**Warning signs:**
- BM25 returns 0 results for known identifiers: the `search_vector` trigger
  may not be firing — check `SELECT count(*) FROM cocoindex.<code_table> WHERE search_vector IS NULL`
- Hybrid results identical to dense-only: BM25 index may be empty — re-run
  `~/.engram/venv/bin/engram-flows-configured --project kubernaut --config ~/.engram/projects.toml --mode backfill`

### Freshness-at-Recall

`avg_staleness_hours` measures the average age of content at the time it is
recalled. With CocoIndex continuously syncing sources, staleness should be
significantly lower than with legacy batch ingestion.

| Source | Target Staleness | Previous (batch) |
|--------|-----------------|------------------|
| Docs | < 1 hour | Manual (unbounded) |
| Issues + PRs | < 5 minutes | ~24 hours (legacy batch) |
| Code | < 5 minutes | Not indexed |
| Transcripts | < 1 hour | ~24 hours (legacy batch) |

**Warning signs:**
- `avg_staleness_hours` > 24 for docs/issues: CocoIndex may not be running — check `launchctl list | grep cocoindex` (or `systemctl --user status engram-cocoindex.service` on Linux)
- `avg_staleness_hours` > 1 for code: delta processing may be stalled — check `~/.engram/logs/cocoindex-stdout.log`

### Exploration Efficiency

Measures how quickly the agent finds relevant code context. Without code
indexing, the agent relies on Serena symbol lookups and other semantic search —
both effective but limited to known entry points. The code index provides semantic
search across the full codebase, reducing the number of tool calls needed to
locate unfamiliar code.

| Metric | Formula | What it measures |
|--------|---------|-----------------|
| **Exploration calls/task** | search_tool_calls / tasks | How many lookups to find relevant code |
| **First-hit depth** | turns_before_first_relevant_code | How quickly the agent reaches useful code |

**Healthy indicators:**
- Exploration calls/task decreasing over time (code index is covering more queries)
- First-hit depth < 2 turns (code index returns relevant results on first query)

**Warning signs:**
- Exploration calls/task increasing: code index may not be covering the queried area — check if the source directory is configured
- Code index hit rate < 50%: embeddings may need reprocessing — run `~/.engram/venv/bin/engram-flows-configured --project kubernaut --config ~/.engram/projects.toml --mode backfill`

## Exploration Efficiency

Measures whether recall replaces grep/glob/SemanticSearch exploration calls.
Computed per session in an `engram-nightly-learn` run and surfaced by
`python3 -m engram.maintenance.report`.

| Metric | Formula | What it measures |
|--------|---------|-----------------|
| **Exploration calls before productive** | grep/glob/SemanticSearch calls before first Write/Shell | How many search operations to reach useful work |
| **Exploration delta** | 1 - (with_recall / without_recall) | % reduction in exploration from recall |
| **CocoIndex code search impact** | with_cocoindex vs without_cocoindex | Whether semantic code search reduces exploration further |

**Healthy indicators:**
- Exploration calls before productive < 2 with recall (recall front-loads context)
- Exploration delta > 50% (recall halves the search overhead)
- CocoIndex sessions show fewer exploration calls than non-CocoIndex sessions

**Warning signs:**
- Exploration calls increasing with recall: content may not match query patterns
- No difference between CocoIndex/non-CocoIndex: code index may not cover queried areas

## Ingestion Coverage

Tracks what percentage of each source is actually indexed. Computed live by
`engram.maintenance.report` by comparing GitHub CLI counts with Hindsight
bank document counts.

**Healthy indicators:**
- Issues + PRs coverage at 100% (all items indexed)
- Docs coverage matching file count on disk

**Warning signs:**
- Coverage < 100%: the `--limit` cap may be too low, or ingestion errors are
  silently dropping items

## Baseline Comparison

Use `python3 -m engram.maintenance.report --snapshot` to capture a baseline,
and `python3 -m engram.maintenance.report --compare <file>` to see deltas
over time. Key metrics to watch:

- Exploration calls delta (are we needing fewer searches?)
- Correction rate delta (are corrections declining?)
- Rework % trends (is the agent spending less time on correction loops?)
- Productivity density trends (are more productive actions produced per token?)

```bash
# Take a baseline before making changes
python3 -m engram.maintenance.report --snapshot

# Compare after a week
python3 -m engram.maintenance.report --compare ~/.engram/logs/baseline-2026-06-22.json
```

## Setup

Install the monitoring hook (the `hooks.json` template uses `__HOME__` which gets
resolved to your home directory):

```bash
mkdir -p ~/.cursor/hooks
cp cursor/hooks/log-mcp-calls.sh ~/.cursor/hooks/
chmod +x ~/.cursor/hooks/log-mcp-calls.sh
sed "s|__HOME__|$HOME|g" cursor/hooks.json > ~/.cursor/hooks.json
```

Restart Cursor to activate the hook.
