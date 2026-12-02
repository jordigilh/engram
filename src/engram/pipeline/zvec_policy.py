"""Pure, fail-closed policy helpers for managed zvec workspace reads.

This module is intentionally independent from MCP transport code. The policy
surface is small enough to test thoroughly: every managed tool gets the same
freshness barrier, workspace roots are exact real paths, and comparison logs
keep query evidence while never persisting source/response bodies or
credential-shaped query values.
"""
from __future__ import annotations

import os
import pathlib
import re
import subprocess
from datetime import datetime
from typing import Any

from engram.pipeline.log_rotation import (
    DEFAULT_RETENTION_POLICY,
    RetentionPolicy,
    append_jsonl,
    utcnow,
)


ZVEC_WORKSPACE_READ_TOOLS = frozenset(
    {
        "zvec_grep_search",
        "zvec_search_code",
        "zvec_grep_rg",
        "search_for_pattern",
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
    }
)

# Query text is usage evidence, not a credential: keep it so query-mix
# decisions work on the full sample. Source/response bodies stay redacted.
_SHADOW_REDACTED_KEYS = frozenset(
    {"content", "data", "response", "source", "snippet", "text", "vector"}
)
_SHADOW_QUERY_KEYS = frozenset({"query", "queries", "fts"})
SHADOW_SCHEMA_VERSION = "zvec-cocoindex-shadow.v2"
SHADOW_REDACTION_POLICY = "query-clear-response-redacted-v2"
_SECRET_REDACTION = "[redacted-secret]"
# Only credential-shaped substrings are masked. A bare word such as "token"
# in "token budget" remains query text, while an assigned value does not.
_CREDENTIAL_KEY = (
    r"(?:[A-Za-z0-9]+[_-])*(?:api[_-]?key|access[_-]?token|"
    r"secret(?:[_-][A-Za-z0-9]+)*|password|passwd|pwd)"
    # Camel-case keys are matched case-sensitively so a benign word such as
    # "monkey" cannot be mistaken for a credential key.
    r"|[a-z0-9]+(?:(?-i:Password|Passwd|Pwd|Secret|Token|Key|ApiKey|AccessToken"
    r"|PASSWORD|PASSWD|PWD|SECRET|TOKEN|KEY|APIKEY|ACCESSTOKEN))"
)
_QUOTED_ASSIGNMENT = (
    r"(?i)(?<![A-Za-z0-9])("
    + _CREDENTIAL_KEY
    + r")(\s*[\"']?\s*[:=]\s*)([\"'])((?:\\[\s\S]|[^\\])*?)\3(?=[\s,;:})\]]|$)"
)
_SECRET_PATTERNS: tuple[tuple[re.Pattern[str], str], ...] = (
    (
        re.compile(r"(?i)\b(bearer)\s+[\"']?[A-Za-z0-9._~+/=-]{8,}[\"']?"),
        rf"\1 {_SECRET_REDACTION}",
    ),
    (re.compile(r"\bsk-[A-Za-z0-9_-]{16,}\b"), _SECRET_REDACTION),
    (re.compile(r"\bgh[pousr]_[A-Za-z0-9]{20,}\b"), _SECRET_REDACTION),
    (re.compile(r"\bgithub_pat_[A-Za-z0-9_]{20,}\b"), _SECRET_REDACTION),
    (re.compile(r"\bAKIA[0-9A-Z]{16}\b"), _SECRET_REDACTION),
    (re.compile(_QUOTED_ASSIGNMENT), rf"\1\2\3{_SECRET_REDACTION}\3"),
    (
        re.compile(
            r"(?i)(?<![A-Za-z0-9])("
            + _CREDENTIAL_KEY
            + r")(\s*[\"']?\s*[:=]\s*[\"']?)([^\s,;\"']{4,})"
        ),
        rf"\1\2{_SECRET_REDACTION}",
    ),
    (
        # Bare "token" is benign prose ("token budget") unless its value has
        # a digit or is long enough to look like an actual credential.
        re.compile(
            r"(?i)(?<![A-Za-z0-9])(token)(\s*[\"']?\s*[:=]\s*[\"']?)"
            r"(?=(?:[^\s,;\"']*\d|[^\s,;\"']{20,}))([^\s,;\"']{4,})"
        ),
        rf"\1\2{_SECRET_REDACTION}",
    ),
    (
        re.compile(r"(?i)\b(authorization\s*:\s*(?:basic|digest)\s+)\S+"),
        rf"\1{_SECRET_REDACTION}",
    ),
    (
        re.compile(r"(?i)(\b[a-z][a-z0-9+.-]*://)[^/\s:@]+:[^/\s@]+@"),
        rf"\1{_SECRET_REDACTION}@",
    ),
)
_GIT_REPOSITORY_ENVIRONMENT = frozenset(
    {
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    }
)


ZVEC_FRESHNESS_TOOLS = ZVEC_WORKSPACE_READ_TOOLS - {"zvec_grep_rg"}


def managed_zvec_arguments(tool: str, arguments: dict) -> dict:
    """Require every managed *search* read to wait for a fresh index.

    Graph/rg tools do not accept freshness controls, so they pass through.
    """
    if tool not in ZVEC_FRESHNESS_TOOLS:
        return arguments
    return {
        **arguments,
        "autoUpdate": True,
        "freshness": "wait_for_fresh",
    }


