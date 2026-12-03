#!/bin/sh
# Serena Python rollback artifact helper (issue #289).
#
# Create a same-home rollback archive from a pre-cutover git ref plus the
# deployed venv console script and live launchd/systemd definitions, verify it
# against a SHA-256 manifest, and rehearse a restore without writing to the
# live tree. The restored console script keeps the original venv shebang, so
# restore to the same ~/.engram layout (or copy a matching venv in place first).
#
# Usage:
#   scripts/serena-cutover-artifact.sh create \
#     --home "$HOME/.engram" --user-home "$HOME" --repo . \
#     --ref <pre-cutover-ref> --code-ref <cutover-ref> \
#     --dest "$HOME/.engram/artifacts"
#   scripts/serena-cutover-artifact.sh verify --artifact FILE [--sha256 HEX]
#   scripts/serena-cutover-artifact.sh restore --artifact FILE \
#     --home DIR [--sha256 HEX] [--rehearse]
#   scripts/serena-cutover-artifact.sh selftest

set -eu

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
REPO_ROOT=$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)

usage() {
    sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'
}

die() {
    printf 'serena-cutover-artifact: %s\n' "$*" >&2
    exit 1
}

if command -v sha256sum >/dev/null 2>&1; then
    HASH_TOOL=sha256sum
else
    HASH_TOOL="shasum -a 256"
fi

hash_file() {
    if [ "$HASH_TOOL" = "sha256sum" ]; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

hash_check() {
    if [ "$HASH_TOOL" = "sha256sum" ]; then
        sha256sum -c "$1"
    else
        shasum -a 256 -c "$1"
    fi
}

required_member() {
    [ -f "$1" ] || die "required rollback input missing: $1"
}

prepare_stage() {
    stage=$1
    repo=$2
    ref=$3
    home=$4
    user_home=$5
    code_ref=$6

    mkdir -p "$stage/venv/bin" "$stage/deployed"
    git -C "$repo" archive "$ref" \
        src/engram/__init__.py \
        src/engram/pipeline/serena_supervisor.py \
        src/engram/pipeline/serena_workspaces.py \
        src/engram/pipeline/serena_liveness.py \
        src/engram/pipeline/zvec_policy.py \
        launchd systemd scripts/serena-launchd-supervisor.py \
        | tar -x -C "$stage"
    # serena_multiplex.py carries rollback-path fixes made after the templates
    # were removed; take it from the cutover commit, not the old template ref.
    git -C "$repo" archive "$code_ref" src/engram/pipeline/serena_multiplex.py \
        | tar -x -C "$stage"
    required_member "$stage/src/engram/__init__.py"
    required_member "$stage/src/engram/pipeline/serena_multiplex.py"
    required_member "$stage/scripts/serena-launchd-supervisor.py"
    required_member "$stage/launchd/io.vectorize.serena-multiplex.kubernaut-family.plist"
    required_member "$stage/systemd/engram-serena-multiplex-kubernaut-family.service"
    required_member "$home/venv/bin/engram-serena-multiplex"
    cp "$home/venv/bin/engram-serena-multiplex" "$stage/venv/bin/engram-serena-multiplex"

    for source in \
        "$user_home"/Library/LaunchAgents/io.vectorize.serena-multiplex.*.plist \
        "$user_home"/Library/LaunchAgents/io.vectorize.serena-liveness.*.plist \
        "$user_home"/.config/systemd/user/engram-serena-multiplex*.service \
        "$user_home"/.config/systemd/user/*serena-liveness*.service
    do
        [ -e "$source" ] || continue
        relative=${source#"$user_home"/}
        mkdir -p "$stage/deployed/$(dirname "$relative")"
        cp "$source" "$stage/deployed/$relative"
    done
    if ! find "$stage/deployed" -type f -name '*serena-multiplex*' | grep -q .; then
        # No live multiplex definition was present (fresh/staged host). A
        # liveness-only live home must not suppress this fallback.
        mkdir -p "$stage/deployed/Library/LaunchAgents" \
            "$stage/deployed/.config/systemd/user"
        cp "$stage/launchd/io.vectorize.serena-multiplex.kubernaut-family.plist" \
            "$stage/deployed/Library/LaunchAgents/"
        cp "$stage/systemd/engram-serena-multiplex-kubernaut-family.service" \
            "$stage/deployed/.config/systemd/user/"
    fi
}

create_archive() {
    home=
    user_home=
    repo=
    ref=
    code_ref=
    dest=
    name=
    while [ "$#" -gt 0 ]; do
        case "$1" in
            --home) home=$2; shift 2 ;;
            --user-home) user_home=$2; shift 2 ;;
            --repo) repo=$2; shift 2 ;;
            --ref) ref=$2; shift 2 ;;
            --code-ref) code_ref=$2; shift 2 ;;
            --dest) dest=$2; shift 2 ;;
            --name) name=$2; shift 2 ;;
            *) die "unknown create option: $1" ;;
        esac
    done
    [ -n "$home" ] && [ -n "$user_home" ] && [ -n "$repo" ] && [ -n "$ref" ] && [ -n "$dest" ] \
        || die "create requires --home, --user-home, --repo, --ref, and --dest"
    [ -d "$home" ] || die "home not found: $home"
    [ -d "$repo" ] || die "repo not found: $repo"
    [ -n "$code_ref" ] || code_ref=$ref
    mkdir -p "$dest"
    stamp=$(date -u +%Y%m%dT%H%M%SZ)
    [ -n "$name" ] || name="serena-python-rollback-$stamp.tar.gz"
    case "$name" in
        */*|*..*) die "--name must not contain / or .." ;;
    esac
    archive="$dest/$name"
    stage=$(mktemp -d "${TMPDIR:-/tmp}/serena-cutover-artifact.XXXXXX")
    trap 'rm -rf "$stage"' EXIT INT TERM
    prepare_stage "$stage" "$repo" "$ref" "$home" "$user_home" "$code_ref"

    (
        cd "$stage"
        {
            find . -type f ! -name MANIFEST.sha256 | sed 's#^\./##' | LC_ALL=C sort |
            while IFS= read -r file; do
                printf '%s  %s\n' "$(hash_file "$file")" "$file"
            done
        } > MANIFEST.sha256
    )
    tar -czf "$archive" -C "$stage" .
    digest=$(hash_file "$archive")
    printf 'created %s\n' "$archive"
    printf 'sha256=%s\n' "$digest"
}

