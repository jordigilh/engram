#!/usr/bin/env python3
"""Run the go-multichunk-workflow-v1 chunk-vs-unit ablation (issue #205).

Both arms use the same zvec-grep binary, frozen index, embedding model, raw
result limit, and source snapshot. The only difference is attribution:

- unit: a returned span credits every manifest unit it intersects (the
  existing quality-lane normalization);
- chunk: a returned span credits only units it fully contains
  (``start <= unit.start`` and ``unit.end <= end``).

The unit arm is the published zvec-grep normalization. The chunk arm is the
fixture's containment rule. This is a normalization ablation, not a second
retrieval mode.
"""

from __future__ import annotations

import argparse
import fnmatch
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
from evaluate_semantic_search import evaluate  # noqa: E402

FIXTURE = ROOT / "benchmarks" / "semantic_search" / "fixtures" / "go-multichunk-workflow-v1"
HEADER = re.compile(
    r"^#(?P<rank>\d+)(?: \[[^\]]+\])? matchedBy=\S+ (?P<path>.+?):"
    r"(?P<start>\d+)(?:-(?P<end>\d+))?$"
)


def source_files(fixture: Path, manifest: dict[str, Any]) -> list[str]:
    source = manifest["source"]
    includes = source.get("include", ["**/*"])
    excludes = source.get("exclude", [])
    files = []
    for path in fixture.rglob("*"):
        if not path.is_file():
            continue
        relative = path.relative_to(fixture).as_posix()
        if relative in {"manifest.json", "truth.json", "qrels.json", "README.md"}:
            continue
        if not any(fnmatch.fnmatchcase(relative, pattern) for pattern in includes):
            continue
        if any(fnmatch.fnmatchcase(relative, pattern) for pattern in excludes):
            continue
        files.append(relative)
    return sorted(files)


def snapshot_digest(root: Path, manifest: dict[str, Any]) -> str:
    digest = hashlib.sha256()
    for relative in source_files(root, manifest):
        digest.update(relative.encode())
        digest.update(b"\0")
        digest.update((root / relative).read_bytes())
        digest.update(b"\0")
    return digest.hexdigest()


def prepare_root(fixture: Path, manifest: dict[str, Any], work_root: Path) -> None:
    marker = work_root / ".ablation-root"
    if work_root.exists():
        if any(work_root.iterdir()) and not marker.exists():
            raise SystemExit(f"refusing to remove non-ablation root {work_root}")
        shutil.rmtree(work_root)
    work_root.mkdir(parents=True)
    marker.touch()
    for relative in source_files(fixture, manifest):
        destination = work_root / relative
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(fixture / relative, destination)
    expected = manifest["source"]["snapshot_sha256"]
    actual = snapshot_digest(work_root, manifest)
    if actual != expected:
        raise SystemExit(
            f"copied source digest {actual} does not match manifest {expected}; regenerate the manifest before scoring"
        )


def run_query(binary: Path, root: Path, query: str, refresh: str, model_cache: Path) -> str:
    completed = subprocess.run(
        [
            str(binary),
            "--mode",
            "direct",
            "--refresh",
            refresh,
            "--limit",
            "10",
            "--compact",
            "--preview",
            "full",
            "--model-cache",
            str(model_cache),
            "--device",
            "cpu",
            "--hybrid",
            query,
        ],
        cwd=root,
        capture_output=True,
        text=True,
        check=False,
    )
    if completed.returncode:
        raise SystemExit(f"zg failed for {query!r}: {completed.stderr.strip()[:2000]}")
    return completed.stdout


def status_counts(binary: Path, root: Path) -> tuple[int, int]:
    completed = subprocess.run(
        [str(binary), "--mode", "direct", "--status"],
        cwd=root,
        capture_output=True,
        text=True,
        check=False,
    )
    if completed.returncode:
        raise SystemExit(f"zg --status failed: {completed.stderr.strip()[:2000]}")
    entities = re.search(r"Entities\s+(\d+)", completed.stdout)
    files = re.search(r"Coverage\s+.*?\s+(\d+)\s*/\s*(\d+)\s+files", completed.stdout)
    if not entities or not files:
        raise SystemExit(f"could not parse zg --status:\n{completed.stdout[:2000]}")
    indexed, total = int(files.group(1)), int(files.group(2))
    if indexed != total:
        raise SystemExit(f"zg indexed {indexed} of {total} files; refusing to score")
    return int(entities.group(1)), total


