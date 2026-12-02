#!/usr/bin/env python3
"""Python-vs-Rust Serena multiplex parity harness (issue #289).

The harness replays a frozen fixture of Serena tool calls against two real
HTTP endpoints:

* the Python ``engram-serena-multiplex`` process, and
* a dynamically-built ``engram-mcp`` gateway started on a free test port.

Both sides own the same fixture MCP upstream through their per-workspace
supervisors, so the comparison covers routing, workspace binding,
``activate_project`` interception, response bodies, and typed error headers.
Differences are allowed only when the fixture allowlist explains the exact
JSON path; every allowlist entry requires a human-readable reason.

Use the module from a checkout with a built Rust binary::

    python -m engram.deploy.serena_parity \
        --rust-binary rust/target/debug/engram-mcp

The default fixtures live under ``tests/fixtures/serena_parity``. The exit
status is non-zero when an unexplained difference remains or when fewer than
95% of read-tool calls are identical (the issue #289 gate).
"""
from __future__ import annotations

import argparse
import copy
import json
import os
import pathlib
import shlex
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass
from typing import Any, Iterable, Sequence

REPO_ROOT = pathlib.Path(__file__).resolve().parents[3]
DEFAULT_CALLS = REPO_ROOT / "tests" / "fixtures" / "serena_parity" / "calls.json"
DEFAULT_ALLOWLIST = REPO_ROOT / "tests" / "fixtures" / "serena_parity" / "allowlist.json"
DEFAULT_FIXTURE = (
    REPO_ROOT
    / "rust"
    / "crates"
    / "engram-mcp"
    / "tests"
    / "fixtures"
    / "mock_serena_http.py"
)
DEFAULT_READ_THRESHOLD = 0.95
STARTUP_TIMEOUT_S = 30.0
CALL_TIMEOUT_S = 30.0


@dataclass(frozen=True)
class ToolCall:
    """One fixture tool call replayed against both multiplexes."""

    name: str
    tool: str
    arguments: dict[str, Any]
    kind: str

    @property
    def read(self) -> bool:
        return self.kind == "read"


@dataclass(frozen=True)
class Observation:
    """The wire result of one server call, already normalized for diffing."""

    status: int
    payload: dict[str, Any] | None
    error_header: str | None
    retry_after: str | None
    session_present: bool
    workspace: str | None = None

    def comparable(self) -> dict[str, Any]:
        return {
            "status": self.status,
            "error_header": self.error_header,
            "retry_after": self.retry_after,
            "session_present": self.session_present,
            "payload": self.payload,
        }

    def normalized(self) -> dict[str, Any]:
        """Strip only transport/observability fields outside the Serena contract."""
        comparable = copy.deepcopy(self.comparable())
        comparable.pop("session_present", None)
        payload = comparable.get("payload")
        if isinstance(payload, dict):
            result = payload.get("result")
            if isinstance(result, dict):
                meta = result.get("_meta")
                if isinstance(meta, dict):
                    meta.pop("engram_freshness", None)
                    if not meta:
                        result.pop("_meta", None)
        return comparable


def _freshness_assertion_differences(observation: Observation) -> list["Difference"]:
    """Reject a freshness envelope that names a different workspace/error."""
    if not observation.payload:
        return []
    result = observation.payload.get("result")
    if not isinstance(result, dict):
        return []
    meta = result.get("_meta")
    if not isinstance(meta, dict):
        return []
    freshness = meta.get("engram_freshness")
    if not isinstance(freshness, dict):
        return []
    differences: list[Difference] = []
    workspace = freshness.get("workspace")
    if observation.workspace is not None and workspace != observation.workspace:
        differences.append(
            Difference(
                path="payload.result._meta.engram_freshness.workspace",
                python_value=observation.workspace,
                rust_value=workspace,
            )
        )
    backend_errors = freshness.get("backend_errors")
    if backend_errors not in ({}, None):
        differences.append(
            Difference(
                path="payload.result._meta.engram_freshness.backend_errors",
                python_value={},
                rust_value=backend_errors,
            )
        )
    return differences


@dataclass(frozen=True)
class Difference:
    """One leaf difference between the Python and Rust observation."""

    path: str
    python_value: Any
    rust_value: Any


@dataclass(frozen=True)
class AllowEntry:
    """An explained difference scoped to one tool and one JSON-path prefix."""

    tool: str
    paths: tuple[str, ...]
    reason: str

    def covers(self, tool: str, path: str) -> bool:
        if self.tool not in {"*", tool}:
            return False
        for prefix in self.paths:
            if path == prefix:
                return True
            if path.startswith(f"{prefix}.") or path.startswith(f"{prefix}["):
                return True
        return False


