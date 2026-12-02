#!/usr/bin/env python3
"""Generic MCP gateway driven by deployment-local instance configuration.

The runtime aggregates any configured HTTP or stdio MCP backends behind one
client-facing HTTP mount per project. Routes, backend endpoints, subprocess
commands, and workspace paths are deployment configuration loaded from TOML;
the gateway does not contain an installation-specific project registry.

The original use case aggregated hindsight-docs, hindsight-issues,
cocoindex-code, and serena behind ONE Cursor-facing MCP HTTP mount per repo,
instead of the 3-4 separate `.cursor/mcp.json` server entries every onboarded
repo had before this module existed.

The native host gateway and the container runtime use the same generic loader;
the native process defaults to `~/.engram/runtime/native-instances.toml` and
the container still receives an explicit mounted config path.

Background (see the "Engram unified MCP gateway spike" plan and
docs/findings/2026-08.md's many "MCP shows Disabled" entries): most of this
session's recurring MCP-flakiness incidents trace back to either Cursor's
client-side reconnect logic getting stuck on *one* of several live
connections, or a backend daemon restarting mid-session. Both get less
likely to matter the fewer independent connections Cursor has to keep
healthy per repo. `serena_multiplex.py` already proved the core pattern --
one stable Cursor-facing HTTP mount, thin relay to a flakier backend, retry
on backend hiccups -- for a *single* tool family. This module generalizes
that to aggregate **four** families behind one mount.

Two backend transports exist today:
  - hindsight-docs / hindsight-issues are already HTTP (hindsight-api on
    :8888) -- `HttpRelayAdapter` does one-shot POST-only MCP round-trips
    against them, the same "never open a GET/SSE listen stream" approach
    `serena_multiplex.py` uses (see that module's docstring for why: a
    persistent SSE client crashed the shared Serena daemon during the
    2026-08-13 spike -- known, still-open upstream `mcp`/fastmcp bugs).
  - cocoindex-code and serena are currently spawned fresh, per Cursor
    window, as **stdio** subprocesses. `StdioSubprocessAdapter` instead
    spawns each **once** and keeps it alive as this gateway's own
    long-lived child process, talking MCP-over-stdio to it via the `mcp`
    Python SDK's client session -- the same machinery Cursor itself would
    use, just hosted here instead of once per window.

Tool-name collisions: checked the real tool catalogs (see the plan) -- the
*only* collision is hindsight-docs vs hindsight-issues, since they're the
same backend type against different banks and expose identical tool names
(`recall`, `retain`, ...). cocoindex-code's and serena's tool names don't
collide with anything. So only the "docs"/"issues" backend keys get their
tool names prefixed (`docs_recall`, `issues_recall`); "code"/"serena" pass
through unprefixed.

Per-backend degradation is a first-class goal, not an afterthought: a
backend that fails to list its tools (dead subprocess, unreachable HTTP)
is dropped from the merged catalog and logged, but never takes down the
other three families or the gateway process itself. A backend that dies
*after* being listed (subprocess crash between tools/list and tools/call)
surfaces as a clean per-call JSON-RPC error instead of a hang or 500.

Runs as a single supervised launchd service
(`launchd/io.vectorize.engram-gateway-native.plist`) fronting every registry entry
at once -- see that plist's own header for the KeepAlive/restart rationale
(a bare, unsupervised `engram-gateway` process was found during the spike to
die silently without one, twice, in well under an hour).
"""
from __future__ import annotations

import argparse
import asyncio
import functools
import json
import logging
import math
import pathlib
import re
import shlex
import subprocess
import sys
import time
import uuid
from typing import Any, Protocol
from urllib.parse import parse_qsl, urlencode, urlparse, urlsplit, urlunsplit

logging.basicConfig(
    level=logging.INFO,
    format="%(asctime)s - %(levelname)s - engram-gateway - %(message)s",
    stream=sys.stdout,
)
log = logging.getLogger("engram-gateway")

from engram import mcp_compat  # noqa: E402  (mcp 1.x/2.x Tool compat)
from engram.project_config import load_default_settings  # noqa: E402
from engram.pipeline.log_rotation import (  # noqa: E402
    DEFAULT_RETENTION_POLICY,
    append_jsonl as _append_jsonl,
    utcnow as _utcnow,
)
from engram.pipeline.zvec_policy import (  # noqa: E402
    SHADOW_SCHEMA_VERSION,
    ZVEC_WORKSPACE_READ_TOOLS,
    append_shadow_jsonl as _append_shadow_jsonl,
    authorized_zvec_root as _authorized_zvec_root,
    is_git_worktree_of as _is_git_worktree_of,
    managed_zvec_arguments as _managed_zvec_arguments,
)

DEFAULT_HOST = "127.0.0.1"
DEFAULT_PORT = 8896
DEFAULT_NATIVE_CONFIG = pathlib.Path("~/.engram/runtime/native-instances.toml")
FORWARD_TIMEOUT_S = 60.0
MAX_FORWARD_TIMEOUT_S = 600.0
ENGRAM_WORKSPACE_QUERY_PARAMETER = "workspace"

# A fresh MCP session is cheap compared with losing a client request, but a
# retry is only safe when the operation is known to be read-only.  In
# particular, never blindly replay every `tools/call`: `retain` and the other
# write-shaped Hindsight tools may have completed upstream before a broken
# response reached us.
HTTP_RETRY_ATTEMPTS = 2
HTTP_RETRY_DELAY_S = 0.25
HTTP_RETRYABLE_STATUS_CODES = frozenset({502, 503, 504})
HTTP_READ_ONLY_RETRYABLE_TOOLS = frozenset(
    {
        "recall",
        "docs_recall",
        "issues_recall",
        "kuadrant_docs_recall",
        "kuadrant_issues_recall",
        "list_mental_models",
        "get_mental_model",
    }
)

# Hindsight recall returns both a text JSON envelope and an equivalent
# `structuredContent` object. The raw envelope is useful for debugging but is
# too large and opaque for a model-facing MCP result, especially when a broad
# query returns long document chunks. Keep recall bounded while preserving the
# fields needed to identify and verify each fact.
RECALL_SCHEMA_VERSION = "engram-recall.v1"
MAX_RECALL_RESULTS = 8
MAX_RECALL_SUMMARY_CHARS = 800
MAX_RECALL_METADATA_VALUE_CHARS = 240
SERENA_PATTERN_SCHEMA_VERSION = "engram-serena-pattern-search.v1"
MAX_SERENA_PATTERN_MATCHES = 100
MAX_SERENA_PATTERN_LINE_CHARS = 300
MAX_SERENA_PATTERN_RESULT_CHARS = 6000

# Gateway-owned call log, distinct from the Cursor-hook-authored
# ~/.engram/logs/mcp-calls.jsonl (cursor/hooks/log-mcp-calls.sh). That
# hook's `result_chars` is best-effort and frequently 0 -- its own comment
# notes Cursor's afterMCPExecution payload usually omits content text
# despite docs claiming a "full JSON result". `handle_tools_call` below is
# the one place that *does* see the real, un-redacted response for every
# backend (stdio and HTTP alike), so it's the reliable place to compute and
# log a real (well, tiktoken-estimated -- see _estimate_tokens) token count
# per call. 2026-08-30: added after the user asked whether MCP call token
# consumption could be calculated at all, and a cursor-guide subagent
# confirmed no Cursor hook or CLI surface carries real per-call token
# counts locally (Team/Enterprise usage APIs report at turn granularity,
# not per tool call, and require a paid plan).
DEPLOYMENT_SETTINGS = load_default_settings()
GATEWAY_LOG_DIR = DEPLOYMENT_SETTINGS.path("log_dir", "~/.engram/logs")
assert GATEWAY_LOG_DIR is not None
GATEWAY_CALLS_LOG = GATEWAY_LOG_DIR / "gateway-calls.jsonl"
GATEWAY_CALLS_SCHEMA_VERSION = "gateway-calls.v1"
GATEWAY_LOG_POLICY = DEFAULT_RETENTION_POLICY


@functools.lru_cache(maxsize=1)
def _tiktoken_encoding():
    import tiktoken

    return tiktoken.get_encoding("cl100k_base")


def _estimate_tokens(text: str) -> int:
    """Best-effort token estimate for `text` using tiktoken's cl100k_base
    BPE encoding. This is necessarily an approximation for Claude-backed
    Cursor sessions: Anthropic doesn't publish an open tokenizer, so
    OpenAI's encoding is the closest widely-available stand-in, not an
    exact match. Falls back to a chars/4 heuristic (a commonly-cited rule
    of thumb for English text) if tiktoken itself is unavailable/fails --
    e.g. a first-run encoding download with no network -- so a token-count
    side channel can never break the actual tool call it's observing."""
    if not text:
        return 0
    try:
        return len(_tiktoken_encoding().encode(text))
    except Exception:
        log.warning("tiktoken estimation failed, falling back to chars/4 heuristic", exc_info=True)
        return len(text) // 4


def _format_exception(exc: BaseException) -> str:
    """Render an exception without losing diagnostics when ``str(exc)`` is empty.

    HTTP client exceptions are sometimes constructed without a message (and
    chained exceptions often hold the useful transport detail in
    ``__cause__``/``__context__``).  Returning only ``str(exc)`` turned those
    failures into the unhelpful ``backend 'host' failed:`` seen by clients.
    Keep the chain bounded by object identity so a malformed exception cannot
    make error handling recursive forever.
    """
    parts: list[str] = []
    current: BaseException | None = exc
    relation: str | None = None
    seen: set[int] = set()

    while current is not None and id(current) not in seen:
        seen.add(id(current))
        exception_type = type(current)
        type_name = exception_type.__name__
        if exception_type.__module__ not in {"builtins", "__main__"}:
            type_name = f"{exception_type.__module__}.{type_name}"
        message = str(current).strip()
        detail = f"{type_name}: {message or '<no message>'}"
        notes = getattr(current, "__notes__", None)
        if notes:
            detail += f" (notes: {'; '.join(str(note) for note in notes)})"
        parts.append(f"{relation} {detail}" if relation else detail)

        if current.__cause__ is not None:
            relation = "caused by"
            current = current.__cause__
        elif not current.__suppress_context__ and current.__context__ is not None:
            relation = "context"
            current = current.__context__
        else:
            current = None

    if current is not None:
        parts.append("exception chain contained a cycle")
    return "; ".join(parts)


def _extract_result_text(result: dict) -> str:
    """Concatenate every text content item in an MCP tool result -- the
    same shape both HttpRelayAdapter and StdioSubprocessAdapter return
    (`{"content": [{"type": "text", "text": ...}, ...], "isError": ...}`).
    Non-text content items (images, etc.) contribute nothing; there's no
    well-defined token cost to estimate for those here."""
    content = result.get("content") or []
    return "".join(item.get("text", "") for item in content if isinstance(item, dict) and item.get("type") == "text")


def _bounded_text(value: object, limit: int) -> object:
    if not isinstance(value, str) or len(value) <= limit:
        return value
    return f"{value[:limit].rstrip()}\n... [truncated; {len(value)} chars total]"


def _recall_payload(result: dict) -> dict | None:
    """Find the Hindsight recall envelope in either MCP result representation."""
    structured = result.get("structuredContent")
    if isinstance(structured, dict) and isinstance(structured.get("results"), list):
        return structured

    for item in result.get("content") or []:
        if not isinstance(item, dict) or item.get("type") != "text":
            continue
        text = item.get("text")
        if not isinstance(text, str):
            continue
        try:
            payload = json.loads(text)
        except (TypeError, ValueError):
            continue
        if isinstance(payload, dict) and isinstance(payload.get("results"), list):
            return payload
    return None


def _normalize_recall_record(record: object) -> dict | None:
    if not isinstance(record, dict):
        return None

    normalized: dict[str, object] = {}
    for key in (
        "id",
        "fact_type",
        "context",
        "occurred_start",
        "occurred_end",
        "mentioned_at",
        "document_id",
        "tags",
    ):
        value = record.get(key)
        if value is not None:
            normalized[key] = value

    metadata = record.get("metadata")
    summary = record.get("summary")
    if not isinstance(summary, str) or not summary.strip():
        if isinstance(metadata, dict):
            summary = metadata.get("key_sentences")
        if not isinstance(summary, str) or not summary.strip():
            summary = record.get("text")
    if isinstance(summary, str):
        normalized["summary"] = _bounded_text(summary, MAX_RECALL_SUMMARY_CHARS)

    if isinstance(metadata, dict):
        keywords = metadata.get("keywords")
        if isinstance(keywords, str):
            compact_keywords = [keyword.strip() for keyword in keywords.split(",") if keyword.strip()]
            if compact_keywords:
                normalized["keywords"] = compact_keywords

        compact_metadata = {
            str(key): _bounded_text(value, MAX_RECALL_METADATA_VALUE_CHARS)
            for key, value in metadata.items()
            if key not in {"key_sentences", "keywords"}
            and isinstance(key, str)
            and isinstance(value, (str, int, float, bool))
        }
        if compact_metadata:
            normalized["metadata"] = compact_metadata

    scores = record.get("scores")
    if isinstance(scores, dict):
        compact_scores = {
            key: round(value, 4) if isinstance(value, (int, float)) else value
            for key, value in scores.items()
            if value is not None
        }
        if compact_scores:
            normalized["scores"] = compact_scores

    return normalized


