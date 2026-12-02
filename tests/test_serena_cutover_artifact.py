"""Rollback-artifact coverage for the Serena cutover (#289)."""
from __future__ import annotations

import hashlib
import io
import json
import os
import pathlib
import subprocess
import tarfile

import pytest

from engram.deploy import serena_cutover_artifact as artifact


def _write(path: pathlib.Path, text: str = "marker = 1\n") -> pathlib.Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)
    return path


def _home(tmp_path: pathlib.Path, *, editable: bool = True) -> pathlib.Path:
    home = tmp_path / "engram"
    _write(home / "venv/bin/engram-serena-multiplex", "#!/bin/sh\nexit 0\n")
    _write(home / "scripts/serena-launchd-supervisor.py")
    if editable:
        source = home / "editable-src/engram/pipeline"
        for module in artifact.MODULE_NAMES:
            _write(source / f"{module}.py", f"# editable {module}\n")
        mapping = {
            name: str((source / f"{name}.py").resolve())
            for name in artifact.MODULE_NAMES
        }
        python = home / "venv/bin/python"
        python.parent.mkdir(parents=True, exist_ok=True)
        python.write_text("#!/bin/sh\nprintf '%s\\n' " + json.dumps(json.dumps(mapping)) + "\n")
        python.chmod(0o755)
    else:
        for module in artifact.MODULE_NAMES:
            _write(
                home
                / "venv/lib/python3.13/site-packages/engram/pipeline"
                / f"{module}.py",
                f"# site-packages {module}\n",
            )
    return home


def _repo(tmp_path: pathlib.Path) -> pathlib.Path:
    repo = tmp_path / "repo"
    _write(
        repo / "launchd/io.vectorize.serena-multiplex.kubernaut-family.plist",
        "<plist><string>serena-launchd-supervisor.py</string></plist>",
    )
    _write(
        repo / "launchd/io.vectorize.serena-multiplex.koku-family.plist",
        "<plist/>",
    )
    _write(
        repo / "systemd/engram-serena-multiplex-kubernaut-family.service",
        "[Unit]\n",
    )
    return repo


def _user_home(tmp_path: pathlib.Path) -> pathlib.Path:
    home = tmp_path / "user"
    _write(
        home / "Library/LaunchAgents/io.vectorize.serena-multiplex.kubernaut-family.plist",
        "<plist><!-- deployed --></plist>",
    )
    _write(
        home / "Library/LaunchAgents/io.vectorize.serena-liveness.kubernaut-family.plist",
        "<plist/>",
    )
    _write(
        home / ".config/systemd/user/engram-serena-multiplex-kubernaut-family.service",
        "[Unit]\n",
    )
    return home


def _create(tmp_path: pathlib.Path, home=None, repo=None, **kwargs) -> pathlib.Path:
    return artifact.create_artifact(
        home or _home(tmp_path),
        repo or _repo(tmp_path),
        tmp_path / "artifacts",
        name=kwargs.pop("name", "rollback.tar.gz"),
        user_home=kwargs.pop("user_home", _user_home(tmp_path)),
        **kwargs,
    )


def test_create_verify_and_restore_round_trips_the_python_artifact(
    tmp_path: pathlib.Path,
) -> None:
    archive = _create(tmp_path)

    assert archive.is_file()
    manifest = artifact.verify_artifact(archive)
    paths = {entry["path"] for entry in manifest["members"]}
    assert "venv/bin/engram-serena-multiplex" in paths
    assert "scripts/serena-launchd-supervisor.py" in paths
    assert "modules/engram/pipeline/serena_multiplex.py" in paths
    assert "repo/launchd/io.vectorize.serena-multiplex.kubernaut-family.plist" in paths
    assert (
        "deployed/Library/LaunchAgents/"
        "io.vectorize.serena-multiplex.kubernaut-family.plist" in paths
    )

    restored = tmp_path / "restored"
    artifact.restore_artifact(archive, restored, rehearse=True)

    for relative in paths:
        assert (restored / relative).is_file(), relative


def test_editable_install_archives_the_source_modules_not_site_packages(
    tmp_path: pathlib.Path,
) -> None:
    home = _home(tmp_path, editable=True)
    _write(
        home / "venv/lib/python3.13/site-packages/engram/pipeline/serena_multiplex.py",
        "# stale site-packages copy\n",
    )

    archive = _create(tmp_path, home=home)

    with tarfile.open(archive, "r:gz") as tar:
        member = tar.extractfile("modules/engram/pipeline/serena_multiplex.py")
        assert member is not None
        assert b"editable serena_multiplex" in member.read()