_MISSING = object()


def load_calls(path: pathlib.Path = DEFAULT_CALLS) -> list[ToolCall]:
    """Load and validate the frozen tool-call fixture."""
    document = json.loads(path.read_text())
    calls = document.get("calls")
    if not isinstance(calls, list) or not calls:
        raise ValueError(f"{path} must contain a non-empty 'calls' array")
    loaded: list[ToolCall] = []
    for index, entry in enumerate(calls):
        if not isinstance(entry, dict):
            raise ValueError(f"{path}: calls[{index}] must be an object")
        name = entry.get("name")
        tool = entry.get("tool")
        kind = entry.get("kind")
        arguments = entry.get("arguments", {})
        if not isinstance(name, str) or not name:
            raise ValueError(f"{path}: calls[{index}].name must be a non-empty string")
        if not isinstance(tool, str) or not tool:
            raise ValueError(f"{path}: calls[{index}].tool must be a non-empty string")
        if kind not in {"read", "write", "control"}:
            raise ValueError(f"{path}: calls[{index}].kind must be read, write, or control")
        if not isinstance(arguments, dict):
            raise ValueError(f"{path}: calls[{index}].arguments must be an object")
        loaded.append(ToolCall(name=name, tool=tool, arguments=arguments, kind=kind))
    return loaded


def load_allowlist(path: pathlib.Path = DEFAULT_ALLOWLIST) -> list[AllowEntry]:
    """Load the explained-diff allowlist and reject unexplained entries."""
    document = json.loads(path.read_text())
    entries = document.get("entries", [])
    if not isinstance(entries, list):
        raise ValueError(f"{path}: 'entries' must be an array")
    loaded: list[AllowEntry] = []
    for index, entry in enumerate(entries):
        if not isinstance(entry, dict):
            raise ValueError(f"{path}: entries[{index}] must be an object")
        tool = entry.get("tool", "*")
        paths = entry.get("paths")
        reason = entry.get("reason")
        if not isinstance(tool, str) or not tool:
            raise ValueError(f"{path}: entries[{index}].tool must be a non-empty string")
        if not isinstance(paths, list) or not paths or not all(
            isinstance(item, str) and item for item in paths
        ):
            raise ValueError(
                f"{path}: entries[{index}].paths must be a non-empty string array"
            )
        if not isinstance(reason, str) or not reason.strip():
            raise ValueError(
                f"{path}: entries[{index}] must explain the difference in 'reason'"
            )
        loaded.append(AllowEntry(tool=tool, paths=tuple(paths), reason=reason.strip()))
    return loaded


def parse_payload(body: bytes) -> dict[str, Any] | None:
    """Parse a JSON or SSE JSON-RPC body into the first message object."""
    text = body.decode("utf-8", errors="replace").strip()
    if not text:
        return None
    if text.startswith("{") or text.startswith("["):
        try:
            value = json.loads(text)
        except json.JSONDecodeError as exc:
            raise ValueError(f"invalid JSON-RPC body: {exc}") from exc
        return _first_message(value)
    messages: list[Any] = []
    for event in text.split("\n\n"):
        data = "\n".join(
            line[5:].lstrip()
            for line in event.splitlines()
            if line.startswith("data:")
        ).strip()
        if not data:
            continue
        try:
            messages.append(json.loads(data))
        except json.JSONDecodeError as exc:
            raise ValueError(f"invalid SSE JSON payload: {exc}") from exc
    return _first_message(messages)


def _first_message(value: Any) -> dict[str, Any] | None:
    if isinstance(value, dict):
        return value
    if isinstance(value, list):
        for item in value:
            if isinstance(item, dict):
                return item
    return None


def normalize_payload(payload: dict[str, Any] | None) -> dict[str, Any] | None:
    """Drop volatile JSON-RPC ids so both servers compare structurally."""
    if payload is None:
        return None
    normalized = dict(payload)
    normalized.pop("id", None)
    return normalized


def flatten(value: Any, path: str = "") -> dict[str, Any]:
    """Flatten a JSON value into dotted/bracketed leaf paths."""
    leaves: dict[str, Any] = {}
    if isinstance(value, dict):
        if not value and path:
            leaves[path] = {}
        for key, item in value.items():
            child = f"{path}.{key}" if path else str(key)
            leaves.update(flatten(item, child))
    elif isinstance(value, list):
        if not value and path:
            leaves[path] = []
        for index, item in enumerate(value):
            leaves.update(flatten(item, f"{path}[{index}]"))
    else:
        leaves[path or "$"] = value
    return leaves


