"""soldr#6015: `./push` runs Clippy inside Dylint where both check the same thing."""

from __future__ import annotations

import asyncio
import shlex
import threading
from pathlib import Path
from typing import Any

import pytest
from conftest import load_script_module

ROOT = Path(__file__).resolve().parents[1]
HOST = "x86_64-unknown-linux-gnu"
MANIFEST = """
[workspace.metadata.soldr]
targets = []
[workspace.metadata.soldr.lint]
{option}
dylint_targets = {targets}
"""
PLATFORM_CHANGE = ["crates/soldr-platform/src/lib.rs"]
CLI_CHANGE = ["crates/soldr-cli/src/lib.rs"]


@pytest.fixture
def runner(monkeypatch: pytest.MonkeyPatch) -> Any:
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    for name in (
        "SOLDR_LINT_SEPARATE_CLIPPY",
        "SOLDR_PUSH_RUST_LINT_FULL",
        "SOLDR_PUSH_RUST_LINT_NO_SKIP",
    ):
        monkeypatch.delenv(name, raising=False)
    return load_script_module(ROOT / "ci" / "push_rust_lint.py")


def _repo(tmp_path: Path, *, on: bool, targets: str = '["lib", "bins"]') -> Path:
    option = "clippy_in_dylint = true" if on else ""
    (tmp_path / "Cargo.toml").write_text(
        MANIFEST.format(option=option, targets=targets), encoding="utf-8"
    )
    return tmp_path


def _selected(runner: Any, changed: list[str]) -> tuple[Any, ...]:
    targets = runner._declared_targets(ROOT / "Cargo.toml")
    return runner.select_checks(targets, HOST, ROOT, changed).checks


def _proofs(checks: tuple[Any, ...]) -> list[tuple[str, str]]:
    return sorted(
        (target, tool.value)
        for check in checks
        for target in check.batch_targets or (check.target,)
        for tool in check.proves
    )


@pytest.mark.parametrize("changed", [PLATFORM_CHANGE, CLI_CHANGE])
def test_option_off_leaves_every_check_as_it_was(
    runner: Any, tmp_path: Path, changed: list[str]
) -> None:
    checks = _selected(runner, changed)
    assert runner.combine_checks(checks, HOST, _repo(tmp_path, on=False)) is checks


