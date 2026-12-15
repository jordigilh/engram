# Issue Ingestion

Issue ingestion is native and owned by the Rust `engram-ingest` binary. It
polls every configured issue stream on startup and on each scan; it is not a
filesystem watcher.

Supported providers:

- **GitHub** issues and pull requests (`github`).
- **Jira** work items (`jira`).
- **GitHub Discussions** (`github_discussions`).
- **GitHub Projects / boards** (`github_projects`).

The default scan interval is 300 seconds. A cold ledger fetches a full snapshot
per stream. Later **GitHub issue/PR** polls fetch a delta bounded by the stored
`updated_at` watermark; Jira, discussions and boards remain full snapshots.
GitHub issues use the provider's `since` filter; GitHub PRs stop client-side
because `/pulls` has no `since`. A delta applies changed items additively and
never deletes absent ones. A delta does not use the page-ETag inventory; a full
pass does, replaying every stored list page URL with its own `If-None-Match` and
reporting `not_modified` only when all return 304. An empty or malformed
inventory always fetches unconditionally, so a cleared cache cannot suppress a
required refetch.

A stream runs a full snapshot when it has no cursor, no watermark,
`last_full_scan_at IS NULL` (including every row after the upgrade), the stream
fingerprint or configured `limit` changed, a malformed watermark or one more
than 60 seconds in the future was stored, or
`full_reconcile_interval_seconds` elapsed. The interval is a reconciliation
eligibility interval, not a hard deletion bound: scan scheduling, execution time
and failed passes add delay. Delta requests overlap the watermark by 60 seconds
so a boundary item or provider indexing lag is never skipped; re-application is
idempotent. A provider failure or rate limit is isolated to its stream and
retried in the same mode on a later pass.

GitHub comments have a separate per-page ETag inventory because a comment edit
does not reliably move a list ETag or `updated_at`. `comment_revalidate_interval_seconds`
(default 21600, minimum 900) bounds comment staleness: stored comment pages are
replayed, a full trailing page is probed with `page=last+1`, and only changed
items are refetched kind-aware (`/pulls/{n}` for PRs, `/issues/{n}` for issues).
The sweep applies additively with `deletions_allowed = false`; a 404/410 on the
item prunes its comment row and logs `gone`, while a gone comment page keeps the
last known row and forces a retry. Neither fails the stream or plans document
deletes. It runs in both full and delta modes, and a completed full
pass resets `issue_cursors.last_comment_sweep_at`.

## Configure the streams

Add the streams to the project's `~/.engram/projects.toml` table. The bank may
be explicit with `issues_bank`, or inferred when exactly one `banks` entry ends
in `-issues`.

```toml
[projects.<project>]
issues_bank = "<project>-issues"
# Optional; default 86400, min 900, max 604800.
full_reconcile_interval_seconds = 86400

[[projects.<project>.issue_sources]]
provider = "github"
repos = ["owner/repo", "owner/another-repo"]
item_kinds = ["issue", "pr"]

[[projects.<project>.issue_sources]]
provider = "github_discussions"
repos = ["owner/repo"]
limit = 50

[[projects.<project>.issue_sources]]
provider = "github_projects"
organization = "owner"
project_numbers = [2, 7]

[[projects.<project>.issue_sources]]
provider = "jira"
server = "https://example.atlassian.net"
email = "operator@example.com"
jql = "parent = EX-123 OR key = EX-123 order by created asc"
```

Use `jql_file` + `jql_template` for a tracked-key list. `jql_template` must
contain `{keys}`. A Jira project or JQL scope is optional; prefer a narrow
scope for a new integration.

The legacy flat keys (`issues_repos`, `pr_repos`, `issue_provider`, `jira_*`)
are still accepted, but `[[issue_sources]]` is the explicit form.

## Credentials

`engram-ingest` reads tokens from the process environment:

| Provider | Environment |
|---|---|
| GitHub issues, PRs, discussions, projects | `GITHUB_TOKEN` or `GH_TOKEN` |
| Jira | `JIRA_API_TOKEN` |