def _format_recall_text(records: list[dict], total: int) -> str:
    lines = [
        f"Engram recall ({len(records)} of {total} results; schema {RECALL_SCHEMA_VERSION})",
    ]
    for index, record in enumerate(records, 1):
        labels = [str(record[key]) for key in ("fact_type", "context") if record.get(key)]
        document_id = record.get("document_id")
        if document_id:
            labels.append(f"document={document_id}")
        tags = record.get("tags")
        if tags:
            labels.append("tags=" + ",".join(str(tag) for tag in tags))
        lines.append(f"\n[{index}] " + (" | ".join(labels) or "memory"))
        if record.get("summary"):
            lines.append(str(record["summary"]))
    if total > len(records):
        lines.append(f"\n... {total - len(records)} lower-ranked results omitted; narrow the query for more detail.")
    return "\n".join(lines)


def _normalize_recall_result(result: dict) -> dict:
    """Return a bounded, readable and structured Hindsight recall result.

    This is deliberately deterministic and fail-open. It only changes a
    result when it contains Hindsight's normal `results` envelope; malformed
    or unfamiliar backend output remains untouched for diagnosis.
    """
    if result.get("isError"):
        return result

    payload = _recall_payload(result)
    if payload is None:
        return result

    raw_records = payload["results"]
    records = [
        normalized
        for raw in raw_records[:MAX_RECALL_RESULTS]
        if (normalized := _normalize_recall_record(raw)) is not None
    ]
    normalized_payload = {
        "schema_version": RECALL_SCHEMA_VERSION,
        "results": records,
        "total_results": len(raw_records),
        "returned_results": len(records),
        "truncated": len(raw_records) > len(records) or bool(payload.get("source_facts_truncated")),
    }
    if payload.get("source_facts_truncated"):
        normalized_payload["source_facts_truncated"] = True

    return {
        **result,
        "content": [{"type": "text", "text": _format_recall_text(records, len(raw_records))}],
        "structuredContent": normalized_payload,
    }


def _serena_overflow_matches(text: str) -> dict | None:
    """Extract Serena's per-file match list from its max-answer diagnostic."""
    marker = "Matched lines per file; use read_file with the line numbers for surrounding context:"
    marker_index = text.find(marker)
    if marker_index < 0 or not re.search(r"answer is too long", text, re.IGNORECASE):
        return None

    serialized_matches = text[marker_index + len(marker):].lstrip()
    try:
        payload, _end = json.JSONDecoder().raw_decode(serialized_matches)
    except (TypeError, ValueError):
        return None
    return payload if isinstance(payload, dict) else None


def _serena_diagnostic_field(text: str, label: str) -> str | None:
    match = re.search(rf"^{re.escape(label)}\s*(.*?)\s*$", text, re.MULTILINE)
    return match.group(1) if match else None


def _serena_pattern_result(result: dict) -> dict:
    """Turn Serena's oversized-pattern diagnostic into bounded partial results.

    Serena includes useful matched file/line data even when surrounding context
    exceeds ``max_answer_chars``. Extract that list and return it grouped by
    file, rather than passing through an unusable error containing a JSON blob.
    Unknown or malformed responses remain untouched for diagnosis.
    """
    original_text = _extract_result_text(result)
    matches_by_path = _serena_overflow_matches(original_text)
    if matches_by_path is None:
        return result

    collected: dict[str, list[dict[str, Any]]] = {}
    seen: set[tuple[str, int, str]] = set()
    matched_paths: set[str] = set()
    total_matches = 0
    for path, raw_matches in matches_by_path.items():
        if not isinstance(path, str) or not isinstance(raw_matches, list):
            continue
        for raw_match in raw_matches:
            if not isinstance(raw_match, dict) or not isinstance(raw_match.get("text"), str):
                continue
            try:
                line_number = int(raw_match.get("line"))
            except (TypeError, ValueError):
                continue
            match_text = raw_match["text"].replace("\r", "").replace("\n", "\\n").strip()
            key = (path, line_number, match_text)
            if key in seen:
                continue
            seen.add(key)
            matched_paths.add(path)
            total_matches += 1
            if total_matches > MAX_SERENA_PATTERN_MATCHES:
                continue
            collected.setdefault(path, []).append({
                "line": line_number,
                "text": _bounded_text(match_text, MAX_SERENA_PATTERN_LINE_CHARS),
            })

    if not collected:
        return result

    limit_match = re.search(r"^Max answer chars:\s*(\d+)\s*$", original_text, re.MULTILINE)
    answer_match = re.search(r"answer is too long\s*\(([\d,]+) characters\)", original_text, re.IGNORECASE)
    answer_chars = int(answer_match.group(1).replace(",", "")) if answer_match else None
    max_answer_chars = int(limit_match.group(1)) if limit_match else None
    pattern = _serena_diagnostic_field(original_text, "Substring pattern:")
    path_glob = _serena_diagnostic_field(original_text, "Paths include glob:")
    truncated = total_matches > MAX_SERENA_PATTERN_MATCHES
    structured = {
        "schema_version": SERENA_PATTERN_SCHEMA_VERSION,
        "status": "partial",
        "reason": "upstream_answer_too_long",
        "pattern": pattern,
        "path_glob": path_glob,
        "answer_chars": answer_chars,
        "max_answer_chars": max_answer_chars,
        "matched_file_count": len(matched_paths),
        "matched_line_count": total_matches,
        "returned_match_count": sum(len(matches) for matches in collected.values()),
        "truncated": truncated,
        "matches_by_file": [
            {"path": path, "matches": matches}
            for path, matches in collected.items()
        ],
    }

    lines = [
        f"Serena pattern search: {structured['matched_line_count']} matches in "
        f"{structured['matched_file_count']} files (partial results).",
    ]
    if answer_chars is not None and max_answer_chars is not None:
        lines.append(
            f"The full answer ({answer_chars:,} chars) exceeded the {max_answer_chars:,}-character limit; "
            "surrounding context was omitted."
        )
    if pattern:
        lines.append(f"Pattern: {pattern}")
    if path_glob:
        lines.append(f"Path scope: {path_glob}")
    lines.append("Matches are grouped by file; use read_file at a listed line for surrounding context.")

    display_truncated = False
    displayed_match_count = 0
    for path, matches in collected.items():
        group_lines = [f"\n- {path}"]
        group_lines.extend(f"  - L{match['line']}: {match['text']}" for match in matches)
        candidate = "\n".join(lines + group_lines)
        if len(candidate) > MAX_SERENA_PATTERN_RESULT_CHARS:
            display_truncated = True
            break
        lines.extend(group_lines)
        displayed_match_count += len(matches)
    omitted_matches = max(0, total_matches - displayed_match_count)
    if omitted_matches:
        suffix = f"\n... {omitted_matches} additional matches omitted from the compact display."
        while lines and len("\n".join(lines)) + len(suffix) > MAX_SERENA_PATTERN_RESULT_CHARS:
            lines.pop()
        lines.append(suffix.lstrip("\n"))
    structured["truncated"] = truncated or display_truncated
    # Serena's published output schema requires a top-level `result` string.
    # Keep the gateway's richer compact fields, but retain that required field
    # so MCP clients validate this transformed response the same way as the
    # ordinary upstream response.
    display_text = "\n".join(lines)
    structured["result"] = display_text

    normalized = {
        **result,
        "content": [{"type": "text", "text": display_text}],
        "structuredContent": structured,
        "isError": False,
    }
    if "is_error" in result:
        normalized["is_error"] = False
    return normalized


def _log_gateway_call(
    *,
    project: str | None,
    backend: str,
    tool: str,
    is_error: bool,
    result_chars: int,
    est_tokens: int,
) -> None:
    now = _utcnow()
    entry = {
        "schema_version": GATEWAY_CALLS_SCHEMA_VERSION,
        "ts": now.strftime("%Y-%m-%dT%H:%M:%S"),
        "project": project,
        "backend": backend,
        "tool": tool,
        "is_error": is_error,
        "result_chars": result_chars,
        "est_tokens": est_tokens,
    }
    try:
        _append_jsonl(GATEWAY_CALLS_LOG, entry, policy=GATEWAY_LOG_POLICY, now=now)
    except OSError:
        log.warning("failed to write gateway call metrics for %r/%r", backend, tool, exc_info=True)


async def _log_gateway_call_async(
    *,
    project: str | None,
    backend: str,
    tool: str,
    is_error: bool,
    result_chars: int,
    est_tokens: int,
) -> None:
    """Keep rotation/compaction off the MCP event loop.

    Rotation may rewrite a bounded file under a cross-process lock; that must
    never stall concurrent tool calls (issue #279 review).
    """
    await asyncio.to_thread(
        _log_gateway_call,
        project=project,
        backend=backend,
        tool=tool,
        is_error=is_error,
        result_chars=result_chars,
        est_tokens=est_tokens,
    )

# Backend keys whose tool names collide across families (both are the same
# hindsight-api backend type, just pointed at a different bank) and
# therefore need disambiguating. Anything not in this set (code, serena)
# passes through unprefixed -- verified empirically that their tool names
# don't collide with each other or with docs/issues (see plan).
#
# A deployment may mount a second docs/issues family beside a route's primary
# family. Those backend keys use project-qualified names so two bare `recall`
# tools cannot collide in the client catalog.
PREFIXED_BACKENDS = frozenset({
    "docs",
    "issues",
    "docs_manual",
    "issues_manual",
    "kuadrant_docs",
    "kuadrant_issues",
})


class BackendAdapter(Protocol):
    """What `aggregate_tools_list`/`handle_tools_call` need from a backend,
    real (HttpRelayAdapter, StdioSubprocessAdapter) or fake (tests)."""

    async def list_tools(self) -> list[dict]: ...

    async def call_tool(self, name: str, arguments: dict) -> dict: ...


def _url_with_workspace(url: str, workspace: str) -> str:
    """Return ``url`` with the request-scoped workspace query parameter set."""
    parsed = urlsplit(url)
    query = [
        (key, value)
        for key, value in parse_qsl(parsed.query, keep_blank_values=True)
        if key != ENGRAM_WORKSPACE_QUERY_PARAMETER
    ]
    query.append((ENGRAM_WORKSPACE_QUERY_PARAMETER, workspace))
    return urlunsplit((parsed.scheme, parsed.netloc, parsed.path, urlencode(query), parsed.fragment))


def prefixed_tool_name(backend_key: str, raw_name: str) -> str:
    """Aggregated-catalog name for a tool `raw_name` from `backend_key`."""
    if backend_key in {"docs_manual", "issues_manual"} and raw_name == "manual_mental_model":
        return f"{backend_key}_mental_model"
    if backend_key in PREFIXED_BACKENDS:
        return f"{backend_key}_{raw_name}"
    return raw_name


def build_catalog(per_backend_tools: dict[str, list[dict]]) -> tuple[dict[str, tuple[str, str]], list[dict]]:
    """Merge each backend's raw tool list into one aggregated catalog.

    Returns (catalog, tool_defs):
      - catalog maps the aggregated (possibly-prefixed) tool name to
        (backend_key, raw_tool_name), used by `route_call` to dispatch
        `tools/call`.
      - tool_defs is the list of tool definitions to hand back verbatim in
        a `tools/list` response, with just the `name` field rewritten to
        the aggregated name.

    Fails safe on an unexpected unprefixed-name collision across backends
    (shouldn't happen today -- verified empirically, see module docstring
    -- but a future backend addition could introduce one): the colliding
    tool is qualified with its backend key instead of being silently dropped.
    """
    catalog: dict[str, tuple[str, str]] = {}
    tool_defs: list[dict] = []
    for backend_key, tools in per_backend_tools.items():
        for tool in tools:
            raw_name = tool["name"]
            final_name = prefixed_tool_name(backend_key, raw_name)
            if final_name in catalog:
                base_name = f"{backend_key}_{raw_name}"
                final_name = base_name
                duplicate = 2
                while final_name in catalog:
                    final_name = f"{base_name}_{duplicate}"
                    duplicate += 1
                log.warning(
                    "tool name collision: %r from backend %r qualified as %r; already owned by backend %r",
                    raw_name,
                    backend_key,
                    final_name,
                    catalog[prefixed_tool_name(backend_key, raw_name)][0]
                    if prefixed_tool_name(backend_key, raw_name) in catalog
                    else "another backend",
                )
            catalog[final_name] = (backend_key, raw_name)
            tool_defs.append({**tool, "name": final_name})
    return catalog, tool_defs


