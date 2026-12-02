"""Maintenance-exception tests for effectiveness backfill (#279 review)."""
from __future__ import annotations

import json
import sys
from datetime import date

from engram.maintenance import backfill_effectiveness as be


def test_dedupe_drops_stale_pre_backfill_entries_and_keeps_fresh(tmp_path, monkeypatch):
    path = tmp_path / "effectiveness-report.jsonl"
    stale = {"date": "2026-06-28", "n": "stale"}
    untouched = {"date": "2026-05-01", "n": "old"}
    fresh = {"date": "2026-06-28", "n": "fresh"}
    path.write_text(
        "\n".join(json.dumps(entry) for entry in (stale, untouched, fresh)) + "\n"
    )
    monkeypatch.setattr(be.nl, "EFFECTIVENESS_LOG", path)

    be.dedupe_effectiveness_log(
        date(2026, 6, 27), date(2026, 6, 30), 2, path.stat().st_ino
    )

    entries = [json.loads(line) for line in path.read_text().splitlines() if line]
    assert entries == [untouched, fresh]


def test_torn_tail_does_not_shift_the_dedupe_split(tmp_path, monkeypatch):
    path = tmp_path / "effectiveness-report.jsonl"
    path.write_bytes(
        (json.dumps({"date": "2026-11-20", "n": "stale"}) + "\n").encode()
        + b'{"date": "2026-11-20", "n": "torn'
    )
    monkeypatch.setattr(be.nl, "EFFECTIVENESS_LOG", path)
    assert be.terminated_line_count(path) == 1

    be.nl.write_effectiveness_report({"date": "2026-11-20", "n": "fresh"})
    be.dedupe_effectiveness_log(
        date(2026, 11, 19), date(2026, 11, 21), 1, path.stat().st_ino
    )

    entries = [json.loads(line) for line in path.read_text().splitlines() if line]
    assert [entry["n"] for entry in entries] == ["fresh"]
    assert entries[0]["schema_version"] == "effectiveness-report.v1"


def test_dedupe_skips_when_the_file_was_replaced_mid_run(tmp_path, monkeypatch):
    path = tmp_path / "effectiveness-report.jsonl"
    path.write_text(json.dumps({"date": "2026-06-28", "n": "stale"}) + "\n")
    original = path.read_text()
    monkeypatch.setattr(be.nl, "EFFECTIVENESS_LOG", path)

    be.dedupe_effectiveness_log(date(2026, 6, 27), date(2026, 6, 30), 1, -1)

    assert path.read_text() == original


def test_backfill_runs_under_a_non_pruning_maintenance_policy(tmp_path, monkeypatch, capsys):
    path = tmp_path / "effectiveness-report.jsonl"
    monkeypatch.setattr(be.nl, "EFFECTIVENESS_LOG", path)
    monkeypatch.setattr(be.nl, "LOG_DIR", tmp_path)
    original_policy = be.nl.EFFECTIVENESS_LOG_POLICY
    seen: list[int] = []

    def fake_backfill(project, daily_path, dry_run):
        seen.append(be.nl.EFFECTIVENESS_LOG_POLICY.retention_days)

    monkeypatch.setattr(be, "backfill_one", fake_backfill)
    monkeypatch.setattr(be, "dedupe_effectiveness_log", lambda *args: None)
    monkeypatch.setattr(
        sys, "argv", ["backfill", "--since", "2026-06-28", "--until", "2026-06-28"]
    )

    be.main()

    assert seen and all(days >= 36_500 for days in seen)
    assert be.nl.EFFECTIVENESS_LOG_POLICY is original_policy