def diff_observations(python: Observation, rust: Observation) -> list[Difference]:
    """Return leaf differences after removing known transport/observability fields.

    The freshness envelope is not simply ignored: its workspace and
    backend_errors fields are asserted explicitly. This keeps the gate a
    normalized-identity gate instead of a broad allowlist.
    """
    left = flatten(python.normalized())
    right = flatten(rust.normalized())
    differences: list[Difference] = []
    for path in sorted(set(left) | set(right)):
        left_value = left.get(path, _MISSING)
        right_value = right.get(path, _MISSING)
        if left_value is _MISSING or right_value is _MISSING or left_value != right_value:
            differences.append(
                Difference(
                    path=path,
                    python_value=None if left_value is _MISSING else left_value,
                    rust_value=None if right_value is _MISSING else right_value,
                )
            )
    differences.extend(_freshness_assertion_differences(rust))
    return differences


def raw_diff_observations(python: Observation, rust: Observation) -> list[Difference]:
    """Return every leaf difference on the unmodified wire payload."""
    left = flatten(python.comparable())
    right = flatten(rust.comparable())
    differences: list[Difference] = []
    for path in sorted(set(left) | set(right)):
        left_value = left.get(path, _MISSING)
        right_value = right.get(path, _MISSING)
        if left_value is _MISSING or right_value is _MISSING or left_value != right_value:
            differences.append(
                Difference(
                    path=path,
                    python_value=None if left_value is _MISSING else left_value,
                    rust_value=None if right_value is _MISSING else right_value,
                )
            )
    return differences


def classify_differences(
    tool: str,
    differences: Iterable[Difference],
    allowlist: Sequence[AllowEntry],
) -> tuple[list[tuple[Difference, AllowEntry]], list[Difference]]:
    """Split differences into explained and unexplained groups."""
    explained: list[tuple[Difference, AllowEntry]] = []
    unexplained: list[Difference] = []
    for difference in differences:
        match = next(
            (entry for entry in allowlist if entry.covers(tool, difference.path)),
            None,
        )
        if match is None:
            unexplained.append(difference)
        else:
            explained.append((difference, match))
    return explained, unexplained


def read_parity_ratio(results: Sequence[dict[str, Any]]) -> tuple[int, int, float]:
    """Return (parity reads, total reads, ratio) for the read-tool gate.

    A read call counts as identical only when normalization (session header and
    the freshness envelope, with workspace/backend_errors asserted separately)
    produces the same payload. The allowlist is reported separately and cannot
    turn a payload difference into an identical read.
    """
    reads = [result for result in results if result["kind"] == "read"]
    identical = sum(1 for result in reads if result["identical"])
    ratio = (identical / len(reads)) if reads else 0.0
    return identical, len(reads), ratio


def build_report(
    results: Sequence[dict[str, Any]],
    threshold: float = DEFAULT_READ_THRESHOLD,
) -> str:
    """Render the parity report used as cutover evidence."""
    identical, total, ratio = read_parity_ratio(results)
    explained = [
        (result, difference, entry)
        for result in results
        for difference, entry in result["explained"]
    ]
    unexplained = [
        (result, difference)
        for result in results
        for difference in result["unexplained"]
    ]
    wire_identical = sum(1 for result in results if result["wire_identical"])
    lines = [
        "# Serena Python/Rust multiplex parity report",
        "",
        f"- Read-tool normalized identity: {identical}/{total} ({ratio:.1%})",
        f"- Raw wire-identical calls (all kinds): {wire_identical}/{len(results)}",
        f"- Gate: >= {threshold:.0%} normalized identity for read tools",
        f"- Unexplained differences: {len(unexplained)}",
        f"- Explained differences: {len(explained)}",
        "",
        "| Call | Tool | Kind | Normalized-identical | Raw-identical | Explained | Unexplained |",
        "| --- | --- | --- | --- | --- | --- | --- |",
    ]
    for result in results:
        lines.append(
            "| {name} | {tool} | {kind} | {identical} | {wire} | {explained} | {unexplained} |".format(
                name=result["name"],
                tool=result["tool"],
                kind=result["kind"],
                identical="yes" if result["identical"] else "no",
                wire="yes" if result["wire_identical"] else "no",
                explained=len(result["explained"]),
                unexplained=len(result["unexplained"]),
            )
        )
    if explained:
        lines.extend(["", "## Explained differences", ""])
        for result, difference, entry in explained:
            lines.append(
                f"- `{result['tool']}` `{difference.path}`: {entry.reason} "
                f"(python={difference.python_value!r}, rust={difference.rust_value!r})"
            )
    if unexplained:
        lines.extend(["", "## Unexplained differences", ""])
        for result, difference in unexplained:
            lines.append(
                f"- `{result['tool']}` `{difference.path}`: "
                f"python={difference.python_value!r}, rust={difference.rust_value!r}"
            )
    lines.extend(
        [
            "",
            f"Result: {'PASS' if not unexplained and ratio >= threshold else 'FAIL'}",
            "",
        ]
    )
    return "\n".join(lines)