def route_call(tool_name: str, catalog: dict[str, tuple[str, str]]) -> tuple[str, str] | None:
    """Which backend owns `tool_name`, and what its raw (un-prefixed) name
    is there -- or None if unknown (never existed, or its backend was
    dropped from the catalog by `aggregate_tools_list` for being down)."""
    return catalog.get(tool_name)


# Tools rarely exercised by the documented recall/retain/manual-mental-model
# workflow (hindsight-memory.mdc) or by Serena's symbol/search/edit tools
# (local-mcp-tool-preference.mdc) get dropped from the aggregated catalog
# entirely, not just hidden client-side -- every extra tool definition costs
# context-window budget and counts against an MCP client's active-tool ceiling.
# A single hindsight-api backend's raw catalog is 29 tools (mostly bank/
# document/operation/directive administration never used day-to-day); a repo
# wired to BOTH hindsight-docs and hindsight-issues plus serena's 27 tools
# (kubernaut-family) hit 87 total -- more than double Cursor's ~40-tool
# ceiling, and got stuck permanently `Disabled` no matter how many times it
# was re-enabled (see docs/findings/2026-08.md, 2026-08-22 "MCP shows
# Disabled, root cause: tool-count ceiling" entry). Trimming every hindsight-
# shaped and serena backend to its actually-used subset keeps every onboarded
# repo well under budget without losing any tool actually exercised in
# practice; the dropped administrative tools remain reachable via a direct
# curl against hindsight-api / the serena daemon if ever genuinely needed.
#
# Hindsight's `reflect`, `create_mental_model`, and `refresh_mental_model`
# delegate synthesis/content generation to its configured LLM. That delegation
# is not a supported gateway capability: all three tools are deliberately
# absent from the catalog. Agents generate finished mental-model Markdown
# themselves and use the gateway-owned `*_manual_mental_model` tool to store it
# instead.
RELEVANT_HINDSIGHT_TOOLS = frozenset(
    {
        "retain",
        "sync_retain",
        "recall",
        "list_mental_models",
        "get_mental_model",
    }
)

# Recall-only variant for cross-project reference mounts (2026-08-27,
# Kuadrant onboarding): "kuadrant" is prior-art reference material ingested
# for recall from *other* projects' workspaces, not something anyone
# retains into or manages mental models for from a praxis
# window -- that admin/curation work happens wherever the ingestion itself
# runs. Cross-mounting the full RELEVANT_HINDSIGHT_TOOLS set (5 tools x 2
# backends = 10) into every praxis-* repo on top of that repo's own ~33-35
# tools would reliably blow past an MCP client's tool ceiling (see
# RELEVANT_HINDSIGHT_TOOLS's own comment above); trimming to just `recall`
# keeps the added footprint to 1 tool per backend.
RECALL_ONLY_HINDSIGHT_TOOLS = frozenset({"recall"})

# Shared methodology memory is read-only when cross-mounted into a project
# route. Keep this narrower than the writable docs/issues bank set. Multi-user
# deployments must require an explicit tag filter; a single-user deployment
# may deliberately allow an unscoped recall after operator review.
METHODOLOGY_HINDSIGHT_TOOLS = frozenset({"recall", "get_mental_model"})

# Same rationale as RECALL_ONLY_HINDSIGHT_TOOLS, for the Kuadrant
# code-search backend: only the semantic/BM25 search tool is exposed
# cross-project, not pattern-search or call-graph tools (impact-analysis
# tooling for a read-only reference corpus).
RECALL_ONLY_CODE_TOOLS = frozenset({"kuadrant_code_search"})

# The loopback zvec endpoint uses the full MCP toolset so the OpenCode plugin
# can manage root-scoped indexes. Keep lifecycle/admin tools off the aggregated
# Engram route: agents use the search/graph surface here, while only the local
# plugin talks directly to the management endpoint.
ZVEC_MANAGEMENT_TOOLS = frozenset({
    "zvec_grep_index",
    "zvec_grep_index_drop",
    "zvec_grep_index_status",
    "zvec_grep_server_status",
})

# One agent-visible zvec surface regardless of whether the deployment keys the
# backend as "code" (legacy) or "zg" (native). Management/index tools stay off
# the aggregated route.
ZVEC_AGENT_TOOLS = frozenset({
    "zvec_grep_search",
    "zvec_search_code",
    "zvec_grep_rg",
    "zvec_grep_callgraph_blast_radius",
    "zvec_grep_callgraph_shortest_path",
    "zvec_grep_callgraph_cluster",
    "zvec_grep_callgraph_communities",
    "zvec_grep_codegraph_affected",
    "zvec_grep_codegraph_node",
    "zvec_grep_codegraph_neighbors",
    "zvec_grep_codegraph_relation_path",
    "zvec_grep_codegraph_explain",
    "zvec_grep_codegraph_capabilities",
})

MANUAL_MENTAL_MODEL_TOOLS = frozenset({"manual_mental_model"})
METHODOLOGY_BANK_PATHS = frozenset({"/mcp/shared-memory", "/mcp/hindsight"})


def _is_loopback_host(host: str | None) -> bool:
    return host in {"localhost", "127.0.0.1", "::1"}

RELEVANT_SERENA_TOOLS = frozenset(
    {
        "replace_content",
        "replace_in_files",
        "replace_symbol_body",
        "insert_after_symbol",
        "insert_before_symbol",
        "get_symbols_overview",
        "find_symbol",
        "find_referencing_symbols",
        "find_implementations",
        "find_declaration",
        "get_diagnostics_for_file",
        "rename_symbol",
        "safe_delete_symbol",
        "activate_project",
        "list_queryable_projects",
        "query_project",
    }
)

SERENA_PATTERN_SEARCH_GUIDANCE = (
    "Prefer `find_symbol` for symbol definitions and `find_referencing_symbols` for callers/references. "
    "Use this tool for literal or regex text searches. `substring_pattern` is a regex; with multiline matching, "
    "`.` can cross lines and `|` needs grouping. Prefer anchored patterns and narrow path/context filters; "
    "split broad alternatives into focused searches and reduce scope or context before raising `max_answer_chars`. "
    "If the answer limit is exceeded, Engram returns the available matches grouped by file and line."
)

# Public compatibility name. Backed by zvec-grep's managed ripgrep, not Serena.
SEARCH_FOR_PATTERN_TOOL = {
    "name": "search_for_pattern",
    "description": (
        "Search project files with a regular expression across the workspace. "
        "Backed by zvec-grep's managed ripgrep (no LSP process). Accepts the "
        "same arguments as the historical Serena tool; returns file-grouped "
        "matches with line numbers. " + SERENA_PATTERN_SEARCH_GUIDANCE
    ),
    "inputSchema": {
        "type": "object",
        "properties": {
            "substring_pattern": {
                "type": "string",
                "description": "Regular expression to search for.",
            },
            "context_lines_before": {"type": "integer", "default": 0},
            "context_lines_after": {"type": "integer", "default": 0},
            "paths_include_glob": {"type": "string", "default": ""},
            "paths_exclude_glob": {"type": "string", "default": ""},
            "relative_path": {"type": "string", "default": ""},
            "restrict_search_to_code_files": {
                "type": "boolean",
                "default": False,
            },
            "skip_ignored_files": {"type": "boolean", "default": True},
            "multiline": {"type": "boolean", "default": True},
            "max_answer_chars": {"type": "integer", "default": -1},
        },
        "required": ["substring_pattern"],
    },
    "annotations": {
        "title": "Search with managed ripgrep",
        "readOnlyHint": True,
        "destructiveHint": False,
        "idempotentHint": True,
        "openWorldHint": False,
    },
}

_CODE_FILE_GLOBS = (
    "*.go",
    "*.py",
    "*.ts",
    "*.tsx",
    "*.js",
    "*.jsx",
    "*.rs",
    "*.java",
    "*.kt",
    "*.c",
    "*.cc",
    "*.cpp",
    "*.h",
    "*.hpp",
    "*.rb",
    "*.php",
)


def _zvec_rg_arguments(arguments: dict, workspace: str | None) -> dict:
    """Translate Serena-shaped search_for_pattern args to managed rg."""
    if not workspace:
        raise ValueError(
            "search_for_pattern requires the request workspace (absolute root)"
        )
    pattern = arguments.get("substring_pattern")
    if not isinstance(pattern, str) or not pattern:
        raise ValueError("substring_pattern is required")

    parts = ["rg"]
    if arguments.get("multiline", True):
        parts.append("-U")
    before = int(arguments.get("context_lines_before") or 0)
    after = int(arguments.get("context_lines_after") or 0)
    if before:
        parts += ["-B", str(before)]
    if after:
        parts += ["-A", str(after)]
    if not arguments.get("skip_ignored_files", True):
        parts.append("--no-ignore")

    include = (arguments.get("paths_include_glob") or "").strip()
    exclude = (arguments.get("paths_exclude_glob") or "").strip()
    if include:
        parts += ["-g", include]
    if exclude:
        parts += ["-g", f"!{exclude}"]
    relative = (arguments.get("relative_path") or "").strip()
    if relative:
        parts += ["-g", relative, "-g", f"{relative}/**"]
    if arguments.get("restrict_search_to_code_files"):
        for glob in _CODE_FILE_GLOBS:
            parts += ["-g", glob]

    parts += ["-e", pattern, "."]
    return {"root": workspace, "command": shlex.join(parts)}

# Backends with no entry here (code/cocoindex, and any future family) pass
# through unfiltered -- their catalogs are already small (2 tools today).
RELEVANT_TOOLS_BY_BACKEND: dict[str, frozenset[str]] = {
    "docs": RELEVANT_HINDSIGHT_TOOLS,
    "issues": RELEVANT_HINDSIGHT_TOOLS,
    "hindsight": METHODOLOGY_HINDSIGHT_TOOLS,
    "serena": RELEVANT_SERENA_TOOLS,
    "zg": ZVEC_AGENT_TOOLS,
    "docs_manual": MANUAL_MENTAL_MODEL_TOOLS,
    "issues_manual": MANUAL_MENTAL_MODEL_TOOLS,
    "kuadrant_docs": RECALL_ONLY_HINDSIGHT_TOOLS,
    "kuadrant_issues": RECALL_ONLY_HINDSIGHT_TOOLS,
    "kuadrant_code": RECALL_ONLY_CODE_TOOLS,
    "rca": frozenset({
        "ingest_test_run",
        "triage_test_failure",
        "generate_rca",
        "get_evidence",
        "get_related_events",
        "promote_incident",
        "get_failure_history",
        "get_incident_timeline",
    }),
}


def filter_relevant_tools(backend_key: str, tools: list[dict]) -> list[dict]:
    """Drop rarely-used administrative tools for backends known to expose an
    oversized catalog. Add usage guidance to selected tools where the
    upstream description needs project-specific routing advice. See
    `RELEVANT_TOOLS_BY_BACKEND`'s module-level comment for why this exists."""
    if backend_key == "code":
        return [tool for tool in tools if tool.get("name") not in ZVEC_MANAGEMENT_TOOLS]

    allowed = RELEVANT_TOOLS_BY_BACKEND.get(backend_key)
    if allowed is None:
        return tools

    filtered = []
    for tool in tools:
        if tool["name"] not in allowed:
            continue
        if backend_key == "serena" and tool["name"] == "search_for_pattern":
            description = (tool.get("description") or "").rstrip()
            tool = {
                **tool,
                "description": f"{description}\n\n{SERENA_PATTERN_SEARCH_GUIDANCE}".strip(),
            }
        filtered.append(tool)
    return filtered


async def _fetch_backend_tools(backend_key: str, adapter: BackendAdapter) -> tuple[str, list[dict] | Exception]:
    try:
        tools = await adapter.list_tools()
        return backend_key, tools
    except Exception as exc:  # noqa: BLE001 - a dead backend must not raise into the caller
        return backend_key, exc


