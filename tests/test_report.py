"""Tests for report.py's normalize_server_name() / aggregate_mcp_calls()
(lever #4 of the 2026-07-14 "reduce input tokens" review), and for
collect_ingestion_coverage()'s per-project GitHub issues/PRs scoping and
PROJECT_CONFIGS additions from the 2026-07-15 Engram onboarding +
kubernaut-operator/console tag-scoped recall work.

Cursor prepends a project-workspace prefix (and sometimes an mcpScope
suffix) to MCP server names at call time, fragmenting one correctly
bank-scoped tool's hit-rate stats across near-duplicate rows. These tests
pin the exact prefix/suffix patterns confirmed against live mcp-calls.jsonl
data during the spike (see docs/FINDINGS.md), including the deliberate
carve-out for "user-*" names, which the same spike found correlates with a
real 100%-miss anomaly rather than a cosmetic rename.
"""
from __future__ import annotations

import json
import subprocess
import urllib.request

from engram.maintenance import report


class TestNormalizeServerName:
    def test_plain_name_is_unchanged(self):
        assert report.normalize_server_name("hindsight-docs") == "hindsight-docs"
        assert report.normalize_server_name("cocoindex-code") == "cocoindex-code"
        assert report.normalize_server_name("gopls") == "gopls"

    def test_project_prefix_is_stripped(self):
        assert report.normalize_server_name("kubernaut-hindsight-docs") == "hindsight-docs"
        assert report.normalize_server_name("kubernaut-hindsight-issues") == "hindsight-issues"
        assert report.normalize_server_name("enhancements-hindsight-issues") == "hindsight-issues"

    def test_project_prefix_with_version_segment_is_stripped(self):
        assert report.normalize_server_name("kubernaut-v1.6-hindsight-docs") == "hindsight-docs"
        assert report.normalize_server_name("kubernaut-v1.6-hindsight-issues") == "hindsight-issues"

    def test_bare_hindsight_with_version_prefix_is_stripped(self):
        """Regression guard: "kubernaut-v1.6-hindsight" has no -docs/-issues
        suffix at all, just the base recall tool name -- the prefix regex's
        lookahead must still match "hindsight" on its own, not only when
        followed by "-docs"/"-issues"."""
        assert report.normalize_server_name("project-0-kubernaut-v1.6-hindsight") == "hindsight"

    def test_project_index_prefix_is_stripped(self):
        assert report.normalize_server_name("project-0-kubernaut-hindsight-docs") == "hindsight-docs"
        assert report.normalize_server_name("project-0-kubernaut-cocoindex-code") == "cocoindex-code"

    def test_mcp_scope_suffix_is_stripped(self):
        raw = "project-0-kubernaut-cocoindex-code::mcpScope:profile:ZGVmYXVsdA:project:NTM4M2E5Y2I:cfg:MzU2MjlhNg"
        assert report.normalize_server_name(raw) == "cocoindex-code"

    def test_regression_user_prefix_is_never_stripped(self):
        """Regression guard: live data showed every "user-*" call across
        three tool families was a 100% miss (6/6) -- a real binding anomaly,
        not a cosmetic rename like the project-prefixed variants. Stripping
        it would silently dilute that signal into the main bucket's hit
        rate instead of keeping it visible as its own row."""
        assert report.normalize_server_name("user-cocoindex-code") == "user-cocoindex-code"
        assert report.normalize_server_name("user-hindsight-docs") == "user-hindsight-docs"
        assert report.normalize_server_name("user-hindsight-issues") == "user-hindsight-issues"

    def test_names_with_no_known_tool_suffix_are_unchanged(self):
        assert report.normalize_server_name("unknown") == "unknown"
        assert report.normalize_server_name("cursor-app-control") == "cursor-app-control"
        assert report.normalize_server_name("cursor-ide-browser") == "cursor-ide-browser"