def test_non_editable_install_falls_back_to_site_packages(
    tmp_path: pathlib.Path,
) -> None:
    home = _home(tmp_path, editable=False)
    repo = _repo(tmp_path)
    _write(
        repo / "src/engram/pipeline/serena_multiplex.py",
        "# stale repo copy\n",
    )
    archive = _create(tmp_path, home=home, repo=repo)

    with tarfile.open(archive, "r:gz") as tar:
        member = tar.extractfile("modules/engram/pipeline/serena_multiplex.py")
        assert member is not None
        assert b"site-packages serena_multiplex" in member.read()


def test_create_fails_closed_when_a_required_input_is_missing(
    tmp_path: pathlib.Path,
) -> None:
    home = _home(tmp_path)
    (home / "venv/bin/engram-serena-multiplex").unlink()

    with pytest.raises(FileNotFoundError, match="required rollback input missing"):
        _create(tmp_path, home=home)


def test_create_fails_closed_when_the_launcher_is_missing(
    tmp_path: pathlib.Path,
) -> None:
    home = _home(tmp_path)
    (home / "scripts/serena-launchd-supervisor.py").unlink()

    with pytest.raises(FileNotFoundError, match="serena-launchd-supervisor"):
        _create(tmp_path, home=home)


def test_verify_rejects_a_digest_mismatch(tmp_path: pathlib.Path) -> None:
    archive = _create(tmp_path)
    tampered = tmp_path / "tampered.tar.gz"
    with tarfile.open(archive, "r:gz") as source, tarfile.open(
        tampered, "w:gz"
    ) as target:
        for member in source.getmembers():
            data = source.extractfile(member).read() if member.isfile() else b""
            if member.name == "venv/bin/engram-serena-multiplex":
                data = b"changed"
            info = tarfile.TarInfo(member.name)
            info.size = len(data)
            target.addfile(info, io.BytesIO(data))

    with pytest.raises(ValueError, match="digest mismatch"):
        artifact.verify_artifact(tampered)


def test_verify_anchors_to_an_external_sha256(tmp_path: pathlib.Path) -> None:
    archive = _create(tmp_path)
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()

    artifact.verify_artifact(archive, expected_sha256=digest)
    with pytest.raises(ValueError, match="archive digest mismatch"):
        artifact.verify_artifact(archive, expected_sha256="0" * 64)


def test_restore_rejects_path_traversal_members(tmp_path: pathlib.Path) -> None:
    archive = tmp_path / "evil.tar.gz"
    manifest = {
        "version": 1,
        "members": [{"path": "../escape", "sha256": hashlib.sha256(b"x").hexdigest()}],
    }
    with tarfile.open(archive, "w:gz") as tar:
        data = json.dumps(manifest).encode()
        info = tarfile.TarInfo(artifact.MANIFEST_NAME)
        info.size = len(data)
        tar.addfile(info, io.BytesIO(data))
        evil = tarfile.TarInfo("../escape")
        evil.size = 1
        tar.addfile(evil, io.BytesIO(b"x"))

    with pytest.raises(ValueError, match="unsafe archive member"):
        artifact.restore_artifact(archive, tmp_path / "restored")


def test_manifest_pins_every_archived_byte(tmp_path: pathlib.Path) -> None:
    archive = _create(tmp_path)
    manifest = artifact.read_manifest(archive)

    for entry in manifest["members"]:
        assert len(entry["sha256"]) == 64
        int(entry["sha256"], 16)


def test_extra_home_glob_is_archived_for_deployment_overrides(
    tmp_path: pathlib.Path,
) -> None:
    home = _home(tmp_path)
    _write(home / "extra/custom-launcher.sh", "#!/bin/sh\n")
    archive = _create(tmp_path, home=home, extra_home=["extra/*.sh"])

    paths = {entry["path"] for entry in artifact.read_manifest(archive)["members"]}
    assert "extra/custom-launcher.sh" in paths


def test_read_manifest_rejects_missing_or_unsupported_manifests(
    tmp_path: pathlib.Path,
) -> None:
    without = tmp_path / "without.tar.gz"
    with tarfile.open(without, "w:gz") as tar:
        data = b"x"
        info = tarfile.TarInfo("file")
        info.size = len(data)
        tar.addfile(info, io.BytesIO(data))
    with pytest.raises(ValueError, match="has no rollback-manifest"):
        artifact.read_manifest(without)

    unsupported = tmp_path / "unsupported.tar.gz"
    with tarfile.open(unsupported, "w:gz") as tar:
        payload = json.dumps({"version": 99, "members": [{"path": "x", "sha256": "0"}]})
        data = payload.encode()
        info = tarfile.TarInfo(artifact.MANIFEST_NAME)
        info.size = len(data)
        tar.addfile(info, io.BytesIO(data))
    with pytest.raises(ValueError, match="unsupported manifest version"):
        artifact.read_manifest(unsupported)


