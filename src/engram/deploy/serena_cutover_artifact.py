#!/usr/bin/env python3
"""Create, verify, and rehearse the Python Serena rollback artifact (#289).

The cutover removes the Python multiplex launchd/systemd templates from a
fresh install. The last Python artifact must still be restorable during the
documented soak window, so the cutover starts by archiving:

* the installed ``engram-serena-multiplex`` console script and the Serena
  pipeline modules the deployed venv actually imports (editable and
  site-packages layouts are both supported),
* the live launchd/systemd multiplex/liveness definitions when present,
* the launcher script and the pre-cutover deployment templates, and
* a SHA-256 manifest of every archived file.

The archive is deliberately independent of the current repository: after the
cutover commit, ``docs/SERENA_MULTIPLEX_CUTOVER.md`` restores this file rather
than checking out deleted templates. ``verify`` rejects a corrupt or
path-traversing archive before anything is extracted, and can anchor the whole
archive to an externally recorded SHA-256.

Usage::

    python -m engram.deploy.serena_cutover_artifact create \
        --home ~/.engram --user-home ~ --repo . --repo-ref <pre-cutover-ref> \
        --dest ~/.engram/artifacts
    python -m engram.deploy.serena_cutover_artifact verify \
        --artifact <tar.gz> --sha256 <hex>
    python -m engram.deploy.serena_cutover_artifact restore \
        --artifact <tar.gz> --home /tmp/rollback-rehearsal --rehearse
"""
from __future__ import annotations

import argparse
import datetime as _datetime
import hashlib
import json
import os
import pathlib
import subprocess
import sys
import tarfile
import tempfile
from dataclasses import dataclass
from typing import Iterable, Sequence

MANIFEST_NAME = "rollback-manifest.json"
MODULE_NAMES = (
    "serena_multiplex",
    "serena_supervisor",
    "serena_workspaces",
    "serena_liveness",
    "zvec_policy",
)
MODULE_ARCHIVE_ROOT = "modules/engram/pipeline"
REQUIRED_HOME_FILES = [
    "venv/bin/engram-serena-multiplex",
]
LAUNCHER_PATH = "scripts/serena-launchd-supervisor.py"
LAUNCHER_MARKER = "serena-launchd-supervisor.py"
LIVE_LAUNCHD_PATTERNS = [
    "Library/LaunchAgents/io.vectorize.serena-multiplex.*.plist",
    "Library/LaunchAgents/io.vectorize.serena-liveness.*.plist",
]
LIVE_SYSTEMD_PATTERNS = [
    ".config/systemd/user/engram-serena-multiplex*.service",
    ".config/systemd/user/*serena-liveness*.service",
]
REQUIRED_REPO_FILES = [
    "launchd/io.vectorize.serena-multiplex.kubernaut-family.plist",
    "systemd/engram-serena-multiplex-kubernaut-family.service",
]
OPTIONAL_REPO_FILES = [
    "launchd/io.vectorize.serena-multiplex.koku-family.plist",
]


@dataclass(frozen=True)
class ArtifactMember:
    """One archived file and its content digest."""

    path: str
    source: pathlib.Path
    sha256: str