class TestAggregateMcpCallsNormalization:
    def _call(self, server, hit):
        return {"server": server, "hit": hit, "ts": "2026-07-14T00:00:00"}

    def test_regression_near_duplicate_names_roll_up_into_one_row(self):
        """Regression guard for the original bug: before normalization,
        these 4 calls would fragment into 3 separate by_server rows even
        though they're all the same correctly-bound hindsight-docs tool."""
        entries = [
            self._call("hindsight-docs", True),
            self._call("kubernaut-hindsight-docs", True),
            self._call("kubernaut-v1.6-hindsight-docs", True),
            self._call("project-0-kubernaut-hindsight-docs", True),
        ]

        agg = report.aggregate_mcp_calls(entries)

        assert set(agg["by_server"].keys()) == {"hindsight-docs"}
        assert agg["by_server"]["hindsight-docs"]["calls"] == 4
        assert agg["by_server"]["hindsight-docs"]["hit_rate"] == 1.0

    def test_regression_user_scoped_misses_stay_visible_not_diluted(self):
        """Regression guard: folding "user-cocoindex-code" into the main
        "cocoindex-code" bucket would dilute a 100%-miss anomaly down to a
        barely-noticeable dip in an otherwise-healthy hit rate."""
        entries = (
            [self._call("cocoindex-code", True) for _ in range(9)]
            + [self._call("user-cocoindex-code", False) for _ in range(4)]
        )

        agg = report.aggregate_mcp_calls(entries)

        assert agg["by_server"]["cocoindex-code"]["hit_rate"] == 1.0
        assert agg["by_server"]["user-cocoindex-code"]["calls"] == 4
        assert agg["by_server"]["user-cocoindex-code"]["hit_rate"] == 0.0

    def test_by_day_trend_also_uses_normalized_names(self):
        entries = [
            self._call("kubernaut-hindsight-docs", True),
            self._call("hindsight-docs", True),
        ]

        agg = report.aggregate_mcp_calls(entries)

        assert list(agg["by_day"]["2026-07-14"].keys()) == ["hindsight-docs"]
        assert agg["by_day"]["2026-07-14"]["hindsight-docs"] == 2


class TestAggregateGatewayTokenUsage:
    """2026-08-30: rolls up engram_gateway.py's per-call tiktoken estimates
    (~/.engram/logs/gateway-calls.jsonl, written by handle_tools_call)
    into the CLI report. Purely local aggregation over an existing log file
    -- no LLM call of any kind, distinct from (and does not touch)
    nightly-learn.py's retain/reflect pipeline, which stays on-demand-only
    per the 2026-08-13 decision (docs/findings/2026-08.md)."""

    def _call(self, project="praxis-grid", backend="docs", tool="docs_recall", tokens=100, chars=400, is_error=False):
        return {
            "ts": "2026-08-30T00:00:00",
            "project": project,
            "backend": backend,
            "tool": tool,
            "is_error": is_error,
            "result_chars": chars,
            "est_tokens": tokens,
        }

    def test_empty_entries_returns_empty_dict(self):
        assert report.aggregate_gateway_token_usage([]) == {}

    def test_totals_across_all_entries(self):
        entries = [self._call(tokens=100), self._call(tokens=200), self._call(tokens=300)]

        agg = report.aggregate_gateway_token_usage(entries)

        assert agg["total_calls"] == 3
        assert agg["total_est_tokens"] == 600
        assert agg["avg_tokens_per_call"] == 200.0

    def test_breakdown_by_tool(self):
        entries = [
            self._call(tool="docs_recall", tokens=100),
            self._call(tool="docs_recall", tokens=300),
            self._call(tool="issues_recall", tokens=50),
        ]

        agg = report.aggregate_gateway_token_usage(entries)

        assert agg["by_tool"]["docs_recall"]["calls"] == 2
        assert agg["by_tool"]["docs_recall"]["est_tokens"] == 400
        assert agg["by_tool"]["docs_recall"]["avg_tokens_per_call"] == 200.0
        assert agg["by_tool"]["issues_recall"]["calls"] == 1

    def test_breakdown_by_project(self):
        entries = [
            self._call(project="praxis-grid", tokens=100),
            self._call(project="kuadrant", tokens=500),
        ]

        agg = report.aggregate_gateway_token_usage(entries)

        assert agg["by_project"]["praxis-grid"]["est_tokens"] == 100
        assert agg["by_project"]["kuadrant"]["est_tokens"] == 500

    def test_errors_are_counted_per_tool(self):
        entries = [
            self._call(tool="docs_recall", is_error=False),
            self._call(tool="docs_recall", is_error=True),
        ]

        agg = report.aggregate_gateway_token_usage(entries)

        assert agg["by_tool"]["docs_recall"]["errors"] == 1
        assert agg["by_tool"]["docs_recall"]["calls"] == 2

    def test_top_tools_by_tokens_ranks_highest_consumer_first(self):
        entries = [
            self._call(tool="cheap_tool", tokens=10),
            self._call(tool="expensive_tool", tokens=1000),
            self._call(tool="mid_tool", tokens=100),
        ]

        agg = report.aggregate_gateway_token_usage(entries)

        assert agg["top_tools_by_tokens"][0] == "expensive_tool"
        assert agg["top_tools_by_tokens"][-1] == "cheap_tool"

    def test_missing_project_falls_back_to_unknown_bucket(self):
        entries = [self._call(project=None, tokens=50)]

        agg = report.aggregate_gateway_token_usage(entries)

        assert agg["by_project"]["unknown"]["est_tokens"] == 50


