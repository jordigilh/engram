"""Tests for nightly-learn.py's core retain logic: the three-tier
contradiction branching in retain_windows() (regression for the 2026-07-13
bug where "queued" items were retained immediately, before human review),
hash-based dedup in retain_windows_deduped(), dedup_graph()'s newest-wins
duplicate removal, find_recent_transcripts()'s workspace_prefixes filtering
(regression for the Fix 1b project-scoping change),
analyze_mcp_effectiveness()'s context_loading_tokens computation (the
"tokens burned before first productive action" metric surfaced in report.py
and DASHBOARD.md as of 2026-07-14), and the fallback-extraction buffering
that engages when api_post() fails transiently (GitHub issue #5).
"""
from __future__ import annotations

import json
from datetime import datetime, timedelta, timezone
from urllib.error import HTTPError, URLError

from engram import contradiction_resolution as cr
from engram import fallback_extract
from engram import project_scope


class TestFindRecentTranscripts:
    def _make_tree(self, tmp_path):
        in_scope = tmp_path / "Users-jgil-go-src-github-com-jordigilh-kubernaut" / "agent-transcripts"
        in_scope.mkdir(parents=True)
        (in_scope / "t1.jsonl").write_text("{}")

        out_of_scope = tmp_path / "Users-jgil-go-src-github-com-someorg-unrelated-repo" / "agent-transcripts"
        out_of_scope.mkdir(parents=True)
        (out_of_scope / "t2.jsonl").write_text("{}")

        return in_scope / "t1.jsonl", out_of_scope / "t2.jsonl"

    def test_regression_workspace_prefixes_filters_out_of_scope_transcripts(self, nightly_learn, tmp_path, monkeypatch):
        t1, t2 = self._make_tree(tmp_path)
        monkeypatch.setattr(nightly_learn, "TRANSCRIPTS_GLOB", str(tmp_path / "*" / "agent-transcripts" / "**" / "*.jsonl"))
        monkeypatch.setattr(nightly_learn, "PROJECTS_ROOT", tmp_path)

        results = nightly_learn.find_recent_transcripts(
            hours=10 ** 9, workspace_prefixes=project_scope.ALLOWED_WORKSPACE_PREFIXES
        )

        assert t1 in results
        assert t2 not in results

    def test_no_workspace_prefixes_returns_everything(self, nightly_learn, tmp_path, monkeypatch):
        """Backward compat: callers that don't pass workspace_prefixes (e.g.
        unscoped historical call sites) still see every transcript."""
        t1, t2 = self._make_tree(tmp_path)
        monkeypatch.setattr(nightly_learn, "TRANSCRIPTS_GLOB", str(tmp_path / "*" / "agent-transcripts" / "**" / "*.jsonl"))
        monkeypatch.setattr(nightly_learn, "PROJECTS_ROOT", tmp_path)

        results = nightly_learn.find_recent_transcripts(hours=10 ** 9, workspace_prefixes=None)

        assert t1 in results
        assert t2 in results

    def test_respects_hours_cutoff(self, nightly_learn, tmp_path, monkeypatch):
        self._make_tree(tmp_path)
        monkeypatch.setattr(nightly_learn, "TRANSCRIPTS_GLOB", str(tmp_path / "*" / "agent-transcripts" / "**" / "*.jsonl"))
        monkeypatch.setattr(nightly_learn, "PROJECTS_ROOT", tmp_path)

        # A negative hours value pushes the cutoff into the far future, which
        # no on-disk file's mtime can satisfy.
        assert nightly_learn.find_recent_transcripts(hours=-10 ** 9) == []


class TestProjectForTranscriptPath:
    """Regression coverage for the 2026-07-19 fix: contradiction queue entries
    had project=null because nothing resolved a transcript path back to
    kubernaut/dcm/engram before calling contradiction_resolution.resolve().
    See docs/FINDINGS.md."""

    def test_resolves_kubernaut_transcript(self, nightly_learn, tmp_path, monkeypatch):
        monkeypatch.setattr(nightly_learn, "PROJECTS_ROOT", tmp_path)
        path = tmp_path / "Users-jgil-go-src-github-com-jordigilh-kubernaut" / "agent-transcripts" / "t1.jsonl"

        assert nightly_learn.project_for_transcript_path(path) == "kubernaut"

    def test_resolves_dcm_transcript(self, nightly_learn, tmp_path, monkeypatch):
        monkeypatch.setattr(nightly_learn, "PROJECTS_ROOT", tmp_path)
        path = tmp_path / "Users-jgil-go-src-github-com-dcm-project-cli" / "agent-transcripts" / "t1.jsonl"

        assert nightly_learn.project_for_transcript_path(path) == "dcm"

    def test_out_of_scope_transcript_resolves_to_none(self, nightly_learn, tmp_path, monkeypatch):
        monkeypatch.setattr(nightly_learn, "PROJECTS_ROOT", tmp_path)
        path = tmp_path / "Users-jgil-go-src-github-com-someorg-unrelated-repo" / "agent-transcripts" / "t1.jsonl"

        assert nightly_learn.project_for_transcript_path(path) is None

    def test_path_outside_projects_root_resolves_to_none(self, nightly_learn, tmp_path, monkeypatch):
        monkeypatch.setattr(nightly_learn, "PROJECTS_ROOT", tmp_path / "projects")
        path = tmp_path / "somewhere-else" / "t1.jsonl"

        assert nightly_learn.project_for_transcript_path(path) is None

    def test_retain_windows_forwards_project_to_resolve(self, nightly_learn, monkeypatch):
        resolve_calls = []
        monkeypatch.setattr(
            nightly_learn.contradiction_resolution, "resolve",
            lambda *a, **k: resolve_calls.append(k.get("project")) or cr.Resolution(action="retain"),
        )
        monkeypatch.setattr(nightly_learn, "api_post", lambda *a, **k: {"usage": {}})

        nightly_learn.retain_windows(["[CORRECTION] User: we don't use HAPI"], "tid-1", project="kubernaut")

        assert resolve_calls == ["kubernaut"]

    def test_retain_windows_deduped_forwards_project(self, nightly_learn, monkeypatch):
        captured = {}

        def fake_retain_windows(windows, tid, project=None):
            captured["project"] = project
            return {"items_retained": 0, "usage": {}, "contradictions_auto_resolved": 0, "contradictions_queued": 0}

        monkeypatch.setattr(nightly_learn, "retain_windows", fake_retain_windows)

        nightly_learn.retain_windows_deduped(["A"], "tid-1", set(), project="dcm")

        assert captured["project"] == "dcm"


class TestRetainWindowsProjectTagging:
    """Regression coverage for the 2026-07-27 fix: the shared-memory bank is
    shared across kubernaut/dcm/engram, but retained items carried no project
    tag, so project-specific content (e.g. kubernaut's FedRAMP/NIST-800-53
    requirements) was indistinguishable from genuinely universal conventions
    and polluted every other project's recall. See docs/FINDINGS.md."""

    def test_project_tag_added_to_plain_instruction_window(self, nightly_learn, monkeypatch):
        posted = []
        monkeypatch.setattr(nightly_learn, "api_post", lambda path, payload: posted.append(payload) or {"success": True, "items_count": 1, "usage": {}})

        nightly_learn.retain_windows(["[INSTRUCTION] User: always write tests first"], "tid-1", project="dcm")

        assert posted[0]["items"][0]["tags"] == ["dcm"]

    def test_no_project_means_no_tags_backward_compat(self, nightly_learn, monkeypatch):
        posted = []
        monkeypatch.setattr(nightly_learn, "api_post", lambda path, payload: posted.append(payload) or {"success": True, "items_count": 1, "usage": {}})

        nightly_learn.retain_windows(["[INSTRUCTION] User: always write tests first"], "tid-1")

        assert "tags" not in posted[0]["items"][0]

    def test_project_tag_combined_with_supersedes_tag_on_auto_resolved(self, nightly_learn, monkeypatch):
        monkeypatch.setattr(cr, "resolve", lambda *a, **k: cr.Resolution(
            action="auto_resolved", superseded_document_id="old-doc", confidence=0.95,
        ))
        posted = []
        monkeypatch.setattr(nightly_learn, "api_post", lambda path, payload: posted.append(payload) or {"success": True, "items_count": 1, "usage": {}})

        nightly_learn.retain_windows(["[CORRECTION] User: we don't use HAPI"], "tid-1", project="kubernaut")

        assert posted[0]["items"][0]["tags"] == ["kubernaut", "CORRECTION", "supersedes-prior-memory"]

    def test_project_tag_added_even_when_correction_has_no_contradiction(self, nightly_learn, monkeypatch):
        monkeypatch.setattr(cr, "resolve", lambda *a, **k: cr.Resolution(action="retain"))
        posted = []
        monkeypatch.setattr(nightly_learn, "api_post", lambda path, payload: posted.append(payload) or {"success": True, "items_count": 1, "usage": {}})

        nightly_learn.retain_windows(["[CORRECTION] User: we don't use HAPI"], "tid-1", project="engram")

        assert posted[0]["items"][0]["tags"] == ["engram"]


