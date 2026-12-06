# #259 CocoIndex full-parity closeout — decision record

> **Later closure (2026-12-06).** The G7/G8/G9/G11 rows below show their state
> at this decision date. They are now **closed**: #283/#306 removed the Python
> CocoIndex runtime, #308 removed the remaining Python package and services,
> and `docs/COCOINDEX_DEPRECATION.md` records the closure. The G11 backup,
> restore rehearsal, schema drop, and archive evidence is in the #283 record
> and under `~/.engram/artifacts/cocoindex-removal-20261204T042244Z/`. Read the
> "Blocked"/"Due" cells below as history.

Date: 2026-11-29
Scope: issue #259 removal-gate umbrella; Rust `engram-ingest`, Python rollback
surface, deployment inventory, gateway call evidence.
Basis: read-only preflight on `feat/259-parity-closeout` from `origin/main`
(`ca2a3c6`), plus the checklist and evidence already merged for #242–#267.

## Control basis and authoritative references

Control statements were recalled from the retained Engram record
`dacb3560-d5b6-40e9-9d9a-09c73f68edf4` (tags `project:engram`, `audit`,
`fedramp`, `nist-800-53-rev5`, `asvs-5.0`, `authoritative-reference`) for this
record. FedRAMP Rev.5 baselines adopt the NIST controls cited here. No control
ID appears below without its text being recalled from that record.

## Verdict

