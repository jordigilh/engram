"""Bounded, whole-line JSONL log rotation.

Every gateway-owned JSONL log family is capped by two independent limits,
whichever binds first:

* ``max_family_bytes`` -- the active file plus its rotated archives.
* ``retention_days`` -- wall-clock age of a whole archive (or of an idle
  active file).

Rotation happens only between records. An archive is a complete prefix of
the JSONL stream and never ends in a partial line, because the writer holds
an exclusive advisory lock for the read-decide-append-rotate sequence and
rotates by renaming the active file after a full line has been written.

The limits are per *family*: one active file named ``base`` and its
``base.<YYYYMMDDTHHMMSSZ>[-N]`` archives. ``now`` is always injectable so
retention tests never depend on the wall clock.
"""
from __future__ import annotations

import contextlib
import errno
import json
import os
import pathlib
import re
import stat
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone

try:  # pragma: no cover - exercised on POSIX only by design
    import fcntl
except ImportError:  # pragma: no cover - Windows fallback
    fcntl = None  # type: ignore[assignment]


DEFAULT_MAX_FAMILY_BYTES = 300 * 1024 * 1024
DEFAULT_RETENTION_DAYS = 30
ARCHIVE_TIMESTAMP_FORMAT = "%Y%m%dT%H%M%SZ"

_ARCHIVE_SUFFIX = re.compile(r"^(\d{8}T\d{6}Z)(?:-(\d+))?$")


@dataclass(frozen=True)
class RetentionPolicy:
    """Hard bounds for one JSONL log family."""

    max_family_bytes: int = DEFAULT_MAX_FAMILY_BYTES
    retention_days: int = DEFAULT_RETENTION_DAYS

    def __post_init__(self) -> None:
        if self.max_family_bytes < 1:
            raise ValueError("max_family_bytes must be positive")
        if self.retention_days < 1:
            raise ValueError("retention_days must be positive")

    @property
    def retention(self) -> timedelta:
        return timedelta(days=self.retention_days)


DEFAULT_RETENTION_POLICY = RetentionPolicy()


def utcnow() -> datetime:
    """Return an aware UTC clock; tests replace this or pass ``now``."""
    return datetime.now(timezone.utc)


def _as_utc(now: datetime) -> datetime:
    if now.tzinfo is None:
        return now.replace(tzinfo=timezone.utc)
    return now.astimezone(timezone.utc)


def _archive_files(path: pathlib.Path) -> list[pathlib.Path]:
    """Return every rotated archive for ``path`` (not the active file)."""
    if not path.parent.exists():
        return []
    prefix = path.name + "."
    files: list[pathlib.Path] = []
    for candidate in path.parent.iterdir():
        if not candidate.name.startswith(prefix) or not candidate.is_file():
            continue
        if _ARCHIVE_SUFFIX.match(candidate.name[len(prefix):]) is None:
            # Sibling files such as ``calls.jsonl.notes`` are not archives and
            # must never be counted or pruned as one.
            continue
        files.append(candidate)
    return files


def _archive_timestamp(path: pathlib.Path, now: datetime) -> datetime:
    """Age an archive by its rotation timestamp, falling back to mtime.

    ``_archive_files`` only admits strict ``base.<timestamp>[-N]`` names, so
    ad-hoc siblings such as ``base.1`` are ignored rather than pruned. The
    mtime fallback remains for callers that hand this helper an archive path
    directly (and for timestamps that fail to parse).
    """
    suffix = path.name.rsplit(".", 1)[-1]
    match = _ARCHIVE_SUFFIX.match(suffix)
    if match:
        try:
            return datetime.strptime(match.group(1), ARCHIVE_TIMESTAMP_FORMAT).replace(tzinfo=timezone.utc)
        except ValueError:
            pass
    try:
        return datetime.fromtimestamp(path.stat().st_mtime, tz=timezone.utc)
    except OSError:
        return now


def _archive_generation(archive: pathlib.Path, base: pathlib.Path) -> tuple[str, int] | None:
    prefix = f"{base.name}."
    if not archive.name.startswith(prefix):
        return None
    match = _ARCHIVE_SUFFIX.match(archive.name[len(prefix):])
    if match is None:
        return None
    return match.group(1), int(match.group(2) or 0)


def _next_archive_path(path: pathlib.Path, now: datetime) -> pathlib.Path:
    stamp = now.strftime(ARCHIVE_TIMESTAMP_FORMAT)
    generations = [
        generation
        for archive in _archive_files(path)
        if (parsed := _archive_generation(archive, path)) is not None
        and parsed[0] == stamp
        for generation in (parsed[1],)
    ]
    next_generation = max(generations, default=-1) + 1
    if next_generation == 0:
        return path.with_name(f"{path.name}.{stamp}")
    return path.with_name(f"{path.name}.{stamp}-{next_generation}")