def free_port() -> int:
    """Reserve a currently free loopback port for a test server."""
    return _free_ports(1)[0]


def _free_ports(count: int) -> list[int]:
    """Reserve ``count`` distinct free ports by holding all sockets at once."""
    sockets: list[socket.socket] = []
    try:
        for _ in range(count):
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.bind(("127.0.0.1", 0))
            sockets.append(sock)
        return [int(sock.getsockname()[1]) for sock in sockets]
    finally:
        for sock in sockets:
            sock.close()


def _post(
    url: str,
    payload: dict[str, Any],
    headers: dict[str, str] | None = None,
    timeout: float = CALL_TIMEOUT_S,
) -> tuple[int, dict[str, str], bytes]:
    request = urllib.request.Request(
        url,
        data=json.dumps(payload).encode(),
        method="POST",
        headers={
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
            **(headers or {}),
        },
    )
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            return response.status, dict(response.headers), response.read()
    except urllib.error.HTTPError as exc:
        return exc.code, dict(exc.headers), exc.read()


def _wait_until_ready(url: str, process: subprocess.Popen[bytes], timeout: float) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise RuntimeError(f"server exited before readiness: {process.args}")
        try:
            # A GET on the route is a protocol-level decline (405), not a
            # failure; any HTTP response proves the listener is accepting.
            urllib.request.urlopen(url, timeout=1).read()
            return
        except urllib.error.HTTPError:
            return
        except (urllib.error.URLError, ConnectionError, TimeoutError):
            time.sleep(0.1)
    raise RuntimeError(f"server did not become ready within {timeout}s: {url}")


def _initialize(base: str, project: str, workspace: pathlib.Path) -> str | None:
    url = f"{base}/mcp/{project}?workspace={urllib.parse.quote(str(workspace))}"
    status, headers, _ = _post(
        url,
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "serena-parity", "version": "0.0.1"},
            },
        },
    )
    if status >= 400:
        raise RuntimeError(f"initialize failed with HTTP {status}")
    session = next(
        (value for key, value in headers.items() if key.lower() == "mcp-session-id"),
        None,
    )
    notification_headers = {"mcp-session-id": session} if session else {}
    _post(
        url,
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        notification_headers,
    )
    return session


def replay(
    base: str,
    project: str,
    workspace: pathlib.Path,
    calls: Sequence[ToolCall],
) -> dict[str, Observation]:
    """Replay every fixture call against one multiplex endpoint."""
    session = _initialize(base, project, workspace)
    headers = {"mcp-session-id": session} if session else {}
    url = f"{base}/mcp/{project}?workspace={urllib.parse.quote(str(workspace))}"
    observations: dict[str, Observation] = {}
    for index, call in enumerate(calls, start=10):
        status, response_headers, body = _post(
            url,
            {
                "jsonrpc": "2.0",
                "id": index,
                "method": "tools/call",
                "params": {"name": call.tool, "arguments": call.arguments},
            },
            headers,
        )
        lowered = {key.lower(): value for key, value in response_headers.items()}
        observations[call.name] = Observation(
            status=status,
            payload=normalize_payload(parse_payload(body)),
            error_header=lowered.get("x-engram-error"),
            retry_after=lowered.get("retry-after"),
            session_present="mcp-session-id" in lowered,
            workspace=str(pathlib.Path(workspace).resolve()),
        )
    return observations