class TestRetainWindows:
    def test_non_correction_window_skips_contradiction_check(self, nightly_learn, monkeypatch):
        calls = []
        monkeypatch.setattr(cr, "resolve", lambda *a, **k: calls.append(a) or cr.Resolution(action="retain"))
        monkeypatch.setattr(nightly_learn, "api_post", lambda *a, **k: {"success": True, "items_count": 1, "usage": {}})

        result = nightly_learn.retain_windows(["[INSTRUCTION] User: always write tests first"], "tid-1")

        assert calls == [], "resolve() must only run for [CORRECTION]-tagged windows"
        assert result["items_retained"] == 1

    def test_correction_window_retain_action_posts_without_tags(self, nightly_learn, monkeypatch):
        monkeypatch.setattr(cr, "resolve", lambda *a, **k: cr.Resolution(action="retain"))
        posted = []
        monkeypatch.setattr(nightly_learn, "api_post", lambda path, payload: posted.append(payload) or {"success": True, "items_count": 1, "usage": {}})

        result = nightly_learn.retain_windows(["[CORRECTION] User: we don't use HAPI"], "tid-1")

        assert len(posted) == 1
        assert "tags" not in posted[0]["items"][0]
        assert result["items_retained"] == 1
        assert result["contradictions_auto_resolved"] == 0
        assert result["contradictions_queued"] == 0

    def test_correction_window_auto_resolved_action_posts_with_supersedes_tag(self, nightly_learn, monkeypatch):
        monkeypatch.setattr(cr, "resolve", lambda *a, **k: cr.Resolution(
            action="auto_resolved", superseded_document_id="old-doc", confidence=0.95,
        ))
        posted = []
        monkeypatch.setattr(nightly_learn, "api_post", lambda path, payload: posted.append(payload) or {"success": True, "items_count": 1, "usage": {}})

        result = nightly_learn.retain_windows(["[CORRECTION] User: we don't use HAPI"], "tid-1")

        assert posted[0]["items"][0]["tags"] == ["CORRECTION", "supersedes-prior-memory"]
        assert result["items_retained"] == 1
        assert result["contradictions_auto_resolved"] == 1

    def test_regression_correction_window_queued_action_is_never_retained(self, nightly_learn, monkeypatch):
        """Guards the 2026-07-13 bug: queued items must NOT be retained --
        they are withheld pending human review in review-contradictions.py."""
        monkeypatch.setattr(cr, "resolve", lambda *a, **k: cr.Resolution(
            action="queued", superseded_document_id="old-doc", confidence=0.5,
        ))
        posted = []
        monkeypatch.setattr(nightly_learn, "api_post", lambda path, payload: posted.append(payload) or {"success": True})

        result = nightly_learn.retain_windows(["[CORRECTION] User: we don't use HAPI"], "tid-1")

        assert posted == [], "api_post must not be called for a queued resolution"
        assert result["items_retained"] == 0
        assert result["contradictions_queued"] == 1

    def test_mixed_batch_only_posts_for_retain_and_auto_resolved(self, nightly_learn, monkeypatch):
        actions = iter(["retain", "queued", "auto_resolved"])

        def fake_resolve(*a, **k):
            action = next(actions)
            return cr.Resolution(action=action, superseded_document_id="old-doc" if action != "retain" else None, confidence=0.5)

        monkeypatch.setattr(cr, "resolve", fake_resolve)
        posted = []
        monkeypatch.setattr(nightly_learn, "api_post", lambda path, payload: posted.append(payload) or {"success": True, "items_count": 1, "usage": {}})

        windows = [
            "[CORRECTION] User: statement A",
            "[CORRECTION] User: statement B",
            "[CORRECTION] User: statement C",
        ]
        result = nightly_learn.retain_windows(windows, "tid-1")

        assert len(posted) == 2, "only retain + auto_resolved should call api_post, queued must be skipped"
        assert result["items_retained"] == 2
        assert result["contradictions_auto_resolved"] == 1
        assert result["contradictions_queued"] == 1

    def test_api_post_exception_is_caught_and_logged(self, nightly_learn, monkeypatch):
        monkeypatch.setattr(cr, "resolve", lambda *a, **k: cr.Resolution(action="retain"))

        def raise_error(path, payload):
            raise RuntimeError("network down")

        monkeypatch.setattr(nightly_learn, "api_post", raise_error)

        result = nightly_learn.retain_windows(["[CORRECTION] User: we don't use HAPI"], "tid-1")
        assert result["items_retained"] == 0

    def test_api_post_success_false_does_not_increment_items_retained(self, nightly_learn, monkeypatch):
        monkeypatch.setattr(cr, "resolve", lambda *a, **k: cr.Resolution(action="retain"))
        monkeypatch.setattr(nightly_learn, "api_post", lambda path, payload: {"success": False})

        result = nightly_learn.retain_windows(["[CORRECTION] User: we don't use HAPI"], "tid-1")
        assert result["items_retained"] == 0


class TestRetainWindowsFallback:
    """No-LLM fallback extraction (GitHub issue #5): hindsight-api's Haiku
    extraction is server-side, not local (see docs/FINDINGS.md 2026-07-29) --
    retain_windows() can't wrap a local Haiku call, but it can (and today
    doesn't) recover from a transient api_post() failure instead of silently
    dropping the window. Transient transport failures buffer locally via
    fallback_extract.record_fallback(); genuinely unexpected exceptions do
    NOT, per the issue's "not all exceptions" acceptance criterion.
    """

    def test_http_error_buffers_window_via_fallback_extract(self, nightly_learn, monkeypatch, tmp_path):
        monkeypatch.setattr(cr, "resolve", lambda *a, **k: cr.Resolution(action="retain"))
        monkeypatch.setattr(fallback_extract, "FALLBACK_LOG_PATH", tmp_path / "fallback-retained.jsonl")

        def raise_http_error(path, payload):
            raise HTTPError(path, 503, "Service Unavailable", {}, None)

        monkeypatch.setattr(nightly_learn, "api_post", raise_http_error)

        result = nightly_learn.retain_windows(["[CORRECTION] User: we don't use HAPI"], "tid-1", project="engram")

        assert result["items_retained"] == 0
        assert result["fallback_used"] == 1
        backlog = fallback_extract.load_backlog()
        assert len(backlog) == 1
        assert backlog[0]["transcript_id"] == "tid-1"
        assert backlog[0]["project"] == "engram"
        assert backlog[0]["tags"] == ["fallback-extraction"]

    def test_url_error_buffers_window_via_fallback_extract(self, nightly_learn, monkeypatch, tmp_path):
        monkeypatch.setattr(cr, "resolve", lambda *a, **k: cr.Resolution(action="retain"))
        monkeypatch.setattr(fallback_extract, "FALLBACK_LOG_PATH", tmp_path / "fallback-retained.jsonl")

        def raise_url_error(path, payload):
            raise URLError("connection refused")

        monkeypatch.setattr(nightly_learn, "api_post", raise_url_error)

        result = nightly_learn.retain_windows(["[CORRECTION] User: we don't use HAPI"], "tid-1")

        assert result["fallback_used"] == 1
        assert len(fallback_extract.load_backlog()) == 1

    def test_non_transient_exception_is_not_buffered_as_fallback(self, nightly_learn, monkeypatch, tmp_path):
        """A bug in this repo's own code (e.g. a KeyError from a malformed
        response) must not be silently treated as a Vertex-AI-outage case --
        it's logged and the window is skipped, same as before, but never
        reaches fallback_extract.record_fallback()."""
        monkeypatch.setattr(cr, "resolve", lambda *a, **k: cr.Resolution(action="retain"))
        monkeypatch.setattr(fallback_extract, "FALLBACK_LOG_PATH", tmp_path / "fallback-retained.jsonl")

        def raise_value_error(path, payload):
            raise ValueError("unexpected response shape")

        monkeypatch.setattr(nightly_learn, "api_post", raise_value_error)

        result = nightly_learn.retain_windows(["[CORRECTION] User: we don't use HAPI"], "tid-1")

        assert result["items_retained"] == 0
        assert result["fallback_used"] == 0
        assert fallback_extract.load_backlog() == []

    def test_regression_preexisting_runtime_error_still_caught_not_buffered(self, nightly_learn, monkeypatch, tmp_path):
        """Guards the pre-existing test_api_post_exception_is_caught_and_logged
        behavior: a plain RuntimeError must still result in items_retained==0
        (nothing crashes the batch), but per the corrected design it must not
        be misclassified as a transient/fallback-eligible failure either."""
        monkeypatch.setattr(cr, "resolve", lambda *a, **k: cr.Resolution(action="retain"))
        monkeypatch.setattr(fallback_extract, "FALLBACK_LOG_PATH", tmp_path / "fallback-retained.jsonl")

        def raise_runtime_error(path, payload):
            raise RuntimeError("network down")

        monkeypatch.setattr(nightly_learn, "api_post", raise_runtime_error)

        result = nightly_learn.retain_windows(["[CORRECTION] User: we don't use HAPI"], "tid-1")

        assert result["items_retained"] == 0
        assert result["fallback_used"] == 0

    def test_fallback_used_defaults_to_zero_on_clean_batch(self, nightly_learn, monkeypatch):
        monkeypatch.setattr(cr, "resolve", lambda *a, **k: cr.Resolution(action="retain"))
        monkeypatch.setattr(nightly_learn, "api_post", lambda path, payload: {"success": True, "items_count": 1, "usage": {}})

        result = nightly_learn.retain_windows(["[CORRECTION] User: we don't use HAPI"], "tid-1")

        assert result["fallback_used"] == 0


