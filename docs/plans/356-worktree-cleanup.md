# Plan of record — engram #356: stale-worktree cleanup lifecycle

## Implementation home decision

**Chosen: the engram OpenCode plugin (`opencode-plugin/worktree-cleanup.ts`).**

Justification:

1. **Runtime capabilities live there.** The cleanup needs OpenCode's
   worktree inventory (`ctx.worktree.list`), the session inventory
   (`ctx.session.list`/`active` for the "no live session may depend on it"
   gate), and the event stream (`session.idle`, `worktree.updated` as
   evaluation triggers). All are plugin-context APIs verified in
   `@opencode/plugin@2.0.18` / `@opencode/client` type definitions.
   Removal uses **raw `git worktree remove`** (see Removal mechanics);
   `ctx.worktree.remove` is rejected because it delegates to a registered
   strategy.
2. **Test harness precedent.** The repo's only tested surface for this class
   of logic is `opencode-plugin/` (bun test, 80+ existing tests). `scripts/`
   has no test convention (shell/Python scripts there are untested), so a
   scripts/ home would violate the discriminating-cell requirement for the
   decision matrix.
3. **OpenChamber scheduled task rejected.** It would duplicate plugin
   capabilities via CLI scraping and add a second system to operate; the
   plugin already reconciles worktree inventory at startup and observes
   session events project-wide from the canonical checkout.
4. **Opt-in deployment policy matches existing precedent** (`worktreeIndex`):
   a new `worktreeCleanup` block in `~/.engram/opencode.json`, validated in
   `user-config.ts`, defaulting to **disabled**; `apply` defaults to false
   (dry-run: log what it WOULD remove). `apply: true` is the explicit flag
   required to act.

## Design

### Policy config (`worktreeCleanup`)

```json
{
  "worktreeCleanup": {
    "projects": ["<project-route>"],
    "apply": false,
    "poolDirectories": ["/abs/pool/dir"],
    "removeForeignRepositories": false,
    "recentSessionWindowHours": 48,
    "reconcileIntervalMinutes": 60,
    "trashRetentionDays": 14
  }
}
```

- Disabled unless the resolved project route is listed in `projects` (same
  opt-in pattern as `worktreeIndex`; `enabled: true` is the deployment-wide
  escape hatch, also matching that precedent).