def replay_tools_list(
    base: str, project: str, workspace: pathlib.Path
) -> Observation:
    """Read the exposed catalog from one multiplex for a schema comparison."""
    session = _initialize(base, project, workspace)
    headers = {"mcp-session-id": session} if session else {}
    url = f"{base}/mcp/{project}?workspace={urllib.parse.quote(str(workspace))}"
    status, response_headers, body = _post(
        url,
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}},
        headers,
    )
    lowered = {key.lower(): value for key, value in response_headers.items()}
    return Observation(
        status=status,
        payload=normalize_payload(parse_payload(body)),
        error_header=lowered.get("x-engram-error"),
        retry_after=lowered.get("retry-after"),
        session_present="mcp-session-id" in lowered,
        workspace=None,
    )


def compare(
    calls: Sequence[ToolCall],
    python_observations: dict[str, Observation],
    rust_observations: dict[str, Observation],
    allowlist: Sequence[AllowEntry],
) -> list[dict[str, Any]]:
    """Compare both replay sets and attach explained/unexplained differences."""
    results: list[dict[str, Any]] = []
    for call in calls:
        python_observation = python_observations[call.name]
        rust_observation = rust_observations[call.name]
        differences = diff_observations(python_observation, rust_observation)
        raw_differences = raw_diff_observations(python_observation, rust_observation)
        # A read-tool payload difference is never explainable: only control
        # text or protocol metadata may be allowlisted.
        call_allowlist = [] if call.kind == "read" else allowlist
        explained, unexplained = classify_differences(
            call.tool, differences, call_allowlist
        )
        results.append(
            {
                "name": call.name,
                "tool": call.tool,
                "kind": call.kind,
                "identical": not differences,
                "wire_identical": not raw_differences,
                "parity": not unexplained,
                "explained": explained,
                "unexplained": unexplained,
            }
        )
    return results


def _python_multiplex_command(
    project: str,
    workspace: pathlib.Path,
    port: int,
    port_base: int,
    fixture: pathlib.Path,
) -> list[str]:
    supervisor = shlex.join(
        [
            sys.executable,
            str(fixture),
            "--port",
            "{port}",
            "--workspace",
            "{workspace}",
            "--project",
            "{workspace}",
        ]
    )
    return [
        sys.executable,
        "-m",
        "engram.pipeline.serena_multiplex",
        "--host",
        "127.0.0.1",
        "--port",
        str(port),
        "--project",
        project,
        "--allowed-root",
        str(workspace),
        "--require-workspace",
        "off",
        "--workspace-serena-port-base",
        str(port_base),
        "--workspace-serena-command",
        supervisor,
    ]


def _rust_config(
    path: pathlib.Path,
    project: str,
    workspace: pathlib.Path,
    port_base: int,
    fixture: pathlib.Path,
) -> None:
    def toml_string(value: str) -> str:
        return json.dumps(value)

    args = [
        str(fixture),
        "--port",
        "{port}",
        "--workspace",
        "{workspace}",
        "--project",
        "{workspace}",
    ]
    path.write_text(
        "\n".join(
            [
                f'[instances.{toml_string(project)}.backends.serena]',
                'kind = "http"',
                "workspace_routing = true",
                f"command = {toml_string(sys.executable)}",
                "args = [" + ", ".join(toml_string(item) for item in args) + "]",
                f"allowed_roots = [{toml_string(str(workspace))}]",
                f"port_base = {port_base}",
                "port_span = 20",
                "idle_ttl_s = 1800",
                "max_processes = 3",
                "ready_timeout_s = 10",
                "liveness_timeout_s = 5",
                "liveness_cache_s = 30",
                "",
            ]
        )
    )


def _terminate(process: subprocess.Popen[bytes] | None) -> None:  # pragma: no cover - integration glue
    if process is None or process.poll() is not None:
        return
    if os.name == "posix":
        try:
            os.killpg(process.pid, signal.SIGTERM)
        except ProcessLookupError:
            return
    else:
        process.terminate()
    try:
        process.wait(timeout=10)
    except subprocess.TimeoutExpired:
        if os.name == "posix":
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        else:
            process.kill()
        process.wait(timeout=5)


def _kill_processes_matching(marker: str) -> None:  # pragma: no cover - integration glue
    """Kill any fixture child that escaped a supervisor process group."""
    if not marker:
        return
    result = subprocess.run(
        ["ps", "-axo", "pid=,command="], capture_output=True, text=True, check=False
    )
    for line in result.stdout.splitlines():
        pid_text, _, command = line.strip().partition(" ")
        if marker not in command:
            continue
        try:
            os.kill(int(pid_text), signal.SIGKILL)
        except (ProcessLookupError, ValueError):
            pass


