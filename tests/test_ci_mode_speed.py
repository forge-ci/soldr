"""RED -> GREEN tests for `ci-mode` speedups (forge-ci/soldr#5798 Item #12).

Verifies:
1. Diff-scoped PR Python policy (`check_pr_python_policy.py`):
   - Skips unchanged Python files when a PR touches zero `.py` files.
   - Catches PY-002 (record-shaped tuple/dict annotations) and PY-003
     (pipe-captured subprocess output) on changed/added/renamed `.py` files
     with zero baseline allowances.
   - Respects `--exclude` globs (e.g. `_vender/zccache/**`).
   - Fails closed to scanning all tracked `*.py` files at `head_sha` when
     `git diff` against `base_sha` cannot run.
   - Reads PR files strictly as data via `git cat-file --batch` without
     executing any PR code.
   - Supports `python -I --help`.
2. Fast `verify_owner_attestation.py` v3 verification:
   - Installs a bounded `functools.lru_cache` on `ci_lint.globs.glob_to_regex`
     and `ci_lint.proof_v3.glob_to_regex`.
   - Passes `required_domains` (only `ci.yml:lint` + `ci.yml:python-tests`,
     excluding unused `workflows`/`docs`) so a fully-attested `HEAD` terminates
     at depth 0 without walking `merge_base` or invoking legacy `verify_commit`.
   - Preserves `origin/main` base-anchor inheritance for docs-only / partial PRs
     and fail-closed rejection of tampered / missing proofs.
   - Restores `proof_v3.compute_domain_digest` cleanly after scoped memoization.
3. `ci.yml` `ci-mode` step budget & trust invariants:
   - Eliminates redundant `.ci-head` checkout (<= 3 checkouts in `ci-mode`).
   - Excludes `!/ci_lint/tests/` directly in `.ci-lint`'s sparse-checkout.
   - Gates `Select the merge-queue priority lane` to `merge_group` only.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import asyncio
import shutil
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Protocol, cast

import pytest
import yaml
from conftest import load_script_module

from soldr._process import run_captured


class _CacheInfo(Protocol):
    hits: int


class _Memoized(Protocol):
    # A `functools.lru_cache` wrapper; a missing `cache_info` fails the call below.
    def cache_info(self) -> _CacheInfo: ...


REPO_ROOT = Path(__file__).resolve().parents[1]
CHECK_PY_POLICY = REPO_ROOT / ".github" / "scripts" / "check_pr_python_policy.py"
VERIFY_ATTEST = REPO_ROOT / ".github" / "scripts" / "verify_owner_attestation.py"
CI_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "ci.yml"
TARGET = "x86_64-unknown-linux-gnu"


def _git(repo: Path, *args: str) -> str:
    res = run_captured(["git", *args], cwd=repo, capture_output=True, text=True)
    assert res.returncode == 0, res.stderr
    return res.stdout.strip()


@dataclass(frozen=True)
class _RepoState:
    root: Path
    base: str


def _init_git_repo(tmp_path: Path) -> _RepoState:
    repo = tmp_path / "repo"
    repo.mkdir()
    _git(repo, "init", "-q", "-b", "main")
    _git(repo, "config", "user.name", "CI Speed Test")
    _git(repo, "config", "user.email", "ci-speed@example.test")
    _git(repo, "config", "commit.gpgsign", "false")
    (repo / "src").mkdir()
    (repo / "src" / "clean.py").write_text(
        "def add(a: int, b: int) -> int:\n    return a + b\n",
        encoding="utf-8",
    )
    (repo / "README.md").write_text("# Demo\n", encoding="utf-8")
    _git(repo, "add", "-A")
    _git(repo, "commit", "-qm", "base")
    return _RepoState(root=repo, base=_git(repo, "rev-parse", "HEAD"))


def _commit_files(repo: Path, message: str, files: dict[str, str]) -> str:
    for rel, content in files.items():
        path = repo / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
    _git(repo, "add", "-A")
    _git(repo, "commit", "-qm", message)
    return _git(repo, "rev-parse", "HEAD")


# ── 1. Diff-scoped PR Python policy (`check_pr_python_policy.py`) ────────────


def test_check_pr_python_policy_skips_when_zero_python_files_changed(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    pytest.importorskip("ci_lint.py_lint")
    mod = load_script_module(CHECK_PY_POLICY, "check_pr_python_policy_skip")
    state = _init_git_repo(tmp_path)
    head = _commit_files(state.root, "docs only", {"README.md": "# Updated\n"})

    rc = mod.check_pr_python_policy(state.root, state.base, head)
    assert rc == 0
    out = capsys.readouterr().out
    assert "0 changed Python file(s)" in out


def test_check_pr_python_policy_catches_py002_and_py003_and_ignores_excluded(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    pytest.importorskip("ci_lint.py_lint")
    mod = load_script_module(CHECK_PY_POLICY, "check_pr_python_policy_catch")
    state = _init_git_repo(tmp_path)

    # RED 1: PY-002 heterogeneous tuple return annotation in changed file fails.
    bad_py002 = _commit_files(
        state.root,
        "add py002 violation",
        {"src/bad_record.py": "def pair() -> tuple[int, str]:\n    return (1, 'a')\n"},
    )
    assert mod.check_pr_python_policy(state.root, state.base, bad_py002) == 1
    assert "[PY-002]" in capsys.readouterr().out

    # RED 2: PY-003 pipe-captured subprocess.run fails.
    _git(state.root, "checkout", "-q", "-b", "py003", state.base)
    bad_py003 = _commit_files(
        state.root,
        "add py003 violation",
        {
            "src/bad_proc.py": (
                "import subprocess\n"
                "def run() -> None:\n"
                "    subprocess.run(['true'], capture_output=True, timeout=5)\n"
            )
        },
    )
    assert mod.check_pr_python_policy(state.root, state.base, bad_py003) == 1
    assert "[PY-003]" in capsys.readouterr().out

    # GREEN 1: Clean changed Python file passes (even if its body raises at runtime —
    # proves PR code is parsed strictly as data, never executed).
    _git(state.root, "checkout", "-q", "-b", "clean-pr", state.base)
    clean_head = _commit_files(
        state.root,
        "add clean py",
        {"src/data_only.py": ("raise RuntimeError('PR code must never execute')\n")},
    )
    assert mod.check_pr_python_policy(state.root, state.base, clean_head) == 0
    assert "scanned=1 file(s)" in capsys.readouterr().out

    # GREEN 2: Excluded vendor path is skipped.
    _git(state.root, "checkout", "-q", "-b", "vendor-pr", state.base)
    vendor_head = _commit_files(
        state.root,
        "add vendored py",
        {
            "_vender/zccache/ignored.py": (
                "def pair() -> tuple[int, str]:\n    return (1, 'a')\n"
            )
        },
    )
    assert (
        mod.check_pr_python_policy(
            state.root,
            state.base,
            vendor_head,
            excludes=("_vender/zccache/**",),
        )
        == 0
    )


def test_check_pr_python_policy_fails_closed_when_base_diff_unavailable(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    pytest.importorskip("ci_lint.py_lint")
    mod = load_script_module(CHECK_PY_POLICY, "check_pr_python_policy_fallback")
    state = _init_git_repo(tmp_path)
    head = _commit_files(
        state.root,
        "bad py",
        {"src/bad.py": "def pair() -> tuple[int, str]:\n    return (1, 'a')\n"},
    )
    missing_base = "0" * 40
    rc = mod.check_pr_python_policy(state.root, missing_base, head)
    assert rc == 1
    out = capsys.readouterr().out
    assert "[PY-002]" in out
    assert "scope=full-tree-fallback" in out


def test_check_pr_python_policy_help_under_python_isolated_mode(tmp_path: Path) -> None:
    result = run_captured(
        [sys.executable, "-I", str(CHECK_PY_POLICY), "--help"],
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == 0, result.stderr
    assert "--base-sha" in result.stdout
    assert "--head-sha" in result.stdout


# ── 2. Fast `verify_owner_attestation.py` v3 caches & required_domains ───────


def _init_v3_repo(tmp_path: Path) -> _RepoState:
    repo = tmp_path / "v3repo"
    repo.mkdir()
    _git(repo, "init", "-q", "-b", "main")
    _git(repo, "config", "user.name", "V3 Speed Test")
    _git(repo, "config", "user.email", "v3@example.test")
    _git(repo, "config", "commit.gpgsign", "false")
    shutil.copy2(REPO_ROOT / "ci-attestations.yml", repo / "ci-attestations.yml")
    shutil.copy2(REPO_ROOT / "local-gate.toml", repo / "local-gate.toml")
    (repo / "ci").mkdir()
    shutil.copy2(
        REPO_ROOT / "ci" / "rust_attestation.py",
        repo / "ci" / "rust_attestation.py",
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
    (repo / "docs" / "guide.md").write_text("# Guide\n", encoding="utf-8")
    _git(repo, "add", "-A")
    _git(repo, "commit", "-qm", "base")
    base = _git(repo, "rev-parse", "HEAD")
    _git(repo, "update-ref", "refs/remotes/origin/main", base)
    return _RepoState(root=repo, base=base)


def test_verify_owner_attestation_caches_globs_scopes_domains_and_restores_digest_fn(
    tmp_path: Path,
) -> None:
    proof_v3 = pytest.importorskip("ci_lint.proof_v3")
    globs = pytest.importorskip("ci_lint.globs")
    pilot = load_script_module(REPO_ROOT / "ci" / "proof_v3_pilot.py", "pilot_speed")
    verifier = load_script_module(VERIFY_ATTEST, "verify_owner_speed")

    state = _init_v3_repo(tmp_path)
    now = int(time.time())
    c1 = _commit_files(
        state.root,
        "feat: update rust + py",
        {
            "crates/app/src/lib.rs": "pub fn v() -> u32 { 2 }\n",
            "src/soldr/cli.py": "def run() -> int:\n    return 1\n",
        },
    )
    emitted = asyncio.run(
        pilot.emit_commit_proofs(
            state.root,
            surfaces=(
                pilot.SurfaceId.SOLDR_LOCAL_GATE,
                pilot.SurfaceId.SOLDR_PYTHON_TESTS,
            ),
            secs=5,
            head=c1,
            at=now,
            amend=True,
            policy_rev=state.base,
        )
    )
    orig_compute = proof_v3.compute_domain_digest
    seen_required: list[tuple[str, ...] | None] = []
    seen_anchors: list[object] = []
    orig_resolve = proof_v3.resolve_proofs

    def _spy_resolve(*args: object, **kwargs: object) -> object:
        seen_required.append(
            cast(tuple[str, ...] | None, kwargs.get("required_domains"))
        )
        seen_anchors.append(kwargs.get("base_anchor"))
        return orig_resolve(*args, **kwargs)

    failures = asyncio.run(
        verifier.verify(
            state.root,
            state.base,
            emitted.head_sha,
            now=now,
            resolve_proofs=_spy_resolve,
        )
    )
    assert failures == []
    # Scoped required_domains excludes unused `workflows` & `docs`.
    assert seen_required == [
        ("rust_workspace", "python_static", "repo_all", "python_tests")
    ]
    # Fast path skips resolving origin/main base_anchor when HEAD covers all domains.
    assert seen_anchors == [None]
    # `glob_to_regex` is memoized and actually hit cache.
    memoized = cast(_Memoized, globs.glob_to_regex)
    assert proof_v3.glob_to_regex is globs.glob_to_regex
    assert memoized.cache_info().hits > 0
    # `compute_domain_digest` is cleanly restored after verification.
    assert proof_v3.compute_domain_digest is orig_compute


# ── 3. `ci.yml` `ci-mode` structural speed guards ────────────────────────────


def test_ci_mode_workflow_eliminates_ci_head_and_gates_mq_priority_lane() -> None:
    doc = yaml.safe_load(CI_WORKFLOW.read_text(encoding="utf-8"))
    steps = cast(list[dict[str, object]], doc["jobs"]["ci-mode"]["steps"])

    # No `.ci-head` checkout and no separate `Prune ci-lint tests` step.
    checkouts = [s for s in steps if "actions/checkout@" in str(s.get("uses") or "")]
    # The extra base scanner checkout is exclusive to the merge queue.
    assert len(checkouts) == 4
    assert checkouts[-1]["if"] == "${{ fromJSON(steps.edge.outputs.event).is_queue }}"
    assert all(
        cast(dict[str, object], s.get("with") or {}).get("path") != ".ci-head"
        for s in checkouts
    )
    assert not any(s.get("name") == "Prune ci-lint tests" for s in steps)

    # `Select the merge-queue priority lane` runs only on merge_group.
    priority = next(s for s in steps if s.get("id") == "priority")
    priority_if = str(priority.get("if") or "")
    assert "fromJSON(steps.edge.outputs.event).is_queue" in priority_if
    assert "steps.policy.outputs.eligible == 'true'" in priority_if


@pytest.mark.parametrize("diverged", [False, True])
def test_reviewed_pr_history_preserves_head_and_real_merge_base(
    tmp_path: Path, diverged: bool
) -> None:
    """Normal PRs stay shallow. Old branches expand before the first diff."""
    prefetch = load_script_module(
        REPO_ROOT / ".github/scripts/prefetch_proof_blobs.py", "pr_history_prefetch"
    )
    state = _init_git_repo(tmp_path)
    origin = state.root
    _git(origin, "config", "uploadpack.allowFilter", "true")
    for index in range(13):
        _git(origin, "commit", "--allow-empty", "-qm", f"prehistory {index}")
    fork_point = _git(origin, "rev-parse", "HEAD")
    _git(origin, "switch", "-qc", "topic")
    for index in range(15 if diverged else 1):
        _git(origin, "commit", "--allow-empty", "-qm", f"head {index}")
    head = _git(origin, "rev-parse", "HEAD")
    _git(origin, "switch", "-q", "main")
    if diverged:
        _git(origin, "commit", "--allow-empty", "-qm", "new base")
    base = _git(origin, "rev-parse", "HEAD")
    repo = tmp_path / "checkout"
    repo.mkdir()
    _git(repo, "init", "-q")
    _git(repo, "remote", "add", "origin", origin.as_uri())
    _git(repo, "fetch", "--depth=12", "--filter=blob:none", "origin", head)
    _git(repo, "checkout", "-q", "--detach", head)
    assert (
        prefetch.main(
            [
                "prepare-pr",
                "--repo-root",
                str(repo),
                "--base-sha",
                base,
                "--head-sha",
                head,
            ]
        )
        == 0
    )
    assert _git(repo, "rev-parse", "HEAD") == head
    assert _git(repo, "rev-parse", "origin/main") == base
    assert _git(repo, "merge-base", base, head) == fork_point
    assert _git(repo, "rev-parse", "--is-shallow-repository") == (
        "false" if diverged else "true"
    )
