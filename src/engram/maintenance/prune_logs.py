#!/usr/bin/env python3
"""Plan and apply the one-time log cleanup required by issue #279.

The command is read-only by default: it prints the exact deletion/truncation
list so a reviewer can approve it. ``--apply`` performs only those actions.
No file is modified until the plan has been rendered and the caller repeats
the command with ``--apply``.

Retention rules match ``engram.pipeline.log_rotation``: per family, 30 days
or 300 MiB, whichever binds first. Whole files are deleted oldest-first; a
single oversized active file is rewritten to its newest whole-line tail, and
that action is marked as requiring its writer to be stopped or restarted.

Usage:
    python -m engram.maintenance.prune_logs --dry-run
    python -m engram.maintenance.prune_logs --apply --json
"""
from __future__ import annotations

import argparse
import contextlib
import fnmatch
import json
import os
import pathlib
import re
import sys
import tempfile
from dataclasses import asdict, dataclass
from datetime import datetime, timezone

from engram.pipeline.log_rotation import (
    DEFAULT_MAX_FAMILY_BYTES,
    DEFAULT_RETENTION_DAYS,
    RetentionPolicy,
    utcnow,
)

_ARCHIVE_SUFFIX = re.compile(r"^(.*)\.(\d{8}T\d{6}Z)(?:-\d+)?$")
# Deliberately log-shaped: state files, caches and .bak copies in the same
# directory are not audit logs and must not be swept up by a cleanup run.
DEFAULT_INCLUDE_GLOBS = (
    "gateway-calls.jsonl",
    "gateway-calls.jsonl.????????T??????Z*",
    "zvec-cocoindex-shadow.jsonl",
    "zvec-cocoindex-shadow.jsonl.????????T??????Z*",
    "opencode-nudges.jsonl",
    "opencode-nudges.jsonl.????????T??????Z*",
    "effectiveness-report.jsonl",
    "effectiveness-report.jsonl.????????T??????Z*",
)
SERVICE_INCLUDE_GLOBS = ("*.log", "*.log.????????T??????Z*")
# Functional queues/state can share the log directory and must survive a
# cleanup even if an operator widens --include.
DEFAULT_EXCLUDE_GLOBS = (
    "contradictions-pending.jsonl",
    "contradictions-auto-resolved.jsonl",
    "fallback-retained.jsonl",
    "recall-signals.jsonl",
    "correction-cache.json",
    "*.bak*",
)


@dataclass(frozen=True)
class PruneAction:
    path: str
    family: str
    action: str  # "delete" | "truncate"
    size: int
    reason: str
    requires_writer_restart: bool = False

    def to_dict(self) -> dict:
        return asdict(self)


def _is_regular_file(path: pathlib.Path) -> bool:
    try:
        return path.is_file() and not path.is_symlink()
    except OSError:
        return False


def _family_key(path: pathlib.Path) -> pathlib.Path:
    """Strip our rotation suffix so an archive stays with its active file."""
    match = _ARCHIVE_SUFFIX.match(path.name)
    if match:
        return path.with_name(match.group(1))
    return path


def _archive_timestamp(path: pathlib.Path) -> datetime | None:
    match = _ARCHIVE_SUFFIX.match(path.name)
    if match:
        try:
            return datetime.strptime(match.group(2), "%Y%m%dT%H%M%SZ").replace(tzinfo=timezone.utc)
        except ValueError:
            return None
    return None


def _file_timestamp(path: pathlib.Path) -> datetime:
    parsed = _archive_timestamp(path)
    if parsed is not None:
        return parsed
    try:
        return datetime.fromtimestamp(path.stat().st_mtime, tz=timezone.utc)
    except OSError:
        return datetime.min.replace(tzinfo=timezone.utc)


def _family_members(path: pathlib.Path, candidates: list[pathlib.Path]) -> list[pathlib.Path]:
    key = _family_key(path)
    return [item for item in candidates if _family_key(item) == key]


