"""Parity harness coverage for the Python-to-Rust Serena cutover (#289)."""
from __future__ import annotations

import http.server
import json
import os
import pathlib
import subprocess
import sys
import threading

import pytest

from engram.deploy import serena_parity as parity

FIXTURES = pathlib.Path(__file__).resolve().parent / "fixtures" / "serena_parity"


def _observation(payload=None, *, status=200, session=True, workspace=None):
    return parity.Observation(
        status=status,
        payload=payload,
        error_header=None,
        retry_after=None,
        session_present=session,
        workspace=workspace,
    )


def test_fixture_calls_and_allowlist_load_with_explained_reasons() -> None:
    calls = parity.load_calls(FIXTURES / "calls.json")
    allowlist = parity.load_allowlist(FIXTURES / "allowlist.json")

    assert len([call for call in calls if call.read]) >= 9
    assert any(call.kind == "write" for call in calls)
    assert any(call.kind == "control" for call in calls)
    assert all(entry.reason for entry in allowlist)
    assert {entry.tool for entry in allowlist} == {"activate_project"}


def test_allowlist_rejects_an_entry_without_a_reason(tmp_path: pathlib.Path) -> None:
    path = tmp_path / "allowlist.json"
    path.write_text(
        json.dumps(
            {
                "entries": [
                    {"tool": "*", "paths": ["payload.result._meta"], "reason": " "}
                ]
            }
        )
    )

    with pytest.raises(ValueError, match="must explain"):
        parity.load_allowlist(path)


def test_sse_and_plain_json_bodies_normalize_to_the_same_message() -> None:
    payload = {"jsonrpc": "2.0", "id": 7, "result": {"content": []}}
    plain = parity.parse_payload(json.dumps(payload).encode())
    sse = parity.parse_payload(
        f"event: message\ndata: {json.dumps(payload)}\n\n".encode()
    )

    assert plain == sse == payload
    assert parity.normalize_payload(plain) == {"jsonrpc": "2.0", "result": {"content": []}}


def test_flatten_and_diff_find_nested_leaf_changes() -> None:
    left = _observation(
        {"jsonrpc": "2.0", "result": {"content": [{"text": "same"}], "count": 1}}
    )
    right = _observation(
        {"jsonrpc": "2.0", "result": {"content": [{"text": "different"}], "count": 1}}
    )

    differences = parity.diff_observations(left, right)

    assert [item.path for item in differences] == ["payload.result.content[0].text"]


def test_allowlist_explains_only_the_documented_paths() -> None:
    allowlist = parity.load_allowlist(FIXTURES / "allowlist.json")
    differences = [
        parity.Difference(
            path="payload.result.content[0].text",
            python_value="project text",
            rust_value="workspace text",
        )
    ]

    explained, unexplained = parity.classify_differences(
        "activate_project", differences, allowlist
    )

    assert len(explained) == 1
    assert unexplained == []
    assert parity.classify_differences(
        "find_symbol",
        [
            parity.Difference(
                path="payload.result.content[0].text",
                python_value="A",
                rust_value="B",
            )
        ],
        allowlist,
    )[1]


def test_freshness_workspace_and_backend_errors_are_not_allowlisted() -> None:
    python = _observation(
        {"jsonrpc": "2.0", "result": {"content": [{"text": "same"}]}},
        workspace="/expected",
    )
    rust = _observation(
        {
            "jsonrpc": "2.0",
            "result": {
                "content": [{"text": "same"}],
                "_meta": {
                    "engram_freshness": {
                        "workspace": "/wrong",
                        "backend_errors": {"code": "boom"},
                    }
                },
            },
        },
        workspace="/expected",
    )

    paths = {item.path for item in parity.diff_observations(python, rust)}

    assert "payload.result._meta.engram_freshness.workspace" in paths
    assert "payload.result._meta.engram_freshness.backend_errors" in paths


def test_an_unlisted_serena_payload_difference_remains_unexplained() -> None:
    allowlist = parity.load_allowlist(FIXTURES / "allowlist.json")
    differences = [
        parity.Difference(
            path="payload.result.content[0].text",
            python_value="symbol A",
            rust_value="symbol B",
        )
    ]

    explained, unexplained = parity.classify_differences(
        "find_symbol", differences, allowlist
    )

    assert explained == []
    assert [item.path for item in unexplained] == [
        "payload.result.content[0].text"
    ]


