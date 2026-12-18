# New Project Setup Guide

How to add a new GitHub organization/project to the Engram knowledge system with full isolation from existing projects.

## Architecture

Each project gets:
- **Dedicated Hindsight banks**: `<project>-docs` and `<project>-issues` for isolated memory
- **Shared memory bank (`shared-memory`)**: Behavioral corrections and coding conventions are universal
- **Dedicated code workspace**: zvec-grep indexes per checkout; native
  `engram-ingest` handles docs/issues/transcripts
- **Native ingestion service**: one `engram-ingest` unit per project
- **OpenCode plugin configuration**: `opencode.json` loads the unified gateway plugin and derives the project route
- **Optional stateless runtime image**: no longer shipped; use the native
  `engram-mcp` gateway

> **2026-08-21 update (superseded topology):** the backend servers below
> (`hindsight-docs`, `hindsight-issues`, `zvec-grep`, `serena`) are fronted by
> one aggregating gateway. The gateway is now the Rust `engram-mcp` (:8898),
> supervised by `launchd/io.vectorize.engram-mcp.plist`. Native and future
> deployments consume the same deployment-local TOML registry; adding a project
> must never require editing runtime source. The client points at one route:
> `http://127.0.0.1:8898/mcp/<project>`. Kubernaut RCA is the only intentionally
> project-specific optional backend; all other gateway and runtime configuration
> is reusable across projects.

## Prerequisites

- Engram repository cloned at `~/go/src/github.com/jordigilh/engram`
- Native Engram binaries installed (`engram-mcp`, `engram-ingest`, `engram-proxy`)
- Hindsight API running on `localhost:8888`
- PostgreSQL with pgvector running on `localhost:5432`
- `gh` CLI authenticated with access to the target organization
- Optional: Podman for a containerized Hindsight deployment (Linux)

## Variants

The steps below describe the full pattern (dedicated docs bank + issues bank +
zvec-grep code workspace + own launchd service). Two lighter variants exist, both shipped
for real during the 2026-07-15 Engram-onboarding + kubernaut-operator/console
work (see [FINDINGS.md](FINDINGS.md)):

**No-issues-bank variant** — for a project with no incident/decision issue
tracking to ingest (e.g. this repo, `engram`, which tracks bugs/decisions in
`docs/FINDINGS.md` instead; as of 2026-07-29 it does use a small number of
GitHub issues, but only for forward-looking enhancement proposals, a
separate and non-overlapping use case that still doesn't need an
`<project>-issues` bank): skip the `<project>-issues` bank entirely, skip
the `issues` app in the generic flow, and omit `issues_repos` from the
project's `~/.engram/projects.toml` table; a missing `issues_repos` key simply
means no GitHub issue source is configured.

**Tag-scoped mental model variant** — for a sub-repo of an *already-onboarded*
project that wants its own focused recall/search view without the overhead of
a fully separate bank/table/pipeline (e.g. `kubernaut-operator`/
`kubernaut-console`, which are still ingested into the shared `kubernaut-docs`
bank and share kubernaut-family zvec-grep workspace indexing, already tagged by
repo at ingestion time). No
new bank, no new ingestion service, no new launchd service — just:
1. Have the agent recall the repo-tagged source material, generate the complete
   Markdown itself, and store it with the gateway's manual mental-model tool
   using `tags: ["<repo>"]`. Do not delegate creation or refresh to
   Hindsight's LLM-backed `create_mental_model`/`refresh_mental_model` tools.
2. An optional `repo` parameter on the zvec-grep search tool, which scopes
   code search to a configured source tag or repository alias.
3. A hand-authored `.cursor/rules/hindsight-memory.mdc` that defaults to the
   repo's own tag/prefix for own-repo work, and explicitly drops the filter
   for cross-repo/upstream triage (see `cursor/operator-hindsight-memory.mdc`).

Use the full pattern below when a sub-repo's content volume, access pattern,
or lifecycle genuinely warrants isolation; use the tag-scoped variant when it
just needs a narrower lens on data that's already being ingested correctly.

**Jira-scoped issues variant** — for a project whose issue/decision tracking
lives in Jira rather than GitHub issues, and where only a narrow slice of
that tracker (one epic, not the whole project) is in scope. First shipped
2026-08-13 for `rhdh-plugins` (epic RHIDP-15270 "AI Catalog Graduated
Visibility Permissions" + its child stories, out of a monorepo with 23
workspaces and a tracker with 166+ open issues project-wide). Differences
from the full pattern:
1. Step 1 (fork/clone) is usually just a single `git clone` of one existing
   checkout, not an org-wide fork loop — the target is often a single
   monorepo, not a multi-repo org.
2. Set `provider = "jira"` in `[[projects.<project>.issue_sources]]` and
   configure a narrow `jql` scope. Jira credentials and endpoint access are
   prerequisites for Jira consumption; provision them through the deployment's
   own authentication and secret-management process. `engram-ingest` calls
   Jira's REST API directly and flattens Atlassian Document Format (ADF) to
   plain text.