def spans_by_query(output: str) -> list[tuple[int, str, int, int]]:
    spans = []
    for line in output.splitlines():
        match = HEADER.match(line)
        if not match:
            continue
        start = int(match.group("start"))
        spans.append(
            (
                int(match.group("rank")),
                match.group("path"),
                start,
                int(match.group("end") or start),
            )
        )
    return spans


def units_for_span(units: list[dict[str, Any]], path: str, start: int, end: int, mode: str) -> list[str]:
    if mode == "unit":
        matches = [
            unit for unit in units if unit["path"] == path and unit["start_line"] <= end and unit["end_line"] >= start
        ]
    else:
        matches = [
            unit for unit in units if unit["path"] == path and start <= unit["start_line"] and unit["end_line"] <= end
        ]
    return [unit["unit_id"] for unit in sorted(matches, key=lambda u: (u["start_line"], u["end_line"]))]


def attributed(units: list[dict[str, Any]], spans: list[tuple[int, str, int, int]], mode: str) -> list[dict[str, Any]]:
    seen: set[str] = set()
    results = []
    for rank, path, start, end in spans:
        for unit_id in units_for_span(units, path, start, end, mode):
            if unit_id in seen:
                continue
            seen.add(unit_id)
            results.append({"unit_id": unit_id, "backend_rank": rank})
    return results


def summarize(metrics: dict[str, Any]) -> dict[str, Any]:
    run = metrics["runs"][0]
    return {
        "nDCG@10": run["overall"]["ndcg@10"],
        "recall@10": run["overall"]["recall@10"],
        "mrr@10": run["overall"]["mrr@10"],
        "per_query": [
            {
                "id": row["id"],
                "ndcg@10": row["ndcg@10"],
                "recall@10": row["recall@10"],
                "mrr@10": row["mrr@10"],
            }
            for row in run["per_query"]
        ],
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fixture", type=Path, default=FIXTURE)
    parser.add_argument(
        "--binary",
        type=Path,
        default=Path.home() / ".local" / "zvec-grep-native" / "bin" / "zg",
    )
    parser.add_argument("--work-root", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument(
        "--model-cache",
        type=Path,
        default=Path(os.environ.get("ZVEC_GREP_MODEL_CACHE", str(Path.home() / ".engram/zvec-grep/model"))),
    )
    args = parser.parse_args()

    fixture = args.fixture.resolve()
    binary = args.binary.resolve()
    output = args.output
    if output.exists():
        raise SystemExit(f"output already exists: {output}")

    manifest = json.loads((fixture / "manifest.json").read_text())
    truth = json.loads((fixture / "truth.json").read_text())
    qrels = json.loads((fixture / "qrels.json").read_text())
    if qrels.get("judgment_status") != "adjudicated":
        raise SystemExit("qrels are not adjudicated; refusing to score")

    units = [
        {
            "unit_id": unit["unit_id"],
            "path": unit["path"],
            "start_line": unit["start_line"],
            "end_line": unit["end_line"],
        }
        for unit in manifest["units"]
    ]
    prepare_root(fixture, manifest, args.work_root)
    queries = truth["queries"]

    # Warm the frozen index once, then measure with refresh off.
    run_query(binary, args.work_root, queries[0]["query"], "wait", args.model_cache)
    outputs = {
        query["id"]: run_query(binary, args.work_root, query["query"], "off", args.model_cache) for query in queries
    }
    entity_count, file_count = status_counts(binary, args.work_root)
    if entity_count <= file_count:
        raise SystemExit(f"chunking was not exercised: {entity_count} entities for {file_count} files")

    runs = {}
    for mode in ("unit", "chunk"):
        runs[mode] = {
            "schema_version": 1,
            "suite_id": truth["suite_id"],
            "fixture_id": manifest["fixture_id"],
            "source": qrels["source"],
            "result_limit": 10,
            "runs": [
                {
                    "backend": f"zvec-cli-hybrid-{mode}",
                    "queries": [
                        {
                            "id": query["id"],
                            "results": attributed(units, spans_by_query(outputs[query["id"]]), mode),
                        }
                        for query in queries
                    ],
                }
            ],
        }

    report = {
        "fixture_id": manifest["fixture_id"],
        "source_snapshot_sha256": manifest["source"]["snapshot_sha256"],
        "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
        "result_limit": 10,
        "files": file_count,
        "entities": entity_count,
        "output_chars": {mode: sum(len(text) for text in outputs.values()) for mode in ("unit",)},
        "arms": {mode: summarize(evaluate(qrels, runs[mode], cutoff=10)) for mode in ("unit", "chunk")},
    }
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