def test_read_gate_requires_at_least_95_percent_identical() -> None:
    good = [
        {"kind": "read", "identical": True},
        {"kind": "read", "identical": True},
        {"kind": "read", "identical": False},
        {"kind": "write", "identical": False},
    ]
    bad = [
        {"kind": "read", "identical": True},
        {"kind": "read", "identical": False},
        {"kind": "read", "identical": False},
    ]

    assert parity.read_parity_ratio(good) == (2, 3, pytest.approx(2 / 3))
    results = parity.compare(
        parity.load_calls(FIXTURES / "calls.json"),
        # Build a complete synthetic observation map with one unexplained read
        # difference and otherwise identical responses.
        {
            call.name: _observation({"jsonrpc": "2.0", "result": {"text": "same"}})
            for call in parity.load_calls(FIXTURES / "calls.json")
        },
        {
            call.name: (
                _observation({"jsonrpc": "2.0", "result": {"text": "different"}})
                if call.name == "find_symbol"
                else _observation({"jsonrpc": "2.0", "result": {"text": "same"}})
            )
            for call in parity.load_calls(FIXTURES / "calls.json")
        },
        parity.load_allowlist(FIXTURES / "allowlist.json"),
    )

    report = parity.build_report(results)
    assert "FAIL" in report
    assert "Unexplained differences: 1" in report
    assert "find_symbol" in report
    assert parity.read_parity_ratio(bad)[2] == pytest.approx(1 / 3)


def test_report_marks_a_fully_explained_run_as_pass() -> None:
    calls = [
        parity.ToolCall(name="read", tool="find_symbol", arguments={}, kind="read"),
        parity.ToolCall(
            name="activate", tool="activate_project", arguments={}, kind="control"
        ),
    ]
    python = {
        "read": _observation({"jsonrpc": "2.0", "result": {"text": "same"}}),
        "activate": _observation(
            {"jsonrpc": "2.0", "result": {"content": [{"text": "project"}]}}
        ),
    }
    rust = {
        "read": _observation({"jsonrpc": "2.0", "result": {"text": "same"}}),
        "activate": _observation(
            {
                "jsonrpc": "2.0",
                "result": {
                    "content": [{"text": "workspace"}],
                    "_meta": {"engram_freshness": {"state": "ready"}},
                },
            }
        ),
    }

    results = parity.compare(
        calls, python, rust, parity.load_allowlist(FIXTURES / "allowlist.json")
    )
    report = parity.build_report(results)

    assert "Result: PASS" in report
    assert "Explained differences: 1" in report
    assert "Unexplained differences: 0" in report


@pytest.mark.skipif(
    not os.environ.get("ENGRAM_MCP_BIN"),
    reason="set ENGRAM_MCP_BIN to a built engram-mcp binary to run live parity",
)
def test_live_python_rust_multiplex_parity() -> None:
    binary = pathlib.Path(os.environ["ENGRAM_MCP_BIN"])
    results, report = parity.run_harness(binary)

    assert "Result: PASS" in report
    identical, total, ratio = parity.read_parity_ratio(results)
    assert total >= 9
    assert ratio >= 0.95
    assert identical == total
    assert ratio == 1.0


class _FakeMultiplex(http.server.BaseHTTPRequestHandler):
    sessions = 0

    def log_message(self, *_args) -> None:
        return

    def _send(self, status: int, payload: dict | None, *, session: str | None = None) -> None:
        body = b""
        if payload is not None:
            body = f"event: message\ndata: {json.dumps(payload)}\n\n".encode()
        self.send_response(status)
        if payload is not None:
            self.send_header("Content-Type", "text/event-stream")
        if session:
            self.send_header("mcp-session-id", session)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self) -> None:  # noqa: N802 - stdlib handler name
        self._send(405, None)

    def do_POST(self) -> None:  # noqa: N802 - stdlib handler name
        length = int(self.headers.get("Content-Length", "0"))
        message = json.loads(self.rfile.read(length) or b"{}")
        if message.get("method") == "initialize":
            type(self).sessions += 1
            self._send(
                200,
                {"jsonrpc": "2.0", "id": message.get("id"), "result": {}},
                session=f"session-{type(self).sessions}",
            )
            return
        if message.get("method") == "notifications/initialized":
            self._send(202, None)
            return
        tool = (message.get("params") or {}).get("name")
        if tool == "boom":
            self._send(500, None)
            return
        self._send(
            200,
            {
                "jsonrpc": "2.0",
                "id": message.get("id"),
                "result": {"content": [{"type": "text", "text": "ok"}]},
            },
            session="session",
        )