verify_archive() {
    artifact=
    expected=
    while [ "$#" -gt 0 ]; do
        case "$1" in
            --artifact) artifact=$2; shift 2 ;;
            --sha256) expected=$2; shift 2 ;;
            *) die "unknown verify option: $1" ;;
        esac
    done
    [ -n "$artifact" ] || die "verify requires --artifact"
    [ -f "$artifact" ] || die "artifact not found: $artifact"
    if [ -n "$expected" ]; then
        actual=$(hash_file "$artifact")
        [ "$actual" = "$expected" ] || die "archive digest mismatch: expected $expected, got $actual"
    fi
    work=$(mktemp -d "${TMPDIR:-/tmp}/serena-artifact-verify.XXXXXX")
    trap 'rm -rf "$work"' EXIT INT TERM
    tar -tzf "$artifact" > "$work/members.txt"
    while IFS= read -r member; do
        case "$member" in
            /*|../*|*/../*) die "unsafe archive member: $member" ;;
        esac
    done < "$work/members.txt"
    tar -tvzf "$artifact" > "$work/list.txt"
    while IFS= read -r line; do
        case "$(printf '%s' "$line" | cut -c1)" in
            -|d) ;;
            *) die "unsafe archive member type in: $line" ;;
        esac
    done < "$work/list.txt"
    tar -xzf "$artifact" -C "$work"
    required_member "$work/MANIFEST.sha256"
    (cd "$work" && hash_check MANIFEST.sha256 >/dev/null) || die "manifest verification failed"
    manifest_paths=$(awk '{print $2}' "$work/MANIFEST.sha256" | LC_ALL=C sort)
    actual_paths=$(cd "$work" && find . -type f ! -name MANIFEST.sha256 ! -name members.txt ! -name list.txt | sed 's#^\./##' | LC_ALL=C sort)
    [ "$manifest_paths" = "$actual_paths" ] || die "archive members do not match the manifest"
    printf 'verified %s\n' "$artifact"
}

restore_archive() {
    artifact=
    destination=
    expected=
    rehearse=0
    while [ "$#" -gt 0 ]; do
        case "$1" in
            --artifact) artifact=$2; shift 2 ;;
            --home) destination=$2; shift 2 ;;
            --sha256) expected=$2; shift 2 ;;
            --rehearse) rehearse=1; shift ;;
            *) die "unknown restore option: $1" ;;
        esac
    done
    [ -n "$artifact" ] && [ -n "$destination" ] \
        || die "restore requires --artifact and --home"
    if [ -n "$expected" ]; then
        verify_archive --artifact "$artifact" --sha256 "$expected"
    else
        verify_archive --artifact "$artifact"
    fi
    mkdir -p "$destination"
    tar -xzf "$artifact" -C "$destination"
    required_member "$destination/venv/bin/engram-serena-multiplex"
    required_member "$destination/src/engram/pipeline/serena_multiplex.py"
    required_member "$destination/scripts/serena-launchd-supervisor.py"
    if [ "$rehearse" -eq 1 ]; then
        MODULE_ROOT="$destination/src" python3 -S - <<'PY'
import os
import pathlib
import sys

root = pathlib.Path(os.environ["MODULE_ROOT"]).resolve()
sys.path.insert(0, str(root))
for name in (
    "serena_multiplex",
    "serena_supervisor",
    "serena_workspaces",
    "serena_liveness",
    "zvec_policy",
):
    module = __import__("engram.pipeline." + name, fromlist=["*"])
    path = pathlib.Path(module.__file__).resolve()
    if not path.is_relative_to(root):
        raise SystemExit(f"{name} imported outside the rehearsal tree: {path}")
    print(name, path)
PY
    fi
    printf 'restored %s to %s\n' "$artifact" "$destination"
}

selftest() {
    tmp=$(mktemp -d "${TMPDIR:-/tmp}/serena-artifact-selftest.XXXXXX")
    trap 'rm -rf "$tmp"' EXIT INT TERM
    repo="$tmp/repo"
    home="$tmp/engram"
    user_home="$tmp/user"
    dest="$tmp/artifacts"
    mkdir -p "$repo/src/engram/pipeline" "$repo/launchd" "$repo/systemd" \
        "$repo/scripts" "$home/venv/bin" "$user_home/Library/LaunchAgents" \
        "$user_home/.config/systemd/user" "$dest"
    cp "$REPO_ROOT/src/engram/__init__.py" "$repo/src/engram/__init__.py"
    for module in serena_multiplex serena_supervisor serena_workspaces serena_liveness zvec_policy; do
        cp "$REPO_ROOT/src/engram/pipeline/$module.py" "$repo/src/engram/pipeline/$module.py"
    done
    printf '#!/bin/sh\nexit 0\n' > "$repo/scripts/serena-launchd-supervisor.py"
    printf '<plist/>\n' > "$repo/launchd/io.vectorize.serena-multiplex.kubernaut-family.plist"
    printf '[Unit]\n' > "$repo/systemd/engram-serena-multiplex-kubernaut-family.service"
    printf '#!/bin/sh\nexit 0\n' > "$home/venv/bin/engram-serena-multiplex"
    chmod +x "$home/venv/bin/engram-serena-multiplex"
    printf '<plist>deployed</plist>\n' > \
        "$user_home/Library/LaunchAgents/io.vectorize.serena-multiplex.kubernaut-family.plist"
    printf '[Unit]\n' > \
        "$user_home/.config/systemd/user/engram-serena-multiplex-kubernaut-family.service"
    (
        cd "$repo"
        git init -q
        git add .
        git -c user.name=test -c user.email=test@example.com commit -qm "pre-cutover"
    )
    create_archive --home "$home" --user-home "$user_home" --repo "$repo" \
        --ref HEAD --dest "$dest" --name rollback.tar.gz >/dev/null
    digest=$(hash_file "$dest/rollback.tar.gz")
    verify_archive --artifact "$dest/rollback.tar.gz" --sha256 "$digest" >/dev/null
    restore_archive --artifact "$dest/rollback.tar.gz" --home "$tmp/restored" \
        --sha256 "$digest" --rehearse >/dev/null
    required_member "$tmp/restored/deployed/Library/LaunchAgents/io.vectorize.serena-multiplex.kubernaut-family.plist"
    for module in serena_multiplex serena_supervisor serena_workspaces serena_liveness zvec_policy; do
        tar -tzf "$dest/rollback.tar.gz" | grep -q "src/engram/pipeline/$module.py" \
            || die "selftest archive missing $module"
    done
    empty="$tmp/empty-user"
    mkdir -p "$empty"
    create_archive --home "$home" --user-home "$empty" --repo "$repo" \
        --ref HEAD --dest "$tmp/fallback" --name fallback.tar.gz >/dev/null
    tar -tzf "$tmp/fallback/fallback.tar.gz" \
        | grep -q 'deployed/Library/LaunchAgents/io.vectorize.serena-multiplex.kubernaut-family.plist' \
        || die "empty live-home fallback did not stage a launchd plist"
    liveness_only="$tmp/liveness-only"
    mkdir -p "$liveness_only/Library/LaunchAgents"
    printf '<plist/>\n' > \
        "$liveness_only/Library/LaunchAgents/io.vectorize.serena-liveness.kubernaut-family.plist"
    create_archive --home "$home" --user-home "$liveness_only" --repo "$repo" \
        --ref HEAD --dest "$tmp/liveness-fallback" --name liveness.tar.gz >/dev/null
    tar -tzf "$tmp/liveness-fallback/liveness.tar.gz" \
        | grep -q 'deployed/Library/LaunchAgents/io.vectorize.serena-multiplex.kubernaut-family.plist' \
        || die "liveness-only live home did not stage the multiplex fallback"

    # Negative checks: traversal names, unsafe archive members, tampered manifest.
    if ( create_archive --home "$home" --user-home "$user_home" --repo "$repo" \
        --ref HEAD --dest "$tmp/negative" --name ../escape.tar.gz >/dev/null 2>&1 ); then
        die "create accepted a traversal --name"
    fi
    mkdir -p "$tmp/evil"
    printf 'x\n' > "$tmp/escape"
    tar -czf "$tmp/dotdot.tar.gz" -C "$tmp/evil" ../escape
    if ( verify_archive --artifact "$tmp/dotdot.tar.gz" >/dev/null 2>&1 ); then
        die "verify accepted an unsafe ../ member"
    fi
    ln -s escape "$tmp/evil/link"
    tar -czf "$tmp/symlink.tar.gz" -C "$tmp/evil" link
    if ( verify_archive --artifact "$tmp/symlink.tar.gz" >/dev/null 2>&1 ); then
        die "verify accepted a symlink member"
    fi
    mkdir -p "$tmp/tamper"
    tar -xzf "$tmp/artifacts/rollback.tar.gz" -C "$tmp/tamper"
    first_line=$(head -n 1 "$tmp/tamper/MANIFEST.sha256")
    zero_hash=$(printf '0%.0s' $(seq 1 64))
    rest=$(tail -n +2 "$tmp/tamper/MANIFEST.sha256")
    printf '%s  %s\n%s\n' "$zero_hash" "$(printf '%s' "$first_line" | awk '{print $2}')" "$rest" \
        > "$tmp/tamper/MANIFEST.sha256.tmp"
    mv "$tmp/tamper/MANIFEST.sha256.tmp" "$tmp/tamper/MANIFEST.sha256"
    tar -czf "$tmp/tampered.tar.gz" -C "$tmp/tamper" .
    if ( verify_archive --artifact "$tmp/tampered.tar.gz" >/dev/null 2>&1 ); then
        die "verify accepted a tampered manifest"
    fi

    rm -rf "$tmp"
    printf 'selftest passed\n'
}

command=${1:-}
[ -n "$command" ] || { usage; exit 64; }
shift || true
case "$command" in
    create) create_archive "$@" ;;
    verify) verify_archive "$@" ;;
    restore) restore_archive "$@" ;;
    selftest) selftest ;;
    -h|--help|help) usage ;;
    *) die "unknown command: $command" ;;
esac
