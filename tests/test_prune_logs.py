"""One-time cleanup planning tests (issue #279).

Control objectives:
- FedRAMP AU-11: old audit evidence is reduced to the reviewed bounds.
- FedRAMP AU-9 / OWASP ASVS 16.3.3: cleanup is explicit, dry-run by default,
  ignores symlinks, and never silently modifies an unlisted file.
- ASVS 16.1.1: JSONL truncation keeps whole records (newest tail).
"""
from __future__ import annotations

import json
import os
import pathlib
from datetime import datetime, timedelta, timezone

import pytest

from engram.maintenance import prune_logs
from engram.pipeline.log_rotation import RetentionPolicy


def _set_mtime(path: pathlib.Path, moment: datetime) -> None:
    stamp = moment.timestamp()
    os.utime(path, (stamp, stamp))


def test_empty_directory_has_no_plan(tmp_path):
    assert prune_logs.build_plan(tmp_path) == []


def test_files_older_than_retention_are_planned_for_deletion(tmp_path):
    old = tmp_path / "gateway-calls.jsonl"
    old.write_text("old\n")
    fresh = tmp_path / "effectiveness-report.jsonl"
    fresh.write_text("fresh\n")
    now = datetime(2026, 2, 1, tzinfo=timezone.utc)
    _set_mtime(old, now - timedelta(days=31))
    _set_mtime(fresh, now - timedelta(days=1))

    actions = prune_logs.build_plan(tmp_path, now=now)

    assert [(pathlib.Path(action.path).name, action.action) for action in actions] == [("gateway-calls.jsonl", "delete")]


def test_size_cap_deletes_oldest_whole_archive_and_keeps_newest(tmp_path):
    oldest = tmp_path / "gateway-calls.jsonl.20250101T000000Z"
    newest = tmp_path / "gateway-calls.jsonl.20250102T000000Z"
    for path in (oldest, newest):
        path.write_text("x" * 400 + "\n")
    policy = RetentionPolicy(max_family_bytes=600, retention_days=3650)

    actions = prune_logs.build_plan(tmp_path, policy=policy, now=datetime(2026, 1, 3, tzinfo=timezone.utc))

    assert [(pathlib.Path(action.path).name, action.action) for action in actions] == [
        (oldest.name, "delete"),
    ]


def test_single_oversized_active_file_is_truncated_to_a_whole_line_tail(tmp_path):
    path = tmp_path / "effectiveness-report.jsonl"
    path.write_text("".join(f"line-{index:04d}-{'x' * 20}\n" for index in range(100)))
    policy = RetentionPolicy(max_family_bytes=300, retention_days=3650)

    actions = prune_logs.build_plan(tmp_path, policy=policy, now=datetime(2026, 1, 1, tzinfo=timezone.utc))
    assert len(actions) == 1
    assert actions[0].action == "truncate"
    assert actions[0].requires_writer_restart is True

    prune_logs.apply_plan(actions, policy=policy)
    data = path.read_text()
    assert path.stat().st_size <= policy.max_family_bytes
    assert data.startswith("line-")
    assert data.endswith("\n")
    assert all(line.startswith("line-") for line in data.splitlines())


def test_apply_deletes_only_planned_paths_and_leaves_others(tmp_path):
    old = tmp_path / "gateway-calls.jsonl"
    old.write_text("old\n")
    fresh = tmp_path / "effectiveness-report.jsonl"
    fresh.write_text("fresh\n")
    now = datetime(2026, 2, 1, tzinfo=timezone.utc)
    _set_mtime(old, now - timedelta(days=31))
    _set_mtime(fresh, now - timedelta(days=1))
    actions = prune_logs.build_plan(tmp_path, now=now)

    prune_logs.apply_plan(actions)

    assert not old.exists()
    assert fresh.exists()


def test_non_log_state_files_are_never_swept_up(tmp_path):
    state = {
        "correction-cache.json": "{}",
        "pending.jsonl.bak-legacy": "{}",
        "contradictions-pending.jsonl": "{}\n",
        "contradictions-auto-resolved.jsonl": "{}\n",
        "fallback-retained.jsonl": "{}\n",
        "recall-signals.jsonl": "{}\n",
    }
    now = datetime(2026, 2, 1, tzinfo=timezone.utc)
    for name, content in state.items():
        path = tmp_path / name
        path.write_text(content)
        _set_mtime(path, now - timedelta(days=31))
    old_log = tmp_path / "gateway-calls.jsonl"
    old_log.write_text("old\n")
    _set_mtime(old_log, now - timedelta(days=31))

    actions = prune_logs.build_plan(tmp_path, now=now)

    assert [pathlib.Path(action.path).name for action in actions] == ["gateway-calls.jsonl"]


