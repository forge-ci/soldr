"""The push reader accepts the same emit v1 schema as OBS Rust."""

import sys
from pathlib import Path
from types import SimpleNamespace

import pytest
from conftest import load_script_module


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
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    push = load_script_module("ci/push_prooft.py", "push_attestation_contract")

    def emit(argv: list[str], *, cwd: Path, timeout: float) -> SimpleNamespace:
        assert argv == ["prooft", "emit", "a" * 40]
        assert cwd == tmp_path
        assert timeout == 30
        return SimpleNamespace(
            ok=True,
            stdout='{"v":1,"attestations":[{"gate":"general/all/lint-policy"}]}',
        )

    monkeypatch.setitem(sys.modules, "ci_lint.proc", SimpleNamespace(run_captured=emit))
    required = {"general/all/lint-policy", "python/all/ruff-check"}
    assert not push.check_emitted(tmp_path, "a" * 40, required, strict=False)
    with pytest.raises(ValueError, match=r"python/all/ruff-check"):
        push.check_emitted(tmp_path, "a" * 40, required, strict=True)


def test_ci_signing_requires_oidc(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    push = load_script_module("ci/push_prooft.py", "push_attestation_contract")
    monkeypatch.delenv("ACTIONS_ID_TOKEN_REQUEST_URL", raising=False)
    monkeypatch.delenv("ACTIONS_ID_TOKEN_REQUEST_TOKEN", raising=False)
    with pytest.raises(RuntimeError, match="requires GitHub OIDC"):
        push.sign_ci(tmp_path)
