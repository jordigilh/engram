# Installation Guide

> **Installing a prebuilt gateway?** GitHub Releases ship standalone
> `engram-mcp`, `engram-ingest`, and `engram-proxy` binaries for linux/amd64,
> linux/arm64, and macos/arm64, with SHA-256 checksums. See
> [`RELEASE-RUST-BINARIES.md`](RELEASE-RUST-BINARIES.md) for download,
> verification, and install steps.

> **On Linux/Fedora/RHEL?** This guide covers the macOS-native install
> (Hindsight runs as a bare process, no container). See
> [`INSTALL-linux.md`](INSTALL-linux.md) instead for the platform-specific
> steps (containerized Hindsight via Podman Quadlets and native Engram services
> via systemd) — the platform-agnostic sections below apply on both platforms,
> and that guide links back here for them.

## Prerequisites

- macOS (tested on Mac Studio M2 Max, 32GB RAM)
- [Rust 1.88+](https://rustup.rs/) when building from source, or install the
  prebuilt `engram-mcp`, `engram-ingest`, and `engram-proxy` binaries from
  [GitHub Releases](RELEASE-RUST-BINARIES.md)
- Hindsight `0.10.0` in its own Python environment (third-party; step 4)
- [uv](https://docs.astral.sh/uv/) for creating the Hindsight environment (step 4)
- Python 3.11+ as `python3` for the native service helper (it reads TOML with `tomllib`)
- [gh](https://cli.github.com/) — GitHub CLI for issue streams (`brew install gh && gh auth login`)
- [jq](https://jqlang.github.io/jq/) — JSON processor for MCP hook (`brew install jq`)
- Code search runs on the zvec-grep daemon (`:7999`)
- Google Cloud SDK (`gcloud`) with Application Default Credentials configured
- Vertex AI API enabled on your GCP project
- Claude models enabled on Vertex AI (Haiku 4.5 + Sonnet 4.6)
- OpenCode/OpenChamber (Cursor rules/hooks remain optional)

## 1. Clone the project

```bash
git clone https://github.com/jordigilh/engram.git
cd engram
git config core.hooksPath .githooks
```

## 2. Authenticate with Google Cloud

```bash
gcloud auth application-default login
```

## 3. Create the runtime directory and config

```bash
mkdir -p ~/.engram/logs
cp config.env.example ~/.engram/config.env
```

Edit `~/.engram/config.env` and fill in your GCP project ID:

```bash
$EDITOR ~/.engram/config.env
```

> **Important**: `~/.engram/config.env` contains runtime credentials, secrets,
> and LLM settings and stays local. Deployment paths, repositories, index policy,
> and RCA settings belong in `~/.engram/projects.toml`; neither populated file
> is committed to this repo.

## 4. Install Hindsight (native)

```bash
uv venv ~/.engram/hindsight-venv --python 3.13
uv pip install --python ~/.engram/hindsight-venv/bin/python \
  'hindsight-api==0.10.0'
```

This installs Hindsight with embedded PostgreSQL (pg0), local ONNX embeddings,
and local reranker in its own native Python environment. The separate venv is
intentional: Hindsight 0.10.0 requires a patched LiteLLM/protobuf combination
that cannot coexist with Engram's Vertex AI environment. Data persists at
`~/.pg0/instances/hindsight/data/`.

### Bound local reranking CPU

The example configuration sets
`HINDSIGHT_API_RERANKER_MAX_CANDIDATES=50`. Hindsight's upstream default is
300, but the local cross-encoder scores every candidate on the CPU before the
final token budget is applied. A cap of 50 keeps a useful reranking pool while
bounding latency and CPU for interactive, single-user recalls; it does not set
the final response count, which remains controlled by the recall budget and
token limit.

The cap is a deployment default, not a correctness requirement. Increase it
for workloads that need more recall from broad or ambiguous queries, or lower
it further when latency matters more than reranking depth. Apply the same
setting in `~/.engram/config.env` for an existing installation and restart
Hindsight after changing it. The Linux/container setup reads this same config
file; see [`INSTALL-linux.md`](INSTALL-linux.md).

### Recommended for always-on/multi-project setups: decouple Postgres

By default `hindsight-api` starts, stops, and health-checks its own embedded
Postgres (`pg0`) as part of its own process lifecycle. This is fine for a
quick single-user trial, but on a machine running `engram-ingest` too (which
shares this same Postgres instance/database for its native ledger and zvec
index state — see `defaults.pg_dsn` in `~/.engram/projects.toml`) and running `hindsight-api` as an unattended
launchd service (step 5), it couples Postgres's uptime to two independent
failure modes that have nothing to do with Postgres itself: a `pg0` liveness
check that can false-positive on a stale/reused PID, and any future script
that restarts `hindsight-api` (e.g. the nightly heap-reclaim swap in step 5)
being unable to `launchctl bootstrap` without an active GUI session. Both of
these took Postgres down within the same week on the reference deployment —
see [docs/findings/2026-08.md](findings/2026-08.md).

To run Postgres as its own independently-supervised launchd job instead
(same binary, same data directory — no data migration):

```bash
# Stop the pg0-managed instance first (only if hindsight-api/pg0 already
# started it once, e.g. after step 4 or an earlier run of ./start.sh):
~/.pg0/installation/*/bin/pg_ctl -D ~/.pg0/instances/hindsight/data stop -m fast

sed "s|__HOME__|$HOME|g" launchd/io.vectorize.hindsight.postgres.plist \
    > ~/Library/LaunchAgents/io.vectorize.hindsight.postgres.plist

launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/io.vectorize.hindsight.postgres.plist
```

Then add this to `~/.engram/config.env` so `hindsight-api` connects to it
directly instead of trying to manage `pg0` itself (see the comment above this
var in `config.env.example` for the full rationale):

```bash
HINDSIGHT_API_DATABASE_URL=postgresql://hindsight:hindsight@localhost:5432/hindsight
```

Restart `hindsight-api` (step 5) after adding this so it picks up the new
value. Omit this var entirely to keep using pg0-embedded's default
self-managed behavior.

## 5. Start the service

```bash
./start.sh
```

This sources `~/.engram/config.env` and runs the native `hindsight-api` binary.

> **Important**: Use `./start.sh` for development OR launchd for production.
> Do not run both simultaneously — they bind the same port (8888).

For production, install as a launchd service (auto-start on login, auto-restart
on crash). First install the shared env wrapper — **every** launchd plist that
runs a process needing LLM config (`hindsight-api` and the optional
`hindsight-blue-green-restart.sh` job) launches through this wrapper
instead of having deployment-specific credentials or project IDs baked into
the plist:

```bash
cp with-config-env.sh ~/.engram/with-config-env.sh
chmod +x ~/.engram/with-config-env.sh
```

> **Why not hardcode it into the plist?** `~/.engram/config.env` and
> `~/.engram/projects.toml` are the only places these deployment values should
> live — plists under `launchd/` are committed to this (public) repo, so nothing
> project/LLM-specific gets baked in at generation time. `with-config-env.sh`
> sources `config.env` fresh into the process
> environment every time launchd starts the job, so it's read once, in one
> place, always current. See [FINDINGS.md](FINDINGS.md) 2026-07-27 for the
> production incident this replaced (launchd jobs silently running against a
> nonexistent placeholder GCP project because the value was missing from their
> environment entirely).

`hindsight-api` runs as a **blue/green pair** behind a small always-on proxy,
not as a single service — this is what lets the nightly heap-reclaim restart
(step 15 below) happen without ever dropping the gateway-backed MCP connection to port
8888 (see [FINDINGS.md](FINDINGS.md) 2026-08-02 for why). If the native
binaries are not installed yet, complete step 9 now, then return here. Install
the proxy and swap script, then install all three plists (proxy + both colors):

```bash
mkdir -p ~/.engram/bin
# Source build (step 9):
install -m 0755 rust/target/release/engram-proxy ~/.engram/bin/engram-proxy
# Prebuilt release instead:
# install -m 0755 /usr/local/bin/engram-proxy ~/.engram/bin/engram-proxy
ln -sf "$(pwd)/hindsight-blue-green-restart.sh" ~/.engram/hindsight-blue-green-restart.sh
mkdir -p ~/.engram/state

for name in proxy service-blue service-green; do
  sed "s|__HOME__|$HOME|g" \
      "launchd/io.vectorize.hindsight.${name}.plist" \
       > "$HOME/Library/LaunchAgents/io.vectorize.hindsight.${name}.plist"
done

# "blue" (internal port 18888) is the initial active color.
echo 18888 > ~/.engram/state/active-backend.port

launchctl load ~/Library/LaunchAgents/io.vectorize.hindsight.service-blue.plist
launchctl load ~/Library/LaunchAgents/io.vectorize.hindsight.proxy.plist
```

> **Why not just one `service.plist`?** A single process bound directly to
> 8888 means the nightly restart has to unbind that port for the ~15-20s it
> takes to come back up — and an HTTP MCP client doesn't auto-retry
> after a drop, so every restart silently disabled the hindsight MCP tools
> until a manual reload. With the proxy owning 8888 permanently and
> `hindsight-blue-green-restart.sh` starting a fresh instance on the
> *standby* color, health-checking it, and only then flipping traffic over,
> port 8888 never refuses a connection — see
> [FINDINGS.md](FINDINGS.md) 2026-08-02.

> **Note on model names**: Sonnet 4.6 must be specified WITHOUT a version suffix on the
> global endpoint. Haiku 4.5 works with `@20251001`.

### Optional: nightly heap-reclaim restart

`hindsight-api`'s Python heap grows unbounded over a long-lived process
(see [FINDINGS.md](FINDINGS.md) 2026-06-26) — a periodic restart is the
practical fix. Install the swap job to run nightly at 1 AM:

```bash
sed "s|__HOME__|$HOME|g" launchd/io.vectorize.hindsight.restart.plist \
    > ~/Library/LaunchAgents/io.vectorize.hindsight.restart.plist

launchctl load ~/Library/LaunchAgents/io.vectorize.hindsight.restart.plist
```

This runs `hindsight-blue-green-restart.sh` (installed in step 5 above), not
a raw `pkill` — see that step's note for why.

## 6. Verify

```bash
curl -s http://localhost:8888/health | python3 -m json.tool
# Expected: {"status": "healthy", "database": "connected"}
```

Test a retain + recall cycle:

```bash
# Retain a fact
curl -s -X POST http://localhost:8888/v1/default/banks/shared-memory/memories \
  -H "Content-Type: application/json" \
  -d '{"items": [{"content": "Always use table-driven tests in Go with t.Run subtests."}]}'

# Recall it
curl -s -X POST http://localhost:8888/v1/default/banks/shared-memory/memories/recall \
  -H "Content-Type: application/json" \
  -d '{"query": "Go testing best practices"}' | python3 -m json.tool
```

## 7. Configure OpenCode

Configure the OpenCode plugin and unified Engram gateway as described in
[`OPENCODE.md`](OPENCODE.md). Keep one project-scoped gateway route and let the
plugin own the backend connections.

## 8. Install Cursor rule

```bash
mkdir -p ~/.cursor/rules
cp cursor/hindsight-memory.mdc ~/.cursor/rules/
```

The included rule is tuned for kubernaut/Go development. For other projects,
customize it — see [Customizing the Rule](#customizing-the-rule) below.

Because this copy step is manual, the deployed `~/.cursor/rules/hindsight-memory.mdc`
and this repo's `cursor/hindsight-memory.mdc` can silently drift apart if one is
edited without the other. The old `check-rule-sync.py` drift checker was removed
with the Python package in #308; redeploy the canonical file after editing it.

## 9. Install the native Engram binaries

Build from source, or install the verified release assets (see
[`RELEASE-RUST-BINARIES.md`](RELEASE-RUST-BINARIES.md)):

```bash
cargo build --manifest-path rust/Cargo.toml --release --locked \
  -p engram-mcp -p engram-ingest -p engram-proxy
mkdir -p ~/.engram/bin
install -m 0755 rust/target/release/engram-mcp ~/.engram/bin/
install -m 0755 rust/target/release/engram-ingest ~/.engram/bin/
install -m 0755 rust/target/release/engram-proxy ~/.engram/bin/
~/.engram/bin/engram-mcp --version
~/.engram/bin/engram-ingest --version
~/.engram/bin/engram-proxy --version
```

The Rust gateway owns Serena supervision; there is no Python supervisor to
install. Configure `[instances.*.backends.serena]` in
`~/.engram/runtime/native-instances.toml` as shown in
[`NEW_PROJECT_SETUP.md`](NEW_PROJECT_SETUP.md#8a-optional-native-repo-families-only-give-every-family-repo-full-readwrite-via-the-rust-serena-supervisor).

The soaked rollback artifact under `~/.engram/venv`,
`~/.engram/runtime/python-rollback-src`, and
`scripts/serena-cutover-artifact.sh` remains only until **2026-12-11**. It is
not installed or needed on a fresh deployment.

## 10. Schedule always-on services with launchd

The always-on services are Hindsight, `engram-proxy`, `engram-mcp`, native
`engram-ingest` per project, and the zvec-grep daemon. Retain maintenance
outside the ingestion service is intentionally on-demand; there is no Python
learning or flow job. Mental models are generated by the agent from recalled
evidence and stored with the manual mental-model writer; the gateway does not
expose Hindsight's LLM-backed reflection tools.

Install the gateway:

```bash
sed "s|__HOME__|$HOME|g" launchd/io.vectorize.engram-mcp.plist \
  > ~/Library/LaunchAgents/io.vectorize.engram-mcp.plist
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/io.vectorize.engram-mcp.plist
```

Per-project ingestion is enabled in step 16, after the project is configured.

The native zvec-grep daemon (`io.vectorize.zvec-grep-native`) is another
always-on service. It runs on zg's default home (`$HOME/.zvec-grep`) and
deliberately does not set `ZVEC_GREP_HOME`, so every CLI caller reaches the same
daemon. Install and verify it with `engram-zvec-grep-native install` /
`engram-zvec-grep-native verify`; it is an error to export a private `ZVEC_GREP_HOME` in any wrapper, because CLI callers and the service then resolve different state.

The shipped launchd template sets `ZVEC_GREP_EMBEDDING=local/potion-code-16m-v2` so every code index uses one model. A shared model lets a near-commit worktree seed its index by copy-on-write from a sibling instead of rebuilding, and stops new indexes from falling back to a language-specific transformer. Existing indexes keep their stored model until an explicit `zg --index --rebuild --embedding local/potion-code-16m-v2`. Documentation RAG is owned by `engram-ingest`, not this daemon.

## 11. Ingest project documentation (Knowledge RAG)

Documentation is owned by the project's native `engram-ingest` service. Add the
project table and `[[projects.<project>.sources]]` entries to
`~/.engram/projects.toml`, then run a one-shot backfill before relying on the
resident service:

```bash
# Direct invocations need the provider tokens in the environment.
export GITHUB_TOKEN="${GITHUB_TOKEN:-$(gh auth token)}"
# export JIRA_API_TOKEN=...  # when a Jira stream is configured

~/.engram/bin/engram-ingest run \
  --project <project> --config ~/.engram/projects.toml \
  --once --drain-timeout 120
```

`--once` exits non-zero if a source was skipped or guarded, so a mounted-root
typo cannot look like a clean backfill. Do not use a standalone importer for
the normal deployment path.

## 12. Ingest issues (Knowledge RAG)

Issue ingestion is owned by the same native `engram-ingest` service. Configure
`[[projects.<project>.issue_sources]]` (GitHub, Jira, discussions, or boards)
and provider tokens, then follow
[`ISSUE_INGESTION.md`](ISSUE_INGESTION.md) for the one-shot backfill, service
installation, and verification procedure.

## 13. Create mental models (Knowledge Graph)

Mental-model content is authored by the agent. The gateway keeps model listing
and retrieval available, but does not expose Hindsight's LLM-backed creation or
refresh delegation. Recall the relevant facts, generate the complete Markdown,
and call the appropriate manual writer:

- `docs_manual_mental_model` for a docs bank
- `issues_manual_mental_model` for an issues bank

Pass a stable `model_id` and complete `content`; include project tags and a
`source_query` when useful. The writer replaces the prior manual document and
does not invoke Hindsight's synthesis backend.

## 14. Configure code intelligence

Type-aware code intelligence is provided by the gateway's Serena backend through
the OpenCode plugin. Do not configure a separate `gopls` entry; see
[OpenCode Integration](OPENCODE.md).

## 15. Install the observability hook

This hook logs MCP calls through the Engram gateway for effectiveness monitoring:

```bash
mkdir -p ~/.cursor/hooks
cp cursor/hooks/log-mcp-calls.sh ~/.cursor/hooks/
chmod +x ~/.cursor/hooks/log-mcp-calls.sh
sed "s|__HOME__|$HOME|g" cursor/hooks.json > ~/.cursor/hooks.json
```

## 16. Native ingestion Setup (macOS launchd)

Native `engram-ingest` replaces the retired Python/CocoIndex flows for docs,
PDFs, issues, discussions, boards, and transcripts. Code search is zvec-grep.

### Configure and backfill

Copy [`projects.toml.example`](projects.toml.example) to
`~/.engram/projects.toml`, add one `[projects.<project>]` table plus a
`[[projects.<project>.sources]]` record for each repository/workspace, then run
a one-shot backfill:

```bash
export GITHUB_TOKEN="${GITHUB_TOKEN:-$(gh auth token)}"
# export JIRA_API_TOKEN=...  # when a Jira stream is configured

~/.engram/bin/engram-ingest run \
  --project <project> --config ~/.engram/projects.toml \
  --once --drain-timeout 120
```

This processes all existing docs, PDFs, and transcript sources. A second run
reconciles by content hash and re-emits only changed documents. The default
scan interval is 300 seconds; `git_sync = true` opts a project into native
pulls when the service passes `--git-sync-project`.

Issue streams are configured in the same file with
`[[projects.<project>.issue_sources]]`; see
[`ISSUE_INGESTION.md`](ISSUE_INGESTION.md).

### Install the launchd service (continuous sync)

```bash
scripts/engram-ingest-cutover.sh --project <project> --enable \
  --python-already-retired
```

The helper installs `~/.engram/run-engram-ingest.sh`, renders
`~/Library/LaunchAgents/io.vectorize.engram-ingest.<project>.plist`, and
bootstraps it. Use `--render-only` to inspect the rendered unit first. On Linux,
use the same helper; it renders
`~/.config/systemd/user/engram-ingest-<project>.service`.

### Verify

```bash
launchctl print "gui/$(id -u)/io.vectorize.engram-ingest.<project>"
tail -20 ~/.engram/logs/engram-ingest-<project>-stderr.log
```

You should see the startup reconciliation summary, per-source scan results, and
per-stream issue poll results. See
[`ISSUE_INGESTION.md`](ISSUE_INGESTION.md) for stream-specific failures.

> **Onboarding additional projects**: add a table to
> `~/.engram/projects.toml` and render the generic native service. Do not add
> project modules, Python entrypoints, symlinks, or source-code registry
> branches. See [NEW_PROJECT_SETUP.md](NEW_PROJECT_SETUP.md) for the full
> walkthrough.

## 17. Install the OpenCode/OpenChamber plugin

The production plugin is a pinned, self-contained GitHub Release artifact. Do
not point production OpenCode at the Engram checkout.

Install the exact release after it has been published:

```bash
scripts/install-opencode-plugin 0.1.3
```

The installer downloads the release tarball and its SHA-256 sidecar, verifies
the checksum, and installs the artifact under:

```text
~/.engram/opencode-plugins/engram-opencode-plugin-0.1.3
```

Replace the placeholder path in
[`deploy/opencode-plugin.production.jsonc`](../deploy/opencode-plugin.production.jsonc)
with that absolute path, then apply that `plugins` entry to the active global
OpenCode configuration at `~/.config/opencode/opencode.jsonc`. OpenCode does
not load the tracked deployment template automatically. Remove the old
singular `plugin` tuple that points into the checkout, preserve the other global
plugin entries and repository mappings, and set `pluginArtifact.version` and
`pluginArtifact.source: "github-release"` to match the installed release.
The full update, rollback, and startup-verification procedure is in
[OpenCode Integration — Plugin distribution](OPENCODE.md#plugin-distribution).

For local plugin development only, use the explicit checkout override:

```bash
scripts/opencode-plugin-dev
```

This sets `source: "local-checkout"` and must not replace the production path.

## 18. Reload the client

Reload the OpenCode/OpenChamber host after changing the gateway route, plugin,
rule, or hook configuration.

## Verification

After restarting the OpenCode/OpenChamber host, open a new chat. The agent
should now call `recall_memory` before responding.

To inspect current usage and ingestion health:

```bash
tail -20 ~/.engram/logs/gateway-calls.jsonl
tail -20 ~/.engram/logs/engram-ingest-<project>-stderr.log
```

See [METRICS.md](METRICS.md) for the current log fields and the historical
effectiveness definitions. The Python `engram-nightly-learn` and
`engram.maintenance.report` commands no longer exist.

## Running the Test Suite

The runtime is Rust. Run the workspace gates from the repository root:

```bash
cargo fmt --manifest-path rust/Cargo.toml --all --check
cargo clippy --manifest-path rust/Cargo.toml --all-targets --locked -- -D warnings
cargo test --manifest-path rust/Cargo.toml --all --locked
```

The Postgres-backed `engram-ingest` harnesses need a disposable database whose
name contains `test`; see [`rust/crates/engram-ingest/README.md`](../rust/crates/engram-ingest/README.md).
CI runs the same Rust gates plus the Bun plugin suite.

---

## Troubleshooting

### Service won't start
```bash
launchctl list | grep hindsight
tail -50 ~/.engram/logs/hindsight-stderr.log
```

### Recall returns empty results
The memory bank needs at least one retained item. Run
`engram-ingest run --project <project> --once`, or retain a test memory through
the Hindsight API.

### Retain fails with "Could not resolve project_id"
Ensure `defaults.gcp_project` is set in `~/.engram/projects.toml`, or set
`VERTEXAI_PROJECT` and `GOOGLE_CLOUD_PROJECT` in `~/.engram/config.env`.

### Reflection is unavailable
This is expected. The gateway does not expose Hindsight's Vertex-backed
`reflect`, `create_mental_model`, or `refresh_mental_model` operations. Recall
the relevant facts, generate and review the complete Markdown manually, then
store it with `docs_manual_mental_model` or `issues_manual_mental_model`.

### `zg` says the server is stopped but 127.0.0.1:7999 answers

Check that the CLI and the daemon use the same home. The native job resolves
state from `$HOME/.zvec-grep` with no `ZVEC_GREP_HOME`; a shell or wrapper that
exports a private home is looking at a different instance. The service and every CLI caller must resolve the same home.

If the job cannot start because a lock keeps a dead pid, stop the job and run
`engram-zvec-grep-native lock-repair --confirm-dead-lock`. The legacy path is
refused there on purpose; it is not this tool's state to repair.

### Which color is currently active?
```bash
cat ~/.engram/state/active-backend.port   # 18888 = blue, 18889 = green
launchctl list | grep hindsight.service-      # the loaded one is active
```

### ADC token expired
```bash
gcloud auth application-default login
# Restart whichever color is currently active (see above), e.g.:
launchctl kickstart -k gui/$(id -u)/io.vectorize.hindsight.service-blue
```

### Manually force a blue/green swap
```bash
~/.engram/hindsight-blue-green-restart.sh
tail -20 ~/.engram/logs/blue-green-restart.log
```

---

## Upgrading

```bash
uv pip install --python ~/.engram/hindsight-venv/bin/python 'hindsight-api==0.10.0'
~/.engram/hindsight-blue-green-restart.sh
```

The blue/green swap above starts the new package version on the standby
color, health-checks it, then cuts over — so the upgrade itself never drops
the gateway-backed client connection either.

Verify after upgrade:

```bash
curl -s http://localhost:8888/health | python3 -m json.tool
```

---

## Customizing the Rule

The included `hindsight-memory.mdc` rule is tailored for kubernaut (a Go operator
project with zvec-grep search and gateway-provided Serena). Adapt it for your own project
by copying one of the ready-made examples below and tweaking the domain triggers.

### Ready-made examples

Example rules live in `cursor/examples/`. Each is a complete, copy-ready `.mdc`
file with the planning gate, mid-session re-recall, and phase-based triggers
already wired in:

| Example | Stack | File |
|---------|-------|------|
| Go operator | Go, K8s, CRDs, Serena, zvec-grep | [`cursor/examples/go-operator.mdc`](../cursor/examples/go-operator.mdc) |
| Python web app | Python, Django/Flask/FastAPI, zvec-grep | [`cursor/examples/python-web.mdc`](../cursor/examples/python-web.mdc) |
| Rust systems | Rust, unsafe, traits, crates, zvec-grep | [`cursor/examples/rust-systems.mdc`](../cursor/examples/rust-systems.mdc) |
| TypeScript/React | TS, React, components, hooks, zvec-grep | [`cursor/examples/typescript-react.mdc`](../cursor/examples/typescript-react.mdc) |
| Minimal | Any stack (language-agnostic), zvec-grep | [`cursor/examples/minimal.mdc`](../cursor/examples/minimal.mdc) |

**To install an example:**

```bash
# Copy to your global Cursor rules (applies to all projects)
cp cursor/examples/python-web.mdc ~/.cursor/rules/hindsight-memory.mdc

# Or copy to a specific project (applies only to that repo)
mkdir -p /path/to/your/project/.cursor/rules
cp cursor/examples/python-web.mdc /path/to/your/project/.cursor/rules/hindsight-memory.mdc
```

### What each example includes

Every example rule has these sections, which reflect empirical findings from
the kubernaut project:

1. **When to recall (MUST)** — domain-specific triggers for first-turn recall
2. **Before planning or implementing (MANDATORY GATE)** — forces a recall of
   project methodology before any plan is proposed. This prevents the agent from
   defaulting to generic patterns instead of your established conventions
3. **Mid-session re-recall** — triggered after ~20 agent turns or after context
   summarization. Empirical data showed 61% of corrections occur in the second
   half of sessions, largely due to summarization silently dropping recalled
   conventions
4. **Code search via zvec-grep** — directs the agent to use `zvec_grep_search`
   for semantic code exploration (finding code by concept/meaning) instead of
   relying on Grep/SemanticSearch. engram-ingest is ingestion-only.
5. **Phase-based triggers** — recall the right bank or call `zvec_grep_search`
   when transitioning to a new phase (planning, testing, API design, debugging,
   code exploration, refactoring)
6. **Skip criteria** — prevents recall spam on trivial follow-ups
7. **Do NOT retain** — blocks in-session retain calls (extraction is an explicit maintenance action)

### Adapting an example

When customizing, change:

1. **Domain triggers** — replace language/framework mentions with your stack
2. **Banks** — adjust the project banks configured in `projects.toml`
   (`<project>-docs` and `<project>-issues` when those sources are enabled)
3. **Phase-based queries** — tailor query focus to your project's terminology
   (e.g., "pytest fixtures" vs "table-driven tests")
4. **Language tooling** — select the project language for the gateway's Serena
   backend; do not add a separate client MCP entry

### Key principles

- **Be specific about triggers** — generic rules get ignored; domain-specific
  triggers (language, framework, problem type) get followed
- **Include the planning gate** — without it, the agent will propose plans
  based on generic knowledge rather than your project's methodology
- **Include mid-session re-recall** — long sessions lose context to
  summarization; re-recalling counteracts this
- **Include skip criteria** — prevents recall spam on trivial interactions
- **One rule file** — don't split across multiple `.mdc` files; `alwaysApply: true`
  means it's always loaded

---

## Uninstall

```bash
# Stop and remove all launchd services
launchctl unload ~/Library/LaunchAgents/io.vectorize.hindsight.service-blue.plist
launchctl unload ~/Library/LaunchAgents/io.vectorize.hindsight.service-green.plist
launchctl unload ~/Library/LaunchAgents/io.vectorize.hindsight.proxy.plist
launchctl unload ~/Library/LaunchAgents/io.vectorize.hindsight.restart.plist
launchctl unload ~/Library/LaunchAgents/io.vectorize.engram-mcp.plist

# Unload every per-project ingestion job before deleting its plist.
for plist in ~/Library/LaunchAgents/io.vectorize.engram-ingest.*.plist; do
  [ -e "$plist" ] || continue
  launchctl bootout "gui/$(id -u)" "$plist" 2>/dev/null || true
done

launchctl unload ~/Library/LaunchAgents/io.vectorize.hindsight.*.plist
rm ~/Library/LaunchAgents/io.vectorize.hindsight.*.plist
rm ~/Library/LaunchAgents/io.vectorize.engram-*.plist

# Remove only the native zvec-grep plist this tool installed. Its state,
# workspaces.json, backups and indexes are preserved; the command prints them.
engram-zvec-grep-native uninstall

# Remove data and runtime
rm -rf ~/.engram ~/.pg0

# Remove optional Cursor rule/hook integration
rm ~/.cursor/rules/hindsight-memory.mdc
rm ~/.cursor/hooks.json
rm -rf ~/.cursor/hooks/log-mcp-calls.sh

```
