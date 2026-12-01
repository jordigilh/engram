#!/usr/bin/env python3
"""Verify the go-multichunk-workflow retrieval fixture.

Checks, in order:

1. every source file selected by the manifest exists, matches the composite
   snapshot digest, and is between 8 KB and 20 KB;
2. the fixture has exactly eight files and at least 80 KB of source;
3. every manifest unit span resolves and begins with its declaration anchor;
4. unit IDs are unique and every truth/qrels unit exists in the manifest;
5. every query covers every manifest unit exactly once;
6. every query has 2-4 grade>=2 units and at least 2 grade 0/1 units in the
   same file(s) as those answer units;
7. ``go build ./...`` succeeds in the fixture module;
8. the expected fixture paths are present as tracked files or as new
   working-tree entries; unrelated dirty entries are reported, not attributed.

Exit status is non-zero when any check fails.
"""

from __future__ import annotations

import fnmatch
import hashlib
import json
import pathlib
import subprocess
import sys
from typing import Any

ROOT = pathlib.Path(__file__).resolve().parents[1]
FIXTURE = ROOT / "benchmarks" / "semantic_search" / "fixtures" / "go-multichunk-workflow-v1"
TOOL = ROOT / "benchmarks" / "semantic_search" / "fixtures" / "_tools" / "go-multichunk" / "gen_manifest.go"
VERIFIER = ROOT / "scripts" / "verify_go_multichunk_fixture.py"

MIN_FILE_BYTES = 8_000
MAX_FILE_BYTES = 20_000
MIN_TOTAL_BYTES = 80 * 1024

results: list[tuple[bool, str]] = []


def check(ok: bool, label: str, detail: str = "") -> bool:
    results.append((ok, label if not detail else f"{label} -- {detail}"))
    print(f"{'PASS' if ok else 'FAIL'}  {label}" + (f"  [{detail}]" if detail else ""))
    return ok


def load(name: str) -> Any:
    return json.loads((FIXTURE / name).read_text())


def selected_files(root: pathlib.Path, include: list[str], exclude: list[str]) -> list[str]:
    files: list[str] = []
    for path in root.rglob("*"):
        if not path.is_file():
            continue
        relative = path.relative_to(root).as_posix()
        if not any(fnmatch.fnmatchcase(relative, pattern) for pattern in include):
            continue
        if any(fnmatch.fnmatchcase(relative, pattern) for pattern in exclude):
            continue
        files.append(relative)
    return sorted(files)


def snapshot(root: pathlib.Path, include: list[str], exclude: list[str]) -> tuple[str, list[str], int]:
    """Recompute the snapshot digest with the repository convention.

    recipe: sha256 over, for each selected path in sorted order,
    ``path`` + 0x00 + ``content`` + 0x00.
    """
    files = selected_files(root, include, exclude)
    digest = hashlib.sha256()
    total = 0
    for relative in files:
        content = (root / relative).read_bytes()
        digest.update(relative.encode())
        digest.update(b"\0")
        digest.update(content)
        digest.update(b"\0")
        total += len(content)
    return digest.hexdigest(), files, total