3. Scope the JQL to the target epic and its children explicitly (e.g.
   `parent = <EPIC> OR key = <EPIC> order by created asc`), not a broad
   `project = <PROJECT>` — the latter would pull in every issue in the
   tracker, defeating the whole point of narrow-scope onboarding. Native
   `engram-ingest` paginates the REST response without a hard-coded project
   limit.
4. Use a Jira-only `[[projects.<project>.issue_sources]]` entry instead of a
   GitHub `repos` source. The `<project>-issues` bank and mental models still
   work normally for recall; only GitHub-specific totals are skipped.
5. Narrow the **code** workspace to the epic's actual footprint: index only the
   intended checkout, workspace, or package root with zvec-grep
   (`zg --index <path>`), not the whole monorepo. A Jira-scoped issues bank
   paired with a whole-monorepo code index would defeat the same narrow-scope
   goal.

## Steps

### 1. Fork and Clone Repositories

Fork all active (non-archived) repositories from the organization:

```bash
# List active repos
gh api orgs/<org>/repos --jq '.[] | select(.archived == false) | .name' --paginate

# Fork each
for repo in <list>; do
  gh repo fork "<org>/$repo" --clone=false
done

# Clone to local directory
mkdir -p ~/go/src/github.com/<org>
cd ~/go/src/github.com/<org>
for repo in <list>; do
  gh repo clone "jordigilh/$repo" "$repo" -- --origin fork
done
```

### 2. Create Hindsight Banks

```bash
curl -X PUT http://localhost:8888/v1/default/banks/<project>-docs \
  -H 'Content-Type: application/json' \
  -d '{"description": "<Project> architecture docs, enhancements, guides"}'

curl -X PUT http://localhost:8888/v1/default/banks/<project>-issues \
  -H 'Content-Type: application/json' \
  -d '{"description": "GitHub issues and PRs from all active <project> repositories"}'
```

> **Ingestion cost policy — LLM-free by default.** Banks are created with
> `retain_extraction_mode=chunks` (raw text slices + local ONNX embeddings,
> zero LLM calls), `enable_observations=false`, and
> `enable_auto_consolidation=false`, and the server defaults in
> `~/.engram/config.env` enforce the same for every bank, including future
> ones (`HINDSIGHT_API_RETAIN_EXTRACTION_MODE=chunks`,
> `HINDSIGHT_API_ENABLE_OBSERVATIONS=false`,
> `HINDSIGHT_API_ENABLE_AUTO_CONSOLIDATION=false`). Fact extraction
> (`concise`/`verbose`), observations, and consolidation are **manual-only**,
> enabled per bank with an explicit `PATCH /v1/default/banks/<id>/config`
> after a deliberate cost decision — never as a side effect of ingestion.
>
> Measured cost of fact-mode (2026-09-09, single-doc calibration on a 9.7 KB
> doc: ~2,400 content tokens → 20,653 input / 4,573 output): budget roughly
> **8–9× content tokens of input** (per-retain prompt overhead dominates) and
> **~2× content tokens of output** — extraction output runs *longer* than the
> source text. At kubernaut scale (~1,700 docs + ~3,650 issues/PRs) that is
> on the order of **130M input / 27M output tokens one-time**, ex-comments
> and ex-consolidation passes. At GPT-5.6 Luna standard pricing on that date
> ($0.20/$1.20 per MTok in/out) ≈ **$60 one-time**; other models price
> differently, and Batch API / prompt caching change the math — re-price
> from current rate cards before opting in.
>
> Determinism note: chunks are byte-faithful (same content → same stored
> chunks, so rebuilds are identical). LLM-extracted facts vary run to run
> (model output is nondeterministic and drifts across versions), so fact-mode
> banks are not exactly reproducible — another reason extraction stays manual.
>
> Improvement — deterministic synthesis metadata (2026-09-09). To recover
> some of what fact extraction provides (a synthetic expression of each
> document for recall to key on) without any LLM, `engram.synthesis`
> computes per file, at ingest time: extractive key sentences (TextRank over
> a TF-IDF cosine graph, sentence budget scaled by document length) plus
> TF-IDF keywords. Same bytes always yield the same synthesis (verified by
> test + double-run diff), it runs in milliseconds per document, and it is
> stored as chunk retain metadata (`key_sentences`, `keywords` — plain
> strings, since `MemoryItem.metadata` is `dict[str, str]`). The generic
> configured flow does this automatically for every configured docs source.
> This is compression by statistics, not
> comprehension — abstraction and judgment remain manual LLM operations.

### 3. Create Mental Models

Use the Hindsight API or MCP to create mental models for each bank:

**`<project>-docs` bank:**
- `<project>-architecture`: Trigger on architecture, components, data flow questions
- `<project>-enhancements`: Trigger on enhancement proposals, design decisions
- `<project>-api-contracts`: Trigger on API contracts, service types

**`<project>-issues` bank:**
- `active-priorities`: Trigger on open issues, priorities, project direction
- `known-bugs`: Trigger on known bugs, root causes, workarounds

## Add the project configuration

The runtime is data-driven. Do **not** create `src/engram/flows/<project>.py`,
a Python search adapter, a project-specific console script, or a source-code
registry branch. Those files no longer exist.

