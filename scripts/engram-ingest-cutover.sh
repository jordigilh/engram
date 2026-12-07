#!/usr/bin/env bash
# Per-project cutover helper for native ingestion (issue #273 / G5).
#
# Renders and optionally enables the native engram-ingest service for one
# project, and (optionally) retires the matching Python flow unit. It never
# deletes a Python plist/unit: retired units are moved to a timestamped backup
# directory so the G6 rollback stays operable.
#
# Usage:
#   scripts/engram-ingest-cutover.sh --project <name> [--enable] [--render-only]
#       [--retire-python <launchd-label-or-systemd-unit>]
#       [--python-already-retired]
#       [--home <engram-home>] [--config <projects.toml>] [--dry-run]
#
# `--enable` requires either `--retire-python` (retires the Python writer
# first) or `--python-already-retired` (the operator has already stopped it).
# This is the single-writer guard: two writers on one stream/checkout double
# retains and double `git pull`.
#
# macOS:
#   native unit  -> ~/Library/LaunchAgents/io.vectorize.engram-ingest.<name>.plist
# Linux:
#   native unit  -> ~/.config/systemd/user/engram-ingest-<name>.service
set -euo pipefail

if ! python3 -c 'import tomllib' >/dev/null 2>&1; then
    echo "scripts/engram-ingest-cutover.sh requires Python 3.11+ (tomllib) as python3" >&2
    exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

PROJECT=""
ENGRAM_HOME="${ENGRAM_HOME:-$HOME/.engram}"
CONFIG="${ENGRAM_PROJECTS_CONFIG:-$ENGRAM_HOME/projects.toml}"
CONFIG_EXPLICIT=0
ENABLE=0
RENDER_ONLY=0
DRY_RUN=0
RETIRE_PYTHON=""
ALREADY_RETIRED=0
BACKUP=""

usage() {
    sed -n '2,23p' "$0" | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

while [ $# -gt 0 ]; do
    case "$1" in
        --project) PROJECT="${2:-}"; shift 2 ;;
        --home) ENGRAM_HOME="${2:-}"; shift 2 ;;
        --config) CONFIG="${2:-}"; CONFIG_EXPLICIT=1; shift 2 ;;
        --enable) ENABLE=1; shift ;;
        --render-only) RENDER_ONLY=1; shift ;;
        --dry-run) DRY_RUN=1; shift ;;
        --retire-python) RETIRE_PYTHON="${2:-}"; shift 2 ;;
        --python-already-retired) ALREADY_RETIRED=1; shift ;;
        -h|--help) usage 0 ;;
        *) echo "unknown argument: $1" >&2; usage 1 ;;
    esac
done

[ -n "$PROJECT" ] || { echo "--project is required" >&2; usage 1; }
if [ "$CONFIG_EXPLICIT" -eq 0 ] && [ -z "${ENGRAM_PROJECTS_CONFIG:-}" ]; then
    CONFIG="$ENGRAM_HOME/projects.toml"
fi
ENGRAM_HOME="$(python3 -c 'import os,sys; print(os.path.abspath(os.path.expanduser(sys.argv[1])))' "$ENGRAM_HOME")"
CONFIG="$(python3 -c 'import os,sys; print(os.path.abspath(os.path.expanduser(sys.argv[1])))' "$CONFIG")"
BINARY="$ENGRAM_HOME/bin/engram-ingest"
case "$PROJECT" in
    [A-Za-z0-9]*) ;;
    *) echo "invalid project name: $PROJECT" >&2; exit 1 ;;
esac
case "$PROJECT" in
    *[!A-Za-z0-9._-]*) echo "invalid project name: $PROJECT" >&2; exit 1 ;;
esac
[ -r "$CONFIG" ] || { echo "projects config not readable: $CONFIG" >&2; exit 1; }
if [ "$RENDER_ONLY" -eq 1 ] && [ "$ENABLE" -eq 1 ]; then
    echo "--render-only and --enable are mutually exclusive" >&2
    exit 1
fi
if [ "$RENDER_ONLY" -eq 1 ] && [ -n "$RETIRE_PYTHON" ]; then
    echo "--render-only cannot retire a Python unit" >&2
    exit 1
fi
if [ -n "$RETIRE_PYTHON" ] && [ "$ALREADY_RETIRED" -eq 1 ]; then
    echo "--retire-python and --python-already-retired are mutually exclusive" >&2
    exit 1
fi
if [ "$ENABLE" -eq 1 ] && [ -z "$RETIRE_PYTHON" ] && [ "$ALREADY_RETIRED" -eq 0 ]; then
    echo "--enable needs --retire-python <unit> or --python-already-retired;" >&2
    echo "refusing to start a second writer beside the Python flow" >&2
    exit 1
