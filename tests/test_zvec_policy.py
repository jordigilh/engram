"""Focused coverage for the fail-closed zvec policy boundary."""
from __future__ import annotations

import json
import pathlib
import subprocess
import time
from types import SimpleNamespace

import pytest

from engram.pipeline import zvec_policy


def test_managed_arguments_cover_search_graph_and_unrelated_tools():
    arguments = {"root": "/workspace", "query": "fresh"}
    assert zvec_policy.managed_zvec_arguments("zvec_grep_search", arguments)["freshness"] == "wait_for_fresh"
    assert zvec_policy.managed_zvec_arguments("zvec_grep_codegraph_node", arguments)["autoUpdate"] is True
    assert zvec_policy.managed_zvec_arguments("recall", arguments) is arguments


def test_redaction_keeps_query_text_and_redacts_content_and_response():
    """AU-12 / ASVS 16.1.1: query mix is auditable without source bodies."""
    assert zvec_policy.redact_shadow_value("resource normalization", "query") == "resource normalization"
    assert zvec_policy.redact_shadow_value(["a", "b"], "queries") == ["a", "b"]
    assert zvec_policy.redact_shadow_value("clientSecret=abcd1234", "fts") == "clientSecret=[redacted-secret]"
    assert zvec_policy.redact_shadow_value(["a", "b"], "content") == {"redacted": True, "items": 2}
    assert zvec_policy.redact_shadow_value(("a",), "response") == {"redacted": True, "items": 1}
    assert zvec_policy.redact_shadow_value(("a",)) == ["a"]
    assert zvec_policy.redact_shadow_value(42) == 42
    assert zvec_policy.redact_shadow_value({"text": "secret", "count": 2}) == {
        "text": {"redacted": True, "chars": 6},
        "count": 2,
    }
    assert zvec_policy.redact_shadow_value([{"query": "find token budget"}]) == [{"query": "find token budget"}]


def test_query_secrets_are_masked_without_dropping_surrounding_query_text():
    """AU-9 / ASVS 16.4.1: credential-shaped values never persist in clear."""
    query = (
        "Bearer abcdefghijklmnop and sk-abcdefghijklmnopqrstuvwx "
        + "gh"
        + "p_abcdefghijklmnopqrstuvwxyz0123456789 "
        + "AWS AKIAABCDEFGHIJKLMNOP api_key=super-secret-value"
    )
    scrubbed = zvec_policy.redact_shadow_value(query, "query")

    assert "abcdefghijklmnop" not in scrubbed
    assert "super-secret-value" not in scrubbed
    assert "AKIAABCDEFGHIJKLMNOP" not in scrubbed
    assert scrubbed.count("[redacted-secret]") >= 4
    assert "and" in scrubbed and "AWS" in scrubbed


def test_query_secrets_cover_underscore_keys_basic_auth_and_uri_userinfo():
    cases = {
        "client_secret=abcd1234": "abcd1234",
        "aws_secret_access_key=abcd1234": "abcd1234",
        "Authorization: Basic dXNlcjpwYXNz": "dXNlcjpwYXNz",
        "postgres://user:pass@host/db": "user:pass",
        '{"password": "hunter2secret"}': "hunter2secret",
        '{"password": "correct horse"}': "correct horse",
        '{"password": "ab\'cd-ef"}': "ab'cd-ef",
        '{"password": "ab\\"cd-ef"}': 'ab\\"cd-ef',
        'password="hunter2xyz"': "hunter2xyz",
        "token=abc12": "abc12",
        'Bearer "abcdefgh1234"': "abcdefgh1234",
        "dbPassword=hunter2": "hunter2",
        "clientSecret=abcd1234": "abcd1234",
        "myApiKey=abcd1234": "abcd1234",
        "apiToken=abcd1234": "abcd1234",
        "authToken=abcd1234": "abcd1234",
        "refreshToken=abcd1234": "abcd1234",
        "sessionToken=abcd1234": "abcd1234",
        "secretKey=abcd1234": "abcd1234",
        "privateKey=abcd1234": "abcd1234",
        "pwd=abcd1234": "abcd1234",
        "myPwd=hunter22": "hunter22",
        "newPwd=hunter2": "hunter2",
        "dbPasswd=hunter2": "hunter2",
        "dbPWD=hunter2": "hunter2",
        "dbPASSWORD=hunter2": "hunter2",
        "dbTOKEN=hunter2": "hunter2",
        "dbSECRET=hunter2": "hunter2",
        "dbAPIKEY=hunter2": "hunter2",
        "HTTPS://user:pass@host/x": "user:pass",
        "Postgres://user:pass@host/db": "user:pass",
    }
    for query, secret in cases.items():
        scrubbed = zvec_policy.redact_shadow_value(query, "query")
        assert secret not in scrubbed, (query, scrubbed)
        assert "[redacted-secret]" in scrubbed


