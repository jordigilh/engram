#!/usr/bin/env python3
"""Per-module line-coverage gate for engram-ingest (issue #263 / E2).

CI already enforces aggregate coverage. This gate closes the gap where one
high-coverage module can hide a regression in a business module: every
``crates/engram-ingest/src/*.rs`` module must be at or above the threshold in
``rust/coverage-exceptions.toml`` unless it is an explicitly approved adapter
exception (NIST SA-11; OWASP ASVS 15.1.1).

Input is the JSON emitted by::

    cargo llvm-cov -p engram-ingest --all-targets --json --output-path target/coverage.json

The exception list is intentionally strict: a listed module that rises above
the threshold fails as a stale exception, so the list cannot accumulate
permanent holes.
"""

from __future__ import annotations

import json
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CONFIG = ROOT / "coverage-exceptions.toml"
CRATE_SRC = ROOT / "crates" / "engram-ingest" / "src"


def main(argv: list[str]) -> int:
    if len(argv) != 2:
        print("usage: check_module_coverage.py <llvm-cov.json>", file=sys.stderr)
        return 2
    report = json.loads(Path(argv[1]).read_text())
    policy = tomllib.loads(CONFIG.read_text())
    threshold = float(policy.get("threshold", 90.0))
    exceptions = {entry["module"]: entry["reason"] for entry in policy.get("exceptions", [])}
    if any(not reason.strip() for reason in exceptions.values()):
        print("coverage-exceptions.toml: every exception needs a reason", file=sys.stderr)
        return 2

    modules: dict[str, float] = {}
    for data in report.get("data", []):
        for file in data.get("files", []):
            path = Path(file["filename"]).resolve()
            try:
                relative = path.relative_to(CRATE_SRC.resolve())
            except ValueError:
                continue
            if relative.suffix != ".rs":
                continue
            module = relative.stem
            modules[module] = float(file["summary"]["lines"]["percent"])

    errors: list[str] = []
    print(f"per-module line coverage (threshold {threshold:.2f}%)")
    for module in sorted(modules):
        percent = modules[module]
        exempt = module in exceptions
        status = "EXEMPT" if exempt else ("ok" if percent >= threshold else "FAIL")
        print(f"  {module:24} {percent:6.2f}%  {status}")
        if exempt and percent >= threshold:
            errors.append(
                f"{module} is now {percent:.2f}% (>= {threshold:.2f}%); "
                "remove its stale exception"
            )
        elif not exempt and percent < threshold:
            errors.append(f"{module} is {percent:.2f}% (< {threshold:.2f}%)")

    for module in sorted(exceptions):
        if module not in modules:
            errors.append(f"exception {module!r} does not match a covered source module")

    if errors:
        print("\nper-module coverage gate failed:", file=sys.stderr)
        for error in errors:
            print(f"  - {error}", file=sys.stderr)
        return 1
    print("per-module coverage gate passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
