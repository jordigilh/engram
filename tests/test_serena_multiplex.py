"""Tests for serena_multiplex.py -- the HTTP wrapper in front of the single
shared kubernaut-family Serena daemon (see docs/findings/2026-08.md,
2026-08-13, ninth follow-up).

Business problem under test: Serena's `activate_project` state lives at the
*process* level on the shared daemon, not per MCP session (verified
empirically -- a second, independent session's activate_project call changes
what an already-connected first session sees). Left unguarded, two Cursor
windows on two different kubernaut-family repos race: whichever
activate_project call lands last wins for *both*, silently returning results
for the wrong repo. This module fixes that by giving each repo its own fixed
mount (e.g. /mcp/kubernaut-operator) that transparently re-asserts its own
project immediately before every tool call, serialized behind a lock so two
mounts' activate+call sequences can never interleave.

An earlier version of this module proxied via fastmcp's Client/create_proxy,
which keeps a persistent SSE listen stream open with the upstream and was
found (live, during the 2026-08-13 spike) to crash the shared Serena daemon
on reconnect -- a known, still-open upstream bug class (client disconnects
mid-SSE-stream -> ASGI response lifecycle violation). This module instead
hand-rolls a minimal one-shot, POST-only relay, so no real Serena daemon,
HTTP server, or SSE stream is exercised here -- only the pure
activation/serialization/routing/SSE-body-parsing logic, with fakes standing
in for the upstream HTTP calls.
"""
from __future__ import annotations

import asyncio
import json
import subprocess
import urllib.parse

import pytest


class TestActiveProjectTracker:
    def test_first_pin_activates_the_project(self, serena_multiplex):
        tracker = serena_multiplex.ActiveProjectTracker()
        activated = []

        async def activate(project):
            activated.append(project)

        async def run():
            async with tracker.pinned("kubernaut-operator", activate):
                pass

        asyncio.run(run())

        assert activated == ["kubernaut-operator"]
        assert tracker.active == "kubernaut-operator"

    def test_repeated_pin_of_same_project_skips_activate(self, serena_multiplex):
        tracker = serena_multiplex.ActiveProjectTracker()
        activated = []

        async def activate(project):
            activated.append(project)

        async def run():
            async with tracker.pinned("kubernaut", activate):
                pass
            async with tracker.pinned("kubernaut", activate):
                pass

        asyncio.run(run())

        assert activated == ["kubernaut"]  # only the first pin actually switched

    def test_switching_project_calls_activate_again(self, serena_multiplex):
        tracker = serena_multiplex.ActiveProjectTracker()
        activated = []

        async def activate(project):
            activated.append(project)

        async def run():
            async with tracker.pinned("kubernaut-operator", activate):
                pass
            async with tracker.pinned("kubernaut-console", activate):
                pass

        asyncio.run(run())

        assert activated == ["kubernaut-operator", "kubernaut-console"]
        assert tracker.active == "kubernaut-console"

    def test_activate_failure_propagates_and_leaves_active_project_unchanged(
        self, serena_multiplex
    ):
        tracker = serena_multiplex.ActiveProjectTracker()

        async def activate(project):
            raise RuntimeError("upstream unreachable")

        async def run():
            async with tracker.pinned("kubernaut-operator", activate):
                pass

        with __import__("pytest").raises(RuntimeError):
            asyncio.run(run())

        assert tracker.active is None  # failed switch must not be recorded as active

    def test_concurrent_pins_for_different_projects_are_serialized(self, serena_multiplex):
        """Two mounts racing for different projects must not interleave --
        the whole activate+call-body of one pin must complete before the
        other's activate begins."""
        tracker = serena_multiplex.ActiveProjectTracker()
        events: list[str] = []

        async def activate_a(project):
            events.append(f"activate-start:{project}")
            await asyncio.sleep(0.05)  # long enough for B to attempt to jump in
            events.append(f"activate-end:{project}")

        async def activate_b(project):
            events.append(f"activate-start:{project}")
            events.append(f"activate-end:{project}")

        async def task_a():
            async with tracker.pinned("kubernaut-operator", activate_a):
                events.append("body:kubernaut-operator")
                await asyncio.sleep(0.02)

        async def task_b():
            await asyncio.sleep(0.01)  # start while A is still mid-activate
            async with tracker.pinned("kubernaut-console", activate_b):
                events.append("body:kubernaut-console")

        async def run():
            await asyncio.gather(task_a(), task_b())

        asyncio.run(run())

        # B's activate must not start until A's entire pinned block (activate + body) finished.
        a_body_index = events.index("body:kubernaut-operator")
        b_activate_index = events.index("activate-start:kubernaut-console")
        assert b_activate_index > a_body_index


class TestActiveProjectTrackerInvalidate:
    def test_invalidate_clears_active_project(self, serena_multiplex):
        tracker = serena_multiplex.ActiveProjectTracker()
        tracker.active = "kubernaut-operator"

        asyncio.run(tracker.invalidate())

        assert tracker.active is None

    def test_pinned_reactivates_after_invalidate_for_the_same_project(self, serena_multiplex):
        """Regression guard for the 2026-08-20 restart-storm bug: a cache hit
        (same project as last time) must not be trusted forever -- once
        invalidated, the next pin for the *same* project must re-activate,
        not skip activation just because the project name didn't change."""
        tracker = serena_multiplex.ActiveProjectTracker()
        activated = []

        async def activate(project):
            activated.append(project)

        async def run():
            async with tracker.pinned("kubernaut-operator", activate):
                pass
            await tracker.invalidate()
            async with tracker.pinned("kubernaut-operator", activate):
                pass

        asyncio.run(run())

        assert activated == ["kubernaut-operator", "kubernaut-operator"]


