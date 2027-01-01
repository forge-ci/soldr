"""soldr#4779: the orthogonal ./push Clippy matrix keeps every target covered."""

from __future__ import annotations

import tomllib
from dataclasses import dataclass
from pathlib import Path

from conftest import load_script_module

ROOT = Path(__file__).resolve().parents[1]
HOST = "x86_64-unknown-linux-gnu"
WORKSPACE_ALL = ("--workspace", "--all-targets")
WORKSPACE_LIB_BINS = ("--workspace", "--lib", "--bins")
PLATFORM = ("-p", "soldr-platform", "--lib")


def _runner(monkeypatch):
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    return load_script_module(ROOT / "ci" / "push_rust_lint.py")


def _declared_targets() -> list[str]:
    manifest = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    return manifest["workspace"]["metadata"]["soldr"]["targets"]


@dataclass(frozen=True)
class TargetClippyScope:
    target: str
    flags: tuple[str, ...]


def _clippy_scopes(checks, runner) -> list[TargetClippyScope]:
    seen: set[str] = set()
    scopes: list[TargetClippyScope] = []
    for check in checks:
        if check.tool is not runner.LintTool.CLIPPY:
            continue
        assert check.command[:4] == ("soldr", "lint", "rust", "--check")
        args = check.command[4:]
        end = next(
            i
            for i, arg in enumerate(args)
            if arg in {"--target", "--only", "--cross-dylint"}
        )
        scope = args[:end]
        for target in check.batch_targets or (check.target,):
            assert target not in seen, f"{target} linted twice"
            seen.add(target)
            scopes.append(TargetClippyScope(target=target, flags=scope))
    return scopes


def test_every_declared_target_keeps_clippy_coverage(monkeypatch):
    runner = _runner(monkeypatch)
    targets = _declared_targets()
    checks = list(runner.rust_lint_commands(targets, HOST, full=False, changed=[]))
    scopes = {s.target: s.flags for s in _clippy_scopes(checks, runner)}
    assert sorted(scopes) == sorted(targets)
    assert scopes == {
        "x86_64-unknown-linux-gnu": WORKSPACE_ALL,
        "x86_64-pc-windows-msvc": WORKSPACE_ALL,
        "aarch64-unknown-linux-musl": WORKSPACE_LIB_BINS,
        "aarch64-apple-darwin": WORKSPACE_LIB_BINS,
        "x86_64-pc-windows-gnu": WORKSPACE_LIB_BINS,
        "aarch64-unknown-linux-gnu": PLATFORM,
        "x86_64-unknown-linux-musl": PLATFORM,
        "x86_64-apple-darwin": PLATFORM,
        "aarch64-pc-windows-msvc": PLATFORM,
    }
    # Five full-workspace passes span the ABI axes: x86_64 and aarch64,
    # glibc and musl (aarch64 musl also has c_char = u8), MSVC and GNU Windows,
    # and Darwin.
    full_workspace = {t for t, scope in scopes.items() if "--workspace" in scope}
    assert full_workspace == {
        "x86_64-unknown-linux-gnu",
        "x86_64-pc-windows-msvc",
        "aarch64-unknown-linux-musl",
        "aarch64-apple-darwin",
        "x86_64-pc-windows-gnu",
    }


def test_platform_only_linux_targets_share_one_batch(monkeypatch):
    runner = _runner(monkeypatch)
    checks = list(
        runner.rust_lint_commands(_declared_targets(), HOST, full=False, changed=[])
    )
    batches = [
        c for c in checks if c.tool is runner.LintTool.CLIPPY and c.batch_targets
    ]
    assert [(c.target, c.batch_targets) for c in batches] == [
        (
            "linux-batch-platform",
            ("aarch64-unknown-linux-gnu", "x86_64-unknown-linux-musl"),
        )
    ]


def test_kernal_api_changes_widen_the_platform_only_passes(monkeypatch):
    runner = _runner(monkeypatch)
    targets = _declared_targets()
    for changed in (["_vender/kernal-api/src/lib.rs"], None):
        scopes = {
            s.target: s.flags
            for s in _clippy_scopes(
                runner.rust_lint_commands(targets, HOST, full=False, changed=changed),
                runner,
            )
        }
        assert scopes["aarch64-pc-windows-msvc"] == (
            "-p",
            "soldr-platform",
            "-p",
            "kernal-api",
            "--lib",
        )
        assert scopes["aarch64-pc-windows-msvc"].count("--lib") == 1
    narrow = {
        s.target: s.flags
        for s in _clippy_scopes(
            runner.rust_lint_commands(
                targets, HOST, full=False, changed=["crates/soldr-cli/src/lib.rs"]
            ),
            runner,
        )
    }
    assert narrow["aarch64-pc-windows-msvc"] == PLATFORM


