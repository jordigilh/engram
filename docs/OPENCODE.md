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
OpenCode server. This is separate from zvec routing: zvec workspace-read tools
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
`zvec_grep_index` tool for each sibling worktree whose committed tree,
branch/commit, or dirty state differs from its recorded provenance, or whose
provenance is missing. It also reconciles the worktree inventory when the plugin
starts, so a worktree created while the event stream was disconnected is not
missed.
The canonical checkout is left unchanged. The container mounts the authorized
host roots and writes each sibling's `.zvec-grep` index in place; source and
embedding execution stay inside the container.

On macOS, the container wrapper detects the per-user temp directory with
`getconf DARWIN_USER_TEMP_DIR` and bind-mounts only its exact `opencode` child
(for example, `/private/var/folders/.../T/opencode`) at the same absolute path.
This is an additional narrow mount for OpenCode/OpenChamber temporary
worktrees; it does not replace the required explicit
`ZVEC_GREP_WORKSPACE_ROOTS` allowlist and never mounts the temp parent or the
user's home directory. Other hosts must set
`ZVEC_GREP_OPENCODE_TEMP_ROOT` to the absolute `opencode` directory. The
override must point to that exact directory and is still separate from the
explicit workspace-root allowlist.

The repository template intentionally contains no machine-specific temp path.
For a host with a non-standard OpenCode location, add
`ZVEC_GREP_OPENCODE_TEMP_ROOT` to that host's rendered service environment;
do not add the temp parent or a home-directory mount to the shared template.
This host's macOS LaunchAgent can leave the override unset and use the
`getconf` discovery above, or set the exact rendered
`/private/var/folders/.../T/opencode` path as a deployment-local override.

The default management endpoint is `http://127.0.0.1:7999/mcp`; set
`worktreeIndex.mcpUrl` or `ZVEC_GREP_MCP_URL` when the container uses another
loopback address. The zvec supervisor must run the `full` MCP toolset because
the `agent` toolset intentionally omits index lifecycle operations. The
container's scheduler deduplicates same-root requests and queues independent
roots, so separate OpenCode sessions do not contend on a host `zg` process.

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

The managed zvec search route also requests `freshness: "wait_for_fresh"` with
`autoUpdate: true`. A search therefore refreshes only its requested workspace
and waits for the pending index work to finish before returning results; Engram
does not keep every managed repository continuously fresh. Direct zvec-grep
clients that bypass the Engram gateway retain zvec-grep's normal eventual
freshness default.

The background inventory pass leaves the canonical checkout unchanged; a
gated session may initialize or refresh its current root synchronously when
that root is the canonical checkout.

When `gateSessions` is explicitly true, the plugin also installs a V2
prompt-admission gate. The first prompt for each session waits for the `engram`
MCP server to report `connected`, then waits for the container's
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
the dirty state, and `HEAD^{tree}` when Git reports one.

When both the checkout and the sidecar are clean and both report a tree id,
freshness is decided by that tree id: a rebase or an amended message that leaves
the tree untouched indexes nothing. Otherwise the check falls back to branch and
commit. A dirty checkout is compared that way, so a message-only amend on a dirty
checkout re-indexes while unstaged edits alone do not, because `HEAD` cannot see
them. A dirty-state change in either direction enqueues an incremental pass.

A sidecar without a tree id keeps the branch and commit comparison. A pass
records whatever the post-build read returns, so the tree comparison starts only
once a pass has recorded a tree on a clean checkout. A sidecar that is present
but unreadable - truncated, copied in from another root, or written by a version
this build does not know - cannot be trusted as freshness evidence, so that
workspace is rebuilt rather than indexed as a delta.

A clean checkout whose tree moves during a build, or a dirty checkout whose commit
moves, gets a follow-up rebuild, including on the first index. The sidecar is
first marked unverified, so a restart before the follow-up finishes still
rebuilds, and the recovery obligation survives a failed follow-up. Unstaged edits
that land during a pass are not detected, because `HEAD` cannot see them. An
explicit rebuild is otherwise used only when a checkout's Git revision cannot be
read at all, and in that case the workspace is not marked fresh; a Git root listed
in `aggregateRoots` is the one exception, since its own manifest is its readiness
contract. Readiness has a finite retry budget and provenance persistence failures
reject the gate instead of retrying forever.

There is no host `zg` executable or host Jieba configuration in this path. The
container image supplies the matching runtime and dictionary. Persistent
endpoint, root-allowlist, and image configuration belongs under the deployment
supervisor and `~/.engram/`.

The container supervisor uses mutable `latest` as the update channel. Every
startup pulls both images first, starts the replacement with pulling disabled,
health-checks it, and restores the previous local image IDs if the replacement
is unhealthy. Image publication is controlled by the zvec-grep release
workflow; no separate digest approval file is required in Engram.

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

After restarting the container front door or the native gateway, reconnect
the Engram MCP entry from `/mcps` (or reload the OpenCode session). Existing
client sessions do not automatically recover their process-bound MCP
connection. A subsequent `MCP server "engram" is not connected` or
`ConnectionRefused` from a tool call is therefore a stale client-session
condition, not the original zvec-grep `backend 'host' failed:` result. First
verify `POST /mcp/<project-route>` with `tools/list`, then reconnect the
client.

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
