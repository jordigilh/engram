"""Deployment-topology guards for the Serena cutover (#289).

The final topology is: MCP client -> Rust engram-mcp (:8898) -> one Serena
process per workspace. A fresh install must not create a Python multiplex or a
standalone liveness watchdog job. The legacy URL relay stays documented as the
rollback path only.
"""
from __future__ import annotations

import pathlib
import re
import tomllib

REPO_ROOT = pathlib.Path(__file__).parents[1]
FRESH_INSTALL_DOCS = [
    REPO_ROOT / "docs" / "INSTALL.md",
    REPO_ROOT / "docs" / "INSTALL-linux.md",
    REPO_ROOT / "docs" / "NEW_PROJECT_SETUP.md",
    REPO_ROOT / "docs" / "OPENCODE.md",
    REPO_ROOT / "docs" / "RUNTIME_IMAGE.md",
    REPO_ROOT / "docs" / "README.md",
    REPO_ROOT / "docs" / "native-instances.toml.example",
    REPO_ROOT / "docs" / "runtime-instances.toml.example",
    REPO_ROOT / "docs" / "runtime-kubernaut.toml.example",
]
REMOVED_JOB_LABELS = (
    "io.vectorize.serena-multiplex",
    "io.vectorize.serena-liveness",
)
REMOVED_FILENAME_MARKERS = (
    "io.vectorize.serena-multiplex",
    "io.vectorize.serena-liveness",
    "engram-serena-multiplex-",
    "engram-serena-liveness-",
)


def _templates() -> list[pathlib.Path]:
    return sorted(
        path
        for directory in ("launchd", "systemd")
        for path in (REPO_ROOT / directory).iterdir()
        if path.is_file()
    )


def _launchd_program_arguments(template: pathlib.Path) -> list[str]:
    text = re.sub(r"<!--.*?-->", "", template.read_text(), flags=re.DOTALL)
    match = re.search(
        r"<key>ProgramArguments</key>\s*<array>(.*?)</array>",
        text,
        flags=re.DOTALL,
    )
    assert match is not None
    return re.findall(r"<string>(.*?)</string>", match.group(1))


def _template_violations(template: pathlib.Path) -> list[str]:
    violations = [
        marker for marker in REMOVED_FILENAME_MARKERS if marker in template.name
    ]
    text = template.read_text()
    violations.extend(
        label for label in REMOVED_JOB_LABELS if f"<string>{label}" in text
    )
    if "serena_multiplex" in text or "serena_liveness" in text:
        violations.append("python module entrypoint")
    return violations


def test_no_python_multiplex_or_liveness_job_template_ships() -> None:
    for template in _templates():
        assert _template_violations(template) == [], template


def test_topology_guard_rejects_a_reintroduced_systemd_unit(
    tmp_path: pathlib.Path,
) -> None:
    unit = tmp_path / "engram-serena-liveness-kubernaut-family.service"
    unit.write_text(
        "[Service]\nExecStart=/home/user/.engram/venv/bin/python "
        "-m engram.pipeline.serena_liveness --url http://127.0.0.1:8892/mcp\n"
    )

    assert _template_violations(unit)


def test_fresh_install_docs_do_not_start_the_python_multiplex() -> None:
    actionable = (
        re.compile(r"cp\s+systemd/engram-serena-multiplex"),
        re.compile(r"systemctl\s+--user\s+enable\s+--now\s+engram-serena-multiplex"),
        re.compile(r"systemctl\s+--user\s+enable\s+--now\s+engram-serena-liveness"),
        re.compile(r"launchctl\s+bootstrap.*serena-multiplex"),
        re.compile(r"launchctl\s+bootstrap.*serena-liveness"),
        re.compile(r"<string>[^<]*/engram-serena-multiplex</string>"),
        re.compile(r"ExecStart=.*engram-serena-(multiplex|liveness)"),
        re.compile(r"python\s+-m\s+engram\.pipeline\.serena_(multiplex|liveness)"),
    )
    for document in FRESH_INSTALL_DOCS:
        text = document.read_text()
        for pattern in actionable:
            assert pattern.search(text) is None, f"{document} still instructs {pattern.pattern}"


def test_scripts_do_not_launch_the_python_multiplex() -> None:
    for script in sorted((REPO_ROOT / "scripts").iterdir()):
        if not script.is_file() or script.name == "serena-cutover-artifact.sh":
            # The rollback artifact helper archives the legacy console script;
            # it never starts it.
            continue
        text = script.read_text(errors="replace")
        assert "engram-serena-multiplex" not in text, script
        assert "serena_liveness" not in text, script


def test_canonical_native_example_uses_the_rust_supervisor() -> None:
    example = tomllib.loads((REPO_ROOT / "docs" / "native-instances.toml.example").read_text())
    serena = example["instances"]["my-project"]["backends"]["serena"]

    assert serena["kind"] == "http"
    assert serena["workspace_routing"] is True
    assert "url" not in serena
    assert serena["command"]
    assert "{port}" in serena["args"]
    assert "{workspace}" in serena["args"]
    assert serena["allowed_roots"]
    assert serena["port_base"] == 19000


def test_documented_rollback_example_uses_the_url_relay() -> None:
    example = tomllib.loads(
        (REPO_ROOT / "docs" / "native-instances.python-rollback.toml.example").read_text()
    )
    serena = example["instances"]["my-project"]["backends"]["serena"]

    assert serena["kind"] == "http"
    assert serena["url"] == "http://127.0.0.1:8893/mcp/my-project"
    assert serena["workspace_routing"] is True
    assert "command" not in serena


def test_runtime_examples_relay_to_the_rust_gateway_not_the_multiplex() -> None:
    for name, project in (
        ("runtime-instances.toml.example", "my-project"),
        ("runtime-kubernaut.toml.example", "kubernaut"),
    ):
        example = tomllib.loads((REPO_ROOT / "docs" / name).read_text())
        serena = example["instances"][project]["backends"]["serena"]
        assert ":18898/mcp/" in serena["url"], name
        assert ":8893" not in serena["url"], name


def test_host_gateway_template_owns_the_canonical_native_registry() -> None:
    template = REPO_ROOT / "launchd" / "io.vectorize.engram-mcp.plist"
    arguments = _launchd_program_arguments(template)

    assert arguments[0] == "__HOME__/.engram/bin/engram-mcp"
    assert arguments[arguments.index("--config") + 1] == (
        "__HOME__/.engram/runtime/native-instances.toml"
    )
    assert arguments[arguments.index("--port") + 1] == "8898"
