#!/usr/bin/env python3
"""Coverage gate for the engram-mcp Serena routing/freshness slices.

Both Serena modules use a production-only gate: llvm-cov includes
`#[cfg(test)]` modules, which can hide a production regression when the test
code itself is large. The production slice ends at the first `#[cfg(test)]`
item (test support and test modules follow the production functions). The gate
also rejects a test-only `fn` placed before the test module, because that would
silently truncate the production slice.

Usage: check_engram_mcp_coverage.py <llvm-cov.json>
"""

from __future__ import annotations

import json
import pathlib
import sys


def line_coverage(file: dict, source: list[str], cutoff: int) -> dict[int, int]:
    """Reconstruct per-line counts from LLVM segments.

    A segment's hit count applies from its start until the next segment. Blank
    and comment lines are not code, but interior lines of a multi-line region
    have no segment boundary of their own, so the gap must be filled.
    """
    segments = sorted(file["segments"], key=lambda segment: (segment[0], segment[1]))
    line_counts: dict[int, int] = {}
    for index, segment in enumerate(segments):
        line, _column, count, has_count = segment[:4]
        if not has_count or line >= cutoff:
            continue
        next_line = cutoff
        if index + 1 < len(segments):
            next_line = min(cutoff, segments[index + 1][0])
        for candidate in range(line, max(line + 1, next_line)):
            if candidate < 1 or candidate > len(source):
                continue
            text = source[candidate - 1].strip()
            if not text or text.startswith(("//", "/*", "*")):
                continue
            line_counts[candidate] = max(line_counts.get(candidate, 0), count)
    return line_counts


def production_coverage(file: dict) -> tuple[int, int, float]:
    path = pathlib.Path(file["filename"])
    source = path.read_text().splitlines()
    cutoff = len(source)
    for index, line in enumerate(source):
        if line.strip() == "#[cfg(test)]":
            cutoff = index + 1
            following = next(
                (candidate.strip() for candidate in source[index + 1 :] if candidate.strip()),
                "",
            )
            if following.startswith(("fn ", "pub fn ")):
                raise SystemExit(
                    f"{path}: test-only function at line {index + 2} sits before "
                    "the test module and would truncate production coverage"
                )
            break
    line_counts = line_coverage(file, source, cutoff)
    covered = sum(1 for count in line_counts.values() if count > 0)
    total = len(line_counts)
    return covered, total, (100.0 * covered / total if total else 100.0)


def main(argv: list[str]) -> int:
    if len(argv) != 2:
        print("usage: check_engram_mcp_coverage.py <llvm-cov.json>", file=sys.stderr)
        return 2
    report = json.loads(pathlib.Path(argv[1]).read_text())
    data = report["data"][0]
    files = {item["filename"]: item for item in data["files"]}
    serena = next((item for name, item in files.items() if name.endswith("engram-mcp/src/serena.rs")), None)
    freshness = next(
        (item for name, item in files.items() if name.endswith("engram-mcp/src/serena_freshness.rs")),
        None,
    )
    if serena is None or freshness is None:
        print("engram-mcp serena.rs/serena_freshness.rs were not measured", file=sys.stderr)
        return 1

    serena_cov, serena_total, serena_percent = production_coverage(serena)
    freshness_cov, freshness_total, freshness_percent = production_coverage(freshness)
    crate_percent = float(data["totals"]["lines"]["percent"])
    print(
        "engram-mcp serena.rs production line coverage: "
        f"{serena_percent:.2f}% ({serena_cov}/{serena_total})"
    )
    print(
        "engram-mcp serena_freshness.rs production line coverage: "
        f"{freshness_percent:.2f}% ({freshness_cov}/{freshness_total})"
    )
    print(f"engram-mcp crate line coverage: {crate_percent:.2f}%")

    failures = []
    if serena_percent < 90.0:
        failures.append(f"serena.rs production {serena_percent:.2f}% < 90%")
    if freshness_percent < 90.0:
        failures.append(f"serena_freshness.rs production {freshness_percent:.2f}% < 90%")
    if crate_percent < 90.0:
        failures.append(f"crate {crate_percent:.2f}% < 90%")
    if failures:
        print("coverage gate failed: " + "; ".join(failures), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
