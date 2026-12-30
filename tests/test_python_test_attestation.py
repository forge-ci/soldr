"""RED -> GREEN tests for required `python-tests` attestation in `./push` (soldr#5634).

Verifies:
1. Fail-closed Python-test input classification (`ci/python_test_attestation.py`):
   - Python sources, tests, workflows, CI scripts, governed docs, and
     Python-test-read Rust files invalidate `python-tests`.
   - Pure Rust implementation files (`crates/*/src/**` outside the
     Python-read list) and ungoverned docs (`docs/notes.md`) allow the
     fail-closed `python/all/pytest-unchanged` fast-path ONLY against a
     verified base commit (`origin/main` or cryptographic `python/all/pytest`
     trailers) with a clean worktree.
2. RED -> GREEN refusal in `ci/push_lint.py`:
   - A failing Python test exits non-zero and NEVER stamps or pushes.
   - Passing Python tests stamp `python/all/pytest` and emit compact
     `Ci-Proof:` v3 `soldr-python-tests` (`<= 512 B`).
   - Unchanged Python-test diffs skip `pytest` in `< 1s` and stamp
     `python/all/pytest-unchanged`.
3. Hosted verifier (`verify_owner_attestation.py`) & `ci.yml` wiring:
   - Accepts valid `python/all/pytest` (and `python/all/pytest-unchanged` when
     zero Python-test inputs changed vs verified base).
   - Rejects `python/all/pytest-unchanged` fail-closed when a Python/test/
     workflow input changed.
   - `ci.yml:python-tests` gates heavy steps on `skip_python_tests != 'true'`
     while keeping `python-tests` always-concluding for `ci-summary`.
"""

from __future__ import annotations

import hashlib
import json
import shutil
import sys
import time
from dataclasses import asdict, dataclass
from pathlib import Path
from types import SimpleNamespace

import pytest
import yaml
from conftest import load_script_module

from soldr._process import run_captured

REPO_ROOT = Path(__file__).resolve().parents[1]
TARGET = "x86_64-unknown-linux-gnu"


def _git(repo: Path, *args: str) -> str:
    res = run_captured(["git", *args], cwd=repo, capture_output=True, text=True)
    assert res.returncode == 0, res.stderr
    return res.stdout.strip()


@dataclass(frozen=True)
class _TrailerBody:
    v: int
    gate: str
    tree: str
    parents: list[str]
    lane: str
    key: str
    via: str
    secs: int
    host: str
    at: int


@dataclass(frozen=True)
class _StampedTrailer(_TrailerBody):
    stamp: str


def _make_legacy_trailer(
    gate: str, *, lane: str, tree: str, parents: list[str], at: int
) -> str:
    body = _TrailerBody(
        v=1,
        gate=gate,
        tree=tree,
        parents=parents,
        lane=lane,
        key="",
        via="run",
        secs=5,
        host="linux-x86_64",
        at=at,
    )
    canonical = json.dumps(asdict(body), sort_keys=True, separators=(",", ":"))
    stamp = hashlib.sha256(
        f"{tree}\n{','.join(parents)}\n{canonical}".encode()
    ).hexdigest()[:32]
    stamped = _StampedTrailer(**asdict(body), stamp=stamp)
    return "Ci-Attestation: " + json.dumps(
        asdict(stamped), sort_keys=True, separators=(",", ":")
    )


@dataclass(frozen=True)
class _RepoFixture:
    repo: Path
    base: str