### 3. Configure the project sources

Copy [`projects.toml.example`](projects.toml.example) to
`~/.engram/projects.toml` and add one `[projects.<project>]` table plus one
`[[projects.<project>.sources]]` record for each repository/workspace:

```toml
[projects.<project>]
docs_bank = "<project>-docs"
issues_bank = "<project>-issues" # omit when issues are out of scope
# Optional transcript ingestion: all three keys are required when enabled.
transcripts = true
transcript_bank = "<project>-transcripts"
workspace_prefixes = ["<workspace-prefix>"]

[projects.<project>.paths]
transcripts_dir = "~/.cursor/projects"

[[projects.<project>.sources]]
tag = "<repo>"
root = "~/go/src/github.com/<org>/<repo>"
docs_include = ["**/*.md"]
docs_exclude = ["**/vendor/**"]
```

Add more `sources` records when a project contains multiple repositories; they
share the configured bank while retaining their source tag in document
metadata and indexed paths. Code is not configured here: zvec-grep indexes each
checkout independently.

### 4. Create the banks and models

Create only the banks named by the project table (`<project>-docs`,
`<project>-issues`, and `<project>-transcripts` when transcripts are enabled).
The native `engram-ingest` service writes to those banks; code search does not
use Hindsight.

### 5. Configure issue streams

Add provider-specific streams to the same table. See
[`ISSUE_INGESTION.md`](ISSUE_INGESTION.md) for credentials and scope guidance.

```toml
[[projects.<project>.issue_sources]]
provider = "github"
repos = ["<org>/<repo>"]
item_kinds = ["issue", "pr"]
```

Use `provider = "jira"` with a narrow `jql` for Jira, or
`github_discussions` / `github_projects` for those sources.

### 6. Create the native ingestion service

Render and enable the per-project native unit:

```bash
scripts/engram-ingest-cutover.sh --project <project> --enable \
  --python-already-retired
```

The helper installs `~/.engram/run-engram-ingest.sh`, renders
`launchd/io.vectorize.engram-ingest.<project>.plist` (macOS) or
`systemd/engram-ingest-<project>.service` (Linux), and starts it. Use
`--render-only` to validate the unit before enabling it.

Run a one-shot backfill before relying on live reconciliation:

```bash
export GITHUB_TOKEN="${GITHUB_TOKEN:-$(gh auth token)}"
# export JIRA_API_TOKEN=...  # when a Jira stream is configured

~/.engram/bin/engram-ingest run \
  --project <project> --config ~/.engram/projects.toml \
  --once --drain-timeout 120
```

`--once` exits non-zero when a source was skipped or guarded, so a fresh
onboarding cannot silently ingest nothing.

### Deployment-local mirror configuration

If the project reads repositories through detached branch mirrors, keep the
repository list, local checkout paths, and branch choices outside this
repository. Copy `watch-mirrors-config.example.sh` to
`~/.engram/watch-mirrors-config.sh`, fill in the deployment's entries, and run:

```bash
ENGRAM_WATCH_MIRRORS_CONFIG=~/.engram/watch-mirrors-config.sh \
  ./setup-watch-mirrors.sh
```

The same configuration is used by `refresh-watch-mirrors.sh` and the
`io.vectorize.cocoindex.watch-sync` LaunchAgent (the name is retained even
though the CocoIndex runtime is gone). The LaunchAgent template is generic;
render it with `__HOME__` replacement as above and bootstrap it with
`launchctl`. Do not commit the populated mirror configuration or deployment
helper scripts; those belong under `~/.engram`.

### 7. Choose Your Code-Intelligence Backend

> See [docs/README.md's Division of Labor](README.md#hindsight-vs-engram-ingest-vs-zvec-grep-vs-serena-division-of-labor)
> for how Serena's role here differs from Hindsight (memory) and zvec-grep
> (search) — this section is setup instructions only, not a conceptual
> overview.

Every onboarded project needs a code-intelligence MCP server so agents get
real symbol lookup/find-references/diagnostics instead of grepping for
identifiers. **[Serena](https://github.com/oraios/serena)** (an LSP-wrapping
MCP server) is the default backend for every language this project has
onboarded so far — it wraps the language's real LSP (`gopls` for Go,
`pyright` for Python, `rust-analyzer` for Rust,
`typescript-language-server` for TypeScript) behind one consistent MCP tool
surface, so the same `find_symbol`/`find_referencing_symbols`/
`get_diagnostics_for_file` tools work regardless of language.

With the packaged image or native aggregating gateway, configure Serena as the
project's `backends.serena` entry in step 8 and do not add it directly to the
client config. The direct stdio entry below is only for the legacy native
layout, when Serena is intentionally run outside the gateway:

```json
"serena": {
  "command": "uvx",
  "args": [
    "--from", "git+https://github.com/oraios/serena@1bbe53546124c00e4238972f1599a91fbf8c6539",
    "serena", "start-mcp-server",
    "--project", "${workspaceFolder}",
    "--context", "ide",
    "--add-mode", "no-memories",
    "--open-web-dashboard", "false"
  ],
  "type": "stdio"
}
```

