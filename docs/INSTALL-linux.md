# Installation Guide — Linux / Fedora / RHEL

This is the Linux counterpart to [`INSTALL.md`](INSTALL.md). It only covers
the steps that differ by platform: prerequisites, running the Hindsight
service itself, and scheduling the always-on ingestion service. Everything else
in `INSTALL.md` — OpenCode integration, the rule, CocoIndex setup, mental
models, and docs/issues ingestion — is platform-agnostic and applies unchanged
on Linux. Follow this doc for the platform-specific pieces, then continue with
`INSTALL.md` and `NEW_PROJECT_SETUP.md`.

**Architecture**: unlike macOS (native process, no container), Hindsight
itself runs **containerized** on Linux via Podman, while the Engram flow
and maintenance commands (`engram-flows-configured`,
`engram-nightly-learn`) run
**natively** via the same hermetic `uv`-managed Python venv the macOS install
uses — see [FINDINGS.md](FINDINGS.md) 2026-07-29 ("Decided architecture") for
why the split isn't symmetric, and 2026-07-29 ("#9 Implemented") for what was
actually validated (build, boot, full retain/recall round-trip, real data
persistence across container restarts, and this doc's Quadlet + systemd units
all deployed and tested end-to-end via real systemd on RHEL 9).

## Prerequisites

- Fedora or RHEL 9+ (tested on RHEL 9.0). Any recent systemd-based distro with
  Podman should work; Fedora/RHEL are the primary targets because Podman ships
  by default and this project's prior container deployment already used it.
- Podman 4.x+ with **Quadlet** support (`/usr/libexec/podman/quadlet -version`
  should print a version; if missing, `sudo dnf install podman`).
