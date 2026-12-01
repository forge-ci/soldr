"""./push delegates to the prooft runner and attests lint only
(ci.yml GATE-014/017/019)."""

from __future__ import annotations

import re
import tomllib
from pathlib import Path

import yaml
from conftest import load_script_module

ROOT = Path(__file__).resolve().parents[1]


def test_push_execs_prooft_from_one_pin() -> None:
    text = (ROOT / "push").read_text(encoding="utf-8")
    assert len(re.findall(r"forge-ci/prooft@[0-9a-f]{40}", text)) == 1
    assert '"prooft", "--push", *forwarded' in text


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
        "rust": {"stage": "lint", "run": ["python3", "ci/push_lint.py"]}
    }
    manifest = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    targets = manifest["workspace"]["metadata"]["soldr"]["targets"]
    assert {
        gate for gate, spec in policy["gates"].items() if spec["lane"] == "rust"
    } == {
        f"rust/{target}/{check}" for target in targets for check in ("clippy", "dylint")
    } | {"general/all/lint-policy"}
    assert "rust/all/lint" not in policy["gates"]
    assert "python/all/lint" not in policy["gates"]
    for check in ("basedpyright", "ruff-check", "ruff-format"):
        assert policy["gates"][f"python/all/{check}"] == {"lane": "py-static"}
    assert policy["gates"]["python/all/unchanged"] == {"lane": "py-static"}


def test_hosted_lint_fallback_and_python_tests_are_separate_jobs() -> None:
    workflow = yaml.safe_load(
        (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    )
    jobs = workflow["jobs"]
    assert any(
        step.get("run", "").endswith("ci/local_gate.py --lane lint")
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
        for tool in ("clippy", "dylint")
        for target in (host, windows, mac)
    ]
    for check in plan:
        args = check.command
        assert args[:3] == ("soldr", "cargo", check.tool)
        if check.target == host:
            assert "--target" not in args
        else:
            index = args.index("--target")
            assert args[index + 1] == check.target