def _truncate_pattern_result(result: dict, max_chars: int) -> dict:
    if max_chars <= 0:
        return result
    content = result.get("content")
    if not isinstance(content, list):
        return result
    for item in content:
        if not isinstance(item, dict):
            continue
        text = item.get("text")
        if isinstance(text, str) and len(text) > max_chars:
            item["text"] = (
                text[:max_chars]
                + f"\n... truncated at max_answer_chars={max_chars}"
            )
    return result


async def aggregate_tools_list(
    backends: dict[str, BackendAdapter],
) -> tuple[list[dict], dict[str, tuple[str, str]], dict[str, str]]:
    """Query every backend's `list_tools()` concurrently, merge the
    survivors into one catalog, and report which backends (if any) failed
    -- without ever raising, so one dead backend can't break `tools/list`
    for the other three."""
    results = await asyncio.gather(*(_fetch_backend_tools(key, adapter) for key, adapter in backends.items()))

    per_backend_tools: dict[str, list[dict]] = {}
    errors: dict[str, str] = {}
    for backend_key, outcome in results:
        if isinstance(outcome, Exception):
            detail = _format_exception(outcome)
            errors[backend_key] = detail
            log.warning("backend %r failed to list tools: %s", backend_key, detail)
            continue
        per_backend_tools[backend_key] = filter_relevant_tools(backend_key, outcome)

    catalog, tool_defs = build_catalog(per_backend_tools)
    if "search_for_pattern" not in catalog:
        for key in ("zg", "code"):
            if any(
                tool.get("name") == "zvec_grep_rg"
                for tool in per_backend_tools.get(key, [])
            ):
                tool_defs.append(dict(SEARCH_FOR_PATTERN_TOOL))
                catalog["search_for_pattern"] = (key, "zvec_grep_rg")
                break
    return tool_defs, catalog, errors


def _jsonrpc_error_result(message_id: Any, text: str) -> dict:
    return {
        "jsonrpc": "2.0",
        "id": message_id,
        "result": {"content": [{"type": "text", "text": text}], "isError": True},
    }


def _jsonrpc_success_result(message_id: Any, backend_result: dict) -> dict:
    return {"jsonrpc": "2.0", "id": message_id, "result": backend_result}


async def handle_tools_call(
    message: dict,
    catalog: dict[str, tuple[str, str]],
    backends: dict[str, BackendAdapter],
    project: str | None = None,
    workspace: str | None = None,
) -> dict | None:
    """Route a `tools/call` JSON-RPC message to whichever backend owns the
    (aggregated) tool name, returning a well-formed JSON-RPC response.
    Returns None for any other method, so the caller knows to forward it
    generically instead (e.g. `initialize`, `notifications/initialized`).

    Never raises: an unknown tool name and a backend that throws mid-call
    both come back as a normal (isError=True) tool result instead of an
    exception, so a single dead/unknown-tool call can't take down the
    connection the way an unhandled exception in the ASGI endpoint would.

    `project` is optional and only used for the call-metrics log line (see
    _log_gateway_call) -- existing callers/tests that predate that feature
    don't need to pass it. `workspace` is transport context supplied by the
    OpenCode plugin; it is forwarded only to the Serena backend, whose
    multiplex endpoint authorizes and activates the target path.
    """
    if message.get("method") != "tools/call":
        return None

    message_id = message.get("id")
    params = message.get("params") or {}
    tool_name = params.get("name", "")
    arguments = params.get("arguments") or {}

    routed = route_call(tool_name, catalog)
    if routed is None:
        return _jsonrpc_error_result(
            message_id,
            f"Unknown tool: {tool_name!r} (never existed, or its backend is currently down)",
        )

    backend_key, raw_name = routed
    adapter = backends.get(backend_key)
    if adapter is None:
        return _jsonrpc_error_result(message_id, f"Backend {backend_key!r} for tool {tool_name!r} is not wired up")

    if tool_name == "search_for_pattern" and raw_name == "zvec_grep_rg":
        try:
            forwarded_arguments = _zvec_rg_arguments(arguments, workspace)
            result = await adapter.call_tool(raw_name, forwarded_arguments)
        except Exception as exc:  # noqa: BLE001 - clean tool error
            detail = _format_exception(exc)
            log.warning("search_for_pattern failed: %s", detail)
            await _log_gateway_call_async(
                project=project, backend=backend_key, tool=tool_name,
                is_error=True, result_chars=0, est_tokens=0,
            )
            return _jsonrpc_error_result(
                message_id, f"search_for_pattern failed: {detail}"
            )
        result = _truncate_pattern_result(
            result, int(arguments.get("max_answer_chars") or -1)
        )
        result_text = _extract_result_text(result)
        await _log_gateway_call_async(
            project=project, backend=backend_key, tool=tool_name,
            is_error=bool(result.get("isError")),
            result_chars=len(result_text),
            est_tokens=_estimate_tokens(result_text),
        )
        return _jsonrpc_success_result(message_id, result)

    try:
        forwarded_arguments = _managed_zvec_arguments(raw_name, arguments)
        if backend_key == "serena" and workspace is not None:
            call_with_workspace = getattr(adapter, "call_tool_with_workspace", None)
            if not callable(call_with_workspace):
                raise RuntimeError("Serena backend does not support request-scoped workspace routing")
            result = await call_with_workspace(raw_name, forwarded_arguments, workspace)
        else:
            result = await adapter.call_tool(raw_name, forwarded_arguments)
    except Exception as exc:  # noqa: BLE001 - degrade to a clean tool error, don't crash the gateway
        detail = _format_exception(exc)
        log.warning("backend %r failed on tools/call(%r): %s", backend_key, raw_name, detail)
        await _log_gateway_call_async(
            project=project, backend=backend_key, tool=tool_name,
            is_error=True, result_chars=0, est_tokens=0,
        )
        return _jsonrpc_error_result(message_id, f"backend {backend_key!r} failed: {detail}")

    # The legacy single-endpoint runtime registry forwards already-prefixed
    # names (for example, ``docs_recall``) through a host gateway. Newer
    # per-backend registries strip that prefix before reaching this point.
    if raw_name == "recall" or raw_name.endswith("_recall"):
        result = _normalize_recall_result(result)
    elif backend_key == "serena" and raw_name == "search_for_pattern":
        result = _serena_pattern_result(result)
    result_text = _extract_result_text(result)
    await _log_gateway_call_async(
        project=project, backend=backend_key, tool=tool_name,
        is_error=bool(result.get("isError")),
        result_chars=len(result_text),
        est_tokens=_estimate_tokens(result_text),
    )
    return _jsonrpc_success_result(message_id, result)


# ---------------------------------------------------------------------------
# Real backend adapters (not exercised by the unit tests above -- those use
# FakeAdapter; these are validated live during the plan's gateway-verify /
# gateway-degradation-test steps).
# ---------------------------------------------------------------------------


def _parse_sse_json(body: bytes) -> dict:
    """Same SSE-or-plain-JSON parsing as serena_multiplex.py -- duplicated
    rather than imported so this spike module has no dependency on that
    one; worth de-duplicating into a shared helper if this graduates past
    spike status."""
    text = body.decode("utf-8", errors="replace").strip()
    for line in text.splitlines():
        if line.startswith("data:"):
            payload = line[len("data:") :].strip()
            if payload:
                return json.loads(payload)
    return json.loads(text)


class HttpRelayAdapter:
    """Backend adapter for an already-HTTP MCP server (hindsight-docs,
    hindsight-issues). Each call is a fresh one-shot MCP session
    (initialize -> notifications/initialized -> the real call -> delete),
    matching serena_multiplex.py's "POST-only, never GET/SSE" design to
    avoid the upstream mcp/fastmcp SSE-reconnect bug documented there.

    ``tools/list`` and the explicitly allowlisted read-only tools get one
    fresh-session retry for transient HTTP transport/5xx failures. Writes do
    not retry: after a dropped response it is impossible to know whether the
    upstream applied the write, so replaying it would be worse than surfacing
    the diagnostic error to the caller."""

    def __init__(
        self,
        url: str,
        headers: dict[str, str] | None = None,
        timeout_seconds: float = FORWARD_TIMEOUT_S,
    ) -> None:
        self.url = url
        self.headers = dict(headers or {})
        self.timeout_seconds = timeout_seconds

    @staticmethod
    def _is_retryable_tool_call(name: str) -> bool:
        """Return whether replaying this MCP tool call is safe.

        The legacy host route passes one of the explicitly listed prefixed
        recall names while direct per-backend routes pass the raw ``recall``
        name.  Do not broaden this to every search-looking name: the
        allowlist is an intentional guard against replaying a future write
        tool whose name happens to contain ``search`` or ``recall``.
        """
        return name in HTTP_READ_ONLY_RETRYABLE_TOOLS

    @staticmethod
    def _is_transient_failure(exc: BaseException) -> bool:
        import httpx

        if isinstance(exc, httpx.RequestError):
            return True
        return isinstance(exc, httpx.HTTPStatusError) and exc.response.status_code in HTTP_RETRYABLE_STATUS_CODES

    async def _roundtrip_once(
        self,
        method: str,
        params: dict | None = None,
        *,
        workspace: str | None = None,
    ) -> dict:
        import httpx

        # Some local MCP adapters route by the HTTP Host header and reject the
        # container bridge hostname. Keep this configurable in the runtime
        # image instead of embedding host-specific behavior in the adapter.
        headers = {
            **self.headers,
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
        }
        request_url = _url_with_workspace(self.url, workspace) if workspace is not None else self.url
        async with httpx.AsyncClient(timeout=self.timeout_seconds) as client:
            session_id = None
            try:
                init_resp = await client.post(
                    request_url,
                    json={
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "initialize",
                        "params": {
                            "protocolVersion": "2024-11-05",
                            "capabilities": {},
                            "clientInfo": {"name": "engram-gateway", "version": "0.0.1"},
                        },
                    },
                    headers=headers,
                )
                init_resp.raise_for_status()
                session_id = init_resp.headers.get("mcp-session-id")
                session_headers = {**headers, "mcp-session-id": session_id} if session_id else headers

                initialized_resp = await client.post(
                    request_url,
                    json={"jsonrpc": "2.0", "method": "notifications/initialized"},
                    headers=session_headers,
                )
                initialized_resp.raise_for_status()

                call_resp = await client.post(
                    request_url,
                    json={"jsonrpc": "2.0", "id": 2, "method": method, "params": params or {}},
                    headers=session_headers,
                )
                call_resp.raise_for_status()
                result = _parse_sse_json(call_resp.content)

                if "error" in result:
                    raise RuntimeError(f"{method} failed: {result['error']}")
                return result.get("result", {})
            finally:
                if session_id:
                    try:
                        await client.delete(request_url, headers=session_headers)
                    except Exception as exc:  # noqa: BLE001 - cleanup must not mask the request failure
                        log.debug("could not close HTTP MCP session: %s", _format_exception(exc))

    async def _roundtrip(
        self,
        method: str,
        params: dict | None = None,
        *,
        retryable: bool = False,
        workspace: str | None = None,
    ) -> dict:
        attempts = HTTP_RETRY_ATTEMPTS if retryable else 1
        for attempt in range(attempts):
            try:
                return await self._roundtrip_once(method, params, workspace=workspace)
            except Exception as exc:  # noqa: BLE001 - retry only known transient HTTP failures
                if attempt + 1 >= attempts or not self._is_transient_failure(exc):
                    raise
                log.warning(
                    "transient HTTP MCP failure for %s at %s; retrying attempt %d/%d: %s",
                    method,
                    self.url,
                    attempt + 2,
                    attempts,
                    _format_exception(exc),
                )
                if HTTP_RETRY_DELAY_S > 0:
                    await asyncio.sleep(HTTP_RETRY_DELAY_S)


    async def list_tools(self) -> list[dict]:
        result = await self._roundtrip("tools/list", retryable=True)
        return result.get("tools", [])

    async def call_tool(self, name: str, arguments: dict) -> dict:
        return await self._roundtrip(
            "tools/call",
            {"name": name, "arguments": arguments},
            retryable=self._is_retryable_tool_call(name),
        )

    async def call_tool_with_workspace(self, name: str, arguments: dict, workspace: str) -> dict:
        """Call this HTTP backend with a request-scoped workspace context."""
        return await self._roundtrip(
            "tools/call",
            {"name": name, "arguments": arguments},
            retryable=self._is_retryable_tool_call(name),
            workspace=workspace,
        )


ZVEC_SHADOWED_TOOLS = {
    "zvec_grep_search": "cocoindex_search",
}
MAX_PENDING_ZVEC_SHADOWS = 8