fi


if [ "$RENDER_ONLY" -eq 0 ] && [ ! -x "$BINARY" ]; then
    echo "native binary is not installed at $BINARY (build it with:" >&2
    echo "  cargo build --release -p engram-ingest --locked && install -m 0755 rust/target/release/engram-ingest $BINARY)" >&2
    exit 1
fi

run() {
    if [ "$DRY_RUN" -eq 1 ]; then
        printf '+ %s\n' "$*"
    else
        "$@"
    fi
}

git_sync_enabled() {
    python3 - "$CONFIG" "$PROJECT" <<'PY'
import sys, tomllib
with open(sys.argv[1], "rb") as handle:
    document = tomllib.load(handle)
project = document.get("projects", {}).get(sys.argv[2])
if project is None:
    raise SystemExit(f"project {sys.argv[2]!r} is not in {sys.argv[1]}")
defaults = document.get("defaults", {})
enabled = project.get("git_sync", defaults.get("git_sync", False))
print("yes" if enabled else "no")
PY
}

GIT_SYNC="$(git_sync_enabled)"

render() {
    local platform="$1"
    local template="$2"
    local output="$3"
    local rendered
    rendered="$(python3 - "$platform" "$template" "$ENGRAM_HOME" "$HOME" "$PROJECT" "$CONFIG" "$GIT_SYNC" <<'PY'
import re
import sys

platform, template, home, user_home, project, config, git_sync = sys.argv[1:8]
with open(template) as handle:
    body = handle.read()
body = body.replace("__ENGRAM_HOME__", home)
body = body.replace("__HOME__", user_home)
body = body.replace("__PROJECT__", project)
body = body.replace("__CONFIG__", config)
if platform == "launchd":
    if git_sync != "yes":
        body = re.sub(r"[ \t]*<!-- BEGIN GIT SYNC -->.*?<!-- END GIT SYNC -->\n?", "", body, flags=re.S)
else:
    args = f"--git-sync-project {project}" if git_sync == "yes" else ""
    body = body.replace("__GIT_SYNC_ARGS__", args)
sys.stdout.write(body)
PY
)"
    if [ "$DRY_RUN" -eq 1 ]; then
        printf '%s\n' "$rendered"
        return
    fi
    mkdir -p "$(dirname "$output")"
    local temp
    temp="$(mktemp "$(dirname "$output")/.engram-ingest-render.XXXXXX")"
    printf '%s\n' "$rendered" > "$temp"
    if [ "$platform" = "launchd" ]; then
        plutil -lint "$temp" >/dev/null
    fi
    mv "$temp" "$output"
}

backup_dir() {
    printf '%s/runtime/plist-backups-%s' "$ENGRAM_HOME" "$(date +%Y%m%d-%H%M%S)"
}

retire_python_launchd() {
    local label="$1"
    local plist="$HOME/Library/LaunchAgents/$label.plist"
    if launchctl print "gui/$(id -u)/$label" >/dev/null 2>&1; then
        run launchctl bootout "gui/$(id -u)/$label"
        if [ "$DRY_RUN" -eq 0 ] && launchctl print "gui/$(id -u)/$label" >/dev/null 2>&1; then
            echo "could not retire $label; refusing to start a second writer" >&2
            exit 1
        fi
    fi
    if [ -f "$plist" ]; then
        BACKUP="$(backup_dir)"
        run mkdir -p "$BACKUP"
        run mv "$plist" "$BACKUP/"
        if [ "$DRY_RUN" -eq 0 ] && [ ! -f "$BACKUP/$label.plist" ]; then
            echo "rollback copy missing after retiring $label" >&2
            exit 1
        fi
        echo "retired Python unit $label (rollback copy: $BACKUP/$label.plist)"
    else
        echo "no plist found for $label; pass --python-already-retired only after confirming the writer is stopped" >&2
        exit 1
    fi
}

