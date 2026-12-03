# Runtime Image

`Dockerfile.engram` builds a stateless MCP gateway. It can either proxy one
existing host gateway per route (the legacy `endpoint` setting) or aggregate
multiple MCP backends directly in the image.

## Direct Aggregation

Use the [`runtime-instances.toml.example`](runtime-instances.toml.example) as
the generic, copyable configuration when the image should own aggregation.
Replace the example route and backend URLs, and remove backend tables that the
deployment does not use. The example includes the HTTP form and a commented
stdio alternative for backends that run inside the container.

Each configured backend is queried concurrently for `tools/list`; the gateway
merges catalogs, prefixes colliding docs/issues tools, and degrades one dead
backend without taking down the route. HTTP `headers` are optional and are
useful for host adapters that reject the container bridge hostname. HTTP
backends may set `timeout_seconds` (1–600; default 60) for long-running calls;
for example, cold code-graph builds can take longer than the default. `stdio`
backends are also supported when their command and required workspace are
available inside the container.

The complete Kubernaut example, including its optional RCA backend, is in
`docs/runtime-kubernaut.toml.example`.

Projects without separate release-line backends need only one `[instances]`
entry. Projects with release-specific backends should add an explicit route
for each release line.

Run it with:

```bash
podman run --rm \
  --add-host host.containers.internal:host-gateway \
  -v "$HOME/.engram/runtime/instances.toml:/etc/engram/instances.toml:ro" \
  -p 127.0.0.1:8896:8896 \
  quay.io/jordigilh/engram:runtime-latest
```

Use a project-specific registry such as
`docs/runtime-kubernaut.toml.example` only when those backends are actually
part of the deployment.

> **Serena from a container (#289).** The host `engram-mcp` binds loopback
> only (`127.0.0.1:8898`), so `host.containers.internal` cannot reach it by
> itself. Use one of these modes:
>
> - **Host networking (Linux):** run the container with `--network host`, and
>   override the image command so the public runtime gateway also stays on
>   loopback:
>
>   ```bash
>   podman run --rm --network host \
>     -v "$HOME/.engram/runtime/instances.toml:/etc/engram/instances.toml:ro" \
>     quay.io/jordigilh/engram:runtime-latest \
>     --config /etc/engram/instances.toml --host 127.0.0.1
>   ```
>
>   Use `http://127.0.0.1:8898/mcp/...` for Serena (no bridge, no port 18898).
> - **Bridge:** bind the bridge to the host-only address that
>   `host.containers.internal` resolves to, never `0.0.0.0`:
>
>   ```bash
>   BRIDGE_IP="<host-only bridge address>"   # e.g. Podman's host-gateway IP
>   socat TCP-LISTEN:18898,bind="$BRIDGE_IP",reuseaddr,fork TCP:127.0.0.1:8898
>   ```
>
>   The bridge registry examples use `host.containers.internal:18898`. Set
>   `headers = { Host = "127.0.0.1:8898" }` on the Serena bridge backend; the
>   Rust gateway rejects a non-loopback Host header. Add a host firewall rule
>   so that bridge address is reachable only from the container network, not
>   from remote hosts.
>
> Do not reinstall the Python multiplex just to cross the container boundary;
> the canonical native topology is the Rust supervisor behind :8898.

The existing GitHub Actions workflow publishes a new multi-architecture
`runtime-<commit>` image and updates `runtime-latest` whenever
`Dockerfile.engram` or `src/engram/**` changes.

## macOS launchd deployment

On macOS, the image-backed public gateway is supervised by
`launchd/io.vectorize.engram-runtime.plist`. The runner waits for the Podman
machine, pulls the configured image with `podman pull --policy=always` before
every container start, and starts only that pulled image with
`podman run --pull=never`. It retries after a pull failure, Podman failure, or
container exit; it does not silently fall back to a cached runtime revision.
The separate pull/run form avoids a Podman 5.8 multi-architecture manifest
resolution failure observed with `podman run --pull=always`.

The complete macOS setup keeps the native gateway as an upstream because its
stdio backends need the host's macOS tools and checkout paths:

```bash
mkdir -p ~/.engram/runtime ~/.engram/logs
install -m 755 scripts/run-engram-runtime.sh ~/.engram/run-engram-runtime.sh
# Create the deployment-specific route registry outside the repository.
$EDITOR ~/.engram/runtime/instances.toml
```

Install the two plist templates after replacing `__HOME__` with the user's
home directory, then bootstrap them into the user's launchd domain. The native
gateway listens privately on `8898`; the container owns the public `8896`.
Do not run a second hand-started gateway on either port.

### Reconnect MCP clients after a restart

Restarting either gateway process invalidates the existing MCP client
connection/session. OpenCode or OpenChamber clients must reconnect the Engram
entry from `/mcps` (or reload the client session) after the gateway they use is
healthy: `8898` for a native install, `8896` only when fronting through this
container. Until then, code-navigation calls may report
`MCP server "engram" is not connected` or `ConnectionRefused` even though the
restarted gateway is working. That client-side stale/disconnected state is
distinct from a gateway tool result such as `backend 'host' failed:`; verify the
route with a POST `tools/list` before diagnosing backend or zvec failures.

The runtime image remains stateless. The TOML file contains deployment-specific
routing only; keep it under `~/.engram/runtime/` alongside the host config,
source trees, and backend daemons. Do not commit the populated route registry.

The native host gateway follows the same rule. Its launchd template passes
`~/.engram/runtime/native-instances.toml` to the generic gateway loader; it no
longer contains a compiled-in list of projects, checkout paths, or backend
endpoints. Keep the public relay registry and the native registry separate when
the public routes forward to the native gateway.

## Branch-Aware Codex

Codex MCP URLs are static. Use the tracked launcher when working from a
checkout that changes branches:

```bash
/path/to/engram/scripts/engram-codex mcp list --json
/path/to/engram/scripts/engram-codex
```

It applies a per-invocation `-c mcp_servers.engram.url=...` override and does
not edit `~/.codex/config.toml`. By default, the checkout directory name
is the route. `ENGRAM_CODEX_PROJECT` overrides it for a single invocation, and
`ENGRAM_CODEX_BRANCH_ROUTES` supports generic branch mappings:

```bash
export ENGRAM_CODEX_BRANCH_ROUTES='main=my-project,release/v1.5=my-project-v1.5'
```

The launcher tries the exact branch name, the normalized release suffix, and
`release/<suffix>` in that order. Leave the variable unset when all branches
share one route.

OpenCode can do the same without a wrapper by configuring exact branch routes
in the Engram plugin:

```json
{
  "family": "my-family",
  "branchRoutes": {
    "main": "my-project",
    "release/v1.5": "my-project-v1.5"
  }
}
```

Kubernaut's RCA backend and release-line aliases are an optional project
configuration, not part of the generic launcher or gateway runtime.