- [uv](https://docs.astral.sh/uv/) — `curl -LsSf https://astral.sh/uv/install.sh | sh`.
  Exactly like the macOS install, this gives the batch scripts a
  version-pinned Python (3.14) independent of whatever the distro ships
  (RHEL 9's default `python3` is 3.9 — too old for this project's syntax —
  but that's irrelevant once `uv venv --python 3.14` is in the picture).
- [gh](https://cli.github.com/) and [jq](https://jqlang.github.io/jq/) —
  `sudo dnf install gh jq` (or see each tool's Linux install docs).
- Google Cloud SDK (`gcloud`) with Application Default Credentials configured.
- Vertex AI API enabled, Claude models enabled — same as `INSTALL.md`.
- **SELinux**: if enforcing (the Fedora/RHEL default), every bind-mounted
  volume in the Quadlet unit below already carries the `:Z` label so Podman
  relabels it automatically — no separate `setsebool`/`semanage` step needed
  for this project's mounts specifically. If you hit `Permission denied`
  errors that mention SELinux/AVC in `journalctl`, check `getenforce` first.

## 1–3. Clone, authenticate, configure

Identical to `INSTALL.md` steps 1–3 — `~/.engram/config.env` is the same
single source of truth on every platform.

## 4. Build and run Hindsight (containerized)

```bash
cd engram
podman build -t localhost/engram-hindsight:latest -f Dockerfile .
```

> **If the build hangs or fails resolving `pypi.org`** on a shared host that
> also runs Docker or another container runtime: this hit us during the #9
> spike (see FINDINGS.md) and was a stale Docker/CNI-installed firewall rule
> conflicting with Podman's own bridge network, not a Fedora/RHEL/Podman
> problem. Confirm with `podman build --network=host -t localhost/engram-hindsight:latest -f Dockerfile .` —
> if that succeeds where the default bridge build fails, look for leftover
> `nft`/`firewalld` rules from another runtime rather than assuming Hindsight
> or Podman is broken.

Set up the persistent data directory and credentials. The image runs as a
**non-root `hindsight` user (uid 1000)** internally, so a bind-mounted host
directory needs matching ownership, not just SELinux relabeling — this is
the one real permission gotcha found during the original spike (a
root-owned, `600` credentials file was unreadable in-container until
relaxed):

```bash
mkdir -p ~/.engram-linux/pg0-data
chown "$(id -u):$(id -g)" ~/.engram-linux/pg0-data
chmod 644 ~/.config/gcloud/application_default_credentials.json
```

> **Use `$(id -u):$(id -g)`, not a hardcoded `1000:1000`** (fixed
> 2026-08-13 after a real second-host spike hit this): the ownership above
> only needs to match container UID 1000 when combined with the
> `keep-id:uid=1000,gid=1000` form in step 5 below — see that step for why
> a hardcoded `1000:1000` silently breaks on any host where your deploying
> user's own UID isn't 1000 (common on shared/multi-user hosts, or simply
> not the first account created).

## 5. Install as a systemd service (Podman Quadlet)

```bash
mkdir -p ~/.config/containers/systemd
cp quadlet/hindsight.container ~/.config/containers/systemd/
# Uncomment `UserNS=keep-id:uid=1000,gid=1000` in the copied file --
# required for rootless Podman (a regular, non-root user, which this guide
# assumes). Without SOME form of --userns, rootless Podman's default UID
# mapping sends your host UID to CONTAINER uid 0, not container uid 1000 --
# so the bind-mounted pg0 data directory shows up owned by uid 0 *inside*
# the container, and the non-root `hindsight` process silently can't write
# to it.
#
# IMPORTANT -- use `keep-id:uid=1000,gid=1000`, not bare `keep-id` (fixed
# 2026-08-13, second real-host spike on a shared RHEL 9 lab VM where the
# deploying user's own UID was 1005, not 1000): bare `keep-id` identity-maps
# your OWN host UID to itself inside the container (e.g. 1005 -> 1005) --
# it does NOT map you to container UID 1000, which is where the `hindsight`
# process actually runs. The original 2026-07-29 spike's `chown 1000:1000` +
# bare `keep-id` combination only worked because that spike's deploying user
# happened to itself be UID 1000 (a common but not universal "first regular
# user" default) -- confirmed reproducible on a second host where the user
# was a different UID: bare `keep-id` fails outright with the image's own
# startup check ("embedded database directory ... is not writable by this
# container (UID 1000)"), regardless of what the host directory is chowned
# to, since the container never sees your UID as 1000 in the first place.
# `keep-id:uid=1000,gid=1000` instead maps your OWN host UID to container
# UID 1000 specifically (whatever your real host UID actually is), which is
# what makes the plain `chown $(id -u):$(id -g)` in step 4 correct
# regardless of your deploying user's actual UID. Leave both keep-id forms
# commented out only if you're instead deploying this as a root-owned
# system-level Quadlet (`/etc/containers/systemd/`) -- there it actively
# breaks startup rather than being a harmless no-op.
sed -i 's/^#UserNS=keep-id:uid=1000,gid=1000/UserNS=keep-id:uid=1000,gid=1000/' ~/.config/containers/systemd/hindsight.container
loginctl enable-linger "$USER"   # user-level units otherwise stop at logout
systemctl --user daemon-reload
systemctl --user enable --now hindsight.service
```

`hindsight.container` reads `~/.engram/config.env` for all LLM/project
config (same as `with-config-env.sh` does for the macOS native install) —
nothing project-specific is baked into the unit file itself. See the
comments at the top of [`quadlet/hindsight.container`](../quadlet/hindsight.container)
for the full rationale, including the validated `Network=host` fallback if
you hit connection timeouts under standard bridge networking (same
underlying cause as the build-time DNS issue above, on hosts affected by it).

Check status and logs the systemd way, not `podman logs` directly (though
that still works too):

```bash
systemctl --user status hindsight.service
journalctl --user -u hindsight.service -f
```

## 6. Verify

Identical checks to `INSTALL.md` step 6:

```bash
curl -s http://localhost:8888/health | python3 -m json.tool
# Expected: {"status": "healthy", "database": "connected"}
```

Data persistence was explicitly validated during the #9 spike: a bank
created before a `systemctl --user restart hindsight.service` (which
destroys and recreates the container, per Quadlet's `--rm` semantics) was
still present after — confirmed both via the app's own "Existing pg0 data
directory detected" startup log line and by querying the bank after restart.

## 7. Install the batch scripts (native, same as macOS)

```bash
uv venv ~/.engram/venv --python 3.14
uv pip install --python ~/.engram/venv/bin/python -e ".[dev]"
uv pip install --python ~/.engram/venv/bin/python 'google-cloud-aiplatform>=1.38'
uv pip install --python ~/.engram/venv/bin/python cocoindex==1.2.0
```

`uv pip install -e ".[dev]"` is the one-shot editable install of the whole
`engram` package (see [`INSTALL.md`](INSTALL.md) step 9) — it makes
`correction_gate.py`, `contradiction_resolution.py`, `project_scope.py` etc.
importable as `engram.*` and generates the configuration-driven
`engram-flows-configured` / `engram-nightly-learn`
console scripts in `~/.engram/venv/bin/`; the systemd units invoke those
console scripts directly.

These run **natively**, not containerized — the host-Python-version concern
that would justify containerizing them doesn't apply once `uv venv --python
3.14` is in the picture (identical reasoning to why the macOS install doesn't
containerize them either; see the top of this doc).

## 8. Schedule the always-on ingestion service

The CocoIndex flow runs as a user-level systemd service. Retain and triage
maintenance remain on-demand rather than scheduled. Mental models are
generated by the agent and stored through the manual mental-model writer:

```bash
mkdir -p ~/.config/systemd/user
cp systemd/engram-cocoindex.service ~/.config/systemd/user/
systemctl --user daemon-reload

systemctl --user enable --now engram-cocoindex.service
```

Verify the CocoIndex service is enabled and live:

```bash
systemctl --user status engram-cocoindex.service
journalctl --user -u engram-cocoindex.service -f
```

> **Add project paths and repository lists to `~/.engram/projects.toml`**
> using [`docs/projects.toml.example`](projects.toml.example). Keep
> `~/.engram/config.env` for service credentials and runtime settings before
> starting `engram-cocoindex.service`. The service reads them from those files,
> not from the unit file itself.

> **Lingering sessions**: user-level systemd units (`systemctl --user`) only
> keep running while a login session exists unless linger is enabled. Run
> `loginctl enable-linger $USER` once so the timers/service survive logout —
> the direct equivalent of launchd's LaunchAgents starting at login without
> needing an active terminal session.

## 9. (Optional, Repo Families Only) Serena for Shared Families

If you're onboarding a **family of repos under one org that should share one
code-intelligence backend**, configure the Rust Serena supervisor from
[`NEW_PROJECT_SETUP.md`](NEW_PROJECT_SETUP.md#8-configure-workspace-level-mcp)
and [`OPENCODE.md`](OPENCODE.md). The gateway owns one Serena process per
authorized workspace; no shared-daemon or multiplex unit is required.

> **Code search is zvec-grep.** The old `cocoindex-code` daemon and its unit
> template were retired in #214; no `pg_dsn` or CocoIndex database is needed
> for code search.

> **No Python multiplex on a fresh install (#289).** Do not install
> `engram-serena-multiplex-kubernaut-family.service` or a
> `io.vectorize.serena-liveness.*` job. The Python multiplex is rollback-only
> during the documented soak window; see
> [`SERENA_MULTIPLEX_CUTOVER.md`](SERENA_MULTIPLEX_CUTOVER.md).

Add the supervisor block to each route in
`~/.engram/runtime/native-instances.toml`:

```toml
[instances."my-repo".backends.serena]
kind = "http"
workspace_routing = true
command = "/path/to/serena"
args = ["start-mcp-server", "--transport", "streamable-http", "--port", "{port}", "--project", "{workspace}"]
allowed_roots = ["/absolute/path/to/my-repo"]
port_base = 19000
idle_ttl_s = 1800
max_processes = 3
```

The supervisor authorizes an exact `allowed_roots` entry (or a registered
linked Git worktree) for every `?workspace` request. The plugin sends the
active checkout as the URL's encoded `workspace` context; unrelated or
arbitrary descendant paths fail closed.

Verify the catalog and one symbol read through the Rust gateway:

```bash
curl -fsS -X POST http://127.0.0.1:8898/mcp/<project> \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' >/tmp/engram-catalog.json
# The Linux runtime path is scripts/run-engram-runtime.sh (public :8896), or
# the deployment's own systemd unit for engram-mcp. There is no tracked
# engram-mcp.service.
```

**Legacy/rollback only:** the shared Serena and project-server units remain
shipped for the documented rollback window. Do not install them for a fresh
Rust topology:

```bash
# rollback-only, not a fresh install
# cp systemd/engram-serena-kubernaut-family.service ~/.config/systemd/user/
# cp systemd/engram-serena-project-server.service ~/.config/systemd/user/
# systemctl --user enable --now engram-serena-kubernaut-family.service
# systemctl --user enable --now engram-serena-project-server.service
```

For self-healing checkout hooks, use the generic or family templates in
[`git-hooks/README.md`](../git-hooks/README.md). Replace the family restart
commands with `systemctl --user restart <unit-name>.service` for Linux.

## 10. Run the native MCP gateway (optional)

When the Rust gateway is the production path, run `engram-mcp` as a user-level
systemd service instead of starting it by hand. The unit is
[`systemd/engram-mcp.service`](../systemd/engram-mcp.service) and mirrors
`launchd/io.vectorize.engram-mcp.plist`:

```bash
mkdir -p ~/.config/systemd/user ~/.engram/logs
cp systemd/engram-mcp.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now engram-mcp.service
systemctl --user status engram-mcp.service
journalctl --user -u engram-mcp.service -f
```

The unit expects `/usr/local/bin/engram-mcp` and the registry at
`~/.engram/runtime/native-instances.toml`; edit `ExecStart` when installing the
release binary elsewhere. Prebuilt binaries and checksum verification are
documented in [`RELEASE-RUST-BINARIES.md`](RELEASE-RUST-BINARIES.md).

## Continue with the platform-agnostic steps

Continue with the platform-agnostic setup in [`INSTALL.md`](INSTALL.md), then
use [`NEW_PROJECT_SETUP.md`](NEW_PROJECT_SETUP.md) for a new project.

## Troubleshooting

### Service won't start
```bash
systemctl --user status hindsight.service
journalctl --user -u hindsight.service --no-pager | tail -50
```

### `Permission denied` reading credentials inside the container
The container runs as non-root uid 1000. Check the host-side file is
world-readable (`chmod 644`), not just correctly SELinux-labeled — `:Z` alone
does not fix a `600`/root-owned file.

### `The embedded database directory /home/hindsight/.pg0 is not writable by this container (UID 1000)`
You're using bare `UserNS=keep-id` instead of `UserNS=keep-id:uid=1000,gid=1000`
(step 5), and your deploying user's own UID isn't 1000. Bare `keep-id`
identity-maps your own UID to itself inside the container (e.g. host UID
1005 stays 1005 inside), which does nothing for the `hindsight` process,
still fixed at container UID 1000 — no `chown` value on the host directory
can fix this, since the container never sees your UID as 1000 in the first
place. Fix: use `UserNS=keep-id:uid=1000,gid=1000` in the Quadlet, and
`chown "$(id -u):$(id -g)"` (not a hardcoded `1000:1000`) on
`~/.engram-linux/pg0-data`. Confirmed live 2026-08-13 on a host where
the deploying user was UID 1005 — this exact error, this exact fix.

### Connection timeouts / DNS failures only inside the container
Look for a leftover firewall rule from another container runtime (Docker,
CNI) on the host before assuming a Hindsight or Podman problem — see the
build-time note in step 4. `Network=host` in `quadlet/hindsight.container`
is the documented, validated fallback.

### Recall returns empty results
Same as macOS: the bank needs at least one retained item. Run
`~/.engram/venv/bin/engram-nightly-learn` manually or
retain a test memory.