class TestLooksLikeNoActiveProjectError:
    def test_detects_no_active_project_tool_error(self, serena_multiplex):
        body = json.dumps(
            {
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "content": [
                        {
                            "type": "text",
                            "text": "No active project. Ask the user to provide the project path...",
                        }
                    ],
                    "isError": True,
                },
            }
        ).encode()

        assert serena_multiplex._looks_like_no_active_project_error(body) is True

    def test_ignores_successful_result(self, serena_multiplex):
        body = json.dumps(
            {"jsonrpc": "2.0", "id": 1, "result": {"content": [], "isError": False}}
        ).encode()

        assert serena_multiplex._looks_like_no_active_project_error(body) is False

    def test_ignores_unrelated_tool_error(self, serena_multiplex):
        body = json.dumps(
            {
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "content": [{"type": "text", "text": "file not found: foo.go"}],
                    "isError": True,
                },
            }
        ).encode()

        assert serena_multiplex._looks_like_no_active_project_error(body) is False

    def test_handles_non_json_body_gracefully(self, serena_multiplex):
        assert serena_multiplex._looks_like_no_active_project_error(b"not json at all") is False

    def test_handles_sse_framed_body(self, serena_multiplex):
        body = (
            b'event: message\ndata: {"jsonrpc": "2.0", "id": 1, "result": '
            b'{"content": [{"type": "text", "text": "No active project."}], "isError": true}}\n\n'
        )

        assert serena_multiplex._looks_like_no_active_project_error(body) is True


class TestForwardScoped:
    """Covers the retry wrapper used by the real HTTP endpoint (see
    build_app) instead of the bare `async with tracker.pinned(...)` -- see
    docs/findings/2026-08.md, 2026-08-20 entry: the shared upstream Serena
    daemon restarts roughly every 10 minutes (a deliberate side effect of the
    watch-mirror sync's reference-transaction hook), which silently wipes the
    upstream's real active-project state without this multiplex's own
    ActiveProjectTracker cache finding out. Left unguarded, every mount
    that isn't the most recently *switched-to* project starts getting
    "No active project" errors on every call until something else forces a
    cache invalidation."""

    class _FakeResponse:
        def __init__(self, body: bytes):
            self.body = body

    _OK_BODY = json.dumps({"jsonrpc": "2.0", "id": 1, "result": {"isError": False}}).encode()
    _STALE_BODY = json.dumps(
        {
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "content": [{"type": "text", "text": "No active project. Ask the user..."}],
                "isError": True,
            },
        }
    ).encode()

    def test_success_on_first_try_does_not_retry(self, serena_multiplex):
        tracker = serena_multiplex.ActiveProjectTracker()
        activated: list[str] = []
        calls = 0

        async def activate(project):
            activated.append(project)

        async def forward_raw():
            nonlocal calls
            calls += 1
            return self._FakeResponse(self._OK_BODY)

        result = asyncio.run(
            serena_multiplex._forward_scoped("kubernaut-operator", tracker, activate, forward_raw)
        )

        assert activated == ["kubernaut-operator"]
        assert calls == 1
        assert result.body == self._OK_BODY
        assert tracker.active == "kubernaut-operator"

    def test_stale_cache_after_upstream_restart_triggers_reactivate_and_retry(self, serena_multiplex):
        tracker = serena_multiplex.ActiveProjectTracker()
        tracker.active = "kubernaut-operator"  # cache thinks it's already pinned
        activated: list[str] = []
        calls = 0

        async def activate(project):
            activated.append(project)

        async def forward_raw():
            nonlocal calls
            calls += 1
            return self._FakeResponse(self._STALE_BODY if calls == 1 else self._OK_BODY)

        result = asyncio.run(
            serena_multiplex._forward_scoped("kubernaut-operator", tracker, activate, forward_raw)
        )

        # First pin was a cache hit (no activate) -- only the retry, after
        # the stale response forced an invalidation, actually re-activates.
        assert activated == ["kubernaut-operator"]
        assert calls == 2
        assert result.body == self._OK_BODY
        assert tracker.active == "kubernaut-operator"

    def test_persistent_upstream_failure_retries_only_once(self, serena_multiplex):
        """Must not loop forever if the upstream is genuinely down/broken --
        one retry, then return whatever it gets."""
        tracker = serena_multiplex.ActiveProjectTracker()
        calls = 0

        async def activate(project):
            pass

        async def forward_raw():
            nonlocal calls
            calls += 1
            return self._FakeResponse(self._STALE_BODY)

        result = asyncio.run(
            serena_multiplex._forward_scoped("kubernaut-operator", tracker, activate, forward_raw)
        )

        assert calls == 2
        assert result.body == self._STALE_BODY

    def test_transient_upstream_disconnect_reactivates_and_retries(self, serena_multiplex, monkeypatch):
        tracker = serena_multiplex.ActiveProjectTracker()
        activated: list[str] = []
        calls = 0

        async def activate(project):
            activated.append(project)

        async def forward_raw():
            nonlocal calls
            calls += 1
            if calls == 1:
                import httpx

                raise httpx.ConnectError("upstream restarting")
            return self._FakeResponse(self._OK_BODY)

        monkeypatch.setattr(serena_multiplex, "RETRY_DELAY_S", 0)
        result = asyncio.run(
            serena_multiplex._forward_scoped("kubernaut", tracker, activate, forward_raw)
        )

        assert activated == ["kubernaut", "kubernaut"]
        assert calls == 2
        assert result.body == self._OK_BODY

    def test_non_transient_forward_error_is_not_swallowed(self, serena_multiplex):
        tracker = serena_multiplex.ActiveProjectTracker()

        async def activate(project):
            pass

        async def forward_raw():
            raise ValueError("bad response handling")

        with __import__("pytest").raises(ValueError):
            asyncio.run(
                serena_multiplex._forward_scoped("kubernaut", tracker, activate, forward_raw)
            )


class TestIsProjectAgnosticTool:
    def test_query_project_and_list_queryable_projects_are_agnostic(self, serena_multiplex):
        assert serena_multiplex.is_project_agnostic_tool("query_project") is True
        assert serena_multiplex.is_project_agnostic_tool("list_queryable_projects") is True

    def test_scoped_tools_are_not_agnostic(self, serena_multiplex):
        for name in ("find_symbol", "find_referencing_symbols", "get_current_config", "get_symbols_overview"):
            assert serena_multiplex.is_project_agnostic_tool(name) is False

    def test_unknown_future_tool_defaults_to_scoped(self, serena_multiplex):
        """Fail-safe: a Serena tool this module doesn't know about yet must
        default to being pinned/activated-before-call, not silently
        unprotected."""
        assert serena_multiplex.is_project_agnostic_tool("some_brand_new_tool") is False


