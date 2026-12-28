# Native Engram MCP runtime

This Cargo workspace implements issue
[#211](https://github.com/jordigilh/engram/issues/211) slices 1 and 2 in the
`engram-mcp` crate: MCP lifecycle plus HTTP backend routing and catalog parity.
Gateway parity (#224) is closed: `engram-mcp` serves `127.0.0.1:8898` under
launchd. The resident topology is Rust: `engram-mcp` (gateway and Serena
workspace supervisor), `engram-ingest` (docs/issues/PDF/transcripts), and
`engram-proxy` (Hindsight :8888). Serena, Hindsight, zvec-grep, and Postgres
remain external services; the Engram Python package and venv are retired
([#232](https://github.com/jordigilh/engram/issues/232)).
Rust 1.88+ is required (the HTTP client stack's ICU dependencies).

### Serena workspace supervisor configuration

The supervisor keeps using the existing `[instances.*.backends.serena]` table;
only the process owner changes. `allowed_roots` gate every `?workspace`
request on the route, so list each checkout the route serves. A fixed
`--project` value is rejected: use `{workspace}` (or omit `--project` and let
the adapter activate the workspace).

```toml
[instances."my-project".backends.serena]
kind = "http"
workspace_routing = true
command = "/path/to/serena"
args = ["start-mcp-server", "--transport", "streamable-http", "--port", "{port}", "--project", "{workspace}"]
allowed_roots = ["/path/to/my-project", "/path/to/another-checkout"]
port_base = 19000
idle_ttl_s = 1800
max_processes = 3
# Optional (#353): per-call availability-wait bound and restart-loop
# fail-fast threshold. Omitted values select one full restart+warmup cycle
# and 3 consecutive failed starts.
# call_wait_timeout_s = 60
# restart_loop_threshold = 3
```

Optional `prewarm_roots` (issue #355) narrows startup prewarm without touching
authorization. By default (key absent) every `allowed_roots` entry is prewarmed
at startup up to `max_processes`. List the roots that should receive a startup
instance instead:

```toml
prewarm_roots = ["/path/to/my-project"]
```

An empty list (`prewarm_roots = []`) disables startup *workspace* prewarm
entirely, for families that develop only on ephemeral linked worktrees and
keep canonical checkouts as authorization boundaries. (The `tools/list`
catalog probe still spawns its upstream at startup — on the first root in
the allowlist when `prewarm_roots` is nonempty, otherwise the first
allowed root — so the probe never spends the process budget on an
excluded root; that probe is not part of workspace prewarm.) Every entry
must also appear in `allowed_roots` (startup fails closed otherwise). The
key is prewarm-only:
`allowed_roots` still gates every `?workspace` request, and an excluded root
spawns on demand at the first tool call. Excluded roots do not count against
the prewarm budget — the allowlist filters before the `max_processes` cap is
applied. Adding the field changes `SerenaSupervisorSpec`'s
deployment fingerprint, so the first config reload after upgrading stands up a
fresh shared supervisor (one-time on upgrade).

To roll back during the #289 soak window, remove
`command`/`args`/`allowed_roots` and set
`url = "http://127.0.0.1:8893/mcp/my-project"` after restoring the Python
multiplex artifact. The complete procedure is in
[`../docs/SERENA_MULTIPLEX_CUTOVER.md`](../docs/SERENA_MULTIPLEX_CUTOVER.md).

Parity gate before cutover (from the repository root):

```bash
cargo test --manifest-path rust/Cargo.toml -p engram-mcp \
  --test serena_parity --locked -- --ignored --nocapture
```

The test starts the Python multiplex and the `engram-mcp` binary on free
ports, replays all 17 tools plus the overflow and `tools/list` cases, and fails
on any unexplained diff or a read-tool normalized identity below 95% (current fixture: 10/10, 100%).

## Scope

Implemented:

- MCP lifecycle: `initialize`, notifications, `tools/list`, `DELETE`,
  cancellation, session isolation, bounded sessions, Origin/Host validation.
- Registry loading from `instances.toml`: HTTP backends, legacy `endpoint`,
  full validation, insertion order preserved.
- HTTP backend adapter: one-shot MCP sessions, JSON/SSE parsing, read-only
  retry policy, workspace query forwarding.
- stdio backend adapter via the official `rmcp` client: one long-lived child
  per adapter, a minimal child environment, serialized calls, one restart/retry
  for read tools (writes surface `outcome_unknown` instead of replaying),
  bounded tool pagination, `shared_key` reuse across projects, catalog prewarm,
  and `rmcp`'s graceful stdio shutdown. `timeout_seconds` is parsed for config
  compatibility but not enforced for stdio (Python parity).
- Catalog aggregation and filtering: backend prefixes, collision
  qualification, per-backend allowlists, Serena `search_for_pattern`
  passthrough, and managed zvec freshness arguments on schema-accepting search
  tools only (graph/lifecycle tools receive unchanged arguments). The internal
  `zg` test backend still exercises the zvec-backed alias. 2026-12-27: the
  agent-visible catalog is engine-agnostic — `apply_public_tool_names`
  renames `zvec_grep_search`→`search_code`, the graph tools to
  `callgraph_*`/`codegraph_*`, and leaves raw `zvec_grep_rg` routable but
  unadvertised so `search_for_pattern` is the only literal-search surface.
- Hindsight scope enforcement, gateway-owned manual mental-model writer, and
  automatic `docs_manual`/`issues_manual` synthesis.
- Best-effort concurrent catalog prewarm after the listener binds; `tools/list`
  refreshes and replaces the cache, `tools/call` routes from it.
- Rust-owned Serena supervisor and per-workspace routing (#286):
  `[instances.*.backends.serena]` with `command`/`args` templates
  (`{workspace}`, `{port}`) and `allowed_roots` spawns one Serena process per
  workspace, authorizes exact roots and registered linked Git worktrees, binds
  each downstream session to one canonical workspace (409 on conflict),
  serializes `activate_project` + scoped calls when the process is not pinned
  with `--project`, retries read tools once after upstream session loss, retries any tool once
  after "No active project" or a pre-dispatch HTTP 408/425/429, and never
  replays a write after uncertain dispatch (`outcome_unknown`), allocates
  ports from `port_base`, enforces `idle_ttl_s`/`max_processes` (LRU), and
  reaps whole process groups on eviction/stop. The existing `url` relay to the
  Python multiplex remains as the rollback path.
- Rust freshness barrier and typed invalidation errors (#287):
  `serena_freshness.rs` adds the per-workspace FIFO admission gate, bounded
  worktree probe (resolved HEAD, index/HEAD/ref locks), epoch + runtime
  generation CAS, a shared `flock` write barrier shared with the invalidation
  git hooks, post-call settle (`workspace_flushing` for reads,
  `outcome_unknown` for writes), durable spool-event drain with tombstones and
  dedup, and startup reconciliation. Optional config keys under
  `[instances.*.backends.serena]`: `invalidation_spool_dir`, `barrier_dir`
  (defaults to `<spool>/.barrier`), `settle_s`, `activation_deadline_s`,
  `queue_timeout_s`, `barrier_timeout_s`, `readiness_timeout_s`,
  `readiness_symbol`, and `readiness_file`. Freshness admission/probing is enabled only when
  `invalidation_spool_dir` is configured (matching the Python multiplex), and
  enabling it requires `readiness_symbol` or `readiness_file`; startup fails
  closed otherwise. `activation_deadline_s` is floored to
  `ready_timeout_s + TERMINATE_GRACE (5 s) + settle_s + 5 s` so a cold spawn
  and the configured settle delay fit inside the activation budget. A planned supervisor recycle maps to a
  runtime-generation bump so a lost upstream is never served as ready.
- Bounded Serena call waits, honest retry budgets, and restart-loop
  fail-fast (#353): a caller queued behind a restarting/warming workspace
  instance fails fast with a retryable `workspace_flushing` (503) envelope
  whose `Retry-After` is the resolved per-call wait budget instead of
  hanging through restart cycles. Optional config keys under
  `[instances.*.backends.serena]`: `call_wait_timeout_s` (default
  `max(explicit, ready_timeout_s + TERMINATE_GRACE (5 s) + settle_s + 5 s)`
  — one full restart+warmup cycle; a budget smaller than one spawn is
  unexpressible by design) and `restart_loop_threshold` (default 3
  consecutive failed starts). The budget is a *wait* bound on availability —
  the per-workspace key lock, the activation lock, and the cold-spawn
  pre-check — not an end-to-end latency bound: the warm fast path never
  consults it, and an in-flight spawn is never cancelled (the pre-check
  runs before port allocation, refusing only callers that cannot afford one
  spawn). The restart-loop refusal is a cooldown (`ready_timeout_s +
  TERMINATE_GRACE + 5 s`), not a latch: after it elapses exactly one
  budgeted spawn attempt is permitted (prewarm keeps the historical
  always-attempt form), its failure re-arms the window, and a
  successful start clears the accounting. Only budgeted callers count
  toward the threshold — explicit `Spawn`/`NotReady` returns, plus
  young deaths observed at the entry fast path (#363: an entry younger
  than the restart window dying is a start that readiness already
  blessed and lost). A young death leaves a per-workspace marker that
  survives removal paths and call boundaries: a replacement spawning
  cleanly inside one restart window does not clear the cycle's
  accounting, while an entry that survives past the window clears the
  marker and the carried failure count (a proven healthy run
  interrupts the consecutive-failure accounting) — its eventual death
  is normal lifecycle. Cancellation
  rollbacks, `NoPortAvailable`, `Starting`, `EvictionRefused`, and
  `Stopped` never count. The threshold counts
  failed *start attempts*, not client calls: one call against a broken
  upstream spans several internal start attempts and can trip the
  cooldown on its own. Young deaths are preserved across removal paths
  on budgeted callers — the entry fast path and the cap-pressure
  reclaim of another workspace's exited young entry both record the
  pending observation; unbudgeted sweeps (`evict_idle`, watchdog) and
  the liveness-probe recycle of a hung listener stay exempt from
  counting. The gate is consulted only once the warm fast
  path cannot serve, so a healthy warm entry is never refused by
  accounting.
  Wait-path enforcement parity: bounded — `tools/call` on both the
  freshness and non-freshness Serena routes, and the `tools/list`
  catalog lane (#363, see below); unbounded by design — startup
  workspace prewarm (`ensure`), `stop()`, and lifecycle sweeps (the
  workspace auth check is separately bounded by `auth_timeout_s`). The
  freshness path's `recycle_checked` key-lock wait is bounded by the
  same call-wait budget (#363): a peer's in-flight spawn cannot stall
  the recycle, and a refused caller never tears anything down. One
  pre-existing exception stands: a teardown that outlasts the grace
  credited by the relaxed post-teardown budget can leave the
  replacement lease refused after the removal (bounded and honest —
  covered by
  `a_teardown_longer_than_the_relaxed_cost_is_still_refused`; crediting
  arbitrary measured teardown time would let replacement spawning
  exceed the documented call-wait bound).
  Both new budgets are carried verbatim through the typed envelope
  (`retry_after_ms`) and the `Retry-After` header. Both are upper bounds —
  one full recovery cycle, never shorter than actual recovery — not ETAs:
  a caller refused just before a window expires is still told the full
  budget.
- Bounded `tools/list` catalog lane (#363): the Serena adapter's catalog
  probe (`list_tools`) takes a catalog-flavored wait budget (same
  resolution as the tool-call path) instead of the historical unbounded
  lease, so a cycling catalog workspace fails fast with a typed,
  retryable `workspace_flushing` error carrying the honest retry budget,
  and the `tools/list` response serves the remaining catalog explicitly
  degraded — the freshness envelope's `backend_errors` names the probe
  with the retry hint rather than blocking the serialized refresh chain
  or answering with silence. The catalog lane counts failed starts and
  consults the restart-loop gate exactly like a tool call (the same
  cooldown-window conjunction, at most one spawn attempt per window per
  requester budget): a permanently-latched probe would leave a
  never-fetched catalog unrecoverable until a gateway restart, because
  unroutable Serena tools cannot reach the tool-call lane that clears it
  (CodeRabbit, PR #364). Post-heal recovery latency is bounded by one
  cooldown window. Residuals, accepted and
  documented: the `refresh_lock` wait itself stays unbudgeted (a
  `tools/list` queued behind another backend's hung `list_tools` waits;
  every other HTTP backend's fetch is HTTP-timeout bounded; stdio
  backends are not — `timeout_seconds` is not enforced for stdio, as
  noted above), and each
  cold/degraded catalog refresh may cost up to one spawn cycle
  (`call_wait_timeout_s`) while serialized behind `refresh_lock`. The
  startup catalog probe shares this budgeted lane; startup *workspace*
  prewarm keeps the unbudgeted always-attempt form.
- Typed `-32002` envelopes: upstream `workspace_unbound` (409) and
  `workspace_flushing` (503 + `Retry-After`) are relayed unchanged;
  `outcome_unknown` (409, non-retryable) is gateway-owned for
  transport-uncertain writes. `workspace_auth_timeout` is defined for future
  authorization paths.
- Freshness envelope `_meta.engram_freshness` on `tools/list` and successful
  `tools/call` results: project, workspace, catalog generation/state, refresh
  time, and per-backend errors.
- Bounded session state: 30-minute idle TTL, 256 sessions per project with
  oldest-idle eviction, a global cap, one-shot cancellation, and random ids.

Deliberately not implemented in this slice:

- `shadow_http` adapter. Registry parsing accepts it for config compatibility,
  but adapter construction rejects it with a startup error. `shadow_http` is a
  CocoIndex-comparison-only path and is expected to retire with #214.
- Serena-specific `search_for_pattern` overflow normalization beyond the zvec
  alias: raw Serena pattern search is forwarded unchanged, while the public
  `search_for_pattern` alias keeps `max_answer_chars` truncation.
- Freshness epoch/barrier and typed invalidation errors for writes are
  implemented in #287; liveness recovery, operator recovery/admin endpoints,
  and metrics parity are implemented in #288. #286 ships the supervisor,
  authorization, session binding, activation, and read retries. #289 ships the
  cutover/rollback procedure, parity harness, and fresh-install cleanup; the
  Python multiplex is rollback-only until the soak closes.
- SCIP reads (#212), edit/diagnostics (#213), language adapters (#215).
- Removal of the paused Serena rollback environment after the #289 soak closes
  (2026-12-11). No process, plist, or fresh install depends on it.

## Hindsight proxy (`engram-proxy`)

`crates/engram-proxy` is the native, byte-transparent TCP proxy that owns the
public Hindsight port and fronts the blue/green `hindsight-api` pair. It
replaced the Python proxy and performs no HTTP/MCP parsing or header
rewriting. The launchd/systemd templates run this binary directly.

Contract:

- Listener defaults to `0.0.0.0:8888` (`HINDSIGHT_PROXY_HOST`,
  `HINDSIGHT_PROXY_PORT`).
- The backend is always `127.0.0.1`; the port is re-read from
  `~/.engram/state/active-backend.port`
  (`HINDSIGHT_ACTIVE_BACKEND_FILE`) for **every new client connection**.
- A missing, unreadable, empty, or invalid state file falls back to
  `18888` (`HINDSIGHT_DEFAULT_BACKEND_PORT`).
- Backend connect timeout is 5 seconds; refusal/timeout closes only that
  client.
- Existing connections stay pinned to the backend they resolved at accept
  time, so a blue/green swap is invisible to them.
- The accept loop spawns one relay per connection; a hung backend cannot stall
  the listener. Accept errors retry with bounded backoff; the listener never
  exits on its own.
- Both sockets use `TCP_NODELAY`, matching asyncio's transport defaults.

Intentional differences from the Python reference (all documented and tested):

- Only the first address returned by the listener host lookup is bound;
  Python binds every result. The default `0.0.0.0` is unaffected.
- State values `0`, negative, `>65535`, and underscore forms fall back to the
  default instead of being passed to `connect`; `+18888` is accepted.
- Missing `HOME` with no explicit `HINDSIGHT_ACTIVE_BACKEND_FILE` is a startup
  error.
- There is no idle timeout: Cursor keeps persistent HTTP connections open
  indefinitely. A relay closes both sides as soon as either direction reaches
  EOF or errors, matching the Python `_pump`, so a half-closed client cannot
  pin a relay task.

Run (from `rust/`):

```bash
cargo run -p engram-proxy
# or, after build, use the absolute path in service definitions:
./target/release/engram-proxy
```

The binary prints one `PROXY_LISTEN=<addr>` line on stdout before serving.

### Rollback

The previous release binary is kept beside the installed one (for example
`~/.engram/bin/engram-proxy.bak-<stamp>`). To roll back, restore that file over
`~/.engram/bin/engram-proxy` and restart `io.vectorize.hindsight.proxy`; the
backend state file is unchanged. For a parallel smoke test, run the candidate
on an alternate listener:

```bash
HINDSIGHT_PROXY_PORT=8889 \
HINDSIGHT_ACTIVE_BACKEND_FILE="$HOME/.engram/state/active-backend.port" \
  /absolute/path/to/rust/target/release/engram-proxy
```

Compare loopback retain/recall through `:8889` with the same operations against
Hindsight directly. The blue/green swap behavior is covered by the crate tests
and `hindsight-blue-green-restart.sh`.

Tests: `cargo test -p engram-proxy --locked` covers state-file parsing and
fallback, byte transparency, concurrent clients, pinned blue/green switching,
backend refusal/timeout, listener responsiveness under a hung client, and the
documented environment contract via the real binary.

## Serena direct-daemon supervisor (`engram-serena-supervisor`)

The launchd/systemd templates for project-level Serena daemons (the direct
`8912`/`8892`/`8894` relays, and the Serena project server) wrap `uvx` in
`engram-serena-supervisor`. The service manager stops only the top-level
process, while `uvx` can leave its Python child and Serena can leave LSP
children behind; the supervisor starts the command as a process-group leader,
forwards `SIGTERM`/`SIGINT`, and reaps observed descendants (4 s grace, then
`SIGKILL`) before exiting with the child's status.

```bash
engram-serena-supervisor /path/to/uvx --from git+https://github.com/oraios/serena@<rev> \
  serena start-mcp-server --transport streamable-http --host 127.0.0.1 --port 8892
```

It replaces `~/.engram/scripts/serena-launchd-supervisor.py`; no Python
runtime is required.

## Run

```bash
cd rust
cargo test --all
cargo run -p engram-mcp -- --config ~/.engram/runtime/native-instances.toml --port 8898
```

Without `--config`, the server uses `~/.engram/runtime/native-instances.toml`
when it exists, or named static routes from `--projects`. The server binds
loopback only and refuses a non-loopback `--host`. The default is stateless,
matching the Python gateway: non-`initialize` requests work without a session.
Add `--require-session` for strict MCP behavior (the hidden
`--allow-stateless` flag remains accepted for installed units). In stateless
mode, `DELETE` and cancellation fencing apply only to requests that carry
`Mcp-Session-Id`.

## Python parity harness (historical)

`tests/fixtures/parity/` holds input/expected pairs recorded from the Python
gateway (`src/engram/pipeline/engram_gateway.py`). The Python runtime was
removed in #232; the recall goldens are now Rust-owned (issue #317), and
`tests/fixtures/parity/generate.py` is historical evidence that must not be
used to overwrite them. `tests/parity_shaping.rs` compares the Rust shaping
functions against those files, and `tests/gateway_routing.rs` checks that the
HTTP gateway applies them on the real request path.

Current parity coverage (issue #224 Phase 0+2):

- Hindsight `recall` results are normalized to the bounded
  `engram-recall.v1` text + `structuredContent` shape (8 results, 800-char
  summaries, 240-char metadata values, keywords, rounded scores), including
  legacy `*_recall` names.
- `search_for_pattern` exposes `max_answer_chars` and truncates overlong
  results with the Python suffix and boundary behavior.

Phase 2 parity (transport): workspace-routed calls without `?workspace` are
forwarded like Python; catalog refreshes never reject a `tools/call` with 503;
freshness metadata reports `catalog_state: refreshing`; the runtime defaults to
stateless sessions.

Phase 4 parity (metrics): every backend `tools/call` appends one JSON line to
`$ENGRAM_METRICS_LOG`, or `$HOME/.engram/logs/gateway-calls.jsonl` by default.
Fields match Python: `ts`, `project`, `backend`, `tool`, `is_error`,
`result_chars` (Unicode characters, not bytes), `est_tokens` (tiktoken
`cl100k_base`, chars/4 fallback). Failed backend calls log zero counts. A
missing or unwritable log path degrades to a warning and never fails the call.

Intentional divergences: Rust returns `{}` for `ping` and JSON-RPC `-32601` for
unknown methods, while Python returns a minimal initialize-shaped success for
any request id. Rust also refuses non-loopback binds and Host/Origin values.

Cutover status: the Rust gateway is live on `:8898`; the Python runtime and
gateway were removed in #232. Still deferred from the gateway work:
`shadow_http` retires with CocoIndex (#214), and Serena's
`search_for_pattern` overflow shaping moves to the Serena retirement slice
(#213).

## Contract tests

- `tests/lifecycle.rs`: initialize, notifications, tools/list isolation,
  DELETE, cancellation, Origin/Host validation, transport errors.
- `tests/stdio_adapter.rs`: real stdio child via `rmcp`, restart, pagination,
  old-protocol negotiation, server-to-client requests, cancellation,
  malformed output, and gateway routing.
- `tests/gateway_routing.rs`: real HTTP adapter against a mock MCP server
  (session sequence, retry matrix, workspace), catalog aggregation, prefix
  routing, search alias, zvec freshness, Hindsight scope, manual writer,
  prewarm, catalog replacement, legacy host.
- Unit tests: JSON-RPC shapes, catalog filters, registry validation, session
  store, adapter parsing.

## Stacked follow-ups

1. #212: Go SCIP read path with epoch admission.
2. #213: edit/diagnostics layer and Serena retirement gate.
3. #214: Rust ingestion and Cocoindex retirement.
4. #215: additional language adapters.
5. #232: remove the Python codebase after the above and the proxy cutover.
