"""A member missing from the pinned `ci_lint` is a rejection, never a traceback (#6020).

`verify_owner_attestation.py` decides which proofs CI trusts. It reads the results of
`ci_lint.proof_v3` directly, so these tests run it against a result or a module that lacks
one member, and require a failure that names it.
"""

from __future__ import annotations

import asyncio
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from types import SimpleNamespace
from typing import TYPE_CHECKING

import pytest
from conftest import load_script_module

from soldr._process import run_captured

ROOT = Path(__file__).resolve().parents[1]
TARGET = "x86_64-unknown-linux-gnu"
PROOF_V3 = "ci_lint.proof_v3"

if TYPE_CHECKING:
    import owner_external_attestation as external
    import verify_owner_attestation as verifier
else:
    external = load_script_module(
        ".github/scripts/owner_external_attestation.py",
        "owner_external_missing_members",
    )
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


def _without(source: object, *names: str) -> SimpleNamespace:
    """A copy of `source` that never had the members in `names`."""
    return SimpleNamespace(**{k: v for k, v in vars(source).items() if k not in names})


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
    return _without(fields, without)


def _use_module(
    monkeypatch: pytest.MonkeyPatch, name: str, *without: str, **replaced: object
) -> None:
    """Import a copy of the real module that lacks or replaces some members."""
    real = pytest.importorskip(name)
    pytest.importorskip("ci_lint.attestations")
    copy = SimpleNamespace(**{**vars(_without(real, *without)), **replaced})
    monkeypatch.setitem(sys.modules, name, copy)


@pytest.mark.parametrize("allow_stamp", [True, False])
@pytest.mark.parametrize("field", ["satisfied_jobs", "errors", "domains"])
def test_result_without_a_field_is_rejected_by_name(
    repo: _Repo, monkeypatch: pytest.MonkeyPatch, field: str, allow_stamp: bool
) -> None:
    result = _result(without=field)
    _use_module(monkeypatch, PROOF_V3, resolve_proofs=lambda *_a, **_k: result)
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
    _use_module(monkeypatch, PROOF_V3, member)
    failures = asyncio.run(verifier.verify(repo.root, repo.base, repo.head))
    assert len(failures) == 1
    assert f"no attribute '{member}'" in failures[0]