retire_python_systemd() {
    local unit="$1"
    case "$unit" in
        *.service) ;;
        *) unit="$unit.service" ;;
    esac
    local path="$HOME/.config/systemd/user/$unit"
    if systemctl --user is-active --quiet "$unit" 2>/dev/null; then
        run systemctl --user disable --now "$unit"
        if [ "$DRY_RUN" -eq 0 ] && systemctl --user is-active --quiet "$unit" 2>/dev/null; then
            echo "could not stop $unit; refusing to start a second writer" >&2
            exit 1
        fi
    else
        # The unit may be enabled but not running; remove the wants symlink
        # before moving the file so verification cannot still see it enabled.
        run systemctl --user disable "$unit" 2>/dev/null || true
        if [ "$DRY_RUN" -eq 0 ] && systemctl --user is-enabled --quiet "$unit" 2>/dev/null; then
            echo "could not disable $unit; refusing to start a second writer" >&2
            exit 1
        fi
    fi
    if [ -f "$path" ]; then
        BACKUP="$(backup_dir)"
        run mkdir -p "$BACKUP"
        run mv "$path" "$BACKUP/"
        if [ "$DRY_RUN" -eq 0 ] && [ ! -f "$BACKUP/$unit" ]; then
            echo "rollback copy missing after retiring $unit" >&2
            exit 1
        fi
        echo "retired Python unit $unit (rollback copy: $BACKUP/$unit)"
    else
        echo "no unit file found for $unit; pass --python-already-retired only after confirming the writer is stopped" >&2
        exit 1
    fi
}

restore_python() {
    local label="$1"
    if [ -z "$BACKUP" ] || [ ! -f "$BACKUP/$label.plist" ]; then
        return 1
    fi
    cp "$BACKUP/$label.plist" "$HOME/Library/LaunchAgents/$label.plist"
    launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/$label.plist"
    return 0
}

install_wrapper() {
    local source="$REPO_ROOT/scripts/run-engram-ingest.sh"
    local target="$ENGRAM_HOME/run-engram-ingest.sh"
    if [ "$DRY_RUN" -eq 1 ]; then
        printf '+ install -m 0755 %s %s\n' "$source" "$target"
    else
        install -m 0755 "$source" "$target"
        mkdir -p "$ENGRAM_HOME/logs"
    fi
}

case "$(uname -s)" in
    Darwin)
        LABEL="io.vectorize.engram-ingest.$PROJECT"
        TARGET="$HOME/Library/LaunchAgents/$LABEL.plist"
        RENDER_TARGET="$TARGET"
        if [ "$ENABLE" -eq 0 ]; then
            RENDER_TARGET="$ENGRAM_HOME/runtime/rendered/$LABEL.plist"
        fi
        install_wrapper
        render launchd "$REPO_ROOT/launchd/io.vectorize.engram-ingest.plist" "$RENDER_TARGET"
        # Retire Python first: two writers for one checkout/stream would double
        # retain and double `git pull`. The short gap is preferable to overlap.
        if [ -n "$RETIRE_PYTHON" ] && [ "$DRY_RUN" -eq 0 ]; then
            retire_python_launchd "$RETIRE_PYTHON"
        fi
        if [ "$ENABLE" -eq 1 ] && [ "$DRY_RUN" -eq 0 ]; then
            launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || true
            if ! launchctl bootstrap "gui/$(id -u)" "$TARGET"; then
                echo "native bootstrap failed; restoring the retired Python unit" >&2
                if [ -n "$RETIRE_PYTHON" ] && restore_python "$RETIRE_PYTHON"; then
                    rm -f "$TARGET"
                    echo "restored $RETIRE_PYTHON" >&2
                else
                    echo "restore manually from ${BACKUP:-<no backup>}" >&2
                fi
                exit 1
            fi
            launchctl kickstart -k "gui/$(id -u)/$LABEL"
            echo "enabled $LABEL"
        fi
        echo "native unit: $RENDER_TARGET"
        ;;
    Linux)
        UNIT="engram-ingest-$PROJECT.service"
        TARGET="$HOME/.config/systemd/user/$UNIT"
        RENDER_TARGET="$TARGET"
        if [ "$ENABLE" -eq 0 ]; then
            RENDER_TARGET="$ENGRAM_HOME/runtime/rendered/$UNIT"
        fi
        install_wrapper
        render systemd "$REPO_ROOT/systemd/engram-ingest.service" "$RENDER_TARGET"
        # Retire Python first: two writers for one checkout/stream would double
        # retain and double `git pull`. The short gap is preferable to overlap.
        if [ -n "$RETIRE_PYTHON" ] && [ "$DRY_RUN" -eq 0 ]; then
            retire_python_systemd "$RETIRE_PYTHON"
        fi
        if [ "$ENABLE" -eq 1 ] && [ "$DRY_RUN" -eq 0 ]; then
            systemctl --user daemon-reload
            if ! systemctl --user enable --now "$UNIT"; then
                echo "native enable failed; restore the retired Python unit from ${BACKUP:-<no backup>}" >&2
                exit 1
            fi
            echo "enabled $UNIT"
        fi
        echo "native unit: $RENDER_TARGET"
        ;;
    *)
        echo "unsupported platform: $(uname -s)" >&2
        exit 1
        ;;
esac

echo "git_sync for $PROJECT: $GIT_SYNC"
