#!/usr/bin/env bash
# Cutover acceptance checks for native ingestion (issue #273 / G5).
#
# Verifies, without printing project paths, banks, or credentials:
#   1. no enabled/running Python flow or search service remains;
#   2. the native unit for every expected project is loaded and running;
#   3. the ledger has no dead jobs and every configured issue stream last
#      polled without an error;
#   4. transcript watermarks and issue cursors exist where expected.
#
# Usage:
#   scripts/verify-native-ingestion.sh --project <name> [--project <name> ...]
#       [--config <projects.toml>] [--allow-missing-cursors]
#       [--allow-rate-limited]
#
# Exit status is non-zero when any check fails. Use --allow-missing-cursors
# during a staged rollout whose issue streams have not polled yet.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

ENGRAM_HOME="${ENGRAM_HOME:-$HOME/.engram}"
CONFIG="${ENGRAM_PROJECTS_CONFIG:-$ENGRAM_HOME/projects.toml}"
ALLOW_MISSING_CURSORS=0
ALLOW_RATE_LIMITED=0
PROJECTS=()

while [ $# -gt 0 ]; do
    case "$1" in
        --project) PROJECTS+=("${2:-}"); shift 2 ;;
        --config) CONFIG="${2:-}"; shift 2 ;;
        --allow-missing-cursors) ALLOW_MISSING_CURSORS=1; shift ;;
        --allow-rate-limited) ALLOW_RATE_LIMITED=1; shift ;;
        -h|--help) sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown argument: $1" >&2; exit 1 ;;
    esac
done

if [ "${#PROJECTS[@]}" -eq 0 ]; then
    echo "at least one --project is required" >&2
    exit 1
fi

FAILURES=0
fail() { printf 'FAIL: %s\n' "$*"; FAILURES=$((FAILURES + 1)); }
ok() { printf 'ok: %s\n' "$*"; }

PROJECT_LIST="$(printf '%s\n' "${PROJECTS[@]}")"