- `apply: false` (default): report-only.
- `poolDirectories`: absolute directories scanned for orphan non-git shells
  and foreign-repository clones (the audit's orphan categories). Orphan
  removals never happen outside these explicitly configured roots; candidates
  must be realpath-contained in the pool.
- `removeForeignRepositories` (default false): even in apply mode, a
  foreign-repository clone inside a pool directory is report-only unless this
  is explicitly true.
- `recentSessionWindowHours` (default 48): a session blocks removal while
  running or active within this window; older sessions do not block.
- `reconcileIntervalMinutes` (default 60): periodic evaluation floor.

### Pure decision function (unit-tested)

`decideWorktreeRemoval(candidate) -> { action: "remove" | "remove-directory" | "keep", reason }`

Session liveness is NOT "any session ever referenced this directory" — OpenCode
sessions are never deleted, so that gate would make the feature a no-op. A
session blocks removal only while it is **live**: `ctx.session.active()`
reports `running`, or the session's most recent activity is inside
`recentSessionWindowHours` (config, default 48). Session enumeration follows
the `session.list` pagination cursor to exhaustion.

Ordered gates (first match wins):

| # | Condition | Action |
|---|-----------|--------|
| 1 | canonical checkout or bare repository | keep |
| 2 | live session references the directory (last observed status `busy`/`retry` **and** `Session.Info.time.updated` within `recentSessionWindowHours` — a stale busy marker from a missed terminal event cannot block forever — or `time.updated` within the window; matched exactly-or-as-subdirectory) | keep |
| 3 | git worktree, dirty (tracked changes; untracked-but-ignored and plugin-owned `.zvec-grep/`/`.serena/` paths excluded via the same pathspec approach as worktree-index.ts) | keep |
| 4 | git worktree, locked (`git worktree list --porcelain` reports locked) | keep |
| 5 | git worktree, PR open (head matches branch) | keep |
| 6 | git worktree, open PR references the issue (title/body) | keep |
| 7 | git worktree, issue open | keep |
| 8 | git worktree, issue/PR state unknown (unparseable branch, gh error, detached HEAD) | keep |
| 9 | git worktree, unlanded commits: PR merged but local head != PR headRefOid, or commits not reachable from any remote ref when no merged PR | keep |
| 10 | git worktree, issue CLOSED && (PR MERGED with headRefOid == local head — queried across all PR states so a deleted remote head branch is still found — or all commits remote-reachable) && clean && no live session | remove |
| 11 | non-git directory inside a configured pool (realpath-contained, no `.git` entry), no live session | remove-directory (trash) |
| 12 | foreign-repository clone inside a configured pool, clean, no live session, `removeForeignRepositories` | remove-directory (trash) |
| 13 | everything else (including same-repo deregistered directories containing `.git` and cross-project-route worktrees) | keep |

Pool entries containing a `.git` file or directory are **never** orphan
candidates; only non-git entries qualify for row 11, so a same-repo
deregistered directory falls to row 13. The pool scan excludes
`.engram-trash` (by entry name and by realpath prefix) so trash is never
re-trashed. The periodic reconcile also purges trash entries older than
`trashRetentionDays` (default 14).

Branches are never deleted; only the worktree registration and directory go.
Two worktrees on the same branch each evaluate independently; a shared
headRefOid match makes both removable only if each passes every gate.

### Fetcher layer (also unit-tested)

All external facts flow through typed fetchers with an explicit result type
`ok(data) | empty | error` — an **empty** gh list (no PR) is a legitimate
"none"; an **error** (non-zero exit, malformed JSON, auth expiry, rate
limit) fails closed to keep AND emits a health metric via the existing
`logMetric` path, with a consecutive-failure counter in the log line so a
dead token cannot silently no-op the feature for weeks. Fetchers and parsing
are tested against fake `gh`/`git` harnesses (fixture binaries), including:
malformed gh JSON fails closed; squash-merge `headRefOid` comparison;
remote-reachability computation; branch→issue parsing (`fix/356-…`,
`368-javac-…`, `pr-2506-…` — a `pr-` prefix is parsed as a PR number and
resolved to the PR's state, not treated as an issue; ambiguity → keep).
Unparseable stale worktrees are an accepted residual: they stay until the
branch is parseable or removed manually, documented in OPENCODE.md.

### Landing semantics (squash-merge safety)

`git log <branch> --not --remotes` under-counts landed work after a squash
merge, so "unpushed" alone never triggers removal. Removal requires either
(a) all local commits reachable from remote refs (direct merge/push), or
(b) GitHub says the PR for this exact head branch is MERGED **and** the local
head SHA equals the PR's `headRefOid` (no extra local commits after the PR).

### Triggers and concurrency

- Evaluated only from the canonical checkout's plugin instance
  (`directory === canonicalDirectory`), avoiding worktree-local duplicate runs.
- Lockfile lives at `~/.engram/locks/worktree-cleanup-<project-route>.lock`
  (stable across checkouts, never inside any candidate directory or pool);
  it stores the holder PID **and process start time**; the
  holder refreshes the file's mtime after each candidate and unlinks the
  lock on normal completion (left in place on crash for the steal logic).
  A lock is stolen exactly when `mtimeStale AND (pidDead OR startMismatch)`:
  a live PID with a matching start time is **never** stolen regardless of
  age — if such a lock is past the expected evaluation window, the second
  evaluator logs a health metric and skips the cycle instead of stealing.
  Tests pin steal refusal for a live PID with matching start time (mtime
  past any age cap), steal refusal for a start-time mismatch with a fresh
  mtime, and steal success for a dead PID and for a stale-mtime mismatch.
- Triggers: plugin startup, `session.idle` / `worktree.updated` events
  (debounced 30 s), and a **periodic reconcile**
  (`reconcileIntervalMinutes`, default 60) — event routing of `session.idle`
  to a sibling-directory plugin instance is not documented by OpenCode, so
  correctness must not depend on it. The periodic pass also purges expired
  trash.
- Anti-storm cache: local-facts key `(branch, head SHA, dirty) →
  { decision, ghFetchedAt }`; cached decisions are reused only while the
  local facts are unchanged AND the gh facts are inside their own TTL
  (10 min), so skips decay into fresh gh queries instead of depending on an
  unobservable "gh state" key. A minimum evaluation interval (10 min)
  applies between full evaluations.
- GitHub state is queried live per evaluation via `gh` (issue state, PRs by
  head branch with `headRefOid` across all PR states so a deleted remote head
  branch is still found, open PRs referencing the issue). Fetch results use
  an explicit `ok | empty | error` type; error fails closed to keep AND
  emits a health metric with a consecutive-failure count so a dead gh token
  cannot silently no-op the feature.
- Session liveness is **event-driven** (API reality: OpenCode's plugin
  `SessionDomain` is a `Pick` without `list`/`active`, so sessions cannot be
  enumerated from a plugin). Session events (`session.created`, `session.idle`,
  `session.status`, `session.moved`) call `observeSession`, which resolves the
  session through `ctx.session.get` (`Session.Info.time.updated` is the
  recency source; `time.updated` also advances on metadata changes, which is
  conservative and acceptable) and records it in an index persisted via
  plugin storage. A session is live while its last observed status is
  `busy`/`retry` **and** its `time.updated` is inside
  `recentSessionWindowHours` (or the recency is unknown), or while
  `time.updated` alone is inside the window; matching is exact-or-descendant
  in plugin code. **Residual 1:** sessions that
  never emit an event after cleanup is enabled are untracked and do not block
  removal — the dirty/landing gates and trash recovery carry the margin.
  **Residual 2:** a genuinely long-running session whose `time.updated`
  stalls beyond the window while still busy loses liveness protection —
  low risk, since `time.updated` advances with message activity.

### Removal mechanics

- Git worktrees of the project repo: raw `git worktree remove <path>`
  (never `--force`) with cwd = canonical checkout. `ctx.worktree.remove` is
  explicitly **rejected**: it delegates to the registered
  `WorktreeDefinition` strategy (a later registration wins), whose `remove`
  may delete branches or prune sessions — the branch-preservation guarantee
  must not rest on uninspectable strategy code. A raw git subprocess does
  NOT emit `worktree.updated` (per docs/OPENCODE.md), so after each
  successful removal the evaluator calls `ctx.worktree.refresh({ projectID })`
  to reconcile OpenCode's inventory explicitly.
- Orphan non-git directories: moved to a trash directory
  (`<pool>/.engram-trash/<timestamp>-<name>`) rather than deleted, after a
  realpath containment check (`realpath(candidate)` must start with
  `realpath(pool) + path.sep`); trash is recovered by `mv` back. The
  periodic reconcile purges trash entries older than `trashRetentionDays`
  with `fs.rm` recursive **only on entries inside
  `realpath(<pool>/.engram-trash) + path.sep`** and **only while the
  evaluation lock is held**; a test pins that a symlinked trash entry
  cannot escape the pool, and a fixture where mtime and name-timestamp
  disagree purges by the name. Trash age is parsed from the `<timestamp>-`
  prefix of the entry name (stable across `mv`); unparseable names are kept
  (fail closed). A successful removal is followed by exactly one
  `ctx.worktree.refresh({ projectID })` call; a failed removal triggers
  none (test-pinned).
- Consume-time re-verification: the **full** decision gate is re-run per
  candidate immediately before its removal — the gate's fetchers re-run (not
  a single gh call); any change aborts that candidate's removal.
- Local branches always preserved (no `git branch -D` anywhere).
- Session reference matching is done **in plugin code**: enumerate all
  sessions to cursor exhaustion and compare `session.location.directory`
  with exact-or-descendant (prefix + path.sep) matching against the
  candidate, so a session living in a subdirectory of a pool entry blocks
  its trash-removal. The `session.list` `directory` filter is not relied
  on (its exact/prefix semantics are unspecified in the API types).

## Threat model (destructive path)

- **Stale GitHub state**: all removal decisions require live gh queries at
  evaluation time AND consume-time re-verification of local gates; gh failure
  fails closed to keep. Residual: GitHub state could change between query and
  removal (e.g. issue reopened) — accepted residual, window is seconds, and
  the branch is always preserved so recovery is `git worktree add` on the
  branch.
- **Two hooks race**: single-evaluator rule + O_EXCL lockfile; `git worktree
  remove` is idempotent-safe if the losing racer already removed it.
- **Merely paused session**: OpenCode sessions are never deleted, so
  "session end" is not a signal. The plugin's session domain exposes no
  enumeration API (`SessionDomain` is a `Pick` without `list`/`active`), so
  liveness is event-driven: session events resolve the session through
  `ctx.session.get` into a persisted index; a session blocks removal while
  its last observed status is `busy`/`retry` or its `time.updated` is within
  `recentSessionWindowHours`, matched exactly-or-as-subdirectory. **Residual
  1:** a session that never emits an event after cleanup is enabled is
  untracked and does not block removal; the dirty/landing gates and
  trash recovery carry the margin. **Residual 2:** a detached OpenChamber
  session with a scheduled future prompt that has been idle longer than the
  window is not detectable from the plugin; if its issue is closed and its
  PR merged, its worktree may be trashed and the next scheduled run fails.
  Mitigations: trash-then-recover (`mv` back), `recentSessionWindowHours`
  raised on deployments that use long-interval scheduled tasks, and the
  residuals are documented in OPENCODE.md. A test pins the current behavior
  (old inactive session does not block).
- **Cross-project-route siblings**: same-repo worktrees belonging to another
  project route are invisible to this project's `ctx.worktree.list`; they
  fall to keep. Each pool-sharing project needs its own `worktreeCleanup`
  entry to clean its own stale trees.
- **Open PR under a different head name**: two gates — PRs listed by this
  head branch, and open PRs whose title/body reference the issue number.
  Ambiguity fails closed.

## Test matrix (worktree-cleanup.test.ts, bun)

Fixture-driven, covering the audit's stale categories plus safety gates:
remove (merged PR + head sha match), remove (squash-merge "unpushed"
ancestry), remove (merged PR with remote head branch deleted), remove
(closed PR, pushed), remove (superseded attempt, pushed), remove-directory
(orphan shell, realpath containment), remove-directory (foreign clone,
gated), keep (canonical, open issue, dirty including `.zvec-grep/` fixture
that must NOT count, locked worktree, extra commits after merge, running or
recent session, detached HEAD, gh error, gh malformed JSON, empty gh PR
list treated as "none" not error, open cross-head PR, open issue-refs PR,
unknown/unparseable branch, `pr-2506-…` prefix parsed as PR not issue, bare
repo, orphan outside pool, lock steal refused for live PID with matching
start time past any age cap, lock stolen for dead PID and for start-time
mismatch). New
machinery: a live tracked session (status `busy`) blocks removal and the
persisted index survives a restart (event-driven liveness — the plugin
session domain has no enumeration API); a tracked session in a **subdirectory**
of a pool entry blocks its trash-removal; an untracked session does not block
(pinned residual); `.engram-trash` never re-trashed;
trash purge respects `trashRetentionDays`, runs only under lock, and a
symlinked trash entry cannot escape the pool.
Fetcher parsing tests (issue-number parser edge cases, headRefOid
comparison, remote reachability) run against fixture `gh`/`git` binaries.

## Docs

`docs/OPENCODE.md` gains a "Stale worktree cleanup" section; the plugin
README is updated.