class TestReprocessFallbackBacklog:
    """--mode reprocess-fallback (GitHub issue #5): retries buffered entries
    once hindsight-api's Vertex AI dependency may have recovered, keeping
    only the still-failing ones."""

    def test_empty_backlog_is_a_no_op(self, nightly_learn, monkeypatch, tmp_path):
        monkeypatch.setattr(fallback_extract, "FALLBACK_LOG_PATH", tmp_path / "fallback-retained.jsonl")

        result = nightly_learn.reprocess_fallback_backlog()

        assert result == {"attempted": 0, "recovered": 0, "still_failing": 0}

    def test_successful_retry_removes_entry_from_backlog(self, nightly_learn, monkeypatch, tmp_path):
        monkeypatch.setattr(fallback_extract, "FALLBACK_LOG_PATH", tmp_path / "fallback-retained.jsonl")
        fallback_extract.record_fallback("[CORRECTION] User: statement A", "tid-1", "engram", {}, "reason1")
        monkeypatch.setattr(nightly_learn, "api_post", lambda path, payload: {"success": True, "items_count": 1, "usage": {}})

        result = nightly_learn.reprocess_fallback_backlog()

        assert result == {"attempted": 1, "recovered": 1, "still_failing": 0}
        assert fallback_extract.load_backlog() == []

    def test_still_failing_entry_remains_buffered(self, nightly_learn, monkeypatch, tmp_path):
        monkeypatch.setattr(fallback_extract, "FALLBACK_LOG_PATH", tmp_path / "fallback-retained.jsonl")
        fallback_extract.record_fallback("[CORRECTION] User: statement A", "tid-1", "engram", {}, "reason1")

        def raise_http_error(path, payload):
            raise HTTPError(path, 503, "down", {}, None)

        monkeypatch.setattr(nightly_learn, "api_post", raise_http_error)

        result = nightly_learn.reprocess_fallback_backlog()

        assert result == {"attempted": 1, "recovered": 0, "still_failing": 1}
        assert len(fallback_extract.load_backlog()) == 1

    def test_mixed_backlog_only_prunes_recovered_entries(self, nightly_learn, monkeypatch, tmp_path):
        monkeypatch.setattr(fallback_extract, "FALLBACK_LOG_PATH", tmp_path / "fallback-retained.jsonl")
        fallback_extract.record_fallback("A", "tid-1", "engram", {}, "reason1")
        fallback_extract.record_fallback("B", "tid-2", "engram", {}, "reason2")
        outcomes = iter([{"success": True, "items_count": 1, "usage": {}}, None])

        def fake_post(path, payload):
            outcome = next(outcomes)
            if outcome is None:
                raise HTTPError(path, 503, "down", {}, None)
            return outcome

        monkeypatch.setattr(nightly_learn, "api_post", fake_post)

        result = nightly_learn.reprocess_fallback_backlog()

        assert result == {"attempted": 2, "recovered": 1, "still_failing": 1}
        remaining = fallback_extract.load_backlog()
        assert len(remaining) == 1
        assert remaining[0]["window"] == "B"


class TestRetainWindowsDeduped:
    def test_new_windows_are_retained_and_hashed(self, nightly_learn, monkeypatch):
        retain_calls = []
        monkeypatch.setattr(nightly_learn, "retain_windows", lambda windows, tid, project=None: retain_calls.append(list(windows)) or {
            "items_retained": len(windows), "usage": {}, "contradictions_auto_resolved": 0, "contradictions_queued": 0,
        })

        seen_hashes = set()
        result = nightly_learn.retain_windows_deduped(["A", "B"], "tid-1", seen_hashes)

        assert retain_calls == [["A", "B"]]
        assert result["items_retained"] == 2
        assert result["skipped_duplicates"] == 0
        assert len(seen_hashes) == 2

    def test_previously_seen_hash_is_skipped_on_second_call(self, nightly_learn, monkeypatch):
        retain_calls = []
        monkeypatch.setattr(nightly_learn, "retain_windows", lambda windows, tid, project=None: retain_calls.append(list(windows)) or {
            "items_retained": len(windows), "usage": {}, "contradictions_auto_resolved": 0, "contradictions_queued": 0,
        })

        seen_hashes = set()
        nightly_learn.retain_windows_deduped(["A", "B"], "tid-1", seen_hashes)
        result2 = nightly_learn.retain_windows_deduped(["A", "C"], "tid-1", seen_hashes)

        assert retain_calls[-1] == ["C"], "A should be skipped as already-seen"
        assert result2["skipped_duplicates"] == 1
        assert result2["items_retained"] == 1

    def test_all_duplicates_short_circuits_without_calling_retain_windows(self, nightly_learn, monkeypatch):
        import hashlib

        # Pre-seed the hash directly (mirrors retain_windows_deduped()'s own
        # hashing) rather than priming via a real call, so retain_windows can
        # be mocked to fail loudly for the entire test.
        seen_hashes = {hashlib.sha256(b"A").hexdigest()}

        def fail_if_called(windows, tid):
            raise AssertionError("retain_windows should not be called when everything is a duplicate")

        monkeypatch.setattr(nightly_learn, "retain_windows", fail_if_called)

        result = nightly_learn.retain_windows_deduped(["A"], "tid-1", seen_hashes)

        assert result["items_retained"] == 0
        assert result["skipped_duplicates"] == 1


class TestDedupGraph:
    def test_keeps_newest_document_per_content_hash_and_deletes_the_rest(self, nightly_learn, monkeypatch):
        docs_page = [
            {"id": "old-1", "content_hash": "h1", "created_at": "2026-01-01T00:00:00Z"},
            {"id": "newest-1", "content_hash": "h1", "created_at": "2026-03-01T00:00:00Z"},
            {"id": "mid-1", "content_hash": "h1", "created_at": "2026-02-01T00:00:00Z"},
            {"id": "unique-1", "content_hash": "h2", "created_at": "2026-01-01T00:00:00Z"},
        ]

        call_count = {"n": 0}

        def fake_api_get(path):
            call_count["n"] += 1
            if call_count["n"] == 1:
                return {"documents": docs_page}
            return {"documents": []}

        monkeypatch.setattr(nightly_learn, "api_get", fake_api_get)

        deleted_ids = []

        def fake_urlopen(req, timeout=10):
            deleted_ids.append(req.full_url.rsplit("/", 1)[-1])
            return None

        monkeypatch.setattr(nightly_learn, "urlopen", fake_urlopen)

        deleted_count = nightly_learn.dedup_graph("shared-memory")

        assert deleted_count == 2
        assert set(deleted_ids) == {"old-1", "mid-1"}
        assert "newest-1" not in deleted_ids
        assert "unique-1" not in deleted_ids

    def test_no_duplicates_returns_zero_without_deleting(self, nightly_learn, monkeypatch):
        docs_page = [{"id": "a", "content_hash": "h1", "created_at": "2026-01-01T00:00:00Z"}]

        monkeypatch.setattr(nightly_learn, "api_get", lambda path: {"documents": docs_page})

        def fail_if_called(req, timeout=10):
            raise AssertionError("urlopen should not be called when there are no duplicates")

        monkeypatch.setattr(nightly_learn, "urlopen", fail_if_called)

        assert nightly_learn.dedup_graph("shared-memory") == 0


class TestContextLoadingTokens:
    """context_loading_tokens (chars before first productive action, ÷4) is
    the metric proposed by the 2026-07-14 "reduce input tokens" review to
    surface in report.py/DASHBOARD.md. These tests pin its computation so a
    future refactor of analyze_mcp_effectiveness()'s message loop can't
    silently change what "before first productive action" means.
    """

    RECALL_TOOL_USE = {"toolName": "recall", "server": "hindsight-docs"}

    def _write_transcript(self, path, recall_input=None):
        """A 6-message transcript: two user messages before any tool use (one
        of them large, for a precisely predictable char count), an assistant
        turn that only calls recall (non-productive), one more user message,
        then a productive (Write) assistant turn, then a trailing user
        message. Everything up to and including the pre-Write user message
        counts as preamble; the Write turn and everything after does not.
        """
        recall_input = recall_input if recall_input is not None else self.RECALL_TOOL_USE
        messages = [
            {"role": "user", "message": {"role": "user", "content": [{"type": "text", "text": "hi"}]}},
            {"role": "user", "message": {"role": "user", "content": [{"type": "text", "text": "A" * 20000}]}},
            {"role": "assistant", "message": {"role": "assistant", "content": [
                {"type": "tool_use", "name": "CallMcpTool", "input": recall_input},
            ]}},
            {"role": "user", "message": {"role": "user", "content": [{"type": "text", "text": "ok"}]}},
            {"role": "assistant", "message": {"role": "assistant", "content": [
                {"type": "tool_use", "name": "Write", "input": {}},
            ]}},
            {"role": "user", "message": {"role": "user", "content": [{"type": "text", "text": "done"}]}},
        ]
        with open(path, "w") as f:
            for m in messages:
                f.write(json.dumps(m) + "\n")
        recall_tool_use_chars = len(json.dumps(recall_input))
        expected_preamble_chars = len("hi") + 20000 + recall_tool_use_chars + len("ok")
        return expected_preamble_chars

    def test_context_loading_tokens_stops_at_first_productive_action(self, nightly_learn, tmp_path, monkeypatch):
        monkeypatch.setattr(nightly_learn, "is_correction", lambda text: False)
        path = tmp_path / "t1.jsonl"
        expected_preamble_chars = self._write_transcript(path)

        result = nightly_learn.analyze_mcp_effectiveness([path], report_date=nightly_learn.date(2026, 7, 14))

        rs = result["recall_session_stats"]
        assert rs["sessions"] == 1
        assert rs["avg_context_loading_tokens"] == round(expected_preamble_chars / 4)

    def test_context_loading_tokens_excludes_the_productive_turn_itself(self, nightly_learn, tmp_path, monkeypatch):
        """Regression guard: the Write tool_use turn's own chars must not be
        folded into the preamble, even though it's the very next message
        after the boundary -- otherwise every session's context_loading_tokens
        would silently drift upward as tool inputs grow."""
        monkeypatch.setattr(nightly_learn, "is_correction", lambda text: False)
        path = tmp_path / "t2.jsonl"
        self._write_transcript(path)

        result = nightly_learn.analyze_mcp_effectiveness([path], report_date=nightly_learn.date(2026, 7, 14))

        rs = result["recall_session_stats"]
        # A non-trivial (>=20000-char) Write input would move the average if
        # it leaked into the preamble; confirm it stays pinned to the
        # small-preamble expectation regardless of Write's own payload size.
        big_write_path = tmp_path / "t3.jsonl"
        messages = []
        with open(path) as f:
            for line in f:
                messages.append(json.loads(line))
        messages[4]["message"]["content"][0]["input"] = {"padding": "B" * 50000}
        with open(big_write_path, "w") as f:
            for m in messages:
                f.write(json.dumps(m) + "\n")

        result2 = nightly_learn.analyze_mcp_effectiveness([big_write_path], report_date=nightly_learn.date(2026, 7, 14))
        rs2 = result2["recall_session_stats"]
        assert rs2["avg_context_loading_tokens"] == rs["avg_context_loading_tokens"]


