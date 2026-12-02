#!/usr/bin/env python3
"""Measure warm MCP tools/call latency for the Serena overhead gate (#289).

Run the same fixture call against direct Serena and the Rust gateway, then
compare p50/p95. The script is intentionally dependency-free and never starts
or stops a service.

Example::

    python scripts/serena-latency-probe.py \
      --url http://127.0.0.1:8892/mcp --samples 20 \
      --tool find_symbol --arguments '{"name_path_pattern":"Widget"}'

    python scripts/serena-latency-probe.py \
      --url 'http://127.0.0.1:8898/mcp/kubernaut?workspace=%2Fpath%2Fto%2Fcheckout' \
      --samples 20 --tool find_symbol \
      --arguments '{"name_path_pattern":"Widget"}'
"""
from __future__ import annotations

import argparse
import json
import math
import statistics
import time
import urllib.error
import urllib.parse
import urllib.request


def _post(
    url: str, payload: dict, headers: dict[str, str] | None = None
) -> tuple[int, dict[str, str], bytes]:
    request = urllib.request.Request(
        url,
        data=json.dumps(payload).encode(),
        method="POST",
        headers={
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
            **(headers or {}),
        },
    )
    try:
        with urllib.request.urlopen(request, timeout=120) as response:
            return response.status, dict(response.headers), response.read()
    except urllib.error.HTTPError as exc:
        return exc.code, dict(exc.headers), exc.read()


def summarize(samples_ms: list[float]) -> dict[str, float | int]:
    """Return the warm latency summary used by the cutover evidence."""
    if not samples_ms:
        raise ValueError("at least one latency sample is required")
    ordered = sorted(samples_ms)
    index = max(0, min(len(ordered) - 1, math.ceil(len(ordered) * 0.95) - 1))
    return {
        "samples": len(ordered),
        "p50_ms": round(statistics.median(ordered), 3),
        "p95_ms": round(ordered[index], 3),
        "min_ms": round(ordered[0], 3),
        "max_ms": round(ordered[-1], 3),
    }


def probe(
    url: str,
    tool: str,
    arguments: dict,
    samples: int,
    *,
    activate_project: str | None = None,
) -> dict[str, float | int]:
    """Initialize once, warm up once, then time ``samples`` idempotent calls."""
    status, headers, _ = _post(
        url,
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "serena-latency-probe", "version": "0.0.1"},
            },
        },
    )
    if status >= 400:
        raise RuntimeError(f"initialize failed with HTTP {status}")
    session = next(
        (value for key, value in headers.items() if key.lower() == "mcp-session-id"),
        None,
    )
    session_headers = {"mcp-session-id": session} if session else {}
    _post(
        url,
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        session_headers,
    )
    if activate_project:
        _call(url, "activate_project", {"project": activate_project}, session_headers, 2)
    _call(url, tool, arguments, session_headers, 3)
    timings: list[float] = []
    for index in range(samples):
        started = time.perf_counter()
        _call(url, tool, arguments, session_headers, 10 + index)
        timings.append((time.perf_counter() - started) * 1000)
    return summarize(timings)


def _call(
    url: str,
    tool: str,
    arguments: dict,
    headers: dict[str, str],
    request_id: int,
) -> dict:
    status, _headers, body = _post(
        url,
        {
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "tools/call",
            "params": {"name": tool, "arguments": arguments},
        },
        headers,
    )
    if status >= 400:
        raise RuntimeError(f"{tool} failed with HTTP {status}: {body[:200]!r}")
    return json.loads(body) if body.lstrip().startswith(b"{") else {}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", required=True)
    parser.add_argument("--tool", default="find_symbol")
    parser.add_argument(
        "--arguments",
        default='{"name_path_pattern":"Widget"}',
        help="JSON object for the tools/call arguments.",
    )
    parser.add_argument("--samples", type=int, default=20)
    parser.add_argument("--activate-project")
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args(argv)
    arguments = json.loads(args.arguments)
    summary = probe(
        args.url,
        args.tool,
        arguments,
        args.samples,
        activate_project=args.activate_project,
    )
    if args.json:
        print(json.dumps(summary, sort_keys=True))
    else:
        print(
            f"samples={summary['samples']} p50_ms={summary['p50_ms']} "
            f"p95_ms={summary['p95_ms']} min_ms={summary['min_ms']} "
            f"max_ms={summary['max_ms']}"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
