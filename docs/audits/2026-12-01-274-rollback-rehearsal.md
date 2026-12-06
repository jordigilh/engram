# #274 native-to-Python ingestion rollback rehearsal (G6)

> **Historical audit record.** The Python/CocoIndex commands and paths below
> describe the deployment at the audit date. The Python runtime was removed in
> #307/#308; use the current Rust docs for operations.

Date: 2026-12-01
Scope: issue #274 / #259 G6; dependency #273 (G5 cutover); removal tracker #232.
Status: **windows closed on 2026-12-03.** Runbook committed; isolated
docs/PDF rehearsal passed; live docs-only and live issues switch-backs passed;
the Python rollback artifacts may be removed under #232.

## Boundary

| Component | Rehearsed artifact |
|---|---|
| Native | `engram-ingest` built from `origin/main` after #278; installed at `~/.engram/bin/engram-ingest` |
| Python | `~/.engram/venv/bin/python` 3.14.6; `engram` 0.1.0; `cocoindex` **1.0.26**; `sklearn` 1.9.1 |
| Python unit rollback | Timestamped launchd plist backups under `~/.engram/runtime/plist-backups-<timestamp>/` from the #273 cutover |
| Native config | `~/.engram/projects.toml`; no schema or bank change |
| Data | Hindsight documents/banks untouched by the rehearsal; native ledger `engram_ingest.*` remains authoritative |

The deployed venv is **CocoIndex 1.0.26**, while `pyproject.toml` pins 1.2.0.
The rollback artifact is the installed 1.0.26 venv, not a fresh install. This
drift is recorded as a rollback risk; G6 does not require a reinstall.

## Runbook

### Preconditions

1. Record the current bank counts and the native unit PIDs:
   ```bash
   curl -fsS "http://localhost:8888/v1/default/banks/<bank>/memories/list?limit=1" \
     | jq .total
   launchctl list | grep io.vectorize.engram-ingest
   ```
2. Confirm the Python plist backup for the project exists under
   `~/.engram/runtime/plist-backups-*/`.
3. Stop both writers on the same roots; never run native `--git-sync` and the
   Python `git-sync` app concurrently.

### Switch back to Python

```bash
LABEL=io.vectorize.engram-ingest.<project>
PY_LABEL=io.vectorize.cocoindex.<project>
BACKUP=~/.engram/runtime/plist-backups-<timestamp>
COCOINDEX_DB=<project cocoindex_db path>

launchctl bootout "gui/$(id -u)/$LABEL"
# Invalidate the pre-cutover memo state. A document that returned to content
# Python had already indexed (A -> native B -> A) would otherwise be skipped,
# leaving B in Hindsight.
mv "$COCOINDEX_DB" "$COCOINDEX_DB.pre-rollback-$(date +%Y%m%d-%H%M%S)"
cp "$BACKUP/$PY_LABEL.plist" ~/Library/LaunchAgents/
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/$PY_LABEL.plist
launchctl kickstart -k "gui/$(id -u)/$PY_LABEL"
```

The moved state is retained for audit; the restored flow re-emits every source
document under the same stable IDs. Hindsight replaces same-ID content, so the
re-emit is not a duplicate document.

The Python flow must use the same `projects.toml`, banks, and source roots.
Remove `code` from any legacy `--apps` list; the cutover plists already select
only the intended apps.

### Verify the switch

- Bank totals before and after are equal; Hindsight replaces same-`document_id`
  content instead of appending.
- One Python ingestion pass completes without a new document ID outside the
  native set.
- A sample recall query returns the expected project content.
- Record the pass timestamps and any failure in the issue/PR (no project names,
  paths, banks, or credentials in the public record).

### Roll forward to native

```bash
launchctl bootout "gui/$(id -u)/$PY_LABEL"
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/$LABEL.plist
launchctl kickstart -k "gui/$(id -u)/$LABEL"
```

Verify the native unit is running and its ledger has no dead jobs. The Python
plist and venv stay installed until #232 removes them.

## Isolated rehearsal

