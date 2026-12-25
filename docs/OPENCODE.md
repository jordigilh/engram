# OpenCode and OpenChamber Integration

Engram integrates with OpenCode and OpenChamber through one MCP entry. The
OpenCode plugin supplies project-aware recall, compaction context, and
MCP-over-CLI guidance. The gateway owns Hindsight, zvec-grep, Serena, and
optional project-specific backends.

The recommended setup is **hybrid**:

- Keep one explicit `mcp.servers.engram` entry for the exact registered
  gateway route.
- Load the global Engram plugin for behavioral hooks and identity-aware
  methodology.
- The plugin adds its generated route only when no explicit
  `mcp.servers.engram` entry exists; it never overwrites an explicit route.

## Configuration

> **OpenCode V2:** V2 does not run V1 plugin implementations. Engram uses the
> V2 `Plugin.define` API to register MCP configuration, session hooks, tool
> hooks, and its event subscription. Production loads the immutable GitHub
> Release artifact shown below. A checkout path is reserved for the explicit development
> override documented in [Plugin distribution](#plugin-distribution).

Load the plugin globally from `opencode.jsonc` or configure it per repository.
The global configuration is preferred when OpenCode and OpenChamber share one
host. Native V2 form:

Remove the old singular `plugin` tuple that points at a checkout. The
production entry belongs in the native plural `plugins` array and must use the
same exact version in the artifact path and `pluginArtifact` guard.

Keep the deployment-specific gateway, repository, branch, and worktree policy
in `~/.engram/opencode.json`; the inline `options` object below is useful for a
temporary override or an isolated test.

```json
{
  "plugins": [
    {
      "package": "/path/to/.engram/opencode-plugins/engram-opencode-plugin-0.1.3",
      "options": {
        "pluginArtifact": {
          "package": "engram-opencode-plugin",
          "version": "0.1.3",
          "source": "github-release"
        },
        "repositories": {
          "directories": {
            "<workspace-directory>": {
              "project": "<project-route>",
              "family": "<shared-family>"
            }
          },
          "remotes": {
            "https://github.com/<org>/<repo>": {
              "project": "<project-route>",
              "family": "<shared-family>"
            }
          }
        }
      }
    }
  ],
  "mcp": {
    "servers": {
      "engram": {
        "type": "remote",
        "url": "http://127.0.0.1:8898/mcp/<project-route>",
        "oauth": false,
        "disabled": false
      }
    }
  }
}
```

`oauth: false` is required: V2 attempts OAuth discovery on remote servers by
default, and the gateway is a plain-LAN endpoint with no OAuth issuer. The
plugin's generated fallback entry sets this automatically when
`~/.engram/opencode.json` provides `gatewayUrl`; without that deployment value,
the plugin keeps its behavioral hooks but does not invent an MCP endpoint. An
explicit config entry must include `oauth: false`.

Point the entry at the client-facing gateway: `127.0.0.1:8898` on a native
install (`engram-mcp`). The two-gateway `:8896` container front door was part of
the retired runtime image and has no supported build or deployment path. A
session whose `engram` entry targets a port with no listener does not surface a
connection error a person can act on: the client drops the whole `engram` tool
namespace, and recall, retain, symbol and zvec tools simply disappear.

For a standalone repository whose directory name matches a registered gateway
route, the release artifact can be used with zero repository mappings. Keep the
explicit gateway entry when the route is an alias, the checkout is an umbrella
directory, or the route differs from the directory name:

```json
{
  "plugins": ["/path/to/.engram/opencode-plugins/engram-opencode-plugin-0.1.3"],
  "mcp": {
    "servers": {
      "engram": {
        "type": "remote",
        "url": "http://127.0.0.1:8898/mcp/<project-route>",
        "oauth": false,
        "disabled": false
      }
    }
  }
}
```

The global plugin does not generate an MCP route for an unconfigured non-Git
root such as a home or chat directory. Add a `repositories.directories` mapping
when a non-Git workspace is intentionally an Engram project; this prevents
ordinary OpenChamber storage roots from becoming guaranteed gateway 404s.

The direct `mcp.servers.engram` entry is the route authority. The plugin's
generated entry is only a fallback:

```json
{
  "mcp": {
    "servers": {
      "engram": {
        "type": "remote",
        "url": "http://127.0.0.1:8898/mcp/<project-route>",
        "oauth": false,
        "disabled": false
      }
    }
  }
}
```

### Active checkout and worktree routing

At setup time, the plugin adds an encoded `workspace` query parameter containing
the active checkout's absolute path to both generated and explicit Engram URLs.
The URL path remains the canonical `project` route: a linked worktree's
temporary directory name does not create a new repository route. The active
branch is still used for an explicitly configured release route.

The gateway treats `workspace` as transport context only and forwards it to the
Serena backend. The Rust Serena supervisor binds the value to the MCP session,
authorizes it against `allowed_roots`, and activates that absolute path while
holding the existing serialization lock. When a client supplies an
`Mcp-Session-Id`, reusing that session with a different workspace returns
`409`; the default stateless gateway does not require or echo a session header,
so a headerless call is authorized per request. An unallowlisted or
non-existent workspace returns `403`. Clients that omit the parameter retain
the existing fixed-project behavior.

Workspace-aware Serena routes must use an HTTP backend: either the Rust
supervisor form (`[instances.*.backends.serena]` with `command`/`args` and
`allowed_roots`) or the documented rollback `url` relay to a Python multiplex.
A stdio Serena process started with `--project` is fixed to one checkout and
must declare `workspace_routing = false`; use it only with clients that omit
the workspace context. The gateway rejects a stdio Serena configuration that
claims `workspace_routing = true` and still fails closed if an unsupported
workspace request reaches a fixed stdio backend.

The OpenCode plugin sends workspace context by default. Set
`workspaceRouting: false` in the plugin options only when the selected gateway
route is backed by a fixed-workspace stdio Serena process; that mode cannot
follow linked worktrees.

Serena deployment configuration must list one `allowed_roots` entry for each
canonical checkout (or pass one repeatable `--allowed-root` to the rollback
multiplex). Exact configured roots and registered linked Git worktrees
are accepted; arbitrary descendants, unrelated repositories, and forged Git
metadata are rejected. Keep these roots aligned with the paths used by the
OpenCode server.

The optional `prewarm_roots` allowlist narrows which of those roots receive a
startup prewarm instance (an empty list disables startup workspace prewarm);
it never changes authorization — `allowed_roots` still gates every `?workspace`
request and excluded roots spawn on demand. This is separate from zvec
routing: zvec workspace-read tools
continue to use their explicit `root` argument and the existing exact-root /
registered-worktree authorization, so sibling-repository queries do not change
Serena's active workspace.

Users do not register Hindsight, zvec-grep, or Serena separately. Do not add a
second gateway entry through OpenChamber's Settings -> MCP; OpenChamber should
use the OpenCode server's resolved configuration.

## Plugin distribution

Production must use an exact, checksummed GitHub Release artifact, never a path
into a mutable developer checkout. The tracked template at
[`deploy/opencode-plugin.production.jsonc`](../deploy/opencode-plugin.production.jsonc)
contains the minimal production entry. Replace its placeholder path with the
absolute path printed by the installer.

The `pluginArtifact` option is a startup guard. When present, Engram checks the
loaded package name, exact version, optional source revision, and source type.
Production should require `source: "github-release"`; a checkout loaded accidentally by a
long-lived OpenCode/OpenChamber process then fails closed instead of silently
running developer code. Every startup reports a line like:

```text
[engram-plugin] package=engram-opencode-plugin version=0.1.3 revision=<git-sha> source=github-release
```

The revision is embedded by the artifact build. It identifies the source commit
that produced the release bundle even when the developer checkout has moved on.

The deployment-local engram-first guard is documented separately under
[Engram-first guard](#engram-first-guard-deployment-local).

### Publish, update, and rollback

The release workflow runs on tags named `opencode-plugin-v<version>` after
checking that the tag matches `opencode-plugin/package.json`. It creates a
GitHub Release containing the bundle and a SHA-256 sidecar:

```bash
git tag opencode-plugin-v0.1.3 <release-commit>
git push origin opencode-plugin-v0.1.3
```

Protect the `opencode-plugin-v*` tag pattern with a GitHub repository ruleset:
allow intended tag creation, but deny tag updates and deletions. This prevents
an already-published release tag from moving to a different commit.

Install and verify an artifact on the host with:

```bash
scripts/install-opencode-plugin 0.1.3
```

The installer downloads the versioned GitHub Release asset, verifies its
`.sha256` sidecar before extraction, and installs it under an immutable version
directory. Point the production `plugins` entry at that directory and set
`pluginArtifact.version` together. Verify the startup line contains the
expected version, revision, and `source=github-release`. Reconnect the Engram
MCP entry or reload the OpenCode session
after the restart; existing process-bound sessions do not automatically adopt a
new plugin.

To roll back, run the installer for the previous known-good release and restore
the previous immutable path and matching `pluginArtifact.version`, then restart
OpenCode/OpenChamber. Release assets are immutable; publish a new version for
every change.

### Explicit local development override

Local plugin development is intentionally separate from production. From this
checkout, run:

```bash
scripts/opencode-plugin-dev
```

The wrapper sets `OPENCODE_CONFIG` to
[`deploy/opencode-plugin.local.jsonc`](../deploy/opencode-plugin.local.jsonc),
disables the production plugin id, and loads `opencode-plugin/index.ts`. It
expects `source=local-checkout` and `revision=development`, so using it is an
explicit, visible opt-in. Do not change the production package entry to a
checkout path to test a change.

Build and test the package without publishing it with:

```bash
cd opencode-plugin
bun install --frozen-lockfile
bun run build
bun test ./
```

The release build is compiled to `dist/` with the current git revision and is
bundled into the GitHub Release artifact; `dist/` and `release/` are ignored by
Git.

### Configured worktree indexes

The plugin reads deployment-local policy from `~/.engram/opencode.json`. No
project receives automatic indexing implicitly; list each route explicitly:

```json
{
    "worktreeIndex": {
      "projects": ["<project-route>"],
      "mcpUrl": "http://127.0.0.1:7999/mcp",
      "embedding": "local/potion-code-16m-v2",
      "allowedRoots": ["/absolute/path/to/authorized-checkout"],
      "familyRoots": {
        "<shared-family>": ["/absolute/path/to/family-checkout"]
      },
      "aggregateRoots": ["/absolute/path/to/authorized/worktree-pool"],
      "gateSessions": true
  }
}
```

For every configured route, the plugin watches OpenCode's
`worktree.updated` events and calls the loopback zvec-grep MCP endpoint's
`zvec_grep_index` tool for each sibling worktree whose committed tree or dirty
content digest differs from its recorded provenance, or whose provenance is
missing. It also reconciles the worktree inventory when the plugin
starts, so a worktree created while the event stream was disconnected is not
missed.
The canonical checkout is left unchanged. The plugin talks to the loopback
native zvec-grep daemon (`io.vectorize.zvec-grep-native`, `zg` on
`127.0.0.1:7999`) and writes each sibling's `.zvec-grep` index in place. The
native daemon runs the embedding model and indexes the authorized host paths
directly; there is no container runtime, bind mount, workspace-root mount
allowlist, or container image on this path.

The default management endpoint is `http://127.0.0.1:7999/mcp`; set
`worktreeIndex.mcpUrl` or `ZVEC_GREP_MCP_URL` when the native daemon uses another
loopback address. The daemon must run the `full` MCP toolset because the `agent`
toolset intentionally omits index lifecycle operations. The plugin serializes work
per root and queues independent roots, so separate OpenCode sessions do not
contend on one index.

For configured routes, every zvec workspace-read tool also performs a
synchronous readiness check for its requested absolute `root` immediately
before the MCP call. The root must be the canonical checkout, a worktree
returned by OpenCode's project inventory, an exact path in
`worktreeIndex.allowedRoots`/`familyRoots`, or a registered top-level Git
worktree of one of those configured roots. The active root is resolved from the
executing session for every readiness check; no ephemeral OpenChamber path is
written to configuration. The native gateway applies the same boundary and
also accepts registered linked Git worktrees of its configured
`source_roots`/`allowed_roots`; neither layer accepts arbitrary descendants,
forged Git metadata, or unrelated repositories. Non-Git aggregate roots must
additionally be listed in `aggregateRoots`; arbitrary paths, symlink escapes,
unallowlisted bare repositories, and unconfigured OpenChamber storage
directories fail closed. The explicit index tool is not intercepted; routes
without `worktreeIndex` configuration remain unchanged.

For a shared repository family, `worktreeIndex.familyRoots` is the default
deployment policy: every route whose resolved `family` matches the key inherits
the configured sibling checkout roots and their registered linked worktrees.
`allowedRoots` remains available for global or one-off roots. The active
checkout is authorized dynamically from the session when it belongs to the
current project; family roots also authorize their registered linked worktrees,
so ephemeral OpenChamber paths do not need to be listed individually. Use
`aggregateRoots` only for explicitly managed non-Git aggregate indexes. This is
separate from Serena's project mount: a route such as `/mcp/<project>` stays
pinned to that project, so cross-repository reads should use root-scoped Engram
code search rather than attempting `activate_project(<other-project>)` on that
mount.

`familyRoots` controls the OpenCode plugin's preflight gate. The gateway's
independent backend root policy must also expose the same canonical roots when
the deployment uses a gateway adapter with its own
`allowed_roots`/`source_roots` allowlist; registered linked Git worktrees of
those roots are covered automatically.

The managed zvec search route defaults `freshness` to `wait_for_fresh` and
`autoUpdate` to `true` **only when the caller omits them**; explicit
`freshness`/`autoUpdate` values are forwarded unchanged (#339). A search
therefore refreshes only its requested workspace and waits for the pending
index work to finish before returning results; Engram does not keep every
managed repository continuously fresh. An explicit `freshness: "eventual"`
defaults `autoUpdate` to `false`, the pair that serves the current index
without scheduling more refresh work. Unsupported explicit values are
forwarded and rejected by zvec instead of being silently replaced, so a typo
such as `freshness:"fresh"` fails fast.

If that managed freshness wait expires while the index refresh is busy, the
gateway prepends an actionable retryable note
(`error[ENGRAM.MANAGED_FRESHNESS.TIMEOUT]`) and keeps the upstream zvec error
as evidence (#340). Callers that need to serve the current index by choice use
`freshness: "eventual"` **and** `autoUpdate: false`; the gateway already
defaults `autoUpdate` to `false` for an explicit `eventual`, and naming both is
unambiguous. Direct zvec-grep clients that bypass the Engram gateway default
`autoUpdate` to `true`, so they need the pair.

The background inventory pass leaves the canonical checkout unchanged; a
gated session may initialize or refresh its current root synchronously when
that root is the canonical checkout.

When `gateSessions` is explicitly true, the plugin also installs a V2
prompt-admission gate. The first prompt for each session waits for the `engram`
MCP server to report `connected`, then waits for the native zvec-grep daemon's
`zvec_grep_index` operation and the provenance sidecar to finish for the
current checkout. A failed MCP connection or index operation rejects prompt
admission with an actionable error instead of allowing the agent to work
against an unindexed tree. Concurrent prompts share the same readiness
operation. This is intentionally a prompt hook rather than a model-context
hook: the prompt is not admitted until the prerequisite is complete.

Session gating is opt-in. Listing a route in `projects` continues to enable
background worktree indexing, but does not make an optional Engram or zvec-grep
failure block model requests.

ZG's manifest does not record Git branch, commit, or dirty-worktree provenance.
After a successful setup, the plugin therefore writes an Engram-owned
`.zvec-grep/engram-git-provenance.json` sidecar recording the branch, the commit,
the dirty state, `HEAD^{tree}` when Git reports one, and a content digest when
the checkout is dirty.

A clean checkout is compared by `HEAD^{tree}`: a rebase, amended message, or
branch switch that leaves the tree untouched indexes nothing. A dirty checkout is
compared by both the committed tree and a digest of staged/unstaged tracked
changes plus non-ignored untracked entries. The digest excludes `.zvec-grep`,
hashes workspace-internal symlinks by target (an ancestor resolving outside the
workspace is rejected), and fingerprints non-regular, oversized, or unreadable
entries by safe metadata, so indexing cannot invalidate itself or block on a
FIFO. If Git cannot enumerate the checkout the digest is unproven: the background
falls back to the committed identity, while a gated request rejects. A sidecar
written before digests existed costs one delta pass and then compares digests. A
sidecar that is present but unreadable - truncated, copied in from another root,
written by a version this build does not know, or still marked unverified -
cannot be trusted as freshness evidence, so that workspace is rebuilt.

A checkout whose content moves during a build gets a bounded number of follow-up
rebuilds. The index is published before the sidecar is marked unverified, so the
restart guarantee begins only after that marker is written: a crash in the
interval after publication and before the marker, followed by the checkout
returning to its prior revision, can leave the old sidecar accepted as fresh.
Once marked, a restart before the follow-up finishes still rebuilds, and the
recovery obligation survives a failed follow-up. After the bound the root is
latched until two consecutive observations agree, so a checkout that moves on
every event does not re-index at event cadence. A checkout whose Git revision
cannot be read at all (an empty repository) is latched after one pass and
recovers as soon as Git reports a revision; a Git root listed in
`aggregateRoots` is the exception, because its own manifest is its readiness
contract. Readiness has a finite retry budget and provenance persistence failures
reject the gate instead of retrying forever.

There is no host dictionary or container image on this path. The native `zg`
binary resolves its own `libzvec_c_api.dylib` and Jieba dictionaries from its
install prefix and indexes the authorized workspaces directly. Install and verify
the native daemon with:

```sh
engram-zvec-grep-native install --restart
engram-zvec-grep-native verify
zg --server status --check-ready
```

Persistent endpoint and root-allowlist configuration belongs under the deployment
supervisor and `~/.engram/`.

### Migration from the retired container agent

Hosts that still run the old containerized pair must remove it before starting
the native daemon: both bind `127.0.0.1:7999`, and leaving the container agent
loaded makes the native job fail with `Address already in use`. One-time
migration:

```sh
launchctl bootout "gui/$(id -u)/io.vectorize.zvec-grep" 2>/dev/null || true
rm -f "$HOME/Library/LaunchAgents/io.vectorize.zvec-grep.plist"
engram-zvec-grep-native install --restart
engram-zvec-grep-native verify
```

`scripts/run-zvec-grep-container.sh` and `launchd/io.vectorize.zvec-grep.plist`
no longer exist in the repository. The retired agent, its containers, and its
published port are not part of the current topology. Image pull/health/rollback
is not used on this path: the native daemon is installed and verified by the
commands above.

```jsonc
{
  "plugins": [{
    "package": "/path/to/.engram/opencode-plugins/engram-opencode-plugin-0.1.3",
    "options": {
      "worktreeIndex": {
        "projects": ["<project-route>"],
        "mcpUrl": "http://127.0.0.1:7999/mcp",
        "embedding": "local/potion-code-16m-v2"
      }
    }
  }]
}
```

OpenChamber-created worktrees are covered when OpenChamber delegates worktree
operations to the OpenCode server. A client that creates Git worktrees outside
OpenCode's worktree API does not emit this event; the next session prompt still
performs the synchronous current-root readiness check, but an external
Git-level hook is needed if indexing must begin before a session exists.

### Stale worktree cleanup (#356)

Sessions whose issue closed and whose PR merged leave their worktrees in the
OpenCode pool, where the Serena supervisor keeps serving idle instances that
compete with live sessions for the process budget. The plugin ships a
lifecycle evaluator for this; the plan of record is
`docs/plans/356-worktree-cleanup.md`. It is **opt-in per project route and
report-only by default**:

```json
{
  "worktreeCleanup": {
    "projects": ["<project-route>"],
    "apply": false,
    "poolDirectories": ["/absolute/path/to/worktree-pool"],
    "removeForeignRepositories": false,
    "recentSessionWindowHours": 48,
    "reconcileIntervalMinutes": 60,
    "trashRetentionDays": 14
  }
}
```

With `apply` false (the default) the evaluator only logs what it would
remove; `apply: true` is the explicit flag that enables removal. Listing the
route in `projects` opts the route in; `enabled: true` is a deployment-wide
escape hatch matching the `worktreeIndex` precedent. Only the
canonical checkout's plugin instance evaluates, guarded by a lock directory
beside `~/.engram/locks/worktree-cleanup-<hash>.lock` (the legacy single
file is kept as a tombstone while held, so deployments running any build
that derives the same `worktree-cleanup-<hash>.lock` path still back off;
unreleased dev revisions that derived a different filename do not
coordinate with each other — run one revision per repository): each
holder owns an entry named for its PID, process start hash,
and an instance nonce under `worktree-cleanup-<hash>.d/`, and a contender
sweeps an entry only when its holder is provably dead or PID-reused — a
live or paused holder's entry is never touched. Mixed-version scope: the
tombstone coordinates fully with pre-generations builds that use the same
filename (`worktree-cleanup-<hash>.lock`), and the current build also
DEFERS to a live holder of the earlier intermediate filename form
(`<sanitized-anchor>-<hash>.lock`, PR revision 49df4b9) by probing it
before every acquire and capture-sweeping only provably stale ones. The
reverse direction is impossible to fix from the new build (an old build
cannot see the new filename), but no such build has ever shipped — the
cleanup module first appears in this PR — so the old form can exist only
in hand-built deployments of intermediate PR revisions; operators running
one must stop it before deploying the new build. Evaluations trigger on startup, on
`session.idle`/`worktree.updated` events (debounced), and on a periodic
reconcile, so correctness never depends on cross-directory event routing.

A worktree is removed only when every gate passes: GitHub reports the
branch's issue CLOSED and its PR MERGED/CLOSED (queried live via `gh`, with
squash-merge-safe landing semantics — a merged PR whose `headRefOid` equals
the local head counts as landed even when commit ancestry does not), the
worktree is clean (`.zvec-grep`/`.serena` excluded), no live session
references it, it is not locked, and no open PR references the issue. Removal
policy for dirt is deliberate: `--force` is never used; ignored files (e.g.
`node_modules/`, build outputs) do not block `git worktree remove` (probe-
verified on git 2.x) and are not dirt; plugin-owned caches are the only
thing the remover deletes; any other dirt (untracked or tracked, including
renames) keeps the worktree. Bare repositories inside a pool directory are
detected and kept. Session
liveness is event-driven because OpenCode's plugin session domain exposes no
enumeration API: session events resolve the session into a persisted index,
and a session blocks removal while it is running (`busy`/`retry`, and its
last update still inside `recentSessionWindowHours` — a stale busy marker
from a missed terminal event cannot block forever) or active within
`recentSessionWindowHours`, matched exactly-or-as-subdirectory.
Sessions that never emit an event after cleanup is enabled are untracked and
rely on the dirty/landing gates for protection. Any unknown — unparseable
branch, gh failure, unreachable commits — keeps the candidate (fail closed),
and gh failures emit a health metric so a dead token cannot silently disable
cleanup. Removal is raw `git worktree remove` (never `--force`; OpenCode's
own `ctx.worktree.remove` is rejected because it delegates to a registered
strategy), followed by `ctx.worktree.refresh`. Local branches are always
preserved.

`poolDirectories` extend the audit to orphan pool entries: non-git shells
are moved to `<pool>/.engram-trash/<timestamp>-<name>` (never deleted in
place; recovered by `mv`), and foreign-repository clones are report-only
unless `removeForeignRepositories` is true. The periodic pass purges trash
older than `trashRetentionDays` by the name timestamp; the trash directory
itself is never re-trashed and symlinked entries cannot escape the pool.
Purging, like removal, happens only in `apply` mode.

Every plugin instance observes session events into the persisted liveness
index; only the canonical checkout's instance evaluates (its identity is
proven from `project.canonical`, so a non-canonical session can never
become the evaluator).

Residuals: sessions that never emit an event after cleanup is enabled are
untracked and do not block removal — the dirty/landing gates and trash
recovery carry the margin. A detached OpenChamber session with a scheduled
future prompt that has been idle longer than
`recentSessionWindowHours` is not detectable from the plugin; its worktree
may be trashed (recoverable) — raise the window on deployments that use
long-interval scheduled tasks. Branches that
reference no issue or PR number (for example `t6-qualified-name-resolution`),
and date- or version-shaped leading numbers (for example
`2026-12-22-release`, `20260122-hotfix`), are never removed automatically.
A branch that maps to a different gateway route is only cleaned when that
route also opts in (cross-route protection). Same-repo worktrees belonging
to a different project route are invisible to this project's inventory;
each pool-sharing project needs its own `worktreeCleanup` entry. On hosts
without a `ps` that reports process start times (non-POSIX Windows), a
PID-reused lock holder is never stolen from — the skip is logged until the
reusing process exits.

## Project Identity

`project` is the exact gateway route and must match a registered project. The
gateway registry intentionally preserves different backend sets per project.
For example, one project may have docs and code backends while another also
has issues or Serena; the route's configured backend set is authoritative.

`family` identifies the shared docs/issues family. The gateway owns the actual
bank mapping; it is not used to construct direct backend URLs in the plugin.

Repository mappings are resolved in this order:

1. Explicit `project`, `family`, or `branchRoutes` plugin options.
2. A matching `directories` entry.
3. A matching normalized Git remote in `remotes`.
4. The checkout directory name and its base name.

SSH remotes and `.git` suffixes are normalized before matching. Use a
directory mapping for a non-Git workspace containing multiple repositories.

Release-line routes must be explicitly registered. Configure exact branch
routes when one checkout switches between release lines:

```json
{
  "plugins": [{
      "package": "/path/to/.engram/opencode-plugins/engram-opencode-plugin-0.1.3",
      "options": {
        "family": "<shared-family>",
        "branchRoutes": {
          "main": "<project-route>",
          "release/vX.Y": "<project-route>-vX.Y"
        }
      }
  }]
}
```

For a project with no separate release route, omit `branchRoutes`; the exact
directory-name route is used for every branch. Projects that publish separate
release routes should list those routes explicitly.

Without `branchRoutes`, the plugin deliberately keeps the exact directory-name
route and never invents a route the gateway may not expose. Codex users can use
`scripts/engram-codex`, which applies the equivalent route as a per-invocation
`-c` override. Set `ENGRAM_CODEX_BRANCH_ROUTES` to a comma-separated mapping
such as `main=project,release/vX.Y=project-vX.Y`; see [Runtime Image](RUNTIME_IMAGE.md).

## Gateway

The client-facing gateway is the native `engram-mcp` service on
`127.0.0.1:8898`. Per-project
`mcp.servers.engram` entries point there.

### MCP protocol revisions

The gateway is dual-era:

- **Modern `2026-07-28`** uses per-request metadata. Every request carries
  `params._meta["io.modelcontextprotocol/protocolVersion"]` and
  `io.modelcontextprotocol/clientCapabilities`, plus the
  `MCP-Protocol-Version`, `Mcp-Method` and (for `tools/call`) `Mcp-Name`
  headers. Modern requests are stateless: the gateway does not require, mint,
  or echo `Mcp-Session-Id`. `server/discover` advertises only the modern
  revision (`supportedVersions: ["2026-07-28"]`) with the server identity and
  capabilities. Cacheable results (`server/discover`, `tools/list`) carry
  `ttlMs: 0` and `cacheScope: "private"`; Engram invalidates through its
  freshness metadata instead of a positive TTL.
- **Legacy handshake** clients offer `2025-11-25`; Engram responds
  `2024-11-05` and keeps the session path unchanged. After `initialize`, the
  client sends `MCP-Protocol-Version: 2024-11-05` on later requests with no
  body `_meta`. The body `_meta` envelope, not the header alone, selects the
  modern path, so those legacy requests stay on the handshake contract.
- **Errors.** Unsupported modern versions return `-32022` with the supported
  list. A supported version header with no body `_meta`, or another missing
  required `_meta` field, returns `-32602`; malformed standard headers,
  disagreeing duplicate values, and header/body disagreements return `-32020`;
  malformed envelopes
  use `-32600`/`-32700`; unknown modern methods return HTTP 404 with `-32601`
  (`ping` is not a 2026-07-28 method). Modern typed backend failures use
  `-32602`/`-32603`; the legacy `-32002` code is never emitted on the modern
  path. An unknown tool is `-32602` on the modern path and remains an
  `isError` tool result for legacy clients.
- **Not advertised / out of scope.** Change subscriptions
  (`subscriptions/listen` and `listChanged`), the tasks/skills/apps
  extensions, MRTR input (`input_required`), and relay-adapter upstream
  negotiation are not part of this gateway revision. Workspace session
  binding and its `409` are legacy-only; modern requests authorize each
  `?workspace` independently.
- **Trust boundary.** The modern path is stateless and does not create
  sessions, so the legacy per-project session cap and in-flight cancellation
  registry do not apply. There is no per-project concurrency cap on modern
  `tools/call`; keep the listener on loopback (or behind an authenticated
  reverse proxy) as before.
- **Verification.** `rust/scripts/probe_engram_mcp_pool.mjs` drives the
  installed OpenChamber SDK (`versionNegotiation: auto`) against a running
  gateway and asserts `era=modern`, `2026-07-28`, and a successful
  `tools/list`. It is a development probe, not a CI test, because it imports
  the client bundle from the local OpenChamber install.

The retired `:8896` container front door is not part of the current topology.
Because a failed MCP connection removes the namespace rather than reporting an
error, a wrong port looks like "Engram is broken" with no tool to ask. Before
changing a client config, confirm a listener exists on the port that config
actually uses:

```sh
lsof -nP -iTCP:8898 -sTCP:LISTEN   # native gateway
```

The loopback/no-OAuth configuration is a single-user host boundary, not an
authorization mechanism for a shared workstation or remotely reachable
OpenCode server. Keep all three listeners on loopback or add an authenticated
reverse proxy and an OS-level service account boundary before exposing them.

If OpenChamber is connected to a remote OpenCode/OpenChamber server,
`127.0.0.1` refers to that server. The gateway must be reachable from the
machine running the OpenCode server, not merely from the browser or mobile
client.

After restarting the native gateway (or the native zvec-grep daemon), reconnect
the Engram MCP entry from `/mcps` (or reload the OpenCode session). Existing
client sessions do not automatically recover their process-bound MCP
connection. A subsequent `MCP server "engram" is not connected` or
`ConnectionRefused` from a tool call is therefore a stale client-session
condition, not the original zvec-grep `backend 'host' failed:` result. First
verify `POST /mcp/<project-route>` with `tools/list`, then reconnect the
client.

## Engram-first guard (deployment-local)

The engram-first guard (`~/.config/opencode/plugins/engram-first-guard/index.mjs`)
steers agents toward Engram retrieval before shell `grep`/`rg` fallbacks. It is
deployment-local, not plugin-distributed. Issue
[#376](https://github.com/jordigilh/engram/issues/376) fixes its worst failure
mode — a wedged or saturated gateway blocking BOTH search paths at once — with
a health check that skips the guard while the gateway is unreachable. The
owner deploys the guard; until applied, the guard enforces as before. The
tested reference pattern for the health check lives in this repo at
[`opencode-plugin/gateway-health.ts`](../opencode-plugin/gateway-health.ts);
`gateway-health.test.ts` is its contract. The guard is a plain `.mjs` with no
build step and does not import the plugin artifact, so the TypeScript module
cannot be copied verbatim (`export type`, type annotations, and constructor
parameter properties are not JavaScript). The JavaScript translation below is
the copyable form; it inlines the `readMcpJson` parser from `probe.ts` and
preserves the tested contract:

```javascript
// Health check for the engram-first guard (JavaScript translation of
// opencode-plugin/gateway-health.ts; gateway-health.test.ts is the contract).
export const HEALTH_TIMEOUT_MS = 2000
export const HEALTH_TTL_MS = 60_000

async function readMcpJson(res) {
  const text = await res.text()
  const t = text.trim()
  if (!t) return null
  if (!/^event:/m.test(t)) return JSON.parse(t)
  const datas = t
    .split("\n")
    .filter((l) => l.startsWith("data:"))
    .map((l) => l.slice(5).trim())
    .filter(Boolean)
  if (datas.length === 0) return null
  return JSON.parse(datas[0])
}

// Healthy iff HTTP ok AND the JSON-RPC body carries a result, not an error.
export async function probeGatewayHealth(gatewayUrl, fetchFn, timeoutMs = HEALTH_TIMEOUT_MS) {
  const controller = new AbortController()
  let timer
  const timeout = new Promise((resolve) => {
    timer = setTimeout(() => {
      controller.abort()
      resolve(false)
    }, timeoutMs)
  })

  const attempt = (async () => {
    try {
      const res = await fetchFn(gatewayUrl, {
        method: "POST",
        headers: { "content-type": "application/json", accept: "application/json, text/event-stream" },
        body: JSON.stringify({
          jsonrpc: "2.0",
          id: 1,
          method: "initialize",
          params: {
            protocolVersion: "2024-11-05",
            capabilities: {},
            clientInfo: { name: "engram-first-guard-health", version: "0.0.0" },
          },
        }),
        signal: controller.signal,
      })
      if (!res.ok) return false
      const parsed = await readMcpJson(res)
      if (!parsed || typeof parsed !== "object") return false
      return parsed.error === undefined && parsed.result !== undefined
    } catch {
      return false
    }
  })()

  const outcome = await Promise.race([attempt, timeout])
  clearTimeout(timer)
  return outcome
}

// Caches BOTH verdicts for the TTL so a wedged gateway is not re-probed on
// every tool call, and a recovered gateway re-enforces the guard within one
// TTL. In-flight probes are shared per URL.
export class GatewayHealthCache {
  constructor(ttlMs = HEALTH_TTL_MS, now = () => Date.now()) {
    this.ttlMs = ttlMs
    this.now = now
    this.cache = new Map()
    this.inflight = new Map()
  }

  async isReachable(url, fetchFn, timeoutMs = HEALTH_TIMEOUT_MS) {
    const entry = this.cache.get(url)
    if (entry && this.now() - entry.at <= this.ttlMs) return entry.healthy

    const pending = this.inflight.get(url)
    if (pending) return pending

    const probe = probeGatewayHealth(url, fetchFn, timeoutMs)
      .catch(() => false)
      .then((healthy) => {
        this.cache.set(url, { at: this.now(), healthy })
        this.inflight.delete(url)
        return healthy
      })
    this.inflight.set(url, probe)
    return probe
  }
}
```

Guard configuration the updated guard must read from the plugin `options` in
its `setup`:

- `engramFirstGuardGatewayUrl` — gateway base URL, e.g. `http://127.0.0.1:8898`.
  Combined with `engramFirstGuardProject` into `${gatewayUrl}/mcp/${project}`
  (the same route shape `buildMcpServerConfigV2` generates). Normalize like
  `buildMcpServerConfigV2` does (identity.ts): trim the value and strip its
  trailing slash before appending the route — a raw
  `http://127.0.0.1:8898/` would produce `//mcp/<project>`, which the gateway
  does not register, misclassifying a healthy gateway as unreachable. When
  absent, the health check is skipped and the guard enforces as before — the
  feature degrades to current behavior, it never disables the guard by
  default.

Behavior:

1. **Placement** — the probe runs only for a command that would otherwise be
   denied: after `shouldNudge(...)` returns true and before the per-session
   gate logic. Commands that pass earlier exits never pay the probe.
2. **Probe** — a bare `initialize` JSON-RPC POST with a 2s timeout, cached for
   60s in BOTH directions (healthy and unhealthy), with in-flight probes
   shared. A warm cache answers with no I/O, so the per-tool-call dispatch
   path stays fast. Verdict rule: HTTP ok AND a JSON-RPC `result` body — a
   200 with a JSON-RPC `error` body counts as unhealthy.
3. **Unreachable** — skip the guard with one log line; the shell fallback
   runs. When the gateway recovers, the guard re-enforces within one TTL.
4. **Saturation** — `initialize` detects gateway-process-down, NOT engine
   saturation: the gateway answers `initialize` while zvec admission is
   wedged (`ZG.ENGINE.RESOURCE_BUSY`). The guard therefore ALSO treats a
   recent failed zvec retrieval call in the session as bypass evidence for
   the evidence window, alongside the completed-call evidence: a tool part
   whose name matches `zvec_grep`/`code_search` and whose `state.status`
   is an error whose error/output text matches `retryable:\s*true`
   (the flag is embedded in the JSON-RPC error text, not a structured
   field — see the `retryable: true` string match in `compaction.ts`).
5. **Rejection message** — the deny text additionally names the built-in
   `read`/`edit` tools as a third path (they bypass the guard entirely).
6. **Accepted overhead** — each probe creates one MCP session on the gateway
   (never deleted); at one probe per 60s this is bounded by the gateway's
   session sweep and eviction cap.

The steering purpose is unchanged when the gateway is healthy: the guard
still demands Engram-first retrieval evidence.

## Recall Output

The gateway normalizes Hindsight `recall` results before returning them to the
agent. Each response uses the `engram-recall.v1` structured schema and includes
the fact summary, provenance, tags, timestamps, compact scores, and an
explicit result count. Summaries return the per-chunk `text` that matched, so a
chunked document returns its section body instead of the document-level
synthesis. A `summary` is used only when it is not identical (after trimming)
to file-level `key_sentences`; a differently worded file-level summary cannot
be distinguished without provenance and is treated as chunk-scoped. File-level
`key_sentences` is never the default. Set
`ENGRAM_RECALL_SUMMARY_MODE=key_sentences` to restore it as a last-resort
fallback for records without chunk text; the mode is read at gateway startup,
so restart the process after changing it. The response returns at most eight
records and bounds each summary; the `truncated` flag and text notice identify
when a query was too broad. A result with no usable body omits `summary`.
Full Markdown remains available through `get_mental_model`. Malformed or
non-Hindsight tool output passes through unchanged for diagnosis. Use a
narrower query when the response reports omitted results.

### Shared methodology memory

Deployments may add a `hindsight` backend pointing only at the shared-memory
bank endpoint (`/mcp/shared-memory/`). The gateway exposes only read-only
`recall` and `get_mental_model` tools for that backend. Multi-user deployments
must require the deployment's project tag with `tags_match: "any_strict"`; an
unscoped shared-memory query is not a safe substitute for project
documentation. A deliberately single-user deployment may allow an unscoped
methodology query after operator review. The route is optional and should
remain disabled until that deployment decision is made.

## Hybrid Examples

These are the intended patterns, using this repository as the example:

| Workspace | Explicit gateway route | Plugin identity |
| --- | --- | --- |
| `engram` checkout | `/mcp/engram` | `family: engram`; the checkout directory name is the default route |
| Sibling checkout of the same family | `/mcp/<route>` | `family: <family>`; `repositories.directories` maps the directory name to the route |
| Umbrella directory holding several repositories | `/mcp/<route>` | `family: <family>`; the umbrella directory maps to `project: <project>` |

The explicit `mcp.servers.engram` route remains in each workspace's
`opencode.json` or `.mcp.json`.
The global plugin supplies the hooks and uses the repository mapping to keep
the system-recall identity aligned with the route.

## Migration

Remove old direct MCP entries for `hindsight-docs`, `hindsight-issues`,
`zvec-grep`, and `serena` after enabling the plugin. Keep one explicit
`mcp.servers.engram` gateway entry when using the hybrid setup. Leaving the old
backend entries in place causes duplicate tools and bypasses the gateway's
backend isolation. Keep the native V2 `mcp.servers.engram` shape shown above.

OpenChamber can inspect the resulting gateway entry through Settings -> MCP,
but the OpenCode configuration remains the source of truth for the route and
the plugin mappings.