class TestProjectConfigsEngram:
    """Mirrors nightly-learn.py's PROJECT_CONFIGS additions from the
    2026-07-15 Engram onboarding -- report.py keeps its own copy, so it can
    drift independently if only one file is edited."""

    def test_engram_config_has_no_issues_repos(self):
        assert "issues_repos" not in report.PROJECT_CONFIGS["engram"]

    def test_engram_config_has_required_keys(self):
        cfg = report.PROJECT_CONFIGS["engram"]
        assert cfg["log_suffix"] == "-engram"
        assert cfg["workspace_prefixes"] == ["Users-jgil-go-src-github-com-jordigilh-engram"]
        assert "engram-docs" in cfg["banks"]

    def test_kubernaut_and_dcm_declare_issues_repos(self):
        assert "jordigilh/kubernaut" in report.PROJECT_CONFIGS["kubernaut"]["issues_repos"]
        assert "dcm-project/dcm" in report.PROJECT_CONFIGS["dcm"]["issues_repos"]


class TestCollectIngestionCoverageProjectScoping:
    """Regression guard for the 2026-07-15 fix: collect_ingestion_coverage()
    used to hardcode a single "jordigilh/kubernaut" gh query, so DCM's (and
    every other project's) GitHub issues/PRs total was always zero. It now
    iterates PROJECT_CONFIGS[project]["issues_repos"] when a project is
    given, or every configured project's repos combined when it is not.
    """

    def _fake_gh_run(self, queried_repos: list[str]):
        def _run(cmd, **kwargs):
            if "--repo" in cmd:
                queried_repos.append(cmd[cmd.index("--repo") + 1])
            result = subprocess.CompletedProcess(cmd, returncode=0, stdout="3\n", stderr="")
            return result
        return _run

    def test_kubernaut_project_only_queries_kubernaut_repos(self, monkeypatch):
        queried: list[str] = []
        monkeypatch.setattr(subprocess, "run", self._fake_gh_run(queried))
        monkeypatch.setattr(urllib.request, "urlopen", lambda *a, **k: (_ for _ in ()).throw(OSError("no network in test")))

        coverage = report.collect_ingestion_coverage(project="kubernaut")

        expected_repos = report.PROJECT_CONFIGS["kubernaut"]["issues_repos"]
        assert len(queried) == 2 * len(expected_repos)  # issues + prs loops
        assert set(queried) == set(expected_repos)
        assert coverage["issues"]["total"] == 3 * len(expected_repos)

    def test_dcm_project_only_queries_dcm_repos(self, monkeypatch):
        queried: list[str] = []
        monkeypatch.setattr(subprocess, "run", self._fake_gh_run(queried))
        monkeypatch.setattr(urllib.request, "urlopen", lambda *a, **k: (_ for _ in ()).throw(OSError("no network in test")))

        coverage = report.collect_ingestion_coverage(project="dcm")

        expected_repos = report.PROJECT_CONFIGS["dcm"]["issues_repos"]
        assert len(queried) == 2 * len(expected_repos)  # issues + prs loops
        assert set(queried) == set(expected_repos)
        assert coverage["issues"]["total"] == 3 * len(expected_repos)

    def test_engram_project_contributes_nothing_to_issues_total(self, monkeypatch):
        """Engram has no issues_repos -- collect_ingestion_coverage() must
        not crash, and must not report a bogus issues/prs total for it."""
        queried: list[str] = []
        monkeypatch.setattr(subprocess, "run", self._fake_gh_run(queried))
        monkeypatch.setattr(urllib.request, "urlopen", lambda *a, **k: (_ for _ in ()).throw(OSError("no network in test")))

        coverage = report.collect_ingestion_coverage(project="engram")

        assert queried == []
        assert "issues" not in coverage
        assert "prs" not in coverage

    def test_no_project_sums_across_all_configured_repos(self, monkeypatch):
        queried: list[str] = []
        monkeypatch.setattr(subprocess, "run", self._fake_gh_run(queried))
        monkeypatch.setattr(urllib.request, "urlopen", lambda *a, **k: (_ for _ in ()).throw(OSError("no network in test")))

        coverage = report.collect_ingestion_coverage(project=None)

        all_repos = [r for cfg in report.PROJECT_CONFIGS.values() for r in cfg.get("issues_repos", [])]
        assert coverage["issues"]["total"] == 3 * len(all_repos)

    def test_engram_bank_and_pgvector_keys_are_populated_from_hindsight_api(self, monkeypatch):
        """Bank/pgvector counts (unlike issues/prs) are always reported for
        every known project regardless of the project= filter."""
        monkeypatch.setattr(subprocess, "run", self._fake_gh_run([]))

        def fake_urlopen(url, timeout=10):
            class _Resp:
                def __enter__(self):
                    return self

                def __exit__(self, *a):
                    return False

                def read(self):
                    return b'{"total_documents": 42}'
            return _Resp()

        monkeypatch.setattr(urllib.request, "urlopen", fake_urlopen)

        coverage = report.collect_ingestion_coverage(project="kubernaut")

        assert coverage["engram_docs_indexed"] == 42


