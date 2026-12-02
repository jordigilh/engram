"""Business-level tests for bounded JSONL log retention.

Control objectives under test:
- FedRAMP AU-9 (protection of audit information): 0600 files / 0700 dirs,
  whole-line archives, no torn records.
- FedRAMP AU-11 (audit record retention): 300 MiB / 30 days per family,
  whichever binds first, with an injected clock.
- FedRAMP AU-12 / OWASP ASVS 16.1.1, 16.3.3: complete, parseable records
  remain queryable after rotation.
"""
from __future__ import annotations

import json
import os
import pathlib
import threading
from datetime import datetime, timedelta, timezone

import pytest

from engram.pipeline import log_rotation


def _read_records(path: pathlib.Path) -> list[dict]:
    return [json.loads(line) for line in path.read_text().splitlines() if line]


def _family_files(path: pathlib.Path) -> list[pathlib.Path]:
    return sorted(log_rotation.family_files(path))


def _chronological_files(path: pathlib.Path) -> list[pathlib.Path]:
    files = log_rotation.family_files(path)
    archives = sorted((item for item in files if item.name != path.name), key=lambda item: item.name)
    active = [item for item in files if item.name == path.name]
    return archives + active


def _all_records(path: pathlib.Path) -> list[dict]:
    return [record for file in _chronological_files(path) for record in _read_records(file)]


def test_append_creates_private_directory_and_file_with_one_complete_record(tmp_path):
    path = tmp_path / "logs" / "gateway-calls.jsonl"
    log_rotation.append_jsonl(path, {"ts": "2026-12-01T00:00:00", "n": 1})

    assert path.stat().st_mode & 0o777 == 0o600
    assert path.parent.stat().st_mode & 0o777 == 0o700
    assert _read_records(path) == [{"ts": "2026-12-01T00:00:00", "n": 1}]


def test_a_torn_final_line_is_repaired_before_the_next_append(tmp_path):
    path = tmp_path / "calls.jsonl"
    path.write_text('{"n":1}\n{"n":2,"partial":"half')

    log_rotation.append_jsonl(path, {"n": 3}, now=datetime(2026, 1, 1, tzinfo=timezone.utc))

    assert _read_records(path) == [{"n": 1}, {"n": 3}]


def test_rotation_preserves_every_whole_jsonl_record(tmp_path):
    """AU-9/AU-12: rotation may drop by policy, never by tearing a line."""
    path = tmp_path / "logs" / "calls.jsonl"
    policy = log_rotation.RetentionPolicy(max_family_bytes=600, retention_days=30)
    start = datetime(2026, 1, 1, tzinfo=timezone.utc)

    expected: list[dict] = []
    for index in range(400):
        entry = {"ts": (start + timedelta(minutes=index)).isoformat(), "n": index}
        expected.append(entry)
        log_rotation.append_jsonl(path, entry, policy=policy, now=start + timedelta(minutes=index))

    files = _family_files(path)
    assert len(files) > 1, "the size cap must have produced archives"
    assert sum(item.stat().st_size for item in files) <= policy.max_family_bytes
    retained = _all_records(path)
    assert retained, "the newest records must survive size pruning"
    assert retained == expected[-len(retained):], "no record may be duplicated, reordered or split"
    for file in files:
        data = file.read_bytes()
        assert data.endswith(b"\n")
        assert b"\n\n" not in data


def test_oversized_single_record_is_written_whole_and_may_prune_next(tmp_path):
    path = tmp_path / "calls.jsonl"
    policy = log_rotation.RetentionPolicy(max_family_bytes=20, retention_days=30)
    entry = {"ts": "2026-01-01T00:00:00", "payload": "x" * 200}

    log_rotation.append_jsonl(path, entry, policy=policy, now=datetime(2026, 1, 1, tzinfo=timezone.utc))

    assert _read_records(path) == [entry]
    assert path.stat().st_size > policy.max_family_bytes

    # The size cap binds on the next append: the oversized record becomes the
    # oldest whole archive and is dropped rather than split.
    log_rotation.append_jsonl(
        path,
        {"ts": "2026-01-01T00:01:00", "n": 2},
        policy=policy,
        now=datetime(2026, 1, 1, tzinfo=timezone.utc),
    )
    assert _read_records(path) == [{"ts": "2026-01-01T00:01:00", "n": 2}]