class TestRecallBanksPerProject:
    """Regression guard for the 2026-07-15 fix to analyze_mcp_effectiveness():
    RECALL_BANKS/CODE_BANK used to be hardcoded to kubernaut's server names
    ("hindsight", "hindsight-docs", "hindsight-issues", "cocoindex-code"),
    which silently zeroed out banks_recalled (and the with_cocoindex
    exploration-efficiency bucket) for every other project -- DCM's
    "dcm-docs"/"dcm-issues"/"dcm-code" server names never matched, so DCM
    sessions always looked like they never used cocoindex regardless of
    reality. Both now derive from PROJECT_CONFIGS[project]["recall_banks"]/
    ["code_bank"].
    """

    def _write_minimal_transcript(self, path, recall_server):
        messages = [
            {"role": "user", "message": {"role": "user", "content": [{"type": "text", "text": "hi"}]}},
            {"role": "assistant", "message": {"role": "assistant", "content": [
                {"type": "tool_use", "name": "CallMcpTool",
                 "input": {"toolName": "recall", "server": recall_server}},
            ]}},
            {"role": "user", "message": {"role": "user", "content": [{"type": "text", "text": "ok"}]}},
            {"role": "assistant", "message": {"role": "assistant", "content": [
                {"type": "tool_use", "name": "Write", "input": {}},
            ]}},
            {"role": "user", "message": {"role": "user", "content": [{"type": "text", "text": "thanks"}]}},
            {"role": "assistant", "message": {"role": "assistant", "content": [
                {"type": "tool_use", "name": "Read", "input": {}},
            ]}},
        ]
        with open(path, "w") as f:
            for m in messages:
                f.write(json.dumps(m) + "\n")

    def test_regression_dcm_code_bank_is_counted_for_dcm_project(self, nightly_learn, tmp_path, monkeypatch):
        monkeypatch.setattr(nightly_learn, "is_correction", lambda text: False)
        path = tmp_path / "dcm-session.jsonl"
        self._write_minimal_transcript(path, recall_server="dcm-code")

        result = nightly_learn.analyze_mcp_effectiveness(
            [path], project="dcm", report_date=nightly_learn.date(2026, 7, 15),
        )

        assert result["exploration_efficiency"]["with_cocoindex"]["sessions"] == 1

    def test_kubernaut_cocoindex_code_bank_still_counted_by_default(self, nightly_learn, tmp_path, monkeypatch):
        """Non-regression: kubernaut's own server name must keep working."""
        monkeypatch.setattr(nightly_learn, "is_correction", lambda text: False)
        path = tmp_path / "kubernaut-session.jsonl"
        self._write_minimal_transcript(path, recall_server="cocoindex-code")

        result = nightly_learn.analyze_mcp_effectiveness(
            [path], project="kubernaut", report_date=nightly_learn.date(2026, 7, 15),
        )

        assert result["exploration_efficiency"]["with_cocoindex"]["sessions"] == 1

    def test_dcm_server_name_not_counted_under_kubernaut_project(self, nightly_learn, tmp_path, monkeypatch):
        """Cross-check: a dcm-code recall analyzed under project="kubernaut"
        must NOT count as cocoindex usage -- proves the bank set is genuinely
        derived per-project, not just widened to accept everything."""
        monkeypatch.setattr(nightly_learn, "is_correction", lambda text: False)
        path = tmp_path / "mismatched-session.jsonl"
        self._write_minimal_transcript(path, recall_server="dcm-code")

        result = nightly_learn.analyze_mcp_effectiveness(
            [path], project="kubernaut", report_date=nightly_learn.date(2026, 7, 15),
        )

        assert result["exploration_efficiency"]["with_cocoindex"]["sessions"] == 0

    def test_engram_cocoindex_code_bank_is_counted(self, nightly_learn, tmp_path, monkeypatch):
        monkeypatch.setattr(nightly_learn, "is_correction", lambda text: False)
        path = tmp_path / "engram-session.jsonl"
        self._write_minimal_transcript(path, recall_server="cocoindex-code")

        result = nightly_learn.analyze_mcp_effectiveness(
            [path], project="engram", report_date=nightly_learn.date(2026, 7, 15),
        )

        assert result["exploration_efficiency"]["with_cocoindex"]["sessions"] == 1

    def test_unknown_project_falls_back_to_kubernaut_recall_banks_without_crashing(self, nightly_learn, tmp_path, monkeypatch):
        monkeypatch.setattr(nightly_learn, "is_correction", lambda text: False)
        path = tmp_path / "unknown-project-session.jsonl"
        self._write_minimal_transcript(path, recall_server="cocoindex-code")

        result = nightly_learn.analyze_mcp_effectiveness(
            [path], project="some-future-project", report_date=nightly_learn.date(2026, 7, 15),
        )

        assert result["exploration_efficiency"]["with_cocoindex"]["sessions"] == 1