@pytest.mark.parametrize("field", ["ok", "receipt", "reason", "detail"])
def test_external_check_without_a_field_is_rejected_by_name(
    repo: _Repo, monkeypatch: pytest.MonkeyPatch, field: str
) -> None:
    check = _without(
        SimpleNamespace(
            ok=field == "receipt", receipt=None, reason="bad-signature", detail=""
        ),
        field,
    )
    _use_module(
        monkeypatch,
        PROOF_V3,
        verify_external_pr_receipt_from_api=lambda *_a, **_k: check,
    )
    failures = asyncio.run(
        external.verify_external_pr(
            verifier,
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


def _legacy_trailers(tree: str, parents: tuple[str, ...], *python: str) -> str:
    """Valid `Ci-Attestation:` trailers for every gate a Rust change needs."""
    attest = pytest.importorskip("ci_lint.attestations")
    gates = [(f"rust/{TARGET}/{check}", "rust") for check in ("clippy", "dylint")]
    gates += [("general/all/lint-policy", "rust"), ("python/all/pytest", "guards")]
    gates += [(f"python/all/{check}", "py-static") for check in python]
    return "\n".join(
        attest.make(
            gate,
            tree=tree,
            parents=parents,
            lane=lane,
            key="",
            via="run",
            secs=5,
            at=int(time.time()),
        ).trailer()
        for gate, lane in gates
    )


def _commit(repo: _Repo, tree: str, parents: tuple[str, ...], body: str) -> str:
    flags = [flag for parent in parents for flag in ("-p", parent)]
    return _git(repo.root, "commit-tree", tree, *flags, "-m", f"change\n\n{body}")


def _drop_from_result(monkeypatch: pytest.MonkeyPatch, *fields: str) -> None:
    """Resolve proofs for real, and then lose `fields` from the answer."""
    resolve = pytest.importorskip(PROOF_V3).resolve_proofs
    _use_module(
        monkeypatch,
        PROOF_V3,
        resolve_proofs=lambda *args, **kwargs: _without(
            resolve(*args, **kwargs), *fields
        ),
    )


def _verify(repo: _Repo, head: str) -> list[str]:
    return asyncio.run(verifier.verify(repo.root, repo.base, head))


def test_evil_merge_is_rejected_when_the_result_has_no_rejected_reason(
    repo: _Repo, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Valid legacy trailers must not carry an evil merge that lost its reason."""
    base_tree = _git(repo.root, "rev-parse", f"{repo.base}^{{tree}}")
    side = _commit(repo, base_tree, (repo.base,), "side")
    parents = (repo.head, side)
    (repo.root / "crates" / "app" / "src" / "lib.rs").write_text("pub fn evil() {}\n")
    _git(repo.root, "add", "-A")
    tree = _git(repo.root, "write-tree")
    trailers = _legacy_trailers(tree, parents, "unchanged")
    evil = _commit(repo, tree, parents, trailers)
    assert any("evil-merge" in failure for failure in _verify(repo, evil))

    _drop_from_result(monkeypatch, "rejected_reason")
    failures = _verify(repo, evil)
    assert len(failures) == 1
    assert "no attribute 'rejected_reason'" in failures[0]


@pytest.mark.parametrize(
    "lost", [("malformed",), ("rejected_reason",), ("malformed", "rejected_reason")]
)
def test_tampered_proof_is_rejected_when_the_result_lost_its_fields(
    repo: _Repo, monkeypatch: pytest.MonkeyPatch, lost: tuple[str, ...]
) -> None:
    """Valid legacy trailers must not carry a tampered `Ci-Proof:` beside them."""
    proof_v3 = pytest.importorskip(PROOF_V3)
    tree = _git(repo.root, "rev-parse", f"{repo.head}^{{tree}}")
    proof = proof_v3.CiProof(
        v=3,
        surface="soldr-local-gate",
        cmd="true",
        domains=(proof_v3.DomainDigest("rust_workspace", "0" * 32),),
        tree=tree,
        parents=(repo.base,),
        scope="forge-ci/soldr",
        host="linux-x86_64",
        secs=5,
        at=int(time.time()),
        auth=proof_v3.ProofAuth(proof_v3.AuthKind.STAMP, ""),
    ).stamped()
    tampered = proof.trailer().replace('"secs":5', '"secs":6')
    legacy = _legacy_trailers(tree, (repo.base,), "unchanged")
    assert _verify(repo, _commit(repo, tree, (repo.base,), legacy)) == []
    head = _commit(repo, tree, (repo.base,), f"{legacy}\n{tampered}")
    rejected = _verify(repo, head)
    assert rejected[0].startswith("ci-proof-v3: tampered (soldr-local-gate: bad-")

    _drop_from_result(monkeypatch, *lost)
    failures = _verify(repo, head)
    assert len(failures) == 1
    assert any(f"no attribute '{field}'" in failures[0] for field in lost)


def test_basedpyright_proof_never_stands_in_for_pyrighter(
    repo: _Repo, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A rule without the pyrighter gates must not fall back to the older ones."""
    (repo.root / "tool.py").write_text("X = 1\n")
    _git(repo.root, "add", "-A")
    tree = _git(repo.root, "write-tree")
    parents = (repo.base,)
    checks = ("basedpyright", "ruff-check", "ruff-format")
    head = _commit(repo, tree, parents, _legacy_trailers(tree, parents, *checks))
    rejected = _verify(repo, head)
    assert len(rejected) == 1
    assert rejected[0].startswith("python/all/pyrighter: missing")

    _use_module(monkeypatch, "ci_lint.python_attestation", "PYTHON_LINT_PYRIGHTER")
    failures = _verify(repo, head)
    assert len(failures) == 1
    assert "no attribute 'PYTHON_LINT_PYRIGHTER'" in failures[0]
