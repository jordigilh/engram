"""Regression for the production coverage line reconstruction."""

from __future__ import annotations

import importlib.util
import pathlib


def _load_gate():
    path = pathlib.Path(__file__).resolve().parents[1] / "rust/scripts/check_engram_mcp_coverage.py"
    spec = importlib.util.spec_from_file_location("engram_mcp_coverage_gate", path)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


def test_interior_lines_of_a_multiline_uncovered_region_are_counted(tmp_path):
    source = tmp_path / "sample.rs"
    source.write_text(
        "\n".join(
            [
                "fn sample() {",
                "    if condition {",
                "        uncovered();",
                "    }",
                "    covered();",
                "}",
            ]
        )
        + "\n"
    )
    file = {
        "filename": str(source),
        "segments": [
            [1, 1, 1, True, True],
            [3, 1, 0, True, True],
            [5, 1, 1, True, True],
        ],
    }
    counts = _load_gate().line_coverage(file, source.read_text().splitlines(), 7)
    assert counts[2] == 1
    assert counts[4] == 0, "interior line of the uncovered region must be in the denominator"
    assert counts[3] == 0