def _zvec_unauthorized_root_error(raw_root: Any, tool: str) -> str:
    """Explicit failure for a graph/code query outside authorized workspaces.

    Issue #199: configured sources that are not zvec-grep-authorized
    workspaces fail graph queries explicitly -- there is no name-based
    fallback. The error names the requested root and how to authorize it.
    """
    root_text = raw_root if isinstance(raw_root, str) and raw_root.strip() else "<missing>"
    return (
        f"Error: {tool!r} requires an absolute root under a zvec-grep authorized workspace; "
        f"requested root {root_text!r} is missing, does not exist, or is outside the configured "
        "allowlist. zvec-grep is the single call-graph authority (engram issue #199): there is "
        "no name-based fallback. To authorize this workspace, add "
        "its top-level checkout (or a registered git worktree of it) to the gateway backend's "
        "allowed_roots in ~/.engram/runtime/native-instances.toml and to the daemon's "
        "ZVEC_GREP_WORKSPACE_ROOTS launchd configuration, then retry with that absolute root."
    )


def _git_workspace_metadata(root: pathlib.Path) -> dict[str, Any]:
    metadata: dict[str, Any] = {"workspace": str(root), "branch": None, "commit": None, "dirty": None}
    for key, command in (
        ("branch", ["git", "-C", str(root), "branch", "--show-current"]),
        ("commit", ["git", "-C", str(root), "rev-parse", "HEAD"]),
    ):
        try:
            result = subprocess.run(command, capture_output=True, text=True, check=False, timeout=3)
        except (OSError, subprocess.SubprocessError):
            continue
        if result.returncode == 0:
            metadata[key] = result.stdout.strip() or None
    try:
        tracked_changes = []
        for command in (
            ["git", "-C", str(root), "diff", "--quiet"],
            ["git", "-C", str(root), "diff", "--cached", "--quiet"],
        ):
            tracked_changes.append(
                subprocess.run(command, capture_output=True, text=True, check=False, timeout=5)
            )
        untracked = subprocess.run(
            ["git", "-C", str(root), "ls-files", "--others", "--exclude-standard", "--directory"],
            capture_output=True,
            text=True,
            check=False,
            timeout=5,
        )
        if all(result.returncode in {0, 1} for result in tracked_changes) and untracked.returncode == 0:
            metadata["dirty"] = any(result.returncode == 1 for result in tracked_changes) or bool(
                untracked.stdout.strip()
            )
    except (OSError, subprocess.SubprocessError):
        pass
    return metadata


def _cocoindex_branch(repo: str, root: pathlib.Path, branch: str | None) -> str:
    release = re.search(r"-v(\d+\.\d+)$", root.name)
    if release:
        return f"v{release.group(1)}"
    if branch and (match := re.match(r"^release/v(\d+\.\d+)$", branch)):
        return f"v{match.group(1)}"
    return "main"


def _zvec_shadow_arguments(
    tool: str,
    arguments: dict,
    *,
    repo: str,
    root: pathlib.Path,
    branch: str | None,
) -> tuple[str, dict] | None:
    shadow_tool = ZVEC_SHADOWED_TOOLS[tool]
    common = {"repo": repo, "branch": _cocoindex_branch(repo, root, branch)}
    query = arguments.get("query")
    if not isinstance(query, str) or not query.strip():
        for key in ("queries", "fts", "vector"):
            value = arguments.get(key)
            values = [value] if isinstance(value, str) else value if isinstance(value, list) else []
            query = " ".join(item.strip() for item in values if isinstance(item, str) and item.strip())
            if query:
                break
    if not isinstance(query, str) or not query.strip():
        return None
    limit = arguments.get("limit", 10)
    if isinstance(limit, bool) or not isinstance(limit, int):
        limit = 10
    return shadow_tool, {"query": query, "limit": min(max(limit, 1), 20), **common}


def _tool_result_text(result: dict) -> str:
    return "\n".join(
        block.get("text", "")
        for block in result.get("content", [])
        if isinstance(block, dict) and block.get("type") == "text"
    )


def _normalize_comparison_path(path: str, repo: str) -> str:
    path = path.strip().replace("\\", "/")
    while path.startswith("./"):
        path = path[2:]
    for prefix in (f"{repo}/", f"{repo}@release-"):
        if path.startswith(prefix):
            if prefix.endswith("release-"):
                _release, separator, relative = path.partition("/")
                return relative if separator else path
            return path[len(prefix):]
    return path


def _ranked_search_paths(result: dict, *, engine: str, repo: str) -> list[dict[str, Any]]:
    structured = result.get("structuredContent", result.get("structured_content"))
    if engine == "zvec-grep" and isinstance(structured, dict):
        items = structured.get("items")
        if isinstance(items, list):
            paths: list[dict[str, Any]] = []
            seen: set[str] = set()
            for position, item in enumerate(items, start=1):
                if not isinstance(item, dict):
                    continue
                raw_path = next(
                    (item[key] for key in ("path", "relative_path", "relativePath", "filepath")
                     if isinstance(item.get(key), str)),
                    None,
                )
                if raw_path is None:
                    continue
                path = _normalize_comparison_path(raw_path, repo)
                if path not in seen:
                    seen.add(path)
                    paths.append({"rank": item.get("rank", position), "path": path})
            if paths:
                return paths

    text = _tool_result_text(result)
    paths = []
    seen = set()
    if engine == "zvec-grep":
        pattern = re.compile(r"^#(?P<rank>\d+)(?:\s+\[[^\]]+\])?\s+matchedBy=[^\s]+\s+(?P<location>.+?):\d+(?:-\d+)?$")
        for line in text.splitlines():
            match = pattern.match(line.strip())
            if not match:
                continue
            path = _normalize_comparison_path(match.group("location"), repo)
            if path not in seen:
                seen.add(path)
                paths.append({"rank": int(match.group("rank")), "path": path})
    else:
        pattern = re.compile(r"^\[(?P<rank>\d+)\]\s+(?P<path>.+?)\s+\(score:")
        for line in text.splitlines():
            match = pattern.match(line.strip())
            if not match:
                continue
            path = _normalize_comparison_path(match.group("path"), repo)
            if path not in seen:
                seen.add(path)
                paths.append({"rank": int(match.group("rank")), "path": path})
    return paths


def _compare_shadow_responses(tool: str, primary: dict, shadow: dict, repo: str) -> dict[str, Any]:
    comparison: dict[str, Any] = {
        "reference_engine": "cocoindex",
        "source_of_truth": "cocoindex",
        "candidate_engine": "zvec-grep",
        "evaluation_note": "CocoIndex is the comparison reference; rankings are not adjudicated relevance labels.",
    }
    if tool == "zvec_grep_search":
        reference = _ranked_search_paths(shadow, engine="cocoindex", repo=repo)
        candidate = _ranked_search_paths(primary, engine="zvec-grep", repo=repo)
        freshness = {}
        for line in _tool_result_text(primary).splitlines():
            key, separator, value = line.partition(":")
            if separator and key in {"freshness", "results", "background_refresh"}:
                freshness[key] = value.strip()
        reference_ranks = {item["path"]: item["rank"] for item in reference}
        candidate_ranks = {item["path"]: item["rank"] for item in candidate}
        comparison.update({
            "comparison_type": "unique_file_rank_overlap",
            "zvec_provenance": freshness,
            "cocoindex_ranked_files": reference,
            "zvec_ranked_files": candidate,
            "cocoindex_only_top_k": [item["path"] for item in reference if item["path"] not in candidate_ranks],
            "zvec_only_top_k": [item["path"] for item in candidate if item["path"] not in reference_ranks],
            "shared_file_rank_deltas": [
                {
                    "path": path,
                    "cocoindex_rank": reference_ranks[path],
                    "zvec_rank": candidate_ranks[path],
                    "zvec_minus_cocoindex": candidate_ranks[path] - reference_ranks[path],
                }
                for path in sorted(
                    reference_ranks.keys() & candidate_ranks.keys(),
                    key=lambda value: reference_ranks[value],
                )
            ],
        })
        comparison["file_order_matches_reference"] = [item["path"] for item in reference] == [
            item["path"] for item in candidate
        ]
    else:
        comparison["comparison_type"] = "raw_result_only"
        comparison["status"] = "no_ranked-comparison-parser"
    return comparison


class ZvecShadowRelayAdapter:
    """Forward managed zvec-grep calls and compare selected calls in the background.

    The primary backend owns the client-visible tool catalog and response. CocoIndex
    is only called for matching, indexed live roots; failures are recorded and never
    alter the zvec-grep result. Search calls use zvec-grep's wait-for-fresh policy
    before the primary response is returned.
    """

    def __init__(
        self,
        primary: BackendAdapter,
        shadow: BackendAdapter,
        *,
        log_path: pathlib.Path,
        shadow_timeout_seconds: float,
        source_roots: dict[str, pathlib.Path] | None = None,
        allowed_roots: frozenset[pathlib.Path] | None = None,
    ) -> None:
        self.primary = primary
        self.shadow = shadow
        self.log_path = log_path.expanduser()
        self.shadow_timeout_seconds = shadow_timeout_seconds
        self.source_roots = source_roots or {}
        self.allowed_roots = allowed_roots or frozenset()
        self._shadow_tasks: set[asyncio.Task[None]] = set()
        self._shadow_semaphore = asyncio.Semaphore(1)
        self._log_lock = asyncio.Lock()

    async def list_tools(self) -> list[dict]:
        return await self.primary.list_tools()

    def add_allowed_roots(self, roots: frozenset[pathlib.Path]) -> None:
        """Extend a shared adapter's exact root authorization set."""
        self.allowed_roots = frozenset({*self.allowed_roots, *roots})

    async def call_tool(self, name: str, arguments: dict) -> dict:
        forwarded_arguments = _managed_zvec_arguments(name, arguments)
        if self.allowed_roots and name in ZVEC_WORKSPACE_READ_TOOLS:
            authorized_root = _authorized_zvec_root(forwarded_arguments.get("root"), self.allowed_roots)
            if authorized_root is None:
                return {
                    "content": [{
                        "type": "text",
                        "text": _zvec_unauthorized_root_error(forwarded_arguments.get("root"), name),
                    }],
                    "isError": True,
                }
            forwarded_arguments = {**forwarded_arguments, "root": str(authorized_root)}
        started = time.perf_counter()
        primary = await self.primary.call_tool(name, forwarded_arguments)
        primary_elapsed_ms = round((time.perf_counter() - started) * 1000, 1)
        if (
            name in ZVEC_SHADOWED_TOOLS
            and not primary.get("isError", primary.get("is_error", False))
            and len(self._shadow_tasks) < MAX_PENDING_ZVEC_SHADOWS
        ):
            task = asyncio.create_task(
                self._run_shadow(name, dict(forwarded_arguments), primary, primary_elapsed_ms)
            )
            self._shadow_tasks.add(task)
            task.add_done_callback(self._shadow_tasks.discard)
        elif name in ZVEC_SHADOWED_TOOLS and len(self._shadow_tasks) >= MAX_PENDING_ZVEC_SHADOWS:
            log.warning("dropping CocoIndex shadow for %s: %d comparisons already pending", name, len(self._shadow_tasks))
        return primary

    async def _run_shadow(
        self,
        name: str,
        arguments: dict,
        primary: dict,
        primary_elapsed_ms: float,
    ) -> None:
        started = time.perf_counter()
        raw_root = arguments.get("root")
        root: pathlib.Path | None = None
        if isinstance(raw_root, str) and raw_root.strip():
            try:
                root = pathlib.Path(raw_root).expanduser().resolve(strict=True)
            except OSError:
                root = None
        metadata = await asyncio.to_thread(_git_workspace_metadata, root) if root else {
            "workspace": raw_root, "branch": None, "commit": None, "dirty": None,
        }
        shadow_now = _utcnow()
        entry: dict[str, Any] = {
            "schema_version": SHADOW_SCHEMA_VERSION,
            "id": str(uuid.uuid4()),
            "timestamp": shadow_now.isoformat(),
            "tool": name,
            "arguments": arguments,
            "primary": {
                "engine": "zvec-grep",
                "elapsed_ms": primary_elapsed_ms,
                "response": primary,
            },
            "shadow": {"engine": "cocoindex"},
            "comparison_reference": "cocoindex",
            **metadata,
        }
        indexed_repo = None
        if root is not None:
            indexed_repo = next(
                (
                    repo
                    for repo, indexed_root in self.source_roots.items()
                    if root == indexed_root or _is_git_worktree_of(root, indexed_root)
                ),
                None,
            )
        if root is None:
            entry["shadow"].update({"skipped": "missing_or_unavailable_absolute_root"})
        elif indexed_repo is None:
            entry["shadow"].update({"skipped": "root_is_not_a_configured_cocoindex_source"})
        else:
            call = _zvec_shadow_arguments(
                name, arguments, repo=indexed_repo, root=root, branch=metadata.get("branch")
            )
            if call is None:
                entry["shadow"].update({"skipped": "no_text_query_to_compare"})
            else:
                shadow_tool, shadow_arguments = call
                entry["shadow"].update({"tool": shadow_tool, "arguments": shadow_arguments})
                try:
                    async with self._shadow_semaphore:
                        result = await asyncio.wait_for(
                            self.shadow.call_tool(shadow_tool, shadow_arguments),
                            timeout=self.shadow_timeout_seconds,
                        )
                    entry["shadow"].update({
                        "elapsed_ms": round((time.perf_counter() - started) * 1000, 1),
                        "response": result,
                        "is_error": bool(result.get("isError", result.get("is_error", False))),
                    })
                    if entry["shadow"]["is_error"]:
                        entry["comparison"] = {
                            "reference_engine": "cocoindex",
                            "status": "reference_tool_error",
                        }
                    else:
                        entry["comparison"] = _compare_shadow_responses(name, primary, result, indexed_repo)
                except Exception as exc:  # noqa: BLE001 - shadow errors must not affect primary
                    entry["shadow"].update({
                        "elapsed_ms": round((time.perf_counter() - started) * 1000, 1),
                        "error": _format_exception(exc),
                    })
                    entry["comparison"] = {
                        "reference_engine": "cocoindex",
                        "status": "reference_call_failed",
                    }
                    log.warning("CocoIndex shadow failed for %s: %s", name, _format_exception(exc))

        if "comparison" not in entry:
            entry["comparison"] = {
                "reference_engine": "cocoindex",
                "status": "skipped",
                "reason": entry["shadow"].get("skipped", "not_compared"),
            }

        try:
            async with self._log_lock:
                await asyncio.to_thread(
                    _append_shadow_jsonl, self.log_path, entry, now=shadow_now
                )
        except Exception:  # noqa: BLE001 - logging must not affect primary
            log.warning("failed to write zvec/CocoIndex shadow log %s", self.log_path, exc_info=True)