class TestCountPendingContradictions:
    """Regression coverage for the 2026-07-19 fix: report.py used to count
    every line in contradictions-pending.jsonl unconditionally, so the
    "PENDING CONTRADICTIONS" section showed the identical global total under
    every project's report instead of a per-project breakdown. See
    docs/FINDINGS.md.
    """

    def _write_pending(self, tmp_path, entries):
        path = tmp_path / "contradictions-pending.jsonl"
        with open(path, "w") as f:
            for e in entries:
                f.write(json.dumps(e) + "\n")
        return path

    def test_missing_file_returns_zero(self, monkeypatch, tmp_path):
        monkeypatch.setattr(report, "PENDING_CONTRADICTIONS_LOG", tmp_path / "does-not-exist.jsonl")
        assert report.count_pending_contradictions() == 0

    def test_no_project_filter_counts_every_entry(self, monkeypatch, tmp_path):
        path = self._write_pending(tmp_path, [
            {"project": "kubernaut"}, {"project": "dcm"}, {"project": None},
        ])
        monkeypatch.setattr(report, "PENDING_CONTRADICTIONS_LOG", path)

        assert report.count_pending_contradictions() == 3

    def test_project_filter_only_counts_matching_entries(self, monkeypatch, tmp_path):
        path = self._write_pending(tmp_path, [
            {"project": "kubernaut"}, {"project": "kubernaut"}, {"project": "dcm"}, {"project": None},
        ])
        monkeypatch.setattr(report, "PENDING_CONTRADICTIONS_LOG", path)

        assert report.count_pending_contradictions(project="kubernaut") == 2
        assert report.count_pending_contradictions(project="dcm") == 1
        assert report.count_pending_contradictions(project="engram") == 0

    def test_null_project_entries_excluded_from_every_project_scoped_count(self, monkeypatch, tmp_path):
        """Legacy entries written before the fix (project=null) have no safe
        project to backward-compat them to, unlike the effectiveness-log fix
        -- they must not silently count toward any project's total."""
        path = self._write_pending(tmp_path, [{"project": None}, {"project": None}])
        monkeypatch.setattr(report, "PENDING_CONTRADICTIONS_LOG", path)

        assert report.count_pending_contradictions(project="kubernaut") == 0
        assert report.count_pending_contradictions() == 2

    def test_malformed_line_is_skipped_not_fatal(self, monkeypatch, tmp_path):
        path = tmp_path / "contradictions-pending.jsonl"
        path.write_text('not json\n{"project": "kubernaut"}\n')
        monkeypatch.setattr(report, "PENDING_CONTRADICTIONS_LOG", path)

        assert report.count_pending_contradictions(project="kubernaut") == 1