def test_include_override_is_honoured(tmp_path):
    custom = tmp_path / "custom.trace"
    custom.write_text("trace\n")
    _set_mtime(custom, datetime(2026, 2, 1, tzinfo=timezone.utc) - timedelta(days=31))

    actions = prune_logs.build_plan(
        tmp_path,
        now=datetime(2026, 2, 1, tzinfo=timezone.utc),
        includes=("*.trace",),
    )

    assert [pathlib.Path(action.path).name for action in actions] == ["custom.trace"]


def test_symlinks_are_ignored(tmp_path):
    target = tmp_path / "outside.log"
    target.write_text("keep\n")
    link = tmp_path / "gateway-calls.jsonl"
    link.symlink_to(target)
    now = datetime(2026, 2, 1, tzinfo=timezone.utc)
    _set_mtime(target, now - timedelta(days=31))

    actions = prune_logs.build_plan(tmp_path, now=now)

    assert actions == []
    assert target.exists()


def test_custom_exclude_cannot_disable_hard_state_exclusions(tmp_path):
    queue = tmp_path / "fallback-retained.jsonl"
    queue.write_text("{}\n")
    managed = tmp_path / "gateway-calls.jsonl"
    managed.write_text("{}\n")
    now = datetime(2026, 2, 1, tzinfo=timezone.utc)
    for path in (queue, managed):
        _set_mtime(path, now - timedelta(days=31))

    actions = prune_logs.build_plan(tmp_path, now=now, excludes=("*.bak*",))

    assert [pathlib.Path(action.path).name for action in actions] == [managed.name]


def test_service_logs_require_explicit_opt_in(tmp_path):
    service = tmp_path / "hindsight-stdout-blue.log"
    service.write_text("noise\n")
    now = datetime(2026, 2, 1, tzinfo=timezone.utc)
    _set_mtime(service, now - timedelta(days=31))

    assert prune_logs.build_plan(tmp_path, now=now) == []

    actions = prune_logs.build_plan(
        tmp_path,
        now=now,
        includes=prune_logs.DEFAULT_INCLUDE_GLOBS + prune_logs.SERVICE_INCLUDE_GLOBS,
    )
    assert [pathlib.Path(action.path).name for action in actions] == [service.name]


def test_apply_skips_a_path_that_disappeared_after_planning(tmp_path):
    missing = tmp_path / "gone.log"
    action = prune_logs.PruneAction(
        path=str(missing),
        family=str(missing),
        action="delete",
        size=10,
        reason="older than 30 days",
    )

    prune_logs.apply_plan([action])

    assert not missing.exists()


def test_missing_log_directory_yields_an_empty_plan(tmp_path):
    assert prune_logs.build_plan(tmp_path / "does-not-exist") == []


def test_naive_clock_and_unparseable_archive_name_still_plan(tmp_path):
    archive = tmp_path / "gateway-calls.jsonl.20261399T000000Z"
    archive.write_text("x" * 400 + "\n")
    policy = RetentionPolicy(max_family_bytes=100, retention_days=3650)

    actions = prune_logs.build_plan(
        tmp_path,
        policy=policy,
        now=datetime(2026, 1, 1),  # naive on purpose
    )

    assert [action.action for action in actions] == ["truncate"]


def test_truncate_tail_without_a_record_boundary_drops_the_fragment(tmp_path):
    path = tmp_path / "effectiveness-report.jsonl"
    path.write_text("x" * 400)
    policy = RetentionPolicy(max_family_bytes=100, retention_days=3650)

    actions = prune_logs.build_plan(tmp_path, policy=policy, now=datetime(2026, 1, 1, tzinfo=timezone.utc))
    prune_logs.apply_plan(actions, policy=policy)

    assert path.stat().st_size == 0


def test_truncate_keeps_a_complete_record_when_the_start_is_a_boundary(tmp_path):
    path = tmp_path / "effectiveness-report.jsonl"
    line = '{"n":1}\n'
    path.write_text(line * 100)
    policy = RetentionPolicy(max_family_bytes=len(line) * 3, retention_days=3650)

    actions = prune_logs.build_plan(tmp_path, policy=policy, now=datetime(2026, 1, 1, tzinfo=timezone.utc))
    prune_logs.apply_plan(actions, policy=policy)

    assert path.stat().st_size == len(line) * 3
    assert path.read_text().startswith("{")