Never put a token in `projects.toml` or a repository. On macOS, the service
wrapper `scripts/run-engram-ingest.sh` fills `GITHUB_TOKEN` from `gh auth token`
and `JIRA_API_TOKEN` from the Keychain item configured by
`JIRA_KEYCHAIN_ACCOUNT` / `JIRA_KEYCHAIN_SERVICE` (defaults `jira-cli` /
`jira-cloud-api-token`).

```bash
gh auth login
security find-generic-password \
  -a jira-cli -s jira-cloud-api-token -w >/dev/null
```

## Backfill once

Install the native binary into `~/.engram/bin` first. To use a prebuilt
release, follow [`RELEASE-RUST-BINARIES.md`](RELEASE-RUST-BINARIES.md) to
extract the tarball, then copy the binary:

```bash
mkdir -p ~/.engram/bin
install -m 0755 engram-<version>-<platform>/engram-ingest ~/.engram/bin/engram-ingest
```

Or build and install it from the repository root:

```bash
cargo build --manifest-path rust/Cargo.toml --release --locked -p engram-ingest
mkdir -p ~/.engram/bin
install -m 0755 rust/target/release/engram-ingest ~/.engram/bin/engram-ingest
```

Then run one scan and drain. A direct binary invocation does not read the
macOS Keychain or `gh` token itself; populate the provider environment first,
or use the installed `~/.engram/run-engram-ingest.sh` wrapper after the service
helper has run.

```bash
export GITHUB_TOKEN="${GITHUB_TOKEN:-$(gh auth token)}"
# export JIRA_API_TOKEN=...  # when a Jira stream is configured

ENGRAM_PROJECTS_CONFIG=~/.engram/projects.toml \
  ~/.engram/bin/engram-ingest run \
    --project <project> --once --drain-timeout 120
```

`--once` exits non-zero when a configured stream was skipped or a job is dead.
A missing token is reported and its stream is skipped, so the exit status is a
useful preflight.

## Run continuously

Render and enable the per-project native service. The helper refuses to start a
second writer while a retired Python unit is still enabled, so pass either
`--python-already-retired` after confirming it is stopped, or
`--retire-python <unit>` on a deployment that still has one.

macOS:

```bash
scripts/engram-ingest-cutover.sh --project <project> --enable \
  --python-already-retired
```

Linux:

```bash
scripts/engram-ingest-cutover.sh --project <project> --enable \
  --python-already-retired
```

The helper installs `~/.engram/run-engram-ingest.sh`, renders
`io.vectorize.engram-ingest.<project>.plist` (macOS) or
`engram-ingest-<project>.service` (Linux), and enables it. Use
`--render-only` to inspect the unit before enabling. If the project sets
`git_sync = true`, the helper adds the native git-sync selector.

## Verify

Check the native unit and its project log:

```bash
# macOS
launchctl print "gui/$(id -u)/io.vectorize.engram-ingest.<project>"
tail -50 ~/.engram/logs/engram-ingest-<project>-stderr.log

# Linux
systemctl --user status engram-ingest-<project>.service
tail -50 ~/.engram/logs/engram-ingest-<project>-stderr.log
```

Expected evidence includes the startup reconciliation summary, per-stream poll
results, and worker drain output. Then verify recall through the project's
issues route, for example by searching for a known issue title or Jira key.

## Troubleshooting

- **A stream is skipped with a missing token**: export `GITHUB_TOKEN` /
  `GH_TOKEN` or `JIRA_API_TOKEN` in the service environment; run
  `gh auth status` for GitHub.
- **Jira key file cannot be read**: check `jql_file` permissions (`0600`) and
  confirm it is non-empty.
- **Rate limited cursor**: expected under a cold first snapshot; the stream
  retries on a later scan and never plans deletes from a failed poll.
- **`--once` exits non-zero**: inspect the per-stream errors in the log; the
  run withheld the affected data rather than reporting a clean backfill.
- **No issue source configured**: confirm the project has at least one
  `[[projects.<project>.issue_sources]]` entry (or the legacy `issues_repos`)
  and an `issues_bank` or unique `-issues` bank.
