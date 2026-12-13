# Prebuilt Rust gateway binaries

GitHub Releases publish standalone builds of the native Engram gateway binaries
(`engram-mcp`, `engram-ingest`, `engram-proxy`). Linux builds run on native
GitHub runners. macOS arm64 builds run locally because the GitHub macOS lane is
not reliable. These are **not** container images. The old Python gateway image
was removed with the Python runtime in #308.

Source of truth for the release process:
[`.github/workflows/release-rust-binaries.yml`](../.github/workflows/release-rust-binaries.yml).

## Release and version policy

- Release tags have the form `rust-v<version>`, for example `rust-v0.2.1`.
- `<version>` must equal `[workspace.package].version` in
  [`rust/Cargo.toml`](../rust/Cargo.toml). The workflow fails before building
  when the tag and the workspace version differ.
- A release contains builds for `linux-amd64`, `linux-arm64`, and
  `macos-arm64`. Linux builds are produced by the GitHub workflow; macOS arm64
  is built and uploaded locally with
  [`scripts/release-macos-local.sh`](../scripts/release-macos-local.sh). There is
  no QEMU, no container build, and no cross-compilation.

## Assets

For release `rust-v0.2.1`:

| Asset | Description |
|-------|-------------|
| `engram-0.2.1-linux-amd64.tar.gz` | Three binaries for linux/amd64 |
| `engram-0.2.1-linux-arm64.tar.gz` | Three binaries for linux/arm64 |
| `engram-0.2.1-macos-arm64.tar.gz` | Three binaries for macos/arm64 |
| `engram-mcp-<platform>`, `engram-ingest-<platform>`, `engram-proxy-<platform>` | Raw binaries, one per platform |
| `SHA256SUMS` | SHA-256 checksums for every asset above |

Each tarball extracts to `engram-<version>-<platform>/` containing the three
binaries.

## Build and upload macOS locally

The GitHub release workflow builds only the Linux assets. After the workflow for
the tag completes successfully, check out the published tag on an arm64 Mac with
an authenticated `gh`:

```bash
git fetch --tags --force origin
git checkout --detach rust-v0.2.1
test -z "$(git status --porcelain)"
scripts/release-macos-local.sh rust-v0.2.1
```

The script verifies the fetched tag matches the workspace version and `HEAD`,
requires a clean working tree, and refuses to run until the Linux release
workflow is complete with all eight Linux assets present. It then builds and
smoke-tests the release binaries, writes the macOS tarball and raw binaries under
`rust/target/release-dist/macos-arm64/`, uploads them to the release, and
regenerates the release's combined `SHA256SUMS` so it covers the Linux and macOS
assets.

The workflow and the local script coordinate through a temporary
`release-lock-<tag>` Git ref held across asset download, checksum generation,
and upload. The workflow retries a held lock for up to 30 minutes; if the script
reports that the lock is held, wait for the in-flight release work and rerun it.
If a crashed run leaves a stale lock, confirm no release work is running and
delete the `release-lock-<tag>` ref before retrying. A local run also holds
`rust/target/release-dist/.release-macos.lock`; remove it only after confirming
no local release script is still running.

## Download and verify

Set the version and platform, then download the assets you need:

```bash
VERSION=0.2.1
PLATFORM=linux-amd64        # linux-amd64 | linux-arm64 | macos-arm64
BASE="https://github.com/jordigilh/engram/releases/download/rust-v${VERSION}"

curl -fLO "${BASE}/engram-${VERSION}-${PLATFORM}.tar.gz"
curl -fLO "${BASE}/SHA256SUMS"
```

Verify the downloaded tarball against the matching line in `SHA256SUMS`:

```bash
# Linux (GNU coreutils)
grep " engram-${VERSION}-${PLATFORM}.tar.gz$" SHA256SUMS | sha256sum -c -

# macOS
grep " engram-${VERSION}-${PLATFORM}.tar.gz$" SHA256SUMS | shasum -a 256 -c -
```

To verify raw binaries instead, run the same command with the asset name, for
example `engram-mcp-linux-amd64`.

## Install and verify

```bash
tar -xzf "engram-${VERSION}-${PLATFORM}.tar.gz"
sudo install -m 0755 "engram-${VERSION}-${PLATFORM}"/engram-* /usr/local/bin/
```

Use `~/.local/bin` instead of `/usr/local/bin` for a per-user install without
`sudo`. Then confirm the binaries run and report the release version:

```bash
engram-mcp --version        # engram-mcp 0.2.1
engram-ingest --version
engram-proxy --version
engram-mcp --help >/dev/null
```

The reported version must match the release tag.

## Service setup

The binaries are plain executables and do not change how the services are
supervised.

### macOS (launchd)

Use the launchd plists under [`launchd/`](../launchd) as described in
[`INSTALL.md`](INSTALL.md). A launchd job selects the executable with `Program`
or the first entry of `ProgramArguments`; it does not use `ExecStart`. Update
that entry to the installed binary path, for example
`/usr/local/bin/engram-mcp`, then reload the job.

### Linux (systemd)

The repository ships a user-level gateway unit at
[`systemd/engram-mcp.service`](../systemd/engram-mcp.service). Install it with:

```bash
mkdir -p ~/.config/systemd/user ~/.engram/logs
cp systemd/engram-mcp.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now engram-mcp.service
systemctl --user status engram-mcp.service
```

The unit expects `~/.engram/runtime/native-instances.toml` and
`/usr/local/bin/engram-mcp`. Edit its `ExecStart` if the registry or binary
lives elsewhere. See
[`INSTALL-linux.md`](INSTALL-linux.md#10-run-the-native-mcp-gateway-optional)
for the surrounding Linux setup.

For systemd, point the unit's `ExecStart` at the installed binary path and
restart the service after upgrading a binary; for launchd, update `Program` or
`ProgramArguments` instead.

## Upgrading

Download the new tarball, verify its checksum, install the binaries over the
existing paths, and restart the services. The gateway version shown by
`--version` is the quickest confirmation that the upgrade took effect.