def _scrub_secrets(value: Any) -> Any:
    """Mask credential-shaped substrings while preserving query text."""
    if isinstance(value, str):
        scrubbed = value
        for pattern, replacement in _SECRET_PATTERNS:
            scrubbed = pattern.sub(replacement, scrubbed)
        return scrubbed
    if isinstance(value, dict):
        return {str(item_key): _scrub_secrets(item) for item_key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [_scrub_secrets(item) for item in value]
    return value


def redact_shadow_value(value: Any, key: str | None = None) -> Any:
    """Keep query evidence in clear and redact results/secrets."""
    if key in _SHADOW_QUERY_KEYS:
        return _scrub_secrets(value)
    if key in _SHADOW_REDACTED_KEYS:
        if isinstance(value, str):
            return {"redacted": True, "chars": len(value)}
        if isinstance(value, (list, tuple, dict)):
            return {"redacted": True, "items": len(value)}
        return {"redacted": True}
    if isinstance(value, dict):
        return {str(item_key): redact_shadow_value(item, str(item_key)) for item_key, item in value.items()}
    if isinstance(value, list):
        return [redact_shadow_value(item) for item in value]
    if isinstance(value, tuple):
        return [redact_shadow_value(item) for item in value]
    return value


def append_shadow_jsonl(
    path: pathlib.Path,
    entry: dict[str, Any],
    *,
    policy: RetentionPolicy = DEFAULT_RETENTION_POLICY,
    now: datetime | None = None,
) -> None:
    """Append a bounded, redacted comparison record with private modes."""
    safe_entry = redact_shadow_value(entry)
    safe_entry.setdefault("schema_version", SHADOW_SCHEMA_VERSION)
    safe_entry["redaction"] = SHADOW_REDACTION_POLICY
    append_jsonl(path, safe_entry, policy=policy, now=now or utcnow())


def git_workspace_identity(root: pathlib.Path) -> tuple[pathlib.Path, pathlib.Path] | None:
    """Return a Git worktree's top-level and shared Git directory.

    ``git-common-dir`` is shared by a main checkout and all of its linked
    worktrees. Requiring the requested path to be Git's top-level directory
    keeps a request for an arbitrary subdirectory from inheriting the
    checkout's authorization; registration is checked separately by
    ``_registered_git_worktrees``.
    """
    try:
        result = subprocess.run(
            ["git", "-C", str(root), "rev-parse", "--show-toplevel", "--git-common-dir"],
            capture_output=True,
            text=True,
            check=False,
            timeout=2,
            env={key: value for key, value in os.environ.items() if key not in _GIT_REPOSITORY_ENVIRONMENT},
        )
    except (OSError, subprocess.SubprocessError):
        return None
    if result.returncode != 0:
        return None
    lines = [line.strip() for line in result.stdout.splitlines() if line.strip()]
    if len(lines) < 2:
        return None
    try:
        top_level = pathlib.Path(lines[0]).expanduser()
        if not top_level.is_absolute():
            top_level = root / top_level
        top_level = top_level.resolve(strict=True)
        common_dir = pathlib.Path(lines[1]).expanduser()
        if not common_dir.is_absolute():
            common_dir = top_level / common_dir
        common_dir = common_dir.resolve(strict=True)
    except OSError:
        return None
    if not top_level.is_dir() or not common_dir.is_dir():
        return None
    return top_level, common_dir


def _registered_git_worktrees(root: pathlib.Path) -> frozenset[pathlib.Path]:
    """Return existing worktree paths registered by the configured checkout."""
    try:
        result = subprocess.run(
            ["git", "-C", str(root), "worktree", "list", "--porcelain"],
            capture_output=True,
            text=True,
            check=False,
            timeout=2,
            env={key: value for key, value in os.environ.items() if key not in _GIT_REPOSITORY_ENVIRONMENT},
        )
    except (OSError, subprocess.SubprocessError):
        return frozenset()
    if result.returncode != 0:
        return frozenset()
    paths: set[pathlib.Path] = set()
    for line in result.stdout.splitlines():
        if not line.startswith("worktree "):
            continue
        try:
            worktree = pathlib.Path(line.removeprefix("worktree ")).expanduser().resolve(strict=True)
        except OSError:
            continue
        if worktree.is_dir():
            paths.add(worktree)
    return frozenset(paths)


def is_git_worktree_of(root: pathlib.Path, allowed_root: pathlib.Path) -> bool:
    """Return whether ``root`` is a registered top-level worktree of ``allowed_root``."""
    requested_identity = git_workspace_identity(root)
    allowed_identity = git_workspace_identity(allowed_root)
    if requested_identity is None or allowed_identity is None:
        return False
    requested_top, requested_common = requested_identity
    allowed_top, allowed_common = allowed_identity
    return (
        requested_top == root
        and allowed_top == allowed_root
        and requested_common == allowed_common
        and root in _registered_git_worktrees(allowed_root)
    )


def authorized_zvec_root(raw_root: Any, allowed_roots: frozenset[pathlib.Path]) -> pathlib.Path | None:
    """Return an exact allowlisted path or a linked worktree of one."""
    if not isinstance(raw_root, str) or not raw_root.strip() or not allowed_roots:
        return None
    try:
        requested = pathlib.Path(raw_root).expanduser().resolve(strict=True)
    except OSError:
        return None
    resolved_allowed: list[pathlib.Path] = []
    for allowed in allowed_roots:
        try:
            allowed_real = allowed.resolve(strict=True)
            if requested == allowed_real:
                return requested
            resolved_allowed.append(allowed_real)
        except OSError:
            continue
    if any(is_git_worktree_of(requested, allowed) for allowed in resolved_allowed):
        return requested
    return None