Prerequisites: a disposable database whose name ends in `_test` (for example
`engram_ingest_test`). The native binary migrates an empty database on its first
run. The harness truncates an existing test ledger only with
`--allow-truncate`; without it, it refuses before any write.

Command (deployed flow interpreter):

```bash
createdb -h localhost -U hindsight engram_ingest_test   # if absent
~/.engram/venv/bin/python scripts/rehearse_ingestion_rollback.py \
  --work-dir /tmp/engram-rollback-rehearsal \
  --output docs/audits/2026-12-01-274-rollback-rehearsal.json \
  --allow-truncate
```

The harness creates a temporary two-document Markdown tree plus one PDF, a
loopback Hindsight capture server, and a disposable `*_test` Postgres database.
It runs native once, Python once, then native again. The capture server records
every retain; the harness compares document IDs and content hashes and refuses a
duplicate ID within one run.

Result: **6 documents (5 Markdown chunks + 1 PDF document)**.

| Check | Result |
|---|---|
| Native initial retains | 6 |
| Python switch-back retains | 6 |
| Native roll-forward retains | **0** |
| Python and native ID sets are equal | yes |
| Same-ID content hashes match | yes |
| Duplicate IDs within one run | none |
| Native re-emits unchanged content | no |

Timings: native initial 6.74 s, Python switch-back 4.50 s, native roll-forward
0.31 s (warm model/index; the live service is slower on a cold start).

## Live docs-only switch-back

A controlled live switch-back was run on the docs-only project:

1. Stopped its native unit.
2. Ran the deployed Python flow with `--mode backfill --apps docs` against the
   same live configuration and docs bank.
3. Restored the native unit and verified the startup scan.

Observed: the docs bank held **6,322** memories before and after; Python
processed 16 files as **16 unchanged**; no duplicate document IDs appeared; the
native roll-forward retained 0 files. Elapsed from native stop to native
running again: **22 s**.

A second live pass used the mandatory memo invalidation: the project's
`cocoindex_db` was moved aside before Python started. Python then re-emitted all
16 files (16 added), the docs bank stayed at **6,322**, and the full stop →
Python → native restore took **176 s** (Python pass 160.9 s). This proves the
A → native B → A skip cannot survive the runbook's state reset.

This is real service/plist evidence, not only the isolated harness. It does not
cover issue polling, transcript windows, or the Python `git-sync` app.

## Live issues switch-back (2026-12-03)

This is the multi-source arm the window was waiting for.

Prerequisite repair: the deployed venv's editable install pointed at
`/Users/jgil/go/src/github.com/jordigilh/engram-origin-main/src`, which no longer
exists, so `engram-flows-configured` failed to import `engram`. The rollback
artifact was repaired by snapshotting the current Python package to
`~/.engram/runtime/python-rollback-src/engram` and pointing
`__editable__.engram-0.1.0.pth` at it (the previous `.pth` is kept beside it).
This was a real rollback-artifact defect, now covered by the G6 evidence.

Two passes were run. The first did **not** move `cocoindex.db` aside; it is kept
below only as a superseded observation. The second pass follows the runbook:
the memo is invalidated before Python starts, so every issue is re-emitted and
the A → native B → A skip cannot survive.

Procedure (kubernaut project, issues app only):

1. Snapshot every `kubernaut-issues` document ID and content hash, and record
   the bank totals (documents = 29,003, memory units = 29,967).
2. Stop `io.vectorize.engram-ingest.kubernaut`.
3. Move `~/.engram/cocoindex.db` aside to
   `~/.engram/cocoindex.db.pre-rehearsal-<stamp>` (mandatory memo invalidation).
4. Run the deployed Python flow once:
   `engram-flows-configured --project kubernaut --mode backfill --apps issues`.
   It fetched 1,049 issues and PRs from all five kubernaut repos over GitHub
   GraphQL.
5. Restore the native unit and let its startup scan run.

Result (memo invalidated):