class TestCallDynamicToolRecallDetection:
    """Regression guard for the 2026-07-27 fix: Cursor replaced the legacy
    "CallMcpTool" tool_use wrapper with a generic "CallDynamicTool" wrapper
    (input={"namespace": ..., "toolName": ...}) around 2026-07-23. Every
    session recorded through this new shape silently looked like it never
    called recall, driving reported recall adoption to 0% even though real
    usage was unaffected -- see docs/FINDINGS.md 2026-07-27. These tests pin
    both the legacy and new shapes so a future Cursor change can't silently
    repeat this.
    """

    def _write_transcript(self, path, recall_block, extra_blocks=None):
        # analyze_mcp_effectiveness() skips any transcript with fewer than 6
        # messages, so pad to that minimum regardless of what's under test.
        assistant_content = [recall_block] + (extra_blocks or [])
        messages = [
            {"role": "user", "message": {"role": "user", "content": [{"type": "text", "text": "hi"}]}},
            {"role": "assistant", "message": {"role": "assistant", "content": assistant_content}},
            {"role": "user", "message": {"role": "user", "content": [{"type": "text", "text": "ok"}]}},
            {"role": "assistant", "message": {"role": "assistant", "content": [
                {"type": "tool_use", "name": "Write", "input": {}},
            ]}},
            {"role": "user", "message": {"role": "user", "content": [{"type": "text", "text": "thanks"}]}},
            {"role": "assistant", "message": {"role": "assistant", "content": [
                {"type": "tool_use", "name": "Read", "input": {}},
            ]}},
        ]
        with open(path, "w") as f:
            for m in messages:
                f.write(json.dumps(m) + "\n")

    def test_legacy_call_mcp_tool_still_detected(self, nightly_learn, tmp_path, monkeypatch):
        monkeypatch.setattr(nightly_learn, "is_correction", lambda text: False)
        path = tmp_path / "legacy.jsonl"
        self._write_transcript(path, {
            "type": "tool_use", "name": "CallMcpTool",
            "input": {"toolName": "recall", "server": "hindsight-docs"},
        })

        result = nightly_learn.analyze_mcp_effectiveness(
            [path], project="kubernaut", report_date=nightly_learn.date(2026, 7, 27),
        )

        assert result["exploration_efficiency"]["with_recall"]["sessions"] == 1

    def test_call_dynamic_tool_project_scoped_namespace_is_detected(self, nightly_learn, tmp_path, monkeypatch):
        """namespace="project-0-kubernaut-hindsight-docs" must resolve to the
        raw bank "hindsight-docs", not go undetected or get miscounted.
        Bank resolution itself is pinned directly in
        TestExtractMcpToolCall::test_resolve_recalled_bank_matches_longest_suffix_first."""
        monkeypatch.setattr(nightly_learn, "is_correction", lambda text: False)
        path = tmp_path / "dynamic-project-scoped.jsonl"
        self._write_transcript(path, {
            "type": "tool_use", "name": "CallDynamicTool",
            "input": {"namespace": "project-0-kubernaut-hindsight-docs", "toolName": "recall"},
        })

        result = nightly_learn.analyze_mcp_effectiveness(
            [path], project="kubernaut", report_date=nightly_learn.date(2026, 7, 27),
        )

        assert result["exploration_efficiency"]["with_recall"]["sessions"] == 1

    def test_call_dynamic_tool_global_user_namespace_is_detected(self, nightly_learn, tmp_path, monkeypatch):
        """namespace="user-hindsight" (global, non-project-scoped bank) must
        still be detected as a recall call."""
        monkeypatch.setattr(nightly_learn, "is_correction", lambda text: False)
        path = tmp_path / "dynamic-user-scoped.jsonl"
        self._write_transcript(path, {
            "type": "tool_use", "name": "CallDynamicTool",
            "input": {"namespace": "user-hindsight", "toolName": "recall"},
        })

        result = nightly_learn.analyze_mcp_effectiveness(
            [path], project="kubernaut", report_date=nightly_learn.date(2026, 7, 27),
        )

        assert result["exploration_efficiency"]["with_recall"]["sessions"] == 1

    def test_call_dynamic_tool_cocoindex_code_bank_counts_as_cocoindex_usage(self, nightly_learn, tmp_path, monkeypatch):
        monkeypatch.setattr(nightly_learn, "is_correction", lambda text: False)
        path = tmp_path / "dynamic-cocoindex.jsonl"
        self._write_transcript(path, {
            "type": "tool_use", "name": "CallDynamicTool",
            "input": {"namespace": "project-0-kubernaut-v1.5-cocoindex-code", "toolName": "recall"},
        })

        result = nightly_learn.analyze_mcp_effectiveness(
            [path], project="kubernaut", report_date=nightly_learn.date(2026, 7, 27),
        )

        assert result["exploration_efficiency"]["with_cocoindex"]["sessions"] == 1

    def test_call_dynamic_tool_non_recall_tool_does_not_count_as_recall(self, nightly_learn, tmp_path, monkeypatch):
        """A gopls call routed through CallDynamicTool must not be mistaken
        for a recall call just because it shares the wrapper name."""
        monkeypatch.setattr(nightly_learn, "is_correction", lambda text: False)
        path = tmp_path / "dynamic-gopls.jsonl"
        self._write_transcript(path, {
            "type": "tool_use", "name": "CallDynamicTool",
            "input": {"namespace": "project-0-kubernaut-gopls", "toolName": "go_symbol_references"},
        })

        result = nightly_learn.analyze_mcp_effectiveness(
            [path], project="kubernaut", report_date=nightly_learn.date(2026, 7, 27),
        )

        assert result["exploration_efficiency"]["with_recall"]["sessions"] == 0
        assert result["exploration_efficiency"]["without_recall"]["sessions"] == 1

    def test_call_dynamic_tool_cursor_namespace_task_is_classified_as_exploration(self, nightly_learn, tmp_path, monkeypatch):
        """Task/WebSearch are dispatched via CallDynamicTool(namespace="cursor")
        -- must still be recognized as EXPLORATION_TOOLS by their unwrapped
        toolName, not silently ignored because the wrapper name isn't in the
        set."""
        monkeypatch.setattr(nightly_learn, "is_correction", lambda text: False)
        path = tmp_path / "dynamic-cursor-task.jsonl"
        messages = [
            {"role": "user", "message": {"role": "user", "content": [{"type": "text", "text": "hi"}]}},
            {"role": "assistant", "message": {"role": "assistant", "content": [
                {"type": "tool_use", "name": "CallDynamicTool",
                 "input": {"namespace": "cursor", "toolName": "Task"}},
            ]}},
            {"role": "user", "message": {"role": "user", "content": [{"type": "text", "text": "ok"}]}},
            {"role": "assistant", "message": {"role": "assistant", "content": [
                {"type": "tool_use", "name": "Write", "input": {}},
            ]}},
            {"role": "user", "message": {"role": "user", "content": [{"type": "text", "text": "thanks"}]}},
            {"role": "assistant", "message": {"role": "assistant", "content": [
                {"type": "tool_use", "name": "Read", "input": {}},
            ]}},
        ]
        with open(path, "w") as f:
            for m in messages:
                f.write(json.dumps(m) + "\n")

        result = nightly_learn.analyze_mcp_effectiveness(
            [path], project="kubernaut", report_date=nightly_learn.date(2026, 7, 27),
        )

        # No recall call in this transcript, so it lands in without_recall;
        # the Task call (unwrapped from CallDynamicTool) must still count as
        # one exploration action before the productive Write turn.
        assert result["exploration_efficiency"]["without_recall"]["avg_exploration_before_productive"] == 1


class TestExtractMcpToolCall:
    """Direct unit tests for the extract_mcp_tool_call/effective_tool_name/
    resolve_recalled_bank helpers introduced by the 2026-07-27 fix, isolated
    from the full analyze_mcp_effectiveness() pipeline."""

    def test_extract_mcp_tool_call_legacy_shape(self, nightly_learn):
        block = {"type": "tool_use", "name": "CallMcpTool",
                  "input": {"toolName": "recall", "server": "hindsight-docs"}}
        assert nightly_learn.extract_mcp_tool_call(block) == ("recall", "hindsight-docs")

    def test_extract_mcp_tool_call_dynamic_shape(self, nightly_learn):
        block = {"type": "tool_use", "name": "CallDynamicTool",
                  "input": {"namespace": "user-hindsight", "toolName": "recall"}}
        assert nightly_learn.extract_mcp_tool_call(block) == ("recall", "user-hindsight")

    def test_extract_mcp_tool_call_returns_none_for_direct_tool(self, nightly_learn):
        block = {"type": "tool_use", "name": "Shell", "input": {}}
        assert nightly_learn.extract_mcp_tool_call(block) is None

    def test_effective_tool_name_unwraps_cursor_namespace(self, nightly_learn):
        block = {"type": "tool_use", "name": "CallDynamicTool",
                  "input": {"namespace": "cursor", "toolName": "WebSearch"}}
        assert nightly_learn.effective_tool_name(block) == "WebSearch"

    def test_effective_tool_name_leaves_mcp_calls_wrapped(self, nightly_learn):
        block = {"type": "tool_use", "name": "CallDynamicTool",
                  "input": {"namespace": "user-hindsight", "toolName": "recall"}}
        assert nightly_learn.effective_tool_name(block) == "CallDynamicTool"

    def test_effective_tool_name_passes_through_direct_tools(self, nightly_learn):
        block = {"type": "tool_use", "name": "Shell", "input": {}}
        assert nightly_learn.effective_tool_name(block) == "Shell"

    def test_resolve_recalled_bank_matches_longest_suffix_first(self, nightly_learn):
        banks = {"hindsight", "hindsight-docs", "hindsight-issues"}
        assert nightly_learn.resolve_recalled_bank(
            "project-0-kubernaut-v1.5-hindsight-docs", banks
        ) == "hindsight-docs"

    def test_resolve_recalled_bank_matches_user_prefix(self, nightly_learn):
        banks = {"hindsight", "hindsight-docs"}
        assert nightly_learn.resolve_recalled_bank("user-hindsight", banks) == "hindsight"

    def test_resolve_recalled_bank_returns_none_for_non_bank_namespace(self, nightly_learn):
        banks = {"hindsight", "hindsight-docs"}
        assert nightly_learn.resolve_recalled_bank("project-0-kubernaut-gopls", banks) is None


class TestProjectConfigsEngram:
    """The engram PROJECT_CONFIGS entry added during the 2026-07-15 Engram
    onboarding -- pins its shape so a future edit can't silently drop a
    required key (e.g. workspace_prefixes, which project-scopes ingestion)."""

    def test_engram_config_has_required_keys(self, nightly_learn):
        cfg = nightly_learn.PROJECT_CONFIGS["engram"]
        assert cfg["log_suffix"] == "-engram"
        assert cfg["workspace_prefixes"] == ["Users-jgil-go-src-github-com-jordigilh-engram"]
        assert "cocoindex-code" in cfg["recall_banks"]
        assert cfg["code_bank"] == "cocoindex-code"
        assert "engram-docs" in cfg["banks"]
        # No issues bank: engram tracks bugs/decisions in docs/FINDINGS.md.
        assert "issues_repos" not in cfg

    def test_engram_mental_models_target_engram_docs_bank(self, nightly_learn):
        cfg = nightly_learn.PROJECT_CONFIGS["engram"]
        assert cfg["mental_models"]["engram-docs"] == ("engram-architecture", "engram-operations")

    def test_kubernaut_and_dcm_have_issues_repos_for_coverage_totals(self, nightly_learn):
        """Regression guard for the collect_ingestion_coverage() fix: DCM's
        GitHub issues/PRs total was always zero because the loop only ever
        queried jordigilh/kubernaut. Both projects must declare their repos."""
        assert "jordigilh/kubernaut" in nightly_learn.PROJECT_CONFIGS["kubernaut"]["issues_repos"]
        assert len(nightly_learn.PROJECT_CONFIGS["kubernaut"]["issues_repos"]) == 5
        assert "dcm-project/dcm" in nightly_learn.PROJECT_CONFIGS["dcm"]["issues_repos"]
        # 12 dcm-project repos + osac-project/osac (upstream OSAC backend,
        # read-only, folded into the DCM project scope).
        assert len(nightly_learn.PROJECT_CONFIGS["dcm"]["issues_repos"]) == 13
        assert "osac-project/osac" in nightly_learn.PROJECT_CONFIGS["dcm"]["issues_repos"]