def test_short_quoted_secret_does_not_swallow_the_next_credential():
    scrubbed = zvec_policy.redact_shadow_value(
        'password="a" api_key="SUPERSECRET1234567890"', "query"
    )

    assert "SUPERSECRET1234567890" not in scrubbed
    assert scrubbed.count("[redacted-secret]") == 2


def test_quoted_secret_starting_with_its_delimiter_is_masked():
    for query in (
        'password=""hunter2TRIPLE"',
        "password=''hunter2TRIPLE'",
        'password="""hunter2TRIPLE"""',
    ):
        scrubbed = zvec_policy.redact_shadow_value(query, "query")
        assert "hunter2TRIPLE" not in scrubbed, (query, scrubbed)


def test_unterminated_quoted_secret_stays_linear():
    """A user-controlled query must not trigger catastrophic backtracking."""
    query = 'password="' + "\\" * 2000
    started = time.perf_counter()

    zvec_policy.redact_shadow_value(query, "query")

    assert time.perf_counter() - started < 1.0


def test_query_secret_masking_does_not_redact_benign_key_or_token_prose():
    assert zvec_policy.redact_shadow_value("monkey=banana123", "query") == "monkey=banana123"
    assert zvec_policy.redact_shadow_value("token: budget", "query") == "token: budget"


def test_append_shadow_jsonl_keeps_query_and_redacts_content_with_private_modes(tmp_path):
    path = tmp_path / "logs" / "shadow.jsonl"
    zvec_policy.append_shadow_jsonl(
        path,
        {"arguments": {"query": "secret"}, "primary": {"response": {"text": "source"}}},
    )

    entry = json.loads(path.read_text())
    assert entry["schema_version"] == "zvec-cocoindex-shadow.v2"
    assert entry["redaction"] == zvec_policy.SHADOW_REDACTION_POLICY
    assert entry["arguments"]["query"] == "secret"
    assert entry["primary"]["response"] == {"redacted": True, "items": 1}
    assert path.stat().st_mode & 0o777 == 0o600
    assert path.parent.stat().st_mode & 0o777 == 0o700


def test_append_shadow_jsonl_survives_chmod_failure(tmp_path, monkeypatch):
    path = tmp_path / "shadow.jsonl"

    def fail_chmod(self, mode):
        raise OSError("read-only metadata")

    monkeypatch.setattr(pathlib.Path, "chmod", fail_chmod)
    zvec_policy.append_shadow_jsonl(path, {"text": "safe"})
    assert path.exists()


def test_append_shadow_jsonl_propagates_write_failure(tmp_path, monkeypatch):
    def fail_append(*args, **kwargs):
        raise OSError("cannot write record")

    monkeypatch.setattr(zvec_policy, "append_jsonl", fail_append)
    with pytest.raises(OSError, match="cannot write record"):
        zvec_policy.append_shadow_jsonl(tmp_path / "shadow.jsonl", {})


def test_authorized_root_requires_existing_exact_real_path(tmp_path):
    allowed = tmp_path / "allowed"
    allowed.mkdir()
    allowed_roots = frozenset({allowed})

    assert zvec_policy.authorized_zvec_root(str(allowed), allowed_roots) == allowed.resolve()
    assert zvec_policy.authorized_zvec_root(str(tmp_path / "other"), allowed_roots) is None
    assert zvec_policy.authorized_zvec_root(None, allowed_roots) is None
    assert zvec_policy.authorized_zvec_root(str(allowed), frozenset()) is None

    link = tmp_path / "link"
    link.symlink_to(allowed, target_is_directory=True)
    assert zvec_policy.authorized_zvec_root(str(link), allowed_roots) == allowed.resolve()
    assert zvec_policy.authorized_zvec_root(str(allowed), frozenset({tmp_path / "missing"})) is None