| Check | Result |
|---|---|
| Memory units before / after | 29,967 → **29,978** (+11) |
| Documents before / after | 29,003 → **29,014** (+11) |
| Document IDs removed or lost | **0** (before-ID set is a strict subset of after) |
| New document IDs | **11**: 3 `kubernaut-operator` issues, 2 `kubernaut-console` PRs, 2 `kubernaut-console` issues, 2 `kubernaut` issues, 1 `kubernaut-operator` PR, 1 `kubernaut` PR (`-part{n}` / `-comment{n}` chunks) |
| New documents whose content hash already exists in the bank | **0** (no duplicate document content) |
| Elapsed native stop → Python pass → native running | 1,358 s (Python pass 1,352 s; a full re-emit on a cold memo) |
| Native roll-forward scan | 0 files retained, 0 IDs emitted; bank total stayed 29,978 |

The ID set comparison is the no-loss proof: every pre-pass document ID still
exists, and all 11 additions are genuinely new `repo-kind-number[-part/comment]`
identifiers with content hashes not present before the pass.

Superseded first pass (no memo reset): 29,908 → 29,966 (+58 memory units),
170 s. It exercised the installed flow but not the documented invalidation, so
it is not used as G6 evidence.

## Source coverage

| Source | Evidence | Status |
|---|---|---|
| Docs | Isolated rehearsal plus live docs-only switch-back (bank total unchanged) | Tested live |
| PDF | Isolated rehearsal includes one PDF; same IDs/content | Tested |
| Issues | **Live issues switch-back on kubernaut, all five repos, with the memo invalidated: 29,967 → 29,978 memory units, 0 IDs removed, 11 new IDs with no duplicate content, native roll-forward retained 0** | Tested live |
| Transcripts | #245/#254 and `transcripts_postgres`; watermarks are Postgres-owned and replay-safe. The live transcript root (`~/.cursor/projects/*/agent-transcripts`) is absent on this host, so the Python transcript app has no input and native skips it. | Parity-tested; source inactive on this host |
| Git-sync | #272 tests: local bare remote, new commit/deletion pull, non-fast-forward refusal, overlap deferral. The only project with `git_sync = true` (kuadrant) has `io.vectorize.engram-ingest.kuadrant` **disabled**; no git-sync owner runs on this host, so it was not a source enabled at the cutover. | Parity-tested; owner disabled, no live arm applicable |

## Window disposition

**Closed on 2026-12-03 with live evidence.** The end condition ("one live
switch-back on a project that carries issues, transcripts, or the Python
`git-sync` app, verify no duplicate/lost documents, and roll forward") was met
by the kubernaut issues switch-back above, on top of the earlier live docs-only
arm and the isolated docs/PDF rehearsal.

Residual notes carried forward:

- Transcripts are inactive on this host (root absent); no live evidence is
  possible until a transcript source exists.
- Git-sync has no live arm on this host: the only `git_sync = true` project
  (kuadrant) has its native unit disabled. When kuadrant ingestion is
  re-enabled, rehearse its git-sync switch-back before treating that source as
  covered; the runbook keeps native `--git-sync` and the Python `git-sync` app
  mutually exclusive.
- The deployed venv's editable path had to be repaired before the rehearsal; the
  snapshot at `~/.engram/runtime/python-rollback-src` is now part of the
  rollback artifact.

Closing this window removes the **rollback requirement**; it does not by itself
authorize full Python removal. #232 remains gated by the #259 parity items,
PDF/git-sync parity gates, the proxy cutover, and #212/#213/#215. #283 executes
G7–G11 with `mdb_copy` and the tested backout.

## Controls

| Area | NIST SP 800-53 Rev.5 | OWASP ASVS 5.0 | Evidence |
|---|---|---|---|
| Change/rollback approval | CM-3, CM-5 | 15.2.3 | Runbook, named window, preserved artifacts |
| Integrity / no duplicate mutation | SI-7 | 2.3.3, 14.2.4 | Same-ID/content checks, no duplicate IDs, native roll-forward emits 0 |
| Auditability | AU-2, AU-3, AU-12 | 16.3.3, 16.3.4 | Timed rehearsal record, capture evidence, issue/PR disposition |
| Tested recovery | SA-11 | 15.1.3, 15.2.2 | Executed isolated rehearsal, not a paper procedure |
