#!/bin/sh
# Warm Serena MCP latency probe (issue #289), shell/curl only.
#
# Run the same idempotent tools/call against direct Serena and the Rust
# gateway, then compare p95:
#
#   scripts/serena-latency-probe.sh --url http://127.0.0.1:8892/mcp \
#     --samples 30 --tool find_symbol \
#     --arguments '{"name_path_pattern":"Widget"}' --activate-project kubernaut \
#     --timeout 10
#
#   scripts/serena-latency-probe.sh \
#     --url "http://127.0.0.1:8898/mcp/kubernaut?workspace=/abs/checkout" \
#     --samples 30 --tool find_symbol \
#     --arguments '{"name_path_pattern":"Widget"}'

set -eu

usage() {
    sed -n '2,16p' "$0" | sed 's/^# \{0,1\}//'
}

die() {
    printf 'serena-latency-probe: %s\n' "$*" >&2
    exit 1
}

command -v curl >/dev/null 2>&1 || die "curl is required"

url=
tool=find_symbol
arguments='{"name_path_pattern":"Widget"}'
samples=20
timeout_s=10
activate=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --url) url=$2; shift 2 ;;
        --tool) tool=$2; shift 2 ;;
        --arguments) arguments=$2; shift 2 ;;
        --samples) samples=$2; shift 2 ;;
        --timeout) timeout_s=$2; shift 2 ;;
        --activate-project) activate=$2; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) die "unknown option: $1" ;;
    esac
done
[ -n "$url" ] || die "--url is required"
case "$samples" in ''|*[!0-9]*) die "--samples must be a positive integer" ;; esac
[ "$samples" -gt 0 ] || die "--samples must be positive"
case "$timeout_s" in ''|*[!0-9]*) die "--timeout must be a positive integer" ;; esac
[ "$timeout_s" -gt 0 ] || die "--timeout must be positive"

tmp=$(mktemp -d "${TMPDIR:-/tmp}/serena-latency.XXXXXX")
trap 'rm -rf "$tmp"' EXIT INT TERM
headers="$tmp/headers"

result_ok() {
    grep -q '"result"' "$tmp/body" \
        && grep -q '"content"' "$tmp/body" \
        && ! grep -Eq '"isError"[[:space:]]*:[[:space:]]*true' "$tmp/body"
}

post() {
    body=$1
    shift
    curl -fsS --connect-timeout 2 --max-time "$timeout_s" \
        -D "$headers" -o "$tmp/body" "$@" \
        -H 'Content-Type: application/json' \
        -H 'Accept: application/json, text/event-stream' \
        --data "$body" "$url"
}

post '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"serena-latency-probe","version":"0.0.1"}}}'
grep -q '"result"' "$tmp/body" || die "initialize returned no result: $(cat "$tmp/body")"
session=$(awk 'tolower($1)=="mcp-session-id:" {print $2}' "$headers" | tr -d '\r' | tail -n 1)
post_session() {
    if [ -n "$session" ]; then
        post "$1" -H "mcp-session-id: $session"
    else
        post "$1"
    fi
}

post_session '{"jsonrpc":"2.0","method":"notifications/initialized"}'

if [ -n "$activate" ]; then
    post_session "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"activate_project\",\"arguments\":{\"project\":\"$activate\"}}}"
    result_ok || die "activate_project returned an error or no result"
fi

call_body="{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"$tool\",\"arguments\":$arguments}}"
# Warm-up so the first call's LSP/process activation is not in the samples.
post_session "$call_body"
result_ok || die "$tool warm-up returned an error or no result"

samples_file="$tmp/samples"
: > "$samples_file"
index=0
while [ "$index" -lt "$samples" ]; do
    if [ -n "$session" ]; then
        elapsed=$(curl -fsS --connect-timeout 2 --max-time "$timeout_s" \
            -o "$tmp/body" -w '%{time_total}' "$url" \
            -H 'Content-Type: application/json' \
            -H 'Accept: application/json, text/event-stream' \
            -H "mcp-session-id: $session" \
            --data "$call_body")
    else
        elapsed=$(curl -fsS --connect-timeout 2 --max-time "$timeout_s" \
            -o "$tmp/body" -w '%{time_total}' "$url" \
            -H 'Content-Type: application/json' \
            -H 'Accept: application/json, text/event-stream' \
            --data "$call_body")
    fi
    result_ok || die "$tool sample returned an error or no result"
    awk -v seconds="$elapsed" 'BEGIN {printf "%.3f\n", seconds * 1000}' >> "$samples_file"
    index=$((index + 1))
done

LC_ALL=C sort -n "$samples_file" | awk '
    { values[NR] = $1 }
    END {
        n = NR
        if (n == 0) { print "no samples"; exit 1 }
        p50_index = int((n + 1) / 2)
        p95_index = int(n * 0.95)
        if (p95_index < n * 0.95) p95_index++
        if (p95_index < 1) p95_index = 1
        if (p95_index > n) p95_index = n
        printf "samples=%d p50_ms=%.3f p95_ms=%.3f min_ms=%.3f max_ms=%.3f\n",
            n, values[p50_index], values[p95_index], values[1], values[n]
    }
'
