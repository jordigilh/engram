#!/usr/bin/env python3
"""Isolated native -> Python -> native ingestion rollback rehearsal (#274).

Runs the deployed native binary and the deployed Python flow against the same
temporary docs tree, the same loopback Hindsight capture server, and a
disposable Postgres database. Nothing in the live deployment or banks is
touched.

The harness verifies:
- both implementations emit the same stable document IDs;
- same-ID content hashes match (Hindsight replace, not duplicate);
- no document ID appears twice in one run;
- the native roll-forward emits no retains for unchanged files.

Run with the deployed Python flow interpreter, which must import cocoindex:

    ~/.engram/venv/bin/python scripts/rehearse_ingestion_rollback.py \
        --work-dir /tmp/engram-rollback-rehearsal \
        --output docs/audits/2026-12-01-274-rollback-rehearsal.json
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import shutil
import subprocess
import sys
import time
from typing import Any

ROOT = pathlib.Path(__file__).resolve().parents[1]
ORACLE_DIR = ROOT / "rust" / "crates" / "engram-ingest" / "fixtures"
if str(ORACLE_DIR) not in sys.path:
    sys.path.insert(0, str(ORACLE_DIR))
from docs_shadow_oracle import CaptureServer, toml_string  # noqa: E402

DEFAULT_DSN = "postgresql://hindsight:hindsight@localhost:5432/engram_ingest_test"
TRUNCATE = """
SET engram_ingest.audit_retention = 'on';
TRUNCATE engram_ingest.leases, engram_ingest.jobs, engram_ingest.tombstones,
         engram_ingest.chunks, engram_ingest.documents, engram_ingest.issue_cursors,
         engram_ingest.transcript_windows, engram_ingest.transcript_watermarks,
         engram_ingest.sources RESTART IDENTITY CASCADE;