MANUAL_MENTAL_MODEL_TOOL = {
    "name": "manual_mental_model",
    "description": (
        "Store caller-generated Markdown as a canonical replacement memory for a mental model. "
        "This does not refresh or overwrite Hindsight's pinned mental-model record; it replaces "
        "the previous manual document for the same model_id. The caller must provide the complete "
        "Markdown; the gateway does not invoke Hindsight's LLM-backed synthesis path."
    ),
    "inputSchema": {
        "type": "object",
        "additionalProperties": False,
        "required": ["model_id", "content"],
        "properties": {
            "model_id": {
                "type": "string",
                "minLength": 1,
                "description": "Stable lowercase mental-model ID, for example 'engram-architecture'.",
            },
            "content": {
                "type": "string",
                "minLength": 1,
                "description": "Complete manually generated Markdown content.",
            },
            "name": {
                "type": "string",
                "description": "Optional human-readable mental-model name kept as provenance metadata.",
            },
            "source_query": {
                "type": "string",
                "description": "Optional query or scope used to manually produce the content.",
            },
            "tags": {
                "type": "array",
                "items": {"type": "string"},
                "description": "Optional visibility tags for the canonical memory.",
            },
            "metadata": {
                "type": "object",
                "additionalProperties": {"type": "string"},
                "description": "Optional additional string metadata.",
            },
        },
    },
}


def _manual_tool_error(message: str) -> dict:
    return {
        "content": [{"type": "text", "text": json.dumps({"error": message})}],
        "isError": True,
    }


def _valid_manual_model_id(value: object) -> bool:
    if not isinstance(value, str) or not value or value != value.lower():
        return False
    parts = value.split("-")
    return all(part.isalnum() for part in parts)


class ManualMentalModelAdapter:
    """Expose manual mental-model replacement on top of Hindsight retain.

    Hindsight's pinned mental-model content is only writable through its
    refresh pipeline. This adapter deliberately stores the caller's finished
    Markdown as a stable document instead, using the existing retain tool and
    replacing the prior manual document for the same model ID.
    """

    def __init__(self, hindsight_adapter: BackendAdapter) -> None:
        self.hindsight_adapter = hindsight_adapter

    async def list_tools(self) -> list[dict]:
        return [MANUAL_MENTAL_MODEL_TOOL]

    async def call_tool(self, name: str, arguments: dict) -> dict:
        if name != "manual_mental_model":
            return _manual_tool_error(f"Unknown tool: {name!r}")

        model_id = arguments.get("model_id")
        content = arguments.get("content")
        if not _valid_manual_model_id(model_id):
            return _manual_tool_error("model_id must be lowercase alphanumeric words separated by single hyphens")
        if not isinstance(content, str) or not content.strip():
            return _manual_tool_error("content must be a non-empty Markdown string")

        tags = arguments.get("tags")
        if tags is not None and (not isinstance(tags, list) or any(not isinstance(tag, str) for tag in tags)):
            return _manual_tool_error("tags must be an array of strings")

        metadata = arguments.get("metadata")
        if metadata is not None and (
            not isinstance(metadata, dict)
            or any(not isinstance(key, str) or not isinstance(value, str) for key, value in metadata.items())
        ):
            return _manual_tool_error("metadata must be an object of string values")

        name = arguments.get("name")
        source_query = arguments.get("source_query")
        if name is not None and not isinstance(name, str):
            return _manual_tool_error("name must be a string")
        if source_query is not None and not isinstance(source_query, str):
            return _manual_tool_error("source_query must be a string")

        manual_metadata = dict(metadata or {})
        manual_metadata.update({
            "source": "manual_mental_model",
            "mental_model_id": model_id,
        })
        if name:
            manual_metadata["name"] = name
        if source_query:
            manual_metadata["source_query"] = source_query

        retain_arguments = {
            "content": content,
            "context": "mental-models",
            "document_id": f"manual-mental-model-{model_id}",
            "metadata": manual_metadata,
            "update_mode": "replace",
        }
        if tags is not None:
            retain_arguments["tags"] = tags
        return await self.hindsight_adapter.call_tool("retain", retain_arguments)


class ScopedHindsightAdapter:
    """Enforce route-owned scope for a read-only shared Hindsight bank."""

    def __init__(
        self,
        upstream: BackendAdapter,
        *,
        scope_tags: tuple[str, ...] = (),
        allow_unscoped: bool = False,
        mental_model_ids: tuple[str, ...] = (),
    ) -> None:
        self.upstream = upstream
        self.scope_tags = scope_tags
        self.allow_unscoped = allow_unscoped
        self.mental_model_ids = frozenset(mental_model_ids)

    async def list_tools(self) -> list[dict]:
        tools = await self.upstream.list_tools()
        if self.mental_model_ids:
            return tools
        return [tool for tool in tools if tool.get("name") != "get_mental_model"]

    @staticmethod
    def _error(message: str) -> dict:
        return {"content": [{"type": "text", "text": message}], "isError": True}

    async def call_tool(self, name: str, arguments: dict) -> dict:
        if name == "recall":
            forwarded = dict(arguments)
            forwarded.pop("tag_groups", None)
            if self.scope_tags:
                forwarded["tags"] = list(self.scope_tags)
                forwarded["tags_match"] = "any_strict"
            elif self.allow_unscoped:
                # The single-user exception is route-owned: ignore caller
                # supplied tags rather than allowing arbitrary scope changes.
                forwarded.pop("tags", None)
                forwarded.pop("tags_match", None)
            else:
                return self._error("shared methodology recall requires a configured route scope")
            return await self.upstream.call_tool(name, forwarded)

        if name == "get_mental_model":
            model_id = arguments.get("mental_model_id")
            if not isinstance(model_id, str) or model_id not in self.mental_model_ids:
                return self._error("mental model is not authorized for this route")

        return await self.upstream.call_tool(name, arguments)


class StdioSubprocessAdapter:
    """Backend adapter that spawns a stdio MCP server (cocoindex-code,
    serena) ONCE and keeps it alive as this gateway's own long-lived child
    process, instead of Cursor spawning a fresh one per window. Calls are
    serialized behind one lock per adapter (same single-writer precedent as
    serena_multiplex.py's ActiveProjectTracker) since a stdio MCP session is
    not safe for concurrent use."""

    def __init__(self, command: str, args: list[str], env: dict[str, str] | None = None) -> None:
        self.command = command
        self.args = args
        self.env = env
        self._lock = asyncio.Lock()
        self._session = None
        self._exit_stack = None

    async def _ensure_started(self) -> None:
        if self._session is not None:
            return

        from contextlib import AsyncExitStack

        from mcp import ClientSession
        from mcp.client.stdio import StdioServerParameters, stdio_client

        self._exit_stack = AsyncExitStack()
        params = StdioServerParameters(command=self.command, args=self.args, env=self.env)
        read, write = await self._exit_stack.enter_async_context(stdio_client(params))
        session = await self._exit_stack.enter_async_context(ClientSession(read, write))
        await session.initialize()
        self._session = session

    async def _restart(self) -> None:
        """Drop the dead session/exit-stack and spawn a fresh one.

        Deliberately does NOT call `self._exit_stack.aclose()` here: each
        Starlette/uvicorn request is its own asyncio task, so the exit stack
        (built by whichever earlier request's task first called
        `_ensure_started`) has anyio cancel scopes bound to *that* task --
        closing it from a *different* task (this one, reached because the
        subprocess died and a later request's call_tool is retrying) raises
        "Attempted to exit cancel scope in a different task than it was
        entered in" (verified live during the spike's degradation test).
        Since we only ever reach this path because the underlying process is
        already dead/broken, there is nothing left to cleanly close anyway
        -- just abandon the old stack and let a fresh `_ensure_started()`
        build a new one from *this* task, which is then self-consistent for
        whichever task closes it next."""
        self._session = None
        self._exit_stack = None
        await self._ensure_started()

    async def list_tools(self) -> list[dict]:
        async with self._lock:
            await self._ensure_started()
            try:
                result = await self._session.list_tools()
            except Exception:
                # Same one-retry-only self-heal as call_tool() (see
                # _restart()'s docstring). Without this, a subprocess that
                # dies *after* a previously-successful start leaves
                # `self._session` set to a dead object forever --
                # `_ensure_started()` short-circuits on a non-None session,
                # so every future list_tools() call hits the same broken
                # pipe and fails identically, with no self-heal (see
                # docs/findings/2026-08.md, 2026-08-27 entry: dcm's
                # osac-service-provider Serena process died hours into a
                # session and silently dropped all 14 serena tools from
                # every subsequent tools/list, indefinitely, until this fix).
                await self._restart()
                result = await self._session.list_tools()
            return [
                # Tool input schema attribute renamed across mcp SDK
                # versions (inputSchema 1.x <-> input_schema 2.x); read it
                # version-tolerantly (see engram.mcp_compat) instead of
                # pinning one spelling that breaks on every mcp bump --
                # see the 2026-08-27 incident this comment originally
                # described, repeated in reverse by the 2026-09-09
                # mcp<2.0 pin.
                {"name": t.name, "description": t.description or "",
                 "inputSchema": mcp_compat.tool_input_schema(t)}
                for t in result.tools
            ]

    async def call_tool(self, name: str, arguments: dict) -> dict:
        async with self._lock:
            await self._ensure_started()
            try:
                result = await self._session.call_tool(name, arguments)
            except Exception:
                # The subprocess may have died between calls -- restart once
                # and retry, same one-retry-only philosophy as
                # serena_multiplex._forward_scoped.
                await self._restart()
                result = await self._session.call_tool(name, arguments)
            return {
                # exclude_none=True matters: mcp SDK content models (TextContent
                # etc.) have optional fields like `annotations`/`meta` that
                # default to None, and a bare model_dump() serializes those as
                # explicit `null` rather than omitting the key. Several MCP
                # clients' schemas require `annotations` to be either a real
                # object or absent -- `null` fails validation and the client
                # discards the whole result before the caller ever sees the
                # data, surfacing as a generic "backend is currently down"
                # (see docs/findings/2026-08.md, 2026-08-25 entry).
                "content": [c.model_dump(exclude_none=True) if hasattr(c, "model_dump") else c for c in result.content],
                # mcp==2.0.0 renamed CallToolResult.isError -> is_error (same
                # 2026-08-22 dependabot bump that broke input_schema and
                # FastMCP -- see docs/findings/2026-08.md's 2026-08-27 entry).
                # Live venv pins mcp<2.0 so only isError exists; read it via
                # mcp_compat like inputSchema above (code backend was failing
                # every tools/call with "no attribute 'is_error'").
                "isError": mcp_compat.call_tool_is_error(result),
            }