def _sha256_file(path: pathlib.Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _matches(root: pathlib.Path, pattern: str) -> list[pathlib.Path]:
    return sorted(path for path in root.glob(pattern) if path.is_file())


def _collect(
    root: pathlib.Path,
    patterns: Iterable[str],
    *,
    required: bool,
    label: str,
) -> list[tuple[pathlib.Path, str]]:
    collected: list[tuple[pathlib.Path, str]] = []
    for pattern in patterns:
        matches = _matches(root, pattern)
        if not matches and required:
            raise FileNotFoundError(f"required rollback input missing: {root / pattern}")
        for match in matches:
            collected.append((match, str(match.relative_to(root))))
    if required and not collected:
        raise FileNotFoundError(f"no required {label} files found under {root}")
    return collected


def _resolve_modules(
    home: pathlib.Path, repo: pathlib.Path
) -> dict[str, pathlib.Path]:
    """Resolve the modules the deployed venv actually imports.

    An editable install keeps only ``__editable__.engram-*.pth`` in
    site-packages; the module ``__file__`` points at the source checkout. A
    regular install points at site-packages. Asking the venv interpreter is
    the only reliable way to support both.
    """
    python = home / "venv/bin/python"
    if python.is_file():
        script = (
            "import importlib, json\n"
            f"names = {list(MODULE_NAMES)!r}\n"
            "print(json.dumps({\n"
            "    name: importlib.import_module('engram.pipeline.' + name).__file__\n"
            "    for name in names\n"
            "}))\n"
        )
        result = subprocess.run(
            [str(python), "-c", script],
            capture_output=True,
            text=True,
            check=False,
            env={**os.environ, "PYTHONPATH": ""},
        )
        if result.returncode == 0:
            try:
                resolved = json.loads(result.stdout)
            except json.JSONDecodeError:
                resolved = {}
            if all(isinstance(value, str) and value for value in resolved.values()):
                return {
                    name: pathlib.Path(resolved[name]).resolve()
                    for name in MODULE_NAMES
                }
    fallback: dict[str, pathlib.Path] = {}
    for name in MODULE_NAMES:
        candidates = [
            *_matches(home, f"venv/lib/python*/site-packages/engram/pipeline/{name}.py"),
            repo / "src/engram/pipeline" / f"{name}.py",
        ]
        match = next((candidate for candidate in candidates if candidate.is_file()), None)
        if match is None:
            raise FileNotFoundError(
                f"required rollback module not found: engram.pipeline.{name}"
            )
        fallback[name] = match.resolve()
    return fallback


def _stage_repo_ref(repo: pathlib.Path, ref: str, destination: pathlib.Path) -> None:
    """Materialize deleted templates from a pre-cutover git ref."""
    for pattern in [*REQUIRED_REPO_FILES, *OPTIONAL_REPO_FILES]:
        result = subprocess.run(
            ["git", "-C", str(repo), "show", f"{ref}:{pattern}"],
            capture_output=True,
            check=False,
        )
        if result.returncode != 0:
            continue
        target = destination / pattern
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(result.stdout)


def build_members(
    home: pathlib.Path,
    repo: pathlib.Path,
    *,
    user_home: pathlib.Path | None = None,
    extra_home: Sequence[str] = (),
    module_repo: pathlib.Path | None = None,
) -> list[ArtifactMember]:
    """Resolve every file that the rollback needs into archive members."""
    home_files = _collect(home, REQUIRED_HOME_FILES, required=True, label="rollback")
    launcher_files = _collect(
        home, [LAUNCHER_PATH], required=False, label="launcher"
    )
    home_files += launcher_files
    home_files += _collect(
        home, extra_home, required=False, label="extra rollback"
    )
    modules = _resolve_modules(home, module_repo or repo)
    repo_files = _collect(
        repo, REQUIRED_REPO_FILES, required=True, label="deployment template"
    )
    repo_files += _collect(
        repo, OPTIONAL_REPO_FILES, required=False, label="deployment template"
    )
    live_files: list[tuple[pathlib.Path, str]] = []
    if user_home is not None:
        live_files = _collect(
            user_home,
            [*LIVE_LAUNCHD_PATTERNS, *LIVE_SYSTEMD_PATTERNS],
            required=False,
            label="deployed service",
        )
    members: list[ArtifactMember] = []
    for source, relative in home_files:
        members.append(
            ArtifactMember(path=relative, source=source, sha256=_sha256_file(source))
        )
    for name, source in modules.items():
        members.append(
            ArtifactMember(
                path=f"{MODULE_ARCHIVE_ROOT}/{name}.py",
                source=source,
                sha256=_sha256_file(source),
            )
        )
    for source, relative in repo_files:
        members.append(
            ArtifactMember(
                path=f"repo/{relative}", source=source, sha256=_sha256_file(source)
            )
        )
    for source, relative in live_files:
        members.append(
            ArtifactMember(
                path=f"deployed/{relative}", source=source, sha256=_sha256_file(source)
            )
        )
    references_launcher = any(
        LAUNCHER_MARKER in member.source.read_text(errors="replace")
        for member in members
        if member.path.startswith(("repo/", "deployed/"))
    )
    if references_launcher and not launcher_files:
        raise FileNotFoundError(
            f"required rollback input missing: {home / LAUNCHER_PATH} "
            "(a deployed plist references it)"
        )
    return members


def create_artifact(
    home: pathlib.Path,
    repo: pathlib.Path,
    destination: pathlib.Path,
    *,
    name: str | None = None,
    user_home: pathlib.Path | None = None,
    extra_home: Sequence[str] = (),
    repo_ref: str | None = None,
    timestamp: str | None = None,
) -> pathlib.Path:
    """Archive the rollback inputs and write a verified SHA-256 manifest."""
    destination.mkdir(parents=True, exist_ok=True)
    created = timestamp or _datetime.datetime.now(_datetime.UTC).strftime(
        "%Y%m%dT%H%M%SZ"
    )
    archive = destination / (name or f"serena-python-rollback-{created}.tar.gz")
    with tempfile.TemporaryDirectory(prefix="engram-rollback-") as directory:
        staging = pathlib.Path(directory) / "repo"
        try:
            members = build_members(
                home, repo, user_home=user_home, extra_home=extra_home
            )
        except FileNotFoundError:
            if not repo_ref:
                raise
            _stage_repo_ref(repo, repo_ref, staging)
            members = build_members(
                home,
                staging,
                user_home=user_home,
                extra_home=extra_home,
                module_repo=repo,
            )
        manifest = {
            "version": 1,
            "created": created,
            "python_multiplex": True,
            "repo_ref": repo_ref,
            "members": [
                {"path": member.path, "sha256": member.sha256} for member in members
            ],
        }
        manifest_path = pathlib.Path(directory) / MANIFEST_NAME
        manifest_path.write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n")
        with tarfile.open(archive, "w:gz") as tar:
            tar.add(manifest_path, arcname=MANIFEST_NAME)
            for member in members:
                tar.add(member.source, arcname=member.path, recursive=False)
    return archive


def _archive_sha256(archive: pathlib.Path) -> str:
    return _sha256_file(archive)


def read_manifest(archive: pathlib.Path) -> dict:
    """Read and validate the manifest without extracting archive members."""
    with tarfile.open(archive, "r:gz") as tar:
        try:
            member = tar.getmember(MANIFEST_NAME)
        except KeyError as exc:
            raise ValueError(f"{archive} has no {MANIFEST_NAME}") from exc
        if not member.isfile():
            raise ValueError(f"{archive} has a non-file {MANIFEST_NAME}")
        extracted = tar.extractfile(member)
        if extracted is None:
            raise ValueError(f"{archive} has an unreadable {MANIFEST_NAME}")
        manifest = json.loads(extracted.read())
    if manifest.get("version") != 1:
        raise ValueError(f"{archive} has an unsupported manifest version")
    entries = manifest.get("members")
    if not isinstance(entries, list) or not entries:
        raise ValueError(f"{archive} manifest has no members")
    return manifest


def _member_path(member: tarfile.TarInfo) -> pathlib.PurePosixPath:
    path = pathlib.PurePosixPath(member.name)
    if path.is_absolute() or ".." in path.parts:
        raise ValueError(f"unsafe archive member path: {member.name}")
    return path


def verify_artifact(archive: pathlib.Path, expected_sha256: str | None = None) -> dict:
    """Verify the archive shape, safety, and every recorded digest.

    ``expected_sha256`` anchors the whole archive to a value recorded outside
    it (the runbook's SHA256SUMS file). Without it, an archive could be
    replaced together with its internal manifest.
    """
    if expected_sha256 is not None:
        actual = _archive_sha256(archive)
        if actual.lower() != expected_sha256.strip().lower():
            raise ValueError(
                f"archive digest mismatch: expected {expected_sha256}, got {actual}"
            )
    manifest = read_manifest(archive)
    expected = {entry["path"]: entry["sha256"] for entry in manifest["members"]}
    with tarfile.open(archive, "r:gz") as tar:
        actual_members = {}
        for member in tar.getmembers():
            _member_path(member)
            if member.name == MANIFEST_NAME:
                continue
            if not member.isfile():
                raise ValueError(f"unexpected non-file archive member: {member.name}")
            actual_members[member.name] = member
        missing = sorted(set(expected) - set(actual_members))
        unexpected = sorted(set(actual_members) - set(expected))
        if missing or unexpected:
            raise ValueError(
                f"archive membership mismatch: missing={missing}, unexpected={unexpected}"
            )
        for name, expected_digest in expected.items():
            extracted = tar.extractfile(actual_members[name])
            if extracted is None:
                raise ValueError(f"cannot read archive member {name}")
            digest = hashlib.sha256(extracted.read()).hexdigest()
            if digest != expected_digest:
                raise ValueError(f"digest mismatch for archive member {name}")
    return manifest


def _rehearse(destination: pathlib.Path) -> None:
    """Import every restored module from the artifact, not the live checkout."""
    module_root = destination / MODULE_ARCHIVE_ROOT
    script = (
        "import pathlib, sys\n"
        f"root = pathlib.Path({str(module_root)!r}).resolve()\n"
        "sys.path.insert(0, str(root.parents[1]))\n"
        f"names = {list(MODULE_NAMES)!r}\n"
        "for name in names:\n"
        "    module = __import__('engram.pipeline.' + name, fromlist=['*'])\n"
        "    path = pathlib.Path(module.__file__).resolve()\n"
        "    assert path.is_relative_to(root.parents[1]), (name, path)\n"
        "    print(name, path)\n"
    )
    environment = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "PYTHONPATH": ""}
    subprocess.run(
        [sys.executable, "-S", "-c", script],
        check=True,
        env=environment,
        timeout=60,
    )