def _truncate_to_tail(path: pathlib.Path, keep_bytes: int) -> None:
    """Keep the newest whole-line tail in place via an atomic replace."""
    size = path.stat().st_size
    if size <= keep_bytes:
        return
    start = size - keep_bytes
    at_boundary = start == 0
    with path.open("rb") as stream:
        if not at_boundary:
            stream.seek(start - 1)
            at_boundary = stream.read(1) == b"\n"
        stream.seek(start)
        tail = stream.read()
    if not at_boundary:
        newline = tail.find(b"\n")
        tail = tail[newline + 1:] if newline >= 0 else b""
    descriptor, temporary_name = tempfile.mkstemp(
        prefix=f".{path.name}.prune-", suffix=".tmp", dir=path.parent
    )
    temporary = pathlib.Path(temporary_name)
    try:
        with os.fdopen(descriptor, "wb") as stream:
            descriptor = -1
            view = memoryview(tail)
            while view:
                written = stream.write(view)
                if not written:  # pragma: no cover - file writes raise instead
                    raise OSError("short write while truncating log tail")
                view = view[written:]
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
    finally:
        if descriptor >= 0:
            os.close(descriptor)
        with contextlib.suppress(OSError):
            temporary.unlink()


def _matches_includes(path: pathlib.Path, includes: tuple[str, ...]) -> bool:
    return any(fnmatch.fnmatch(path.name, pattern) for pattern in includes)


def _matches_excludes(path: pathlib.Path, excludes: tuple[str, ...]) -> bool:
    return any(fnmatch.fnmatch(path.name, pattern) for pattern in excludes)


def _safe_size(path: pathlib.Path) -> int:
    try:
        return path.stat().st_size
    except OSError:
        return 0


def build_plan(
    log_dir: pathlib.Path,
    *,
    policy: RetentionPolicy = RetentionPolicy(),
    now: datetime | None = None,
    includes: tuple[str, ...] = DEFAULT_INCLUDE_GLOBS,
    excludes: tuple[str, ...] = DEFAULT_EXCLUDE_GLOBS,
) -> list[PruneAction]:
    """Return a deterministic, reviewable cleanup list for ``log_dir``."""
    moment = now or utcnow()
    if moment.tzinfo is None:
        moment = moment.replace(tzinfo=timezone.utc)
    cutoff = moment - policy.retention
    log_dir = log_dir.expanduser().resolve()
    try:
        candidates = sorted(
            (
                item
                for item in log_dir.iterdir()
                if _is_regular_file(item)
                and _matches_includes(item, includes)
                and not _matches_excludes(item, excludes)
            ),
            key=lambda item: item.name,
        )
    except OSError:
        return []

    actions: list[PruneAction] = []
    seen_families: set[pathlib.Path] = set()
    for candidate in candidates:
        family = _family_key(candidate)
        if family in seen_families:
            continue
        seen_families.add(family)
        members = _family_members(candidate, candidates)
        remaining: list[pathlib.Path] = []
        for member in members:
            if _file_timestamp(member) < cutoff:
                actions.append(PruneAction(
                    path=str(member),
                    family=str(family),
                    action="delete",
                    size=_safe_size(member),
                    reason=f"older than {policy.retention_days} days",
                ))
            else:
                remaining.append(member)

        total = sum(_safe_size(item) for item in remaining)
        while total > policy.max_family_bytes and remaining:
            oldest = min(remaining, key=lambda item: (_file_timestamp(item), item.name))
            size = _safe_size(oldest)
            if len(remaining) == 1:
                actions.append(PruneAction(
                    path=str(oldest),
                    family=str(family),
                    action="truncate",
                    size=size,
                    reason=f"family exceeds {policy.max_family_bytes} bytes",
                    requires_writer_restart=True,
                ))
                remaining = []
                total = 0
            else:
                actions.append(PruneAction(
                    path=str(oldest),
                    family=str(family),
                    action="delete",
                    size=size,
                    reason=f"family exceeds {policy.max_family_bytes} bytes",
                ))
                remaining.remove(oldest)
                total -= size
    return sorted(
        actions,
        key=lambda item: (
            item.family,
            _file_timestamp(pathlib.Path(item.path)),
            pathlib.Path(item.path).name,
        ),
    )


def apply_plan(actions: list[PruneAction], *, policy: RetentionPolicy = RetentionPolicy()) -> int:
    """Execute a previously rendered plan; return completed action count.

    Missing files are treated as already-completed (a concurrent cleanup won
    them). Any other OSError is reported and makes the CLI exit nonzero
    instead of claiming every planned action succeeded.
    """
    completed = 0
    failures: list[str] = []
    for action in actions:
        path = pathlib.Path(action.path)
        if not _is_regular_file(path):
            continue
        try:
            if action.action == "delete":
                path.unlink()
            elif action.action == "truncate":
                _truncate_to_tail(path, policy.max_family_bytes)
            else:  # pragma: no cover - guarded by build_plan
                raise ValueError(f"unknown prune action {action.action!r}")
            completed += 1
        except FileNotFoundError:
            continue
        except OSError as exc:
            failures.append(f"{action.action} {action.path}: {exc}")
    if failures:
        raise OSError("; ".join(failures))
    return completed


