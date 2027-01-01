"""./push delegates to the prooft runner and attests lint only
(ci.yml GATE-014/017/019)."""

from __future__ import annotations

import asyncio
import re
import threading
import tomllib
from pathlib import Path
from unittest.mock import AsyncMock

import pytest
import yaml
from conftest import fake_tool_transport, load_script_module

from soldr import _env
from soldr._env import EnvKey

ROOT = Path(__file__).resolve().parents[1]


def _deps_with(runner, *, run_checks=None, run_one=None):
    """Real collaborators built now, with `run_checks` or `run_one` replaced when given."""
    real = runner.default_deps()
    return runner.RustLintDeps(
        source_soldr=real.source_soldr,
        changed_paths=real.changed_paths,
        select_checks=real.select_checks,
        combine_checks=real.combine_checks,
        run_checks=real.run_checks if run_checks is None else run_checks,
        run_one=real.run_one if run_one is None else run_one,
        declared_targets=real.declared_targets,
        cpu_count=real.cpu_count,
        available_memory_bytes=real.available_memory_bytes,
        cgroup_cpu_quota_cpus=real.cgroup_cpu_quota_cpus,
        resolve_dylint_concurrency=real.resolve_dylint_concurrency,
        process_run=real.process_run,
    )


def test_push_execs_prooft_from_one_pin() -> None:
    text = (ROOT / "push").read_text(encoding="utf-8")
    assert len(re.findall(r"forge-ci/prooft@[0-9a-f]{40}", text)) == 1
    assert '"ci/push_prooft.py"' in text


def test_push_defaults_both_prooft_and_python_lint_to_main() -> None:
    text = (ROOT / "push").read_text(encoding="utf-8")
    assert 'base = target.base or "main"' in text
    assert "SOLDR_PUSH_BASE=base" in text
    assert '["--base", base]' in text


def test_push_runs_no_tests_and_no_bypass() -> None:
    text = (ROOT / "push").read_text(encoding="utf-8")
    for flag in ("--test", "--no-lint", "--no-proof", "--no-attest"):
        assert flag not in text, flag


def test_push_declares_parallel_all_target_rust_and_conditional_python_lint() -> None:
    policy = yaml.safe_load((ROOT / "ci-attestations.yml").read_text(encoding="utf-8"))
    assert policy["lanes"] == {
        "rust": {
            "stage": "lint",
            "run": ["uv", "run", "--no-project", "python", "ci/push_lint.py"],
        }
    }
    manifest = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    targets = manifest["workspace"]["metadata"]["soldr"]["targets"]
    assert {
        gate for gate, spec in policy["gates"].items() if spec["lane"] == "rust"
    } == {
        f"rust/{target}/{check}" for target in targets for check in ("clippy", "dylint")
    } | {"general/all/lint-policy", "rust/all/ci-static", "rust/all/unchanged"}
    assert "rust/all/lint" not in policy["gates"]
    assert "python/all/lint" not in policy["gates"]
    for check in ("pyrighter", "ruff-check", "ruff-format"):
        assert policy["gates"][f"python/all/{check}"] == {"lane": "py-static"}
    assert policy["gates"]["python/all/unchanged"] == {"lane": "py-static"}


