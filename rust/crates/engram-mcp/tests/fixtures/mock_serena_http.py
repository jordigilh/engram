#!/usr/bin/env python3
"""Minimal Serena-compatible MCP HTTP fixture for the #286 spawn test.

The Rust supervisor launches this as a real child process with
``--port {port} --workspace {workspace}`` so the test exercises process spawn,
MCP readiness probing, request routing, and process-group termination. It is a
test fixture, not part of the runtime path.
"""
from __future__ import annotations

import argparse
import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

TOOLS = [
    "replace_content",
    "replace_in_files",
    "replace_symbol_body",
    "insert_after_symbol",
    "insert_before_symbol",
    "search_for_pattern",
    "get_symbols_overview",
    "find_symbol",
    "find_referencing_symbols",
    "find_implementations",
    "find_declaration",
    "get_diagnostics_for_file",
    "rename_symbol",
    "safe_delete_symbol",
    "activate_project",
    "list_queryable_projects",
    "query_project",
]


class State:
    def __init__(self, workspace: str) -> None:
        self.workspace = workspace
        self.sessions = 0
        self.activations: list[str] = []
        self.calls: list[str] = []
        self.lock = threading.Lock()


class Handler(BaseHTTPRequestHandler):
    state: State

    def log_message(self, *_args) -> None:  # keep test output quiet
        return

    def _jsonrpc(self, payload: dict, session: str | None = None) -> None:
        body = f"event: message\ndata: {json.dumps(payload)}\n\n".encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        if session:
            self.send_header("mcp-session-id", session)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self) -> None:  # noqa: N802 - stdlib handler name
        length = int(self.headers.get("Content-Length", "0"))
        try:
            message = json.loads(self.rfile.read(length) or b"{}")
        except ValueError:
            self.send_response(400)
            self.end_headers()
            return
        method = message.get("method", "")
        if method == "initialize":
            with self.state.lock:
                self.state.sessions += 1
                session = f"fixture-{self.state.sessions}"
            self._jsonrpc(
                {
                    "jsonrpc": "2.0",
                    "id": message.get("id"),
                    "result": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": {},
                        "serverInfo": {"name": "serena-fixture", "version": "0.0.1"},
                    },
                },
                session,
            )
            return
        if method == "notifications/initialized":
            self.send_response(202)
            self.end_headers()
            return
        if method == "tools/list":
            self._jsonrpc(
                {
                    "jsonrpc": "2.0",
                    "id": message.get("id"),
                    "result": {
                        "tools": [
                            {"name": name, "description": name, "inputSchema": {"type": "object"}}
                            for name in TOOLS
                        ]
                    },
                }
            )
            return
        if method == "tools/call":
            params = message.get("params") or {}
            name = params.get("name", "")
            arguments = params.get("arguments") or {}
            with self.state.lock:
                self.state.calls.append(name)
            if name == "initial_instructions":
                result = {
                    "content": [{"type": "text", "text": "Your Serena session id is 'fixture-internal'"}],
                    "isError": False,
                }
            elif name == "activate_project":
                with self.state.lock:
                    self.state.activations.append(arguments.get("project", ""))
                result = {"content": [{"type": "text", "text": "activated"}], "isError": False}
            else:
                result = {
                    "content": [
                        {
                            "type": "text",
                            "text": f"{name}@{self.state.workspace}",
                        }
                    ],
                    "structuredContent": {
                        "workspace": self.state.workspace,
                        "tool": name,
                        "arguments": arguments,
                        "activations": list(self.state.activations),
                    },
                    "isError": False,
                }
            self._jsonrpc({"jsonrpc": "2.0", "id": message.get("id"), "result": result})
            return
        self.send_response(202)
        self.end_headers()

    def do_DELETE(self) -> None:  # noqa: N802 - stdlib handler name
        self.send_response(200)
        self.end_headers()


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, required=True)
    parser.add_argument("--workspace", required=True)
    # A pinned per-workspace launch may pass --project; the fixture keeps the
    # same deterministic response either way so the #289 parity harness can
    # compare Python and Rust supervisors with one upstream script.
    parser.add_argument("--project")
    args = parser.parse_args()
    Handler.state = State(args.workspace)
    ThreadingHTTPServer(("127.0.0.1", args.port), Handler).serve_forever()


if __name__ == "__main__":
    main()