**Parity is complete for the native docs/issues/transcripts/PDF ingestion
features; the removal gate is not closed.** Four of the eleven unchecked #259
items now have an explicit disposition (G1–G4). Three are accepted behavior
decisions with pinned evidence; the git-sync drop was rejected and replaced by
a Rust owner (#272). The remaining seven are open and blocked on the project
cutover, soak, or #212/#213/#215 and the Hindsight proxy cutover. No production
behavior was dropped silently, and every blocked gate names its blocker.

G5 executed in #273; G6 closed on 2026-12-03 after live docs and issues
switch-backs. The remaining work is G7–G11 removal under #283, not more
ingestion code.

## Gate decisions

| ID | #259 item | Decision | Evidence | Status |
|---|---|---|---|---|
| G1 | Heading-less docs/PDF `chunk{i}` key | **Accept renumbering.** Keep the Python-compatible positional keys; do not introduce a content-addressed rekey now. The same positional rule covers `part{n}` for the empty-key first section and `-part{n}` inside a hashed heading section. | `split_markdown_sections` returns `""`, then `chunk1…` when a document has no heading (`chunking.rs`); frozen goldens `plain_long` pin the same keys; `tests/parity.rs::headingless_chunk_ids_renumber_but_heading_ids_stay_stable` pins heading-less churn and heading-key stability outside the first section; `tests/parity.rs::heading_part_suffixes_are_positional_inside_an_oversized_section` pins the hashed-heading part case; `tests/parity.rs::empty_key_part_suffixes_are_positional` pins the leading-heading empty-key `part{n}` case; `tests/parity.rs::oversized_preamble_part_suffixes_are_positional` pins the oversized-preamble case; `tests/parity.rs::first_heading_key_changes_when_preamble_is_removed` pins the first-heading transition. Vanished ids are tombstoned through apply (`ledger_postgres::one_root_convergence_and_lease_exclusivity` asserts the `chunk_removed` tombstone row). | Decided |
| G2 | Filesystem watcher hints | **Accept latency divergence.** Periodic hash reconciliation is the source of truth; no event-driven watcher is required for parity. | `runtime.rs` scans, then sleeps for `scan_interval`; default 300 s, valid range 1–86400 s (`config.rs`). The interval is the delay between scans, not a maximum freshness bound: a change can wait the interval plus the next scan's duration and retain time. Reconciliation compares SHA-256 and active chunk sets and converges on the final file state. A write racing a scan can produce a transient partial snapshot that the next pass repairs; a create/delete entirely between passes is the accepted latency loss. Operators can lower the interval to 1 s at higher CPU cost. | Decided |
| G3 | git-sync Rust owner or drop | **Drop rejected; Rust owner implemented in #272.** The native runtime pulls configured checkouts with `--git-sync`, so removing the Python flow no longer silently stops repository freshness. | `rust/crates/engram-ingest/src/git_sync.rs` runs `git pull --ff-only --quiet` with a 120 s process-group timeout, deduped roots, `.git` file/directory support, redacted bounded stderr, per-root failure isolation, and `engram_ingest_git_sync_*` metrics. `RuntimeConfig` merges `git_sync`/`git_sync_seconds` from defaults+project, collects docs/code-only roots, and stays fail-closed until `--git-sync` sets `git_sync_enabled`. The runner emits structured UTC JSON with duration and redacted detail plus `engram_ingest_git_sync_*` counters/freshness metrics. A per-root generation/in-flight guard (including canonicalized overlapping ancestor/descendant/symlink git roots and a dirty state after timeout/shutdown kills) makes a same-process scan that overlaps a pull return `Deferred` instead of reconciling transient deletions; a dirty root retries after 60 s; after 15 min the scan resumes with retains but no deletes until a successful pull clears it. Overlapping roots lock in canonical order, so disjoint projects still pull independently. Cross-process safety is the documented single-writer rule. Freshness metrics advance only after a complete successful pass, and a one-shot failed pull does not fail the run. Tests: `tests/git_sync.rs::pulls_new_commits_and_deletions_and_rejects_non_fast_forward`, `runtime_postgres::a_failed_git_pull_does_not_block_startup_ingestion`, `runtime_postgres::a_scan_overlapping_a_pull_defers_without_tombstoning`, `git_sync::tests::*`, config `git_sync_*` tests. | Decided |
| G4 | Structural pattern search | **Accept drop with usage evidence.** The legacy AST-shape tool is not mounted by the Rust gateway; its Python registration remains until #232/G9 removes `src/engram/search/*`. Literal/regex and semantic/graph search remain. | Gateway log snapshot filtered to `ts <= 2026-11-30T03:32:27` (132,957 valid records, 8 malformed; 2026-08-30 to 2026-11-30): 1,440 calls across `cocoindex_pattern_search` and every `*_code_pattern_search`, last on 2026-11-02T23:07:44, zero after; 532 `zvec_grep_rg`; 29,682 `search_for_pattern` (Serena plus the new zvec alias); 22,296 `zvec_grep_search`. See the reproducible filter below. | Decided |
| G5 | No enabled Python flow/search service | **Cut over.** Five flow services were replaced by native `engram-ingest` units; the flow watchdog was retired; no `engram-search-configured` service was enabled. Issue/discussion/board streams previously had no runtime wiring, so this slice added it before disabling Python. First-snapshot GitHub quota and the Hindsight drain are recorded as soak observations, not code gaps. | `docs/audits/2026-11-30-273-native-cutover.md`; `scripts/engram-ingest-cutover.sh`, `scripts/verify-native-ingestion.sh`; runtime/config tests for issue polling. | Closed |
| G6 | Rollback documented and tested, or window closed | **Closed with live evidence (2026-12-03).** G5 is cut over (#273); the Python rollback was exercised live for docs (unchanged totals) and issues (all five kubernaut repos, memo invalidated, 0 IDs removed, 11 new IDs with no duplicate content, native roll-forward emitted 0), then the window was closed. #232 still needs its other parity/proxy/diagnostics gates; #283 executes G7–G11. | `docs/audits/2026-12-01-274-rollback-rehearsal.md`: runbook, isolated docs/PDF rehearsal (6 documents, same IDs/content), live docs-only switch-back (6,322 unchanged), and live issues switch-back with before/after ID sets (29,967 → 29,978 memory units, 0 removed, 11 added with no duplicate hashes, native roll-forward 0; venv editable-path defect found and repaired). | Closed |
| G7 | No runtime `cocoindex` import; dependency removed | **G6 closed 2026-12-03; removal tracked by #232/#283.** The Python flow is no longer production ingress; its code is now removable. | Runtime imports remain in `src/engram/flows/configured.py`, `src/engram/chunking.py`, `src/engram/search/engram.py`, and `src/engram/code_overlay_cocoindex.py`; `pyproject.toml` pins `cocoindex==1.2.0`. The native crate has no `cocoindex` dependency. | Blocked |
| G8 | No reader/writer of `cocoindex.*` tables or LMDB state | **G6 closed 2026-12-03; removal tracked by #232/#283.** Native ingestion never opens that state; the retained Python rollback still can. | `src/engram/flows/configured.py`, `src/engram/code_overlay_cocoindex.py`, and `src/engram/search/engram.py` contain the readers/writers; `project_config.py` still resolves `cocoindex_db`. No such path exists in `rust/crates/engram-ingest`. | Blocked |
| G9 | Code-search leftovers deleted or re-pointed | **Blocked by #232.** Deletion is part of the final Python removal, not this decision PR. | Leftovers: `engram-search-configured`, `src/engram/search/*`, `code_overlay*`, call-graph cache/templates. The Rust gateway no longer mounts them; zvec-grep serves code search. | Blocked |
| G10 | #232 can close after Serena/SCIP/proxy dependencies | **Blocked by #212/#213/#215 and the Hindsight proxy cutover.** | #212 Go SCIP, #213 edit/diagnostics, #215 other-language SCIP, and the proxy cutover are still open in the issue graph. | Blocked |
| G11 | LMDB/`cocoindex.*` backup + tested backout, then archive/drop | **G6 closed 2026-12-03; due under #283.** The rollback window no longer requires that state. | `docs/COCOINDEX_DEPRECATION.md` requires `mdb_copy` with the writer stopped and a tested backout; the Python flow and overlay still resolve `cocoindex_db` and write `cocoindex.*` until #283 removes them. No backup/backout evidence exists yet for the cut-over state. | Due |

### Accepted decision detail

**G1 — heading-less renumbering.** A heading-less document has no stable
content anchor. The only anchors available are position and content:
positional `chunk{i}` keys renumber when text is inserted, while a content hash
would rekey every existing document and still change whenever the chunk text
changes. A content-addressed key therefore needs a full bank reindex and does
not remove the edit-time churn. The recorded decision is to preserve the
Python-compatible IDs and accept renumbering for this class, with the
replacement key deferred to a separate reindex decision if the churn becomes
operationally expensive.

The same positional rule applies to oversized sections: the empty-key first
section (a leading heading with no preamble, or an oversized non-empty
preamble) uses bare `part{n}`, and a hashed heading section uses
`{key}-part{n}`. The heading-derived prefix is stable from the second heading
onward, but the ordinal suffix follows position and an edit inside that section
can change it. The first heading is the documented exception: it carries the
bare `""` key when there is no non-empty preamble, so removing the preamble
changes it from `stable_section_key(...)` to `""` (and an oversized first
section from `{key}-part{n}` to `part{n}`) even though the heading text is
unchanged. This is part of the same accepted positional-ID class, not an
additional exception. Renumbering is bounded and lossless: reconciliation
re-emits every chunk of the changed document (file-scoped), Hindsight skips
unchanged same-id content, and the IDs that no longer exist are tombstoned
(`ledger_postgres::one_root_convergence_and_lease_exclusivity`).
Per-chunk retain skipping remains deferred.

**G2 — watcher latency.** Event hints and periodic scans differ in latency,
not in the final converged state. The native runtime re-reads and hashes the
current file on every pass. A read racing an in-place write can capture a
transient partial file; the next hash-diff pass repairs it, which is why the
crate contract treats unchanged files as the only no-op. A file created and
deleted entirely between two passes is never observed; that is the accepted
latency loss. `scan_interval` is the sleep between scans, not a maximum
freshness bound: a change present during one scan can wait the interval plus
the next scan's duration, and retain completion adds more. The default is
300 s; the supported minimum is 1 s for deployments that need near-real-time
freshness. This is an availability/latency trade, not a data-integrity trade.

**G4 — structural pattern search.** The legacy tool matched tree-sitter AST
shape, not text or regex. Usage was concentrated in the retired code backends
and stopped before the code route retirement. The replacement surface is
`search_for_pattern`/`zvec_grep_rg` for literal and regex lookup, plus
`zvec_grep_search` and the codegraph tools for semantic and relational
questions. The lost capability is "find code shaped like this example"; it is
recorded as an accepted residual risk rather than an unannounced removal.
The legacy `engram_code_pattern_search` registration is not mounted by the Rust
gateway and is deleted with the rest of `src/engram/search/*` in #232.

The measurement is repeatable from the gateway call log:

```bash
python3 - <<'PY'
import json, collections, os
cutoff = '2026-11-30T03:32:27'
path = os.path.expanduser('~/.engram/logs/gateway-calls.jsonl')
rows, bad = [], 0
for line in open(path):
    try:
        row = json.loads(line)
    except json.JSONDecodeError:
        bad += 1
        continue
    if row.get('ts', '') <= cutoff:
        rows.append(row)
tools = collections.Counter(row.get('tool', '') for row in rows)
pattern = sum(count for tool, count in tools.items()
              if tool == 'cocoindex_pattern_search' or tool.endswith('_code_pattern_search'))
print(len(rows), 'valid records,', bad, 'malformed')
print(min(r['ts'] for r in rows), max(r['ts'] for r in rows))
print('legacy AST pattern calls:', pattern)
print('last pattern call:', max(r['ts'] for r in rows
      if r.get('tool') == 'cocoindex_pattern_search'
      or r.get('tool', '').endswith('_code_pattern_search')))
print('search_for_pattern:', tools['search_for_pattern'])
print('zvec_grep_rg:', tools['zvec_grep_rg'], 'zvec_grep_search:', tools['zvec_grep_search'])
PY
```

## Control matrix

| Area | NIST SP 800-53 Rev.5 | OWASP ASVS 5.0 | Evidence | Status |
|---|---|---|---|---|
| Stable identity / integrity of retained content | SI-7 | 14.2.4, 11.4.1, 11.4.3 | Base IDs and heading SHA-1 keys are identifiers, not the integrity mechanism; SHA-256 reconciliation, ledger revision/fingerprint fencing and tombstoning are the integrity controls. Heading-less renumbering is explicit in G1. | Satisfied with accepted G1 exception |
| Configuration baseline / change control / least functionality | CM-2, CM-3, CM-6, CM-7 | 15.2.3 | Scan interval documented and bounded; removal decisions recorded; git-sync has an explicit `--git-sync` activation selector; Python flow services retired by the G5 cutover; structural search retired from the native catalog | Satisfied (G6 closed 2026-12-03) |
| Input validation / bounded resource use | SI-10, SC-5 | 2.1.1, 2.2.1, 5.1.1, 5.2.1, 5.2.2, 5.2.3, 5.3.2 | Existing docs/PDF config, size, type and path guards; no new input surface in this decision record | Satisfied |
| Auditability / retention of state | AU-2, AU-3, AU-11, AU-12, SI-12 | 14.2.7, 16.2.1, 16.3.3, 16.3.4 | Existing ingestion audit events and retention; accepted behavior and open gates are recorded here rather than only in PR discussion | Satisfied for the decision record |
| Availability / recovery | SC-5, SI-12 | 13.1.3, 15.1.3, 15.2.2 | Periodic scan continues after a failed pass; live docs and issues switch-backs plus native roll-forward passed with no lost documents; rollback artifacts remain installed until #232 | Satisfied (G6 closed 2026-12-03) |
| Supply chain / provenance | SR-3, SR-4, RA-5 | 15.1.1, 15.1.2, 15.2.1, 15.2.4 | Cargo audit/deny/SBOM gates from #263 remain unchanged; the `cocoindex` pin stays until #232 | Satisfied for this slice |
| Developer testing / evidence | SA-11 | — | New behavior pin in the Rust tier; existing frozen docs/PDF/transcript replay fixtures; CI gates unchanged | Satisfied |

## Pyramid invariant and coverage

The repository testing contract (`docs/TESTING.md`) applies: deterministic
business logic in the unit tier, database/HTTP wiring in the integration tier,
and deployment smoke separate from both. This record adds no adapter code and
does not lower any gate.

| Tier | Evidence |
|---|---|
| Unit (Rust `engram-ingest`) | Existing chunking/ID behavior and docs/PDF/transcript policy tests; no library code changed in this slice |
| Integration | New `tests/parity.rs` pins for heading-less renumbering, hashed-heading part suffixes, leading-heading empty-key parts, oversized-preamble parts, and the first-heading preamble transition; frozen docs shadow gate (2,709 retains, 12 expected deletes derived from the oracle snapshot delta and all emitted by the native ledger, zero unexpected divergences, measured on CocoIndex 1.0.26 against a 1.2.0 pin as the report states); issue/discussion/board and transcript parity suites |
| Deployment smoke | Packaged-binary PDF smoke and the existing supply-chain job; live cutover checks are in the #273 record, rollback checks remain in G6 |

Coverage gates are unchanged: 90% aggregate, 90% business-logic unit gate, and
the per-module gate with reviewed adapter exceptions
(`rust/coverage-exceptions.toml`). This change adds parity-tier tests only; it
claims no coverage increase from documentation and does not move a test into
the unit tier.

## Verification

```bash
cd rust
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --all --locked
```

The focused preflight checks were:

```bash
cargo test -p engram-ingest --lib chunking --locked
cargo test -p engram-ingest --test parity headingless_chunk_ids_renumber_but_heading_ids_stay_stable --locked
cargo test -p engram-ingest --test parity heading_part_suffixes_are_positional_inside_an_oversized_section --locked
cargo test -p engram-ingest --test parity empty_key_part_suffixes_are_positional --locked
cargo test -p engram-ingest --test parity oversized_preamble_part_suffixes_are_positional --locked
cargo test -p engram-ingest --test parity first_heading_key_changes_when_preamble_is_removed --locked
```

All nine existing chunking tests passed before the new pins were added; the
parity pins passed after.

## Residual risks and open decisions

1. **Positional chunk churn (G1):** an edit can replace every `chunk{i}` id in
   a heading-less document, move an oversized section's bare `part{n}` suffix,
   or move a hashed section's `-part{n}` suffix while its heading key stays
   stable. Removing the preamble also changes the first heading's key and part
   prefix. Accepted; a content-addressed rekey needs a separate bank reindex
   and is not part of parity.
2. **Watcher latency (G2):** a change can wait the scan interval plus the next
   scan and retain time; the interval is not a maximum freshness bound. A
   create/delete wholly between passes is not observed. Accepted; operators can
   lower the interval to 1 s.
3. **Structural search gap (G4):** AST-by-example search is no longer
   available. Accepted; literal/regex and semantic/graph search cover the
   measured replacement usage.
4. **git-sync (G3):** Rust owner implemented in #272. Activation requires
   `--git-sync` (all configured groups) or `--git-sync-project` (per project).
   Remove the Python `git-sync` app from a service **before** enabling the
   native flag on the same roots, to avoid double pulls.
5. **Cutover and rollback (G5/G6):** G5 is cut over (#273); G6 (#274) closed
   on 2026-12-03 after live docs and issues switch-backs with no lost
   documents. CocoIndex removal is now a G7–G11 execution task (#283).
6. **Python removal and state archive (G7–G11):** G5 and G6 are closed; removal
   proceeds under #283/#232. The Python code remains installed only until that
   removal PR lands; it is no longer a required rollback artifact.
