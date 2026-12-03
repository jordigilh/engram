# #274 native-to-Python ingestion rollback rehearsal (G6)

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

Procedure (kubernaut project, issues app only):

1. Recorded `kubernaut-issues` bank total: **29,908** documents.
2. Stopped `io.vectorize.engram-ingest.kubernaut`.
3. Ran the deployed Python flow once:
   `engram-flows-configured --project kubernaut --mode backfill --apps issues`
   (a temporary config copy was created to bound the repo list, but the flow
   loaded all five configured kubernaut repos and fetched 1,049 issues and
   PRs from GitHub GraphQL).
4. Restored the native unit and let its startup scan run.

Result:

| Check | Result |
|---|---|
| Bank total before | 29,908 |
| Bank total after Python pass | 29,966 (+58) |
| Documents deleted or lost | 0 |
| New documents | 58 PR/issue chunk docs for content that changed since the last native pass (`-part{n}`, `-comment{n}`), plus 2 new issue docs |
| Duplicate content hashes among the 58 | 1, and it is a 41-character boilerplate comment body shared by many PR comment docs created since 2026-10-29 — not a duplicate document created by the switch-back |
| Elapsed native stop → Python pass → native running | 170 s (Python pass 165.7 s) |
| Native roll-forward scan | 0 files retained, 0 duplicate IDs emitted; bank total stayed 29,966 |

A full document scan after the pass (29,002 documents, 29,966 memory units)
confirmed no per-document ID collision: every new ID is a distinct
`repo-kind-number[-part/comment]` identifier, and each existing ID was replaced
in place.

## Source coverage

| Source | Evidence | Status |
|---|---|---|
| Docs | Isolated rehearsal plus live docs-only switch-back (bank total unchanged) | Tested live |
| PDF | Isolated rehearsal includes one PDF; same IDs/content | Tested |
| Issues | **Live issues switch-back on kubernaut, all five repos (29,908 → 29,966, no loss, native roll-forward retained 0)** | Tested live |
| Transcripts | #245/#254 and `transcripts_postgres`; watermarks are Postgres-owned and replay-safe. The live transcript root (`~/.cursor/projects/*/agent-transcripts`) is absent on this host, so the Python transcript app has no input and native skips it. | Parity-tested; source inactive on this host |
| Git-sync | #272 tests: local bare remote, new commit/deletion pull, non-fast-forward refusal, overlap deferral | Parity-tested, not live-rehearsed; the end condition was satisfied by the issues arm |

## Window disposition

**Closed on 2026-12-03 with live evidence.** The end condition ("one live
switch-back on a project that carries issues, transcripts, or the Python
`git-sync` app, verify no duplicate/lost documents, and roll forward") was met
by the kubernaut issues switch-back above, on top of the earlier live docs-only
arm and the isolated docs/PDF rehearsal.

Residual notes carried forward:

- Transcripts are inactive on this host (root absent); no live evidence is
  possible until a transcript source exists.
- Git-sync was parity-tested but not live-rehearsed; the accepted risk is that
  the native `--git-sync` selector and the Python `git-sync` app both pull the
  same roots, and the runbook keeps them mutually exclusive.
- The deployed venv's editable path had to be repaired before the rehearsal; the
  snapshot at `~/.engram/runtime/python-rollback-src` is now part of the
  rollback artifact.

With the window closed, #232 is authorised to remove the Python flow/search
code and `cocoindex` dependency, and #283 may proceed with `mdb_copy` and the
tested backout.

## Controls

| Area | NIST SP 800-53 Rev.5 | OWASP ASVS 5.0 | Evidence |
|---|---|---|---|
| Change/rollback approval | CM-3, CM-5 | 15.2.3 | Runbook, named window, preserved artifacts |
| Integrity / no duplicate mutation | SI-7 | 2.3.3, 14.2.4 | Same-ID/content checks, no duplicate IDs, native roll-forward emits 0 |
| Auditability | AU-2, AU-3, AU-12 | 16.3.3, 16.3.4 | Timed rehearsal record, capture evidence, issue/PR disposition |
| Tested recovery | SA-11 | 15.1.3, 15.2.2 | Executed isolated rehearsal, not a paper procedure |