class TestCountFallbackBacklog:
    """fallback-retained.jsonl (GitHub issue #5): windows that fell back to
    local heuristic extraction because hindsight-api's retain call failed
    transiently. Mirrors TestCountPendingContradictions's per-project
    scoping contract."""

    def _write_fallback(self, tmp_path, entries):
        path = tmp_path / "fallback-retained.jsonl"
        with open(path, "w") as f:
            for e in entries:
                f.write(json.dumps(e) + "\n")
        return path

    def test_missing_file_returns_zero(self, monkeypatch, tmp_path):
        monkeypatch.setattr(report, "FALLBACK_RETAINED_LOG", tmp_path / "fallback-retained.jsonl")

        assert report.count_fallback_backlog() == 0

    def test_no_project_filter_counts_every_entry(self, monkeypatch, tmp_path):
        path = self._write_fallback(tmp_path, [
            {"project": "kubernaut"}, {"project": "engram"}, {"project": None},
        ])
        monkeypatch.setattr(report, "FALLBACK_RETAINED_LOG", path)

        assert report.count_fallback_backlog() == 3

    def test_project_filter_only_counts_matching_entries(self, monkeypatch, tmp_path):
        path = self._write_fallback(tmp_path, [
            {"project": "engram"}, {"project": "engram"}, {"project": "kubernaut"},
        ])
        monkeypatch.setattr(report, "FALLBACK_RETAINED_LOG", path)

        assert report.count_fallback_backlog(project="engram") == 2
        assert report.count_fallback_backlog(project="kubernaut") == 1
        assert report.count_fallback_backlog(project="dcm") == 0

    def test_malformed_line_is_skipped_not_fatal(self, monkeypatch, tmp_path):
        path = tmp_path / "fallback-retained.jsonl"
        path.write_text('not json\n{"project": "engram"}\n')
        monkeypatch.setattr(report, "FALLBACK_RETAINED_LOG", path)

        assert report.count_fallback_backlog(project="engram") == 1


class TestExtractMcpToolCall:
    """Direct unit tests for extract_mcp_tool_call(), mirroring the identical
    helper in nightly-learn.py (keep both in sync)."""

    def test_legacy_call_mcp_tool_shape(self):
        block = {"type": "tool_use", "name": "CallMcpTool",
                  "input": {"toolName": "recall", "server": "hindsight-docs"}}
        assert report.extract_mcp_tool_call(block) == ("recall", "hindsight-docs")

    def test_dynamic_call_shape(self):
        block = {"type": "tool_use", "name": "CallDynamicTool",
                  "input": {"namespace": "project-0-kubernaut-hindsight-docs", "toolName": "recall"}}
        assert report.extract_mcp_tool_call(block) == ("recall", "project-0-kubernaut-hindsight-docs")

    def test_direct_tool_returns_none(self):
        block = {"type": "tool_use", "name": "Shell", "input": {}}
        assert report.extract_mcp_tool_call(block) is None