RESET engram_ingest.audit_retention;
"""


def run(command: list[str], *, env: dict[str, str], timeout: int = 1800) -> None:
    completed = subprocess.run(command, cwd=ROOT, env=env, text=True, capture_output=True, timeout=timeout)
    if completed.returncode:
        raise SystemExit(
            f"command failed ({completed.returncode}): {' '.join(command)}\n"
            f"stdout:\n{completed.stdout[-4000:]}\n"
            f"stderr:\n{completed.stderr[-4000:]}"
        )


def write_tree(root: pathlib.Path) -> None:
    (root / "guide").mkdir(parents=True)
    (root / "README.md").write_text(
        "# Rollback rehearsal\n\n"
        "This document exercises native and Python document chunking.\n\n"
        "## Stable identity\n\n"
        "Both implementations must emit the same document IDs.\n",
        encoding="utf-8",
    )
    (root / "guide" / "operations.md").write_text(
        "# Operations\n\n"
        "## Retain and delete\n\n"
        "A source deletion must tombstone the corresponding documents.\n\n"
        "## Watermarks\n\n"
        "Transcript watermarks are not part of this docs rehearsal.\n",
        encoding="utf-8",
    )
    (root / "pdf").mkdir()
    shutil.copy2(
        ROOT / "rust/crates/engram-ingest/fixtures/pdf/corpus/delimiters.pdf",
        root / "pdf" / "sample.pdf",
    )


def write_config(path: pathlib.Path, root: pathlib.Path, server_url: str, dsn: str, db: pathlib.Path) -> None:
    path.write_text(
        "\n".join(
            [
                "[defaults]",
                f"hindsight_url = {toml_string(server_url)}",
                f"pg_dsn = {toml_string(dsn)}",
                "scan_interval_seconds = 1",
                "concurrency = 1",
                "",
                "[projects.rollback]",
                'docs_bank = "rollback-rehearsal-docs"',
                "docs_live = false",
                "",
                "[projects.rollback.paths]",
                f"cocoindex_db = {toml_string(str(db))}",
                "",
                "[[projects.rollback.sources]]",
                'tag = "rollback-rehearsal"',
                f"root = {toml_string(str(root))}",
                'docs_include = ["**/*.md"]',
                "",
                "[[projects.rollback.sources]]",
                'tag = "rollback-rehearsal-pdf"',
                f"root = {toml_string(str(root))}",
                'docs_include = ["**/*.pdf"]',
                'document_format = "pdf"',
                "",
            ]
        ),
        encoding="utf-8",
    )


def display_path(path: str) -> str:
    resolved = pathlib.Path(path).resolve()
    try:
        return "~/" + resolved.relative_to(pathlib.Path.home()).as_posix()
    except ValueError:
        return resolved.name


def retains(records: list[dict[str, Any]]) -> dict[str, str]:
    """Map document_id -> content sha256, rejecting duplicate IDs in one run."""
    result: dict[str, str] = {}
    for record in records:
        for item in [record["item"]]:
            document_id = item.get("document_id")
            if not document_id:
                raise SystemExit("retain without document_id")
            digest = hashlib.sha256(item["content"].encode("utf-8")).hexdigest()
            if document_id in result:
                raise SystemExit(f"duplicate document_id in one run: {document_id}")
            result[document_id] = digest
    return result


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--work-dir", type=pathlib.Path, required=True)
    parser.add_argument("--output", type=pathlib.Path, required=True)
    parser.add_argument(
        "--native-binary",
        type=pathlib.Path,
        default=pathlib.Path.home() / ".engram" / "bin" / "engram-ingest",
    )
    parser.add_argument(
        "--database-url",
        default=os.environ.get("ENGRAM_INGEST_TEST_DATABASE_URL", DEFAULT_DSN),
    )
    parser.add_argument("--python", default=sys.executable)
    parser.add_argument(
        "--allow-truncate",
        action="store_true",
        help="allow truncating an existing *_test database before the rehearsal",
    )
    args = parser.parse_args()

    database = args.database_url.rsplit("/", 1)[-1].split("?", 1)[0]
    if not database.endswith("_test"):
        raise SystemExit(f"refusing to touch a database not ending in _test: {database!r}")
    if not args.allow_truncate:
        raise SystemExit("refusing to truncate an existing test database without --allow-truncate")

    work = args.work_dir.resolve()
    if work.exists():
        raise SystemExit(f"work directory already exists: {work}")
    work.mkdir(parents=True)
    docs = work / "docs"
    write_tree(docs)

    exists = subprocess.run(
        [
            "psql",
            args.database_url,
            "-tAc",
            "SELECT to_regclass('engram_ingest.sources') IS NOT NULL",
        ],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    if exists == "t":
        subprocess.run(
            ["psql", args.database_url, "-v", "ON_ERROR_STOP=1", "-c", TRUNCATE],
            check=True,
            capture_output=True,
            text=True,
        )

    server = CaptureServer()
    server.start()
    try:
        config = work / "projects.toml"
        write_config(config, docs, server.url, args.database_url, work / "cocoindex.db")
        env = dict(os.environ)
        env.update(
            {
                "HINDSIGHT_URL": server.url,
                "COCOINDEX_PG_URL": args.database_url,
                "ENGRAM_PROJECTS_CONFIG": str(config),
                "PYTHONPATH": str(ROOT / "src"),
            }
        )

        timings: dict[str, float] = {}
        marks: dict[str, int] = {}
        marks["native_before"] = len(server.records)
        started = time.monotonic()
        run(
            [
                str(args.native_binary),
                "run",
                "--project",
                "rollback",
                "--config",
                str(config),
                "--once",
                "--drain-timeout",
                "120",
            ],
            env=env,
        )
        timings["native_initial"] = time.monotonic() - started
        marks["python_before"] = len(server.records)
        python_state = work / "cocoindex.db"
        if python_state.exists():
            shutil.move(str(python_state), str(work / "cocoindex.db.pre-rollback"))
        started = time.monotonic()
        run(
            [
                args.python,
                "-m",
                "engram.flows.configured",
                "--project",
                "rollback",
                "--config",
                str(config),
                "--mode",
                "backfill",
                "--apps",
                "docs",
            ],
            env=env,
        )
        timings["python_switchback"] = time.monotonic() - started
        marks["native_after"] = len(server.records)
        started = time.monotonic()
        run(
            [
                str(args.native_binary),
                "run",
                "--project",
                "rollback",
                "--config",
                str(config),
                "--once",
                "--drain-timeout",
                "120",
            ],
            env=env,
        )
        timings["native_rollforward"] = time.monotonic() - started

        native = retains(server.records[marks["native_before"] : marks["python_before"]])
        python = retains(server.records[marks["python_before"] : marks["native_after"]])
        rollforward = retains(server.records[marks["native_after"] :])
    finally:
        server.stop()

    if not native:
        raise SystemExit("native run emitted no retains")
    if not python:
        raise SystemExit("python run emitted no retains")
    missing_native = sorted(set(python) - set(native))
    missing_python = sorted(set(native) - set(python))
    if missing_native or missing_python:
        raise SystemExit(f"document ID sets differ: python-only={missing_native[:5]} native-only={missing_python[:5]}")
    changed = sorted(
        document_id for document_id in set(python) & set(native) if python[document_id] != native[document_id]
    )
    if changed:
        raise SystemExit(f"same-ID content changed across switch-back: {changed[:5]}")
    if rollforward:
        raise SystemExit(f"native roll-forward re-emitted unchanged IDs: {sorted(rollforward)[:5]}")

    version_code = (
        "import json,platform,cocoindex,sklearn;"
        "print(json.dumps({'python':platform.python_version(),"
        "'cocoindex':cocoindex.__version__,'sklearn':sklearn.__version__}))"
    )
    try:
        versions = json.loads(
            subprocess.check_output([args.python, "-c", version_code], text=True, stderr=subprocess.PIPE)
        )
    except (subprocess.CalledProcessError, json.JSONDecodeError) as error:
        raise SystemExit(f"cannot read versions from {args.python}: {error}")

    report = {
        "date": "2026-12-01",
        "source": "isolated loopback Hindsight capture; disposable Postgres",
        "native_binary": display_path(str(args.native_binary)),
        "python": display_path(args.python),
        "versions": versions,
        "documents": {
            "native_initial": len(native),
            "python_switchback": len(python),
            "native_rollforward": len(rollforward),
        },
        "checks": {
            "python_ids_equal_native": True,
            "same_id_content_matches": True,
            "no_duplicate_ids_per_run": True,
            "no_rollforward_reemit": True,
        },
        "timings_seconds": {key: round(value, 3) for key, value in timings.items()},
        "document_ids": sorted(native),
    }
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
