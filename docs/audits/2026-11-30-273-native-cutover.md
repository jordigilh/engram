# #273 native ingestion cutover (G5)

> **Historical audit record.** The Python/CocoIndex commands and paths below
> describe the deployment at the audit date. The Python runtime was removed in
> #307/#308; use the current Rust docs for operations.

Date: 2026-11-30
Scope: issue #273 / #259 G5 deployment gate; parent removal tracker #232.
Basis: preflight and live cutover on the deployment that runs this checkout.
Identifiers are deliberately opaque: project names, roots, banks, and
credentials stay in the deployment-local configuration and are not recorded
here. The per-project labels (`P1`–`P5`) are stable only inside this record.

## Verdict

The deployment cutover executed: every enabled Python `engram-flows-configured`
service was retired and replaced by a native `engram-ingest` unit, and no
`engram-search-configured` service was enabled before or after. The cutover
exposed one real G5 blocker that this change fixes: issue, discussion, and
board ingestion existed only as library code. `engram-ingest run` now polls
them from `projects.toml` with provider credentials read from the process
environment, so a project that selects `issues` no longer needs the Python
flow.

Two items remain soak observations, not cutover gaps:

1. the first full snapshot exhausted the GitHub REST quota and the affected
   cursors recorded `rate limited`; they retry on the next scan after the
   quota resets, with no data loss and no duplicate retain;
2. the Hindsight backfill from the first native snapshot was still draining
   when this record was written (see *Soak snapshot*).