def test_archives_older_than_retention_are_removed(tmp_path):
    path = tmp_path / "calls.jsonl"
    policy = log_rotation.RetentionPolicy(retention_days=30)
    path.parent.mkdir(parents=True, exist_ok=True)
    old = path.with_name("calls.jsonl.20250101T000000Z")
    old.write_text('{"n": 0}\n')
    fresh = path.with_name("calls.jsonl.20260101T000000Z")
    fresh.write_text('{"n": 1}\n')

    now = datetime(2026, 1, 15, tzinfo=timezone.utc)
    log_rotation.append_jsonl(path, {"n": 2}, policy=policy, now=now)

    assert not old.exists()
    assert fresh.exists()


def test_archive_spanning_the_cutoff_keeps_unexpired_records(tmp_path):
    path = tmp_path / "calls.jsonl"
    now = datetime(2026, 3, 1, tzinfo=timezone.utc)
    archive = path.with_name("calls.jsonl.20260201T000000Z")
    archive.write_text(
        json.dumps({"ts": (now - timedelta(days=45)).isoformat(), "n": 0}) + "\n"
        + json.dumps({"ts": (now - timedelta(days=2)).isoformat(), "n": 1}) + "\n"
    )

    log_rotation.append_jsonl(
        path,
        {"ts": now.isoformat(), "n": 2},
        policy=log_rotation.RetentionPolicy(retention_days=30),
        now=now,
    )

    archived = _read_records(archive)
    assert [record["n"] for record in archived] == [1]
    assert [record["n"] for record in _read_records(path)] == [2]


def test_idle_active_file_is_dropped_when_older_than_retention(tmp_path):
    """AU-11: an idle family cannot retain records past the age bound."""
    path = tmp_path / "calls.jsonl"
    path.write_text('{"n": 0}\n')
    now = datetime(2026, 2, 1, tzinfo=timezone.utc)
    stale = (now - timedelta(days=31)).timestamp()
    os.utime(path, (stale, stale))

    log_rotation.append_jsonl(
        path,
        {"n": 1},
        policy=log_rotation.RetentionPolicy(retention_days=30),
        now=now,
    )

    records = [record for file in _family_files(path) for record in _read_records(file)]
    assert records == [{"n": 1}]


def test_old_mtime_with_fresh_records_is_not_deleted(tmp_path):
    """A restored/copied file can have an old mtime but fresh records."""
    path = tmp_path / "calls.jsonl"
    now = datetime(2026, 3, 1, tzinfo=timezone.utc)
    path.write_text(json.dumps({"ts": now.isoformat(), "n": 1}) + "\n")
    stale = (now - timedelta(days=45)).timestamp()
    os.utime(path, (stale, stale))

    log_rotation.append_jsonl(path, {"ts": now.isoformat(), "n": 2}, now=now)

    assert _read_records(path) == [
        {"ts": now.isoformat(), "n": 1},
        {"ts": now.isoformat(), "n": 2},
    ]


def test_sparse_active_file_drops_expired_records_by_record_time(tmp_path):
    """AU-11: a sub-cap active file cannot stretch retention just because it
    still receives occasional writes."""
    path = tmp_path / "calls.jsonl"
    now = datetime(2026, 3, 1, tzinfo=timezone.utc)
    path.write_text(
        json.dumps({"ts": (now - timedelta(days=45)).isoformat(), "n": 0}) + "\n"
        + json.dumps({"ts": (now - timedelta(days=2)).isoformat(), "n": 1}) + "\n"
    )

    log_rotation.append_jsonl(
        path,
        {"ts": now.isoformat(), "n": 2},
        policy=log_rotation.RetentionPolicy(retention_days=30),
        now=now,
    )

    assert _all_records(path) == [
        {"ts": (now - timedelta(days=2)).isoformat(), "n": 1},
        {"ts": now.isoformat(), "n": 2},
    ]