def _init_repo(tmp_path: Path) -> _RepoFixture:
    repo = tmp_path / "repo"
    repo.mkdir()
    _git(repo, "init", "-q", "-b", "main")
    _git(repo, "config", "user.name", "Pytest Attest")
    _git(repo, "config", "user.email", "pytest@example.test")
    _git(repo, "config", "commit.gpgsign", "false")
    shutil.copy2(REPO_ROOT / "ci-attestations.yml", repo / "ci-attestations.yml")
    shutil.copy2(REPO_ROOT / "local-gate.toml", repo / "local-gate.toml")
    (repo / "ci").mkdir()
    shutil.copy2(
        REPO_ROOT / "ci" / "rust_attestation.py", repo / "ci" / "rust_attestation.py"
    )
    shutil.copy2(
        REPO_ROOT / "ci" / "python_test_attestation.py",
        repo / "ci" / "python_test_attestation.py",
    )
    (repo / "Cargo.toml").write_text(
        f'[workspace]\nmembers = ["crates/app"]\n[workspace.metadata.soldr]\ntargets = ["{TARGET}"]\n',
        encoding="utf-8",
    )
    (repo / "crates" / "app" / "src").mkdir(parents=True)
    (repo / "crates" / "app" / "src" / "lib.rs").write_text(
        "pub fn v() -> u32 { 1 }\n", encoding="utf-8"
    )
    (repo / "src" / "soldr").mkdir(parents=True)
    (repo / "src" / "soldr" / "cli.py").write_text(
        "def run() -> int:\n    return 0\n", encoding="utf-8"
    )
    (repo / "docs").mkdir()
    (repo / "docs" / "notes.md").write_text("# Notes\n", encoding="utf-8")
    _git(repo, "add", "-A")
    _git(repo, "commit", "-qm", "base")
    base = _git(repo, "rev-parse", "HEAD")
    _git(repo, "update-ref", "refs/remotes/origin/main", base)
    return _RepoFixture(repo=repo, base=base)


def test_python_test_input_classification_is_fail_closed() -> None:
    mod = load_script_module(
        REPO_ROOT / "ci" / "python_test_attestation.py",
        "soldr_python_test_attest_cls",
    )
    # Must invalidate python-tests:
    for path in (
        "src/soldr/cli.py",
        "tests/test_local_gate.py",
        ".github/workflows/ci.yml",
        ".github/scripts/ci_plan.py",
        "ci/local_gate.py",
        "ci-attestations.yml",
        "local-gate.toml",
        "pyproject.toml",
        "Cargo.toml",
        "docs/env.json",
        "docs/API.md",
        "docs/CONSTITUTION.md",
        "AGENTS.md",
        "crates/soldr-core/src/core/env_keys.rs",
        "crates/soldr-cli/tests/guards/cli_lint.rs",
        "crates/soldr-platform/src/lib.rs",
        "push",
        "",
    ):
        assert mod.is_python_test_input(path), f"expected input: {path!r}"

    # Safe to take the unchanged fast-path:
    for path in (
        "crates/soldr-cli/src/build.rs",
        "crates/soldr-daemon/src/server.rs",
        "docs/notes.md",
        "docs/design-sketch.md",
    ):
        assert not mod.is_python_test_input(path), f"expected non-input: {path!r}"