def test_git_workspace_identity_fails_closed_for_unusable_git_output(tmp_path, monkeypatch):
    root = tmp_path / "root"
    root.mkdir()

    def raise_os_error(*args, **kwargs):
        raise OSError("git unavailable")

    monkeypatch.setattr(zvec_policy.subprocess, "run", raise_os_error)
    assert zvec_policy.git_workspace_identity(root) is None

    monkeypatch.setattr(
        zvec_policy.subprocess,
        "run",
        lambda *args, **kwargs: SimpleNamespace(returncode=1, stdout=""),
    )
    assert zvec_policy.git_workspace_identity(root) is None

    monkeypatch.setattr(
        zvec_policy.subprocess,
        "run",
        lambda *args, **kwargs: SimpleNamespace(returncode=0, stdout="only-one-line\n"),
    )
    assert zvec_policy.git_workspace_identity(root) is None

    relative_top = root / "relative-top"
    (relative_top / ".git").mkdir(parents=True)
    monkeypatch.setattr(
        zvec_policy.subprocess,
        "run",
        lambda *args, **kwargs: SimpleNamespace(returncode=0, stdout="relative-top\n.git\n"),
    )
    assert zvec_policy.git_workspace_identity(root) == (relative_top.resolve(), (relative_top / ".git").resolve())

    regular_file = root / "not-a-directory"
    regular_file.write_text("file\n")
    common = root / "common"
    common.mkdir()
    monkeypatch.setattr(
        zvec_policy.subprocess,
        "run",
        lambda *args, **kwargs: SimpleNamespace(
            returncode=0,
            stdout=f"{regular_file}\n{common}\n",
        ),
    )
    assert zvec_policy.git_workspace_identity(root) is None

    monkeypatch.setattr(
        zvec_policy.subprocess,
        "run",
        lambda *args, **kwargs: SimpleNamespace(
            returncode=0,
            stdout=f"{root / 'missing'}\n{common}\n",
        ),
    )
    assert zvec_policy.git_workspace_identity(root) is None


def test_registered_git_worktrees_ignores_invalid_entries_and_git_failures(tmp_path, monkeypatch):
    valid = tmp_path / "valid"
    valid.mkdir()
    regular_file = tmp_path / "file"
    regular_file.write_text("file\n")
    missing = tmp_path / "missing"
    output = (
        f"worktree {valid}\n"
        "HEAD abc\n"
        "not-a-worktree-entry\n"
        f"worktree {missing}\n"
        f"worktree {regular_file}\n"
    )
    monkeypatch.setattr(
        zvec_policy.subprocess,
        "run",
        lambda *args, **kwargs: SimpleNamespace(returncode=0, stdout=output),
    )
    assert zvec_policy._registered_git_worktrees(tmp_path) == frozenset({valid.resolve()})

    def raise_subprocess_error(*args, **kwargs):
        raise subprocess.SubprocessError("git failed")

    monkeypatch.setattr(zvec_policy.subprocess, "run", raise_subprocess_error)
    assert zvec_policy._registered_git_worktrees(tmp_path) == frozenset()

    monkeypatch.setattr(
        zvec_policy.subprocess,
        "run",
        lambda *args, **kwargs: SimpleNamespace(returncode=1, stdout=""),
    )
    assert zvec_policy._registered_git_worktrees(tmp_path) == frozenset()


def test_git_worktree_match_requires_both_git_identities(monkeypatch, tmp_path):
    monkeypatch.setattr(zvec_policy, "git_workspace_identity", lambda root: None)
    assert not zvec_policy.is_git_worktree_of(tmp_path / "requested", tmp_path / "allowed")


def test_authorized_root_accepts_only_a_registered_linked_worktree_of_an_allowed_checkout(tmp_path, monkeypatch):
    for variable in zvec_policy._GIT_REPOSITORY_ENVIRONMENT:
        monkeypatch.delenv(variable, raising=False)
    canonical = tmp_path / "canonical"
    linked = tmp_path / "worktree"
    unrelated = tmp_path / "unrelated"
    canonical.mkdir()
    subprocess.run(["git", "-C", str(canonical), "init", "--quiet"], check=True)
    subprocess.run(
        [
            "git", "-C", str(canonical), "-c", "user.name=Engram Test",
            "-c", "user.email=engram-test@example.com", "commit", "--quiet", "--allow-empty", "-m", "init",
        ],
        check=True,
    )
    subprocess.run(["git", "-C", str(canonical), "worktree", "add", "--quiet", "--detach", str(linked)], check=True)

    allowed_roots = frozenset({canonical})
    assert zvec_policy.authorized_zvec_root(str(linked), allowed_roots) == linked.resolve()

    forged = tmp_path / "forged"
    forged.mkdir()
    (forged / ".git").write_text(f"gitdir: {canonical / '.git'}\n")
    assert zvec_policy.authorized_zvec_root(str(forged), allowed_roots) is None

    nested = linked / "nested"
    nested.mkdir()
    assert zvec_policy.authorized_zvec_root(str(nested), allowed_roots) is None

    unrelated.mkdir()
    subprocess.run(["git", "-C", str(unrelated), "init", "--quiet"], check=True)
    assert zvec_policy.authorized_zvec_root(str(unrelated), allowed_roots) is None

    monkeypatch.setenv("GIT_DIR", str(canonical / ".git"))
    monkeypatch.setenv("GIT_WORK_TREE", str(unrelated))
    assert zvec_policy.authorized_zvec_root(str(linked), allowed_roots) == linked.resolve()
