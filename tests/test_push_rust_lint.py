"""Regression tests for ci/push_rust_lint.py cache sharing and job sizing (soldr#5022)."""

from __future__ import annotations

import subprocess
from collections.abc import Mapping
from pathlib import Path
from typing import IO, TYPE_CHECKING

import pytest
from conftest import fake_tool_transport, git, load_script_module

from soldr import _env
from soldr._env import EnvKey

ROOT = Path(__file__).resolve().parents[1]

if TYPE_CHECKING:
    import push_rust_lint as runner
    import push_rust_lint_host as host_readings
    from push_rust_lint_deps import (
        ChangedPaths,
        CombineChecks,
        DeclaredTargets,
        DylintConcurrency,
        HostProbe,
        ProcessRun,
        RunChecks,
        SelectChecks,
        SourceSoldr,
    )
else:
    runner = load_script_module(
        ROOT / "ci" / "push_rust_lint.py", "soldr_push_rust_lint_5022"
    )
    host_readings = load_script_module(
        ROOT / "ci" / "push_rust_lint_host.py", "soldr_push_rust_lint_host_6019"
    )


def _deps(
    *,
    source_soldr: SourceSoldr | None = None,
    changed_paths: ChangedPaths | None = None,
    select_checks: SelectChecks | None = None,
    combine_checks: CombineChecks | None = None,
    run_checks: RunChecks | None = None,
    declared_targets: DeclaredTargets | None = None,
    cpu_count: HostProbe | None = None,
    available_memory_bytes: HostProbe | None = None,
    cgroup_cpu_quota_cpus: HostProbe | None = None,
    resolve_dylint_concurrency: DylintConcurrency | None = None,
    process_run: ProcessRun | None = None,
) -> runner.RustLintDeps:
    """The real collaborators, with each named one replaced by the given typed fake."""
    base = runner.default_deps()
    return runner.RustLintDeps(
        source_soldr=base.source_soldr if source_soldr is None else source_soldr,
        changed_paths=base.changed_paths if changed_paths is None else changed_paths,
        select_checks=base.select_checks if select_checks is None else select_checks,
        combine_checks=(
            base.combine_checks if combine_checks is None else combine_checks
        ),
        run_checks=base.run_checks if run_checks is None else run_checks,
        run_one=base.run_one,
        declared_targets=(
            base.declared_targets if declared_targets is None else declared_targets
        ),
        cpu_count=base.cpu_count if cpu_count is None else cpu_count,
        available_memory_bytes=(
            base.available_memory_bytes
            if available_memory_bytes is None
            else available_memory_bytes
        ),
        cgroup_cpu_quota_cpus=(
            base.cgroup_cpu_quota_cpus
            if cgroup_cpu_quota_cpus is None
            else cgroup_cpu_quota_cpus
        ),
        resolve_dylint_concurrency=(
            base.resolve_dylint_concurrency
            if resolve_dylint_concurrency is None
            else resolve_dylint_concurrency
        ),
        process_run=base.process_run if process_run is None else process_run,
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

    async def fail_source_soldr(_host: str, _target_dir: Path) -> Path:
        pytest.fail("_source_soldr() must not run when installed soldr is capable")

    async def fake_changed_paths(
        _root: Path, *, config: runner.BaseRefConfig | None = None
    ) -> list[str] | None:
        return ["crates/soldr-daemon/src/server.rs"]

    def fake_select_checks(
        _targets: list[str],
        _host: str,
        _root: Path,
        _changed: list[str] | None,
        *,
        lint_scope: runner.RustLintScope | None = None,
    ) -> runner.SelectedChecks:
        return runner.SelectedChecks((batch,), None, 0)

    def fake_run_checks(
        checks: tuple[runner.RustLintCheck, ...],
        _host: str,
        _deps: runner.RustLintDeps,
    ) -> int:
        seen_commands.extend(check.command for check in checks)
        seen_cache_dir.append(_env.get(EnvKey.SOLDR_CACHE_DIR))
        return 0

    fake_tool_transport(
        monkeypatch, "soldr", lambda plan: (fake_run_captured)(list(plan.argv))
    )
    deps = _deps(
        source_soldr=fail_source_soldr,
        changed_paths=fake_changed_paths,
        select_checks=fake_select_checks,
        run_checks=fake_run_checks,
    )

    assert runner.run_rust_lint(deps=deps) == 0
    assert seen_cache_dir == [None]
    assert runner._PREPARE_SOLDR_BIN == "soldr"
    assert seen_commands and seen_commands[0][0] == "soldr"


def test_run_rust_lint_builds_source_soldr_when_installed_soldr_predates_batch_prep(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """An older installed soldr (< 0.9.67) still falls back to _source_soldr()
    using the shared bootstrap cache root, never ~/.soldr."""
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
    source_calls: list[Path] = []
    seen_cache_dir: list[str | None] = []
    seen_commands: list[tuple[str, ...]] = []

    async def fake_source_soldr(_host: str, target_dir: Path) -> Path:
        source_calls.append(target_dir)
        return built_binary

    async def fake_changed_paths(
        _root: Path, *, config: runner.BaseRefConfig | None = None
    ) -> list[str] | None:
        return ["crates/soldr-daemon/src/server.rs"]

    def fake_select_checks(
        _targets: list[str],
        _host: str,
        _root: Path,
        _changed: list[str] | None,
        *,
        lint_scope: runner.RustLintScope | None = None,
    ) -> runner.SelectedChecks:
        return runner.SelectedChecks((batch,), None, 0)

    def fake_run_checks(
        checks: tuple[runner.RustLintCheck, ...],
        _host: str,
        _deps: runner.RustLintDeps,
    ) -> int:
        seen_commands.extend(check.command for check in checks)
        seen_cache_dir.append(_env.get(EnvKey.SOLDR_CACHE_DIR))
        return 0

    fake_tool_transport(
        monkeypatch, "soldr", lambda plan: (fake_run_captured)(list(plan.argv))
    )
    deps = _deps(
        source_soldr=fake_source_soldr,
        changed_paths=fake_changed_paths,
        select_checks=fake_select_checks,
        run_checks=fake_run_checks,
    )

    try:
        assert runner.run_rust_lint(deps=deps) == 0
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
    source_calls: list[bool] = []
    seen_cache_dir: list[str | None] = []

    async def fake_source_soldr(_host: str, _target_dir: Path) -> Path:
        source_calls.append(True)
        return tmp_path / "soldr"

    async def fake_changed_paths(
        _root: Path, *, config: runner.BaseRefConfig | None = None
    ) -> list[str] | None:
        return changed

    def fake_select_checks(
        _targets: list[str],
        _host: str,
        _root: Path,
        _changed: list[str] | None,
        *,
        lint_scope: runner.RustLintScope | None = None,
    ) -> runner.SelectedChecks:
        return runner.SelectedChecks((batch,), None, 0)

    def fake_run_checks(
        _checks: tuple[runner.RustLintCheck, ...],
        _host: str,
        _deps: runner.RustLintDeps,
    ) -> int:
        seen_cache_dir.append(_env.get(EnvKey.SOLDR_CACHE_DIR))
        return 0

    fake_tool_transport(
        monkeypatch, "soldr", lambda plan: (fake_run_captured)(list(plan.argv))
    )
    deps = _deps(
        source_soldr=fake_source_soldr,
        changed_paths=fake_changed_paths,
        select_checks=fake_select_checks,
        run_checks=fake_run_checks,
    )

    try:
        assert runner.run_rust_lint(deps=deps) == 0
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
    assert root_wt1 is not None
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


@pytest.mark.parametrize("workers", [10, 4, 3, 2])
def test_check_env_overrides_delegates_concurrency_to_daemon_admission(
    tmp_path: Path, workers: int
) -> None:
    """soldr#4778: push_rust_lint must not inject per-step CARGO_BUILD_JOBS
    slicing; soldr-daemon IPC admission governs compiler concurrency."""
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
    monkeypatch.delenv("SOLDR_LINT_PARALLELISM", raising=False)
    roomy = _deps(cpu_count=lambda: 64, available_memory_bytes=lambda: 128 * 1024**3)
    assert runner.resolve_parallelism(10, roomy) == 10
    tight = _deps(cpu_count=lambda: 64, available_memory_bytes=lambda: 7 * 1024**3)
    assert runner.resolve_parallelism(10, tight) == 1


def test_parse_soldr_version_and_prep_change_classification(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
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


def test_prune_lint_targets_defaults_on_in_ci_and_honors_override(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """soldr#5122: ephemeral target/lint-targets/* pruning defaults ON when
    CI=true, OFF locally, and is always overridable via SOLDR_LINT_PRUNE_TARGETS."""
    assert runner.prune_lint_targets_enabled({}) is False
    assert runner.prune_lint_targets_enabled({"CI": "true"}) is True
    assert runner.prune_lint_targets_enabled({"CI": "1"}) is True
    assert (
        runner.prune_lint_targets_enabled(
            {"CI": "true", "SOLDR_LINT_PRUNE_TARGETS": "0"}
        )
        is False
    )
    assert (
        runner.prune_lint_targets_enabled(
            {"CI": "true", "SOLDR_LINT_PRUNE_TARGETS": "false"}
        )
        is False
    )
    assert runner.prune_lint_targets_enabled({"SOLDR_LINT_PRUNE_TARGETS": "1"}) is True
    assert (
        runner.prune_lint_targets_enabled({"SOLDR_LINT_PRUNE_TARGETS": "true"}) is True
    )


@pytest.mark.parametrize("exit_code", [0, 101])
def test_run_one_prunes_ephemeral_target_dir_on_pass_and_fail(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, exit_code: int
) -> None:
    """soldr#5122: completed target/lint-targets/<tool>-<target> dirs are
    deleted immediately on check exit (both pass and fail) when pruning is on."""
    import subprocess
    import threading

    host = "x86_64-unknown-linux-gnu"
    cross = "aarch64-apple-darwin"
    base_target = tmp_path / "target"
    expected_dir = base_target / "lint-targets" / f"clippy-{cross}"
    check = runner.RustLintCheck(
        runner.LintTool.CLIPPY,
        cross,
        ("soldr", "cargo", "clippy", "--target", cross),
    )

    def fake_run(
        command: tuple[str, ...],
        /,
        *,
        env: Mapping[str, str],
        stdout: IO[bytes],
        stderr: int,
        check: bool,
    ) -> subprocess.CompletedProcess[bytes]:
        target_dir = Path(env["CARGO_TARGET_DIR"])
        (target_dir / "debug").mkdir(parents=True, exist_ok=True)
        (target_dir / "debug" / "artifact.rmeta").write_bytes(b"data")
        return subprocess.CompletedProcess(command, exit_code)

    deps = _deps(process_run=fake_run)

    # Pruning ON -> directory is deleted on both pass and fail.
    result = runner._run_one(
        check,
        host,
        base_target,
        2,
        {"CI": "true"},
        threading.Event(),
        threading.Lock(),
        deps=deps,
    )
    assert result.returncode == exit_code
    assert not expected_dir.exists()

    # Pruning OFF -> directory is preserved for warm local reuse.
    result_kept = runner._run_one(
        check,
        host,
        base_target,
        2,
        {"CI": "true", "SOLDR_LINT_PRUNE_TARGETS": "0"},
        threading.Event(),
        threading.Lock(),
        deps=deps,
    )
    assert result_kept.returncode == exit_code
    assert (expected_dir / "debug" / "artifact.rmeta").is_file()


def test_run_one_never_prunes_host_base_target_dir(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    import subprocess
    import threading

    host = "x86_64-unknown-linux-gnu"
    base_target = tmp_path / "target"
    marker = base_target / "debug" / "keep.rmeta"
    marker.parent.mkdir(parents=True, exist_ok=True)
    marker.write_bytes(b"host")
    host_check = runner.RustLintCheck(
        runner.LintTool.CLIPPY, host, ("soldr", "cargo", "clippy")
    )

    def fake_run(
        command: tuple[str, ...],
        /,
        *,
        env: Mapping[str, str],
        stdout: IO[bytes],
        stderr: int,
        check: bool,
    ) -> subprocess.CompletedProcess[bytes]:
        return subprocess.CompletedProcess(command, 0)

    result = runner._run_one(
        host_check,
        host,
        base_target,
        2,
        {"CI": "true", "SOLDR_LINT_PRUNE_TARGETS": "1"},
        threading.Event(),
        threading.Lock(),
        deps=_deps(process_run=fake_run),
    )
    assert result.returncode == 0
    assert marker.is_file()


def test_resolve_cross_target_concurrency_bounds_by_ci_disk_and_override(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """soldr#5122: simultaneous disjoint cross-target dirs stay bounded by
    policy (CI vs local), workspace free space, and explicit override."""
    gib = 1024**3
    # In CI with ample disk, caps at 2 even when worker pool is 10.
    assert (
        runner.compute_cross_target_concurrency(
            workers=10, available_disk_bytes=50 * gib, is_ci=True, explicit=None
        )
        == 2
    )
    # Locally with ample disk, caps at 3.
    assert (
        runner.compute_cross_target_concurrency(
            workers=10, available_disk_bytes=50 * gib, is_ci=False, explicit=None
        )
        == 3
    )
    # Tight disk (< 4 GiB free -> < 2 GiB after 2 GiB headroom) drops to 1.
    assert (
        runner.compute_cross_target_concurrency(
            workers=10, available_disk_bytes=3 * gib, is_ci=True, explicit=None
        )
        == 1
    )
    # Never exceeds worker pool size.
    assert (
        runner.compute_cross_target_concurrency(
            workers=1, available_disk_bytes=50 * gib, is_ci=False, explicit=None
        )
        == 1
    )
    # Explicit override wins (still bounded by workers).
    assert (
        runner.compute_cross_target_concurrency(
            workers=10, available_disk_bytes=3 * gib, is_ci=True, explicit=4
        )
        == 4
    )
    assert (
        runner.compute_cross_target_concurrency(
            workers=3, available_disk_bytes=50 * gib, is_ci=True, explicit=5
        )
        == 3
    )


def test_run_checks_enforces_cross_target_cap_and_leaves_lint_targets_empty(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """soldr#5122: _run_checks enforces the simultaneous cross-target dir cap
    and prunes each completed dir before releasing its slot so lint-targets/
    stays bounded during execution and empty on exit."""
    import subprocess
    import threading
    import time

    host = "x86_64-unknown-linux-gnu"
    base_target = tmp_path / "target"
    monkeypatch.setenv("CARGO_TARGET_DIR", str(base_target))
    monkeypatch.setenv("CARGO_NET_OFFLINE", "1")
    monkeypatch.setenv("CI", "true")
    monkeypatch.setenv("SOLDR_LINT_PARALLELISM", "6")
    monkeypatch.setenv("SOLDR_LINT_MAX_CROSS_TARGETS", "2")
    monkeypatch.delenv("SOLDR_LINT_PRUNE_TARGETS", raising=False)

    targets = (
        "x86_64-pc-windows-msvc",
        "aarch64-apple-darwin",
        "x86_64-pc-windows-gnu",
        "aarch64-unknown-linux-musl",
    )
    checks = tuple(
        runner.RustLintCheck(
            runner.LintTool.CLIPPY, t, ("soldr", "cargo", "clippy", "--target", t)
        )
        for t in targets
    )

    state_lock = threading.Lock()
    active_cross = 0
    peak_cross = 0
    peak_live_dirs = 0

    def fake_run(
        command: tuple[str, ...],
        /,
        *,
        env: Mapping[str, str],
        stdout: IO[bytes],
        stderr: int,
        check: bool,
    ) -> subprocess.CompletedProcess[bytes]:
        nonlocal active_cross, peak_cross, peak_live_dirs
        target_dir = Path(env["CARGO_TARGET_DIR"])
        target_dir.mkdir(parents=True, exist_ok=True)
        (target_dir / "stamp").write_text("ok", encoding="utf-8")
        with state_lock:
            active_cross += 1
            peak_cross = max(peak_cross, active_cross)
            lint_root = base_target / "lint-targets"
            live_dirs = sum(1 for p in lint_root.iterdir() if p.is_dir())
            peak_live_dirs = max(peak_live_dirs, live_dirs)
        time.sleep(0.05)
        with state_lock:
            active_cross -= 1
        return subprocess.CompletedProcess(command, 0)

    assert runner._run_checks(checks, host, _deps(process_run=fake_run)) == 0
    assert peak_cross <= 2
    assert peak_live_dirs <= 2
    lint_root = base_target / "lint-targets"
    assert not lint_root.exists() or list(lint_root.iterdir()) == []


def test_cgroup_cpu_and_memory_parsers_and_bounded_parallelism(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """forge-ci/soldr#5798 Item #13: container cgroup v2 cpu.max and memory.max
    govern worker and Dylint concurrency so a 16-vCPU CI container on a 64-core
    Dell does not launch 16 concurrent Cargo processes and thrash CFS quota."""
    gib = 1024**3

    assert host_readings.parse_cgroup_cpu_max("1600000 100000\n") == 16
    assert host_readings.parse_cgroup_cpu_max("800000 100000\n") == 8
    assert host_readings.parse_cgroup_cpu_max("50000 100000\n") == 1
    assert host_readings.parse_cgroup_cpu_max("max 100000\n") is None
    assert host_readings.parse_cgroup_cpu_max("") is None

    cg = tmp_path / "cgroup"
    cg.mkdir()
    (cg / "memory.max").write_text(str(32 * gib) + "\n", encoding="utf-8")
    (cg / "memory.current").write_text(str(4 * gib) + "\n", encoding="utf-8")
    assert host_readings.cgroup_available_memory_bytes(cg) == 28 * gib
    (cg / "memory.max").write_text("max\n", encoding="utf-8")
    assert host_readings.cgroup_available_memory_bytes(cg) is None

    # 16-vCPU container on a 64-core Dell host with ample RAM:
    # cap workers at 16 // 4 = 4 instead of 16.
    monkeypatch.delenv("SOLDR_LINT_PARALLELISM", raising=False)
    quota_16 = _deps(
        cpu_count=lambda: 64,
        cgroup_cpu_quota_cpus=lambda: 16,
        available_memory_bytes=lambda: 64 * gib,
    )
    assert runner._effective_cpu_count(quota_16) == 16
    assert runner.resolve_parallelism(16, quota_16) == 4
    assert (
        runner.resolve_dylint_concurrency(
            workers=4, cpus=16, available_memory_bytes=64 * gib
        )
        == 2
    )

    # Bare 64-vCPU host (no cgroup quota) keeps full 10-worker parallelism.
    bare_64 = _deps(
        cpu_count=lambda: 64,
        cgroup_cpu_quota_cpus=lambda: None,
        available_memory_bytes=lambda: 128 * gib,
    )
    assert runner._effective_cpu_count(bare_64) == 64
    assert runner.resolve_parallelism(10, bare_64) == 10
    assert (
        runner.resolve_dylint_concurrency(
            workers=10, cpus=64, available_memory_bytes=128 * gib
        )
        == 8
    )

    # Tight memory (11 GiB) bounds Dylint to 1 even with 4 workers.
    assert (
        runner.resolve_dylint_concurrency(
            workers=4, cpus=16, available_memory_bytes=11 * gib
        )
        == 1
    )

    # Explicit SOLDR_LINT_PARALLELISM remains authoritative.
    monkeypatch.setenv("SOLDR_LINT_PARALLELISM", "7")
    assert runner.resolve_parallelism(16) == 7


def test_run_checks_enforces_dylint_concurrency_cap(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """forge-ci/soldr#5798 Item #13: simultaneous Dylint checks stay <= max_dylint
    while Clippy checks continue using remaining worker slots."""
    import subprocess
    import threading
    import time

    host = "x86_64-unknown-linux-gnu"
    base_target = tmp_path / "target"
    monkeypatch.setenv("CARGO_TARGET_DIR", str(base_target))
    monkeypatch.setenv("CARGO_NET_OFFLINE", "1")
    monkeypatch.setenv("CI", "true")
    monkeypatch.setenv("SOLDR_LINT_PARALLELISM", "6")
    monkeypatch.setenv("SOLDR_LINT_MAX_CROSS_TARGETS", "6")

    checks = tuple(
        runner.RustLintCheck(
            runner.LintTool.DYLINT,
            target,
            ("soldr", "cargo", "dylint", "--all", "--", "--target", target),
        )
        for target in (
            host,
            "x86_64-pc-windows-msvc",
            "aarch64-apple-darwin",
            "aarch64-unknown-linux-musl",
        )
    )

    lock = threading.Lock()
    active_dylint = 0
    peak_dylint = 0

    def fake_run(
        command: tuple[str, ...],
        /,
        *,
        env: Mapping[str, str],
        stdout: IO[bytes],
        stderr: int,
        check: bool,
    ) -> subprocess.CompletedProcess[bytes]:
        nonlocal active_dylint, peak_dylint
        with lock:
            active_dylint += 1
            peak_dylint = max(peak_dylint, active_dylint)
        time.sleep(0.05)
        with lock:
            active_dylint -= 1
        return subprocess.CompletedProcess(command, 0)

    def fake_dylint(
        *, workers: int, cpus: int, available_memory_bytes: int | None
    ) -> int:
        return 2

    deps = _deps(process_run=fake_run, resolve_dylint_concurrency=fake_dylint)
    assert runner._run_checks(checks, host, deps) == 0
    assert peak_dylint <= 2


def test_run_rust_lint_accepts_base_ref_and_skips_cross_dylint_on_main_push(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """forge-ci/soldr#5798 Item #13: passing --base-ref <HEAD^> lets
    push_rust_lint resolve the real main-push diff and skip cross-target Dylint."""
    host = "x86_64-unknown-linux-gnu"
    cross = "aarch64-unknown-linux-musl"
    monkeypatch.setenv("CARGO_TARGET_DIR", str(tmp_path / "target"))
    monkeypatch.setenv("SOLDR_SIGNED_MAIN_LINT", "true")
    monkeypatch.delenv("SOLDR_PUSH_RUST_LINT_NO_SKIP", raising=False)

    seen_configs: list[runner.BaseRefConfig | None] = []
    seen_checks: list[tuple[runner.RustLintCheck, ...]] = []

    def fake_run_captured(argv: list[str]) -> _Captured:
        if argv == ["soldr", "rustc", "-vV"]:
            return _Captured(0, f"host: {host}\n")
        return _Captured(1, f"unexpected: {argv}")

    async def fake_changed_paths(
        _root: Path, *, config: runner.BaseRefConfig | None = None
    ) -> list[str] | None:
        seen_configs.append(config)
        return ["crates/soldr-cli/src/lib.rs"]

    def fake_run_checks(
        checks: tuple[runner.RustLintCheck, ...],
        _host: str,
        _deps: runner.RustLintDeps,
    ) -> int:
        seen_checks.append(checks)
        return 0

    fake_tool_transport(
        monkeypatch, "soldr", lambda plan: (fake_run_captured)(list(plan.argv))
    )
    deps = _deps(
        declared_targets=lambda _p: [host, cross],
        changed_paths=fake_changed_paths,
        run_checks=fake_run_checks,
    )

    parent_sha = "d" * 40
    assert runner.run_rust_lint(["--base-ref", parent_sha], deps) == 0
    assert len(seen_configs) == 1
    assert seen_configs[0] is not None
    assert seen_configs[0].explicit_base == parent_sha
    assert len(seen_checks) == 1
    ran = [(c.tool, c.target) for c in seen_checks[0]]
    assert (runner.LintTool.DYLINT, cross) not in ran
    assert (runner.LintTool.DYLINT, host) in ran
    assert (runner.LintTool.CLIPPY, cross) in ran


def test_select_checks_honors_typed_rust_lint_scope_from_ci_plan(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """GEN-043g: push_rust_lint honors SKIP_NO_RUST, HOST_ONLY, FULL_CROSS."""
    monkeypatch.delenv("SOLDR_PUSH_RUST_LINT_NO_SKIP", raising=False)
    host = "x86_64-unknown-linux-gnu"
    targets = [host, "x86_64-pc-windows-msvc", "aarch64-apple-darwin"]

    skipped = runner.select_checks(
        targets,
        host,
        ROOT,
        changed=["crates/soldr-platform/src/lib.rs"],
        lint_scope=runner.RustLintScope.SKIP_NO_RUST,
    )
    assert skipped.checks == ()
    assert skipped.skipped_count > 0
    assert skipped.skip_note and "skip_no_rust" in skipped.skip_note

    host_only = runner.select_checks(
        targets,
        host,
        ROOT,
        changed=None,
        lint_scope=runner.RustLintScope.HOST_ONLY,
    )
    assert host_only.skipped_count > 0
    assert any(
        c.tool is runner.LintTool.DYLINT and c.target == host for c in host_only.checks
    )
    assert not any(
        c.tool is runner.LintTool.DYLINT
        and c.target not in (host, runner.VENDORED_ZCCACHE_TARGET)
        for c in host_only.checks
    )
    assert any(
        c.tool is runner.LintTool.CLIPPY and c.target != host for c in host_only.checks
    )

    full = runner.select_checks(
        targets,
        host,
        ROOT,
        changed=[".github/workflows/ci.yml"],
        lint_scope=runner.RustLintScope.FULL_CROSS,
    )
    assert full.skipped_count == 0
    assert any(
        c.tool is runner.LintTool.DYLINT and c.target != host for c in full.checks
    )

    # SOLDR_PUSH_RUST_LINT_NO_SKIP always overrides skip_no_rust fail-closed.
    monkeypatch.setenv("SOLDR_PUSH_RUST_LINT_NO_SKIP", "1")
    forced = runner.select_checks(
        targets,
        host,
        ROOT,
        changed=[".github/workflows/ci.yml"],
        lint_scope=runner.RustLintScope.SKIP_NO_RUST,
    )
    assert forced.skipped_count == 0
    assert len(forced.checks) == len(full.checks)


def test_vendored_zccache_dylint_check_triggers_and_self_retires(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """soldr#5839: `_vender/zccache` gets `soldr_dylints` (`ban_std_pathbuf`)
    enforcement whenever `_vender/zccache/Cargo.toml` exists and either
    `_vender/zccache/**` or `dylints/soldr_dylints/**` changed (or diff is
    unknown), and self-retires when `_vender/zccache` is unvendored."""
    host = "x86_64-unknown-linux-gnu"

    # Absent manifest -> self-retired (None even when forced).
    assert runner.vendored_zccache_dylint_check(tmp_path, None, force=True) is None

    manifest = tmp_path / "_vender" / "zccache" / "Cargo.toml"
    manifest.parent.mkdir(parents=True)
    manifest.write_text("[workspace]\nmembers = []\n", encoding="utf-8")

    # Unrelated Rust edit does not trigger vendored zccache dylint.
    assert (
        runner.vendored_zccache_dylint_check(tmp_path, ["crates/soldr-cli/src/lib.rs"])
        is None
    )

    # Touching `_vender/zccache/**`, `dylints/soldr_dylints/**`, or unknown diff triggers it.
    for changed in (
        ["_vender/zccache/crates/zccache-core/src/lib.rs"],
        ["dylints/soldr_dylints/src/ban_std_pathbuf.rs"],
        None,
    ):
        check = runner.vendored_zccache_dylint_check(tmp_path, changed)
        assert check is not None
        assert check.tool is runner.LintTool.DYLINT
        assert check.target == runner.VENDORED_ZCCACHE_TARGET
        assert "--path" in check.command
        assert "--no-metadata" not in check.command
        assert "dylints/soldr_dylints" in check.command
        assert "_vender/zccache/Cargo.toml" in check.command
        # Must not schedule `soldr prepare --target vendored-zccache`.
        assert runner._check_prep_deps(check, host) == ()

    # select_checks includes the vendored check when `_vender/zccache/**` changes.
    monkeypatch.delenv("SOLDR_PUSH_RUST_LINT_NO_SKIP", raising=False)
    plan = runner.select_checks(
        [host], host, tmp_path, ["_vender/zccache/crates/zccache-core/src/lib.rs"]
    )
    assert any(c.target == runner.VENDORED_ZCCACHE_TARGET for c in plan.checks)


def test_run_rust_lint_reaches_injected_process_run_through_real_run_checks(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """Injected deps must reach the real `_run_checks`, not only the fakes.

    Only `process_run` is faked; `run_checks` and `run_one` are the real functions.
    The command is a name that does not exist, so a missed fake fails loudly and
    never starts a real Cargo or soldr build.
    """
    host = "x86_64-unknown-linux-gnu"
    monkeypatch.setenv("CARGO_TARGET_DIR", str(tmp_path / "target"))
    monkeypatch.delenv("SOLDR_CACHE_DIR", raising=False)
    lint_check = runner.RustLintCheck(
        runner.LintTool.CLIPPY, host, ("no-such-push-rust-lint-probe", "--check")
    )
    ran: list[tuple[str, ...]] = []

    def fake_run_captured(argv: list[str]) -> _Captured:
        if argv == ["soldr", "rustc", "-vV"]:
            return _Captured(0, f"host: {host}\n")
        if argv == ["soldr", "--version"]:
            return _Captured(0, "soldr 0.9.68\n")
        return _Captured(1, f"unexpected command: {argv}")

    def fake_process_run(
        command: tuple[str, ...],
        /,
        *,
        env: Mapping[str, str],
        stdout: IO[bytes],
        stderr: int,
        check: bool,
    ) -> subprocess.CompletedProcess[bytes]:
        ran.append(command)
        return subprocess.CompletedProcess(command, 0)

    async def no_source_build(_host: str, _target_dir: Path) -> Path:
        raise AssertionError("no source-built soldr is needed for this diff")

    async def one_crate_changed(
        _root: Path, *, config: runner.BaseRefConfig | None = None
    ) -> list[str] | None:
        return ["crates/soldr-cli/src/lib.rs"]

    def one_check(
        _targets: list[str],
        _host: str,
        _root: Path,
        _changed: list[str] | None,
        *,
        lint_scope: runner.RustLintScope | None = None,
    ) -> runner.SelectedChecks:
        return runner.SelectedChecks((lint_check,), None, 0)

    fake_tool_transport(
        monkeypatch, "soldr", lambda plan: (fake_run_captured)(list(plan.argv))
    )
    deps = _deps(
        source_soldr=no_source_build,
        changed_paths=one_crate_changed,
        select_checks=one_check,
        declared_targets=lambda _p: [host],
        process_run=fake_process_run,
    )

    assert runner.run_rust_lint(deps=deps) == 0
    assert ran == [("no-such-push-rust-lint-probe", "--check")]
