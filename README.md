# Engram

**Makes your OpenCode/OpenChamber agent more effective by grounding it in an accurate,
current understanding of your codebase and its history.**

An agent's biggest bottleneck isn't typing speed — it's rebuilding context.
Left alone, it re-derives "what calls this," "why was it built this way,"
and "is this still true" from scratch every session, via long chains of
grep/glob/read sweeps, or worse, from stale training data that doesn't
reflect what's actually in the repo today. Engram closes that gap: a
call graph and knowledge graph built directly from your live corpus (code,
docs, issues, and past corrections), curated into mental models and
surfaced automatically — so reviews and new features are grounded in what's
*actually* true right now, not an approximation.

Needing fewer exploratory sweeps to reach that accuracy is also, naturally,
cheaper — reduced token consumption is a measured side effect of this, not
the goal (see [Value](#value-measuring-effectiveness) below).

> **Runtime status (2026-12-06):** the Engram runtime is Rust-only.
> `engram-mcp` (:8898) is the gateway and per-workspace Serena supervisor,
> `engram-proxy` (:8888) fronts Hindsight, `engram-ingest` handles
> docs/issues/PDF/transcripts, and `engram-serena-supervisor` manages Serena
> workspaces. zvec-grep and Postgres remain services; Hindsight and Serena are
> third-party. The Python package, services, Dockerfiles, CI jobs, and service
> templates were removed in
> [#307](https://github.com/jordigilh/engram/pull/307) and
> [#308](https://github.com/jordigilh/engram/pull/308); CocoIndex was removed in
> [#283](https://github.com/jordigilh/engram/issues/283).
>
> The soaked Python rollback under `~/.engram/venv`,
> `~/.engram/runtime/python-rollback-src`, and
> `scripts/serena-cutover-artifact.sh` stays available until **2026-12-11**
> only. It is not part of a fresh install.

## How it works

```mermaid
flowchart LR
    subgraph session["During Sessions (zero LLM cost)"]
        A[OpenCode / OpenChamber] -->|one Engram MCP entry| G[Engram Gateway]
        G -->|recall + retain| B[Engram / Hindsight]
        G -->|code search + graph| ZG[zvec-grep]
        G -->|LSP + refactoring| S[Serena]
    end

    subgraph ondemand["Manual Model Maintenance (explicitly triggered)"]
        C[Recall relevant facts] --> D["Agent writes and reviews Markdown"]
        D -->|manual writer| E["Canonical mental model"]
    end

    subgraph ingest["Native ingestion (always on)"]
        docs_src[Docs] --> ING[engram-ingest]
        issues_src[Issues] --> ING
        transcripts_src[Transcripts] --> ING
        ING -->|"retain API"| B
    end
```

**Recall is local and free** — embeddings and reranking run on-device. The
default local configuration caps cross-encoder reranking at 50 candidates to
bound CPU and interactive latency; increase it when deeper reranking is worth
the cost.
Retain maintenance outside the ingestion service is on-demand only, triggered
explicitly in-chat or by hand. The always-on `engram-ingest` service calls the
Hindsight retain API automatically for docs, issues, and transcript changes. When retain extraction
is configured to use an LLM, that flow can spend tokens without a maintenance
command. Mental models are different: the agent recalls the relevant facts,
writes and reviews complete Markdown, then stores it through the manual
mental-model writer. The gateway does not expose Hindsight's Vertex-backed
`reflect`, `create_mental_model`, or `refresh_mental_model` operations.

## Four services, distinct benefits

Engram combines four complementary capabilities behind one gateway. They are
not interchangeable ways to search the same data:

- **Hindsight remembers and serves** — persistent corrections, decisions,
  conventions, and manually authored mental models survive across sessions.
  Its knowledge graph connects entities and facts so recall can surface related
  context, not just exact text matches.
- **engram-ingest keeps the corpus fresh** — native Rust ingestion feeds
  Hindsight's document banks for docs, issues, and transcripts. It is
  ingestion-only: it does not serve code search.
- **zvec-grep searches code** — per-workspace semantic search, regex
  search (`search_for_pattern`), managed ripgrep, and call-graph/code-graph
  queries all come from the zvec-grep MCP daemon.
- **Serena knows and edits exact code** — language-server-backed symbol lookup,
  references, diagnostics, semantic rename, and body replacement operate on
  the current checkout with compiler-level semantics.

The gateway exposes these capabilities as one project-scoped MCP server, so
OpenCode/OpenChamber gets the combined benefit without managing four backend
registrations.

## What it solves

Four components, each closing a different gap, working together:

| Problem | How Engram fixes it |
|---------|-------------------|
| Agent burns many grep/glob/read sweeps just to answer "what calls this" or "how does X work" | Structural graph queries (`zvec_grep_callgraph_*` / `zvec_grep_codegraph_*`, served by the zvec-grep MCP daemon through the Engram gateway) + hybrid/regex code search answer relational and semantic questions directly, in one call |
| Training data and mental context go stale the moment code changes, risking wrong or outdated reviews/features | **engram-ingest** keeps docs/issues/transcripts fresh in Hindsight, and **zvec-grep** refreshes the requested code workspace on a gateway search (waiting for indexing) while direct clients use eventual freshness |
| Reviews and new features can contradict past decisions or repeat already-solved mistakes | **Hindsight**'s knowledge graph + mental models surface prior corrections, conventions, and architecture decisions automatically |
| Every session starts with amnesia, repeating the same mistakes | **Hindsight**'s recall surfaces past corrections automatically; they become persistent patterns |
| Text-based rename/refactor risks missed references or false-positive matches across languages | **Serena**'s LSP-backed `rename_symbol`/`replace_symbol_body` apply refactors via real compiler semantics, language-agnostically |
| No way to know if any of this is actually helping | Weekly trend metrics track corrections, rework, exploration efficiency, and productivity over time |
| *(side effect)* Exploration and rework waste tokens | Fewer sweeps + fewer repeated mistakes → lower token cost — tracked as a metric, not the primary goal |

Each component covers genuinely distinct ground and none can substitute for
the others — see [docs/README.md's Division of Labor](docs/README.md#hindsight-vs-engram-ingest-vs-zvec-grep-vs-serena-division-of-labor)
for the full breakdown of how Hindsight, engram-ingest, zvec-grep, and Serena
divide responsibility.

## Key features

- **Call-graph queries via the zvec-grep daemon** — structural graph queries that answer relational questions grep/glob can't: blast radius ("what breaks if I change this"), shortest path between two functions, and compiler-attested code-graph navigation, resolved with certainty classes instead of name matching. The earlier Graphify-inspired CocoIndex spike was retired (issue [#199](https://github.com/jordigilh/engram/issues/199)); its history is recorded in [docs/CALL_GRAPH_CLUSTERING.md](docs/CALL_GRAPH_CLUSTERING.md) and [docs/COCOINDEX.md](docs/COCOINDEX.md)
- **LSP-backed code intelligence, language-agnostic by construction** — the same tool surface (`find_symbol`/`find_referencing_symbols`/diagnostics) works identically whether the repo is Go, Python, Rust, or TypeScript, wrapping each language's real LSP (`gopls`, `pyright`, `rust-analyzer`, `typescript-language-server`). Includes **semantic refactoring** (`rename_symbol`, `replace_symbol_body`): a rename or body replacement is resolved and applied via the compiler's own understanding of the code, not text search-replace, so every real reference updates correctly and an unrelated same-named match elsewhere is never touched — see [docs/NEW_PROJECT_SETUP.md](docs/NEW_PROJECT_SETUP.md#7-choose-your-code-intelligence-backend) for setup
- **Hybrid code search via zvec-grep** — per-workspace indexes combine lexical and vector retrieval; results carry bounded source snippets and freshness metadata
- **Literal and regex search** — `search_for_pattern` uses Serena's regex tool when that backend exposes it; otherwise the gateway injects a zvec-grep managed-ripgrep alias. The `substring_pattern` argument is a regex; use it for exact identifiers, paths, and regex sweeps. Structural by-example matching was retired as an accepted drop (#259), not replaced by this tool
- **Fresh code search** — `engram-ingest` keeps docs/issues/transcripts current in Hindsight. Gateway code searches refresh the requested zvec-grep workspace and wait for indexing before they return. Direct zvec-grep clients use eventual freshness and may not yet reflect recent edits.
- **Hindsight knowledge graph** — entities link across sessions for richer retrieval
- **Mental models** — agent-authored, curated documents (not scattered facts)
- **Learns from corrections** — detects when you correct the agent, extracts the lesson
- **Zero-cost recall** — local vector search, no tokens consumed during work
- **Multi-bank architecture** — behavioral memory + project docs + GitHub issues/PRs + code index
- **Controllable retention** — banks use LLM-free chunks by default; extraction and consolidation stay manual and cost-gated
- **Observable** — gateway call logs and native ingestion metrics expose latency, outcomes, token estimates, scan freshness, and stream failures
- **Recoverable** — transcripts are source of truth; `engram-ingest` replays transcript windows with stable IDs, and the Hindsight database backup restores the full state

See [docs/README.md's Division of Labor](docs/README.md#hindsight-vs-engram-ingest-vs-zvec-grep-vs-serena-division-of-labor) for which of Hindsight, engram-ingest, zvec-grep, or Serena is responsible for each of these.

## Quick start

```bash
git clone https://github.com/jordigilh/engram.git
cd engram
```

Then follow the [Installation Guide](docs/INSTALL.md) (takes ~15 minutes) and
the [OpenCode/OpenChamber Integration](docs/OPENCODE.md) guide.
On Linux/Fedora/RHEL, use [`docs/INSTALL-linux.md`](docs/INSTALL-linux.md) instead
for the platform-specific steps (containerized Hindsight via Podman Quadlets and
native ingestion via systemd) — the rest of the guide applies
unchanged on either platform.

## Architecture

```mermaid
graph TB
    subgraph client["OpenCode / OpenChamber"]
        plugin["Engram OpenCode plugin"]
        gateway["Engram Gateway :8898 (Rust)"]
        serena["Serena (LSP-backed MCP)"]
        plugin --> gateway
    end

    subgraph engram["Engram (native)"]
        proxy["engram-proxy :8888 (Rust)"]
        api["Hindsight API (blue/green, internal :18888/:18889)"]
        pg["Embedded Postgres (pg0)"]
        emb["Local Embeddings"]
        rerank["Local Reranker"]
        ingest["engram-ingest (Rust)"]
    end

    subgraph zvec_engine["zvec-grep :7999"]
        zg["semantic search, graphs, managed rg"]
    end

    subgraph vertex["Optional LLM backend"]
        haiku["Haiku 4.5 (retain, if configured)"]
    end

    subgraph launchd["launchd"]
        proxy_svc["engram-proxy (KeepAlive)"]
        ingest_svc["engram-ingest.<project> (KeepAlive)"]
    end

    gateway --> proxy
    gateway --> zg
    gateway --> serena
    proxy --> api
    api --> pg
    api --> emb
    api --> rerank
    api -->|"retain (if configured)"| vertex
    proxy_svc --> proxy
    ingest_svc --> ingest
    ingest -->|"retain API"| api
```

## Value: measuring effectiveness

The goal is more effective, more accurate reviews and feature work — fewer
wrong assumptions, fewer contradicted decisions, fewer sweeps to find the
right context. Engram tracks its own impact through **weekly trend metrics**
that measure recall sessions over time. By tracking within the same cohort
(sessions that use recall), week over week, we avoid selection bias and get a
clear signal.

**Key metrics tracked weekly:**

| Metric | What it measures | Goal |
|--------|-----------------|------|
| **Corrections/session** | User corrections per session | Lower = fewer mistakes |
| **Exploration efficiency** | grep/glob/search calls needed to reach relevant context | Lower = fewer sweeps, more direct answers |
| **Rework %** | Tokens spent on correction loops (a downstream side effect of the above, not the primary goal) | Lower = less waste |
| **Productivity density** | Productive actions per 1K tokens | Higher = more efficient |
| **First productive turn** | Turn where real work starts | Lower = faster ramp-up |

Token/cost savings follow directly from fewer exploration sweeps and fewer
correction loops — see [docs/METRICS.md](docs/METRICS.md#historical-python-effectiveness-guide)
for the measured numbers; this README leads with the accuracy/effectiveness
story since that's the actual goal.

> Inspect `~/.engram/logs/gateway-calls.jsonl` and `engram-ingest` service logs
> for current usage and freshness. The Python reporting and dashboard
> generators were retired with the Python package; [docs/METRICS.md](docs/METRICS.md)
> keeps their definitions as a historical measurement guide.

## Expected benefits from native ingestion

`engram-ingest` replaces batch scripts with incremental native ingestion for
docs, issues, PDFs, and transcripts. Code search is served separately by
zvec-grep over per-workspace indexes. The expected improvements:

| Dimension | Before (batch scripts) | After (current stack) |
|-----------|----------------------|-----------------------|
| **Issues coverage** | 500 items (hardcoded cap) | Every configured issue source, paginated |
| **Issues freshness** | ~24 hours (nightly batch) | 5 minutes delta poll (default); eligible for full reconciliation after 24 hours |
| **Docs freshness** | Manual re-run | Periodic SHA-256 reconciliation (default 5 minutes) |
| **Code search** | Not available | zvec-grep hybrid lexical + vector search over per-workspace indexes |
| **Transcript learning** | Nightly batch only | Deterministic detection (regex, zero LLM cost) + on-demand extraction |
| **Exploration overhead** | Agent greps/globs for context | Recall front-loads synthesized knowledge |

GitHub issue/PR streams poll incrementally with an `updated_at` watermark and
become eligible for full reconciliation after `full_reconcile_interval_seconds`
(default 24 hours); Jira, discussions and boards still take full snapshots.
Full passes remain the only path that tombstones items removed from scope.

**How to measure whether it's working:**

```bash
# Gateway call log: real per-call latency, outcome, and token estimates
tail -f ~/.engram/logs/gateway-calls.jsonl

# Native ingestion failures and freshness
tail -f ~/.engram/logs/engram-ingest-<project>-stderr.log
```

Key metrics to watch (see [Value](#value-measuring-effectiveness) above for
the full list and what each one means):
- **Exploration efficiency** — are recall sessions needing fewer grep/glob calls?
- **Ingestion coverage** — is everything indexed?
- **Data freshness** — is the data current?

## Documentation

| Doc | Content |
|-----|---------|
| [Installation Guide](docs/INSTALL.md) | Full setup, prerequisites, verification (macOS-native Hindsight) |
| [OpenCode/OpenChamber Integration](docs/OPENCODE.md) | Unified gateway plugin, project identity, and MCP setup |
| [Linux/Fedora/RHEL Installation](docs/INSTALL-linux.md) | Platform-specific steps: containerized Hindsight (Podman Quadlet), native systemd units |
| [Legacy Cursor Installation](docs/INSTALL.md) | Existing Cursor setup and compatibility instructions |
| [Architecture & Internals](docs/README.md) | Design decisions, knowledge graph, correction detection |
| [CocoIndex history](docs/COCOINDEX.md) | Historical note on the retired Python ingestion engine |
| [Issue Ingestion](docs/ISSUE_INGESTION.md) | Native GitHub/Jira/discussion/board streams with `engram-ingest` |
| [Call-Graph Design](docs/CALL_GRAPH_DESIGN.md) | Retired name-based spike; zvec-grep is the current graph authority |
| [Call-Graph Findings](docs/CALL_GRAPH_CLUSTERING.md) | Chronological spike + multi-org rollout findings, bugs found, precision measurements |
| [Metrics & Monitoring](docs/METRICS.md) | Current gateway/ingest observability plus the retired Python measurement guide |
| [MCP Response-Shaping Spike](docs/MCP_RESPONSE_SHAPING_BENCHMARK.md) | Disabled lossless response-shaping experiment and live findings |
| [Effectiveness Dashboard](docs/DASHBOARD.md) | Historical dashboard from the retired Python maintenance job |
| [Research Findings](docs/FINDINGS.md) | Empirical results, incidents, and lessons learned |

## License

MIT