class TestAnalyzeTokenConsumptionRecallDetection:
    """Regression guard for the 2026-07-27 fix: analyze_token_consumption()'s
    has_recall detection only recognized the legacy "CallMcpTool" tool_use
    wrapper. Cursor's ~2026-07-23 switch to the generic "CallDynamicTool"
    wrapper (input={"namespace": ..., "toolName": ...}) made every session
    recorded afterward look like it never used recall -- see
    docs/FINDINGS.md 2026-07-27.
    """

    def _write_transcript(self, path, recall_block):
        messages = [
            {"role": "user", "message": {"role": "user", "content": [{"type": "text", "text": "hi there, please help"}]}},
            {"role": "assistant", "message": {"role": "assistant", "content": [recall_block]}},
            {"role": "user", "message": {"role": "user", "content": [{"type": "text", "text": "thanks"}]}},
        ]
        with open(path, "w") as f:
            for m in messages:
                f.write(json.dumps(m) + "\n")

    def _setup_transcripts_dir(self, monkeypatch, tmp_path):
        project_dir = tmp_path / "Users-jgil-go-src-github-com-jordigilh-kubernaut" / "agent-transcripts"
        project_dir.mkdir(parents=True)
        monkeypatch.setattr(report, "TRANSCRIPTS_GLOB", str(tmp_path / "*" / "agent-transcripts" / "**" / "*.jsonl"))
        monkeypatch.setattr(report, "PROJECTS_ROOT", tmp_path)
        return project_dir

    def test_legacy_call_mcp_tool_is_detected_as_recall(self, monkeypatch, tmp_path):
        project_dir = self._setup_transcripts_dir(monkeypatch, tmp_path)
        self._write_transcript(project_dir / "legacy.jsonl", {
            "type": "tool_use", "name": "CallMcpTool",
            "input": {"toolName": "recall", "server": "hindsight-docs"},
        })

        result = report.analyze_token_consumption(days=7)

        assert result["with_recall"]["sessions"] == 1
        assert result["without_recall"]["sessions"] == 0

    def test_call_dynamic_tool_is_detected_as_recall(self, monkeypatch, tmp_path):
        project_dir = self._setup_transcripts_dir(monkeypatch, tmp_path)
        self._write_transcript(project_dir / "dynamic.jsonl", {
            "type": "tool_use", "name": "CallDynamicTool",
            "input": {"namespace": "project-0-kubernaut-hindsight-docs", "toolName": "recall"},
        })

        result = report.analyze_token_consumption(days=7)

        assert result["with_recall"]["sessions"] == 1
        assert result["without_recall"]["sessions"] == 0

    def test_call_dynamic_tool_non_recall_tool_is_not_detected_as_recall(self, monkeypatch, tmp_path):
        project_dir = self._setup_transcripts_dir(monkeypatch, tmp_path)
        self._write_transcript(project_dir / "gopls.jsonl", {
            "type": "tool_use", "name": "CallDynamicTool",
            "input": {"namespace": "project-0-kubernaut-gopls", "toolName": "go_symbol_references"},
        })

        result = report.analyze_token_consumption(days=7)

        assert result["with_recall"]["sessions"] == 0
        assert result["without_recall"]["sessions"] == 1


def test_load_jsonl_reads_rotated_archives(tmp_path):
    """AU-11/CC7.3: reports must not undercount after a family rotates."""
    import datetime as dt
    import pathlib

    path = tmp_path / "gateway-calls.jsonl"
    archive = pathlib.Path(f"{path}.20261201T000000Z")
    now = dt.datetime.now().isoformat()
    archive.write_text(json.dumps({"ts": now, "tool": "archived"}) + "\n")
    path.write_text(json.dumps({"ts": now, "tool": "active"}) + "\n")

    tools = [entry["tool"] for entry in report.load_jsonl(path, days=7)]

    assert tools == ["archived", "active"]


def test_load_jsonl_orders_same_second_archive_generations_numerically(tmp_path):
    import datetime as dt

    path = tmp_path / "gateway-calls.jsonl"
    now = dt.datetime.now().isoformat()
    stamp = "20261201T000000Z"
    for generation in (10, 1, 2):
        (tmp_path / f"gateway-calls.jsonl.{stamp}-{generation}").write_text(
            json.dumps({"ts": now, "tool": f"g{generation}"}) + "\n"
        )
    (tmp_path / f"gateway-calls.jsonl.{stamp}").write_text(
        json.dumps({"ts": now, "tool": "g0"}) + "\n"
    )

    tools = [entry["tool"] for entry in report.load_jsonl(path, days=7)]

    assert tools == ["g0", "g1", "g2", "g10"]