def test_environment_restores_two_passes(
    runner: Any, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("SOLDR_LINT_SEPARATE_CLIPPY", "1")
    checks = _selected(runner, PLATFORM_CHANGE)
    assert runner.combine_checks(checks, HOST, _repo(tmp_path, on=True)) is checks


@pytest.mark.parametrize("full", [False, True])
def test_all_nine_targets_fold_and_keep_both_gates(
    runner: Any, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, full: bool
) -> None:
    if full:
        monkeypatch.setenv("SOLDR_PUSH_RUST_LINT_FULL", "1")
    checks = _selected(runner, PLATFORM_CHANGE)
    combined = runner.combine_checks(checks, HOST, _repo(tmp_path, on=True))
    assert len(combined) * 2 == len(checks)
    assert all(c.clippy_pass is runner.ClippyPass.IN_DYLINT for c in combined)
    assert _proofs(combined) == _proofs(checks)
    assert len(_proofs(combined)) == 18


def test_combined_commands(runner: Any, tmp_path: Path) -> None:
    checks = _selected(runner, PLATFORM_CHANGE)
    combined = runner.combine_checks(checks, HOST, _repo(tmp_path, on=True))
    commands = {check.target: shlex.join(check.command) for check in combined}
    prefix = "soldr lint rust --check"
    # No target selector: an explicit --all-targets would widen Dylint as well.
    assert commands[HOST] == (
        f"{prefix} --workspace --only clippy --only dylint --target {HOST}"
    )
    msvc = "x86_64-pc-windows-msvc"
    assert commands[msvc] == (
        f"{prefix} --workspace --cross-dylint --target {msvc} "
        f"--only 'clippy --target {msvc}' --only 'dylint --target {msvc}'"
    )
    mac = "aarch64-apple-darwin"
    assert commands[mac].startswith(
        f"{prefix} --workspace --lib --bins --cross-dylint --target {mac} "
    )
    batch = next(check for check in combined if check.batch_targets)
    assert batch.target == "linux-batch-platform"
    assert batch.command[4:8] == ("-p", "soldr-platform", "--lib", "--cross-dylint")
    for target in batch.batch_targets:
        assert f"clippy --target {target}" in batch.command
        assert f"dylint --target {target}" in batch.command


def test_clippy_without_a_selector_still_checks_every_target() -> None:
    import tomllib

    manifest = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    soldr = manifest["workspace"]["metadata"]["soldr"]
    assert soldr["cargo"]["dev-targets"] is True
    assert soldr["lint"]["dylint_targets"] == ["lib", "bins"]


def test_skipping_cross_dylint_keeps_cross_clippy(runner: Any, tmp_path: Path) -> None:
    checks = _selected(runner, CLI_CHANGE)
    combined = runner.combine_checks(checks, HOST, _repo(tmp_path, on=True))
    assert _proofs(combined) == _proofs(checks)
    assert [c.target for c in combined if len(c.proves) == 2] == [HOST]
    assert {c.tool for c in combined if c.target != HOST} == {runner.LintTool.CLIPPY}
    assert {c.target for c in combined} == {c.target for c in checks}


def test_checks_that_differ_stay_apart(runner: Any, tmp_path: Path) -> None:
    repo = _repo(tmp_path, on=True)
    check, tool = runner.RustLintCheck, runner.LintTool
    wide, narrow = runner.ALL_TARGETS_SCOPE, runner.LIB_BINS_SCOPE

    def pair(clippy_scope: Any, dylint_scope: Any, **dylint: Any) -> tuple[Any, ...]:
        target = dylint.pop("target", "a")
        return (
            check(tool.CLIPPY, "a", ("clippy",), scope=clippy_scope),
            check(tool.DYLINT, target, ("dylint",), scope=dylint_scope, **dylint),
        )

    for checks in (
        pair(narrow, wide),
        pair(narrow, runner.PLATFORM_SCOPE),
        pair(narrow, narrow, target="b"),
        pair(narrow, narrow, batch_targets=("a", "b")),
    ):
        assert runner.combine_checks(checks, HOST, repo) == checks
    # One `soldr lint` scope cannot say "Dylint on tests and lib only".
    other = _repo(tmp_path, on=True, targets='["lib", "tests"]')
    checks = pair(wide, narrow)
    assert runner.combine_checks(checks, HOST, other) == checks


def test_vendored_zccache_check_is_never_combined(runner: Any, tmp_path: Path) -> None:
    vendored = runner.vendored_zccache_dylint_check(ROOT, None, force=True)
    if vendored is None:
        pytest.skip("_vender/zccache is gone")
    checks = (*_selected(runner, PLATFORM_CHANGE), vendored)
    combined = runner.combine_checks(checks, HOST, _repo(tmp_path, on=True))
    assert combined[-1] is vendored


def test_combined_checks_keep_the_longest_first(runner: Any, tmp_path: Path) -> None:
    from push_rust_lint_checks import check_cost_rank

    checks = _selected(runner, PLATFORM_CHANGE)
    combined = runner.combine_checks(checks, HOST, _repo(tmp_path, on=True))
    ranks = [check_cost_rank(check, HOST) for check in combined]
    assert ranks == sorted(ranks)
    assert combined[0].target == HOST
    assert combined[1].target == "x86_64-pc-windows-msvc"


def test_failure_proves_neither_and_takes_a_dylint_slot(
    runner: Any,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    import subprocess

    checks = _selected(runner, PLATFORM_CHANGE)
    combined = runner.combine_checks(checks, HOST, _repo(tmp_path, on=True))
    batch = next(check for check in combined if check.batch_targets)
    slot = threading.BoundedSemaphore(1)

    def run(command: tuple[str, ...], **_kwargs: object) -> Any:
        assert not slot.acquire(blocking=False), "a combined check is a Dylint check"
        return subprocess.CompletedProcess(command, 101)

    monkeypatch.setattr(runner.subprocess, "run", run)
    cancelled = threading.Event()
    result = runner._run_one(
        batch, HOST, tmp_path, 2, {}, cancelled, threading.Lock(), dylint_sem=slot
    )
    assert result.returncode == 101
    assert cancelled.is_set()
    members = ", ".join(batch.batch_targets)
    assert f"Clippy+dylint unproven: {members}" in capsys.readouterr().out


@pytest.mark.parametrize(
    ("version", "expected"), [((0, 9, 71), True), ((0, 9, 72), False), (None, True)]
)
def test_an_installed_soldr_without_the_option_is_replaced(
    runner: Any,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    version: tuple[int, int, int] | None,
    expected: bool,
) -> None:
    async def installed() -> Any:
        return None if version is None else runner.SoldrVersion(*version)

    monkeypatch.setattr(runner, "installed_soldr_version", installed)
    checks = _selected(runner, CLI_CHANGE)
    combined = runner.combine_checks(checks, HOST, _repo(tmp_path, on=True))
    host_only = tuple(check for check in combined if check.target == HOST)
    needed = asyncio.run(runner.needs_source_soldr(host_only, CLI_CHANGE))
    assert needed is expected


def test_run_rust_lint_combines_after_selection(
    runner: Any, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    ran: list[Any] = []
    checks = _selected(runner, PLATFORM_CHANGE)
    repo = _repo(tmp_path, on=True)

    async def no_source(*_args: object) -> bool:
        return False

    async def host_version(_self: object) -> Any:
        return type("Version", (), {"host": HOST})()

    async def changed(*_args: object) -> list[str]:
        return PLATFORM_CHANGE

    monkeypatch.chdir(repo)
    monkeypatch.setattr(runner, "ROOT", repo)
    monkeypatch.setattr(runner.AsyncSoldrClient, "rustc_verbose_version", host_version)
    monkeypatch.setattr(runner, "_resolve_changed_paths_async", changed)
    monkeypatch.setattr(runner, "needs_source_soldr", no_source)
    monkeypatch.setattr(
        runner,
        "select_checks",
        lambda *_args, **_kwargs: runner.SelectedChecks(checks, None, 0),
    )
    monkeypatch.setattr(
        runner, "_run_checks", lambda checks, _host: ran.extend(checks) or 0
    )
    assert asyncio.run(runner.run_rust_lint_async([])) == 0
    assert len(ran) * 2 == len(checks)