def _reclaimed_bytes(action: PruneAction, policy: RetentionPolicy) -> int:
    if action.action == "truncate":
        return max(0, action.size - policy.max_family_bytes)
    return action.size


def _format_human(
    actions: list[PruneAction], policy: RetentionPolicy, *, applied: bool = False
) -> str:
    if not actions:
        return f"No cleanup needed under {policy.max_family_bytes} bytes / {policy.retention_days} days."
    lines = [
        f"Log cleanup plan: {policy.max_family_bytes} bytes / {policy.retention_days} days per family",
        "",
        f"{'ACTION':8} {'BYTES':>12}  FAMILY / PATH",
    ]
    reclaimed = 0
    for action in actions:
        line_count = " (needs writer restart)" if action.requires_writer_restart else ""
        lines.append(
            f"{action.action.upper():8} {action.size:>12}  {action.family}\n"
            f"         {action.reason}{line_count}\n"
            f"         {action.path}"
        )
        reclaimed += _reclaimed_bytes(action, policy)
    lines.append("")
    lines.append(f"Reclaimable: {reclaimed} bytes across {len(actions)} action(s)")
    if not applied:
        lines.append("Nothing was changed. Re-run with --apply to execute this plan.")
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Plan or apply bounded log cleanup")
    parser.add_argument(
        "--log-dir",
        default=str(pathlib.Path.home() / ".engram" / "logs"),
        help="directory to clean (default: ~/.engram/logs)",
    )
    parser.add_argument(
        "--max-bytes",
        type=int,
        default=DEFAULT_MAX_FAMILY_BYTES,
        help=f"per-family byte cap (default: {DEFAULT_MAX_FAMILY_BYTES})",
    )
    parser.add_argument(
        "--retention-days",
        type=int,
        default=DEFAULT_RETENTION_DAYS,
        help=f"per-family age cap in days (default: {DEFAULT_RETENTION_DAYS})",
    )
    parser.add_argument(
        "--include",
        action="append",
        default=None,
        help="log filename glob to consider (repeatable; default: "
        + ", ".join(DEFAULT_INCLUDE_GLOBS)
        + ")",
    )
    parser.add_argument(
        "--exclude",
        action="append",
        default=None,
        help="filename glob never to touch (repeatable; default: "
        + ", ".join(DEFAULT_EXCLUDE_GLOBS)
        + ")",
    )
    parser.add_argument(
        "--include-service-logs",
        action="store_true",
        help="also consider *.log service logs (opt-in one-time cleanup scope)",
    )
    parser.add_argument("--json", action="store_true", help="emit the plan as JSON")
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="render the plan without changing anything (the default)",
    )
    parser.add_argument(
        "--apply",
        action="store_true",
        help="execute the rendered plan (default is dry-run)",
    )
    args = parser.parse_args(argv)
    if args.apply and args.dry_run:
        parser.error("--apply and --dry-run are mutually exclusive")
    policy = RetentionPolicy(max_family_bytes=args.max_bytes, retention_days=args.retention_days)
    base_includes = DEFAULT_INCLUDE_GLOBS + (
        SERVICE_INCLUDE_GLOBS if args.include_service_logs else ()
    )
    includes = tuple(args.include) if args.include else base_includes
    # Hard exclusions are additive: an operator-supplied exclude narrows
    # scope but can never re-enable deletion of functional state files.
    excludes = DEFAULT_EXCLUDE_GLOBS + tuple(args.exclude or ())
    actions = build_plan(
        pathlib.Path(args.log_dir), policy=policy, includes=includes, excludes=excludes
    )
    if args.json:
        print(json.dumps([action.to_dict() for action in actions], indent=2))
    else:
        print(_format_human(actions, policy, applied=args.apply))
    if args.apply:
        try:
            completed = apply_plan(actions, policy=policy)
        except OSError as exc:
            print(f"Cleanup failed: {exc}", file=sys.stderr)
            return 1
        print(f"Applied {completed} action(s).", file=sys.stderr)
    return 0


if __name__ == "__main__":  # pragma: no cover
    raise SystemExit(main())