_prewarm_tasks: set[asyncio.Task] = set()


async def _prewarm_stdio_backends(projects: dict[str, dict[str, BackendAdapter]]) -> None:
    """Fire off a background `list_tools()` for every stdio backend (Serena,
    cocoindex-code) right at gateway startup, without blocking the gateway
    from accepting other traffic while these are still warming up.

    Why this exists: most MCP clients (Cursor included) call `tools/list`
    exactly once per session, right after `initialize`, and cache the
    result for the life of that connection -- there's no server-initiated
    `notifications/tools/list_changed` push from this gateway to make a
    client re-fetch later. So if that one `tools/list` call happens to race
    a cold LSP/language-server startup (which can take several seconds) and
    gets cancelled or returns a reduced tool set, the client is stuck with
    that degraded snapshot until its *next* fresh reconnect -- no amount of
    "disable/enable" or "restart Cursor" helps if the reconnect's own
    `tools/list` call lands in the same race window again. Pre-warming here
    means that by the time any real client connects (almost always more
    than a few seconds after this process starts), the subprocess is
    already up and `list_tools()` returns immediately. See
    docs/findings/2026-08.md, 2026-08-25 entry (`praxis-grid` stuck on a
    16-tool snapshot from exactly this race, right after a gateway restart)."""

    async def _warm_one(label: str, adapter: BackendAdapter) -> None:
        try:
            await adapter.list_tools()
            log.info("pre-warmed backend %r", label)
        except Exception:
            log.warning(
                "pre-warm failed for backend %r -- will retry lazily on first real request", label, exc_info=True
            )

    for project, backends in projects.items():
        for key, adapter in backends.items():
            if isinstance(adapter, StdioSubprocessAdapter):
                task = asyncio.create_task(_warm_one(f"{project}/{key}", adapter))
                _prewarm_tasks.add(task)
                task.add_done_callback(_prewarm_tasks.discard)


async def _prewarm_project_catalogs(projects: dict[str, dict[str, BackendAdapter]], state: dict[str, dict]) -> None:
    """Eagerly run `aggregate_tools_list()` for every project at gateway
    startup and populate `state[project]["catalog"]` -- without this,
    `state[...]["catalog"]` starts as `{}` and stays empty for a given
    project until *some* client happens to send that project's `tools/list`
    in this process's lifetime (see `_make_endpoint`'s `tools/list` branch,
    the only other place that assigns it).

    2026-08-27 incident: kubernaut's client reported `initialize` succeeding
    ("namespace ready") but every `tools/call` failing with "Unknown tool
    ... backend is currently down" -- `route_call()` returns None on an
    empty catalog, which produces exactly that message (see its call site
    in `handle_tools_call`). Root cause: the gateway process had been
    restarted (to pick up same-day fixes) while kubernaut's Cursor session
    was already connected; per `_prewarm_stdio_backends`'s docstring,
    clients cache `tools/list` per-session and don't re-fetch on their own,
    so their session kept calling tools by name against the new process's
    still-empty `state["kubernaut"]["catalog"]`. `_prewarm_stdio_backends`
    above only warms each stdio subprocess's *connection* so its first real
    `list_tools()` is fast -- it never actually calls `aggregate_tools_list()`
    or touches `state`, so it didn't close this gap. This does, for every
    project (stdio- and HTTP-backed alike), independently of whether any
    client ever reconnects -- a client whose session predates the restart
    still needs to reconnect for its *own* cached tool names to refresh,
    but every *other* client (or that same one after reconnecting) now
    finds a warm, populated catalog immediately instead of racing the first
    real `tools/list`.

    Awaits all projects concurrently via `asyncio.gather` rather than firing
    independent per-project tasks like `_prewarm_stdio_backends` does above:
    the non-blocking-at-startup property is already provided by the caller
    wrapping this whole coroutine in its own `asyncio.create_task` (see
    `_lifespan`), so there's no need to duplicate that here -- and a plain
    `await` (vs. bare `create_task` calls with no corresponding await) is
    what actually guarantees this work runs to completion rather than
    racing `asyncio.run()`'s own shutdown/cancellation in a bare script or
    test."""

    async def _warm_one_catalog(project: str, backends: dict[str, BackendAdapter]) -> None:
        try:
            _tool_defs, catalog, errors = await aggregate_tools_list(backends)
            state[project]["catalog"] = catalog
            if errors:
                log.warning("project %r: backends unavailable during catalog pre-warm: %s", project, errors)
            log.info("pre-warmed catalog for project %r (%d tools)", project, len(catalog))
        except Exception:
            log.warning(
                "catalog pre-warm failed for project %r -- will populate lazily on first real tools/list",
                project,
                exc_info=True,
            )

    await asyncio.gather(*(_warm_one_catalog(project, backends) for project, backends in projects.items()))


def build_app(projects: dict[str, dict[str, BackendAdapter]]):
    """Build the Starlette app: one route per project, each aggregating
    that project's own set of backend adapters. `projects` maps project
    name -> {backend_key: BackendAdapter}."""
    from contextlib import asynccontextmanager

    from starlette.applications import Starlette
    from starlette.requests import Request
    from starlette.responses import Response
    from starlette.routing import Route

    # Cache of (catalog, backends) per project. Populated two ways: eagerly
    # at startup by _prewarm_project_catalogs() (see its docstring for why
    # that's necessary, not just nice-to-have), and refreshed on every real
    # tools/list a client sends -- backends that flap back up are picked up
    # on the next list without a restart either way.
    state: dict[str, dict] = {name: {"catalog": {}, "backends": backends} for name, backends in projects.items()}

    @asynccontextmanager
    async def _lifespan(_app):
        # Scheduled, not awaited-to-completion: returns almost immediately
        # so the gateway can start accepting requests for other projects
        # while these stdio backends warm up in the background.
        asyncio.create_task(_prewarm_stdio_backends(projects))
        # Separate from the above: populates state[project]["catalog"] for
        # every project so tools/call works immediately after a restart,
        # even for a client whose session predates it and never re-sends
        # tools/list on its own (see _prewarm_project_catalogs's docstring).
        asyncio.create_task(_prewarm_project_catalogs(projects, state))
        yield

    def _make_endpoint(project: str):
        async def endpoint(request: Request) -> Response:
            if request.method == "GET":
                return Response(status_code=405)

            body = await request.body()
            try:
                message = json.loads(body)
            except (ValueError, UnicodeDecodeError):
                return Response(status_code=400)

            backends = state[project]["backends"]
            method = message.get("method")

            if method == "tools/list":
                tool_defs, catalog, errors = await aggregate_tools_list(backends)
                state[project]["catalog"] = catalog
                if errors:
                    log.warning("project %r: backends unavailable this round: %s", project, errors)
                result = {"jsonrpc": "2.0", "id": message.get("id"), "result": {"tools": tool_defs}}
                return Response(
                    content=f"event: message\ndata: {json.dumps(result)}\n\n",
                    media_type="text/event-stream",
                )

            if method == "tools/call":
                response = await handle_tools_call(
                    message,
                    state[project]["catalog"],
                    backends,
                    project=project,
                    workspace=request.query_params.get(ENGRAM_WORKSPACE_QUERY_PARAMETER),
                )
                return Response(
                    content=f"event: message\ndata: {json.dumps(response)}\n\n",
                    media_type="text/event-stream",
                )

            if message.get("id") is not None:
                # initialize and any other request we don't special-case:
                # acknowledge minimally rather than hang the caller.
                result = {
                    "jsonrpc": "2.0",
                    "id": message.get("id"),
                    "result": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "engram-gateway", "version": "0.0.1"},
                    },
                }
                return Response(
                    content=f"event: message\ndata: {json.dumps(result)}\n\n",
                    media_type="text/event-stream",
                )

            # A notification (no id, e.g. notifications/initialized) -- MCP
            # requires no response body.
            return Response(status_code=202)

        return endpoint

    routes = [Route(f"/mcp/{project}", _make_endpoint(project), methods=["GET", "POST", "DELETE"]) for project in projects]
    return Starlette(routes=routes, lifespan=_lifespan)


# ---------------------------------------------------------------------------
# Deployment-local registry
# ---------------------------------------------------------------------------