Plus a per-repo `.serena/project.yml` — Serena's project registration is
keyed by absolute path, so this file can never be shared across repos, even
siblings in the same family:

```yaml
language_servers: [<go|python|rust|typescript>]
```

And a `.gitignore` entry (same wording used for every onboarded repo so far
— this reflects that Serena is a personal trial, not yet a team decision):

```
# Serena MCP trial (project config/cache/logs; not yet a team decision)
.serena/
```

> **Prerequisite per language, verified during real onboardings**:
> - **Go**: no extra install — Serena's `solidlsp` layer auto-manages/caches
>   a `gopls` binary itself.
> - **Python**: no extra install — same auto-management, via `pyright`.
> - **Rust**: Serena does **not** auto-install `rust-analyzer` — it fails
>   fast with an explicit "Stop, do not attempt workarounds" message if it's
>   missing. Install via `brew install rust-analyzer` (or
>   `rustup component add rust-analyzer`). Also install `rustup` itself
>   (not just Homebrew's `rustc`/`cargo`) if the target repo pins a
>   `rust-toolchain.toml` channel newer than Homebrew's current formula —
>   rust-analyzer's background `cargo check`/flycheck fails diagnostics-only
>   in that case (symbol lookup/find-references are unaffected) until the
>   pinned toolchain is installed and `~/.cargo/bin` takes `PATH` priority
>   over Homebrew's own `rustc`/`cargo`.
> - **TypeScript**: no extra install — same auto-management as Go/Python, via
>   `typescript-language-server`. Spiked and confirmed working 2026-08-13
>   against `rhdh-plugins` (a 23-workspace Yarn/Node monorepo): both
>   `find_symbol` and `find_referencing_symbols` returned correct results.
>   One perf note, not a correctness issue: an unscoped whole-repo search can
>   be slow on first call in a large monorepo (cold index build), but is
>   cached and fast on repeat calls and with `relative_path` scoping — pass
>   `relative_path` to the target workspace/package when possible instead of
>   searching the whole monorepo every time.

**Known limitation (all languages)**: for symbols located inside certain
non-declaration contexts (e.g. Go's Ginkgo `var _ = Describe(...)` test
blocks, some Rust module-level statements), `find_referencing_symbols` can't
attribute a named containing symbol and falls back to file-level attribution
(`"kind": "File"`, `"name": None`) — the reference *location* itself is
still found correctly, just less precisely labeled. On large codebases or
very common identifiers, `find_referencing_symbols` can also time out
(~235s observed on a broad identifier in a large Rust repo) — every other
tool still works normally when this happens.

### 8. Configure Workspace-Level MCP

The project exposes one MCP route through the Rust `engram-mcp` gateway.
Configure its backends in `~/.engram/runtime/native-instances.toml` using
[`native-instances.toml.example`](native-instances.toml.example) as the
template. The gateway is native; there is no `Dockerfile.engram` or
`runtime-latest` image in the current repository.

Copy and edit the example:

```bash
mkdir -p ~/.engram/runtime
cp /path/to/engram/docs/native-instances.toml.example \
  ~/.engram/runtime/native-instances.toml
```

Replace `my-project`, the Hindsight bank URLs, the zvec-grep endpoint, and the
Serena `allowed_roots` with this deployment's values. Each backend can be an
HTTP MCP endpoint or a stdio command; remove tables the project does not use.
HTTP backends accept optional string-to-string `headers` and `timeout_seconds`
overrides (1–600 seconds; default 60); stdio backends accept `args`, `env`, and
an optional `shared_key` for sharing one subprocess across routes. Do not define
both `endpoint` and `backends` for one instance.

Start or restart the native gateway from its launchd/systemd unit (see
[`INSTALL.md`](INSTALL.md#10-schedule-always-on-services-with-launchd) or
[`INSTALL-linux.md`](INSTALL-linux.md#10-run-the-native-mcp-gateway-optional)).

#### Normalized MCP tool surface

Every code repo must expose the same tool names through the gateway. The
gateway normalizes the `code` and `zg` zvec backend keys to one agent-visible
set; do not hand-tune per-repo subsets.

- **zvec-grep (search and graph):** `zvec_grep_search`, `zvec_grep_rg`,
  `search_for_pattern`, `zvec_grep_callgraph_*`, `zvec_grep_codegraph_*`.
- **Regex search:** `search_for_pattern` is the public, Serena-compatible
  tool backed by Serena when it exposes the name, otherwise by zvec-grep's
  managed ripgrep; it accepts `substring_pattern`.
  `zvec_grep_rg` remains available for raw `rg` commands. Serena is not the
  regex-search backend.
- **Serena (exact symbols, diagnostics, edits):** `find_symbol`,
  `get_symbols_overview`, `find_declaration`, `find_referencing_symbols`,
  `find_implementations`, `get_diagnostics_for_file`, `replace_content`,
  `replace_in_files`, `replace_symbol_body`, `insert_after_symbol`,
  `insert_before_symbol`, `rename_symbol`, `safe_delete_symbol`.
- **Hidden from agents:** zvec index/server management tools, and
  `activate_project`/`query_project`/`list_queryable_projects` where
  path-addressed routing is in use.

Onboarding check: query the project route's `tools/list` and confirm the zvec
and Serena sets above match every other repo. If a repo lacks zvec, add the
zvec backend; do not substitute an unrelated search backend.

Validate the edited registry by restarting the native gateway; a registry that
fails to load stops startup. Then query the project route:

```bash
# macOS
launchctl kickstart -k "gui/$(id -u)/io.vectorize.engram-mcp"
# Linux
systemctl --user restart engram-mcp.service

curl -fsS -X POST http://127.0.0.1:8898/mcp/<project> \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' >/dev/null
```

The native gateway validates backend URLs, rejects credentials embedded in
URLs, queries configured backends concurrently, and keeps one unavailable
backend from taking down the whole project route.

#### OpenCode configuration

Engram no longer ships or supports per-repository `.cursor/mcp.json` files.
Use the hybrid OpenCode setup: keep one explicit `mcp.engram` gateway route in
the project configuration, and load the global Engram plugin for methodology,
compaction, and MCP-over-CLI hooks. The plugin preserves an explicit route and
falls back to its repository identity mapping only when one is not configured.
See [OpenCode Integration](OPENCODE.md) for directory/remote mappings and
branch-route options.

On a new host, install the pinned production plugin artifact before configuring
the route:

```bash
scripts/install-opencode-plugin <version>
```

Point the global OpenCode `plugins` entry at the resulting immutable
`~/.engram/opencode-plugins/engram-opencode-plugin-<version>` directory. Do not
use the source checkout for production; use
[Plugin distribution](OPENCODE.md#plugin-distribution) for checksum verification,
updates, rollback, and the explicit local-development override.

The gateway owns the Hindsight, zvec-grep, Serena, and project-specific backend
connections. Do not register those backends separately, or the client will see
duplicate tools and bypass the gateway's isolation and routing. OpenChamber
should connect to the OpenCode server's resolved configuration rather than
adding a second Engram entry in its MCP settings.

For a repository family, configure one shared `worktreeIndex.familyRoots`
entry keyed by the family name in `~/.engram/opencode.json`. Every route that
resolves to that family inherits the exact listed checkout roots for read-only
Engram code search; do not repeat the same roots under every project route.
Keep `allowedRoots` for deployment-wide or one-off roots, and use
`aggregateRoots` only for explicitly managed non-Git aggregate indexes. The
current checkout remains authorized automatically, while unrelated paths stay
fail-closed.

For managed zvec-grep code routes, no additional per-project refresh job is
needed. The gateway defaults `zvec_grep_search` to `autoUpdate: true` and
`freshness: "wait_for_fresh"` when the caller omits them, so a query refreshes
only its requested workspace and waits for indexing to finish before returning.
Explicit caller values win (#339), but the effective opt-out needs both fields:
`autoUpdate: false` alone still waits because `freshness` defaults to
`wait_for_fresh` (#124). The actionable
`error[ENGRAM.MANAGED_FRESHNESS.TIMEOUT]` note names the escape hatch (#340):
`freshness: "eventual"` with `autoUpdate: false` serves the current index
without scheduling more refresh work. Do not add a continuous watcher solely to
keep unused repositories fresh; direct zvec-grep clients that bypass the
gateway retain zvec-grep's eventual mode.

> **Legacy native-backend note**: the shared-daemon notes below apply only
> when deliberately running individual backend processes instead of the
> aggregating gateway. The packaged image and the native gateway both require
> one client route per project.

> **Evolution (2026-08-13, shared HTTP daemons instead of one stdio process
> per window)**: for a large family (kubernaut-family: 6 repos), opening N
> repos as N separate OpenCode sessions can still spawn N
> `serena` subprocesses (loading the same large Go module N times). Code
> search is zvec-grep and needs no per-family daemon. If the N Serena
> processes are a real resource concern, run
> `serena start-mcp-server` once for the family as a permanent
> `launchd` daemon (`--transport streamable-http`, fixed host/port) instead,
> and register the project routes through the OpenCode plugin. See
> `launchd/io.vectorize.serena.kubernaut-family.plist` and
> `launchd/io.vectorize.serena-project-server.plist` for the concrete
> templates, and `docs/findings/2026-08.md`'s 2026-08-13 (same day, seventh
> and eighth follow-ups) entry for the full rationale and a real gotcha this
> surfaced: starting the shared `serena` daemon with a fixed `--project`
> silently disables the `activate_project` tool for every *other* repo in the
> family, so the daemon must start with **no** `--project` and
> `--add-mode query-projects` instead — an agent calls `activate_project`
> with its own repo's path to get full read+write, or `query_project` for a
> read-only peek at a different family member without switching. `serena
> start-project-server` (one instance, not per-repo) must also be running as
> a separate daemon for `query_project` to work at all. This pattern doesn't
> replace the gateway's per-project route as the *default* for a newly
> onboarded, standalone project — it is only worth the added complexity once a
> family is large enough that N duplicate processes are a measurable resource
> concern.
>
> **On Linux**: same architecture, `systemd --user` units instead of
> `launchd` plists — see `docs/INSTALL-linux.md` step 9 and
> `systemd/engram-serena-kubernaut-family.service` /
> `systemd/engram-serena-project-server.service` for the direct analogs of
> this section's plists.
>
> **This still leaves one gap**, closed by step 8a below: the shared `serena`
> daemon has exactly one process-global "active project" at a time, so only
> whichever family repo last called `activate_project` gets full read+write —
> every other repo is stuck on read-only `query_project` until it "steals"
> activation back (and two sessions on two different repos genuinely race for
> it). If your family is small/rarely-concurrent enough that "read-only for
> whichever repo isn't currently active" is acceptable, stop here. If you
> want every repo to get full read+write all the time, do step 8a too.

### 8a. (Optional, Native Repo Families Only) Give Every Family Repo Full Read+Write via the Rust Serena Supervisor

If you're setting up a **family of repos under one org that should share one
code-intelligence backend**, the Rust `engram-mcp` gateway owns one Serena
process per authorized workspace after #289. There is no Python multiplex
daemon to install: the gateway reads `[instances.*.backends.serena]` from
`~/.engram/runtime/native-instances.toml` and spawns Serena from the configured
command template.

Each family route runs its own supervisor and reserves ports independently, so
route ranges must not overlap. With `port_base = P` and `port_span = S`, a
route owns `P .. P + S - 1`; give every route a disjoint range (for example
19000/200, 19200/200, 19400/200) and keep `P + S - 1 <= 65535`.

Add the supervisor block to each family route:

```toml
[instances."my-repo-a".backends.serena]
kind = "http"
workspace_routing = true
command = "/path/to/serena"
args = [
    "start-mcp-server",
    "--transport", "streamable-http",
    "--port", "{port}",
    "--project", "{workspace}",
]
allowed_roots = ["/absolute/path/to/my-repo-a", "/absolute/path/to/my-repo-b"]
port_base = 19000
idle_ttl_s = 1800
max_processes = 3
```

`{workspace}` is substituted with the canonical checkout path and `{port}` is
allocated from `port_base`. A fixed `--project /path` value is rejected; use
`--project {workspace}` or omit `--project` and let the gateway activate the
workspace. `allowed_roots` must list every root the route serves; registered
linked Git worktrees are accepted automatically and unrelated paths fail
closed.

The OpenCode plugin sends the active checkout as the URL's encoded `workspace`
context. Keep client routing in the shared OpenCode configuration as described
in [OpenCode Integration](OPENCODE.md); do not create per-repo Cursor MCP
configuration files.

The canonical example is
[`docs/native-instances.toml.example`](native-instances.toml.example). The
`url` relay to a Python multiplex stays documented only as the rollback path
in [`docs/native-instances.python-rollback.toml.example`](native-instances.python-rollback.toml.example)
and [`docs/SERENA_MULTIPLEX_CUTOVER.md`](SERENA_MULTIPLEX_CUTOVER.md). Do not
install `launchd/io.vectorize.serena-multiplex.*`,
`launchd/io.vectorize.serena-liveness.*`, or
`systemd/engram-serena-multiplex-kubernaut-family.service` on a fresh install.

Verify with two worktrees: query symbols in B while committing in A. A commit
in A must not restart or interrupt B's Serena process.

### 9. Client Configuration

Cursor MCP configuration is retired. Do not create or commit
`.cursor/mcp.json` or add Engram servers to `~/.cursor/mcp.json`; use the
OpenCode plugin described in [OpenCode Integration](OPENCODE.md).

### 10. Create Cursor Rule

Generate `.cursor/rules/hindsight-memory.mdc` from the template:

#### a. Create a project vars file

Create `cursor/projects/<project>.vars`:

```bash
DOMAIN_TRIGGERS="Go code, <project>, or any <domain-specific> work"
DOCS_BANK="<project>-docs"
DOCS_BANK_DESCRIPTION="<project> architecture, API/CRD contracts, operations"
ISSUES_BANK="<project>-issues"
CODE_SEARCH_TOOL="zvec_grep_search"
CODE_SEARCH_SERVER="zvec-grep"
EXAMPLE_CONCEPT_QUERY="how does <domain concept> work"
EXAMPLE_SEMANTIC_QUERY_1="where do we handle <domain concept>?"
EXAMPLE_SEMANTIC_QUERY_2="how does the <subsystem> pipeline work?"
```

#### b. Generate and deploy

```bash
cd cursor/
./generate-mdc.sh projects/<project>.vars /tmp/<project>-hindsight.mdc

for repo in ~/go/src/github.com/<org>/*/; do
  mkdir -p "$repo/.cursor/rules"
  \cp /tmp/<project>-hindsight.mdc "$repo/.cursor/rules/hindsight-memory.mdc"
done
```

The template (`cursor/hindsight-memory.mdc.tmpl`) contains all the structural rules (recall gates, phase triggers, three-tier guidance, etc.). Only the project-specific variables differ.

If the generated rule needs hand-editing beyond what the template variables
cover (e.g. dropping a language-specific section, adding tag-scoped recall
guidance — see `cursor/engram-hindsight-memory.mdc`/`cursor/console-hindsight-memory.mdc`
for real examples), edit the canonical copy under `cursor/` and redeploy it
with the same loop. The retired `check-rule-sync.py` drift checker was removed
with the Python package.

### 11. Reporting

Nightly learning and reporting were retired with the Python package. Current
observability is the Rust gateway call log and `engram-ingest` logs; see
[`METRICS.md`](METRICS.md). Do not add project entries to removed Python
`nightly_learn.py`/`report.py` files.

### 12. Verify End-to-End

```bash
# Check banks exist
curl -s http://localhost:8888/v1/default/banks | python3 -m json.tool

# Check native ingestion service
launchctl print "gui/$(id -u)/io.vectorize.engram-ingest.<project>"

# Check native ingestion logs
tail -20 ~/.engram/logs/engram-ingest-<project>-stderr.log

# Check zvec-grep workspace index
zg --status /path/to/tracked/checkout

# Test recall
curl -X POST http://localhost:8888/v1/default/banks/<project>-docs/memories/recall \
  -H 'Content-Type: application/json' \
  -d '{"query": "architecture overview", "max_tokens": 1024}'

# Health-check the code-intelligence backend (step 7) against real code —
# do a couple of real find_symbol/find_referencing_symbols calls, not just
# the health-check CLI, which can land on a file with no top-level symbols
# (e.g. a Ginkgo test file) and report a false negative.
# NOTE: the target path is a positional argument, not a --project flag --
# `serena project health-check --project <path>` fails with an unrecognized-
# option error (verified 2026-08-13); `--help` confirms the positional form.
uvx --from git+https://github.com/oraios/serena@1bbe53546124c00e4238972f1599a91fbf8c6539 serena project health-check /path/to/target-repo
```

If using the packaged runtime image, also verify the configured route and
confirm that an unconfigured route is not exposed. The request must be a POST
because the gateway deliberately returns `405` for GET requests:

```bash
payload='{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}'
curl -sS -o /dev/null -w '%{http_code}\n' \
  -X POST -H 'Content-Type: application/json' -d "$payload" \
  http://127.0.0.1:8898/mcp/<project>       # expected: 200
curl -sS -o /dev/null -w '%{http_code}\n' \
  -X POST -H 'Content-Type: application/json' -d "$payload" \
  http://127.0.0.1:8898/mcp/<unconfigured-project>  # expected: 404
```

### 13. Correction-enforcement hooks (retired)

The Python correction-enforcement hook family in `hooks/` was removed with the
Python package in #308. Do not install it on a new project. Recall and Cursor
rules remain advisory; use the git hooks in step 14 for language-server
freshness.

### 14. Install Self-Healing Git Hooks (recommended)

Separate from step 13's correction-enforcement hooks, `git-hooks/` in this
repo holds **templates and ready-to-use scripts** for a family of plain git
hooks (`post-checkout`, `post-merge`, `reference-transaction`) — see
`git-hooks/README.md` for the full reference; this step is a summary.
`~/.engram/git-hooks/` is where you *install* (symlink or generate) them
per-machine — it does not come pre-populated; that directory is created by
this step, not shipped with engram. These hooks keep language-server state from
going stale as a repo's working tree changes underneath a running
 MCP client session:

1. **Language-server staleness**: `gopls mcp` / `serena start-mcp-server`
   processes cache file state at startup. A `git checkout`/`pull`/`merge`/
   `reset`/`rebase` that rewrites files on disk without restarting these
   processes leaves them serving stale symbol/reference data. These hooks
    kill any matching stale process (matched by cwd for `gopls`, by
    `--project <toplevel>` for `serena`) so the next MCP call
   auto-respawns a fresh one.
The **generic** variant is checked into this repo at `git-hooks/generic/` for
standalone projects. The **family** variant is for projects sharing long-lived
HTTP daemons; both variants only restart stale language-server processes and
never create client configuration files.

**2026-08-16 correction**: an earlier version of `post-checkout-generic-mcp.sh`
(and the dcm-family variant) self-provisioned `post-merge`/
`reference-transaction` from the kubernaut-family-*specific* scripts, which
restart the kubernaut-family shared serena daemon — completely irrelevant to
a generic/dcm repo's own per-repo gopls/serena, and it means routine git
operations across 30 unrelated repos were needlessly restarting
kubernaut-family's daemon (and never actually refreshing their own). Fixed
by adding dedicated `post-merge-generic-mcp.sh` /
`reference-transaction-generic-mcp.sh` (family-agnostic, per-repo restart
only) and correcting both `post-checkout-generic-mcp.sh` and
`post-checkout-dcm-mcp.sh` to self-provision those instead. See
`docs/findings/2026-08.md`, 2026-08-16 entry, for the full incident.

Install the generic variant (symlink, don't copy, so future fixes to the
shared script land in every repo without a re-run):

```bash
d=/path/to/target-repo
ln -sf /path/to/engram/git-hooks/generic/post-checkout-generic-mcp.sh "$d/.git/hooks/post-checkout"
ln -sf /path/to/engram/git-hooks/generic/post-merge-generic-mcp.sh      "$d/.git/hooks/post-merge"
ln -sf /path/to/engram/git-hooks/generic/reference-transaction-generic-mcp.sh "$d/.git/hooks/reference-transaction"
```

`post-merge` and `reference-transaction` are also self-provisioned by
`post-checkout` on its own next run if either is missing, so re-linking just
`post-checkout` after a fresh clone is normally enough — but link all three
explicitly for a brand-new onboarding rather than relying on that
self-healing to fire first. Use the **family** variant instead of generic
 only if the new project shares a long-lived shared HTTP MCP daemon with
 sibling repos (step 8/8a) — see `git-hooks/README.md` for the family
 variant's templated install (`git-hooks/family/*.sh.tmpl` +
 `git-hooks/generate-hooks.sh` + a real worked example at
 `git-hooks/families/kubernaut-family.vars`).

> **Gotcha**: these are plain POSIX shell hooks in `.git/hooks/`
> (or the repo's `core.hooksPath` equivalent, if set), not Cursor
> `hooks.json` entries — they run for *any* git client (command line,
> Cursor's own git integration, etc.), not just tool calls the agent makes.
> Verify with a smoke test after installing: run
> `"$d/.git/hooks/post-checkout"` directly and confirm exit code 0, then
> check `post-merge`/`reference-transaction` got self-provisioned (or link
> them explicitly per above).

## File Checklist

| File | Purpose |
|------|---------|
| `~/.engram/projects.toml` | Deployment-local project and source configuration |
| `docs/projects.toml.example` | Canonical configuration template |
| `launchd/io.vectorize.engram-ingest.plist` | Per-project native ingestion template (render with `scripts/engram-ingest-cutover.sh`) |
| `launchd/io.vectorize.engram-mcp.plist` | Native gateway service template |
| `cursor/projects/<project>.vars` | Template variables for cursor rule generation |
| `cursor/hindsight-memory.mdc.tmpl` | Shared template (do not edit per-project) |
| `cursor/generate-mdc.sh` | Generates .mdc from template + vars |
| `opencode.json` | OpenCode plugin and unified gateway routing |
| Each repo's `.serena/project.yml` | Per-repo Serena language-server registration (step 7); cannot be shared/symlinked, keyed by absolute path |
| `rust/crates/engram-ingest` | Native docs/issues/PDF/transcript ingestion |
| `~/.engram/runtime/native-instances.toml` | Native registry of project backends (step 8) |
| `[instances.*.backends.serena]` supervisor block (step 8a) | Rust gateway spawns one Serena per workspace; no Python multiplex service is installed |
| `docs/native-instances.toml.example` | Canonical native registry template with the Serena supervisor block |
| `docs/native-instances.python-rollback.toml.example` | Rollback-only URL relay for the documented soak window |
| `systemd/engram-serena-kubernaut-family.service` and `systemd/engram-serena-project-server.service` | (Optional, steps 8) Linux (`systemd --user`) analogs of the shared-daemon launchd plists above — see `docs/INSTALL-linux.md` step 9 |
| `git-hooks/generic/*.sh` | Self-healing plain git hooks, single-repo variant: restart stale gopls/serena processes on checkout/merge/rebase/reset (recommended, step 14) |
| `git-hooks/family/*.sh.tmpl` + `git-hooks/generate-hooks.sh` + `git-hooks/families/*.vars` | Templated variant for repos sharing a long-lived HTTP MCP daemon and restarting family services (optional, steps 8a/14) |
| `~/.engram/git-hooks/*.sh` | Per-machine install target: symlinks (generic) or `generate-hooks.sh` output (family) land here (step 14) |
| Each opted-in repo's `.git/hooks/{post-checkout,post-merge,reference-transaction}` | Symlinks into the installed git-hooks scripts above (step 14) |

## Isolation Guarantees

- **Banks**: Fully separate Hindsight banks per project (full variant); or a
  shared bank filtered by `tags` at recall/mental-model-creation time
  (tag-scoped variant — see Variants above)
- **Code index**: zvec-grep keeps a per-checkout `.zvec-grep` index; there is
  no shared pgvector code table. Cross-repo/tag-scoped lookup is scoped by
  workspace roots instead
- **Ingestion state**: one `engram_ingest` Postgres ledger, scoped by project;
  no CocoIndex/LMDB state exists
- **MCP routing**: One workspace route maps to the project's mounted TOML `instances` entry; the optional Kubernaut RCA backend is configured as data, not a new gateway branch
- **GitHub issues/PRs totals**: scoped per project via `issue_sources` (or the
  legacy `issues_repos`) in `~/.engram/projects.toml` — a project with no
  issue source (e.g. the no-issues-bank variant) contributes nothing to any
  total, rather than defaulting to one hardcoded repo
- **Shared**: `shared-memory` bank (behavioral corrections), Hindsight API instance, PostgreSQL