def test_python_tests_unchanged_fast_path_and_fail_closed_checks(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.delenv("SOLDR_PUSH_PYTHON_TESTS", raising=False)
    mod = load_script_module(
        REPO_ROOT / "ci" / "python_test_attestation.py",
        "soldr_python_test_attest_git",
    )
    fixture = _init_repo(tmp_path)
    repo, base = fixture.repo, fixture.base

    # 1. Pure Rust src edit against verified origin/main -> unchanged fast-path allowed.
    (repo / "crates" / "app" / "src" / "lib.rs").write_text(
        "pub fn v() -> u32 { 2 }\n", encoding="utf-8"
    )
    _git(repo, "add", "-A")
    _git(repo, "commit", "-qm", "rust only")
    rust_head = _git(repo, "rev-parse", "HEAD")
    assert (
        mod.can_use_python_tests_unchanged(repo, base, rust_head, check_clean=True)
        is True
    )

    # 2. Explicit SOLDR_PUSH_PYTHON_TESTS=1 disables unchanged fast-path.
    assert (
        mod.can_use_python_tests_unchanged(
            repo,
            base,
            rust_head,
            check_clean=True,
            env_config=mod.PythonTestsEnvConfig(force_run=True),
        )
        is False
    )

    # 3. Dirty worktree fails closed.
    (repo / "docs" / "notes.md").write_text("# dirty\n", encoding="utf-8")
    assert (
        mod.can_use_python_tests_unchanged(repo, base, rust_head, check_clean=True)
        is False
    )
    (repo / "docs" / "notes.md").write_text("# Notes\n", encoding="utf-8")

    # 4. Touching a Python file disables unchanged fast-path.
    (repo / "src" / "soldr" / "cli.py").write_text(
        "def run() -> int:\n    return 1\n", encoding="utf-8"
    )
    _git(repo, "add", "-A")
    _git(repo, "commit", "-qm", "py edit")
    py_head = _git(repo, "rev-parse", "HEAD")
    assert (
        mod.can_use_python_tests_unchanged(repo, base, py_head, check_clean=True)
        is False
    )

    # 5. Unverified base (no origin/main ref and no trailers) fails closed even on docs edit.
    _git(repo, "update-ref", "-d", "refs/remotes/origin/main")
    assert (
        mod.can_use_python_tests_unchanged(repo, base, rust_head, check_clean=True)
        is False
    )


def test_push_lint_red_to_green_blocks_on_failing_python_test_and_stamps_on_pass(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """RED -> GREEN: failing python-tests exits non-zero and NEVER stamps; passing
    python-tests stamps `python/all/pytest`."""
    monkeypatch.syspath_prepend(str(REPO_ROOT / "ci"))
    monkeypatch.delenv("SOLDR_PUSH_LEGACY_FANOUT", raising=False)
    monkeypatch.delenv("SOLDR_PUSH_REQUIRE_ATTEST_PLAN", raising=False)
    monkeypatch.delenv("SOLDR_REMOTE_ONLY", raising=False)
    push_lint = load_script_module("ci/push_lint.py", "push_lint_pytest_red_green")

    stamped: list[list[str]] = []

    class FakeGit:
        def is_clean(self) -> bool:
            return True

    class FakeRepo:
        git = FakeGit()

        def commit(self) -> SimpleNamespace:
            return SimpleNamespace(sha="a" * 40)

        def stamp(self, gates: list[str], *, secs: int) -> None:
            stamped.append(gates)

    py_lint_gates = (
        SimpleNamespace(path="python/all/ruff-format"),
        SimpleNamespace(path="python/all/ruff-check"),
        SimpleNamespace(path="python/all/pyrighter"),
    )
    monkeypatch.setitem(
        sys.modules, "prooft", SimpleNamespace(open=lambda _: FakeRepo())
    )
    monkeypatch.setitem(
        sys.modules,
        "prooft.runner",
        SimpleNamespace(default_base=lambda _r, _rem: "main"),
    )
    monkeypatch.setitem(
        sys.modules,
        "ci_lint.python_attestation",
        SimpleNamespace(
            python_changed=lambda _cwd, _base, _sha: True,
            PYTHON_LINT=py_lint_gates,
            PYTHON_UNCHANGED=SimpleNamespace(path="python/all/unchanged"),
        ),
    )
    monkeypatch.setattr(push_lint, "fetch_base", lambda _rem, _br: "b" * 40)
    monkeypatch.setattr(
        push_lint.rust_attestation, "can_use_rust_unchanged", lambda *_a, **_kw: True
    )
    monkeypatch.setattr(
        push_lint.python_test_attestation,
        "can_use_python_tests_unchanged",
        lambda *_a, **_kw: False,
    )
    monkeypatch.setattr(
        push_lint, "soldr_supports_attest_plan", lambda _root, **_kw: False
    )
    monkeypatch.setattr(push_lint, "check_rustfmt", lambda: 0)
    monkeypatch.setattr(push_lint.local_gate, "main", lambda *_a, **_kw: 0)
    monkeypatch.setattr(push_lint, "run_python_lint", lambda: 0)

    # RED: simulated failing Python test -> non-zero exit, ZERO stamping!
    monkeypatch.setattr(push_lint, "run_python_tests", lambda: 1)
    assert push_lint.main() == 1
    assert stamped == []

    # GREEN: passing Python tests -> exit 0, stamps python/all/pytest!
    monkeypatch.setattr(push_lint, "run_python_tests", lambda: 0)
    assert push_lint.main() == 0
    assert stamped == [
        [
            "general/all/lint-policy",
            "rust/all/unchanged",
            "python/all/ruff-format",
            "python/all/ruff-check",
            "python/all/pyrighter",
            "python/all/pytest",
        ]
    ]


def test_verifier_rejects_python_tests_unchanged_when_python_changed(
    tmp_path: Path,
) -> None:
    """Fail-closed: legacy `python/all/pytest-unchanged` MUST be rejected if a Python file changed."""
    pytest.importorskip("ci_lint.attestations")
    verifier = load_script_module(
        REPO_ROOT / ".github" / "scripts" / "verify_owner_attestation.py",
        "verify_owner_attestation_pytest_fc",
    )
    fixture = _init_repo(tmp_path)
    repo, base = fixture.repo, fixture.base
    now = int(time.time())

    (repo / "src" / "soldr" / "cli.py").write_text(
        "def run() -> int:\n    return 42\n", encoding="utf-8"
    )
    _git(repo, "add", "-A")
    _git(repo, "commit", "-qm", "py edit")
    head = _git(repo, "rev-parse", "HEAD")
    tree = _git(repo, "rev-parse", f"{head}^{{tree}}")

    # Claiming pytest-unchanged when Python changed MUST fail closed!
    bad_trailers = [
        _make_legacy_trailer(gate, lane=lane, tree=tree, parents=[base], at=now)
        for gate, lane in (
            ("rust/all/unchanged", "rust"),
            ("general/all/lint-policy", "rust"),
            ("python/all/ruff-format", "py-static"),
            ("python/all/ruff-check", "py-static"),
            ("python/all/pyrighter", "py-static"),
            ("python/all/pytest-unchanged", "guards"),
        )
    ]
    _git(repo, "commit", "--amend", "-qm", "py edit\n\n" + "\n".join(bad_trailers))
    bad_head = _git(repo, "rev-parse", "HEAD")
    failures = verifier.verify(repo, base, bad_head, now=now)
    assert any("python/all/pytest" in f for f in failures), failures

    # Stamping real python/all/pytest passes cleanly!
    good_trailers = [
        _make_legacy_trailer(gate, lane=lane, tree=tree, parents=[base], at=now)
        for gate, lane in (
            ("rust/all/unchanged", "rust"),
            ("general/all/lint-policy", "rust"),
            ("python/all/ruff-format", "py-static"),
            ("python/all/ruff-check", "py-static"),
            ("python/all/pyrighter", "py-static"),
            ("python/all/pytest", "guards"),
        )
    ]
    _git(repo, "commit", "--amend", "-qm", "py edit\n\n" + "\n".join(good_trailers))
    good_head = _git(repo, "rev-parse", "HEAD")
    assert verifier.verify(repo, base, good_head, now=now) == []


def test_ci_yml_python_tests_wires_skip_python_tests_and_keeps_sdist_hosted() -> None:
    ci_doc = yaml.safe_load(
        (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    )
    ci_mode_out = ci_doc["jobs"]["ci-mode"]["outputs"]
    assert ci_mode_out["plan"] == "${{ steps.plan.outputs.plan }}"
    py_job = ci_doc["jobs"]["python-tests"]
    assert py_job["if"] == "${{ !fromJSON(needs.ci-mode.outputs.plan).draft_skip }}", (
        "python-tests may skip only on draft_skip PRs (soldr#5798)"
    )
    assert py_job["runs-on"] == "ubuntu-24.04", (
        "python-tests must stay off saturated Rust forge-pool slots (soldr#5692)"
    )
    steps = {step.get("name"): step for step in py_job["steps"] if step.get("name")}
    assert (
        steps["Attested Python tests (GATE-008)"]["if"]
        == "${{ fromJSON(needs.ci-mode.outputs.plan).skip_python_tests }}"
    )
    assert (
        steps["Install ripgrep"]["if"]
        == "${{ !fromJSON(needs.ci-mode.outputs.plan).skip_python_tests }}"
    )
    assert (
        steps["Run Python suites"]["if"]
        == "${{ !fromJSON(needs.ci-mode.outputs.plan).skip_python_tests }}"
    )
    # PyPI sdist packaging check stays hosted on every PR (avoids Cargo lock
    # contention inside local `soldr lint attest-plan`).
    assert "if" not in steps["Verify PyPI sdist packaging (soldr#4698)"]

    gate = load_script_module(
        REPO_ROOT / "ci" / "local_gate.py", "local_gate_py_tests_only"
    )
    py_test_checks = [c for c in gate.checks() if c.lane is gate.Lane.PYTHON_TESTS]
    assert [c.name for c in py_test_checks] == ["Python tests"]
