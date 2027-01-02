"""The push reader accepts the same emit v1 schema as OBS Rust."""

import asyncio
import subprocess
import sys
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock

import pytest
from conftest import fake_tool_transport, load_script_module


def test_obs_rust_emit_v1_schema() -> None:
    push = load_script_module("ci/push_prooft.py", "push_attestation_contract")
    # OBS Rust's emitted_gates reads v=1 and attestations[].gate.
    bundle = {
        "v": 1,
        "sha": "a" * 40,
        "tree": "b" * 40,
        "parents": ["c" * 40],
        "attestations": [{"gate": "client/all/lint"}, {"gate": "rust/all/lint"}],
    }
    assert push.emitted_gates(bundle) == {"client/all/lint", "rust/all/lint"}
    assert push.emitted_gates({**bundle, "v": 2}) == set()
    assert push.emitted_gates({**bundle, "attestations": "client/all/lint"}) == set()


def test_incomplete_emit_refuses_required_attestation(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    push = load_script_module("ci/push_prooft.py", "push_attestation_contract")
    sha = "a" * 40
    bundle_json = (
        '{"v":1,"attestations":[{"gate":"general/all/lint-policy",'
        '"stamp":"0123456789abcdef0123456789abcdef"}]}'
    )

    def emit(argv: list[str], *, cwd: Path, timeout: float) -> SimpleNamespace:
        assert argv == ["prooft", "emit", sha]
        assert cwd == tmp_path
        assert timeout == 30
        return SimpleNamespace(ok=True, stdout=bundle_json, stderr="", returncode=0)

    monkeypatch.setitem(sys.modules, "ci_lint.proc", SimpleNamespace(run_captured=emit))
    required = {"general/all/lint-policy", "python/all/ruff-check"}
    assert not asyncio.run(push.check_emitted(tmp_path, sha, required, strict=False))
    captured = capsys.readouterr()
    assert "0123456789abcdef0123456789abcdef" not in captured.out
    assert "0123456789abcdef0123456789abcdef" not in captured.err
    assert sha[:12] in captured.err
    assert f"prooft verify {sha}" in captured.err
    with pytest.raises(ValueError, match=r"python/all/ruff-check"):
        asyncio.run(push.check_emitted(tmp_path, sha, required, strict=True))


def test_emit_stdout_only_failure_preserves_cause_sha_and_command(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5453: stdout-only `prooft emit` failure is preserved, not discarded."""
    push = load_script_module("ci/push_prooft.py", "push_attestation_stdout_fail")
    sha = "b" * 40
    monkeypatch.setitem(
        sys.modules,
        "ci_lint.proc",
        SimpleNamespace(
            run_captured=lambda *_a, **_k: SimpleNamespace(
                ok=False,
                stdout="error: commit trailer missing for lane rust\n",
                stderr="",
                returncode=2,
            )
        ),
    )

    result = push.read_back(tmp_path, sha, {"rust/all/unchanged"}, strict=True)

    assert result is None
    err = capsys.readouterr().err
    assert "commit trailer missing for lane rust" in err
    assert sha[:12] in err
    assert f"prooft verify {sha}" in err
    assert "nothing was pushed" in err


def test_emit_empty_streams_reports_exit_status_and_safe_command(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5453: empty stdout and stderr report explicit empty-stream diagnosis."""
    push = load_script_module("ci/push_prooft.py", "push_attestation_empty_fail")
    sha = "c" * 40
    monkeypatch.setitem(
        sys.modules,
        "ci_lint.proc",
        SimpleNamespace(
            run_captured=lambda *_a, **_k: SimpleNamespace(
                ok=False,
                stdout="",
                stderr="   \n",
                returncode=3,
            )
        ),
    )

    result = push.read_back(tmp_path, sha, {"rust/all/unchanged"}, strict=True)

    assert result is None
    err = capsys.readouterr().err
    assert "exit 3" in err
    assert "empty stdout and stderr" in err
    assert sha[:12] in err
    assert f"prooft verify {sha}" in err
    assert "nothing was pushed" in err


def test_emit_sensitive_and_verbose_output_is_bounded_and_redacted(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5453: sensitive tokens, PEM keys, and proof blobs are redacted and bounded."""
    push = load_script_module("ci/push_prooft.py", "push_attestation_sensitive")
    sha = "d" * 40
    sensitive_stderr = (
        "prooft failed: token=ghp_superSecretToken1234567890 "
        "Authorization: Bearer topSecretBearerValue999 "
        "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0\n-----END PRIVATE KEY----- "
        '{"v":1,"attestations":[{"gate":"rust/all/unchanged","stamp":"0123456789abcdef0123456789abcdef"}]} '
        + ("detail " * 400)
    )
    monkeypatch.setitem(
        sys.modules,
        "ci_lint.proc",
        SimpleNamespace(
            run_captured=lambda *_a, **_k: SimpleNamespace(
                ok=False,
                stdout="",
                stderr=sensitive_stderr,
                returncode=1,
            )
        ),
    )

    result = push.read_back(tmp_path, sha, {"rust/all/unchanged"}, strict=True)

    assert result is None
    captured = capsys.readouterr()
    assert captured.out == ""
    err = captured.err
    assert "ghp_superSecretToken1234567890" not in err
    assert "topSecretBearerValue999" not in err
    assert "MIIEvQIBADANBgkqhkiG9w0" not in err
    assert "0123456789abcdef0123456789abcdef" not in err
    assert "[redacted]" in err
    assert "[redacted-proof-blob]" in err
    assert sha[:12] in err
    assert f"prooft verify {sha}" in err
    assert "nothing was pushed" in err
    assert len(err) < 800


def test_emit_invalid_json_fails_without_dumping_raw_stdout(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5453: invalid JSON on ok=True never dumps raw stdout or proof blobs."""
    push = load_script_module("ci/push_prooft.py", "push_attestation_bad_json")
    sha = "e" * 40
    monkeypatch.setitem(
        sys.modules,
        "ci_lint.proc",
        SimpleNamespace(
            run_captured=lambda *_a, **_k: SimpleNamespace(
                ok=True,
                stdout='{"v":1,"signature":"RAW_SECRET_SIG_DO_NOT_LEAK"',
                stderr="",
                returncode=0,
            )
        ),
    )

    result = push.read_back(tmp_path, sha, {"rust/all/unchanged"}, strict=True)

    assert result is None
    captured = capsys.readouterr()
    assert "RAW_SECRET_SIG_DO_NOT_LEAK" not in captured.out
    assert "RAW_SECRET_SIG_DO_NOT_LEAK" not in captured.err
    assert "invalid JSON" in captured.err
    assert sha[:12] in captured.err
    assert f"prooft verify {sha}" in captured.err


def test_ci_signing_requires_oidc(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    push = load_script_module("ci/push_prooft.py", "push_attestation_contract")
    monkeypatch.delenv("ACTIONS_ID_TOKEN_REQUEST_URL", raising=False)
    monkeypatch.delenv("ACTIONS_ID_TOKEN_REQUEST_TOKEN", raising=False)
    with pytest.raises(RuntimeError, match="requires GitHub OIDC"):
        push.sign_ci(tmp_path)


def test_resolve_base_sha_skips_fetch_for_local_commit_sha(repo: Path) -> None:
    """soldr#5559: avoid redundant network fetch when base_ref is already a local commit SHA."""
    from conftest import git

    push = load_script_module("ci/push_prooft.py", "push_attestation_resolve_base")
    git(repo, "commit", "-q", "--allow-empty", "-m", "base")
    sha = git(repo, "rev-parse", "HEAD").strip()

    fetch_calls: list[str] = []

    def fake_fetch(remote: str, branch: str) -> str:
        fetch_calls.append(f"{remote}:{branch}")
        return "f" * 40

    assert push._resolve_base_sha(repo, "origin", sha, fake_fetch) == sha
    assert fetch_calls == []

    assert push._resolve_base_sha(repo, "origin", "main", fake_fetch) == "f" * 40
    assert fetch_calls == ["origin:main"]


def test_emitted_v3_surfaces_and_dual_read_back(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    """soldr#5579: push_prooft parses v3 surface bundles and accepts valid v3 read-back."""
    push = load_script_module("ci/push_prooft.py", "push_attestation_v3_dual")
    v3_bundle = {
        "v": 3,
        "proofs": [{"surface": "soldr-local-gate"}, {"surface": "soldr-lint-python"}],
    }
    assert push.emitted_v3_surfaces(v3_bundle) == {
        "soldr-local-gate",
        "soldr-lint-python",
    }
    assert push.emitted_v3_surfaces({"v": 1, "proofs": [{"surface": "x"}]}) == set()

    sha = "f" * 40
    base = "e" * 40
    monkeypatch.setitem(
        sys.modules,
        "ci_lint.proc",
        SimpleNamespace(
            run_captured=lambda *_a, **_k: SimpleNamespace(
                ok=True, stdout='{"v":1,"attestations":[]}', stderr="", returncode=0
            )
        ),
    )
    has_valid = AsyncMock(side_effect=lambda _r, _b, _s: True)
    assert (
        push.read_back(
            tmp_path,
            sha,
            {"rust/all/ci-static"},
            strict=True,
            base=base,
            has_valid_proof=has_valid,
        )
        is True
    )
    has_valid.assert_awaited_once()


def test_prune_stale_attestation_trailers_drops_stale_and_undeclared_keeps_valid() -> (
    None
):
    """forge-ci/soldr#5798: amending a previously attested commit must not leave
    stale/malformed/retired `Ci-Attestation:` trailers behind after re-attesting."""
    push = load_script_module("ci/push_prooft.py", "push_attestation_prune_stale")
    cur_tree = "1" * 40
    old_tree = "2" * 40
    cur_parent = "3" * 40
    message = (
        "\n".join(
            [
                "fix(push): amended commit",
                "",
                "Signed-off-by: Dev <dev@example.com>",
                f'Ci-Attestation: {{"gate":"python/all/pyrighter","tree":"{cur_tree}","parents":["{cur_parent}"]}}',
                f'Ci-Attestation: {{"gate":"python/all/basedpyright","tree":"{old_tree}","parents":["{cur_parent}"]}}',
                f'Ci-Attestation: {{"gate":"rust/x86_64-unknown-linux-gnu/clippy","tree":"{old_tree}","parents":["{cur_parent}"]}}',
                "Ci-Attestation: {malformed-json",
                'Ci-Proof: {"v":3,"surface":"soldr-lint-python"}',
            ]
        )
        + "\n"
    )
    res = push.prune_stale_attestation_trailers(
        message,
        tree=cur_tree,
        parents=(cur_parent,),
        valid_gates={"python/all/pyrighter"},
        declared_gates={"python/all/pyrighter", "rust/x86_64-unknown-linux-gnu/clippy"},
    )
    assert res.pruned == 3
    assert "Signed-off-by: Dev <dev@example.com>" in res.message
    assert "python/all/pyrighter" in res.message
    assert "Ci-Proof:" in res.message
    assert "python/all/basedpyright" not in res.message
    assert "rust/x86_64-unknown-linux-gnu/clippy" not in res.message
    assert "malformed-json" not in res.message

    # Already clean message -> 0 pruned and unchanged.
    res_again = push.prune_stale_attestation_trailers(
        res.message,
        tree=cur_tree,
        parents=(cur_parent,),
        valid_gates={"python/all/pyrighter"},
        declared_gates={"python/all/pyrighter"},
    )
    assert res_again.pruned == 0
    assert res_again.message == res.message


@pytest.fixture(autouse=True)
def _mock_prooft(monkeypatch):
    monkeypatch.syspath_prepend(str(Path(__file__).resolve().parents[1] / "ci"))
    __import__("_tools.async_prooft")

    def run(plan):
        if plan.argv[1] == "emit":
            return sys.modules["ci_lint.proc"].run_captured(
                list(plan.argv), cwd=plan.cwd, timeout=plan.policy.deadline_secs
            )
        if plan.argv[1] == "run":
            return subprocess.run(list(plan.argv), cwd=plan.cwd, check=False)
        raise AssertionError(f"unexpected prooft request: {plan.argv}")

    fake_tool_transport(monkeypatch, "prooft", run)
