"""Latency-probe coverage for the Serena overhead evidence (#289)."""
from __future__ import annotations

import importlib.util
import pathlib

import pytest

SCRIPT = pathlib.Path(__file__).resolve().parents[1] / "scripts" / "serena-latency-probe.py"


def _load():
    spec = importlib.util.spec_from_file_location("serena_latency_probe", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


def test_summarize_reports_p50_and_p95() -> None:
    probe = _load()

    summary = probe.summarize([1.0, 2.0, 3.0, 4.0, 100.0])

    assert summary["samples"] == 5
    assert summary["p50_ms"] == 3.0
    assert summary["p95_ms"] == 100.0
    assert summary["min_ms"] == 1.0
    assert summary["max_ms"] == 100.0


def test_summarize_rejects_an_empty_sample() -> None:
    probe = _load()

    with pytest.raises(ValueError, match="at least one"):
        probe.summarize([])