class TestRouteToolCall:
    def test_activate_project_is_intercepted(self, serena_multiplex):
        assert serena_multiplex.route_tool_call("activate_project") == "intercept"

    def test_query_project_is_agnostic(self, serena_multiplex):
        assert serena_multiplex.route_tool_call("query_project") == "agnostic"

    def test_find_symbol_is_scoped(self, serena_multiplex):
        assert serena_multiplex.route_tool_call("find_symbol") == "scoped"

    def test_unknown_tool_defaults_to_scoped(self, serena_multiplex):
        assert serena_multiplex.route_tool_call("some_brand_new_tool") == "scoped"


class TestHandleJsonRpcMessage:
    def test_non_tool_call_methods_pass_through_untouched(self, serena_multiplex):
        tracker = serena_multiplex.ActiveProjectTracker()
        record: list[str] = []

        async def activate(project):
            record.append(f"activate:{project}")

        async def forward(message):
            record.append(f"forward:{message['method']}")
            return "forwarded"

        message = {"jsonrpc": "2.0", "method": "notifications/initialized"}

        result = asyncio.run(
            serena_multiplex.handle_json_rpc_message(
                message, "kubernaut-operator", tracker, activate, forward
            )
        )

        assert record == ["forward:notifications/initialized"]
        assert result == "forwarded"

    def test_activate_project_call_is_intercepted_and_not_forwarded(self, serena_multiplex):
        tracker = serena_multiplex.ActiveProjectTracker()
        record: list[str] = []

        async def activate(project):
            record.append(f"activate:{project}")

        async def forward(message):
            record.append("forward")
            return "forwarded"

        message = {
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {"name": "activate_project", "arguments": {"project": "kubernaut-console"}},
        }

        result = asyncio.run(
            serena_multiplex.handle_json_rpc_message(
                message, "kubernaut-operator", tracker, activate, forward
            )
        )

        assert record == []  # neither the real activate nor forward ran
        assert result["id"] == 7  # echoes the caller's own JSON-RPC id
        text = result["result"]["content"][0]["text"]
        assert "kubernaut-operator" in text
        assert "successful no-op" in text
        assert "zvec_grep_search" in text
        assert result["result"]["structuredContent"] == {
            "result": text
        }

    def test_scoped_tool_call_activates_before_forwarding(self, serena_multiplex):
        tracker = serena_multiplex.ActiveProjectTracker()
        record: list[str] = []

        async def activate(project):
            record.append(f"activate:{project}")

        async def forward(message):
            record.append(f"forward:{message['params']['name']}")
            return "forwarded"

        message = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "find_symbol"}}

        result = asyncio.run(
            serena_multiplex.handle_json_rpc_message(
                message, "kubernaut-operator", tracker, activate, forward
            )
        )

        assert record == ["activate:kubernaut-operator", "forward:find_symbol"]
        assert result == "forwarded"

    def test_scoped_tool_call_when_already_pinned_skips_activate_but_still_forwards(
        self, serena_multiplex
    ):
        tracker = serena_multiplex.ActiveProjectTracker()
        record: list[str] = []

        async def activate(project):
            record.append(f"activate:{project}")

        async def forward(message):
            record.append(f"forward:{message['params']['name']}")
            return "forwarded"

        message = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "find_symbol"}}

        async def run():
            await serena_multiplex.handle_json_rpc_message(
                message, "kubernaut-operator", tracker, activate, forward
            )
            return await serena_multiplex.handle_json_rpc_message(
                message, "kubernaut-operator", tracker, activate, forward
            )

        asyncio.run(run())

        assert record == [
            "activate:kubernaut-operator",
            "forward:find_symbol",
            "forward:find_symbol",
        ]  # second call skipped re-activation

    def test_concurrent_mount_calls_keep_each_project_identity(self, serena_multiplex):
        """The route's project, not the caller's timing, controls activation.

        This exercises the same JSON-RPC boundary used by the HTTP endpoint,
        including the shared tracker and the entire forwarded call body.
        """
        tracker = serena_multiplex.ActiveProjectTracker()
        events: list[str] = []

        async def activate(project):
            events.append(f"activate:{project}")
            await asyncio.sleep(0)

        async def forward(message):
            project = message["params"]["arguments"]["project_seen_by_fake"]
            events.append(f"forward:{project}")
            await asyncio.sleep(0.01)
            return project

        async def call(project):
            message = {
                "jsonrpc": "2.0",
                "id": project,
                "method": "tools/call",
                "params": {
                    "name": "find_symbol",
                    "arguments": {"project_seen_by_fake": project},
                },
            }
            return await serena_multiplex.handle_json_rpc_message(
                message, project, tracker, activate, forward
            )

        async def run():
            return await asyncio.gather(call("kubernaut"), call("kubernaut-operator"))

        results = asyncio.run(run())

        assert results == ["kubernaut", "kubernaut-operator"]
        assert events.index("forward:kubernaut") < events.index("activate:kubernaut-operator")
        assert events.index("forward:kubernaut-operator") > events.index("activate:kubernaut-operator")

    def test_scoped_call_ignores_caller_project_argument(self, serena_multiplex):
        tracker = serena_multiplex.ActiveProjectTracker()
        record: list[str] = []

        async def activate(project):
            record.append(f"activate:{project}")

        async def forward(message):
            record.append(message["params"]["arguments"]["requested_project"])
            return "forwarded"

        message = {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "find_symbol",
                "arguments": {"requested_project": "kubernaut-console"},
            },
        }

        result = asyncio.run(
            serena_multiplex.handle_json_rpc_message(
                message, "kubernaut-operator", tracker, activate, forward
            )
        )

        assert record == ["activate:kubernaut-operator", "kubernaut-console"]
        assert result == "forwarded"

    def test_agnostic_tool_passthrough_without_activation(self, serena_multiplex):
        tracker = serena_multiplex.ActiveProjectTracker()
        record: list[str] = []

        async def activate(project):
            record.append(f"activate:{project}")

        async def forward(message):
            record.append(f"forward:{message['params']['name']}")
            return "forwarded"

        message = {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "query_project", "arguments": {"project": "kubernaut-console"}},
        }

        result = asyncio.run(
            serena_multiplex.handle_json_rpc_message(
                message, "kubernaut-operator", tracker, activate, forward
            )
        )

        assert record == ["forward:query_project"]  # no activate for an explicitly-targeted, agnostic tool
        assert result == "forwarded"


