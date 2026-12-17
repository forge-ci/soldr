"""Regression tests for ci/push_rust_lint.py cache sharing and job sizing (soldr#5022)."""

from __future__ import annotations

from pathlib import Path
from typing import Any

import pytest
from conftest import git, load_script_module

from soldr import _env
from soldr._env import EnvKey

ROOT = Path(__file__).resolve().parents[1]


def _load_runner(monkeypatch: pytest.MonkeyPatch) -> Any:
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    return load_script_module(
        ROOT / "ci" / "push_rust_lint.py", "soldr_push_rust_lint_5022"
    )


class _Captured:
    def __init__(self, returncode: int, output: str) -> None:
        self.returncode = returncode
        self.output = output


def test_run_rust_lint_reuses_installed_soldr_and_ambient_cache_when_capable(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """When installed soldr supports batch prep and prep/dispatch code is untouched,
    skip _source_soldr() and do not override SOLDR_CACHE_DIR (soldr#5022)."""
    runner = _load_runner(monkeypatch)
    host = "x86_64-unknown-linux-gnu"
    monkeypatch.setenv("CARGO_TARGET_DIR", str(tmp_path / "target"))
    monkeypatch.delenv("SOLDR_CACHE_DIR", raising=False)

    def fake_run_captured(argv: list[str]) -> _Captured:
        if argv == ["soldr", "rustc", "-vV"]:
            return _Captured(0, f"host: {host}\n")
        if argv == ["soldr", "--version"]:
            return _Captured(0, "soldr 0.9.68\n")
        return _Captured(1, f"unexpected command: {argv}")

    batch = runner.RustLintCheck(
        runner.LintTool.CLIPPY,
        "linux-batch",
        (
            "soldr",
            "cargo",
            "clippy",
            "--workspace",
            "--all-targets",
            "--target",
            "aarch64-unknown-linux-gnu",
            "--target",
            "x86_64-unknown-linux-musl",
            "--",
            "-D",
            "warnings",
        ),
        batch_targets=("aarch64-unknown-linux-gnu", "x86_64-unknown-linux-musl"),
    )
    seen_commands: list[tuple[str, ...]] = []
    seen_cache_dir: list[str | None] = []

    def fail_source_soldr(*_args: object) -> Path:
        pytest.fail("_source_soldr() must not run when installed soldr is capable")

    def fake_run_checks(checks: tuple[Any, ...], _host: str) -> int:
        seen_commands.extend(check.command for check in checks)
        seen_cache_dir.append(_env.get(EnvKey.SOLDR_CACHE_DIR))
        return 0

    monkeypatch.setattr(runner, "run_captured", fake_run_captured)
    monkeypatch.setattr(runner, "_source_soldr", fail_source_soldr)
    monkeypatch.setattr(
        runner, "changed_paths", lambda _r: ["crates/soldr-daemon/src/server.rs"]
    )
    monkeypatch.setattr(
        runner,
        "select_checks",
        lambda *_a: runner.SelectedChecks((batch,), None, 0),
    )
    monkeypatch.setattr(runner, "_run_checks", fake_run_checks)

    assert runner.run_rust_lint() == 0
    assert seen_cache_dir == [None]
    assert runner._PREPARE_SOLDR_BIN == "soldr"
    assert seen_commands and seen_commands[0][0] == "soldr"


def test_run_rust_lint_builds_source_soldr_when_installed_soldr_predates_batch_prep(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """An older installed soldr (< 0.9.67) still falls back to _source_soldr()
    using the shared bootstrap cache root, never ~/.soldr."""
    runner = _load_runner(monkeypatch)
    host = "x86_64-unknown-linux-gnu"
    xdg_cache = tmp_path / "xdg-cache"
    monkeypatch.setenv("CARGO_TARGET_DIR", str(tmp_path / "target"))
    monkeypatch.setenv("XDG_CACHE_HOME", str(xdg_cache))
    monkeypatch.delenv("SOLDR_CACHE_DIR", raising=False)

    def fake_run_captured(argv: list[str]) -> _Captured:
        if argv == ["soldr", "rustc", "-vV"]:
            return _Captured(0, f"host: {host}\n")
        if argv == ["soldr", "--version"]:
            return _Captured(0, "soldr 0.9.66\n")
        return _Captured(1, f"unexpected command: {argv}")

    batch = runner.RustLintCheck(
        runner.LintTool.CLIPPY,
        "linux-batch",
        ("soldr", "cargo", "clippy"),
        batch_targets=("aarch64-unknown-linux-gnu", "x86_64-unknown-linux-musl"),
    )
    built_binary = tmp_path / "bootstrap-soldr"
    source_calls: list[tuple[object, ...]] = []
    seen_cache_dir: list[str | None] = []
    seen_commands: list[tuple[str, ...]] = []

    def fake_source_soldr(*args: object) -> Path:
        source_calls.append(args)
        return built_binary

    def fake_run_checks(checks: tuple[Any, ...], _host: str) -> int:
        seen_commands.extend(check.command for check in checks)
        seen_cache_dir.append(_env.get(EnvKey.SOLDR_CACHE_DIR))
        return 0

    monkeypatch.setattr(runner, "run_captured", fake_run_captured)
    monkeypatch.setattr(runner, "_source_soldr", fake_source_soldr)
    monkeypatch.setattr(
        runner, "changed_paths", lambda _r: ["crates/soldr-daemon/src/server.rs"]
    )
    monkeypatch.setattr(
        runner,
        "select_checks",
        lambda *_a: runner.SelectedChecks((batch,), None, 0),
    )
    monkeypatch.setattr(runner, "_run_checks", fake_run_checks)

    try:
        assert runner.run_rust_lint() == 0
    finally:
        _env.unset(EnvKey.SOLDR_CACHE_DIR)

    assert len(source_calls) == 1
    assert seen_commands == [(str(built_binary), "cargo", "clippy")]
    assert runner._PREPARE_SOLDR_BIN == str(built_binary)
    assert seen_cache_dir[0] is not None
    chosen = Path(seen_cache_dir[0])
    assert chosen.is_relative_to(xdg_cache / "soldr-lint-bootstrap")
    assert ".soldr" not in chosen.parts
    assert not chosen.is_relative_to(tmp_path / "target")


@pytest.mark.parametrize(
    "changed",
    [
        None,
        ["crates/soldr-cli/src/target_lifecycle/clippy_batch.rs"],
        ["crates/soldr-cli/src/cargo_front_door/run_prepare.rs"],
        ["crates/soldr-cli/src/prepare_cmd.rs"],
        ["crates/soldr-cli-build/src/native_cc.rs"],
        ["crates/soldr-core/src/core/env_family.rs"],
        ["crates/soldr-core/src/cargo_args.rs"],
    ],
)
def test_run_rust_lint_builds_source_soldr_when_prep_or_dispatch_changed(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, changed: list[str] | None
) -> None:
    """When batch-prep / lint-dispatch code changed (or diff is unknown),
    source-built soldr is used with the shared bootstrap cache root."""
    runner = _load_runner(monkeypatch)
    host = "x86_64-unknown-linux-gnu"
    xdg_cache = tmp_path / "xdg-cache"
    monkeypatch.setenv("CARGO_TARGET_DIR", str(tmp_path / "target"))
    monkeypatch.setenv("XDG_CACHE_HOME", str(xdg_cache))
    monkeypatch.delenv("SOLDR_CACHE_DIR", raising=False)

    def fake_run_captured(argv: list[str]) -> _Captured:
        if argv == ["soldr", "rustc", "-vV"]:
            return _Captured(0, f"host: {host}\n")
        if argv == ["soldr", "--version"]:
            return _Captured(0, "soldr 0.9.68\n")
        return _Captured(1, f"unexpected command: {argv}")

    batch = runner.RustLintCheck(
        runner.LintTool.CLIPPY,
        "linux-batch",
        ("soldr", "cargo", "clippy"),
        batch_targets=("aarch64-unknown-linux-gnu", "x86_64-unknown-linux-musl"),
    )
    source_calls: list[object] = []
    seen_cache_dir: list[str | None] = []

    monkeypatch.setattr(runner, "run_captured", fake_run_captured)
    monkeypatch.setattr(
        runner,
        "_source_soldr",
        lambda *_a: source_calls.append(True) or (tmp_path / "soldr"),
    )
    monkeypatch.setattr(runner, "changed_paths", lambda _r: changed)
    monkeypatch.setattr(
        runner,
        "select_checks",
        lambda *_a: runner.SelectedChecks((batch,), None, 0),
    )
    monkeypatch.setattr(
        runner,
        "_run_checks",
        lambda *_a: seen_cache_dir.append(_env.get(EnvKey.SOLDR_CACHE_DIR)) or 0,
    )

    try:
        assert runner.run_rust_lint() == 0
    finally:
        _env.unset(EnvKey.SOLDR_CACHE_DIR)

    assert len(source_calls) == 1
    assert seen_cache_dir[0] is not None
    assert Path(seen_cache_dir[0]).is_relative_to(xdg_cache / "soldr-lint-bootstrap")


def test_isolated_cache_root_shares_bootstrap_root_across_sibling_worktrees(
    repo: Path, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Two sibling linked git worktrees sharing a git common-dir resolve to
    the SAME bootstrap SOLDR_CACHE_DIR, never ~/.soldr and never disjoint
    per-worktree target roots (soldr#5022)."""
    runner = _load_runner(monkeypatch)
    git(repo, "commit", "-q", "--allow-empty", "-m", "base")

    wt1 = tmp_path / "wt1"
    wt2 = tmp_path / "wt2"
    git(repo, "worktree", "add", "-q", "-b", "branch-1", str(wt1))
    git(repo, "worktree", "add", "-q", "-b", "branch-2", str(wt2))

    other_repo = tmp_path / "other-repo"
    other_repo.mkdir()
    git(other_repo, "init", "-q")

    env = {"XDG_CACHE_HOME": str(tmp_path / "xdg")}
    root_main = runner.isolated_cache_root(env, repo / "target", repo_root=repo)
    root_wt1 = runner.isolated_cache_root(env, wt1 / "target", repo_root=wt1)
    root_wt2 = runner.isolated_cache_root(env, wt2 / "target", repo_root=wt2)
    root_other = runner.isolated_cache_root(
        env, other_repo / "target", repo_root=other_repo
    )

    assert root_main is not None
    assert root_wt1 == root_wt2 == root_main
    assert root_other is not None and root_other != root_main
    assert ".soldr" not in root_wt1.parts
    assert root_wt1 != Path.home() / ".soldr"
    assert not root_wt1.is_relative_to(wt1 / "target")
    assert not root_wt1.is_relative_to(wt2 / "target")

    # Explicit caller SOLDR_CACHE_DIR always wins; whitespace-only is unset.
    assert (
        runner.isolated_cache_root(
            {**env, "SOLDR_CACHE_DIR": "/explicit/root"}, wt1 / "target", repo_root=wt1
        )
        is None
    )
    assert (
        runner.isolated_cache_root(
            {**env, "SOLDR_CACHE_DIR": "   "}, wt1 / "target", repo_root=wt1
        )
        == root_wt1
    )

    # Non-git directory degrades safely to target-local isolation, never ~/.soldr.
    plain = tmp_path / "plain"
    plain.mkdir()
    monkeypatch.setenv("GIT_DIR", str(tmp_path / "no-such-git-dir"))
    fallback = runner.isolated_cache_root(env, plain / "target", repo_root=plain)
    assert fallback == plain / "target" / "lint-targets" / "soldr-root"


@pytest.mark.parametrize(
    ("cpus", "workers"),
    [
        (128, 10),
        (16, 4),
        (8, 3),
        (4, 2),
        (4, 4),
        (2, 4),
    ],
)
def test_check_env_overrides_delegates_concurrency_to_daemon_admission(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, cpus: int, workers: int
) -> None:
    """soldr#4778: push_rust_lint must not inject per-step CARGO_BUILD_JOBS
    slicing; soldr-daemon IPC admission governs compiler concurrency."""
    runner = _load_runner(monkeypatch)
    monkeypatch.setattr(runner.os, "cpu_count", lambda: cpus)
    host = "x86_64-unknown-linux-gnu"
    cross = "aarch64-unknown-linux-gnu"
    check = runner.RustLintCheck(
        runner.LintTool.CLIPPY, cross, ("soldr", "cargo", "clippy")
    )

    overrides = runner.check_env_overrides(
        check, host, tmp_path / "target", workers, False
    )
    assert overrides.cargo_build_jobs is None

    explicit = runner.check_env_overrides(
        check, host, tmp_path / "target", workers, True
    )
    assert explicit.cargo_build_jobs is None

    single = runner.check_env_overrides(check, host, tmp_path / "target", 1, False)
    assert single.cargo_build_jobs is None


def test_resolve_parallelism_scales_past_six_when_memory_allows(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """soldr#4778: drop the hard min(6, ...) cap when available memory allows."""
    runner = _load_runner(monkeypatch)
    monkeypatch.delenv("SOLDR_LINT_PARALLELISM", raising=False)
    monkeypatch.setattr(runner.os, "cpu_count", lambda: 64)
    monkeypatch.setattr(runner, "_available_memory_bytes", lambda: 128 * 1024**3)
    assert runner.resolve_parallelism(10) == 10
    monkeypatch.setattr(runner, "_available_memory_bytes", lambda: 7 * 1024**3)
    assert runner.resolve_parallelism(10) == 1


def test_parse_soldr_version_and_prep_change_classification(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    runner = _load_runner(monkeypatch)
    assert runner.parse_soldr_version("soldr 0.9.68\n") == runner.SoldrVersion(0, 9, 68)
    assert runner.parse_soldr_version(
        "soldr 0.9.67+patch.16ff74832166"
    ) == runner.SoldrVersion(0, 9, 67)
    assert runner.parse_soldr_version("soldr 1.2.3-rc.1") == runner.SoldrVersion(
        1, 2, 3
    )
    assert runner.parse_soldr_version("") is None
    assert runner.parse_soldr_version("host: x86_64-unknown-linux-gnu") is None

    assert runner.changes_require_source_soldr([]) is False
    assert (
        runner.changes_require_source_soldr(["crates/soldr-daemon/src/lib.rs"]) is False
    )
    assert (
        runner.changes_require_source_soldr(["crates/soldr-cache/src/lib.rs"]) is False
    )
    assert runner.changes_require_source_soldr(["ci/push_rust_lint.py"]) is False
    assert runner.changes_require_source_soldr(None) is True
    assert (
        runner.changes_require_source_soldr(
            ["crates/soldr-cli/src/target_lifecycle/clippy_batch.rs"]
        )
        is True
    )
    assert (
        runner.changes_require_source_soldr(["crates/soldr-cli-build/src/lib.rs"])
        is True
    )