def _parse_runtime_backend(instance: str, backend: str, settings: Any) -> dict:
    """Validate and normalize one backend from the container registry."""
    if not isinstance(settings, dict):
        raise ValueError(f"Backend {instance!r}/{backend!r} must be a TOML table")

    kind = settings.get("kind")
    if kind not in {"http", "shadow_http", "stdio"}:
        raise ValueError(f"Backend {instance!r}/{backend!r} kind must be 'http', 'shadow_http', or 'stdio'")
    workspace_routing = settings.get("workspace_routing", backend == "serena")
    if not isinstance(workspace_routing, bool):
        raise ValueError(f"Backend {instance!r}/{backend!r} workspace_routing must be a boolean")
    if backend == "serena" and workspace_routing and kind != "http":
        raise ValueError(
            f"Backend {instance!r}/{backend!r} workspace_routing=true requires an HTTP Serena multiplex endpoint"
        )
    if backend == "hindsight" and kind != "http":
        raise ValueError("Backend 'hindsight' must use an HTTP Hindsight bank endpoint")

    if kind in {"http", "shadow_http"}:
        endpoint = settings.get("url")
        if not isinstance(endpoint, str) or not endpoint:
            raise ValueError(f"Backend {instance!r}/{backend!r} requires a non-empty url")
        parsed = urlparse(endpoint)
        if parsed.scheme not in {"http", "https"} or not parsed.netloc:
            raise ValueError(f"Backend {instance!r}/{backend!r} url must be an HTTP(S) URL: {endpoint!r}")
        if parsed.username is not None or parsed.password is not None:
            raise ValueError(f"Backend {instance!r}/{backend!r} url must not contain credentials")
        if backend == "hindsight" and parsed.path.rstrip("/") not in METHODOLOGY_BANK_PATHS:
            raise ValueError(
                f"Backend {instance!r}/{backend!r} must point to /mcp/shared-memory/ or /mcp/hindsight/"
            )
        allow_insecure_http = settings.get("allow_insecure_http", False)
        if not isinstance(allow_insecure_http, bool):
            raise ValueError(f"Backend {instance!r}/{backend!r} allow_insecure_http must be a boolean")
        if (
            backend == "hindsight"
            and parsed.scheme == "http"
            and not _is_loopback_host(parsed.hostname)
            and not allow_insecure_http
        ):
            raise ValueError(
                f"Backend {instance!r}/{backend!r} must use HTTPS for non-loopback Hindsight URLs "
                "or explicitly set allow_insecure_http=true"
            )

        headers = settings.get("headers")
        if headers is not None:
            if not isinstance(headers, dict) or any(
                not isinstance(key, str) or not isinstance(value, str)
                for key, value in headers.items()
            ):
                raise ValueError(f"Backend {instance!r}/{backend!r} headers must be a string-to-string table")

        timeout_seconds = settings.get("timeout_seconds")
        if timeout_seconds is not None and (
            isinstance(timeout_seconds, bool)
            or not isinstance(timeout_seconds, (int, float))
            or not math.isfinite(timeout_seconds)
            or not 1 <= timeout_seconds <= MAX_FORWARD_TIMEOUT_S
        ):
            raise ValueError(
                f"Backend {instance!r}/{backend!r} timeout_seconds must be between 1 and "
                f"{MAX_FORWARD_TIMEOUT_S:g}"
            )

        spec = {"kind": "http", "url": endpoint}
        if backend == "serena":
            spec["workspace_routing"] = workspace_routing
        if backend == "hindsight":
            spec["allow_insecure_http"] = allow_insecure_http
        if backend == "hindsight":
            scope_tags = settings.get("scope_tags", [])
            if isinstance(scope_tags, str):
                scope_tags = [scope_tags]
            if not isinstance(scope_tags, list) or any(not isinstance(tag, str) or not tag.strip() for tag in scope_tags):
                raise ValueError(f"Backend {instance!r}/{backend!r} scope_tags must be a string array")
            allow_unscoped = settings.get("allow_unscoped", False)
            if not isinstance(allow_unscoped, bool):
                raise ValueError(f"Backend {instance!r}/{backend!r} allow_unscoped must be a boolean")
            mental_model_ids = settings.get("mental_model_ids", [])
            if isinstance(mental_model_ids, str):
                mental_model_ids = [mental_model_ids]
            if not isinstance(mental_model_ids, list) or any(
                not isinstance(model_id, str) or not model_id.strip() for model_id in mental_model_ids
            ):
                raise ValueError(f"Backend {instance!r}/{backend!r} mental_model_ids must be a string array")
            if not scope_tags and not allow_unscoped:
                raise ValueError(
                    f"Backend {instance!r}/{backend!r} requires scope_tags or explicit allow_unscoped=true"
                )
            spec.update({
                "scope_tags": [tag.strip() for tag in scope_tags],
                "allow_unscoped": allow_unscoped,
                "mental_model_ids": [model_id.strip() for model_id in mental_model_ids],
            })
        if headers:
            spec["headers"] = dict(headers)
        if timeout_seconds is not None:
            spec["timeout_seconds"] = float(timeout_seconds)
        if kind == "shadow_http":
            shadow_endpoint = settings.get("shadow_url")
            if not isinstance(shadow_endpoint, str) or not shadow_endpoint:
                raise ValueError(f"Backend {instance!r}/{backend!r} requires a non-empty shadow_url")
            shadow_parsed = urlparse(shadow_endpoint)
            if shadow_parsed.scheme not in {"http", "https"} or not shadow_parsed.netloc:
                raise ValueError(
                    f"Backend {instance!r}/{backend!r} shadow_url must be an HTTP(S) URL: {shadow_endpoint!r}"
                )
            if shadow_parsed.username is not None or shadow_parsed.password is not None:
                raise ValueError(f"Backend {instance!r}/{backend!r} shadow_url must not contain credentials")
            shadow_timeout = settings.get("shadow_timeout_seconds", 60.0)
            if (
                isinstance(shadow_timeout, bool)
                or not isinstance(shadow_timeout, (int, float))
                or not math.isfinite(shadow_timeout)
                or not 1 <= shadow_timeout <= MAX_FORWARD_TIMEOUT_S
            ):
                raise ValueError(
                    f"Backend {instance!r}/{backend!r} shadow_timeout_seconds must be between 1 and "
                    f"{MAX_FORWARD_TIMEOUT_S:g}"
                )
            shadow_log = settings.get("shadow_log")
            if not isinstance(shadow_log, str) or not shadow_log.strip():
                raise ValueError(f"Backend {instance!r}/{backend!r} requires a non-empty shadow_log")
            source_roots = settings.get("source_roots", {})
            if not isinstance(source_roots, dict) or any(
                not isinstance(key, str) or not key or not isinstance(value, str) or not value.strip()
                for key, value in source_roots.items()
            ):
                raise ValueError(
                    f"Backend {instance!r}/{backend!r} source_roots must be a string-to-string table"
                )
            allowed_roots = settings.get("allowed_roots", list(source_roots.values()))
            if not isinstance(allowed_roots, list) or any(
                not isinstance(root, str) or not root.strip() or not pathlib.Path(root).expanduser().is_absolute()
                for root in allowed_roots
            ):
                raise ValueError(
                    f"Backend {instance!r}/{backend!r} allowed_roots must be an array of absolute paths"
                )
            if not allowed_roots:
                raise ValueError(
                    f"Backend {instance!r}/{backend!r} requires allowed_roots or source_roots for zvec isolation"
                )
            shared_key = settings.get("shared_key")
            if shared_key is not None and (not isinstance(shared_key, str) or not shared_key):
                raise ValueError(f"Backend {instance!r}/{backend!r} shared_key must be a non-empty string")
            spec.update({
                "kind": "shadow_http",
                "shadow_url": shadow_endpoint,
                "shadow_timeout_seconds": float(shadow_timeout),
                "shadow_log": shadow_log,
                "source_roots": dict(source_roots),
                "allowed_roots": list(allowed_roots),
            })
            if shared_key is not None:
                spec["shared_key"] = shared_key
        return spec

    command = settings.get("command")
    if not isinstance(command, str) or not command:
        raise ValueError(f"Backend {instance!r}/{backend!r} requires a non-empty command")

    args = settings.get("args", [])
    if not isinstance(args, list) or any(not isinstance(arg, str) for arg in args):
        raise ValueError(f"Backend {instance!r}/{backend!r} args must be a string array")

    env = settings.get("env")
    if env is not None:
        if not isinstance(env, dict) or any(
            not isinstance(key, str) or not isinstance(value, str)
            for key, value in env.items()
        ):
            raise ValueError(f"Backend {instance!r}/{backend!r} env must be a string-to-string table")

    shared_key = settings.get("shared_key")
    if shared_key is not None and (not isinstance(shared_key, str) or not shared_key):
        raise ValueError(f"Backend {instance!r}/{backend!r} shared_key must be a non-empty string")

    spec = {"kind": "stdio", "command": command, "args": list(args), "env": dict(env) if env else None}
    if backend == "serena":
        spec["workspace_routing"] = workspace_routing
    if shared_key is not None:
        spec["shared_key"] = shared_key
    return spec


def load_instance_registry(path: str | pathlib.Path) -> dict[str, dict[str, dict]]:
    """Load a deployment-local gateway registry from a TOML file.

    The original ``endpoint`` form remains valid as a compatibility shim for
    a host adapter. New configs use ``backends`` to aggregate multiple HTTP or
    stdio MCP servers directly inside this gateway process.

    Example::

        [instances.kubernaut.backends.docs]
        kind = "http"
        url = "http://host.containers.internal:8888/mcp/kubernaut-docs/"

        [instances.kubernaut.backends.serena]
        kind = "http"
        url = "http://host.containers.internal:8893/mcp/kubernaut"
    """
    import tomllib

    config_path = pathlib.Path(path)
    try:
        with config_path.open("rb") as config_file:
            document = tomllib.load(config_file)
    except OSError as exc:
        raise ValueError(f"Cannot read instance config {config_path}: {exc}") from exc
    except tomllib.TOMLDecodeError as exc:
        raise ValueError(f"Invalid instance config {config_path}: {exc}") from exc

    instances = document.get("instances")
    if not isinstance(instances, dict) or not instances:
        raise ValueError("Instance config must contain a non-empty [instances] table")

    registry: dict[str, dict[str, dict]] = {}
    for name, settings in instances.items():
        if not isinstance(name, str) or not name or "/" in name or name in {".", ".."}:
            raise ValueError(f"Invalid instance route: {name!r}")
        if not isinstance(settings, dict):
            raise ValueError(f"Instance {name!r} must be a TOML table")

        endpoint = settings.get("endpoint")
        backend_settings = settings.get("backends")
        if endpoint is not None and backend_settings is not None:
            raise ValueError(f"Instance {name!r} cannot define both endpoint and backends")

        if endpoint is not None:
            host_settings = {"kind": "http", "url": endpoint}
            if "timeout_seconds" in settings:
                host_settings["timeout_seconds"] = settings["timeout_seconds"]
            registry[name] = {"host": _parse_runtime_backend(name, "host", host_settings)}
            continue

        if not isinstance(backend_settings, dict) or not backend_settings:
            raise ValueError(f"Instance {name!r} requires a non-empty backends table")

        registry[name] = {}
        for backend, backend_config in backend_settings.items():
            if not isinstance(backend, str) or not backend or "/" in backend:
                raise ValueError(f"Invalid backend key for instance {name!r}: {backend!r}")
            registry[name][backend] = _parse_runtime_backend(name, backend, backend_config)

    return registry


def default_native_config_path() -> pathlib.Path:
    """Return the deployment-local native gateway registry path."""
    return DEFAULT_NATIVE_CONFIG.expanduser()


def build_backend_adapters(registry: dict[str, dict[str, dict]]) -> dict[str, dict[str, BackendAdapter]]:
    """Instantiate real adapters from registry specs (still no I/O -- both
    adapter types connect lazily on first use). Stdio specs carrying the
    same `shared_key` (the family-wide cocoindex-code search binaries,
    which are stateless w.r.t. which repo mount is asking) collapse to one
    shared `StdioSubprocessAdapter` instance instead of one per project --
    unlike serena, which is bound to one repo's filesystem via `--project`
    and can never be shared."""
    shared_stdio_cache: dict[str, StdioSubprocessAdapter] = {}
    shared_shadow_cache: dict[str, ZvecShadowRelayAdapter] = {}
    adapters: dict[str, dict[str, BackendAdapter]] = {}

    for project, specs in registry.items():
        adapters[project] = {}
        for backend_key, spec in specs.items():
            workspace_routing = spec.get("workspace_routing", backend_key == "serena")
            if not isinstance(workspace_routing, bool):
                raise ValueError(
                    f"Backend {project!r}/{backend_key!r} workspace_routing must be a boolean"
                )
            if backend_key == "serena" and workspace_routing and spec.get("kind") != "http":
                raise ValueError(
                    f"Backend {project!r}/{backend_key!r} workspace_routing=true requires an HTTP Serena "
                    "multiplex endpoint"
                )
            if spec["kind"] == "shadow_http":
                shared_key = spec.get("shared_key")
                source_roots = {
                    repo: pathlib.Path(root).expanduser().resolve()
                    for repo, root in spec.get("source_roots", {}).items()
                }
                allowed_roots = frozenset(
                    pathlib.Path(root).expanduser().resolve()
                    for root in spec.get("allowed_roots", list(source_roots.values()))
                )
                if shared_key is not None and shared_key in shared_shadow_cache:
                    shared_shadow_cache[shared_key].add_allowed_roots(allowed_roots)
                    adapters[project][backend_key] = shared_shadow_cache[shared_key]
                    continue
                primary = HttpRelayAdapter(
                    spec["url"], spec.get("headers"), spec.get("timeout_seconds", FORWARD_TIMEOUT_S)
                )
                shadow = HttpRelayAdapter(
                    spec["shadow_url"], timeout_seconds=spec["shadow_timeout_seconds"]
                )
                adapter = ZvecShadowRelayAdapter(
                    primary,
                    shadow,
                    log_path=pathlib.Path(spec["shadow_log"]),
                    shadow_timeout_seconds=spec["shadow_timeout_seconds"],
                    source_roots=source_roots,
                    allowed_roots=allowed_roots,
                )
                if shared_key is not None:
                    shared_shadow_cache[shared_key] = adapter
                adapters[project][backend_key] = adapter
                continue
            if spec["kind"] == "http":
                adapter: BackendAdapter = HttpRelayAdapter(
                    spec["url"], spec.get("headers"), spec.get("timeout_seconds", FORWARD_TIMEOUT_S)
                )
                if backend_key == "hindsight":
                    adapter = ScopedHindsightAdapter(
                        adapter,
                        scope_tags=tuple(spec.get("scope_tags", [])),
                        allow_unscoped=spec.get("allow_unscoped", False),
                        mental_model_ids=tuple(spec.get("mental_model_ids", [])),
                    )
                adapters[project][backend_key] = adapter
                continue

            shared_key = spec.get("shared_key")
            if shared_key is not None:
                if shared_key not in shared_stdio_cache:
                    shared_stdio_cache[shared_key] = StdioSubprocessAdapter(spec["command"], spec["args"], spec["env"])
                adapters[project][backend_key] = shared_stdio_cache[shared_key]
            else:
                adapters[project][backend_key] = StdioSubprocessAdapter(spec["command"], spec["args"], spec["env"])

        # Hindsight does not expose a content-write tool for pinned mental
        # models. Add a gateway-owned replacement tool beside each writable
        # docs/issues bank without changing the underlying adapter type.
        for bank_key in ("docs", "issues"):
            hindsight_adapter = adapters[project].get(bank_key)
            if hindsight_adapter is not None:
                adapters[project][f"{bank_key}_manual"] = ManualMentalModelAdapter(hindsight_adapter)

    return adapters


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", default=DEFAULT_HOST)
    parser.add_argument("--port", type=int, default=DEFAULT_PORT)
    parser.add_argument(
        "--config",
        type=pathlib.Path,
        default=None,
        help="TOML instance config; defaults to ~/.engram/runtime/native-instances.toml",
    )
    args = parser.parse_args()

    registry = load_instance_registry(args.config or default_native_config_path())
    projects = build_backend_adapters(registry)
    log.info("starting on %s:%d, %d projects: %s", args.host, args.port, len(projects), sorted(projects))
    app = build_app(projects)

    import uvicorn

    uvicorn.run(app, host=args.host, port=args.port, log_level="info")


if __name__ == "__main__":
    main()