def test_all_expired_active_records_are_dropped_before_the_new_record(tmp_path):
    path = tmp_path / "calls.jsonl"
    now = datetime(2026, 3, 1, tzinfo=timezone.utc)
    path.write_text(json.dumps({"ts": (now - timedelta(days=45)).isoformat(), "n": 0}) + "\n")

    log_rotation.append_jsonl(path, {"ts": now.isoformat(), "n": 1}, now=now)

    assert _all_records(path) == [{"ts": now.isoformat(), "n": 1}]


def test_record_time_parsing_accepts_z_and_naive_and_rejects_garbage():
    parse = log_rotation._parse_record_time
    assert parse("2026-01-01T00:00:00Z") == datetime(2026, 1, 1, tzinfo=timezone.utc)
    assert parse("2026-01-01T00:00:00") == datetime(2026, 1, 1, tzinfo=timezone.utc)
    assert parse("not-a-date") is None
    assert parse("") is None
    assert parse(None) is None
    assert log_rotation._record_time("not-a-dict") is None
    assert log_rotation._record_time({}) is None
    assert log_rotation._record_time({"date": "2026-01-01"}) == datetime(2026, 1, 1, tzinfo=timezone.utc)


def test_first_record_time_skips_blank_lines_and_tolerates_malformed_json(tmp_path):
    path = tmp_path / "calls.jsonl"
    path.write_text("\n" + json.dumps({"ts": "2026-01-01T00:00:00Z"}) + "\n")
    assert log_rotation._first_record_time(path) == datetime(2026, 1, 1, tzinfo=timezone.utc)

    path.write_text("not json\n")
    assert log_rotation._first_record_time(path) is None
    assert log_rotation._first_record_time(tmp_path / "missing.jsonl") is None


def test_rotate_skips_a_missing_or_empty_active_file(tmp_path, monkeypatch):
    path = tmp_path / "calls.jsonl"
    now = datetime(2026, 1, 1, tzinfo=timezone.utc)
    assert log_rotation._rotate(path, now) is None
    path.write_text("")
    assert log_rotation._rotate(path, now) is None

    path.write_text("data\n")

    def vanished(src, dst):
        raise FileNotFoundError(src)

    monkeypatch.setattr(log_rotation.os, "replace", vanished)
    assert log_rotation._rotate(path, now) is None


def test_a_symlinked_log_path_is_refused(tmp_path):
    target = tmp_path / "target.jsonl"
    target.write_text("")
    link = tmp_path / "calls.jsonl"
    link.symlink_to(target)

    with pytest.raises(OSError, match="symlinked log"):
        log_rotation.append_jsonl(link, {"n": 1}, now=datetime(2026, 1, 1, tzinfo=timezone.utc))
    assert target.read_text() == ""


def test_non_archive_siblings_are_never_counted_or_pruned(tmp_path):
    path = tmp_path / "calls.jsonl"
    sibling = path.with_name("calls.jsonl.notes")
    sibling.write_text("not an archive\n")

    log_rotation.append_jsonl(path, {"n": 1}, now=datetime(2026, 1, 1, tzinfo=timezone.utc))

    assert log_rotation.family_files(path) == [path]
    assert sibling.exists()


def test_family_files_without_an_active_file_still_returns_archives(tmp_path):
    path = tmp_path / "calls.jsonl"
    archive = path.with_name("calls.jsonl.20260101T000000Z")
    archive.write_text('{"n":1}\n')

    assert log_rotation.family_files(path) == [archive]


def test_an_undeletable_archive_does_not_block_pruning_the_next(tmp_path, monkeypatch):
    path = tmp_path / "calls.jsonl"
    oldest = path.with_name("calls.jsonl.20250101T000000Z")
    newer = path.with_name("calls.jsonl.20250102T000000Z")
    for archive in (oldest, newer):
        archive.write_text("x" * 200 + "\n")
    original_unlink = pathlib.Path.unlink

    def selective_unlink(self, *args, **kwargs):
        if self == oldest:
            raise PermissionError("immutable archive")
        return original_unlink(self, *args, **kwargs)

    monkeypatch.setattr(pathlib.Path, "unlink", selective_unlink)

    log_rotation.append_jsonl(
        path,
        {"n": 1},
        policy=log_rotation.RetentionPolicy(max_family_bytes=100, retention_days=3650),
        now=datetime(2026, 1, 3, tzinfo=timezone.utc),
    )

    assert oldest.exists()
    assert not newer.exists()