def test_full_sweep_lints_the_whole_workspace_on_every_target(monkeypatch):
    runner = _runner(monkeypatch)
    targets = _declared_targets()
    scopes = {
        s.target: s.flags
        for s in _clippy_scopes(
            runner.rust_lint_commands(targets, HOST, full=True, changed=[]), runner
        )
    }
    assert sorted(scopes) == sorted(targets)
    assert set(scopes.values()) == {WORKSPACE_ALL}


def test_select_checks_uses_the_matrix_unless_full_is_requested(monkeypatch):
    runner = _runner(monkeypatch)
    monkeypatch.delenv("SOLDR_PUSH_RUST_LINT_FULL", raising=False)
    monkeypatch.setenv("SOLDR_PUSH_RUST_LINT_NO_SKIP", "1")
    targets = _declared_targets()
    matrix = runner.select_checks(targets, HOST, ROOT, ["crates/soldr-cli/src/x.rs"])
    matrix_scopes = {s.target: s.flags for s in _clippy_scopes(matrix.checks, runner)}
    assert matrix_scopes["x86_64-apple-darwin"] == PLATFORM
    monkeypatch.setenv("SOLDR_PUSH_RUST_LINT_FULL", "1")
    full = runner.select_checks(targets, HOST, ROOT, ["crates/soldr-cli/src/x.rs"])
    full_scopes = {s.target: s.flags for s in _clippy_scopes(full.checks, runner)}
    assert full_scopes["x86_64-apple-darwin"] == WORKSPACE_ALL


def test_unknown_targets_fall_back_to_the_full_workspace(monkeypatch):
    runner = _runner(monkeypatch)
    assert (
        runner.clippy_scope("riscv64gc-unknown-linux-gnu", HOST, False, [])
        == runner.ALL_TARGETS_SCOPE
    )
    assert (
        runner.clippy_scope(
            "riscv64gc-unknown-linux-gnu", HOST, False, []
        ).to_cargo_args()
        == WORKSPACE_ALL
    )


def _dylint_scopes(checks, runner) -> list[TargetClippyScope]:
    seen: set[str] = set()
    scopes: list[TargetClippyScope] = []
    for check in checks:
        if check.tool is not runner.LintTool.DYLINT:
            continue
        assert check.command[:4] == ("soldr", "lint", "rust", "--check")
        args = check.command[4:]
        end = next(
            i
            for i, arg in enumerate(args)
            if arg in {"--target", "--only", "--cross-dylint"}
        )
        scope = args[:end]
        for target in check.batch_targets or (check.target,):
            assert target not in seen, f"{target} dylinted twice"
            seen.add(target)
            scopes.append(TargetClippyScope(target=target, flags=scope))
    return scopes