class TestNotifyPendingContradictionsBacklog:
    """notify_pending_contradictions_backlog() is the standing-cadence nudge
    (lever #5 of the 2026-07-14 "reduce input tokens" review) that fires a
    macOS notification when the contradiction-review queue grows past a
    threshold, so clearing the backlog doesn't depend on someone remembering
    to check the dashboard.
    """

    def _patch_state(self, nightly_learn, monkeypatch, tmp_path, threshold=10):
        monkeypatch.setattr(nightly_learn, "CONTRADICTION_NOTIFY_THRESHOLD", threshold)
        monkeypatch.setattr(nightly_learn, "CONTRADICTION_NOTIFY_STATE", tmp_path / "last-notify.txt")

    def test_no_pending_log_skips_without_calling_osascript(self, nightly_learn, tmp_path, monkeypatch):
        self._patch_state(nightly_learn, monkeypatch, tmp_path)
        calls = []
        monkeypatch.setattr(nightly_learn.subprocess, "run", lambda *a, **k: calls.append(a))

        result = nightly_learn.notify_pending_contradictions_backlog(tmp_path / "missing.jsonl")

        assert result == {"pending_count": 0, "notified": False, "skipped_reason": "no_pending_log"}
        assert calls == []

    def test_below_threshold_skips_without_notifying(self, nightly_learn, tmp_path, monkeypatch):
        self._patch_state(nightly_learn, monkeypatch, tmp_path, threshold=10)
        pending_log = tmp_path / "contradictions-pending.jsonl"
        pending_log.write_text("\n".join('{"id": %d}' % i for i in range(5)) + "\n")
        calls = []
        monkeypatch.setattr(nightly_learn.subprocess, "run", lambda *a, **k: calls.append(a))

        result = nightly_learn.notify_pending_contradictions_backlog(pending_log)

        assert result["pending_count"] == 5
        assert result["notified"] is False
        assert result["skipped_reason"] == "below_threshold"
        assert calls == []

    def test_at_threshold_notifies_and_writes_state(self, nightly_learn, tmp_path, monkeypatch):
        self._patch_state(nightly_learn, monkeypatch, tmp_path, threshold=10)
        pending_log = tmp_path / "contradictions-pending.jsonl"
        pending_log.write_text("\n".join('{"id": %d}' % i for i in range(12)) + "\n")
        calls = []
        monkeypatch.setattr(nightly_learn.subprocess, "run", lambda *a, **k: calls.append(a) or type("R", (), {"returncode": 0})())

        result = nightly_learn.notify_pending_contradictions_backlog(pending_log)

        assert result == {"pending_count": 12, "notified": True, "skipped_reason": None}
        assert len(calls) == 1
        assert calls[0][0][0] == "osascript"
        state_file = nightly_learn.CONTRADICTION_NOTIFY_STATE
        assert state_file.read_text().strip() == nightly_learn.date.today().isoformat()

    def test_regression_already_notified_today_does_not_double_notify(self, nightly_learn, tmp_path, monkeypatch):
        """Regression guard: nightly-learn.py runs once per project (separate
        kubernaut/dcm launchd plists), so a naive "count >= threshold ->
        notify" check would fire twice for the same global backlog every
        night. The per-day state file must make this idempotent."""
        self._patch_state(nightly_learn, monkeypatch, tmp_path, threshold=10)
        pending_log = tmp_path / "contradictions-pending.jsonl"
        pending_log.write_text("\n".join('{"id": %d}' % i for i in range(12)) + "\n")
        nightly_learn.CONTRADICTION_NOTIFY_STATE.write_text(nightly_learn.date.today().isoformat())
        calls = []
        monkeypatch.setattr(nightly_learn.subprocess, "run", lambda *a, **k: calls.append(a))

        result = nightly_learn.notify_pending_contradictions_backlog(pending_log)

        assert result["notified"] is False
        assert result["skipped_reason"] == "already_notified_today"
        assert calls == []

    def test_osascript_failure_does_not_raise(self, nightly_learn, tmp_path, monkeypatch):
        self._patch_state(nightly_learn, monkeypatch, tmp_path, threshold=10)
        pending_log = tmp_path / "contradictions-pending.jsonl"
        pending_log.write_text("\n".join('{"id": %d}' % i for i in range(12)) + "\n")

        def _raise(*a, **k):
            raise OSError("osascript not found")
        monkeypatch.setattr(nightly_learn.subprocess, "run", _raise)

        result = nightly_learn.notify_pending_contradictions_backlog(pending_log)

        assert result["notified"] is False
        assert "error" in result["skipped_reason"]


class TestMaybeRefreshMentalModelsOnTopicShift:
    """maybe_refresh_mental_models_on_topic_shift() is lever #2 of the
    2026-07-14 "reduce input tokens" review: refresh mental models when
    enough new material has landed since the last refresh, instead of only
    ever refreshing on the nightly cycle.
    """

    def _patch_state(self, nightly_learn, monkeypatch, tmp_path, threshold=5, min_interval_hours=4.0):
        monkeypatch.setattr(nightly_learn, "MODEL_REFRESH_STATE_PATH", tmp_path / "model-refresh-state.json")
        monkeypatch.setattr(nightly_learn, "TOPIC_SHIFT_REFRESH_THRESHOLD", threshold)
        monkeypatch.setattr(nightly_learn, "TOPIC_SHIFT_REFRESH_MIN_INTERVAL_HOURS", min_interval_hours)

    def test_untracked_bank_is_skipped_without_calling_api_post(self, nightly_learn, tmp_path, monkeypatch):
        self._patch_state(nightly_learn, monkeypatch, tmp_path)
        calls = []
        monkeypatch.setattr(nightly_learn, "api_post", lambda *a, **k: calls.append(a) or {"success": True})

        result = nightly_learn.maybe_refresh_mental_models_on_topic_shift("kubernaut-docs", 10)

        assert result["triggered"] is False
        assert result["reason"] == "no_new_items_or_untracked_bank"
        assert calls == []

    def test_zero_new_items_is_skipped(self, nightly_learn, tmp_path, monkeypatch):
        self._patch_state(nightly_learn, monkeypatch, tmp_path)
        calls = []
        monkeypatch.setattr(nightly_learn, "api_post", lambda *a, **k: calls.append(a) or {"success": True})

        result = nightly_learn.maybe_refresh_mental_models_on_topic_shift("shared-memory", 0)

        assert result["triggered"] is False
        assert calls == []

    def test_below_threshold_accumulates_without_triggering(self, nightly_learn, tmp_path, monkeypatch):
        self._patch_state(nightly_learn, monkeypatch, tmp_path, threshold=5)
        calls = []
        monkeypatch.setattr(nightly_learn, "api_post", lambda *a, **k: calls.append(a) or {"success": True})

        result = nightly_learn.maybe_refresh_mental_models_on_topic_shift("shared-memory", 3)

        assert result["triggered"] is False
        assert result["reason"] == "below_threshold"
        assert result["count_since_refresh"] == 3
        assert calls == []

    def test_at_threshold_triggers_refresh_for_every_model_in_the_bank(self, nightly_learn, tmp_path, monkeypatch):
        self._patch_state(nightly_learn, monkeypatch, tmp_path, threshold=5)
        calls = []
        monkeypatch.setattr(nightly_learn, "api_post", lambda path, payload: calls.append(path) or {"success": True})

        result = nightly_learn.maybe_refresh_mental_models_on_topic_shift("shared-memory", 6)

        assert result["triggered"] is True
        assert len(calls) == len(nightly_learn.TOPIC_SHIFT_MODELS["shared-memory"])
        for model_id in nightly_learn.TOPIC_SHIFT_MODELS["shared-memory"]:
            assert any(model_id in c for c in calls)

    def test_counter_resets_to_zero_after_triggering(self, nightly_learn, tmp_path, monkeypatch):
        self._patch_state(nightly_learn, monkeypatch, tmp_path, threshold=5)
        monkeypatch.setattr(nightly_learn, "api_post", lambda *a, **k: {"success": True})

        nightly_learn.maybe_refresh_mental_models_on_topic_shift("shared-memory", 6)
        state = nightly_learn.load_model_refresh_state()

        assert state["shared-memory"]["count_since_refresh"] == 0
        assert state["shared-memory"]["last_triggered_at"] is not None

    def test_regression_debounced_within_min_interval_even_above_threshold(self, nightly_learn, tmp_path, monkeypatch):
        """Regression guard: a burst of corrections landing within the
        debounce window must not trigger a second expensive Sonnet
        resynthesis call just because the counter crossed the threshold
        again -- cost containment is the whole point of gating this at
        all, not just the count check."""
        self._patch_state(nightly_learn, monkeypatch, tmp_path, threshold=5, min_interval_hours=4.0)
        calls = []
        monkeypatch.setattr(nightly_learn, "api_post", lambda *a, **k: calls.append(a) or {"success": True})

        first = nightly_learn.maybe_refresh_mental_models_on_topic_shift("shared-memory", 6)
        assert first["triggered"] is True
        calls.clear()

        second = nightly_learn.maybe_refresh_mental_models_on_topic_shift("shared-memory", 6)

        assert second["triggered"] is False
        assert second["reason"] == "debounced"
        assert calls == []

    def test_triggers_again_once_min_interval_has_elapsed(self, nightly_learn, tmp_path, monkeypatch):
        self._patch_state(nightly_learn, monkeypatch, tmp_path, threshold=5, min_interval_hours=4.0)
        monkeypatch.setattr(nightly_learn, "api_post", lambda *a, **k: {"success": True})
        state = {
            "shared-memory": {
                "count_since_refresh": 0,
                "last_triggered_at": (nightly_learn.datetime.now() - nightly_learn.timedelta(hours=5)).isoformat(),
            },
        }
        nightly_learn.save_model_refresh_state(state)

        result = nightly_learn.maybe_refresh_mental_models_on_topic_shift("shared-memory", 6)

        assert result["triggered"] is True

    def test_api_post_failure_does_not_raise(self, nightly_learn, tmp_path, monkeypatch):
        self._patch_state(nightly_learn, monkeypatch, tmp_path, threshold=5)

        def _raise(*a, **k):
            raise OSError("connection refused")
        monkeypatch.setattr(nightly_learn, "api_post", _raise)

        result = nightly_learn.maybe_refresh_mental_models_on_topic_shift("shared-memory", 6)

        assert result["triggered"] is False
        assert "error" in result["reason"]