def test_verify_rejects_unexpected_archive_members(tmp_path: pathlib.Path) -> None:
    archive = _create(tmp_path)
    changed = tmp_path / "changed.tar.gz"
    with tarfile.open(archive, "r:gz") as source, tarfile.open(changed, "w:gz") as target:
        for member in source.getmembers():
            data = source.extractfile(member).read() if member.isfile() else b""
            info = tarfile.TarInfo(member.name)
            info.size = len(data)
            target.addfile(info, io.BytesIO(data))
        extra = tarfile.TarInfo("unexpected")
        extra.size = 1
        target.addfile(extra, io.BytesIO(b"x"))

    with pytest.raises(ValueError, match="membership mismatch"):
        artifact.verify_artifact(changed)


def test_restore_rejects_an_archive_without_the_launcher(
    tmp_path: pathlib.Path,
) -> None:
    archive = _create(tmp_path)
    changed = tmp_path / "no-launcher.tar.gz"
    manifest = artifact.read_manifest(archive)
    manifest["members"] = [
        entry
        for entry in manifest["members"]
        if entry["path"] != "scripts/serena-launchd-supervisor.py"
    ]
    with tarfile.open(archive, "r:gz") as source, tarfile.open(changed, "w:gz") as target:
        manifest_data = json.dumps(manifest).encode()
        info = tarfile.TarInfo(artifact.MANIFEST_NAME)
        info.size = len(manifest_data)
        target.addfile(info, io.BytesIO(manifest_data))
        for member in source.getmembers():
            if member.name == artifact.MANIFEST_NAME:
                continue
            if member.name == "scripts/serena-launchd-supervisor.py":
                continue
            data = source.extractfile(member).read()
            copy = tarfile.TarInfo(member.name)
            copy.size = len(data)
            target.addfile(copy, io.BytesIO(data))

    with pytest.raises(ValueError, match="no Serena launcher"):
        artifact.restore_artifact(changed, tmp_path / "restored")


def test_cli_create_verify_restore_with_anchor(tmp_path: pathlib.Path, capsys) -> None:
    home = _home(tmp_path)
    repo = _repo(tmp_path)
    user_home = _user_home(tmp_path)
    destination = tmp_path / "artifacts"

    assert (
        artifact.main(
            [
                "create",
                "--home",
                str(home),
                "--user-home",
                str(user_home),
                "--repo",
                str(repo),
                "--dest",
                str(destination),
                "--name",
                "rollback.tar.gz",
            ]
        )
        == 0
    )
    out = capsys.readouterr().out
    archive = destination / "rollback.tar.gz"
    digest = next(
        line.split("=", 1)[1] for line in out.splitlines() if line.startswith("sha256=")
    )

    assert artifact.main(["verify", "--artifact", str(archive), "--sha256", digest]) == 0
    assert "verified" in capsys.readouterr().out

    restored = tmp_path / "restored-cli"
    assert (
        artifact.main(
            [
                "restore",
                "--artifact",
                str(archive),
                "--home",
                str(restored),
                "--sha256",
                digest,
                "--rehearse",
            ]
        )
        == 0
    )
    assert "restored" in capsys.readouterr().out


def test_repo_ref_recovers_templates_deleted_by_the_cutover_commit(
    tmp_path: pathlib.Path,
) -> None:
    repo = _repo(tmp_path)
    env = {
        "GIT_AUTHOR_NAME": "test",
        "GIT_AUTHOR_EMAIL": "test@example.com",
        "GIT_COMMITTER_NAME": "test",
        "GIT_COMMITTER_EMAIL": "test@example.com",
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
    }
    run = lambda *args: subprocess.run(  # noqa: E731 - tiny test helper
        ["git", "-C", str(repo), *args],
        check=True,
        capture_output=True,
        env=env,
    )
    run("init")
    run("add", ".")
    run("commit", "-m", "pre-cutover templates")
    head = run("rev-parse", "HEAD").stdout.decode().strip()
    for relative in artifact.REQUIRED_REPO_FILES + artifact.OPTIONAL_REPO_FILES:
        (repo / relative).unlink()

    archive = _create(tmp_path, repo=repo, repo_ref=head)

    paths = {entry["path"] for entry in artifact.read_manifest(archive)["members"]}
    for relative in artifact.REQUIRED_REPO_FILES:
        assert f"repo/{relative}" in paths