def run_harness(  # pragma: no cover - live subprocess orchestration
    rust_binary: pathlib.Path,
    calls_path: pathlib.Path = DEFAULT_CALLS,
    allowlist_path: pathlib.Path = DEFAULT_ALLOWLIST,
    fixture: pathlib.Path = DEFAULT_FIXTURE,
    threshold: float = DEFAULT_READ_THRESHOLD,
) -> tuple[list[dict[str, Any]], str]:
    """Run both multiplexes end to end and return results plus the report."""
    calls = load_calls(calls_path)
    allowlist = load_allowlist(allowlist_path)
    project = "parity"
    environment = dict(os.environ)
    environment["PYTHONPATH"] = os.pathsep.join(
        filter(None, [str(REPO_ROOT / "src"), environment.get("PYTHONPATH", "")])
    )
    python_process: subprocess.Popen[bytes] | None = None
    rust_process: subprocess.Popen[bytes] | None = None
    marker = ""
    try:
        with tempfile.TemporaryDirectory(prefix="engram-serena-parity-") as directory:
            root = pathlib.Path(directory)
            marker = str(root)
            workspace = root / "workspace"
            workspace.mkdir()
            python_port, python_base, rust_port, rust_base = _free_ports(4)
            config = root / "native-instances.toml"
            _rust_config(config, project, workspace, rust_base, fixture)
            python_process = subprocess.Popen(
                _python_multiplex_command(
                    project, workspace, python_port, python_base, fixture
                ),
                env=environment,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                start_new_session=True,
            )
            rust_process = subprocess.Popen(
                [
                    str(rust_binary),
                    "--host",
                    "127.0.0.1",
                    "--port",
                    str(rust_port),
                    "--config",
                    str(config),
                ],
                env=environment,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                start_new_session=True,
            )
            python_base_url = f"http://127.0.0.1:{python_port}"
            rust_base_url = f"http://127.0.0.1:{rust_port}"
            _wait_until_ready(
                f"{python_base_url}/mcp/{project}", python_process, STARTUP_TIMEOUT_S
            )
            _wait_until_ready(
                f"{rust_base_url}/mcp/{project}", rust_process, STARTUP_TIMEOUT_S
            )
            python_observations = replay(python_base_url, project, workspace, calls)
            rust_observations = replay(rust_base_url, project, workspace, calls)
            python_observations["catalog"] = replay_tools_list(
                python_base_url, project, workspace
            )
            rust_observations["catalog"] = replay_tools_list(
                rust_base_url, project, workspace
            )
            catalog_call = ToolCall(
                name="catalog", tool="tools/list", arguments={}, kind="catalog"
            )
            results = compare(
                [*calls, catalog_call],
                python_observations,
                rust_observations,
                allowlist,
            )
            return results, build_report(results, threshold)
    finally:
        _terminate(rust_process)
        _terminate(python_process)
        _kill_processes_matching(marker)


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--rust-binary",
        type=pathlib.Path,
        default=REPO_ROOT / "rust" / "target" / "debug" / "engram-mcp",
        help="Path to the built engram-mcp binary.",
    )
    parser.add_argument("--calls", type=pathlib.Path, default=DEFAULT_CALLS)
    parser.add_argument("--allowlist", type=pathlib.Path, default=DEFAULT_ALLOWLIST)
    parser.add_argument("--fixture", type=pathlib.Path, default=DEFAULT_FIXTURE)
    parser.add_argument(
        "--threshold",
        type=float,
        default=DEFAULT_READ_THRESHOLD,
        help="Minimum identical read-tool ratio (default 0.95).",
    )
    parser.add_argument(
        "--report",
        type=pathlib.Path,
        help="Write the Markdown report to this path as well as stdout.",
    )
    args = parser.parse_args(argv)
    if not args.rust_binary.is_file():
        parser.error(f"Rust binary not found: {args.rust_binary}")
    results, report = run_harness(
        rust_binary=args.rust_binary,
        calls_path=args.calls,
        allowlist_path=args.allowlist,
        fixture=args.fixture,
        threshold=args.threshold,
    )
    print(report)
    if args.report:
        args.report.write_text(report + "\n")
    identical, _total, ratio = read_parity_ratio(results)
    unexplained = sum(len(result["unexplained"]) for result in results)
    return 0 if unexplained == 0 and ratio >= args.threshold else 1


if __name__ == "__main__":
    raise SystemExit(main())
