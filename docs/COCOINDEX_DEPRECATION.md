# CocoIndex deprecation contract (issue #214)

Status: **closed — CocoIndex and the Python runtime are removed.** Code search
was retired in #214; ingestion cut over to native `engram-ingest` in #273; the
Python CocoIndex runtime was removed in
[#283](https://github.com/jordigilh/engram/issues/283) (PR
[#306](https://github.com/jordigilh/engram/pull/306)); the remaining Python
package, services, Dockerfiles, CI jobs, and service templates were removed in
#307/#308. No current service runs CocoIndex, `engram-flows-configured`, or
`engram-search-configured`.

The soaked rollback artifacts under `~/.engram/venv`,
`~/.engram/runtime/python-rollback-src`, and
`scripts/serena-cutover-artifact.sh` are retained only until **2026-12-11** and
are not part of a fresh install. The rest of this document is the historical
deprecation contract and evidence record.

This document defines what "retire CocoIndex" means. It is
deployment-agnostic: enumerate your own routes, services, and state paths with
the checks below. The #259 parity decisions (accepted heading-less
renumbering, accepted watcher latency, accepted structural-search drop, and the
git-sync owner) are recorded in
`docs/audits/2026-11-29-259-parity-closeout.md`; the G5 cutover record is
`docs/audits/2026-11-30-273-native-cutover.md`.

## What CocoIndex is

CocoIndex was the Python incremental dataflow engine used by the removed
`engram-flows-configured` entry point. It supplied:

- file watching and polling;
- memoized per-file/issue processing;
- per-project flow state in LMDB environments, configured per project as
  `cocoindex_db` (each environment contains `mdb/data.mdb` and
  `mdb/lock.mdb`);
- Postgres table targets and `cocoindex.*` schema bookkeeping.

Engram owned the source parsing, chunking, synthesis, and Hindsight calls;
CocoIndex owned the incremental flow engine around them.

## Footprint to inventory

Do not hardcode one host's routes in this contract. For every deployment,
enumerate the flow services and record:

```bash
# macOS
launchctl list | awk '/engram|cocoindex/ {print $1, $3}'
# Linux
systemctl --user list-units 'engram-*' --all
```

For each ingestion service, record:

- project name and source roots;
- `--apps` selection (`docs`, `issues`, `code`, `transcripts`, `git-sync`);
- mode (`live` or `backfill`) and supervision/watchdog coverage;
- `cocoindex_db` LMDB path and any branch-overlay state;
- Postgres `cocoindex.*` tables it can write.

The removed entry point selected its apps with `--apps`; omitting it selected
every built app, including the legacy `code` app, and auto-added `git-sync` when
configured. Service templates listed apps explicitly.

## Code-search services (retired)

Code search is owned by zvec-grep: semantic search, graph, and managed rg.
The old `engram-search-configured` code-search services and their
launchd/systemd templates are retired. CocoIndex no longer writes or serves a
code index for clients.

Known gaps:

- Structural pattern search (`engram_code_pattern_search`, tree-sitter
  AST-shape matching) is an explicit accepted drop (#259 / G4). Usage stopped
  before the code route retirement: 1,440 calls across
  `cocoindex_pattern_search` and every `*_code_pattern_search`, none after
  2026-11-02T23:07:44, against 29,682 literal/regex `search_for_pattern`
  calls, 532 `zvec_grep_rg` calls, and 22,296 `zvec_grep_search` calls. The
  replacement surface is `search_for_pattern`/`zvec_grep_rg` for literal and
  regex lookup plus semantic/codegraph search; "find code shaped like this
  example" is the accepted residual loss. The exact filter is in
  `docs/audits/2026-11-29-259-parity-closeout.md`.
- `src/engram/search/*` was shipped as the standalone
  `engram-search-configured` server and entry point; the Rust gateway did not
  mount it.
- `code_overlay*` was a branch-overlay writer into `cocoindex.*`; it was deleted
  with the rest of the Python runtime.

### Flow functions

`src/engram/flows/configured.py` defined:

- `process_doc_file`, `process_pdf_file`, `docs_main`
- `process_code_file`, `code_main` (legacy code path)
- `process_issue`, `process_jira_issue`, `process_discussion`,
  `process_board`, `issues_main`
- `process_transcript`, `transcript_main`
- `process_overlay_file`, `overlay_main` (`src/engram/code_overlay_cocoindex.py`)

Startup waits for Hindsight (`_wait_for_hindsight`: 30 attempts, 1.5x backoff
capped at 30s) and proceeds even if it never becomes ready.

## Behaviors to preserve

### Docs

- Walk configured roots with include/exclude globs; Markdown and PDF.
- Stable base ID:
  `"{effective_source_tag}--{relative path without extension, / -> --}"`.
- Heading-anchored chunks (`chunking.split_markdown_sections`, 800/200):
  - the preamble, or the first heading when there is no non-empty preamble,
    carries key `""`;
  - every later heading key is a 16-char sha1 of its own heading line;
  - an oversized section splits into `-part{n}` scoped to that section;
  - document IDs are exactly `{base_id}`, `{base_id}--{key}`,
    `{base_id}--{key}-part{n}`, or `{base_id}--part{n}` when the key is empty;
  - stability holds from the second heading onward; a new first heading
    changes which section carries the bare ID;
  - heading-less docs (common for PDF text) fall back to positional keys
    `""` then `chunk{i}` and are **not** stable across edits.
- Metadata: `source=cocoindex`, `repo`, `key_sentences`, `keywords`; tags: the
  literal `root` for a top-level file or the first path part, plus source tag;
  timestamp from file mtime.
- Sink: Hindsight retain API.

### Synthesis

`synthesize_document` produces `key_sentences` (TF-IDF/PageRank, budget
`min(12, max(5, len // 8000))`) and `keywords` (top terms). These affect recall
quality; Rust must reproduce them or an approved replacement.

### Issues

Stable IDs differ per provider:

- GitHub: `[{prefix}-]{short_repo}-{kind}-{number}`.
- Jira: `{prefix}-{key}`, prefix default `jira`.
- Discussion: `[{prefix}-]{short_repo}-discussion-{number}`.
- Board: `{prefix}-{number}-{slug}`, prefix default `board`.

`split_issue_sections` gives the header key `""`, comments `comment{i}`, and
oversized parts `part{n}` / `comment{i}-part{n}`; the document ID appends the
key as `-{key}`. Keys are stable for append-only, unfiltered prefixes. They are
**not** stable when the filtered comment list changes (author becomes
untrusted, body drops below 20 chars, or the 10-comment cap evicts an older
comment), because later ordinals shift. A stable comment-id key would avoid
that drift, but it changes every existing comment document id; the Rust
implementation preserves the ordinal keys for parity and defers a rekey to a
separate reindex.

Metadata and tags are provider-specific:

- GitHub: metadata `source`, `repo`, `kind`, `number`, `state`, optional
  `milestone` and `milestone_due`; tags state, kind, short repo, up to 5
  labels, and `milestone:<title>`.
- Jira: metadata `source`, `tracker=jira`, `key`, `status`, `project`; tags
  status, issue type, `jira`, up to 5 labels, optional parent key.
- Discussion: metadata `source`, `repo`, `kind=discussion`, `number`,
  `category`; tags `discussion`, short repo, category slug.
- Board: metadata `source`, `kind=board`, `board_number`, `board_title`; tags
  `board`, `roadmap`, slug.

Sink: Hindsight retain API.

Native owner (issue #273): `engram-ingest run` polls every configured
`issue_sources` entry (GitHub issues/PRs, Jira, discussions, boards) on the
startup and periodic scan. It reuses `issue_cursors` for fingerprints,
watermarks, status, per-page list ETags, and the comment-sweep clock, isolates a
provider failure to that stream, and reads
`GITHUB_TOKEN`/`GH_TOKEN`/`JIRA_API_TOKEN` from the environment. A cold ledger
fetches a full snapshot per stream. GitHub issue/PR streams then poll an
`updated_at` watermark delta with a 60-second overlap; a delta applies changed
items but never tombstones absent ones. A changed fingerprint/limit, an
unreadable watermark, or `full_reconcile_interval_seconds` forces a full pass,
which is the only path that removes out-of-scope items. Full passes replay each
stored list page URL with its own ETag. GitHub comment pages have a separate
inventory and stored payload, revalidated on
`comment_revalidate_interval_seconds` in every mode (issue #323). A failed full
pass clears its conditional page cache; a rate-limited delta preserves existing
ETags, records the error, and retries in the same mode on a later pass without
planning deletes.

### Transcripts

- Opt-in only (`--apps transcripts`), never unattended.
- Native runtime cutover (issue #254): `engram-ingest run` ingests transcript
  sources whenever a project sets `transcripts = true`, which is the opt-in
  gate — the same flag the Python flow required before selecting the app
  explicitly. The original never-unattended rule existed because the flow
  spent LLM tokens on contradiction classification; the native path runs the
  deterministic regex detector and retain-only resolver offline, so a
  configured project ingesting unattended no longer spends tokens. Projects
  that do not set `transcripts = true` are untouched.
- Watermark file stores `message_count` and `last_processed` per transcript.
  The native runtime does not read or migrate this file: Postgres watermarks
  (migration 0007) start empty and stable window ids make first-scan replay
  converge without duplicates.
- Learning windows contain up to 5 filtered entries: the signal plus two
  parsed messages before and after (empty/boilerplate messages are dropped, so
  the raw span can be larger); window ID is
  `transcript-{transcript_id}-w{sha1(window)[:16]}`.
- Correction windows call `contradiction_resolution.resolve`:
  - `queued` skips the retain entirely and appends a pending-review entry;
  - `auto_resolved` adds `CORRECTION` and `supersedes-prior-memory` tags and
    writes the audit log. Only `ENGRAM_CONTRADICTION_AUTO_MODE=live` also
    PATCH-invalidates the superseded memory unit; default `shadow` logs
    `invalidated=false` and changes no memory state;
  - `retain` retains normally.
- Sink: the configured transcript bank (default `shared-memory`).

### Incremental engine and failure modes

- Memoized per-file processing skips unchanged content.
- Retain calls make three attempts total (two retries, 1s then 2s backoff).
- A final retain failure is swallowed; transcript watermarks still advance, so
  failed windows are an at-most-once silent skip today. The Rust ledger must
  improve this without duplicating on retry.
- There is no Hindsight `DELETE` in `configured.py`. Transcript corrections
  PATCH-invalidate a memory unit only in `ENGRAM_CONTRADICTION_AUTO_MODE=live`;
  `delete_document` exists but is not reached from the flow. Source-document
  deletion is a new gate, not existing behavior.

### Git sync

- `_git_pull_one` runs `git pull --ff-only --quiet` (120s timeout) on every
  deduplicated source root that has a `.git` entry (file or directory), every
  `git_sync_seconds`. `--mode backfill` performs one pass.
- The native owner is `engram-ingest --git-sync` (#272). It parses the same
  `git_sync`/`git_sync_seconds` settings, runs one pass before the startup scan,
  schedules per-project background passes, and defers a scan that overlaps a
  pull instead of reconciling transient worktree churn. During cutover, remove
  `git-sync` from the Python service before enabling the native flag on the same
  roots.

### Hindsight boundary

Hindsight remains the store and embedder for docs, issues, and transcripts.
The retired code flow was the only path that embedded locally into pgvector.

## Data and state

For every deployment, inventory:

- per-project LMDB environments named by `cocoindex_db` (do not assume a
  filename pattern; some deployments use `cocoindex.db`);
- optional branch-overlay state (`code_overlay_db`, default
  `~/.engram/cocoindex-overlay.db`);
- transcript watermarks (default
  `~/.engram/logs/cocoindex-transcript-watermarks.json`);
- Postgres `cocoindex.*` legacy code tables and the call-graph cache. No
  client should read them after code-search retirement.

Back up LMDB with `mdb_copy` while the writer is stopped, and record a tested
backout before dropping anything.

## What deprecation means

1. Built `engram-ingest` in Rust: Postgres manifests, leases, jobs, retries,
   tombstones, startup recovery; ported docs chunking/synthesis/IDs, issue
   clients, and transcript watermarks/correction handling.
2. Proved parity on a frozen fixture: emitted operations, stable IDs, chunk
   text, and metadata; then shadow-ran against the Python flows.
3. Switched ingestion services to Rust and kept Python flows as the rollback
   for one soak window. **Done for the recorded deployment (#273); the G6
   window closed on 2026-12-03 after live docs and issues switch-backs.**
4. Disabled the flow, watchdog, and watch-sync services; stopped running
   `engram-flows-configured` and `engram-search-configured`. **Flow and watchdog
   are retired; the watch-mirror refresher stays because docs sources read its
   mirror worktrees (it is not a flow/search service).**
5. Removed the Python flow/search code, entry points, tests, CocoIndex
   dependency, launchd/systemd templates, and docs. Archived or dropped
   `cocoindex.*` tables and LMDB state only after backup and backout testing.
6. Kept Hindsight data, Postgres, and zvec-grep untouched.

## Removal gates

Closure record for the gates that were open at the #259 decision:

| Gate | Status | Evidence |
|---|---|---|
| **G7** — no runtime `cocoindex` import; dependency removed | **Closed** | #283 removed the Python flow, chunking, search, and overlay modules (PR #306); #308 removed the remaining Python package, `pyproject.toml`, and CI jobs. `rust/` has no CocoIndex dependency. |
| **G8** — no reader/writer of `cocoindex.*` tables or LMDB state | **Closed** | The readers/writers (`src/engram/flows/configured.py`, `src/engram/code_overlay_cocoindex.py`, `src/engram/search/engram.py`, `cocoindex_db` resolution) were deleted in #283/#306/#308. `engram-ingest` uses only the `engram_ingest` Postgres ledger. |
| **G9** — code-search leftovers deleted or re-pointed | **Closed** | `engram-search-configured`, `src/engram/search/*`, `code_overlay*`, the call-graph cache, and their service templates were deleted in #283/#306/#308. zvec-grep serves code search, graph, and managed ripgrep. |
| **G11** — LMDB/`cocoindex.*` backup and tested backout, then archive/drop | **Closed** | #283/#306/#308 removed the last readers/writers. #283 also records the `pg_dump`, restore rehearsal, `cocoindex` schema drop, LMDB and `cocoindex.db` archives, and artifact checksums under `~/.engram/artifacts/cocoindex-removal-20261204T042244Z/`. Retained artifacts: the dated soak rollback (expires 2026-12-11) and `scripts/serena-cutover-artifact.sh` (expires 2026-12-11). |

- No enabled service runs `engram-flows-configured` or
  `engram-search-configured`. **Satisfied and now structural:** both entry
  points were deleted (#283/#306/#308). The native unit is `engram-ingest`.
- No flow service passes `--apps code`, and `build_apps` no longer exists.
- No runtime import of `cocoindex`; `pyproject.toml` no longer exists.
- No reader or writer of `cocoindex.*` tables.
- Docs, issues, and transcript paragraphs reach Hindsight with the same stable
  IDs on a replay fixture; edits rewrite only affected chunks. Positional IDs
  are the accepted exception (#259 / G1): heading-less `chunk{i}`, empty-key
  `part{n}`, and oversized hashed-section `{key}-part{n}`. See the decision
  record for the full class. Issue comment ordinal drift remains the separate
  accepted behavior documented under Issues.
- Source deletion removes the corresponding Hindsight documents (new tombstone
  behavior, with tests).
- Transcript watermarks survive restart and do not duplicate windows.
- Rust ledger handles a crash mid-retain without duplication or silent loss.
- Code-search leftovers (`engram-search-configured`, `src/engram/search/*`,
  `code_overlay*`, call-graph cache, and the code-search templates) were deleted
  in #283/#306/#308.
- Structural pattern search is the accepted drop (#259 / G4); the legacy
  `engram_code_pattern_search` registration was removed with
  `src/engram/search/*`.
- Git sync has a Rust owner: `engram-ingest --git-sync` or
  `--git-sync-project <name>` (#272). The accepted-drop option is rejected
  (#259 / G3).
- Rollback to the last Python artifact is documented and tested, or the window
  is explicitly closed. The G6 record is
  `docs/audits/2026-12-01-274-rollback-rehearsal.md`; **the window closed on
  2026-12-03** after isolated docs/PDF, live docs-only, and live issues
  switch-backs with no lost documents. Removal (#232/#283) proceeded in
  #306/#308.

## Open risks

- Historical contract risk: at contract time no source-document delete existed.
  The native runtime now owns tombstones and deletion, while preserving
  transcript invalidate-only-in-live semantics.
- Retain failure is currently silent and watermarks advance anyway.
- Heading-less docs/PDFs use positional `chunk{i}` keys and will renumber on
  edits. Accepted (#259 / G1): the base id stays stable and reconciliation
  re-emits every chunk of the changed document (file-scoped) while tombstoning
  vanished ids; Hindsight skips unchanged same-id content and per-chunk retain
  skipping is deferred. Chunk ids still churn. A
  content-addressed rekey would require a separate bank reindex and is not part
  of parity. Pinned by
  `tests/parity.rs::headingless_chunk_ids_renumber_but_heading_ids_stay_stable`;
  positional part suffixes are pinned by
  `tests/parity.rs::heading_part_suffixes_are_positional_inside_an_oversized_section`,
  `tests/parity.rs::empty_key_part_suffixes_are_positional`,
  `tests/parity.rs::oversized_preamble_part_suffixes_are_positional`, and
  `tests/parity.rs::first_heading_key_changes_when_preamble_is_removed`. The
  first heading's key also depends on preamble presence.
- Filesystem changes can wait the configured scan delay plus the next scan and
  retain time; `scan_interval` is the sleep between scans, not a maximum
  freshness bound. Accepted (#259 / G2): the native runtime has no event
  watcher; periodic SHA-256 reconciliation is the source of truth and repairs a
  read that raced a write on the next pass. A create/delete wholly between
  passes is not observed. Default 300 s, supported minimum 1 s.
- git-sync has a native owner: `engram-ingest --git-sync` / `--git-sync-project`
  (#272). The accepted-drop option is rejected (#259 / G3).
- CocoIndex LMDB state is an undocumented memoization format; the Rust ledger
  needs its own manifest, not a byte-compatible port.
- GitHub/Jira issue serialization, ADF, pagination, rate limits, and
  out-of-scope deletion are implemented natively in `engram-ingest` (#243).
- GitHub discussions and project boards are implemented natively in
  `engram-ingest` (#244), including the literal board slug, `Total items`
  count over all nodes, and the fixed status order.
- PDF text extraction is native (#258, PR #260): page markers, blank-page
  omission, whitespace-only no-retain, shared IDs/chunking/synthesis/timestamp,
  plus a pdfplumber oracle, encrypted/mtime parity, and a 9-case differential
  corpus. pdfplumber's full layout algorithm for multi-column/table/rotated
  PDFs and the transcript contradiction pipeline remain parity surfaces.
  Residual parser hardening is #261, operational evidence is #263, and dropping
  the Python/pdfplumber path is #262.
- Hindsight retain is not idempotent by itself; stable IDs must be validated
  against duplicate consolidation.
