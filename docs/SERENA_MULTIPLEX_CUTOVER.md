# Serena multiplex cutover and rollback (issue #289)

> **Rollback-only, expires 2026-12-11.** The Rust Serena supervisor replaced the
> Python multiplex in #289/#307. This procedure is retained only for the soaked
> rollback window, which closes **2026-12-11**. It is not a fresh-install path:
> do not install the Python multiplex or its venv/artifact on a new deployment.
> The current topology and setup are in
> [`native-instances.toml.example`](native-instances.toml.example) and
> [`NEW_PROJECT_SETUP.md`](NEW_PROJECT_SETUP.md#8a-optional-native-repo-families-only-give-every-family-repo-full-readwrite-via-the-rust-serena-supervisor).

Status: **prepared, not executed.** Issue #289 runs after the #286/#287/#288
stack merges. The live cutover and 7-day soak are a follow-up change window
run by the orchestrator; this document is the complete procedure and evidence
contract.

Related: [SERENA_PER_WORKSPACE_INVALIDATION.md](SERENA_PER_WORKSPACE_INVALIDATION.md)
(design), [SERENA_INVALIDATION_ROLLOUT.md](SERENA_INVALIDATION_ROLLOUT.md)
(hook relink and typed-error verification), [RUST_GATEWAY_CUTOVER.md](RUST_GATEWAY_CUTOVER.md)
(the earlier gateway hop).

## 1. Topology

Before #289:

```
client -> engram-mcp :8898 -> Python serena-multiplex :8893 -> shared Serena :8892
```

After #289:

```
client -> engram-mcp :8898 -> one Serena process per workspace :19000+
```

The Python multiplex and the standalone liveness watchdog are rollback-only
for the soak window. The canonical native registry template is
[`native-instances.toml.example`](native-instances.toml.example) (supervisor
form); [`native-instances.python-rollback.toml.example`](native-instances.python-rollback.toml.example)
is the URL relay used only to roll back.

A fresh install must not create:

- `io.vectorize.serena-multiplex.*` (launchd) or
  `engram-serena-multiplex-kubernaut-family.service` (systemd);
- `io.vectorize.serena-liveness.*` (launchd) or an equivalent standalone
  liveness unit.

No such template ships after #289. The Rust supervisor owns request-level
liveness: every spawn/reuse runs a bounded MCP `initialize` and recycles a
hung-but-listening child (see #288).

## 2. Preconditions and gates

Do not start until every box is checked and the evidence is attached to the
change ticket.

| Gate | Required result | Evidence |
| --- | --- | --- |
| Stack merged | #286, #287, #288 merged; #289 rebased to `main` | merge commit SHAs |
| Unit/integration tests | Python unit tier, Rust `cargo test --all`, clippy/fmt | CI run URLs |
| Parity harness | 100% of fixture calls explained; read tools 10/10 (100%), gate fails below 95% | `docs/audits/2026-12-02-289-serena-cutover.md` report |
| Rollback artifact | `create`, `verify`, and restore rehearsal pass | archive path, SHA-256, rehearsal output |
| Hook relink | invalidation hooks active in every family worktree | `git config core.hooksPath`, rendered hook paths |
| Baseline metrics | at least 7 days before cutover in `gateway-calls.jsonl` | baseline query output |
| Serena version | main / 2.2.0 build with `restart_language_server` and SIGTERM fixes | `serena --version` |
| Backup | current plists, units, config, and binary copied | backup directory listing |

Parity command (from the repository; Rust integration test):

```bash
mkdir -p artifacts
SERENA_PARITY_REPORT=artifacts/serena-parity.md \
  cargo test --manifest-path rust/Cargo.toml -p engram-mcp \
    --test serena_parity --locked -- --ignored --nocapture
```

The test starts the Python multiplex and the `engram-mcp` binary on free test
ports, points both at the same fixture Serena upstream, replays all 17 tools
plus the overflow and `tools/list` cases, and fails on any unexplained diff or
a read-tool normalized identity below 95% (current fixture: 10/10, 100%).
**Scope:** this gate covers the URL-relay path on both sides. Supervisor
lifecycle, per-workspace spawn, eviction, and liveness are covered by
`serena_workspace_routing`; the runbook must not claim this harness validates
the supervisor form.

## 3. Build and install the Rust binary (no traffic change)

```bash
set -euo pipefail
cd /path/to/engram
cargo build --manifest-path rust/Cargo.toml --release -p engram-mcp --locked
install -m 0755 rust/target/release/engram-mcp "$HOME/.engram/bin/engram-mcp"
"$HOME/.engram/bin/engram-mcp" --version
```

Render the host gateway plist if it is not already installed:

```bash
sed "s#__HOME__#$HOME#g" launchd/io.vectorize.engram-mcp.plist \
  > "$HOME/Library/LaunchAgents/io.vectorize.engram-mcp.plist"
plutil -lint "$HOME/Library/LaunchAgents/io.vectorize.engram-mcp.plist"
```

Linux equivalent: `scripts/run-engram-runtime.sh` or the deployment's
systemd unit for `engram-mcp`; do not create a multiplex unit.

## 4. Create the rollback artifact (before removing anything)

Run this from the **cutover commit** and pass `--ref` with the pre-cutover
commit/tag. The script uses `git archive` to capture the Python sources,
launcher, and removed launchd/systemd templates from that ref, then adds the
deployed console script and live plist/unit definitions plus a SHA-256
manifest.

```bash
set -euo pipefail
STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
ARTIFACT_DIR="$HOME/.engram/artifacts/serena-cutover-$STAMP"
mkdir -p "$ARTIFACT_DIR"
sh scripts/serena-cutover-artifact.sh create \
  --home "$HOME/.engram" \
  --user-home "$HOME" \
  --repo /path/to/engram \
  --ref "<pre-cutover-ref>" \
  --code-ref "<cutover-commit>" \
  --dest "$ARTIFACT_DIR" \
  --name "serena-python-rollback-$STAMP.tar.gz" \
  | tee "$ARTIFACT_DIR/create.log"
ARCHIVE="$ARTIFACT_DIR/serena-python-rollback-$STAMP.tar.gz"
ARCHIVE_SHA="$(shasum -a 256 "$ARCHIVE" | awk '{print $1}')"  # Linux: sha256sum
printf '%s  %s\n' "$ARCHIVE_SHA" "$(basename "$ARCHIVE")" \
  | tee "$ARTIFACT_DIR/SHA256SUMS"
sh scripts/serena-cutover-artifact.sh verify \
  --artifact "$ARCHIVE" --sha256 "$ARCHIVE_SHA"
```

`--user-home` archives the live `~/Library/LaunchAgents` or
`~/.config/systemd/user` multiplex/liveness definitions, not just repository
templates. The Python sources come from the pre-cutover `--ref`, so an editable
install is covered without depending on the live checkout. The archive is a
same-home artifact: the console script keeps its original venv shebang, so
restore into the same `~/.engram` layout (or install a matching venv first).

Rehearse the restore before the change window:

```bash
REHEARSAL="$(mktemp -d /tmp/serena-rollback-rehearsal.XXXXXX)"
sh scripts/serena-cutover-artifact.sh restore \
  --artifact "$ARCHIVE" --sha256 "$ARCHIVE_SHA" \
  --home "$REHEARSAL" --rehearse
test -x "$REHEARSAL/venv/bin/engram-serena-multiplex"
test -f "$REHEARSAL/src/engram/pipeline/serena_multiplex.py"
```

The rehearsal imports every archived module with `python3 -S` from the
restored `src` tree and asserts each imported `__file__` is under that tree.
Record the archive SHA-256 and the rehearsal output; a module that can only be
imported from the live checkout fails the gate.

## 5. Switch the config and stop the Python jobs

1. Save the current registry:
   `cp "$HOME/.engram/runtime/native-instances.toml" "$HOME/.engram/runtime/native-instances.toml.bak-$STAMP"`.
2. Replace each `[instances.*.backends.serena]` URL relay with the supervisor
   block from [`native-instances.toml.example`](native-instances.toml.example).
   Remove `url`; keeping both `url` and `command` is a startup error.
3. Carry over **every** existing `--allowed-root` value (including
   `~/.engram/watch/*` mirror roots) into `allowed_roots`; the example lists
   only two placeholders. Capture the before/after set as evidence:

   ```bash
   for plist in "$HOME"/Library/LaunchAgents/io.vectorize.serena-multiplex.*.plist; do
     [ -f "$plist" ] || continue
     plutil -extract ProgramArguments json -o - "$plist" \
       | python3 -c 'import json,sys; a=json.load(sys.stdin); print("\n".join(a[i+1] for i,x in enumerate(a[:-1]) if x=="--allowed-root"))'
   done | sort -u | tee /tmp/serena-allowed-roots-before.txt
   # Linux equivalent:
   grep -ho -- '--allowed-root[= ][^ ]*' \
     "$HOME"/.config/systemd/user/engram-serena-multiplex-*.service 2>/dev/null \
     | sed 's/^--allowed-root[= ]//' | sort -u \
     | tee /tmp/serena-allowed-roots-before.txt
   # Compare this set with the new allowed_roots arrays before stopping Python.
   ```
4. Validate the config before touching the live gateway:

   ```bash
   VALIDATE_DIR=$(mktemp -d "${TMPDIR:-/tmp}/engram-validate.XXXXXX")
   VALIDATE_CONFIG="$VALIDATE_DIR/config.toml"
   sed -E '/^(invalidation_spool_dir|barrier_dir|readiness_symbol|readiness_file|settle_s|activation_deadline_s|queue_timeout_s|barrier_timeout_s|readiness_timeout_s)[[:space:]]*=/d' \
     "$HOME/.engram/runtime/native-instances.toml" > "$VALIDATE_CONFIG"
   "$HOME/.engram/bin/engram-mcp" --config "$VALIDATE_CONFIG" --port 8899 \
     >/tmp/engram-mcp-validate.log 2>&1 &
   VALIDATE_PID=$!
   sleep 2
   status=$(curl -sS -o /tmp/engram-catalog.json -w '%{http_code}' \
     -X POST http://127.0.0.1:8899/mcp/<project> \
     -H 'Content-Type: application/json' \
     -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}')
   [ "$status" = 200 ] || { cat /tmp/engram-catalog.json >&2; kill "$VALIDATE_PID"; exit 1; }
   kill "$VALIDATE_PID"
   wait "$VALIDATE_PID" 2>/dev/null || true
   rm -rf "$VALIDATE_DIR"
   ```

   A startup error here means the supervisor block is invalid; do not stop the
   Python jobs yet.
5. Stop and remove the multiplex jobs. macOS:

   ```bash
   for label in $(launchctl list | awk '/io\.vectorize\.serena-(multiplex|liveness)/ {print $3}'); do
     launchctl bootout "gui/$(id -u)/$label" 2>/dev/null || true
   done
   launchctl list | grep -E 'io\.vectorize\.serena-(multiplex|liveness)' || true
   lsof -nP -iTCP:8893 -sTCP:LISTEN || true
   ```

   Linux:

   ```bash
   for unit in $(systemctl --user list-unit-files --plain --no-legend        'engram-serena-multiplex-*.service' 'engram-serena-liveness-*.service'        | awk '{print $1}'); do
     systemctl --user disable --now "$unit" 2>/dev/null || true
   done
   systemctl --user list-units --all 'engram-serena-multiplex-*.service' 'engram-serena-liveness-*.service' || true
   ```

6. Remove the plist/unit files from the live home only after the artifact is
   verified. Keep the artifact, not the live template, as the rollback source.

## 6. Restart the gateway and verify

```bash
launchctl bootout "gui/$(id -u)/io.vectorize.engram-mcp" 2>/dev/null || true
launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/io.vectorize.engram-mcp.plist"
launchctl print "gui/$(id -u)/io.vectorize.engram-mcp" | head -20
```

Verification (attach the output to the change ticket):

1. **Catalog parity:** for every configured project, POST `tools/list` and
   confirm the same 17 Serena tools and the other expected backend tools.
2. **Read tools:** `find_symbol`, `get_symbols_overview`,
   `find_referencing_symbols`, `search_for_pattern`,
   `get_diagnostics_for_file` for one symbol/file per language.
3. **Write tools:** one `replace_content` on a scratch branch, then revert it;
   one `rename_symbol` on a disposable symbol.
4. **Two-worktree isolation:** submit a commit burst in worktree A while
   querying B. B must stay 200; A may receive typed `workspace_flushing`.
5. **Typed contract:** force an invalidation during a read and confirm
   `503 + X-Engram-Error: workspace_flushing + Retry-After + JSON-RPC -32002`.
6. **Auth:** a linked worktree is accepted; an unrelated path returns 403; an
   authorization timeout returns typed `workspace_auth_timeout`, not 403.
7. **No Python process:** `ps -axo pid=,command= | grep -E
   '[s]erena_multiplex|[e]ngram-serena-multiplex'` returns nothing.
8. **No orphaned Serena:** after idle TTL or a forced recycle,
   `ps -axo pid=,command= | grep '[s]erena start-mcp-server'` shows only the
   supervisor-owned children for active workspaces.

## 7. Soak (7 days) and gates

Keep the rollback artifact and the pre-cutover config backup for the full
window. Do not delete the Python source or console script until #232 closes the
window.

Metrics source: `$HOME/.engram/logs/gateway-calls.jsonl`. Use equal-duration
baseline and post-cutover windows and replace the boundaries explicitly; do
not aggregate the whole retained log:

```bash
LOG="$HOME/.engram/logs/gateway-calls.jsonl"
START="${START:?set the window start ISO timestamp}"
END="${END:?set the window end ISO timestamp}"
ROWS=$(mktemp)
jq -c --arg start "$START" --arg end "$END" \
  'select(.backend == "serena" and .ts >= $start and .ts < $end)' "$LOG" > "$ROWS"
calls=$(wc -l < "$ROWS" | tr -d ' ')
errors=$(jq -r 'select(.outcome != "ok") | .outcome' "$ROWS" | wc -l | tr -d ' ')
latencies=$(mktemp)
jq -r '.latency_ms // empty' "$ROWS" | sort -n > "$latencies"
p50=$(awk '{a[NR]=$1} END {if (NR) print a[int((NR+1)/2)]; else print "n/a"}' "$latencies")
p95=$(awk '{a[NR]=$1} END {if (NR) {i=int(NR*0.95); if (i<NR*0.95) i++; print a[i]} else print "n/a"}' "$latencies")
workspaces=$(jq -r 'select(.workspace) | .workspace' "$ROWS" | sort -u | wc -l | tr -d ' ')
generations=$(jq -r 'select(.upstream_generation) | .upstream_generation' "$ROWS" | sort -u | wc -l | tr -d ' ')
awk -v c="$calls" -v e="$errors" -v p50="$p50" -v p95="$p95" -v w="$workspaces" -v g="$generations" \
  'BEGIN { printf "calls=%s success_rate=%.4f p50_ms=%s p95_ms=%s workspaces=%s generations=%s\n", c, 1-e/(c?c:1), p50, p95, w, g }'
rm -f "$ROWS" "$latencies"
```

Direct-vs-gateway warm overhead (same idempotent call, warm upstream):

```bash
# Direct probe must target the same per-workspace supervisor endpoint
# (19000+), not the old shared daemon on :8892. Resolve its port from the
# supervisor child for this workspace, e.g.:
#   for pid in $(pgrep -f "serena start-mcp-server.*--project <workspace>"); do
#     lsof -Pan -p "$pid" -iTCP -sTCP:LISTEN
#   done
sh scripts/serena-latency-probe.sh \
  --url "http://127.0.0.1:<workspace-supervisor-port>/mcp" \
  --samples 30 --tool find_symbol \
  --arguments '{"name_path_pattern":"Widget"}' \
  | tee /tmp/serena-direct-latency.txt
WORKSPACE_ENC="$(printf '%s' "<absolute-checkout>" | jq -sRr @uri)"
sh scripts/serena-latency-probe.sh \
  --url "http://127.0.0.1:8898/mcp/<project>?workspace=$WORKSPACE_ENC" \
  --samples 30 --tool find_symbol \
  --arguments '{"name_path_pattern":"Widget"}' \
  | tee /tmp/serena-gateway-latency.txt
direct_p95=$(sed -n 's/.*p95_ms=\([0-9.]*\).*/\1/p' /tmp/serena-direct-latency.txt)
gateway_p95=$(sed -n 's/.*p95_ms=\([0-9.]*\).*/\1/p' /tmp/serena-gateway-latency.txt)
awk -v d="$direct_p95" -v g="$gateway_p95" \
  'BEGIN { printf "direct_p95_ms=%s gateway_p95_ms=%s overhead_ms=%.3f\n", d, g, g-d }'
```

Gates for the 7-day window:

| Metric | Pass threshold |
| --- | --- |
| Serena tool success rate | no regression vs. baseline; >= 99.5% |
| `workspace_flushing` share | only during observed mutations; no stuck workspace |
| Warm p95 latency | no regression vs. baseline; measured overhead over direct Serena <= 10 ms |
| Unexplained `outcome=error` | 0 recurring rows after retries |
| Orphaned Serena processes | 0 after recycle/idle eviction |
| Python multiplex PIDs | 0 for the whole window |
| `upstream_generation` churn | only on eviction, liveness recovery, or deploy |
| Two-worktree probes | daily A-commit/B-query pass, no cross-workspace interruption |

Any failed gate rolls back with section 8 and records the failure.

## 8. Rollback (rehearsed, documented artifact only)

Rollback restores the Python multiplex from the artifact created in section 4.
It does not depend on any deleted repository template.

```bash
set -euo pipefail
ARTIFACT="<path from section 4>/serena-python-rollback-<STAMP>.tar.gz"
ARCHIVE_SHA="$(awk '{print $1}' "$(dirname "$ARTIFACT")/SHA256SUMS")"
STAMP="<stamp>"
sh scripts/serena-cutover-artifact.sh verify \
  --artifact "$ARTIFACT" --sha256 "$ARCHIVE_SHA"
cp "$HOME/.engram/runtime/native-instances.toml" \
   "$HOME/.engram/runtime/native-instances.toml.pre-rollback-$STAMP"
REHEARSAL="$(mktemp -d /tmp/serena-rollback.XXXXXX)"
sh scripts/serena-cutover-artifact.sh restore \
  --artifact "$ARTIFACT" --sha256 "$ARCHIVE_SHA" \
  --home "$REHEARSAL" --rehearse
```

Then restore the live files (stop the gateway first so no request races the
swap), render every archived plist/unit from `$REHEARSAL/deployed/...`, and
switch the registry to the URL relay:

```bash
launchctl bootout "gui/$(id -u)/io.vectorize.engram-mcp" 2>/dev/null || true
install -m 0755 "$REHEARSAL/venv/bin/engram-serena-multiplex" \
  "$HOME/.engram/venv/bin/engram-serena-multiplex"
install -m 0644 "$REHEARSAL/scripts/serena-launchd-supervisor.py" \
  "$HOME/.engram/scripts/serena-launchd-supervisor.py"
MODULE_DIR="$(HOME="$HOME" "$HOME/.engram/venv/bin/python" -c \
  'import pathlib; from engram.pipeline import serena_multiplex; print(pathlib.Path(serena_multiplex.__file__).resolve().parent)')"
install -m 0644 \
  "$REHEARSAL/src/engram/pipeline/serena_multiplex.py" \
  "$REHEARSAL/src/engram/pipeline/serena_supervisor.py" \
  "$REHEARSAL/src/engram/pipeline/serena_workspaces.py" \
  "$REHEARSAL/src/engram/pipeline/serena_liveness.py" \
  "$REHEARSAL/src/engram/pipeline/zvec_policy.py" \
  "$MODULE_DIR/"
for plist in "$REHEARSAL"/deployed/Library/LaunchAgents/io.vectorize.serena-multiplex.*.plist \
             "$REHEARSAL"/deployed/Library/LaunchAgents/io.vectorize.serena-liveness.*.plist; do
  [ -f "$plist" ] || continue
  label="$(basename "$plist" .plist)"
  sed "s#__HOME__#$HOME#g" "$plist" > "$HOME/Library/LaunchAgents/$label.plist"
  launchctl bootout "gui/$(id -u)/$label" 2>/dev/null || true
  launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/$label.plist"
done
ready=0
headers=$(mktemp)
trap 'rm -f "$headers"' EXIT
for _ in $(seq 1 30); do
  if curl -fsS --max-time 2 -D "$headers" -o /tmp/serena-ready-init.json \
      -X POST "http://127.0.0.1:8893/mcp/<project>" \
      -H 'Content-Type: application/json' \
      -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"rollback-ready","version":"0.0.1"}}}' \
      && grep -q '"result"' /tmp/serena-ready-init.json; then
    session=$(awk 'tolower($1)=="mcp-session-id:" {print $2}' "$headers" | tr -d '\r' | tail -n 1)
    if [ -n "$session" ] \
        && curl -fsS --max-time 2 -o /dev/null -X POST "http://127.0.0.1:8893/mcp/<project>" \
           -H 'Content-Type: application/json' -H "mcp-session-id: $session" \
           -d '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
        && curl -fsS --max-time 2 -X POST "http://127.0.0.1:8893/mcp/<project>" \
           -H 'Content-Type: application/json' -H "mcp-session-id: $session" \
           -d '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
           | grep -q '"result"'; then
      ready=1
      break
    fi
  fi
  sleep 1
done
[ "$ready" -eq 1 ] || { echo "Python multiplex did not become ready on :8893" >&2; exit 1; }
# Before this line, replace the supervisor block in native-instances.toml with
# the URL relay from docs/native-instances.python-rollback.toml.example.
launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/io.vectorize.engram-mcp.plist"
launchctl print "gui/$(id -u)/io.vectorize.engram-mcp" | head -20
```

The editable source path resolved by the venv is the restore target; copying
into a non-existent `site-packages/engram` tree is not a supported rollback.

Replace the supervisor block in `native-instances.toml` with the URL relay from
[`native-instances.python-rollback.toml.example`](native-instances.python-rollback.toml.example)
**before** bootstrapping the gateway. Remove `command`/`args`/`allowed_roots`;
keep `workspace_routing = true`. Then verify the rollback topology, not the
Rust topology: the Python multiplex is listening on `:8893` and healthy, the
Rust gateway relays to it, the catalog contains all 17 Serena tools, and one
read/write call succeeds; there should be no Rust-supervised Serena children.
Drain or archive the invalidation spool and reset workspace state before
relying on the legacy path (see `SERENA_INVALIDATION_ROLLOUT.md` section 6).

Linux: repeat with the archived
`$REHEARSAL/deployed/.config/systemd/user/*serena-multiplex*.service` and
`*serena-liveness*.service` units, `systemctl --user daemon-reload`, enable the
multiplex/liveness units, wait for `:8893`, then start the gateway unit. The
same `MODULE_DIR` resolution applies to the editable install.

## 9. Evidence to record

Attach all of the following to the issue/change ticket:

- preflight and gate checklist with timestamps;
- parity report (fixture count, identical read ratio, explained diffs);
- Rust test/coverage run URLs and the MSRV check;
- rollback artifact path, SHA-256, `verify` output, rehearsal output;
- config diff rendered from the template before/after;
- `launchctl print`/`systemctl status` proving the multiplex and liveness jobs
  are gone, and `lsof` proving `:8893` is closed;
- catalog and representative read/write call outputs;
- 7-day metrics snapshot with the baseline comparison;
- two-worktree isolation probe log;
- rollback rehearsal date, operator, and (if executed) rollback timeline.

## 10. Closing the Python window

After the soak passes, comment on #232 with:

> Serena prerequisite: this cutover chain (#286 -> #287 -> #288 -> #289), not
> #212/#213/#215. #289 removes the Python multiplex from the fresh-install
> topology and keeps the Python artifact as rollback through the soak. #232 may
> delete the Python Serena multiplex/supervisor/workspace/liveness modules and
> `engram-serena-multiplex` only after the 7-day soak in
> `docs/SERENA_MULTIPLEX_CUTOVER.md` passes and the rollback window is
> explicitly closed.

The #289 PR is stacked on `feat/288-serena-liveness`; retarget it to `main`
after the stack merges. Do not delete the Python source in #289.
