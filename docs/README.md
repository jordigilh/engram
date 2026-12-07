# Architecture & Internals

Detailed design documentation for Engram. For an overview of what this project
does and why, see the [root README](../README.md).

> **Runtime status (2026-12-06):** the Engram runtime is Rust-only.
> `engram-mcp` (:8898) is the gateway and per-workspace Serena supervisor,
> `engram-proxy` (:8888) owns the Hindsight front door, `engram-ingest` handles
> docs/issues/PDF/transcripts, and `engram-serena-supervisor` manages Serena
> workspaces. zvec-grep and Postgres remain services; Hindsight and Serena are
> third-party. The Python package, services, Dockerfiles, CI jobs, and service
> templates were removed in #307/#308, and CocoIndex was removed in #283. The
> soaked Python rollback under `~/.engram/venv`,
> `~/.engram/runtime/python-rollback-src`, and
> `scripts/serena-cutover-artifact.sh` remains available only until
> **2026-12-11**; it is not a fresh-install path. Text below that mentions
> `:8896`, CocoIndex, or Python services is historical and labelled as such.

## Contents

- [How It Works](#how-it-works)
- [Key Design Decisions](#key-design-decisions)
- [Architecture](#architecture)
- [Hindsight vs. engram-ingest vs. zvec-grep vs. Serena: Division of Labor](#hindsight-vs-engram-ingest-vs-zvec-grep-vs-serena-division-of-labor)
- [Red Hat Chai Bot and Fullsend Research](REDHAT_CHAI_BOT_RESEARCH.md)
- [Semantic Code Intelligence: Findings and Pilot Decision](SEMANTIC_CODE_INTELLIGENCE.md)
- [Knowledge Graph and Mental Models](#knowledge-graph-and-mental-models)
- [How Correction Detection Works](#how-correction-detection-works)
- [Backup, Restore, and Recovery](#backup-restore-and-recovery)

See also: [Installation Guide](INSTALL.md) | [Metrics and Monitoring](METRICS.md) | [Dashboard](DASHBOARD.md)

---

## How It Works

```mermaid
flowchart LR
    subgraph session["During Sessions (zero LLM cost)"]
        A[OpenCode/OpenChamber Agent] -->|recall ~600ms| B[Hindsight]
        B -->|"corrections + mental models"| A
        B --- emb[Local embeddings]
        B --- rnk[Local reranker]
    end

    subgraph maintenance["Manual Model Maintenance"]
        C[Recall relevant facts] --> D["Agent writes and reviews Markdown"]
        D -->|manual writer| E["Canonical mental model"]
    end
```

### Key Design Decisions

| Decision | Rationale |
|----------|-----------|
| **Recall-only during sessions** | Zero token cost, pure local vector search (~600ms) |
| **Manual mental-model generation** | The agent recalls and reviews the evidence, writes complete Markdown, and stores it through the manual writer; the gateway does not expose LLM-backed reflection |
| **Haiku 4.5 for extraction** | 10x cheaper than Sonnet for structured pattern extraction |
| **Correction and instruction-focused** | Learns from corrections and explicit instructions |
| **Global endpoint** | Single Vertex AI endpoint, no region-specific routing |
| **Local embeddings + reranker** | No network calls for recall; runs on-device |

### Data Freshness

Each configured project's docs and issues banks are kept fresh by the native
`engram-ingest` service: it polls issue sources, reconciles docs and PDFs by
content hash, and re-ingests only what changed. Code freshness comes from
zvec-grep's on-query workspace refresh; nothing in the runtime writes or reads
a CocoIndex code table.

| Source | Previous Model | Current Model | Target Freshness |
|--------|---------------|---------------|------------------|
| Docs | Legacy batch importer | `engram-ingest` periodic hash reconciliation | Scan interval (default 5 minutes) |
| Issues + PRs | Legacy batch importer | `engram-ingest` polling every 5 min (all configured items) | < 5 minutes |
| Code | Not indexed | zvec-grep workspace indexing; gateway searches refresh on demand | On query |
| Transcripts | Manual maintenance run | `engram-ingest` deterministic transcript scan | Scan interval (default 5 minutes) |

---

## Architecture

```mermaid
graph TB
    subgraph client["OpenCode / OpenChamber"]
        mcp_cfg["~/.engram/opencode.json"]
        plugin["Engram V2 plugin"]
        rule["hindsight-memory.mdc"]
        hooks["hooks.json"]
        engram_mcp["one Engram MCP route"]
    end

    subgraph gateway["Engram Rust runtime"]
        relay["engram-mcp :8898 — route + backend aggregation"]
        serena["Serena supervisor (per workspace)"]
        code_mcp["zvec-grep code search"]
        ingest["engram-ingest (docs/issues/PDF/transcripts)"]
    end

    subgraph engram["Hindsight (:8888)"]
        proxy["engram-proxy :8888 (never restarts)"]
        api["Hindsight API (blue/green, internal :18888/:18889)"]
        pg["Embedded Postgres (pg0)"]
        emb["MPS/ONNX embeddings"]
        rerank["Local reranker"]
        litellm["LiteLLM"]
    end

    subgraph vertex["Optional LLM backend"]
        haiku["Haiku 4.5 (retain, if configured)"]
    end

    subgraph launchd["launchd (service manager)"]
        proxy_plist["proxy.plist (KeepAlive, never restarted)"]
        svc["service-blue/green.plist (KeepAlive)"]
        restart_plist["restart.plist (1 AM, blue/green swap)"]
        ingest_plist["engram-ingest.<project>.plist (KeepAlive)"]
    end

    client --> engram_mcp
    engram_mcp --> relay
    relay --> proxy
    relay --> serena
    relay --> code_mcp
    proxy -->|"active color, re-read per connection"| api
    api --> pg
    api --> emb
    api --> rerank
    litellm -->|"retain (if configured)"| vertex
    proxy_plist --> proxy
    svc --> api
    restart_plist -->|"health-checked swap, never 8888 downtime"| svc
    ingest_plist --> ingest
    ingest -->|"retain API"| api
```

### Components

| Component | Location | Purpose |
|-----------|----------|---------|
| Project source | `<your-clone>/engram/` | Code pushed to GitHub |
| Deployment config | `~/.engram/projects.toml` | Paths, repositories, banks, issue streams, and ingestion policy (never committed) |
| Runtime secrets | `~/.engram/config.env` | Credentials and LLM/runtime secrets (never committed) |
| Hindsight process | `~/.engram/hindsight-venv/bin/hindsight-api` or Podman Quadlet | Third-party memory service, native macOS or containerized Linux |
| MCP config | OpenCode plugin + `~/.engram/opencode.json` | Derives the project route and connects to the unified Engram gateway |
| Serena | [oraios/serena](https://github.com/oraios/serena) behind the gateway | Type-aware code intelligence — `find_symbol`/`find_referencing_symbols`/`get_symbols_overview`/diagnostics, backed by the real per-language LSP — see [Division of Labor](#hindsight-vs-engram-ingest-vs-zvec-grep-vs-serena-division-of-labor) below |
| Behavioral rule | `cursor/examples/*.mdc` or the OpenCode plugin | Instructs the agent to recall and follow project methodology |
| Example rules | `cursor/examples/*.mdc` | Ready-made rules for Go, Python, Rust, TypeScript, minimal |
| Doc/issue/transcript ingestion | `engram-ingest` (Rust) | Native docs, PDF, issue, discussion, board, and transcript ingestion |
| Mental models | `docs_manual_mental_model` / `issues_manual_mental_model` | Store complete agent-generated Markdown replacements |
| MCP hook | `cursor/hooks.json` + `cursor/hooks/log-mcp-calls.sh` | Optional real-time MCP call logging with hit/miss |
| Code search | zvec-grep daemon behind the gateway | Semantic/regex code search, call graph, code graph, and managed ripgrep over per-workspace indexes |
| Gateway | `engram-mcp` (Rust) | Sole client-facing MCP route; aggregates Hindsight, zvec-grep, Serena, and optional backends |
| Hindsight proxy | `engram-proxy` (Rust) | Sole owner of port 8888; blue/green API restarts happen behind it |
| Service plists | `~/Library/LaunchAgents/io.vectorize.hindsight.*` and `io.vectorize.engram-*` | KeepAlive native services |
| Restart plist | `~/Library/LaunchAgents/io.vectorize.hindsight.restart.plist` | 1 AM: runs `hindsight-blue-green-restart.sh` — health-checked blue/green swap |
| Ingestion plist | `~/Library/LaunchAgents/io.vectorize.engram-ingest.<project>.plist` | KeepAlive native ingestion for one project |
| Persistent storage | `~/.pg0/instances/hindsight/data/` | PostgreSQL data (survives reboots) |
| Logs | `~/.engram/logs/` | Gateway calls, ingestion logs, and recall signals |

### Memory Banks

| Bank | Content | Extraction Mode | LLM Cost |
|------|---------|-----------------|----------|
| `shared-memory` | Corrections, instructions, workflow patterns | `concise` | Haiku 4.5 per window |
| `<project>-docs` | Published architecture, API, operations docs | `chunks` | $0 (embeddings only) |
| `<project>-issues` | GitHub issues + PRs or Jira work items | `chunks` | $0 (embeddings only) |
| `<project>` code workspace | Codebase semantic chunks (functions, types, blocks) in zvec-grep's per-checkout index | tree-sitter chunking + lexical + vector indexing | $0 (local embeddings) |

---

## Hindsight vs. engram-ingest vs. zvec-grep vs. Serena: Division of Labor

> **Current topology.** CocoIndex was removed in #283. Docs, issues, PDFs, and
> transcripts are ingested by the Rust `engram-ingest` service; code search,
> regex search, and graph queries are served by zvec-grep; Serena remains
> the live LSP authority. The CocoIndex comparison below is historical.

Hindsight, engram-ingest, zvec-grep, and Serena sit at different layers and
their capabilities barely overlap — they are complementary, not substitutable
for one another. The one-line version: **Hindsight remembers** (distilled facts
and decisions across sessions), **engram-ingest keeps the corpus fresh**
(docs/issues/transcripts into Hindsight), **zvec-grep finds code** (semantic
search, regex search, and graph queries over fresh per-workspace indexes),
and **Serena knows and edits** (exact, type-resolved facts about the code as it
exists *right now*, via the real compiler/language server, plus refactors
applied through that same compiler-level understanding — no memory, no
search-by-concept, just ground truth and safe edits for a symbol you already
know the name or position of).

### Current division of labor

| Layer | Owns | Serves |
|-------|------|--------|
| **Hindsight** | `shared-memory`, `<project>-docs`, `<project>-issues` banks | `recall` — semantic vector search plus local reranker over distilled facts and mental models |
| **engram-ingest** | Docs/PDF, issue, discussion, board, and transcript ingestion | Calls Hindsight's `retain` API; no code route |
| **zvec-grep** | Per-workspace code indexes | `zvec_grep_search`, `zvec_grep_rg`, `search_for_pattern`, `zvec_grep_callgraph_*`, `zvec_grep_codegraph_*` |
| **Serena** | No persisted index | LSP-backed `find_symbol`, references, diagnostics, rename, and body replacement against the live checkout |

### Historical: CocoIndex in the pre-#283 stack

> The following comparison describes the retired Python/CocoIndex stack. It is
> kept as history and is not an installation or operations guide.

None can substitute for the other two — each closes a different gap in what
makes an agent's context both fresh and correct:

- **CocoIndex — kept the corpus fresh, continuously.** Docs, code,
  issues/PRs, and transcripts all drift constantly under a real repo;
  CocoIndex noticed immediately (filesystem watching for docs/code/
  transcripts, 5-minute GitHub polling for issues/PRs) instead of waiting
  for a manual batch. For docs/issues/transcripts, it handed what changed to
  Hindsight's `retain` API, so distilled memory was never far behind the
  source. For code, it owned a project pgvector code table and served hybrid
  search, structural pattern search, and call-graph extraction/clustering
  directly. No LLM anywhere in that layer. `engram-ingest` now owns the
  ingestion half natively; zvec-grep owns the code half.
- **Hindsight — remembers and forgets on purpose.** Raw facts
  (many arriving fresh via CocoIndex) are worth little on their own —
  Hindsight turns a messy correction exchange into a durable, generalized
  lesson (`retain`, if configured), detects when a new fact contradicts
  something already stored, and prunes ephemeral/stale/duplicate noise during
  explicit maintenance runs. Mental models are generated and reviewed by the
  agent, then stored through the gateway's manual writer. Hindsight remains the
  memory store and retrieval layer rather than an exposed synthesis service.
- **Serena — knows and safely edits, live and exact.** Neither of the above
  has real compiler-level understanding of code — Serena does, via each
  language's actual LSP (`gopls`/`pyright`/`rust-analyzer`/
  `typescript-language-server`) behind one consistent, language-agnostic
  tool surface. Type-resolved certainty instead of an embedding's
  approximation, and the only one of the three that can safely mutate code
  at all (`rename_symbol`/`replace_symbol_body`, applied through that same
  compiler-level understanding — real references update correctly,
  unrelated same-named matches are left alone). Fully independent of the
  other two: no ingestion step, no stored index, always live against
  whatever's on disk right now.
- **Together**: an accurate review or a well-grounded new feature needs all
  three at once — Hindsight supplies *what was decided and why* (so the
  agent doesn't contradict or repeat itself), CocoIndex supplies *what's
  actually in the repo right now* (so it isn't reasoning from a stale
  snapshot), and Serena supplies *exact ground truth and safe edits* for
  whatever specific symbol is in play. Removing any one doesn't just weaken
  the result — it removes a category of correctness the other two can't
  provide.

| Capability | Hindsight | CocoIndex | Serena |
|---|---|---|---|
| **Core job** | Memory: judge what's worth remembering, store it, reason about it, serve it back | Ingestion + search: detect what changed at the source, keep the index fresh, answer "about X" (semantic) and "shaped like X" (structural) queries | Code intelligence: real symbol lookup/find-references/diagnostics *and* semantic refactoring, via the language's actual LSP, anchored to a known symbol or file position |
| **LLM involved** | Optional/configured for retain extraction; manual mental-model generation is agent-authored and does not call Hindsight synthesis | No — pure local embeddings (`all-MiniLM-L6-v2`) + tree-sitter parsing, zero LLM cost | No — delegates entirely to the LSP (`gopls`/`pyright`/`rust-analyzer`/`typescript-language-server`), zero LLM cost |
| **Storage it owns** | `shared-memory`, `<project>-docs`, `<project>-issues` banks (its own schema/API) | Configured project code table only (self-managed table in the same Postgres instance) | None persisted — no index, no database; per-session LSP process state only (`--add-mode no-memories` disables even Serena's own optional memory-notes feature, see `docs/findings/2026-08.md`'s 2026-08-21 entry) |
| **Retrieval it serves** | `recall` — semantic vector search + local reranker over distilled facts | Hybrid dense + BM25 (RRF fusion) for "about X"; `CodePattern` structural by-example matching for "shaped like X" | `find_symbol` / `find_referencing_symbols` / `get_symbols_overview` / diagnostics — type-resolved, exact; **cannot** search by free-text concept or by shape at all |
| **Edits it can perform** | None — read/reason/store only, no code mutation | None — indexing/search only, no code mutation | `rename_symbol` / `replace_symbol_body` — applied via the compiler's own understanding of the code, not text search-replace, so every real reference updates correctly and an unrelated same-named match in a different scope is never touched. The only one of the three that can safely mutate code at all |
| **Higher-order reasoning** | Agent-authored mental models, contradiction detection/resolution, project tagging | None — it doesn't synthesize or judge, it just chunks and indexes | None — no synthesis; every answer is a live fact from the compiler/LSP, nothing remembered between calls |
| **Freshness mechanism** | None built-in — needs something to call `retain` (manual maintenance or CocoIndex) | File-watching / 5-min polling — the reason docs/issues/code went from legacy batch ingestion to sub-hour/sub-minute fresh | Always live by construction — queries the real LSP against the current checkout on every call, so there's no index to go stale (trade-off: slower per-call on cold cache, and only as correct as what's actually on disk right now) |
| **Query starting point** | Free-text query (semantic) | Free-text query (semantic) or a shape/pattern (structural) | A **known** symbol name or file/line position — cannot answer "find code about rate limiting," only "what is/references/implements/should-become *this specific thing*" |
| **Code-aware chunking / resolution** | None (would chunk by paragraph/token count) | Tree-sitter AST parsing — chunks by function/type/method boundary, syntactic only (no type resolution) | Full type resolution via the real compiler/LSP — the only one of the three that understands imports, generics, and interface satisfaction, not just syntax |
| **Language coverage** | Language-agnostic — banks are plain text/facts, no code-shape awareness at all | Language-agnostic where CocoIndex ships a tree-sitter grammar (Python/TypeScript/Rust/Go here) | Language-agnostic by construction — one consistent tool surface regardless of which real LSP backs it (`gopls`/`pyright`/`rust-analyzer`/`typescript-language-server`); adding a new language means adding an LSP, not new Serena logic |

**Relationship, not overlap**: for three of CocoIndex's four flows (docs, issues,
transcripts), CocoIndex is purely the ingestion/freshness layer — it detects a
change, chunks and embeds it, then calls Hindsight's `retain` API, which owns
storage and serves it through the project's gateway route. For the fourth flow
(code), CocoIndex is fully independent end to end — it writes into the
configured project code table and serves hybrid queries through the gateway;
Hindsight has no visibility into that data at all. Serena is independent of
*both* — it has no stored index or `retain`/ingestion step; the gateway invokes
it live against the checkout through its own MCP tool surface
(`find_symbol`/`find_referencing_symbols`/etc., see
[NEW_PROJECT_SETUP.md](NEW_PROJECT_SETUP.md#7-choose-your-code-intelligence-backend)).

**Could one replace another?** No, not cleanly in any direction:

- **CocoIndex replacing Hindsight** would leave a searchable log of raw,
  un-distilled chunks — losing the things that make it a *memory* system
  rather than a search index: turning a messy multi-message correction
  exchange into a durable, generalized fact, synthesizing many facts into a
  coherent mental model, and detecting/resolving when a new correction
  contradicts something already stored. This isn't hypothetical: CocoIndex's
  own transcripts flow (regex-based, no LLM) is explicitly a *supplement*,
  not a replacement, for the manual Hindsight-based learning pipeline — it
  can't do that extraction or manual model-authoring work itself.
- **Hindsight replacing CocoIndex** for code search would be a real downgrade.
  Hindsight's zero-cost `chunks` extraction mode could technically hold code,
  but it lacks tree-sitter-aware chunking (chunk boundaries could land
  mid-function) and, more importantly, BM25/lexical retrieval — dense-only
  search is weak at "find the exact function `ParseConfig`," which is exactly
  what hybrid RRF fusion was built for. Hindsight also has no file-watching of
  its own; something still has to notice a source changed and call `retain`.
- **CocoIndex (or Hindsight) replacing Serena** doesn't work either: neither
  has type resolution. `CodePattern`'s structural search is purely syntactic
  — it can't tell that `(ok bool, err error)` satisfies a search for
  `(bool, error)`, can't find references/callers, has no call graph, and
  produces no diagnostics. Only a real LSP knows that.
- **Serena replacing CocoIndex or Hindsight** doesn't work either, in the
  other direction: Serena has no free-text/semantic search at all (see
  "Query starting point" above) and no memory across sessions — it can't
  answer "find code about rate limiting" or "what did we decide about X last
  week," only "what does *this specific, already-identified* symbol
  reference/implement." Its `docs/COCOINDEX.md` section on `CodePattern`
  states this explicitly: Serena/gopls-style LSP tools and CocoIndex's
  structural search are "complementary... not a replacement" for each other.

The historical short version: CocoIndex was the freshness + structural-indexing layer in
front of three of Hindsight's banks, plus a fully independent hybrid/structural
search engine for the one content type (code) that needs AST-aware chunking
and exact-identifier matching Hindsight was never built to do. Serena sits
orthogonally to both — it's the only one with real compiler-level
understanding of the code, but purely reactive (must already know what symbol
to ask about) and stateless across sessions. Remove CocoIndex and Hindsight
still works, just back to stale batch ingestion and zero code search.
Remove Hindsight and CocoIndex still works for code search, but
`shared-memory`/docs/issues lose all LLM-based judgment, becoming a dumb,
ever-growing chunk store with no forgetting, synthesis, or contradiction
handling. Remove Serena and both Hindsight and CocoIndex keep working exactly
as before — but the agent loses type-aware navigation and safe, compiler-
verified refactoring, falling back to grep/glob plus approximate semantic
search for lookups and to text search-replace (with all its false-positive/
missed-reference risk) for renames and edits.

### Security Boundary

```mermaid
flowchart LR
    subgraph public["GitHub (public)"]
        start["start.sh"]
        maintenance["engram-ingest"]
        docs["docs/"]
        example["config.env.example"]
        hook[".githooks/pre-commit"]
    end

    subgraph local["Local only (~/.engram/, ~/.pg0/)"]
        config["config.env (secrets)"]
        projects["projects.toml (paths and policy)"]
        pgdata["PostgreSQL data"]
        logs["logs/ (daily reports)"]
        adc["application_default_credentials.json"]
    end

    hook -.->|"blocks secrets"| public
    start -->|"reads"| config
    start -->|"reads"| projects
    maintenance -->|"reads"| config
    maintenance -->|"reads"| projects
```

---

## Knowledge Graph and Mental Models

### 3-Tier Recall Hierarchy

Hindsight uses a three-tier system for serving context during recall:

```mermaid
flowchart TB
    T1["Tier 1 — Mental Models\nSynthesized documents · Checked first · Returned directly if matched"]
    T2["Tier 2 — Entity Graph\nCo-occurrence link expansion · candidate count set by `budget` (100/300/1000 low/mid/high) · Related concepts"]
    T3["Tier 3 — Raw Facts\nSemantic + BM25 + temporal retrieval · RRF fusion + reranker"]

    T1 -->|"no match"| T2 -->|"expand"| T3
```

> **Note:** Code search runs as a parallel gateway tool, not through Hindsight's
> recall pipeline. It queries zvec-grep's per-workspace index using hybrid
> lexical + vector retrieval, with structural and graph tools in the same
> backend. OpenCode invokes it through the project's Engram route alongside —
> not instead of — the 3-tier recall hierarchy.

### Entity Graph

Hindsight automatically builds a knowledge graph through entity extraction on every `retain` call. Entities (services, concepts, patterns) are tracked with co-occurrence edges. During recall, the `link_expansion` retriever traverses these edges to find related facts that wouldn't match the query directly.

`link_expansion` is a **single-hop** expansion from semantic seeds (entity co-occurrence + precomputed semantic kNN + causal links) — not a multi-hop, decay-weighted traversal. Its candidate budget is set by the same `budget` (low/mid/high → 100/300/1000 candidates for this bank) that every other retrieval method (semantic, BM25, temporal) shares; there is no Tier-2-specific or per-query knob for hop count or decay (confirmed against the live API schema and Hindsight's own source — see `docs/FINDINGS.md` 2026-07-29, issue [#6](https://github.com/jordigilh/engram/issues/6)).

### Mental Models

Mental models are persistent, curated documents that sit above raw facts. The
agent creates or updates their Markdown from recalled evidence — instead of
returning 15 separate facts about "KA rate limiting" that the agent must
synthesize mid-response, a mental model provides a pre-built document like:

> "KA Architecture: rate limiting uses per-IP sliding window with Redis, denials emit audit events, correlation_id is generated at ingress..."

#### Configured Models

| Bank | Model ID | Purpose | Refresh |
|------|----------|---------|---------|
| `shared-memory` | `coding-conventions` | Naming, style, structure preferences | Maintenance run |
| `shared-memory` | `testing-methodology` | Test frameworks, patterns, coverage expectations | Maintenance run |
| `shared-memory` | `workflow-preferences` | Dev workflow, review process, tooling choices | Maintenance run |
| `shared-memory` | `architecture-decisions` | Design patterns, tech choices | Manual |
| `kubernaut-docs` | `ka-architecture` | KA service components, data flow, integration | Manual |
| `kubernaut-docs` | `af-pipeline` | AF pipeline stages, events, decisions | Manual |
| `kubernaut-docs` | `platform-topology` | Service interactions, infrastructure | Manual |
| `kubernaut-issues` | `active-priorities` | Open issues, priorities, platform direction | Manual |
| `kubernaut-issues` | `known-bugs` | Known bugs, root causes, workarounds | Manual |

#### Manual Model Content

The unified gateway exposes `docs_manual_mental_model` and
`issues_manual_mental_model` for caller-generated Markdown. Each call replaces
the prior `manual-mental-model-<model-id>` canonical memory through `retain`,
without invoking Hindsight's `reflect`, `create_mental_model`, or
`refresh_mental_model` LLM-backed synthesis path. The agent is responsible for
generating and reviewing the complete Markdown before storing it. This is a
replacement memory, not an overwrite of Hindsight's pinned mental-model
record; the upstream API does not expose a content setter.

#### Cross-Bank Association

True cross-bank entity linking is not natively supported (entities are per-bank). Mental models provide an effective workaround:

- The **same entity names** (e.g., "KA", "rate limiter") appear across all three banks
- When the agent recalls a topic, it hits mental models in multiple banks simultaneously
- The OpenCode plugin/rule instructs recall from all configured banks in parallel

The entity graph within each bank handles intra-bank association. Mental models
lift this into cross-bank coherence by curating the same topic from different
angles (behavior vs. docs vs. issues).

#### Cost

- **Creation/updates**: Agent-authored Markdown is stored through the manual
  gateway writer; Hindsight's mental-model synthesis call is not used
- **Recall benefit**: one coherent block replaces many scattered facts → fewer total tokens in agent context

---

## How Correction Detection Works

> **Historical:** this section describes the retired Python
> `engram-nightly-learn` job. The current `engram-ingest` transcript path uses
> the deterministic regex detector and retain-only resolver described in
> [COCOINDEX.md](COCOINDEX.md).

The `engram-nightly-learn` job scans agent transcripts (`.jsonl` files) for user
messages that indicate the assistant made a mistake. It uses targeted regex
patterns:

```python
"no that's wrong/incorrect"      # explicit rejection
"don't do that"                  # behavioral correction
"I said/meant ..."               # clarification of prior intent
"wrong file/path/approach/..."   # specific error callout
"that broke"                     # caused a failure
"undo that/this"                 # revert request
"that's not what I..."           # expectation mismatch
"you shouldn't have..."          # retrospective correction
"do not use / we don't use"     # convention enforcement
```

For each correction, a **window** of surrounding context is extracted (2 messages before + correction + 2 messages after). Only these focused windows are sent to Hindsight — not the full transcript.

### Example

```
[Context] User: deploy the service to staging
[Context] Assistant: Built image for linux/arm64 and pushed to ghcr.io...
[CORRECTION] User: wrong architecture, we deploy amd64. And we use quay.io not ghcr.
[Context] Assistant: You're right, rebuilding for linux/amd64 and pushing to quay.io...
```

Hindsight extracts: *"Build architecture must be linux/amd64 for staging deployments. Container registry is quay.io, not ghcr.io."*

Next session, when the user asks to deploy, recall surfaces this pattern.

---

## Backup, Restore, and Recovery

### Database backup (full state)

All persistent data lives in `~/.pg0/instances/hindsight/data/` (PostgreSQL).

```bash
# Backup
tar czf ~/engram-backup-$(date +%F).tar.gz ~/.pg0/instances/hindsight/data/

# Restore (unload whichever color is currently active -- see
# ~/.engram/state/active-backend.port, 18888=blue/18889=green)
launchctl unload ~/Library/LaunchAgents/io.vectorize.hindsight.service-blue.plist
launchctl unload ~/Library/LaunchAgents/io.vectorize.hindsight.service-green.plist
rm -rf ~/.pg0/instances/hindsight/data/
tar xzf ~/engram-backup-YYYY-MM-DD.tar.gz -C /
launchctl load ~/Library/LaunchAgents/io.vectorize.hindsight.service-blue.plist
```

### Transcript-based recovery (rebuild from source)

Agent transcripts remain the authoritative source of truth. The native
`engram-ingest` runtime replays configured transcript windows with stable IDs
and Postgres watermarks; a fresh transcript bank converges on the same stable
document IDs instead of creating duplicates. The old Python
`engram.maintenance.recover_memories` command was removed with the Python
package in #308; it is not available.

To force a rebuild, use a restorable Postgres backup first: it covers both the
Hindsight memories and the `engram_ingest` ledger. There is **no supported
in-place bank reset** — `engram-ingest` exposes no reset command, and deleting
a Hindsight bank alone leaves active ledger rows that suppress replay.

If no backup exists, rebuild through a new transcript source identity while
keeping the live Cursor root connected:

1. Stop the project's ingestion service so no worker is writing.
2. Create a recovery mirror and seed it from the live root:
   `mkdir -p ~/.engram/transcripts-rebuild` then
   `rsync -a ~/.cursor/projects/ ~/.engram/transcripts-rebuild/`.
   Do not use `--delete`; the live root is shared Cursor data.
3. Keep the mirror current with a one-way sync while recovery runs, for example
   a launchd/systemd timer every minute running the same `rsync -a` command.
   This preserves live writes from sessions started after the copy.
4. In `~/.engram/projects.toml`, point `paths.transcripts_dir` at the mirror and
   set `transcript_bank` to a fresh bank. A new root is a new source identity,
   so this does not trigger the `BankChanged` guard.
5. Add or update the gateway route for the fresh transcript bank **before**
   verifying recall (the example native registry has no transcript-bank route).
   Start the service, run a one-shot backfill, and verify recall through that
   route. Keep the old root and bank until this check passes.
6. After verification, keep `~/.cursor/projects` in place permanently; it is
   the live Cursor root and contains other workspaces. Remove only the recovery
   mirror and old bank through change control once their retention is no longer
   needed.

Outstanding jobs for the old source stay in its ledger row and do not migrate.

### Memory triage (historical, on-demand)

The retired Python maintenance pipeline included a triage phase that removed
low-value memories. It is not part of the Rust runtime. See
[Metrics — Memory Triage](METRICS.md#historical-memory-triage) for the
historical design record.

---

## See Also

- **[Project Overview](../README.md)** — what Engram is, quick start, cost summary
- **[Installation Guide](INSTALL.md)** — full setup from prerequisites to verification
- **[Customizing the Rule](INSTALL.md#customizing-the-rule)** — adapt the behavioral rule for your project (Python, Rust, etc.)
- **[CocoIndex history](COCOINDEX.md)** — historical note on the retired Python ingestion engine
- **[Issue Ingestion](ISSUE_INGESTION.md)** — native issue streams with `engram-ingest`
- **[Metrics and Monitoring](METRICS.md)** — current observability plus the retired measurement guide
- **[Effectiveness Dashboard](DASHBOARD.md)** — historical metrics snapshot from the retired maintenance job
- **[Research Findings](FINDINGS.md)** — index of empirical results, incidents, and lessons learned; entries live in per-month files under `findings/` as of 2026-08-03
- **[Red Hat Chai Bot and Fullsend Research](REDHAT_CHAI_BOT_RESEARCH.md)** — public research on Chai Bot, Fullsend memory, and the deterministic agent harness