class TestRunNightlyProjectClobbering:
    """Regression for the 2026-07-30 bug: run_nightly(project="kubernaut")'s
    "missed transcripts" catch-all loop reassigned its own `project`
    parameter to each transcript's own resolved project (needed to tag that
    transcript's retained corrections correctly), which leaked past the loop
    and corrupted the "project" field written to effectiveness-report.jsonl
    (and the project passed to analyze_mcp_effectiveness()) with whichever
    transcript happened to be processed last -- not the project the run was
    actually invoked for. See docs/FINDINGS.md."""

    def _stub_common(self, nightly_learn, monkeypatch, tmp_path, transcript_projects):
        """transcript_projects: list of per-"missed"-transcript resolved
        projects, in processing order -- the last one is what leaked in the
        pre-fix code."""
        paths = []
        for i, _ in enumerate(transcript_projects):
            p = tmp_path / f"t{i}.jsonl"
            p.write_text("{}")
            paths.append(p)

        # run_nightly()'s tail writes real side effects: the daily JSON log
        # (LOG_DIR), the topic-shift refresh-state file, and a full
        # generate-dashboard.main() rewrite of the tracked
        # docs/DASHBOARD.md + docs/PENDING_CONTRADICTIONS.md. A full-suite
        # run at 2026-09-11 07:39 executed these tests unpatched and wrote
        # fabricated daily logs (2026-09-11.json/-dcm.json: 1 fake
        # transcript, 1 fake correction) plus a dashboard regen mixing that
        # fake data into the aggregates -- all into the real ~/.engram and
        # the real working tree. Redirect every sink into tmp_path and stub
        # dashboard/notify tail so these tests are hermetic.
        monkeypatch.setattr(nightly_learn, "LOG_DIR", tmp_path / "logs")
        monkeypatch.setattr(
            nightly_learn, "MODEL_REFRESH_STATE_PATH", tmp_path / "model-refresh-state.json"
        )
        monkeypatch.setattr("engram.pipeline.generate_dashboard.main", lambda: None)
        monkeypatch.setattr(
            nightly_learn,
            "notify_pending_contradictions_backlog",
            lambda *a, **k: {"notified": False, "pending_count": 0, "skipped_reason": "stubbed"},
        )
        monkeypatch.setattr(nightly_learn, "collect_bank_stats", lambda project: {})
        monkeypatch.setattr(nightly_learn, "find_recent_transcripts", lambda **k: paths)
        monkeypatch.setattr(
            nightly_learn, "filter_and_scan",
            lambda missed, watermarks: [(p, [], 0) for p in missed],
        )
        monkeypatch.setattr(
            nightly_learn, "extract_learning_windows",
            lambda messages, start_index=0: (["[CORRECTION] User: placeholder"], []),
        )
        project_iter = iter(transcript_projects)
        monkeypatch.setattr(
            nightly_learn, "project_for_transcript_path",
            lambda path: next(project_iter),
        )
        monkeypatch.setattr(
            nightly_learn, "retain_windows_deduped",
            lambda *a, **k: {"items_retained": 1, "usage": {}},
        )
        monkeypatch.setattr(nightly_learn, "reflect", lambda: {})
        monkeypatch.setattr(nightly_learn, "run_observability_probes", lambda *a, **k: [])
        monkeypatch.setattr(nightly_learn, "api_post", lambda *a, **k: {"success": True})
        monkeypatch.setattr(nightly_learn, "dedup_graph", lambda bank_id: 0)
        monkeypatch.setattr(
            nightly_learn, "run_memory_triage",
            lambda bank_id: {"total_flagged": 0, "total_memories": 0, "flagged_pct": 0.0, "docs_deleted": 0},
        )

        captured = {}

        def fake_analyze(project_transcripts, workspace_prefixes=None, project=None):
            captured["project"] = project
            return {
                "mcp_usage": {},
                "effectiveness": {
                    "sessions_with_recall": 0, "sessions_without_recall": 0,
                    "corrections_per_session_with_recall": 0.0,
                    "corrections_per_session_without_recall": 0.0,
                },
                "proactive_recall": {},
                "session_distribution": {},
                "recall_session_stats": {},
                "weekly_trend": [],
                "exploration_efficiency": {},
            }

        monkeypatch.setattr(nightly_learn, "analyze_mcp_effectiveness", fake_analyze)
        return captured

    def test_regression_effectiveness_project_matches_invoked_project_not_last_transcript(
        self, nightly_learn, tmp_path, monkeypatch,
    ):
        """The exact real-world scenario: run_nightly(project="kubernaut") is
        invoked, but one of the "missed" transcripts it sweeps up along the
        way (e.g. the operator's own live Cursor session) resolves to
        "engram". The final effectiveness project label must stay
        "kubernaut" -- not flip to whatever was processed last."""
        captured = self._stub_common(
            nightly_learn, monkeypatch, tmp_path,
            transcript_projects=["kubernaut", "engram"],
        )

        nightly_learn.run_nightly({}, set(), project="kubernaut")

        assert captured["project"] == "kubernaut"

    def test_regression_dcm_project_survives_engram_transcript_processed_last(
        self, nightly_learn, tmp_path, monkeypatch,
    ):
        captured = self._stub_common(
            nightly_learn, monkeypatch, tmp_path,
            transcript_projects=["engram"],
        )

        nightly_learn.run_nightly({}, set(), project="dcm")

        assert captured["project"] == "dcm"


class TestReflectWindowed:
    """reflect_windowed() -- see nightly-learn.py's docstring and
    docs/findings/2026-08.md for why this exists: /reflect has no date-range
    parameter, so a plain reflect() call always reasons over the bank's
    entire all-time correction history. This client-side-filters correction
    facts to a recent window before handing them to reflect() as context."""

    def test_no_corrections_in_window_skips_reflect_call(self, nightly_learn, monkeypatch):
        """Zero recent corrections is itself a meaningful signal -- must not
        fall back to an unscoped/all-time reflect() call."""
        reflect_called = []
        monkeypatch.setattr(
            nightly_learn, "api_post",
            lambda path, payload: (
                {"results": []} if path.endswith("/memories/recall")
                else reflect_called.append(payload) or {"answer": "should not be called"}
            ),
        )

        result = nightly_learn.reflect_windowed(days=7)

        assert result == {"window_days": 7, "corrections_in_window": 0, "result": None}
        assert reflect_called == []

    def test_old_corrections_outside_window_are_excluded(self, nightly_learn, monkeypatch):
        old_fact = {
            "text": "User corrected: use X instead of Y",
            "mentioned_at": "2020-01-01T00:00:00+00:00",
        }
        monkeypatch.setattr(
            nightly_learn, "api_post",
            lambda path, payload: {"results": [old_fact]} if path.endswith("/memories/recall") else {},
        )

        result = nightly_learn.reflect_windowed(days=7)

        assert result["corrections_in_window"] == 0
        assert result["result"] is None

    def test_recent_correction_is_included_and_passed_as_context(self, nightly_learn, monkeypatch):
        from datetime import datetime, timezone

        recent_fact = {
            "text": "User corrected: use X instead of Y",
            "mentioned_at": datetime.now(timezone.utc).isoformat(),
        }
        reflect_payloads = []

        def fake_api_post(path, payload):
            if path.endswith("/memories/recall"):
                return {"results": [recent_fact]}
            reflect_payloads.append(payload)
            return {"answer": "pattern found"}

        monkeypatch.setattr(nightly_learn, "api_post", fake_api_post)

        result = nightly_learn.reflect_windowed(days=7)

        assert result["corrections_in_window"] == 1
        assert result["result"] == {"answer": "pattern found"}
        assert len(reflect_payloads) == 1
        assert "use X instead of Y" in reflect_payloads[0]["context"]
        assert "last 7 days" in reflect_payloads[0]["query"]

    def test_naive_timestamp_without_offset_is_treated_as_utc(self, nightly_learn, monkeypatch):
        """Regression: this REST endpoint has been observed returning
        mentioned_at without a UTC offset suffix (unlike the MCP recall
        tool against the same data) -- must not crash or silently drop
        the fact."""
        from datetime import datetime, timezone

        naive_recent = datetime.now(timezone.utc).replace(tzinfo=None).isoformat()
        fact = {"text": "User corrected: naive timestamp case", "mentioned_at": naive_recent}
        monkeypatch.setattr(
            nightly_learn, "api_post",
            lambda path, payload: {"results": [fact]} if path.endswith("/memories/recall") else {"answer": "ok"},
        )

        result = nightly_learn.reflect_windowed(days=7)

        assert result["corrections_in_window"] == 1

    def test_recall_failure_returns_error_without_raising(self, nightly_learn, monkeypatch):
        def raise_error(path, payload):
            raise URLError("connection refused")

        monkeypatch.setattr(nightly_learn, "api_post", raise_error)

        result = nightly_learn.reflect_windowed(days=7)

        assert result["result"] is None
        assert "error" in result