def main() -> int:
    manifest = load("manifest.json")
    truth = load("truth.json")
    qrels = load("qrels.json")
    source = manifest["source"]
    units = manifest["units"]

    # --- 1. declared files, sizes, and composite digest -------------------
    missing: list[str] = []
    oversized: list[str] = []
    undersized: list[str] = []
    per_file: dict[str, str] = {}
    for unit_path in sorted({unit["path"] for unit in units}):
        target = FIXTURE / unit_path
        if not target.is_file():
            missing.append(unit_path)
            continue
        size = target.stat().st_size
        per_file[unit_path] = hashlib.sha256(target.read_bytes()).hexdigest()
        if size < MIN_FILE_BYTES:
            undersized.append(f"{unit_path}={size}B")
        if size > MAX_FILE_BYTES:
            oversized.append(f"{unit_path}={size}B")
    check(not missing, "declared files exist", ", ".join(missing) if missing else f"{len(per_file)} files")
    check(
        not undersized and not oversized,
        "file size within 8-20 KB",
        "; ".join(undersized + oversized) if (undersized or oversized) else "all within range",
    )

    digest, files, total_bytes = snapshot(FIXTURE, source["include"], source["exclude"])
    check(
        digest == source["snapshot_sha256"],
        "snapshot_sha256 matches manifest",
        f"recomputed={digest[:16]}... manifest={source['snapshot_sha256'][:16]}...",
    )
    check(
        set(files) == set(per_file),
        "manifest covers exactly the selected files",
        f"selected={len(files)} units={len(per_file)}",
    )
    check(
        source["files"] == len(files) and source["bytes"] == total_bytes,
        "manifest file and byte counts match source",
        f"files={len(files)} bytes={total_bytes}",
    )

    # --- 2. aggregate size and count -------------------------------------
    check(len(files) == 8, "exactly 8 production files", f"found {len(files)}")
    check(total_bytes >= MIN_TOTAL_BYTES, "total source >= 80 KB", f"{total_bytes} bytes")

    # --- 3. unit spans ----------------------------------------------------
    span_failures: list[str] = []
    for unit in units:
        target = FIXTURE / unit["path"]
        if not target.is_file():
            span_failures.append(f"{unit['unit_id']}: missing file")
            continue
        lines = target.read_text().splitlines()
        start, end = unit["start_line"], unit["end_line"]
        if not (1 <= start <= end <= len(lines)):
            span_failures.append(f"{unit['unit_id']}: span {start}..{end} out of {len(lines)}")
            continue
        first = lines[start - 1].strip()
        if not first.startswith(unit["declaration_anchor"]):
            span_failures.append(f"{unit['unit_id']}: anchor mismatch at {start}")
    check(
        not span_failures,
        "unit spans resolve to declaration anchors",
        "; ".join(span_failures[:3]) if span_failures else f"{len(units)} units",
    )

    # --- 4. identifier integrity ----------------------------------------
    unit_ids = [unit["unit_id"] for unit in units]
    duplicates = sorted({uid for uid in unit_ids if unit_ids.count(uid) > 1})
    check(
        len(unit_ids) == len(set(unit_ids)),
        "unit IDs unique",
        ", ".join(duplicates) if duplicates else f"{len(unit_ids)} units",
    )

    known = set(unit_ids)
    truth_ids = {j["unit_id"] for query in truth["queries"] for j in query["judgments"]}
    unknown_truth = sorted(truth_ids - known)
    check(
        not unknown_truth,
        "truth unit IDs exist in manifest",
        ", ".join(unknown_truth) if unknown_truth else f"{len(truth_ids)} referenced",
    )

    qrels_ids = {j["unit_id"] for query in qrels["queries"] for j in query["judgments"]}
    unknown_qrels = sorted(qrels_ids - known)
    check(
        not unknown_qrels,
        "qrels unit IDs exist in manifest",
        ", ".join(unknown_qrels) if unknown_qrels else f"{len(qrels_ids)} referenced",
    )

    # --- 5. query identity and qrels coverage ----------------------------
    truth_query_ids = [query["id"] for query in truth["queries"]]
    qrels_query_ids = [query["id"] for query in qrels["queries"]]
    check(
        len(truth_query_ids) == 8,
        "truth has the documented eight queries",
        f"{len(truth_query_ids)} queries",
    )
    check(
        len(qrels_query_ids) == len(set(qrels_query_ids)),
        "qrels query IDs are unique",
        f"{len(qrels_query_ids)} queries",
    )
    check(
        set(qrels_query_ids) == set(truth_query_ids),
        "qrels query set matches truth",
        f"truth={len(truth_query_ids)} qrels={len(qrels_query_ids)}",
    )
    coverage_failures: list[str] = []
    for query in qrels["queries"]:
        rows = query["judgments"]
        ids = [row["unit_id"] for row in rows]
        if len(ids) != len(set(ids)):
            coverage_failures.append(f"{query['id']}: duplicate judgments")
        if set(ids) != known:
            missing_units = known - set(ids)
            extra_units = set(ids) - known
            coverage_failures.append(f"{query['id']}: missing={len(missing_units)} extra={len(extra_units)}")
        if any(not isinstance(row["grade"], int) or not 0 <= row["grade"] <= 3 for row in rows):
            coverage_failures.append(f"{query['id']}: grade out of range")
    check(
        not coverage_failures,
        "every query covers every unit exactly once",
        "; ".join(coverage_failures[:3]) if coverage_failures else f"{len(qrels['queries'])} queries",
    )

    # --- 6. per-query answer and decoy shape -----------------------------
    path_of = {unit["unit_id"]: unit["path"] for unit in units}
    shape_failures: list[str] = []
    for query in qrels["queries"]:
        rows = query["judgments"]
        answers = [row for row in rows if row["grade"] >= 2]
        decoys = [row for row in rows if row["grade"] <= 1]
        if not 2 <= len(answers) <= 4:
            shape_failures.append(f"{query['id']}: {len(answers)} answers (need 2-4)")
        answer_files = {path_of[row["unit_id"]] for row in answers}
        same_file_decoys = [row for row in decoys if path_of[row["unit_id"]] in answer_files]
        if len(same_file_decoys) < 2:
            shape_failures.append(f"{query['id']}: {len(same_file_decoys)} co-located decoys (need 2)")
    check(
        not shape_failures,
        "queries have 2-4 answers and >=2 co-located decoys",
        "; ".join(shape_failures[:3]) if shape_failures else "all queries shaped",
    )

    check(
        qrels.get("judgment_status") == "adjudicated",
        "qrels are adjudicated",
        f"status={qrels.get('judgment_status')!r}",
    )

    # --- 7. build ---------------------------------------------------------
    build = subprocess.run(
        ["go", "build", "./..."],
        cwd=FIXTURE,
        capture_output=True,
        text=True,
        timeout=180,
    )
    build_detail = "clean" if build.returncode == 0 else (build.stderr.strip().splitlines() or ["failed"])[-1]
    check(build.returncode == 0, "go build ./... passes", build_detail)

    # --- 8. git status ----------------------------------------------------
    status = subprocess.run(
        ["git", "status", "--porcelain"],
        cwd=ROOT,
        capture_output=True,
        text=True,
        timeout=60,
    )
    entries = [line for line in status.stdout.splitlines() if line.strip()]
    print("\ngit status --porcelain:")
    for line in entries:
        print(f"  {line}")

    fixture_rel = FIXTURE.relative_to(ROOT).as_posix()
    tool_rel = TOOL.relative_to(ROOT).as_posix()
    verifier_rel = VERIFIER.relative_to(ROOT).as_posix()
    ablation_rel = (ROOT / "scripts" / "run_go_multichunk_ablation.py").relative_to(ROOT).as_posix()
    expected = {fixture_rel, tool_rel, verifier_rel, ablation_rel}

    def is_expected(path: str) -> bool:
        stripped = path.rstrip("/")
        for wanted in expected:
            if stripped == wanted:
                return True
            if wanted.startswith(stripped + "/"):
                return True
            if stripped.startswith(wanted + "/"):
                return True
        return False

    def is_tracked(root: str) -> bool:
        tracked = subprocess.run(
            ["git", "ls-files", "--", root],
            cwd=ROOT,
            capture_output=True,
            text=True,
            timeout=60,
        )
        return bool(tracked.stdout.strip())

    tracked_roots = {root for root in expected if is_tracked(root)}
    ours: list[str] = []
    unrelated: list[str] = []
    deletions: list[str] = []
    for line in entries:
        code = line[:2]
        path = line[3:].strip()
        if path.startswith('"') and path.endswith('"'):
            path = path[1:-1]
        if is_expected(path):
            if "D" in code:
                deletions.append(line)
            else:
                ours.append(path)
        else:
            unrelated.append(line)

    covered = set(tracked_roots)
    for path in ours:
        stripped = path.rstrip("/")
        for wanted in expected:
            if stripped == wanted or wanted.startswith(stripped + "/") or stripped.startswith(wanted + "/"):
                covered.add(wanted)
    uncovered = sorted(expected - covered)
    check(
        not deletions,
        "expected fixture paths were not deleted",
        "; ".join(deletions) if deletions else "none",
    )
    check(
        not uncovered,
        "every expected fixture path is tracked or newly added",
        ", ".join(uncovered) if uncovered else f"{len(covered)} roots",
    )
    print(f"INFO  unrelated working-tree entries: {len(unrelated)} (reported, not attributed to this fixture)")
    if unrelated:
        for line in unrelated:
            print(f"  {line}")

    # --- summary ----------------------------------------------------------
    passed = sum(1 for ok, _ in results if ok)
    total = len(results)
    print(f"\nRESULT: {'PASS' if passed == total else 'FAIL'} ({passed}/{total} checks)")
    return 0 if passed == total else 1


if __name__ == "__main__":
    sys.exit(main())