def test_secondary_arch_dylint_uses_orthogonal_platform_scope(monkeypatch):
    """soldr#5122: cross-target Dylint mirrors ORTHOGONAL_CLIPPY_SCOPE for
    secondary architectures (-p soldr-platform --lib) while keeping full
    workspace coverage on one target per ABI axis."""
    runner = _runner(monkeypatch)
    targets = _declared_targets()
    checks = list(runner.rust_lint_commands(targets, HOST, full=False, changed=[]))
    scopes = {s.target: s.flags for s in _dylint_scopes(checks, runner)}
    assert sorted(scopes) == sorted(targets)
    assert scopes == {
        "x86_64-unknown-linux-gnu": WORKSPACE_LIB_BINS,
        "x86_64-pc-windows-msvc": WORKSPACE_LIB_BINS,
        "aarch64-unknown-linux-musl": WORKSPACE_LIB_BINS,
        "aarch64-apple-darwin": WORKSPACE_LIB_BINS,
        "x86_64-pc-windows-gnu": WORKSPACE_LIB_BINS,
        "aarch64-unknown-linux-gnu": PLATFORM,
        "x86_64-unknown-linux-musl": PLATFORM,
        "x86_64-apple-darwin": PLATFORM,
        "aarch64-pc-windows-msvc": PLATFORM,
    }
    batches = [
        c for c in checks if c.tool is runner.LintTool.DYLINT and c.batch_targets
    ]
    assert [(c.target, c.batch_targets) for c in batches] == [
        (
            "linux-batch-platform",
            ("aarch64-unknown-linux-gnu", "x86_64-unknown-linux-musl"),
        )
    ]
    # kernal-api changes or unknown diffs widen secondary-arch Dylint passes.
    for changed in (["_vender/kernal-api/src/lib.rs"], None):
        widened = {
            s.target: s.flags
            for s in _dylint_scopes(
                runner.rust_lint_commands(targets, HOST, full=False, changed=changed),
                runner,
            )
        }
        assert widened["x86_64-apple-darwin"] == (
            "-p",
            "soldr-platform",
            "-p",
            "kernal-api",
            "--lib",
        )
        assert widened["x86_64-apple-darwin"].count("--lib") == 1
    # Full sweep restores workspace-wide Dylint on every target.
    full_scopes = {
        s.target: s.flags
        for s in _dylint_scopes(
            runner.rust_lint_commands(targets, HOST, full=True, changed=[]),
            runner,
        )
    }
    assert set(full_scopes.values()) == {WORKSPACE_LIB_BINS}


def test_longest_checks_queue_first(monkeypatch):
    runner = _runner(monkeypatch)
    monkeypatch.delenv("SOLDR_PUSH_RUST_LINT_FULL", raising=False)
    monkeypatch.setenv("SOLDR_PUSH_RUST_LINT_NO_SKIP", "1")
    plan = runner.select_checks(
        _declared_targets(), HOST, ROOT, ["crates/soldr-platform/src/lib.rs"]
    )
    order = [(check.tool, check.target) for check in plan.checks]
    # The host Clippy and host Dylint start before any cross-target check,
    # then the Windows MSVC --all-targets Clippy, then full-workspace Dylint,
    # then full-workspace Clippy, and the cheap -p soldr-platform passes last.
    assert order[:3] == [
        (runner.LintTool.CLIPPY, HOST),
        (runner.LintTool.DYLINT, HOST),
        (runner.LintTool.CLIPPY, "x86_64-pc-windows-msvc"),
    ]
    from push_rust_lint_checks import check_cost_rank

    ranks = [check_cost_rank(check, HOST) for check in plan.checks]
    assert ranks == sorted(ranks)
    first_platform = next(
        index
        for index, check in enumerate(plan.checks)
        if "soldr-platform" in check.command
    )
    assert all(
        "soldr-platform" in check.command for check in plan.checks[first_platform:]
    )
    assert (
        max(
            index
            for index, check in enumerate(plan.checks)
            if check.tool is runner.LintTool.DYLINT and "--workspace" in check.command
        )
        < first_platform
    )


def test_cargo_scope_cannot_emit_duplicate_flags_and_ranks_exhaustively(
    monkeypatch,
) -> None:
    """RED -> GREEN (soldr#5131): CargoScope makes #5118 duplicate --lib unrepresentable."""
    runner = _runner(monkeypatch)
    widened = runner.PLATFORM_SCOPE.with_packages("kernal-api")
    args = widened.to_cargo_args()
    assert args == ("-p", "soldr-platform", "-p", "kernal-api", "--lib")
    assert args.count("--lib") == 1
    assert "--workspace" not in args

    deduped = widened.with_packages("soldr-platform", "kernal-api").to_cargo_args()
    assert deduped == ("-p", "soldr-platform", "-p", "kernal-api", "--lib")
    assert deduped.count("-p") == 2

    ws_args = runner.ALL_TARGETS_SCOPE.to_cargo_args()
    assert ws_args == ("--workspace", "--all-targets")
    assert ws_args.count("--workspace") == 1
    assert "-p" not in ws_args

    from push_rust_lint_checks import TargetSelection, check_cost_rank

    # Exhaustive LintTool x TargetSelection coverage in check_cost_rank.
    for tool in runner.LintTool:
        for selection in TargetSelection:
            scope = runner.CargoScope(packages=(), selection=selection)
            check = runner.RustLintCheck(
                tool, "aarch64-apple-darwin", ("soldr", "cargo"), scope=scope
            )
            rank = check_cost_rank(check, HOST)
            assert isinstance(rank, int) and rank >= 1