class TestParseSseJson:
    def test_parses_sse_framed_body(self, serena_multiplex):
        body = b'event: message\ndata: {"jsonrpc": "2.0", "id": 1, "result": {}}\n\n'

        result = serena_multiplex._parse_sse_json(body)

        assert result == {"jsonrpc": "2.0", "id": 1, "result": {}}


class TestWorkspaceAuthorization:
    def test_process_startup_requires_workspace_allowlist(self, serena_multiplex):
        with pytest.raises(ValueError, match="--allowed-root"):
            serena_multiplex._require_allowed_roots([])

    def test_process_startup_rejects_blank_workspace_roots(self, serena_multiplex):
        for roots in ([""], ["   "], ["/canonical", " "]):
            with pytest.raises(ValueError, match="blank"):
                serena_multiplex._require_allowed_roots(roots)

    def test_accepts_an_exact_configured_root(self, serena_multiplex, tmp_path):
        root = tmp_path / "canonical"
        root.mkdir()

        assert serena_multiplex._authorize_workspace(
            str(root), frozenset({root})
        ) == str(root.resolve())

    def test_accepts_a_registered_linked_worktree(self, serena_multiplex, tmp_path, monkeypatch):
        for variable in (
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        ):
            monkeypatch.delenv(variable, raising=False)
        canonical = tmp_path / "canonical"
        linked = tmp_path / "linked"
        canonical.mkdir()
        subprocess.run(["git", "-C", str(canonical), "init", "--quiet"], check=True)
        subprocess.run(
            [
                "git", "-C", str(canonical),
                "-c", "user.name=Engram Test",
                "-c", "user.email=engram-test@example.com",
                "commit", "--quiet", "--allow-empty", "-m", "init",
            ],
            check=True,
        )
        subprocess.run(
            ["git", "-C", str(canonical), "worktree", "add", "--quiet", "--detach", str(linked)],
            check=True,
        )

        assert serena_multiplex._authorize_workspace(
            str(linked), frozenset({canonical})
        ) == str(linked.resolve())

    def test_rejects_nested_and_unrelated_paths(self, serena_multiplex, tmp_path):
        root = tmp_path / "canonical"
        root.mkdir()
        nested = root / "nested"
        nested.mkdir()

        with pytest.raises(ValueError, match="allowlist"):
            serena_multiplex._authorize_workspace(str(nested), frozenset({root}))

        with pytest.raises(ValueError, match="allowlist"):
            serena_multiplex._authorize_workspace(
                str(tmp_path / "unrelated"), frozenset({root})
            )

    def test_parses_plain_json_body(self, serena_multiplex):
        body = json.dumps({"jsonrpc": "2.0", "id": 1, "result": {}}).encode()

        result = serena_multiplex._parse_sse_json(body)

        assert result == {"jsonrpc": "2.0", "id": 1, "result": {}}