G6 (#274) still owns rollback rehearsal, and #232 still owns removal. Nothing
Python/CocoIndex was deleted.

## Preflight inventory

| Label | Python apps selected | Native source kinds | Git-sync selector | Action |
|---|---|---|---|---|
| P1 | docs | docs | none | Python retired; native enabled |
| P2 | docs, issues, git-sync | docs, GitHub issue+PR | `--git-sync-project` | Python retired; native enabled |
| P3 | docs, issues | docs, GitHub issue+PR, discussions, boards, Jira | none | Python retired; native enabled |
| P4 | docs, issues (project also sets transcripts) | docs, GitHub issue+PR, transcripts | none | Python retired; native enabled |
| P5 | docs, issues | docs, GitHub issue+PR | none | Python retired; native enabled |

Preflight facts:

- five flow services were enabled; zero `engram-search-configured` services
  were enabled (matches the #259 closeout inventory);
- every flow selected explicit apps; no service omitted `--apps` (which would
  also have started the legacy `code` app);
- one project relied on the Python `git-sync` app;
- the native runtime accepted the deployment's existing `projects.toml`
  unchanged for docs, transcripts, and git-sync, and now for issues.

### Blocker found and fixed

`src/issue_poll.rs` already implemented GitHub/Jira snapshots, discussions,
boards, cursors, and apply. No binary or runtime path called it; #243/#244
explicitly deferred "runtime entrypoint/service wiring". Consequently a
project selecting `issues` could not be cut over without losing ingestion.

This change adds:

- `projects.toml` parsing for `issue_sources` (all four providers), the legacy
  `issues_repos` / `pr_repos` / `jira_*` form, `issues_bank` resolution, Jira
  `jql_file` + template expansion, per-source limits/chunking, and
  Python-compatible nested `[jira]` merging;
- `engram-ingest run` polling of every configured stream on the startup and
  periodic scan, isolated per stream: a missing token or a provider failure is
  logged, the other sources continue, and `--once` exits non-zero instead of
  reporting a clean backfill that skipped issues;
- provider credentials from `GITHUB_TOKEN`/`GH_TOKEN` and `JIRA_API_TOKEN`
  only, supplied at process start by `scripts/run-engram-ingest.sh`;
- issue banks in `bank_ids()`, so the existing bank-scoped worker delivers
  retains and tombstones without a new queue.

## Per-project cutover record

| Label | Retired Python unit | Native unit | Cutover | Verified |
|---|---|---|---|---|
| P1 | flow service | `engram-ingest` (P1) | 2026-11-30 | 2,191/2,191 docs jobs succeeded; replay emitted 0 retains; bank total unchanged |
| P2 | flow service | `engram-ingest` (P2) | 2026-11-30 | git-sync: 9/9 roots success; issue cursors recover after quota reset |
| P3 | flow service | `engram-ingest` (P3) | 2026-11-30 | docs applied; issue/discussion/board/Jira streams registered; quota-limited streams retry |
| P4 | flow service | `engram-ingest` (P4) | 2026-11-30 | docs applied; issue streams registered; transcript source configured but skipped (root absent) |
| P5 | flow service | `engram-ingest` (P5) | 2026-11-30 | docs applied; 12 issue streams registered |

Each retirement moved the Python plist/unit to
`~/.engram/runtime/plist-backups-<timestamp>/`; nothing was deleted. The
cocoindex watchdog was retired as well, so it cannot resurrect a flow unit.
The watch-mirror refresh unit stays: it maintains the branch-scoped mirror
worktrees that docs sources read, does not run `engram-flows-configured`, and
is not a fallback ingestion service.

## Evidence

### Stable IDs

A shadow run of P1 against a capture sink produced 2,191 retain operations
with 2,191 distinct `document_id` values and zero deletes. All 2,191 IDs
already existed in the production bank, so the native planner reproduced the
Python IDs exactly rather than minting a parallel namespace.

```text
retain POSTs: 2191 documents: 2191 unique: 2191 deletes: 0
```

The issue/discussion/board document IDs are pinned by the #243/#244 parity
suites (`tests/issue_parity.rs`, `tests/issues_postgres.rs`,
`tests/discussions_postgres.rs`) and reuse the same ID contract in the live
ledger; no new ID rule was introduced by the runtime wiring.

### Retain/delete and no duplicate delivery

- A second identical shadow run emitted zero retain operations:
  `startup ... 0 files retained (0 chunks)`.
- A controlled production probe re-sent one existing document twice. The bank
  count stayed at 6,236 after both requests, confirming that a stable
  `document_id` is an idempotent replace, not an append.
- The live P1 backfill finished with 2,191 succeeded jobs, zero dead jobs, and
  the bank count unchanged at 6,236.
- Deletes are only planned from a source's own manifest. A first cutover has
  no manifest, so no delete could be emitted for pre-existing content; the
  shadow run recorded zero deletes.

### Transcript watermarks

The transcript source uses Postgres `transcript_watermarks`, starts empty, and
replays stable `transcript-{stem}-w{sha1}` window IDs. Watermark rows are
acknowledged only after every retain job for the window succeeds; a pending,
leased, or dead job caps the watermark. The runtime wiring did not change that
path (verified by the existing `transcripts_postgres` harness).

### Zero Python services

After the cutover:

```text
pgrep -fl 'engram-flows-configured|engram-search-configured'  -> no process
launchctl list                                                -> no cocoindex flow unit
```

The five native units are loaded and running; the only remaining
`cocoindex.*` LaunchAgent is the watch-mirror refresher described above.

### Soak snapshot

Snapshots taken after the five native units were rebuilt with the reviewed
code and restarted:

| Check | Result |
|---|---|
| Ledger jobs | 63,045 succeeded, 0 pending/leased, 0 dead |
| Issue cursors | 18 `ok`, 6 `not_modified`; 59 `error` = GitHub REST quota exhausted (5,000/5,000, reset within the hour) |
| Docs sources | every source applied; P1 replay emitted 0 retains |
| Transcript source | `skipped: transcript root does not exist`; the project sets `transcripts = true` but the configured directory is absent, matching Python's warn-and-return. No watermark is expected. |
| Python services | zero processes; zero loaded flow/search units |

A rate-limited issue stream is not a data-loss condition: the cursor records
the error, the next scan retries, and no delete is planned from a failed poll.
The quota is per token and resets hourly; the first cold snapshot is the
expensive pass. Only single-page snapshots can use an ETag fast path; a
multi-page stream re-fetches every page until its first complete snapshot is
stored. A deployment with dozens of high-volume streams can therefore consume
a full 5,000-call window, and config order alone would let early streams
starve later ones.

The runtime records a per-stream retry deadline when a provider returns
`Retry-After` and skips that stream until the deadline, so later streams get
the remaining window; a restart retries immediately. Convergence is bounded
by the number and size of streams, but not guaranteed in one window. Operators
can stagger projects or raise the token quota. A failed poll never plans
deletes and never marks the stream applied.

Two provider-adapter defects were found by the adversarial review and fixed
before the final restart:

- the project-board GraphQL query was missing one closing brace, so GitHub
  rejected it as a parse error. The Rust copy is fixed and a unit test asserts
  brace balance. The same defect remains in the Python rollback query; fixing
  it changes the frozen Python oracle hash, so it is recorded as a G6 rollback
  gap rather than silently changing the PDF parity pin;
- `ReqwestTransport::post_json` applied a caller `Content-Type` and then
  `reqwest`'s `.json()` added a second one, which Jira rejects with HTTP 415.
  The adapter now lets `.json()` own the header; the live Jira stream returned
  `0 items` with status `ok` after the fix.

One configured project-board number no longer resolves (`NOT_FOUND`). The
native configuration now reports that per stream instead of silently emitting
an empty board, and the number was removed from the deployment-local
`projects.toml` after verification. The old Python board query never reached
GitHub, so this is a configuration cleanup, not a native regression.

A Jira source row created before the deferred-`jql_file` change had a
different identity (the resolved JQL was part of the hash). It had no
documents or jobs, so it was removed in favour of the stable file-based
identity. This is a one-time migration for the first native cutover, recorded
here rather than left as an orphan.


## Verification commands

```bash
# Render (and optionally enable) one project's native unit. Retiring the
# Python unit first avoids two writers for one stream/checkout.
scripts/engram-ingest-cutover.sh --project <name> --enable \
  --retire-python <python-unit-label>

# Acceptance checks: no Python process/unit, native units running, no dead
# jobs, no issue cursor in error state, every issue source has a cursor.
scripts/verify-native-ingestion.sh --project <name> [--project <name> ...] \
  [--allow-rate-limited]   # soak only: tolerate expected provider quota errors

# Shadow one project (docs, transcripts, and issue polls; provider tokens are
# required) without writing the production bank.
HINDSIGHT_URL=http://127.0.0.1:<port> \
COCOINDEX_PG_URL=postgresql://.../<test-db> \
  ~/.engram/bin/engram-ingest run --project <name> --once --drain-timeout 120

# Ledger checks used in this record.
psql "$PG_DSN" -Atqc "SELECT state, count(*) FROM engram_ingest.jobs GROUP BY state"
psql "$PG_DSN" -Atqc "SELECT status, count(*) FROM engram_ingest.issue_cursors GROUP BY status"
psql "$PG_DSN" -Atqc "SELECT count(*) FROM engram_ingest.transcript_watermarks"
```

## Control matrix

| Area | NIST SP 800-53 Rev.5 | OWASP ASVS 5.0 | Evidence | Status |
|---|---|---|---|---|
| Configuration baseline / least functionality | CM-2, CM-6, CM-7 | 15.2.3 | Explicit per-project units; no `--apps` omission; Python flow/watchdog retired; search service absent | Satisfied |
| Auditability / cutover events | AU-2, AU-3, AU-12 | 16.3.3, 16.3.4 | Structured UTC git-sync lines, per-stream issue logs, `issue_cursors.last_polled_at/status`, ledger job states, append-only `ingest_events` | Satisfied |
| Integrity / stable identity / no duplicate mutation | SI-7, SI-10 | 2.3.3, 14.2.4 | 100% document-ID overlap, idempotent-retain probe, replay emits zero, ledger revision fencing and dedupe keys | Satisfied |
| Credential handling / least privilege | AC-6, SC-7, IA-5 | 2.6.3, 2.10.4 | Tokens read at process start from `gh`/keychain into the environment only; never in a unit, log, or repo | Satisfied |
| Recovery / rollback | CP-10, SC-5 | 15.1.3, 15.2.2 | Python artifacts preserved in timestamped backups; documented switch-back; G6 rehearsal still open | Partially satisfied (G6) |
| Developer testing | SA-11 | — | New config and runtime tests; existing issue/discussion/board/transcript harnesses | Satisfied |

## Rollback (still open until G6)

1. Stop the native unit for the project (`launchctl bootout` / `systemctl --user
   disable --now`). In-flight scans cancel and the worker drains.
2. Restore the matching Python plist/unit from
   `~/.engram/runtime/plist-backups-<timestamp>/` and bootstrap/enable it.
3. Confirm no duplicate retain: the Python flow re-emits only its memoized
   delta; native retains already landed under the same stable IDs.
4. Verify one Python ingestion pass, then record the switch-back in #274.

Do not run both writers on one root: the native `git-sync` and the Python
`git-sync` app must never pull the same checkout concurrently.

Board-specific rollback: the Python board query is one closing brace short and
GitHub rejects it. Apply this one-line patch to the restored rollback artifact
before relying on board ingestion:

```diff
-}
+} }
```

The frozen PDF oracle pins `configured.py`'s hash, so this PR does not change
it. The patch is the operable rollback step until G6 fixes the artifact.

## Residual risks and open decisions

1. **GitHub REST quota on first snapshot.** A cold ledger forces a full
   snapshot per stream. Five projects with many repositories exceed the hourly
   REST quota; affected cursors record `rate limited` and recover on a later
   pass. This is a soak/backfill cost, not a correctness gap. Operators can
   stagger projects or raise the token's quota.
2. **Transcripts for P4.** The retired Python unit excluded the transcripts
   app; the project sets `transcripts = true`, so the native runtime will
   ingest them in deterministic regex mode with no LLM call (#254) once the
   configured directory exists. The directory was absent during this
   snapshot, so the source was skipped and no watermark exists. This is a
   deliberate behavior addition at cutover, recorded here.
3. **Watch-mirror refresher.** Retained because docs sources read mirror
   worktrees; it is not a flow/search service. Replacing it is a separate
   deployment decision, not G5.
4. **Legacy code-search plists.** `io.vectorize.cocoindex-code.*` files remain
   on disk but are not loaded and no `engram-search-configured` process runs.
   Removal belongs to #232.
5. **Rollback not rehearsed.** G6 (#274) owns the live switch-back rehearsal;
   this record only proves the artifacts are preserved and the steps are
   operable.
6. **Explicit JQL change is a new stream.** The Jira source identity includes
   the explicit JQL (matching the #243 contract), so replacing the query in
   `projects.toml` creates a new `sources` row. A `jql_file` edit is not an
   identity change: the file is re-read on every poll and the same source is
   reconciled. Changing an explicit JQL needs an explicit old-source cleanup.
7. **Hindsight content outside the native manifest.** The bank contains
   documents older than the current configured sources. A first cutover does
   not delete them because deletes require an owned manifest. Cleanup is a
   separate retention decision.