@contextlib.contextmanager
def _family_lock(path: pathlib.Path):
    """Serialize writers/rotators across threads and local processes."""
    lock_path = path.parent / f".{path.name}.lock"
    descriptor = os.open(lock_path, os.O_RDWR | os.O_CREAT, 0o600)
    locked = False
    try:
        if fcntl is not None:
            fcntl.flock(descriptor, fcntl.LOCK_EX)
            locked = True
        yield
    finally:
        if locked and fcntl is not None:
            with contextlib.suppress(OSError):
                fcntl.flock(descriptor, fcntl.LOCK_UN)
        os.close(descriptor)


def _ensure_private_directory(directory: pathlib.Path) -> None:
    existed = directory.exists()
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    if not existed:
        # Never change permissions on a directory the logger did not create.
        with contextlib.suppress(OSError):
            directory.chmod(0o700)


def _secure_file(path: pathlib.Path) -> None:
    with contextlib.suppress(OSError):
        path.chmod(0o600)


def _write_all(descriptor: int, payload: bytes) -> None:
    view = memoryview(payload)
    while view:
        written = os.write(descriptor, view)
        if written <= 0:  # pragma: no cover - defensive, os.write raises instead
            raise OSError(errno.EIO, "short write to JSONL log")
        view = view[written:]


def _assert_not_symlink(path: pathlib.Path) -> None:
    try:
        mode = path.lstat().st_mode
    except OSError:
        return
    if stat.S_ISLNK(mode):
        raise OSError(errno.ELOOP, "refusing to write a symlinked log family", str(path))


def _append_bytes(path: pathlib.Path, payload: bytes) -> None:
    flags = os.O_WRONLY | os.O_APPEND | os.O_CREAT | getattr(os, "O_NOFOLLOW", 0)
    descriptor = os.open(path, flags, 0o600)
    try:
        _write_all(descriptor, payload)
    finally:
        os.close(descriptor)
    _secure_file(path)


def _parse_record_time(value: object) -> datetime | None:
    if not isinstance(value, str) or not value.strip():
        return None
    text = value.strip()
    if text.endswith("Z"):
        text = text[:-1] + "+00:00"
    try:
        parsed = datetime.fromisoformat(text)
    except ValueError:
        return None
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=timezone.utc)
    return parsed.astimezone(timezone.utc)


def _record_time(entry: object) -> datetime | None:
    if not isinstance(entry, dict):
        return None
    for key in ("ts", "timestamp", "date"):
        parsed = _parse_record_time(entry.get(key))
        if parsed is not None:
            return parsed
    return None


def _first_record_time(path: pathlib.Path) -> datetime | None:
    try:
        with path.open("rb") as stream:
            for raw in stream:
                if not raw.strip():
                    continue
                try:
                    return _record_time(json.loads(raw))
                except (TypeError, ValueError):
                    return None
    except OSError:
        return None
    return None


def _drop_expired_records(path: pathlib.Path, cutoff: datetime) -> None:
    """Filter an active file by record time without splitting any line."""
    temporary = path.with_name(f".{path.name}.compact-tmp")
    descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    keep = False
    try:
        with os.fdopen(descriptor, "wb") as output:
            descriptor = -1
            with path.open("rb") as stream:
                for raw in stream:
                    parsed: object = None
                    try:
                        parsed = json.loads(raw)
                    except (TypeError, ValueError):
                        pass
                    record_time = _record_time(parsed)
                    if record_time is not None and record_time < cutoff:
                        continue
                    output.write(raw if raw.endswith(b"\n") else raw + b"\n")
                    keep = True
    except BaseException:
        with contextlib.suppress(OSError):
            temporary.unlink()
        raise
    finally:
        if descriptor >= 0:
            os.close(descriptor)
    if keep:
        os.replace(temporary, path)
        _secure_file(path)
    else:
        # Every record was expired; drop the file so the incoming append
        # starts a fresh, empty family instead of resurrecting old lines.
        with contextlib.suppress(OSError):
            temporary.unlink()
        with contextlib.suppress(OSError):
            path.unlink()


def _repair_torn_tail(path: pathlib.Path) -> None:
    """Drop a partial final line left by a crash before appending again."""
    try:
        size = path.stat().st_size
    except OSError:
        return
    if size == 0:
        return
    try:
        with path.open("rb+") as stream:
            stream.seek(size - 1)
            if stream.read(1) == b"\n":
                return
            position = size
            new_size = 0
            while position > 0:
                start = max(0, position - 8192)
                stream.seek(start)
                chunk = stream.read(position - start)
                newline = chunk.rfind(b"\n")
                if newline >= 0:
                    new_size = start + newline + 1
                    break
                position = start
            stream.truncate(new_size)
    except FileNotFoundError:
        # A concurrent cleanup removed the active file between stat and open.
        return