class TestBuildApp:
    def test_mounts_one_route_per_requested_project(self, serena_multiplex):
        app = serena_multiplex.build_app(
            projects=["kubernaut", "kubernaut-operator"],
            upstream_url="http://127.0.0.1:8892/mcp",
        )

        paths = {route.path for route in app.routes}
        assert paths == {"/mcp/kubernaut", "/mcp/kubernaut-operator"}

    def test_only_requested_projects_are_mounted(self, serena_multiplex):
        app = serena_multiplex.build_app(
            projects=["kubernaut-console"],
            upstream_url="http://127.0.0.1:8892/mcp",
        )

        paths = {route.path for route in app.routes}
        assert paths == {"/mcp/kubernaut-console"}

    def test_get_requests_are_declined_with_405(self, serena_multiplex):
        """Regression guard for the design decision in the module docstring:
        this proxy never opens/offers an SSE listen stream, so GET must be
        declined rather than hung or silently accepted."""
        from starlette.testclient import TestClient

        app = serena_multiplex.build_app(
            projects=["kubernaut"], upstream_url="http://127.0.0.1:8892/mcp"
        )
        client = TestClient(app)

        response = client.get("/mcp/kubernaut")

        assert response.status_code == 405

    def test_workspace_is_bound_to_a_session_and_activates_the_authorized_path(
        self, serena_multiplex, tmp_path, monkeypatch
    ):
        import httpx
        from starlette.testclient import TestClient

        root = tmp_path / "canonical"
        other = tmp_path / "other"
        root.mkdir()
        other.mkdir()
        targets = []

        async def fake_activate(target):
            targets.append(target)

        monkeypatch.setattr(
            serena_multiplex,
            "_make_activate",
            lambda _url, _host=None: fake_activate,
        )

        class FakeClient:
            async def __aenter__(self):
                return self

            async def __aexit__(self, *args):
                return None

            async def request(self, method, url, content=None, headers=None):
                if method == "POST" and b'"method": "initialize"' in (content or b""):
                    return httpx.Response(
                        200,
                        headers={"mcp-session-id": "upstream-1"},
                        content=b'{"jsonrpc":"2.0","id":1,"result":{}}',
                    )
                if method == "POST" and b"notifications/initialized" in (content or b""):
                    return httpx.Response(202, content=b"")
                return httpx.Response(
                    200,
                    content=b'{"jsonrpc":"2.0","id":2,"result":{"content":[],"isError":false}}',
                )

        monkeypatch.setattr(httpx, "AsyncClient", lambda **kwargs: FakeClient())
        app = serena_multiplex.build_app(
            ["kubernaut"],
            "http://upstream/mcp",
            allowed_roots=[root, other],
        )
        client = TestClient(app)
        query = "?workspace=" + str(root).replace("/", "%2F")

        initialized = client.post(
            "/mcp/kubernaut" + query,
            json={"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
        )
        session_id = initialized.headers["mcp-session-id"]
        response = client.post(
            "/mcp/kubernaut" + query,
            headers={"mcp-session-id": session_id},
            json={
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "find_symbol", "arguments": {}},
            },
        )

        assert response.status_code == 200
        assert targets == [str(root.resolve())]

        mismatch = client.post(
            "/mcp/kubernaut?workspace=" + str(other).replace("/", "%2F"),
            headers={"mcp-session-id": session_id},
            json={
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "find_symbol", "arguments": {}},
            },
        )

        assert mismatch.status_code == 409
        assert targets == [str(root.resolve())]

    def test_find_symbol_returns_the_requested_worktree_definition_not_canonical(
        self, serena_multiplex, tmp_path, monkeypatch
    ):
        """A worktree request must not silently use the canonical Serena root."""
        import httpx
        from starlette.testclient import TestClient

        for variable in (
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        ):
            monkeypatch.delenv(variable, raising=False)
        canonical = tmp_path / "canonical"
        worktree = tmp_path / "worktree"
        canonical.mkdir()
        subprocess.run(["git", "-C", str(canonical), "init", "--quiet"], check=True)
        subprocess.run(
            [
                "git", "-C", str(canonical),
                "-c", "user.name=Engram Test",
                "-c", "user.email=engram-test@example.com",
                "commit", "--quiet", "--allow-empty", "-m", "init",
            ],
            check=True,
        )
        subprocess.run(
            ["git", "-C", str(canonical), "worktree", "add", "--quiet", "--detach", str(worktree)],
            check=True,
        )

        activated = []

        async def fake_activate(target):
            activated.append(target)

        monkeypatch.setattr(
            serena_multiplex,
            "_make_activate",
            lambda _url, _host=None: fake_activate,
        )

        class FakeClient:
            async def __aenter__(self):
                return self

            async def __aexit__(self, *args):
                return None

            async def request(self, method, url, content=None, headers=None):
                message = json.loads(content or b"{}")
                if method == "POST" and message.get("method") == "initialize":
                    return httpx.Response(
                        200,
                        headers={"mcp-session-id": "upstream-1"},
                        content=b'{"jsonrpc":"2.0","id":1,"result":{}}',
                    )
                if method == "POST" and message.get("method") == "notifications/initialized":
                    return httpx.Response(202, content=b"")
                if method == "POST" and message.get("method") == "tools/call":
                    name = (message.get("params") or {}).get("name", "")
                    if name == "initial_instructions":
                        return httpx.Response(
                            200,
                            content=json.dumps(
                                {
                                    "jsonrpc": "2.0",
                                    "id": message.get("id"),
                                    "result": {
                                        "content": [
                                            {
                                                "type": "text",
                                                "text": "Your Serena session id is `s1`.",
                                            }
                                        ],
                                        "isError": False,
                                    },
                                }
                            ).encode(),
                        )
                    start_line = 666 if activated[-1] == str(worktree.resolve()) else 439
                    result = {
                        "jsonrpc": "2.0",
                        "id": message.get("id"),
                        "result": {
                            "content": [{
                                "type": "text",
                                "text": json.dumps([{
                                    "name_path": "HandleApprove",
                                    "relative_path": "pkg/apifrontend/tools/crd_tools.go",
                                    "body_location": {"start_line": start_line, "end_line": start_line + 54},
                                }]),
                            }],
                            "isError": False,
                        },
                    }
                    return httpx.Response(200, content=json.dumps(result).encode())
                return httpx.Response(200, content=b"{}").raise_for_status()

        monkeypatch.setattr(httpx, "AsyncClient", lambda **kwargs: FakeClient())
        app = serena_multiplex.build_app(
            ["kubernaut"],
            "http://upstream/mcp",
            allowed_roots=[canonical],
        )
        client = TestClient(app)
        query = "?workspace=" + urllib.parse.quote(str(worktree), safe="")
        initialized = client.post(
            "/mcp/kubernaut" + query,
            json={"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
        )
        response = client.post(
            "/mcp/kubernaut" + query,
            headers={"mcp-session-id": initialized.headers["mcp-session-id"]},
            json={
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "find_symbol",
                    "arguments": {
                        "name_path_pattern": "HandleApprove",
                        "relative_path": "pkg/apifrontend/tools/crd_tools.go",
                        "depth": 0,
                    },
                },
            },
        )

        assert response.status_code == 200
        symbols = json.loads(response.json()["result"]["content"][0]["text"])
        assert symbols[0]["body_location"]["start_line"] == 666
        assert symbols[0]["body_location"]["start_line"] != 439
        assert activated == [str(worktree.resolve())]

    def test_unauthorized_workspace_is_rejected_before_upstream_session_creation(
        self, serena_multiplex, tmp_path, monkeypatch
    ):
        from starlette.testclient import TestClient

        calls = []

        class FakeClient:
            async def __aenter__(self):
                return self

            async def __aexit__(self, *args):
                return None

            async def request(self, *args, **kwargs):
                calls.append(args)
                raise AssertionError("upstream must not be contacted")

        import httpx

        monkeypatch.setattr(httpx, "AsyncClient", lambda **kwargs: FakeClient())
        app = serena_multiplex.build_app(
            ["kubernaut"],
            "http://upstream/mcp",
            allowed_roots=[tmp_path / "authorized"],
        )
        response = TestClient(app).post(
            "/mcp/kubernaut?workspace=%2Foutside",
            json={"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
        )

        assert response.status_code == 403
        assert calls == []

    def test_initialize_maps_downstream_session_to_upstream_session(self, serena_multiplex, monkeypatch):
        import httpx
        from starlette.testclient import TestClient

        calls = []

        class FakeClient:
            async def __aenter__(self):
                return self

            async def __aexit__(self, *args):
                return None

            async def request(self, method, url, content=None, headers=None):
                calls.append((method, content, dict(headers or {})))
                if len(calls) == 1:
                    return httpx.Response(
                        200,
                        headers={"mcp-session-id": "upstream-1", "content-type": "application/json"},
                        content=b'{"jsonrpc":"2.0","id":1,"result":{}}',
                    )
                if method == "POST" and b"notifications/initialized" in (content or b""):
                    return httpx.Response(202, content=b"")
                return httpx.Response(
                    200,
                    headers={"content-type": "application/json"},
                    content=b'{"jsonrpc":"2.0","id":2,"result":{}}',
                )

        monkeypatch.setattr(httpx, "AsyncClient", lambda **kwargs: FakeClient())
        app = serena_multiplex.build_app(["kubernaut"], "http://upstream/mcp")
        client = TestClient(app)

        initialized = client.post(
            "/mcp/kubernaut",
            json={"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
        )
        downstream_id = initialized.headers["mcp-session-id"]
        assert downstream_id != "upstream-1"

        listed = client.post(
            "/mcp/kubernaut",
            headers={"mcp-session-id": downstream_id},
            json={"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
        )

        assert listed.status_code == 200
        assert listed.headers["mcp-session-id"] == downstream_id
        assert calls[-1][2]["mcp-session-id"] == "upstream-1"

    def test_session_cannot_be_reused_on_another_project_route(self, serena_multiplex, monkeypatch):
        import httpx
        from starlette.testclient import TestClient

        class FakeClient:
            async def __aenter__(self):
                return self

            async def __aexit__(self, *args):
                return None

            async def request(self, method, url, content=None, headers=None):
                if b"initialize" in (content or b"") and b"notifications/initialized" not in (content or b""):
                    return httpx.Response(
                        200,
                        headers={"mcp-session-id": "upstream-1"},
                        content=b'{"jsonrpc":"2.0","id":1,"result":{}}',
                    )
                return httpx.Response(202, content=b"")

        monkeypatch.setattr(httpx, "AsyncClient", lambda **kwargs: FakeClient())
        app = serena_multiplex.build_app(
            ["kubernaut", "kubernaut-operator"], "http://upstream/mcp"
        )
        client = TestClient(app)
        initialized = client.post(
            "/mcp/kubernaut",
            json={"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
        )

        response = client.post(
            "/mcp/kubernaut-operator",
            headers={"mcp-session-id": initialized.headers["mcp-session-id"]},
            json={"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
        )

        assert response.status_code == 404

    def test_delete_closes_and_removes_downstream_session(self, serena_multiplex, monkeypatch):
        import httpx
        from starlette.testclient import TestClient

        calls = []

        class FakeClient:
            async def __aenter__(self):
                return self

            async def __aexit__(self, *args):
                return None

            async def request(self, method, url, content=None, headers=None):
                calls.append((method, dict(headers or {})))
                if method == "POST" and b"initialize" in (content or b"") and b"notifications/initialized" not in (content or b""):
                    return httpx.Response(
                        200,
                        headers={"mcp-session-id": "upstream-1"},
                        content=b'{"jsonrpc":"2.0","id":1,"result":{}}',
                    )
                return httpx.Response(202, content=b"")

        monkeypatch.setattr(httpx, "AsyncClient", lambda **kwargs: FakeClient())
        app = serena_multiplex.build_app(["kubernaut"], "http://upstream/mcp")
        client = TestClient(app)
        initialized = client.post(
            "/mcp/kubernaut",
            json={"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
        )
        session_id = initialized.headers["mcp-session-id"]

        deleted = client.delete("/mcp/kubernaut", headers={"mcp-session-id": session_id})
        reused = client.post(
            "/mcp/kubernaut",
            headers={"mcp-session-id": session_id},
            json={"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
        )

        assert deleted.status_code == 200
        assert reused.status_code == 404
        assert calls[-1][0] == "DELETE"
        assert calls[-1][1]["mcp-session-id"] == "upstream-1"

    def test_expired_session_is_rejected(self, serena_multiplex):
        import asyncio

        now = [100.0]
        registry = serena_multiplex.DownstreamSessionRegistry(idle_timeout_s=10, clock=lambda: now[0])

        async def run():
            session_id, _ = await registry.create("kubernaut", "upstream-1")
            now[0] = 111.0
            assert await registry.get(session_id, "kubernaut") is None
            expired = await registry.expire()
            assert len(expired) == 1
            assert expired[0].upstream_session_id == "upstream-1"

        asyncio.run(run())

    def test_workspace_binding_is_compare_and_set(self, serena_multiplex):
        async def run():
            registry = serena_multiplex.DownstreamSessionRegistry()
            session_id, entry = await registry.create("kubernaut", "upstream-1")
            ready = asyncio.Event()

            async def bind(workspace):
                await ready.wait()
                return await registry.bind_workspace(session_id, entry, workspace)

            first = asyncio.create_task(bind("/worktrees/first"))
            second = asyncio.create_task(bind("/worktrees/second"))
            ready.set()
            results = await asyncio.gather(first, second)

            assert sorted(results) == [False, True]
            assert entry.workspace in {"/worktrees/first", "/worktrees/second"}
            assert await registry.bind_workspace(session_id, entry, "/worktrees/other") is False

        asyncio.run(run())

    def test_upstream_session_loss_reinitializes_once_and_retries(self, serena_multiplex, monkeypatch):
        import httpx
        from starlette.testclient import TestClient

        calls = []
        init_count = [0]

        class FakeClient:
            async def __aenter__(self):
                return self

            async def __aexit__(self, *args):
                return None

            async def request(self, method, url, content=None, headers=None):
                calls.append((method, content, dict(headers or {})))
                if method == "POST" and b"initialize" in (content or b"") and b"notifications/initialized" not in (content or b""):
                    init_count[0] += 1
                    return httpx.Response(
                        200,
                        headers={"mcp-session-id": f"upstream-{init_count[0]}"},
                        content=b'{"jsonrpc":"2.0","id":1,"result":{}}',
                    )
                if method == "POST" and b"notifications/initialized" in (content or b""):
                    return httpx.Response(202, content=b"")
                if len([call for call in calls if call[0] == "POST" and b"tools/list" in (call[1] or b"")]) == 1:
                    return httpx.Response(400, content=b"Bad Request: Missing session ID")
                return httpx.Response(200, content=b'{"jsonrpc":"2.0","id":2,"result":{}}')

        monkeypatch.setattr(httpx, "AsyncClient", lambda **kwargs: FakeClient())
        app = serena_multiplex.build_app(["kubernaut"], "http://upstream/mcp")
        client = TestClient(app)
        initialized = client.post(
            "/mcp/kubernaut",
            json={"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
        )
        session_id = initialized.headers["mcp-session-id"]

        response = client.post(
            "/mcp/kubernaut",
            headers={"mcp-session-id": session_id},
            json={"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
        )

        assert response.status_code == 200
        assert init_count[0] == 2
        assert [call[2].get("mcp-session-id") for call in calls if b"tools/list" in (call[1] or b"")] == [
            "upstream-1",
            "upstream-2",
        ]


def test_pinned_workspace_endpoints_do_not_activate_the_shared_upstream(
    serena_multiplex, tmp_path, monkeypatch
):
    """A per-workspace supervisor/endpoint is already pinned (#289 CI finding).

    The legacy shared-daemon activation path must not run for a per-workspace
    topology: there may be no shared daemon, and activation on the default
    upstream turns every scoped read into a 503.
    """
    import httpx
    from starlette.testclient import TestClient

    calls = []
    workspace = tmp_path / "workspace"
    workspace.mkdir()
    pinned_url = "http://pinned-workspace/mcp"

    class FakeClient:
        async def __aenter__(self):
            return self

        async def __aexit__(self, *args):
            return None

        async def request(self, method, url, content=None, headers=None):
            calls.append((method, url, content, dict(headers or {})))
            if len(calls) == 1:
                return httpx.Response(
                    200,
                    headers={
                        "mcp-session-id": "upstream-1",
                        "content-type": "application/json",
                    },
                    content=b'{"jsonrpc":"2.0","id":1,"result":{}}',
                )
            if method == "POST" and b"notifications/initialized" in (content or b""):
                return httpx.Response(202, content=b"")
            if method == "POST" and b"initial_instructions" in (content or b""):
                return httpx.Response(
                    200,
                    headers={"content-type": "application/json"},
                    content=b'{"jsonrpc":"2.0","id":2,"result":{"content":[]}}',
                )
            return httpx.Response(
                200,
                headers={"content-type": "application/json"},
                content=b'{"jsonrpc":"2.0","id":3,"result":{"content":[]}}',
            )

        async def post(self, url, **kwargs):
            import json as _json

            response = await self.request(
                "POST",
                url,
                content=_json.dumps(kwargs.get("json", {})).encode(),
                headers=kwargs.get("headers"),
            )
            response.request = httpx.Request("POST", url)
            return response

        async def delete(self, url, **kwargs):
            response = httpx.Response(200, content=b"")
            response.request = httpx.Request("DELETE", url)
            return response

    monkeypatch.setattr(httpx, "AsyncClient", lambda **kwargs: FakeClient())
    app = serena_multiplex.build_app(
        ["kubernaut"],
        "http://default-upstream/mcp",
        allowed_roots=[workspace],
        workspace_upstreams={str(workspace.resolve()): pinned_url},
    )
    client = TestClient(app)
    initialized = client.post(
        f"/mcp/kubernaut?workspace={urllib.parse.quote(str(workspace))}",
        json={"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
    )
    session = initialized.headers["mcp-session-id"]
    response = client.post(
        f"/mcp/kubernaut?workspace={urllib.parse.quote(str(workspace))}",
        headers={"mcp-session-id": session},
        json={
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "find_symbol", "arguments": {"name_path_pattern": "X"}},
        },
    )

    assert response.status_code == 200
    assert calls
    assert {url for _method, url, _content, _headers in calls} == {pinned_url}
    assert any(
        b"activate_project" in (content or b"")
        for _method, _url, content, _headers in calls
    )


def test_unmapped_workspace_still_activates_the_shared_upstream(
    serena_multiplex, tmp_path, monkeypatch
):
    import httpx
    from starlette.testclient import TestClient

    mapped = tmp_path / "mapped"
    unmapped = tmp_path / "unmapped"
    mapped.mkdir()
    unmapped.mkdir()
    calls = []

    class FakeClient:
        async def __aenter__(self):
            return self

        async def __aexit__(self, *args):
            return None

        async def request(self, method, url, content=None, headers=None):
            calls.append((method, url, content, dict(headers or {})))
            if len(calls) == 1:
                return httpx.Response(
                    200,
                    headers={
                        "mcp-session-id": "upstream-1",
                        "content-type": "application/json",
                    },
                    content=b'{"jsonrpc":"2.0","id":1,"result":{}}',
                )
            if method == "POST" and b"notifications/initialized" in (content or b""):
                return httpx.Response(202, content=b"")
            if method == "POST" and b"initial_instructions" in (content or b""):
                return httpx.Response(
                    200,
                    headers={"content-type": "application/json"},
                    content=b'{"jsonrpc":"2.0","id":2,"result":{"content":[]}}',
                )
            return httpx.Response(
                200,
                headers={"content-type": "application/json"},
                content=b'{"jsonrpc":"2.0","id":3,"result":{"content":[]}}',
            )

        async def post(self, url, **kwargs):
            import json as _json

            response = await self.request(
                "POST",
                url,
                content=_json.dumps(kwargs.get("json", {})).encode(),
                headers=kwargs.get("headers"),
            )
            response.request = httpx.Request("POST", url)
            return response

        async def delete(self, url, **kwargs):
            response = httpx.Response(200, content=b"")
            response.request = httpx.Request("DELETE", url)
            return response

    monkeypatch.setattr(httpx, "AsyncClient", lambda **kwargs: FakeClient())
    app = serena_multiplex.build_app(
        ["kubernaut"],
        "http://default-upstream/mcp",
        allowed_roots=[mapped, unmapped],
        workspace_upstreams={str(mapped.resolve()): "http://pinned/mcp"},
    )
    client = TestClient(app)
    initialized = client.post(
        f"/mcp/kubernaut?workspace={urllib.parse.quote(str(unmapped))}",
        json={"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
    )
    session = initialized.headers["mcp-session-id"]
    response = client.post(
        f"/mcp/kubernaut?workspace={urllib.parse.quote(str(unmapped))}",
        headers={"mcp-session-id": session},
        json={
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "find_symbol", "arguments": {"name_path_pattern": "X"}},
        },
    )

    assert response.status_code == 200
    assert any(
        url == "http://default-upstream/mcp" and b"activate_project" in (content or b"")
        for _method, url, content, _headers in calls
    )


def test_supervisor_command_must_pin_the_workspace(serena_multiplex, monkeypatch, tmp_path):
    monkeypatch.setattr(
        serena_multiplex.sys,
        "argv",
        [
            "engram-serena-multiplex",
            "--allowed-root",
            str(tmp_path),
            "--workspace-serena-command",
            "serena start-mcp-server --port {port}",
        ],
    )

    with pytest.raises(SystemExit):
        serena_multiplex.main()


def test_late_bound_workspace_rebinds_to_its_mapped_endpoint(
    serena_multiplex, tmp_path, monkeypatch
):
    import json as _json

    import httpx
    from starlette.testclient import TestClient

    mapped = tmp_path / "mapped"
    mapped.mkdir()
    calls = []
    pinned = "http://pinned/mcp"

    class FakeClient:
        async def __aenter__(self):
            return self

        async def __aexit__(self, *args):
            return None

        async def request(self, method, url, content=None, headers=None):
            calls.append((method, url, content or b"", dict(headers or {})))
            if b'"method": "initialize"' in (content or b"") or b'"method":"initialize"' in (content or b""):
                return httpx.Response(
                    200,
                    headers={
                        "mcp-session-id": "upstream-1",
                        "content-type": "application/json",
                    },
                    content=b'{"jsonrpc":"2.0","id":1,"result":{}}',
                )
            if method == "POST" and b"notifications/initialized" in (content or b""):
                return httpx.Response(202, content=b"")
            if method == "POST" and b"initial_instructions" in (content or b""):
                return httpx.Response(
                    200,
                    headers={"content-type": "application/json"},
                    content=b'{"jsonrpc":"2.0","id":2,"result":{"content":[]}}',
                )
            return httpx.Response(
                200,
                headers={"content-type": "application/json"},
                content=b'{"jsonrpc":"2.0","id":3,"result":{"content":[]}}',
            )

        async def post(self, url, **kwargs):
            response = await self.request(
                "POST",
                url,
                content=_json.dumps(kwargs.get("json", {})).encode(),
                headers=kwargs.get("headers"),
            )
            response.request = httpx.Request("POST", url)
            return response

        async def delete(self, url, **kwargs):
            response = httpx.Response(200, content=b"")
            response.request = httpx.Request("DELETE", url)
            return response

    monkeypatch.setattr(httpx, "AsyncClient", lambda **kwargs: FakeClient())
    app = serena_multiplex.build_app(
        ["kubernaut"],
        "http://default-upstream/mcp",
        allowed_roots=[mapped],
        workspace_upstreams={str(mapped.resolve()): pinned},
    )
    client = TestClient(app)
    initialized = client.post(
        "/mcp/kubernaut",
        json={"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
    )
    session = initialized.headers["mcp-session-id"]
    response = client.post(
        f"/mcp/kubernaut?workspace={urllib.parse.quote(str(mapped))}",
        headers={"mcp-session-id": session},
        json={
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "find_symbol", "arguments": {"name_path_pattern": "X"}},
        },
    )

    assert response.status_code == 200
    tool_urls = [url for _method, url, content, _headers in calls if b"find_symbol" in content]
    assert tool_urls == [pinned]
    assert any(
        method == "DELETE" and url == "http://default-upstream/mcp"
        for method, url, _content, _headers in calls
    )



def test_workspace_upstreams_reject_the_shared_fallback(serena_multiplex, tmp_path):
    with pytest.raises(ValueError, match="must not reuse the shared upstream"):
        serena_multiplex.build_app(
            ["kubernaut"],
            "http://shared/mcp",
            allowed_roots=[tmp_path],
            workspace_upstreams={str(tmp_path): "http://shared/mcp"},
        )


def test_replace_upstream_reports_a_deleted_downstream_session(serena_multiplex):
    registry = serena_multiplex.DownstreamSessionRegistry()

    async def run():
        session_id, entry = await registry.create("proj", "upstream-1")
        assert await registry.remove(session_id, "proj") is entry
        assert (
            await registry.replace_upstream(session_id, entry, "upstream-2")
            is False
        )

    asyncio.run(run())


def test_refresh_session_serializes_with_workspace_migration(
    serena_multiplex, tmp_path, monkeypatch
):
    import json as _json

    import httpx
    from starlette.testclient import TestClient

    mapped = tmp_path / "mapped"
    mapped.mkdir()
    pinned = "http://pinned/mcp"
    lock_calls = []
    tool_calls = []

    class FakeClient:
        async def __aenter__(self):
            return self

        async def __aexit__(self, *args):
            return None

        async def request(self, method, url, content=None, headers=None):
            body = content or b""
            if b'"method": "initialize"' in body or b'"method":"initialize"' in body:
                return httpx.Response(
                    200,
                    headers={
                        "mcp-session-id": "upstream-1",
                        "content-type": "application/json",
                    },
                    content=b'{"jsonrpc":"2.0","id":1,"result":{}}',
                )
            if b"notifications/initialized" in body:
                return httpx.Response(202, content=b"")
            if b"initial_instructions" in body:
                return httpx.Response(
                    200,
                    headers={"content-type": "application/json"},
                    content=b'{"jsonrpc":"2.0","id":2,"result":{"content":[]}}',
                )
            if b"activate_project" in body:
                return httpx.Response(
                    200,
                    headers={"content-type": "application/json"},
                    content=b'{"jsonrpc":"2.0","id":2,"result":{"content":[],"isError":false}}',
                )
            tool_calls.append(url)
            if len(tool_calls) == 1:
                return httpx.Response(404, content=b'{"error":"session not found"}')
            return httpx.Response(
                200,
                headers={"content-type": "application/json"},
                content=b'{"jsonrpc":"2.0","id":3,"result":{"content":[]}}',
            )

        async def post(self, url, **kwargs):
            response = await self.request(
                "POST",
                url,
                content=_json.dumps(kwargs.get("json", {})).encode(),
                headers=kwargs.get("headers"),
            )
            response.request = httpx.Request("POST", url)
            return response

        async def delete(self, url, **kwargs):
            response = httpx.Response(200, content=b"")
            response.request = httpx.Request("DELETE", url)
            return response

    original_lock = serena_multiplex.DownstreamSession.lock_for_migration

    def counted_lock(entry):
        lock_calls.append(entry.workspace)
        return original_lock(entry)

    monkeypatch.setattr(
        serena_multiplex.DownstreamSession, "lock_for_migration", counted_lock
    )
    monkeypatch.setattr(httpx, "AsyncClient", lambda **kwargs: FakeClient())
    app = serena_multiplex.build_app(
        ["kubernaut"],
        "http://default-upstream/mcp",
        allowed_roots=[mapped],
        workspace_upstreams={str(mapped.resolve()): pinned},
    )
    client = TestClient(app)
    initialized = client.post(
        f"/mcp/kubernaut?workspace={urllib.parse.quote(str(mapped))}",
        json={"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
    )
    session = initialized.headers["mcp-session-id"]
    response = client.post(
        f"/mcp/kubernaut?workspace={urllib.parse.quote(str(mapped))}",
        headers={"mcp-session-id": session},
        json={
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "find_symbol", "arguments": {"name_path_pattern": "X"}},
        },
    )

    assert response.status_code == 200
    assert tool_calls == [pinned, pinned]
    assert len(lock_calls) >= 2
