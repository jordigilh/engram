# CocoIndex: retired ingestion engine

> **Historical note — do not follow this as an operations guide.** CocoIndex
> was removed from the Engram runtime in
> [#283](https://github.com/jordigilh/engram/issues/283) (PR
> [#306](https://github.com/jordigilh/engram/pull/306)) and the remaining Python
> package and service templates were removed in #307/#308. There is no Python
> flow, Python code search, LMDB state, or `cocoindex_db` path in the current
> runtime.

## What it was

CocoIndex was a Python incremental dataflow engine. Engram used it for docs,
issue, PDF, and transcript ingestion into Hindsight. A legacy code app also
wrote a project pgvector table, but code search moved to zvec-grep before the
engine was retired, and no current gateway route reads that table.

## What replaced it

| Retired CocoIndex role | Native owner |
|---|---|
| Docs/PDF, issue, discussion, board, and transcript polling/scanning | Rust `engram-ingest` |
| Incremental state and job bookkeeping | `engram_ingest` Postgres ledger, manifests, leases, and cursors |
| Semantic code search, call graph, code graph | zvec-grep (:7999) |
| Literal/regex text search | `search_for_pattern` — Serena's tool when that backend exposes it; otherwise a gateway-injected managed-ripgrep alias over raw `zvec_grep_rg`. Since the 2026-12-27 agnostic-surface change the raw rg tool is never advertised: its route survives as the alias backing. |
| Structural pattern search | Accepted drop (#259 / G4); no replacement |
| Exact symbols, references, diagnostics, and safe edits | Serena behind the Rust gateway |
| Hindsight front door | Rust `engram-proxy` (:8888) |

In the supplied native registry the `code` backend filters `zvec_grep_rg`, and
Serena exposes `search_for_pattern`; that name therefore routes to Serena and
the gateway does not inject the zvec alias. A registry without Serena's
`search_for_pattern` gets the zvec managed-ripgrep alias instead.

Current setup lives in [`INSTALL.md`](INSTALL.md),
[`ISSUE_INGESTION.md`](ISSUE_INGESTION.md), and
[`NEW_PROJECT_SETUP.md`](NEW_PROJECT_SETUP.md). The parity decisions and the
cutover evidence remain in
[`audits/2026-11-29-259-parity-closeout.md`](audits/2026-11-29-259-parity-closeout.md)
and [`audits/2026-11-30-273-native-cutover.md`](audits/2026-11-30-273-native-cutover.md).

## Historical record

The old flow catalog, structural-pattern syntax, and call-graph design notes
were specific to the removed Python implementation. Their findings remain in
[`CALL_GRAPH_CLUSTERING.md`](CALL_GRAPH_CLUSTERING.md),
[`CALL_GRAPH_DESIGN.md`](CALL_GRAPH_DESIGN.md), and the dated audits under
[`audits/`](audits/). They are not installation or troubleshooting
instructions for the current runtime.