def _prune_expired(path: pathlib.Path, policy: RetentionPolicy, now: datetime) -> None:
    cutoff = now - policy.retention
    if path.exists():
        try:
            mtime_expired = (
                datetime.fromtimestamp(path.stat().st_mtime, tz=timezone.utc) < cutoff
            )
            oldest = _first_record_time(path)
            if oldest is not None:
                if oldest < cutoff:
                    # Sparse traffic can leave sub-cap records in the active
                    # file for longer than the window; enforce the bound per
                    # record, not just per archive.
                    _drop_expired_records(path, cutoff)
                # Fresh records win over an old mtime (for example a
                # restored/copied file), so do not delete on mtime alone.
            elif mtime_expired:
                # No timestamp field: an idle file older than the whole
                # window contains only records older than the window.
                path.unlink()
        except OSError:
            pass
    for archive in _archive_files(path):
        oldest = _first_record_time(archive)
        if oldest is not None:
            if oldest < cutoff:
                # An archive can span the cutoff; keep its unexpired records.
                _drop_expired_records(archive, cutoff)
        elif _archive_timestamp(archive, now) < cutoff:
            with contextlib.suppress(OSError):
                archive.unlink()


def _rotate(path: pathlib.Path, now: datetime) -> pathlib.Path | None:
    if not path.exists() or path.stat().st_size == 0:
        return None
    archive = _next_archive_path(path, now)
    try:
        os.replace(path, archive)
    except FileNotFoundError:
        # A concurrent cleanup removed the active file after our stat.
        return None
    _secure_file(archive)
    return archive


def _family_size(path: pathlib.Path) -> int:
    total = 0
    if path.exists():
        with contextlib.suppress(OSError):
            total += path.stat().st_size
    for archive in _archive_files(path):
        with contextlib.suppress(OSError):
            total += archive.stat().st_size
    return total


def _make_room(path: pathlib.Path, policy: RetentionPolicy, now: datetime, incoming: int) -> None:
    """Rotate/prune until the family can accept ``incoming`` bytes.

    The active file is rotated once it would grow past half the family cap,
    so archives have room to coexist and history is not flushed on every
    rotation. The total is then trimmed oldest-first. The cap is strict
    except for one unavoidable case: a single record larger than the cap
    cannot be split without losing data, so it is kept whole and the family
    overshoots by exactly that record.
    """
    active_ceiling = max(1, policy.max_family_bytes // 2)
    while True:
        active_size = path.stat().st_size if path.exists() else 0
        if active_size > 0 and active_size + incoming > active_ceiling:
            if _rotate(path, now) is None:  # pragma: no cover - active_size > 0
                return
            continue
        if _family_size(path) + incoming <= policy.max_family_bytes:
            return
        archives = sorted(
            _archive_files(path),
            key=lambda item: (
                _archive_generation(item, path) or ("", 0),
                item.name,
            ),
        )
        if not archives:
            return
        removed = False
        for archive in archives:
            try:
                archive.unlink()
                removed = True
                break
            except OSError:
                # Try the next-oldest archive; one immutable/EBUSY file must
                # not disable pruning for the whole family.
                continue
        if not removed:
            # Every candidate is undeletable; stop rather than spin forever
            # while holding the family lock. The cap may be briefly exceeded.
            return


def append_jsonl(
    path: pathlib.Path,
    entry: dict,
    *,
    policy: RetentionPolicy = DEFAULT_RETENTION_POLICY,
    now: datetime | None = None,
) -> None:
    """Append one complete JSON object line under the family's hard bounds.

    Failures propagate to the caller: gateway callers already treat logging
    as best-effort, while tests can assert the exact failure. No line is
    written unless the whole serialized record can be written.
    """
    path = path.expanduser()
    _assert_not_symlink(path)
    moment = _as_utc(now or utcnow())
    payload = (
        json.dumps(entry, default=str, ensure_ascii=False, separators=(",", ":")) + "\n"
    ).encode("utf-8")
    _ensure_private_directory(path.parent)
    with _family_lock(path):
        _repair_torn_tail(path)
        _prune_expired(path, policy, moment)
        _make_room(path, policy, moment, len(payload))
        _append_bytes(path, payload)


def family_files(path: pathlib.Path) -> list[pathlib.Path]:
    """Return the active file plus every rotated archive for ``path``."""
    path = path.expanduser()
    files = _archive_files(path)
    if path.is_file():
        files.insert(0, path)
    return files