def _serve_fake_multiplex() -> tuple[http.server.ThreadingHTTPServer, str]:
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _FakeMultiplex)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, f"http://127.0.0.1:{server.server_address[1]}"


def test_replay_initializes_and_captures_headers(tmp_path: pathlib.Path) -> None:
    server, base = _serve_fake_multiplex()
    calls = [
        parity.ToolCall(name="one", tool="find_symbol", arguments={}, kind="read"),
        parity.ToolCall(name="two", tool="rename_symbol", arguments={}, kind="write"),
    ]
    try:
        process = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(30)"])
        try:
            parity._wait_until_ready(f"{base}/mcp/demo", process, 5)
            observations = parity.replay(base, "demo", tmp_path, calls)
        finally:
            process.terminate()
            process.wait(timeout=5)
    finally:
        server.shutdown()

    assert set(observations) == {"one", "two"}
    assert observations["one"].status == 200
    assert observations["one"].session_present is True
    assert observations["one"].payload["result"]["content"][0]["text"] == "ok"


def test_wait_until_ready_fails_closed_for_a_dead_process() -> None:
    process = subprocess.Popen([sys.executable, "-c", "raise SystemExit(2)"])
    process.wait(timeout=5)

    with pytest.raises(RuntimeError, match="exited before readiness"):
        parity._wait_until_ready("http://127.0.0.1:1/mcp/demo", process, 1)


def test_generated_rust_config_parses_with_the_registry_contract(
    tmp_path: pathlib.Path,
) -> None:
    config = tmp_path / "native.toml"
    parity._rust_config(config, "demo", tmp_path, 21000, pathlib.Path("/fixture.py"))

    text = config.read_text()
    assert '[instances."demo".backends.serena]' in text
    assert 'workspace_routing = true' in text
    assert "port_base = 21000" in text
    assert '"--project", "{workspace}"' in text
    assert str(tmp_path) in text


def test_python_multiplex_command_contains_the_supervisor_template(
    tmp_path: pathlib.Path,
) -> None:
    command = parity._python_multiplex_command(
        "demo", tmp_path, 18888, 21000, pathlib.Path("/fixture.py")
    )

    assert command[1:3] == ["-m", "engram.pipeline.serena_multiplex"]
    assert "--allowed-root" in command
    assert command[command.index("--port") + 1] == "18888"
    template = command[command.index("--workspace-serena-command") + 1]
    assert "{port}" in template
    assert "{workspace}" in template


def test_free_port_returns_a_bindable_port() -> None:
    port = parity.free_port()

    assert 0 < port < 65536


def test_free_ports_are_distinct() -> None:
    ports = parity._free_ports(4)

    assert len(set(ports)) == 4
    assert all(0 < port < 65536 for port in ports)


def test_main_refuses_a_missing_binary(tmp_path: pathlib.Path, capsys) -> None:
    with pytest.raises(SystemExit):
        parity.main(["--rust-binary", str(tmp_path / "missing")])

    assert "Rust binary not found" in capsys.readouterr().err


@pytest.mark.parametrize(
    ("document", "message"),
    [
        ({"calls": []}, "non-empty 'calls'"),
        ({"calls": [{"name": "", "tool": "x", "kind": "read"}]}, "name must be"),
        ({"calls": [{"name": "x", "tool": "", "kind": "read"}]}, "tool must be"),
        ({"calls": [{"name": "x", "tool": "y", "kind": "other"}]}, "kind must be"),
        (
            {"calls": [{"name": "x", "tool": "y", "kind": "read", "arguments": []}]},
            "arguments must be",
        ),
        ({"calls": ["not-an-object"]}, "must be an object"),
    ],
)
def test_load_calls_rejects_malformed_fixtures(
    tmp_path: pathlib.Path, document: dict, message: str
) -> None:
    path = tmp_path / "calls.json"
    path.write_text(json.dumps(document))

    with pytest.raises(ValueError, match=message):
        parity.load_calls(path)