def restore_artifact(
    archive: pathlib.Path,
    destination: pathlib.Path,
    *,
    rehearse: bool = False,
    expected_sha256: str | None = None,
) -> dict:
    """Safely extract a verified archive; optionally run an isolated import."""
    manifest = verify_artifact(archive, expected_sha256=expected_sha256)
    destination.mkdir(parents=True, exist_ok=True)
    with tarfile.open(archive, "r:gz") as tar:
        for member in tar.getmembers():
            if member.name == MANIFEST_NAME:
                continue
            _member_path(member)
            tar.extract(member, path=destination, filter="data")
    script = destination / "venv/bin/engram-serena-multiplex"
    launcher = destination / LAUNCHER_PATH
    if not script.is_file():
        raise ValueError("restored artifact has no multiplex console script")
    deployed_files = [
        path
        for root in (destination / "repo", destination / "deployed")
        if root.exists()
        for path in root.rglob("*")
        if path.is_file()
    ]
    if any(
        LAUNCHER_MARKER in path.read_text(errors="replace")
        for path in deployed_files
    ) and not launcher.is_file():
        raise ValueError("restored artifact has no Serena launcher script")
    if rehearse:
        _rehearse(destination)
    return manifest


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    create = subparsers.add_parser("create", help="archive the rollback inputs")
    create.add_argument("--home", type=pathlib.Path, default=pathlib.Path.home() / ".engram")
    create.add_argument("--user-home", type=pathlib.Path, default=pathlib.Path.home())
    create.add_argument("--repo", type=pathlib.Path, default=pathlib.Path.cwd())
    create.add_argument("--dest", type=pathlib.Path, required=True)
    create.add_argument("--name")
    create.add_argument(
        "--repo-ref",
        help="Pre-cutover git ref to read deleted launchd/systemd templates from.",
    )
    create.add_argument(
        "--extra-home",
        action="append",
        default=[],
        help="Additional path glob under --home to archive.",
    )

    verify = subparsers.add_parser("verify", help="verify an artifact manifest")
    verify.add_argument("--artifact", type=pathlib.Path, required=True)
    verify.add_argument("--sha256", help="External archive SHA-256 to anchor.")

    restore = subparsers.add_parser("restore", help="restore an artifact")
    restore.add_argument("--artifact", type=pathlib.Path, required=True)
    restore.add_argument("--home", type=pathlib.Path, required=True)
    restore.add_argument("--sha256", help="External archive SHA-256 to anchor.")
    restore.add_argument("--rehearse", action="store_true")

    args = parser.parse_args(argv)
    if args.command == "create":
        archive = create_artifact(
            args.home,
            args.repo,
            args.dest,
            name=args.name,
            user_home=args.user_home,
            extra_home=args.extra_home,
            repo_ref=args.repo_ref,
        )
        manifest = verify_artifact(archive)
        print(f"created {archive} ({len(manifest['members'])} members)")
        print(f"sha256={_archive_sha256(archive)}")
        return 0
    if args.command == "verify":
        manifest = verify_artifact(args.artifact, expected_sha256=args.sha256)
        print(f"verified {args.artifact} ({len(manifest['members'])} members)")
        return 0
    manifest = restore_artifact(
        args.artifact,
        args.home,
        rehearse=args.rehearse,
        expected_sha256=args.sha256,
    )
    print(f"restored {args.artifact} to {args.home} ({len(manifest['members'])} members)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