def test_persistent_unlink_failure_returns_instead_of_spinning(tmp_path, monkeypatch):
    path = tmp_path / "calls.jsonl"
    archive = path.with_name("calls.jsonl.20250101T000000Z")
    archive.write_text("x" * 200 + "\n")

    def fail_unlink(self, *args, **kwargs):
        raise PermissionError("read-only archive")

    monkeypatch.setattr(pathlib.Path, "unlink", fail_unlink)

    log_rotation.append_jsonl(
        path,
        {"n": 1},
        policy=log_rotation.RetentionPolicy(max_family_bytes=50, retention_days=3650),
        now=datetime(2026, 1, 1, tzinfo=timezone.utc),
    )

    assert path.exists()
    assert archive.exists()


def test_size_cap_deletes_oldest_archives_first(tmp_path):
    path = tmp_path / "calls.jsonl"
    path.parent.mkdir(parents=True, exist_ok=True)
    oldest = path.with_name("calls.jsonl.20250101T000000Z")
    middle = path.with_name("calls.jsonl.20250102T000000Z")
    newest = path.with_name("calls.jsonl.20250103T000000Z")
    for archive, payload in ((oldest, "a" * 400), (middle, "b" * 400), (newest, "c" * 400)):
        archive.write_text(json.dumps({"payload": payload}) + "\n")

    policy = log_rotation.RetentionPolicy(max_family_bytes=900, retention_days=3650)
    log_rotation.append_jsonl(
        path,
        {"n": 1},
        policy=policy,
        now=datetime(2026, 1, 4, tzinfo=timezone.utc),
    )

    remaining = {file.name for file in _family_files(path)}
    assert oldest.name not in remaining
    assert middle.name in remaining
    assert newest.name in remaining


def test_archive_generation_is_monotonic_even_when_a_slot_is_free(tmp_path):
    path = tmp_path / "calls.jsonl"
    stamp = "20260101T000000Z"
    (tmp_path / f"calls.jsonl.{stamp}-2").write_text("")
    now = datetime(2026, 1, 1, tzinfo=timezone.utc)

    assert log_rotation._next_archive_path(path, now).name == f"calls.jsonl.{stamp}-3"


def test_archive_name_collision_is_disambiguated(tmp_path):
    path = tmp_path / "calls.jsonl"
    policy = log_rotation.RetentionPolicy(max_family_bytes=60, retention_days=3650)
    now = datetime(2026, 1, 1, tzinfo=timezone.utc)
    for index in range(20):
        log_rotation.append_jsonl(path, {"n": index, "pad": "xxxxx"}, policy=policy, now=now)

    names = [file.name for file in _family_files(path)]
    assert any(name.startswith("calls.jsonl.20260101T000000Z-") for name in names)


def test_concurrent_appends_keep_every_line_whole(tmp_path):
    path = tmp_path / "calls.jsonl"
    policy = log_rotation.RetentionPolicy(max_family_bytes=10_000, retention_days=30)
    now = datetime(2026, 1, 1, tzinfo=timezone.utc)

    def worker(worker_id: int) -> None:
        for index in range(25):
            log_rotation.append_jsonl(
                path,
                {"worker": worker_id, "n": index, "pad": "x" * 40},
                policy=policy,
                now=now,
            )

    threads = [threading.Thread(target=worker, args=(worker_id,)) for worker_id in range(4)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()

    records = [record for file in _family_files(path) for record in _read_records(file)]
    assert len(records) == 100
    assert len({(record["worker"], record["n"]) for record in records}) == 100


def test_retention_policy_rejects_invalid_bounds():
    with pytest.raises(ValueError):
        log_rotation.RetentionPolicy(max_family_bytes=0)
    with pytest.raises(ValueError):
        log_rotation.RetentionPolicy(retention_days=0)