# --- 1. Python flow/search services -----------------------------------------
if [ "$(uname -s)" = "Darwin" ]; then
    if pgrep -fl 'engram-flows-configured|engram-search-configured' >/dev/null 2>&1; then
        fail "a Python flow/search process is still running"
        pgrep -fl 'engram-flows-configured|engram-search-configured' | sed -E 's#/Users/[^ ]+#<path>#g'
    else
        ok "no engram-flows-configured/engram-search-configured process"
    fi
    LOADED_PY=0
    for plist in "$HOME"/Library/LaunchAgents/*.plist; do
        [ -f "$plist" ] || continue
        if plutil -p "$plist" 2>/dev/null | grep -Eq 'engram-flows-configured|engram-search-configured'; then
            label="$(basename "$plist" .plist)"
            if launchctl print "gui/$(id -u)/$label" >/dev/null 2>&1; then
                LOADED_PY=1
                fail "Python unit is still loaded: $label"
            fi
        fi
    done
    [ "$LOADED_PY" -eq 0 ] && ok "no loaded Python flow/search unit"
else
    if pgrep -fl 'engram-flows-configured|engram-search-configured' >/dev/null 2>&1; then
        fail "a Python flow/search process is still running"
    else
        ok "no engram-flows-configured/engram-search-configured process"
    fi
    if systemctl --user list-unit-files 'engram-cocoindex*' --no-legend 2>/dev/null | grep -q enabled; then
        fail "a Python flow/search systemd unit is still enabled"
    else
        ok "no enabled Python flow/search systemd unit"
    fi
fi

# --- 2. Native units ---------------------------------------------------------
while IFS= read -r project; do
    [ -n "$project" ] || continue
    if [ "$(uname -s)" = "Darwin" ]; then
        label="io.vectorize.engram-ingest.$project"
        if ! launchctl print "gui/$(id -u)/$label" >/dev/null 2>&1; then
            fail "native unit not loaded: $label"
            continue
        fi
        pid="$(launchctl list | awk -v label="$label" '$3 == label { print $1 }')"
        if [ -z "$pid" ] || [ "$pid" = "-" ]; then
            fail "native unit loaded but not running: $label"
        else
            ok "native unit running: $label"
        fi
    else
        unit="engram-ingest-$project.service"
        if ! systemctl --user is-active --quiet "$unit"; then
            fail "native unit not active: $unit"
        else
            ok "native unit active: $unit"
        fi
    fi
done <<< "$PROJECT_LIST"

# --- 3/4. Ledger checks ------------------------------------------------------
PROJECT_SQL="$(python3 - "${PROJECTS[@]}" <<'PY'
import sys
print(",".join("'" + value.replace("'", "''") + "'" for value in sys.argv[1:]))
PY
)"
DSN="${COCOINDEX_PG_URL:-}"
if [ -z "$DSN" ]; then
    DSN="$(python3 - "$CONFIG" <<'PY'
import sys, tomllib
with open(sys.argv[1], "rb") as handle:
    document = tomllib.load(handle)
dsn = document.get("defaults", {}).get("pg_dsn")
if not dsn:
    raise SystemExit("no COCOINDEX_PG_URL and no [defaults] pg_dsn")
print(dsn)
PY
)"
fi

query() { psql "$DSN" -Atqc "$1" 2>/dev/null; }

if ! command -v psql >/dev/null 2>&1; then
    fail "psql not available; cannot verify the ledger"
else
    dead="$(query "SELECT count(*) FROM engram_ingest.jobs j JOIN engram_ingest.sources s ON s.id = j.source_id WHERE j.state = 'dead' AND s.project IN ($PROJECT_SQL)" || echo "?")"
    pending="$(query "SELECT count(*) FROM engram_ingest.jobs j JOIN engram_ingest.sources s ON s.id = j.source_id WHERE j.state IN ('pending','leased') AND s.project IN ($PROJECT_SQL)" || echo "?")"
    stale_leased="$(query "SELECT count(*) FROM engram_ingest.jobs j JOIN engram_ingest.sources s ON s.id = j.source_id WHERE j.state = 'leased' AND j.updated_at < now() - interval '30 minutes' AND s.project IN ($PROJECT_SQL)" || echo "?")"
    if [ "$dead" = "0" ]; then
        ok "no dead ledger jobs for the selected projects"
    else
        fail "dead ledger jobs: $dead"
    fi
    if [ "$stale_leased" = "0" ]; then
        ok "no job leased longer than 30 minutes"
    else
        fail "stale leased jobs: $stale_leased"
    fi
    if [ "$pending" = "?" ]; then
        fail "could not query pending/leased jobs (check the ledger DSN and permissions)"
    else
        ok "pending/leased ledger jobs: $pending"
    fi

    if [ "$ALLOW_RATE_LIMITED" -eq 1 ]; then
        errors="$(query "SELECT count(*) FROM engram_ingest.issue_cursors c JOIN engram_ingest.sources s ON s.id = c.source_id WHERE c.status = 'error' AND (c.last_error IS NULL OR c.last_error NOT LIKE '%rate limited%') AND s.project IN ($PROJECT_SQL)" || echo "?")"
        limited="$(query "SELECT count(*) FROM engram_ingest.issue_cursors c JOIN engram_ingest.sources s ON s.id = c.source_id WHERE c.status = 'error' AND c.last_error LIKE '%rate limited%' AND s.project IN ($PROJECT_SQL)" || echo "?")"
        ok "rate-limited issue cursors (allowed during soak): $limited"
    else
        errors="$(query "SELECT count(*) FROM engram_ingest.issue_cursors c JOIN engram_ingest.sources s ON s.id = c.source_id WHERE c.status = 'error' AND s.project IN ($PROJECT_SQL)" || echo "?")"
    fi
    if [ "$errors" = "0" ]; then
        ok "no non-rate-limited issue cursor errors for the selected projects"
    else
        fail "issue cursors in error state: $errors"
    fi

    if [ "$ALLOW_MISSING_CURSORS" -eq 0 ]; then
        missing="$(query "SELECT count(*) FROM engram_ingest.sources s WHERE s.source_kind NOT IN ('docs','transcript') AND s.project IN ($PROJECT_SQL) AND NOT EXISTS (SELECT 1 FROM engram_ingest.issue_cursors c WHERE c.source_id = s.id)" || echo "?")"
        if [ "$missing" = "0" ]; then
            ok "every issue source for the selected projects has a cursor"
        else
            fail "issue sources without a cursor: $missing (check provider credentials and poll logs)"
        fi
    fi

    sources="$(query "SELECT count(*) FROM engram_ingest.sources WHERE project IN ($PROJECT_SQL)" || echo "?")"
    if [ "$sources" = "?" ]; then
        fail "could not query ledger sources (check the ledger DSN and permissions)"
    else
        ok "ledger sources for the selected projects: $sources"
    fi
    transcript_sources="$(query "SELECT count(*) FROM engram_ingest.sources WHERE source_kind = 'transcript' AND project IN ($PROJECT_SQL)" || echo "?")"
    watermarks="$(query "SELECT count(*) FROM engram_ingest.transcript_watermarks w JOIN engram_ingest.sources s ON s.id = w.source_id WHERE s.project IN ($PROJECT_SQL)" || echo "?")"
    if [ "$transcript_sources" = "0" ]; then
        ok "no transcript source configured for the selected projects"
    elif [ "$watermarks" -ge "$transcript_sources" ] 2>/dev/null; then
        ok "transcript watermarks present: $watermarks"
    else
        fail "transcript sources without a watermark: sources=$transcript_sources watermarks=$watermarks"
    fi
fi

if [ "$FAILURES" -ne 0 ]; then
    printf '\n%d check(s) failed\n' "$FAILURES"
    exit 1
fi
printf '\nall cutover checks passed\n'