def test_cli_human_and_apply_paths(tmp_path, capsys):
    old = tmp_path / "gateway-calls.jsonl"
    old.write_text("old\n")
    _set_mtime(old, datetime.now(timezone.utc) - timedelta(days=31))

    assert prune_logs.main(["--log-dir", str(tmp_path)]) == 0
    assert "DELETE" in capsys.readouterr().out
    assert old.exists()

    assert prune_logs.main(["--log-dir", str(tmp_path), "--apply"]) == 0
    captured = capsys.readouterr()
    assert "Applied 1 action(s)." in captured.err
    assert not old.exists()


def test_documented_dry_run_flag_is_a_safe_noop(tmp_path, capsys):
    old = tmp_path / "gateway-calls.jsonl"
    old.write_text("old\n")
    _set_mtime(old, datetime.now(timezone.utc) - timedelta(days=31))

    assert prune_logs.main(["--log-dir", str(tmp_path), "--dry-run"]) == 0
    assert old.exists()
    assert "Nothing was changed" in capsys.readouterr().out


def test_dry_run_and_apply_are_mutually_exclusive(tmp_path):
    with pytest.raises(SystemExit):
        prune_logs.main(["--log-dir", str(tmp_path), "--dry-run", "--apply"])


def test_truncate_reclaim_is_reported_as_the_removed_tail(tmp_path):
    path = tmp_path / "effectiveness-report.jsonl"
    path.write_text("".join(f"line-{index:04d}-{'x' * 20}\n" for index in range(100)))
    policy = RetentionPolicy(max_family_bytes=300, retention_days=3650)
    actions = prune_logs.build_plan(tmp_path, policy=policy, now=datetime(2026, 1, 1, tzinfo=timezone.utc))

    text = prune_logs._format_human(actions, policy, applied=True)

    assert f"Reclaimable: {path.stat().st_size - 300} bytes" in text
    assert "Nothing was changed" not in text


def test_plan_and_apply_tolerate_a_file_removed_mid_run(tmp_path, monkeypatch):
    old = tmp_path / "gateway-calls.jsonl"
    old.write_text("old\n")
    now = datetime(2026, 2, 1, tzinfo=timezone.utc)
    _set_mtime(old, now - timedelta(days=31))
    actions = prune_logs.build_plan(tmp_path, now=now)
    old.unlink()

    prune_logs.apply_plan(actions)

    assert not old.exists()


def test_actions_are_ordered_oldest_first_within_a_family(tmp_path):
    older = tmp_path / "gateway-calls.jsonl.20250101T000000Z"
    middle = tmp_path / "gateway-calls.jsonl.20250102T000000Z"
    newer = tmp_path / "gateway-calls.jsonl.20250103T000000Z"
    for path in (older, middle, newer):
        path.write_text("x" * 400 + "\n")
    policy = RetentionPolicy(max_family_bytes=500, retention_days=3650)

    actions = prune_logs.build_plan(tmp_path, policy=policy, now=datetime(2026, 1, 4, tzinfo=timezone.utc))

    assert [pathlib.Path(action.path).name for action in actions] == [older.name, middle.name]


def test_cli_apply_returns_nonzero_when_an_action_fails(tmp_path, capsys, monkeypatch):
    path = tmp_path / "gateway-calls.jsonl"
    path.write_text("{}\n")
    _set_mtime(path, datetime.now(timezone.utc) - timedelta(days=31))

    def fail_unlink(self, *args, **kwargs):
        raise PermissionError("read-only log")

    monkeypatch.setattr(pathlib.Path, "unlink", fail_unlink)

    assert prune_logs.main(["--log-dir", str(tmp_path), "--apply"]) == 1
    assert "Cleanup failed" in capsys.readouterr().err


def test_cli_empty_human_message(tmp_path, capsys):
    assert prune_logs.main(["--log-dir", str(tmp_path)]) == 0
    assert "No cleanup needed" in capsys.readouterr().out


def test_cli_is_dry_run_by_default_and_reports_reclaimable_bytes(tmp_path, capsys):
    old = tmp_path / "gateway-calls.jsonl"
    old.write_text("old\n")
    now = datetime.now(timezone.utc)
    _set_mtime(old, now - timedelta(days=31))

    exit_code = prune_logs.main(["--log-dir", str(tmp_path), "--json"])

    assert exit_code == 0
    assert old.exists(), "dry-run must not delete anything"
    payload = json.loads(capsys.readouterr().out)
    assert payload[0]["action"] == "delete"
    assert payload[0]["path"] == str(old)
