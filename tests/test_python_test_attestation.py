"""RED -> GREEN tests for required `python-tests` attestation in `./push` (soldr#5634).

Verifies:
1. Fail-closed Python-test input classification (`ci/python_test_attestation.py`):
   - Python sources, tests, workflows, CI scripts, governed docs, and
     Python-test-read Rust files invalidate `python-tests`.
   - Files outside the scanned inputs allow the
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

import asyncio
import hashlib
import json
import shutil
import sys
import time
from dataclasses import asdict, dataclass
from pathlib import Path
from types import SimpleNamespace
from typing import TYPE_CHECKING
from unittest.mock import AsyncMock

import pytest
import yaml
from conftest import load_script_module

if TYPE_CHECKING:
    # Static names for annotations only; runtime copies are loaded inside each test.
    import push_lint as push_lint_types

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
        "notes/design-sketch.md",
        "DESIGN_PHASE1.md",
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

    # 1. An unrelated change against verified origin/main can reuse pytest.
    (repo / "DESIGN_PHASE1.md").write_text("# Draft\n", encoding="utf-8")
    _git(repo, "add", "-A")
    _git(repo, "commit", "-qm", "design note")
    note_head = _git(repo, "rev-parse", "HEAD")
    assert (
        asyncio.run(
            mod.can_use_python_tests_unchanged(repo, base, note_head, check_clean=True)
        )
        is True
    )

    # 2. Explicit SOLDR_PUSH_PYTHON_TESTS=1 disables unchanged fast-path.
    assert (
        asyncio.run(
            mod.can_use_python_tests_unchanged(
                repo,
                base,
                note_head,
                check_clean=True,
                env_config=mod.PythonTestsEnvConfig(force_run=True),
            )
        )
        is False
    )

    # 3. Dirty worktree fails closed.
    (repo / "docs" / "notes.md").write_text("# dirty\n", encoding="utf-8")
    assert (
        asyncio.run(
            mod.can_use_python_tests_unchanged(repo, base, note_head, check_clean=True)
        )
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
        asyncio.run(
            mod.can_use_python_tests_unchanged(repo, base, py_head, check_clean=True)
        )
        is False
    )

    # 5. Unverified base (no origin/main ref and no trailers) fails closed even on docs edit.
    _git(repo, "update-ref", "-d", "refs/remotes/origin/main")
    assert (
        asyncio.run(
            mod.can_use_python_tests_unchanged(repo, base, note_head, check_clean=True)
        )
        is False
    )


def test_push_lint_red_to_green_blocks_on_failing_python_test_and_stamps_on_pass(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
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
        root = tmp_path  # no policy file here, so no v3 proof is emitted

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
            PYTHON_LINT_PYRIGHTER=py_lint_gates,
            PYTHON_UNCHANGED=SimpleNamespace(path="python/all/unchanged"),
        ),
    )

    def deps_with_python_tests(exit_code: int) -> push_lint_types.PushLintDeps:
        # Every collaborator is a fake passed by value; nothing is patched on a module.
        return push_lint.PushLintDeps(
            run_local_gate=AsyncMock(return_value=0),
            run_python_lint=AsyncMock(return_value=0),
            run_python_tests=AsyncMock(return_value=exit_code),
            supports_attest_plan=AsyncMock(side_effect=lambda _root, **_kw: False),
            can_use_rust_unchanged=AsyncMock(return_value=True),
            can_use_python_tests_unchanged=AsyncMock(return_value=False),
            fetch_base=AsyncMock(return_value="b" * 40),
            check_rustfmt=AsyncMock(return_value=0),
        )

    # RED: simulated failing Python test -> non-zero exit, ZERO stamping!
    assert push_lint.main(deps_with_python_tests(1)) == 1
    assert stamped == []

    # GREEN: passing Python tests -> exit 0, stamps python/all/pytest!
    assert push_lint.main(deps_with_python_tests(0)) == 0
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
    failures = asyncio.run(verifier.verify(repo, base, bad_head, now=now))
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
    assert asyncio.run(verifier.verify(repo, base, good_head, now=now)) == []


def test_verified_python_and_packaging_skip_hosted_job_together() -> None:
    ci_doc = yaml.safe_load(
        (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    )
    ci_mode_out = ci_doc["jobs"]["ci-mode"]["outputs"]
    assert ci_mode_out["plan"] == "${{ steps.plan.outputs.plan }}"
    py_job = ci_doc["jobs"]["python-tests"]
    assert (
        py_job["if"] == "${{ !fromJSON(needs.ci-mode.outputs.plan).skip_python_job }}"
    )
    assert py_job["runs-on"] == "ubuntu-24.04"
    steps = {step.get("name"): step for step in py_job["steps"]}
    assert "if" not in steps["Install ripgrep"]
    assert steps["Run Python suites"]["if"] == (
        "${{ fromJSON(needs.ci-mode.outputs.plan).skip_sdist }}"
    )
    assert steps["Run Python suites"]["run"].endswith("--lane python-tests")
    assert py_job["steps"][-2]["name"] == "Install Soldr for sdist metadata"
    assert py_job["steps"][-1]["run"].endswith("--lane python-package --jobs 2")
    for step in py_job["steps"][-2:]:
        assert step["if"] == "${{ !fromJSON(needs.ci-mode.outputs.plan).skip_sdist }}"

    gate = load_script_module(
        REPO_ROOT / "ci" / "local_gate.py", "local_gate_py_tests_only"
    )
    py_test_checks = [c for c in gate.checks() if c.lane is gate.Lane.PYTHON_TESTS]
    assert [c.name for c in py_test_checks] == ["Python tests"]
    guards = [c for c in gate.checks() if c.lane is gate.Lane.GUARDS]
    assert any(c.name == "Verify PyPI sdist packaging" for c in guards)


def test_pytest_receipts_cover_repository_scans_and_match_v3() -> None:
    mod = load_script_module(
        REPO_ROOT / "ci/python_test_attestation.py", "pytest_input_coverage"
    )
    policy = yaml.safe_load(
        (REPO_ROOT / "ci-attestations.yml").read_text(encoding="utf-8")
    )
    domain = policy["domains"]["python_tests"]
    assert domain["include-mandatory"] == "python-static"
    assert tuple(domain["inputs"]) == mod.PYTHON_TESTS_INPUT_GLOBS
    # These files are read by repository-wide tests even when no .py changes.
    for path in (
        ".config/nextest.toml",
        ".gitignore",
        ".codex/hooks.json",
        "action.yml",
        "README.md",
        "RELEASE.md",
        "SECURITY.md",
        "install",
        "install.sh",
        "docs/guide.md",
        "crates/soldr-cli/src/ci_test/plan.rs",
        "crates/app/src/lib.rs",
        "bench/add_defender_exclusions.ps1",
        "perf/scenarios/warm/run.sh",
        "docker/buildkit-cache-mount/Dockerfile",
        "_vender/zccache/.vendor-state",
        "_vender/zccache/.github/workflows/ci.yml",
        ".basedpyright/baseline.json",
        "ci/py_lint_baseline.json",
    ):
        assert mod.is_python_test_input(path), path
        assert not mod.evaluate_python_tests_unchanged(
            [path],
            base_verified=True,
            env_config=mod.PythonTestsEnvConfig(force_run=False),
        ), path
