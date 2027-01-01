"""A member missing from the pinned `ci_lint` is a rejection, never a traceback (#6020).

`verify_owner_attestation.py` decides which proofs CI trusts. It reads the results of
`ci_lint.proof_v3` directly, so these tests run it against a result or a module that lacks
one member, and require a failure that names it.
"""

from __future__ import annotations

import asyncio
import importlib
import sys
from dataclasses import dataclass
from pathlib import Path
from types import ModuleType, SimpleNamespace
from typing import TYPE_CHECKING

import pytest
from conftest import load_script_module

from soldr._process import run_captured

ROOT = Path(__file__).resolve().parents[1]
TARGET = "x86_64-unknown-linux-gnu"
PROOF_V3 = "ci_lint.proof_v3"

if TYPE_CHECKING:
    import verify_owner_attestation as verifier
else:
    verifier = load_script_module(
        ".github/scripts/verify_owner_attestation.py", "verify_owner_missing_members"
    )


@dataclass(frozen=True)
class _Repo:
    root: Path
    base: str
    head: str


def _git(repo: Path, *args: str) -> str:
    res = run_captured(["git", *args], cwd=repo, capture_output=True, text=True)
    assert res.returncode == 0, res.stderr
    return res.stdout.strip()


@pytest.fixture
def repo(tmp_path: Path) -> _Repo:
    """A base with the real policy, and a head with no proof at all."""
    root = tmp_path / "repo"
    (root / "crates" / "app" / "src").mkdir(parents=True)
    _git(root, "init", "-q", "-b", "main")
    _git(root, "config", "user.name", "Owner Test")
    _git(root, "config", "user.email", "owner@example.test")
    _git(root, "config", "commit.gpgsign", "false")
    for name in ("ci-attestations.yml", "local-gate.toml"):
        (root / name).write_text((ROOT / name).read_text(encoding="utf-8"))
    (root / "Cargo.toml").write_text(
        '[workspace]\nmembers = ["crates/app"]\n'
        f'[workspace.metadata.soldr]\ntargets = ["{TARGET}"]\n'
    )
    source = root / "crates" / "app" / "src" / "lib.rs"
    source.write_text("pub fn v() -> u32 { 1 }\n")
    _git(root, "add", "-A")
    _git(root, "commit", "-qm", "base")
    base = _git(root, "rev-parse", "HEAD")
    source.write_text("pub fn v() -> u32 { 2 }\n")
    _git(root, "commit", "-qam", "change")
    return _Repo(root=root, base=base, head=_git(root, "rev-parse", "HEAD"))


def _result(*, without: str) -> SimpleNamespace:
    """A rejected `DagResolution` that lacks one field."""
    fields = SimpleNamespace(
        domains=(),
        satisfied_jobs=(),
        malformed=(),
        errors=(),
        rejected_reason=None if without == "satisfied_jobs" else "evil-merge",
        rejected_detail="",
    )
    del vars(fields)[without]
    return fields


def _use_proof_v3(
    monkeypatch: pytest.MonkeyPatch, *, without: str = "", result: object = None
) -> None:
    """Import a copy of the real module that lacks a member or returns `result`."""
    real = pytest.importorskip(PROOF_V3)
    importlib.import_module("ci_lint.attestations")
    copy = ModuleType(PROOF_V3)
    vars(copy).update(vars(real))
    if result is not None:
        vars(copy)["resolve_proofs"] = lambda *_args, **_kwargs: result
    if without:
        del vars(copy)[without]
    monkeypatch.setitem(sys.modules, PROOF_V3, copy)


@pytest.mark.parametrize("allow_stamp", [True, False])
@pytest.mark.parametrize("field", ["satisfied_jobs", "errors", "domains"])
def test_result_without_a_field_is_rejected_by_name(
    repo: _Repo, monkeypatch: pytest.MonkeyPatch, field: str, allow_stamp: bool
) -> None:
    _use_proof_v3(monkeypatch, result=_result(without=field))
    failures = asyncio.run(
        verifier.verify(repo.root, repo.base, repo.head, allow_stamp=allow_stamp)
    )
    assert len(failures) == 1
    assert f"no attribute '{field}'" in failures[0]


@pytest.mark.parametrize(
    "member", ["git_output", "compute_domain_digest", "resolve_proofs"]
)
def test_module_without_a_member_is_rejected_by_name(
    repo: _Repo, monkeypatch: pytest.MonkeyPatch, member: str
) -> None:
    _use_proof_v3(monkeypatch, without=member)
    failures = asyncio.run(verifier.verify(repo.root, repo.base, repo.head))
    assert len(failures) == 1
    assert f"no attribute '{member}'" in failures[0]


@pytest.mark.parametrize("field", ["ok", "receipt", "reason", "detail"])
def test_external_check_without_a_field_is_rejected_by_name(
    repo: _Repo, monkeypatch: pytest.MonkeyPatch, field: str
) -> None:
    check = SimpleNamespace(
        ok=field == "receipt", receipt=None, reason="bad-signature", detail=""
    )
    del vars(check)[field]
    _use_proof_v3(monkeypatch)
    vars(sys.modules[PROOF_V3])["verify_external_pr_receipt_from_api"] = (
        lambda *_args, **_kwargs: check
    )
    failures = asyncio.run(
        verifier.verify_external_pr(
            repo.root,
            "forge-ci/soldr",
            repo.base,
            repo.head,
            surface_name="soldr-local-gate",
            fetch=None,
            token="tok",
        )
    )
    assert len(failures) == 1
    assert f"no attribute '{field}'" in failures[0]
