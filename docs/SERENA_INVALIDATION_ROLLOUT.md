# Serena per-workspace invalidation — rollout and verification

Companion to `docs/SERENA_PER_WORKSPACE_INVALIDATION.md` (issue #204).
Deployment-specific paths, tokens, plists, and service labels stay outside this
repository; this is the ordered procedure and the pass/fail checks.

> **Status after #289:** the Rust supervisor is the canonical topology. This
> document remains the hook-relink and typed-error verification procedure; the
> Python multiplex commands in sections 2, 5, and 6 are **rollback-only** after
> `docs/SERENA_MULTIPLEX_CUTOVER.md` executes. A fresh install configures
> `[instances.*.backends.serena]` with the supervisor form and does not start
> the Python multiplex or a standalone liveness watchdog.

## 1. Preconditions

- Target a Serena main / 2.2.0 build, not 2.1.0: the SIGTERM symbol-cache
  preservation and stdin-failure hang fixes are unreleased. The shared-daemon
  launch must **not** pass `--project` (2.1.0 hides `activate_project` in
  single-project mode); the Python per-workspace supervisor must pass `--project {workspace}` (the Rust registry may omit it because the adapter activates).
- Engram talks to Serena only over MCP/HTTP as a separate process. Never import
  Serena in-process (Apache-2.0 process boundary).
- The deployed Serena build exposes `restart_language_server` in the context
  used by the multiplex. Startup fails closed if it does not.
- Request-level liveness is owned by the Rust supervisor (#288) in the final
  topology: every spawn/reuse runs a bounded MCP `initialize`, and a
  hung-but-listening child is killed and replaced. A standalone
  `serena_liveness` watchdog is rollback-only and must not be installed on a
  fresh host.
- A dedicated invalidation token file exists with `0600` permissions.
- The spool directory and `<spool>/.state` are writable by both the git hooks
  and the multiplex user.
- You have at least two family worktrees (A = mutating, B = observer).

## 1.1 Canary note (2026-11-21)

A two-worktree canary on the kubernaut family showed that a **cold**
per-workspace Serena process does not answer the first `find_symbol` within
180 s (gopls still indexing), and one process held ~340 MB RSS before its gopls
child. Typed `workspace_flushing` responses behaved correctly, but the
process-per-workspace cold start is not interactive for dynamic review
worktrees.

Before enabling the supervisor broadly, choose one:

- keep the warm shared daemon and enable `restart_language_server` in
  `included_optional_tools` (process stays warm; restart is per active LSP);
- pre-warm and pin per-workspace processes for the small canonical repo set,
  with a low max-process cap; or
- accept first-use latency and keep the typed retry loop for worktrees.

A second canary with a warm shared Serena main, `restart_language_server`
enabled via a temporary `SERENA_HOME`, measured: first A query 131 s, B got a
typed 503 then 245 s, steady B ~59 s, A after invalidation 170 s; one shared
Serena held ~377 MB. Typed responses were correct, but the shared process
cannot serve two workspaces concurrently without multi-minute activation, so
AC1 is not met by this topology under concurrent use.

The epoch fence and typed contracts are independent of this topology choice.

## 2. Rollback-only: deploy the Python multiplex (shadow)

> **Do not run this for the final Rust topology.** This procedure restores the
> Python multiplex during the documented rollback window. A fresh install uses
> the Rust supervisor in `docs/SERENA_MULTIPLEX_CUTOVER.md` instead.

Start the legacy multiplex with per-workspace endpoints and a readiness probe:

```text
--allowed-root <canonical-root>            # repeat per family root
--workspace-upstream <worktree>=<url>      # or --workspace-serena-command
--workspace-barrier-dir <spool>/.barrier
--invalidation-token-file <token-file>
--invalidation-spool-dir <spool>
--require-workspace warn
--lsp-readiness-symbol <stable symbol>     # or --lsp-readiness-file
```

`warn` logs `would_reject_unbound` for unbound clients and forwards them
legacy-style. Bound calls already use the epoch fence, so `warn` is **client
migration insurance, not a freshness requirement**.

Shadow is optional. Skip it (or use a short canary) when you have verified that
every Serena mount sends `?workspace=` and handles the typed errors. Going
straight to `enforce` only risks breaking unbound legacy clients; it does not
weaken the fence for bound workspaces. If you do run shadow, gate on zero new
`would_reject_unbound` entries in the client inventory.

## 3. Relink hooks

Generate with `HOOK_VARIANT=invalidate`:

```bash
./git-hooks/generate-hooks.sh <family>.vars <staging-dir>
```

Inspect the rendered scripts, then relink `post-checkout`, `post-merge`,
`post-rewrite`, and `reference-transaction` in each family worktree. Keep the
legacy restart scripts for one release. The old restart invocation must no
longer run on git operations.

## 4. Verification (four acceptance criteria)

1. **Cross-workspace continuity.** While committing repeatedly in worktree A,
   query symbols in B. Pass: every B response is 200; no ReadTimeout, no
   generic 503.
2. **Typed busy response.** Query A during its invalidation. Pass: either a
   fresh 200 or `503` with `X-Engram-Error: workspace_flushing`,
   `Retry-After`, and JSON-RPC `-32002`; a retry then succeeds.
3. **No silent staleness.** Change a symbol in A, commit, query A. Pass: only
   the new symbol is returned; the old symbol is gone.
4. **Hook retired.** Commit in any family worktree. Pass: the Serena launchd/
   systemd PID is unchanged across the burst; no forced restart log line.

Also check:
- `workspace_auth_timeout` (503, retry) instead of a 403 for a valid linked
  worktree under load.
- A hung-but-listening Serena is recycled after the liveness probe timeout.
- `/admin/recover` with a held git lock is refused unless `force` is set.

## 5. Rollback-only: enforce

> **Rollback path only.** The Rust supervisor does not use this flag.

Flip `--require-workspace enforce`. Verify criteria 1–4 again. Then remove the
legacy restart scripts from the deployment after one release.

## 6. Rollback (Python multiplex window only)

- Relink the previously generated restart-variant hooks.
- Restart the multiplex with
  `--upstream-url http://127.0.0.1:8892/mcp --allow-shared-invalidation` only
  if emergency migration is required (this mode does not claim criterion 1).
- Drain or archive the spool and reset workspace state/epochs so stale
  `git_active` state does not leak into the legacy path.

## 7. Known residuals

- `reset --hard` / `cherry-pick` / `revert` can hold the exclusive barrier
  until `max-hold` (60 s); writes receive typed flushing and self-heal.
- A missing `serena_barrier.py` fails open; HEAD/fingerprint drift rechecks
  remain the fence.
- File-level `git checkout -- <file>` and uncommitted edits are outside the
  epoch probe; they rely on Serena's file watching or the optional watcher.