@pytest.mark.parametrize(
    ("document", "message"),
    [
        ({"entries": "no"}, "'entries' must be an array"),
        ({"entries": ["no"]}, "must be an object"),
        ({"entries": [{"tool": "", "paths": ["x"], "reason": "r"}]}, "tool must be"),
        ({"entries": [{"tool": "*", "paths": [], "reason": "r"}]}, "paths must be"),
        ({"entries": [{"tool": "*", "paths": ["x"]}]}, "must explain"),
    ],
)
def test_load_allowlist_rejects_malformed_entries(
    tmp_path: pathlib.Path, document: dict, message: str
) -> None:
    path = tmp_path / "allowlist.json"
    path.write_text(json.dumps(document))

    with pytest.raises(ValueError, match=message):
        parity.load_allowlist(path)


def test_parse_payload_rejects_invalid_json() -> None:
    with pytest.raises(ValueError, match="invalid JSON-RPC body"):
        parity.parse_payload(b"{not json")
    with pytest.raises(ValueError, match="invalid SSE JSON payload"):
        parity.parse_payload(b"data: {not json}\n\n")


def test_parse_payload_handles_arrays_and_empty_bodies() -> None:
    assert parity.parse_payload(b"") is None
    assert parity.parse_payload(b'[{"jsonrpc":"2.0"}]') == {"jsonrpc": "2.0"}
    assert parity.parse_payload(b'["not-a-message"]') is None


def test_post_propagates_http_error_status() -> None:
    server, base = _serve_fake_multiplex()
    try:
        status, _headers, _body = parity._post(
            f"{base}/mcp/demo",
            {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "boom"}},
        )
    finally:
        server.shutdown()

    assert status == 500


def test_main_writes_a_report_and_returns_the_gate(
    tmp_path: pathlib.Path, monkeypatch, capsys
) -> None:
    binary = tmp_path / "engram-mcp"
    binary.write_text("#!/bin/sh\n")
    report = tmp_path / "report.md"
    calls = [
        parity.ToolCall(name="read", tool="find_symbol", arguments={}, kind="read")
    ]
    results = [
        {
            "name": "read",
            "tool": "find_symbol",
            "kind": "read",
            "identical": True,
            "wire_identical": True,
            "parity": True,
            "explained": [],
            "unexplained": [],
        }
    ]
    monkeypatch.setattr(
        parity, "run_harness", lambda **_kwargs: (results, parity.build_report(results))
    )

    assert parity.main(["--rust-binary", str(binary), "--report", str(report)]) == 0
    assert "Result: PASS" in report.read_text()
    assert "Result: PASS" in capsys.readouterr().out
    assert calls  # the fixture contract stays non-empty

def test_catalog_drift_is_unexplained() -> None:
    calls = [parity.ToolCall(name="catalog", tool="tools/list", arguments={}, kind="catalog")]
    python = {
        "catalog": _observation(
            {"jsonrpc": "2.0", "result": {"tools": [{"name": "find_symbol"}]}}
        )
    }
    rust = {
        "catalog": _observation(
            {"jsonrpc": "2.0", "result": {"tools": [{"name": "find_symbol"}, {"name": "extra"}]}}
        )
    }

    results = parity.compare(calls, python, rust, [])

    assert results[0]["unexplained"]
    assert not results[0]["identical"]


def test_a_read_difference_cannot_be_allowlisted() -> None:
    calls = [parity.ToolCall(name="read", tool="find_symbol", arguments={}, kind="read")]
    allowlist = [
        parity.AllowEntry(
            tool="find_symbol",
            paths=("payload.result.content[0].text",),
            reason="test-only entry",
        )
    ]
    python = {"read": _observation({"jsonrpc": "2.0", "result": {"content": [{"text": "A"}]}})}
    rust = {"read": _observation({"jsonrpc": "2.0", "result": {"content": [{"text": "B"}]}})}

    results = parity.compare(calls, python, rust, allowlist)

    assert results[0]["unexplained"]
    assert not results[0]["identical"]