class TestRunNightlyReflectRetired:
    """Regression for the 2026-08-10 incident: run_nightly()'s "Phase: Reflect
    on accumulated patterns" called the unscoped, all-time reflect() every
    night in addition to reflect_windowed(days=7). As shared-memory grew
    (12,134 nodes / 838,877 links as of 2026-08-09), that unscoped call
    started deterministically failing with HTTP 500 ("LiteLLM response was
    truncated due to token limit") -- confirmed by manually re-running it
    against a healthy hindsight-api and reproducing the identical error, so
    this is not a transient outage like 2026-07-26/07-28/08-03/08-04 and
    would keep failing every night going forward as the bank keeps growing.
    reflect_result was never read by anything downstream (only
    reflect_windowed_7d is rendered, in generate-dashboard.py), so the fix is
    to stop calling the doomed unscoped reflect() from run_nightly() -- the
    reflect() function itself is left intact for any ad-hoc/manual use. See
    docs/FINDINGS.md."""

    def _stub_common(self, nightly_learn, monkeypatch, tmp_path):
        p = tmp_path / "t0.jsonl"
        p.write_text("{}")

        # Hermetic sinks -- see TestRunNightlyProjectClobbering._stub_common
        # for the 2026-09-11 incident this guards against (run_nightly()'s
        # tail writes the daily JSON log, the refresh-state file, and a full
        # dashboard regen unless redirected).
        monkeypatch.setattr(nightly_learn, "LOG_DIR", tmp_path / "logs")
        monkeypatch.setattr(
            nightly_learn, "MODEL_REFRESH_STATE_PATH", tmp_path / "model-refresh-state.json"
        )
        monkeypatch.setattr("engram.pipeline.generate_dashboard.main", lambda: None)
        monkeypatch.setattr(
            nightly_learn,
            "notify_pending_contradictions_backlog",
            lambda *a, **k: {"notified": False, "pending_count": 0, "skipped_reason": "stubbed"},
        )
        monkeypatch.setattr(nightly_learn, "collect_bank_stats", lambda project: {})
        monkeypatch.setattr(nightly_learn, "find_recent_transcripts", lambda **k: [p])
        monkeypatch.setattr(
            nightly_learn, "filter_and_scan",
            lambda missed, watermarks: [(p, [], 0) for p in missed],
        )
        monkeypatch.setattr(
            nightly_learn, "extract_learning_windows",
            lambda messages, start_index=0: (["[CORRECTION] User: placeholder"], []),
        )
        monkeypatch.setattr(nightly_learn, "project_for_transcript_path", lambda path: "kubernaut")
        monkeypatch.setattr(
            nightly_learn, "retain_windows_deduped",
            lambda *a, **k: {"items_retained": 1, "usage": {}},
        )
        monkeypatch.setattr(nightly_learn, "run_observability_probes", lambda *a, **k: [])
        monkeypatch.setattr(
            nightly_learn, "analyze_mcp_effectiveness",
            lambda project_transcripts, workspace_prefixes=None, project=None: {
                "mcp_usage": {},
                "effectiveness": {
                    "sessions_with_recall": 0, "sessions_without_recall": 0,
                    "corrections_per_session_with_recall": 0.0,
                    "corrections_per_session_without_recall": 0.0,
                },
                "proactive_recall": {},
                "session_distribution": {},
                "recall_session_stats": {},
                "weekly_trend": [],
                "exploration_efficiency": {},
            },
        )
        monkeypatch.setattr(nightly_learn, "api_post", lambda *a, **k: {"success": True})
        monkeypatch.setattr(nightly_learn, "dedup_graph", lambda bank_id: 0)
        monkeypatch.setattr(
            nightly_learn, "run_memory_triage",
            lambda bank_id: {"total_flagged": 0, "total_memories": 0, "flagged_pct": 0.0, "docs_deleted": 0},
        )

    def test_regression_unscoped_reflect_is_never_called(self, nightly_learn, tmp_path, monkeypatch):
        """The nightly run must not invoke the unscoped, all-time reflect()
        -- it's the call that started deterministically failing once the
        bank grew past what a single reflect() call can reason over without
        the underlying LLM response getting truncated."""
        self._stub_common(nightly_learn, monkeypatch, tmp_path)

        def fail_if_called():
            raise AssertionError("unscoped reflect() must not be called from run_nightly()")
        monkeypatch.setattr(nightly_learn, "reflect", fail_if_called)

        nightly_learn.run_nightly({}, set(), project="kubernaut")

    def test_reflect_result_field_stays_none(self, nightly_learn, tmp_path, monkeypatch):
        """reflect_result is kept in the schema (for backward compat with
        historical JSON logs) but must always be None now -- it is
        permanently retired, not populated by a different call."""
        self._stub_common(nightly_learn, monkeypatch, tmp_path)
        monkeypatch.setattr(nightly_learn, "reflect", lambda: {"answer": "should never run"})

        results = nightly_learn.run_nightly({}, set(), project="kubernaut")

        assert results["reflect_result"] is None

    def test_windowed_reflect_still_runs(self, nightly_learn, tmp_path, monkeypatch):
        """reflect_windowed_7d is the surviving, bounded replacement and
        must still populate on nights with retained corrections."""
        self._stub_common(nightly_learn, monkeypatch, tmp_path)
        monkeypatch.setattr(nightly_learn, "reflect", lambda: {"answer": "should never run"})
        monkeypatch.setattr(
            nightly_learn, "reflect_windowed",
            lambda days=7: {"window_days": days, "corrections_in_window": 1, "result": {"answer": "ok"}},
        )

        results = nightly_learn.run_nightly({}, set(), project="kubernaut")

        assert results["reflect_windowed_7d"] == {
            "window_days": 7, "corrections_in_window": 1, "result": {"answer": "ok"},
        }


def test_effectiveness_report_is_versioned_and_rotated(nightly_learn, tmp_path, monkeypatch):
    """AU-11 / ASVS 16.1.1: effectiveness evidence keeps a stable schema and
    stays inside the same bounded family policy as the other JSONL logs."""
    from engram.pipeline.log_rotation import RetentionPolicy, family_files

    path = tmp_path / "effectiveness-report.jsonl"
    monkeypatch.setattr(nightly_learn, "EFFECTIVENESS_LOG", path)
    policy = RetentionPolicy(max_family_bytes=700, retention_days=30)
    monkeypatch.setattr(nightly_learn, "EFFECTIVENESS_LOG_POLICY", policy)
    start = datetime(2026, 1, 1, tzinfo=timezone.utc)

    for index in range(50):
        nightly_learn.write_effectiveness_report(
            {"date": f"2026-01-{index % 28 + 1:02d}", "project": "kubernaut", "n": index},
            now=start + timedelta(hours=index),
        )

    files = family_files(path)
    assert sum(item.stat().st_size for item in files) <= policy.max_family_bytes
    records = [json.loads(line) for item in files for line in item.read_text().splitlines() if line]
    assert records
    assert all(record["schema_version"] == "effectiveness-report.v1" for record in records)


def test_backfilled_historical_date_is_retained_by_creation_time(nightly_learn, tmp_path, monkeypatch):
    """A backfilled report keeps its historical `date` for aggregation but is
    aged by `ts` (when written), so the next append cannot erase it."""
    from engram.pipeline.log_rotation import RetentionPolicy, family_files

    path = tmp_path / "effectiveness-report.jsonl"
    monkeypatch.setattr(nightly_learn, "EFFECTIVENESS_LOG", path)
    monkeypatch.setattr(
        nightly_learn, "EFFECTIVENESS_LOG_POLICY", RetentionPolicy(retention_days=30)
    )
    now = datetime(2026, 12, 1, tzinfo=timezone.utc)

    nightly_learn.write_effectiveness_report({"date": "2026-06-28", "n": "backfill"}, now=now)
    nightly_learn.write_effectiveness_report({"date": "2026-12-01", "n": "fresh"}, now=now)

    records = [
        json.loads(line)
        for item in family_files(path)
        for line in item.read_text().splitlines()
        if line
    ]
    assert [record["n"] for record in records] == ["backfill", "fresh"]
