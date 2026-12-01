"""Cutover helper guard tests (issue #273 / G5).

These exercise the deployment scripts without touching a real launchd/systemd
domain: they use a temporary HOME and a fake native binary.
"""

from __future__ import annotations

import os
import pathlib
import stat
import subprocess
import sys

import pytest

REPO = pathlib.Path(__file__).resolve().parents[1]
CUTOVER = REPO / "scripts" / "engram-ingest-cutover.sh"
WRAPPER = REPO / "scripts" / "run-engram-ingest.sh"


def _run(*args: str, env: dict[str, str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["bash", str(CUTOVER), *args],
        capture_output=True,
        text=True,
        env=env,
        check=False,
    )


def _home(tmp_path: pathlib.Path) -> dict[str, str]:
    engram = tmp_path / ".engram"
    (engram / "bin").mkdir(parents=True)
    binary = engram / "bin" / "engram-ingest"
    binary.write_text("#!/bin/sh\nexit 0\n")
    binary.chmod(binary.stat().st_mode | stat.S_IXUSR)
    config = tmp_path / "projects.toml"
    config.write_text(
        """
[defaults]
pg_dsn = "postgresql://localhost/engram"

[projects.plain]
docs_bank = "plain-docs"

[[projects.plain.sources]]
tag = "repo"
root = "/tmp/plain"
docs_include = ["**/*.md"]

[projects.mirrored]
git_sync = true
docs_bank = "mirrored-docs"

[[projects.mirrored.sources]]
tag = "repo"
root = "/tmp/mirrored"
docs_include = ["**/*.md"]
"""
    )
    return {
        "HOME": str(tmp_path),
        "ENGRAM_HOME": str(engram),
        "ENGRAM_PROJECTS_CONFIG": str(config),
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
    }


def test_enable_refuses_to_start_beside_the_python_flow(tmp_path: pathlib.Path) -> None:
    result = _run("--project", "plain", "--enable", "--dry-run", env=_home(tmp_path))
    assert result.returncode != 0
    assert "second writer" in result.stderr


def test_invalid_project_name_is_rejected(tmp_path: pathlib.Path) -> None:
    result = _run("--project", "bad/name", "--render-only", "--dry-run", env=_home(tmp_path))
    assert result.returncode != 0
    assert "invalid project name" in result.stderr


def test_git_sync_block_is_rendered_only_for_an_enabled_project(
    tmp_path: pathlib.Path,
) -> None:
    env = _home(tmp_path)
    plain = _run("--project", "plain", "--render-only", "--dry-run", env=env)
    mirrored = _run("--project", "mirrored", "--render-only", "--dry-run", env=env)
    assert plain.returncode == 0, plain.stderr
    assert mirrored.returncode == 0, mirrored.stderr
    assert "--git-sync-project" not in plain.stdout
    assert "--git-sync-project" in mirrored.stdout


@pytest.mark.skipif(sys.platform != "darwin", reason="launchd retirement path")
def test_retirement_moves_the_plist_and_reports_the_real_backup(
    tmp_path: pathlib.Path,
) -> None:
    env = _home(tmp_path)
    agents = tmp_path / "Library" / "LaunchAgents"
    agents.mkdir(parents=True)
    label = "io.vectorize.cocoindex.example"
    (agents / f"{label}.plist").write_text("<plist/>")
    result = _run("--project", "plain", "--retire-python", label, env=env)
    assert result.returncode == 0, result.stderr
    assert not (agents / f"{label}.plist").exists()
    backups = list((tmp_path / ".engram" / "runtime").glob("plist-backups-*"))
    assert len(backups) == 1
    assert (backups[0] / f"{label}.plist").exists()
    assert str(backups[0] / f"{label}.plist") in result.stdout


def test_wrapper_exports_tokens_from_a_plain_config_env(tmp_path: pathlib.Path) -> None:
    engram = tmp_path / ".engram"
    (engram / "bin").mkdir(parents=True)
    (engram / "config.env").write_text("GITHUB_TOKEN=from-config-env\nJIRA_API_TOKEN=jira-env\n")
    binary = engram / "bin" / "engram-ingest"
    binary.write_text('#!/bin/sh\nprintf "%s|%s\\n" "$GITHUB_TOKEN" "$JIRA_API_TOKEN"\n')
    binary.chmod(binary.stat().st_mode | stat.S_IXUSR)
    env = {
        "HOME": str(tmp_path),
        "ENGRAM_HOME": str(engram),
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
    }
    result = subprocess.run(
        ["bash", str(WRAPPER), "--version"],
        capture_output=True,
        text=True,
        env=env,
        check=False,
    )
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip() == "from-config-env|jira-env"


@pytest.mark.skipif(sys.platform != "linux", reason="systemd retirement path")
def test_systemd_retirement_moves_the_unit_and_reports_the_real_backup(
    tmp_path: pathlib.Path,
) -> None:
    env = _home(tmp_path)
    units = tmp_path / ".config" / "systemd" / "user"
    units.mkdir(parents=True)
    unit = "io.vectorize.cocoindex.example.service"
    (units / unit).write_text("[Unit]\n")
    result = _run("--project", "plain", "--retire-python", "io.vectorize.cocoindex.example", env=env)
    assert result.returncode == 0, result.stderr
    assert not (units / unit).exists()
    backups = list((tmp_path / ".engram" / "runtime").glob("plist-backups-*"))
    assert len(backups) == 1
    assert (backups[0] / unit).exists()
    assert str(backups[0] / unit) in result.stdout


def test_home_override_repoints_the_default_config(tmp_path: pathlib.Path) -> None:
    engram = tmp_path / "custom-engram"
    (engram / "bin").mkdir(parents=True)
    binary = engram / "bin" / "engram-ingest"
    binary.write_text("#!/bin/sh\nexit 0\n")
    binary.chmod(binary.stat().st_mode | stat.S_IXUSR)
    (engram / "projects.toml").write_text(
        """
[projects.plain]
issues_bank = "plain-issues"

[[projects.plain.issue_sources]]
provider = "github"
repos = ["org/repo"]
"""
    )
    decoy = tmp_path / "decoy-engram"
    decoy.mkdir()
    (decoy / "projects.toml").write_text((engram / "projects.toml").read_text())
    env = {
        "HOME": str(tmp_path),
        "ENGRAM_HOME": str(decoy),
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
    }
    result = _run("--home", str(engram), "--project", "plain", "--render-only", "--dry-run", env=env)
    assert result.returncode == 0, result.stderr
    assert str(engram / "projects.toml") in result.stdout
    assert str(decoy / "projects.toml") not in result.stdout


def test_explicit_config_flag_wins_over_home(tmp_path: pathlib.Path) -> None:
    env = _home(tmp_path)
    explicit = tmp_path / "explicit.toml"
    explicit.write_text(pathlib.Path(env["ENGRAM_PROJECTS_CONFIG"]).read_text())
    env.pop("ENGRAM_PROJECTS_CONFIG", None)
    result = _run(
        "--home",
        str(tmp_path / "other-engram"),
        "--config",
        str(explicit),
        "--project",
        "plain",
        "--render-only",
        "--dry-run",
        env=env,
    )
    assert result.returncode == 0, result.stderr
    assert str(explicit) in result.stdout
    assert str(tmp_path / "other-engram" / "projects.toml") not in result.stdout


def test_render_only_cannot_retire_a_python_unit(tmp_path: pathlib.Path) -> None:
    result = _run(
        "--project",
        "plain",
        "--render-only",
        "--retire-python",
        "io.vectorize.cocoindex.example",
        env=_home(tmp_path),
    )
    assert result.returncode != 0
    assert "cannot retire" in result.stderr