def test_hosted_lint_fallback_and_python_tests_are_separate_jobs() -> None:
    workflow = yaml.safe_load(
        (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    )
    jobs = workflow["jobs"]
    assert any(
        "ci/local_gate.py --lane lint" in step.get("run", "")
        for step in jobs["lint"]["steps"]
    )
    assert "skip_lint" not in str(jobs["python-tests"])
    assert "python-tests" in jobs["ci-summary"]["needs"]
    commands = [step["run"] for step in jobs["python-tests"]["steps"] if "run" in step]
    install = next(
        index
        for index, command in enumerate(commands)
        if "apt-get install --no-install-recommends -y ripgrep" in command
    )
    suite = next(
        index
        for index, command in enumerate(commands)
        if command.endswith("ci/local_gate.py --lane python-tests")
    )
    assert install < suite


def test_all_target_runner_checks_the_native_host_and_each_cross_target(
    monkeypatch,
) -> None:
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    runner = load_script_module(ROOT / "ci" / "push_rust_lint.py")
    host = "x86_64-unknown-linux-gnu"
    windows = "aarch64-pc-windows-msvc"
    mac = "aarch64-apple-darwin"
    plan = list(runner.rust_lint_commands([windows, host, mac], host))
    assert [(check.tool, check.target) for check in plan] == [
        (tool, target)
        for tool in (runner.LintTool.CLIPPY, runner.LintTool.DYLINT)
        for target in (host, windows, mac)
    ]
    for check in plan:
        args = check.command
        assert args[:4] == ("soldr", "lint", "rust", "--check")
        assert "--only" in args
        # soldr#5766 (META-04): root Cargo.toml declares target = "explicit-host",
        # so both host and cross Clippy/Dylint passes include `--target <triple>`.
        index = args.index("--target")
        assert args[index + 1] == check.target

    implicit_plan = list(
        runner.rust_lint_commands(
            [windows, host, mac], host, explicit_host_target=False
        )
    )
    for check in implicit_plan:
        args = check.command
        if check.target == host:
            assert "--target" not in args
        else:
            index = args.index("--target")
            assert args[index + 1] == check.target


def test_push_lint_pipelines_target_prep_and_isolates_failures(monkeypatch) -> None:
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    monkeypatch.setenv("SOLDR_LINT_PARALLELISM", "1")
    monkeypatch.delenv("CARGO_NET_OFFLINE", raising=False)
    runner = load_script_module(ROOT / "ci" / "push_rust_lint.py")
    host = "x86_64-unknown-linux-gnu"
    slow = "aarch64-apple-darwin"
    ready = "aarch64-unknown-linux-musl"
    ready_checked = threading.Event()
    prepared = []
    checked = []

    def prepare(target, _print_lock):
        prepared.append(target)
        if target == slow:
            assert ready_checked.wait(10), "slow prep blocked a ready check"
            return 23
        return 0

    def check(step, *_args):
        checked.append((step.tool, step.target))
        if step.target == ready:
            assert (runner.LintTool.CLIPPY, host) in checked
            ready_checked.set()
        return runner.RustLintResult(step, 0, 0.0, "")

    monkeypatch.setattr(runner, "_prepare_target", prepare)
    plan = tuple(runner.rust_lint_commands([slow, ready], host))
    assert runner._run_checks(plan, host, _deps_with(runner, run_one=check)) == 23
    assert sorted(prepared) == sorted([slow, ready])
    assert set(checked) == {
        (tool, target)
        for tool in (runner.LintTool.CLIPPY, runner.LintTool.DYLINT)
        for target in (host, ready)
    }


def test_push_rust_lint_skips_cross_dylint_on_non_platform_rust_changes(
    monkeypatch,
) -> None:
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    monkeypatch.delenv("SOLDR_PUSH_RUST_LINT_NO_SKIP", raising=False)
    runner = load_script_module(ROOT / "ci" / "push_rust_lint.py")
    host = "x86_64-unknown-linux-gnu"
    windows = "aarch64-pc-windows-msvc"
    mac = "aarch64-apple-darwin"

    plan = runner.select_checks(
        [windows, host, mac],
        host,
        ROOT,
        ["crates/soldr-cli/src/lint_steps.rs"],
    )
    assert plan.skip_note is not None
    assert plan.skipped_count == 2
    # Longest first (soldr#4779): both host passes, then the matrix passes.
    assert [(c.tool, c.target) for c in plan.checks] == [
        (runner.LintTool.CLIPPY, host),
        (runner.LintTool.DYLINT, host),
        (runner.LintTool.CLIPPY, mac),
        (runner.LintTool.CLIPPY, windows),
    ]

    full = runner.select_checks(
        [windows, host, mac],
        host,
        ROOT,
        ["crates/soldr-platform/src/lib.rs"],
    )
    assert full.skip_note is None
    assert full.skipped_count == 0
    assert len(full.checks) == 6


def test_push_rust_lint_skips_every_check_when_no_change_reaches_rust(
    monkeypatch,
) -> None:
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    monkeypatch.delenv("SOLDR_PUSH_RUST_LINT_NO_SKIP", raising=False)
    runner = load_script_module(ROOT / "ci" / "push_rust_lint.py")
    host = "x86_64-unknown-linux-gnu"
    targets = [host, "aarch64-apple-darwin"]

    plan = runner.select_checks(
        targets,
        host,
        ROOT,
        [".github/workflows/ci.yml", "tests/test_ci_runner_routing.py", "docs/x.md"],
    )
    assert plan.checks == ()
    assert plan.skipped_count == 4
    assert plan.skip_note is not None

    for changed in (None, [], ["ci/push_rust_lint.py"], ["src/soldr/__init__.py"]):
        assert len(runner.select_checks(targets, host, ROOT, changed).checks) >= 3

    monkeypatch.setenv("SOLDR_PUSH_RUST_LINT_NO_SKIP", "1")
    forced = runner.select_checks(targets, host, ROOT, [".github/workflows/ci.yml"])
    assert len(forced.checks) == 4


def test_push_rust_lint_assigns_disjoint_target_dirs_only_for_cross_targets(
    monkeypatch,
) -> None:
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    runner = load_script_module(ROOT / "ci" / "push_rust_lint.py")
    host = "x86_64-unknown-linux-gnu"
    windows = "x86_64-pc-windows-msvc"
    base = ROOT / "target"

    host_clippy = runner.RustLintCheck(
        runner.LintTool.CLIPPY, host, ("soldr", "cargo", "clippy")
    )
    cross_clippy = runner.RustLintCheck(
        runner.LintTool.CLIPPY,
        windows,
        ("soldr", "cargo", "clippy", "--target", windows),
    )
    host_env = runner.check_env_overrides(host_clippy, host, base, 4, False)
    cross_env = runner.check_env_overrides(cross_clippy, host, base, 4, False)
    assert host_env.cargo_target_dir is None
    assert cross_env.cargo_target_dir == str(
        base / "lint-targets" / f"clippy-{windows}"
    )
    assert cross_env.cargo_build_jobs is None


def test_push_rust_lint_batches_linux_clippy_and_dylint(monkeypatch):
    """soldr#4779: Linux cross targets share one Clippy and one Dylint run."""
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    runner = load_script_module(ROOT / "ci" / "push_rust_lint.py")
    host = "x86_64-unknown-linux-gnu"
    linux = ("aarch64-unknown-linux-gnu", "x86_64-unknown-linux-musl")
    darwin = "aarch64-apple-darwin"
    plan = list(runner.rust_lint_commands([host, *linux, darwin], host))
    assert [(check.tool, check.target) for check in plan] == [
        (runner.LintTool.CLIPPY, host),
        (runner.LintTool.CLIPPY, "linux-batch"),
        (runner.LintTool.CLIPPY, darwin),
        (runner.LintTool.DYLINT, host),
        (runner.LintTool.DYLINT, "linux-batch"),
        (runner.LintTool.DYLINT, darwin),
    ]
    batch = plan[1]
    assert batch.batch_targets == linux
    dylint_batch = plan[4]
    assert dylint_batch.batch_targets == linux
    for step in (batch, dylint_batch):
        assert step.command[:4] == ("soldr", "lint", "rust", "--check")
        for target in linux:
            assert f"{step.tool.value} --target {target}" in step.command
        assert step.command.count("--target") == len(linux)
    assert "--cross-dylint" in dylint_batch.command
    assert {"--workspace", "--lib", "--bins"} <= set(dylint_batch.command)
    # Every declared target is still covered by exactly one Dylint check.
    covered = [
        target
        for check in plan
        if check.tool is runner.LintTool.DYLINT
        for target in (check.batch_targets or (check.target,))
    ]
    assert sorted(covered) == sorted((host, *linux, darwin))


def test_a_skipped_cross_dylint_also_skips_the_linux_dylint_batch(monkeypatch):
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    monkeypatch.delenv("SOLDR_PUSH_RUST_LINT_NO_SKIP", raising=False)
    monkeypatch.setenv("SOLDR_PUSH_RUST_LINT_FULL", "1")
    runner = load_script_module(ROOT / "ci" / "push_rust_lint.py")
    host = "x86_64-unknown-linux-gnu"
    linux = ["aarch64-unknown-linux-gnu", "x86_64-unknown-linux-musl"]
    plan = runner.select_checks(
        [host, *linux], host, ROOT, ["crates/soldr-cli/src/lint_steps.rs"]
    )
    assert [(c.tool, c.target) for c in plan.checks] == [
        (runner.LintTool.CLIPPY, host),
        (runner.LintTool.DYLINT, host),
        (runner.LintTool.CLIPPY, "linux-batch"),
    ]
    assert plan.skipped_count == 1


def test_failed_clippy_batch_reports_every_member_unproven(monkeypatch, capsys):
    import subprocess
    import threading

    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    runner = load_script_module(ROOT / "ci" / "push_rust_lint.py")
    host = "x86_64-unknown-linux-gnu"
    targets = ("aarch64-unknown-linux-gnu", "x86_64-unknown-linux-musl")
    batch = next(
        check
        for check in runner.rust_lint_commands([host, *targets], host)
        if check.batch_targets
    )
    monkeypatch.setattr(
        runner.subprocess,
        "run",
        lambda command, **_kwargs: subprocess.CompletedProcess(command, 101),
    )
    cancelled = threading.Event()
    result = runner._run_one(batch, host, ROOT, 2, {}, cancelled, threading.Lock())
    assert result.returncode == 101
    assert cancelled.is_set()
    assert f"Clippy unproven: {', '.join(targets)}" in capsys.readouterr().out


def test_push_dylint_checks_only_the_declared_targets(monkeypatch) -> None:
    # soldr#4776: Dylint's target scope comes from the one manifest key
    # `soldr lint` reads; host Clippy keeps checking every target.
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    runner = load_script_module(ROOT / "ci" / "push_rust_lint.py")
    host = "x86_64-unknown-linux-gnu"
    plan = list(runner.rust_lint_commands([host, "aarch64-apple-darwin"], host))
    for check in plan:
        if check.tool is runner.LintTool.DYLINT:
            assert "--all-targets" not in check.command
            assert {"--lib", "--bins"} <= set(check.command)
        elif check.target == host:
            assert "--all-targets" in check.command


def test_dylint_target_flags_follow_the_manifest(tmp_path, monkeypatch) -> None:
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    cross = load_script_module(ROOT / "ci" / "cross_dylint.py")
    manifest = tmp_path / "Cargo.toml"
    manifest.write_text("[workspace]\n", encoding="utf-8")
    assert cross.dylint_target_flags(tmp_path) == ("--all-targets",)
    manifest.write_text(
        '[workspace.metadata.soldr.lint]\ndylint_targets = ["lib", "bins"]\n',
        encoding="utf-8",
    )
    assert cross.dylint_target_flags(tmp_path) == ("--lib", "--bins")
    assert cross.dylint_target_flags(ROOT) == ("--lib", "--bins")


def test_failed_dylint_batch_reports_every_member_unproven(monkeypatch, capsys):
    import subprocess
    import threading

    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    runner = load_script_module(ROOT / "ci" / "push_rust_lint.py")
    host = "x86_64-unknown-linux-gnu"
    targets = ("aarch64-unknown-linux-gnu", "x86_64-unknown-linux-musl")
    batch = next(
        check
        for check in runner.rust_lint_commands([host, *targets], host)
        if check.batch_targets and check.tool is runner.LintTool.DYLINT
    )
    monkeypatch.setattr(
        runner.subprocess,
        "run",
        lambda command, **_kwargs: subprocess.CompletedProcess(command, 101),
    )
    result = runner._run_one(
        batch, host, ROOT, 2, {}, threading.Event(), threading.Lock()
    )
    assert result.returncode == 101
    assert f"Dylint unproven: {', '.join(targets)}" in capsys.readouterr().out


def test_source_built_lint_soldr_gets_private_cache_root_not_home_root(
    monkeypatch, tmp_path
) -> None:
    """soldr#4757 / soldr#5022: a source-built soldr must not claim the user's
    ~/.soldr, and shares one common-dir-keyed bootstrap root across worktrees."""
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    runner = load_script_module(ROOT / "ci" / "push_rust_lint.py")
    xdg = tmp_path / "xdg"
    root = runner.isolated_cache_root({"XDG_CACHE_HOME": str(xdg)}, tmp_path / "target")
    assert root is not None
    assert root.is_relative_to(xdg / "soldr-lint-bootstrap")
    assert ".soldr" not in root.parts
    assert root != Path.home() / ".soldr"
    assert (
        runner.isolated_cache_root(
            {"XDG_CACHE_HOME": str(xdg), "SOLDR_CACHE_DIR": " "}, tmp_path
        )
        == root
    )
    # An explicit caller root always wins.
    assert runner.isolated_cache_root({"SOLDR_CACHE_DIR": "/x"}, tmp_path) is None


def test_run_rust_lint_never_stops_ambient_daemon_or_broker(
    monkeypatch, tmp_path
) -> None:
    monkeypatch.delenv("SOLDR_HOSTED_LINT_ATTESTATION", raising=False)
    monkeypatch.delenv("SOLDR_SIGNED_MAIN_LINT", raising=False)
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    monkeypatch.setenv("CARGO_TARGET_DIR", str(tmp_path / "target"))
    monkeypatch.delenv("SOLDR_CACHE_DIR", raising=False)
    runner = load_script_module(ROOT / "ci" / "push_rust_lint.py")
    host = "x86_64-unknown-linux-gnu"
    calls: list[list[str]] = []

    class Done:
        returncode = 0
        output = f"host: {host}\n"

    batch = runner.RustLintCheck(
        runner.LintTool.CLIPPY, host, ("soldr", "cargo", "clippy"), batch_targets=("t",)
    )
    seen: dict[str, str] = {}
    fake_tool_transport(
        monkeypatch, "soldr", lambda plan: (lambda *_a, **_k: Done())(list(plan.argv))
    )
    monkeypatch.setattr(
        runner.subprocess, "run", lambda cmd, **_k: calls.append(list(cmd)) or Done()
    )
    monkeypatch.setattr(runner, "_git_common_dir_async", AsyncMock(return_value=None))
    monkeypatch.setattr(
        runner, "_source_soldr", AsyncMock(side_effect=lambda *_a: tmp_path / "soldr")
    )
    monkeypatch.setattr(runner, "changed_paths", AsyncMock(side_effect=lambda _r: None))
    monkeypatch.setattr(
        runner,
        "select_checks",
        lambda *_a: runner.SelectedChecks((batch,), None, 0),
    )

    def run_checks(_checks, _host, _deps) -> int:
        seen.update(SOLDR=_env.require(EnvKey.SOLDR_CACHE_DIR))
        return 0

    try:
        assert runner.run_rust_lint(deps=_deps_with(runner, run_checks=run_checks)) == 0
    finally:
        _env.unset(EnvKey.SOLDR_CACHE_DIR)
    assert not any("shutdown" in c or "remove" in c for c in calls), calls
    assert seen["SOLDR"] == str(tmp_path / "target" / "lint-targets" / "soldr-root")


def test_hosted_batched_lint_reuses_the_checkout_soldr(monkeypatch, tmp_path) -> None:
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    monkeypatch.setenv("SOLDR_CACHE_DIR", str(tmp_path / "job-cache"))
    monkeypatch.setenv("SOLDR_HOSTED_LINT_ATTESTATION", "true")
    runner = load_script_module(ROOT / "ci" / "push_rust_lint.py")
    host = "x86_64-unknown-linux-gnu"
    batch = runner.RustLintCheck(
        runner.LintTool.CLIPPY, host, ("soldr", "cargo", "clippy"), batch_targets=("t",)
    )

    class Done:
        returncode = 0
        output = f"host: {host}\n"

    def unexpected_source_build(*_args: object) -> None:
        raise AssertionError("hosted lint already has a source-built Soldr")

    def run_checks(checks: object, selected_host: str, _deps) -> int:
        assert checks == (batch,)
        assert selected_host == host
        assert _env.require(EnvKey.SOLDR_CACHE_DIR) == str(tmp_path / "job-cache")
        return 0

    fake_tool_transport(
        monkeypatch, "soldr", lambda plan: (lambda *_a, **_k: Done())(list(plan.argv))
    )
    monkeypatch.setattr(
        runner, "_source_soldr", AsyncMock(side_effect=unexpected_source_build)
    )
    monkeypatch.setattr(runner, "changed_paths", AsyncMock(side_effect=lambda _r: None))
    monkeypatch.setattr(
        runner,
        "select_checks",
        lambda *_a: runner.SelectedChecks((batch,), None, 0),
    )
    assert runner.run_rust_lint(deps=_deps_with(runner, run_checks=run_checks)) == 0


def test_py_static_lane_includes_py002_py003_ratchet() -> None:
    gate = load_script_module(ROOT / "ci" / "local_gate.py", "soldr_local_gate_py002")
    names = [name for name, _argv in gate.PYTHON_LINT_CHECKS]
    assert any("PY-002" in name for name in names), names
    py002_argv = next(
        argv for name, argv in gate.PYTHON_LINT_CHECKS if "PY-002" in name
    )
    assert py002_argv == ("soldr", "lint", "--only", "py-policy")


def test_push_local_python_preflight_blocks_before_remote_or_push(
    tmp_path: Path,
) -> None:
    import importlib.machinery
    import importlib.util

    loader = importlib.machinery.SourceFileLoader(
        "soldr_push_preflight_test", str(ROOT / "push")
    )
    spec = importlib.util.spec_from_loader(loader.name, loader)
    assert spec is not None and spec.loader is not None
    push_mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(push_mod)
    (tmp_path / "ci.toml").write_text(
        'linter = "zackees/ci.yml@' + ("a" * 40) + '"\n', encoding="utf-8"
    )
    (tmp_path / "ci").mkdir()
    (tmp_path / "ci" / "local_gate.py").write_text("# stub\n", encoding="utf-8")

    # 1. Non-Python diff -> skips preflight cleanly
    ran: list[list[str]] = []
    rc = push_mod.run_local_python_preflight(
        [],
        tmp_path,
        "main",
        "origin",
        {},
        runner=lambda cmd: (ran.append(cmd), 1)[1],
        git=lambda _r, *args: "crates/foo/src/lib.rs\n" if args[0] == "diff" else "",
    )
    assert rc == 0
    assert ran == []

    # 2. Python diff -> invokes soldr lint python --check (or py-static fallback) and fails fast
    rc_py = push_mod.run_local_python_preflight(
        [],
        tmp_path,
        "main",
        "origin",
        {},
        runner=lambda cmd: (ran.append(cmd), 1)[1],
        git=lambda _r, *args: "ci/pipeline_health.py\n" if args[0] == "diff" else "",
    )
    assert rc_py == 1
    assert ran == [push_mod.local_python_preflight_argv()]

    # 2b. soldr#5887: prefers `soldr lint python --check` when soldr is on PATH,
    # falling back to `ci/local_gate.py --lane py-static` when absent.
    orig_which = push_mod.shutil.which
    try:
        push_mod.shutil.which = lambda _name: "/usr/local/bin/soldr"
        assert push_mod.local_python_preflight_argv() == [
            "soldr",
            "lint",
            "python",
            "--check",
        ]
        push_mod.shutil.which = lambda _name: None
        assert push_mod.local_python_preflight_argv()[-2:] == ["--lane", "py-static"]
    finally:
        push_mod.shutil.which = orig_which

    # 3. Failing preflight inside push.main aborts before remote offload and prooft
    remote_called: list[object] = []
    prooft_called: list[object] = []
    code = push_mod.main(
        [],
        env=_env.child_env({}),
        repo_root=tmp_path,
        run_cmd=lambda cmd: (remote_called.append(cmd), 0)[1],
        exec_prooft=lambda cmd, _env: (prooft_called.append(cmd), 0)[1],
        preflight=lambda _root, _base, _remote, _env: 1,
    )
    assert code == 1
    assert remote_called == []
    assert prooft_called == []


def test_push_local_python_preflight_surfaces_failing_check_names(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5453: `./push` python preflight surfaces the failing check name(s)
    and real saved log path (never a missing log), not merely the exit code."""
    import importlib.machinery
    import importlib.util

    loader = importlib.machinery.SourceFileLoader(
        "soldr_push_preflight_diag_test", str(ROOT / "push")
    )
    spec = importlib.util.spec_from_loader(loader.name, loader)
    assert spec is not None and spec.loader is not None
    push_mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(push_mod)

    (tmp_path / "ci").mkdir()
    (tmp_path / "ci" / "local_gate.py").write_text("# stub\n", encoding="utf-8")

    # 1. Saved log case: surfaces check names + saved log path
    saved_output = (
        "FAIL    1.2s  Python types (basedpyright)\n"
        "FAIL    0.4s  Python policy ratchet (PY-002..PY-005)\n"
        "\n===== FAIL: Python types (basedpyright) (exit 1) =====\n"
        "$ basedpyright\n"
        "full log: /tmp/saved/basedpyright.log\n"
        "error: Type mismatch\n"
        "\n===== FAIL: Python policy ratchet (PY-002..PY-005) (exit 1) =====\n"
        "$ ci-lint py lint\n"
        "full log: unavailable (disk full)\n"
        "PY-002 violation\n"
    )
    parsed = push_mod.parse_local_gate_failures(saved_output)
    assert parsed.failed_checks == (
        "Python types (basedpyright)",
        "Python policy ratchet (PY-002..PY-005)",
    )
    assert parsed.log_paths == ("/tmp/saved/basedpyright.log",)

    monkeypatch.setattr(
        push_mod,
        "_run_capturing_output",
        lambda _cmd, _cwd: push_mod.CapturedCommandRun(
            returncode=1, output=saved_output
        ),
    )
    rc = push_mod.run_local_python_preflight(
        [],
        tmp_path,
        "main",
        "origin",
        {},
        git=lambda _r, *args: "ci/local_gate.py\n" if args[0] == "diff" else "",
    )
    assert rc == 1
    err = capsys.readouterr().err
    assert "Python types (basedpyright)" in err
    assert "Python policy ratchet (PY-002..PY-005)" in err
    assert "/tmp/saved/basedpyright.log" in err
    assert "unavailable" not in err
    assert "nothing was offloaded or pushed" in err


def test_push_fast_guards_preflight_and_path_scoped_ownership(
    tmp_path: Path, monkeypatch
) -> None:
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    pf = load_script_module(ROOT / "ci" / "push_preflight.py", "soldr_push_preflight")

    for rel in (
        ".github/scripts/env_access_ratchet.py",
        ".github/scripts/network_access_lint.py",
        ".github/scripts/dynamic_attribute_lint.py",
        ".github/scripts/platform_cfg_boundary_ratchet.py",
        ".github/scripts/check_base_sha_script_compat.py",
        ".github/scripts/loc_ratchet.py",
        ".github/scripts/test_target_run_ownership.py",
    ):
        p = tmp_path / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text("# stub\n", encoding="utf-8")

    # 1. Ordinary diff runs the 6 fast static guards, NEVER target-run ownership tests.
    ran: list[list[str]] = []
    rc = pf.run_fast_guard_preflight(
        tmp_path,
        "main",
        "origin",
        {},
        runner=lambda cmd: (ran.append(cmd), 0)[1],
        git=lambda _r, *args: "crates/soldr-cli/src/main.rs\n"
        if args[0] == "diff"
        else "",
    )
    assert rc == 0
    assert len(ran) == 6
    assert all("test_target_run_ownership.py" not in " ".join(cmd) for cmd in ran)

    # 2. Diff touching `crates/**/tests/**` adds path-scoped ownership tests.
    ran_tests: list[list[str]] = []
    rc_tests = pf.run_fast_guard_preflight(
        tmp_path,
        "main",
        "origin",
        {},
        runner=lambda cmd: (ran_tests.append(cmd), 0)[1],
        git=lambda _r, *args: "crates/soldr-cli/tests/foo.rs\n"
        if args[0] == "diff"
        else "",
    )
    assert rc_tests == 0
    assert len(ran_tests) == 7
    assert any("test_target_run_ownership.py" in " ".join(cmd) for cmd in ran_tests)

    # 3. Diff touching `ci/target-run-ownership.json` also adds path-scoped ownership tests.
    assert pf.touches_target_run_ownership_inputs(["ci/target-run-ownership.json"])
    assert pf.touches_target_run_ownership_inputs(["crates/soldr-core/tests/x.rs"])
    assert not pf.touches_target_run_ownership_inputs(["crates/soldr-core/src/lib.rs"])

    # 4. A failing fast guard stops immediately with non-zero exit.
    failed_ran: list[list[str]] = []
    rc_fail = pf.run_fast_guard_preflight(
        tmp_path,
        "main",
        "origin",
        {},
        runner=lambda cmd: (failed_ran.append(cmd), 1)[1],
        git=lambda _r, *args: "docs/a.md\n" if args[0] == "diff" else "",
    )
    assert rc_fail == 1
    assert len(failed_ran) == 1

    # 5. Full 40-hex SHA or refs/ base is never prefixed with `<remote>/`.
    sha_base = "a" * 40
    sha_guards = pf.build_fast_guards(tmp_path, sha_base, "origin")
    loc_guard = next(g for g in sha_guards if g.name == "loc_ratchet")
    assert loc_guard.argv[-2:] == ("--base-ref", sha_base)
    assert pf.format_base_ref("origin", "main") == "origin/main"
    assert pf.format_base_ref("origin", "origin/main") == "origin/main"
    assert pf.format_base_ref("origin", "refs/heads/main") == "refs/heads/main"
    assert pf.format_base_ref("origin", sha_base) == sha_base


def test_local_gate_rust_lane_tracks_all_four_wheel_bundle_embedded_python_files() -> (
    None
):
    rust_attest = load_script_module(
        ROOT / "ci" / "rust_attestation.py", "soldr_rust_attest_test"
    )
    rules = asyncio.run(rust_attest.load_rust_lane_rules(ROOT))
    assert rules is not None
    for embedded in (
        "src/soldr/_bundle_bins.py",
        "src/soldr/_async_process.py",
        "src/soldr/_soldr_manifest.py",
        "src/soldr/_soldr_client.py",
        "src/soldr/_env.py",
        "src/soldr/_env_keys.py",
    ):
        assert embedded in rules.keep, f"local-gate.toml missing {embedded} in keep"
        assert rust_attest.is_rust_input(embedded, rules)
    # Pure docs / workflows / non-embedded Python / root push script are excluded from Rust inputs.
    assert not rust_attest.is_rust_input("docs/notes.md", rules)
    assert not rust_attest.is_rust_input(".github/workflows/ci.yml", rules)
    assert not rust_attest.is_rust_input("src/soldr/__init__.py", rules)
    assert not rust_attest.is_rust_input("tests/test_push_script.py", rules)
    assert not rust_attest.is_rust_input("push", rules)
    # Rust sources, manifests, and embedded test fixtures always invalidate Rust.
    assert rust_attest.is_rust_input("crates/soldr-cli/src/main.rs", rules)
    assert rust_attest.is_rust_input("Cargo.toml", rules)
    assert rust_attest.is_rust_input(
        "tests/fixtures/zccache/compile_journal_env_security_v1.json", rules
    )


def test_rust_unchanged_fast_path_fail_closed_and_embedded_py_invalidation(
    tmp_path: Path,
) -> None:
    import hashlib
    import json
    import shutil

    from soldr._process import run_captured

    rust_attest = load_script_module(
        ROOT / "ci" / "rust_attestation.py", "soldr_rust_attest_git_test"
    )
    target = "x86_64-unknown-linux-gnu"

    def git(*args: str) -> str:
        res = run_captured(["git", *args], cwd=tmp_path, capture_output=True, text=True)
        assert res.returncode == 0, res.stderr
        return res.stdout.strip()

    def make_trailer(gate: str, tree: str, parents: list[str]) -> str:
        from dataclasses import asdict, dataclass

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

        body = _TrailerBody(
            v=1,
            gate=gate,
            tree=tree,
            parents=parents,
            lane="rust",
            key="",
            via="run",
            secs=5,
            host="linux-x86_64",
            at=1798000000,
        )
        canonical = json.dumps(asdict(body), sort_keys=True, separators=(",", ":"))
        stamp = hashlib.sha256(
            f"{tree}\n{','.join(parents)}\n{canonical}".encode()
        ).hexdigest()[:32]
        stamped = _StampedTrailer(**asdict(body), stamp=stamp)
        return "Ci-Attestation: " + json.dumps(
            asdict(stamped), sort_keys=True, separators=(",", ":")
        )

    git("init", "-q", "-b", "main")
    git("config", "user.name", "Test")
    git("config", "user.email", "test@example.com")
    git("config", "commit.gpgsign", "false")
    (tmp_path / "Cargo.toml").write_text(
        f'[workspace]\nmembers = []\n[workspace.metadata.soldr]\ntargets = ["{target}"]\n',
        encoding="utf-8",
    )
    shutil.copy2(ROOT / "local-gate.toml", tmp_path / "local-gate.toml")
    (tmp_path / "src" / "soldr").mkdir(parents=True)
    for py in rust_attest.WHEEL_BUNDLE_EMBEDDED_PY:
        (tmp_path / py).write_text("# base\n", encoding="utf-8")
    (tmp_path / "src" / "soldr" / "__init__.py").write_text(
        "# init\n", encoding="utf-8"
    )
    (tmp_path / "docs").mkdir()
    (tmp_path / "docs" / "a.md").write_text("base\n", encoding="utf-8")
    git("add", ".")
    git("commit", "-qm", "base")
    unverified_base = git("rev-parse", "HEAD")

    # RED: Unverified base fails closed on docs-only commit.
    git("checkout", "-qb", "docs-unverified")
    (tmp_path / "docs" / "a.md").write_text("v2\n", encoding="utf-8")
    git("add", ".")
    git("commit", "-qm", "docs")
    assert not asyncio.run(
        rust_attest.can_use_rust_unchanged(
            tmp_path, unverified_base, "HEAD", check_clean=True
        )
    )

    # Stamp base with valid Rust attestations.
    git("checkout", "-q", "main")
    tree = git("rev-parse", "HEAD^{tree}")
    trailers = [
        make_trailer(f"rust/{target}/clippy", tree, []),
        make_trailer(f"rust/{target}/dylint", tree, []),
    ]
    git("commit", "--amend", "-qm", "base\n\n" + "\n".join(trailers))
    verified_base = git("rev-parse", "HEAD")

    # GREEN: Docs + non-embedded Python against verified base hits rust/all/unchanged.
    git("checkout", "-qb", "docs-verified")
    (tmp_path / "docs" / "a.md").write_text("v3\n", encoding="utf-8")
    (tmp_path / "src" / "soldr" / "__init__.py").write_text("# v3\n", encoding="utf-8")
    git("add", ".")
    git("commit", "-qm", "docs and non-embedded py")
    assert asyncio.run(
        rust_attest.can_use_rust_unchanged(
            tmp_path, verified_base, "HEAD", check_clean=True
        )
    )

    # RED: Editing ANY of the 4 wheel_bundle.rs embedded Python files forces full Rust lane.
    for idx, embedded in enumerate(rust_attest.WHEEL_BUNDLE_EMBEDDED_PY):
        git("checkout", "-q", verified_base)
        git("checkout", "-qb", f"edit-embedded-{idx}")
        (tmp_path / embedded).write_text("# edited\n", encoding="utf-8")
        git("add", ".")
        git("commit", "-qm", f"edit {embedded}")
        assert not asyncio.run(
            rust_attest.can_use_rust_unchanged(
                tmp_path, verified_base, "HEAD", check_clean=True
            )
        ), f"RED: editing {embedded} must invalidate rust/all/unchanged"


def test_squash_merged_origin_main_restores_rust_unchanged_and_fails_closed(
    tmp_path: Path,
) -> None:
    """soldr#5557: 1-parent squash-merged `origin/main` commits (with zero
    trailers or invalidated pre-squash trailers) satisfy base verification for
    `rust/all/unchanged`, while arbitrary unverified topic bases, dirty trees,
    and Rust/embedded-Python edits still fail closed."""
    import shutil

    from soldr._process import run_captured

    rust_attest = load_script_module(
        ROOT / "ci" / "rust_attestation.py", "soldr_rust_attest_5557"
    )
    target = "x86_64-unknown-linux-gnu"

    def git(*args: str) -> str:
        proc = run_captured(
            ["git", *args],
            cwd=tmp_path,
            capture_stdout=True,
            capture_stderr=True,
            text=True,
            check=True,
        )
        return proc.stdout.strip()

    git("init", "-q", "-b", "main")
    git("config", "user.name", "Test")
    git("config", "user.email", "test@example.com")
    git("config", "commit.gpgsign", "false")
    (tmp_path / "Cargo.toml").write_text(
        f'[workspace]\nmembers = []\n[workspace.metadata.soldr]\ntargets = ["{target}"]\n',
        encoding="utf-8",
    )
    shutil.copy2(ROOT / "local-gate.toml", tmp_path / "local-gate.toml")
    (tmp_path / "src" / "soldr").mkdir(parents=True)
    for py in rust_attest.WHEEL_BUNDLE_EMBEDDED_PY:
        (tmp_path / py).write_text("# base\n", encoding="utf-8")
    (tmp_path / "src" / "soldr" / "__init__.py").write_text(
        "# init\n", encoding="utf-8"
    )
    (tmp_path / "docs").mkdir()
    (tmp_path / "docs" / "a.md").write_text("base\n", encoding="utf-8")
    git("add", ".")
    git("commit", "-qm", "initial squash (#1)")
    ancestor_sha = git("rev-parse", "HEAD")

    # Second 1-parent squash commit carrying invalidated pre-squash trailer.
    (tmp_path / "docs" / "a.md").write_text("squash v2\n", encoding="utf-8")
    git("add", ".")
    stale_trailer = (
        'Ci-Attestation: {"at":1798000000,"gate":"rust/x86_64-unknown-linux-gnu/clippy",'
        '"host":"linux-x86_64","key":"","lane":"rust",'
        f'"parents":["{"b" * 40}"],"secs":5,'
        f'"stamp":"{"0" * 32}","tree":"{"a" * 40}","v":1,"via":"run"}}'
    )
    git("commit", "-qm", f"chore: squash (#2)\n\n{stale_trailer}")
    squash_head = git("rev-parse", "HEAD")
    git("update-ref", "refs/remotes/origin/main", squash_head)

    rules = asyncio.run(rust_attest.load_rust_lane_rules(tmp_path))
    assert rules is not None

    # Protected default-branch verification succeeds for squash HEAD and ancestor.
    v_head = asyncio.run(
        rust_attest.verify_base_trust(tmp_path, squash_head, [target], rules=rules)
    )
    assert v_head.trust is rust_attest.BaseTrustKind.PROTECTED_DEFAULT_BRANCH
    assert v_head.ref_name == "refs/remotes/origin/main"
    assert asyncio.run(
        rust_attest.base_has_valid_rust_attestation(
            tmp_path, squash_head, [target], rules=rules
        )
    )
    v_anc = asyncio.run(
        rust_attest.verify_base_trust(tmp_path, ancestor_sha, [target], rules=rules)
    )
    assert v_anc.trust is rust_attest.BaseTrustKind.PROTECTED_DEFAULT_BRANCH

    # GREEN: docs + non-embedded Python PR based on squash-merged origin/main.
    git("checkout", "-qb", "pr-docs")
    (tmp_path / "docs" / "a.md").write_text("pr docs\n", encoding="utf-8")
    (tmp_path / "src" / "soldr" / "__init__.py").write_text("# pr\n", encoding="utf-8")
    git("add", ".")
    git("commit", "-qm", "docs update")
    assert asyncio.run(
        rust_attest.can_use_rust_unchanged(
            tmp_path, "origin/main", "HEAD", check_clean=True
        )
    )

    # RED: dirty worktree fails closed.
    (tmp_path / "docs" / "a.md").write_text("dirty\n", encoding="utf-8")
    assert not asyncio.run(
        rust_attest.can_use_rust_unchanged(
            tmp_path, "origin/main", "HEAD", check_clean=True
        )
    )
    git("checkout", "--", "docs/a.md")

    # RED: arbitrary unverified topic branch base fails closed even with origin/main present.
    git("checkout", "-qb", "unverified-topic", squash_head)
    (tmp_path / "Cargo.toml").write_text(
        f'[workspace]\nmembers = []\n# unverified\n[workspace.metadata.soldr]\ntargets = ["{target}"]\n',
        encoding="utf-8",
    )
    git("add", ".")
    git("commit", "-qm", "unverified rust commit")
    topic_base = git("rev-parse", "HEAD")
    git("checkout", "-qb", "stacked-on-topic")
    (tmp_path / "docs" / "a.md").write_text("stacked\n", encoding="utf-8")
    git("add", ".")
    git("commit", "-qm", "stacked docs")
    v_topic = asyncio.run(
        rust_attest.verify_base_trust(tmp_path, topic_base, [target], rules=rules)
    )
    assert v_topic.trust is rust_attest.BaseTrustKind.UNVERIFIED
    assert not asyncio.run(
        rust_attest.can_use_rust_unchanged(
            tmp_path, topic_base, "HEAD", check_clean=True
        )
    )

    # RED: editing ANY embedded wheel_bundle.rs Python file on squash-merged origin/main fails closed.
    for idx, embedded in enumerate(rust_attest.WHEEL_BUNDLE_EMBEDDED_PY):
        git("checkout", "-q", squash_head)
        git("checkout", "-qb", f"squash-edit-embedded-{idx}")
        (tmp_path / embedded).write_text("# edited\n", encoding="utf-8")
        git("add", ".")
        git("commit", "-qm", f"edit {embedded}")
        assert not asyncio.run(
            rust_attest.can_use_rust_unchanged(
                tmp_path, "origin/main", "HEAD", check_clean=True
            )
        ), f"RED: editing {embedded} on squash-merged origin/main must fail closed"
